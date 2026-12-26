//! Validating paths, and moving the connection from one to another.

use std::{
	cmp, mem,
	net::{IpAddr, SocketAddr},
};

use rand::RngExt;
use tracing::{debug, trace};

use super::{
	Conn,
	args::ConnectionSide,
	bandwidth_probe, mtud,
	paths::{Challenge, PathData, PathState, Report, same_local},
	route::Route,
	timer::PathTimer,
};
use crate::{Instant, VarInt, cid_queue::CidQueue};

impl<R: Route> Conn<R> {
	/// Handle a PATH_RESPONSE received on `path` from `remote`
	pub(super) fn received_path_response(
		&mut self,
		now: Instant,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		token: u64,
	) {
		let timeout = self.validation_window(path);
		let current_local_ip = R::local(self, path);
		let p = &mut self.paths[path];
		if let Some(challenge) = p.data.challenge.filter(|challenge| challenge.token == token)
			&& remote == p.data.remote
			&& same_local(local_ip, current_local_ip)
		{
			p.data.validated = true;
			if let Some((_, prev, _)) = p.prev.as_deref_mut() {
				prev.challenge = None;
			}
			if challenge.short {
				// RFC 9000 §8.2.1: the address is validated, but the path is not yet shown to carry
				// `min_mtu`, so validate it again at full size.
				trace!("path validated through a short datagram, challenging again");
				p.data.challenge = Some(Challenge::new(self.rng.random()));
				p.timers.set(PathTimer::PathValidation, now.saturating_add(timeout));
			} else {
				trace!(%path, "new path validated");
				self.finish_validation(now, path);
			}
		} else if let Some((_, prev, ip)) = p.prev.as_deref_mut()
			&& remote == prev.remote
			&& same_local(local_ip, *ip)
			&& prev.challenge.is_some_and(|challenge| challenge.token == token)
		{
			// The previous path still works, so a migration back to it skips validation
			trace!("previous path validated");
			prev.challenge = None;
		} else {
			debug!(token, "ignoring invalid PATH_RESPONSE");
		}
	}

	#[cold]
	pub(super) fn validation_timeout(&mut self, now: Instant, path: R::Path) {
		let p = &mut self.paths[path];
		// Only a server's outstanding challenge on a validated address is an MTU
		// re-check. A client starts a new path free of amplification limits.
		if self.side.is_server() && p.data.validated {
			debug!(%path, "full-size path challenge timed out");
			let min = self.config.min_mtu;
			p.data.mtud = if self.allow_mtud && self.config.mtu_discovery {
				mtud::MtuDiscovery::new(min, min, Default::default())
			} else {
				mtud::MtuDiscovery::disabled(min, min)
			};
			p.data.mtud.on_peer_max_udp_payload_size_received(
				u16::try_from(self.peer_params.max_udp_payload_size.into_inner()).unwrap_or(u16::MAX),
			);
			p.data.congestion.on_mtu_update(p.data.current_mtu());
			self.datagrams().drop_oversized();
			self.finish_validation(now, path);
			return;
		}

		debug!(%path, "path validation failed");
		match p.prev.take() {
			Some(prev) => self.fall_back(now, path, prev.1, prev.2),
			None if path == R::ZERO => p.data.challenge = None,
			// A path of its own, which never validated
			None => {
				if let Some(conn) = R::many(self) {
					conn.path_validation_failed(now, R::id(path));
				}
			}
		}
	}

	/// Only the handshake and completed validation get here. A candidate that falls back
	/// never consumes amplification credit or supersedes the previous tuple's report.
	pub(super) fn report_address(&mut self, path: R::Path) {
		use crate::transport_parameters::AddressDiscovery;
		if matches!(
			self.config.address_discovery.resolve(self.side.is_server()),
			Some(AddressDiscovery::Send | AddressDiscovery::Both)
		) && matches!(
			self.peer_params.address_discovery,
			Some(AddressDiscovery::Receive | AddressDiscovery::Both)
		) && let Ok(sequence) = VarInt::from_u64(self.next_report)
		{
			debug_assert!(self.paths[path].data.validated);
			self.next_report += 1;
			self.paths[path].data.report = Report::Pending(sequence);
			self.may_owe(path);
		}
	}

