use super::*;

#[test]
fn toolbar_and_settings_theme_toggle_syncs_without_removed_preset_popover() {
    let (mut rt, cmd_rx) = make_runtime(Page::Overview);
    rt.on_key = Some(on_key);

    assert_eq!(rt.state.app.settings.theme, ThemePreference::Dark);
    assert!(rt.find("tb-theme").is_some());
    assert!(
        rt.find("tb-theme-preset").is_none(),
        "toolbar color-preset picker must be removed under unified theme"
    );
    assert!(rt.find("theme-popover").is_none());

    click_key(&mut rt, "tb-theme", 0.05);
    assert_eq!(rt.state.app.settings.theme, ThemePreference::Light);
    assert!(matches!(
        cmd_rx
            .try_recv()
            .expect("SetTheme dispatched for light toggle"),
        UiCommand::SetTheme(ThemePreference::Light)
    ));

    click_key(&mut rt, "nav-Settings", 0.10);
    assert!(rt.find("page-Settings").is_some());
    assert!(rt.find("theme-跟随系统").is_some());
    assert!(rt.find("theme-深色").is_some());
    assert!(rt.find("theme-浅色").is_some());
    for removed in [
        "set-color-theme-catppuccin",
        "set-color-theme-aurora-mist",
        "set-color-theme-cloud-iris",
        "set-color-theme-pastel-porcelain",
    ] {
        assert!(
            rt.find(removed).is_none(),
            "removed multi-theme preset card {removed} must stay absent"
        );
    }

    click_key(&mut rt, "theme-深色", 0.15);
    assert_eq!(rt.state.app.settings.theme, ThemePreference::Dark);
    assert!(matches!(
        cmd_rx
            .try_recv()
            .expect("SetTheme dispatched for dark mode"),
        UiCommand::SetTheme(ThemePreference::Dark)
    ));
}

#[test]
fn dual_mode_palettes_render_all_pages_and_menubar_without_overflow_or_panic() {
    let win_sizes = [(1280.0, 820.0), (960.0, 640.0)];

    for mode in [ThemePreference::Dark, ThemePreference::Light] {
        let is_dark = mode == ThemePreference::Dark;

        for (w, h) in win_sizes {
            let app = AppState::demo_fixture(mode, false);
            let mut rt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                (w, h),
                Env::new(is_dark, 2.0),
            );
            for (idx, page) in Page::ALL.into_iter().enumerate() {
                rt.update(|s, _| s.go(page));
                rt.frame(idx as f64 * 0.05);
                let page_key = format!("page-{page:?}");
                let ([px, _py, pw, _ph], _) = rt
                    .presented(&page_key)
                    .unwrap_or_else(|| panic!("{mode:?} {w}x{h} {page:?}: missing {page_key}"));
                assert!(
                    px + pw <= w + 0.5,
                    "{mode:?} {w}x{h} {page:?}: page right edge ({}) overflows window width ({w})",
                    px + pw
                );
            }
        }

        let mb_app = AppState::demo_fixture(mode, false);
        let mut mb_state = UiState::new(mb_app, None);
        mb_state.menubar_only = true;
        let mut mb_rt = Runtime::new(
            mb_state,
            shell::view,
            (340.0, 800.0),
            Env::new(is_dark, 2.0),
        );
        mb_rt.frame(0.0);
        let ([mx, _my, mw, mh], _) = mb_rt
            .presented("menubar-flyout")
            .unwrap_or_else(|| panic!("{mode:?}: missing menubar-flyout"));
        assert!(
            mx >= -0.5 && mx + mw <= 340.5 && mh > 300.0,
            "{mode:?}: menubar bounds [{mx}, {mw}, {mh}] invalid"
        );
    }
}

fn premul_matches(actual: [f32; 4], expected: [f32; 4]) -> bool {
    (0..4).all(|i| (actual[i] - expected[i]).abs() < 1e-3)
}

