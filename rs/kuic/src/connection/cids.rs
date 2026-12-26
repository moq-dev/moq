//! Issuing and retiring connection IDs, on either end.

use tracing::trace;

use super::{
	Conn,
	args::ConnectionSide,
	cid_state::Retirement,
	paths::Path,
	route::{Paths, Route},
	timer::Timer,
};
use crate::{
	Instant, TransportError, cid_queue::CidQueue, frame::NewConnectionId, path::Id as PathId,
	shared::EndpointEventInner, token::ResetToken,
};

impl<R: Route> Conn<R> {
	/// Arm the CID retirement timer for the path whose CIDs expire first, or stop it while none can
	///
	/// An abandoned path's own CIDs stay routed until it is freed, but no longer rotate.
	pub(super) fn reset_cid_retirement(&mut self) {
		let paths = &self.paths;
		let next = self
			.cids
			.iter_mut()
			.filter(|&(path, _)| paths.get(path).is_none_or(Path::is_open))
			.filter_map(|(_, cids)| cids.local.next_timeout())
			.min();
		match next {
			Some(at) => self.timers.set(Timer::PushNewCid, at),
			None => self.timers.stop(Timer::PushNewCid),
		}
	}

	/// Handle a NEW_CONNECTION_ID, or a PATH_NEW_CONNECTION_ID, for `path`
	pub(super) fn received_new_cid(
		&mut self,
		now: Instant,
		path: R::Path,
		frame: NewConnectionId,
	) -> Result<(), TransportError> {
		// The many-path route takes a path ID's first itself, and ignores one for an abandoned
		// path or a spent ID, leaving only a queue the path already holds to fill here
		if let Some(conn) = R::many(self)
			&& !conn.received_path_cid(now, R::id(path), &frame)?
		{
			return Ok(());
		}
		let queue = self.cids[path].remote_mut();
		if queue.active().is_empty() {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"NEW_CONNECTION_ID when CIDs aren't in use",
			));
		}
		if frame.retire_prior_to > frame.sequence {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"NEW_CONNECTION_ID retiring unissued CIDs",
			));
		}

		use crate::cid_queue::Inserted;
		let inserted = queue
			.insert(frame)
			.map_err(|_| TransportError::CONNECTION_ID_LIMIT_ERROR(""))?;
		let paths = self.retiring_paths();
		match inserted {
			Inserted::Queued => {}
			Inserted::Advanced { retired, reset_token } => {
				self.spaces.data.pending.retire_cids(R::id(path), retired, paths)?;
				self.set_reset_token(path, reset_token);
			}
			Inserted::Stale => {
				trace!("discarding already-retired");
				// RETIRE_CONNECTION_ID might not have been previously sent if e.g. a
				// range of connection IDs larger than the active connection ID limit
				// was retired all at once via retire_prior_to.
				return self.spaces.data.pending.retire_cids(
					R::id(path),
					frame.sequence..frame.sequence.saturating_add(1),
					paths,
				);
			}
		};

		// A server still on the client's initial CID switches at once, to enable
		// client-side stateless resets, but only to sequence 1: jumping to a later
		// one would retire the CIDs before it, still in flight, without using them.
		if path == R::ZERO
			&& self.side.is_server()
			&& let queue = self.cids[path].remote_mut()
			&& queue.active_seq() == 0
			&& let Some((reset_token, retired)) = queue.next_in_order()
		{
			self.spaces.data.pending.retire_cids(R::id(path), retired, paths)?;
			self.set_reset_token(path, reset_token);
		}
		Ok(())
	}

	/// How many paths' worth of retirements of the peer's connection IDs may be queued: every path
	/// the connection may keep holds the peer's connection IDs, so may queue as many
	pub(super) fn retiring_paths(&self) -> u64 {
		R::many_ref(self)
			.and_then(Conn::path_limit)
			.map_or(1, |paths| u64::from(paths.get()))
	}

	/// Drop the queued NEW_CONNECTION_ID frames of connection IDs the peer has retired, whether it
	/// retired them before they were sent or a lost packet carrying one queued it again, so the
	/// queue holds no more than the peer's limit per path once a datagram, timeout, or send is
	/// handled
	#[inline]
	pub(super) fn forget_retired_new_cids(&mut self) {
		if !self.spaces.data.pending.new_cids.is_empty() {
			self.forget_retired_new_cids_now();
		}
	}

	#[cold]
	#[inline(never)]
	fn forget_retired_new_cids_now(&mut self) {
		let cids = &self.cids;
		self.spaces.data.pending.new_cids.retain(|issued| {
			R::path(issued.path)
				.and_then(|path| cids.get(path))
				.is_some_and(|cids| cids.local.is_active(issued.sequence))
		});
	}

	/// Handle a RETIRE_CONNECTION_ID, or a PATH_RETIRE_CONNECTION_ID, of one of `path`'s
	/// connection IDs
	pub(super) fn received_retire_cid(
		&mut self,
		now: Instant,
		path: R::Path,
		sequence: u64,
	) -> Result<(), TransportError> {
		// A path ID not opened yet keeps the one connection ID it was issued, as rotation replaces
		// it, and gets the rest when its path opens; an abandoned path needs no replacement
		let (limit, replace) = match R::many_ref(self).map(|conn| conn.paths.get(R::id(path))) {
			None => (self.peer_params.issue_cids_limit(), true),
			Some(Some(p)) => (self.peer_params.issue_cids_limit(), p.is_open()),
			Some(None) => (1, true),
		};
		let Some(cids) = self.cids.get_mut(path) else {
			// A spent path ID's are gone already, but one this end never issued any for retires a
			// sequence never issued (RFC 9000 section 19.16)
			return match R::many_ref(self).is_some_and(|conn| conn.is_retired(R::id(path))) {
				true => Ok(()),
				false => Err(TransportError::PROTOCOL_VIOLATION(
					"RETIRE_CONNECTION_ID for unissued sequence number",
				)),
			};
		};
		let allow_more_cids = match cids.local.on_cid_retirement(sequence, limit)? {
			// The endpoint heard of it the first time
			Retirement::Repeat => return Ok(()),
			Retirement::Retired { replace: room } => room && replace,
		};
		if allow_more_cids {
			cids.local.request(1);
		}
		self.endpoint_events.push_back(EndpointEventInner::RetireConnectionId(
			R::id(path),
			now,
			sequence,
			allow_more_cids,
		));
		// The peer catching up on a Retire Prior To lets the next expiry proceed, and a
		// retirement may drop the batch the timer was armed for
		self.reset_cid_retirement();
		Ok(())
	}

	/// Switch `path` to a previously unused remote connection ID, if possible
	///
	/// Fails once the retirements it queues would pass the cap, as when a peer keeps migrating and
	/// issuing connection IDs while this end cannot send.
	pub(super) fn update_rem_cid(&mut self, path: R::Path) -> Result<(), TransportError> {
		let Some((reset_token, retired)) = self.cids[path].remote.as_mut().and_then(CidQueue::next) else {
			return Ok(());
		};

		// Retire the current remote CID and any CIDs we had to skip.
		let paths = self.retiring_paths();
		self.spaces.data.pending.retire_cids(R::id(path), retired, paths)?;
		self.set_reset_token(path, reset_token);
		Ok(())
	}

	/// The stateless reset token of the peer's CID `path` sends to; none once it is abandoned, so
	/// a reset the peer sends for it closes nothing (RFC 10069 section 3.4.2)
	///
	/// Path 0's lives in the peer's transport parameters, which carried the first; another path's
	/// beside the CID in its queue, which an abandoned path drops.
	pub(super) fn path_reset_token(&self, path: R::Path) -> Option<ResetToken> {
		match path == R::ZERO {
			true => self.peer_params.stateless_reset_token,
			false => self.cids.get(path)?.remote.as_ref()?.active_reset_token(),
		}
	}

	/// Switch `path` to the stateless reset token of the peer's CID it now sends to, and tell the
	/// endpoint to expect it from the path's address
	pub(super) fn set_reset_token(&mut self, path: R::Path, reset_token: ResetToken) {
		if path == R::ZERO {
			self.peer_params.stateless_reset_token = Some(reset_token);
		}
		self.register_reset_token(path);
	}

	/// Tell the endpoint which stateless reset token `path` expects from which address
	///
	/// A path ID the peer issued CIDs for before its path opened has no address yet: it registers
	/// once it opens, so a reset from its own address, not another path's, reaches the connection.
	pub(super) fn register_reset_token(&mut self, path: R::Path) {
		if let (Some(p), Some(token)) = (self.paths.get(path), self.path_reset_token(path)) {
			self.endpoint_events
				.push_back(EndpointEventInner::ResetToken(R::id(path), p.data.remote, token));
		}
	}

	/// The length of this end's connection IDs, the same on every path, which decodes short headers
	pub(super) fn cid_len(&self) -> usize {
		self.cids[self.cids.lowest()].local.cid_len()
	}

	/// Issue an initial set of connection IDs to the peer upon connection
	pub(super) fn issue_first_cids(&mut self, now: Instant) {
		if self.cid_len() == 0 {
			return;
		}

		// Subtract 1 to account for the CID we supplied while handshaking
		let mut n = self.peer_params.issue_cids_limit() - 1;
		if let ConnectionSide::Server { server_config } = &self.side
			&& server_config.has_preferred_address()
		{
			// We also sent a CID in the transport parameters
			n -= 1;
		}
		self.cids[R::ZERO].local.request(n);
		self.endpoint_events
			.push_back(EndpointEventInner::NeedIdentifiers(PathId::ZERO, now, n));
	}
}
