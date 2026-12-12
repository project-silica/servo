/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Upstream `servoshell` `egui` browser UI on Silica OS.
//!
//! Renders the standard upstream `servoshell` chrome (matching `desktop/gui.rs`):
//! - Row 1 (`Panel::top("toolbar")`): Back (`⏴`), Forward (`⏵`), Reload (`↻`) / Stop (`X`),
//!   location bar (`Ctrl+L` / `Alt+D`), and experimental preferences toggle (`☢`).
//! - Row 2 (`Panel::top("tabs")`): horizontal tab strip with favicons, close buttons (`X`),
//!   middle-click close, `+` New Tab, and `⊞` New Window.
//! - Status bar tooltip at bottom-right of the WebView, hover tooltips, and JS dialogs.
//!
//! Positioned below Silica's canonical 36 px frosted-glass window header
//! (`silica_sdk::ui::chrome::WINDOW_HEADER_H`) so the compositor owns the window titlebar
//! (drag, double-click maximize, window controls) and Servo receives 100% of clicks on its
//! toolbar, tabs, `+` button, and web content.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dpi::PhysicalSize;
use egui::text::{CCursor, CCursorRange};
use egui::text_edit::TextEditState;
use egui::{
    Button, Color32, FontData, FontDefinitions, FontFamily, Id, Key, Label, LayerId, Modal, Order,
    Panel, RawInput, Rect, Role, Vec2, WidgetInfo,
};
use euclid::Length;
use log::{info, warn};
use servo::{
    DeviceIndependentPixel, EmbedderControl, EmbedderControlId, Image, LoadStatus, PixelFormat,
    SimpleDialog, WebView, WebViewId,
};
use url::Url;

use crate::running_app_state::{RunningAppState, UserInterfaceCommand};
use crate::silica::egui_raster::EguiSoftwareRasterizer;
use crate::window::{ServoShellWindow, TopLevelWebViewCreationRequest};

const TOOLTIP_DELAY: Duration = Duration::from_millis(500);

pub struct ActiveSimpleDialog {
    pub id: EmbedderControlId,
    pub webview_id: WebViewId,
    pub dialog: SimpleDialog,
    pub prompt_input: String,
}

pub struct ActiveTooltip {
    pub id: EmbedderControlId,
    pub webview_id: WebViewId,
    pub text: String,
    pub shown_at: Instant,
}

/// Summary of what changed in `update_webview_data`.
#[derive(Clone, Copy, Debug, Default)]
pub struct UiStateDelta {
    pub chrome_changed: bool,
    pub active_switched: bool,
}

pub struct SilicaGui {
    ctx: egui::Context,
    rasterizer: EguiSoftwareRasterizer,
    start_time: Instant,
    pending_events: Vec<egui::Event>,
    dark_theme: bool,

    toolbar_height: Length<f32, DeviceIndependentPixel>,
    scale_factor: f32,
    location: String,
    location_dirty: bool,
    focus_location_requested: bool,
    load_status: LoadStatus,
    status_text: Option<String>,
    tooltip: Option<ActiveTooltip>,
    can_go_back: bool,
    can_go_forward: bool,
    chrome_has_keyboard_focus: bool,

    /// Snapshot of `(WebViewId, tab label)` + active tab ID so tab creation, closure,
    /// switching, or title updates always trigger a chrome redraw.
    tab_snapshot: Vec<(WebViewId, String)>,
    active_webview_id: Option<WebViewId>,

    favicon_textures: HashMap<WebViewId, (egui::TextureHandle, egui::load::SizedTexture)>,
    active_dialog: Option<ActiveSimpleDialog>,
    clipboard_out: Option<String>,
    last_primitives: Vec<egui::epaint::ClippedPrimitive>,
    last_accesskit_update: Option<accesskit::TreeUpdate>,
    last_primitives_hash: u64,
    chrome_changed: bool,
}

impl SilicaGui {
    pub fn new(initial_url: &Url, dark_theme: bool) -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        ctx.set_fonts(configure_fonts());
        ctx.options_mut(|options| {
            options.zoom_with_keyboard = false;
            options.fallback_theme = egui::Theme::Light;
        });
        apply_theme(&ctx, dark_theme);

