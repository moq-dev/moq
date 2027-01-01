//! Session limits and QUIC limits selected after the relay authorizes a session.

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::Size;

/// Session and transport limits grouped by the authorized connection's role.
#[derive(usage_rs::Args, Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Session limits for ordinary clients.
	#[usage(flatten)]
	pub client: Client,
	/// Session and QUIC limits for authenticated cluster peers.
	#[usage(flatten)]
	pub peer: Peer,
}

/// Session limits for ordinary client sessions.
#[derive(usage_rs::Args, Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Client {
	/// Maximum simultaneously announced broadcasts or namespaces, one sent above several prefixes
	/// the session asked for counted once for each.
	#[usage(
		long = "limits-client-announces",
		env = "MOQ_LIMITS_CLIENT_ANNOUNCES",
		default = "1000",
		setting = "limits.client.announces"
	)]
	pub announces: usize,
	/// Maximum tracks the client's TRACKS listings may have the relay hold at once, across
	/// every broadcast listed. A listing past it fails alone; the session stays.
	#[usage(
		long = "limits-client-tracks",
		env = "MOQ_LIMITS_CLIENT_TRACKS",
		default = "1000",
		setting = "limits.client.tracks"
	)]
	pub tracks: usize,
	/// Maximum ranges the client's moq-lite-07 subscriptions may list at once, beyond the
	/// first of each. A subscription past it fails alone; the session stays. Peers have no
	/// such limit, as they subscribe with the ranges of every viewer behind them.
	#[usage(
		long = "limits-client-ranges",
		env = "MOQ_LIMITS_CLIENT_RANGES",
		default = "1000",
		setting = "limits.client.ranges"
	)]
	pub ranges: usize,
	/// Bytes of path a client's moq-lite-07 announcements may name in all, e.g. "256KiB".
	///
	/// An announcement may copy most of its path from another, so a few bytes on the wire
	/// can name a long path; this bounds what those paths hold. A zero or "none" is refused.
	#[usage(
		long = "limits-client-announce-bytes",
		env = "MOQ_LIMITS_CLIENT_ANNOUNCE_BYTES",
		default = "256KiB",
		setting = "limits.client.announce_bytes"
	)]
	pub announce_bytes: Size,
	/// Bytes the newest group of every track a client publishes may hold in all, e.g.
	/// "256MiB", or "none" for no bound. A zero is refused.
	///
	/// The cache keeps each live track's newest group past its capacity, so this is what
	/// bounds a client holding many quiet tracks. It also bills each track's 5 s floor of
	/// recent groups. Past it, the client first gives up its floors' protection, then its own
	/// live edges are shed in delivery's priority order, the frames viewers read before any a
	/// viewer is owed, never another session's.
	#[usage(
		long = "limits-client-live-edges",
		env = "MOQ_LIMITS_CLIENT_LIVE_EDGES",
		default = "256MiB",
		setting = "limits.client.live_edges"
	)]
	pub live_edges: Size,
}

impl Default for Client {
	fn default() -> Self {
		Self {
			announces: 1000,
			tracks: 1000,
			ranges: 1000,
			announce_bytes: Size::from(256 << 10),
			live_edges: Size::from(256 << 20),
		}
	}
}

impl Client {
	/// The session limits, refusing a zero `live_edges`.
	pub(crate) fn resolve(&self) -> anyhow::Result<moq_net::session::Limits> {
		let mut limits = resolve(self.announce_bytes, self.live_edges, "limits.client")?;
		limits.announces = self.announces;
		limits.tracks = self.tracks;
		limits.ranges = Some(self.ranges);
		Ok(limits)
	}
}

/// Session limits and QUIC limits for authenticated cluster peer sessions.
#[derive(usage_rs::Args, Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Peer {
	/// Maximum simultaneously announced broadcasts or namespaces, one sent above several prefixes
	/// the session asked for counted once for each.
	#[usage(
		long = "limits-peer-announces",
		env = "MOQ_LIMITS_PEER_ANNOUNCES",
		default = "100000",
		setting = "limits.peer.announces"
	)]
	pub announces: usize,
	/// Maximum tracks the peer's TRACKS listings may have the relay hold at once, across
	/// every broadcast listed. A listing past it fails alone; the session stays.
	#[usage(
		long = "limits-peer-tracks",
		env = "MOQ_LIMITS_PEER_TRACKS",
		default = "100000",
		setting = "limits.peer.tracks"
	)]
	pub tracks: usize,
	/// Bytes of path a peer's moq-lite-07 announcements may name in all, e.g. "16MiB". A zero
	/// or "none" is refused.
	#[usage(
		long = "limits-peer-announce-bytes",
		env = "MOQ_LIMITS_PEER_ANNOUNCE_BYTES",
		default = "16MiB",
		setting = "limits.peer.announce_bytes"
	)]
	pub announce_bytes: Size,
	/// Bytes the newest group of every track a peer relays to us may hold in all, or "none"
	/// (the default) for no bound. A zero is refused.
	///
	/// A peer link carries every publisher behind it, so a bound here would let one of them
	/// shed another's live edges: each publisher is bounded where it connects instead.
	#[usage(
		long = "limits-peer-live-edges",
		env = "MOQ_LIMITS_PEER_LIVE_EDGES",
		default = "none",
		setting = "limits.peer.live_edges"
	)]
	pub live_edges: Size,
	/// QUIC limits a peer session widens to (`[limits.peer.quic]`).
	#[usage(flatten)]
	pub quic: Quic,
}

