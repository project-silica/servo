//! A window: a `silica.ui.Surface` drawn on the GPU, with Silica's window
//! header above the part the program draws.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use cursor_icon::CursorIcon;
use silica_sdk::native::{rights, CapHandle};
use silica_sdk::protocols::ui::compositor::SurfaceRole;
use silica_sdk::protocols::ui::surface::{Cursor as Shape, Rect as WireRect, Tile};
use silica_sdk::ui::a11y::A11yNode;
use silica_sdk::{
    Header, HeaderAction, HeaderControl, HeaderLook, HeaderState, Lost, NativeSurface, SurfaceSpec, UiEvent,
};

use super::event_loop::Waker;
use super::keyboard;
use super::native::NativeWindow;
use super::{compositor_slot, ActiveEventLoop, DeviceId, KeyEventExtra, MonitorHandle, OsError, WindowId};
use crate::cursor::{Cursor, OnlyCursorImage};
use crate::dpi::{PhysicalPosition, PhysicalSize, Position, Size};
use crate::error::{self, NotSupportedError};
use crate::event::{self, ElementState, Ime, Modifiers, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent};
use crate::keyboard::{ModifiersKeys, ModifiersState};
use crate::platform_impl::Fullscreen;
use crate::window::{self, CursorGrabMode, ImePurpose, Theme};

/// Smallest header-and-all window the compositor may configure.
const MIN_SIZE: (u32, u32) = (240, 160);
/// Size of a window whose program did not ask for one, in logical pixels.
const DEFAULT_SIZE: (f64, f64) = (800.0, 600.0);
/// Largest list of dropped files read.
const MAX_DROP_BYTES: usize = 1 << 20;
/// Accessibility ids from here up belong to the header, below to the program.
const HEADER_NODES: u32 = 0xFFFF_FF00;
const UI_BUTTONS: u16 = 5;

/// `silica_window_rect_t`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

/// How a presented frame fared.
pub(super) enum Presented {
    Shown,
    Resized,
    Gone,
}

/// What an image's memory is.
#[derive(Clone, Copy)]
pub(super) enum Memory {
    /// A `silica.gpu.Buffer`, with the virtio format of its pixels.
    Gpu { format: u32 },
    /// A frame of this program.
    Frame,
}

/// One image a graphics driver draws into.
pub(super) struct Image {
    /// Width, height and rows above the picture.
    size: (u32, u32, u32),
    stride: u32,
    memory: Memory,
    buffer: CapHandle,
    pixels: &'static mut [u32],
    /// [`Inner::header_drawn`] when the header was last put into this image.
    header: u64,
}

impl Image {
    /// `pixels` are the image's `top + height` rows, valid until the images
    /// are released ([`Shared::release_images`]).
    pub(super) fn new(
        size: (u32, u32, u32),
        stride: u32,
        memory: Memory,
        buffer: CapHandle,
        pixels: &'static mut [u32],
    ) -> Self {
        Self { size, stride, memory, buffer, pixels, header: 0 }
    }
}

#[derive(Default)]
struct Images {
    /// Names the set (`0`: none yet).
    name: u64,
    images: Vec<Image>,
    /// Which image each of the surface's two buffers is.
    slots: [Option<u32>; 2],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Over {
    Nothing,
    Header,
    Content,
}

/// Everything of the header's picture that is not its hover and press state.
#[derive(Clone, PartialEq, Eq)]
struct Drawn {
    title: String,
    width: u32,
    scale_pct: u32,
    focused: bool,
    dark: bool,
    tile: Tile,
    state: HeaderState,
}

/// What the program was last told, to say only what changed.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Told {
    size: PhysicalSize<u32>,
    scale_pct: u32,
    dark: bool,
    focused: bool,
}

type ActionHandler = Box<dyn Fn(u32, u32) + Send>;

struct Inner {
    surface: NativeSurface,
    header: Header,
    pixels: Vec<u32>,
    drawn: Option<Drawn>,
    /// Counts the pictures of the header.
    header_drawn: u64,
    decorated: bool,
    visible: bool,
    closed: bool,
    images: Images,
    /// Serial of the configure the frame being drawn reflects.
    drawing_for: u64,
    frame_bit: u64,
    /// A frame was presented and is not composited yet.
    frame_pending: bool,
    redraw: bool,
    told: Told,
    /// Where the pointer is and which buttons the program saw go down.
    over: Over,
    pointer: (i32, i32),
    buttons: u32,
    keys_down: Vec<u16>,
    modifiers: ModifiersState,
    modifier_keys: ModifiersKeys,
    cursor: Cursor,
    cursor_visible: bool,
    text_input: Option<(i32, i32, u32)>,
    dragged: Vec<PathBuf>,
    nodes: Vec<A11yNode>,
    actions: Option<ActionHandler>,
    queue: VecDeque<WindowEvent>,
    /// Focus moved since [`Shared::poll`] last looked.
    focus_changed: bool,
}

// SAFETY: the surface's rings and frames are memory this window alone holds;
// nothing in `Inner` is tied to the thread that made it.
unsafe impl Send for Inner {}

pub(crate) struct Shared {
    id: WindowId,
    native: NativeWindow,
    inner: Mutex<Inner>,
    waker: Arc<Waker>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn id(&self) -> WindowId {
        self.id
    }

