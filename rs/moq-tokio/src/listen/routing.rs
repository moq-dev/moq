//! How clients keep reaching one server whose address is shared.

use crate::cli::Deprecated;

/// How each client's packets keep reaching this server when others share its address, as
/// behind anycast or a load balancer (`--listen-preferred-*`, `--listen-lb-*`).
///
/// Apart from [`Config`](super::Config) because only a fleet of servers needs it: flatten it
/// beside that one in a binary that runs as such, and hand it to
/// [`server::Config::routing`](crate::server::Config::routing).
#[derive(usage_rs::Args, Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Routing {
	/// IPv4 address advertised as the QUIC preferred_address.
	///
	/// Supporting clients (Chrome M131+) migrate to this address shortly after
	/// the handshake completes; kuic's own client stays on the first. Typical use: handshake on an
	/// anycast IP, steady-state on this host's unicast IP.
	///
	/// Honored by the QUIC backend. Accept-only, which is why it lives
	/// here rather than in the shared QUIC settings.
	#[usage(
		name = "listen-preferred-v4",
		long = "listen-preferred-v4",
		env = "MOQ_LISTEN_PREFERRED_V4",
		setting = "listen.preferred_v4"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub preferred_v4: Option<std::net::SocketAddrV4>,

	/// IPv6 address advertised as the QUIC preferred_address. Like `--listen-preferred-v4`, for IPv6.
	#[usage(
		name = "listen-preferred-v6",
		long = "listen-preferred-v6",
		env = "MOQ_LISTEN_PREFERRED_V6",
		setting = "listen.preferred_v6"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub preferred_v6: Option<std::net::SocketAddrV6>,

	/// QUIC-LB connection-ID encoding (`[listen.lb]`).
	#[usage(flatten)]
	#[serde(default)]
	pub lb: LoadBalancer,

	/// The released spellings and their env vars, kept parsing but hidden. Never read as
	/// settings: [`Routing::deprecated`] names what replaced each one.
	#[usage(flatten)]
	#[serde(skip)]
	pub(crate) legacy: Legacy,
}

/// The released `--server-*` flags from before the accept side was named `listen`, and
/// the `--listen-quic-lb-*` ones from before they joined their `[listen.lb]` table.
///
/// Separate args rather than Usage aliases, since they carry their original env vars.
#[derive(Clone, Debug, Default, PartialEq, usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(crate) struct Legacy {
	#[usage(
		name = "server-preferred-v4",
		long = "server-preferred-v4",
		env = "MOQ_SERVER_PREFERRED_V4",
		hide = true
	)]
	preferred_v4: Option<std::net::SocketAddrV4>,

	#[usage(
		name = "server-preferred-v6",
		long = "server-preferred-v6",
		env = "MOQ_SERVER_PREFERRED_V6",
		hide = true
	)]
	preferred_v6: Option<std::net::SocketAddrV6>,

	#[usage(
		name = "server-quic-lb-id",
		long = "server-quic-lb-id",
		env = "MOQ_SERVER_QUIC_LB_ID",
		hide = true
	)]
	lb_id: Option<crate::quic::ServerId>,

	#[usage(
		name = "server-quic-lb-nonce",
		long = "server-quic-lb-nonce",
		env = "MOQ_SERVER_QUIC_LB_NONCE",
		hide = true
	)]
	lb_nonce: Option<usize>,

	#[usage(
		name = "listen-quic-lb-id",
		long = "listen-quic-lb-id",
		env = "MOQ_LISTEN_QUIC_LB_ID",
		hide = true
	)]
	quic_lb_id: Option<crate::quic::ServerId>,

	#[usage(
		name = "listen-quic-lb-nonce",
		long = "listen-quic-lb-nonce",
		env = "MOQ_LISTEN_QUIC_LB_NONCE",
		hide = true
	)]
	quic_lb_nonce: Option<usize>,
}

