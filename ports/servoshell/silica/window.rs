/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica Glass headed browser window (`SilicaHeadedWindow`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use accesskit::TreeUpdate;
use dpi::PhysicalSize;
use euclid::{Point2D, Scale};
use keyboard_types::{Code, Key, KeyState, Location, Modifiers, NamedKey};
use log::{debug, warn};
use servo::{
    AuthenticationRequest, BluetoothDeviceSelectionRequest, Cursor as ServoCursor,
    DeviceIndependentIntRect, DeviceIndependentPixel, DeviceIntRect, DeviceIntSize, DevicePixel,
    EmbedderControl, EmbedderControlId, EventLoopWaker, ImeEvent, InputEvent, InputEventId,
    InputEventResult, KeyboardEvent, MouseButton, MouseButtonAction, MouseButtonEvent,
    MouseLeftViewportEvent, MouseMoveEvent, NamedCursor, PermissionRequest, RenderingContext,
    ScreenGeometry, SimpleDialog, Theme as ServoTheme, WebView, WebViewId, WebViewPoint,
    WheelDelta, WheelEvent, WheelMode, convert_rect_to_css_pixel,
};
use silica_native::{CapHandle, NativeChannel, grant_slot};
use silica_pkg::app::{SLOT_COMPOSITOR, SLOT_NOTIFY, SLOT_PICKER};
use silica_protocols::session::picker;
use silica_protocols::ui::a11y::Role as SilicaA11yRole;
use silica_protocols::ui::compositor::SurfaceRole;
use silica_protocols::ui::events::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, MOD_ALT, MOD_CTRL, MOD_SHIFT,
    MOD_SUPER, UiEvent,
};
use silica_protocols::ui::notifications;
use silica_protocols::ui::surface::{
    Cursor as SilicaCursor, MaterialKind, MaterialRegion, Rect as WireRect, Tile,
};
use silica_sdk::idl::Array;
use silica_sdk::{A11yNode, A11yTree, NativeSurface, SIG_FRAME_DONE, SurfaceSpec, Theme, ThemeKind};
use silica_ui::draw::fill_rounded_rect;
use silica_ui::font::{FontFamily, GlyphAtlas, Weight, draw_text};
use silica_ui::gamma::{Canvas, Rect as UiRect};
use silica_ui::tokens::Color;
use url::Url;

use crate::parser::location_bar_input_to_url;
use crate::prefs::ServoShellPreferences;
use crate::running_app_state::{RunningAppState, UserInterfaceCommand};
use crate::silica::headless::create_best_rendering_context;
use crate::window::{
    MIN_WINDOW_INNER_SIZE, PlatformWindow, ServoShellWindow, ServoShellWindowId,
    TopLevelWebViewCreationRequest,
};

const CHROME_TOOLBAR_HEIGHT: u32 = 44;
const CHROME_TABBAR_HEIGHT: u32 = 30;
const CHROME_TOTAL_HEIGHT: u32 = CHROME_TOOLBAR_HEIGHT + CHROME_TABBAR_HEIGHT;

struct ChromeState {
    location_text: String,
    location_focused: bool,
    location_dirty: bool,
    experiments_enabled: bool,
    can_go_back: bool,
    can_go_forward: bool,
    is_loading: bool,
    zoom_pct: u32,
    dark_theme: bool,
    focused: bool,
    tile: Tile,
    active_dialog_message: Option<String>,
    pending_simple_dialog: Option<(EmbedderControlId, SimpleDialog)>,
    pending_permission: Option<PermissionRequest>,
    pending_auth: Option<AuthenticationRequest>,
    pending_bluetooth: Option<BluetoothDeviceSelectionRequest>,
    cursor_x: i32,
    cursor_y: i32,
    ime_preedit: String,
    tab_rects: Vec<(UiRect, UiRect, WebViewId, String, bool)>,
}

impl ChromeState {
    fn new(initial_url: &Url) -> Self {
        Self {
            location_text: initial_url.to_string(),
            location_focused: false,
            location_dirty: false,
            experiments_enabled: false,
            can_go_back: false,
            can_go_forward: false,
            is_loading: false,
            zoom_pct: 100,
            dark_theme: true,
            focused: true,
            tile: Tile::Floating,
            active_dialog_message: None,
            pending_simple_dialog: None,
            pending_permission: None,
            pending_auth: None,
            pending_bluetooth: None,
            cursor_x: 0,
            cursor_y: 0,
            ime_preedit: String::new(),
            tab_rects: Vec::new(),
        }
    }

    fn chrome_height(&self) -> u32 {
        if self.tile == Tile::Fullscreen {
            0
        } else {
            CHROME_TOTAL_HEIGHT
        }
    }
}

pub(crate) struct SilicaHeadedWindow {
    id: ServoShellWindowId,
    surface: RefCell<NativeSurface>,
    atlas: RefCell<GlyphAtlas>,
    chrome: RefCell<ChromeState>,
    rendering_context: Rc<dyn RenderingContext>,
    inner_size: Cell<DeviceIntSize>,
    viewport_size: Cell<DeviceIntSize>,
    scale_factor: Cell<f32>,
    dpr_override: Option<f32>,
    dirty: Cell<bool>,
    waker: Box<dyn EventLoopWaker>,
    searchpage: String,
}

