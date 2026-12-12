/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica entry point and zero-idle-wakeup event loop for upstream
//! Servo (`servoshell`) over `silica.ui.Compositor` + `silica.ui.Surface`.

pub mod a11y;
pub mod egui_raster;
pub mod gui;
pub mod keymap;
pub mod surface;
pub mod window;

use std::env;
use std::rc::Rc;

use log::{error, info};
use servo::{EventLoopWaker, Opts, Preferences, ServoBuilder, UserContentManager};
use url::Url;

use crate::prefs::ServoShellPreferences;
use crate::running_app_state::RunningAppState;
use crate::silica::a11y::SilicaA11yBridge;
use crate::silica::surface::{SilicaRefreshDriver, SilicaSurface};
use crate::silica::window::SilicaWindow;
use crate::window::{PlatformWindow, TopLevelWebViewCreationRequest};

fn open_silica_window(
    initial_url: &Url,
) -> Result<(Rc<SilicaWindow>, Box<dyn EventLoopWaker>), String> {
    let a11y_bridge = SilicaSurface::mint_waker()
        .ok()
        .and_then(|w| SilicaA11yBridge::start(Box::new(w)));
    let a11y_ep = a11y_bridge.as_ref().map(|b| b.endpoint_slot());

    let (surface, waker) =
        SilicaSurface::connect("Servo", "org.servo.browser", 1024, 720, a11y_ep)?;
    info!(
        "Servo connected to silica.ui.Compositor ({}x{}, scale={}, dark={})",
        surface.width(),
        surface.height(),
        surface.scale_factor(),
        surface.dark_theme()
    );
    eprintln!(
        "Servo: connected to silica.ui.Compositor ({}x{}, scale={}, dark={})",
        surface.width(),
        surface.height(),
        surface.scale_factor(),
        surface.dark_theme()
    );

    let boxed_waker: Box<dyn EventLoopWaker> = Box::new(waker);
    let refresh_driver = Rc::new(SilicaRefreshDriver::new(boxed_waker.clone_box()));
    let silica_window = Rc::new(SilicaWindow::new(
        surface,
        refresh_driver,
        a11y_bridge,
        initial_url,
    ));
    Ok((silica_window, boxed_waker))
}