	fn finish_validation(&mut self, now: Instant, path: R::Path) {
		self.report_address(path);
		let p = &mut self.paths[path];
		p.timers.stop(PathTimer::PathValidation);
		p.data.challenge = None;
		// What went to the previous 4-tuple stays tracked, as the ACKs of a healthy flight follow the
		// peer here, and the ACK of the challenge that validated this one finds the rest lost. The
		// next migration takes any still left, so no more than one 4-tuple's ever waits.
		p.prev = None;
		if let Some(conn) = R::many(self) {
			conn.report(R::id(path));
			conn.on_path_up(now, R::id(path));
		}
	}

	pub(super) fn migrate(&mut self, now: Instant, path: R::Path, remote: SocketAddr, local_ip: Option<IpAddr>) {
		trace!(%remote, "migration initiated");
		// The peer is back on the address validated before an apparent migration, which was
		// spurious, as when an attacker forwards a copy of its packet (RFC 9000 §9.3.3). Return to
		// that path, skipping validation and keeping its loss detection and congestion state (§9.3).
		if let Some(prev) = self.paths[path]
			.prev
			.take_if(|prev| prev.1.remote == remote && same_local(local_ip, prev.2))
		{
			trace!("returning to the previous path");
			self.fall_back(now, path, prev.1, prev.2);
			return;
		}
		self.path_counter = self.path_counter.wrapping_add(1);
		// Reset rtt/congestion state for new path unless it looks like a NAT rebinding: only the
		// port changed (RFC 9000 §9.4). A dual-stack socket reports an IPv4 peer as IPv4-mapped
		// IPv6, so compare canonical addresses.
		// Note that the congestion window will not grow until validation terminates. Helps mitigate
		// amplification attacks performed by spoofing source addresses.
		let mut new_path = if remote.ip().to_canonical() == self.paths[path].data.remote.ip().to_canonical() {
			PathData::from_previous(remote, &self.paths[path].data, self.path_counter)
		} else {
			let peer_max_udp_payload_size =
				u16::try_from(self.peer_params.max_udp_payload_size.into_inner()).unwrap_or(u16::MAX);
			PathData::new(
				remote,
				self.allow_mtud,
				Some(peer_max_udp_payload_size),
				self.path_counter,
				now,
				self.rng.random(),
				&self.config,
			)
		};
		bandwidth_probe::report_target(&mut *new_path.congestion, self.bandwidth_probe.target());
		new_path.challenge = Some(Challenge::new(self.rng.random()));
		new_path.first_packet = self.paths[path].spaces.data.next_packet_number;
		let prev_timeout = self.validation_window(path);

		let previous_local_ip = R::local(self, path);
		let mut prev = self.replace_path(now, path, new_path);
		R::set_local_ip(self, path, local_ip);
		self.datagrams().drop_oversized();
		// A path's state reads from its 4-tuple, which validates anew
		let was_live = prev.validated && prev.challenge.is_none();

		// Don't clobber the original path if the previous one hasn't been validated yet. We haven't
		// updated the remote CID yet, so this captures the one the previous 4-tuple used; a path
		// the peer's connection IDs have not reached yet has none to fall back with. One a short
		// challenge validated is the last validated address too (RFC 9000 §9.3.2), and still owes its
		// full-size check, which the probe below does not stand in for.
		if prev.validated
			&& let Some(cid) = self.cids[path].remote.as_ref().map(CidQueue::active)
		{
			let first_packet = prev.first_packet;
			prev.full_size_due = prev.challenge.is_some();
			prev.challenge = Some(Challenge::new(self.rng.random()));
			self.paths[path].prev = Some(Box::new((cid, prev, previous_local_ip)));
			// What the one before it left (`finish_validation`)
			self.requeue_sent(path, ..first_packet);
		} else {
			// The path keeps the 4-tuple it validated before this one, if any, and gives this one up.
			// With neither kept, nothing counts any packet in flight.
			let kept = self.paths[path].prev.is_some();
			self.requeue_sent(path, if kept { prev.first_packet } else { 0 }..);
		}

		// A path still waiting for the peer's first connection ID cannot challenge the address yet:
		// `Conn::start_path` starts its window once that arrives
		if self.sends_on(path) {
			let timeout = cmp::max(self.validation_window(path), prev_timeout);
			self.paths[path]
				.timers
				.set(PathTimer::PathValidation, now.saturating_add(timeout));
		}
		// The loss detection timer was armed for the 4-tuple the peer left, whose counters went
		// with it (moq-dev/moq#11210). Set for the new one, which has not yet been credited the
		// datagram that moved here, it stops until a send there arms it again.
		self.set_loss_detection_timer(now, path);
		// Validating anew, it ranks below a live path, which carries data meanwhile
		if was_live && let Some(conn) = R::many(self) {
			conn.report(R::id(path));
			conn.rank_paths();
		}
	}