        Self {
            ctx,
            rasterizer: EguiSoftwareRasterizer::default(),
            start_time: Instant::now(),
            pending_events: Vec::new(),
            dark_theme,
            toolbar_height: Length::new(0.0),
            scale_factor: 1.0,
            location: initial_url.to_string(),
            location_dirty: false,
            focus_location_requested: false,
            load_status: LoadStatus::Complete,
            status_text: None,
            tooltip: None,
            can_go_back: false,
            can_go_forward: false,
            chrome_has_keyboard_focus: false,
            tab_snapshot: Vec::new(),
            active_webview_id: None,
            favicon_textures: HashMap::new(),
            active_dialog: None,
            clipboard_out: None,
            last_primitives: Vec::new(),
            last_accesskit_update: None,
            last_primitives_hash: 0,
            chrome_changed: true,
        }
    }

    /// Toolbar + tab strip height in physical pixels (derived from `egui` layout).
    pub fn toolbar_height_px(&self) -> u32 {
        (self.toolbar_height.get() * self.scale_factor)
            .round()
            .max(0.0) as u32
    }

    /// Toolbar + tab strip height in physical pixels as `f32`.
    pub fn toolbar_height(&self) -> f32 {
        self.toolbar_height.get() * self.scale_factor
    }

    /// Whether a y-coordinate relative to the top of `egui`'s viewport (below Silica's
    /// 36 px window header) lies over Servo's chrome or an active modal dialog.
    pub fn is_in_chrome(&self, y_below_header_px: f32) -> bool {
        self.active_dialog.is_some() || y_below_header_px < self.toolbar_height()
    }

    pub fn has_pending_events(&self) -> bool {
        !self.pending_events.is_empty() || self.focus_location_requested
    }

    pub fn take_accesskit_update(&mut self) -> Option<accesskit::TreeUpdate> {
        self.last_accesskit_update.take()
    }

    pub fn chrome_changed(&self) -> bool {
        self.chrome_changed
    }

    pub fn chrome_wants_keyboard(&self) -> bool {
        self.active_dialog.is_some() || self.chrome_has_keyboard_focus
    }

    pub fn request_focus_location(&mut self) {
        self.focus_location_requested = true;
        self.chrome_has_keyboard_focus = true;
    }

    pub fn clear_chrome_keyboard_focus(&mut self) {
        self.chrome_has_keyboard_focus = false;
        self.ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
    }

    pub fn set_dark_theme(&mut self, dark: bool) {
        if self.dark_theme != dark {
            self.dark_theme = dark;
            apply_theme(&self.ctx, dark);
        }
    }

    pub fn window_fill_bgra(&self) -> u32 {
        let [r, g, b, _] = self.ctx.global_style().visuals.window_fill.to_array();
        u32::from_le_bytes([b, g, r, 0xFF])
    }

    pub fn set_modifiers(&mut self, _mods: egui::Modifiers) {}

    pub fn push_event(&mut self, ev: egui::Event) {
        self.pending_events.push(ev);
    }

    pub fn take_clipboard_out(&mut self) -> Option<String> {
        self.clipboard_out.take()
    }

    pub fn show_embedder_control(&mut self, webview_id: WebViewId, control: EmbedderControl) {
        let id = control.id();
        match control {
            EmbedderControl::SimpleDialog(dialog) => {
                let prompt_input = match &dialog {
                    SimpleDialog::Prompt(p) => p.current_value().to_owned(),
                    _ => String::new(),
                };
                self.active_dialog = Some(ActiveSimpleDialog {
                    id,
                    webview_id,
                    dialog,
                    prompt_input,
                });
            },
            EmbedderControl::Tooltip(tooltip) => {
                self.tooltip = Some(ActiveTooltip {
                    id: tooltip.id,
                    webview_id,
                    text: tooltip.text,
                    shown_at: Instant::now(),
                });
            },
            _ => {},
        }
    }

    pub fn hide_embedder_control(&mut self, webview_id: WebViewId, control_id: EmbedderControlId) {
        if let Some(active) = &self.active_dialog {
            if active.webview_id == webview_id && active.id == control_id {
                self.active_dialog = None;
            }
        }
        if let Some(tip) = &self.tooltip {
            if tip.id == control_id {
                self.tooltip = None;
            }
        }
    }

    pub fn dismiss_embedder_controls(&mut self, webview_id: WebViewId) {
        if let Some(active) = &self.active_dialog {
            if active.webview_id == webview_id {
                self.active_dialog = None;
            }
        }
        if let Some(tip) = &self.tooltip {
            if tip.webview_id == webview_id {
                self.tooltip = None;
            }
        }
    }

    /// Synchronize toolbar/tab state from `ServoShellWindow`.
    pub fn update_webview_data(&mut self, window: &ServoShellWindow) -> UiStateDelta {
        let mut delta = UiStateDelta::default();

        let new_active_id = window.active_webview().map(|w| w.id());
        if self.active_webview_id != new_active_id {
            self.active_webview_id = new_active_id;
            self.location_dirty = false;
            delta.chrome_changed = true;
            delta.active_switched = true;
        }

        let new_tabs: Vec<(WebViewId, String)> = window
            .webviews()
            .into_iter()
            .map(|(id, wv)| (id, tab_label(&wv)))
            .collect();
        if self.tab_snapshot != new_tabs {
            self.tab_snapshot = new_tabs;
            delta.chrome_changed = true;
        }

        let Some(webview) = window.active_webview() else {
            return delta;
        };

        let load_status = webview.load_status();
        if self.load_status != load_status {
            self.load_status = load_status;
            self.location_dirty = false;
            delta.chrome_changed = true;
        }

        let url_str = webview.url().map(|u| u.to_string()).unwrap_or_default();
        if !self.location_dirty && self.location != url_str {
            self.location = url_str;
            delta.chrome_changed = true;
        }

        let status = webview.status_text();
        if self.status_text != status {
            self.status_text = status;
            delta.chrome_changed = true;
        }

        let can_back = webview.can_go_back();
        if self.can_go_back != can_back {
            self.can_go_back = can_back;
            delta.chrome_changed = true;
        }

        let can_fwd = webview.can_go_forward();
        if self.can_go_forward != can_fwd {
            self.can_go_forward = can_fwd;
            delta.chrome_changed = true;
        }

        delta
    }

    /// Run one `egui` layout/input pass for the area below Silica's window header
    /// (`width x avail_height` in physical pixels).
    pub fn run_frame(
        &mut self,
        width: u32,
        avail_height: u32,
        scale_factor: f32,
        state: &Rc<RunningAppState>,
        window: &ServoShellWindow,
    ) {
        let ppp = scale_factor.clamp(1.0, 4.0);
        self.scale_factor = ppp;
        self.ctx.set_pixels_per_point(ppp);
        let logical_w = (width as f32) / ppp;
        let logical_h = (avail_height as f32) / ppp;

        let raw_input = RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(logical_w, logical_h),
            )),
            time: Some(self.start_time.elapsed().as_secs_f64()),
            events: std::mem::take(&mut self.pending_events),
            ..Default::default()
        };

        let mut new_toolbar_height = self.toolbar_height.get();

        let full_output = self.ctx.run_ui(raw_input, |ui| {
            let ctx = ui.ctx().clone();
            load_pending_favicons(&ctx, window, &mut self.favicon_textures);

            // 1. Upstream ServoShell Navigation Toolbar (matches `desktop/gui.rs`).
            let frame = egui::Frame::default()
                .fill(ui.style().visuals.window_fill)
                .inner_margin(4.0);
            Panel::top("toolbar").frame(frame).show(ui, |ui| {
                ui.allocate_ui_with_layout(
                    ui.available_size(),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let back_button =
                            ui.add_enabled(self.can_go_back, toolbar_button("⏴"));
                        back_button.widget_info(|| {
                            let mut info = WidgetInfo::new(Role::Button);
                            info.label = Some("Back".into());
                            info
                        });
                        if back_button.clicked() {
                            self.location_dirty = false;
                            window.queue_user_interface_command(UserInterfaceCommand::Back);
                        }

                        let forward_button =
                            ui.add_enabled(self.can_go_forward, toolbar_button("⏵"));
                        forward_button.widget_info(|| {
                            let mut info = WidgetInfo::new(Role::Button);
                            info.label = Some("Forward".into());
                            info
                        });
                        if forward_button.clicked() {
                            self.location_dirty = false;
                            window.queue_user_interface_command(UserInterfaceCommand::Forward);
                        }

                        match self.load_status {
                            LoadStatus::Started | LoadStatus::HeadParsed => {
                                let stop_button = ui.add(toolbar_button("X"));
                                stop_button.widget_info(|| {
                                    let mut info = WidgetInfo::new(Role::Button);
                                    info.label = Some("Stop".into());
                                    info
                                });
                                if stop_button.clicked() {
                                    warn!("Do not support stop yet.");
                                }
                            },
                            LoadStatus::Complete | LoadStatus::Stopped => {
                                let reload_button = ui.add(toolbar_button("↻"));
                                reload_button.widget_info(|| {
                                    let mut info = WidgetInfo::new(Role::Button);
                                    info.label = Some("Reload".into());
                                    info
                                });
                                if reload_button.clicked() {
                                    self.location_dirty = false;
                                    window.queue_user_interface_command(
                                        UserInterfaceCommand::Reload,
                                    );
                                }
                            },
                        }
                        ui.add_space(2.0);

                        ui.allocate_ui_with_layout(
                            ui.available_size(),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let mut experimental_preferences_enabled =
                                    state.experimental_preferences_enabled();
                                let prefs_toggle = ui
                                    .toggle_value(&mut experimental_preferences_enabled, "☢")
                                    .on_hover_text("Enable experimental prefs");
                                prefs_toggle.widget_info(|| {
                                    let mut info = WidgetInfo::new(Role::Button);
                                    info.label =
                                        Some("Enable experimental preferences".into());
                                    info.selected = Some(experimental_preferences_enabled);
                                    info
                                });
                                if prefs_toggle.clicked() {
                                    state.set_experimental_preferences_enabled(
                                        experimental_preferences_enabled,
                                    );
                                    self.location_dirty = false;
                                    window.queue_user_interface_command(
                                        UserInterfaceCommand::ReloadAll,
                                    );
                                }

                                let location_id = Id::unique("location_input");
                                let location_field = ui.add_sized(
                                    ui.available_size(),
                                    egui::TextEdit::singleline(&mut self.location)
                                        .id(location_id)
                                        .hint_text("Search or enter address"),
                                );

                                if location_field.changed() {
                                    self.location_dirty = true;
                                }
                                if self.focus_location_requested {
                                    self.focus_location_requested = false;
                                    location_field.request_focus();
                                }
                                if location_field.gained_focus() {
                                    if let Some(mut te) =
                                        TextEditState::load(ui.ctx(), location_id)
                                    {
                                        te.cursor.set_char_range(Some(CCursorRange::two(
                                            CCursor::new(0),
                                            CCursor::new(self.location.chars().count()),
                                        )));
                                        te.store(ui.ctx(), location_id);
                                    }
                                }
                                if location_field.lost_focus()
                                    && ui.input(|i| i.key_pressed(Key::Enter))
                                {
                                    self.location_dirty = false;
                                    window.queue_user_interface_command(
                                        UserInterfaceCommand::Go(self.location.clone()),
                                    );
                                }
                            },
                        );
                    },
                );
            });

            // 2. Upstream ServoShell Tab Strip (below toolbar, matching `desktop/gui.rs`).
            let outer = Panel::top("tabs").show(ui, |ui| {
                egui::ScrollArea::horizontal()
                    .scroll_bar_visibility(
                        egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                    )
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            ui.available_size(),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                for (id, webview) in window.webviews() {
                                    let favicon = self
                                        .favicon_textures
                                        .get(&id)
                                        .map(|(_, tex)| *tex);
                                    draw_browser_tab(ui, window, webview, favicon);
                                }

                                let new_tab_button = ui.add(toolbar_button("+"));
                                new_tab_button.widget_info(|| {
                                    let mut info = WidgetInfo::new(Role::Button);
                                    info.label = Some("New tab".into());
                                    info
                                });
                                if new_tab_button.clicked() {
                                    window.queue_user_interface_command(
                                        UserInterfaceCommand::NewWebView,
                                    );
                                }

                                let new_window_button = ui.add(toolbar_button("⊞"));
                                new_window_button.widget_info(|| {
                                    let mut info = WidgetInfo::new(Role::Button);
                                    info.label = Some("New window".into());
                                    info
                                });
                                if new_window_button.clicked() {
                                    let url = Url::parse("servo:newtab")
                                        .expect("'servo:newtab' should be valid");
                                    window.queue_user_interface_command(
                                        UserInterfaceCommand::NewWindow(
                                            TopLevelWebViewCreationRequest::WithUrl(url),
                                        ),
                                    );
                                }
                            },
                        );
                    });
            });
            new_toolbar_height = outer.response.rect.max.y;

            let webview_rect = ui.available_rect_before_wrap();

            // 3. Active JS Dialog (alert / confirm / prompt).
            if let Some(active) = &mut self.active_dialog {
                let mut close_action: Option<bool> = None;
                Modal::new(Id::unique("page_dialog")).show(&ctx, |ui| {
                    ui.set_min_width(220.0);
                    match &active.dialog {
                        SimpleDialog::Alert(a) => {
                            ui.label(a.message());
                            ui.add_space(8.0);
                            if ui.button("OK").clicked() {
                                close_action = Some(true);
                            }
                        },
                        SimpleDialog::Confirm(c) => {
                            ui.label(c.message());
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui.button("OK").clicked() {
                                    close_action = Some(true);
                                }
                                if ui.button("Cancel").clicked() {
                                    close_action = Some(false);
                                }
                            });
                        },
                        SimpleDialog::Prompt(p) => {
                            ui.label(p.message());
                            ui.text_edit_singleline(&mut active.prompt_input);
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui.button("OK").clicked() {
                                    close_action = Some(true);
                                }
                                if ui.button("Cancel").clicked() {
                                    close_action = Some(false);
                                }
                            });
                        },
                    }
                });
                if let Some(accepted) = close_action {
                    if let Some(active) = self.active_dialog.take() {
                        match active.dialog {
                            SimpleDialog::Alert(a) => a.confirm(),
                            SimpleDialog::Confirm(c) => {
                                if accepted {
                                    c.confirm();
                                } else {
                                    c.dismiss();
                                }
                            },
                            SimpleDialog::Prompt(mut p) => {
                                if accepted {
                                    p.set_current_value(&active.prompt_input);
                                    p.confirm();
                                } else {
                                    p.dismiss();
                                }
                            },
                        }
                    }
                }
            }

            // 4. Status Bar & WebView Hover Tooltip (matching `desktop/gui.rs`).
            if let Some(status_text) = &self.status_text {
                if !status_text.is_empty() {
                    egui::Tooltip::always_open(
                        ctx.clone(),
                        LayerId::new(Order::Tooltip, Id::unique("tooltip")),
                        Id::unique("tooltip layer"),
                        webview_rect.right_bottom(),
                    )
                    .show(|ui| ui.add(Label::new(status_text.clone()).extend()));
                }
            }

            if let Some(tooltip) = &self.tooltip {
                if tooltip.shown_at.elapsed() >= TOOLTIP_DELAY {
                    egui::Tooltip::always_open(
                        ctx.clone(),
                        LayerId::new(Order::Tooltip, Id::unique("embedder_tooltip")),
                        Id::unique("embedder tooltip layer"),
                        webview_rect.right_bottom(),
                    )
                    .at_pointer()
                    .show(|ui| ui.add(Label::new(tooltip.text.clone()).extend()));
                }
            }
        });

        self.toolbar_height = Length::new(new_toolbar_height);
        self.chrome_has_keyboard_focus = self.ctx.egui_wants_keyboard_input();

        if let Some(webview) = window.active_webview() {
            let tb_px = self.toolbar_height_px();
            let target = PhysicalSize::new(width.max(1), avail_height.saturating_sub(tb_px).max(1));
            let cur = webview.size();
            if cur.width as u32 != target.width || cur.height as u32 != target.height {
                webview.resize(target);
            }
        }

        for cmd in &full_output.platform_output.commands {
            if let egui::OutputCommand::CopyText(text) = cmd {
                self.clipboard_out = Some(text.clone());
            }
        }

        if let Some(ak) = full_output.platform_output.accesskit_update {
            self.last_accesskit_update = Some(ak);
        }

        let textures_changed = !full_output.textures_delta.is_empty();
        self.rasterizer
            .apply_textures_delta(&full_output.textures_delta);
        let primitives = self
            .ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
        let prim_hash = fingerprint_primitives(&primitives);
        self.chrome_changed = textures_changed || prim_hash != self.last_primitives_hash;
        self.last_primitives_hash = prim_hash;
        self.last_primitives = primitives;
    }

    /// Paint the latest tessellated `egui` chrome onto `dst_bgra` (`width x height`),
    /// shifted below Silica's `y_offset_px` window header.
    pub fn paint(&self, dst_bgra: &mut [u8], width: u32, height: u32, y_offset_px: i32) {
        self.rasterizer.paint(
            dst_bgra,
            width,
            height,
            y_offset_px,
            self.scale_factor,
            &self.last_primitives,
        );
    }
}

