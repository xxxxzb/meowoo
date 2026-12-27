use super::*;

fn ui_source_files(root: &Path) -> Vec<PathBuf> {
    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read meowoo-ui/src dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    let mut files = Vec::new();
    collect_rs_files(root, &mut files);
    let guards = root.join("page_regression_tests/source_guards.rs");
    files.retain(|path| path != &guards);
    files.sort();
    files
}

#[test]
fn no_bare_text_input_without_themed_caret_in_ui_crate() {
    /// Strips line/block comments and string/char literals while preserving newlines so
    /// subsequent token and brace scanning never gets fooled by `"https://..."` or comments.
    fn strip_comments_and_strings(src: &str) -> String {
        let bytes = src.as_bytes();
        let len = bytes.len();
        let mut out = String::with_capacity(len);
        let mut i = 0;
        while i < len {
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                let mut depth = 1usize;
                i += 2;
                while i < len && depth > 0 {
                    if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        }
                        i += 1;
                    }
                }
                continue;
            }
            if bytes[i] == b'r'
                && (i == 0
                    || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')
                    || (bytes[i - 1] == b'b'
                        && (i == 1
                            || !(bytes[i - 2].is_ascii_alphanumeric() || bytes[i - 2] == b'_'))))
            {
                let mut j = i + 1;
                let mut hashes = 0usize;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    j += 1;
                    out.push(' ');
                    while j < len {
                        if bytes[j] == b'"' {
                            let mut k = j + 1;
                            let mut end_hashes = 0usize;
                            while end_hashes < hashes && k < len && bytes[k] == b'#' {
                                end_hashes += 1;
                                k += 1;
                            }
                            if end_hashes == hashes {
                                j = k;
                                break;
                            }
                        }
                        if bytes[j] == b'\n' {
                            out.push('\n');
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
            }
            if bytes[i] == b'"' {
                i += 1;
                out.push(' ');
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        }
                        i += 1;
                    }
                }
                continue;
            }
            if bytes[i] == b'\'' {
                if i + 2 < len && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                    out.push(' ');
                    i += 3;
                    continue;
                }
                if i + 2 < len && bytes[i + 1] == b'\\' {
                    let mut j = i + 2;
                    while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' {
                        j += 1;
                    }
                    if j < len && bytes[j] == b'\'' {
                        out.push(' ');
                        i = j + 1;
                        continue;
                    }
                }
            }

            let ch = src[i..].chars().next().expect("valid utf-8 char");
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    /// Removes only the single item annotated with `#[cfg(test)]` (either `;`-terminated like
    /// `mod page_regression_tests;` or brace-delimited like `mod tests { ... }` / `fn foo() { ... }`),
    /// instead of truncating the rest of the file.
    fn strip_cfg_test_items(code: &str) -> String {
        let bytes = code.as_bytes();
        let len = bytes.len();
        let mut out = String::with_capacity(len);
        let mut i = 0;

        while i < len {
            if bytes[i] == b'#' && i + 1 < len && bytes[i + 1] == b'[' {
                let attr_start = i;
                let mut j = i + 2;
                let mut bracket_depth = 1usize;
                while j < len && bracket_depth > 0 {
                    match bytes[j] {
                        b'[' => bracket_depth += 1,
                        b']' => bracket_depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                let attr_compact: String = code[attr_start..j]
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                if attr_compact == "#[cfg(test)]" {
                    let mut k = j;
                    loop {
                        while k < len && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if k + 1 < len && bytes[k] == b'#' && bytes[k + 1] == b'[' {
                            k += 2;
                            let mut bd = 1usize;
                            while k < len && bd > 0 {
                                match bytes[k] {
                                    b'[' => bd += 1,
                                    b']' => bd -= 1,
                                    _ => {}
                                }
                                k += 1;
                            }
                            continue;
                        }
                        break;
                    }
                    let mut brace_depth = 0usize;
                    let mut saw_brace = false;
                    while k < len {
                        match bytes[k] {
                            b'{' => {
                                saw_brace = true;
                                brace_depth += 1;
                                k += 1;
                            }
                            b'}' if saw_brace => {
                                brace_depth -= 1;
                                k += 1;
                                if brace_depth == 0 {
                                    break;
                                }
                            }
                            b';' if !saw_brace => {
                                k += 1;
                                break;
                            }
                            _ => k += 1,
                        }
                    }
                    out.push('\n');
                    i = k;
                    continue;
                }
            }

            let ch = code[i..].chars().next().expect("valid utf-8 char");
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    fn count_ident_calls(code: &str, ident: &str) -> usize {
        let bytes = code.as_bytes();
        let needle = ident.as_bytes();
        let mut count = 0;
        let mut i = 0;
        while i + needle.len() <= bytes.len() {
            if &bytes[i..i + needle.len()] == needle {
                let prev_is_ident =
                    i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                let after = i + needle.len();
                let next_is_ident = after < bytes.len()
                    && (bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
                if !prev_is_ident && !next_is_ident {
                    let mut k = after;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b'(' {
                        count += 1;
                    }
                }
                i += needle.len();
            } else {
                i += 1;
            }
        }
        count
    }

    fn contains_bare_ident(code: &str, ident: &str) -> bool {
        let bytes = code.as_bytes();
        let needle = ident.as_bytes();
        let mut i = 0;
        while i + needle.len() <= bytes.len() {
            if &bytes[i..i + needle.len()] == needle {
                let prev_is_ident =
                    i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                let after = i + needle.len();
                let next_is_ident = after < bytes.len()
                    && (bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
                if !prev_is_ident && !next_is_ident {
                    return true;
                }
                i += needle.len();
            } else {
                i += 1;
            }
        }
        false
    }

    fn extract_fn_body<'a>(code: &'a str, fn_sig: &str) -> Option<&'a str> {
        let start = code.find(fn_sig)?;
        let rest = &code[start..];
        let open = rest.find('{')?;
        let bytes = rest.as_bytes();
        let mut depth = 0usize;
        for (idx, &b) in bytes.iter().enumerate().skip(open) {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&rest[open..=idx]);
                    }
                }
                _ => {}
            }
        }
        None
    }

    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");

    let mut bare_calls = Vec::new();
    let mut bare_mentions = Vec::new();
    let mut themed_calls = 0usize;
    let mut scanned_lib_rs_past_cfg_test = false;

    for path in ui_source_files(&src_root) {
        let rel = path
            .strip_prefix(&src_root)
            .expect("strip src root")
            .to_string_lossy()
            .into_owned();
        let raw = std::fs::read_to_string(path).expect("read ui source file");
        let code = strip_cfg_test_items(&strip_comments_and_strings(&raw));

        if rel == "lib.rs" && code.contains("pub fn run_window_app_with_args") {
            scanned_lib_rs_past_cfg_test = true;
        }

        let bare = count_ident_calls(&code, "text_input");
        if bare > 0 {
            bare_calls.push((rel.clone(), bare));
        }
        if rel != "widgets.rs" && contains_bare_ident(&code, "text_input") {
            bare_mentions.push(rel.clone());
        }

        let total_themed = count_ident_calls(&code, "themed_text_input");
        let defs_themed = usize::from(code.contains("pub fn themed_text_input("));
        themed_calls += total_themed.saturating_sub(defs_themed);

        if rel == "widgets.rs" {
            let fn_body = extract_fn_body(&code, "pub fn themed_text_input(")
                .expect("widgets::themed_text_input body must exist");
            assert!(
                fn_body.contains("text_input(")
                    && fn_body.contains(".color(p.ink)")
                    && fn_body.contains(".caret(p.input_caret(), p.input_selection())"),
                "widgets::themed_text_input body must call text_input(...).color(p.ink).caret(p.input_caret(), p.input_selection())"
            );
        }
    }

    assert!(
        scanned_lib_rs_past_cfg_test,
        "guard must continue scanning lib.rs production code past `#[cfg(test)] mod page_regression_tests;`"
    );
    assert_eq!(
        bare_calls,
        vec![("widgets.rs".to_string(), 1)],
        "bare rune::text_input( must only exist once inside widgets::themed_text_input; found: {bare_calls:?}"
    );
    assert!(
        bare_mentions.is_empty(),
        "no file outside widgets.rs may import or alias rune::text_input; found: {bare_mentions:?}"
    );
    assert!(
        themed_calls >= 7,
        "expected at least 7 themed_text_input call sites across meowoo-ui, found {themed_calls}"
    );
}

