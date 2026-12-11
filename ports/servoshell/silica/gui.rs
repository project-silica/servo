/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Real upstream `egui 0.38` browser chrome for ServoShell on Silica:
//! - Multi-tab bar with live favicons, close buttons, middle-click close, `+` new tab
//! - Navigation toolbar: Back, Forward, Reload/Stop, Omnibox (`Ctrl+L`), Bookmark star (`*`), Zoom
//! - Persistent Bookmarks / Favorites bar (`/profile/bookmarks.json`, atomic save)
//! - Status bar (hovered link URL) and JS `alert`/`confirm`/`prompt` dialogs
//! - Automatic theme sync with Silica's `Daylight Quartz` / `Dark Prism`

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use dpi::PhysicalSize;
use egui::text::{CCursor, CCursorRange};
use egui::text_edit::TextEditState;
use egui::{
    Button, Color32, FontData, FontDefinitions, FontFamily, Id, Key, Label, Order, Panel,
    PointerButton, RawInput, Rect, Vec2,
};
use euclid::Length;
use log::info;
use servo::{
    DeviceIndependentPixel, EmbedderControl, EmbedderControlId, Image, LoadStatus, PixelFormat,
    SimpleDialog, WebView, WebViewId,
};
use url::Url;

use crate::running_app_state::{RunningAppState, UserInterfaceCommand};
use crate::silica::bookmarks::ProfileStore;
use crate::silica::egui_raster::EguiSoftwareRasterizer;
use crate::window::{ServoShellWindow, TopLevelWebViewCreationRequest};

pub struct ActiveSimpleDialog {
    pub id: EmbedderControlId,
    pub webview_id: WebViewId,
    pub dialog: SimpleDialog,
    pub prompt_input: String,
}

pub struct SilicaGui {
    ctx: egui::Context,
    rasterizer: EguiSoftwareRasterizer,
    start_time: Instant,
    pending_events: Vec<egui::Event>,
    modifiers: egui::Modifiers,
    dark_theme: bool,

    toolbar_height: Length<f32, DeviceIndependentPixel>,
    location: String,
    location_dirty: bool,
    focus_location_requested: bool,
    load_status: LoadStatus,
    status_text: Option<String>,
    can_go_back: bool,
    can_go_forward: bool,
    zoom_pct: u32,
    chrome_has_keyboard_focus: bool,

    favicon_textures: HashMap<WebViewId, (egui::TextureHandle, egui::load::SizedTexture)>,
    pub profile: ProfileStore,
    last_recorded_url: String,
    active_dialog: Option<ActiveSimpleDialog>,
    clipboard_out: Option<String>,
    last_primitives: Vec<egui::epaint::ClippedPrimitive>,
}

impl SilicaGui {
    pub fn new(initial_url: &Url, dark_theme: bool) -> Self {
        let ctx = egui::Context::default();
        ctx.set_fonts(configure_silica_fonts());
        apply_theme(&ctx, dark_theme);

        Self {
            ctx,
            rasterizer: EguiSoftwareRasterizer::default(),
            start_time: Instant::now(),
            pending_events: Vec::new(),
            modifiers: egui::Modifiers::NONE,
            dark_theme,
            toolbar_height: Length::new(96.0),
            location: initial_url.to_string(),
            location_dirty: false,
            focus_location_requested: false,
            load_status: LoadStatus::Complete,
            status_text: None,
            can_go_back: false,
            can_go_forward: false,
            zoom_pct: 100,
            chrome_has_keyboard_focus: false,
            favicon_textures: HashMap::new(),
            profile: ProfileStore::load(),
            last_recorded_url: String::new(),
            active_dialog: None,
            clipboard_out: None,
            last_primitives: Vec::new(),
        }
    }

    pub fn toolbar_height(&self) -> f32 {
        self.toolbar_height.get()
    }

