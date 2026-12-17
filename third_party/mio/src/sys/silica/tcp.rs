use std::io;
use std::mem::size_of;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;

use super::net::{check, socket, with_addr};

pub(crate) fn new_for_addr(addr: SocketAddr) -> io::Result<libc::c_int> {
    socket(&addr, libc::SOCK_STREAM)
}

pub(crate) fn bind(listener: &TcpListener, addr: SocketAddr) -> io::Result<()> {
    // SAFETY: the address is `len` bytes for the length of the call.
    with_addr(&addr, |a, len| unsafe { libc::bind(listener.as_raw_fd(), a, len) })
}

pub(crate) fn connect(stream: &TcpStream, addr: SocketAddr) -> io::Result<()> {
    // SAFETY: the address is `len` bytes for the length of the call.
    match with_addr(&addr, |a, len| unsafe { libc::connect(stream.as_raw_fd(), a, len) }) {
        Err(e) if e.raw_os_error() != Some(libc::EINPROGRESS) => Err(e),
        _ => Ok(()),
    }
}

pub(crate) fn listen(listener: &TcpListener, backlog: i32) -> io::Result<()> {
    // SAFETY: the call takes no memory.
    check(unsafe { libc::listen(listener.as_raw_fd(), backlog) }).map(drop)
}

pub(crate) fn set_reuseaddr(listener: &TcpListener, reuseaddr: bool) -> io::Result<()> {
    let on = libc::c_int::from(reuseaddr);
    // SAFETY: the option's value is an int, and as long as is said.
    check(unsafe {
        libc::setsockopt(
            listener.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&raw const on).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    })
    .map(drop)
}

pub(crate) fn accept(listener: &TcpListener) -> io::Result<(TcpStream, SocketAddr)> {
    let (stream, addr) = listener.accept()?;
    stream.set_nonblocking(true)?;
    Ok((stream, addr))
}
