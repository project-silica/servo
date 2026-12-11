/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! `PlatformWindow` implementation for Silica's desktop compositor.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dpi::PhysicalSize;
use euclid::{Point2D, Scale, Size2D};
use servo::{
    Cursor, DeviceIndependentIntRect, DeviceIndependentPixel, DeviceIntRect, DeviceIntSize,
    DevicePixel, DevicePoint, EmbedderControl, EmbedderControlId, InputEvent,
    MouseButton as ServoMouseButton, MouseButtonAction, MouseButtonEvent, MouseLeftViewportEvent,
    MouseMoveEvent, RenderingContext, ScreenGeometry, SilicaRenderingContext, Theme, WebView,
    WebViewId, WheelDelta, WheelEvent, WheelMode,
};
use silica_protocols::ui::events::{MOD_ALT, MOD_CTRL, MOD_SHIFT, UiEvent};
use url::Url;

use crate::running_app_state::{RunningAppState, UserInterfaceCommand};
use crate::silica::gui::SilicaGui;
use crate::silica::keymap::{
    hid_usage_to_egui_key, silica_key_to_servo, silica_mods_to_egui, silica_mods_to_servo,
};
use crate::silica::surface::SilicaSurface;
use crate::window::{PlatformWindow, ServoShellWindow, ServoShellWindowId};

pub struct SilicaWindow {
    id: ServoShellWindowId,
    rendering_context: Rc<SilicaRenderingContext>,
    surface: RefCell<SilicaSurface>,
    gui: RefCell<SilicaGui>,
    pointer_pos: Cell<Point2D<f32, DevicePixel>>,
    needs_present: Cell<bool>,
}

impl SilicaWindow {
    pub fn new(surface: SilicaSurface, initial_url: &Url) -> Self {
        let w = surface.width().max(1);
        let h = surface.height().saturating_sub(96).max(1);
        let dark = surface.dark_theme();
        let rendering_context = Rc::new(
            SilicaRenderingContext::new(PhysicalSize::new(w, h), None)
                .expect("create SilicaRenderingContext"),
        );
        let gui = SilicaGui::new(initial_url, dark);

        Self {
            id: ServoShellWindowId::next(),
            rendering_context,
            surface: RefCell::new(surface),
            gui: RefCell::new(gui),
            pointer_pos: Cell::new(Point2D::zero()),
            needs_present: Cell::new(true),
        }
    }

