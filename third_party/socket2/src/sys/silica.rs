// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.

//! Silica: connections (`silica.net.Tcp`) and datagrams (`silica.net.Udp`)
//! over IPv4 and IPv6, through Silica's C library.
//!
//! What Silica's network does not have (raw and sequenced sockets, names in the
//! file system, multicast, broadcast, out-of-band data) is not declared here,
//! and the methods of `Socket` that need it do not exist on Silica.

use std::cmp::min;
use std::ffi::c_void;
use std::io::{self, IoSlice};
use std::marker::PhantomData;
use std::mem::{size_of, MaybeUninit};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};
use std::{ptr, slice};

use crate::{Domain, MsgHdr, MsgHdrMut, Protocol, RecvFlags, SockAddr, TcpKeepalive, Type};

pub(crate) use std::ffi::c_int;

pub(crate) use libc::{
    in6_addr, in_addr, linger, msghdr, sa_family_t, sockaddr_in, sockaddr_in6, sockaddr_storage,
    socklen_t,
};
pub(crate) use libc::{AF_INET, AF_INET6};
pub(crate) use libc::{IPPROTO_IP, IPPROTO_IPV6, IPPROTO_TCP, IPPROTO_UDP};
pub(crate) use libc::{IPV6_UNICAST_HOPS, IPV6_V6ONLY, IP_TTL};
pub(crate) use libc::{MSG_PEEK, MSG_TRUNC};
pub(crate) use libc::{SOCK_DGRAM, SOCK_STREAM};
pub(crate) use libc::{
    SOL_SOCKET, SO_ERROR, SO_KEEPALIVE, SO_LINGER, SO_RCVBUF, SO_RCVTIMEO, SO_REUSEADDR, SO_SNDBUF,
    SO_SNDTIMEO, SO_TYPE,
};
pub(crate) use libc::{TCP_KEEPCNT, TCP_KEEPINTVL, TCP_NODELAY};

pub(crate) type Bool = c_int;
pub(crate) type Socket = OwnedFd;
pub(crate) type RawSocket = RawFd;

/// The outcome of a call that answers -1 when it fails.
fn done(outcome: c_int) -> io::Result<c_int> {
    if outcome == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(outcome)
    }
}

/// The outcome of a call that answers how many bytes it moved.
fn moved(outcome: libc::ssize_t) -> io::Result<usize> {
    usize::try_from(outcome).map_err(|_| io::Error::last_os_error())
}

impl_debug!(Domain, libc::AF_INET, libc::AF_INET6, libc::AF_UNSPEC);
impl_debug!(Type, libc::SOCK_STREAM, libc::SOCK_DGRAM);
impl_debug!(Protocol, libc::IPPROTO_TCP, libc::IPPROTO_UDP);

impl std::fmt::Debug for RecvFlags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecvFlags")
            .field("is_truncated", &self.is_truncated())
            .finish()
    }
}

#[repr(transparent)]
pub struct MaybeUninitSlice<'a> {
    vec: libc::iovec,
    _lifetime: PhantomData<&'a mut [MaybeUninit<u8>]>,
}

// SAFETY: it is a `&mut [MaybeUninit<u8>]` in the form the C library takes.
unsafe impl Send for MaybeUninitSlice<'_> {}
// SAFETY: as above.
unsafe impl Sync for MaybeUninitSlice<'_> {}

impl<'a> MaybeUninitSlice<'a> {
    pub(crate) fn new(buf: &'a mut [MaybeUninit<u8>]) -> MaybeUninitSlice<'a> {
        MaybeUninitSlice {
            vec: libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            },
            _lifetime: PhantomData,
        }
    }

