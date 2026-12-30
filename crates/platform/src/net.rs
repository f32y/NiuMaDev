//! Cross-platform multicast UDP socket primitives for LAN service discovery.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6, UdpSocket as StdUdpSocket};

use socket2::{Domain, Protocol, SockAddr, SockRef, Socket, Type};
use tokio::net::UdpSocket;

/// Binds a non-blocking IPv4 multicast UDP socket shared across local responders (such as mDNS).
pub fn bind_multicast_udp_v4(port: u16, multicast_ttl: u32) -> io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    let _ = sock.set_reuse_port(true);
    sock.set_nonblocking(true)?;
    sock.bind(&SockAddr::from(SocketAddrV4::new(
        Ipv4Addr::UNSPECIFIED,
        port,
    )))?;
    let _ = sock.set_multicast_ttl_v4(multicast_ttl);
    let _ = sock.set_multicast_loop_v4(true);
    let std_sock: StdUdpSocket = sock.into();

    UdpSocket::from_std(std_sock)
}

/// Binds a non-blocking IPv6-only multicast UDP socket shared across local responders.
pub fn bind_multicast_udp_v6(port: u16, multicast_hops: u32) -> io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    let _ = sock.set_reuse_port(true);
    sock.set_only_v6(true)?;
    sock.set_nonblocking(true)?;

    sock.bind(&SockAddr::from(SocketAddrV6::new(
        Ipv6Addr::UNSPECIFIED,
        port,
        0,
        0,
    )))?;

    let _ = sock.set_multicast_hops_v6(multicast_hops);
    let _ = sock.set_multicast_loop_v6(true);
    let std_sock: StdUdpSocket = sock.into();

    UdpSocket::from_std(std_sock)
}

/// Selects the outgoing IPv4 interface for multicast datagrams sent on `socket`.
pub fn set_multicast_if_v4(socket: &UdpSocket, iface: Ipv4Addr) -> io::Result<()> {
    SockRef::from(socket).set_multicast_if_v4(&iface)
}

/// Selects the outgoing IPv6 interface index for multicast datagrams sent on `socket`.
pub fn set_multicast_if_v6(socket: &UdpSocket, iface_index: u32) -> io::Result<()> {
    SockRef::from(socket).set_multicast_if_v6(iface_index)
}
