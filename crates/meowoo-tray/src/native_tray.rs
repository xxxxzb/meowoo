//! Thin platform adapter owning the native macOS `NSStatusItem` (`tray-icon 0.27`) and its
//! unified left/right-click `muda` `NSMenu` on the AppKit main thread.

use meowoo_model::{AppState, OutboundMode, Port};

use crate::quick_actions::{TrayCopy, TraySelection};
use crate::tray_logic::{DisplayBounds, RawTrayRect, StatusBarPresentation};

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
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use meowoo_model::{AppState, OutboundMode};
    use objc2::MainThreadMarker;
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::NSScreen;
    use tray_icon::menu::{
        CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
    };
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    use super::NativeTrayEvent;
    use super::quick::{
        MENU_CHECK_EXIT_ID, MENU_COPY_ADDRESS_ID, MENU_COPY_TERMINAL_ID, QuickMenu,
    };
    use crate::quick_actions::{TrayCopy, TraySelection};
    use crate::tray_logic::{
        AppKitScreenFrame, DisplayBounds, ProxyMenuSyncAction, RawTrayRect, STATUS_ICON_SCALE,
        StatusBarPresentation, TrayAppUpdateItem, TrayMenuChecks, TrayProxyGroupsSnapshot,
        TrayStatusLine, TrayTunItem, display_bounds_from_appkit_screens, rasterize_status_bar_icon,
    };

    const TRAY_ID: &str = "app.meowoo.status-item";
    const MENU_STATUS_ID: &str = "meowoo.tray.status";
    const MENU_SYSPROXY_ID: &str = "meowoo.tray.sysproxy";
    const MENU_TUN_ID: &str = "meowoo.tray.tun";
    const MENU_MODE_RULE_ID: &str = "meowoo.tray.mode.rule";
    const MENU_MODE_GLOBAL_ID: &str = "meowoo.tray.mode.global";
    const MENU_MODE_DIRECT_ID: &str = "meowoo.tray.mode.direct";
    const MENU_PROXY_PREFIX: &str = "meowoo.tray.proxy.";
    const MENU_APP_UPDATE_ID: &str = "meowoo.tray.app_update";
    const MENU_OPEN_ID: &str = "meowoo.tray.open";
    const MENU_QUIT_ID: &str = "meowoo.tray.quit";

    type EventSink = Arc<dyn Fn(NativeTrayEvent) + Send + Sync>;

    static EVENT_SINK: OnceLock<Mutex<Option<EventSink>>> = OnceLock::new();
    static PROXY_MENU_ACTIONS: OnceLock<Mutex<HashMap<String, TraySelection>>> = OnceLock::new();
    static PROXY_MENU_GEN: AtomicU64 = AtomicU64::new(1);
    static HANDLERS_INSTALLED: OnceLock<()> = OnceLock::new();

    struct ProxyGroupHandle {
        submenu: Submenu,
        nodes: Vec<CheckMenuItem>,
    }

    struct NativeTray {
        tray: TrayIcon,
        status_item: MenuItem,
        quick: QuickMenu,
        sysproxy_item: CheckMenuItem,
        tun_item: CheckMenuItem,
        mode_rule_item: CheckMenuItem,
        mode_global_item: CheckMenuItem,
        mode_direct_item: CheckMenuItem,
        proxies_submenu: Submenu,
        proxy_group_handles: Vec<ProxyGroupHandle>,
        app_update_item: MenuItem,
        last_presentation: StatusBarPresentation,
        last_status_line: TrayStatusLine,
        last_checks: Option<TrayMenuChecks>,
        last_tun: Option<TrayTunItem>,
        last_mode: OutboundMode,
        last_proxy_groups: TrayProxyGroupsSnapshot,
        last_app_update: Option<TrayAppUpdateItem>,
    }

    thread_local! {
        static TRAY_SLOT: RefCell<Option<NativeTray>> = const { RefCell::new(None) };
    }

    fn sink_slot() -> &'static Mutex<Option<EventSink>> {
        EVENT_SINK.get_or_init(|| Mutex::new(None))
    }

    fn proxy_actions_slot() -> &'static Mutex<HashMap<String, TraySelection>> {
        PROXY_MENU_ACTIONS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn emit(event: NativeTrayEvent) {
        let sink = sink_slot().lock().ok().and_then(|guard| guard.clone());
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

            MenuEvent::set_event_handler(Some(Arc::new(|ev: MenuEvent| {
                let id = ev.id();
                if *id == MenuId::new(MENU_SYSPROXY_ID) {
                    emit(NativeTrayEvent::ToggleSystemProxy);
                } else if *id == MenuId::new(MENU_TUN_ID) {
                    emit(NativeTrayEvent::ToggleTun);
                } else if *id == MenuId::new(MENU_MODE_RULE_ID) {
                    emit(NativeTrayEvent::SetMode(OutboundMode::Rule));
                } else if *id == MenuId::new(MENU_MODE_GLOBAL_ID) {
                    emit(NativeTrayEvent::SetMode(OutboundMode::Global));
                } else if *id == MenuId::new(MENU_MODE_DIRECT_ID) {
                    emit(NativeTrayEvent::SetMode(OutboundMode::Direct));
                } else if *id == MenuId::new(MENU_CHECK_EXIT_ID) {
                    emit(NativeTrayEvent::RefreshExit);
                } else if *id == MenuId::new(MENU_COPY_ADDRESS_ID) {
                    emit(NativeTrayEvent::Copy(TrayCopy::Address));
                } else if *id == MenuId::new(MENU_COPY_TERMINAL_ID) {
                    emit(NativeTrayEvent::Copy(TrayCopy::Terminal));
                } else if *id == MenuId::new(MENU_APP_UPDATE_ID) {
                    emit(NativeTrayEvent::AppUpdateAction);
                } else if *id == MenuId::new(MENU_OPEN_ID) {
                    emit(NativeTrayEvent::OpenMain);
                } else if *id == MenuId::new(MENU_QUIT_ID) {
                    emit(NativeTrayEvent::Quit);
                } else if id.as_ref().starts_with(MENU_PROXY_PREFIX) {
                    let target = proxy_actions_slot()
                        .lock()
                        .ok()
                        .and_then(|map| map.get(id.as_ref()).cloned());
                    if let Some(target) = target {
                        emit(NativeTrayEvent::Select(target));
                    }
                } else if let Some(target) =
                    TRAY_SLOT.with(|slot| slot.try_borrow().ok()?.as_ref()?.quick.selection(id))
                {
                    emit(NativeTrayEvent::Select(target));
                }
            })));
        });
    }

    fn build_template_icon(presentation: &StatusBarPresentation) -> Option<Icon> {
        let bmp = rasterize_status_bar_icon(presentation);
        Icon::from_rgba_with_scale(bmp.rgba, bmp.width, bmp.height, STATUS_ICON_SCALE).ok()
    }

    fn rebuild_proxies_submenu(
        submenu: &Submenu,
        snapshot: &TrayProxyGroupsSnapshot,
    ) -> Vec<ProxyGroupHandle> {
        while submenu.remove_at(0).is_some() {}

        let mut action_map = HashMap::new();
        let mut handles = Vec::with_capacity(snapshot.groups.len());
        if snapshot.groups.is_empty() {
            let empty_item = MenuItem::new("暂无可用策略组", false, None);
            let _ = submenu.append(&empty_item);
        } else {
            let gen_id = PROXY_MENU_GEN.fetch_add(1, Ordering::Relaxed);
            let mut next_idx = 0usize;
            for group in &snapshot.groups {
                let group_sub = Submenu::new(&group.title, true);
                let mut node_handles = Vec::with_capacity(group.nodes.len());
                for node in &group.nodes {
                    let menu_id = format!("{MENU_PROXY_PREFIX}{gen_id}.{next_idx}");
                    next_idx += 1;
                    action_map.insert(
                        menu_id.clone(),
                        TraySelection::SelectProxy {
                            subscription_id: snapshot.subscription_id.clone(),
                            group: group.name.clone(),
                            node: node.name.clone(),
                        },
                    );
                    let item =
                        CheckMenuItem::with_id(menu_id, &node.label, true, node.selected, None);
                    let _ = group_sub.append(&item);
                    node_handles.push(item);
                }
                let _ = submenu.append(&group_sub);
                handles.push(ProxyGroupHandle {
                    submenu: group_sub,
                    nodes: node_handles,
                });
            }
        }

        if let Ok(mut guard) = proxy_actions_slot().lock() {
            *guard = action_map;
        }
        handles
    }

    fn update_proxies_submenu_in_place(
        handles: &[ProxyGroupHandle],
        prev: &TrayProxyGroupsSnapshot,
        next: &TrayProxyGroupsSnapshot,
        force_checks: bool,
    ) {
        debug_assert_eq!(handles.len(), next.groups.len());
        debug_assert_eq!(prev.groups.len(), next.groups.len());

        for ((handle, old_group), new_group) in handles.iter().zip(&prev.groups).zip(&next.groups) {
            if old_group.title != new_group.title {
                handle.submenu.set_text(&new_group.title);
            }
            debug_assert_eq!(handle.nodes.len(), new_group.nodes.len());
            for ((item, old_node), new_node) in handle
                .nodes
                .iter()
                .zip(&old_group.nodes)
                .zip(&new_group.nodes)
            {
                if old_node.label != new_node.label {
                    item.set_text(&new_node.label);
                }
                if force_checks || old_node.selected != new_node.selected {
                    item.set_checked(new_node.selected);
                }
            }
        }
    }

    pub fn install(
        initial_app: &AppState,
        on_event: impl Fn(NativeTrayEvent) + Send + Sync + 'static,
    ) {
        if let Ok(mut guard) = sink_slot().lock() {
            *guard = Some(Arc::new(on_event));
        }
        ensure_handlers_installed();

        TRAY_SLOT.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_some() {
                return;
            }

            let snapshot = crate::TrayMenuSnapshot::from_app(initial_app);
            let status_line = snapshot.status_line;
            let checks = snapshot.checks;
            let tun_meta = snapshot.tun;
            let proxy_groups = snapshot.groups;
            let app_update_meta = snapshot.update;

            let status_item = MenuItem::with_id(MENU_STATUS_ID, &status_line.title, false, None);
            let sep_top = PredefinedMenuItem::separator();
            let sysproxy_item = CheckMenuItem::with_id(
                MENU_SYSPROXY_ID,
                checks.proxy_title(),
                checks.proxy_enabled,
                checks.system_proxy,
                None,
            );
            let tun_item = CheckMenuItem::with_id(
                MENU_TUN_ID,
                &tun_meta.title,
                tun_meta.enabled,
                tun_meta.checked,
                None,
            );
            let sep_mid = PredefinedMenuItem::separator();

            let mode_rule_item = CheckMenuItem::with_id(
                MENU_MODE_RULE_ID,
                "规则模式 (Rule)",
                true,
                initial_app.mode == OutboundMode::Rule,
                None,
            );
            let mode_global_item = CheckMenuItem::with_id(
                MENU_MODE_GLOBAL_ID,
                "全局模式 (Global)",
                true,
                initial_app.mode == OutboundMode::Global,
                None,
            );
            let mode_direct_item = CheckMenuItem::with_id(
                MENU_MODE_DIRECT_ID,
                "直连模式 (Direct)",
                true,
                initial_app.mode == OutboundMode::Direct,
                None,
            );
            let mode_submenu = Submenu::new("出站模式", true);
            let _ =
                mode_submenu.append_items(&[&mode_rule_item, &mode_global_item, &mode_direct_item]);

            let proxies_submenu = Submenu::new("策略组", true);
            let proxy_group_handles = rebuild_proxies_submenu(&proxies_submenu, &proxy_groups);

            let sep_bottom = PredefinedMenuItem::separator();
            let app_update_item = MenuItem::with_id(
                MENU_APP_UPDATE_ID,
                &app_update_meta.title,
                app_update_meta.enabled,
                None,
            );
            let open_item = MenuItem::with_id(MENU_OPEN_ID, "打开 Meowoo", true, None);
            let quit_item = MenuItem::with_id(MENU_QUIT_ID, "退出 Meowoo", true, None);

            let menu = Menu::new();
            let _ = menu.append(&status_item);
            let quick = QuickMenu::install(&menu, snapshot.quick);
            let _ = menu.append_items(&[
                &sep_top,
                &sysproxy_item,
                &tun_item,
                &sep_mid,
                &mode_submenu,
                &proxies_submenu,
                &sep_bottom,
                &app_update_item,
                &open_item,
                &quit_item,
            ]);

            let presentation = StatusBarPresentation::from_app(initial_app);
            let Some(icon) = build_template_icon(&presentation) else {
                return;
            };

            let built = TrayIconBuilder::new()
                .with_id(TRAY_ID)
                .with_autosave_name(TRAY_ID)
                .with_tooltip("Meowoo")
                .with_icon_templated(icon)
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(true)
                .with_menu_on_right_click(true)
                .build();

            if let Ok(tray) = built {
                *slot = Some(NativeTray {
                    tray,
                    status_item,
                    quick,
                    sysproxy_item,
                    tun_item,
                    mode_rule_item,
                    mode_global_item,
                    mode_direct_item,
                    proxies_submenu,
                    proxy_group_handles,
                    app_update_item,
                    last_presentation: presentation,
                    last_status_line: status_line,
                    last_checks: Some(checks),
                    last_tun: Some(tun_meta),
                    last_mode: initial_app.mode,
                    last_proxy_groups: proxy_groups,
                    last_app_update: Some(app_update_meta),
                });
            }
        });
    }

    pub fn sync(
        menu: Option<crate::TrayMenuSnapshot>,
        presentation: &StatusBarPresentation,
        force_checks: bool,
    ) {
        // Drain Cocoa autoreleased objects (`NSImage` / `NSBitmapImageRep` created when the
        // formatted rate string changes) immediately on each GCD main-queue sync tick.
        autoreleasepool(|_| {
            TRAY_SLOT.with(|slot| {
                let mut slot = slot.borrow_mut();
                let Some(native) = slot.as_mut() else {
                    return;
                };

                if *presentation != native.last_presentation
                    && let Some(icon) = build_template_icon(presentation)
                    && native.tray.set_icon_templated(Some(icon)).is_ok()
                {
                    native.last_presentation = presentation.clone();
                }

                let Some(menu) = menu else {
                    return;
                };
                native.quick.sync(menu.quick, force_checks);
                let status_line = menu.status_line;
                if status_line != native.last_status_line {
                    native.status_item.set_text(&status_line.title);
                    native.last_status_line = status_line;
                }

                let checks = menu.checks;
                if force_checks || native.last_checks != Some(checks) {
                    native.sysproxy_item.set_text(checks.proxy_title());
                    native.sysproxy_item.set_checked(checks.system_proxy);
                    native.sysproxy_item.set_enabled(checks.proxy_enabled);
                    native.last_checks = Some(checks);
                }

                let tun_meta = menu.tun;
                if force_checks || native.last_tun.as_ref() != Some(&tun_meta) {
                    native.tun_item.set_text(&tun_meta.title);
                    native.tun_item.set_checked(tun_meta.checked);
                    native.tun_item.set_enabled(tun_meta.enabled);
                    native.last_tun = Some(tun_meta);
                }

                if force_checks || native.last_mode != menu.mode {
                    native
                        .mode_rule_item
                        .set_checked(menu.mode == OutboundMode::Rule);
                    native
                        .mode_global_item
                        .set_checked(menu.mode == OutboundMode::Global);
                    native
                        .mode_direct_item
                        .set_checked(menu.mode == OutboundMode::Direct);
                    native.last_mode = menu.mode;
                }

                let proxy_groups = menu.groups;
                match native
                    .last_proxy_groups
                    .diff_action(&proxy_groups, force_checks)
                {
                    ProxyMenuSyncAction::Noop => {}
                    ProxyMenuSyncAction::UpdateInPlace => {
                        update_proxies_submenu_in_place(
                            &native.proxy_group_handles,
                            &native.last_proxy_groups,
                            &proxy_groups,
                            force_checks,
                        );
                        native.last_proxy_groups = proxy_groups;
                    }
                    ProxyMenuSyncAction::Rebuild => {
                        native.proxy_group_handles =
                            rebuild_proxies_submenu(&native.proxies_submenu, &proxy_groups);
                        native.last_proxy_groups = proxy_groups;
                    }
                }

                let app_update_meta = menu.update;
                if native.last_app_update.as_ref() != Some(&app_update_meta) {
                    native.app_update_item.set_text(&app_update_meta.title);
                    native.app_update_item.set_enabled(app_update_meta.enabled);
                    native.last_app_update = Some(app_update_meta);
                }
            });
        });
    }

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

    pub fn teardown() {
        if let Ok(mut guard) = sink_slot().lock() {
            *guard = None;
        }
        if let Ok(mut guard) = proxy_actions_slot().lock() {
            guard.clear();
        }
        TRAY_SLOT.with(|slot| {
            // Dropping `TrayIcon` calls `NSStatusBar::removeStatusItem:` on the main thread.
            let _ = slot.borrow_mut().take();
        });
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use meowoo_model::AppState;

    use super::NativeTrayEvent;
    use crate::tray_logic::{DisplayBounds, StatusBarPresentation};

    pub fn install(
        _initial_app: &AppState,
        _on_event: impl Fn(NativeTrayEvent) + Send + Sync + 'static,
    ) {
    }

    pub fn sync(
        _menu: Option<crate::TrayMenuSnapshot>,
        _presentation: &StatusBarPresentation,
        _force_checks: bool,
    ) {
    }

    pub fn current_displays() -> Vec<DisplayBounds> {
        Vec::new()
    }

    pub fn teardown() {}
}