    pub(crate) fn as_slice(&self) -> &[MaybeUninit<u8>] {
        // SAFETY: `new` made it of a slice borrowed for `'a`.
        unsafe { slice::from_raw_parts(self.vec.iov_base.cast(), self.vec.iov_len) }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [MaybeUninit<u8>] {
        // SAFETY: `new` made it of a slice borrowed for `'a`, for writing.
        unsafe { slice::from_raw_parts_mut(self.vec.iov_base.cast(), self.vec.iov_len) }
    }
}

pub(crate) fn set_msghdr_name(msg: &mut msghdr, name: &SockAddr) {
    msg.msg_name = name.as_ptr().cast_mut().cast();
    msg.msg_namelen = name.len();
}

pub(crate) fn set_msghdr_iov(msg: &mut msghdr, ptr: *mut libc::iovec, len: usize) {
    msg.msg_iov = ptr;
    msg.msg_iovlen = c_int::try_from(len).unwrap_or(c_int::MAX);
}

pub(crate) fn set_msghdr_control(msg: &mut msghdr, ptr: *mut c_void, len: usize) {
    msg.msg_control = ptr;
    msg.msg_controllen = socklen_t::try_from(len).unwrap_or(socklen_t::MAX);
}

pub(crate) fn set_msghdr_flags(msg: &mut msghdr, flags: c_int) {
    msg.msg_flags = flags;
}

pub(crate) fn msghdr_flags(msg: &msghdr) -> RecvFlags {
    RecvFlags(msg.msg_flags)
}

pub(crate) fn msghdr_control_len(msg: &msghdr) -> usize {
    msg.msg_controllen as usize
}

pub(crate) unsafe fn socket_from_raw(socket: RawSocket) -> Socket {
    // SAFETY: the caller gives the descriptor away.
    unsafe { Socket::from_raw_fd(socket) }
}

pub(crate) fn socket_as_raw(socket: &Socket) -> RawSocket {
    socket.as_raw_fd()
}

pub(crate) fn socket_into_raw(socket: Socket) -> RawSocket {
    socket.into_raw_fd()
}

pub(crate) fn socket(family: c_int, ty: c_int, protocol: c_int) -> io::Result<RawSocket> {
    // SAFETY: no memory is passed.
    done(unsafe { libc::socket(family, ty, protocol) })
}

pub(crate) fn bind(fd: RawSocket, addr: &SockAddr) -> io::Result<()> {
    // SAFETY: `addr` is an address of `addr.len()` bytes.
    done(unsafe { libc::bind(fd, addr.as_ptr().cast(), addr.len()) }).map(drop)
}

pub(crate) fn connect(fd: RawSocket, addr: &SockAddr) -> io::Result<()> {
    // SAFETY: `addr` is an address of `addr.len()` bytes.
    done(unsafe { libc::connect(fd, addr.as_ptr().cast(), addr.len()) }).map(drop)
}

/// Waits for a connection in progress. `SO_ERROR` tells what became of it.
pub(crate) fn poll_connect(socket: &crate::Socket, timeout: Duration) -> io::Result<()> {
    let start = Instant::now();
    let mut wait = libc::pollfd {
        fd: socket.as_raw(),
        events: libc::POLLOUT,
        revents: 0,
    };
    loop {
        let Some(left) = timeout
            .checked_sub(start.elapsed())
            .filter(|left| !left.is_zero())
        else {
            return Err(io::ErrorKind::TimedOut.into());
        };
        // Part of a millisecond is waited for as a whole one, not as none.
        let left = c_int::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(c_int::MAX);
        // SAFETY: `wait` is one `pollfd`.
        if done(unsafe { libc::poll(&mut wait, 1, left) })? != 0 {
            return socket.take_error()?.map_or(Ok(()), Err);
        }
    }
}

pub(crate) fn listen(fd: RawSocket, backlog: c_int) -> io::Result<()> {
    // SAFETY: no memory is passed.
    done(unsafe { libc::listen(fd, backlog) }).map(drop)
}

pub(crate) fn accept(fd: RawSocket) -> io::Result<(RawSocket, SockAddr)> {
    // SAFETY: `accept` writes the address and its length.
    unsafe { SockAddr::try_init(|storage, len| done(libc::accept(fd, storage.cast(), len))) }
}

pub(crate) fn getsockname(fd: RawSocket) -> io::Result<SockAddr> {
    // SAFETY: `getsockname` writes the address and its length.
    unsafe { SockAddr::try_init(|storage, len| done(libc::getsockname(fd, storage.cast(), len))) }
        .map(|(_, addr)| addr)
}

pub(crate) fn getpeername(fd: RawSocket) -> io::Result<SockAddr> {
    // SAFETY: `getpeername` writes the address and its length.
    unsafe { SockAddr::try_init(|storage, len| done(libc::getpeername(fd, storage.cast(), len))) }
        .map(|(_, addr)| addr)
}

pub(crate) fn try_clone(fd: RawSocket) -> io::Result<RawSocket> {
    // SAFETY: no memory is passed.
    done(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) })
}

