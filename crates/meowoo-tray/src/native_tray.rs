//! Thin platform adapter owning the native macOS `NSStatusItem` (`tray-icon 0.27`) and its
//! right-click `muda` context menu on the AppKit main thread.

use meowoo_model::AppState;

use crate::tray_logic::{DisplayBounds, RawTrayRect};

/// Actions routed from the native macOS menu bar icon and context menu back into the UI loop.
pub enum NativeTrayEvent {
    LeftClickDown(RawTrayRect),
    RightClickDown,
    ToggleSystemProxy,
    ToggleTun,
    AppUpdateAction,
    OpenMain,
    Quit,
}

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex, OnceLock};

    use meowoo_model::AppState;
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSScreen;
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    use super::NativeTrayEvent;
    use crate::tray_logic::{
        AppKitScreenFrame, DisplayBounds, RawTrayRect, STATUS_ICON_SCALE, StatusBarPresentation,
        TrayAppUpdateItem, TrayMenuChecks, TrayTunItem, display_bounds_from_appkit_screens,
        rasterize_status_bar_icon,
    };

    const TRAY_ID: &str = "app.meowoo.status-item";
    const MENU_SYSPROXY_ID: &str = "meowoo.tray.sysproxy";
    const MENU_TUN_ID: &str = "meowoo.tray.tun";
    const MENU_APP_UPDATE_ID: &str = "meowoo.tray.app_update";
    const MENU_OPEN_ID: &str = "meowoo.tray.open";
    const MENU_QUIT_ID: &str = "meowoo.tray.quit";

    type EventSink = Arc<dyn Fn(NativeTrayEvent) + Send + Sync>;

    static EVENT_SINK: OnceLock<Mutex<Option<EventSink>>> = OnceLock::new();
    static HANDLERS_INSTALLED: OnceLock<()> = OnceLock::new();

    struct NativeTray {
        tray: TrayIcon,
        sysproxy_item: CheckMenuItem,
        tun_item: CheckMenuItem,
        app_update_item: MenuItem,
        last_presentation: StatusBarPresentation,
        last_checks: Option<TrayMenuChecks>,
        last_tun: Option<TrayTunItem>,
        last_app_update: Option<TrayAppUpdateItem>,
    }

    thread_local! {
        static TRAY_SLOT: RefCell<Option<NativeTray>> = const { RefCell::new(None) };
    }

    fn sink_slot() -> &'static Mutex<Option<EventSink>> {
        EVENT_SINK.get_or_init(|| Mutex::new(None))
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
                } else if *id == MenuId::new(MENU_APP_UPDATE_ID) {
                    emit(NativeTrayEvent::AppUpdateAction);
                } else if *id == MenuId::new(MENU_OPEN_ID) {
                    emit(NativeTrayEvent::OpenMain);
                } else if *id == MenuId::new(MENU_QUIT_ID) {
                    emit(NativeTrayEvent::Quit);
                }
            })));
        });
    }

    fn build_template_icon(presentation: &StatusBarPresentation) -> Option<Icon> {
        let bmp = rasterize_status_bar_icon(presentation);
        Icon::from_rgba_with_scale(bmp.rgba, bmp.width, bmp.height, STATUS_ICON_SCALE).ok()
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

            let checks = TrayMenuChecks::from_app(initial_app);
            let tun_meta =
                TrayTunItem::from_status(&initial_app.tun_status, initial_app.helper_service);
            let app_update_meta = TrayAppUpdateItem::from_status(&initial_app.app_update);
            let sysproxy_item = CheckMenuItem::with_id(
                MENU_SYSPROXY_ID,
                "系统代理",
                true,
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
            let sep = PredefinedMenuItem::separator();
            let app_update_item = MenuItem::with_id(
                MENU_APP_UPDATE_ID,
                &app_update_meta.title,
                app_update_meta.enabled,
                None,
            );
            let open_item = MenuItem::with_id(MENU_OPEN_ID, "打开 Meowoo", true, None);
            let quit_item = MenuItem::with_id(MENU_QUIT_ID, "退出 Meowoo", true, None);

            let menu = Menu::new();
            let _ = menu.append_items(&[
                &sysproxy_item,
                &tun_item,
                &sep,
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
                .with_menu_on_left_click(false)
                .with_menu_on_right_click(true)
                .build();

            if let Ok(tray) = built {
                *slot = Some(NativeTray {
                    tray,
                    sysproxy_item,
                    tun_item,
                    app_update_item,
                    last_presentation: presentation,
                    last_checks: Some(checks),
                    last_tun: Some(tun_meta),
                    last_app_update: Some(app_update_meta),
                });
            }
        });
    }

    pub fn sync(app: &AppState, force_checks: bool) {
        TRAY_SLOT.with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(native) = slot.as_mut() else {
                return;
            };

            let presentation = StatusBarPresentation::from_app(app);
            if presentation != native.last_presentation
                && let Some(icon) = build_template_icon(&presentation)
                && native.tray.set_icon_templated(Some(icon)).is_ok()
            {
                native.last_presentation = presentation;
            }

            let checks = TrayMenuChecks::from_app(app);
            if force_checks || native.last_checks != Some(checks) {
                native.sysproxy_item.set_checked(checks.system_proxy);
                native.last_checks = Some(checks);
            }

            let tun_meta = TrayTunItem::from_status(&app.tun_status, app.helper_service);
            if force_checks || native.last_tun.as_ref() != Some(&tun_meta) {
                native.tun_item.set_text(&tun_meta.title);
                native.tun_item.set_checked(tun_meta.checked);
                native.tun_item.set_enabled(tun_meta.enabled);
                native.last_tun = Some(tun_meta);
            }

            let app_update_meta = TrayAppUpdateItem::from_status(&app.app_update);
            if native.last_app_update.as_ref() != Some(&app_update_meta) {
                native.app_update_item.set_text(&app_update_meta.title);
                native.app_update_item.set_enabled(app_update_meta.enabled);
                native.last_app_update = Some(app_update_meta);
            }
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
    use crate::tray_logic::DisplayBounds;

    pub fn install(
        _initial_app: &AppState,
        _on_event: impl Fn(NativeTrayEvent) + Send + Sync + 'static,
    ) {
    }

    pub fn sync(_app: &AppState, _force_checks: bool) {}

    pub fn current_displays() -> Vec<DisplayBounds> {
        Vec::new()
    }

    pub fn teardown() {}
}

/// Registers the persistent system menu bar status item on the main thread.
pub fn install(initial_app: &AppState, on_event: impl Fn(NativeTrayEvent) + Send + Sync + 'static) {
    imp::install(initial_app, on_event);
}

/// Updates the status bar bitmap and context-menu checkmarks only when state changed.
pub fn sync(app: &AppState, force_checks: bool) {
    imp::sync(app, force_checks);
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
