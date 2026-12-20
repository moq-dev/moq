//! Multipath ([RFC 10069]): opening, validating, and abandoning a connection's paths, on the
//! many-path route, [`Many`], which a connection takes once both ends negotiated the extension and
//! the handshake completed
//!
//! Its state ([`ManyState`], [`ManyPath`]) and logic exist on no other route, so a connection that
//! did not negotiate pays nothing for it. Each path keeps its own packet numbers, loss recovery,
//! congestion controller, MTU discovery, idle timeout, and connection IDs ([`Path`]). One path at
//! a time carries the connection's data, the best its ranking finds ([`Conn::rank_paths`]); the
//! others send only what is theirs: acknowledgements, probes, challenges, and responses.
//!
//! What a peer can make this end hold scales with the local path limit alone. The peer may use
//! only the path IDs this end allows, and this end allows one more only as it frees a path and
//! hears the peer acknowledge its PATH_ABANDON, so paths, the path IDs given up, their connection
//! IDs, queued retirements, and per-path recovery state stay within the limit, whatever the peer
//! sends.
//!
//! [RFC 10069]: https://www.rfc-editor.org/rfc/rfc10069

use std::{
	cmp,
	collections::{BTreeMap, VecDeque},
	mem,
	net::{IpAddr, SocketAddr},
	num::NonZeroU8,
	task::Poll,
};

use kio::WaiterList;
use rand::RngExt;
use tracing::{debug, trace};

use super::{
	Challenge, Close, Conn, Error, Path, PathData, PathStats, PathTimer, Timer, bandwidth_probe,
	cid_state::{CidState, Cids},
	paths::{PathMap, PathState},
	route::{Many, One, OnePath, OneState, Route},
	spaces::{PacketNumberFilter, PathFrames, Retransmits, Spaces},
	streams::StreamsState,
};
use crate::{
	Duration, Instant, TransportError, TransportErrorCode, VarInt, frame,
	packet::{PartialDecode, SpaceId},
	path::{self, Id as PathId, Local, Reason, State, Status},
	shared::{DatagramConnectionEvent, EndpointEventInner},
};

/// What a connection on the many-path route keeps beyond what every connection does
#[derive(Debug)]
pub(crate) struct ManyState {
	/// The path carrying data: the current one while it stays open
	pub(super) data_path: PathId,
	/// The extension, from authenticated handshake completion on: a connection moves to this route
	/// only then, and one built on it runs without until then
	pub(super) multipath: Option<Multipath>,
	/// The multipath frames due, all in 1-RTT packets on the data path
	pub(super) pending: Pending,
	/// Who waits for a path event, which [`Conn::report`], freeing a path, and losing the
	/// connection wake
	pub(super) path_waiters: WaiterList,
	/// How many abandoned paths are held, waiting to be freed, whose acknowledgements the data path
	/// sends: while none is, a packet asks nothing about them
	pub(super) abandoned: u8,
	/// How the peer wants each path ID used, with the sequence number of its PATH_STATUS that said
	/// so, which may come before the path opens (RFC 10069 section 3.3): only IDs at or below the
	/// limit this end allows and not yet retired, so the path limit bounds it
	pub(super) remote_status: Vec<(PathId, VarInt, Status)>,
	/// The RFC 10069 frames without an RFC 9000 form sent and received, which every other frame
	/// counts in [`FrameStats`](super::FrameStats)
	pub(super) frame_tx: PathFrameStats,
	pub(super) frame_rx: PathFrameStats,
	/// Whether a path besides the data path may owe frames of its own ([`Path::owes_own_frames`]):
	/// set by whatever can leave one owing them (a datagram or a timer on it, a new path, data
	/// moving, the handshake's confirmation) and cleared once a transmit finds none does, so while
	/// it is clear a transmit passes over the others, as it does an idle backup
	pub(super) others_owe: bool,
}

impl Default for ManyState {
	fn default() -> Self {
		Self {
			data_path: PathId::ZERO,
			multipath: None,
			pending: Pending::default(),
			path_waiters: WaiterList::new(),
			abandoned: 0,
			remote_status: Vec::new(),
			frame_tx: PathFrameStats::default(),
			frame_rx: PathFrameStats::default(),
			others_owe: false,
		}
	}
}

/// How many of each RFC 10069 frame without an RFC 9000 form one direction carried
///
/// Kept by the many-path route alone, so a connection on one path holds none of them; the public
/// path API adds them to [`FrameStats`](super::FrameStats)
/// (`quest/0.23/quic-multipath/path-api.md`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
	not(any(test, feature = "_fuzz")),
	allow(dead_code, reason = "read only by tests until the public path API lands")
)]
pub(crate) struct PathFrameStats {
	pub(crate) path_abandon: u64,
	pub(crate) path_status: u64,
	pub(crate) max_path_id: u64,
	pub(crate) paths_blocked: u64,
	pub(crate) path_cids_blocked: u64,
}

impl PathFrameStats {
	/// Count `frame` if it is one of the five counted here, as a closed connection that
	/// processes nothing it receives still does
	pub(super) fn record(&mut self, frame: &frame::Frame) {
		let count = match frame {
			frame::Frame::PathAbandon(_) => &mut self.path_abandon,
			frame::Frame::PathStatus(_) => &mut self.path_status,
			frame::Frame::MaxPathId(_) => &mut self.max_path_id,
			frame::Frame::PathsBlocked(_) => &mut self.paths_blocked,
			frame::Frame::PathCidsBlocked { .. } => &mut self.path_cids_blocked,
			_ => return,
		};
		*count += 1;
	}
}

/// The multipath frames due, with whether any is, which every packet the data path plans asks
///
/// Changed only through [`Self::update`], which keeps `due` in step, so that ask costs one load.
#[derive(Debug, Default)]
pub(super) struct Pending {
	frames: PathFrames,
	due: bool,
}

impl Pending {
	/// Whether any frame is due
	#[inline(always)]
	pub(super) fn due(&self) -> bool {
		self.due
	}

	/// Change the frames due with `f`
	pub(super) fn update<T>(&mut self, f: impl FnOnce(&mut PathFrames) -> T) -> T {
		let result = f(&mut self.frames);
		self.due = !self.frames.is_empty();
		result
	}
}

/// The stage of a path's life, which RFC 10069 section 3 leaves to each end, with the timer that
/// stage runs
///
/// Whether an open path's address validated is its 4-tuple's, which migration on either route
/// keeps in [`PathData`], so [`Path::state`] reads it there rather than keeping a second copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lifecycle {
	/// It may carry packets, once its address validates
	Open { idle: Idle },
	/// One end sent PATH_ABANDON, so nothing more is sent on it; it stays only to acknowledge the
	/// peer's late packets, and is freed three probe timeouts after the peer's PATH_ABANDON arrived
	/// (RFC 10069 section 3.4)
	Abandoned { reason: Reason, closing: Closing },
}

/// An open path's idle timer, after which it is abandoned
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Idle {
	/// Not running: no idle timeout was negotiated, the extension has not started, or the
	/// connection closed
	Off,
	/// Abandon it then, unless the peer is heard on it first
	At(Instant),
	/// It ran out while no other path was live to take over, so it is abandoned once one is
	Expired,
}

/// How far an abandoned path is from being freed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Closing {
	/// This end's PATH_ABANDON went out and the peer's has not arrived, so the peer may still send
	/// on it: its connection IDs stay routed, so a late packet draws no stateless reset, and it
	/// keeps its path ID, so the path limit bounds what such paths hold
	Waiting,
	/// The peer's PATH_ABANDON arrived, so the path is freed then, once the peer's packets still
	/// in flight had three probe timeouts to arrive
	Draining(Instant),
	/// Never: the connection closed
	Stopped,
}

/// Whether a path still answers, since the peer last acknowledged anything new on it
///
/// An answering path keeps when the first ack-eliciting 1-RTT packet since then left, which a
/// probe timeout deciding whether it went silent counts from while another path could take over:
/// each packet sent after would otherwise push that timeout back, so a path that keeps sending, if
/// only keep-alive PINGs, would never fail over. A path that answers resets it often, so its
/// timeout counts from nearer its latest packet, as RFC 9002's does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answering {
	/// No 1-RTT probe timeout of its fired since
	Live(Option<Instant>),
	/// Its first probe timeout since was not silence: the peer was heard on it once an ACK of the
	/// packet that timeout counts from was due, or an MTU probe was all it had in flight that
	/// elicits an ACK. The second, counted from the probes the first sent, decides.
	Probing(Option<Instant>),
	/// A probe timeout found it silent, until the peer acknowledges something new on it; later
	/// ones count from its latest packet, as RFC 9002's do
	Silent,
}

impl Answering {
	/// When the oldest packet the peer has not answered left, while it answers
	#[inline]
	fn since_mut(&mut self) -> Option<&mut Option<Instant>> {
		match self {
			Self::Live(since) | Self::Probing(since) => Some(since),
			Self::Silent => None,
		}
	}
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
	pub(super) local_ip: Option<IpAddr>,
	/// When the latest authenticated packet arrived on it
	pub(super) heard: Instant,
	/// Whether its state changed since [`Conn::poll_path_event`] last reported it
	pub(super) unreported: bool,
	/// The first packet number it received in the current key phase, while the previous phase's
	/// keys are kept
	pub(super) phase_start: Option<u64>,
	/// The multipath frames its Data-space packets in flight carry, by packet number, which go
	/// again if the packet is lost
	pub(super) sent: BTreeMap<u64, PathFrames>,
	/// When its pacer releases what it held back, its own so no other path's send moves it
	pub(super) pacing: Option<Instant>,
	/// How this end wants it used, with the sequence number of the PATH_STATUS that last said so,
	/// 0 before any did: each change takes the next (RFC 10069 section 3.3)
	pub(super) status: (Status, u64),
	/// Whether it still answers; see [`Answering`]
	pub(super) answering: Answering,
	/// The packet number below which what it held in flight already went again elsewhere, so
	/// data leaving it again, as a peer flipping its status can make it, resends only what is new
	pub(super) resent_below: u64,
	/// Whether the peer is known to have validated it too; see [`PeerValidation`]
	pub(super) peer: PeerValidation,
}

/// Whether the peer is known to have validated a path, so it may take over from one this end
/// abandons
///
/// A later packet's acknowledgement is no such proof, as the peer still validates a path whose
/// PATH_RESPONSE was lost; were the path it leaves abandoned meanwhile, a lost challenge would
/// leave the peer no path and close the connection with `NO_VIABLE_PATH`. A path abandoned because
/// validation failed never sends a PATH_ACK, so it cannot falsely become validated here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PeerValidation {
	/// Not yet: the 1-RTT packets that carried a PATH_RESPONSE on it, in order, any of which the
	/// peer acknowledging shows it heard this end answer its challenge. Each is kept while its
	/// path's sent or loss history still holds it, so they number no more than those do.
	Pending(Vec<u64>),
	/// By the handshake, for path 0, or once the peer acknowledged a PATH_RESPONSE sent on it
	Validated,
}

impl PathState for ManyPath {
	#[inline]
	fn new(now: Instant) -> Self {
		Self {
			lifecycle: Lifecycle::Open { idle: Idle::Off },
			local: None,
			local_ip: None,
			heard: now,
			unreported: false,
			phase_start: None,
			sent: BTreeMap::new(),
			pacing: None,
			status: (Status::Available, 0),
			answering: Answering::Live(None),
			resent_below: 0,
			peer: PeerValidation::Pending(Default::default()),
		}
	}