impl SilicaHeadedWindow {
    pub(crate) fn new(
        prefs: &ServoShellPreferences,
        waker: Box<dyn EventLoopWaker>,
        initial_url: Url,
    ) -> Option<Rc<Self>> {
        let comp_cap = grant_slot(SLOT_COMPOSITOR as u64);
        if comp_cap == 0 {
            return None;
        }
        let width = prefs.initial_window_size.width.max(480);
        let height = prefs.initial_window_size.height.max(320);

        let spec = SurfaceSpec {
            title: "Servo".into(),
            role: SurfaceRole::Normal,
            min_width: 480,
            min_height: 320,
            glass_height: CHROME_TOTAL_HEIGHT,
        };
        let mut surface = NativeSurface::on(comp_cap, spec, width, height);
        if !surface.connect() {
            warn!("servoshell: compositor connect failed; falling back to headless");
            return None;
        }
        surface.set_glass_height(CHROME_TOTAL_HEIGHT);
        let drag_strip = [WireRect {
            x: 0,
            y: 0,
            width: width.saturating_sub(110),
            height: CHROME_TABBAR_HEIGHT,
        }];
        let mat = [MaterialRegion {
            x: 0,
            y: 0,
            width,
            height: CHROME_TOTAL_HEIGHT,
            radius: 16,
            kind: MaterialKind::Toolbar,
        }];
        surface.set_regions(&drag_strip, &[], &mat);

        let scale = prefs
            .device_pixel_ratio_override
            .unwrap_or_else(|| surface.scale_factor().max(1.0));
        let vp_h = height.saturating_sub(CHROME_TOTAL_HEIGHT).max(100);
        let phys = PhysicalSize::new(
            ((width as f32) * scale).round().max(1.0) as u32,
            ((vp_h as f32) * scale).round().max(1.0) as u32,
        );
        let rendering_context = create_best_rendering_context(phys);

        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Some(Rc::new(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed).into(),
            surface: RefCell::new(surface),
            atlas: RefCell::new(GlyphAtlas::new()),
            chrome: RefCell::new(ChromeState::new(&initial_url)),
            rendering_context,
            inner_size: Cell::new(DeviceIntSize::new(width as i32, height as i32)),
            viewport_size: Cell::new(DeviceIntSize::new(phys.width as i32, phys.height as i32)),
            scale_factor: Cell::new(scale),
            dpr_override: prefs.device_pixel_ratio_override,
            dirty: Cell::new(true),
            waker,
            searchpage: prefs.searchpage.clone(),
        }))
    }

    pub(crate) fn pump_surface_events(&self, state: &RunningAppState, window: &ServoShellWindow) {
        let mut events = Vec::new();
        self.surface.borrow_mut().poll_events(&mut events);
        for ev in events {
            self.handle_ui_event(ev, state, window);
        }
    }

    fn handle_ui_event(
        &self,
        ev: UiEvent,
        state: &RunningAppState,
        window: &ServoShellWindow,
    ) {
        match ev {
            UiEvent::Close => {
                window.schedule_close();
            },
            UiEvent::Configure {
                width,
                height,
                flags,
                scale_pct,
                ..
            } => {
                let new_w = width.max(100);
                let new_h = height.max(100);
                let dark = (flags & silica_protocols::ui::events::CONFIGURE_DARK) != 0;
                let focused = (flags & silica_protocols::ui::events::CONFIGURE_FOCUSED) != 0;
                let tile = silica_sdk::tile_from_configure_flags(flags);
                let scale = self
                    .dpr_override
                    .unwrap_or_else(|| (scale_pct.max(100) as f32) / 100.0);
                self.scale_factor.set(scale);

                let chrome_h = {
                    let mut c = self.chrome.borrow_mut();
                    c.dark_theme = dark;
                    c.focused = focused;
                    c.tile = tile;
                    c.chrome_height()
                };

                self.surface.borrow_mut().set_glass_height(chrome_h);
                let drag_strip = if chrome_h > 0 {
                    vec![WireRect {
                        x: 0,
                        y: 0,
                        width: new_w.saturating_sub(110),
                        height: CHROME_TABBAR_HEIGHT,
                    }]
                } else {
                    vec![]
                };
                let mat = if chrome_h > 0 {
                    vec![MaterialRegion {
                        x: 0,
                        y: 0,
                        width: new_w,
                        height: chrome_h,
                        radius: 16,
                        kind: MaterialKind::Toolbar,
                    }]
                } else {
                    vec![]
                };
                self.surface.borrow_mut().set_regions(&drag_strip, &[], &mat);

                let vp_h = new_h.saturating_sub(chrome_h).max(100);
                self.inner_size
                    .set(DeviceIntSize::new(new_w as i32, new_h as i32));
                let phys_w = ((new_w as f32) * scale).round().max(1.0) as u32;
                let phys_h = ((vp_h as f32) * scale).round().max(1.0) as u32;
                self.viewport_size
                    .set(DeviceIntSize::new(phys_w as i32, phys_h as i32));
                let phys = PhysicalSize::new(phys_w, phys_h);
                self.rendering_context.resize(phys);
                if let Some(wv) = window.active_webview() {
                    wv.resize(phys);
                    wv.notify_theme_change(if dark {
                        ServoTheme::Dark
                    } else {
                        ServoTheme::Light
                    });
                }
                self.dirty.set(true);
            },
            UiEvent::PointerMove { x, y, .. } => {
                let chrome_h = {
                    let mut c = self.chrome.borrow_mut();
                    c.cursor_x = x;
                    c.cursor_y = y;
                    c.chrome_height() as i32
                };
                if y >= chrome_h {
                    if let Some(wv) = window.active_webview() {
                        let pt = self.to_webview_point(x, y - chrome_h);
                        wv.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(pt)));
                    }
                }
            },
            UiEvent::PointerLeave => {
                if let Some(wv) = window.active_webview() {
                    wv.notify_input_event(InputEvent::MouseLeftViewport(
                        MouseLeftViewportEvent::default(),
                    ));
                }
            },
            UiEvent::PointerButton {
                button,
                pressed,
                x,
                y,
                ..
            } => {
                let chrome_h = self.chrome.borrow().chrome_height() as i32;
                if y < chrome_h {
                    if pressed && button == BTN_LEFT {
                        self.handle_chrome_click(x, y, state, window);
                    }
                    return;
                }
                if pressed && button == BTN_LEFT && self.handle_dialog_click(x, y) {
                    self.dirty.set(true);
                    return;
                }
                self.chrome.borrow_mut().location_focused = false;
                if let Some(wv) = window.active_webview() {
                    if pressed && button == BTN_BACK {
                        wv.go_back(1);
                        return;
                    }
                    if pressed && button == BTN_FORWARD {
                        wv.go_forward(1);
                        return;
                    }
                    let mb = match button {
                        BTN_LEFT => MouseButton::Primary,
                        BTN_RIGHT => MouseButton::Secondary,
                        BTN_MIDDLE => MouseButton::Auxiliary,
                        BTN_BACK => MouseButton::Back,
                        BTN_FORWARD => MouseButton::Forward,
                        _ => MouseButton::Other(button),
                    };
                    let action = if pressed {
                        MouseButtonAction::Down
                    } else {
                        MouseButtonAction::Up
                    };
                    let pt = self.to_webview_point(x, y - chrome_h);
                    wv.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                        action, mb, pt,
                    )));
                }
            },
            UiEvent::PointerWheel {
                dx,
                dy,
                dx_120,
                dy_120,
                mods,
            } => {
                let (w_dx, w_dy) = UiEvent::wheel_120(dx, dy, dx_120, dy_120);
                let (cx, cy, chrome_h) = {
                    let c = self.chrome.borrow();
                    (c.cursor_x, c.cursor_y, c.chrome_height() as i32)
                };
                if cy >= chrome_h {
                    if let Some(wv) = window.active_webview() {
                        let pt = self.to_webview_point(cx, cy - chrome_h);
                        let delta = WheelDelta {
                            x: -(w_dx as f64) * 0.5,
                            y: (w_dy as f64) * 0.5,
                            z: 0.0,
                            mode: WheelMode::DeltaPixel,
                        };
                        let kb_mods = silica_mods_to_kb(mods);
                        wv.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                            delta, pt, kb_mods,
                        )));
                    }
                }
            },
            UiEvent::Key {
                usage,
                pressed,
                repeat,
                mods,
                ch,
            } => {
                self.handle_key_event(usage, pressed, repeat, mods, ch, state, window);
            },
            UiEvent::Text { .. } => {
                if let Some(text) = ev.text_str() {
                    self.handle_text_commit(text, window);
                }
            },
            UiEvent::ImePreedit {
                cursor_start,
                cursor_end,
                ..
            } => {
                if let Some(data) = self.surface.borrow_mut().ime_read() {
                    self.chrome.borrow_mut().ime_preedit = data.text.clone();
                    if let Some(wv) = window.active_webview() {
                        wv.notify_input_event(InputEvent::Ime(ImeEvent::Update(
                            data.text,
                            Some((cursor_start as usize, cursor_end as usize)),
                        )));
                    }
                    self.dirty.set(true);
                }
            },
            UiEvent::ImeCommit { .. } => {
                if let Some(data) = self.surface.borrow_mut().ime_read() {
                    self.chrome.borrow_mut().ime_preedit.clear();
                    self.handle_text_commit(&data.text, window);
                    if let Some(wv) = window.active_webview() {
                        wv.notify_input_event(InputEvent::Ime(ImeEvent::Commit(data.text)));
                    }
                }
            },
            UiEvent::ImeCancel => {
                self.chrome.borrow_mut().ime_preedit.clear();
                if let Some(wv) = window.active_webview() {
                    wv.notify_input_event(InputEvent::Ime(ImeEvent::Dismissed));
                }
                self.dirty.set(true);
            },
            UiEvent::ImeDeleteSurrounding { before, after } => {
                if let Some(wv) = window.active_webview() {
                    wv.notify_input_event(InputEvent::Ime(ImeEvent::DeleteSurrounding {
                        before: before as usize,
                        after: after as usize,
                    }));
                }
            },
            UiEvent::DragEnter { .. } | UiEvent::DragMotion { .. } => {
                let _ = self.surface.borrow_mut().drag_accept(true);
            },
            UiEvent::DragLeave => {},
            UiEvent::Drop { .. } => {
                let text = self
                    .surface
                    .borrow_mut()
                    .drag_read("text/uri-list", 4096)
                    .or_else(|| self.surface.borrow_mut().drag_read("text/plain", 4096));
                if let Some(bytes) = text {
                    if let Ok(s) = String::from_utf8(bytes) {
                        let first = s.lines().next().unwrap_or("").trim();
                        if let Some(url) = location_bar_input_to_url(first, &self.searchpage) {
                            window.queue_user_interface_command(UserInterfaceCommand::Go(
                                url.to_string(),
                            ));
                        }
                    }
                }
            },
            UiEvent::A11yPerform { node_id, action } => {
                if let Some(wv) = window.active_webview() {
                    if let Some(tree_id) = wv.accesskit_tree_id() {
                        let ak_action = match action {
                            1 => accesskit::Action::Click,
                            2 => accesskit::Action::Focus,
                            3 => accesskit::Action::ScrollIntoView,
                            _ => accesskit::Action::Click,
                        };
                        state.servo().forward_accessibility_action(accesskit::ActionRequest {
                            action: ak_action,
                            target_tree: tree_id,
                            target_node: accesskit::NodeId(node_id as u64),
                            data: None,
                        });
                    }
                }
            },
        }
    }

    fn handle_chrome_click(
        &self,
        x: i32,
        y: i32,
        state: &RunningAppState,
        window: &ServoShellWindow,
    ) {
        let width = self.inner_size.get().width;
        if y < CHROME_TABBAR_HEIGHT as i32 {
            if x >= width - 34 {
                window.schedule_close();
                return;
            }
            if x >= width - 66 {
                let next_tile = if self.chrome.borrow().tile == Tile::Maximized {
                    Tile::Floating
                } else {
                    Tile::Maximized
                };
                let _ = self.surface.borrow_mut().request_action(next_tile, false);
                return;
            }
            if x >= width - 98 {
                let _ = self
                    .surface
                    .borrow_mut()
                    .request_action(Tile::Minimized, false);
                return;
            }

            let tabs = self.chrome.borrow().tab_rects.clone();
            let mut right_edge = 12i32;
            for (tab_rect, close_rect, wv_id, _, _) in tabs {
                right_edge = tab_rect.x + tab_rect.w as i32 + 6;
                if x >= close_rect.x
                    && x < close_rect.x + close_rect.w as i32
                    && y >= close_rect.y
                    && y < close_rect.y + close_rect.h as i32
                {
                    window.queue_user_interface_command(UserInterfaceCommand::CloseWebView(wv_id));
                    return;
                }
                if x >= tab_rect.x
                    && x < tab_rect.x + tab_rect.w as i32
                    && y >= tab_rect.y
                    && y < tab_rect.y + tab_rect.h as i32
                {
                    window.activate_webview(wv_id);
                    self.dirty.set(true);
                    return;
                }
            }
            if x >= right_edge && x < right_edge + 26 {
                window.queue_user_interface_command(UserInterfaceCommand::NewWebView);
                return;
            }
            if x >= right_edge + 30 && x < right_edge + 56 {
                let url = Url::parse("servo:newtab").unwrap();
                window.queue_user_interface_command(UserInterfaceCommand::NewWindow(
                    TopLevelWebViewCreationRequest::WithUrl(url),
                ));
                return;
            }
            return;
        }

        if (8..34).contains(&x) {
            window.queue_user_interface_command(UserInterfaceCommand::Back);
        } else if (38..64).contains(&x) {
            window.queue_user_interface_command(UserInterfaceCommand::Forward);
        } else if (68..94).contains(&x) {
            window.queue_user_interface_command(UserInterfaceCommand::Reload);
        } else if x >= 104 && x < width - 110 {
            let mut c = self.chrome.borrow_mut();
            c.location_focused = true;
            let _ = self.surface.borrow_mut().set_text_input(
                true,
                112,
                CHROME_TABBAR_HEIGHT as i32 + 10,
                20,
                &c.location_text,
            );
            self.dirty.set(true);
        } else if x >= width - 102 && x < width - 74 {
            if let Some(wv) = window.active_webview() {
                wv.set_page_zoom(1.0);
                self.chrome.borrow_mut().zoom_pct = 100;
                self.dirty.set(true);
            }
        } else if x >= width - 68 && x < width - 40 {
            let enabled = {
                let mut c = self.chrome.borrow_mut();
                c.experiments_enabled = !c.experiments_enabled;
                c.experiments_enabled
            };
            state.set_experimental_preferences_enabled(enabled);
            window.queue_user_interface_command(UserInterfaceCommand::ReloadAll);
            self.dirty.set(true);
        } else if x >= width - 34 {
            window.queue_user_interface_command(UserInterfaceCommand::Go("servo:newtab".into()));
        }
    }

    fn handle_dialog_click(&self, x: i32, y: i32) -> bool {
        let mut c = self.chrome.borrow_mut();
        if c.active_dialog_message.is_none() {
            return false;
        }
        let w = self.inner_size.get().width;
        let box_x = (w - 360) / 2;
        let box_y = CHROME_TOTAL_HEIGHT as i32 + 40;
        let ok_hit = x >= box_x + 250 && x <= box_x + 340 && y >= box_y + 92 && y <= box_y + 124;
        let cancel_hit = x >= box_x + 150 && x <= box_x + 240 && y >= box_y + 92 && y <= box_y + 124;
        if !ok_hit && !cancel_hit {
            return true;
        }
        c.active_dialog_message = None;
        if let Some((_, dlg)) = c.pending_simple_dialog.take() {
            match dlg {
                SimpleDialog::Alert(a) => a.confirm(),
                SimpleDialog::Confirm(cf) => {
                    if ok_hit {
                        cf.confirm();
                    } else {
                        cf.dismiss();
                    }
                },
                SimpleDialog::Prompt(p) => {
                    if ok_hit {
                        p.confirm();
                    } else {
                        p.dismiss();
                    }
                },
            }
        }
        if let Some(perm) = c.pending_permission.take() {
            if ok_hit {
                perm.allow();
            } else {
                perm.deny();
            }
        }
        // Dropping `AuthenticationRequest` automatically cancels it cleanly.
        let _ = c.pending_auth.take();
        if let Some(bt) = c.pending_bluetooth.take() {
            let _ = bt.cancel();
        }
        true
    }

    fn handle_key_event(
        &self,
        usage: u16,
        pressed: bool,
        repeat: bool,
        mods: u8,
        ch: u32,
        _state: &RunningAppState,
        window: &ServoShellWindow,
    ) {
        let ctrl = (mods & MOD_CTRL) != 0;
        let alt = (mods & MOD_ALT) != 0;

        if pressed {
            if usage == 0x29 && self.chrome.borrow().tile == Tile::Fullscreen {
                let _ = self
                    .surface
                    .borrow_mut()
                    .request_action(Tile::Floating, false);
                return;
            }
            if usage == 0x44 {
                let next = if self.chrome.borrow().tile == Tile::Fullscreen {
                    Tile::Floating
                } else {
                    Tile::Fullscreen
                };
                let _ = self.surface.borrow_mut().request_action(next, false);
                return;
            }
            if ctrl {
                match ch as u8 as char {
                    'l' | 'L' => {
                        self.chrome.borrow_mut().location_focused = true;
                        self.dirty.set(true);
                        return;
                    },
                    't' | 'T' => {
                        window.queue_user_interface_command(UserInterfaceCommand::NewWebView);
                        return;
                    },
                    'w' | 'W' => {
                        if let Some(wv) = window.active_webview() {
                            window.queue_user_interface_command(
                                UserInterfaceCommand::CloseWebView(wv.id()),
                            );
                        }
                        return;
                    },
                    'r' | 'R' => {
                        window.queue_user_interface_command(UserInterfaceCommand::Reload);
                        return;
                    },
                    'n' | 'N' => {
                        let url = Url::parse("servo:newtab").unwrap();
                        window.queue_user_interface_command(UserInterfaceCommand::NewWindow(
                            TopLevelWebViewCreationRequest::WithUrl(url),
                        ));
                        return;
                    },
                    '+' | '=' => {
                        if let Some(wv) = window.active_webview() {
                            let mut c = self.chrome.borrow_mut();
                            c.zoom_pct = (c.zoom_pct + 10).min(300);
                            wv.set_page_zoom(c.zoom_pct as f32 / 100.0);
                            self.dirty.set(true);
                        }
                        return;
                    },
                    '-' => {
                        if let Some(wv) = window.active_webview() {
                            let mut c = self.chrome.borrow_mut();
                            c.zoom_pct = c.zoom_pct.saturating_sub(10).max(50);
                            wv.set_page_zoom(c.zoom_pct as f32 / 100.0);
                            self.dirty.set(true);
                        }
                        return;
                    },
                    '0' => {
                        if let Some(wv) = window.active_webview() {
                            self.chrome.borrow_mut().zoom_pct = 100;
                            wv.set_page_zoom(1.0);
                            self.dirty.set(true);
                        }
                        return;
                    },
                    'v' | 'V' if self.chrome.borrow().location_focused => {
                        if let Some(clip) = self.surface.borrow_mut().clipboard_get() {
                            self.chrome.borrow_mut().location_text.push_str(&clip);
                            self.dirty.set(true);
                        }
                        return;
                    },
                    'c' | 'C' if self.chrome.borrow().location_focused => {
                        let text = self.chrome.borrow().location_text.clone();
                        let _ = self.surface.borrow_mut().clipboard_set(&text);
                        return;
                    },
                    _ => {},
                }
            }
            if alt {
                if usage == 0x50 {
                    window.queue_user_interface_command(UserInterfaceCommand::Back);
                    return;
                }
                if usage == 0x4F {
                    window.queue_user_interface_command(UserInterfaceCommand::Forward);
                    return;
                }
            }

            if self.chrome.borrow().location_focused {
                if usage == 0x28 {
                    let input = {
                        let mut c = self.chrome.borrow_mut();
                        c.location_focused = false;
                        c.location_dirty = false;
                        c.location_text.clone()
                    };
                    let _ = self.surface.borrow_mut().set_text_input(false, 0, 0, 0, "");
                    if let Some(url) = location_bar_input_to_url(&input, &self.searchpage) {
                        window.queue_user_interface_command(UserInterfaceCommand::Go(
                            url.to_string(),
                        ));
                    }
                    self.dirty.set(true);
                    return;
                }
                if usage == 0x2A {
                    let mut c = self.chrome.borrow_mut();
                    c.location_text.pop();
                    c.location_dirty = true;
                    self.dirty.set(true);
                    return;
                }
                if usage == 0x29 {
                    self.chrome.borrow_mut().location_focused = false;
                    let _ = self.surface.borrow_mut().set_text_input(false, 0, 0, 0, "");
                    self.dirty.set(true);
                    return;
                }
                if let Some(c_char) = char::from_u32(ch) {
                    if !c_char.is_control() {
                        let mut c = self.chrome.borrow_mut();
                        c.location_text.push(c_char);
                        c.location_dirty = true;
                        self.dirty.set(true);
                        return;
                    }
                }
            }
        }

        if let Some(wv) = window.active_webview() {
            let kb_mods = silica_mods_to_kb(mods);
            let (key, code) = hid_to_key_and_code(usage, ch);
            let kbd = KeyboardEvent::new_without_event(
                if pressed { KeyState::Down } else { KeyState::Up },
                key,
                code,
                Location::Standard,
                kb_mods,
                repeat,
                false,
            );
            wv.notify_input_event(InputEvent::Keyboard(kbd));
        }
    }

    fn handle_text_commit(&self, text: &str, window: &ServoShellWindow) {
        if self.chrome.borrow().location_focused {
            let mut c = self.chrome.borrow_mut();
            c.location_text.push_str(text);
            c.location_dirty = true;
            self.dirty.set(true);
            return;
        }
        if let Some(wv) = window.active_webview() {
            for ch in text.chars() {
                let s = ch.to_string();
                let down = KeyboardEvent::new_without_event(
                    KeyState::Down,
                    Key::Character(s.clone()),
                    Code::Unidentified,
                    Location::Standard,
                    Modifiers::empty(),
                    false,
                    false,
                );
                let up = KeyboardEvent::new_without_event(
                    KeyState::Up,
                    Key::Character(s),
                    Code::Unidentified,
                    Location::Standard,
                    Modifiers::empty(),
                    false,
                    false,
                );
                wv.notify_input_event(InputEvent::Keyboard(down));
                wv.notify_input_event(InputEvent::Keyboard(up));
            }
        }
    }

    fn to_webview_point(&self, x: i32, y: i32) -> WebViewPoint {
        let s = self.scale_factor.get();
        WebViewPoint::Device(Point2D::new(x as f32 * s, y as f32 * s))
    }

    pub(crate) fn present_if_dirty(&self, window: &ServoShellWindow) {
        if !self.dirty.replace(false) {
            return;
        }
        window.repaint_webviews();

        let vp = self.viewport_size.get();
        let img = self
            .rendering_context
            .read_to_image(DeviceIntRect::from_size(vp));

        let mut surface = self.surface.borrow_mut();
        let Some((pixels, surf_w, surf_h)) = surface.frame() else {
            return;
        };

        let dark = self.chrome.borrow().dark_theme;
        let theme = silica_ui::tokens::theme(if dark {
            ThemeKind::DarkPrism
        } else {
            ThemeKind::DaylightQuartz
        });
        let chrome_h = self.chrome.borrow().chrome_height();

        if chrome_h > 0 {
            let mut canvas = Canvas::new(pixels, surf_w, surf_h, surf_w);
            let mut atlas = self.atlas.borrow_mut();
            self.draw_chrome(&mut canvas, &mut atlas, theme, surf_w, chrome_h, window);
        }

        if let Some(rgba) = img {
            static LOGGED_FIRST_FRAME: AtomicU64 = AtomicU64::new(0);
            if LOGGED_FIRST_FRAME.swap(1, Ordering::AcqRel) == 0 {
                eprintln!(
                    "servoshell: first Silica Glass frame presented ({}x{}, viewport={}x{})",
                    surf_w,
                    surf_h,
                    rgba.width(),
                    rgba.height()
                );
            }
            let src_w = rgba.width() as usize;
            let src_h = rgba.height() as usize;
            let raw = rgba.as_raw();
            let dst_y0 = chrome_h as usize;
            let copy_w = src_w.min(surf_w as usize);
            let copy_h = src_h.min((surf_h as usize).saturating_sub(dst_y0));
            for y in 0..copy_h {
                let dst_row = (dst_y0 + y) * (surf_w as usize);
                let src_row = y * src_w * 4;
                for x in 0..copy_w {
                    let s = src_row + x * 4;
                    let r = raw[s] as u32;
                    let g = raw[s + 1] as u32;
                    let b = raw[s + 2] as u32;
                    let a = raw[s + 3] as u32;
                    pixels[dst_row + x] = (a << 24) | (r << 16) | (g << 8) | b;
                }
            }
        } else {
            let dst_y0 = chrome_h as usize;
            let bg = theme.surface_primary.to_bgra_u32();
            for p in &mut pixels[(dst_y0 * surf_w as usize)..] {
                *p = bg;
            }
        }

        if let Some(msg) = self.chrome.borrow().active_dialog_message.clone() {
            let mut canvas = Canvas::new(pixels, surf_w, surf_h, surf_w);
            let mut atlas = self.atlas.borrow_mut();
            self.draw_dialog_overlay(&mut canvas, &mut atlas, theme, surf_w, &msg);
        }

        let dmg = [WireRect {
            x: 0,
            y: 0,
            width: surf_w,
            height: surf_h,
        }];
        let _ = surface.present_paced(&dmg, SIG_FRAME_DONE);
    }

    fn draw_chrome(
        &self,
        canvas: &mut Canvas<'_>,
        atlas: &mut GlyphAtlas,
        theme: &Theme,
        w: u32,
        chrome_h: u32,
        window: &ServoShellWindow,
    ) {
        canvas.fill_rect(UiRect::new(0, 0, w, chrome_h), theme.glass_fill);

        let mut tab_rects = Vec::new();
        let active_id = window.active_webview().map(|wv| wv.id());
        let mut tx = 10i32;
        let max_tab_area = (w as i32).saturating_sub(170).max(120);
        let tabs: Vec<(WebViewId, String)> = window
            .webviews()
            .into_iter()
            .map(|(id, wv)| {
                let t = wv
                    .page_title()
                    .filter(|s| !s.is_empty())
                    .or_else(|| wv.url().map(|u| u.to_string()))
                    .unwrap_or_else(|| "New Tab".into());
                (id, t)
            })
            .collect();
        let tab_w = if tabs.is_empty() {
            160
        } else {
            (max_tab_area / tabs.len() as i32).clamp(96, 200)
        };
        for (id, title) in tabs {
            let is_active = Some(id) == active_id;
            let tr = UiRect::new(tx, 4, tab_w as u32, CHROME_TABBAR_HEIGHT - 6);
            let cr = UiRect::new(tx + tab_w - 20, 7, 16, 16);
            let bg = if is_active {
                theme.surface_primary
            } else {
                theme.surface_elevated
            };
            fill_rounded_rect(canvas, tr, 8.0, bg);
            let short: String = title.chars().take(18).collect();
            draw_text(
                canvas,
                atlas,
                tx + 8,
                19,
                FontFamily::Sans,
                12,
                if is_active {
                    Weight::SemiBold
                } else {
                    Weight::Regular
                },
                theme.text_primary,
                &short,
            );
            draw_text(
                canvas,
                atlas,
                cr.x + 4,
                19,
                FontFamily::Sans,
                12,
                Weight::Regular,
                theme.text_secondary,
                "x",
            );
            tab_rects.push((tr, cr, id, title, is_active));
            tx += tab_w + 4;
        }
        self.chrome.borrow_mut().tab_rects = tab_rects;

        fill_rounded_rect(canvas, UiRect::new(tx + 2, 5, 22, 20), 6.0, theme.surface_elevated);
        draw_text(canvas, atlas, tx + 9, 19, FontFamily::Sans, 13, Weight::SemiBold, theme.text_primary, "+");
        fill_rounded_rect(canvas, UiRect::new(tx + 28, 5, 22, 20), 6.0, theme.surface_elevated);
        draw_text(canvas, atlas, tx + 34, 19, FontFamily::Sans, 12, Weight::Regular, theme.text_primary, "[]");

        let wi = w as i32;
        fill_rounded_rect(canvas, UiRect::new(wi - 96, 6, 22, 18), 6.0, theme.surface_elevated);
        draw_text(canvas, atlas, wi - 89, 19, FontFamily::Sans, 12, Weight::Regular, theme.text_primary, "-");
        fill_rounded_rect(canvas, UiRect::new(wi - 64, 6, 22, 18), 6.0, theme.surface_elevated);
        draw_text(canvas, atlas, wi - 58, 19, FontFamily::Sans, 11, Weight::Regular, theme.text_primary, "[]");
        fill_rounded_rect(canvas, UiRect::new(wi - 32, 6, 22, 18), 6.0, theme.status_danger);
        draw_text(canvas, atlas, wi - 25, 19, FontFamily::Sans, 12, Weight::SemiBold, Color::rgb(255, 255, 255), "x");

        let ty = CHROME_TABBAR_HEIGHT as i32;
        let c = self.chrome.borrow();
        let draw_btn = |canvas: &mut Canvas<'_>, atlas: &mut GlyphAtlas, x: i32, lbl: &str, active: bool| {
            fill_rounded_rect(canvas, UiRect::new(x, ty + 8, 26, 28), 7.0, theme.surface_primary);
            draw_text(
                canvas,
                atlas,
                x + 8,
                ty + 26,
                FontFamily::Sans,
                13,
                Weight::SemiBold,
                if active { theme.text_primary } else { theme.text_secondary },
                lbl,
            );
        };
        draw_btn(canvas, atlas, 8, "<", c.can_go_back);
        draw_btn(canvas, atlas, 38, ">", c.can_go_forward);
        draw_btn(canvas, atlas, 68, if c.is_loading { "X" } else { "R" }, true);

        let loc_w = (wi - 214).max(120) as u32;
        let loc_rect = UiRect::new(104, ty + 7, loc_w, 30);
        fill_rounded_rect(
            canvas,
            loc_rect,
            8.0,
            if c.location_focused {
                theme.surface_elevated
            } else {
                theme.surface_primary
            },
        );
        let display_loc = if !c.ime_preedit.is_empty() && c.location_focused {
            format!("{}{}", c.location_text, c.ime_preedit)
        } else {
            c.location_text.clone()
        };
        draw_text(canvas, atlas, 114, ty + 26, FontFamily::Sans, 13, Weight::Regular, theme.text_primary, &display_loc);

        let zoom_lbl = format!("{}%", c.zoom_pct);
        fill_rounded_rect(canvas, UiRect::new(wi - 102, ty + 8, 30, 28), 7.0, theme.surface_primary);
        draw_text(canvas, atlas, wi - 100, ty + 26, FontFamily::Sans, 10, Weight::Regular, theme.text_secondary, &zoom_lbl);
        fill_rounded_rect(
            canvas,
            UiRect::new(wi - 68, ty + 8, 28, 28),
            7.0,
            if c.experiments_enabled { theme.accent_primary } else { theme.surface_primary },
        );
        draw_text(canvas, atlas, wi - 59, ty + 26, FontFamily::Sans, 12, Weight::SemiBold, theme.text_primary, "E");
        fill_rounded_rect(canvas, UiRect::new(wi - 34, ty + 8, 26, 28), 7.0, theme.surface_primary);
        draw_text(canvas, atlas, wi - 25, ty + 26, FontFamily::Sans, 12, Weight::Regular, theme.text_primary, "*");

        canvas.fill_rect(UiRect::new(0, (chrome_h - 1) as i32, w, 1), theme.divider_hairline);
    }

    fn draw_dialog_overlay(
        &self,
        canvas: &mut Canvas<'_>,
        atlas: &mut GlyphAtlas,
        theme: &Theme,
        w: u32,
        msg: &str,
    ) {
        let bx = (w as i32 - 360) / 2;
        let by = CHROME_TOTAL_HEIGHT as i32 + 40;
        fill_rounded_rect(canvas, UiRect::new(bx, by, 360, 140), 12.0, theme.surface_elevated);
        draw_text(canvas, atlas, bx + 18, by + 30, FontFamily::Sans, 14, Weight::SemiBold, theme.text_primary, "Page Dialog");
        let short: String = msg.chars().take(48).collect();
        draw_text(canvas, atlas, bx + 18, by + 62, FontFamily::Sans, 12, Weight::Regular, theme.text_secondary, &short);
        fill_rounded_rect(canvas, UiRect::new(bx + 150, by + 92, 90, 32), 8.0, theme.surface_primary);
        draw_text(canvas, atlas, bx + 174, by + 112, FontFamily::Sans, 12, Weight::Regular, theme.text_primary, "Cancel");
        fill_rounded_rect(canvas, UiRect::new(bx + 250, by + 92, 90, 32), 8.0, theme.accent_primary);
        draw_text(canvas, atlas, bx + 286, by + 112, FontFamily::Sans, 12, Weight::SemiBold, theme.text_on_accent, "OK");
    }
}

