//! Notices when this machine changes to another network.

use rustix::io::Errno;
use rustix::net::{self, AddressFamily, RecvFlags, SocketFlags, SocketType, netlink};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Mutex, PoisonError};

/// Which way packets to the server take.
struct Route {
    server: SocketAddr,
    /// Our own address on this way, or none without a network.
    source: Option<IpAddr>,
}

impl Route {
    /// Whether connections made before can't be used any more. Without a
    /// network, there is nothing better to use yet. Afterwards, even the same
    /// address may belong to another network.
    fn update(&mut self, source: Option<IpAddr>) -> bool {
        let changed = source.is_some() && source != self.source;
        self.source = source;
        changed
    }
}

/// Asks the kernel without sending anything.
fn source(server: SocketAddr) -> Option<IpAddr> {
    let any: IpAddr = if server.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
    let socket = UdpSocket::bind((any, 0)).ok()?;
    socket.connect(server).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

pub(crate) struct Network(Mutex<Route>);

impl Network {
    pub(crate) fn new() -> Self {
        // Until the server's address is known, any on the internet will do.
        let server = SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 443));
        Self(Route { server, source: source(server) }.into())
    }

    /// The server has answered from here.
    pub(crate) fn reached(&self, server: SocketAddr) {
        let mut route = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if route.server != server {
            *route = Route { server, source: source(server) };
        }
    }

    /// Calls `changed` for every new network. Only returns if that is impossible.
    pub(crate) fn watch(&self, changed: impl Fn()) -> io::Error {
        let groups =
            libc::RTMGRP_IPV4_IFADDR | libc::RTMGRP_IPV6_IFADDR | libc::RTMGRP_IPV4_ROUTE | libc::RTMGRP_IPV6_ROUTE;
        let address = netlink::SocketAddrNetlink::new(0, groups as u32);
        let open = || {
            // The first protocol is the one about networks.
            let socket = net::socket_with(AddressFamily::NETLINK, SocketType::RAW, SocketFlags::CLOEXEC, None)?;
            net::bind(&socket, &address)?;
            Ok::<_, Errno>(socket)
        };
        let socket = match open() {
            Ok(socket) => socket,
            // Untested: Linux only refuses this in very strict sandboxes.
            Err(e) => return e.into(),
        };
        loop {
            {
                let mut route = self.0.lock().unwrap_or_else(PoisonError::into_inner);
                let now = source(route.server);
                if route.update(now) {
                    drop(route);
                    changed();
                }
            }
            // Many changes don't matter, e.g. of containers. What they say is
            // ignored, so it may be cut off, or lost if there is too much.
            match net::recv(&socket, &mut [0; 64], RecvFlags::empty()) {
                Ok(_) | Err(Errno::INTR | Errno::NOBUFS) => {}
                Err(e) => return e.into(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_another_network_counts() {
        let [home, train] = [[192, 168, 178, 38], [10, 0, 0, 7]].map(|ip| Some(IpAddr::from(ip)));
        let mut route = Route { server: SocketAddr::from(([192, 0, 2, 1], 443)), source: home };
        assert!(!route.update(home), "something else has changed");
        assert!(route.update(train));
        assert!(!route.update(None), "nothing to connect with");
        assert!(route.update(train), "the same address in another network");
        assert!(!route.update(train));
    }

    #[test]
    fn the_way_to_the_real_server_counts() {
        let network = Network::new();
        let server = SocketAddr::from((Ipv4Addr::LOCALHOST, 443));
        network.reached(server);
        let route = network.0.lock().unwrap();
        assert_eq!((route.server, route.source), (server, Some(server.ip())));
    }
}
