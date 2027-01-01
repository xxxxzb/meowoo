use super::*;

#[test]
fn privacy_view_never_mounts_underlying_page_drawer_or_notice() {
    for page in Page::ALL {
        let (mut rt, rx) = make_runtime(page);
        rt.update(|s, _| {
            s.app.settings.privacy_mode = true;
            s.connections.selected_id = Some("c2".into());
            s.app.exit_ip = Some("192.0.2.80".into());
            s.show_toast(
                ToastLevel::Info,
                "private.example",
                Some("my-private-node".into()),
            );
        });
        rt.frame(0.1);
        rt.frame(1.0);
        let texts = rt
            .elements()
            .into_iter()
            .filter(|el| !el.exiting)
            .filter_map(|el| el.text)
            .collect::<Vec<_>>()
            .join("");
        assert!(texts.contains("退出隐私模式"));
        assert!(!texts.contains("private") && !texts.contains("192.0.2.80"));
        assert!(rt.find("conn-drawer").is_none() && rt.find("window-stage").is_none());
        click_key(&mut rt, "privacy-end", 1.1);
        assert!(matches!(
            rx.try_recv(),
            Ok(UiCommand::SetPrivacyMode(false))
        ));
    }
}

#[test]
fn privacy_stays_masked_across_old_settings_and_failed_save_until_explicit_exit() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Settings);
    let old = rt.state.app.settings.clone();
    rt.wheel(640.0, 400.0, -2400.0);
    rt.frame(0.1);
    click_key(&mut rt, "set-privacy", 0.2);
    assert_eq!(rx.try_recv().unwrap(), UiCommand::SetPrivacyMode(true));
    tx.send(BackendEvent::Settings(Box::new(old))).unwrap();
    tx.send(BackendEvent::PrivacyMode {
        enabled: true,
        persisted: false,
    })
    .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.5);
    assert!(rt.find("window-stage").is_none());
    assert!(
        texts_under_key(&rt, "privacy-summary")
            .join("")
            .contains("截图前请检查菜单栏")
    );
    click_key(&mut rt, "privacy-end", 0.7);
    assert_eq!(rx.try_recv().unwrap(), UiCommand::SetPrivacyMode(false));
    rt.frame(1.1);
    assert!(rt.find("window-stage").is_some());
}