impl PlatformWindow for SilicaHeadedWindow {
    fn id(&self) -> ServoShellWindowId {
        self.id
    }

    fn screen_geometry(&self) -> ScreenGeometry {
        let size = self.inner_size.get();
        ScreenGeometry {
            size,
            available_size: size,
            window_rect: DeviceIntRect::from_size(size),
        }
    }

    fn device_hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel> {
        Scale::new(self.scale_factor.get())
    }

    fn hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel> {
        Scale::new(self.dpr_override.unwrap_or_else(|| self.scale_factor.get()))
    }

    fn get_fullscreen(&self) -> bool {
        self.chrome.borrow().tile == Tile::Fullscreen
    }

    fn update_user_interface_state(
        &self,
        _state: &RunningAppState,
        window: &ServoShellWindow,
    ) -> bool {
        let Some(wv) = window.active_webview() else {
            return false;
        };
        let mut c = self.chrome.borrow_mut();
        let mut changed = false;
        if !c.location_dirty && !c.location_focused {
            if let Some(url) = wv.url() {
                let s = url.to_string();
                if c.location_text != s {
                    c.location_text = s;
                    changed = true;
                }
            }
        }
        let back = wv.can_go_back();
        let fwd = wv.can_go_forward();
        let loading = wv.load_status() != servo::LoadStatus::Complete;
        if c.can_go_back != back || c.can_go_forward != fwd || c.is_loading != loading {
            c.can_go_back = back;
            c.can_go_forward = fwd;
            c.is_loading = loading;
            changed = true;
        }
        if let Some(title) = wv.page_title() {
            if !title.is_empty() {
                self.surface
                    .borrow_mut()
                    .set_title(&format!("{title} - Servo"));
            }
        }
        if changed {
            self.dirty.set(true);
        }
        changed
    }