impl Default for Peer {
	fn default() -> Self {
		Self {
			announces: 100000,
			tracks: 100000,
			announce_bytes: Size::from(16 << 20),
			live_edges: Size::NONE,
			quic: Quic::default(),
		}
	}
}

impl Peer {
	/// The session limits, refusing a zero `live_edges`.
	pub(crate) fn resolve(&self) -> anyhow::Result<moq_net::session::Limits> {
		let mut limits = resolve(self.announce_bytes, self.live_edges, "limits.peer")?;
		limits.announces = self.announces;
		limits.tracks = self.tracks;
		Ok(limits)
	}
}

/// QUIC limits for peer sessions and the links the relay dials, keyed like `[quic]`.
#[derive(usage_rs::Args, Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Quic {
	/// Maximum concurrent QUIC streams each side may open, per direction.
	#[usage(
		long = "limits-peer-quic-max-streams",
		env = "MOQ_LIMITS_PEER_QUIC_MAX_STREAMS",
		default = "100000",
		setting = "limits.peer.quic.max_streams"
	)]
	pub max_streams: std::num::NonZeroU64,
	/// Maximum concurrent QUIC streams the relay may open to the peer, per direction, in place of
	/// `max_streams`. Unset (the default) follows it, whatever `[quic]` sets.
	#[usage(
		long = "limits-peer-quic-max-local-streams",
		env = "MOQ_LIMITS_PEER_QUIC_MAX_LOCAL_STREAMS",
		setting = "limits.peer.quic.max_local_streams"
	)]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub max_local_streams: Option<std::num::NonZeroU64>,
	/// Connection-wide QUIC receive window, in bytes.
	#[usage(
		long = "limits-peer-quic-receive-window",
		env = "MOQ_LIMITS_PEER_QUIC_RECEIVE_WINDOW",
		default = "67108864",
		setting = "limits.peer.quic.receive_window"
	)]
	pub receive_window: std::num::NonZeroU64,
	/// Cap on outgoing QUIC data held until acknowledged, in bytes.
	#[usage(
		long = "limits-peer-quic-send-window",
		env = "MOQ_LIMITS_PEER_QUIC_SEND_WINDOW",
		default = "67108864",
		setting = "limits.peer.quic.send_window"
	)]
	pub send_window: std::num::NonZeroU64,
	/// How long a peer link may go unheard before a PING probes it, in place of `[quic]`'s; the
	/// link counts as stale, and its routes drain, once unheard, or on QUIC not acknowledging, for
	/// twice it. Unset (the
	/// default) keeps `[quic]`'s cadence.
	#[usage(
		long = "limits-peer-quic-ping-interval",
		env = "MOQ_LIMITS_PEER_QUIC_PING_INTERVAL",
		setting = "limits.peer.quic.ping_interval"
	)]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ping_interval: Option<moq_tokio::cli::Duration>,
}

impl Default for Quic {
	fn default() -> Self {
		// Above the `[quic]` defaults, which are sized for one viewer rather than a link
		// carrying a whole cluster's traffic: about 2 Gbps at a 250 ms RTT, and a paused
		// stream budget of half of it for the groups slow readers hold back. It matches
		// the release line's connection window, so an upgraded relay's links carry as much.
		let window = std::num::NonZeroU64::new(64 << 20).expect("non-zero");
		Self {
			max_streams: std::num::NonZeroU64::new(10 * moq_tokio::quic::DEFAULT_MAX_STREAMS).expect("non-zero"),
			max_local_streams: None,
			receive_window: window,
			send_window: window,
			ping_interval: None,
		}
	}
}

impl Quic {
	/// Refuses limits QUIC cannot advertise, as `[quic]` does, so the accept and
	/// dial paths never disagree about them.
	pub(crate) fn validate(&self) -> anyhow::Result<()> {
		self.limits().validate().context("invalid [limits.peer.quic]")?;
		// Incomplete messages hold connection credit until they are complete.
		let min = moq_net::transport::MIN_RECEIVE_WINDOW;
		anyhow::ensure!(
			self.receive_window.get() >= min,
			"invalid [limits.peer.quic]: receive_window must be at least {min} bytes to fit the largest message"
		);
		Ok(())
	}

	/// The streams the relay may open on a peer link, always set so a client's
	/// `quic.max_local_streams` never carries over.
	fn local_streams(&self) -> std::num::NonZeroU64 {
		self.max_local_streams.unwrap_or(self.max_streams)
	}