	#[inline]
	fn is_open(&self) -> bool {
		matches!(self.lifecycle, Lifecycle::Open { .. })
	}

	#[inline]
	fn on_heard(&mut self, now: Instant) {
		self.heard = self.heard.max(now);
	}

	#[inline]
	fn heard(&self, _: Instant) -> Instant {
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
	fn on_sent(&mut self, now: Instant) {
		if let Some(since) = self.answering.since_mut() {
			since.get_or_insert(now);
		}
	}

	#[inline]
	fn on_acked(&mut self) -> bool {
		mem::replace(&mut self.answering, Answering::Live(None)) == Answering::Silent
	}

	#[inline]
	fn on_moved(&mut self) {
		if let Some(since) = self.answering.since_mut() {
			*since = None;
		}
	}

	#[inline]
	fn on_response_sent(&mut self, pn: u64) {
		// A packet may carry several
		if let PeerValidation::Pending(sent) = &mut self.peer
			&& sent.last() != Some(&pn)
		{
			sent.push(pn);
		}
	}

	#[inline]
	fn unacked_since(&self) -> Option<Instant> {
		match self.answering {
			Answering::Live(since) | Answering::Probing(since) => since,
			Answering::Silent => None,
		}
	}

	#[inline]
	fn next_timeout(&self) -> Option<Instant> {
		let lifecycle = match self.lifecycle {
			Lifecycle::Open { idle: Idle::At(at) } => Some(at),
			Lifecycle::Abandoned {
				closing: Closing::Draining(at),
				..
			} => Some(at),
			_ => None,
		};
		match (lifecycle, self.pacing) {
			(Some(a), Some(b)) => Some(a.min(b)),
			(a, b) => a.or(b),
		}
	}

	#[cfg(test)]
	fn pacing(&self) -> Option<Instant> {
		self.pacing
	}

	fn stop_timers(&mut self) {
		self.pacing = None;
		match &mut self.lifecycle {
			Lifecycle::Open { idle } => *idle = Idle::Off,
			Lifecycle::Abandoned { closing, .. } => *closing = Closing::Stopped,
		}
	}
}

impl Path<Many> {
	/// Whether this path keeps no acknowledgement state after validation failed.
	#[inline]
	fn skips_abandoned_acks(&self) -> bool {
		matches!(
			self.route.lifecycle,
			Lifecycle::Abandoned {
				reason: Reason::ValidationFailed,
				..
			}
		)
	}

	/// Whether it answers: no probe timeout of its was silence since the peer last acknowledged a
	/// packet on it, which a path with nothing in flight never has. A first one the peer was heard
	/// through, or that only an MTU probe was out for, is excused, so data it carries fails over one
	/// probe timeout after it goes silent both ways, and two after only the way out does.
	#[inline]
	pub(super) fn is_answering(&self) -> bool {
		self.route.answering != Answering::Silent
	}

	/// Where it stands, as [`Conn::path_state`] reports it
	pub(super) fn state(&self) -> State {
		match self.route.lifecycle {
			Lifecycle::Abandoned { reason, .. } => State::Abandoned(reason),
			Lifecycle::Open { .. } if self.data.validated && self.data.challenge.is_none() => State::Live,
			Lifecycle::Open { .. } => State::Validating,
		}
	}

	/// Queue again what it holds in flight that no earlier call queued, to go on whichever path
	/// carries data next
	fn resend_in_flight(&mut self, pending: &mut Retransmits, streams: &mut StreamsState) {
		let numbers = &mut self.spaces.data;
		let from = mem::replace(&mut self.route.resent_below, numbers.next_packet_number);
		numbers.resend_in_flight(from, pending, streams);
	}
}

/// The multipath extension, once both ends negotiated it
#[derive(Debug)]
pub(crate) struct Multipath {
	/// The most paths this end keeps at once
	paths: NonZeroU8,
	/// The largest path ID this end lets the peer use, raised as paths are freed
	local_max: PathId,
	/// The largest path ID the peer lets this end use
	remote_max: PathId,
	/// The path IDs at or below `local_max` not yet spent for good, in order: held by a path, open
	/// or abandoned, or unused. Every other ID at or below `local_max` is retired, freed or given up
	/// before use, so no path may take it again. One ID joins as each spent one's credit returns,
	/// so there are never more than `paths`, however many IDs the peer spends.
	unspent: Vec<PathId>,
	/// The path IDs this end sent PATH_ABANDON for that the peer has not acknowledged, which this
	/// end sends until it does: an ID's credit returns only then, and once its path is freed, so a
	/// peer that ignores the replies cannot spend IDs faster than it hears them. No more than
	/// `paths` of them, as their IDs are not credited back.
	unanswered: Vec<PathId>,
	/// The largest path ID connection IDs were issued for, so that issuing resumes above it
	cids_through: PathId,
	/// Paths freed before [`Conn::poll_path_event`] reported them abandoned, oldest first, at most
	/// `paths` of them
	freed: VecDeque<(PathId, Reason)>,
	/// The counters of the paths freed, which [`Conn::stats`] still sums
	pub(super) freed_stats: PathStats,
	/// The address the handshake reached, which a server's `disable_active_migration` keeps new
	/// paths from
	#[cfg_attr(
		not(any(test, feature = "_fuzz")),
		allow(dead_code, reason = "crate-private until the public path API lands")
	)]
	handshake_remote: SocketAddr,
	/// How long each connection ID this end issues lives
	cid_lifetime: Option<Duration>,
}

impl Multipath {
	fn new(paths: NonZeroU8, remote_max: PathId, handshake_remote: SocketAddr, cid_lifetime: Option<Duration>) -> Self {
		Self {
			paths,
			// A path is one more than the largest ID, starting from 0
			local_max: PathId(u32::from(paths.get()) - 1),
			remote_max,
			unspent: (0..u32::from(paths.get())).map(PathId).collect(),
			unanswered: Vec::new(),
			cids_through: PathId::ZERO,
			freed: VecDeque::new(),
			freed_stats: PathStats::default(),
			handshake_remote,
			cid_lifetime,
		}
	}

	fn is_retired(&self, id: PathId) -> bool {
		id <= self.local_max && self.unspent.binary_search(&id).is_err()
	}

	/// Spend path ID `id` for good
	fn retire(&mut self, id: PathId) {
		self.unspent.retain(|&unspent| unspent != id);
	}

	/// Whether the peer has yet to acknowledge this end's PATH_ABANDON of `id`
	fn awaits_reply(&self, id: PathId) -> bool {
		self.unanswered.contains(&id)
	}

	/// The largest path ID both ends allow
	fn common_max(&self) -> PathId {
		self.local_max.min(self.remote_max)
	}

	/// The path IDs from `from` through `through` that are not retired, in order
	///
	/// Walking them costs what the unspent IDs number, bounded by the path limit, not the IDs ever
	/// spent, which a peer abandoning unused path IDs could run up.
	fn unretired(&self, from: u32, through: PathId) -> impl Iterator<Item = PathId> + '_ {
		self.unspent
			.iter()
			.copied()
			.filter(move |&id| id.0 >= from && id <= through)
	}
}

/// What only a test, the simulator, or the fuzz target asks a connection until the public path
/// API lands (`quest/0.23/quic-multipath/path-api.md`)
#[cfg_attr(
	not(any(test, feature = "_fuzz")),
	allow(dead_code, reason = "crate-private until the public path API lands")
)]
impl Conn<Many> {
	/// Open a path from `open.local` to `open.remote`, which carries data once failover ranks it
	///
	/// Only a client opens paths, once the handshake completed having negotiated multipath. The
	/// path takes the lowest path ID both ends allow and neither used; it waits, sending nothing,
	/// until the peer issues a connection ID for it and the handshake is confirmed.
	/// [`Self::poll_path_event`] reports it live once its address validates, or abandoned if that
	/// fails.
	pub(crate) fn open_path(&mut self, now: Instant, open: path::Open) -> Result<PathId, path::Error> {
		if self.state.is_closed() {
			return Err(path::Error::ConnectionLost);
		}
		if self.side.is_server() {
			return Err(path::Error::NotClient);
		}
		// Once the handshake completed (RFC 10069 section 3); the path sends nothing until it is
		// also confirmed, so path 0 alone carries the handshake's packets
		let Some(mp) = self.route.multipath.as_ref().filter(|_| self.state.is_established()) else {
			return Err(path::Error::NotNegotiated);
		};
		// RFC 10069 section 2.2: no new path to the address the handshake reached, which a
		// dual-stack socket may report IPv4-mapped, so compared canonically as migration does
		let canonical = |addr: SocketAddr| (addr.ip().to_canonical(), addr.port());
		if self.peer_params.disable_active_migration && canonical(open.remote) == canonical(mp.handshake_remote) {
			return Err(path::Error::Forbidden);
		}
		// The lowest unused path ID (section 3.2.1): one held by no path, open or abandoned
		let Some(id) = mp
			.unretired(1, mp.common_max())
			.find(|&id| self.paths.get(id).is_none())
		else {
			if mp.remote_max <= mp.local_max {
				self.route.pending.update(|pending| pending.paths_blocked = true);
				self.streams.waits.wake_transmit();
			}
			return Err(path::Error::Limit);
		};

		let mut data = self.new_path_data(now, open.remote);
		// A client's address needs no validating, so no amplification limit binds it; the
		// challenge validates the server's (section 3.1)
		data.validated = true;
		data.challenge = Some(Challenge::new(self.rng.random()));
		let mut path = self.new_path(now, data);
		path.route.local = Some(open.local);
		// A backup says so from the start: an available path is what the peer assumes of one
		let backup = open.status == Status::Backup;
		path.route.status = (open.status, u64::from(backup));
		self.insert_path(now, id, path);
		if backup {
			self.route.pending.update(|pending| pending.status(id, 1));
		}
		if self.cids.get(id).is_none_or(|cids| cids.remote.is_none()) {
			trace!(%id, "path waits for the peer's connection ID");
			self.route.pending.update(|pending| pending.cids_blocked(id));
		}
		debug!(%id, remote = %open.remote, "opening path");
		self.streams.waits.wake_transmit();
		Ok(id)
	}

	/// Abandon path `id`, telling the peer, and resend what it had in flight on the others
	///
	/// Errors on a path already abandoned or freed, when no other path can take over as
	/// [`Self::can_leave`] has it, or once the connection is closed; [`Self::close`] ends the
	/// last path instead.
	pub(crate) fn abandon_path(&mut self, now: Instant, id: PathId) -> Result<(), path::Error> {
		if self.state.is_closed() {
			return Err(path::Error::ConnectionLost);
		}
		if !self.paths.get(id).is_some_and(|p| p.is_open()) {
			return Err(path::Error::Unknown);
		}
		if !self.can_leave(id) {
			return Err(path::Error::Last);
		}
		self.abandon(now, id, Reason::Local, TransportErrorCode::APPLICATION_ABANDON_PATH);
		self.streams.waits.wake_transmit();
		Ok(())
	}