#[test]
fn no_translucent_accent_ink_breaking_wcag_aa_in_ui_crate() {
    fn find_translucent_accent_ink(rel: &str, src: &str) -> Vec<String> {
        let mut stripped = String::with_capacity(src.len());
        for raw_line in src.lines() {
            stripped.push_str(raw_line.split("//").next().unwrap_or(""));
            stripped.push('\n');
        }
        let compact: String = stripped.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains("accent_ink.alpha(") {
            let line_no = stripped
                .lines()
                .position(|l| l.contains("accent_ink"))
                .map_or(1, |idx| idx + 1);
            return vec![format!(
                "{rel}:{line_no}: use opaque `p.accent_ink` instead of `accent_ink.alpha(...)` to preserve WCAG 2.1 AA contrast"
            )];
        }
        Vec::new()
    }

    // Prove the guard catches both single-line and multiline PR #9 menubar regressions.
    for sample in [
        "text(\"⌘Q\").group_color(p.accent_ink.alpha(0.75))",
        "text(\"⌘Q\").group_color(\n    p.accent_ink\n        .alpha(0.75)\n)",
    ] {
        let past_mistake = find_translucent_accent_ink("menubar.rs", sample);
        assert_eq!(past_mistake.len(), 1, "{past_mistake:?}");
        assert!(past_mistake[0].contains("p.accent_ink"));
    }

    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");

    let mut violations = Vec::new();
    for path in ui_source_files(&src_root) {
        let rel = path
            .strip_prefix(&src_root)
            .expect("strip src root")
            .to_string_lossy()
            .into_owned();
        let raw = std::fs::read_to_string(&path).expect("read ui source file");
        let prod = raw.split("\n#[cfg(test)]").next().unwrap_or(&raw);
        violations.extend(find_translucent_accent_ink(&rel, prod));
    }

    assert!(
        violations.is_empty(),
        "translucent `accent_ink.alpha(...)` breaks WCAG 2.1 AA contrast on accented surfaces:\n{}",
        violations.join("\n")
    );
}

