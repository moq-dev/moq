//! Multipath ([RFC 10069]): opening, validating, scheduling, and abandoning a connection's paths
//!
//! A connection that negotiated multipath runs the many-path route, [`Many`], which this module
//! is: its state ([`ManyState`], [`ManyPath`]) and logic exist on no other route. Each path keeps
//! its own packet numbers, loss recovery, congestion controller, MTU discovery, and connection IDs
//! ([`Path`]). One path at a time carries the connection's data: the best of those that answer,
//! preferring an available one to a backup ([`Conn::choose_data_path`]). The others send only
//! what is theirs: acknowledgements, probes, challenges, and responses.
//!
//! What a peer can make this end hold scales with the local path limit alone: the peer may use
//! only the path IDs this end allows, and this end allows one more only as it frees a path, so
//! paths, their connection IDs, and their recovery state stay within
//! [`transport::Config::max_paths`](crate::TransportConfig::max_paths).
//!
//! [RFC 10069]: https://www.rfc-editor.org/rfc/rfc10069

use std::{
	cmp,
	collections::{BTreeMap, VecDeque},
	mem,
	net::SocketAddr,
	num::NonZeroU8,
	task::Poll,
};

use rand::RngExt;
use rustc_hash::FxHashMap;
use tracing::{debug, trace};

use super::{
	Challenge, Conn, Error, FrameStats, Path, PathData, PathMap, PathStats, PathTimer, bandwidth_probe,
	cid_state::CidState,
	paths::PathState,
	route::{Many, One, OnePath, Paths, Route},
	spaces::{PacketNumberFilter, PathFrames, Spaces},
};
use crate::{
	Duration, Instant, TransportError, TransportErrorCode, VarInt,
	cid_queue::{CidQueue, Inserted},
	frame::{self, FrameStruct, NewConnectionId},
	packet::SpaceId,
	path::{self, Id as PathId, Local, Reason, State, Status},
	range_set::ArrayRangeSet,
	token::ResetToken,
};

/// One path ID's connection IDs: ours, which the peer sends to on that path, and the peer's,
/// which this end sends to
///
/// On the many-path route it exists for every path ID either end may use next, before any path
/// opens on it, since opening one needs a connection ID of each end's (RFC 10069 section 3.1).
pub(crate) struct Cids {
	pub(super) local: CidState,
	/// The peer's, once it issued one for this path
	pub(super) remote: Option<CidQueue>,
}

impl Cids {
	#[inline]
	pub(super) fn new(local: CidState, remote: Option<CidQueue>) -> Self {
		Self { local, remote }
	}

	/// Path 0's queue, which starts with the CID the peer chose during the handshake
	pub(super) fn remote(&self) -> &CidQueue {
		self.remote
			.as_ref()
			.expect("path 0 starts with the peer's handshake CID")
	}

	pub(super) fn remote_mut(&mut self) -> &mut CidQueue {
		self.remote
			.as_mut()
			.expect("path 0 starts with the peer's handshake CID")
	}
}

/// What a connection on the many-path route keeps beyond what every connection does
#[derive(Debug)]
pub(crate) struct ManyState {
	/// The path carrying data, which the scheduler moves to another as this one stops answering
	pub(super) data_path: PathId,
	/// The extension, from authenticated handshake completion on: a connection moves to this route
	/// only then, and one built on it runs without until then
	pub(super) multipath: Option<Multipath>,
	/// The multipath frames due, all in 1-RTT packets
	pub(super) pending: PathFrames,
	/// How the peer wants each path used, with the sequence number of the frame that said so,
	/// which it may say before the path opens (RFC 10069 section 4.3); only for path IDs that
	/// still have connection IDs, so the path limit bounds it
	pub(super) remote_status: FxHashMap<PathId, (VarInt, Status)>,
	/// The stateless reset token of the peer's CID each path but path 0 sends to, which
	/// [`Conn::path_reset_token`] reads; as bounded as `remote_status`
	pub(super) reset_tokens: FxHashMap<PathId, ResetToken>,
}

impl ManyState {
	pub(super) fn new() -> Self {
		Self {
			data_path: PathId::ZERO,
			multipath: None,
			pending: PathFrames::default(),
			remote_status: FxHashMap::default(),
			reset_tokens: FxHashMap::default(),
		}
	}
}

/// The stage of a path's life, which RFC 10069 section 3 leaves to each end
#[derive(Debug, Clone, Copy)]
pub(super) enum Lifecycle {
	/// It may carry packets, once its address validates
	Open,
	/// One end sent PATH_ABANDON, so nothing more is sent on it; it stays only to acknowledge the
	/// peer's late packets, and is freed once both of these hold (section 3.4)
	Abandoned {
		reason: Reason,
		/// Whether the peer's own PATH_ABANDON arrived, which ours must answer if it came first
		answered: bool,
		/// Whether the discard timer ran out the wait for late packets
		waited: bool,
	},
}

/// What a path of a many-path connection keeps beyond what every path does
#[derive(Debug)]
pub(crate) struct ManyPath {
	/// Where it stands; see [`Lifecycle`]
	pub(super) lifecycle: Lifecycle,
	/// The local end it leaves from, or `None` for the socket's default
	pub(super) local: Option<Local>,
	/// The local IP address its packets arrive at, when the socket reports it, which its own
	/// leave from
	pub(super) local_ip: Option<std::net::IpAddr>,
	/// When the latest authenticated packet arrived on it
	pub(super) heard: Instant,
	/// How this end wants it used, and the sequence number of the status frame that says so
	pub(super) status: (Status, u64),
	/// Whether its state changed since [`Conn::poll_path_event`] last reported it
	pub(super) unreported: bool,
	/// When to abandon it, having heard nothing on it for the idle timeout
	pub(super) idle: Option<Instant>,
	/// When to free it, once abandoned, for the peer's late packets have had time to arrive
	pub(super) discard: Option<Instant>,
	/// The multipath frames its Data-space packets in flight carry, by packet number, which go
	/// again if the packet is lost
	pub(super) sent: BTreeMap<u64, PathFrames>,
}

