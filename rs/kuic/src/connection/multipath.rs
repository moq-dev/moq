//! Multipath ([RFC 10069]): the many-path route, [`Many`], which a connection takes once both ends
//! negotiated the extension and the handshake completed
//!
//! Its state ([`ManyState`], [`ManyPath`]) exists on no other route, so a connection that did not
//! negotiate pays nothing for it. Until the path lifecycle lands, a connection on this route
//! allows one path, path 0, which it keeps for the handshake's whole 4-tuple, as the one-path route
//! does: RFC 10069 section 2.1 makes a limit of one path a complete single-path mode, in which a
//! frame naming any other path is a protocol violation.
//!
//! [RFC 10069]: https://www.rfc-editor.org/rfc/rfc10069

use std::net::IpAddr;

use tracing::{debug, trace};

use super::{
	Conn, Path,
	paths::{PathMap, PathState},
	route::{Many, One, OnePath, OneState},
	spaces::Spaces,
};
use crate::{
	Instant, TransportError, VarInt,
	packet::SpaceId,
	path::{Id as PathId, Status},
};

/// What a connection on the many-path route keeps beyond what every connection does
#[derive(Debug, Default)]
pub(crate) struct ManyState {
	/// The extension, from authenticated handshake completion on: a connection moves to this route
	/// only then, and one built on it runs without until then
	pub(super) multipath: Option<Multipath>,
}

/// What a path of a many-path connection keeps beyond what every path does
#[derive(Debug)]
pub(crate) struct ManyPath {
	/// The local IP address its packets arrive at, when the socket reports it, which its own leave
	/// from
	pub(super) local_ip: Option<IpAddr>,
}

/// Path 0 is the only path until the path lifecycle lands, open while the connection lives and
/// heard whenever the connection is, as on the one-path route
impl PathState for ManyPath {
	#[inline]
	fn new(_: Instant) -> Self {
		Self { local_ip: None }
	}

	#[inline]
	fn is_open(&self) -> bool {
		true
	}

	#[inline]
	fn on_heard(&mut self, _: Instant) {}

	#[inline]
	fn heard(&self, connection: Instant) -> Instant {
		connection
	}

	#[inline]
	fn next_timeout(&self) -> Option<Instant> {
		None
	}

	#[inline]
	fn stop_timers(&mut self) {}
}

/// The multipath extension, once both ends negotiated it
#[derive(Debug)]
pub(crate) struct Multipath {
	/// The largest path ID this end lets the peer use
	local_max: PathId,
	/// The largest path ID the peer lets this end use, raised by its MAX_PATH_ID
	remote_max: PathId,
}

impl Conn<Many> {
	/// Start the extension, which both ends negotiated, as the handshake completes
	///
	/// A connection moves to this route at that point, as does one built on it, so either sends the
	/// same from here on.
	pub(super) fn start_multipath(&mut self) {
		let (Some(paths), Some(remote_max)) = (self.config.max_paths, self.peer_params.initial_max_path_id) else {
			return;
		};
		self.route.multipath = Some(Multipath {
			// A path is one more than the largest ID, starting from 0
			local_max: PathId(u32::from(paths.get()) - 1),
			remote_max,
		});
		// RFC 10069's ACKs carry their timestamps in PATH_ACK_RECEIVE_TIMESTAMPS, which this end
		// does not send yet, so neither end emits receive timestamps on this route (see
		// `quest/0.24/quic-multipath-receive-ts.md`)
		self.receive_timestamps = None;
	}

	/// The path a frame names, which must not exceed the path ID this end allows (RFC 10069
	/// section 4)
	pub(super) fn frame_path(&self, id: VarInt) -> Result<PathId, TransportError> {
		let Some(mp) = &self.route.multipath else {
			return Err(TransportError::PROTOCOL_VIOLATION("multipath frame without multipath"));
		};
		match PathId::from_varint(id) {
			Some(id) if id <= mp.local_max => Ok(id),
			_ => Err(TransportError::PROTOCOL_VIOLATION("path ID above the limit")),
		}
	}

	/// Handle the peer's PATH_ABANDON of `path`, the only path this end allows, which leaves the
	/// connection none (RFC 10069 section 3.4)
	pub(super) fn received_path_abandon(&mut self, path: PathId) -> Result<(), TransportError> {
		debug_assert_eq!(path, PathId::ZERO, "the path limit is one");
		Err(TransportError::NO_VIABLE_PATH("peer abandoned the last path"))
	}

	/// Handle the peer's PATH_STATUS_AVAILABLE or PATH_STATUS_BACKUP for `path`, which only
	/// matters once there is another path to prefer
	pub(super) fn received_path_status(&mut self, path: PathId, sequence: VarInt, status: Status) {
		trace!(?path, %sequence, ?status, "peer set path status");
	}

	/// Handle the peer's MAX_PATH_ID
	pub(super) fn received_max_path_id(&mut self, max: VarInt) -> Result<(), TransportError> {
		let initial = self.peer_params.initial_max_path_id;
		// RFC 10069 section 4.6
		let Some(max) = PathId::from_varint(max).filter(|&max| initial.is_some_and(|initial| max >= initial)) else {
			return Err(TransportError::PROTOCOL_VIOLATION("invalid MAX_PATH_ID"));
		};
		let Some(mp) = &mut self.route.multipath else {
			return Err(TransportError::PROTOCOL_VIOLATION("multipath frame without multipath"));
		};
		// A lower one arrived late, after the one that raised it further. This end opens no other
		// path yet, so it issues no connection IDs for the new path IDs.
		mp.remote_max = mp.remote_max.max(max);
		Ok(())
	}

