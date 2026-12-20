//! Judging the URI a peer's GOAWAY names, and catching peers that bounce a connection between them.

use url::Url;

use super::Failure;

/// What to do with the URI a peer names in its GOAWAY.
///
/// The URI is dialed exactly as given, so it must carry whatever credentials the
/// new endpoint needs. Nothing from the current session is copied onto it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "test-support", derive(Hash))]
pub enum Redirect {
	/// Follow any URI that does not downgrade the scheme, letting the peer name the
	/// host as well as the port.
	///
	/// The host is dialed as written, so this hands the peer whatever this process
	/// can reach: a name it controls can carry an A record for loopback, a private
	/// range, or the metadata service, and nothing here resolves it to find out. A
	/// *literal* loopback, private, link-local, or IPC target is still refused, but
	/// that catches a misconfigured peer, not a hostile one. Use it only with an
	/// upstream trusted with the local network and with the tokens every session presents.
	Follow,
	/// Follow only when the host matches the dialed URL, so a peer can move us
	/// between ports or schemes but not to another host. The default.
	#[default]
	SameHost,
	/// Ignore the URI and redial the current targets.
	Ignore,
}

impl Redirect {
	/// The URL a GOAWAY assigns. `Ok(None)` keeps the current targets (the peer named no
	/// URI, or the policy ignores a URI it could parse), `Ok(Some)` replaces them, and `Err`
	/// is an explicit URI this policy refuses. A malformed URI is refused even under
	/// [`Self::Ignore`].
	///
	/// `pinned` is a certificate pin, which can only verify the host it was configured
	/// for, so it refuses a host change from an encrypted scheme even under [`Self::Follow`].
	pub(super) fn target(&self, uri: &str, current: &Url, pinned: bool) -> Result<Option<Url>, Failure> {
		if uri.is_empty() {
			return Ok(None);
		}

		// The URI can carry credentials, so the error names the reason, never the URI.
		// Parse before `Ignore`: a malformed redirect is terminal even when the policy
		// would otherwise stay on the current targets.
		let target = uri
			.parse::<Url>()
			.map_err(|_| Failure::Refused("the GOAWAY URI is malformed"))?;
		if matches!(self, Self::Ignore) {
			return Ok(None);
		}

		if scheme_tier(target.scheme()) < scheme_tier(current.scheme()) {
			return Err(Failure::Refused("the GOAWAY redirect downgrades the scheme"));
		}

		// Only as far as the URL itself says: a name is dialed, never resolved here,
		// so this refuses a peer that names a local address outright and says
		// nothing about one that hides the same address behind a hostname. That gap
		// is why [`Self::SameHost`] is the default; see [`is_local`].
		if is_local(&target) && !is_local(current) {
			return Err(Failure::Refused(
				"the GOAWAY redirect widens reachability to a local address",
			));
		}

		// Host only, not the full authority: the port is what a peer legitimately
		// moves us across when it hands off to a sibling process on the same box.
		let same_host = target.host_str() == current.host_str();
		if matches!(self, Self::SameHost) && !same_host {
			return Err(Failure::Refused("the GOAWAY redirect leaves the current host"));
		}
		// Only an encrypted dial installs the verifier a pin configures; tcp, unix, and
		// plaintext WebSocket never consult it.
		if pinned && encrypted(current.scheme()) && !same_host {
			return Err(Failure::Refused(
				"the GOAWAY redirect leaves the host a certificate pin verifies",
			));
		}

		Ok(Some(target))
	}
}

/// Whether a dial over `scheme` is encrypted, verifying the peer's certificate.
fn encrypted(scheme: &str) -> bool {
	scheme_tier(scheme) == 2
}

/// Rank a scheme so a peer-supplied redirect cannot silently drop encryption.
/// Unknown schemes rank lowest, so a forgotten classification is refused.
fn scheme_tier(scheme: &str) -> u8 {
	match scheme {
		"https" | "moqt" | "moql" | "wss" | "tls" => 2,
		"tcp" | "ws" | "http" => 1,
		// `unix` lands here deliberately: local IPC is not an upgrade over a
		// network transport, it is a different reachability class (see `is_local`).
		_ => 0,
	}
}