impl ManyPath {
	pub(super) fn new(now: Instant) -> Self {
		Self {
			lifecycle: Lifecycle::Open,
			local: None,
			local_ip: None,
			heard: now,
			status: (Status::Available, 0),
			unreported: false,
			idle: None,
			discard: None,
			sent: BTreeMap::new(),
		}
	}
}

impl PathState for ManyPath {
	#[inline]
	fn new(now: Instant) -> Self {
		Self::new(now)
	}

	#[inline]
	fn is_open(&self) -> bool {
		matches!(self.lifecycle, Lifecycle::Open)
	}

	#[inline]
	fn on_heard(&mut self, now: Instant) {
		self.heard = self.heard.max(now);
	}

	#[inline]
	fn heard(&self, connection: Instant) -> Instant {
		let _ = connection;
		self.heard
	}

	#[inline]
	fn take_sent(&mut self, pn: u64) -> Option<PathFrames> {
		match self.sent.is_empty() {
			true => None,
			false => self.sent.remove(&pn),
		}
	}

	#[inline]
	fn next_timeout(&self) -> Option<Instant> {
		match (self.idle, self.discard) {
			(Some(a), Some(b)) => Some(a.min(b)),
			(a, b) => a.or(b),
		}
	}

	fn stop_timers(&mut self) {
		self.idle = None;
		self.discard = None;
	}
}

impl Path<Many> {
	/// Whether either end asked that it carry traffic only while no available path answers, given
	/// how the peer asked it be used
	pub(super) fn is_backup(&self, remote_status: Option<Status>) -> bool {
		self.route.status.0 == Status::Backup || remote_status == Some(Status::Backup)
	}

	/// Where it stands, as [`Conn::path_state`] reports it
	pub(super) fn state(&self) -> State {
		match self.route.lifecycle {
			Lifecycle::Abandoned { reason, .. } => State::Abandoned(reason),
			Lifecycle::Open if self.data.validated && self.data.challenge.is_none() => State::Live,
			Lifecycle::Open => State::Validating,
		}
	}

	/// Queue again the multipath frames its packets in flight carry, which go out on another
	/// path, as [`super::spaces::NumberSpace::resend_in_flight`] does the rest
	fn resend_frames(&mut self, pending: &mut PathFrames) {
		for (_, frames) in mem::take(&mut self.route.sent) {
			*pending |= frames;
		}
	}
}

/// The multipath extension, once both ends negotiated it
#[derive(Debug)]
pub(crate) struct Multipath {
	/// The most paths this end keeps at once
	paths: u32,
	/// The largest path ID this end lets the peer use, raised as paths are freed
	pub(super) local_max: PathId,
	/// The largest path ID the peer lets this end use
	pub(super) remote_max: PathId,
	/// The path IDs no path may take again: freed, or given up before use. The IDs at or below
	/// `local_max` not in it number no more than `paths`, which bounds its ranges too.
	retired: ArrayRangeSet,
	/// The path IDs the peer gave up before use whose credit returns once it acknowledges this
	/// end's PATH_ABANDON in reply, so it cannot spend IDs faster than it hears the replies: no
	/// more than `paths` of them
	unanswered: ArrayRangeSet,
	/// The largest path ID connection IDs were issued for, or retired before they were, so that
	/// issuing resumes above it
	cids_through: PathId,
	/// Paths freed before [`Conn::poll_path_event`] reported them abandoned, oldest first, at most
	/// `paths` of them
	freed: VecDeque<(PathId, Reason)>,
	/// The counters of the paths freed, which [`Conn::stats`] still sums
	pub(super) freed_stats: PathStats,
	/// The address the handshake reached, which a server's `disable_active_migration` keeps new
	/// paths from
	handshake_remote: SocketAddr,
	/// How long each connection ID this end issues lives
	cid_lifetime: Option<Duration>,
}

impl Multipath {
	pub(super) fn new(
		paths: NonZeroU8,
		remote_max: PathId,
		handshake_remote: SocketAddr,
		cid_lifetime: Option<Duration>,
	) -> Self {
		Self {
			paths: u32::from(paths.get()),
			local_max: PathId(u32::from(paths.get()) - 1),
			remote_max,
			retired: ArrayRangeSet::new(),
			unanswered: ArrayRangeSet::new(),
			cids_through: PathId::ZERO,
			freed: VecDeque::new(),
			freed_stats: PathStats::default(),
			handshake_remote,
			cid_lifetime,
		}
	}

	fn is_retired(&self, id: PathId) -> bool {
		self.retired.contains(u64::from(id.0))
	}

	/// The largest path ID both ends allow
	fn common_max(&self) -> PathId {
		self.local_max.min(self.remote_max)
	}
}

impl Conn<Many> {
	/// Open a path from `open.local` to `open.remote`, which carries data once it validates
	///
	/// Only a client opens paths, once the handshake negotiated multipath. The path takes the
	/// lowest path ID both ends allow and neither used; until the peer issues a connection ID for
	/// it, it waits. [`Self::poll_path_event`] reports it live once its address validates, or
	/// abandoned if that fails.
	pub fn open_path(&mut self, now: Instant, open: path::Open) -> Result<PathId, path::OpenError> {
		if self.state.is_closed() {
			return Err(path::OpenError::Closed);
		}
		if self.side.is_server() {
			return Err(path::OpenError::NotClient);
		}
		// Only once the handshake is confirmed, so path 0 alone ever carries handshake packets
		let confirmed = self.state.is_established() && self.spaces[SpaceId::Handshake].crypto.is_none();
		let Some(mp) = self.route.multipath.as_ref().filter(|_| confirmed) else {
			return Err(path::OpenError::NotNegotiated);
		};
		// RFC 10069 section 2.2: no new path to the address the handshake reached
		if self.peer_params.disable_active_migration && open.remote == mp.handshake_remote {
			return Err(path::OpenError::Forbidden);
		}
		// The lowest unused path ID (section 3.2.1)
		let id = (1..=mp.common_max().0)
			.map(PathId)
			.find(|&id| !self.paths.contains(id) && !mp.is_retired(id));
		let Some(id) = id else {
			if mp.remote_max <= mp.local_max {
				self.route.pending.paths_blocked = true;
				self.streams.waits.wake_transmit();
			}
			return Err(path::OpenError::Limit);
		};

		self.path_counter = self.path_counter.wrapping_add(1);
		let mut data = self.new_path_data(now, open.remote);
		// A client's address needs no validating, so no amplification limit binds it; the
		// challenge validates the server's (section 3.1)
		data.validated = true;
		data.challenge = Some(Challenge::new(self.rng.random()));
		let mut path = self.new_path(now, data);
		path.route.local = Some(open.local);
		if open.status != Status::Available {
			path.route.status = (open.status, 1);
			self.route.pending.status(id);
		}
		self.insert_path(now, id, path);
		if self.cids.get(id).is_none_or(|cids| cids.remote.is_none()) {
			trace!(%id, "path waits for the peer's connection ID");
			self.route.pending.cids_blocked(id);
		}
		debug!(%id, remote = %open.remote, "opening path");
		self.streams.waits.wake_transmit();
		Ok(id)
	}