    /// Take everything the compositor has sent since the last call.
    pub(super) fn poll(self: &Arc<Self>, frames_done: u64, restarted: bool) -> VecDeque<WindowEvent> {
        let mut w = self.lock();
        if restarted {
            // Learn that the old compositor is gone first.
            w.follow();
            w.reconnect();
        }
        if frames_done & w.frame_bit != 0 {
            w.frame_pending = false;
        }
        w.follow();
        let gained = std::mem::take(&mut w.focus_changed) && w.told.focused;
        let events = std::mem::take(&mut w.queue);
        drop(w);
        if gained {
            // The clipboard is the focused window's to use.
            let me: Arc<dyn silica_sdk::clipboard::Clipboard> = self.clone();
            silica_sdk::clipboard::set_focused(Arc::downgrade(&me));
        }
        events
    }

    /// The program asked to draw, and the last frame is on screen: note which
    /// state of the window the new one reflects.
    pub(super) fn begin_frame(&self) -> bool {
        let mut w = self.lock();
        if !w.redraw || w.frame_pending || !w.surface.is_connected() {
            return false;
        }
        w.redraw = false;
        w.drawing_for = w.surface.configured();
        true
    }

    /// The program is about to be told something it may draw at once for.
    pub(super) fn begin_resize(&self) {
        let mut w = self.lock();
        w.drawing_for = w.surface.configured();
    }

    /// Whether a frame can be drawn without waiting for anything.
    pub(super) fn wants_frame(&self) -> bool {
        let w = self.lock();
        w.redraw && !w.frame_pending && w.surface.is_connected()
    }

    pub(super) fn theme(&self) -> Theme {
        theme(self.lock().surface.dark_theme())
    }

    /// Ask the program to close this window.
    pub(super) fn ask_close(&self) {
        self.lock().queue.push_back(WindowEvent::CloseRequested);
    }

    pub(super) fn frame_size(&self) -> (u32, u32, u32) {
        let w = self.lock();
        let size = w.content();
        (size.width, size.height, w.top())
    }

    pub(super) fn set_images(&self, images: Vec<Image>) -> u64 {
        let mut w = self.lock();
        if w.closed {
            return 0;
        }
        let name = w.images.name + 1;
        w.images = Images { name, images, slots: [None; 2] };
        name
    }

    pub(super) fn release_images(&self, name: u64) {
        let mut w = self.lock();
        if w.images.name == name {
            w.images.images.clear();
            w.images.slots = [None; 2];
        }
    }

    pub(super) fn present(&self, name: u64, index: u32, damage: &[Rect]) -> Presented {
        self.lock().present(name, index, damage)
    }
}

impl silica_sdk::clipboard::Clipboard for Shared {
    fn types(&self) -> Option<Vec<String>> {
        self.lock().surface.clipboard_types()
    }

    fn read(&self, mime_type: &str) -> Option<Vec<u8>> {
        self.lock().surface.clipboard_read(mime_type, 1 << 20)
    }

    fn offer(&self, mime_types: &[&str], payload: &[u8]) -> bool {
        self.lock().surface.clipboard_offer(mime_types, payload)
    }
}

impl Inner {
    /// Height of the header in pixels: none on a fullscreen or bare window.
    fn top(&self) -> u32 {
        if self.decorated && self.surface.tile() != Tile::Fullscreen {
            Header::height(self.surface.scale_pct()).min(self.surface.height().saturating_sub(1))
        } else {
            0
        }
    }

    /// Size of what the program draws.
    fn content(&self) -> PhysicalSize<u32> {
        PhysicalSize::new(self.surface.width(), self.surface.height() - self.top())
    }

    fn want_redraw(&mut self) {
        self.redraw = true;
    }

    /// A new compositor is up: make the window again in it.
    fn reconnect(&mut self) {
        if self.closed || !self.visible || self.surface.is_connected() {
            return;
        }
        self.images.slots = [None; 2];
        self.frame_pending = false;
        self.drawn = None;
        if self.surface.connect() {
            self.drawing_for = self.surface.configured();
            self.apply_text_input();
            self.want_redraw();
        }
    }

    /// Drain the compositor's events into the program's.
    fn follow(&mut self) {
        let mut events = Vec::new();
        self.surface.poll_events(&mut events);
        for ev in events {
            self.handle(ev);
        }
        if self.surface.lost() == Some(Lost::Revoked) && !self.closed {
            self.closed = true;
            self.queue.push_back(WindowEvent::CloseRequested);
        }
        self.sync();
        self.draw_header();
        self.apply_cursor();
    }

    /// Say what changed about the window since the program was last told.
    fn sync(&mut self) {
        if !self.surface.is_connected() {
            return;
        }
        let now = Told {
            size: self.content(),
            scale_pct: self.surface.scale_pct(),
            dark: self.surface.dark_theme(),
            focused: self.surface.focused(),
        };
        let before = std::mem::replace(&mut self.told, now);
        if now.scale_pct != before.scale_pct {
            // The compositor decides the size; what the program writes back is not used.
            let size = Arc::new(Mutex::new(now.size));
            self.queue.push_back(WindowEvent::ScaleFactorChanged {
                scale_factor: f64::from(now.scale_pct) / 100.0,
                inner_size_writer: event::InnerSizeWriter::new(Arc::downgrade(&size)),
            });
        }
        if now.size != before.size {
            self.queue.push_back(WindowEvent::Resized(now.size));
        }
        if now.dark != before.dark {
            self.queue.push_back(WindowEvent::ThemeChanged(theme(now.dark)));
        }
        if now.focused != before.focused {
            if !now.focused {
                self.release_keys();
            }
            self.queue.push_back(WindowEvent::Focused(now.focused));
            self.focus_changed = true;
        }
        // Every configure is answered with a frame drawn for it.
        if self.surface.behind() {
            self.want_redraw();
        }
    }