	/// Tell the peer how this end wants path `id` used, and rank the paths again: one either end
	/// calls a backup carries data only while no available path answers
	///
	/// Errors on a path already abandoned or freed, before multipath is negotiated, or once the
	/// connection is closed.
	pub(crate) fn set_path_status(&mut self, id: PathId, status: Status) -> Result<(), path::Error> {
		if self.state.is_closed() {
			return Err(path::Error::ConnectionLost);
		}
		if self.route.multipath.is_none() {
			return Err(path::Error::NotNegotiated);
		}
		let p = self
			.paths
			.get_mut(id)
			.filter(|p| p.is_open())
			.ok_or(path::Error::Unknown)?;
		if p.route.status.0 != status {
			let sequence = p.route.status.1 + 1;
			p.route.status = (status, sequence);
			self.route.pending.update(|pending| pending.status(id, sequence));
			self.rank_paths();
			self.streams.waits.wake_transmit();
		}
		Ok(())
	}

	/// Where path `id` stands, or `None` once it is freed
	pub(crate) fn path_state(&self, id: PathId) -> Option<State> {
		Some(self.paths.get(id)?.state())
	}

	/// Every path this end still holds, in ID order
	pub(crate) fn paths(&self) -> impl Iterator<Item = PathId> + '_ {
		self.paths.ids()
	}

	/// [`Conn::poll_path_event`] on the many-path route: a path's latest state, once it changed
	///
	/// A path the peer opens is reported validating, then live; every path is reported once
	/// abandoned. Changes that come between two polls coalesce into the latest, so a path may skip
	/// a state. Fails with why the connection was lost once every change before it is reported.
	fn next_path_event(&mut self, waiter: &kio::Waiter) -> Poll<Result<path::Event, Error>> {
		if let Some((id, reason)) = self.route.multipath.as_mut().and_then(|mp| mp.freed.pop_front()) {
			return Poll::Ready(Ok(path::Event {
				id,
				state: State::Abandoned(reason),
			}));
		}
		let unreported = self.paths.iter_mut().find(|(_, p)| p.route.unreported);
		if let Some((id, p)) = unreported {
			p.route.unreported = false;
			return Poll::Ready(Ok(path::Event { id, state: p.state() }));
		}
		if let Some(err) = self.error() {
			return Poll::Ready(Err(err.clone()));
		}
		waiter.register(&mut self.route.path_waiters);
		Poll::Pending
	}

	/// Path `id`'s own counters, with its own RTT, window, and MTU, or `None` once it is freed
	pub(crate) fn path_stats(&self, id: PathId) -> Option<PathStats> {
		let p = self.paths.get(id)?;
		let mut stats = p.stats;
		stats.set_gauges(&p.data);
		Some(stats)
	}
}

impl Conn<Many> {
	/// Note that `path` changed state, for [`Self::poll_path_event`]
	pub(super) fn report(&mut self, path: PathId) {
		if let Some(p) = self.paths.get_mut(path) {
			p.route.unreported = true;
			self.route.path_waiters.wake();
		}
	}

	/// Rank the paths and move data to the best, returning the path that carries it
	///
	/// The best answers ([`Path::is_answering`]), then is live, then neither end calls it a backup
	/// (RFC 10069 section 3.3); within the best of those tiers the current path stays, and only a
	/// new one is picked by its smoothed RTT, so data moves only when its path falls behind. A path
	/// must be open and hold a connection ID of the peer's to rank. With none that does, data stays
	/// on the current path while it is open, else the lowest open one. Path 0 carries the data until
	/// the handshake is confirmed, as only it may send the handshake's packets
	/// ([`Conn::sends_on`]).
	///
	/// Ranked when what it reads changes, rather than at each transmit: a path opens, is abandoned,
	/// gets the peer's connection ID, validates or migrates, misses its first probe timeout or
	/// answers again, either end changes its status, and the handshake is confirmed.
	pub(super) fn rank_paths(&mut self) -> PathId {
		let current = self.route.data_path;
		if self.spaces[SpaceId::Handshake].crypto.is_some() {
			debug_assert_eq!(current, PathId::ZERO, "data left path 0 before confirmation");
			return current;
		}
		let (paths, cids, statuses) = (&self.paths, &self.cids, &self.route.remote_status);
		let rank = |id: PathId| {
			let p = paths.get(id).filter(|p| p.is_open())?;
			cids.get(id)?.remote.as_ref()?;
			let backup = p.route.status.0 == Status::Backup
				|| statuses
					.iter()
					.any(|&(at, _, status)| at == id && status == Status::Backup);
			Some((!p.is_answering(), p.state() != State::Live, backup))
		};
		let best = paths
			.ids()
			.filter_map(|id| Some((rank(id)?, paths[id].data.rtt.get(), id)))
			.min();
		let chosen = match best {
			Some((tier, _, id)) => match rank(current) == Some(tier) {
				true => current,
				false => id,
			},
			None if paths.get(current).is_some_and(Path::is_open) => current,
			None => paths.ids().find(|&id| paths[id].is_open()).unwrap_or(current),
		};
		if chosen != current {
			// Data leaving a path that stopped answering takes along what the path holds in
			// flight, whether its first probe timeout found nowhere better to go or data came to
			// it after that
			let silent = paths.get(current).is_some_and(|p| p.is_open() && !p.is_answering());
			self.switch_data_path(chosen);
			if silent {
				self.resend_silent(current);
			}
		}
		chosen
	}

	/// `path` missed a 1-RTT probe timeout, which was due at `due`: the first since the peer last
	/// acknowledged a packet on it is silence unless the peer was heard on it after the packet that
	/// timeout counts from should have been acknowledged, a smoothed RTT after it left, as when ACKs
	/// queue behind the peer's data on a bufferbloated link, or an MTU probe, which a link below the
	/// probed size drops, was all it had in flight that elicits an ACK. The second is silence if the
	/// first was not, so a path that fails only the way out goes a timeout later. Silence ranks the
	/// paths without it in front and, once it carries no data, sends what it has in flight again on
	/// the path that does.
	///
	/// Ranking resends what a path that carried the data holds as the data leaves it; this resends
	/// what one that did not carry it holds.
	#[cold]
	#[inline(never)]
	pub(super) fn on_pto(&mut self, path: PathId, due: Instant) {
		let excused = match self.paths[path].route.answering {
			Answering::Live(_) => {
				// The first runs one probe timeout from the packet it counts from. A busy path hears
				// the peer's ACKs of the packets before that one until the moment it is cut, so only
				// what arrives once that packet's own ACK was due shows the peer's packets still get
				// through.
				let acked_by = due
					.saturating_sub(self.pto(path, SpaceId::Data))
					.saturating_add(self.paths[path].data.rtt.get());
				let p = &self.paths[path];
				let heard = p.route.heard >= acked_by;
				let probe = u64::from(p.data.mtud.in_flight_mtu_probe(SpaceId::Data).is_some());
				let excused = heard || p.data.in_flight.ack_eliciting <= probe;
				if excused {
					trace!(%path, heard, "a first probe timeout that is not silence");
				}
				excused
			}
			Answering::Probing(_) => false,
			// Silence ranked already
			Answering::Silent => return,
		};
		let p = &mut self.paths[path];
		if excused {
			// Nor was the path down, so hearing the peer, as the probes' answers or its data,
			// brings no second timeout forward to find it silent. The second counts from the
			// probes this one sends, which later packets do not push back.
			p.probe_when_heard = false;
			p.route.answering = Answering::Probing(None);
			return;
		}
		p.route.answering = Answering::Silent;
		let carried = self.route.data_path == path;
		if self.rank_paths() != path && !carried {
			self.resend_silent(path);
		}
	}

	/// Send what silent `path` holds in flight again, on the path that carries data, but what an
	/// earlier call already did
	///
	/// A silent path's in-flight data waits on loss detection it may never finish, so it goes
	/// again now (RFC 10069 section 5.7), as do its multipath frames; datagrams are never sent
	/// again. Its own probes keep running, so it is heard again once it heals.
	#[cold]
	#[inline(never)]
	fn resend_silent(&mut self, path: PathId) {
		let Some(p) = self.paths.get_mut(path) else {
			return;
		};
		debug!(%path, "resending what a silent path holds in flight");
		p.resend_in_flight(&mut self.spaces.data.pending, &mut self.streams);
		self.resend_path_frames(path);
		self.streams.waits.wake_transmit();
	}

	/// `path` returned to the 4-tuple it left, dropping what went out on the ones it gave up: its
	/// oldest unacknowledged packet is the oldest ack-eliciting one left in flight above the
	/// largest the peer acknowledged, those below it waiting on loss detection
	#[cold]
	#[inline(never)]
	pub(super) fn recount_unacked(&mut self, path: PathId) {
		let p = &mut self.paths[path];
		// A silent path counts its probe timeouts from its latest packet
		let Some(since) = p.route.answering.since_mut() else {
			return;
		};
		let space = &p.spaces[SpaceId::Data];
		let largest = space.largest_acked_packet;
		*since = space
			.sent_packets
			.range(largest.map_or(0, |largest| largest + 1)..)
			.find(|(_, info)| info.ack_eliciting)
			.map(|(_, info)| info.time_sent);
	}

	/// The peer acknowledged only packets `path` forgot, keep-alive probes past those it tracks,
	/// which as any ACK of something new shows the path answers (RFC 9002 §6.2.1)
	#[cold]
	#[inline(never)]
	pub(super) fn on_forgotten_acked(&mut self, now: Instant, path: PathId) {
		let validated = self.peer_completed_address_validation();
		let p = &mut self.paths[path];
		let up = p.route.on_acked();
		if validated {
			p.pto_count = 0;
		}
		if up {
			self.on_path_up(now, path);
		}
	}

	/// Whether `ack`, of 1-RTT packets on `path`, first shows the peer validated it, acknowledging
	/// a PATH_RESPONSE sent on it; it forgets those no history holds any more
	pub(super) fn responses_acked(&mut self, path: PathId, ack: &frame::Ack) -> bool {
		let p = &mut self.paths[path];
		let PeerValidation::Pending(sent) = &mut p.route.peer else {
			return false;
		};
		if sent.is_empty() {
			return false;
		}
		if ack.iter().any(|range| sent.iter().any(|pn| range.contains(pn))) {
			p.route.peer = PeerValidation::Validated;
			return true;
		}
		let space = &p.spaces[SpaceId::Data];
		let oldest = [
			space.sent_packets.range(..).next().map(|(pn, _)| pn),
			space.lost_packets.first().map(|(pn, _)| pn),
		];
		let oldest = oldest.into_iter().flatten().min().unwrap_or(space.next_packet_number);
		sent.retain(|&pn| pn >= oldest);
		false
	}

	/// The peer acknowledged a PATH_RESPONSE this end sent on `path`, so it validated the path too,
	/// which may take over from those that idled out now
	#[cold]
	#[inline(never)]
	pub(super) fn on_response_heard(&mut self, now: Instant, path: PathId) {
		trace!(%path, "peer validated path");
		self.abandon_expired(now);
	}

	/// `path` went live, got the peer's connection ID, or answers again after it went silent: rank
	/// the paths with it, and abandon those that idled out while none could take over, which it
	/// may now
	#[cold]
	#[inline(never)]
	pub(super) fn on_path_up(&mut self, now: Instant, path: PathId) {
		trace!(%path, "path is up");
		self.rank_paths();
		self.abandon_expired(now);
	}