    fn request_repaint(&self, _window: &ServoShellWindow) {
        self.dirty.set(true);
        self.waker.wake();
    }

    fn request_resize(
        &self,
        webview: &WebView,
        outer_size: DeviceIntSize,
    ) -> Option<DeviceIntSize> {
        let clamped = outer_size.max(MIN_WINDOW_INNER_SIZE);
        let chrome_h = self.chrome.borrow().chrome_height() as i32;
        let vp = DeviceIntSize::new(clamped.width, (clamped.height - chrome_h).max(100));
        self.inner_size.set(clamped);
        self.viewport_size.set(vp);
        let phys = PhysicalSize::new(vp.width as u32, vp.height as u32);
        self.rendering_context.resize(phys);
        webview.resize(phys);
        self.dirty.set(true);
        Some(clamped)
    }

    fn set_fullscreen(&self, state: bool) {
        let tile = if state {
            Tile::Fullscreen
        } else {
            Tile::Floating
        };
        let _ = self.surface.borrow_mut().request_action(tile, false);
    }

    fn set_cursor(&self, cursor: ServoCursor) {
        let sc = map_servo_cursor(cursor);
        self.surface.borrow_mut().set_cursor(sc);
    }

    fn rendering_context(&self) -> Rc<dyn RenderingContext> {
        self.rendering_context.clone()
    }

