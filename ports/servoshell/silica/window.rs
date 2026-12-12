/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! `PlatformWindow` implementation for Silica's desktop compositor.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dpi::PhysicalSize;
use euclid::{Point2D, Scale, Size2D};
use servo::{
    ClipboardDelegate, Cursor, DeviceIndependentIntRect, DeviceIndependentPixel, DeviceIntRect,
    DeviceIntSize, DevicePixel, DevicePoint, EmbedderControl, EmbedderControlId, ImeEvent,
    InputEvent, MouseButton as ServoMouseButton, MouseButtonAction, MouseButtonEvent,
    MouseLeftViewportEvent, MouseMoveEvent, RenderingContext, ScreenGeometry,
    SilicaRenderingContext, StringRequest, Theme, WebView, WebViewId, WheelDelta, WheelEvent,
    WheelMode,
};
use silica_protocols::ui::events::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, MOD_ALT, MOD_CTRL, MOD_SHIFT, UiEvent,
};
use silica_protocols::ui::surface::Rect as WireRect;
use silica_sdk::HeaderControl;
use url::Url;

use crate::running_app_state::{RunningAppState, UserInterfaceCommand};
use crate::silica::a11y::{A11yCommand, SilicaA11yBridge};
use crate::silica::gui::SilicaGui;
use crate::silica::keymap::{
    hid_usage_to_egui_key, silica_key_to_servo, silica_mods_to_egui, silica_mods_to_servo,
};
use crate::silica::surface::{SilicaRefreshDriver, SilicaSurface};
use crate::window::{PlatformWindow, ServoShellWindow, ServoShellWindowId};

/// Web content `ClipboardDelegate` bridging DOM clipboard access to Silica's
/// focus-gated `silica.ui.Surface` clipboard (refuses > 4 KiB whole, never truncates).
struct SilicaClipboardDelegate {
    surface: Rc<RefCell<SilicaSurface>>,
}

impl ClipboardDelegate for SilicaClipboardDelegate {
    fn clear(&self, _webview: WebView) {
        let _ = self.surface.borrow_mut().clipboard_set("");
    }

    fn get_text(&self, _webview: WebView, request: StringRequest) {
        match self.surface.borrow_mut().clipboard_get() {
            Some(text) => request.success(text),
            None => request.failure("Silica clipboard unavailable or surface unfocused".into()),
        }
    }

    fn set_text(&self, _webview: WebView, new_contents: String) {
        let _ = self.surface.borrow_mut().clipboard_set(&new_contents);
    }
}

pub struct SilicaWindow {
    id: ServoShellWindowId,
    rendering_context: Rc<SilicaRenderingContext>,
    refresh_driver: Rc<SilicaRefreshDriver>,
    surface: Rc<RefCell<SilicaSurface>>,
    gui: RefCell<SilicaGui>,
    a11y: Option<RefCell<SilicaA11yBridge>>,
    pointer_pos: Cell<Point2D<f32, DevicePixel>>,
    pointer_in_chrome: Cell<bool>,
    needs_present: Cell<bool>,
    chrome_dirty: Cell<bool>,
    webview_dirty: Cell<bool>,
    /// Number of full-frame paints remaining so both double buffers are populated
    /// after startup, resize, theme/scale change, or compositor restart.
    full_frames_remaining: Cell<u8>,
}

impl SilicaWindow {
    pub fn new(
        surface: SilicaSurface,
        refresh_driver: Rc<SilicaRefreshDriver>,
        a11y: Option<SilicaA11yBridge>,
        initial_url: &Url,
    ) -> Self {
        let w = surface.width().max(1);
        let h = surface.height().max(1);
        let dark = surface.dark_theme();
        let rendering_context = Rc::new(
            SilicaRenderingContext::new(
                PhysicalSize::new(w, h),
                Some(refresh_driver.clone()),
            )
            .expect("create SilicaRenderingContext"),
        );
        let gui = SilicaGui::new(initial_url, dark);

        Self {
            id: ServoShellWindowId::next(),
            rendering_context,
            refresh_driver,
            surface: Rc::new(RefCell::new(surface)),
            gui: RefCell::new(gui),
            a11y: a11y.map(RefCell::new),
            pointer_pos: Cell::new(Point2D::zero()),
            pointer_in_chrome: Cell::new(false),
            needs_present: Cell::new(true),
            chrome_dirty: Cell::new(true),
            webview_dirty: Cell::new(true),
            full_frames_remaining: Cell::new(2),
        }
    }