	/// The connection closed, and a packet just arrived on `path`: the close it answers with goes
	/// on that path, which answers, rather than on a data path that may be silent
	#[cold]
	#[inline(never)]
	pub(super) fn close_on(&mut self, path: PathId) {
		if path != self.route.data_path && self.sends_on(path) {
			self.switch_data_path(path);
		}
	}

	/// Carry data on `to`, an open path, from now on
	pub(super) fn switch_data_path(&mut self, to: PathId) {
		debug!(from = %self.route.data_path, to = %to, "moving data to another path");
		self.route.data_path = to;
		self.check_ack_frequency(to);
		// The path data left sends only its own frames now, which it may owe
		self.route.others_owe = true;
		// The new path may carry smaller datagrams than were queued for the old one, and
		// numbers its packets apart from the old one, which the probe counted
		self.datagrams().drop_oversized();
		self.bandwidth_probe.move_path();
		// What waited on the old path may go on the new one now
		self.streams.waits.wake_transmit();
	}

	/// Handle a datagram whose first packet named a connection ID of `path`, other than path 0,
	/// received at `local_ip`, opening the path if the peer may
	pub(super) fn handle_path_datagram(&mut self, path: PathId, datagram: DatagramConnectionEvent) {
		let DatagramConnectionEvent {
			now,
			remote,
			local_ip,
			ref first_decode,
			..
		} = datagram;
		if self.paths.get(path).is_none()
			&& !self.timers.is_expired(Timer::Idle, now)
			&& !self.accept_path(now, path, first_decode, remote, local_ip)
		{
			trace!(%path, "discarding packet on a path not open");
			return;
		}
		let promoted = self.handle_datagram(path, datagram);
		debug_assert!(promoted.is_none(), "the handshake runs on path 0");
	}

	/// Open the path `first`, the first packet of a datagram from `remote`, arrived on, if the
	/// peer may open it: a server's path the client starts with a 1-RTT packet to one of its
	/// connection IDs that decrypts (RFC 10069 section 3.1)
	///
	/// Nothing is kept for a packet that does not, which anyone who saw the connection ID can
	/// send from any address.
	pub(super) fn accept_path(
		&mut self,
		now: Instant,
		id: PathId,
		first: &PartialDecode,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
	) -> bool {
		let Some(mp) = &self.route.multipath else {
			return false;
		};
		// Only once established: a client opens a path only then, and sends on it only once the
		// handshake is confirmed
		if !self.side.is_server()
			|| !self.state.is_established()
			|| id > mp.local_max
			|| mp.is_retired(id)
			|| self.cids.get(id).is_none()
			|| !self.authenticates(id, first)
		{
			return false;
		}
		let mut data = self.new_path_data(now, remote);
		// The client's address is unvalidated, so the amplification limit binds until it is
		data.challenge = Some(Challenge::new(self.rng.random()));
		let mut path = self.new_path(now, data);
		path.route.local_ip = local_ip;
		self.insert_path(now, id, path);
		debug!(%id, %remote, "peer opened path");
		true
	}

	/// Whether `first` is a 1-RTT packet that decrypts as path `id`'s first, which this end holds
	/// nothing for yet; it is decrypted again once the path opens
	///
	/// With the keys `decrypt_packet_body` would pick for a path that carried nothing yet in the
	/// current phase (`packet_crypto::other_phase`), so a path opens exactly on a packet the path
	/// then takes. Each failed open counts toward the integrity limit (RFC 9001 section 6.6), as
	/// one on a held path does. Not through `decrypt_packet_body`, which a second caller would
	/// take out of line from the many-path route's packet handling.
	fn authenticates(&mut self, id: PathId, first: &PartialDecode) -> bool {
		if first.has_long_header() {
			return false;
		}
		let Some(mut packet) = super::packet_crypto::unprotect_header(first.duplicate(), &self.spaces, None)
			.and_then(|result| result.packet)
		else {
			return false;
		};
		let Some(number) = packet.header.number() else {
			return false;
		};
		let number = number.expand(1);
		let opened = match packet.header.key_phase() == self.key_phase {
			true => self.spaces.data.crypto.as_ref().is_some_and(|crypto| {
				crypto
					.packet
					.remote
					.decrypt(id, number, &packet.header_data, &mut packet.payload)
					.is_ok()
			}),
			false => {
				let phase = super::packet_crypto::other_phase(self.prev_crypto.as_ref(), id, number, None);
				self.next_crypto.is_some()
					&& super::packet_crypto::open_other_phase(
						&mut packet,
						id,
						number,
						phase,
						self.prev_crypto.as_ref(),
						self.next_crypto.as_ref(),
					)
					.is_ok()
			}
		};
		if !opened {
			self.authentication_failed();
		}
		opened
	}

	/// A packet failed to open, which counts toward the integrity limit of the keys in use
	/// (RFC 9001 section 6.6), past which the connection ends at once
	#[cold]
	#[inline(never)]
	fn authentication_failed(&mut self) {
		self.authentication_failures += 1;
		let limit = self.spaces[self.highest_space]
			.crypto
			.as_ref()
			.map_or(u64::MAX, |crypto| crypto.packet.local.integrity_limit());
		if self.authentication_failures > limit {
			self.kill(TransportError::AEAD_LIMIT_REACHED("integrity limit violated").into());
		}
	}