fn tab_label(webview: &WebView) -> String {
    match (webview.page_title(), webview.url()) {
        (Some(title), _) if !title.is_empty() => title,
        (_, Some(url)) => url.to_string(),
        _ => "New Tab".into(),
    }
}

fn fingerprint_primitives(primitives: &[egui::epaint::ClippedPrimitive]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(&mut h, primitives.len() as u64);
    for p in primitives {
        mix(&mut h, p.clip_rect.min.x.to_bits() as u64);
        mix(&mut h, p.clip_rect.min.y.to_bits() as u64);
        mix(&mut h, p.clip_rect.max.x.to_bits() as u64);
        mix(&mut h, p.clip_rect.max.y.to_bits() as u64);
        if let egui::epaint::Primitive::Mesh(mesh) = &p.primitive {
            mix(&mut h, mesh.indices.len() as u64);
            mix(&mut h, mesh.vertices.len() as u64);
            for v in &mesh.vertices {
                mix(&mut h, v.pos.x.to_bits() as u64);
                mix(&mut h, v.pos.y.to_bits() as u64);
                let [r, g, b, a] = v.color.to_array();
                mix(&mut h, u32::from_le_bytes([r, g, b, a]) as u64);
            }
        }
    }
    h
}

fn toolbar_button(text: &str) -> Button<'_> {
    Button::new(text)
        .frame(false)
        .min_size(Vec2 { x: 20.0, y: 20.0 })
}