    pub fn surface_mut(&self) -> std::cell::RefMut<'_, SilicaSurface> {
        self.surface.borrow_mut()
    }

    pub fn refresh_driver(&self) -> &Rc<SilicaRefreshDriver> {
        &self.refresh_driver
    }

    pub fn take_needs_present(&self) -> bool {
        self.needs_present.replace(false)
    }

    /// Draw everything again into both double buffers (e.g. after a compositor restart).
    pub fn request_full_present(&self, window: &Rc<ServoShellWindow>) {
        window.set_needs_update();
        window.set_needs_repaint();
        self.chrome_dirty.set(true);
        self.webview_dirty.set(true);
        self.full_frames_remaining.set(2);
        self.needs_present.set(true);
    }

    /// Execute any semantic accessibility actions queued from `silica.ui.A11y::perform`.
    pub fn process_a11y_commands(
        &self,
        state: &Rc<RunningAppState>,
        window: &Rc<ServoShellWindow>,
    ) {
        let Some(a11y_cell) = &self.a11y else { return };
        let mut cmds = Vec::new();
        a11y_cell.borrow().drain_commands(&mut cmds);
        for cmd in cmds {
            match cmd {
                A11yCommand::WindowControl(control) => {
                    self.surface.borrow_mut().activate(control);
                    if control == HeaderControl::Close {
                        self.surface.borrow_mut().mark_closed();
                        window.schedule_close();
                        state.schedule_exit();
                        return;
                    }
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                },
                A11yCommand::EguiAction(req) => {
                    self.gui
                        .borrow_mut()
                        .push_event(egui::Event::AccessKitActionRequest(req));
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                },
                A11yCommand::FocusWebView => {
                    self.gui.borrow_mut().clear_chrome_keyboard_focus();
                    if let Some(wv) = window.active_webview() {
                        wv.set_focused(true);
                    }
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                },
            }
        }
    }

    pub fn handle_ui_event(
        &self,
        state: &Rc<RunningAppState>,
        window: &Rc<ServoShellWindow>,
        ev: UiEvent,
    ) {
        let scale = self.surface.borrow().scale_factor();
        match ev {
            UiEvent::Configure { flags, .. } => {
                // The SDK already attached buffers of the configured size and
                // noted focus, theme, scale, and tile; the next present lays out for them.
                let dark = (flags & 2) != 0;
                self.gui.borrow_mut().set_dark_theme(dark);
                let theme = if dark { Theme::Dark } else { Theme::Light };
                let hidpi = Scale::new(scale);
                for (_, wv) in window.webviews() {
                    wv.notify_theme_change(theme);
                    wv.set_hidpi_scale_factor(hidpi);
                }
                window.set_needs_update();
                window.set_needs_repaint();
                self.chrome_dirty.set(true);
                self.webview_dirty.set(true);
                self.full_frames_remaining.set(2);
                self.needs_present.set(true);
            },
            UiEvent::Theme { dark } => {
                self.gui.borrow_mut().set_dark_theme(dark);
                let theme = if dark { Theme::Dark } else { Theme::Light };
                for (_, wv) in window.webviews() {
                    wv.notify_theme_change(theme);
                }
                window.set_needs_repaint();
                self.chrome_dirty.set(true);
                self.webview_dirty.set(true);
                self.full_frames_remaining.set(2);
                self.needs_present.set(true);
            },
            UiEvent::Focus { focused } => {
                if let Some(wv) = window.active_webview() {
                    wv.set_focused(focused);
                }
                self.chrome_dirty.set(true);
                self.needs_present.set(true);
            },
            UiEvent::Close => {
                self.surface.borrow_mut().mark_closed();
                window.schedule_close();
                state.schedule_exit();
            },
            UiEvent::PointerMove { x, y, mods } => {
                let fx = x as f32;
                let fy = y as f32;
                self.pointer_pos.set(Point2D::new(fx, fy));
                let in_chrome = self.gui.borrow().is_in_chrome(fy);
                let toolbar_h = self.gui.borrow().toolbar_height();

                if in_chrome {
                    let mut gui = self.gui.borrow_mut();
                    gui.set_modifiers(silica_mods_to_egui(mods));
                    gui.push_event(egui::Event::PointerMoved(egui::pos2(fx / scale, fy / scale)));
                    self.pointer_in_chrome.set(true);
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                } else {
                    // Moving strictly over web content does NOT run egui or force a present;
                    // Servo will call `request_repaint()` if web content actually changes.
                    if self.pointer_in_chrome.replace(false) {
                        self.gui.borrow_mut().push_event(egui::Event::PointerGone);
                        self.chrome_dirty.set(true);
                        self.needs_present.set(true);
                    }
                    if let Some(wv) = window.active_webview() {
                        wv.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
                            DevicePoint::new(fx, (fy - toolbar_h).max(0.0)).into(),
                        )));
                    }
                }
            },
            UiEvent::PointerButton {
                button,
                pressed,
                x,
                y,
                mods,
            } => {
                let fx = x as f32;
                let fy = y as f32;
                self.pointer_pos.set(Point2D::new(fx, fy));

                // Side buttons (Back / Forward) drive browser history navigation.
                if button == BTN_BACK {
                    if pressed {
                        window.queue_user_interface_command(UserInterfaceCommand::Back);
                        self.chrome_dirty.set(true);
                        self.needs_present.set(true);
                    }
                    return;
                }
                if button == BTN_FORWARD {
                    if pressed {
                        window.queue_user_interface_command(UserInterfaceCommand::Forward);
                        self.chrome_dirty.set(true);
                        self.needs_present.set(true);
                    }
                    return;
                }

                let egui_mods = silica_mods_to_egui(mods);
                let egui_btn = match button {
                    BTN_LEFT => Some(egui::PointerButton::Primary),
                    BTN_RIGHT => Some(egui::PointerButton::Secondary),
                    BTN_MIDDLE => Some(egui::PointerButton::Middle),
                    _ => None,
                };

                let in_chrome = self.gui.borrow().is_in_chrome(fy);
                let toolbar_h = self.gui.borrow().toolbar_height();

                if in_chrome {
                    let mut gui = self.gui.borrow_mut();
                    gui.set_modifiers(egui_mods);
                    gui.push_event(egui::Event::PointerMoved(egui::pos2(fx / scale, fy / scale)));
                    if let Some(btn) = egui_btn {
                        gui.push_event(egui::Event::PointerButton {
                            pos: egui::pos2(fx / scale, fy / scale),
                            button: btn,
                            pressed,
                            modifiers: egui_mods,
                        });
                    }
                    self.pointer_in_chrome.set(true);
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                } else {
                    if pressed {
                        self.gui.borrow_mut().clear_chrome_keyboard_focus();
                        self.chrome_dirty.set(true);
                    }
                    // Ignore unknown extra buttons rather than mapping them to Primary!
                    let servo_btn = match button {
                        BTN_LEFT => Some(ServoMouseButton::Primary),
                        BTN_RIGHT => Some(ServoMouseButton::Secondary),
                        BTN_MIDDLE => Some(ServoMouseButton::Auxiliary),
                        _ => None,
                    };
                    if let (Some(servo_btn), Some(wv)) = (servo_btn, window.active_webview()) {
                        if pressed {
                            wv.set_focused(true);
                        }
                        let action = if pressed {
                            MouseButtonAction::Down
                        } else {
                            MouseButtonAction::Up
                        };
                        wv.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                            action,
                            servo_btn,
                            DevicePoint::new(fx, (fy - toolbar_h).max(0.0)).into(),
                        )));
                    }
                }
            },
            UiEvent::PointerWheel {
                dx,
                dy,
                dx_120,
                dy_120,
                mods,
            } => {
                let (wx120, wy120) = UiEvent::wheel_120(dx, dy, dx_120, dy_120);
                let det_x = (wx120 as f64) / 120.0;
                let det_y = (wy120 as f64) / 120.0;
                let pos = self.pointer_pos.get();
                let in_chrome = self.gui.borrow().is_in_chrome(pos.y);
                let toolbar_h = self.gui.borrow().toolbar_height();
                if in_chrome {
                    let mut gui = self.gui.borrow_mut();
                    let emods = silica_mods_to_egui(mods);
                    gui.set_modifiers(emods);
                    gui.push_event(egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta: egui::vec2(det_x as f32, det_y as f32),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: emods,
                    });
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                } else if let Some(wv) = window.active_webview() {
                    let delta = WheelDelta {
                        x: det_x * 32.0 * (scale as f64),
                        y: det_y * 32.0 * (scale as f64),
                        z: 0.0,
                        mode: WheelMode::DeltaPixel,
                    };
                    wv.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                        delta,
                        DevicePoint::new(pos.x, (pos.y - toolbar_h).max(0.0)).into(),
                        silica_mods_to_servo(mods),
                    )));
                }
            },
            UiEvent::PointerLeave => {
                if self.pointer_in_chrome.replace(false) {
                    self.gui.borrow_mut().push_event(egui::Event::PointerGone);
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                }
                if let Some(wv) = window.active_webview() {
                    wv.notify_input_event(InputEvent::MouseLeftViewport(
                        MouseLeftViewportEvent::default(),
                    ));
                }
            },
            UiEvent::Text { .. } => {
                let Some(s) = ev.text_str() else { return };
                if self.gui.borrow().chrome_wants_keyboard() {
                    self.gui.borrow_mut().push_event(egui::Event::Text(s.to_owned()));
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                } else if let Some(wv) = window.active_webview() {
                    wv.notify_input_event(InputEvent::Ime(ImeEvent::Commit(s.to_owned())));
                }
            },
            UiEvent::Key {
                usage,
                pressed,
                repeat,
                mods,
                ch,
            } => {
                let ctrl = (mods & MOD_CTRL) != 0;
                let alt = (mods & MOD_ALT) != 0;
                let shift = (mods & MOD_SHIFT) != 0;

                // Global browser shortcuts.
                if pressed && ctrl && !alt {
                    match usage {
                        0x17 => {
                            // Ctrl+T: New Tab
                            window.queue_user_interface_command(UserInterfaceCommand::NewWebView);
                            self.chrome_dirty.set(true);
                            self.needs_present.set(true);
                            return;
                        },
                        0x1A => {
                            // Ctrl+W: Close active tab
                            if let Some(wv) = window.active_webview() {
                                window.queue_user_interface_command(
                                    UserInterfaceCommand::CloseWebView(wv.id()),
                                );
                            }
                            self.chrome_dirty.set(true);
                            self.needs_present.set(true);
                            return;
                        },
                        0x0F => {
                            // Ctrl+L: Focus location bar
                            self.gui.borrow_mut().request_focus_location();
                            self.chrome_dirty.set(true);
                            self.needs_present.set(true);
                            return;
                        },
                        0x15 => {
                            // Ctrl+R: Reload
                            window.queue_user_interface_command(UserInterfaceCommand::Reload);
                            self.chrome_dirty.set(true);
                            self.needs_present.set(true);
                            return;
                        },
                        0x07 => {
                            // Ctrl+D: Toggle Bookmark / Favorite
                            self.gui.borrow_mut().toggle_active_bookmark(window);
                            self.chrome_dirty.set(true);
                            self.needs_present.set(true);
                            return;
                        },
                        0x2B => {
                            // Ctrl+Tab / Ctrl+Shift+Tab: cycle tabs
                            let count = window.webviews().len();
                            if count > 1 {
                                if let Some(cur) = window.get_active_webview_index() {
                                    let next = if shift {
                                        (cur + count - 1) % count
                                    } else {
                                        (cur + 1) % count
                                    };
                                    window.activate_webview_by_index(next);
                                }
                            }
                            self.chrome_dirty.set(true);
                            self.webview_dirty.set(true);
                            self.full_frames_remaining.set(2);
                            self.needs_present.set(true);
                            return;
                        },
                        0x19 if self.gui.borrow().chrome_wants_keyboard() => {
                            // Ctrl+V in omnibox: paste from Silica desktop clipboard
                            if let Some(text) = self.surface.borrow_mut().clipboard_get() {
                                self.gui.borrow_mut().push_event(egui::Event::Paste(text));
                                self.chrome_dirty.set(true);
                                self.needs_present.set(true);
                                return;
                            }
                        },
                        _ => {},
                    }
                }
                if pressed && alt && usage == 0x07 {
                    // Alt+D: Focus location bar
                    self.gui.borrow_mut().request_focus_location();
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                    return;
                }
                if pressed && usage == 0x3E {
                    // F5: Reload
                    window.queue_user_interface_command(UserInterfaceCommand::Reload);
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                    return;
                }

                if self.gui.borrow().chrome_wants_keyboard() {
                    let mut gui = self.gui.borrow_mut();
                    let emods = silica_mods_to_egui(mods);
                    gui.set_modifiers(emods);
                    if let Some(ek) = hid_usage_to_egui_key(usage) {
                        gui.push_event(egui::Event::Key {
                            key: ek,
                            physical_key: Some(ek),
                            pressed,
                            repeat,
                            modifiers: emods,
                        });
                    }
                    if pressed && !ctrl && !alt {
                        if let Some(c) = char::from_u32(ch).filter(|c| !c.is_control()) {
                            gui.push_event(egui::Event::Text(c.to_string()));
                        }
                    }
                    self.chrome_dirty.set(true);
                    self.needs_present.set(true);
                } else if let Some(wv) = window.active_webview() {
                    wv.notify_input_event(InputEvent::Keyboard(silica_key_to_servo(
                        usage, pressed, repeat, mods, ch,
                    )));
                }
            },
        }
    }

    /// Run `egui` (only when chrome is dirty), render active WebView via `swgl`
    /// straight into the client-lent BGRA8888 back buffer (top-down, zero copy),
    /// overlay chrome, and commit damaged rectangles paced to `SIG_FRAME_DONE`.
    pub fn present(&self, state: &Rc<RunningAppState>, window: &ServoShellWindow) {
        let (w, h, scale, tile) = {
            let surf = self.surface.borrow();
            (surf.width(), surf.height(), surf.scale_factor(), surf.tile())
        };
        if w == 0 || h == 0 {
            return;
        }

        let full_rem = self.full_frames_remaining.get();
        let need_egui = self.chrome_dirty.replace(false)
            || self.gui.borrow().has_pending_events()
            || full_rem > 0
            || self.gui.borrow().toolbar_height_px() == 0;
        let webview_was_dirty = self.webview_dirty.replace(false);

        let mut chrome_changed = false;
        if need_egui {
            let prev_toolbar_h = self.gui.borrow().toolbar_height_px();
            {
                let mut gui = self.gui.borrow_mut();
                gui.set_window_tile(tile);
                gui.run_frame(w, h, scale, state, window);
                chrome_changed = gui.chrome_changed();
            }

            // A window control clicked in the tab strip: the compositor answers a
            // tile change with a configure (drawn on its arrival); Close exits.
            if let Some(control) = self.gui.borrow_mut().take_window_control() {
                self.surface.borrow_mut().activate(control);
                if control == HeaderControl::Close {
                    self.surface.borrow_mut().mark_closed();
                    window.schedule_close();
                    state.schedule_exit();
                    return;
                }
            }

            // Update optical glass region over the browser's tab strip.
            let tab_h = self.gui.borrow().tab_strip_height_px().min(h);
            if tab_h > 0 {
                self.surface.borrow_mut().set_glass_regions(&[WireRect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: tab_h,
                }]);
            } else {
                self.surface.borrow_mut().set_glass_regions(&[]);
            }

            // Publish AccessKit chrome + WebView summary into `silica.ui.A11y`.
            if let Some(a11y_cell) = &self.a11y {
                let ak_update = self.gui.borrow_mut().take_accesskit_update();
                let ctrl_ids = self.gui.borrow().window_control_ids();
                let tb_px = self.gui.borrow().toolbar_height_px();
                let (page_title, page_url) = window
                    .active_webview()
                    .map(|wv| {
                        (
                            wv.page_title().unwrap_or_default(),
                            wv.url().map(|u| u.to_string()).unwrap_or_default(),
                        )
                    })
                    .unwrap_or_default();
                let win_title = if page_title.trim().is_empty() {
                    "Servo".to_owned()
                } else {
                    format!("{page_title} - Servo")
                };
                let mut a11y = a11y_cell.borrow_mut();
                a11y.set_window_control_ids(ctrl_ids);
                a11y.update(
                    ak_update.as_ref(),
                    &win_title,
                    &page_title,
                    &page_url,
                    w,
                    h,
                    tb_px,
                    scale,
                );
            }

            if self.gui.borrow().toolbar_height_px() != prev_toolbar_h {
                self.full_frames_remaining.set(2);
            }
        }

        let toolbar_h = self.gui.borrow().toolbar_height_px().min(h);
        let vp_h = h.saturating_sub(toolbar_h).max(1);
        let vp_size = PhysicalSize::new(w, vp_h);
        if self.rendering_context.size() != vp_size {
            self.rendering_context.resize(vp_size);
            self.full_frames_remaining.set(2);
        }
        if let Some(wv) = window.active_webview() {
            let target_size = Size2D::new(w as f32, vp_h as f32);
            if wv.size() != target_size {
                wv.resize(PhysicalSize::new(w, vp_h));
            }
        }

        // Sync window title & clipboard output with Silica compositor.
        if let Some(wv) = window.active_webview() {
            let title = match wv.page_title() {
                Some(t) if !t.trim().is_empty() => format!("{t} - Servo"),
                _ => "Servo".to_owned(),
            };
            self.surface.borrow_mut().set_title(&title);
        }
        if let Some(clip) = self.gui.borrow_mut().take_clipboard_out() {
            self.surface.borrow_mut().clipboard_set(&clip);
        }

        let full_rem = self.full_frames_remaining.get();
        if !chrome_changed && !webview_was_dirty && full_rem == 0 {
            return;
        }

        // Composite directly into the acquired client-lent BGRA8888 back buffer:
        // 1. Clear only the chrome header band (zero full-screen clear).
        // 2. Render WebView via SWGL straight into `frame.words[toolbar_h * w..]` (top-down, zero copy).
        // 3. Overlay egui chrome (tabs, toolbar, bookmarks, dialogs, status bar).
        // 4. Commit only damaged rectangles, paced to `SIG_FRAME_DONE`.
        {
            let mut surf = self.surface.borrow_mut();
            let dark = surf.dark_theme();
            let bg: u32 = if dark { 0xFF1C1E20 } else { 0xFFFAF8F8 };
            let Some(frame) = surf.frame_mut() else {
                return;
            };
            if (frame.width, frame.height) != (w, h) {
                self.full_frames_remaining.set(2);
                self.needs_present.set(true);
                return;
            }

            // The tab strip starts fully transparent (the compositor's glass shows
            // through it); the rest of the chrome band starts opaque.
            let header_words = (toolbar_h as usize).saturating_mul(w as usize).min(frame.words.len());
            let glass_words = (self.gui.borrow().tab_strip_height_px().min(toolbar_h) as usize)
                .saturating_mul(w as usize)
                .min(header_words);
            frame.words[..glass_words].fill(0);
            frame.words[glass_words..header_words].fill(bg);

            if header_words < frame.words.len() && vp_h > 0 {
                let web_slice = &mut frame.words[header_words..];
                self.rendering_context.with_target_bgra(web_slice, w, vp_h, w, || {
                    window.repaint_webviews();
                });
            }

            self.gui.borrow().paint(frame.into_bytes(), w, h);

            let mut damage = Vec::with_capacity(2);
            if full_rem > 0 || (chrome_changed && webview_was_dirty) {
                damage.push(WireRect { x: 0, y: 0, width: w, height: h });
            } else {
                if chrome_changed && toolbar_h > 0 {
                    damage.push(WireRect { x: 0, y: 0, width: w, height: toolbar_h });
                }
                if webview_was_dirty && vp_h > 0 {
                    damage.push(WireRect {
                        x: 0,
                        y: toolbar_h as i32,
                        width: w,
                        height: vp_h,
                    });
                }
            }
            if damage.is_empty() {
                damage.push(WireRect { x: 0, y: 0, width: w, height: h });
            }

            if surf.commit_damage_paced(&damage) {
                self.refresh_driver.mark_frame_in_flight();
                if full_rem > 0 {
                    self.full_frames_remaining.set(full_rem - 1);
                }
            }
        }
    }
}

