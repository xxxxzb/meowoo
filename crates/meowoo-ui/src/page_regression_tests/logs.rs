use super::*;

#[test]
fn search_clear_preserves_other_filters_and_returns_focus_for_typing() {
    let (mut rt, _rx) = make_runtime(Page::Logs);
    click_key(&mut rt, "lv-wrn", 0.05);
    click_key(&mut rt, "log-pause", 0.1);
    assert!(rt.find("log-search-clear").is_none());
    click_key(&mut rt, "log-search", 0.2);
    replace_focused_input_via_keyboard(&mut rt, "12:27:47", 0.3);
    assert!(rt.find("log-7").is_some());
    click_key(&mut rt, "log-search-clear", 0.5);
    assert!(rt.find("log-search-clear").is_none());
    assert!(rt.state.logs.search.text.is_empty());
    assert_eq!(rt.state.logs.level, Some(LogLevel::Warning));
    assert!(rt.state.logs.frozen.is_some() && rt.find("log-6").is_none());
    replace_focused_input_via_keyboard(&mut rt, "测试", 0.7);
    assert_eq!(rt.state.logs.search.text, "测试");
    assert!(rt.find("log-empty-state").is_some());
}

#[test]
fn log_copy_omits_inline_credentials_and_matches_the_preview() {
    let (mut rt, _rx) = make_runtime(Page::Logs);
    let clip = rune::clipboard::memory();
    rt.use_clipboard(&clip);
    for (i, message) in [
        "连接失败 user:demo-value@node.test",
        "连接失败 ops@example.test:demo-value@node.test",
        "连接失败 user:demo value@node.test",
        "连接失败 `uuid` = demo-value",
        "连接失败 UUID = demo-value",
        r#"连接失败 {"private_key":"demo-value"}"#,
        "连接失败 auth-str: demo-value /config",
        "连接失败 12:27:47 host:443",
        "连接失败 12:27:47 host:443 联系人 ops@example.test",
        "连接失败 12:27:47 host:443 联系人: ops@example.test",
        "连接失败 host:443 via @backup",
        "连接失败 gateway:443 via @backup",
        "连接失败 12:27:47 host:443 @ Tokyo",
        "连接失败 [::1]:443 via @backup",
        "12:27:47 host:443 连接失败 user:demo value@node.test",
        "12:27:47 host:443 连接失败 user:123 value@node.test",
        "12:27:47 host:443 连接失败 user:123 value:2@node.test",
        "12:27:47 host:443 连接失败 user:123 email test@node.test",
        "12:27:47 host:443 连接失败 alice.smith:1234 demo@node.test",
        "12:27:47 host:443 连接失败 proxy.example:443 demo@node.test",
        "12:27:47 host:443 连接失败 user:123\tvalue 2@node.test",
        "12:27:47 host:443 连接失败 ops@example.test:123 value@node.test",
        "12:27:47 host:443 连接失败 user:demo-value@node.test via @backup",
    ]
    .into_iter()
    .enumerate()
    {
        let t = i as f64 * 2.0;
        rt.update(|s, _| {
            s.app.logs.clear();
            s.app.logs.push_back(meowoo_model::LogEntry {
                id: i as u64,
                message: message.into(),
                ..Default::default()
            });
        });
        rt.frame(t + 0.1);
        click_key(&mut rt, &format!("log-{i}"), t + 0.5);
        rt.frame(t + 1.0);
        click_key(&mut rt, "log-copy", t + 1.1);
        let copied = clip.text().unwrap();
        assert_eq!(
            rt.state.app.toast,
            Some(ToastNotice::new(
                ToastLevel::Success,
                "已复制脱敏日志",
                None,
                None
            ))
        );
        let expected = if message.starts_with("12:27:47") {
            "12:27:47 host:443 连接失败 [已隐藏后续敏感内容]"
        } else if message.contains("demo") {
            "连接失败 [已隐藏后续敏感内容]"
        } else {
            message
        };
        assert_eq!(copied.as_str(), expected, "{message}");
        assert_eq!(
            texts_under_key(&rt, "log-preview"),
            [format!("复制预览 · {expected}")]
        );
    }
}