    /// Keyboard focus is gone: the releases will go elsewhere.
    fn release_keys(&mut self) {
        for usage in std::mem::take(&mut self.keys_down) {
            self.key(usage, false, false, 0, true);
        }
        self.modifier_keys = ModifiersKeys::empty();
        self.set_modifiers(ModifiersState::empty());
    }

    fn set_modifiers(&mut self, state: ModifiersState) {
        if self.modifiers != state {
            self.modifiers = state;
            self.queue.push_back(WindowEvent::ModifiersChanged(Modifiers {
                state,
                pressed_mods: self.modifier_keys,
            }));
        }
    }

    fn handle(&mut self, ev: UiEvent) {
        match ev {
            UiEvent::Configure { .. } => {},
            UiEvent::Close => self.queue.push_back(WindowEvent::CloseRequested),
            UiEvent::PointerMove { x, y, mods } => {
                self.set_modifiers(modifiers(mods));
                self.pointer_at(x, y);
                if self.over == Over::Header {
                    self.header_event(ev);
                }
            },
            UiEvent::PointerLeave => {
                self.header_event(ev);
                self.enter(Over::Nothing);
            },
            UiEvent::PointerButton { button, pressed, x, y, mods } => {
                self.set_modifiers(modifiers(mods));
                self.pointer_at(x, y);
                self.button(button, pressed, ev);
            },
            UiEvent::PointerWheel { dx, dy, dx_120, dy_120, mods } => {
                self.set_modifiers(modifiers(mods));
                if self.over == Over::Content {
                    let (x, y) = UiEvent::wheel_120(dx, dy, dx_120, dy_120);
                    self.queue.push_back(WindowEvent::MouseWheel {
                        device_id: DEVICE,
                        // Silica counts a turn to the right as positive, winit
                        // the content moving to the right.
                        delta: MouseScrollDelta::LineDelta(-(x as f32) / 120.0, y as f32 / 120.0),
                        phase: TouchPhase::Moved,
                    });
                }
            },
            UiEvent::Key { usage, pressed, repeat, mods, ch } => {
                let state = modifiers(mods);
                if keyboard::is_modifier(usage) {
                    self.modifier_keys.set(keyboard::modifier_key(usage), pressed);
                    self.key(usage, pressed, repeat, ch, false);
                    self.set_modifiers(state);
                } else {
                    self.set_modifiers(state);
                    self.key(usage, pressed, repeat, ch, false);
                }
                self.keys_down.retain(|&k| k != usage);
                if pressed {
                    self.keys_down.push(usage);
                }
            },
            UiEvent::Text { .. } => {
                if let Some(text) = ev.text_str() {
                    self.commit(text.into());
                }
            },
            UiEvent::ImePreedit { .. } => {
                if let Some(data) = self.surface.ime_read() {
                    let cursor = (data.cursor_start as usize, data.cursor_end as usize);
                    self.queue.push_back(WindowEvent::Ime(Ime::Preedit(data.text, Some(cursor))));
                }
            },
            UiEvent::ImeCommit { .. } => {
                if let Some(data) = self.surface.ime_read() {
                    self.commit(data.text);
                }
            },
            UiEvent::ImeCancel => {
                self.queue.push_back(WindowEvent::Ime(Ime::Preedit(String::new(), None)));
            },
            // winit has no event for this.
            UiEvent::ImeDeleteSurrounding { .. } => {},
            UiEvent::DragEnter { x, y, .. } => {
                self.pointer_at(x, y);
                self.dragged = self.surface.drag_read(URI_LIST, MAX_DROP_BYTES).map(|b| files(&b)).unwrap_or_default();
                self.surface.drag_accept(!self.dragged.is_empty());
                for file in self.dragged.clone() {
                    self.queue.push_back(WindowEvent::HoveredFile(file));
                }
            },
            UiEvent::DragMotion { x, y, .. } => self.pointer_at(x, y),
            UiEvent::DragLeave => {
                if !std::mem::take(&mut self.dragged).is_empty() {
                    self.queue.push_back(WindowEvent::HoveredFileCancelled);
                }
            },
            UiEvent::Drop { x, y, .. } => {
                self.pointer_at(x, y);
                for file in std::mem::take(&mut self.dragged) {
                    self.queue.push_back(WindowEvent::DroppedFile(file));
                }
            },
            UiEvent::A11yPerform { node_id, action } => {
                if node_id >= HEADER_NODES {
                    let control = self.header.hits().a11y.control(node_id - HEADER_NODES);
                    if let Some(control) = control {
                        use silica_sdk::ui::chrome::WindowHeaderButton as Button;
                        self.control(match control {
                            Button::Minimize => HeaderAction::Minimize,
                            Button::Split => HeaderAction::Split,
                            Button::Expand => HeaderAction::Expand,
                            Button::Close => HeaderAction::Close,
                        });
                    }
                } else if let Some(act) = self.actions.as_ref() {
                    act(node_id, action);
                }
            },
        }
    }