#[cfg(feature = "all")]
pub(crate) fn nonblocking(fd: RawSocket) -> io::Result<bool> {
    // SAFETY: no memory is passed.
    done(unsafe { libc::fcntl(fd, libc::F_GETFL) }).map(|flags| flags & libc::O_NONBLOCK != 0)
}

pub(crate) fn set_nonblocking(fd: RawSocket, nonblocking: bool) -> io::Result<()> {
    let mut on = c_int::from(nonblocking);
    // SAFETY: `FIONBIO` reads one `int`.
    done(unsafe { libc::ioctl(fd, libc::FIONBIO, &mut on) }).map(drop)
}

pub(crate) fn shutdown(fd: RawSocket, how: Shutdown) -> io::Result<()> {
    let how = match how {
        Shutdown::Write => libc::SHUT_WR,
        Shutdown::Read => libc::SHUT_RD,
        Shutdown::Both => libc::SHUT_RDWR,
    };
    // SAFETY: no memory is passed.
    done(unsafe { libc::shutdown(fd, how) }).map(drop)
}

pub(crate) fn recv(fd: RawSocket, buf: &mut [MaybeUninit<u8>], flags: c_int) -> io::Result<usize> {
    // SAFETY: `buf` is `buf.len()` bytes for writing.
    moved(unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), flags) })
}

pub(crate) fn recv_from(
    fd: RawSocket,
    buf: &mut [MaybeUninit<u8>],
    flags: c_int,
) -> io::Result<(usize, SockAddr)> {
    let (into, len) = (buf.as_mut_ptr().cast(), buf.len());
    // SAFETY: `recvfrom` writes the address and its length; `into` is `len`
    // bytes for writing.
    unsafe {
        SockAddr::try_init(|addr, addr_len| {
            moved(libc::recvfrom(fd, into, len, flags, addr.cast(), addr_len))
        })
    }
}

pub(crate) fn peek_sender(fd: RawSocket) -> io::Result<SockAddr> {
    recv_from(fd, &mut [], MSG_PEEK).map(|(_, sender)| sender)
}

pub(crate) fn recv_vectored(
    fd: RawSocket,
    bufs: &mut [crate::MaybeUninitSlice<'_>],
    flags: c_int,
) -> io::Result<(usize, RecvFlags)> {
    let mut msg = MsgHdrMut::new().with_buffers(bufs);
    let n = recvmsg(fd, &mut msg, flags)?;
    Ok((n, msg.flags()))
}

pub(crate) fn recv_from_vectored(
    fd: RawSocket,
    bufs: &mut [crate::MaybeUninitSlice<'_>],
    flags: c_int,
) -> io::Result<(usize, RecvFlags, SockAddr)> {
    let mut msg = MsgHdrMut::new().with_buffers(bufs);
    // SAFETY: `recvmsg` writes the address, and its length to `msg_namelen`.
    let (n, addr) = unsafe {
        SockAddr::try_init(|storage, len| {
            msg.inner.msg_name = storage.cast();
            msg.inner.msg_namelen = *len;
            let n = recvmsg(fd, &mut msg, flags)?;
            *len = msg.inner.msg_namelen;
            Ok(n)
        })?
    };
    Ok((n, msg.flags(), addr))
}

pub(crate) fn recvmsg(
    fd: RawSocket,
    msg: &mut MsgHdrMut<'_, '_, '_>,
    flags: c_int,
) -> io::Result<usize> {
    // SAFETY: a `MsgHdrMut` holds only buffers it borrows for writing.
    moved(unsafe { libc::recvmsg(fd, &mut msg.inner, flags) })
}

pub(crate) fn send(fd: RawSocket, buf: &[u8], flags: c_int) -> io::Result<usize> {
    // SAFETY: `buf` is `buf.len()` bytes.
    moved(unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), flags) })
}