impl Legacy {
	/// The released spellings in use, each paired with what replaced it.
	fn deprecated(&self) -> Deprecated {
		let mut found = Deprecated::default();
		if self.preferred_v4.is_some() {
			found.flag(
				"--server-preferred-v4",
				Some("MOQ_SERVER_PREFERRED_V4"),
				"--listen-preferred-v4 / MOQ_LISTEN_PREFERRED_V4",
			);
		}
		if self.preferred_v6.is_some() {
			found.flag(
				"--server-preferred-v6",
				Some("MOQ_SERVER_PREFERRED_V6"),
				"--listen-preferred-v6 / MOQ_LISTEN_PREFERRED_V6",
			);
		}
		if self.lb_id.is_some() {
			found.flag(
				"--server-quic-lb-id",
				Some("MOQ_SERVER_QUIC_LB_ID"),
				"--listen-lb-id / MOQ_LISTEN_LB_ID",
			);
		}
		if self.lb_nonce.is_some() {
			found.flag(
				"--server-quic-lb-nonce",
				Some("MOQ_SERVER_QUIC_LB_NONCE"),
				"--listen-lb-nonce / MOQ_LISTEN_LB_NONCE",
			);
		}
		if self.quic_lb_id.is_some() {
			found.flag(
				"--listen-quic-lb-id",
				Some("MOQ_LISTEN_QUIC_LB_ID"),
				"--listen-lb-id / MOQ_LISTEN_LB_ID",
			);
		}
		if self.quic_lb_nonce.is_some() {
			found.flag(
				"--listen-quic-lb-nonce",
				Some("MOQ_LISTEN_QUIC_LB_NONCE"),
				"--listen-lb-nonce / MOQ_LISTEN_LB_NONCE",
			);
		}
		found
	}
}

impl Routing {
	/// Every released spelling this group was parsed from, each paired with what replaced it.
	pub fn deprecated(&self) -> Deprecated {
		self.legacy.deprecated()
	}

	/// Refuse a setting whose companions are missing.
	pub fn validate(&self) -> crate::Result<()> {
		if self.lb.nonce.is_some() && self.lb.id.is_none() {
			return Err(crate::Error::NoBackend("--listen-lb-nonce requires --listen-lb-id"));
		}
		let forward = &self.lb.forward;
		if forward.configured() {
			let refused = [
				(self.lb.id.is_none(), "--listen-lb-forward-* requires --listen-lb-id"),
				(
					forward.bind.is_none(),
					"--listen-lb-forward-* requires --listen-lb-forward-bind",
				),
				(
					forward.key.is_none(),
					"--listen-lb-forward-bind requires --listen-lb-forward-key",
				),
				(
					forward.peers.is_none(),
					"--listen-lb-forward-bind requires --listen-lb-forward-peers",
				),
				(
					forward.bind.is_some_and(|bind| bind.ip().is_unspecified()),
					"--listen-lb-forward-bind needs a specific IP, which its peers list",
				),
			];
			if let Some((_, reason)) = refused.into_iter().find(|(set, _)| *set) {
				return Err(crate::Error::NoBackend(reason));
			}
		}
		Ok(())
	}

	/// Refuse every setting, for a server with no QUIC listener to read them.
	pub(crate) fn validate_stream_only(&self) -> crate::Result<()> {
		let refused = [
			(
				self.preferred_v4.is_some(),
				"--listen-preferred-v4 needs a QUIC listener (--listen)",
			),
			(
				self.preferred_v6.is_some(),
				"--listen-preferred-v6 needs a QUIC listener (--listen)",
			),
			(self.lb.id.is_some(), "--listen-lb-id needs a QUIC listener (--listen)"),
		];
		match refused.into_iter().find(|(set, _)| *set) {
			Some((_, reason)) => Err(crate::Error::NoBackend(reason)),
			None => Ok(()),
		}
	}