#[test]
fn logs_search_matches_timestamp_and_respects_severity() {
    let (mut rt, _rx) = make_runtime(Page::Logs);
    click_key(&mut rt, "log-search", 0.05);
    replace_focused_input_via_keyboard(&mut rt, "12:27:47", 0.1);
    assert!(rt.find("log-6").is_some());
    assert!(rt.find("log-7").is_some());
    assert!(rt.find("log-5").is_none());
    click_key(&mut rt, "lv-err", 0.15);
    assert!(rt.find("log-6").is_none());
    assert!(rt.find("log-7").is_some());
}

#[test]
fn logs_page_filters_by_level_and_pauses_stream() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Logs);

    assert!(rt.find("page-Logs").is_some());
    assert!(rt.find("log-1").is_some());
    assert!(rt.state.logs.frozen.is_none());

    click_key(&mut rt, "lv-err", 0.05);
    assert_eq!(rt.state.logs.level, Some(LogLevel::Error));

    click_key(&mut rt, "lv-all", 0.10);
    assert_eq!(rt.state.logs.level, None);

    click_key(&mut rt, "log-pause", 0.15);
    assert!(rt.state.logs.frozen.is_some());
}

#[test]
fn logs_empty_vs_filtered_no_match_and_clear_filter() {
    let mut empty_app = AppState::default();
    empty_app.page = Page::Logs;
    let mut empty_rt = Runtime::new(
        UiState::new(empty_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    empty_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&empty_rt, "log-count-summary"),
        vec!["显示 0 条 · 最新在上"]
    );
    assert!(empty_rt.find("log-empty-state").is_some());
    assert!(empty_rt.find("log-clear-filter").is_none());
    assert_eq!(
        texts_under_key(&empty_rt, "log-empty-state"),
        vec!["暂无日志输出"]
    );

    let (mut rt, _cmd_rx) = make_runtime(Page::Logs);
    let total = rt.state.app.logs.len();
    assert!(total > 0);
    let default_info_count = rt
        .state
        .app
        .logs
        .iter()
        .filter(|e| e.level >= LogLevel::Info)
        .count();
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("匹配 {default_info_count} / {total} 条 · 最新在上")]
    );

    click_key(&mut rt, "lv-all", 0.02);
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("显示 {total} 条 · 最新在上")]
    );

    rt.update(|s, _| {
        s.logs.search.replace_text("no-such-log");
    });
    rt.frame(0.05);
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("匹配 0 / {total} 条 · 最新在上")]
    );
    let search_texts = texts_under_key(&rt, "log-empty-state");
    assert!(!search_texts.iter().any(|t| t == "暂无日志输出"));
    assert!(
        search_texts
            .iter()
            .any(|t| t == "没有符合 「no-such-log」 的日志"),
        "expected log search no-match headline, got: {search_texts:?}"
    );

    click_key(&mut rt, "log-clear-filter", 0.10);
    assert!(rt.state.logs.level.is_none());
    assert!(rt.state.logs.search.text.is_empty());
    assert!(rt.find("log-empty-state").is_none());
    assert!(rt.find("log-1").is_some());
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("显示 {total} 条 · 最新在上")]
    );

    rt.update(|s, _| {
        s.app.logs.retain(|entry| entry.level == LogLevel::Info);
    });
    rt.frame(0.15);
    let info_total = rt.state.app.logs.len();
    assert!(info_total > 0);

    click_key(&mut rt, "lv-err", 0.20);
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("匹配 0 / {info_total} 条 · 最新在上")]
    );
    let level_texts = texts_under_key(&rt, "log-empty-state");
    assert!(!level_texts.iter().any(|t| t == "暂无日志输出"));
    assert!(
        level_texts.iter().any(|t| t == "没有符合 错误 的日志"),
        "expected level no-match headline, got: {level_texts:?}"
    );
    assert!(
        level_texts
            .iter()
            .any(|t| t == &format!("当前共有 {info_total} 条日志")),
        "expected info total subtitle, got: {level_texts:?}"
    );

    click_key(&mut rt, "log-clear-filter", 0.25);
    assert!(rt.state.logs.level.is_none());
    assert!(rt.find("log-empty-state").is_none());
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("显示 {info_total} 条 · 最新在上")]
    );
}

