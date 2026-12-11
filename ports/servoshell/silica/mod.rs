/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica entry point and zero-idle-wakeup event loop for real upstream
//! Servo (`servoshell`) over `silica.ui.Compositor` + `silica.ui.Surface`.

pub mod a11y;
pub mod bookmarks;
pub mod egui_raster;
pub mod gui;
pub mod keymap;
pub mod net_sandbox;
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

pub fn main() {
    std::panic::set_hook(Box::new(|info| {
        eprintln!("Servo PANIC: {info}");
    }));
    crate::crash_handler::install();
    crate::init_crypto();
    crate::init_tracing(None);

    // Stage 3.2: isolate OS net:dns & net:tcp inside dedicated child process `servo-net`
    // before Servo initializes its networking threads. Dropped on exit for O(1) Untyped reclaim.
    let _net_sandbox = net_sandbox::NetSandbox::start();
    if _net_sandbox.is_some() {
        eprintln!("Servo: Stage 3.2 isolated servo-net child active");
    }

    let initial_url = env::args()
        .nth(1)
        .and_then(|arg| {
            crate::parser::location_bar_input_to_url(&arg, "https://duckduckgo.com/html/?q=%s")
        })
        .map(|s| s.into_url())
        .unwrap_or_else(|| Url::parse("servo:newtab").expect("valid servo:newtab URL"));

    // Start the `silica.ui.A11y` endpoint bridge before connecting so the
    // compositor receives it on initial attach and re-receives it on restart.
    let a11y_bridge = SilicaSurface::mint_waker()
        .ok()
        .and_then(|w| SilicaA11yBridge::start(Box::new(w)));
    let a11y_ep = a11y_bridge.as_ref().map(|b| b.endpoint_slot());

    let (surface, waker) =
        match SilicaSurface::connect("Servo", "org.servo.browser", 1024, 720, a11y_ep) {
            Ok(pair) => pair,
            Err(e) => {
                error!("Failed to connect to silica.ui.Compositor: {e}");
                eprintln!("Servo: failed to connect to desktop compositor: {e}");
                return;
            },
        };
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

    let mut opts = Opts::default();
    opts.multiprocess = false;
    opts.storage_directory = Some(std::path::PathBuf::from("/profile/storage"));
    opts.cache_directory = Some(std::path::PathBuf::from("/profile/cache"));
    let mut preferences = Preferences::default();
    preferences.embedder_name = "servoshell".into();
    // Bounded thread counts for Silica desktop VMs while keeping real parallel layout & WebRender.
    preferences.layout_threads = 2;
    preferences.js_disable_jit = true;

    let servoshell_prefs = ServoShellPreferences {
        homepage: "servo:newtab".into(),
        url: Some(initial_url.to_string()),
        ..Default::default()
    };

    let boxed_waker: Box<dyn EventLoopWaker> = Box::new(waker);
    let refresh_driver = Rc::new(SilicaRefreshDriver::new(boxed_waker.clone_box()));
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
    let silica_window = Rc::new(SilicaWindow::new(
        surface,
        refresh_driver,
        a11y_bridge,
        &initial_url,
    ));
    let platform_window: Rc<dyn PlatformWindow> = silica_window.clone();
    let shell_window = running_state.open_window(
        platform_window,
        TopLevelWebViewCreationRequest::WithUrl(initial_url),
    );

    // Initial layout + composite so the browser window appears immediately.
    silica_window.present(&running_state, &shell_window);

    let mut load_complete_logged = false;

    // Zero-idle-wakeup event loop: wakes only on the program's notification
    // (compositor events, `SIG_FRAME_DONE`, a compositor restart, or Servo's EventLoopWaker).
    let mut events = Vec::new();
    loop {
        // 1. Drain queued compositor input / configure / theme / close events.
        events.clear();
        silica_window.surface_mut().poll_events(&mut events);
        for ev in events.drain(..) {
            silica_window.handle_ui_event(&running_state, &shell_window, ev);
        }

        // 2. Process semantic accessibility actions from `silica.ui.A11y::perform`.
        silica_window.process_a11y_commands(&running_state, &shell_window);

        // 3. Flush idle refresh-driver observers if no paced commit is in flight.
        silica_window.refresh_driver().flush_if_idle();

        // 4. Spin Servo's event loop & process any queued UserInterfaceCommands.
        if !running_state.spin_event_loop(None) {
            break;
        }
        if silica_window.surface_mut().is_closed() {
            break;
        }

        // 5. Present whenever Servo, egui, or input dirtied the window.
        if silica_window.take_needs_present() {
            silica_window.present(&running_state, &shell_window);
        }
        if !load_complete_logged {
            if let Some(wv) = shell_window.active_webview() {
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

        // 6. Sleep until something signals; a new compositor gets a new window.
        if silica_window.surface_mut().is_closed() {
            break;
        }
        let wake = silica_window.surface_mut().wait();
        if wake.frame_done {
            silica_window.refresh_driver().notify_frame_ready();
        }
        if wake.compositor_restarted && silica_window.surface_mut().reconnect() {
            info!("Servo: reconnected to the restarted compositor");
            silica_window.refresh_driver().notify_frame_ready();
            silica_window.request_full_present(&shell_window);
        }
    }

    info!("Servo shutting down cleanly.");
}