	/// Return the effective QUIC-LB connection-ID encoding.
	pub(crate) fn load_balancer(&self) -> Option<crate::quic::LoadBalancer> {
		let forward = &self.lb.forward;
		self.lb.id.clone().map(|id| crate::quic::LoadBalancer {
			id,
			nonce: self.lb.nonce.unwrap_or(8),
			forward: match (forward.bind, &forward.key, &forward.peers) {
				(Some(bind), Some(key), Some(peers)) => Some(crate::quic::Forward {
					bind,
					key: key.clone(),
					peers: peers.clone(),
				}),
				_ => None,
			},
		})
	}
}

/// QUIC-LB settings for a listener, unset until a server ID is supplied.
#[derive(Clone, Debug, Default, PartialEq, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct LoadBalancer {
	/// Server ID to embed in connection IDs for QUIC-LB compatibility.
	/// If set, connection IDs will be derived semi-deterministically.
	#[usage(
		name = "listen-lb-id",
		long = "listen-lb-id",
		env = "MOQ_LISTEN_LB_ID",
		setting = "listen.lb.id"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub id: Option<crate::quic::ServerId>,

	/// Number of random nonce bytes in QUIC-LB connection IDs.
	/// Must be at least 4, and server_id + nonce + 1 must not exceed 20.
	#[usage(
		name = "listen-lb-nonce",
		long = "listen-lb-nonce",
		env = "MOQ_LISTEN_LB_NONCE",
		setting = "listen.lb.nonce",
		requires = "--listen-lb-id"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub nonce: Option<usize>,

	/// Forwarding to the other servers behind this one's address (`[listen.lb.forward]`).
	#[usage(flatten)]
	#[serde(default)]
	pub forward: Forward,
}

/// QUIC-LB forwarding (`[listen.lb.forward]`, `--listen-lb-forward-*`).
///
/// Behind an anycast address or a load-balanced VIP, a route change or a rebalance can land an
/// established connection's packets on another server. With forwarding, that server hands each
/// packet whose connection ID names another server to the owner, which processes it as if the
/// client had sent it there and keeps replying from the shared address. Only packets after the
/// handshake are forwarded, so the front end must still keep a handshake on one server.
#[derive(Clone, Default, PartialEq, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Forward {
	/// The UDP address this server receives forwards on, and the one its peers name it by.
	/// Needs a specific IP, since a forward is accepted only from a peer's listed address.
	#[usage(
		name = "listen-lb-forward-bind",
		long = "listen-lb-forward-bind",
		env = "MOQ_LISTEN_LB_FORWARD_BIND",
		setting = "listen.lb.forward.bind"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bind: Option<std::net::SocketAddr>,

	/// A file holding the key every server forwarding to this one shares, as 64 hexadecimal
	/// characters (`openssl rand -hex 32`). It authenticates each forward, which carries a
	/// client address the receiver would otherwise take on trust.
	#[usage(
		name = "listen-lb-forward-key",
		long = "listen-lb-forward-key",
		env = "MOQ_LISTEN_LB_FORWARD_KEY",
		setting = "listen.lb.forward.key"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub key: Option<std::path::PathBuf>,

	/// A TOML file naming each server's forward address by its hex server ID, such as
	/// `"02" = "10.0.0.2:4443"`. Reloaded when it changes, keeping the last valid map.
	/// This server's own entry is skipped, so every server can share one file. A packet for
	/// a server missing from it is dropped.
	#[usage(
		name = "listen-lb-forward-peers",
		long = "listen-lb-forward-peers",
		env = "MOQ_LISTEN_LB_FORWARD_PEERS",
		setting = "listen.lb.forward.peers"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub peers: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for Forward {
	/// Redact an inline key: the relay traces its whole resolved config.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Forward")
			.field("bind", &self.bind)
			.field("key", &self.key.as_deref().map(crate::secret::Redacted))
			.field("peers", &self.peers)
			.finish()
	}
}

impl Forward {
	/// Whether any forwarding setting is present.
	pub(crate) fn configured(&self) -> bool {
		self.bind.is_some() || self.key.is_some() || self.peers.is_some()
	}
}

#[cfg(test)]
mod test;