	/// Change how this end wants path `id` used, telling the peer
	pub fn set_path_status(&mut self, id: PathId, status: Status) -> Result<(), path::StatusError> {
		if self.route.multipath.is_none() {
			return Err(path::StatusError::NotNegotiated);
		}
		let path = self
			.paths
			.get_mut(id)
			.filter(|p| p.is_open())
			.ok_or(path::StatusError::Unknown)?;
		if path.route.status.0 != status {
			path.route.status = (status, path.route.status.1 + 1);
			self.route.pending.status(id);
			self.streams.waits.wake_transmit();
		}
		Ok(())
	}

	/// Abandon path `id`, telling the peer, and resend what it had in flight on the others
	///
	/// Errors on a path already abandoned or freed, or when no other path is live to carry the
	/// connection, which [`Self::close`] ends instead.
	pub fn abandon_path(&mut self, now: Instant, id: PathId) -> Result<(), path::AbandonError> {
		if !self.paths.get(id).is_some_and(|p| p.is_open()) {
			return Err(path::AbandonError::Unknown);
		}
		if self.last_live(id) {
			return Err(path::AbandonError::Last);
		}
		self.abandon(now, id, Reason::Local, TransportErrorCode::APPLICATION_ABANDON_PATH);
		self.streams.waits.wake_transmit();
		Ok(())
	}

	/// Where path `id` stands, or `None` once it is freed
	pub fn path_state(&self, id: PathId) -> Option<State> {
		Some(self.paths.get(id)?.state())
	}