	/// Return to the path the peer left, abandoning the ones it moved to, and resume the full-size
	/// challenge the peer left open there, if any
	fn fall_back(&mut self, now: Instant, path: R::Path, prev: PathData, previous_local_ip: Option<IpAddr>) {
		let abandoned_ip = R::local(self, path);
		let abandoned = self.replace_path(now, path, prev);
		R::set_local_ip(self, path, previous_local_ip);
		let window = self.validation_window(path);
		let p = &mut self.paths[path];
		// Even one a short challenge validated: what came from there was credited to it, so an answer
		// still queued to it has none to go off the path with
		p.responses.forget(abandoned.remote, abandoned_ip);
		let full_size_due = mem::take(&mut p.data.full_size_due);
		if full_size_due {
			debug_assert!(p.data.validated, "only a validated address is kept");
			trace!("resuming the full-size challenge");
			p.data.challenge = Some(Challenge::new(self.rng.random()));
			p.timers.set(PathTimer::PathValidation, now.saturating_add(window));
		} else {
			p.data.challenge = None;
			p.timers.stop(PathTimer::PathValidation);
		}

		// No path counts what went out on the abandoned ones in flight, so loss detection would
		// never find it lost: requeue it, as those addresses may never have reached the peer. A
		// late ACK of it then goes unmatched, as one of a packet already declared lost may.
		self.requeue_sent(path, abandoned.first_packet..);

		self.datagrams().drop_oversized();
		// Its oldest unacknowledged packet may have gone with the 4-tuples it gave up
		if let Some(conn) = R::many(self) {
			conn.recount_unacked(R::id(path));
		}
		self.set_loss_detection_timer(now, path);
		// The path's state reads from its 4-tuple, which went back to the one it left: live again,
		// or once the full-size challenge ends (`finish_validation`)
		if !full_size_due && let Some(conn) = R::many(self) {
			conn.report(R::id(path));
			conn.on_path_up(now, R::id(path));
		}
	}

	/// Make `data` the 4-tuple `path` runs on, returning the one it replaces
	fn replace_path(&mut self, now: Instant, path: R::Path, data: PathData) -> PathData {
		let old_ip = R::local(self, path);
		let p = &mut self.paths[path];
		// The old 4-tuple's congestion wait ends with it.
		p.observe_congestion(now, true);
		let old = mem::replace(&mut p.data, data);
		// What the path left unacknowledged went to the old 4-tuple, so a probe timeout of the new
		// one counts from what goes there. Falling back counts the old one's again.
		p.route.on_moved();
		self.ack_frequency.sync_controller(&mut p.data);
		// What an address left unvalidated sent counted toward its own anti-amplification limit, so
		// the answers still queued to it have no credit left to go off the path with
		if !old.validated {
			p.responses.forget(old.remote, old_ip);
		}
		// The endpoint matches a stateless reset by the address it comes from, which this one
		// changed, whether or not a new connection ID with its own token follows
		self.register_reset_token(path);
		self.check_ack_frequency(path);
		old
	}

	pub fn local_address_changed(&mut self) {
		// A closed connection migrates nowhere, and past Drained it must emit no endpoint event.
		if self.state.is_closed() {
			return;
		}
		let path = R::data_path(self);
		// Rebinding is this end's doing, so it closes nothing: it switches only while the queue has
		// room for every retirement a switch makes, at most a queue's worth, and otherwise keeps
		// the peer's connection ID it sends to
		if self.spaces.data.pending.retire_room(self.retiring_paths()) >= CidQueue::LEN as u64 {
			let switched = self.update_rem_cid(path);
			debug_assert!(switched.is_ok(), "the queue had room");
		}
		self.ping();
		// The PING and any RETIRE_CONNECTION_ID are due now.
		self.streams.waits.wake_transmit();
	}

	/// Mark the path as validated, and enqueue NEW_TOKEN frames to be sent as appropriate
	pub(super) fn on_path_validated(&mut self, path: R::Path) {
		// Every Handshake packet proves the same address. Issue its tokens only once.
		if mem::replace(&mut self.paths[path].data.validated, true) {
			return;
		}
		let ConnectionSide::Server { server_config } = &self.side else {
			return;
		};
		let new_tokens = &mut self.spaces.data.pending.new_tokens;
		for _ in 0..server_config.validation_token.sent {
			new_tokens.push(self.paths[path].data.remote);
		}
	}
}