    /// Composed text: an input method's, or a dead key's.
    fn commit(&mut self, text: String) {
        if self.text_input.is_some() {
            self.queue.push_back(WindowEvent::Ime(Ime::Preedit(String::new(), None)));
            self.queue.push_back(WindowEvent::Ime(Ime::Commit(text)));
            return;
        }
        use crate::keyboard::{Key, KeyLocation, NativeKeyCode, PhysicalKey};
        let text = smol_str::SmolStr::from(text);
        for state in [ElementState::Pressed, ElementState::Released] {
            let typed = (state == ElementState::Pressed).then(|| text.clone());
            self.queue.push_back(WindowEvent::KeyboardInput {
                device_id: DEVICE,
                event: event::KeyEvent {
                    physical_key: PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
                    logical_key: Key::Character(text.clone()),
                    text: typed.clone(),
                    location: KeyLocation::Standard,
                    state,
                    repeat: false,
                    platform_specific: KeyEventExtra {
                        key_without_modifiers: Key::Character(text.clone()),
                        text_with_all_modifiers: typed,
                    },
                },
                is_synthetic: false,
            });
        }
    }

    fn key(&mut self, usage: u16, pressed: bool, repeat: bool, ch: u32, synthetic: bool) {
        let m = keyboard::meaning(
            usage,
            ch,
            pressed,
            self.modifiers.shift_key(),
            self.modifiers.control_key(),
            self.surface.keymap(),
        );
        self.queue.push_back(WindowEvent::KeyboardInput {
            device_id: DEVICE,
            event: event::KeyEvent {
                physical_key: keyboard::physical(usage),
                logical_key: m.logical,
                text: m.text,
                location: keyboard::location(usage),
                state: element_state(pressed),
                repeat,
                platform_specific: KeyEventExtra {
                    key_without_modifiers: m.without_modifiers,
                    text_with_all_modifiers: m.text_with_all_modifiers,
                },
            },
            is_synthetic: synthetic,
        });
    }

    /// Which part of the window the pointer is over. While the program holds a
    /// button down the pointer stays its, wherever it is.
    fn pointer_at(&mut self, x: i32, y: i32) {
        let top = self.top() as i32;
        self.enter(if self.buttons != 0 || y >= top { Over::Content } else { Over::Header });
        if self.over == Over::Content && self.pointer != (x, y - top) {
            self.pointer = (x, y - top);
            self.queue.push_back(WindowEvent::CursorMoved { device_id: DEVICE, position: self.pointer.into() });
        }
    }

    fn enter(&mut self, over: Over) {
        if self.over == over {
            return;
        }
        if over == Over::Content {
            self.pointer = (i32::MIN, i32::MIN);
            self.queue.push_back(WindowEvent::CursorEntered { device_id: DEVICE });
        } else if self.over == Over::Content {
            self.queue.push_back(WindowEvent::CursorLeft { device_id: DEVICE });
        }
        if self.over == Over::Header {
            self.header_event(UiEvent::PointerLeave);
        }
        self.over = over;
    }

    fn button(&mut self, button: u16, pressed: bool, ev: UiEvent) {
        if self.over == Over::Header {
            return self.header_event(ev);
        }
        // Pressed on the header, released over the program: not its release.
        let bit = 1u32 << button.min(31);
        if !pressed && self.buttons & bit == 0 {
            return self.header_event(ev);
        }
        self.buttons = if pressed { self.buttons | bit } else { self.buttons & !bit };
        self.queue.push_back(WindowEvent::MouseInput {
            device_id: DEVICE,
            state: element_state(pressed),
            button: match button {
                1 => MouseButton::Left,
                2 => MouseButton::Right,
                3 => MouseButton::Middle,
                4 => MouseButton::Back,
                UI_BUTTONS => MouseButton::Forward,
                other => MouseButton::Other(other),
            },
        });
    }

    fn header_event(&mut self, ev: UiEvent) {
        let action = self.header.handle_event(ev);
        self.control(action);
    }

    fn control(&mut self, action: HeaderAction) {
        let control = match action {
            HeaderAction::None | HeaderAction::Redraw => return,
            HeaderAction::Minimize => HeaderControl::Minimize,
            HeaderAction::Split => HeaderControl::Split,
            HeaderAction::Expand => HeaderControl::Expand,
            // The program closes its window, or asks about unsaved work.
            HeaderAction::Close => return self.queue.push_back(WindowEvent::CloseRequested),
        };
        let _ = self.surface.activate(control);
    }

    /// Draw the header if its picture changed, and tell the compositor where it is.
    fn draw_header(&mut self) {
        let top = self.top();
        self.surface.set_glass_height(top);
        if top == 0 {
            if self.drawn.take().is_some() {
                self.header_drawn += 1;
                self.surface.set_window_header(&Default::default());
            }
            return;
        }
        let now = Drawn {
            title: self.surface.title().into(),
            width: self.surface.width(),
            scale_pct: self.surface.scale_pct(),
            focused: self.surface.focused(),
            dark: self.surface.dark_theme(),
            tile: self.surface.tile(),
            state: self.header.state(),
        };
        if self.drawn.as_ref() == Some(&now) {
            return;
        }
        let look = HeaderLook {
            title: &now.title,
            width: now.width,
            scale_pct: now.scale_pct,
            focused: now.focused,
            dark: now.dark,
            tile: now.tile,
        };
        self.pixels.clear();
        self.pixels.extend_from_slice(self.header.draw(&look));
        self.drawn = Some(now);
        self.header_drawn += 1;
        self.surface.set_window_header(self.header.hits());
        self.push_nodes();
        self.want_redraw();
    }

