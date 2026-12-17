//! The event loop: one wait on the program's event notification.
//!
//! Everything that can happen to a program arrives there as a bit: input, a
//! finished frame, a new compositor, low memory, the end of the session, and
//! wakeups from its own threads. Nothing is polled, and an idle program does
//! not run.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::{mpsc, Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

use silica_sdk::native::{memory_available, rights, signal_notification, slots, wait_notification, CapHandle, MemoryWatch, WaitMode};
use silica_sdk::surface::SIG_COMPOSITOR_RESTART;

use super::window::Shared;
use super::{MonitorHandle, OsError, PlatformSpecificEventLoopAttributes, WindowId};
use crate::error::EventLoopError;
use crate::event::{Event, StartCause, WindowEvent};
use crate::event_loop::{self, ControlFlow, DeviceEvents};
use crate::window::{CustomCursor as RootCustomCursor, CustomCursorSource, Theme, WindowId as RootWindowId};

/// The session is ending (`silica_rt::END`).
const SIG_END: u64 = 1 << 31;
/// A thread of this program has something for the loop.
const SIG_WAKE: u64 = 1 << 32;
/// Free memory fell below the mark of [`low_memory`].
const SIG_LOW_MEMORY: u64 = 1 << 33;
/// First of the bits that say a window's frame is on screen.
const FRAME_SHIFT: u64 = 48;
/// Windows with a bit of their own; beyond them, windows share, and are at
/// worst asked for a frame early.
const FRAME_BITS: u64 = 16;

/// When to warn of low memory: with a quarter left of what the program has at
/// its start. What is let go of then is let go of on the event loop's time,
/// while a page that starts at once two video decoders (each a process of
/// its own memory) and compiles its shaders asks for that much without
/// waiting: an eighth was found too little.
fn low_memory() -> u64 {
    (memory_available() / 4).max(16 * 1024 * 1024)
}

/// Wakes the loop from any thread.
pub(super) struct Waker {
    signal: CapHandle,
    destroyed: Mutex<Vec<WindowId>>,
}

impl Waker {
    pub(super) fn wake(&self) {
        signal_notification(self.signal.slot());
    }

    /// A window was dropped: the program is told it is gone.
    pub(super) fn destroyed(&self, id: WindowId) {
        self.destroyed.lock().unwrap_or_else(PoisonError::into_inner).push(id);
        self.wake();
    }
}

pub struct EventLoop<T: 'static> {
    target: event_loop::ActiveEventLoop,
    sender: mpsc::Sender<T>,
    receiver: mpsc::Receiver<T>,
    memory: Option<MemoryWatch>,
}

impl<T: 'static> EventLoop<T> {
    pub(crate) fn new(_: &PlatformSpecificEventLoopAttributes) -> Result<Self, EventLoopError> {
        let signal = CapHandle::derive(slots::EVENTS, rights::WRITE, SIG_WAKE)
            .ok_or_else(|| EventLoopError::Os(os_error!(OsError::NoEvents)))?;
        let (sender, receiver) = mpsc::channel();
        Ok(Self {
            target: event_loop::ActiveEventLoop {
                p: ActiveEventLoop {
                    control_flow: Cell::new(ControlFlow::default()),
                    exit: Cell::new(false),
                    next_window: Cell::new(1),
                    windows: RefCell::new(Vec::new()),
                    waker: Arc::new(Waker { signal, destroyed: Mutex::default() }),
                },
                _marker: PhantomData,
            },
            sender,
            receiver,
            memory: MemoryWatch::new(low_memory(), SIG_LOW_MEMORY),
        })
    }

    pub fn run<F>(self, mut handler: F) -> Result<(), EventLoopError>
    where
        F: FnMut(Event<T>, &event_loop::ActiveEventLoop),
    {
        let target = &self.target;
        handler(Event::NewEvents(StartCause::Init), target);
        handler(Event::Resumed, target);
        let mut bits = 0;
        loop {
            self.dispatch(bits, &mut handler);
            handler(Event::AboutToWait, target);
            if target.p.exiting() {
                break;
            }

            let start = Instant::now();
            let flow = target.p.control_flow();
            let resume = match flow {
                ControlFlow::WaitUntil(at) => Some(at),
                ControlFlow::Poll | ControlFlow::Wait => None,
            };
            let mode = if flow == ControlFlow::Poll || target.p.windows().iter().any(|w| w.wants_frame()) {
                WaitMode::Poll
            } else {
                resume.map_or(WaitMode::Forever, |at| {
                    let left = at.saturating_duration_since(start).as_nanos();
                    match u64::try_from(left) {
                        Ok(0) => WaitMode::Poll,
                        Ok(ns) => WaitMode::TimeoutNs(ns),
                        Err(_) => WaitMode::Forever,
                    }
                })
            };
            bits = wait_notification(slots::EVENTS, mode).unwrap_or(0);
            let cause = match resume {
                Some(requested_resume) if Instant::now() >= requested_resume => {
                    StartCause::ResumeTimeReached { start, requested_resume }
                },
                _ if flow == ControlFlow::Poll => StartCause::Poll,
                requested_resume => StartCause::WaitCancelled { start, requested_resume },
            };
            handler(Event::NewEvents(cause), target);
        }
        handler(Event::LoopExiting, target);
        Ok(())
    }

    /// Everything that happened, then the frames that are due. No lock is held
    /// while the program's handler runs.
    fn dispatch(&self, bits: u64, handler: &mut impl FnMut(Event<T>, &event_loop::ActiveEventLoop)) {
        let target = &self.target;
        let mut tell = |id, event| handler(Event::WindowEvent { window_id: RootWindowId(id), event }, target);

        let destroyed =
            std::mem::take(&mut *target.p.waker.destroyed.lock().unwrap_or_else(PoisonError::into_inner));
        for id in destroyed {
            tell(id, WindowEvent::Destroyed);
        }
        let windows = target.p.windows();
        for window in &windows {
            if bits & SIG_END != 0 {
                window.ask_close();
            }
            for event in window.poll(bits, bits & SIG_COMPOSITOR_RESTART != 0) {
                if matches!(event, WindowEvent::Resized(_)) {
                    // Programs draw a resized window at once.
                    window.begin_resize();
                }
                tell(window.id(), event);
            }
        }
        if bits & SIG_END != 0 && windows.is_empty() {
            target.p.exit();
        }
        if bits & SIG_LOW_MEMORY != 0 {
            handler(Event::MemoryWarning, target);
            if let Some(memory) = &self.memory {
                memory.trim();
            }
        }
        while let Ok(event) = self.receiver.try_recv() {
            handler(Event::UserEvent(event), target);
        }
        for window in target.p.windows() {
            if window.begin_frame() {
                let event = WindowEvent::RedrawRequested;
                handler(Event::WindowEvent { window_id: RootWindowId(window.id()), event }, target);
            }
        }
    }

    pub fn window_target(&self) -> &event_loop::ActiveEventLoop {
        &self.target
    }

    pub fn create_proxy(&self) -> EventLoopProxy<T> {
        EventLoopProxy { sender: self.sender.clone(), waker: self.target.p.waker.clone() }
    }
}

