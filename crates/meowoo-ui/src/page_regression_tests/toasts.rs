use super::*;

#[test]
fn toast_long_title_wraps_inside_card_at_960x640() {
    let mut app = AppState::demo_fixture(ThemePreference::Light, false);
    app.page = Page::Overview;
    // The pre-fix port-fallback toast: one long title, no summary.
    app.toast = Some(ToastNotice::new(
        ToastLevel::Info,
        "本地监听端口 7890 已被其他程序占用，Meowoo 本次临时使用端口 17890",
        None,
        None,
    ));
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(false, 2.0),
    );
    for i in 0..=30 {
        rt.frame(f64::from(i) / 60.0);
    }
    let ([cx, cy, cw, ch], _) = rt.presented("toast-card").expect("toast card");
    let ([tx, ty, tw, th], _) = rt.presented("toast-title").expect("toast title");
    assert!(
        tx >= cx && ty >= cy && tx + tw <= cx + cw - 13.0 && ty + th <= cy + ch - 13.0,
        "toast title [{tx}, {ty}, {tw}, {th}] must stay inside toast-card [{cx}, {cy}, {cw}, {ch}]"
    );
    assert!(th > 20.0, "long title must wrap onto a second line, h={th}");
}

#[test]
fn toast_card_hides_raw_diagnostic_until_expanded_copies_and_allows_retry() {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::default();
    app.page = Page::Proxies;
    let clip = rune::clipboard::memory();
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.use_clipboard(&clip);
    rt.frame(0.0);

    rt.update(|s, _| {
        s.subscriptions
            .source_edit
            .replace_text("http://127.0.0.1:19999/api/v1/subscribe?token=top-secret-42");
    });
    rt.frame(0.02);
    click_key(&mut rt, "pe-add-btn", 0.04);
    let UiCommand::PreviewSubscription { request_id, source } = cmd_rx.try_recv().unwrap() else {
        panic!("expected URL preview");
    };
    assert_eq!(source, rt.state.subscriptions.source_edit.text);

    let summary =
        "无法连接到订阅服务器（http://127.0.0.1:19999），目标地址拒绝连接，请检查链接或服务状态。";
    let detail = "target: http://127.0.0.1:19999\nkind: ConnectionRefused\nerror: error sending request: tcp connect error: Connection refused";
    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "下载订阅失败",
            Some(summary.into()),
            Some(detail.into()),
        )))
        .expect("send toast");
    ev_tx
        .send(BackendEvent::SubscriptionPreview {
            request_id,
            result: Err(summary.into()),
        })
        .expect("send import finished");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.08);

    assert!(rt.find("toast-card").is_some());
    assert!(rt.find("toast-summary").is_some());
    assert!(rt.find("toast-more").is_some());
    assert!(rt.find("toast-detail-box").is_none());
    assert!(rt.find("toast-detail-text").is_none());
    assert!(rt.find("toast-copy").is_none());
    assert!(rt.find("toast-collapse").is_none());
    assert_eq!(
        rt.state.subscriptions.import_error.as_deref(),
        Some(summary)
    );

    click_key(&mut rt, "toast-more", 0.12);
    assert!(rt.state.toast_details_open);
    assert!(rt.find("toast-more").is_none());
    assert!(rt.find("toast-detail-box").is_some());
    assert!(rt.find("toast-detail-text").is_some());
    assert!(rt.find("toast-copy").is_some());
    assert!(rt.find("toast-collapse").is_some());

    click_key(&mut rt, "toast-copy", 0.16);
    let copied = clip.text().expect("copied diagnostic detail");
    assert_eq!(copied.as_str(), detail);
    assert!(!copied.contains("top-secret-42"));

    click_key(&mut rt, "toast-collapse", 0.20);
    assert!(!rt.state.toast_details_open);
    assert!(rt.find("toast-detail-box").is_none());
    assert!(rt.find("toast-more").is_some());

    // Retry clicking "添加订阅" while toast is still visible works without dismissing toast first,
    // and a new failure resets expanded details back to collapsed.
    click_key(&mut rt, "toast-more", 0.24);
    assert!(rt.state.toast_details_open);
    click_key(&mut rt, "pe-add-btn", 0.28);
    let UiCommand::PreviewSubscription {
        request_id: retry,
        source: retry_source,
    } = cmd_rx.try_recv().unwrap()
    else {
        panic!("expected retry while toast visible");
    };
    assert_ne!(request_id, retry);
    assert_eq!(retry_source, source);
    let request_id = retry;
    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "下载订阅失败",
            Some(summary.into()),
            Some(detail.into()),
        )))
        .expect("send retry toast");
    ev_tx
        .send(BackendEvent::SubscriptionPreview {
            request_id,
            result: Err(summary.into()),
        })
        .expect("send retry finished");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.32);
    assert!(!rt.state.toast_details_open);
    assert!(rt.find("toast-detail-box").is_none());
    assert!(rt.find("toast-more").is_some());

    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Success,
            "已接管系统代理",
            Some("macOS 系统代理已切换至当前监听端口。".into()),
            None,
        )))
        .expect("send summary-only toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.36);
    assert!(rt.find("toast-summary").is_some());
    assert!(rt.find("toast-more").is_none());
    assert!(rt.find("toast-detail-box").is_none());

    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "操作失败",
            None,
            Some("raw diagnostic stack trace".into()),
        )))
        .expect("send detail-only toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.40);
    assert!(rt.find("toast-summary").is_none());
    assert!(rt.find("toast-more").is_some());
    assert!(rt.find("toast-detail-box").is_none());
    click_key(&mut rt, "toast-more", 0.44);
    assert!(rt.find("toast-detail-box").is_some());
    assert!(rt.find("toast-detail-text").is_some());
}