    /// Give the compositor the accessibility tree: the header's nodes and the program's.
    fn push_nodes(&mut self) {
        let (scale, top) = (f64::from(self.surface.scale_pct()) / 100.0, self.top() as i32);
        let mut tree = Vec::new();
        if top > 0 {
            for node in self.header.a11y().nodes() {
                let mut node = node.clone();
                node.id += HEADER_NODES;
                if node.parent != 0 {
                    node.parent += HEADER_NODES;
                }
                let px = |v: f64| (v * scale).round();
                let b = node.bounds;
                node.bounds = silica_sdk::Rect::new(
                    px(b.x.into()) as i32,
                    px(b.y.into()) as i32,
                    px(b.w.into()) as u32,
                    px(b.h.into()) as u32,
                );
                tree.push(node);
            }
        }
        for node in &self.nodes {
            let mut node = node.clone();
            node.bounds.y += top;
            tree.push(node);
        }
        self.surface.push_a11y_nodes(&tree);
    }

    fn apply_cursor(&mut self) {
        if self.over != Over::Content {
            return self.surface.set_cursor(Shape::Default);
        }
        if !self.cursor_visible {
            return self.surface.set_cursor(Shape::None);
        }
        match &self.cursor {
            Cursor::Icon(icon) => self.surface.set_cursor(shape(*icon)),
            Cursor::Custom(custom) => {
                if self.surface.cursor() != Shape::Custom {
                    let OnlyCursorImage(image) = &custom.inner;
                    let (w, h) = (u32::from(image.width), u32::from(image.height));
                    let hot = (i32::from(image.hotspot_x), i32::from(image.hotspot_y));
                    if !self.surface.set_custom_cursor(w, h, hot.0, hot.1, &image.rgba) {
                        self.surface.set_cursor(Shape::Default);
                    }
                }
            },
        }
    }

    fn present(&mut self, name: u64, index: u32, damage: &[Rect]) -> Presented {
        if self.closed {
            return Presented::Gone;
        }
        let (top, content) = (self.top(), self.content());
        let drawn = self.header_drawn;
        let set = &mut self.images;
        if set.name != name {
            return Presented::Resized;
        }
        let Some(image) = set.images.get_mut(index as usize) else { return Presented::Gone };
        if image.size != (content.width, content.height, top) {
            return Presented::Resized;
        }
        if !self.visible || !self.surface.is_connected() {
            // Hidden, or between two compositors: there is nothing to show it on,
            // and a frame is asked for when there is.
            return Presented::Shown;
        }
        let header_changed = image.header != drawn;
        if header_changed && top > 0 {
            let width = content.width as usize;
            let rows = image.pixels.chunks_exact_mut(image.stride as usize / 4);
            for (row, header) in rows.zip(self.pixels.chunks_exact(width)) {
                row[..width].copy_from_slice(header);
            }
        }
        image.header = drawn;

        let slot = match set.slots.iter().position(|s| *s == Some(index)) {
            Some(slot) => slot as u32,
            None => {
                let Some(slot) = set.slots.iter().position(Option::is_none) else { return Presented::Gone };
                let lend = |rights| CapHandle::derive(image.buffer.slot(), rights, 0);
                let attached = match image.memory {
                    Memory::Gpu { format } => lend(rights::WRITE | rights::GRANT)
                        .is_some_and(|cap| self.surface.attach_gpu(slot as u32, cap, image.stride, format)),
                    Memory::Frame => lend(rights::READ)
                        .is_some_and(|cap| self.surface.attach_frame(slot as u32, cap, image.stride)),
                };
                if !attached {
                    return self.refused();
                }
                set.slots[slot] = Some(index);
                slot as u32
            },
        };
        let mut rects: Vec<WireRect> = damage
            .iter()
            .map(|r| WireRect { x: r.x, y: r.y + top as i32, width: r.width, height: r.height })
            .collect();
        if header_changed && !rects.is_empty() && top > 0 {
            rects.push(WireRect { x: 0, y: 0, width: content.width, height: top });
        }
        if !self.surface.present_gpu(slot, &rects, self.drawing_for, self.frame_bit) {
            return self.refused();
        }
        self.frame_pending = true;
        Presented::Shown
    }

    /// The compositor did not take a frame. When it is gone the frame is drawn
    /// again for the next one; when it is there, the window has changed since.
    fn refused(&mut self) -> Presented {
        self.want_redraw();
        if self.surface.is_connected() { Presented::Resized } else { Presented::Shown }
    }

    fn apply_text_input(&mut self) {
        let top = self.top() as i32;
        let (x, y, h) = self.text_input.unwrap_or_default();
        self.surface.set_text_input(self.text_input.is_some(), x, y + top, h, "");
    }
}

const DEVICE: event::DeviceId = event::DeviceId(DeviceId);
const URI_LIST: &str = "text/uri-list";

fn element_state(pressed: bool) -> ElementState {
    if pressed { ElementState::Pressed } else { ElementState::Released }
}

fn theme(dark: bool) -> Theme {
    if dark { Theme::Dark } else { Theme::Light }
}