    pub fn surface_mut(&self) -> std::cell::RefMut<'_, SilicaSurface> {
        self.surface.borrow_mut()
    }

    pub fn take_needs_present(&self) -> bool {
        self.needs_present.replace(false)
    }

    pub fn handle_ui_event(
        &self,
        state: &Rc<RunningAppState>,
        window: &Rc<ServoShellWindow>,
        ev: UiEvent,
    ) {
        match ev {
            UiEvent::Configure {
                width,
                height,
                flags,
            } => {
                let focused = (flags & 1) != 0;
                let dark = (flags & 2) != 0;
                {
                    let mut surf = self.surface.borrow_mut();
                    surf.resize(width, height);
                    surf.set_focused(focused);
                    surf.set_dark_theme(dark);
                }
                self.gui.borrow_mut().set_dark_theme(dark);
                let theme = if dark { Theme::Dark } else { Theme::Light };
                for (_, wv) in window.webviews() {
                    wv.notify_theme_change(theme);
                }
                window.set_needs_update();
                window.set_needs_repaint();
                self.needs_present.set(true);
            },
            UiEvent::Theme { dark } => {
                self.surface.borrow_mut().set_dark_theme(dark);
                self.gui.borrow_mut().set_dark_theme(dark);
                let theme = if dark { Theme::Dark } else { Theme::Light };
                for (_, wv) in window.webviews() {
                    wv.notify_theme_change(theme);
                }
                window.set_needs_repaint();
                self.needs_present.set(true);
            },
            UiEvent::Focus { focused } => {
                self.surface.borrow_mut().set_focused(focused);
                if let Some(wv) = window.active_webview() {
                    wv.set_focused(focused);
                }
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
                let toolbar_h = {
                    let mut gui = self.gui.borrow_mut();
                    gui.set_modifiers(silica_mods_to_egui(mods));
                    gui.push_event(egui::Event::PointerMoved(egui::pos2(fx, fy)));
                    gui.toolbar_height()
                };
                if fy >= toolbar_h && !self.gui.borrow().is_in_chrome(fy) {
                    if let Some(wv) = window.active_webview() {
                        wv.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
                            DevicePoint::new(fx, fy - toolbar_h).into(),
                        )));
                    }
                }
                self.needs_present.set(true);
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
                let egui_mods = silica_mods_to_egui(mods);
                let egui_btn = match button {
                    1 => Some(egui::PointerButton::Primary),
                    2 => Some(egui::PointerButton::Secondary),
                    3 => Some(egui::PointerButton::Middle),
                    _ => None,
                };

                let in_chrome = self.gui.borrow().is_in_chrome(fy);
                let toolbar_h = self.gui.borrow().toolbar_height();

                if in_chrome {
                    let mut gui = self.gui.borrow_mut();
                    gui.set_modifiers(egui_mods);
                    gui.push_event(egui::Event::PointerMoved(egui::pos2(fx, fy)));
                    if let Some(btn) = egui_btn {
                        gui.push_event(egui::Event::PointerButton {
                            pos: egui::pos2(fx, fy),
                            button: btn,
                            pressed,
                            modifiers: egui_mods,
                        });
                    }
                } else {
                    if pressed {
                        self.gui.borrow_mut().clear_chrome_keyboard_focus();
                    }
                    if let Some(wv) = window.active_webview() {
                        if pressed {
                            wv.set_focused(true);
                        }
                        let servo_btn = match button {
                            1 => ServoMouseButton::Primary,
                            2 => ServoMouseButton::Secondary,
                            3 => ServoMouseButton::Auxiliary,
                            _ => ServoMouseButton::Primary,
                        };
                        let action = if pressed {
                            MouseButtonAction::Down
                        } else {
                            MouseButtonAction::Up
                        };
                        wv.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                            action,
                            servo_btn,
                            DevicePoint::new(fx, fy - toolbar_h).into(),
                        )));
                    }
                }
                self.needs_present.set(true);
            },
            UiEvent::PointerWheel { dx, dy, mods } => {
                let pos = self.pointer_pos.get();
                let in_chrome = self.gui.borrow().is_in_chrome(pos.y);
                let toolbar_h = self.gui.borrow().toolbar_height();
                if in_chrome {
                    let mut gui = self.gui.borrow_mut();
                    let emods = silica_mods_to_egui(mods);
                    gui.set_modifiers(emods);
                    gui.push_event(egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta: egui::vec2(dx as f32, dy as f32),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: emods,
                    });
                } else if let Some(wv) = window.active_webview() {
                    let delta = WheelDelta {
                        x: (dx as f64) * 32.0,
                        y: (dy as f64) * 32.0,
                        z: 0.0,
                        mode: WheelMode::DeltaPixel,
                    };
                    wv.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                        delta,
                        DevicePoint::new(pos.x, (pos.y - toolbar_h).max(0.0)).into(),
                        silica_mods_to_servo(mods),
                    )));
                }
                self.needs_present.set(true);
            },
            UiEvent::PointerLeave => {
                self.gui.borrow_mut().push_event(egui::Event::PointerGone);
                if let Some(wv) = window.active_webview() {
                    wv.notify_input_event(InputEvent::MouseLeftViewport(
                        MouseLeftViewportEvent::default(),
                    ));
                }
                self.needs_present.set(true);
            },
            UiEvent::Key {
                usage,
                pressed,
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
                            self.needs_present.set(true);
                            return;
                        },
                        0x0F => {
                            // Ctrl+L: Focus location bar
                            self.gui.borrow_mut().request_focus_location();
                            self.needs_present.set(true);
                            return;
                        },
                        0x15 => {
                            // Ctrl+R: Reload
                            window.queue_user_interface_command(UserInterfaceCommand::Reload);
                            self.needs_present.set(true);
                            return;
                        },
                        0x07 => {
                            // Ctrl+D: Toggle Bookmark / Favorite
                            self.gui.borrow_mut().toggle_active_bookmark(window);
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
                            self.needs_present.set(true);
                            return;
                        },
                        0x19 if self.gui.borrow().chrome_wants_keyboard() => {
                            // Ctrl+V in omnibox: paste from Silica desktop clipboard
                            if let Some(text) = self.surface.borrow_mut().clipboard_get() {
                                self.gui.borrow_mut().push_event(egui::Event::Paste(text));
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
                    self.needs_present.set(true);
                    return;
                }
                if pressed && usage == 0x3E {
                    // F5: Reload
                    window.queue_user_interface_command(UserInterfaceCommand::Reload);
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
                            repeat: false,
                            modifiers: emods,
                        });
                    }
                    if pressed && !ctrl && !alt {
                        if let Some(c) = char::from_u32(ch).filter(|c| !c.is_control()) {
                            gui.push_event(egui::Event::Text(c.to_string()));
                        }
                    }
                } else if let Some(wv) = window.active_webview() {
                    wv.notify_input_event(InputEvent::Keyboard(silica_key_to_servo(
                        usage, pressed, mods, ch,
                    )));
                }
                self.needs_present.set(true);
            },
        }
    }

    /// Run `egui`, paint active WebView via `swgl`, composite chrome + content into the
    /// client-lent BGRA8888 `silica.ui.Surface` framebuffer, and commit to the compositor.
    pub fn present(&self, state: &Rc<RunningAppState>, window: &ServoShellWindow) {
        let (w, h) = {
            let surf = self.surface.borrow();
            (surf.width(), surf.height())
        };
        if w == 0 || h == 0 {
            return;
        }

        // 1. Update egui chrome layout & resize WebView + SWGL context if toolbar height changed.
        self.gui.borrow_mut().run_frame(w, h, state, window);
        let toolbar_h = self.gui.borrow().toolbar_height().round().max(0.0) as u32;
        let vp_h = h.saturating_sub(toolbar_h).max(1);
        let vp_size = PhysicalSize::new(w, vp_h);
        if self.rendering_context.size() != vp_size {
            self.rendering_context.resize(vp_size);
        }
        if let Some(wv) = window.active_webview() {
            let target_size = Size2D::new(w as f32, vp_h as f32);
            if wv.size() != target_size {
                wv.resize(PhysicalSize::new(w, vp_h));
            }
        }

        // 2. Sync window title & clipboard output with Silica compositor.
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

        // 3. Paint WebView into SilicaRenderingContext (SWGL CPU framebuffer).
        window.repaint_webviews();

        // 4. Composite into client-lent BGRA8888 pixel frame:
        //    - Clear background
        //    - Blit SWGL web content below chrome (`y = toolbar_h`)
        //    - Rasterize egui chrome (tabs, toolbar, bookmarks bar, status bar, dialogs)
        {
            let mut surf = self.surface.borrow_mut();
            let dark = surf.dark_theme();
            let bg = if dark {
                [0x20, 0x1E, 0x1C, 0xFF]
            } else {
                [0xF8, 0xF8, 0xFA, 0xFF]
            };
            let pixels = surf.pixels_mut();
            for px in pixels.chunks_exact_mut(4) {
                px.copy_from_slice(&bg);
            }
            let pixels_u32 = unsafe {
                core::slice::from_raw_parts_mut(pixels.as_mut_ptr() as *mut u32, pixels.len() / 4)
            };
            self.rendering_context.blit_to_bgra(
                pixels_u32,
                w as usize,
                0,
                toolbar_h as usize,
                h as usize,
            );
            self.gui.borrow().paint(pixels, w, h);
            surf.commit_full();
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
        Scale::new(1.0)
    }

    fn hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel> {
        Scale::new(1.0)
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
            self.needs_present.set(true);
        }
        changed
    }

    fn request_repaint(&self, _window: &ServoShellWindow) {
        self.needs_present.set(true);
    }

    fn request_resize(
        &self,
        _webview: &WebView,
        outer_size: DeviceIntSize,
    ) -> Option<DeviceIntSize> {
        let w = outer_size.width.max(320) as u32;
        let h = outer_size.height.max(240) as u32;
        let mut surf = self.surface.borrow_mut();
        surf.resize(w, h);
        self.needs_present.set(true);
        Some(DeviceIntSize::new(surf.width() as i32, surf.height() as i32))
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
        DeviceIndependentIntRect::from_size(Size2D::new(surf.width() as i32, surf.height() as i32))
    }

    fn has_platform_focus(&self) -> bool {
        self.surface.borrow().focused()
    }

    fn show_embedder_control(&self, webview_id: WebViewId, control: EmbedderControl) {
        self.gui
            .borrow_mut()
            .show_embedder_control(webview_id, control);
        self.needs_present.set(true);
    }

    fn hide_embedder_control(&self, webview_id: WebViewId, control_id: EmbedderControlId) {
        self.gui
            .borrow_mut()
            .hide_embedder_control(webview_id, control_id);
        self.needs_present.set(true);
    }

    fn dismiss_embedder_controls_for_webview(&self, webview_id: WebViewId) {
        self.gui
            .borrow_mut()
            .dismiss_embedder_controls(webview_id);
        self.needs_present.set(true);
    }

    fn as_silica_window(&self) -> Option<&SilicaWindow> {
        Some(self)
    }
}
