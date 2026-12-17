use std::io;
use std::os::fd::RawFd;

use super::Selector;
use crate::{Interest, Registry, Token};

/// Where a source is registered, to wait for it again when it has no more to
/// give (see [`super::selector`]).
#[derive(Debug)]
pub(crate) struct IoSourceState(Option<Registration>);

#[derive(Debug)]
struct Registration {
    selector: Selector,
    token: Token,
    interests: Interest,
    fd: RawFd,
}

impl IoSourceState {
    pub(crate) fn new() -> IoSourceState {
        IoSourceState(None)
    }

    pub(crate) fn do_io<T, F, R>(&self, f: F, io: &T) -> io::Result<R>
    where
        F: FnOnce(&T) -> io::Result<R>,
    {
        let result = f(io);
        if let (Err(err), Some(r)) = (&result, &self.0) {
            if err.kind() == io::ErrorKind::WouldBlock {
                r.selector.reregister(r.fd, r.token, r.interests)?;
            }
        }
        result
    }

    pub(crate) fn register(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
        fd: RawFd,
    ) -> io::Result<()> {
        if self.0.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let selector = registry.selector().try_clone()?;
        selector.register(fd, token, interests)?;
        self.0 = Some(Registration {
            selector,
            token,
            interests,
            fd,
        });
        Ok(())
    }

    pub(crate) fn reregister(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
        fd: RawFd,
    ) -> io::Result<()> {
        let Some(r) = &mut self.0 else {
            return Err(io::ErrorKind::NotFound.into());
        };
        registry.selector().reregister(fd, token, interests)?;
        (r.token, r.interests) = (token, interests);
        Ok(())
    }

    pub(crate) fn deregister(&mut self, registry: &Registry, fd: RawFd) -> io::Result<()> {
        self.0.take().ok_or(io::ErrorKind::NotFound)?;
        registry.selector().deregister(fd)
    }
}

/// A source dropped while it is registered closes its descriptor, and the
/// next to have its number is another's.
impl Drop for IoSourceState {
    fn drop(&mut self) {
        if let Some(r) = self.0.take() {
            let _ = r.selector.deregister(r.fd);
        }
    }
}