fn truncate_with_ellipsis(input: &str, max_length: usize) -> String {
    if input.chars().count() > max_length {
        let truncated: String = input.chars().take(max_length.saturating_sub(1)).collect();
        format!("{truncated}…")
    } else {
        input.to_owned()
    }
}

/// Draws a browser tab matching upstream `ports/servoshell/desktop/gui.rs::Gui::browser_tab`.
fn draw_browser_tab(
    ui: &mut egui::Ui,
    window: &ServoShellWindow,
    webview: WebView,
    favicon_texture: Option<egui::load::SizedTexture>,
) {
    let label = tab_label(&webview);
    let inactive_bg_color = ui.visuals().window_fill;
    let active_bg_color = ui.visuals().widgets.active.weak_bg_fill;
    let active = window.active_webview().map(|w| w.id()) == Some(webview.id());

    let mut tab_frame = egui::Frame::NONE.corner_radius(4).begin(ui);
    {
        tab_frame.content_ui.add_space(5.0);

        let visuals = tab_frame.content_ui.visuals_mut();
        visuals.widgets.active.bg_stroke.width = 0.0;
        visuals.widgets.hovered.bg_stroke.width = 0.0;
        visuals.widgets.noninteractive.weak_bg_fill = inactive_bg_color;
        visuals.widgets.inactive.weak_bg_fill = inactive_bg_color;
        visuals.widgets.hovered.weak_bg_fill = active_bg_color;
        visuals.widgets.active.weak_bg_fill = active_bg_color;
        visuals.selection.bg_fill = active_bg_color;
        visuals.selection.stroke.color = visuals.widgets.active.fg_stroke.color;
        visuals.widgets.hovered.fg_stroke.color = visuals.widgets.active.fg_stroke.color;
        visuals.widgets.active.expansion = 0.0;
        visuals.widgets.hovered.expansion = 0.0;

        if let Some(favicon) = favicon_texture {
            tab_frame.content_ui.add(
                egui::Image::from_texture(favicon)
                    .fit_to_exact_size(egui::vec2(16.0, 16.0))
                    .bg_fill(Color32::TRANSPARENT),
            );
        }

        let tab = tab_frame
            .content_ui
            .add(Button::selectable(active, truncate_with_ellipsis(&label, 20)).frame(false))
            .on_hover_ui(|ui| {
                ui.label(&label);
            });

        let close_button = tab_frame
            .content_ui
            .add(Button::new("X").fill(Color32::TRANSPARENT));
        close_button.widget_info(|| {
            let mut info = WidgetInfo::new(Role::Button);
            info.label = Some("Close".into());
            info
        });
        if close_button.clicked() || close_button.middle_clicked() || tab.middle_clicked() {
            window.queue_user_interface_command(UserInterfaceCommand::CloseWebView(webview.id()));
        } else if !active && tab.clicked() {
            window.activate_webview(webview.id());
        }
    }

    let response = tab_frame.allocate_space(ui);
    let fill_color = if active || response.hovered() {
        active_bg_color
    } else {
        inactive_bg_color
    };
    tab_frame.frame.fill = fill_color;
    tab_frame.end(ui);
}

