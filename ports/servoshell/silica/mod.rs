/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica OS entry point and event loop for `servoshell`.

pub(crate) mod headless;
pub(crate) mod window;

use std::fs;
use std::panic;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use log::info;
use servo::{EventLoopWaker, ServoBuilder, UserContentManager, UserScript};
use silica_native::{
    MemoryWatch, ObjectType, OwnedObject, WaitMode, grant_slot, inspect_slot, process_option,
    signal_notification, slots, wait_notification,
};
use silica_pkg::app::SLOT_COMPOSITOR;
use url::Url;

use crate::panic_hook;
use crate::parser::get_default_url;
use crate::prefs::{ArgumentParsingResult, ServoShellPreferences, parse_command_line_arguments};
use crate::running_app_state::RunningAppState;
use crate::window::{PlatformWindow, TopLevelWebViewCreationRequest};

use headless::SilicaHeadlessWindow;
use window::SilicaHeadedWindow;

const SIG_LOW_MEMORY: u64 = 1 << 40;

#[derive(Clone)]
pub(crate) struct SilicaEventLoopWaker {
    note_slot: u64,
    pending: Arc<AtomicBool>,
}

impl SilicaEventLoopWaker {
    fn new(note_slot: u64) -> Self {
        Self {
            note_slot,
            pending: Arc::new(AtomicBool::new(false)),
        }
    }

    fn take_pending(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }
}

impl EventLoopWaker for SilicaEventLoopWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        self.pending.store(true, Ordering::Release);
        if self.note_slot != 0 {
            let _ = signal_notification(self.note_slot);
        }
    }
}

fn load_userscripts(userscripts_path: Option<&Path>) -> Vec<UserScript> {
    let Some(dir) = userscripts_path else {
        return Vec::new();
    };
    let mut scripts = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        let mut files: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        for path in files {
            if let Ok(source) = fs::read_to_string(&path) {
                scripts.push(UserScript::new(source, Some(path)));
            }
        }
    }
    scripts
}

fn create_platform_window(
    prefs: &ServoShellPreferences,
    waker: Box<dyn EventLoopWaker>,
    url: Url,
) -> Rc<dyn PlatformWindow> {
    let has_compositor = matches!(
        inspect_slot(grant_slot(SLOT_COMPOSITOR as u64)),
        Some((ObjectType::Endpoint, _))
    );
    if prefs.headless || !has_compositor {
        SilicaHeadlessWindow::new(prefs)
    } else {
        SilicaHeadedWindow::new(prefs, waker, url)
            .map(|w| w as Rc<dyn PlatformWindow>)
            .unwrap_or_else(|| SilicaHeadlessWindow::new(prefs))
    }
}

