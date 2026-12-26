//! What only tests see of a connection, or change on it.

use super::{
	Conn,
	packet_builder::PacketBuilder,
	packet_crypto,
	paths::PathState,
	route::{Paths, Route},
	timer::{PathTimer, Timer},
};
use crate::{
	Duration, Instant, VarInt, frame,
	packet::SpaceId,
	path::Id as PathId,
	shared::{ConnectionEvent, ConnectionEventInner, DatagramConnectionEvent, EndpointEventInner},
};

/// A connection's congestion window as a test's observer sees it
#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowState {
	pub(crate) window: u64,
	pub(crate) in_flight: u64,
	/// Whether a loss probe is owed, which may cross the window
	pub(crate) probing: bool,
	/// The MTU and bandwidth probes sent so far, which the window does not bound
	pub(crate) probes: u64,
}

impl<R: Route> Conn<R> {
	pub(crate) fn set_reordering(&mut self, packets: u32) {
		self.paths[R::ZERO].data.reordering = packets;
	}

	/// The `max_ack_delay` transport parameter the peer advertised
	pub(crate) fn peer_max_ack_delay(&self) -> VarInt {
		self.peer_params.max_ack_delay
	}

	pub(crate) fn set_peer_min_ack_delay(&mut self, delay: Duration) {
		self.peer_params.min_ack_delay = Some(VarInt::from_u64(delay.as_micros() as u64).unwrap());
	}

	/// Send an IMMEDIATE_ACK frame to the remote endpoint
	///
	/// According to the spec, this will result in an error if the remote endpoint does not support
	/// the Acknowledgement Frequency extension
	pub(crate) fn immediate_ack(&mut self) {
		let path = R::data_path(self);
		self.paths[path].spaces[self.highest_space].immediate_ack_pending = true;
	}

	pub(crate) fn decode_packet(&self, event: &ConnectionEvent) -> Option<Vec<u8>> {
		let ConnectionEventInner::Datagram(DatagramConnectionEvent {
			first_decode,
			remaining,
			..
		}) = &event.0
		else {
			return None;
		};

		if remaining.is_some() {
			panic!("Packets should never be coalesced in tests");
		}

		let decrypted_header = packet_crypto::unprotect_header(
			first_decode.clone(),
			&self.spaces,
			self.peer_params.stateless_reset_token,
		)?;

		let mut packet = decrypted_header.packet?;
		let path = R::data_path(self);
		packet_crypto::decrypt_packet_body::<R>(
			&mut packet,
			path,
			&self.spaces,
			&self.paths[path].spaces,
			self.key_phase,
			self.prev_crypto.as_ref(),
			self.next_crypto.as_ref(),
			R::phase_start(self, path),
		)
		.ok()?;

		Some(packet.payload.to_vec())
	}

	pub(crate) fn largest_received(&self, space: SpaceId) -> Option<u64> {
		Some(self.paths[R::data_path(self)].spaces.get(space)?.rx_packet)
	}

	pub(crate) fn forge_packet(&mut self, now: Instant, space: SpaceId, payload: &[u8]) -> Vec<u8> {
		let mut buf = Vec::new();
		let path = R::data_path(self);
		let builder = PacketBuilder::new(
			now,
			path,
			space,
			self.cids[path].remote().active(),
			&mut buf,
			usize::MAX,
			0,
			true,
			self,
		)
		.expect("connection can still send");
		buf.extend_from_slice(payload);
		builder.finish(self, now, &mut buf);
		buf
	}

	/// Packet numbers taken with the current keys of `space`
	pub(crate) fn sent_with_keys(&mut self, space: SpaceId) -> &mut u64 {
		&mut self.spaces.get_mut(space).expect("a space not freed").sent_with_keys
	}

	pub(crate) fn packet_numbers(&self, space: SpaceId) -> (u64, Option<u64>) {
		let space = &self.paths[R::data_path(self)].spaces[space];
		(space.next_packet_number, space.largest_acked_packet)
	}

	pub(crate) fn tracked_packets(&self) -> (usize, usize) {
		let space = &self.paths[R::data_path(self)].spaces[SpaceId::Data];
		(space.sent_packets.range(..).count(), space.lost_packets.len())
	}

	pub(crate) fn ecn_counters(&self, space: SpaceId) -> frame::EcnCounts {
		self.paths[R::data_path(self)].spaces[space].ecn_counters
	}

	pub(crate) fn has_prev_path(&self) -> bool {
		let path = R::data_path(self);
		self.paths[path].prev.is_some()
	}