	/// Handle the peer's PATH_CIDS_BLOCKED for `path`, which asks for nothing (RFC 10069
	/// section 4.7)
	pub(super) fn received_path_cids_blocked(&mut self, path: PathId, next: VarInt) -> Result<(), TransportError> {
		// The next sequence number this end issues is one it may say it waits for, but not past it
		if next.into_inner() > self.cids[path].local.issued() {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"PATH_CIDS_BLOCKED past the CIDs issued",
			));
		}
		debug!(?path, %next, "peer is blocked on connection IDs");
		Ok(())
	}

	/// This end's path limit, once the extension started
	#[cfg(any(test, all(feature = "fuzz", feature = "_multipath")))]
	pub(crate) fn max_paths(&self) -> Option<std::num::NonZeroU8> {
		self.route.multipath.as_ref().and(self.config.max_paths)
	}

	/// The largest path ID the peer lets this end use, once the extension started
	#[cfg(test)]
	pub(crate) fn remote_max_path_id(&self) -> Option<PathId> {
		Some(self.route.multipath.as_ref()?.remote_max)
	}
}

impl Conn<One> {
	/// This connection on the many-path route, which it takes as the handshake completes having
	/// negotiated multipath
	///
	/// Path 0 keeps everything it had, its handshake spaces boxed apart as the many-path route
	/// keeps them while their keys are, and the extension starts at once
	/// ([`Conn::start_multipath`]).
	pub(super) fn into_many(self) -> Conn<Many> {
		let Conn {
			route: OneState { local_ip },
			grease_quic_bit,
			config,
			qlog,
			rng,
			crypto,
			handshake_cid,
			rem_handshake_cid,
			paths: OnePath(path),
			cids: OnePath(cids),
			path_counter,
			allow_mtud,
			state,
			side,
			key_phase,
			key_phase_size,
			peer_params,
			orig_rem_cid,
			initial_dst_cid,
			retry_src_cid,
			endpoint_events,
			draining_reported,
			spin_enabled,
			spaces,
			highest_space,
			prev_crypto,
			next_crypto,
			permit_idle_reset,
			idle_timeout,
			ping_interval,
			keep_alive_jitter,
			stale,
			heard,
			timers,
			authentication_failures,
			early_1rtt,
			ack_frequency,
			early_crypto_sent,
			acked,
			receive_timestamps,
			arrival,
			bandwidth_probe,
			send_rate,
			streams,
			datagrams,
			stats,
			version,
		} = self;
		let Path {
			data,
			prev,
			spaces: numbers,
			packet_number_filter,
			timers: path_timers,
			responses,
			pto_count,
			heard_since_sent,
			probe_when_heard,
			receiving_ecn,
			app_limited,
			spin,
			keep_alive_probe,
			next_bundled_ack_time,
			congestion_wait,
			keep_alive_probes_sent,
			stats: path_stats,
			route: (),
		} = path;
		let path = Path {
			data,
			prev,
			// A server discarded its handshake keys before it got here
			spaces: Spaces::from_one(numbers, spaces[SpaceId::Handshake].crypto.is_some()),
			packet_number_filter,
			timers: path_timers,
			responses,
			pto_count,
			heard_since_sent,
			probe_when_heard,
			receiving_ecn,
			app_limited,
			spin,
			keep_alive_probe,
			next_bundled_ack_time,
			congestion_wait,
			keep_alive_probes_sent,
			stats: path_stats,
			route: ManyPath { local_ip },
		};
		// The keys' end packet came on path 0, the only one there was
		let prev_crypto = prev_crypto.map(|prev| super::packet_crypto::PrevCrypto {
			crypto: prev.crypto,
			end_packet: prev.end_packet.map(|(_, pn, at)| (PathId::ZERO, pn, at)),
			update_unacked: prev.update_unacked,
		});
		let mut conn = Conn {
			route: ManyState::default(),
			grease_quic_bit,
			config,
			qlog,
			rng,
			crypto,
			handshake_cid,
			rem_handshake_cid,
			paths: PathMap::new(PathId::ZERO, path),
			cids: PathMap::new(PathId::ZERO, cids),
			path_counter,
			allow_mtud,
			state,
			side,
			key_phase,
			key_phase_size,
			peer_params,
			orig_rem_cid,
			initial_dst_cid,
			retry_src_cid,
			endpoint_events,
			draining_reported,
			spin_enabled,
			spaces,
			highest_space,
			prev_crypto,
			next_crypto,
			permit_idle_reset,
			idle_timeout,
			ping_interval,
			keep_alive_jitter,
			stale,
			heard,
			timers,
			authentication_failures,
			early_1rtt,
			ack_frequency,
			early_crypto_sent,
			acked,
			receive_timestamps,
			arrival,
			bandwidth_probe,
			send_rate,
			streams,
			datagrams,
			stats,
			version,
		};
		conn.start_multipath();
		conn
	}
}