pub fn main() {
    crate::crash_handler::install();
    crate::init_crypto();
    panic::set_hook(Box::new(panic_hook::panic_hook));

    // Fast path for Silica `ASPACE_ISOLATED` multiprocess content children
    // spawned by `constellation/sandboxing.rs`.
    #[cfg(feature = "multiprocess")]
    if process_option("content_process").as_deref() == Some("1") {
        if let Some(token) = process_option("ipc_token") {
            return servo::run_content_process(token);
        }
    }

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        if let Some(opt_args) = process_option("args") {
            for part in opt_args.split_whitespace() {
                args.push(part.to_string());
            }
        }
        if let Some(opt_url) = process_option("url") {
            if !opt_url.is_empty() {
                args.push(opt_url);
            }
        }
    }

    let (opts, preferences, servoshell_preferences) = match parse_command_line_arguments(&*args) {
        #[cfg(not(feature = "multiprocess"))]
        ArgumentParsingResult::ContentProcess(_) => {
            log::error!("IPC not enabled, cannot use content processes");
            return;
        },
        #[cfg(feature = "multiprocess")]
        ArgumentParsingResult::ContentProcess(token) => {
            return servo::run_content_process(token);
        },
        ArgumentParsingResult::ChromeProcess(opts, preferences, servoshell_preferences) => {
            (opts, preferences, servoshell_preferences)
        },
        ArgumentParsingResult::Exit => {
            std::process::exit(0);
        },
        ArgumentParsingResult::ErrorParsing => {
            std::process::exit(1);
        },
    };

    crate::init_tracing(servoshell_preferences.tracing_filter.as_deref());

    let wake_note = OwnedObject::new(ObjectType::Notification, 0);
    let wake_slot = wake_note.as_ref().map_or(0, OwnedObject::slot);
    let waker = SilicaEventLoopWaker::new(wake_slot);
    let waker_box: Box<dyn EventLoopWaker> = Box::new(waker.clone());

    // Arm kernel low-memory watch (16 MiB mark) to trim caches and reclaim heap.
    let mem_watch = MemoryWatch::new(16 * 1024 * 1024, SIG_LOW_MEMORY);

    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    let initial_url = get_default_url(
        servoshell_preferences.url.as_deref(),
        &cwd,
        |path| fs::metadata(path).is_ok(),
        &servoshell_preferences,
    );

    let servo = ServoBuilder::default()
        .opts(opts)
        .preferences(preferences.clone())
        .protocol_registry(crate::protocols::protocol_registry())
        .event_loop_waker(waker_box.clone())
        .build();
    servo.setup_logging();

    let user_content_manager = Rc::new(UserContentManager::new(&servo));
    for script in load_userscripts(servoshell_preferences.userscripts_directory.as_deref()) {
        user_content_manager.add_script(Rc::new(script));
    }
    for user_stylesheet in &servoshell_preferences.user_stylesheets {
        user_content_manager.add_stylesheet(user_stylesheet.clone());
    }

    let url = if servoshell_preferences.url.is_none() {
        Url::parse("servo:newtab").unwrap_or_else(|_| initial_url.as_url().clone())
    } else {
        initial_url.as_url().clone()
    };
    eprintln!("servoshell: starting on Silica OS (url={url})");
    let platform_window =
        create_platform_window(&servoshell_preferences, waker_box.clone(), url.clone());

    let running_state = Rc::new(RunningAppState::new(
        servo,
        servoshell_preferences.clone(),
        waker_box.clone(),
        user_content_manager,
        preferences,
    ));
    running_state.open_window(
        platform_window,
        TopLevelWebViewCreationRequest::WithUrl(url),
    );

    info!("servoshell: Silica event loop started");

    let prefs_for_new_win = servoshell_preferences.clone();
    let waker_for_new_win = waker_box.clone();
    loop {
        let mut headed_active = false;
        for win in running_state.windows().iter() {
            if let Some(headed) = win.platform_window().as_headed_window() {
                headed_active = true;
                headed.pump_surface_events(&running_state, win);
            }
        }

        if let Some(ref watch) = mem_watch {
            if let Some(bits) = wait_notification(slots::EVENTS, WaitMode::Poll) {
                if (bits & SIG_LOW_MEMORY) != 0 {
                    info!("servoshell: low-memory notification received; trimming heap");
                    let _ = watch.trim();
                }
            }
        }

        let create_win = |new_url: Url| {
            create_platform_window(&prefs_for_new_win, waker_for_new_win.clone(), new_url)
        };
        if !running_state.spin_event_loop(Some(&create_win)) {
            break;
        }

        for win in running_state.windows().iter() {
            if let Some(headed) = win.platform_window().as_headed_window() {
                headed.present_if_dirty(win);
            }
        }

        if waker.take_pending() {
            continue;
        }
        if wake_slot != 0 {
            let wait = if headed_active {
                WaitMode::TimeoutNs(8_000_000)
            } else {
                WaitMode::TimeoutNs(50_000_000)
            };
            let _ = wait_notification(wake_slot, wait);
        } else {
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    }

    crate::platform::deinit(servoshell_preferences.clean_shutdown);
}