impl PlatformWindow for SilicaWindow {
    fn id(&self) -> ServoShellWindowId {
        self.id
    }

    fn screen_geometry(&self) -> ScreenGeometry {
        let surf = self.surface.borrow();
        let (sw, sh) = surf.screen_size();
        let (w, h) = (surf.width(), surf.height());
        let screen_size = DeviceIntSize::new(sw as i32, sh as i32);
        let window_rect = DeviceIntRect::from_size(DeviceIntSize::new(w as i32, h as i32));
        ScreenGeometry {
            size: screen_size,
            available_size: screen_size,
            window_rect,
        }
    }

    fn device_hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel> {
        Scale::new(self.surface.borrow().scale_factor())
    }

    fn hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel> {
        Scale::new(self.surface.borrow().scale_factor())
    }

    fn get_fullscreen(&self) -> bool {
        false
    }

    fn update_user_interface_state(
        &self,
        _state: &RunningAppState,
        window: &ServoShellWindow,
    ) -> bool {
        let changed = self.gui.borrow_mut().update_webview_data(window);
        if changed {
            self.chrome_dirty.set(true);
            self.needs_present.set(true);
        }
        changed
    }

    fn request_repaint(&self, _window: &ServoShellWindow) {
        self.webview_dirty.set(true);
        self.needs_present.set(true);
    }

