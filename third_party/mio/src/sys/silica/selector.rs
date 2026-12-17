//! The wait: `poll` over every registered descriptor and a bell.
//!
//! The thread that waits takes a copy of what is registered, waits with
//! nothing locked, and looks up what it found. Registering something, or a
//! [`Waker`], rings the bell if a thread waits, and the wait starts again with
//! what is registered then. An answer about a registration that has changed since is
//! told by its number and dropped.
//!
//! An event is told once: what it was about is not waited for again until
//! the source is registered again, which `IoSourceState` does when the
//! source has no more to give.

use std::collections::HashMap;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
#[cfg(debug_assertions)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::{Interest, Token};

/// Unique id for use as `SelectorId`.
#[cfg(debug_assertions)]
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

#[derive(Debug)]
pub(crate) struct Selector(Arc<State>);

#[derive(Debug)]
struct State {
    #[cfg(debug_assertions)]
    id: usize,
    table: Mutex<Table>,
    bell: PipeWriter,
    hears: PipeReader,
}

#[derive(Debug, Default)]
struct Table {
    sources: HashMap<RawFd, Source>,
    /// The number the last registration was given.
    last: u64,
    /// Whom a waker asked for since the last wait ended.
    woken: Vec<Token>,
    /// A thread waits, for what was registered when it began.
    waits: bool,
    /// The bell was rung and the waiting thread has not answered it.
    rung: bool,
}

#[derive(Debug)]
struct Source {
    number: u64,
    token: Token,
    /// What is waited for; `None`: not even its end, which was told.
    events: Option<i16>,
}

fn wanted(interests: Interest) -> i16 {
    let mut events = 0;
    if interests.is_readable() {
        events |= libc::POLLIN;
    }
    if interests.is_writable() {
        events |= libc::POLLOUT;
    }
    if interests.is_priority() {
        events |= libc::POLLPRI;
    }
    events
}

impl State {
    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells a waiting thread that the table changed. The bell has one byte in
    /// it at most, so ringing it never waits.
    fn ring(&self, table: &mut Table) -> io::Result<()> {
        if table.waits && !table.rung {
            (&self.bell).write_all(&[0])?;
            table.rung = true;
        }
        Ok(())
    }
}

impl Selector {
    pub(crate) fn new() -> io::Result<Selector> {
        let (hears, bell) = io::pipe()?;
        Ok(Selector(Arc::new(State {
            #[cfg(debug_assertions)]
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            table: Mutex::default(),
            bell,
            hears,
        })))
    }

    pub(crate) fn try_clone(&self) -> io::Result<Selector> {
        Ok(Selector(Arc::clone(&self.0)))
    }

    #[cfg(debug_assertions)]
    pub(crate) fn id(&self) -> usize {
        self.0.id
    }