	/// A fresh 4-tuple's state toward `remote`, as for a new path
	fn new_path_data(&mut self, now: Instant, remote: SocketAddr) -> PathData {
		self.path_counter = self.path_counter.wrapping_add(1);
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

	/// Add path `id`, whose three probe timeouts start only once it can send
	///
	/// Its ID had one connection ID of this end's while unopened, which [`Self::issue_path_cids`]
	/// asked for, or two while a rotation replaces it; it gets the rest the peer allows now (RFC
	/// 10069 section 3.2.1).
	fn insert_path(&mut self, now: Instant, id: PathId, mut path: Path<Many>) {
		// The peer's ACK_FREQUENCY governs every path, which all follow it alike
		let acks = &self.paths[self.paths.lowest()].spaces[SpaceId::Data].pending_acks;
		path.spaces[SpaceId::Data].pending_acks.follow(acks);
		self.ack_frequency.sync_controller(&mut path.data);
		self.paths.insert(id, path);
		self.start_path(now, id);
		let limit = self.peer_params.issue_cids_limit();
		if let Some(cids) = self.cids.get_mut(id)
			&& let more = cids.local.room(limit)
			&& more > 0
		{
			cids.local.request(more);
			self.endpoint_events
				.push_back(EndpointEventInner::NeedIdentifiers(id, now, more));
		}
		self.register_reset_token(id);
		// It may rank above the data path, as one that cannot send does not rank
		self.rank_paths();
		// Each open path idles out on its own now, from when it was last heard: one whose timer
		// already runs, or ran out, keeps it
		let mut next = Some(self.paths.lowest());
		while let Some(path) = next {
			next = self.paths.after(path);
			let p = &self.paths[path];
			if p.route.lifecycle == (Lifecycle::Open { idle: Idle::Off }) && self.sends_on(path) {
				self.restart_path_idle(p.route.heard, path);
			}
		}
		self.report(id);
	}

	/// Called once at each prerequisite: insertion, handshake confirmation and first peer CID.
	/// Only the last starts the clocks, so waiting consumes none of the validation window.
	pub(super) fn start_path(&mut self, now: Instant, id: PathId) {
		if !self.sends_on(id) {
			return;
		}
		let timeout = self.validation_window(id);
		let path = &mut self.paths[id];
		path.timers.set(PathTimer::PathValidation, now.saturating_add(timeout));
		path.route.heard = now;
		self.route.others_owe = true;
		self.reset_path_idle(now, id);
		self.arm_keep_alive(Some(id));
	}

	/// Abandon `path` for `reason`, sending PATH_ABANDON with `code` on the data path
	///
	/// Nothing more goes out on it: its connection IDs from the peer are dropped at once, and
	/// what it had in flight goes out again on the others, rather than wait on loss detection the
	/// path no longer runs. It stays to acknowledge the peer's late packets until three probe
	/// timeouts after the peer's PATH_ABANDON, then is freed (RFC 10069 section 3.4).
	pub(super) fn abandon(&mut self, now: Instant, path: PathId, reason: Reason, code: TransportErrorCode) {
		if !self.paths.get(path).is_some_and(|p| p.is_open()) {
			return;
		}
		// The peer's late packets on it have three of its own probe timeouts (RFC 10069 section
		// 3.4)
		let drained = now.saturating_add(3 * self.pto(path, SpaceId::Data));
		let p = &mut self.paths[path];
		debug!(%path, ?reason, "abandoning path");
		p.data.challenge = None;
		p.prev = None;
		p.keep_alive_probe = false;
		p.probe_when_heard = false;
		// A capped probe it held kept the timer, which no other path may need
		if !self.paths.fold(false, |held, p| held || p.keep_alive_probe) {
			self.timers.stop(Timer::KeepAliveProbe);
		}
		let p = &mut self.paths[path];
		// It sends nothing more, so its congestion wait ends now
		p.observe_congestion(now, true);
		// Only its acknowledgements still run
		let max_ack_delay = p.timers.get(PathTimer::MaxAckDelay);
		p.stop_timers();
		if reason != Reason::ValidationFailed
			&& let Some(at) = max_ack_delay
		{
			p.timers.set(PathTimer::MaxAckDelay, at);
		}
		// The peer's PATH_ABANDON, when it came first, starts the wait for its late packets now
		self.route.abandoned += 1;
		p.route.lifecycle = Lifecycle::Abandoned {
			reason,
			closing: match reason {
				Reason::Remote(_) => Closing::Draining(drained),
				_ => Closing::Waiting,
			},
		};
		let pending = &mut self.spaces.data.pending;
		p.resend_in_flight(pending, &mut self.streams);
		pending.forget_path(path);
		self.resend_path_frames(path);
		self.route.pending.update(|pending| {
			pending.forget_path(path);
			pending.abandon(path, VarInt::from(code));
		});
		if let Some(mp) = &mut self.route.multipath {
			mp.unanswered.push(path);
		}
		// Its reset token goes with the peer's connection IDs, so a reset the peer sends for it
		// closes nothing (RFC 10069 section 3.4.2)
		if let Some(cids) = self.cids.get_mut(path) {
			cids.remote = None;
		}
		if path == PathId::ZERO {
			self.peer_params.stateless_reset_token = None;
		}
		self.endpoint_events
			.push_back(EndpointEventInner::ForgetResetToken(path));
		// Its own CIDs rotate no more, and the retirement timer may have been armed for them
		self.reset_cid_retirement();
		self.report(path);
		debug_assert!(!self.last_open(path), "the last open path was abandoned");
		self.rank_paths();
	}

	/// Whether every path but `path` is closed, so abandoning it would leave the connection none
	pub(super) fn last_open(&self, path: PathId) -> bool {
		!self.paths.ids().any(|id| id != path && self.paths[id].is_open())
	}

	/// Whether another path can take over from `path` once it is abandoned: one live at both ends,
	/// answering, and holding a connection ID of the peer's
	fn can_leave(&self, path: PathId) -> bool {
		self.paths.ids().any(|id| {
			let p = &self.paths[id];
			id != path
				&& p.state() == State::Live
				&& p.route.peer == PeerValidation::Validated
				&& p.is_answering()
				&& self.cids.get(id).is_some_and(|cids| cids.remote.is_some())
		})
	}

	/// Abandon `path`, which heard nothing for its idle timeout, unless no other path can take
	/// over: then it waits for one to, while the connection's own idle timer decides
	///
	/// Another takes over as [`Self::can_leave`] has it. In a total outage none answers, so each
	/// end keeps every path rather than the one it heard last, which may not be the peer's, and
	/// abandons the rest only once one answers again. Two ends that each hear a different path
	/// answer first may still abandon each other's: the race RFC 10069 leaves to each end, which
	/// closes the connection with `NO_VIABLE_PATH`.
	fn on_path_idle(&mut self, now: Instant, path: PathId) {
		if self.can_leave(path) {
			self.abandon(now, path, Reason::TimedOut, TransportErrorCode::PATH_UNSTABLE_OR_POOR);
		}
	}

	/// Abandon the paths whose idle timeout ran out while no other path could take over, if one now
	/// can
	pub(super) fn abandon_expired(&mut self, now: Instant) {
		let expired = self
			.paths
			.iter_mut()
			.filter(|(_, p)| p.route.lifecycle == Lifecycle::Open { idle: Idle::Expired })
			.map(|(id, _)| id)
			.collect::<tinyvec::TinyVec<[PathId; 4]>>();
		for path in expired {
			self.on_path_idle(now, path);
		}
	}

	/// Free the abandoned `path`, whose late packets have had their time since the peer's
	/// PATH_ABANDON arrived
	///
	/// Whatever it still had in flight is lost (RFC 10069 section 3.4.3); its frames went to the
	/// other paths when it was abandoned. Its path ID's credit returns once the peer has also
	/// acknowledged this end's PATH_ABANDON.
	fn discard_path(&mut self, now: Instant, path: PathId) {
		let Some(p) = self.paths.remove(path) else {
			return;
		};
		trace!(%path, "freeing path");
		let Lifecycle::Abandoned { reason, .. } = p.route.lifecycle else {
			unreachable!("only an abandoned path is freed");
		};
		self.route.abandoned -= 1;
		debug_assert_eq!(
			usize::from(self.route.abandoned),
			self.paths.fold(0, |held, p| held + usize::from(!p.is_open())),
			"abandoned paths miscounted"
		);
		self.ack_frequency.forget_path(path);
		if let Some(mp) = &mut self.route.multipath {
			mp.freed_stats.add_counters(&p.stats);
			if p.route.unreported {
				if mp.freed.len() >= usize::from(mp.paths.get()) {
					mp.freed.pop_front();
				}
				mp.freed.push_back((path, reason));
				self.route.path_waiters.wake();
			}
		}
		self.retire_path_id(path);
		if !self.awaits_reply(path) {
			self.raise_path_limit(now);
		}
		// A lone path has no other to give way to, so its own idle timer stops, leaving the
		// connection's (`Self::reset_path_idle`)
		let lone = self.paths.lowest();
		if self.paths.len() == 1
			&& let Lifecycle::Open { idle } = &mut self.paths[lone].route.lifecycle
		{
			*idle = Idle::Off;
		}
	}

	/// Whether the peer has yet to acknowledge this end's PATH_ABANDON of `path`
	fn awaits_reply(&self, path: PathId) -> bool {
		self.route.multipath.as_ref().is_some_and(|mp| mp.awaits_reply(path))
	}

	/// Spend path ID `path` for good, with its connection IDs
	fn retire_path_id(&mut self, path: PathId) {
		self.cids.remove(path);
		self.route.remote_status.retain(|&(id, ..)| id != path);
		self.spaces.data.pending.forget_path(path);
		self.route.pending.update(|pending| pending.forget_path(path));
		self.endpoint_events.push_back(EndpointEventInner::RetirePath(path));
		if let Some(mp) = &mut self.route.multipath {
			mp.retire(path);
		}
		// The CID retirement timer may have been armed for this path's
		self.reset_cid_retirement();
	}

	/// Let the peer use one more path ID, in place of one retired
	fn raise_path_limit(&mut self, now: Instant) {
		let Some(mp) = &mut self.route.multipath else {
			return;
		};
		if let Some(max) = mp.local_max.next() {
			mp.local_max = max;
			mp.unspent.push(max);
			self.route.pending.update(|pending| pending.max_path_id = true);
		}
		self.issue_path_cids(now);
	}

	/// The peer acknowledged this end's PATH_ABANDON of `path`: its ID's credit returns now, once
	/// the path is freed
	pub(super) fn path_abandon_heard(&mut self, now: Instant, path: PathId) {
		let heard = self.route.multipath.as_mut().is_some_and(|mp| {
			let before = mp.unanswered.len();
			mp.unanswered.retain(|&unanswered| unanswered != path);
			mp.unanswered.len() != before
		});
		if heard && self.paths.get(path).is_none() {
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
		// Each ID once, above the last handled: one whose entry the peer's own connection IDs
		// created first still needs this end's
		let max = mp.common_max();
		let ids: tinyvec::TinyVec<[PathId; 4]> = match mp.cids_through.next() {
			Some(PathId(from)) => mp.unretired(from, max).collect(),
			None => tinyvec::TinyVec::new(),
		};
		let (cid_len, lifetime) = (self.cid_len(), mp.cid_lifetime);
		for id in ids {
			if self.cids.get(id).is_none() {
				self.cids.insert(
					id,
					Cids {
						local: CidState::new(cid_len, lifetime, now, 0),
						remote: None,
					},
				);
			}
			self.cids[id].local.request(1);
			self.endpoint_events
				.push_back(EndpointEventInner::NeedIdentifiers(id, now, 1));
		}
		if let Some(mp) = &mut self.route.multipath {
			mp.cids_through = mp.cids_through.max(max);
		}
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

	/// Whether path ID `id` was spent for good
	pub(super) fn is_retired(&self, id: PathId) -> bool {
		self.route.multipath.as_ref().is_some_and(|mp| mp.is_retired(id))
	}

	/// The connection IDs of path ID `id`, which the peer may issue its own for before this end
	/// issued any or the path opened, created for it unless it was spent for good
	///
	/// No more of them than the path limit allows IDs, as [`Self::frame_path`] has bounded `id`.
	pub(super) fn cids_for(&mut self, now: Instant, id: PathId) -> Option<&mut Cids> {
		if self.cids.get(id).is_none() {
			let mp = self.route.multipath.as_ref().filter(|mp| !mp.is_retired(id))?;
			let local = CidState::new(self.cid_len(), mp.cid_lifetime, now, 0);
			self.cids.insert(id, Cids { local, remote: None });
		}
		self.cids.get_mut(id)
	}

	/// Take the peer's connection ID `frame` issues for path ID `id`, which [`Self::frame_path`]
	/// bounded, returning whether a queue of them the path already holds takes it
	///
	/// A path ID's first starts its queue here, which may come before either end opens its path.
	/// An abandoned path, or a spent path ID, takes no more (RFC 10069 section 4).
	pub(super) fn received_path_cid(
		&mut self,
		now: Instant,
		id: PathId,
		frame: &frame::NewConnectionId,
	) -> Result<bool, TransportError> {
		if self.paths.get(id).is_some_and(|p| !p.is_open()) {
			return Ok(false);
		}
		let Some(cids) = self.cids_for(now, id) else {
			return Ok(false);
		};
		if cids.remote.is_some() {
			return Ok(true);
		}
		if frame.retire_prior_to > frame.sequence {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"NEW_CONNECTION_ID retiring unissued CIDs",
			));
		}
		cids.remote = Some(crate::cid_queue::CidQueue::new_path(frame));
		// A path that waited for it may send now, and need not ask for one any more, and the data
		// may move to it from a path that cannot send, as may the paths that idled out while none
		// could take over
		self.route.pending.update(|pending| pending.cids_unblocked(id));
		self.set_reset_token(id, frame.reset_token);
		if self.paths.get(id).is_some_and(|p| p.is_open()) {
			self.start_path(now, id);
			self.on_path_up(now, id);
		}
		self.streams.waits.wake_transmit();
		Ok(false)
	}

	/// Restart `path`'s own idle timer, heard at `now`, after which it is abandoned
	///
	/// A lone path's runs not: it has no other path to give way to, and the connection's own idle
	/// timer ends it at the same deadline. [`Self::insert_path`] starts every path's as a second
	/// opens.
	#[inline]
	pub(super) fn reset_path_idle(&mut self, now: Instant, path: PathId) {
		if self.paths.len() > 1 && (path == PathId::ZERO || self.sends_on(path)) {
			self.restart_path_idle(now, path);
		}
	}

	fn restart_path_idle(&mut self, heard: Instant, path: PathId) {
		let Some(timeout) = self.idle_timeout else {
			return;
		};
		let pto = self.pto(path, SpaceId::Data);
		if let Some(p) = self.paths.get_mut(path)
			&& let Lifecycle::Open { idle } = &mut p.route.lifecycle
		{
			*idle = heard
				.checked_add(cmp::max(timeout, 3 * pto))
				.map_or(Idle::Off, Idle::At);
		}
	}

	/// Process `path`'s expired timer that only this route has
	pub(super) fn handle_route_timeout(&mut self, now: Instant, path: PathId) {
		let Some(p) = self.paths.get_mut(path) else {
			return;
		};
		if p.route.pacing.is_some_and(|at| at <= now) {
			trace!(%path, "pacing timer expired");
			p.route.pacing = None;
		}
		match &mut p.route.lifecycle {
			Lifecycle::Open { idle } if matches!(*idle, Idle::At(at) if at <= now) => {
				// An unsampled path can have a longer validation window than its idle timeout.
				if let Some(deadline) = p.timers.get(PathTimer::PathValidation).filter(|&at| at > now) {
					*idle = Idle::At(deadline);
					return;
				}
				*idle = Idle::Expired;
				trace!(%path, "path idle");
				self.on_path_idle(now, path);
			}
			Lifecycle::Abandoned {
				closing: Closing::Draining(at),
				..
			} if *at <= now => {
				trace!(%path, "path drained");
				self.discard_path(now, path);
			}
			_ => {}
		}
	}

	/// `path`, which is not path 0, failed to validate
	pub(super) fn path_validation_failed(&mut self, now: Instant, path: PathId) {
		if self.last_open(path) {
			// A path of its own that never validated is of no use, and with no other path left,
			// neither is the connection (RFC 10069 section 3.1)
			let err = TransportError::NO_VIABLE_PATH("no path validated");
			self.lose(err.clone().into());
			self.close_inner(now, Close::Connection(err.into()));
		} else if self.can_leave_after_validation(now, path) {
			self.abandon(
				now,
				path,
				Reason::ValidationFailed,
				TransportErrorCode::PATH_UNSTABLE_OR_POOR,
			);
		} else {
			// Keep probing until another path has recently heard the peer and can carry the
			// PATH_ABANDON. Sending it through a path that cannot answer strands both it and
			// retransmitted stream data during an outage.
			let deadline = now.saturating_add(self.validation_window(path));
			if let Some(challenge) = self.paths[path].data.challenge.as_mut() {
				challenge.pending = true;
			}
			self.paths[path].timers.set(PathTimer::PathValidation, deadline);
			let paths = self.paths.ids().filter(|&id| id != path).collect::<Vec<_>>();
			for id in paths {
				if self.sends_on(id) {
					self.paths[id].spaces[SpaceId::Data].ping_pending = true;
					self.may_owe(id);
				}
			}
			self.streams.waits.wake_transmit();
		}
	}

	/// Whether another path can carry the abandon and recently heard the peer during validation.
	fn can_leave_after_validation(&self, now: Instant, path: PathId) -> bool {
		let window = self.validation_window(path);
		self.paths.ids().any(|id| {
			let p = &self.paths[id];
			id != path
				&& p.state() == State::Live
				&& p.route.peer == PeerValidation::Validated
				&& p.is_answering()
				&& self.cids.get(id).is_some_and(|cids| cids.remote.is_some())
				&& now.saturating_duration_since(p.route.heard) <= window
		})
	}

	/// Handle the peer's PATH_ABANDON of `path` with `code`
	///
	/// Fails, closing the connection, when it abandons the last open path (RFC 10069 section 3.4),
	/// which then still carries the CONNECTION_CLOSE, or path 0 before the handshake is confirmed,
	/// which only path 0 could finish.
	pub(super) fn received_path_abandon(
		&mut self,
		now: Instant,
		path: PathId,
		code: VarInt,
	) -> Result<(), TransportError> {
		let drained = match self.paths.get(path) {
			Some(_) => now.saturating_add(3 * self.pto(path, SpaceId::Data)),
			None => now,
		};
		match self.paths.get(path).map(|p| p.route.lifecycle) {
			Some(Lifecycle::Open { .. }) => {
				if self.last_open(path) {
					return Err(TransportError::NO_VIABLE_PATH("peer abandoned the last path"));
				}
				if path == PathId::ZERO && self.spaces[SpaceId::Handshake].crypto.is_some() {
					return Err(TransportError::PROTOCOL_VIOLATION(
						"path 0 abandoned before the handshake is confirmed",
					));
				}
				// Answered with a PATH_ABANDON of our own (RFC 10069 section 3.4)
				let reason = Reason::Remote(TransportErrorCode::from_varint(code));
				self.abandon(now, path, reason, TransportErrorCode::NO_ERROR);
			}
			// The peer's packets still in flight have three probe timeouts from now
			Some(Lifecycle::Abandoned {
				closing: Closing::Waiting,
				..
			}) => {
				if let Some(Lifecycle::Abandoned { closing, .. }) =
					self.paths.get_mut(path).map(|p| &mut p.route.lifecycle)
				{
					*closing = Closing::Draining(drained);
				}
			}
			// Already draining, or the connection closed
			Some(Lifecycle::Abandoned { .. }) => {}
			// The peer gave up a path ID before either end used it, which spends it (section
			// 3.4). Its credit returns once the peer acknowledges the reply.
			None if !self.is_retired(path) => {
				debug!(%path, "peer abandoned an unused path");
				self.route
					.pending
					.update(|pending| pending.abandon(path, VarInt::from(TransportErrorCode::NO_ERROR)));
				self.retire_path_id(path);
				if let Some(mp) = &mut self.route.multipath {
					mp.unanswered.push(path);
				}
			}
			// Late, for a path already freed (section 4)
			None => {}
		}
		Ok(())
	}

	/// Handle the peer's PATH_STATUS_AVAILABLE or PATH_STATUS_BACKUP for `path`, which
	/// [`Self::frame_path`] bounded, keeping the latest even before the path opens, and ranking
	/// the paths again if it is open
	///
	/// One no newer than the last is late, and changes nothing (RFC 10069 section 3.3); one for a
	/// retired path ID no longer matters.
	pub(super) fn received_path_status(&mut self, path: PathId, sequence: VarInt, status: Status) {
		if self.is_retired(path) {
			return;
		}
		let statuses = &mut self.route.remote_status;
		match statuses.iter_mut().find(|(id, ..)| *id == path) {
			Some((_, last, _)) if *last >= sequence => return,
			Some(entry) => *entry = (path, sequence, status),
			None => statuses.push((path, sequence, status)),
		}
		trace!(%path, %sequence, ?status, "peer set path status");
		if self.paths.get(path).is_some_and(Path::is_open) {
			self.rank_paths();
		}
	}

	/// Handle the peer's MAX_PATH_ID
	pub(super) fn received_max_path_id(&mut self, now: Instant, max: VarInt) -> Result<(), TransportError> {
		let initial = self.peer_params.initial_max_path_id;
		// RFC 10069 section 4.6
		let Some(max) = PathId::from_varint(max).filter(|&max| initial.is_some_and(|initial| max >= initial)) else {
			return Err(TransportError::PROTOCOL_VIOLATION("invalid MAX_PATH_ID"));
		};
		let Some(mp) = &mut self.route.multipath else {
			return Err(TransportError::PROTOCOL_VIOLATION("multipath frame without multipath"));
		};
		// A lower one arrived late, after the one that raised it further
		if max > mp.remote_max {
			mp.remote_max = max;
			self.issue_path_cids(now);
		}
		Ok(())
	}

	/// Handle the peer's PATH_CIDS_BLOCKED for `path`, which asks for nothing (RFC 10069
	/// section 4.7)
	pub(super) fn received_path_cids_blocked(&mut self, path: PathId, next: VarInt) -> Result<(), TransportError> {
		// A path ID this end issued none for yet may ask only for the first; a freed one's are gone
		let issued = match self.cids.get(path) {
			Some(cids) => cids.local.issued(),
			None if self.is_retired(path) => return Ok(()),
			None => 0,
		};
		if next.into_inner() > issued {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"PATH_CIDS_BLOCKED past the CIDs issued",
			));
		}
		debug!(%path, %next, "peer is blocked on connection IDs");
		Ok(())
	}

	/// Drop the queued NEW_CONNECTION_ID and RETIRE_CONNECTION_ID frames of path IDs abandoned or
	/// spent since, and NEW_TOKEN frames for addresses no open path has, which a lost packet can
	/// queue again: building a packet for them alone would leave it nothing to carry
	#[inline]
	pub(super) fn drop_stale_frames(&mut self) {
		let pending = &self.spaces.data.pending;
		if !(pending.new_cids.is_empty() && pending.new_tokens.is_empty() && pending.retire_cids.is_empty()) {
			self.drop_stale_frames_now();
		}
	}

	#[cold]
	#[inline(never)]
	fn drop_stale_frames_now(&mut self) {
		let (paths, cids) = (&self.paths, &self.cids);
		let pending = &mut self.spaces.data.pending;
		pending
			.new_cids
			.retain(|cid| cids.get(cid.path).is_some() && paths.get(cid.path).is_none_or(Path::is_open));
		// An abandoned path's CIDs from the peer were dropped with it, and a freed one's gone, so
		// neither retires them
		pending.retire_cids.retain(|&(path, _)| {
			cids.get(path).is_some_and(|cids| cids.remote.is_some()) && paths.get(path).is_none_or(Path::is_open)
		});
		pending
			.new_tokens
			.retain(|&remote| paths.fold(false, |any, p| any || (p.is_open() && p.data.remote == remote)));
	}

	/// Drop the frames a loss probe on `path` took from its old packets for paths gone since, and
	/// probe with a PING when that leaves it nothing to send in `room`
	#[cold]
	#[inline(never)]
	pub(super) fn drop_stale_probe_frames(&mut self, path: PathId, room: usize) {
		self.drop_stale_frames();
		let numbers = &self.paths[path].spaces[SpaceId::Data];
		if numbers.ping_pending
			|| numbers.immediate_ack_pending
			|| !self.spaces.data.pending.is_empty(&self.streams)
			|| self.can_send_1rtt::<true>(&self.paths[path], room)
			|| self.route_frames_due().other
		{
			return;
		}
		self.paths[path].spaces[SpaceId::Data].ping_pending = true;
	}

	/// Whether an abandoned path's acknowledgements are due now, which the data path sends
	#[inline]
	pub(super) fn abandoned_acks_due(&self) -> bool {
		self.route.abandoned > 0 && self.abandoned_acks_due_now()
	}

	#[cold]
	#[inline(never)]
	fn abandoned_acks_due_now(&self) -> bool {
		self.paths.fold(false, |due, p| {
			due || (!p.is_open() && !p.skips_abandoned_acks() && p.spaces[SpaceId::Data].pending_acks.can_send())
		})
	}

	/// Write the abandoned paths' PATH_ACKs into a data path's packet, as they send nothing more
	/// (RFC 10069 section 3.4.3), each only if it ends by `max_size`
	///
	/// The `due` ones, or the rest with what arrived since their last PATH_ACK: nothing trims an
	/// abandoned path's ranges, so they would otherwise ride every packet until it is freed.
	#[cold]
	#[inline(never)]
	pub(super) fn populate_abandoned_acks(&mut self, now: Instant, buf: &mut Vec<u8>, max_size: usize, due: bool) {
		for (id, abandoned) in self.paths.iter_mut() {
			if abandoned.is_open() || abandoned.skips_abandoned_acks() {
				continue;
			}
			let numbers = &mut abandoned.spaces[SpaceId::Data];
			let acks = &numbers.pending_acks;
			let wanted = match due {
				true => acks.can_send(),
				false => !acks.can_send() && acks.heard_since_sent(),
			};
			if !acks.can_send_with_other_frames() || !wanted {
				continue;
			}
			// Its oldest ranges left out until it fits
			let mut ack = super::SentFrames::default();
			Self::try_populate_acks(
				now,
				Some(id),
				abandoned.receiving_ecn,
				None,
				&mut ack,
				numbers,
				buf,
				&mut self.stats.frame_tx,
				max_size,
				0,
				due,
			);
			if ack.largest_acked.is_some() {
				numbers.pending_acks.acks_sent();
				abandoned.timers.stop(PathTimer::MaxAckDelay);
			}
		}
	}

	/// Whether some abandoned path's due PATH_ACK fits `room` bytes, its newest range at least, as
	/// [`Self::populate_abandoned_acks`] would write it
	#[cold]
	#[inline(never)]
	pub(super) fn abandoned_acks_fit(&self, now: Instant, room: usize) -> bool {
		self.paths.ids().any(|id| {
			let p = &self.paths[id];
			let numbers = &p.spaces[SpaceId::Data];
			if p.is_open() || p.skips_abandoned_acks() || !numbers.pending_acks.can_send() {
				return false;
			}
			let Some(newest) = numbers.pending_acks.ranges().iter().next_back() else {
				return false;
			};
			let ecn = p.receiving_ecn.then_some(&numbers.ecn_counters);
			frame::Ack::newest_size(Some(id), Self::ack_delay_field(now, numbers), newest, ecn) <= room
		})
	}

	/// Queue again the multipath frames `path`'s lost packets carried: those it keeps for packets
	/// no longer in flight there, which an ACK would have taken
	pub(super) fn requeue_lost_path_frames(&mut self, path: PathId) {
		let Some(p) = self.paths.get_mut(path) else {
			return;
		};
		if p.route.sent.is_empty() {
			return;
		}
		let space = &p.spaces[SpaceId::Data];
		let lost = p
			.route
			.sent
			.keys()
			.copied()
			.filter(|&pn| space.sent_packets.get(pn).is_none())
			.collect::<tinyvec::TinyVec<[u64; 4]>>();
		let frames = lost
			.into_iter()
			.filter_map(|pn| p.route.sent.remove(&pn))
			.collect::<Vec<_>>();
		for frames in frames {
			self.requeue_path_frames(frames);
		}
	}

	/// Write the multipath frames due into packet `pn` on `path`, returning whether it carries any
	///
	/// What it carries is kept with the path until the packet is acknowledged or lost, apart from
	/// the frames every route's packets keep, and counted in [`ManyState::frame_tx`].
	#[cold]
	#[inline(never)]
	pub(super) fn populate_multipath(&mut self, path: PathId, pn: u64, buf: &mut Vec<u8>, max_size: usize) -> bool {
		let Some(mp) = &self.route.multipath else {
			return false;
		};
		let Pending { frames: pending, due } = &mut self.route.pending;
		let mut sent = PathFrames::default();

		// PATH_ABANDON, until the peer acknowledges it
		while buf.len() + frame::PATH_FRAME_SIZE_BOUND < max_size {
			let Some((path, error_code)) = pending.abandon.pop() else {
				break;
			};
			if !mp.awaits_reply(path) {
				continue;
			}
			trace!(%path, %error_code, "PATH_ABANDON");
			frame::PathAbandon {
				path: path.into(),
				error_code,
			}
			.encode(buf);
			self.route.frame_tx.path_abandon += 1;
			sent.abandon.push((path, error_code));
		}

		// PATH_STATUS_AVAILABLE or PATH_STATUS_BACKUP, the path's latest while it is open
		while buf.len() + frame::PATH_FRAME_SIZE_BOUND < max_size {
			let Some((path, sequence)) = pending.status.pop() else {
				break;
			};
			let Some(&(status, latest)) = self.paths.get(path).filter(|p| p.is_open()).map(|p| &p.route.status) else {
				continue;
			};
			if sequence != latest {
				continue;
			}
			trace!(%path, sequence, ?status, "PATH_STATUS");
			frame::PathStatus {
				path: path.into(),
				sequence: VarInt::from_u64(sequence).expect("a path's status changes fewer than 2^62 times"),
				status,
			}
			.encode(buf);
			self.route.frame_tx.path_status += 1;
			sent.status.push((path, sequence));
		}

		// MAX_PATH_ID, with the current limit
		if pending.max_path_id && buf.len() + frame::PATH_FRAME_SIZE_BOUND < max_size {
			pending.max_path_id = false;
			trace!(max = %mp.local_max, "MAX_PATH_ID");
			frame::encode_max_path_id(mp.local_max, buf);
			self.route.frame_tx.max_path_id += 1;
			sent.max_path_id = true;
		}

		// PATHS_BLOCKED, while the peer's limit still binds
		if pending.paths_blocked && buf.len() + frame::PATH_FRAME_SIZE_BOUND < max_size {
			pending.paths_blocked = false;
			trace!(max = %mp.remote_max, "PATHS_BLOCKED");
			frame::encode_paths_blocked(mp.remote_max, buf);
			self.route.frame_tx.paths_blocked += 1;
			sent.paths_blocked = true;
		}

		// PATH_CIDS_BLOCKED, while the path still has none of the peer's CIDs
		while buf.len() + frame::PATH_FRAME_SIZE_BOUND < max_size {
			let Some(blocked) = pending.cids_blocked.pop() else {
				break;
			};
			if self.cids.get(blocked).is_none_or(|cids| cids.remote.is_some()) {
				continue;
			}
			trace!(path = %blocked, "PATH_CIDS_BLOCKED");
			frame::encode_path_cids_blocked(blocked, VarInt(0), buf);
			self.route.frame_tx.path_cids_blocked += 1;
			sent.cids_blocked.push(blocked);
		}

		*due = !pending.is_empty();
		if sent.is_empty() {
			return false;
		}
		self.paths[path].route.sent.insert(pn, sent);
		true
	}

	/// Queue again the multipath frames `path`'s packets in flight carry, which go out on another
	/// path, as [`super::spaces::NumberSpace::resend_in_flight`] does the rest
	fn resend_path_frames(&mut self, path: PathId) {
		let Some(p) = self.paths.get_mut(path) else {
			return;
		};
		for (_, frames) in mem::take(&mut p.route.sent) {
			self.requeue_path_frames(frames);
		}
	}

	/// Queue again the multipath frames a lost packet carried, but what no longer applies: an
	/// abandon the peer already acknowledged, a request for connection IDs a path since got, or a
	/// status a path since changed or no longer needs, being abandoned
	///
	/// Each would be skipped when its packet is built, which would then carry nothing it counted
	/// on as ack-eliciting.
	pub(super) fn requeue_path_frames(&mut self, frames: PathFrames) {
		let PathFrames {
			abandon,
			max_path_id,
			paths_blocked,
			cids_blocked,
			status,
		} = frames;
		let (paths, cids, multipath) = (&self.paths, &self.cids, &self.route.multipath);
		self.route.pending.update(|pending| {
			for (path, code) in abandon {
				if multipath.as_ref().is_some_and(|mp| mp.awaits_reply(path)) {
					pending.abandon(path, code);
				}
			}
			pending.max_path_id |= max_path_id;
			pending.paths_blocked |= paths_blocked;
			for path in cids_blocked {
				if paths.get(path).is_some_and(Path::is_open)
					&& cids.get(path).is_some_and(|cids| cids.remote.is_none())
				{
					pending.cids_blocked(path);
				}
			}
			for (path, sequence) in status {
				if paths
					.get(path)
					.is_some_and(|p| p.is_open() && p.route.status.1 == sequence)
				{
					pending.status(path, sequence);
				}
			}
		});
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
		// RFC 10069's ACKs carry their timestamps in PATH_ACK_RECEIVE_TIMESTAMPS, which this end
		// does not send yet, so neither end emits receive timestamps on this route (see
		// `quest/0.24/quic-multipath-receive-ts.md`)
		self.receive_timestamps = None;
		self.issue_path_cids(now);
	}

	/// This end's path limit, once the extension started
	pub(super) fn path_limit(&self) -> Option<NonZeroU8> {
		Some(self.route.multipath.as_ref()?.paths)
	}

	/// [`Self::path_limit`], for the tests and benches
	#[cfg(any(test, all(feature = "_fuzz", feature = "_multipath")))]
	pub(crate) fn max_paths(&self) -> Option<NonZeroU8> {
		self.path_limit()
	}
}