    fn request_resize(
        &self,
        _webview: &WebView,
        outer_size: DeviceIntSize,
    ) -> Option<DeviceIntSize> {
        // The window's size is the user's and the compositor's (configure), not
        // the page's: `window.resizeTo` and friends leave it as it is.
        let _ = outer_size;
        None
    }

    fn set_cursor(&self, cursor: Cursor) {
        self.surface.borrow_mut().set_cursor(cursor);
    }

    fn rendering_context(&self) -> Rc<dyn RenderingContext> {
        self.rendering_context.clone()
    }

    fn theme(&self) -> Theme {
        if self.surface.borrow().dark_theme() {
            Theme::Dark
        } else {
            Theme::Light
        }
    }

    fn window_rect(&self) -> DeviceIndependentIntRect {
        let surf = self.surface.borrow();
        let scale = surf.scale_factor();
        DeviceIndependentIntRect::from_size(Size2D::new(
            ((surf.width() as f32) / scale).round() as i32,
            ((surf.height() as f32) / scale).round() as i32,
        ))
    }

    fn has_platform_focus(&self) -> bool {
        self.surface.borrow().focused()
    }

    fn show_embedder_control(&self, webview_id: WebViewId, control: EmbedderControl) {
        self.gui
            .borrow_mut()
            .show_embedder_control(webview_id, control);
        self.chrome_dirty.set(true);
        self.needs_present.set(true);
    }

    fn hide_embedder_control(&self, webview_id: WebViewId, control_id: EmbedderControlId) {
        self.gui
            .borrow_mut()
            .hide_embedder_control(webview_id, control_id);
        self.chrome_dirty.set(true);
        self.needs_present.set(true);
    }

    fn dismiss_embedder_controls_for_webview(&self, webview_id: WebViewId) {
        self.gui
            .borrow_mut()
            .dismiss_embedder_controls(webview_id);
        self.chrome_dirty.set(true);
        self.needs_present.set(true);
    }

    fn as_silica_window(&self) -> Option<&SilicaWindow> {
        Some(self)
    }

    fn notify_accessibility_tree_update(&self, _webview: WebView, update: accesskit::TreeUpdate) {
        if let Some(a11y_cell) = &self.a11y {
            a11y_cell.borrow_mut().apply_webview_update(&update);
        }
    }

    fn clipboard_delegate(&self) -> Option<Rc<dyn ClipboardDelegate>> {
        Some(Rc::new(SilicaClipboardDelegate {
            surface: Rc::clone(&self.surface),
        }))
    }
}
