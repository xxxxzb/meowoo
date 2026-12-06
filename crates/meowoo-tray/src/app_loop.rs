//! Safe AppKit `NSApplicationActivationPolicy::Accessory` main-thread event loop for the
//! resident `meowoo` daemon process (zero `unsafe`, zero GPU/Metal/Rune dependencies).

#[cfg(target_os = "macos")]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};

    use dispatch2::DispatchQueue;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType,
    };
    use objc2_foundation::NSPoint;

    static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

    /// Runs the macOS AppKit main event loop in `Accessory` mode (menu bar icon, no Dock icon).
    ///
    /// `on_started` runs on the main thread right after setting the activation policy and before
    /// entering `[NSApp run]`, so callers can install `NSStatusItem` safely.
    ///
    /// Returns `false` if not called on the OS main thread.
    pub fn run_accessory_app_loop(on_started: impl FnOnce()) -> bool {
        let Some(mtm) = MainThreadMarker::new() else {
            return false;
        };
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        on_started();
        if !STOP_REQUESTED.load(Ordering::Acquire) {
            app.run();
        }
        true
    }

    /// Dispatches `work` asynchronously onto the AppKit main thread queue.
    pub fn dispatch_to_main(work: impl FnOnce() + Send + 'static) {
        DispatchQueue::main().exec_async(work);
    }

    /// Stops `[NSApp run]` cleanly from any thread by stopping `NSApplication` on the main queue
    /// and posting a synthetic `ApplicationDefined` event so `[NSApp run]` wakes and returns.
    pub fn stop_accessory_app_loop() {
        STOP_REQUESTED.store(true, Ordering::Release);
        DispatchQueue::main().exec_async(|| {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let app = NSApplication::sharedApplication(mtm);
            app.stop(None);
            if let Some(ev) =
                NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                    NSEventType::ApplicationDefined,
                    NSPoint::ZERO,
                    NSEventModifierFlags::empty(),
                    0.0,
                    0,
                    None,
                    0,
                    0,
                    0,
                )
            {
                app.postEvent_atStart(&ev, false);
            }
        });
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn run_accessory_app_loop(on_started: impl FnOnce()) -> bool {
        on_started();
        false
    }

    pub fn dispatch_to_main(work: impl FnOnce() + Send + 'static) {
        work();
    }

    pub fn stop_accessory_app_loop() {}
}

/// Runs the macOS AppKit main event loop in `Accessory` mode on the OS main thread.
pub fn run_accessory_app_loop(on_started: impl FnOnce()) -> bool {
    imp::run_accessory_app_loop(on_started)
}

/// Dispatches `work` asynchronously onto the AppKit main thread queue.
pub fn dispatch_to_main(work: impl FnOnce() + Send + 'static) {
    imp::dispatch_to_main(work);
}

/// Stops the AppKit `Accessory` main loop cleanly from any thread.
pub fn stop_accessory_app_loop() {
    imp::stop_accessory_app_loop();
}