fn instance_inside_rect(inst_rect_px: [f32; 4], target_pt: [f32; 4], scale: f32) -> bool {
    let x = inst_rect_px[0] / scale;
    let y = inst_rect_px[1] / scale;
    let w = inst_rect_px[2] / scale;
    let h = inst_rect_px[3] / scale;
    if w <= 0.0 || h <= 0.0 {
        return false;
    }
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let pad = 2.0;
    cx >= target_pt[0] - pad
        && cx <= target_pt[0] + target_pt[2] + pad
        && cy >= target_pt[1] - pad
        && cy <= target_pt[1] + target_pt[3] + pad
}

#[test]
fn window_views_set_foreground_fallback_across_all_themes_and_modes() {
    fn probe_shell_view(s: &UiState, cx: &mut Cx<UiState>) -> El {
        let root = shell::view(s, cx);
        root.child(text("fg-probe").key("fg-probe"))
    }

    for (pref, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let expected = Palette::for_mode(dark).ink;

        for menubar_only in [false, true] {
            let app = AppState::demo_fixture(pref, false);
            let mut ui = UiState::new(app, None);
            ui.menubar_only = menubar_only;
            let mut rt = Runtime::new(ui, probe_shell_view, (1280.0, 820.0), Env::new(dark, 2.0));
            rt.frame(0.0);
            let probe = rt
                .elements()
                .into_iter()
                .find(|el| el.key.as_deref() == Some("fg-probe"))
                .expect("shell fg-probe element rendered");
            assert_eq!(
                probe.text_color,
                Some(expected),
                "shell::view (dark={dark}, menubar_only={menubar_only}) must set cx.foreground(p.ink)"
            );
        }
    }
}