    pub fn is_in_chrome(&self, y: f32) -> bool {
        self.active_dialog.is_some() || y < self.toolbar_height.get()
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

    pub fn set_modifiers(&mut self, mods: egui::Modifiers) {
        self.modifiers = mods;
    }

    pub fn push_event(&mut self, ev: egui::Event) {
        self.pending_events.push(ev);
    }

    pub fn take_clipboard_out(&mut self) -> Option<String> {
        self.clipboard_out.take()
    }

    pub fn show_embedder_control(&mut self, webview_id: WebViewId, control: EmbedderControl) {
        let id = control.id();
        if let EmbedderControl::SimpleDialog(dialog) = control {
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
        }
    }

    pub fn hide_embedder_control(&mut self, webview_id: WebViewId, control_id: EmbedderControlId) {
        if let Some(active) = &self.active_dialog {
            if active.webview_id == webview_id && active.id == control_id {
                self.active_dialog = None;
            }
        }
    }

    pub fn dismiss_embedder_controls(&mut self, webview_id: WebViewId) {
        if let Some(active) = &self.active_dialog {
            if active.webview_id == webview_id {
                self.active_dialog = None;
            }
        }
    }

    /// Synchronize toolbar/tab state from the active `WebView`. Returns `true` if UI changed.
    pub fn update_webview_data(&mut self, window: &ServoShellWindow) -> bool {
        let Some(webview) = window.active_webview() else {
            return false;
        };
        let mut changed = false;

        let url_str = webview.url().map(|u| u.to_string()).unwrap_or_default();
        if !self.location_dirty && self.location != url_str {
            self.location = url_str.clone();
            changed = true;
        }
        if self.load_status != webview.load_status() {
            self.load_status = webview.load_status();
            changed = true;
        }
        if self.load_status == LoadStatus::Complete
            && !url_str.is_empty()
            && self.last_recorded_url != url_str
        {
            self.last_recorded_url = url_str.clone();
            let title = webview.page_title().unwrap_or_default();
            self.profile.record_visit(&title, &url_str);
        }

        let status = webview.status_text();
        if self.status_text != status {
            self.status_text = status;
            changed = true;
        }
        let can_back = webview.can_go_back();
        if self.can_go_back != can_back {
            self.can_go_back = can_back;
            changed = true;
        }
        let can_fwd = webview.can_go_forward();
        if self.can_go_forward != can_fwd {
            self.can_go_forward = can_fwd;
            changed = true;
        }
        changed
    }

    /// Toggle bookmark for the active tab (used by both the Star button and `Ctrl+D`).
    pub fn toggle_active_bookmark(&mut self, window: &ServoShellWindow) {
        if let Some(webview) = window.active_webview() {
            let url = webview.url().map(|u| u.to_string()).unwrap_or_else(|| self.location.clone());
            let title = webview.page_title().unwrap_or_default();
            self.profile.toggle_bookmark(&title, &url);
        }
    }

    /// Run one `egui` layout/input pass, resize the active `WebView` to the content rect below
    /// the chrome, apply texture deltas, and store tessellated primitives for painting.
    pub fn run_frame(
        &mut self,
        width: u32,
        height: u32,
        state: &Rc<RunningAppState>,
        window: &ServoShellWindow,
    ) {
        let raw_input = RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width as f32, height as f32),
            )),
            time: Some(self.start_time.elapsed().as_secs_f64()),
            events: std::mem::take(&mut self.pending_events),
            ..Default::default()
        };

        let mut new_toolbar_height = self.toolbar_height.get();
        let mut content_size = (width.max(1), height.saturating_sub(96).max(1));
        let mut bookmark_nav: Option<String> = None;
        let mut bookmark_new_tab: Option<String> = None;
        let mut bookmark_remove: Option<String> = None;
        let mut toggle_star = false;
        let mut zoom_delta: i32 = 0;
        let mut zoom_reset = false;

        let active_url = window
            .active_webview()
            .and_then(|w| w.url().map(|u| u.to_string()))
            .unwrap_or_else(|| self.location.clone());
        let is_bookmarked = self.profile.is_bookmarked(&active_url);

        let full_output = self.ctx.run_ui(raw_input, |ui| {
            let ctx = ui.ctx().clone();
            load_pending_favicons(&ctx, window, &mut self.favicon_textures);

            // 1. Tab Strip (real upstream ServoShell multi-tab bar with favicons, close X, + new tab)
            let tabs_frame = egui::Frame::default()
                .fill(ui.style().visuals.extreme_bg_color)
                .inner_margin(egui::Margin::symmetric(6, 4));
            Panel::top("tabs").frame(tabs_frame).show(ui, |ui| {
                egui::ScrollArea::horizontal()
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for (id, webview) in window.webviews() {
                                let favicon = self
                                    .favicon_textures
                                    .get(&id)
                                    .map(|(_, tex)| *tex);
                                draw_browser_tab(ui, window, webview, favicon);
                            }
                            if ui
                                .add(toolbar_button("+"))
                                .on_hover_text("New Tab (Ctrl+T)")
                                .clicked()
                            {
                                window.queue_user_interface_command(UserInterfaceCommand::NewWebView);
                            }
                        });
                    });
            });

            // 2. Navigation Toolbar (Back, Forward, Reload/Stop, Omnibox, Bookmark Star, Zoom, Experimental)
            let nav_frame = egui::Frame::default()
                .fill(ui.style().visuals.window_fill)
                .inner_margin(egui::Margin::symmetric(6, 4));
            let nav_resp = Panel::top("toolbar").frame(nav_frame).show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(self.can_go_back, toolbar_button("<"))
                        .on_hover_text("Back")
                        .clicked()
                    {
                        self.location_dirty = false;
                        window.queue_user_interface_command(UserInterfaceCommand::Back);
                    }
                    if ui
                        .add_enabled(self.can_go_forward, toolbar_button(">"))
                        .on_hover_text("Forward")
                        .clicked()
                    {
                        self.location_dirty = false;
                        window.queue_user_interface_command(UserInterfaceCommand::Forward);
                    }
                    match self.load_status {
                        LoadStatus::Started | LoadStatus::HeadParsed => {
                            let _ = ui.add(toolbar_button("X")).on_hover_text("Loading...");
                        },
                        LoadStatus::Complete | LoadStatus::Stopped => {
                            if ui
                                .add(toolbar_button("R"))
                                .on_hover_text("Reload (Ctrl+R)")
                                .clicked()
                            {
                                self.location_dirty = false;
                                window.queue_user_interface_command(UserInterfaceCommand::Reload);
                            }
                        },
                    }
                    ui.add_space(4.0);

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut exp = state.experimental_preferences_enabled();
                        if ui
                            .toggle_value(&mut exp, "Exp")
                            .on_hover_text("Experimental web platform preferences")
                            .clicked()
                        {
                            state.set_experimental_preferences_enabled(exp);
                            self.location_dirty = false;
                            window.queue_user_interface_command(UserInterfaceCommand::ReloadAll);
                        }

                        if ui
                            .add(toolbar_button("+"))
                            .on_hover_text("Zoom In")
                            .clicked()
                        {
                            zoom_delta = 1;
                        }
                        if ui
                            .add(Button::new(format!("{}%", self.zoom_pct)).frame(false))
                            .on_hover_text("Reset Zoom")
                            .clicked()
                        {
                            zoom_reset = true;
                        }
                        if ui
                            .add(toolbar_button("-"))
                            .on_hover_text("Zoom Out")
                            .clicked()
                        {
                            zoom_delta = -1;
                        }

                        let star_text = if is_bookmarked { "★" } else { "☆" };
                        let star_color = if is_bookmarked {
                            Color32::from_rgb(235, 175, 30)
                        } else {
                            ui.visuals().text_color()
                        };
                        if ui
                            .add(
                                Button::new(egui::RichText::new(star_text).color(star_color))
                                    .frame(false)
                                    .min_size(Vec2::new(24.0, 22.0)),
                            )
                            .on_hover_text(if is_bookmarked {
                                "Remove Bookmark (Ctrl+D)"
                            } else {
                                "Add Bookmark (Ctrl+D)"
                            })
                            .clicked()
                        {
                            toggle_star = true;
                        }

                        let location_id = Id::unique("location_input");
                        let location_field = ui.add_sized(
                            ui.available_size(),
                            egui::TextEdit::singleline(&mut self.location)
                                .id(location_id)
                                .hint_text("Search or enter address"),
                        );
                        if self.focus_location_requested {
                            self.focus_location_requested = false;
                            location_field.request_focus();
                        }
                        if location_field.changed() {
                            self.location_dirty = true;
                        }
                        if location_field.gained_focus() {
                            if let Some(mut te) = TextEditState::load(ui.ctx(), location_id) {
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
                            window.queue_user_interface_command(UserInterfaceCommand::Go(
                                self.location.clone(),
                            ));
                        }
                    });
                });
            });
            new_toolbar_height = nav_resp.response.rect.max.y;

            // 3. Bookmarks / Favorites Bar (persisted in /profile/bookmarks.json)
            let bm_frame = egui::Frame::default()
                .fill(ui.style().visuals.panel_fill)
                .inner_margin(egui::Margin::symmetric(6, 3));
            let bm_resp = Panel::top("bookmarks").frame(bm_frame).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Favorites:")
                            .small()
                            .color(ui.visuals().weak_text_color()),
                    );
                    if self.profile.bookmarks.is_empty() {
                        ui.label(
                            egui::RichText::new("Click ☆ or press Ctrl+D to save a page")
                                .small()
                                .color(ui.visuals().weak_text_color()),
                        );
                    } else {
                        for bm in &self.profile.bookmarks {
                            let resp = ui
                                .add(
                                    Button::new(
                                        egui::RichText::new(truncate_with_ellipsis(&bm.title, 20))
                                            .small(),
                                    )
                                    .corner_radius(4),
                                )
                                .on_hover_text(format!("{}\n(Right-click to remove)", bm.url));
                            if resp.clicked() {
                                bookmark_nav = Some(bm.url.clone());
                            } else if resp.middle_clicked() {
                                bookmark_new_tab = Some(bm.url.clone());
                            } else if resp.secondary_clicked() {
                                bookmark_remove = Some(bm.url.clone());
                            }
                        }
                    }
                });
            });
            new_toolbar_height = bm_resp.response.rect.max.y;

            let webview_rect = ui.available_rect_before_wrap();
            content_size = (
                webview_rect.width().max(1.0) as u32,
                webview_rect.height().max(1.0) as u32,
            );

            // 4. Active JS Dialog (alert / confirm / prompt)
            if let Some(active) = &mut self.active_dialog {
                let mut close_action: Option<bool> = None;
                egui::Window::new("Page Dialog")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                    .show(&ctx, |ui| {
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

            // 5. Status Bar overlay (hovered link URL)
            if let Some(status) = &self.status_text {
                if !status.is_empty() {
                    egui::Area::new(Id::unique("status_bar"))
                        .order(Order::Foreground)
                        .fixed_pos(egui::pos2(4.0, (height as f32 - 22.0).max(new_toolbar_height)))
                        .show(&ctx, |ui| {
                            egui::Frame::popup(ui.style()).show(ui, |ui| {
                                ui.add(Label::new(
                                    egui::RichText::new(truncate_with_ellipsis(status, 96)).small(),
                                ));
                            });
                        });
                }
            }
        });

        self.toolbar_height = Length::new(new_toolbar_height);
        self.chrome_has_keyboard_focus = self.ctx.egui_wants_keyboard_input();

        if toggle_star {
            self.toggle_active_bookmark(window);
        }
        if let Some(url) = bookmark_nav {
            self.location = url.clone();
            self.location_dirty = false;
            window.queue_user_interface_command(UserInterfaceCommand::Go(url));
        }
        if let Some(url_str) = bookmark_new_tab {
            if let Ok(url) = Url::parse(&url_str) {
                let wv = window.create_toplevel_webview(
                    state.clone(),
                    TopLevelWebViewCreationRequest::WithUrl(url),
                );
                window.activate_webview(wv.id());
            }
        }
        if let Some(url) = bookmark_remove {
            self.profile.remove_bookmark(&url);
        }
        if zoom_delta != 0 || zoom_reset {
            if let Some(wv) = window.active_webview() {
                if zoom_reset {
                    self.zoom_pct = 100;
                    wv.set_page_zoom(1.0);
                } else {
                    let next = (self.zoom_pct as i32 + zoom_delta * 10).clamp(50, 250) as u32;
                    self.zoom_pct = next;
                    wv.set_page_zoom(next as f32 / 100.0);
                }
            }
        }

        // Resize active WebView whenever the viewport below the chrome changed.
        if let Some(webview) = window.active_webview() {
            let target = PhysicalSize::new(content_size.0, content_size.1);
            let cur = webview.size();
            if cur.width as u32 != target.width || cur.height as u32 != target.height {
                webview.resize(target);
            }
        }

        // Capture any clipboard copy command emitted by egui (e.g. Ctrl+C in omnibox).
        for cmd in &full_output.platform_output.commands {
            if let egui::OutputCommand::CopyText(text) = cmd {
                self.clipboard_out = Some(text.clone());
            }
        }

        self.rasterizer.apply_textures_delta(&full_output.textures_delta);
        self.last_primitives = self
            .ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
    }

    /// Paint the latest tessellated `egui` chrome onto `dst_bgra` (`width x height`).
    pub fn paint(&self, dst_bgra: &mut [u8], width: u32, height: u32) {
        self.rasterizer
            .paint(dst_bgra, width, height, 1.0, &self.last_primitives);
    }
}