pub fn main() {
    std::panic::set_hook(Box::new(|info| {
        eprintln!("Servo PANIC: {info}");
    }));
    crate::crash_handler::install();
    crate::init_crypto();
    crate::init_tracing(None);

    let initial_url = env::args()
        .nth(1)
        .and_then(|arg| {
            crate::parser::location_bar_input_to_url(&arg, "https://duckduckgo.com/html/?q=%s")
        })
        .map(|s| s.into_url())
        .unwrap_or_else(|| Url::parse("servo:newtab").expect("valid servo:newtab URL"));

    let (first_window, boxed_waker) = match open_silica_window(&initial_url) {
        Ok(pair) => pair,
        Err(e) => {
            error!("Failed to connect to silica.ui.Compositor: {e}");
            eprintln!("Servo: failed to connect to desktop compositor: {e}");
            return;
        },
    };

    let mut opts = Opts::default();
    opts.multiprocess = false;
    opts.storage_directory = Some(std::path::PathBuf::from("/profile/storage"));
    opts.cache_directory = Some(std::path::PathBuf::from("/profile/cache"));
    let mut preferences = Preferences::default();
    preferences.embedder_name = "servoshell".into();
    preferences.layout_threads = 2;
    preferences.js_disable_jit = true;

    let servoshell_prefs = ServoShellPreferences {
        homepage: "servo:newtab".into(),
        url: Some(initial_url.to_string()),
        ..Default::default()
    };

    let servo = ServoBuilder::default()
        .opts(opts)
        .preferences(preferences.clone())
        .protocol_registry(crate::protocols::protocol_registry())
        .event_loop_waker(boxed_waker.clone())
        .build();
    servo.setup_logging();

    let user_content_manager = Rc::new(UserContentManager::new(&servo));
    let running_state = Rc::new(RunningAppState::new(
        servo,
        servoshell_prefs,
        boxed_waker,
        user_content_manager,
        preferences,
    ));
    let platform_window: Rc<dyn PlatformWindow> = first_window.clone();
    let initial_shell_window = running_state.open_window(
        platform_window,
        TopLevelWebViewCreationRequest::WithUrl(initial_url),
    );

    // Initial layout + composite so the browser window appears immediately.
    first_window.present(&running_state, &initial_shell_window);

    let create_platform_window = |url: Url| -> Rc<dyn PlatformWindow> {
        match open_silica_window(&url) {
            Ok((win, _)) => win,
            Err(e) => {
                error!("Failed to open new Servo window: {e}");
                first_window.clone()
            },
        }
    };

    let mut load_complete_logged = false;
    let mut events = Vec::new();

    // Zero-idle-wakeup event loop: wakes only on the program's notification
    // (`slots::EVENTS`: compositor events, `SIG_FRAME_DONE`, compositor restart, or Servo's waker).
    loop {
        // 1. Drain compositor events, A11y commands, idle refresh callbacks, and pending egui input
        //    BEFORE `spin_event_loop`, so clicks on `+` New Tab / tabs / toolbar execute immediately.
        let windows: Vec<_> = running_state.windows().iter().cloned().collect();
        for shell_win in &windows {
            let pw = shell_win.platform_window();
            let Some(sw) = pw.as_silica_window() else {
                continue;
            };
            events.clear();
            sw.surface_mut().poll_events(&mut events);
            for ev in events.drain(..) {
                sw.handle_ui_event(&running_state, shell_win, ev);
            }
            sw.process_a11y_commands(&running_state, shell_win);
            sw.refresh_driver().flush_if_idle();
            sw.pump_egui_if_pending(&running_state, shell_win);
        }

        // 2. Spin Servo's event loop & process all queued UserInterfaceCommands (NewWebView, Go, etc.).
        if !running_state.spin_event_loop(Some(&create_platform_window)) {
            break;
        }

        // 3. Synchronize any UI state dirtied by `handle_interface_commands` (e.g. a newly opened
        //    or activated tab) and present every dirty window.
        let windows: Vec<_> = running_state.windows().iter().cloned().collect();
        let mut any_open = false;
        let mut need_respin = false;
        for shell_win in &windows {
            let pw = shell_win.platform_window();
            let Some(sw) = pw.as_silica_window() else {
                continue;
            };
            if sw.surface_mut().is_closed() {
                shell_win.schedule_close();
                need_respin = true;
                continue;
            }
            any_open = true;
            shell_win.update_and_request_repaint_if_necessary(&running_state);
            if sw.take_needs_present() {
                sw.present(&running_state, shell_win);
            }
            if sw.gui_has_pending_events() {
                need_respin = true;
            }
        }
        if !any_open {
            break;
        }
        if !load_complete_logged {
            if let Some(wv) = initial_shell_window.active_webview() {
                if wv.load_status() == servo::LoadStatus::Complete {
                    load_complete_logged = true;
                    info!(
                        "Servo initial page loaded (url={:?}, title={:?})",
                        wv.url().map(|u| u.to_string()),
                        wv.page_title()
                    );
                }
            }
        }
        if need_respin {
            continue;
        }

        // 4. Sleep until something signals; a new compositor gets re-attached windows.
        let wake = SilicaSurface::wait_events();
        for shell_win in running_state.windows().iter() {
            let pw = shell_win.platform_window();
            let Some(sw) = pw.as_silica_window() else {
                continue;
            };
            if wake.frame_done {
                sw.refresh_driver().notify_frame_ready();
            }
            if wake.compositor_restarted && sw.surface_mut().reconnect() {
                info!("Servo: reconnected to the restarted compositor");
                sw.refresh_driver().notify_frame_ready();
                sw.request_full_present(shell_win);
            }
        }
    }

    info!("Servo shutting down cleanly.");
    // Exit explicitly with status 0 before dropping detached background threads (such as
    // `silica-a11y`'s blocking `serve` loop) so endpoint teardown does not report status -3.
    std::process::exit(0);
}