fn modifiers(mods: u8) -> ModifiersState {
    use silica_sdk::protocols::ui::events::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_SUPER};
    let mut state = ModifiersState::empty();
    state.set(ModifiersState::SHIFT, mods & MOD_SHIFT != 0);
    state.set(ModifiersState::CONTROL, mods & MOD_CTRL != 0);
    state.set(ModifiersState::ALT, mods & MOD_ALT != 0);
    state.set(ModifiersState::SUPER, mods & MOD_SUPER != 0);
    state
}

/// The local files a `text/uri-list` names.
fn files(list: &[u8]) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(list);
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("file://"))
        .filter_map(|path| {
            let mut out = Vec::with_capacity(path.len());
            let mut bytes = path.bytes();
            while let Some(b) = bytes.next() {
                if b == b'%' {
                    let hex = |b: Option<u8>| char::from(b?).to_digit(16);
                    out.push((hex(bytes.next())? * 16 + hex(bytes.next())?) as u8);
                } else {
                    out.push(b);
                }
            }
            String::from_utf8(out).ok().map(PathBuf::from)
        })
        .collect()
}

fn shape(icon: CursorIcon) -> Shape {
    match icon {
        CursorIcon::ContextMenu => Shape::ContextMenu,
        CursorIcon::Help => Shape::Help,
        CursorIcon::Pointer => Shape::Pointer,
        CursorIcon::Progress => Shape::Progress,
        CursorIcon::Wait => Shape::Wait,
        CursorIcon::Cell => Shape::Cell,
        CursorIcon::Crosshair => Shape::Crosshair,
        CursorIcon::Text => Shape::Text,
        CursorIcon::VerticalText => Shape::VerticalText,
        CursorIcon::Alias => Shape::Alias,
        CursorIcon::Copy => Shape::Copy,
        CursorIcon::Move => Shape::MoveCursor,
        CursorIcon::NoDrop => Shape::NoDrop,
        CursorIcon::NotAllowed => Shape::NotAllowed,
        CursorIcon::Grab => Shape::Grab,
        CursorIcon::Grabbing => Shape::Grabbing,
        CursorIcon::EResize => Shape::EResize,
        CursorIcon::NResize => Shape::NResize,
        CursorIcon::NeResize => Shape::NeResize,
        CursorIcon::NwResize => Shape::NwResize,
        CursorIcon::SResize => Shape::SResize,
        CursorIcon::SeResize => Shape::SeResize,
        CursorIcon::SwResize => Shape::SwResize,
        CursorIcon::WResize => Shape::WResize,
        CursorIcon::EwResize => Shape::ResizeEw,
        CursorIcon::NsResize => Shape::ResizeNs,
        CursorIcon::NeswResize => Shape::ResizeNesw,
        CursorIcon::NwseResize => Shape::ResizeNwse,
        CursorIcon::ColResize => Shape::ColResize,
        CursorIcon::RowResize => Shape::RowResize,
        CursorIcon::AllScroll => Shape::AllScroll,
        CursorIcon::ZoomIn => Shape::ZoomIn,
        CursorIcon::ZoomOut => Shape::ZoomOut,
        _ => Shape::Default,
    }
}

pub struct Window {
    shared: Arc<Shared>,
}

impl Window {
    pub(crate) fn new(el: &ActiveEventLoop, attrs: window::WindowAttributes) -> Result<Self, error::OsError> {
        let slot = compositor_slot().ok_or_else(|| os_error!(OsError::NoCompositorGrant))?;
        // Scale of the output a new window goes to.
        let monitors = MonitorHandle::all();
        let scale_pct = monitors.first().map_or(100, |m| m.scale_pct);
        let scale = f64::from(scale_pct) / 100.0;
        let top = if attrs.decorations { Header::height(scale_pct) } else { 0 };
        let asked = attrs
            .inner_size
            .map_or_else(|| PhysicalSize::from_logical::<_, f64>(DEFAULT_SIZE, scale), |s| s.to_physical::<u32>(scale));
        let min = attrs.min_inner_size.map(|s| s.to_physical::<u32>(scale)).unwrap_or_default();
        let spec = SurfaceSpec {
            title: attrs.title,
            role: SurfaceRole::Normal,
            min_width: min.width.max(MIN_SIZE.0),
            min_height: (min.height + top).max(MIN_SIZE.1),
            glass_height: top,
        };
        let mut surface = NativeSurface::on(slot, spec, asked.width, asked.height + top);
        surface.set_gpu_drawn();
        // The window exists from here on, and its size is the compositor's; it
        // is on screen with its first frame.
        if !surface.connect() {
            return Err(os_error!(OsError::Refused));
        }
        match attrs.fullscreen {
            Some(_) => {
                surface.request_action(Tile::Fullscreen, false);
            },
            None if attrs.maximized => {
                surface.request_action(Tile::Maximized, false);
            },
            None => {},
        }

        let (id, frame_bit) = el.new_window();
        let mut inner = Inner {
            told: Told { size: PhysicalSize::new(0, 0), scale_pct: surface.scale_pct(), dark: surface.dark_theme(), focused: false },
            drawing_for: surface.configured(),
            surface,
            header: Header::new(),
            pixels: Vec::new(),
            drawn: None,
            header_drawn: 0,
            decorated: attrs.decorations,
            visible: attrs.visible,
            closed: false,
            images: Images::default(),
            frame_bit,
            frame_pending: false,
            redraw: true,
            over: Over::Nothing,
            pointer: (i32::MIN, i32::MIN),
            buttons: 0,
            keys_down: Vec::new(),
            modifiers: ModifiersState::empty(),
            modifier_keys: ModifiersKeys::empty(),
            cursor: attrs.cursor,
            cursor_visible: true,
            text_input: None,
            dragged: Vec::new(),
            nodes: Vec::new(),
            actions: None,
            queue: VecDeque::new(),
            focus_changed: false,
        };
        inner.draw_header();
        let waker = el.waker();
        let shared = Arc::new_cyclic(|me: &Weak<Shared>| Shared {
            id,
            native: NativeWindow::new(me.as_ptr()),
            inner: Mutex::new(inner),
            waker: waker.clone(),
        });
        el.add_window(Arc::downgrade(&shared));
        waker.wake();
        Ok(Self { shared })
    }