pub(crate) fn send_vectored(
    fd: RawSocket,
    bufs: &[IoSlice<'_>],
    flags: c_int,
) -> io::Result<usize> {
    sendmsg(fd, &MsgHdr::new().with_buffers(bufs), flags)
}

pub(crate) fn send_to(
    fd: RawSocket,
    buf: &[u8],
    addr: &SockAddr,
    flags: c_int,
) -> io::Result<usize> {
    let (from, len) = (buf.as_ptr().cast(), buf.len());
    // SAFETY: `from` is `len` bytes, and `addr` an address of `addr.len()`.
    moved(unsafe { libc::sendto(fd, from, len, flags, addr.as_ptr().cast(), addr.len()) })
}

pub(crate) fn send_to_vectored(
    fd: RawSocket,
    bufs: &[IoSlice<'_>],
    addr: &SockAddr,
    flags: c_int,
) -> io::Result<usize> {
    let msg = MsgHdr::new().with_addr(addr).with_buffers(bufs);
    sendmsg(fd, &msg, flags)
}

pub(crate) fn sendmsg(fd: RawSocket, msg: &MsgHdr<'_, '_, '_>, flags: c_int) -> io::Result<usize> {
    // SAFETY: a `MsgHdr` holds only buffers it borrows.
    moved(unsafe { libc::sendmsg(fd, &msg.inner, flags) })
}

/// A time limit of a socket; none is written as zero.
pub(crate) fn timeout_opt(fd: RawSocket, opt: c_int, val: c_int) -> io::Result<Option<Duration>> {
    // SAFETY: the options for time limits are a `timeval`.
    let limit: libc::timeval = unsafe { getsockopt(fd, opt, val)? };
    let limit = Duration::from_secs(limit.tv_sec as u64)
        + Duration::from_micros(limit.tv_usec as u64);
    Ok(Some(limit).filter(|limit| !limit.is_zero()))
}

/// Sets a time limit of a socket; none is written as zero.
pub(crate) fn set_timeout_opt(
    fd: RawSocket,
    opt: c_int,
    val: c_int,
    duration: Option<Duration>,
) -> io::Result<()> {
    let limit = duration.unwrap_or(Duration::ZERO);
    let mut limit = libc::timeval {
        tv_sec: libc::time_t::try_from(limit.as_secs()).unwrap_or(libc::time_t::MAX),
        tv_usec: libc::suseconds_t::from(limit.subsec_micros()),
    };
    // A limit shorter than can be written is not the same as no limit.
    if duration.is_some_and(|d| !d.is_zero()) && limit.tv_sec == 0 && limit.tv_usec == 0 {
        limit.tv_usec = 1;
    }
    // SAFETY: the options for time limits are a `timeval`.
    unsafe { setsockopt(fd, opt, val, limit) }
}

#[cfg(feature = "all")]
pub(crate) fn tcp_keepalive_time(fd: RawSocket) -> io::Result<Duration> {
    // SAFETY: `TCP_KEEPIDLE` is an `int`.
    let seconds: c_int = unsafe { getsockopt(fd, IPPROTO_TCP, libc::TCP_KEEPIDLE)? };
    Ok(Duration::from_secs(seconds as u64))
}

pub(crate) fn set_tcp_keepalive(fd: RawSocket, keepalive: &TcpKeepalive) -> io::Result<()> {
    let seconds = |d: Duration| min(d.as_secs(), c_int::MAX as u64) as c_int;
    let options = [
        (libc::TCP_KEEPIDLE, keepalive.time.map(seconds)),
        (TCP_KEEPINTVL, keepalive.interval.map(seconds)),
        (
            TCP_KEEPCNT,
            keepalive
                .retries
                .map(|n| c_int::try_from(n).unwrap_or(c_int::MAX)),
        ),
    ];
    for (option, value) in options {
        if let Some(value) = value {
            // SAFETY: each of the three is an `int`.
            unsafe { setsockopt(fd, IPPROTO_TCP, option, value)? }
        }
    }
    Ok(())
}

/// Caller must ensure `T` is the correct type for `opt` and `val`.
pub(crate) unsafe fn getsockopt<T>(fd: RawSocket, opt: c_int, val: c_int) -> io::Result<T> {
    let mut payload = MaybeUninit::<T>::uninit();
    let mut len = size_of::<T>() as socklen_t;
    // SAFETY: `payload` is `len` bytes for writing.
    done(unsafe { libc::getsockopt(fd, opt, val, payload.as_mut_ptr().cast(), &mut len) })?;
    debug_assert_eq!(len as usize, size_of::<T>());
    // SAFETY: the caller chose the option's type, and `getsockopt` wrote it.
    Ok(unsafe { payload.assume_init() })
}

/// Caller must ensure `T` is the correct type for `opt` and `val`.
pub(crate) unsafe fn setsockopt<T>(
    fd: RawSocket,
    opt: c_int,
    val: c_int,
    payload: T,
) -> io::Result<()> {
    let len = size_of::<T>() as socklen_t;
    // SAFETY: `payload` is `len` bytes.
    done(unsafe { libc::setsockopt(fd, opt, val, ptr::addr_of!(payload).cast(), len) }).map(drop)
}

pub(crate) const fn to_in_addr(addr: &Ipv4Addr) -> in_addr {
    in_addr {
        s_addr: u32::from_ne_bytes(addr.octets()),
    }
}

pub(crate) fn from_in_addr(in_addr: in_addr) -> Ipv4Addr {
    Ipv4Addr::from(in_addr.s_addr.to_ne_bytes())
}

pub(crate) const fn to_in6_addr(addr: &Ipv6Addr) -> in6_addr {
    in6_addr {
        s6_addr: addr.octets(),
    }
}

pub(crate) fn from_in6_addr(addr: in6_addr) -> Ipv6Addr {
    Ipv6Addr::from(addr.s6_addr)
}

impl AsFd for crate::Socket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: the descriptor is open as long as `self`.
        unsafe { BorrowedFd::borrow_raw(self.as_raw()) }
    }
}

impl AsRawFd for crate::Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.as_raw()
    }
}

impl From<crate::Socket> for OwnedFd {
    fn from(sock: crate::Socket) -> OwnedFd {
        // SAFETY: `into_raw` gives the descriptor away.
        unsafe { OwnedFd::from_raw_fd(sock.into_raw()) }
    }
}

impl IntoRawFd for crate::Socket {
    fn into_raw_fd(self) -> RawFd {
        self.into_raw()
    }
}

impl From<OwnedFd> for crate::Socket {
    fn from(fd: OwnedFd) -> crate::Socket {
        crate::Socket::from_raw(fd.into_raw_fd())
    }
}

impl FromRawFd for crate::Socket {
    unsafe fn from_raw_fd(fd: RawFd) -> crate::Socket {
        crate::Socket::from_raw(fd)
    }
}