#[test]
fn light_mode_inputs_render_themed_caret_and_selection_highlight_instances() {
    let scale = 2.0f32;
    let white_caret = Color::WHITE.premul(1.0);
    let default_white_sel = Color::WHITE.alpha(0.2).premul(1.0);

    let assert_input_caret_and_selection_painted =
        |rt: &mut Runtime<UiState>, key: &str, dark: bool, t_base: f64| {
            let p = Palette::for_mode(dark);
            let expected_caret = p.input_caret().premul(1.0);
            let expected_selection = p.input_selection().premul(1.0);

            click_key(rt, key, t_base);
            let (rect, _) = rt
                .presented(key)
                .unwrap_or_else(|| panic!("expected presented rect for '{key}'"));

            let has_themed_caret = rt.instances.iter().any(|inst| {
                inst.params[1] == 0.0
                    && instance_inside_rect(inst.rect, rect, scale)
                    && premul_matches(inst.fill, expected_caret)
                    && inst.rect[2] / scale <= 4.0
                    && inst.rect[3] / scale >= 8.0
            });
            assert!(
                has_themed_caret,
                "'{key}' (dark={dark}) must paint an accent-colored caret rect inside {rect:?}"
            );
            let has_white_caret = rt.instances.iter().any(|inst| {
                inst.params[1] == 0.0
                    && instance_inside_rect(inst.rect, rect, scale)
                    && premul_matches(inst.fill, white_caret)
                    && inst.rect[2] / scale <= 4.0
                    && inst.rect[3] / scale >= 8.0
            });
            assert!(
                !has_white_caret,
                "'{key}' (dark={dark}) must never paint default white caret"
            );

            rt.key(KeyEvent {
                key: Key::Command('a'),
                mods: Mods::default(),
            });
            rt.frame(t_base + 0.05);

            let has_themed_selection = rt.instances.iter().any(|inst| {
                inst.params[1] == 0.0
                    && instance_inside_rect(inst.rect, rect, scale)
                    && premul_matches(inst.fill, expected_selection)
                    && inst.rect[2] / scale >= 6.0
                    && inst.rect[3] / scale >= 8.0
            });
            assert!(
                has_themed_selection,
                "'{key}' (dark={dark}) Cmd+A must paint themed selection highlight inside {rect:?}"
            );
            let has_default_white_sel = rt.instances.iter().any(|inst| {
                inst.params[1] == 0.0
                    && instance_inside_rect(inst.rect, rect, scale)
                    && premul_matches(inst.fill, default_white_sel)
                    && inst.rect[2] / scale >= 6.0
            });
            assert!(
                !has_default_white_sel,
                "'{key}' (dark={dark}) must never fall back to WHITE@0.2 selection"
            );
        };

    for (pref, dark) in [
        (ThemePreference::Light, false),
        (ThemePreference::Dark, true),
    ] {
        let mut app = AppState::demo_fixture(pref, false);
        app.page = Page::Settings;
        let mut ui = UiState::new(app, None);
        ui.subscriptions.add_open = true;
        ui.subscriptions.name_edit.replace_text("星云机场");
        ui.subscriptions
            .source_edit
            .replace_text("https://sub.example.com/profile");
        let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(dark, scale));
        rt.frame(0.0);

        assert_input_caret_and_selection_painted(&mut rt, "sub-name-in", dark, 0.05);
        assert_input_caret_and_selection_painted(&mut rt, "sub-url-in", dark, 0.15);

        rt.wheel(640.0, 400.0, -340.0);
        rt.frame(0.25);
        assert_input_caret_and_selection_painted(&mut rt, "set-port-in", dark, 0.30);

        rt.update(|s, _| s.open_sysproxy_bypass_edit());
        rt.frame(0.40);
        assert_input_caret_and_selection_painted(&mut rt, "set-sysproxy-bypass-in", dark, 0.45);
    }

    {
        let mut app = AppState::demo_fixture(ThemePreference::Light, false);
        app.page = Page::Proxies;
        let mut ui = UiState::new(app, None);
        ui.proxy.search.replace_text("日本");
        let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(false, scale));
        rt.frame(0.0);
        assert_input_caret_and_selection_painted(&mut rt, "px-search", false, 0.05);
    }
    {
        let mut app = AppState::demo_fixture(ThemePreference::Light, false);
        app.page = Page::Proxies;
        app.proxies = ProxiesSnapshot::default();
        let mut ui = UiState::new(app, None);
        ui.subscriptions
            .source_edit
            .replace_text("https://sub.example.com/demo");
        let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(false, scale));
        rt.frame(0.0);
        assert_input_caret_and_selection_painted(&mut rt, "pe-url-in", false, 0.05);
    }
    {
        let mut app = AppState::demo_fixture(ThemePreference::Light, false);
        app.page = Page::Dns;
        let mut ui = UiState::new(app, None);
        ui.dns.query.replace_text("chatgpt.com");
        let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(false, scale));
        rt.frame(0.0);
        assert_input_caret_and_selection_painted(&mut rt, "dns-query-input", false, 0.05);
    }
    {
        let mut app = AppState::demo_fixture(ThemePreference::Light, false);
        app.page = Page::Rules;
        let mut ui = UiState::new(app, None);
        ui.rules.add_open = true;
        ui.rules
            .draft
            .replace_text("DOMAIN-SUFFIX,example.com,节点选择");
        let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(false, scale));
        rt.frame(0.0);
        assert_input_caret_and_selection_painted(&mut rt, "add-rule-input", false, 0.05);
    }
}

#[test]
fn window_material_selector_toggles_native_material_and_persists_settings() {
    use meowoo_model::WindowMaterial;

    let (mut rt, cmd_rx) = make_runtime(Page::Settings);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }

    assert_eq!(rt.state.app.settings.window_material, WindowMaterial::Solid);
    assert!(rt.presented("sidebar-panel").is_some());
    assert!(rt.presented("sidebar-material-veil").is_none());

    click_key(&mut rt, "mat-glass", 0.016);
    assert_eq!(rt.state.app.settings.window_material, WindowMaterial::Glass);
    assert!(matches!(
        cmd_rx
            .try_recv()
            .expect("SetWindowMaterial Glass dispatched"),
        UiCommand::SetWindowMaterial(WindowMaterial::Glass)
    ));
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("sidebar-material-veil").is_some());
    assert!(!rt.animating, "Glass switch must settle at rest");

    click_key(&mut rt, "mat-solid", 0.016);
    assert_eq!(rt.state.app.settings.window_material, WindowMaterial::Solid);
    assert!(matches!(
        cmd_rx
            .try_recv()
            .expect("SetWindowMaterial Solid dispatched"),
        UiCommand::SetWindowMaterial(WindowMaterial::Solid)
    ));
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("sidebar-material-veil").is_none());
    assert!(!rt.animating, "Solid switch must settle at rest");
}
