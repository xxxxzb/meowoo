//! Thin platform adapter owning the native macOS `NSStatusItem` (`tray-icon 0.27`) and its
//! unified left/right-click `muda` `NSMenu` on the AppKit main thread.

use meowoo_model::{AppState, OutboundMode, Port};

use crate::quick_actions::{TrayCopy, TraySelection};
use crate::tray_logic::{RawTrayRect, StatusBarPresentation, TrayMenuSnapshot};

#[cfg(target_os = "macos")]
mod quick;

/// Actions routed from the native macOS menu bar icon and extended `NSMenu` back into the app.
pub enum NativeTrayEvent {
    LeftClickDown(RawTrayRect),
    RightClickDown,
    ToggleSystemProxy,
    ToggleTun,
    SetMode(OutboundMode),
    Select(TraySelection),
    Copy(TrayCopy),
    RefreshExit,
    AppUpdateAction,
    OpenMain,
    Quit,
}

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::RefCell;
    use std::iter::zip;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use meowoo_model::OutboundMode::{Direct, Global, Rule};
    use objc2::MainThreadMarker;
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::NSScreen;
    use tray_icon::menu::{
        CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
    };
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    use super::quick::Choices;
    use super::{NativeTrayEvent, Port};
    use crate::{
        AppKitScreenFrame, DisplayBounds, ProxyMenuSyncAction, RawTrayRect, STATUS_ICON_SCALE,
        StatusBarPresentation, TrayChoiceMenu, TrayCopy, TrayMenuSnapshot, TrayProxyGroupsSnapshot,
        TraySelection, display_bounds_from_appkit_screens, rasterize_status_bar_icon,
    };

    const TRAY_ID: &str = "app.meowoo.status-item";
    const MENU_CHECK_EXIT_ID: &str = "meowoo.tray.check-exit";
    const MENU_COPY_ADDRESS_ID: &str = "meowoo.tray.copy-address";
    const MENU_COPY_TERMINAL_ID: &str = "meowoo.tray.copy-terminal";
    const MENU_SYSPROXY_ID: &str = "meowoo.tray.sysproxy";
    const MENU_TUN_ID: &str = "meowoo.tray.tun";
    const MENU_RULE_ID: &str = "meowoo.tray.mode.rule";
    const MENU_GLOBAL_ID: &str = "meowoo.tray.mode.global";
    const MENU_DIRECT_ID: &str = "meowoo.tray.mode.direct";
    const MENU_PROXY_PREFIX: &str = "meowoo.tray.proxy.";
    const MENU_APP_UPDATE_ID: &str = "meowoo.tray.app_update";
    const MENU_STATUS_ID: &str = "meowoo.tray.open-status";
    const MENU_OPEN_ID: &str = "meowoo.tray.open";
    const MENU_QUIT_ID: &str = "meowoo.tray.quit";

    type EventSink = Arc<dyn Fn(NativeTrayEvent) + Send + Sync>;

    static EVENT_SINK: Mutex<Option<EventSink>> = Mutex::new(None);
    static PROXY_MENU_GEN: AtomicU64 = AtomicU64::new(1);
    static HANDLERS_INSTALLED: OnceLock<()> = OnceLock::new();

    impl TrayMenuSnapshot {
        fn labels(&self) -> [(&'static str, &str, bool); 5] {
            let q = &self.quick;
            let copy = q.copy_port.is_some();
            [
                ("meowoo.tray.usage", &q.usage_line, false),
                (MENU_CHECK_EXIT_ID, &q.check_title, q.check_enabled),
                (MENU_COPY_ADDRESS_ID, "复制代理地址", copy),
                (MENU_COPY_TERMINAL_ID, "复制终端代理命令", copy),
                (MENU_APP_UPDATE_ID, &self.update.title, self.update.enabled),
            ]
        }

        fn mode_title(&self) -> &'static str {
            match self.mode {
                Rule => "模式　规则",
                Global => "模式　全局",
                Direct => "模式　直连",
            }
        }

        fn subscription_symbol(&self) -> &'static str {
            if self.quick.usage_alert {
                "exclamationmark.triangle"
            } else {
                "square.stack.3d.up"
            }
        }

        fn shortcut_visibility(&self) -> [bool; 2] {
            [&self.quick.favorites, &self.quick.recent].map(|m| !m.choices.is_empty())
        }

        // None means permanently enabled. Only dynamic items need enabled-state repairs.
        fn toggles(&self) -> [(&'static str, &str, Option<bool>, bool); 5] {
            let proxy = self.checks;
            let mode = |id, title, value| (id, title, None, self.mode == value);
            let tun = &self.tun;
            [
                (
                    MENU_SYSPROXY_ID,
                    proxy.proxy_title(),
                    Some(proxy.proxy_enabled),
                    proxy.system_proxy,
                ),
                (MENU_TUN_ID, &tun.title, Some(tun.enabled), tun.checked),
                mode(MENU_RULE_ID, "规则", Rule),
                mode(MENU_GLOBAL_ID, "全局", Global),
                mode(MENU_DIRECT_ID, "直连", Direct),
            ]
        }
    }

    struct NativeTray {
        tray: TrayIcon,
        menu: Menu,
        port: Submenu,
        status: MenuItem,
        mode: Submenu,
        labels: [MenuItem; 5],
        toggles: [CheckMenuItem; 5],
        quick: [Choices; 3],
        budget: MenuItem,
        proxies_submenu: Submenu,
        proxy_group_handles: Vec<Choices>,
        last_presentation: StatusBarPresentation,
        last: TrayMenuSnapshot,
    }

    thread_local! {
        static TRAY_SLOT: RefCell<Option<NativeTray>> = const { RefCell::new(None) };
    }

    fn replace_sink(next: Option<EventSink>) -> Option<EventSink> {
        let mut sink = EVENT_SINK.lock().ok()?;
        std::mem::replace(&mut *sink, next)
    }

    #[cfg(test)]
    #[test]
    fn replacing_event_sink_releases_captured_values_outside_the_lock() {
        struct Capture;
        impl Drop for Capture {
            fn drop(&mut self) {
                assert!(EVENT_SINK.try_lock().is_ok());
            }
        }
        let capture = Capture;
        let callback = move |_| {
            let _ = &capture;
        };
        assert!(replace_sink(Some(Arc::new(callback))).is_none());
        assert!(replace_sink(None).is_some());
    }

    fn emit(event: NativeTrayEvent) {
        let sink = EVENT_SINK.lock().ok().and_then(|guard| guard.clone());
        if let Some(sink) = sink {
            sink(event);
        }
    }

    fn ensure_handlers_installed() {
        HANDLERS_INSTALLED.get_or_init(|| {
            TrayIconEvent::set_event_handler(Some(|ev: TrayIconEvent| {
                if let TrayIconEvent::Click {
                    button,
                    button_state: MouseButtonState::Down,
                    rect,
                    ..
                } = ev
                {
                    match button {
                        MouseButton::Left => emit(NativeTrayEvent::LeftClickDown(RawTrayRect {
                            x: rect.position.x,
                            y: rect.position.y,
                            width: f64::from(rect.size.width),
                            height: f64::from(rect.size.height),
                        })),
                        MouseButton::Right => emit(NativeTrayEvent::RightClickDown),
                        MouseButton::Middle => {}
                    }
                }
            }));

            MenuEvent::set_event_handler(Some(Arc::new(|event: MenuEvent| {
                if let Some(action) = menu_event(event.id()) {
                    emit(action);
                }
            })));
        });
    }

    fn menu_event(id: &MenuId) -> Option<NativeTrayEvent> {
        use NativeTrayEvent::*;
        Some(match id.as_ref() {
            MENU_SYSPROXY_ID => ToggleSystemProxy,
            MENU_TUN_ID => ToggleTun,
            MENU_CHECK_EXIT_ID => RefreshExit,
            MENU_COPY_ADDRESS_ID => Copy(TrayCopy::Address),
            MENU_COPY_TERMINAL_ID => Copy(TrayCopy::Terminal),
            MENU_APP_UPDATE_ID => AppUpdateAction,
            MENU_STATUS_ID | MENU_OPEN_ID => OpenMain,
            MENU_QUIT_ID => Quit,
            MENU_RULE_ID => SetMode(Rule),
            MENU_GLOBAL_ID => SetMode(Global),
            MENU_DIRECT_ID => SetMode(Direct),
            key => Select(TRAY_SLOT.with(|slot| {
                let borrow = slot.try_borrow().ok()?;
                let native = borrow.as_ref()?;
                if key.starts_with(MENU_PROXY_PREFIX) {
                    proxy_selection(id, &native.last.groups, |i, j| {
                        Some(native.proxy_group_handles.get(i)?.items.get(j)?.id())
                    })
                } else {
                    zip(&native.quick, native.last.quick.menus())
                        .find_map(|(items, menu)| items.selection(id, menu))
                }
            })?),
        })
    }

    #[cfg(test)]
    #[test]
    fn snapshot_projects_menu_order_enabled_state_and_recovery_checks() {
        use meowoo_model::{AppState, Port, ThemePreference, UpdateRestore};
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.active_port = Some(Port::DEV_MIXED);
        app.exit_pending = true;
        let snapshot = TrayMenuSnapshot::from_app(&app);
        let [usage, check, address, terminal, update] = snapshot.labels();
        assert_eq!(snapshot.status_line.title, "端口　17890");
        assert_eq!(snapshot.mode_title(), "模式　规则");
        assert_eq!(
            (usage.1, usage.2),
            (snapshot.quick.usage_line.as_str(), false)
        );
        assert_eq!(check, (MENU_CHECK_EXIT_ID, "正在检测出口…", false));
        assert_eq!(address, (MENU_COPY_ADDRESS_ID, "复制代理地址", true));
        assert_eq!(terminal, (MENU_COPY_TERMINAL_ID, "复制终端代理命令", true));
        assert_eq!(
            update,
            (
                MENU_APP_UPDATE_ID,
                snapshot.update.title.as_str(),
                snapshot.update.enabled
            )
        );
        let [proxy, tun, ..] = snapshot.toggles();
        assert_eq!(
            proxy,
            (
                MENU_SYSPROXY_ID,
                "系统代理",
                Some(true),
                app.system_proxy.is_ours()
            )
        );
        assert_eq!(
            tun,
            (
                MENU_TUN_ID,
                snapshot.tun.title.as_str(),
                Some(snapshot.tun.enabled),
                snapshot.tun.checked
            )
        );
        app.update_restore = UpdateRestore::WaitingForPort;
        app.exit_pending = false;
        let restoring = TrayMenuSnapshot::from_app(&app);
        assert!(restoring.labels()[1..4].iter().all(|row| !row.2));
        assert!(matches!(
            menu_event(&MenuId::new(MENU_STATUS_ID)),
            Some(NativeTrayEvent::OpenMain)
        ));
        assert!(
            restoring.toggles()[..2]
                .iter()
                .all(|row| row.2 == Some(false))
        );
        assert_eq!(restoring.toggles()[0].1, "系统代理（恢复中）");
        assert_eq!(restoring.toggles()[1].1, "TUN 模式（恢复中）");
    }

    #[cfg(test)]
    #[test]
    fn node_menu_omits_unavailable_shortcuts_and_tracks_route_changes() {
        use meowoo_model::{AppState, ThemePreference};
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        let visible = |app: &AppState| TrayMenuSnapshot::from_app(app).shortcut_visibility();
        let key = app.settings.active_rule_scope_key().to_owned();
        let scope = app
            .settings
            .subscription_states
            .entry(key.clone())
            .or_default();
        scope.node_favorites = Some(vec!["missing".into()]);
        scope.node_recents = Some(vec!["香港 01".into()]);
        assert_eq!(visible(&app), [false, true]);
        app.settings
            .subscription_states
            .entry(key)
            .or_default()
            .node_favorites = Some(vec!["东京 01".into()]);
        assert_eq!(visible(&app), [true, true]);
        app.mode = Direct;
        assert_eq!(visible(&app), [false, false]);
        app.mode = Rule;
        assert_eq!(visible(&app), [true, true]);
    }

    #[cfg(test)]
    #[test]
    fn every_mode_and_quick_menu_keeps_its_action_position_during_restore() {
        use meowoo_model::{AppState, ThemePreference, UpdateRestore};
        let mut app = AppState::demo_fixture(ThemePreference::Light, false);
        app.update_restore = UpdateRestore::WaitingForPort;
        for current in [Rule, Global, Direct] {
            app.mode = current;
            let snapshot = TrayMenuSnapshot::from_app(&app);
            assert_eq!(snapshot.mode_title(), format!("模式　{}", current.label()));
            let rows = snapshot.toggles();
            for (row, (value, expected)) in zip(
                &rows[2..],
                [(Rule, "规则"), (Global, "全局"), (Direct, "直连")],
            ) {
                let &(id, title, enabled, checked) = row;
                assert_eq!(
                    (title, enabled, checked),
                    (expected, None, current == value)
                );
                assert!(
                    matches!(menu_event(&MenuId::new(id)), Some(NativeTrayEvent::SetMode(mode)) if mode == value)
                );
            }
            let quick = &snapshot.quick;
            assert_eq!(
                quick.menus(),
                [&quick.subscriptions, &quick.favorites, &quick.recent]
            );
        }
        use NativeTrayEvent::*;
        let event = |id: &str| menu_event(&MenuId::new(id));
        assert!(matches!(
            event("meowoo.tray.sysproxy"),
            Some(ToggleSystemProxy)
        ));
        assert!(matches!(event("meowoo.tray.tun"), Some(ToggleTun)));
        assert!(matches!(event("meowoo.tray.check-exit"), Some(RefreshExit)));
        assert!(matches!(
            event("meowoo.tray.app_update"),
            Some(AppUpdateAction)
        ));
        assert!(matches!(event("meowoo.tray.open"), Some(OpenMain)));
        assert!(matches!(event("meowoo.tray.quit"), Some(Quit)));
    }

    #[cfg(test)]
    #[test]
    fn menu_ids_dispatch_exact_actions_and_ignore_unknown_or_retired_items() {
        for (mode, id) in [Rule, Global, Direct].into_iter().zip([
            "meowoo.tray.mode.rule",
            "meowoo.tray.mode.global",
            "meowoo.tray.mode.direct",
        ]) {
            assert!(
                matches!(menu_event(&MenuId::new(id)), Some(NativeTrayEvent::SetMode(m)) if m == mode)
            );
        }
        assert!(matches!(
            menu_event(&MenuId::new("meowoo.tray.copy-terminal")),
            Some(NativeTrayEvent::Copy(TrayCopy::Terminal))
        ));
        assert!(matches!(
            menu_event(&MenuId::new("meowoo.tray.copy-address")),
            Some(NativeTrayEvent::Copy(TrayCopy::Address))
        ));
        for id in [
            "meowoo.tray.mode",
            "meowoo.tray.mode.RULE",
            "meowoo.tray.mode.unknown",
            "meowoo.tray.quit.extra",
            "meowoo.tray.proxy.0.0",
            "meowoo.tray.status",
        ] {
            assert!(menu_event(&MenuId::new(id)).is_none());
        }
    }

    fn proxy_selection<'a>(
        id: &MenuId,
        snapshot: &TrayProxyGroupsSnapshot,
        item_id: impl FnOnce(usize, usize) -> Option<&'a MenuId>,
    ) -> Option<TraySelection> {
        let mut index = id.as_ref().rsplit_once('.')?.1.parse::<usize>().ok()?;
        for (i, group) in snapshot.groups.iter().enumerate() {
            if let Some(node) = group.nodes.get(index) {
                // A stale generation can have the same index after switching subscriptions.
                return (item_id(i, index)? == id).then(|| TraySelection::SelectProxy {
                    subscription_id: snapshot.subscription_id.clone(),
                    group: group.name.clone(),
                    node: node.name.clone(),
                });
            }
            index -= group.nodes.len();
        }
        None
    }

    #[cfg(test)]
    #[test]
    fn proxy_selection_requires_the_current_generation_and_exact_flat_index() {
        use crate::{TrayProxyGroupItem, TrayProxyNodeItem};
        let group = |name: &str| TrayProxyGroupItem {
            name: name.into(),
            title: "策略组".into(),
            nodes: vec![TrayProxyNodeItem {
                name: "same".into(),
                label: "选项 1".into(),
                selected: true,
            }],
        };
        let snapshot = TrayProxyGroupsSnapshot {
            subscription_id: Some("new".into()),
            groups: vec![group("first"), group("second")],
        };
        let current = MenuId::new("meowoo.tray.proxy.8.1");
        let select = |id| {
            proxy_selection(&id, &snapshot, |i, j| {
                ((i, j) == (1, 0)).then_some(&current)
            })
        };
        assert_eq!(
            select(current.clone()),
            Some(TraySelection::SelectProxy {
                subscription_id: Some("new".into()),
                group: "second".into(),
                node: "same".into(),
            })
        );
        for suffix in [
            "7.1",
            "8.0",
            "8.01",
            "8.+1",
            "8.2",
            "8.notanindex",
            "8.18446744073709551616",
        ] {
            assert_eq!(
                select(MenuId::new(format!("{MENU_PROXY_PREFIX}{suffix}"))),
                None
            );
        }
    }

    fn set_symbol(menu: &Submenu, symbol: &str) {
        use objc2_app_kit::NSImage;
        use objc2_foundation::NSString;
        use tray_icon::menu::NativeIcon;
        let key = format!("{TRAY_ID}.{symbol}");
        let name = NSString::from_str(&key);
        if NSImage::imageNamed(&name).is_none()
            && let Some(image) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str(symbol),
                None,
            )
        {
            image.setName(Some(&name));
        }
        menu.set_native_icon(Some(NativeIcon::from_name(key)));
    }

    fn build_template_icon(presentation: &StatusBarPresentation) -> Option<Icon> {
        let bmp = rasterize_status_bar_icon(presentation);
        Icon::from_rgba_with_scale(bmp.rgba, bmp.width, bmp.height, STATUS_ICON_SCALE).ok()
    }

    fn rebuild_proxies_submenu(
        submenu: &Submenu,
        handles: &mut Vec<Choices>,
        snapshot: &TrayProxyGroupsSnapshot,
        quick: &[Choices; 3],
        check: &MenuItem,
    ) {
        for index in (0..submenu.items().len()).rev() {
            submenu.remove_at(index);
        }
        handles.clear();
        handles.reserve(snapshot.groups.len());
        let _ = submenu.append(check);
        let [_, favorites, recent] = quick;
        for shortcut in [favorites, recent] {
            if !shortcut.items.is_empty() {
                let _ = submenu.append(&shortcut.submenu);
            }
        }
        if snapshot.groups.is_empty() {
            return;
        }
        let _ = submenu.append(&PredefinedMenuItem::separator());
        let generation = PROXY_MENU_GEN.fetch_add(1, Ordering::Relaxed);
        let mut indices = 0usize..;
        for group in &snapshot.groups {
            let items = group.nodes.iter().zip(&mut indices).map(|(node, index)| {
                let id = format!("{MENU_PROXY_PREFIX}{generation}.{index}");
                CheckMenuItem::with_id(id, &node.label, true, node.selected, None)
            });
            let choices = Choices::new(Submenu::new(&group.title, true), items);
            if choices.items.len() != group.nodes.len() || submenu.append(&choices.submenu).is_err()
            {
                break;
            }
            handles.push(choices);
        }
    }

    /// Registers the persistent status item on the main thread.
    pub fn install_snapshot(
        snapshot: TrayMenuSnapshot,
        presentation: StatusBarPresentation,
        on_event: impl Fn(NativeTrayEvent) + Send + Sync + 'static,
    ) {
        ensure_handlers_installed();
        let installed = TRAY_SLOT.with_borrow_mut(|slot| {
            if slot.is_none() {
                *slot = NativeTray::build(snapshot, presentation);
            }
            slot.is_some()
        });
        if installed {
            drop(replace_sink(Some(Arc::new(on_event))));
        }
    }

    impl NativeTray {
        fn build(snapshot: TrayMenuSnapshot, presentation: StatusBarPresentation) -> Option<Self> {
            let icon = build_template_icon(&presentation)?;
            let labels = snapshot
                .labels()
                .map(|(id, title, enabled)| MenuItem::with_id(id, title, enabled, None));
            let [usage, check, address, terminal, update] = &labels;
            let toggles = snapshot.toggles().map(|(id, title, enabled, checked)| {
                CheckMenuItem::with_id(id, title, enabled.unwrap_or(true), checked, None)
            });
            let [proxy, tun, rule, global, direct] = &toggles;
            let quick = snapshot.quick.menus().map(TrayChoiceMenu::build);
            let [plans, ..] = &quick;
            let subscriptions = &plans.submenu;
            subscriptions.insert(usage, 0).ok()?;
            subscriptions
                .insert(&PredefinedMenuItem::separator(), 1)
                .ok()?;
            let title = snapshot.quick.budget.as_deref();
            let budget = MenuItem::new(title.unwrap_or_default(), false, None);
            if title.is_some() {
                subscriptions.insert(&budget, 1).ok()?;
            }
            let title = &snapshot.status_line.title;
            let port = Submenu::with_items(title, true, &[address, terminal]).ok()?;
            let status = MenuItem::with_id(MENU_STATUS_ID, title, true, None);
            let mode =
                Submenu::with_items(snapshot.mode_title(), true, &[rule, global, direct]).ok()?;
            let proxies_submenu = Submenu::new(&snapshot.quick.exit_line, true);
            let mut proxy_group_handles = Vec::new();
            rebuild_proxies_submenu(
                &proxies_submenu,
                &mut proxy_group_handles,
                &snapshot.groups,
                &quick,
                check,
            );
            set_symbol(&port, "arrow.left.arrow.right.circle");
            set_symbol(&proxies_submenu, "globe");
            set_symbol(subscriptions, snapshot.subscription_symbol());
            let [_, favorites, recent] = &quick;
            set_symbol(&favorites.submenu, "star");
            set_symbol(&recent.submenu, "clock");
            set_symbol(&mode, "arrow.triangle.branch");
            let menu = Menu::with_items(&[
                if snapshot.quick.copy_port.is_some() {
                    &port
                } else {
                    &status
                },
                &proxies_submenu,
                subscriptions,
                &mode,
                &PredefinedMenuItem::separator(),
                proxy,
                tun,
                &PredefinedMenuItem::separator(),
                &MenuItem::with_id(MENU_OPEN_ID, "打开 Meowoo", true, None),
                update,
                &PredefinedMenuItem::separator(),
                &MenuItem::with_id(MENU_QUIT_ID, "退出 Meowoo", true, None),
            ])
            .ok()?;
            let tray = TrayIconBuilder::new()
                .with_id(TRAY_ID)
                .with_autosave_name(TRAY_ID)
                .with_tooltip("Meowoo")
                .with_icon_templated(icon)
                .with_menu(Box::new(menu.clone()))
                .with_menu_on_left_click(true)
                .with_menu_on_right_click(true)
                .build()
                .ok()?;
            Some(Self {
                tray,
                menu,
                status,
                port,
                mode,
                labels,
                toggles,
                quick,
                budget,
                proxies_submenu,
                proxy_group_handles,
                last_presentation: presentation,
                last: snapshot,
            })
        }
    }

    pub fn sync(
        menu: Option<TrayMenuSnapshot>,
        presentation: &StatusBarPresentation,
        force_checks: bool,
    ) {
        // Drain Cocoa autoreleased objects (`NSImage` / `NSBitmapImageRep` created when the
        // formatted rate string changes) immediately on each GCD main-queue sync tick.
        autoreleasepool(|_| {
            TRAY_SLOT.with_borrow_mut(|slot| {
                let Some(native) = slot else {
                    return;
                };

                if *presentation != native.last_presentation
                    && let Some(icon) = build_template_icon(presentation)
                    && native.tray.set_icon_templated(Some(icon)).is_ok()
                {
                    native.last_presentation = presentation.clone();
                }

                if let Some(next) = menu {
                    native.sync_menu(next, force_checks);
                }
            });
        });
    }

    impl NativeTray {
        fn sync_menu(&mut self, mut next: TrayMenuSnapshot, force: bool) {
            use ProxyMenuSyncAction::*;
            let prev = &self.last;
            let listening = next.quick.copy_port.is_some();
            let changed = listening != prev.quick.copy_port.is_some();
            if changed || prev.status_line != next.status_line {
                let first: &dyn tray_icon::menu::IsMenuItem = if listening {
                    self.port.set_text(&next.status_line.title);
                    &self.port
                } else {
                    self.status.set_text(&next.status_line.title);
                    &self.status
                };
                if changed && self.menu.insert(first, 0).is_ok() {
                    self.menu.remove_at(1);
                }
            }
            if prev.mode != next.mode {
                self.mode.set_text(next.mode_title());
            }
            if prev.quick.exit_line != next.quick.exit_line {
                self.proxies_submenu.set_text(&next.quick.exit_line);
            }
            let labels = zip(prev.labels(), next.labels());
            for (item, ((_, old, was_enabled), (_, title, enabled))) in zip(&self.labels, labels) {
                if old != title {
                    item.set_text(title);
                }
                if was_enabled != enabled {
                    item.set_enabled(enabled);
                }
            }
            let toggles = zip(prev.toggles(), next.toggles());
            for (item, (old, new)) in zip(&self.toggles, toggles) {
                match new {
                    (_, title, Some(enabled), checked) if force || old != new => {
                        item.set_text(title);
                        item.set_checked(checked);
                        item.set_enabled(enabled);
                    }
                    (_, _, None, checked) if force || prev.mode != next.mode => {
                        item.set_checked(checked);
                    }
                    _ => {}
                }
            }
            let menus = zip(prev.quick.menus(), next.quick.menus());
            for (items, (old, new)) in zip(&mut self.quick, menus) {
                items.sync(old, new, force);
            }
            let [plans, ..] = &self.quick;
            let subscriptions = &plans.submenu;
            if prev.quick.usage_alert != next.quick.usage_alert {
                set_symbol(subscriptions, next.subscription_symbol());
            }
            if prev.quick.budget != next.quick.budget {
                if let Some(title) = &next.quick.budget {
                    self.budget.set_text(title);
                    if prev.quick.budget.is_none() && subscriptions.insert(&self.budget, 1).is_err()
                    {
                        next.quick.budget = None;
                    }
                } else {
                    // muda reports NotAChild when the budget is already absent.
                    let _ = subscriptions.remove(&self.budget);
                }
            }
            let [_, check, ..] = &self.labels;
            let (old, new) = (&prev.groups, &next.groups);
            let handles = &mut self.proxy_group_handles;
            let action = if handles.len() == old.groups.len()
                && prev.shortcut_visibility() == next.shortcut_visibility()
            {
                old.diff_action(new, force)
            } else {
                Rebuild
            };
            match action {
                Noop => {}
                UpdateInPlace => {
                    for (handle, (a, b)) in zip(handles, zip(&old.groups, &new.groups)) {
                        handle.update_title(&a.title, &b.title);
                        handle.update_items(&a.nodes, &b.nodes, force, false, |n| {
                            (&n.label, n.selected)
                        });
                    }
                }
                Rebuild => {
                    rebuild_proxies_submenu(&self.proxies_submenu, handles, new, &self.quick, check)
                }
            }
            self.last = next;
        }
    }

    /// Queries live AppKit display bounds, returning an empty list off the main thread.
    #[must_use]
    pub fn current_displays() -> Vec<DisplayBounds> {
        let Some(mtm) = MainThreadMarker::new() else {
            return Vec::new();
        };
        let frames: Vec<AppKitScreenFrame> = NSScreen::screens(mtm)
            .iter()
            .map(|screen| {
                let frame = screen.frame();
                AppKitScreenFrame {
                    x: frame.origin.x,
                    y: frame.origin.y,
                    width: frame.size.width,
                    height: frame.size.height,
                    scale: screen.backingScaleFactor(),
                }
            })
            .collect();
        display_bounds_from_appkit_screens(&frames)
    }

    #[must_use]
    pub fn copy_proxy(kind: TrayCopy, port: Port) -> bool {
        use objc2_app_kit::NSPasteboard;
        use objc2_foundation::{NSString, ns_string};

        let text = NSString::from_str(&kind.text(port));
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        pasteboard.setString_forType(&text, ns_string!("public.utf8-plain-text"))
    }

    /// Removes the status item and drops event callbacks.
    pub fn teardown() {
        let sink = replace_sink(None);
        drop(TRAY_SLOT.take());
        drop(sink);
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::{NativeTrayEvent, Port, StatusBarPresentation, TrayCopy, TrayMenuSnapshot};
    use crate::DisplayBounds;

    pub fn install_snapshot(
        _snapshot: TrayMenuSnapshot,
        _presentation: StatusBarPresentation,
        _on_event: impl Fn(NativeTrayEvent) + Send + Sync + 'static,
    ) {
    }

    pub fn sync(_: Option<TrayMenuSnapshot>, _: &StatusBarPresentation, _: bool) {}

    #[must_use]
    pub fn current_displays() -> Vec<DisplayBounds> {
        Vec::new()
    }

    #[must_use]
    pub fn copy_proxy(_: TrayCopy, _: Port) -> bool {
        false
    }

    pub fn teardown() {}
}

pub use imp::{copy_proxy, current_displays, install_snapshot, sync as sync_snapshot, teardown};

pub fn install(app: &AppState, on_event: impl Fn(NativeTrayEvent) + Send + Sync + 'static) {
    install_snapshot(
        TrayMenuSnapshot::from_app(app),
        StatusBarPresentation::from_app(app),
        on_event,
    );
}

/// Updates the status bar bitmap and extended menu items only when derived state changed.
pub fn sync(app: &AppState, presentation: &StatusBarPresentation, force_checks: bool) {
    imp::sync(
        Some(TrayMenuSnapshot::from_app(app)),
        presentation,
        force_checks,
    );
}
