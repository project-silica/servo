use std::io;
use std::mem::size_of;
use std::net::SocketAddr;

/// What a call of the C library gave, or why it did not.
pub(super) fn check(returned: libc::c_int) -> io::Result<libc::c_int> {
    if returned < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(returned)
    }
}

/// A new socket for the family of `addr` that does not block.
pub(super) fn socket(addr: &SocketAddr, kind: libc::c_int) -> io::Result<libc::c_int> {
    let family = match addr {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    let kind = kind | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: the call takes no memory.
    check(unsafe { libc::socket(family, kind, 0) })
}

#[repr(C)]
union CAddr {
    v4: libc::sockaddr_in,
    v6: libc::sockaddr_in6,
}

/// Have `f` called with `addr` as the C library has it.
pub(super) fn with_addr(
    addr: &SocketAddr,
    f: impl FnOnce(*const libc::sockaddr, libc::socklen_t) -> libc::c_int,
) -> io::Result<()> {
    let (c, len) = match addr {
        SocketAddr::V4(a) => {
            let v4 = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: a.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(a.ip().octets()),
                },
            };
            (CAddr { v4 }, size_of::<libc::sockaddr_in>())
        }
        SocketAddr::V6(a) => {
            let v6 = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: a.port().to_be(),
                sin6_flowinfo: a.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: a.ip().octets(),
                },
                sin6_scope_id: a.scope_id(),
            };
            (CAddr { v6 }, size_of::<libc::sockaddr_in6>())
        }
    };
    check(f((&raw const c).cast(), len as libc::socklen_t)).map(drop)
}