	/// Every path this end still holds, in ID order
	pub fn paths(&self) -> impl Iterator<Item = PathId> + '_ {
		self.paths.ids()
	}

	/// The most paths the connection may run at once, once both ends negotiated multipath
	pub fn max_paths(&self) -> Option<u32> {
		Some(self.route.multipath.as_ref()?.paths)
	}

	/// Wait for a path to change state, returning its latest state
	///
	/// A path the peer opens is reported validating, then live; every path is reported once
	/// abandoned. Changes that come between two polls coalesce into the latest, so a path may skip
	/// a state. Fails with why the connection was lost once every change before it is reported.
	pub fn poll_path_event(&mut self, waiter: &kio::Waiter) -> Poll<Result<path::Event, Error>> {
		if let Some((id, reason)) = self.route.multipath.as_mut().and_then(|mp| mp.freed.pop_front()) {
			return Poll::Ready(Ok(path::Event {
				id,
				state: State::Abandoned(reason),
			}));
		}
		let unreported = self.paths.iter().find(|(_, p)| p.route.unreported).map(|(id, _)| id);
		if let Some(id) = unreported {
			let path = &mut self.paths[id];
			path.route.unreported = false;
			return Poll::Ready(Ok(path::Event {
				id,
				state: path.state(),
			}));
		}
		self.poll_path_error(waiter)
	}

	/// Note that `path` changed state, for [`Self::poll_path_event`]
	pub(super) fn report(&mut self, path: PathId) {
		if let Some(p) = self.paths.get_mut(path) {
			p.route.unreported = true;
			self.streams.waits.wake_paths();
		}
	}

	/// The path to carry data now: the best of the validated paths, preferring one that answers to
	/// one in its probe timeouts, then an available one to a backup, then the current one over
	/// any other as good, then the lowest RTT
	///
	/// With no validated path, the current one while it stays open.
	pub(super) fn choose_data_path(&mut self) -> PathId {
		// One path leaves nothing to choose
		if self.paths.len() == 1 {
			self.route.data_path = self.paths.lowest();
			return self.route.data_path;
		}
		self.choose_among_paths()
	}

	fn choose_among_paths(&mut self) -> PathId {
		let statuses = &self.route.remote_status;
		let rank = |id: PathId, p: &Path<Many>| {
			let remote_status = statuses.get(&id).map(|&(_, s)| s);
			(p.is_open() && p.state() == State::Live).then(|| (!p.is_answering(), p.is_backup(remote_status)))
		};
		let current = self.route.data_path;
		let best = self
			.paths
			.iter()
			.filter_map(|(id, p)| Some((rank(id, p)?, p.data.rtt.get(), id)))
			.min();
		let chosen = match best {
			Some((best, _, id)) => match self.paths.get(current).and_then(|p| rank(current, p)) == Some(best) {
				true => current,
				false => id,
			},
			None if self.paths.get(current).is_some_and(Path::is_open) => current,
			None => self
				.paths
				.iter()
				.find(|(_, p)| p.is_open())
				.map_or(current, |(id, _)| id),
		};
		self.route.data_path = chosen;
		if chosen != current {
			debug!(from = %current, to = %chosen, "moving data to another path");
			// What a path that stopped answering had in flight waits on its loss detection, which
			// a dead path never reaches, so it goes again on the new one (RFC 10069 section 5.7)
			if let Some(p) = self.paths.get_mut(current)
				&& !p.is_answering()
			{
				let pending = &mut self.spaces[SpaceId::Data].pending;
				p.spaces[SpaceId::Data].resend_in_flight(pending, &mut self.streams);
				p.resend_frames(&mut self.route.pending);
			}
			// The new path may carry smaller datagrams than were queued for the old one
			self.datagrams().drop_oversized();
		}
		chosen
	}

	/// Open the path a packet from the peer arrived on, if the peer may open it: a server's
	/// path the client starts with a packet to one of its connection IDs (RFC 10069 section 3.1)
	pub(super) fn accept_path(
		&mut self,
		now: Instant,
		id: PathId,
		remote: SocketAddr,
		local_ip: Option<std::net::IpAddr>,
	) -> bool {
		let Some(mp) = &self.route.multipath else {
			return false;
		};
		// Only once established: 1-RTT packets on path 0 are held until then, those of others
		// dropped, which the client repeats
		if !self.side.is_server()
			|| !self.state.is_established()
			|| id > mp.local_max
			|| mp.is_retired(id)
			|| !self.cids.contains(id)
		{
			return false;
		}
		self.path_counter = self.path_counter.wrapping_add(1);
		let mut data = self.new_path_data(now, remote);
		// The client's address is unvalidated, so the amplification limit binds until it is
		data.challenge = Some(Challenge::new(self.rng.random()));
		let mut path = self.new_path(now, data);
		path.route.local_ip = local_ip;
		self.insert_path(now, id, path);
		debug!(%id, %remote, "peer opened path");
		true
	}

	/// A fresh 4-tuple's state toward `remote`, as for a new path
	fn new_path_data(&mut self, now: Instant, remote: SocketAddr) -> PathData {
		let peer_max_udp_payload_size =
			u16::try_from(self.peer_params.max_udp_payload_size.into_inner()).unwrap_or(u16::MAX);
		let mut data = PathData::new(
			remote,
			self.allow_mtud,
			Some(peer_max_udp_payload_size),
			self.path_counter,
			now,
			self.rng.random(),
			&self.config,
		);
		bandwidth_probe::report_target(&mut *data.congestion, self.bandwidth_probe.target());
		data
	}

	/// A new path on `data`, which has only the 1-RTT space
	fn new_path(&mut self, now: Instant, data: PathData) -> Path<Many> {
		#[cfg(test)]
		let packet_number_filter = match self.config.deterministic_packet_numbers {
			true => PacketNumberFilter::disabled(),
			false => PacketNumberFilter::new(&mut self.rng),
		};
		#[cfg(not(test))]
		let packet_number_filter = PacketNumberFilter::new(&mut self.rng);
		Path::new(data, Spaces::new(now), packet_number_filter, ManyPath::new(now))
	}

	/// Add path `id`, still validating, which gives up after three probe timeouts
	///
	/// Its ID had one connection ID of this end's while unopened, which [`Self::issue_path_cids`]
	/// asked for; it gets the rest the peer allows now (RFC 10069 section 3.2.1).
	fn insert_path(&mut self, now: Instant, id: PathId, mut path: Path<Many>) {
		// The peer's ACK_FREQUENCY governs every path, which all follow it alike
		let lowest = self.paths.lowest();
		let acks = &self.paths[lowest].spaces[SpaceId::Data].pending_acks;
		path.spaces[SpaceId::Data].pending_acks.follow(acks);
		let pto = path.data.rtt.pto_base() + self.ack_frequency.max_ack_delay_for_pto();
		path.timers.set(PathTimer::PathValidation, now.saturating_add(3 * pto));
		self.paths.insert(id, path);
		let more = self.peer_params.issue_cids_limit().saturating_sub(1);
		if self.cid_len() != 0 && more > 0 {
			self.endpoint_events
				.push_back(crate::shared::EndpointEventInner::NeedIdentifiers(id, now, more));
		}
		self.register_reset_token(id);
		self.reset_path_idle(now, id);
		self.reset_keep_alive(now, id);
		self.arm_liveness(Some(id));
		self.report(id);
	}

	/// Abandon `path` for `reason`, sending PATH_ABANDON with `code` on another path
	///
	/// Nothing more goes out on it: its connection IDs from the peer are retired at once, and what
	/// it had in flight goes out again on the others. It stays three probe timeouts to acknowledge
	/// the peer's late packets, then is freed (RFC 10069 section 3.4).
	pub(super) fn abandon(&mut self, now: Instant, path: PathId, reason: Reason, code: TransportErrorCode) {
		let discard = now.saturating_add(3 * self.max_pto(SpaceId::Data));
		let Some(p) = self.paths.get_mut(path).filter(|p| p.is_open()) else {
			return;
		};
		debug!(%path, ?reason, "abandoning path");
		p.route.lifecycle = Lifecycle::Abandoned {
			reason,
			answered: matches!(reason, Reason::Remote(_)),
			waited: false,
		};
		p.data.challenge = None;
		p.prev = None;
		p.keep_alive_probe = false;
		// Only its acknowledgements still run
		let max_ack_delay = p.timers.get(PathTimer::MaxAckDelay);
		p.stop_timers();
		if let Some(at) = max_ack_delay {
			p.timers.set(PathTimer::MaxAckDelay, at);
		}
		p.route.discard = Some(discard);
		let pending = &mut self.spaces[SpaceId::Data].pending;
		p.spaces[SpaceId::Data].resend_in_flight(pending, &mut self.streams);
		p.resend_frames(&mut self.route.pending);
		pending.forget_path(path);
		self.route.pending.forget_path(path);
		self.route.pending.abandon(path, VarInt::from(code));
		if let Some(cids) = self.cids.get_mut(path) {
			cids.remote = None;
		}
		match path == PathId::ZERO {
			true => self.peer_params.stateless_reset_token = None,
			false => _ = self.route.reset_tokens.remove(&path),
		}
		self.report(path);
		debug_assert!(
			self.paths.values().any(Path::is_open),
			"the last open path was abandoned"
		);
		self.choose_data_path();
	}

	/// Whether every path but `path` is closed, so abandoning it would leave the connection none
	pub(super) fn last_open(&self, path: PathId) -> bool {
		!self.paths.iter().any(|(id, p)| id != path && p.is_open())
	}

	/// Whether no path but `path` is live to carry the connection
	fn last_live(&self, path: PathId) -> bool {
		!self
			.paths
			.iter()
			.any(|(id, p)| id != path && p.is_open() && p.state() == State::Live)
	}

	/// Abandon `path`, which heard nothing for the idle timeout, unless no other path is live to
	/// take over, when the connection's own idle timer decides
	pub(super) fn on_path_idle(&mut self, now: Instant, path: PathId) {
		if !self.last_live(path) {
			self.abandon(now, path, Reason::TimedOut, TransportErrorCode::PATH_UNSTABLE_OR_POOR);
		}
	}

	/// Free the abandoned `path`, whose late packets have had time to arrive, once the peer
	/// abandoned it too
	///
	/// Whatever it still had in flight is lost (RFC 10069 section 3.4.3); its frames went to the
	/// other paths when it was abandoned. Until the peer's PATH_ABANDON arrives, which RFC 10069
	/// section 3.4 leaves to the implementation, its connection IDs stay routed: the peer may still
	/// send on it, and freeing them would answer with a stateless reset, closing the connection.
	/// The path keeps its ID meanwhile, so the path limit bounds what it holds.
	pub(super) fn discard_path(&mut self, now: Instant, path: PathId) {
		if let Some(p) = self.paths.get_mut(path)
			&& let Lifecycle::Abandoned { answered, waited, .. } = &mut p.route.lifecycle
		{
			*waited = true;
			if !*answered {
				trace!(%path, "path waits for the peer's PATH_ABANDON to be freed");
				return;
			}
		}
		let Some(p) = self.paths.remove(path) else {
			return;
		};
		trace!(%path, "freeing path");
		if let Some(mp) = &mut self.route.multipath {
			mp.freed_stats.add_counters(&p.stats);
		}
		self.ack_frequency.forget_path(path);
		let Lifecycle::Abandoned { reason, .. } = p.route.lifecycle else {
			unreachable!("only an abandoned path is discarded");
		};
		if p.route.unreported
			&& let Some(mp) = &mut self.route.multipath
		{
			if mp.freed.len() as u32 >= mp.paths {
				mp.freed.pop_front();
			}
			mp.freed.push_back((path, reason));
			self.streams.waits.wake_paths();
		}
		self.retire_path_id(path);
		self.raise_path_limit(now);
	}

	/// Spend path ID `path` for good, with its connection IDs
	fn retire_path_id(&mut self, path: PathId) {
		self.cids.remove(path);
		self.spaces[SpaceId::Data].pending.forget_path(path);
		self.route.pending.forget_path(path);
		self.route.remote_status.remove(&path);
		self.route.reset_tokens.remove(&path);
		self.endpoint_events
			.push_back(crate::shared::EndpointEventInner::RetirePath(path));
		if let Some(mp) = &mut self.route.multipath {
			mp.retired.insert_one(u64::from(path.0));
		}
	}

	/// Let the peer use one more path ID, in place of one retired
	fn raise_path_limit(&mut self, now: Instant) {
		let Some(mp) = &mut self.route.multipath else {
			return;
		};
		if let Some(max) = mp.local_max.next() {
			mp.local_max = max;
			self.route.pending.max_path_id = true;
		}
		self.issue_path_cids(now);
	}

	/// The peer acknowledged this end's PATH_ABANDON of `path`: one it gave up unused returns its
	/// credit now
	pub(super) fn path_abandon_heard(&mut self, now: Instant, path: PathId) {
		let id = u64::from(path.0);
		if self
			.route
			.multipath
			.as_mut()
			.is_some_and(|mp| mp.unanswered.remove(id..id + 1))
		{
			self.raise_path_limit(now);
		}
	}

	/// Issue a connection ID for every path ID both ends allow that has none yet, so the peer may
	/// open them (RFC 10069 section 3.2.1)
	///
	/// One each, which is all the RFC asks of an unused path ID: [`Self::insert_path`] tops a path
	/// up to the peer's limit once it opens.
	pub(super) fn issue_path_cids(&mut self, now: Instant) {
		let Some(mp) = &self.route.multipath else {
			return;
		};
		if self.cid_len() == 0 {
			return;
		}
		// Each ID once, above the last handled: one whose entry the peer's own connection IDs
		// created first still needs this end's. The retired ones are skipped a range at a time,
		// so the IDs walked are the unretired ones, which the path limit bounds.
		let (from, max) = (u64::from(mp.cids_through.0) + 1, mp.common_max());
		let end = u64::from(max.0) + 1;
		let mut ids = tinyvec::TinyVec::<[PathId; 4]>::new();
		let mut next = from;
		for retired in mp.retired.iter().chain(std::iter::once(end..end)) {
			while next < retired.start.min(end) {
				ids.push(PathId(next as u32));
				next += 1;
			}
			next = next.max(retired.end);
			if next >= end {
				break;
			}
		}
		for id in ids {
			if !self.cids.contains(id) {
				self.cids.insert(
					id,
					Cids::new(CidState::new(self.cid_len(), mp.cid_lifetime, now, 0), None),
				);
			}
			self.endpoint_events
				.push_back(crate::shared::EndpointEventInner::NeedIdentifiers(id, now, 1));
		}
		if let Some(mp) = &mut self.route.multipath {
			mp.cids_through = mp.cids_through.max(max);
		}
	}

	/// The path a frame names, which must not exceed the path ID this end allows (RFC 10069
	/// section 4)
	pub(super) fn frame_path(&self, id: VarInt) -> Result<PathId, TransportError> {
		let mp = self
			.route
			.multipath
			.as_ref()
			.expect("multipath frames are refused without it");
		match PathId::from_varint(id) {
			Some(id) if id <= mp.local_max => Ok(id),
			_ => Err(TransportError::PROTOCOL_VIOLATION("path ID above the limit")),
		}
	}

	/// Whether path ID `id` was spent for good
	fn is_retired(&self, id: PathId) -> bool {
		self.route.multipath.as_ref().is_some_and(|mp| mp.is_retired(id))
	}

	/// Hold connection IDs for path ID `id`, which the peer issued some for first
	fn add_cids(&mut self, id: PathId) {
		let lifetime = self.route.multipath.as_ref().and_then(|mp| mp.cid_lifetime);
		let cid_len = self.cid_len();
		self.cids
			.insert(id, Cids::new(CidState::new(cid_len, lifetime, Instant::ZERO, 0), None));
	}

	/// Restart `path`'s own idle timer, after which it is abandoned
	pub(super) fn reset_path_idle(&mut self, now: Instant, path: PathId) {
		let Some(timeout) = self.idle_timeout else {
			return;
		};
		let pto = self.pto(path, SpaceId::Data);
		let p = &mut self.paths[path];
		if !p.is_open() {
			return;
		}
		p.route.idle = now.checked_add(cmp::max(timeout, 3 * pto));
	}

	/// Process `path`'s expired timers that only this route has
	pub(super) fn handle_route_timeout(&mut self, now: Instant, path: PathId) {
		let Some(p) = self.paths.get_mut(path) else {
			return;
		};
		if p.route.idle.is_some_and(|at| at <= now) {
			p.route.idle = None;
			trace!(%path, "path idle");
			self.on_path_idle(now, path);
		}
		let Some(p) = self.paths.get_mut(path) else {
			return;
		};
		if p.route.discard.is_some_and(|at| at <= now) {
			p.route.discard = None;
			trace!(%path, "path discard");
			self.discard_path(now, path);
		}
	}

	/// `path`, which is not path 0, failed to validate
	pub(super) fn path_validation_failed(&mut self, now: Instant, path: PathId) {
		if self.last_open(path) {
			// A path of its own that never validated is of no use, and with no other path left,
			// neither is the connection (RFC 10069 section 3.1)
			self.close_inner(
				now,
				super::Close::Connection(TransportError::NO_VIABLE_PATH("no path validated").into()),
			);
		} else {
			self.abandon(
				now,
				path,
				Reason::ValidationFailed,
				TransportErrorCode::PATH_UNSTABLE_OR_POOR,
			);
		}
	}
}