	pub(crate) fn in_flight_and_window(&self) -> (u64, u64) {
		let path = R::data_path(self);
		(
			self.paths[path].data.in_flight.bytes,
			self.paths[path].data.congestion.window(),
		)
	}

	pub(crate) fn pacing_release(&mut self, now: Instant) -> Option<Instant> {
		let path = R::data_path(self);
		// The pacer caps what it waits for at its bucket, so asking for the most it could send
		// waits for a full one
		self.paths[path].data.congestion.pace(now, u64::MAX)
	}

	pub(crate) fn bytes_in_flight(&self) -> u64 {
		let path = R::data_path(self);
		self.paths[path].data.in_flight.bytes
	}

	pub(crate) fn forget_newest_sent_packet(&mut self) {
		let path = R::data_path(self);
		let sent = &mut self.paths[path].spaces[SpaceId::Data].sent_packets;
		let packet = sent.remove(sent.last().expect("a packet sent")).unwrap();
		self.paths[path].data.remove_in_flight(&packet);
	}

	pub(crate) fn window_state(&self) -> WindowState {
		let path = R::data_path(self);
		WindowState {
			window: self.paths[path].data.congestion.window(),
			in_flight: self.paths[path].data.in_flight.bytes,
			probing: self.paths[path].keep_alive_probe
				|| SpaceId::iter()
					.filter_map(|space| self.paths[path].spaces.get(space))
					.any(|space| space.loss_probes > 0),
			probes: self.paths[path].stats.sent_plpmtud_probes + self.paths[path].stats.sent_bandwidth_probes,
		}
	}

	pub(crate) fn congestion_window(&self) -> u64 {
		let path = R::data_path(self);
		self.paths[path]
			.data
			.congestion
			.window()
			.saturating_sub(self.paths[path].data.in_flight.bytes)
	}

	pub(crate) fn receive_rate_deadline(&self) -> Option<Instant> {
		self.streams.receive_rate_deadline()
	}

	pub(crate) fn is_idle(&self) -> bool {
		if self.streams.receive_rate_deadline().is_some() {
			return false;
		}
		// The timers that keep no connection busy, which the idle timer outlasts if nothing else
		let conn = Timer::VALUES
			.into_iter()
			.filter(|t| !matches!(t, Timer::Idle | Timer::PushNewCid | Timer::KeyDiscard | Timer::Stale))
			.filter_map(|t| self.timers.get(t));
		// A path's own idle timer keeps nothing busy, but freeing an abandoned path does
		let paths = self.paths.fold(None, |next: Option<Instant>, p| {
			PathTimer::VALUES
				.into_iter()
				.filter(|&t| t != PathTimer::KeepAlive)
				.filter_map(|t| p.timers.get(t))
				.chain(p.route.next_timeout().filter(|_| !p.is_open()))
				.chain(p.route.pacing())
				.chain(next)
				.min()
		});
		let busy = conn.chain(paths).min();
		busy.is_none_or(|busy| self.timers.get(Timer::Idle).is_some_and(|idle| idle <= busy))
	}

	pub(crate) fn using_ecn(&self) -> bool {
		let path = R::data_path(self);
		self.paths[path].data.sending_ecn
	}

	pub(crate) fn set_anti_amplification_budget(&mut self, budget: u64) {
		let path = R::data_path(self);
		assert!(
			!self.paths[path].data.validated,
			"a validated path has no anti-amplification limit"
		);
		self.paths[path].data.total_sent = self.paths[path].data.total_recvd * 3 - budget;
	}

	pub(crate) fn total_recvd(&self) -> u64 {
		let path = R::data_path(self);
		self.paths[path].data.total_recvd
	}

	pub(crate) fn active_local_cid_seq(&self) -> (u64, u64) {
		self.cids[R::ZERO].local.active_seq()
	}

	pub(crate) fn rotate_local_cid(&mut self, v: u64, now: Instant) {
		let n = self.cids[R::ZERO].local.assign_retire_seq(v);
		self.cids[R::ZERO].local.request(n);
		self.endpoint_events
			.push_back(EndpointEventInner::NeedIdentifiers(PathId::ZERO, now, n));
		// Moving Retire Prior To can leave no expiry due, which `Timer::PushNewCid` must follow
		self.reset_cid_retirement();
	}

	pub(crate) fn active_rem_cid_seq(&self) -> u64 {
		self.cids[R::ZERO].remote().active_seq()
	}

	pub(crate) fn path_mtu(&self) -> u16 {
		let path = R::data_path(self);
		self.paths[path].data.current_mtu()
	}
}