    fn theme(&self) -> ServoTheme {
        if self.chrome.borrow().dark_theme {
            ServoTheme::Dark
        } else {
            ServoTheme::Light
        }
    }

    fn window_rect(&self) -> DeviceIndependentIntRect {
        convert_rect_to_css_pixel(
            DeviceIntRect::from_size(self.inner_size.get()),
            self.hidpi_scale_factor(),
        )
    }

    fn has_platform_focus(&self) -> bool {
        self.chrome.borrow().focused
    }

    fn show_embedder_control(&self, _wv_id: WebViewId, control: EmbedderControl) {
        let id = control.id();
        match control {
            EmbedderControl::FilePicker(mut fp) => {
                let multi = fp.allow_select_multiple();
                let dir_mode = fp.select_directory();
                let waker = self.waker.clone_box();
                let _ = std::thread::Builder::new()
                    .name("silica-file-picker".into())
                    .spawn(move || {
                        let picker_ep = grant_slot(SLOT_PICKER as u64);
                        if picker_ep == 0 {
                            fp.dismiss();
                            waker.wake();
                            return;
                        }
                        let mut client = picker::Client::<NativeChannel, CapHandle>::from(
                            NativeChannel::new(picker_ep),
                        );
                        let mut paths = Vec::new();
                        if dir_mode {
                            if let Ok(item) = client.open_directory() {
                                paths.push(std::path::PathBuf::from(format!(
                                    "/picked/{}",
                                    item.name
                                )));
                            }
                        } else if multi {
                            if let Ok(sess) = client.open_files_session(Array::new(&[])) {
                                for _ in 0..sess.count {
                                    if let Ok(item) = client.next_picked_file(sess.session) {
                                        paths.push(std::path::PathBuf::from(format!(
                                            "/picked/{}",
                                            item.name
                                        )));
                                    }
                                }
                            }
                        } else if let Ok(item) = client.open_file(Array::new(&[])) {
                            paths.push(std::path::PathBuf::from(format!("/picked/{}", item.name)));
                        }
                        if paths.is_empty() {
                            fp.dismiss();
                        } else {
                            fp.select(&paths);
                            fp.submit();
                        }
                        waker.wake();
                    });
            },
            EmbedderControl::SimpleDialog(dlg) => {
                let msg = dlg.message().to_string();
                let mut c = self.chrome.borrow_mut();
                c.active_dialog_message = Some(msg);
                c.pending_simple_dialog = Some((id, dlg));
                self.dirty.set(true);
            },
            EmbedderControl::SelectElement(sel) => {
                sel.submit();
            },
            EmbedderControl::ColorPicker(cp) => {
                cp.submit();
            },
            EmbedderControl::ContextMenu(cm) => {
                cm.dismiss();
            },
            EmbedderControl::InputMethod(im) => {
                let pos = im.position();
                let text = im.text();
                let _ = self.surface.borrow_mut().set_text_input(
                    true,
                    pos.min.x,
                    pos.min.y + self.chrome.borrow().chrome_height() as i32,
                    pos.height().max(16) as u32,
                    &text,
                );
            },
            EmbedderControl::Tooltip(_) => {},
        }
    }