/// What both routes run: path validation, the connection IDs of each path, and path events
impl<R: Route> Conn<R> {
	/// Wait for the connection to be lost, the only path event left once every path's is reported
	pub(super) fn poll_path_error(&mut self, waiter: &kio::Waiter) -> Poll<Result<path::Event, Error>> {
		if let Some(err) = self.error() {
			return Poll::Ready(Err(err.clone()));
		}
		self.streams.waits.register_paths(waiter);
		Poll::Pending
	}

	/// Where path 0 stands, which is all a one-path connection has
	pub(super) fn first_path_state(&self) -> State {
		let p = &self.paths[R::ZERO];
		match p.data.validated && p.data.challenge.is_none() {
			true => State::Live,
			false => State::Validating,
		}
	}

	/// Handle a PATH_RESPONSE that arrived on `path` from `remote`
	pub(super) fn received_path_response(&mut self, now: Instant, path: R::Path, remote: SocketAddr, token: u64) {
		let pto = self.pto(path, SpaceId::Data);
		let p = &mut self.paths[path];
		if let Some(challenge) = p.data.challenge.filter(|challenge| challenge.token == token)
			&& remote == p.data.remote
		{
			p.data.validated = true;
			if let Some((_, prev_path)) = p.prev.as_deref_mut() {
				prev_path.challenge = None;
			}
			if challenge.short {
				// RFC 9000 §8.2.1: the address is validated, but the path is not yet shown
				// to carry `min_mtu`, so validate it again at full size.
				trace!(%path, "path validated through a short datagram, challenging again");
				p.data.challenge = Some(Challenge::new(self.rng.random()));
				p.timers.set(PathTimer::PathValidation, now.saturating_add(3 * pto));
			} else {
				trace!(%path, "new path validated");
				p.timers.stop(PathTimer::PathValidation);
				p.data.challenge = None;
				// Kept only to fall back to while this path validates
				p.prev = None;
				if let Some(conn) = R::many(self) {
					conn.report(R::id(path));
				}
			}
		} else if let Some((_, prev_path)) = p.prev.as_deref_mut()
			&& remote == prev_path.remote
			&& prev_path.challenge.is_some_and(|challenge| challenge.token == token)
		{
			// The previous path still works, so a migration back to it skips validation
			trace!(%path, "previous path validated");
			prev_path.challenge = None;
		} else {
			debug!(%path, token, "ignoring invalid PATH_RESPONSE");
		}
	}