#[test]
fn pause_keeps_new_logs_and_redacted_preview_hides_sensitive_suffix() {
    let (mut rt, _rx) = make_runtime(Page::Logs);
    rt.update(|s,_| {
        s.app.logs.clear();
        s.app.apply_event(BackendEvent::LogsBatch((1..=155).map(|id| meowoo_model::LogEntry{
            id,level:LogLevel::Info,message:"connect https://user:pass@example.test/key?token=secret path /private/name/file".into(),..Default::default()
        }).collect()));
    });
    rt.frame(0.1);
    assert!(rt.find("log-load-more").is_some());
    assert!(
        texts_under_key(&rt, "log-count-summary")
            .join("")
            .contains("150 / 155")
    );
    click_key(&mut rt, "log-155", 0.2);
    let preview = texts_under_key(&rt, "log-preview").join("");
    assert!(preview.contains("connect"));
    assert!(!preview.contains("pass") && !preview.contains("secret") && !preview.contains("name"));
    click_key(&mut rt, "log-pause", 0.3);
    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::LogsBatch(vec![meowoo_model::LogEntry {
                id: 156,
                level: LogLevel::Info,
                message: "arrived".into(),
                ..Default::default()
            }]))
    });
    rt.frame(0.4);
    assert!(rt.find("log-156").is_none());
    click_key(&mut rt, "log-pause", 0.5);
    assert!(rt.find("log-156").is_some());
}

#[test]
fn frozen_logs_page_after_both_filters_and_keep_expanded_row() {
    let (mut rt, _rx) = make_runtime(Page::Logs);
    rt.update(|s, _| {
        s.logs.limit = 1;
        s.logs.level = Some(LogLevel::Warning);
        s.logs.search.replace_text("  api  ");
        s.app.logs = [
            (41, LogLevel::Info, "api"),
            (42, LogLevel::Warning, "Api"),
            (43, LogLevel::Error, "dns"),
            (44, LogLevel::Error, "API"),
        ]
        .into_iter()
        .map(|(id, level, module)| meowoo_model::LogEntry {
            id,
            level,
            module: module.into(),
            message: format!("entry {id}"),
            ..Default::default()
        })
        .collect();
    });
    rt.frame(0.1);
    click_key(&mut rt, "log-pause", 0.5);
    rt.update(|s, _| s.app.logs.clear());
    rt.frame(0.8);
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        ["已显示 1 / 2 条 · 缓存 4 条"]
    );
    assert!(rt.find("log-44").is_none());
    click_key(&mut rt, "log-42", 0.9);
    rt.frame(1.5);
    click_key(&mut rt, "log-load-more", 1.6);
    assert_eq!(texts_under_key(&rt, "log-preview"), ["复制预览 · entry 42"]);
    assert!(rt.find("log-44").is_some());
    assert!(rt.find("log-load-more").is_none());
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        ["匹配 2 / 4 条 · 最新在上"]
    );
}

#[test]
fn severity_only_and_trimmed_search_share_counts_paging_and_order() {
    let (mut rt, _rx) = make_runtime(Page::Logs);
    rt.update(|s, _| {
        s.app.logs.clear();
        let batch = (1..=360).map(|id| meowoo_model::LogEntry {
            id,
            level: if id % 2 == 0 {
                LogLevel::Warning
            } else {
                LogLevel::Debug
            },
            module: "Lookup".into(),
            ..Default::default()
        });
        s.app.apply_event(BackendEvent::LogsBatch(batch.collect()));
        s.logs.level = Some(LogLevel::Info);
    });
    for (i, query) in ["", "  ", "  LoOkUp  ", "　"].into_iter().enumerate() {
        rt.update(|s, _| s.logs.search.replace_text(query));
        rt.frame((i + 1) as f64 * 0.1);
        assert_eq!(
            texts_under_key(&rt, "log-count-summary"),
            ["已显示 150 / 180 条 · 缓存 360 条"]
        );
        for (id, shown) in [(360, true), (359, false), (62, true), (60, false)] {
            assert_eq!(rt.find(&format!("log-{id}")).is_some(), shown);
        }
    }
}