/// Whether a URL *says* it names something only reachable from this host or
/// network.
///
/// A judgement about the URL, not about where a dial would land. Literals and
/// `localhost` are decided here; every other name is left alone, since the
/// address behind it is chosen by whoever runs its DNS and can change between
/// this call and the dial. So a `false` here means "not local on its face", never
/// "verified remote".
fn is_local(url: &Url) -> bool {
	match url.host() {
		// A non-special scheme (`moqt://127.1`, and every other scheme but
		// `http`/`https`/`ws`/`wss`) keeps its host opaque, while the dial resolves it
		// like an address in any spelling `inet_aton` accepts. Reading it back through
		// https decodes the same IPv4 spellings (WHATWG's host parser), as js/net does.
		Some(url::Host::Domain(host)) => match Url::parse(&format!("https://{host}/"))
			.ok()
			.and_then(|u| u.host().map(|h| h.to_owned()))
		{
			Some(url::Host::Ipv4(ip)) => is_local_ip(ip.into()),
			Some(url::Host::Ipv6(ip)) => is_local_ip(ip.into()),
			Some(url::Host::Domain(name)) => {
				// A trailing dot names the same host from the root.
				let name = name.strip_suffix('.').unwrap_or(&name);
				name == "localhost" || name.ends_with(".localhost")
			}
			// Unparsable as a special host: judge the opaque text as written.
			None => match host.parse::<std::net::IpAddr>() {
				Ok(ip) => is_local_ip(ip),
				Err(_) => host == "localhost" || host.ends_with(".localhost"),
			},
		},
		Some(url::Host::Ipv4(ip)) => is_local_ip(ip.into()),
		Some(url::Host::Ipv6(ip)) => is_local_ip(ip.into()),
		// No host at all, e.g. a `unix:` socket path.
		None => true,
	}
}

/// Whether an address literal is one only this host or network can reach.
fn is_local_ip(ip: std::net::IpAddr) -> bool {
	match ip {
		std::net::IpAddr::V4(ip) => is_local_v4(ip),
		// An IPv4-mapped address reaches the same host as the v4 it wraps, so judge
		// it by that rather than by the v6 rules.
		std::net::IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
			Some(v4) => is_local_v4(v4),
			None => ip.is_loopback() || ip.is_unspecified() || ip.is_unique_local() || ip.is_unicast_link_local(),
		},
	}
}

fn is_local_v4(ip: std::net::Ipv4Addr) -> bool {
	ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
}

/// Where `url` dials, without its userinfo, query, or fragment, where a peer may mint fresh
/// credentials on every redirect. Two URLs that differ only there reach the same endpoint.
pub(super) fn endpoint(url: &Url) -> Url {
	let mut bare = url.clone();
	// Only fails for a URL that cannot carry userinfo, which then has none to strip.
	let _ = bare.set_username("");
	let _ = bare.set_password(None);
	bare.set_query(None);
	bare.set_fragment(None);
	bare
}

/// Formats a dial URL for logs and errors as scheme, host, and port only.
///
/// A URL can carry a credential in its userinfo, query, or path (raw QUIC has no headers,
/// so a membership proof rides as a path segment). Dropping all three rather than redacting
/// known-secret spellings is deliberate: a denylist only covers the credentials that exist
/// today.
pub(super) struct Shown<'a>(pub &'a Url);

impl std::fmt::Display for Shown<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}://", self.0.scheme())?;
		let Some(host) = self.0.host_str() else {
			// No host at all, e.g. a `unix:` socket, where the path is the address
			// rather than a credential and is the only thing that identifies it.
			return write!(f, "{}", self.0.path());
		};
		write!(f, "{host}")?;
		match self.0.port() {
			Some(port) => write!(f, ":{port}"),
			None => Ok(()),
		}
	}
}

/// A run of GOAWAY redirects, and whether it has revisited an endpoint.
///
/// The peer picks every hop, so remembering them all would grow without bound. Brent's cycle
/// detection instead keeps one departed endpoint, replaced at doubling intervals, and catches a
/// cycle of any length within a few laps of it. Once caught, the run stays a loop until reset.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Redirects {
	mark: Option<Url>,
	span: u64,
	hops: u64,
	looped: bool,
}

impl Default for Redirects {
	fn default() -> Self {
		Self {
			mark: None,
			span: 1,
			hops: 0,
			looped: false,
		}
	}
}

impl Redirects {
	/// Record leaving `from` for a different endpoint `to`, and return whether this run loops.
	pub(super) fn depart(&mut self, from: Url, to: &Url) -> bool {
		if self.mark.as_ref() == Some(to) {
			self.looped = true;
		}
		self.hops += 1;
		if self.hops == self.span {
			self.mark = Some(from);
			self.span = self.span.saturating_mul(2);
			self.hops = 0;
		}
		self.looped
	}

	/// Start a new run.
	pub(super) fn reset(&mut self) {
		*self = Self::default();
	}
}

#[cfg(test)]
mod tests;