    fn hide_embedder_control(&self, _wv_id: WebViewId, id: EmbedderControlId) {
        let mut c = self.chrome.borrow_mut();
        if c.pending_simple_dialog
            .as_ref()
            .is_some_and(|(cur, _)| *cur == id)
        {
            c.pending_simple_dialog = None;
            c.active_dialog_message = None;
            self.dirty.set(true);
        }
    }

    fn show_permission_dialog(&self, _wv_id: WebViewId, request: PermissionRequest) {
        let msg = format!("Allow {:?} permission?", request.feature());
        let mut c = self.chrome.borrow_mut();
        c.active_dialog_message = Some(msg);
        c.pending_permission = Some(request);
        self.dirty.set(true);
    }

    fn show_http_authentication_dialog(&self, _wv_id: WebViewId, request: AuthenticationRequest) {
        let msg = format!("Authentication required for {}", request.url());
        let mut c = self.chrome.borrow_mut();
        c.active_dialog_message = Some(msg);
        c.pending_auth = Some(request);
        self.dirty.set(true);
    }

    fn show_bluetooth_device_dialog(
        &self,
        _wv_id: WebViewId,
        request: BluetoothDeviceSelectionRequest,
    ) {
        let mut c = self.chrome.borrow_mut();
        c.active_dialog_message = Some("Select Bluetooth Device".into());
        c.pending_bluetooth = Some(request);
        self.dirty.set(true);
    }