pub struct EventLoopProxy<T: 'static> {
    sender: mpsc::Sender<T>,
    waker: Arc<Waker>,
}

impl<T: 'static> EventLoopProxy<T> {
    pub fn send_event(&self, event: T) -> Result<(), event_loop::EventLoopClosed<T>> {
        self.sender.send(event).map_err(|mpsc::SendError(event)| event_loop::EventLoopClosed(event))?;
        self.waker.wake();
        Ok(())
    }
}

impl<T: 'static> Clone for EventLoopProxy<T> {
    fn clone(&self) -> Self {
        Self { sender: self.sender.clone(), waker: self.waker.clone() }
    }
}

pub struct ActiveEventLoop {
    control_flow: Cell<ControlFlow>,
    exit: Cell<bool>,
    next_window: Cell<u64>,
    windows: RefCell<Vec<Weak<Shared>>>,
    waker: Arc<Waker>,
}

impl ActiveEventLoop {
    /// The id of a new window, and the bit that says its frame is on screen.
    pub(super) fn new_window(&self) -> (WindowId, u64) {
        let id = self.next_window.get();
        self.next_window.set(id + 1);
        (WindowId(id), 1 << (FRAME_SHIFT + id % FRAME_BITS))
    }

    pub(super) fn add_window(&self, window: Weak<Shared>) {
        self.windows.borrow_mut().push(window);
    }

    pub(super) fn waker(&self) -> Arc<Waker> {
        self.waker.clone()
    }

    /// The windows there are now.
    fn windows(&self) -> Vec<Arc<Shared>> {
        let mut windows = self.windows.borrow_mut();
        windows.retain(|w| w.strong_count() != 0);
        windows.iter().filter_map(Weak::upgrade).collect()
    }

    pub fn create_custom_cursor(&self, source: CustomCursorSource) -> RootCustomCursor {
        RootCustomCursor { inner: crate::cursor::OnlyCursorImage(Arc::new(source.inner.0)) }
    }

    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        MonitorHandle::all().into_iter().next()
    }

    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        MonitorHandle::all().into()
    }

    /// Input arrives through windows only.
    pub fn listen_device_events(&self, _allowed: DeviceEvents) {}

    /// The desktop tells each window its theme.
    pub fn system_theme(&self) -> Option<Theme> {
        self.windows().first().map(|w| w.theme())
    }

    #[cfg(feature = "rwh_06")]
    pub fn raw_display_handle_rwh_06(&self) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        OwnedDisplayHandle.raw_display_handle_rwh_06()
    }

    pub fn set_control_flow(&self, control_flow: ControlFlow) {
        self.control_flow.set(control_flow)
    }

    pub fn control_flow(&self) -> ControlFlow {
        self.control_flow.get()
    }

    pub(crate) fn exit(&self) {
        self.exit.set(true);
    }

    pub(crate) fn exiting(&self) -> bool {
        self.exit.get()
    }

    pub(crate) fn owned_display_handle(&self) -> OwnedDisplayHandle {
        OwnedDisplayHandle
    }
}

#[derive(Clone)]
pub(crate) struct OwnedDisplayHandle;

impl OwnedDisplayHandle {
    #[cfg(feature = "rwh_06")]
    pub fn raw_display_handle_rwh_06(&self) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::SilicaDisplayHandle::new().into())
    }
}