#[must_use]
pub fn copy_proxy(kind: TrayCopy, port: Port) -> bool {
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::NSPasteboard;
        use objc2_foundation::{NSString, ns_string};

        let text = NSString::from_str(&kind.text(port));
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        pasteboard.setString_forType(&text, ns_string!("public.utf8-plain-text"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (kind, port);
        false
    }
}

/// Registers the persistent system menu bar status item on the main thread.
pub fn install(initial_app: &AppState, on_event: impl Fn(NativeTrayEvent) + Send + Sync + 'static) {
    imp::install(initial_app, on_event);
}

/// Updates the status bar bitmap and extended menu items only when derived state changed.
pub fn sync(app: &AppState, presentation: &StatusBarPresentation, force_checks: bool) {
    imp::sync(
        Some(crate::TrayMenuSnapshot::from_app(app)),
        presentation,
        force_checks,
    );
}

pub fn sync_snapshot(
    menu: Option<crate::TrayMenuSnapshot>,
    presentation: &StatusBarPresentation,
    force_checks: bool,
) {
    imp::sync(menu, presentation, force_checks);
}

/// Queries live display bounds on the AppKit main thread (`NSScreen::screens`), returning an empty
/// list off the main thread or on non-macOS platforms so callers can fall back cleanly.
#[must_use]
pub fn current_displays() -> Vec<DisplayBounds> {
    imp::current_displays()
}

/// Removes the status item cleanly from `NSStatusBar` and drops event callbacks.
pub fn teardown() {
    imp::teardown();
}