    pub(crate) fn select(&self, events: &mut Events, timeout: Option<Duration>) -> io::Result<()> {
        events.clear();
        let until = timeout.and_then(|t| Instant::now().checked_add(t));
        let mut fds = Vec::new();
        let mut numbers = Vec::new();
        loop {
            fds.clear();
            numbers.clear();
            fds.push(libc::pollfd {
                fd: self.0.hears.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            let mut table = self.0.table();
            for (&fd, source) in &table.sources {
                if let Some(events) = source.events {
                    fds.push(libc::pollfd {
                        fd,
                        events,
                        revents: 0,
                    });
                    numbers.push(source.number);
                }
            }
            table.waits = true;
            let woken = !table.woken.is_empty();
            drop(table);
            // Already woken: only what there is now.
            let waited = wait(&mut fds, if woken { Some(Instant::now()) } else { until });

            let mut table = self.0.table();
            table.waits = false;
            if table.rung {
                (&self.0.hears).read_exact(&mut [0])?;
                table.rung = false;
            }
            let found = waited?;
            for token in table.woken.drain(..) {
                events.push(Event {
                    token,
                    events: libc::POLLIN,
                });
            }
            for (fd, number) in fds[1..].iter().zip(&numbers) {
                if fd.revents == 0 {
                    continue;
                }
                let Some(source) = table.sources.get_mut(&fd.fd) else {
                    continue;
                };
                if source.number != *number {
                    continue;
                }
                events.push(Event {
                    token: source.token,
                    events: fd.revents,
                });
                source.events = if fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    None
                } else {
                    source.events.map(|e| e & !fd.revents)
                };
            }
            if !events.is_empty() || !found {
                return Ok(());
            }
        }
    }

    pub(crate) fn register(&self, fd: RawFd, token: Token, interests: Interest) -> io::Result<()> {
        let mut table = self.0.table();
        if table.sources.contains_key(&fd) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        table.put(fd, token, interests);
        self.0.ring(&mut table)
    }

    pub(crate) fn reregister(
        &self,
        fd: RawFd,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        let mut table = self.0.table();
        if !table.sources.contains_key(&fd) {
            return Err(io::ErrorKind::NotFound.into());
        }
        table.put(fd, token, interests);
        self.0.ring(&mut table)
    }

    pub(crate) fn deregister(&self, fd: RawFd) -> io::Result<()> {
        let mut table = self.0.table();
        table.sources.remove(&fd).ok_or(io::ErrorKind::NotFound)?;
        self.0.ring(&mut table)
    }
}

impl Table {
    fn put(&mut self, fd: RawFd, token: Token, interests: Interest) {
        self.last += 1;
        let source = Source {
            number: self.last,
            token,
            events: Some(wanted(interests)),
        };
        self.sources.insert(fd, source);
    }
}

/// Wait until one of `fds` has something, or `until`: which of the two.
fn wait(fds: &mut [libc::pollfd], until: Option<Instant>) -> io::Result<bool> {
    loop {
        // In whole milliseconds, and none of them too few.
        let left = until.map(|u| {
            u.saturating_duration_since(Instant::now())
                .as_nanos()
                .div_ceil(1_000_000)
        });
        let ms = left.map_or(-1, |ms| ms.min(i32::MAX as u128) as i32);
        // SAFETY: `fds` is as many entries as is said.
        match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) } {
            0 if left.is_some_and(|ms| ms > i32::MAX as u128) => {}
            0 => return Ok(false),
            n if n > 0 => return Ok(true),
            _ => return Err(io::Error::last_os_error()),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Waker {
    selector: Selector,
    token: Token,
}

impl Waker {
    pub(crate) fn new(selector: &Selector, token: Token) -> io::Result<Waker> {
        Ok(Waker {
            selector: selector.try_clone()?,
            token,
        })
    }

    pub(crate) fn wake(&self) -> io::Result<()> {
        let mut table = self.selector.0.table();
        if !table.woken.contains(&self.token) {
            table.woken.push(self.token);
        }
        self.selector.0.ring(&mut table)
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    token: Token,
    events: i16,
}

pub type Events = Vec<Event>;

pub mod event {
    use std::fmt;

    use super::Event;
    use crate::Token;

    pub fn token(event: &Event) -> Token {
        event.token
    }

    pub fn is_readable(event: &Event) -> bool {
        event.events & (libc::POLLIN | libc::POLLPRI) != 0
    }

    pub fn is_writable(event: &Event) -> bool {
        event.events & libc::POLLOUT != 0
    }

    pub fn is_error(event: &Event) -> bool {
        event.events & (libc::POLLERR | libc::POLLNVAL) != 0
    }

    pub fn is_read_closed(event: &Event) -> bool {
        event.events & libc::POLLHUP != 0
    }

    pub fn is_write_closed(event: &Event) -> bool {
        event.events & (libc::POLLHUP | libc::POLLERR) != 0
    }

    pub fn is_priority(event: &Event) -> bool {
        event.events & libc::POLLPRI != 0
    }

    pub fn is_aio(_: &Event) -> bool {
        false
    }

    pub fn is_lio(_: &Event) -> bool {
        false
    }

    pub fn debug_details(f: &mut fmt::Formatter<'_>, event: &Event) -> fmt::Result {
        #[allow(clippy::trivially_copy_pass_by_ref)]
        fn check_events(got: &i16, want: &i16) -> bool {
            (*got & want) != 0
        }
        debug_detail!(
            EventsDetails(i16),
            check_events,
            libc::POLLIN,
            libc::POLLPRI,
            libc::POLLOUT,
            libc::POLLERR,
            libc::POLLHUP,
            libc::POLLNVAL,
        );

        f.debug_struct("poll_event")
            .field("token", &event.token)
            .field("events", &EventsDetails(event.events))
            .finish()
    }
}
