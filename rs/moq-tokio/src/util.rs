use std::net::SocketAddr;
use std::path::PathBuf;

/// Resolve a `host:port` string to a single [`std::net::SocketAddr`],
/// falling back to `default` when `addr` is `None`.
///
/// Accepts both literal socket addresses (e.g. `[::]:443`) and DNS hostnames
/// paired with a port (e.g. `fly-global-services:443`). Only the first
/// resolved address is returned because the listener binds one UDP address.
pub(crate) fn resolve(addr: Option<&str>, default: &str) -> std::io::Result<SocketAddr> {
	use std::net::ToSocketAddrs;
	addr.unwrap_or(default)
		.to_socket_addrs()?
		.next()
		.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no addresses resolved"))
}

/// Holds a file watch open; dropping it stops the callbacks.
#[cfg(feature = "watch")]
pub(crate) type Watcher = notify::RecommendedWatcher;
/// Without the `watch` feature files are read once, so there is no watch to hold.
#[cfg(not(feature = "watch"))]
pub(crate) struct Watcher;

/// Call `changed` after one of `paths` changes, for as long as the returned [`Watcher`] lives.
///
/// Without the `watch` feature this registers nothing and never calls `changed`.
pub(crate) fn watch(paths: &[PathBuf], changed: impl FnMut() + Send + 'static) -> Result<Watcher, String> {
	#[cfg(feature = "watch")]
	return crate::watch::callback(paths, changed).map_err(|err| err.to_string());
	#[cfg(not(feature = "watch"))]
	{
		let _ = (paths, changed);
		Ok(Watcher)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn resolves_socket_literal() {
		let addr = resolve(Some("[::]:0"), "[::]:443").unwrap();
		assert!(addr.ip().is_unspecified());
		assert_eq!(addr.port(), 0);
	}

	#[test]
	fn resolves_dns_hostname() {
		let addr = resolve(Some("localhost:0"), "[::]:443").unwrap();
		assert!(addr.ip().is_loopback());
		assert_eq!(addr.port(), 0);
	}

	#[test]
	fn falls_back_to_default() {
		let addr = resolve(None, "127.0.0.1:1234").unwrap();
		assert_eq!(addr.ip().to_string(), "127.0.0.1");
		assert_eq!(addr.port(), 1234);
	}
}
