//! Session limits and QUIC limits selected after the relay authorizes a session.

use anyhow::Context;
use serde::{Deserialize, Serialize};

/// Session and transport limits grouped by the authorized connection's role.
#[derive(usage_rs::Args, Clone, Debug, Default, Deserialize, Serialize)]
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
#[derive(usage_rs::Args, Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Client {
	/// Maximum simultaneously announced broadcasts or namespaces.
	#[usage(
		long = "limits-client-announces",
		env = "MOQ_LIMITS_CLIENT_ANNOUNCES",
		default = "1000",
		setting = "limits.client.announces"
	)]
	pub announces: usize,
	/// Bytes the newest group of every track a client publishes may hold in all; 0 for no
	/// bound.
	///
	/// The cache keeps each live track's newest group past its capacity, so this is what
	/// bounds a client holding many quiet tracks. Past it, the client's own live edges are
	/// shed in delivery's priority order, the frames viewers read before any a viewer is
	/// owed, never another session's.
	#[usage(
		long = "limits-client-live-edges",
		env = "MOQ_LIMITS_CLIENT_LIVE_EDGES",
		default = "268435456",
		setting = "limits.client.live_edges"
	)]
	pub live_edges: u64,
}

impl Default for Client {
	fn default() -> Self {
		Self {
			announces: 1000,
			live_edges: 256 << 20,
		}
	}
}

impl Client {
	pub(crate) fn resolve(&self) -> moq_net::session::Limits {
		resolve(self.announces, self.live_edges)
	}
}

/// Session limits and QUIC limits for authenticated cluster peer sessions.
#[derive(usage_rs::Args, Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Peer {
	/// Maximum simultaneously announced broadcasts or namespaces.
	#[usage(
		long = "limits-peer-announces",
		env = "MOQ_LIMITS_PEER_ANNOUNCES",
		default = "100000",
		setting = "limits.peer.announces"
	)]
	pub announces: usize,
	/// Bytes the newest group of every track a peer relays to us may hold in all; 0 (the
	/// default) for no bound.
	///
	/// A peer link carries every publisher behind it, so a bound here would let one of them
	/// shed another's live edges: each publisher is bounded where it connects instead.
	#[usage(
		long = "limits-peer-live-edges",
		env = "MOQ_LIMITS_PEER_LIVE_EDGES",
		default = "0",
		setting = "limits.peer.live_edges"
	)]
	pub live_edges: u64,
	/// QUIC limits a peer session widens to (`[limits.peer.quic]`).
	#[usage(flatten)]
	pub quic: Quic,
}

impl Default for Peer {
	fn default() -> Self {
		Self {
			announces: 100000,
			live_edges: 0,
			quic: Quic::default(),
		}
	}
}

impl Peer {
	pub(crate) fn resolve(&self) -> moq_net::session::Limits {
		resolve(self.announces, self.live_edges)
	}
}

/// QUIC limits for peer sessions and the links the relay dials, keyed like `[quic]`.
#[derive(usage_rs::Args, Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Quic {
	/// Maximum concurrent QUIC streams the peer may open, per direction.
	#[usage(
		long = "limits-peer-quic-max-streams",
		env = "MOQ_LIMITS_PEER_QUIC_MAX_STREAMS",
		default = "100000",
		setting = "limits.peer.quic.max_streams"
	)]
	pub max_streams: std::num::NonZeroU64,
	/// Connection-wide QUIC receive window, in bytes.
	#[usage(
		long = "limits-peer-quic-receive-window",
		env = "MOQ_LIMITS_PEER_QUIC_RECEIVE_WINDOW",
		default = "67108864",
		setting = "limits.peer.quic.receive_window"
	)]
	pub receive_window: std::num::NonZeroU64,
	/// Cap on unacknowledged outgoing QUIC data, in bytes.
	#[usage(
		long = "limits-peer-quic-send-window",
		env = "MOQ_LIMITS_PEER_QUIC_SEND_WINDOW",
		default = "67108864",
		setting = "limits.peer.quic.send_window"
	)]
	pub send_window: std::num::NonZeroU64,
	/// Report a peer link stale once it goes unheard this long, ranking its routes below
	/// every other's until it is heard again; see `[quic]`'s `keep_alive_soft`. Unset (the
	/// default) probes nothing. Set with `keep_alive_hard`.
	#[usage(
		long = "limits-peer-quic-keep-alive-soft",
		env = "MOQ_LIMITS_PEER_QUIC_KEEP_ALIVE_SOFT",
		setting = "limits.peer.quic.keep_alive_soft"
	)]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub keep_alive_soft: Option<moq_tokio::cli::Duration>,
	/// Close a peer link that goes unheard this long, as an idle timeout. Set with
	/// `keep_alive_soft`, longer than it and no longer than `[quic]`'s idle timeout.
	#[usage(
		long = "limits-peer-quic-keep-alive-hard",
		env = "MOQ_LIMITS_PEER_QUIC_KEEP_ALIVE_HARD",
		setting = "limits.peer.quic.keep_alive_hard"
	)]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub keep_alive_hard: Option<moq_tokio::cli::Duration>,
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
			receive_window: window,
			send_window: window,
			keep_alive_soft: None,
			keep_alive_hard: None,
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
		self.keep_alive().context("invalid [limits.peer.quic]")?;
		Ok(())
	}

	/// The keep-alive a peer link runs, or `None` for none.
	pub(crate) fn keep_alive(&self) -> anyhow::Result<Option<moq_net::transport::KeepAlive>> {
		Ok(moq_tokio::quic::keep_alive(
			"limits.peer.quic",
			self.keep_alive_soft,
			self.keep_alive_hard,
		)?)
	}

	/// Apply these limits to the `[quic]` section a peer link is dialed with.
	pub(crate) fn dial(&self, quic: &mut moq_tokio::quic::Config) {
		quic.max_streams = Some(self.max_streams.get());
		quic.receive_window = Some(self.receive_window.get());
		quic.send_window = Some(self.send_window.get());
		if self.keep_alive_soft.is_some() {
			quic.keep_alive_soft = self.keep_alive_soft;
			quic.keep_alive_hard = self.keep_alive_hard;
		}
	}

	/// The limits an accepted peer connection widens to, as either QUIC runtime takes them.
	pub(crate) fn limits(&self) -> kuic::Limits {
		let mut limits = kuic::Limits::default();
		limits.max_streams = Some(self.max_streams);
		limits.receive_window = Some(self.receive_window);
		limits.send_window = Some(self.send_window);
		limits
	}
}

fn resolve(announces: usize, live_edges: u64) -> moq_net::session::Limits {
	let mut limits = moq_net::session::Limits::default();
	limits.announces = announces;
	limits.live_edges = (live_edges > 0).then_some(live_edges);
	limits
}