#[test]
fn no_fill_combined_with_dissolve_in_ui_crate() {
    fn is_ident_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }

    fn strip_comments_and_strings(src: &str) -> String {
        let bytes = src.as_bytes();
        let len = bytes.len();
        let mut out = String::with_capacity(len);
        let mut i = 0;
        while i < len {
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                let mut depth = 1usize;
                i += 2;
                while i < len && depth > 0 {
                    if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        }
                        i += 1;
                    }
                }
                continue;
            }
            if bytes[i] == b'r'
                && (i == 0
                    || !is_ident_byte(bytes[i - 1])
                    || (bytes[i - 1] == b'b' && (i == 1 || !is_ident_byte(bytes[i - 2]))))
            {
                let mut j = i + 1;
                while j < len && bytes[j] == b'#' {
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    let hashes = j - (i + 1);
                    i = j + 1;
                    while i < len {
                        if bytes[i] == b'"'
                            && i + hashes < len
                            && bytes[i + 1..=i + hashes].iter().all(|&b| b == b'#')
                        {
                            i += 1 + hashes;
                            break;
                        }
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        }
                        i += 1;
                    }
                    out.push(' ');
                    continue;
                }
            }
            if bytes[i] == b'"' {
                i += 1;
                while i < len && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else {
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        }
                        i += 1;
                    }
                }
                if i < len {
                    i += 1;
                }
                out.push(' ');
                continue;
            }
            if bytes[i] == b'\'' {
                if i + 3 < len && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                    i += 4;
                    out.push(' ');
                    continue;
                }
                if i + 2 < len
                    && bytes[i + 1] != b'\''
                    && bytes[i + 1] != b'\\'
                    && bytes[i + 2] == b'\''
                {
                    i += 3;
                    out.push(' ');
                    continue;
                }
            }
            out.push(bytes[i] as char);
            i += 1;
        }
        out
    }

    fn is_method_call(bytes: &[u8], dot_pos: usize, name: &str) -> bool {
        if bytes[dot_pos] != b'.'
            || (dot_pos > 0 && bytes[dot_pos - 1] == b'.')
            || (dot_pos + 1 < bytes.len() && bytes[dot_pos + 1] == b'.')
        {
            return false;
        }
        let mut i = dot_pos + 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        if &bytes[start..i] != name.as_bytes() {
            return false;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i < bytes.len() && bytes[i] == b'('
    }

    fn chain_has_own_fill(bytes: &[u8], dot_pos: usize) -> bool {
        let mut depth = 0usize;
        let mut i = dot_pos;
        while i > 0 {
            i -= 1;
            match bytes[i] {
                b')' | b'}' | b']' => depth += 1,
                b'(' | b'{' | b'[' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                b';' | b',' | b'=' if depth == 0 => break,
                b'.' if depth == 0 && is_method_call(bytes, i, "fill") => return true,
                _ => {}
            }
        }

        depth = 0;
        i = dot_pos + 1;
        while i < bytes.len() {
            match bytes[i] {
                b'(' | b'{' | b'[' => depth += 1,
                b')' | b'}' | b']' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                b';' | b',' if depth == 0 => break,
                b'.' if depth == 0 && is_method_call(bytes, i, "fill") => return true,
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn find_fill_dissolve_violations(src: &str) -> Vec<usize> {
        let cleaned = strip_comments_and_strings(src);
        let bytes = cleaned.as_bytes();
        let mut violations = Vec::new();
        for i in 0..bytes.len() {
            if bytes[i] == b'.'
                && is_method_call(bytes, i, "dissolve")
                && chain_has_own_fill(bytes, i)
            {
                let line = bytes[..i].iter().filter(|&&b| b == b'\n').count() + 1;
                violations.push(line);
            }
        }
        violations
    }

    assert_eq!(
        find_fill_dissolve_violations("col().fill(p.pop).border(1.0, p.line).dissolve().child(a);"),
        vec![1]
    );
    assert_eq!(
        find_fill_dissolve_violations("col().dissolve().fill(p.pop).child(a);"),
        vec![1]
    );
    let pre_fix_toast_card = r#"
        let mut body = col()
            .key("toast-card")
            .w(380.0)
            .padding(14.0)
            .gap(8.0)
            .radius(R_MD)
            .continuous_corners()
            .backdrop_blur(14.0)
            .fill(p.pop.alpha(if p.dark { 0.88 } else { 0.92 }))
            .border(1.0, p.line2)
            .shadow(10.0, 28.0, p.shadow_color(if p.dark { 0.55 } else { 0.20 }))
            .dissolve()
            .transition(Transition::offset(0.0, 14.0))
            .child(row().child(el().fill(dot_color)));
    "#;
    assert_eq!(find_fill_dissolve_violations(pre_fix_toast_card), vec![13]);
    let reversed_with_braces = r#"
        col()
            .dissolve()
            .shadow(10.0, 28.0, p.shadow_color(if p.dark { 0.55 } else { 0.20 }))
            .fill(p.pop.alpha(if p.dark { 0.88 } else { 0.92 }))
            .child(a);
    "#;
    assert_eq!(find_fill_dissolve_violations(reversed_with_braces), vec![3]);
    assert_eq!(
        find_fill_dissolve_violations(
            "col().fill(p.pop).on_press(|st: &mut UiState| { st.x = 1; }).dissolve();"
        ),
        vec![1]
    );
    assert_eq!(
        find_fill_dissolve_violations("el().dissolve().child(el().fill(p.pop)).fill(p.card);"),
        vec![1]
    );
    assert!(
        find_fill_dissolve_violations(
            "el().dissolve().child(el().fill(p.pop)).child(el().fill(p.card));"
        )
        .is_empty()
    );
    assert!(find_fill_dissolve_violations("el().child(el().fill(p.pop)).dissolve();").is_empty());
    assert!(
        find_fill_dissolve_violations(
            "col().fill(p.bg).child(el().dissolve().child(text(\"hi\")));"
        )
        .is_empty()
    );

    let ui_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");

    let mut offenders = Vec::new();
    for path in ui_source_files(&ui_src) {
        let src = std::fs::read_to_string(&path).expect("read ui source");
        for line in find_fill_dissolve_violations(&src) {
            offenders.push(format!("{}:{line}", path.display()));
        }
    }
    assert!(
        offenders.is_empty(),
        "combining `.fill(...)` with `.dissolve()` activates additive PlusLighter blending on the element's own fill and blows cards out to white:\n{}",
        offenders.join("\n")
    );
}