    fn notify_input_event_handled(
        &self,
        _webview: &WebView,
        _id: InputEventId,
        _result: InputEventResult,
    ) {
    }

    fn notify_crashed(&self, _wv: WebView, reason: String, _backtrace: Option<String>) {
        warn!("servoshell: WebView crashed: {reason}");
        let notify_ep = grant_slot(SLOT_NOTIFY as u64);
        if notify_ep != 0 {
            let mut client = notifications::Client::<NativeChannel, CapHandle>::from(
                NativeChannel::new(notify_ep),
            );
            let _ = client.post("Servo Tab Crashed", &reason, Array::new(&[]), "browser");
        }
    }

    fn as_headed_window(&self) -> Option<&SilicaHeadedWindow> {
        Some(self)
    }

    fn notify_accessibility_tree_update(&self, _wv: WebView, update: TreeUpdate) {
        let mut tree = A11yTree::new();
        for (node_id, node) in update.nodes {
            let name = node
                .label()
                .or_else(|| node.value())
                .unwrap_or("")
                .to_string();
            let role = match node.role() {
                accesskit::Role::Button => SilicaA11yRole::Button,
                accesskit::Role::TextInput | accesskit::Role::Search => {
                    SilicaA11yRole::TextInput
                },
                accesskit::Role::Tab => SilicaA11yRole::Tab,
                accesskit::Role::TabList => SilicaA11yRole::TabList,
                accesskit::Role::List => SilicaA11yRole::List,
                accesskit::Role::ListItem => SilicaA11yRole::ListItem,
                accesskit::Role::Table => SilicaA11yRole::Table,
                accesskit::Role::Row => SilicaA11yRole::Row,
                accesskit::Role::CheckBox | accesskit::Role::Switch => SilicaA11yRole::Toggle,
                accesskit::Role::Slider => SilicaA11yRole::Slider,
                accesskit::Role::Window | accesskit::Role::RootWebArea => SilicaA11yRole::Window,
                _ => SilicaA11yRole::Label,
            };
            let bounds = node.bounds().unwrap_or_default();
            tree.push(A11yNode {
                id: node_id.0 as u32,
                parent: 0,
                role,
                name,
                value: node.value().unwrap_or("").to_string(),
                state_flags: 0,
                bounds: UiRect::new(
                    bounds.x0 as i32,
                    bounds.y0 as i32,
                    (bounds.x1 - bounds.x0).max(0.0) as u32,
                    (bounds.y1 - bounds.y0).max(0.0) as u32,
                ),
                actions: 0,
            });
        }
        debug!("servoshell: pushing a11y tree update to silica.ui.A11y");
        let _ = self.surface.borrow_mut().push_a11y_tree(&tree);
    }
}

