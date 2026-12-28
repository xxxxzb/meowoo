use super::*;

#[test]
fn every_page_has_dark_and_light_scenes() {
    let names: std::collections::BTreeSet<&str> =
        crate::SCENES.iter().map(|(name, _)| *name).collect();
    for page in Page::ALL {
        let dark_scene = page.scene_name();
        let light_scene = format!("{dark_scene}-light");
        assert!(
            names.contains(dark_scene),
            "Page::{page:?} is missing dark scene `{dark_scene}` in crates/meowoo-ui/src/lib.rs::SCENES"
        );
        assert!(
            names.contains(light_scene.as_str()),
            "Page::{page:?} is missing light scene `{light_scene}` in crates/meowoo-ui/src/lib.rs::SCENES"
        );
    }
}

fn extract_cli_scene_references(content: &str) -> Vec<String> {
    let mut scenes = Vec::new();
    let tokens: Vec<&str> = content.split_whitespace().collect();
    for pair in tokens.windows(2) {
        let flag = pair[0].trim_start_matches(['`', '(', '[', '"', '\'']);
        if flag != "--scene" {
            continue;
        }
        let raw = pair[1].trim_matches(['`', '\'', '"', ',', '.', ';', ')', ']']);
        if raw.is_empty()
            || raw == "SCENE"
            || raw.starts_with('<')
            || raw.starts_with('$')
            || raw.contains('*')
        {
            continue;
        }
        scenes.push(raw.to_owned());
    }
    scenes
}

#[test]
fn verify_meowoo_skill_scenes_exist_in_scenes_table() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root");
    let skill_dir = repo_root.join(".agents/skills/verify-meowoo");
    let known: std::collections::BTreeSet<&str> =
        crate::SCENES.iter().map(|(name, _)| *name).collect();

    let mut files = vec![skill_dir.join("SKILL.md")];
    for entry in std::fs::read_dir(skill_dir.join("features")).expect("read features dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("md") {
            files.push(path);
        }
    }

    let mut missing = Vec::new();
    for path in files {
        let content = std::fs::read_to_string(&path).expect("read skill doc");
        for scene in extract_cli_scene_references(&content) {
            if !known.contains(scene.as_str()) {
                missing.push(format!("{}: unknown --scene `{scene}`", path.display()));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "verify-meowoo references scenes missing from crates/meowoo-ui/src/lib.rs SCENES:\n{}",
        missing.join("\n")
    );
}

#[test]
fn scene_reference_checker_detects_unknown_scene() {
    let known: std::collections::BTreeSet<&str> =
        crate::SCENES.iter().map(|(name, _)| *name).collect();
    let extracted = extract_cli_scene_references(
        "in pure `--scene` headless mode run `--scene overview --scene definitely-missing-scene --scene <scene-name> --scene menubar*`",
    );
    assert_eq!(extracted, vec!["overview", "definitely-missing-scene"]);
    assert!(!known.contains("definitely-missing-scene"));
}

#[test]
fn scene_switches_restore_surface_theme_and_clear_transient_inputs() {
    let mut ui = UiState::new(AppState::default(), None);
    for &(name, setup) in crate::SCENES {
        ui.stats_config_modal_open = true;
        ui.subscriptions.source_edit.replace_text("stale");
        ui.connections.selected_id = Some("stale".into());
        ui.toast_details_open = true;
        let rev = ui.overview_data_rev();
        setup(&mut ui);

        let page = match name.split('-').next().unwrap() {
            "menubar" | "toast" => Page::Overview,
            "drawer" => Page::Connections,
            slug => Page::ALL
                .into_iter()
                .find(|p| p.scene_name() == slug)
                .unwrap(),
        };
        let light = name.ends_with("-light")
            || matches!(
                name,
                "overview-update-waiting"
                    | "overview-exit-failures"
                    | "toast-detail-light-glass"
                    | "proxies-empty-error"
                    | "settings-core-checking"
                    | "settings-core-upgrade-unknown-size"
                    | "settings-core-authorizing"
                    | "rules-toolbar-stress-busy"
            );
        assert_eq!(ui.app.page, page, "{name}");
        assert_eq!(ui.menubar_only, name.starts_with("menubar"), "{name}");
        assert_eq!(
            ui.app.settings.theme,
            if light {
                ThemePreference::Light
            } else {
                ThemePreference::Dark
            },
            "{name}"
        );
        assert_eq!(
            ui.app.capabilities.dns_cache_stats,
            name == "dns-caps",
            "{name}"
        );
        assert_eq!(
            ui.stats_config_modal_open,
            name == "stats-usage-modal",
            "{name}"
        );
        assert_eq!(
            ui.connections.selected_id.as_deref(),
            name.starts_with("drawer").then_some("c2"),
            "{name}"
        );
        assert_ne!(ui.subscriptions.source_edit.text, "stale", "{name}");
        assert!(!ui.toast_details_open, "{name}");
        assert_eq!(ui.overview_data_rev(), rev + 1, "{name}");
    }
}