fn toolbar_button(text: &str) -> Button<'_> {
    Button::new(text).frame(false).min_size(Vec2::new(22.0, 22.0))
}

fn truncate_with_ellipsis(input: &str, max_length: usize) -> String {
    if input.chars().count() > max_length {
        let truncated: String = input.chars().take(max_length.saturating_sub(1)).collect();
        format!("{truncated}...")
    } else {
        input.to_owned()
    }
}

fn draw_browser_tab(
    ui: &mut egui::Ui,
    window: &ServoShellWindow,
    webview: WebView,
    favicon_texture: Option<egui::load::SizedTexture>,
) {
    let label = match (webview.page_title(), webview.url()) {
        (Some(title), _) if !title.is_empty() => title,
        (_, Some(url)) => url.to_string(),
        _ => "New Tab".into(),
    };
    let active = window.active_webview().map(|w| w.id()) == Some(webview.id());
    let bg = if active {
        ui.visuals().window_fill
    } else {
        ui.visuals().faint_bg_color
    };

    let mut tab_frame = egui::Frame::NONE
        .fill(bg)
        .corner_radius(4)
        .inner_margin(egui::Margin::symmetric(6, 3))
        .begin(ui);
    {
        tab_frame.content_ui.horizontal(|ui| {
            if let Some(favicon) = favicon_texture {
                ui.add(
                    egui::Image::from_texture(favicon)
                        .fit_to_exact_size(egui::vec2(14.0, 14.0))
                        .bg_fill(Color32::TRANSPARENT),
                );
            }
            let tab = ui.add(
                Button::selectable(active, truncate_with_ellipsis(&label, 22)).frame(false),
            );
            let close_btn = ui.add(Button::new("x").frame(false));
            if close_btn.clicked()
                || close_btn.clicked_by(PointerButton::Middle)
                || tab.clicked_by(PointerButton::Middle)
            {
                window.queue_user_interface_command(UserInterfaceCommand::CloseWebView(
                    webview.id(),
                ));
            } else if !active && tab.clicked() {
                window.activate_webview(webview.id());
            }
        });
    }
    tab_frame.end(ui);
}

fn apply_theme(ctx: &egui::Context, dark: bool) {
    if dark {
        ctx.set_visuals(egui::Visuals::dark());
    } else {
        ctx.set_visuals(egui::Visuals::light());
    }
}

fn configure_silica_fonts() -> FontDefinitions {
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
                prop.insert(0, name.to_owned());
            }
            info!("Loaded Silica UI font: {name} from {path_str}");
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