/// What both routes answer for path events
impl<R: Route> Conn<R> {
	/// Where path 0 stands, which is all a one-path connection has
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn first_path_state(&self) -> State {
		let p = &self.paths[R::ZERO];
		match p.data.validated && p.data.challenge.is_none() {
			true => State::Live,
			false => State::Validating,
		}
	}

	/// Wait for a path event: on the one-path route only the connection's loss, which ends its one
	/// path
	#[cfg_attr(
		not(any(test, feature = "_fuzz")),
		allow(dead_code, reason = "crate-private until the public path API lands")
	)]
	pub(crate) fn poll_path_event(&mut self, waiter: &kio::Waiter) -> Poll<Result<path::Event, Error>> {
		match R::many(self) {
			Some(conn) => conn.next_path_event(waiter),
			None => self.streams.waits.poll_closed(waiter).map(Err),
		}
	}
}

impl Conn<One> {
	/// This connection on the many-path route, which it takes as the handshake completes having
	/// negotiated multipath
	///
	/// Path 0 keeps everything it had, its handshake spaces still boxed until both are discarded,
	/// and the extension starts at once
	/// ([`Conn::start_multipath`]).
	pub(super) fn into_many(self, now: Instant) -> Conn<Many> {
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
			mut timers,
			authentication_failures,
			early_1rtt,
			undecryptable,
			ack_frequency,
			next_report,
			observed,
			early_crypto_sent,
			acked,
			receive_timestamps,
			arrival,
			bandwidth_probe,
			send_rate,
			mut streams,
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
			pto_fired,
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
			spaces: numbers,
			packet_number_filter,
			timers: path_timers,
			responses,
			pto_count,
			pto_fired,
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
			// The connection's pacing timer was path 0's, which keeps its own deadline here
			route: ManyPath {
				local_ip,
				pacing: timers.get(Timer::Pacing),
				peer: PeerValidation::Validated,
				..ManyPath::new(heard)
			},
		};
		timers.stop(Timer::Pacing);
		// The keys' end packet came on path 0, the only one there was
		let prev_crypto = prev_crypto.map(|prev| super::packet_crypto::PrevCrypto {
			crypto: prev.crypto,
			end_packet: prev.end_packet.map(|(_, pn, at)| (PathId::ZERO, pn, at)),
			update_unacked: prev.update_unacked,
		});
		// A waiter for a path event on the one-path route waited on the connection's loss, and now
		// waits on the paths' own list: woken, it polls again and registers there
		streams.waits.wake_closed();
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
			undecryptable,
			ack_frequency,
			next_report,
			observed,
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

#[cfg(any(test, feature = "_fuzz"))]
use super::route::Paths;

/// What the multipath tests and the fuzz target read and forge
#[cfg(any(test, feature = "_fuzz"))]
impl<R: Route> Conn<R> {
	/// Whether path `id` holds a connection ID of the peer's
	pub(crate) fn has_remote_cid(&self, id: PathId) -> bool {
		R::path(id)
			.and_then(|path| self.cids.get(path))
			.is_some_and(|cids| cids.remote.is_some())
	}