    pub(crate) fn maybe_queue_on_main(&self, f: impl FnOnce(&Self) + Send + 'static) {
        f(self)
    }

    pub(crate) fn maybe_wait_on_main<R: Send>(&self, f: impl FnOnce(&Self) -> R + Send) -> R {
        f(self)
    }

    /// Change the window, then let the event loop see what followed from it.
    fn change<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        let result = {
            let mut w = self.shared.lock();
            let result = f(&mut w);
            w.draw_header();
            w.apply_cursor();
            result
        };
        self.shared.waker.wake();
        result
    }

    pub fn id(&self) -> WindowId {
        self.shared.id
    }

    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        MonitorHandle::all().into_iter().next()
    }

    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        MonitorHandle::all().into()
    }

    /// The compositor does not say where a window is. Its scale tells the
    /// output apart from those with another one.
    pub fn current_monitor(&self) -> Option<MonitorHandle> {
        let scale_pct = self.shared.lock().surface.scale_pct();
        let all = MonitorHandle::all();
        all.iter().find(|m| m.scale_pct == scale_pct).or_else(|| all.first()).cloned()
    }

    pub fn scale_factor(&self) -> f64 {
        f64::from(self.shared.lock().surface.scale_pct()) / 100.0
    }

    pub fn request_redraw(&self) {
        let wake = {
            let mut w = self.shared.lock();
            w.want_redraw();
            !w.frame_pending
        };
        if wake {
            self.shared.waker.wake();
        }
    }

    pub fn pre_present_notify(&self) {}

    /// The compositor forgets an unfinished dead key on the next key.
    pub fn reset_dead_keys(&self) {}

    pub fn inner_position(&self) -> Result<PhysicalPosition<i32>, NotSupportedError> {
        Err(NotSupportedError::new())
    }

    pub fn outer_position(&self) -> Result<PhysicalPosition<i32>, NotSupportedError> {
        Err(NotSupportedError::new())
    }

    /// The compositor places windows.
    pub fn set_outer_position(&self, _position: Position) {}

    pub fn inner_size(&self) -> PhysicalSize<u32> {
        self.shared.lock().content()
    }

    /// The compositor sizes windows: the size stays what it is.
    pub fn request_inner_size(&self, _size: Size) -> Option<PhysicalSize<u32>> {
        Some(self.inner_size())
    }

    pub fn outer_size(&self) -> PhysicalSize<u32> {
        let w = self.shared.lock();
        PhysicalSize::new(w.surface.width(), w.surface.height())
    }

    /// A window says its smallest size when it is made.
    pub fn set_min_inner_size(&self, _: Option<Size>) {}

    pub fn set_max_inner_size(&self, _: Option<Size>) {}

    pub fn title(&self) -> String {
        self.shared.lock().surface.title().into()
    }

    pub fn set_title(&self, title: &str) {
        self.change(|w| w.surface.set_title(title));
    }

    /// Pixels are composited with their alpha, always.
    pub fn set_transparent(&self, _transparent: bool) {}

    pub fn set_blur(&self, _blur: bool) {}

    /// A hidden window has no surface: it is in no switcher and takes no
    /// input. It is made again when it is shown.
    pub fn set_visible(&self, visible: bool) {
        self.change(|w| {
            if std::mem::replace(&mut w.visible, visible) == visible {
                return;
            }
            if !visible {
                w.images.slots = [None; 2];
                w.surface.disconnect();
            } else {
                w.want_redraw();
                w.reconnect();
            }
        });
    }

    pub fn is_visible(&self) -> Option<bool> {
        Some(self.shared.lock().visible)
    }

    pub fn resize_increments(&self) -> Option<PhysicalSize<u32>> {
        None
    }

    pub fn set_resize_increments(&self, _increments: Option<Size>) {}

    /// The compositor sizes windows: every one can be resized.
    pub fn set_resizable(&self, _resizable: bool) {}

    pub fn is_resizable(&self) -> bool {
        true
    }

    fn set_tile(&self, tile: Tile) {
        self.change(|w| w.surface.request_action(tile, false));
    }

    fn tile(&self) -> Tile {
        self.shared.lock().surface.tile()
    }

    /// Only the user restores a minimized window.
    pub fn set_minimized(&self, minimized: bool) {
        if minimized {
            self.set_tile(Tile::Minimized);
        }
    }

    pub fn is_minimized(&self) -> Option<bool> {
        Some(self.tile() == Tile::Minimized)
    }

    pub fn set_maximized(&self, maximized: bool) {
        if maximized != self.is_maximized() {
            self.set_tile(if maximized { Tile::Maximized } else { Tile::Floating });
        }
    }

    pub fn is_maximized(&self) -> bool {
        self.tile() == Tile::Maximized
    }

    pub(crate) fn set_fullscreen(&self, fullscreen: Option<Fullscreen>) {
        let is = self.tile() == Tile::Fullscreen;
        if fullscreen.is_some() != is {
            self.set_tile(if is { Tile::Floating } else { Tile::Fullscreen });
        }
    }

    pub(crate) fn fullscreen(&self) -> Option<Fullscreen> {
        (self.tile() == Tile::Fullscreen).then_some(Fullscreen::Borderless(None))
    }

    pub fn set_decorations(&self, decorations: bool) {
        self.change(|w| w.decorated = decorations);
    }

    pub fn is_decorated(&self) -> bool {
        self.shared.lock().decorated
    }

    pub fn set_window_level(&self, _level: window::WindowLevel) {}

    /// A program's icon comes from its package.
    pub fn set_window_icon(&self, _window_icon: Option<crate::icon::Icon>) {}

    pub fn set_ime_cursor_area(&self, position: Position, size: Size) {
        self.change(|w| {
            let scale = f64::from(w.surface.scale_pct()) / 100.0;
            let (at, size) = (position.to_physical::<i32>(scale), size.to_physical::<u32>(scale));
            let area = Some((at.x, at.y, size.height));
            if w.text_input.is_some() && w.text_input != area {
                w.text_input = area;
                w.apply_text_input();
            }
        });
    }

    pub fn set_ime_allowed(&self, allowed: bool) {
        self.change(|w| {
            if w.text_input.is_some() == allowed {
                return;
            }
            w.text_input = allowed.then_some((0, 0, 0));
            w.apply_text_input();
            w.queue.push_back(WindowEvent::Ime(if allowed { Ime::Enabled } else { Ime::Disabled }));
        });
    }

    pub fn set_ime_purpose(&self, _purpose: ImePurpose) {}

    /// The user decides which window has focus.
    pub fn focus_window(&self) {}

    pub fn request_user_attention(&self, _request_type: Option<window::UserAttentionType>) {}

    pub fn set_cursor(&self, cursor: Cursor) {
        self.change(|w| {
            if w.cursor != cursor {
                w.cursor = cursor;
                if matches!(w.cursor, Cursor::Custom(_)) {
                    // The compositor's copy is of another image.
                    w.surface.set_cursor(Shape::Default);
                }
            }
        });
    }

    pub fn set_cursor_position(&self, _: Position) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(NotSupportedError::new()))
    }

    pub fn set_cursor_grab(&self, mode: CursorGrabMode) -> Result<(), error::ExternalError> {
        match mode {
            CursorGrabMode::None => Ok(()),
            CursorGrabMode::Confined | CursorGrabMode::Locked => {
                Err(error::ExternalError::NotSupported(NotSupportedError::new()))
            },
        }
    }

    pub fn set_cursor_visible(&self, visible: bool) {
        self.change(|w| w.cursor_visible = visible);
    }

    /// A window is moved by its header and resized by its edges.
    pub fn drag_window(&self) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(NotSupportedError::new()))
    }

    pub fn drag_resize_window(&self, _direction: window::ResizeDirection) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(NotSupportedError::new()))
    }

    pub fn show_window_menu(&self, _position: Position) {}

    pub fn set_cursor_hittest(&self, _hittest: bool) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(NotSupportedError::new()))
    }

    #[cfg(feature = "rwh_06")]
    pub fn raw_window_handle_rwh_06(&self) -> Result<rwh_06::RawWindowHandle, rwh_06::HandleError> {
        Ok(rwh_06::SilicaWindowHandle::new(std::ptr::NonNull::from(&self.shared.native).cast()).into())
    }

    #[cfg(feature = "rwh_06")]
    pub fn raw_display_handle_rwh_06(&self) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::SilicaDisplayHandle::new().into())
    }

    pub fn set_enabled_buttons(&self, _buttons: window::WindowButtons) {}

    pub fn enabled_buttons(&self) -> window::WindowButtons {
        window::WindowButtons::all()
    }

    pub fn theme(&self) -> Option<Theme> {
        Some(theme(self.shared.lock().surface.dark_theme()))
    }

    pub fn has_focus(&self) -> bool {
        let w = self.shared.lock();
        w.surface.is_connected() && w.surface.focused()
    }

    /// The theme is the desktop's.
    pub fn set_theme(&self, _theme: Option<Theme>) {}

    pub fn set_content_protected(&self, _protected: bool) {}

    /// See [`crate::platform::silica::WindowExtSilica`].
    pub(crate) fn accessibility_publisher(&self) -> Box<dyn Fn(Vec<A11yNode>)> {
        let shared = Arc::downgrade(&self.shared);
        Box::new(move |nodes| {
            if let Some(shared) = shared.upgrade() {
                let mut w = shared.lock();
                w.nodes = nodes;
                w.push_nodes();
            }
        })
    }

    /// See [`crate::platform::silica::WindowExtSilica`].
    pub(crate) fn set_accessibility_handler(&self, handler: ActionHandler) {
        self.shared.lock().actions = Some(handler);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let mut w = self.shared.lock();
        w.closed = true;
        w.images.images.clear();
        w.surface.disconnect();
        drop(w);
        self.shared.waker.destroyed(self.shared.id);
    }
}
