//! Which URLs stay on this host, for the HTTP clients that allow plaintext only there.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use url::{Host, Url};

/// The name [`contains`] accepts, which a client must pin to [`ADDRS`] rather than resolve.
pub const NAME: &str = "localhost";

/// Where [`NAME`] always connects. Port 0 stands for the port in the URL.
pub const ADDRS: [SocketAddr; 2] = [
	SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
	SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
];

/// Whether the URL's host is a loopback address or [`NAME`].
pub fn contains(url: &Url) -> bool {
	match url.host() {
		Some(Host::Ipv4(ip)) => ip.is_loopback(),
		Some(Host::Ipv6(ip)) => ip.is_loopback(),
		Some(Host::Domain(host)) => host == NAME,
		None => false,
	}
}

#[cfg(test)]
mod test;