	/// Apply these limits to the `[quic]` section a peer link is dialed with.
	pub(crate) fn dial(&self, quic: &mut moq_tokio::quic::Config) {
		quic.max_streams = Some(self.max_streams.get());
		quic.max_local_streams = Some(self.local_streams());
		quic.receive_window = Some(self.receive_window.get());
		quic.send_window = Some(self.send_window.get());
		if self.ping_interval.is_some() {
			quic.ping_interval = self.ping_interval;
		}
	}

	/// The limits an accepted peer connection widens to, as either QUIC runtime takes them.
	pub(crate) fn limits(&self) -> kuic::Limits {
		let mut limits = kuic::Limits::default();
		limits.max_streams = Some(self.max_streams);
		limits.max_local_streams = Some(self.local_streams());
		limits.receive_window = Some(self.receive_window);
		limits.send_window = Some(self.send_window);
		limits.ping_interval = self.ping_interval.map(Into::into);
		limits
	}
}

/// The byte-sized session limits, refusing values that would leave announced paths unbounded
/// or shed every live edge.
fn resolve(announce_bytes: Size, live_edges: Size, section: &str) -> anyhow::Result<moq_net::session::Limits> {
	let mut limits = moq_net::session::Limits::default();
	// Announcements always hold their paths, so their bytes are always bounded.
	let key = format!("{section}.announce_bytes");
	// A session always holds its claims' paths, so "none" is no bound here either.
	let bytes = (announce_bytes.resolve()?)
		.filter(|bytes| *bytes > 0)
		.with_context(|| format!("{key} = {announce_bytes} is refused: write a size above zero"))?;
	limits.announce_bytes = usize::try_from(bytes).with_context(|| format!("{key} is too large"))?;
	// Zero live edges would shed every track's newest group, never what a relay wants.
	limits.live_edges = live_edges.resolve_nonzero(&format!("{section}.live_edges"))?;
	Ok(limits)
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;

	/// Clients default to 256 MiB of live edges and peers to none, and a zero is refused
	/// rather than read as no bound.
	#[test]
	fn live_edges_default_and_refuse_zero() {
		assert_eq!(Client::default().resolve().unwrap().live_edges, Some(256 << 20));
		assert_eq!(Peer::default().resolve().unwrap().live_edges, None);

		let mut client = Client {
			live_edges: Size::NONE,
			..Default::default()
		};
		assert_eq!(client.resolve().unwrap().live_edges, None);
		client.live_edges = Size::from(1024);
		assert_eq!(client.resolve().unwrap().live_edges, Some(1024));
		client.live_edges = Size::from(0);
		let err = client.resolve().unwrap_err().to_string();
		assert!(
			err.contains("limits.client.live_edges") && err.contains("\"none\""),
			"{err}"
		);

		let peer = Peer {
			live_edges: "0".parse().unwrap(),
			..Default::default()
		};
		assert!(peer.resolve().is_err());
	}

	/// Announced path bytes default per role, and must be a non-zero byte count.
	#[test]
	fn announce_bytes_default_and_refuse_unbounded() {
		assert_eq!(Client::default().resolve().unwrap().announce_bytes, 256 << 10);
		assert_eq!(Peer::default().resolve().unwrap().announce_bytes, 16 << 20);
		for value in ["none", "0"] {
			let client = Client {
				announce_bytes: value.parse().unwrap(),
				..Default::default()
			};
			let err = client.resolve().unwrap_err().to_string();
			assert!(err.contains("limits.client.announce_bytes"), "{err}");
			assert!(!err.contains("write \"none\""), "{err}");
		}
	}

	/// A peer `ping_interval` reaches both accepted and dialed links; unset keeps `[quic]`'s.
	#[test]
	fn peer_ping_interval_applies_to_both_directions() {
		let mut peer = Quic::default();
		let mut quic = moq_tokio::quic::Config::default();
		quic.ping_interval = Some(Duration::from_secs(4).into());
		peer.dial(&mut quic);
		assert_eq!(quic.ping_interval, Some(Duration::from_secs(4).into()));
		assert_eq!(peer.limits().ping_interval, None);

		peer.ping_interval = Some(Duration::from_millis(500).into());
		peer.dial(&mut quic);
		assert_eq!(quic.ping_interval, Some(Duration::from_millis(500).into()));
		assert_eq!(peer.limits().ping_interval, Some(Duration::from_millis(500)));

		peer.ping_interval = Some(Duration::ZERO.into());
		assert!(peer.validate().is_err(), "a zero interval is refused");
	}

	/// A peer link's own streams follow its `max_streams` unless it sets a separate limit, and
	/// never `[quic]`'s, accepted and dialed alike.
	#[test]
	fn peer_local_streams_ignore_the_client_limit() {
		let count = |count| std::num::NonZeroU64::new(count);
		let mut peer = Quic::default();
		for (set, expected) in [(None, Some(peer.max_streams)), (count(500), count(500))] {
			peer.max_local_streams = set;
			let mut quic = moq_tokio::quic::Config::default();
			quic.max_local_streams = count(7);
			peer.dial(&mut quic);
			assert_eq!(quic.max_local_streams, expected);
			assert_eq!(peer.limits().max_local_streams, expected);
		}
	}
}