	/// The address path `id` sends to
	pub(crate) fn path_remote(&self, id: PathId) -> Option<SocketAddr> {
		Some(self.paths.get(R::path(id)?)?.data.remote)
	}

	/// A 1-RTT packet carrying `payload` on path `id`, to the peer's connection ID it sends to
	pub(crate) fn forge_packet_on(&mut self, now: Instant, id: PathId, payload: &[u8]) -> Vec<u8> {
		let path = R::path(id).expect("a path the route names");
		let dst = self.cids[path]
			.remote
			.as_ref()
			.expect("a connection ID of the peer's")
			.active();
		let mut buf = Vec::new();
		let builder = super::packet_builder::PacketBuilder::new(
			now,
			path,
			SpaceId::Data,
			dst,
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
}

/// What the multipath tests read and nudge
#[cfg(test)]
impl<R: Route> Conn<R> {
	/// How many of path `id`'s connection IDs of this end's the peer holds
	pub(crate) fn local_cids(&self, id: PathId) -> Option<u64> {
		Some(self.cids.get(R::path(id)?)?.local.active())
	}

	/// The peer's connection ID path `id` sends to
	pub(crate) fn remote_cid(&self, id: PathId) -> Option<crate::ConnectionId> {
		Some(self.cids.get(R::path(id)?)?.remote.as_ref()?.active())
	}

	/// The stateless reset token path `id` expects from the peer
	pub(crate) fn reset_token(&self, id: PathId) -> Option<crate::ResetToken> {
		self.path_reset_token(R::path(id)?)
	}

	/// How many of path `id`'s packets in flight carry multipath frames
	pub(crate) fn path_frames_in_flight(&self, id: PathId) -> usize {
		R::many_ref(self)
			.and_then(|conn| conn.paths.get(id))
			.map_or(0, |p| p.route.sent.len())
	}

	/// Whether multipath frames wait to be sent
	pub(crate) fn path_frames_pending(&self) -> bool {
		R::many_ref(self).is_some_and(|conn| conn.route.pending.due())
	}

	/// The largest path ID this end lets the peer use
	pub(crate) fn local_max_path_id(&self) -> Option<PathId> {
		Some(R::many_ref(self)?.route.multipath.as_ref()?.local_max)
	}

	/// The largest path ID the peer lets this end use, once the extension started
	pub(crate) fn remote_max_path_id(&self) -> Option<PathId> {
		Some(R::many_ref(self)?.route.multipath.as_ref()?.remote_max)
	}

	/// How many path IDs are retired, and how many this end keeps as not yet spent
	pub(crate) fn retired_path_ids(&self) -> (u64, usize) {
		R::many_ref(self)
			.and_then(|conn| conn.route.multipath.as_ref())
			.map_or((0, 0), |mp| {
				(
					u64::from(mp.local_max.0) + 1 - mp.unspent.len() as u64,
					mp.unspent.len(),
				)
			})
	}

	/// How many path IDs await the peer's acknowledgement of this end's PATH_ABANDON
	pub(crate) fn unanswered_abandons(&self) -> u64 {
		R::many_ref(self)
			.and_then(|conn| conn.route.multipath.as_ref())
			.map_or(0, |mp| mp.unanswered.len() as u64)
	}

	/// How many path IDs hold connection IDs, either end's
	pub(crate) fn path_ids_with_cids(&self) -> usize {
		self.cids.fold(0, |n, _| n + 1)
	}

	/// How many retirements of the peer's connection IDs are queued
	pub(crate) fn queued_retirements(&self) -> usize {
		self.spaces.data.pending.retire_cids.len()
	}

	/// How many NEW_CONNECTION_ID frames are queued
	pub(crate) fn queued_new_cids(&self) -> usize {
		self.spaces.data.pending.new_cids.len()
	}

	/// Path `id`'s packet threshold
	pub(crate) fn reordering(&self, id: PathId) -> Option<u32> {
		Some(self.paths.get(R::path(id)?)?.data.reordering)
	}

	/// Whether the connection or its path 0 still holds a handshake space
	pub(crate) fn holds_handshake_spaces(&self) -> bool {
		self.spaces.holds_handshake() || self.paths.get(R::ZERO).is_some_and(|p| p.spaces.has(SpaceId::Initial))
	}

	/// The current key phase
	pub(crate) fn key_phase(&self) -> bool {
		self.key_phase
	}

	/// Whether the previous key phase's keys are still kept
	pub(crate) fn holds_prev_keys(&self) -> bool {
		self.prev_crypto.is_some()
	}

	/// The path carrying data
	pub(crate) fn data_path_id(&self) -> PathId {
		R::id(R::data_path(self))
	}

	/// Take back a PATH_NEW_CONNECTION_ID for `id` with `sequence` as lost, as loss detection does
	pub(crate) fn requeue_lost_new_cid(&mut self, id: PathId, sequence: u64) {
		let issued = crate::shared::IssuedCid {
			path: id,
			sequence,
			id: crate::ConnectionId::new(&[0xab; 8]),
			reset_token: crate::ResetToken::from([0; crate::RESET_TOKEN_SIZE]),
		};
		self.spaces.data.pending.new_cids.push(issued);
	}

	/// The newest sequence this end issued for path `id`, 0 before it issued any
	pub(crate) fn newest_local_cid(&self, id: PathId) -> u64 {
		R::path(id)
			.and_then(|path| self.cids.get(path))
			.map_or(0, |cids| cids.local.issued().saturating_sub(1))
	}

	/// The oldest of this end's connection IDs for path `id` that expired, its Retire Prior To
	/// having moved past it, and that the peer has yet to retire
	#[cfg(test)]
	pub(crate) fn expired_unretired_cid(&self, id: PathId) -> Option<u64> {
		let local = &self.cids.get(R::path(id)?)?.local;
		let (oldest, _) = local.active_seq();
		(oldest < local.retire_prior_to()).then_some(oldest)
	}

	/// Take back a NEW_TOKEN for `remote` as lost, as loss detection does
	pub(crate) fn requeue_lost_new_token(&mut self, remote: SocketAddr) {
		self.spaces.data.pending.new_tokens.push(remote);
	}

	/// Start a key update without waiting out the previous one's old keys, as a peer may
	pub(crate) fn force_key_update_early(&mut self) {
		self.prev_crypto = None;
		self.force_key_update();
	}

	/// Leave path `id` with `count` acknowledgement ranges far apart, as a peer skipping packet
	/// numbers would: due now, or only heard since the last ACK
	pub(crate) fn spread_acks(&mut self, id: PathId, count: u64, due: bool, now: Instant) {
		let path = R::path(id).expect("a path the route names");
		self.paths[path].spaces[SpaceId::Data]
			.pending_acks
			.spread(count, due, now);
		self.may_owe(path);
	}

	/// The newest packet path `id` sent, and the STREAM bytes it carried
	pub(crate) fn newest_sent(&self, id: PathId) -> Option<(u64, u64)> {
		let sent = &self.paths.get(R::path(id)?)?.spaces[SpaceId::Data].sent_packets;
		let pn = sent.last()?;
		let bytes = sent
			.get(pn)?
			.stream_frames
			.iter()
			.map(|frame| frame.offsets.end - frame.offsets.start);
		Some((pn, bytes.sum()))
	}

	/// Whether the newest packet path `id` sent is tracked as ack-eliciting
	pub(crate) fn newest_ack_eliciting(&self, id: PathId) -> Option<bool> {
		let sent = &self.paths.get(R::path(id)?)?.spaces[SpaceId::Data].sent_packets;
		Some(sent.get(sent.last()?)?.ack_eliciting)
	}

	/// The token of the challenge path `id` sends its current address, if it challenges it
	pub(crate) fn path_challenge_token(&self, id: PathId) -> Option<u64> {
		Some(self.paths.get(R::path(id)?)?.data.challenge?.token)
	}

	/// Leave path `id` with one due acknowledgement range whose every field encodes at its widest,
	/// ECN counts included
	pub(crate) fn widest_acks(&mut self, id: PathId) {
		let path = R::path(id).expect("a path the route names");
		let p = &mut self.paths[path];
		p.receiving_ecn = true;
		let numbers = &mut p.spaces[SpaceId::Data];
		numbers.ecn_counters = crate::frame::EcnCounts {
			ect0: 1 << 40,
			ect1: 1 << 40,
			ce: 1 << 40,
		};
		numbers.pending_acks.widest(Instant::ZERO);
		self.may_owe(path);
	}

	/// Leave path `id`'s anti-amplification limit `budget` more bytes to send
	pub(crate) fn set_path_anti_amplification_budget(&mut self, id: PathId, budget: u64) {
		let path = R::path(id).expect("a path the route names");
		let data = &mut self.paths[path].data;
		assert!(!data.validated, "a validated path has no anti-amplification limit");
		data.total_sent = data.total_recvd * 3 - budget;
	}

	/// Drop path ID `id`'s connection IDs of the peer's, as if none had come yet
	pub(crate) fn forget_remote_cids(&mut self, id: PathId) {
		let path = R::path(id).expect("a path the route names");
		if let Some(cids) = self.cids.get_mut(path) {
			cids.remote = None;
		}
	}

	/// Whether path `id`'s acknowledgements are due, which an abandoned path's the data path sends
	pub(crate) fn acks_due(&self, id: PathId) -> bool {
		R::path(id)
			.and_then(|path| self.paths.get(path))
			.is_some_and(|p| p.spaces[SpaceId::Data].pending_acks.can_send())
	}

	/// When path `id`'s pacer releases what it held back, if it holds anything
	pub(crate) fn pacing_at(&self, id: PathId) -> Option<Instant> {
		let path = R::path(id)?;
		match R::many_ref(self) {
			Some(conn) => conn.paths.get(id)?.route.pacing,
			None => self
				.timers
				.get(Timer::Pacing)
				.filter(|_| self.paths.get(path).is_some()),
		}
	}

	/// When path `id`'s loss detection timer fires, if it is set
	pub(crate) fn loss_detection_at(&self, id: PathId) -> Option<Instant> {
		self.paths.get(R::path(id)?)?.timers.get(PathTimer::LossDetection)
	}

	/// How many of path `id`'s probe timeouts fired since the peer last acknowledged a packet on it
	pub(crate) fn pto_count(&self, id: PathId) -> Option<u32> {
		Some(self.paths.get(R::path(id)?)?.pto_count)
	}

	/// Queue a keep-alive probe on path `id`, as its keep-alive timer does
	pub(crate) fn queue_keep_alive_probe(&mut self, id: PathId) {
		let path = R::path(id).expect("a path the route names");
		self.paths[path].keep_alive_probe = true;
		self.may_owe(path);
	}

	/// When path `id`'s keep-alive timer fires, if it is set
	pub(crate) fn keep_alive_at(&self, id: PathId) -> Option<Instant> {
		self.paths.get(R::path(id)?)?.timers.get(PathTimer::KeepAlive)
	}

	/// When open path `id`'s own idle timer runs out, if it runs
	pub(crate) fn path_idle_at(&self, id: PathId) -> Option<Instant> {
		match R::many_ref(self)?.paths.get(id)?.route.lifecycle {
			Lifecycle::Open { idle: Idle::At(at) } => Some(at),
			_ => None,
		}
	}

	/// The ACK-eliciting and reordering thresholds path `id` acknowledges by
	pub(crate) fn ack_thresholds(&self, id: PathId) -> Option<(u64, u64)> {
		Some(
			self.paths.get(R::path(id)?)?.spaces[SpaceId::Data]
				.pending_acks
				.thresholds(),
		)
	}
}

#[cfg(test)]
mod tests {
	use rand::RngExt;

	use super::*;

	/// However IDs are spent and credited back, at most the path limit stay unspent, and the walk
	/// over them yields what checking every ID against the spent ones would, from any start: a
	/// thousand schedules, each from a seed of its own a failure names
	#[test]
	fn unretired_matches_every_id_checked() {
		use rand::SeedableRng;
		for seed in 0..1000 {
			let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
			let mut mp = Multipath::new(NonZeroU8::new(4).unwrap(), PathId(64), "[::1]:1".parse().unwrap(), None);
			let mut spent = std::collections::BTreeSet::new();
			for _ in 0..rng.random_range(0..40) {
				match rng.random_bool(0.5) {
					// A spent ID's credit returns as the limit rises by one
					true if mp.unspent.len() < 4 => {
						mp.local_max = mp.local_max.next().unwrap();
						mp.unspent.push(mp.local_max);
					}
					_ => {
						let id = PathId(rng.random_range(0..=mp.local_max.0));
						mp.retire(id);
						spent.insert(id);
					}
				}
				assert!(mp.unspent.len() <= 4, "seed {seed}");
			}
			let (from, through) = (rng.random_range(0..70), PathId(rng.random_range(0..70)));
			let naive: Vec<_> = (from..=through.0)
				.map(PathId)
				.filter(|&id| id <= mp.local_max && !spent.contains(&id))
				.collect();
			assert_eq!(mp.unretired(from, through).collect::<Vec<_>>(), naive, "seed {seed}");
			for id in (0..70).map(PathId) {
				assert_eq!(mp.is_retired(id), spent.contains(&id), "{id}, seed {seed}");
			}
		}
	}
}