fn apply_theme(ctx: &egui::Context, dark: bool) {
    if dark {
        ctx.set_visuals(egui::Visuals::dark());
    } else {
        ctx.set_visuals(egui::Visuals::light());
    }
}

/// Keep `egui`'s built-in fonts first (so upstream icons `⏴`, `⏵`, `↻`, `☢`, `⊞`, `…`
/// render identically to upstream `servoshell`), appending bundled DejaVu Sans as fallback.
fn configure_fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let candidates = [
        ("/bundle/fonts/DejaVuSans.ttf", "DejaVu Sans"),
        ("/bundle/fonts/LiberationSans-Regular.ttf", "Liberation Sans"),
        ("/bundle/fonts/NotoSans-Regular.ttf", "Noto Sans"),
    ];
    for (path_str, name) in candidates {
        let path = Path::new(path_str);
        if let Ok(bytes) = fs::read(path) {
            fonts
                .font_data
                .insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
            if let Some(prop) = fonts.families.get_mut(&FontFamily::Proportional) {
                prop.push(name.to_owned());
            }
            info!("Loaded fallback UI font: {name} from {path_str}");
            break;
        }
    }
    fonts
}

fn embedder_image_to_egui_image(image: &Image) -> egui::ColorImage {
    let width = image.width as usize;
    let height = image.height as usize;

    match image.format {
        PixelFormat::K8 => egui::ColorImage::from_gray([width, height], image.data()),
        PixelFormat::KA8 => {
            let (chunks, _) = image.data().as_chunks::<2>();
            let data: Vec<u8> = chunks
                .iter()
                .flat_map(|p| [p[0], p[0], p[0], p[1]])
                .collect();
            egui::ColorImage::from_rgba_unmultiplied([width, height], &data)
        },
        PixelFormat::RGB8 => egui::ColorImage::from_rgb([width, height], image.data()),
        PixelFormat::RGBA8 => {
            egui::ColorImage::from_rgba_unmultiplied([width, height], image.data())
        },
        PixelFormat::BGRA8 => {
            let (chunks, _) = image.data().as_chunks::<4>();
            let data: Vec<u8> = chunks
                .iter()
                .flat_map(|c| [c[2], c[1], c[0], c[3]])
                .collect();
            egui::ColorImage::from_rgba_unmultiplied([width, height], &data)
        },
    }
}

fn load_pending_favicons(
    ctx: &egui::Context,
    window: &ServoShellWindow,
    texture_cache: &mut HashMap<WebViewId, (egui::TextureHandle, egui::load::SizedTexture)>,
) {
    for id in window.take_pending_favicon_loads() {
        let Some(webview) = window.webview_by_id(id) else {
            continue;
        };
        let Some(favicon) = webview.favicon() else {
            texture_cache.remove(&id);
            continue;
        };
        let egui_image = embedder_image_to_egui_image(&favicon);
        let handle = ctx.load_texture(format!("favicon-{id:?}"), egui_image, Default::default());
        let texture = egui::load::SizedTexture::new(
            handle.id(),
            egui::vec2(favicon.width as f32, favicon.height as f32),
        );
        texture_cache.insert(id, (handle, texture));
    }
}
