//! Binding is the authority: a listing of listeners leaves out another user's or root's, so a port handed out
//! on its word may be served by someone else: #3659.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindOutcome {
    Bound,
    /// By a socket of any user.
    InUse,
    /// This host has no such address (IPv6 on a host without it).
    Absent,
    /// Some other way, so it says nothing.
    Failed,
}

/// Each probed exactly: under `SO_REUSEADDR` macOS refuses a bind only at the same address, and another
/// user's listener is refused only in its own family: #3659.
pub const PROBED: [IpAddr; 4] = [
    IpAddr::V4(Ipv4Addr::LOCALHOST),
    IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    IpAddr::V6(Ipv6Addr::LOCALHOST),
    IpAddr::V6(Ipv6Addr::UNSPECIFIED),
];

/// Every host has IPv4, so another failure there says nothing; for IPv6 it is a host without it.
pub fn bind_outcome(addr: IpAddr, result: &std::io::Result<()>) -> BindOutcome {
    match result {
        Ok(()) => BindOutcome::Bound,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => BindOutcome::InUse,
        Err(_) if addr.is_ipv6() => BindOutcome::Absent,
        Err(_) => BindOutcome::Failed,
    }
}

pub fn bind_probe(port: u16) -> Vec<BindOutcome> {
    bind_probe_holding(port, &|_, _| {})
}

/// Calls `held` with each address, and the probe's file descriptor, while its bind holds it.
pub(crate) fn bind_probe_holding(port: u16, held: &dyn Fn(SocketAddr, i32)) -> Vec<BindOutcome> {
    PROBED.iter().map(|&ip| bind_outcome(ip, &bind_only(SocketAddr::new(ip, port), held))).collect()
}

/// Never listens: that can raise the firewall's prompt on a Mac. `SO_REUSEADDR`, as std sets it, so a
/// port in `TIME_WAIT` reads as free: #3659.
#[cfg(unix)]
fn bind_only(at: SocketAddr, held: &dyn Fn(SocketAddr, i32)) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let socket = probe_socket(if at.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 })?;
    let on: libc::c_int = 1;
    let on_len = std::mem::size_of_val(&on) as libc::socklen_t;
    let raw = socket.as_raw_fd();
    checked(unsafe { libc::setsockopt(raw, libc::SOL_SOCKET, libc::SO_REUSEADDR, (&on as *const libc::c_int).cast(), on_len) })?;
    checked(bind_raw(raw, at))?;
    held(at, raw);
    Ok(())
}

/// Close-on-exec, atomically where the kernel can: a child spawned on another thread during the probe
/// must not inherit the socket and hold the port: #3659.
#[cfg(unix)]
fn probe_socket(family: libc::c_int) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let fd = checked(unsafe { libc::socket(family, libc::SOCK_STREAM | SOCKET_CLOEXEC, 0) })?;
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    checked(unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    Ok(socket)
}

/// macOS's `socket(2)` takes no such flag.
#[cfg(target_os = "linux")]
const SOCKET_CLOEXEC: libc::c_int = libc::SOCK_CLOEXEC;
#[cfg(all(unix, not(target_os = "linux")))]
const SOCKET_CLOEXEC: libc::c_int = 0;

/// No answer, so the port reads as busy.
#[cfg(not(unix))]
fn bind_only(_at: SocketAddr, _held: &dyn Fn(SocketAddr, i32)) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(unix)]
fn checked(rc: libc::c_int) -> std::io::Result<libc::c_int> {
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// BSD's `sin_len` stays zero: the kernel sets it from the length passed.
#[cfg(unix)]
fn bind_raw(fd: libc::c_int, at: SocketAddr) -> libc::c_int {
    match at {
        SocketAddr::V4(v4) => {
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = v4.port().to_be();
            sa.sin_addr.s_addr = u32::from(*v4.ip()).to_be();
            bind_sockaddr(fd, &sa)
        }
        SocketAddr::V6(v6) => {
            let mut sa: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sa.sin6_port = v6.port().to_be();
            sa.sin6_addr.s6_addr = v6.ip().octets();
            bind_sockaddr(fd, &sa)
        }
    }
}

#[cfg(unix)]
fn bind_sockaddr<T>(fd: libc::c_int, sa: &T) -> libc::c_int {
    unsafe { libc::bind(fd, (sa as *const T).cast(), std::mem::size_of::<T>() as libc::socklen_t) }
}

/// `visible` is `None` when the host cannot list listeners, which leaves the binds to decide.
pub fn port_free_from(binds: &[BindOutcome], visible: Option<&[u32]>) -> bool {
    let bound = binds.contains(&BindOutcome::Bound);
    let unrefused = binds.iter().all(|b| matches!(b, BindOutcome::Bound | BindOutcome::Absent));
    bound && unrefused && visible.is_none_or(|pids| pids.is_empty())
}

pub fn tcp_port_free(port: u16) -> bool {
    port_free_from(&bind_probe(port), crate::current().tcp_listeners(port).as_deref())
}