	/// Handle a NEW_CONNECTION_ID, or a PATH_NEW_CONNECTION_ID, for `path`, returning whether it
	/// was new
	pub(super) fn received_new_cid(&mut self, path: R::Path, frame: NewConnectionId) -> Result<bool, TransportError> {
		if frame.retire_prior_to > frame.sequence {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"NEW_CONNECTION_ID retiring unissued CIDs",
			));
		}
		// A path this end abandoned or freed takes no more (RFC 10069 section 4)
		if self.paths.get(path).is_some_and(|p| !p.is_open())
			|| R::many_ref(self).is_some_and(|conn| conn.is_retired(R::id(path)))
		{
			return Ok(false);
		}
		if self
			.cids
			.get(path)
			.and_then(|cids| cids.remote.as_ref())
			.is_some_and(|queue| queue.active().is_empty())
		{
			return Err(TransportError::PROTOCOL_VIOLATION(
				"NEW_CONNECTION_ID when CIDs aren't in use",
			));
		}
		// The peer may issue CIDs for any path ID this end allows, past those this end issued for;
		// the one-path route's only path always has them
		if !self.cids.contains(path)
			&& let Some(conn) = R::many(self)
		{
			conn.add_cids(R::id(path));
		}
		let cids = &mut self.cids[path];

		let Some(queue) = &mut cids.remote else {
			cids.remote = Some(CidQueue::new_path(&frame));
			let reset_token = frame.reset_token;
			self.set_reset_token(path, reset_token);
			// A path that waited for it may send now
			self.streams.waits.wake_transmit();
			return Ok(true);
		};
		let inserted = queue
			.insert(frame)
			.map_err(|_| TransportError::CONNECTION_ID_LIMIT_ERROR(""))?;
		match inserted {
			Inserted::Queued => {}
			Inserted::Advanced { retired, reset_token } => {
				self.spaces[SpaceId::Data].pending.retire_cids(R::id(path), retired)?;
				self.set_reset_token(path, reset_token);
			}
			Inserted::Stale => {
				trace!("discarding already-retired");
				// RETIRE_CONNECTION_ID might not have been previously sent if e.g. a
				// range of connection IDs larger than the active connection ID limit
				// was retired all at once via retire_prior_to.
				self.spaces[SpaceId::Data]
					.pending
					.retire_cids(R::id(path), frame.sequence..frame.sequence.saturating_add(1))?;
				return Ok(false);
			}
		};

		// A server still on the client's initial CID switches at once, to enable
		// client-side stateless resets, but only to sequence 1: jumping to a later
		// one would retire the CIDs before it, still in flight, without using them.
		if path == R::ZERO
			&& self.side.is_server()
			&& let queue = self.cids[R::ZERO].remote_mut()
			&& queue.active_seq() == 0
			&& let Some((reset_token, retired)) = queue.next_in_order()
		{
			self.spaces[SpaceId::Data]
				.pending
				.retire_cids
				.extend(retired.map(|seq| (PathId::ZERO, seq)));
			self.set_reset_token(R::ZERO, reset_token);
		}
		Ok(true)
	}

	/// Handle a RETIRE_CONNECTION_ID, or a PATH_RETIRE_CONNECTION_ID, of `path`
	pub(super) fn received_retire_cid(
		&mut self,
		now: Instant,
		path: R::Path,
		sequence: u64,
	) -> Result<(), TransportError> {
		// A freed path's CIDs are gone already
		let Some(cids) = self.cids.get_mut(path) else {
			return Ok(());
		};
		let allow_more_cids = cids
			.local
			.on_cid_retirement(sequence, self.peer_params.issue_cids_limit())?
			// An abandoned path needs no replacement
			&& self.paths.get(path).is_none_or(Path::is_open);
		self.endpoint_events
			.push_back(crate::shared::EndpointEventInner::RetireConnectionId(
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
}

impl Conn<Many> {
	/// Handle the peer's PATH_ABANDON of `path` with `code`
	///
	/// Fails, closing the connection, when it abandons the last open path (RFC 10069 section 3.4),
	/// which then still carries the CONNECTION_CLOSE.
	pub(super) fn received_path_abandon(
		&mut self,
		now: Instant,
		path: PathId,
		code: VarInt,
	) -> Result<(), TransportError> {
		if self.paths.get(path).is_some_and(Path::is_open) && self.last_open(path) {
			return Err(TransportError::NO_VIABLE_PATH("peer abandoned the last path"));
		}
		match self.paths.get_mut(path) {
			Some(p) => match &mut p.route.lifecycle {
				// Answered with a PATH_ABANDON of our own (RFC 10069 section 3.4)
				Lifecycle::Open => self.abandon(now, path, Reason::Remote(code), TransportErrorCode::NO_ERROR),
				Lifecycle::Abandoned { answered, waited, .. } => {
					*answered = true;
					// A path whose late packets had their time already waited only for this. It is
					// freed once this packet is handled, which may still be one of its own.
					if *waited {
						p.route.discard = Some(now);
					}
				}
			},
			// The peer gave up a path ID before either end used it, which spends it. Its credit
			// returns once the peer acknowledges the reply.
			None if self.route.multipath.as_ref().is_some_and(|mp| !mp.is_retired(path)) => {
				debug!(%path, "peer abandoned an unused path");
				self.route
					.pending
					.abandon(path, VarInt::from(TransportErrorCode::NO_ERROR));
				self.retire_path_id(path);
				if let Some(mp) = &mut self.route.multipath {
					mp.unanswered.insert_one(u64::from(path.0));
				}
			}
			// Late, for a path already freed
			None => {}
		}
		Ok(())
	}

	/// Handle the peer's PATH_STATUS_AVAILABLE or PATH_STATUS_BACKUP for `path`, ignoring one
	/// older than the last (RFC 10069 section 4.3)
	pub(super) fn received_path_status(&mut self, path: PathId, sequence: VarInt, status: Status) {
		// Only a path ID with connection IDs, so the path limit bounds what this holds
		if !self.cids.contains(path) {
			return;
		}
		if self
			.route
			.remote_status
			.get(&path)
			.is_some_and(|&(last, _)| sequence <= last)
		{
			return;
		}
		trace!(%path, ?status, "peer set path status");
		self.route.remote_status.insert(path, (sequence, status));
	}

	/// Handle the peer's MAX_PATH_ID
	pub(super) fn received_max_path_id(&mut self, now: Instant, max: VarInt) -> Result<(), TransportError> {
		let initial = self.peer_params.initial_max_path_id.expect("negotiated");
		// RFC 10069 section 4.6
		let Some(max) = PathId::from_varint(max).filter(|&max| max >= initial) else {
			return Err(TransportError::PROTOCOL_VIOLATION("invalid MAX_PATH_ID"));
		};
		let mp = self.route.multipath.as_mut().expect("negotiated");
		if max > mp.remote_max {
			mp.remote_max = max;
			self.issue_path_cids(now);
		}
		Ok(())
	}

	/// Handle the peer's PATH_CIDS_BLOCKED for `path`, which asks for nothing (RFC 10069
	/// section 4.7)
	pub(super) fn received_path_cids_blocked(&mut self, path: PathId, next: VarInt) -> Result<(), TransportError> {
		let Some(cids) = self.cids.get(path) else {
			return Ok(());
		};
		if next.into_inner() > cids.local.issued() {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"PATH_CIDS_BLOCKED past the CIDs issued",
			));
		}
		debug!(%path, %next, "peer is blocked on connection IDs");
		Ok(())
	}

	/// Write the multipath frames due into packet `pn` on `path`, returning whether it carries any
	///
	/// What it carries is kept with the path until the packet is acknowledged or lost, apart from
	/// the [`SentFrames`] every route's packets keep.
	pub(super) fn populate_multipath(
		frames: Frames<'_>,
		path: PathId,
		pn: u64,
		buf: &mut Vec<u8>,
		max_size: usize,
	) -> bool {
		let Frames {
			pending,
			multipath: mp,
			paths,
			cids,
			stats,
		} = frames;
		let mut sent = PathFrames::default();

		// PATH_ABANDON, until the path is freed
		while buf.len() + frame::PathAbandon::SIZE_BOUND < max_size {
			let Some((path, error_code)) = pending.abandon.pop() else {
				break;
			};
			if !paths.contains(path) && !mp.is_retired(path) {
				continue;
			}
			trace!(%path, %error_code, "PATH_ABANDON");
			frame::PathAbandon {
				path: path.into(),
				error_code,
			}
			.encode(buf);
			sent.abandon.push((path, error_code));
			stats.path_abandon += 1;
		}

		// PATH_STATUS_AVAILABLE and PATH_STATUS_BACKUP, each path's latest
		while buf.len() + frame::PathStatus::SIZE_BOUND < max_size {
			let Some(path) = pending.status.pop() else {
				break;
			};
			let Some(p) = paths.get(path).filter(|p| p.is_open()) else {
				continue;
			};
			let (status, sequence) = p.route.status;
			trace!(%path, ?status, sequence, "PATH_STATUS");
			frame::PathStatus {
				path: path.into(),
				sequence: VarInt::from_u64(sequence).expect("one per status change"),
				status,
			}
			.encode(buf);
			sent.status.push(path);
			stats.path_status += 1;
		}

		// MAX_PATH_ID, with the current limit
		if pending.max_path_id && buf.len() + frame::PATH_LIMIT_SIZE_BOUND < max_size {
			pending.max_path_id = false;
			trace!(max = %mp.local_max, "MAX_PATH_ID");
			frame::encode_path_limit(frame::FrameType::MAX_PATH_ID, mp.local_max.into(), buf);
			sent.max_path_id = true;
			stats.max_path_id += 1;
		}

		// PATHS_BLOCKED, while the peer's limit still binds
		if pending.paths_blocked && buf.len() + frame::PATH_LIMIT_SIZE_BOUND < max_size {
			pending.paths_blocked = false;
			trace!(max = %mp.remote_max, "PATHS_BLOCKED");
			frame::encode_path_limit(frame::FrameType::PATHS_BLOCKED, mp.remote_max.into(), buf);
			sent.paths_blocked = true;
			stats.paths_blocked += 1;
		}

		// PATH_CIDS_BLOCKED, while the path still has none of the peer's CIDs
		while buf.len() + frame::PATH_LIMIT_SIZE_BOUND < max_size {
			let Some(path) = pending.cids_blocked.pop() else {
				break;
			};
			if cids.get(path).is_none_or(|cids| cids.remote.is_some()) {
				continue;
			}
			trace!(%path, "PATH_CIDS_BLOCKED");
			frame::encode_path_cids_blocked(path.into(), VarInt(0), buf);
			sent.cids_blocked.push(path);
			stats.path_cids_blocked += 1;
		}

		if sent.is_empty() {
			return false;
		}
		paths[path].route.sent.insert(pn, sent);
		true
	}

	/// Start the extension, which both ends negotiated, as the handshake completes
	///
	/// A connection moves to this route at that point, as does one built on it, so either sends the
	/// same from here on.
	pub(super) fn start_multipath(&mut self, now: Instant) {
		let (Some(paths), Some(remote_max)) = (self.config.max_paths, self.peer_params.initial_max_path_id) else {
			return;
		};
		// Path 0 is still the 4-tuple the handshake reached, and holds this end's own CIDs
		let handshake_remote = self.paths[PathId::ZERO].data.remote;
		let cid_lifetime = self.cids[PathId::ZERO].local.lifetime();
		self.route.multipath = Some(Multipath::new(paths, remote_max, handshake_remote, cid_lifetime));
		self.reset_path_idle(now, PathId::ZERO);
		self.issue_path_cids(now);
	}
}