fn silica_mods_to_kb(mods: u8) -> Modifiers {
    let mut kb = Modifiers::empty();
    if (mods & MOD_SHIFT) != 0 {
        kb |= Modifiers::SHIFT;
    }
    if (mods & MOD_CTRL) != 0 {
        kb |= Modifiers::CONTROL;
    }
    if (mods & MOD_ALT) != 0 {
        kb |= Modifiers::ALT;
    }
    if (mods & MOD_SUPER) != 0 {
        kb |= Modifiers::META;
    }
    kb
}

fn map_servo_cursor(cursor: ServoCursor) -> SilicaCursor {
    let ServoCursor::Named(named) = cursor else {
        return SilicaCursor::Default;
    };
    match named {
        NamedCursor::Default => SilicaCursor::Default,
        NamedCursor::Text => SilicaCursor::Text,
        NamedCursor::Pointer => SilicaCursor::Pointer,
        NamedCursor::Grab => SilicaCursor::Grab,
        NamedCursor::Grabbing => SilicaCursor::Grabbing,
        NamedCursor::EwResize => SilicaCursor::ResizeEw,
        NamedCursor::NsResize => SilicaCursor::ResizeNs,
        NamedCursor::NwseResize => SilicaCursor::ResizeNwse,
        NamedCursor::NeswResize => SilicaCursor::ResizeNesw,
        NamedCursor::NotAllowed => SilicaCursor::NotAllowed,
        NamedCursor::ContextMenu => SilicaCursor::ContextMenu,
        NamedCursor::Help => SilicaCursor::Help,
        NamedCursor::Progress => SilicaCursor::Progress,
        NamedCursor::Wait => SilicaCursor::Wait,
        NamedCursor::Cell => SilicaCursor::Cell,
        NamedCursor::Crosshair => SilicaCursor::Crosshair,
        NamedCursor::VerticalText => SilicaCursor::VerticalText,
        NamedCursor::Alias => SilicaCursor::Alias,
        NamedCursor::Copy => SilicaCursor::Copy,
        NamedCursor::Move => SilicaCursor::MoveCursor,
        NamedCursor::NoDrop => SilicaCursor::NoDrop,
        NamedCursor::AllScroll => SilicaCursor::AllScroll,
        NamedCursor::ColResize => SilicaCursor::ColResize,
        NamedCursor::RowResize => SilicaCursor::RowResize,
        NamedCursor::NResize => SilicaCursor::NResize,
        NamedCursor::EResize => SilicaCursor::EResize,
        NamedCursor::SResize => SilicaCursor::SResize,
        NamedCursor::WResize => SilicaCursor::WResize,
        NamedCursor::NeResize => SilicaCursor::NeResize,
        NamedCursor::NwResize => SilicaCursor::NwResize,
        NamedCursor::SeResize => SilicaCursor::SeResize,
        NamedCursor::SwResize => SilicaCursor::SwResize,
        NamedCursor::ZoomIn => SilicaCursor::ZoomIn,
        NamedCursor::ZoomOut => SilicaCursor::ZoomOut,
        NamedCursor::None => SilicaCursor::None,
    }
}

fn hid_to_key_and_code(usage: u16, ch: u32) -> (Key, Code) {
    match usage {
        0x28 => (Key::Named(NamedKey::Enter), Code::Enter),
        0x29 => (Key::Named(NamedKey::Escape), Code::Escape),
        0x2A => (Key::Named(NamedKey::Backspace), Code::Backspace),
        0x2B => (Key::Named(NamedKey::Tab), Code::Tab),
        0x4C => (Key::Named(NamedKey::Delete), Code::Delete),
        0x4A => (Key::Named(NamedKey::Home), Code::Home),
        0x4D => (Key::Named(NamedKey::End), Code::End),
        0x4B => (Key::Named(NamedKey::PageUp), Code::PageUp),
        0x4E => (Key::Named(NamedKey::PageDown), Code::PageDown),
        0x4F => (Key::Named(NamedKey::ArrowRight), Code::ArrowRight),
        0x50 => (Key::Named(NamedKey::ArrowLeft), Code::ArrowLeft),
        0x51 => (Key::Named(NamedKey::ArrowDown), Code::ArrowDown),
        0x52 => (Key::Named(NamedKey::ArrowUp), Code::ArrowUp),
        _ => {
            if let Some(c) = char::from_u32(ch) {
                if !c.is_control() {
                    return (Key::Character(c.to_string()), Code::Unidentified);
                }
            }
            (Key::Named(NamedKey::Unidentified), Code::Unidentified)
        },
    }
}