#[test]
fn toast_detail_expand_and_collapse_holds_bounds_and_emits_zero_plus_lighter_across_themes_and_materials()
 {
    use meowoo_model::WindowMaterial;
    use rune::render::{Blend, Instance, LayerSpec};

    let plus_lighter_marker = Instance::begin_layer(
        [0.0; 4],
        [0.0; 4],
        LayerSpec {
            blend: Blend::PlusLighter,
            ..Default::default()
        },
    );
    let kind_layer = plus_lighter_marker.params[1];
    let plus_lighter_flag = plus_lighter_marker.params[0];

    let assert_no_plus_lighter = |rt: &Runtime<UiState>, label: &str| {
        let count = rt
            .instances
            .iter()
            .filter(|inst| {
                (inst.params[1] - kind_layer).abs() < 0.01
                    && (inst.params[0] - plus_lighter_flag).abs() < 0.01
            })
            .count();
        assert_eq!(
            count, 0,
            "{label}: emitted {count} Blend::PlusLighter layer instances"
        );
    };

    let dt = 1.0 / 60.0;

    for (theme, dark, material) in [
        (ThemePreference::Dark, true, WindowMaterial::Solid),
        (ThemePreference::Light, false, WindowMaterial::Solid),
        (ThemePreference::Dark, true, WindowMaterial::Glass),
        (ThemePreference::Light, false, WindowMaterial::Glass),
    ] {
        let mut app = AppState::demo_fixture(theme, false);
        app.page = Page::Overview;
        app.settings.window_material = material;
        app.toast = None;
        let mut rt = Runtime::new(
            UiState::new(app, None),
            shell::view,
            (960.0, 640.0),
            Env::new(dark, 2.0),
        );
        rt.frame(0.0);
        rt.update(|s, _| {
            s.show_toast_with_detail(
                ToastLevel::Error,
                "下载订阅失败",
                Some("无法连接到订阅服务器，目标地址拒绝连接，请检查链接或服务状态。".into()),
                Some(
                    "target: https://sub.nebula.example\nkind: ConnectionRefused\nerror: tcp connect error: Connection refused (os error 61)"
                        .into(),
                ),
            );
        });
        for f in 0..40 {
            rt.frame(dt);
            assert_no_plus_lighter(&rt, &format!("{theme:?}/{material:?} enter frame {f}"));
        }

        let check_frame = |rt: &Runtime<UiState>, phase: &str, frame_idx: usize| {
            let label = format!("{theme:?}/{material:?} {phase} frame {frame_idx}");
            assert_no_plus_lighter(rt, &label);

            let ([cx, cy, cw, ch], _) = rt
                .presented("toast-card")
                .unwrap_or_else(|| panic!("{label}: toast-card must remain presented"));
            assert!(
                ((cy + ch) - 620.0).abs() <= 1.0,
                "{label}: toast-card bottom {} drifted from pinned 620.0 (rect=[{cx}, {cy}, {cw}, {ch}])",
                cy + ch
            );

            let assert_inside_card = |rect: [f32; 4], desc: &str| {
                let [x, y, w, h] = rect;
                assert!(
                    x >= cx - 0.5
                        && y >= cy - 0.5
                        && x + w <= cx + cw + 0.5
                        && y + h <= cy + ch + 0.5,
                    "{label}: {desc} rect [{x}, {y}, {w}, {h}] overflowed toast-card [{cx}, {cy}, {cw}, {ch}]"
                );
            };

            let mut detail_rects: Vec<([f32; 4], bool)> = Vec::new();
            let mut action_rects: Vec<([f32; 4], bool)> = Vec::new();
            for el in rt.elements() {
                let Some(key) = el.key.as_deref() else {
                    continue;
                };
                if !key.starts_with("toast-") || key == "toast-card" || key == "toast-card-body" {
                    continue;
                }
                assert_inside_card(el.rect, &format!("{key} (el.rect, exiting={})", el.exiting));
                if !el.exiting
                    && let Some((presented_rect, _)) = rt.presented(key)
                {
                    assert_inside_card(presented_rect, &format!("{key} (presented)"));
                }
                if key == "toast-detail-box" {
                    detail_rects.push((el.rect, el.exiting));
                } else if key == "toast-actions" {
                    action_rects.push((el.rect, el.exiting));
                }
            }

            if let Some((detail_rect, _)) = rt.presented("toast-detail-box") {
                detail_rects.push((detail_rect, false));
            }
            if let Some((actions_rect, _)) = rt.presented("toast-actions") {
                action_rects.push((actions_rect, false));
            }
            for &(detail_rect, detail_exiting) in &detail_rects {
                for &(actions_rect, actions_exiting) in &action_rects {
                    assert_eq!(
                        rect_intersection_area(detail_rect, actions_rect),
                        0.0,
                        "{label}: toast-detail-box (exiting={detail_exiting}) {detail_rect:?} overlapped toast-actions (exiting={actions_exiting}) {actions_rect:?}"
                    );
                }
            }

            if dark {
                let scale = 2.0f32;
                let card_px = [cx * scale, cy * scale, cw * scale, ch * scale];
                for inst in &rt.instances {
                    if inst.params[1] == 0.0
                        && inst.fill[3] >= 0.7
                        && (inst.rect[2] - card_px[2]).abs() <= 4.0
                        && (inst.rect[3] - card_px[3]).abs() <= 4.0
                        && (inst.rect[0] - card_px[0]).abs() <= 4.0
                        && (inst.rect[1] - card_px[1]).abs() <= 4.0
                    {
                        let luma =
                            0.2126 * inst.fill[0] + 0.7152 * inst.fill[1] + 0.0722 * inst.fill[2];
                        assert!(
                            luma < 0.35,
                            "{label}: dark toast-card fill luminance {luma:.3} blew out (rgba={:?})",
                            inst.fill
                        );
                    }
                }
            }
        };

        check_frame(&rt, "initial", 0);

        click_key(&mut rt, "toast-more", dt);
        assert!(rt.state.toast_details_open);
        check_frame(&rt, "expand", 0);
        for f in 1..40 {
            rt.frame(dt);
            check_frame(&rt, "expand", f);
        }
        assert!(rt.find("toast-detail-box").is_some());
        assert!(rt.find("toast-copy").is_some());
        assert!(rt.find("toast-collapse").is_some());

        click_key(&mut rt, "toast-collapse", dt);
        assert!(!rt.state.toast_details_open);
        check_frame(&rt, "collapse", 0);
        for f in 1..40 {
            rt.frame(dt);
            check_frame(&rt, "collapse", f);
        }
        assert!(rt.find("toast-detail-box").is_none());
        assert!(rt.find("toast-more").is_some());
        assert!(
            !rt.elements().iter().any(|el| el.exiting
                && matches!(
                    el.key.as_deref(),
                    Some("toast-detail-box" | "toast-copy" | "toast-collapse")
                )),
            "{theme:?}/{material:?}: collapsed toast must not leave exiting detail or action nodes"
        );

        click_key(&mut rt, "toast-more", dt);
        assert!(rt.state.toast_details_open);
        check_frame(&rt, "re-expand", 0);
        for f in 1..40 {
            rt.frame(dt);
            check_frame(&rt, "re-expand", f);
        }
        assert!(rt.find("toast-detail-box").is_some());

        rt.update(|s, _| {
            s.show_toast_with_detail(
                ToastLevel::Error,
                "切换核心失败",
                Some("新版本核心启动超时，已自动回退到上一可用版本。".into()),
                Some("stage: health-check\nreason: timeout after 5s".into()),
            );
        });
        assert!(!rt.state.toast_details_open);
        for f in 0..40 {
            rt.frame(dt);
            check_frame(&rt, "replace-expanded", f);
            assert!(
                !rt.elements()
                    .iter()
                    .any(|el| el.key.as_deref() == Some("toast-detail-box")),
                "{theme:?}/{material:?} replace-expanded frame {f}: toast-detail-box must not linger after toast replacement"
            );
        }
        assert!(rt.find("toast-more").is_some());

        rt.update(|s, _| {
            s.show_toast(ToastLevel::Success, "配置已保存", None);
        });
        for f in 0..40 {
            rt.frame(dt);
            check_frame(&rt, "replace-compact", f);
        }
        rt.update(|s, _| {
            s.app.toast = None;
            s.toast_details_open = false;
        });
        for f in 0..40 {
            rt.frame(dt);
            assert_no_plus_lighter(&rt, &format!("{theme:?}/{material:?} dismiss frame {f}"));
        }
    }

    let mut takeover_app = AppState::demo_fixture(ThemePreference::Light, false);
    takeover_app.sysproxy_takeover = None;
    let mut takeover_rt = Runtime::new(
        UiState::new(takeover_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(false, 2.0),
    );
    takeover_rt.frame(0.0);
    takeover_rt.update(|s, _| {
        s.app.sysproxy_takeover = Some(SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:7890".into(),
            our_port: 17890,
            kind: SystemProxyConflictKind::ActiveLocalProxy,
        });
    });
    for f in 0..40 {
        takeover_rt.frame(dt);
        assert_no_plus_lighter(
            &takeover_rt,
            &format!("sysproxy-takeover-card enter frame {f}"),
        );
    }
    takeover_rt.update(|s, _| {
        s.app.sysproxy_takeover = None;
    });
    for f in 0..40 {
        takeover_rt.frame(dt);
        assert_no_plus_lighter(
            &takeover_rt,
            &format!("sysproxy-takeover-card exit frame {f}"),
        );
    }

    let mut stats_app = AppState::demo_fixture(ThemePreference::Light, false);
    stats_app.page = Page::Stats;
    stats_app.stats.tab = StatsTab::Usage;
    let mut stats_rt = Runtime::new(
        UiState::new(stats_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(false, 2.0),
    );
    stats_rt.frame(0.0);
    stats_rt.update(|s, _| {
        s.open_stats_usage_modal();
    });
    for f in 0..40 {
        stats_rt.frame(dt);
        assert_no_plus_lighter(&stats_rt, &format!("stats-usage-modal enter frame {f}"));
    }
    stats_rt.update(|s, _| {
        s.stats_config_modal_open = false;
    });
    for f in 0..40 {
        stats_rt.frame(dt);
        assert_no_plus_lighter(&stats_rt, &format!("stats-usage-modal exit frame {f}"));
    }
}