/// What [`Conn::populate_multipath`] reads and writes, lent apart from the rest of the connection
pub(super) struct Frames<'a> {
	pub(super) pending: &'a mut PathFrames,
	pub(super) multipath: &'a Multipath,
	pub(super) paths: &'a mut PathMap<Path<Many>>,
	pub(super) cids: &'a PathMap<Cids>,
	pub(super) stats: &'a mut FrameStats,
}

impl Conn<One> {
	/// This connection on the many-path route, which it takes as the handshake completes having
	/// negotiated multipath
	///
	/// Path 0 keeps everything it had, its handshake spaces boxed apart as the many-path route
	/// keeps them, and the extension starts at once ([`Conn::start_multipath`]).
	pub(super) fn into_many(self, now: Instant) -> Conn<Many> {
		let Conn {
			route: super::route::OneState { local_ip },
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
			liveness,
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
			timers: path_timers,
			packet_number_filter,
			responses,
			pto_count,
			heard_since_sent,
			probe_when_heard,
			next_bundled_ack_time,
			receiving_ecn,
			app_limited,
			congestion_wait,
			spin,
			keep_alive_probe,
			keep_alive_probes_sent,
			stats: path_stats,
			route: (),
		} = path;
		let path = Path {
			data,
			prev,
			spaces: Spaces::from_one(numbers),
			timers: path_timers,
			packet_number_filter,
			responses,
			pto_count,
			heard_since_sent,
			probe_when_heard,
			next_bundled_ack_time,
			receiving_ecn,
			app_limited,
			congestion_wait,
			spin,
			keep_alive_probe,
			keep_alive_probes_sent,
			stats: path_stats,
			route: ManyPath {
				local_ip,
				..ManyPath::new(heard)
			},
		};
		// The keys' end packet came on path 0, the only one there was
		let prev_crypto = prev_crypto.map(|prev| super::packet_crypto::PrevCrypto {
			crypto: prev.crypto,
			end_packet: prev.end_packet.map(|(_, pn, at)| (PathId::ZERO, pn, at)),
			update_unacked: prev.update_unacked,
		});
		let mut conn = Conn {
			route: ManyState::new(),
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
			liveness,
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
		conn.start_multipath(now);
		conn
	}
}
