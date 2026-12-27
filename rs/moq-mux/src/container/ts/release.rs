//! Writes a [`Passthrough`](super::Passthrough) track back out as the multiplex it carries.

use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use kio::clock::{Instant, Sleep};

use super::error::unsupported;
use super::export;
use super::release_clock::{Clock, Timed};
use super::seam;

use crate::catalog::hang::Catalog;
use crate::catalog::{CatalogFormat, Stream};
use crate::container::consumer::Event;
use crate::container::{ExportSource, Frame, Resume};
use crate::jitter::{self, Arrival, Playback, Push};

/// The packets a release writes at once: a UDP datagram's worth, as SRT and RTP senders take them.
const RUN: usize = 7 * 188;

/// The longest PCR interval a release spreads an object across, ISO 13818-1's limit.
const SPREAD: Duration = Duration::from_millis(100);

/// Writes the multiplex a broadcast's [passthrough track](super::Mpegts::passthrough) carries
/// back out byte-identical, each packet a fixed delay after its time on the source's PCR, like
/// an SRT receiver.
///
/// A finished recording starts at its first group and plays at real-time pace, pausing
/// through fetch or reader stalls. With no delay it goes out as fast as it can be read.
///
/// A live release joins at the newest group. It recovers the time of each packet run from the in-band PCRs. It holds each
/// run until that time plus the delay on the jitter buffer's clock, which follows the
/// source's, then spreads its packets evenly up to the next object's time, seven at a time
/// (a UDP datagram's worth), so the output keeps the source's rate whatever the arrival jitter.
/// If a run comes due before the PCRs establish a rate, it keeps a delay from its own arrival.
/// An object whose successor is not yet buffered when it comes due, follows a loss, or is more
/// than ISO 13818-1's 100 ms PCR interval ahead, goes out whole, as does every object under no
/// delay.
/// Two releases that each receive every object before its deadline write the same bytes; where
/// each held an object's successor when it came due, at the same times
/// too, so a delay longer than the arrival jitter by a PCR interval keeps them in step. An
/// object that arrives past its deadline is held for up to a delay: if what follows lags as a
/// source that paused and resumed where it stopped, the clock re-anchors a delay behind it and
/// nothing is lost; otherwise the late objects are dropped and counted, and the output shows a
/// continuity error there, since nothing is rewritten, and carries on with the next object. A
/// lag re-anchoring cannot fix fails with [`Error::Lag`](crate::Error::Lag). A PCR clock
/// break opens a new clock. The bytes carry the break as the source sent it.
///
/// A live reader that falls more than half the delay behind (a sink that blocks, or drains slower than
/// the source) sheds what is overdue, counted as dropped, rather than writing it in a burst once
/// it catches up, and carries on with the objects still to come.
///
/// A [`Follower`](super::Follower) carries it across its broadcast's returns and, when
/// stitching, onto another publisher identity. The old identity keeps playing while the new
/// one's catalog and track are acquired, until its subscription delivers the first object
/// of a group or the [follow](super::Follower::with_follow) runs out; then the old identity stops,
/// what it already read goes out, and the new one follows from that group start, on a clock of
/// its own, as after an encoder changeover ([`discontinuity`](Self::discontinuity) counts each
/// new clock).
///
/// The new identity's packets follow verbatim behind a run of added ones that declares the seam:
/// for each PID that went out before it and is in what the release has buffered of the new
/// identity, an adaptation-only packet setting `discontinuity_indicator`, the PCR PID's first and
/// each clock's carrying its first PCR, which the source's own packet then repeats. A PID not in
/// the buffer by then, such as a table repeated less often than the delay, stays unmarked and
/// shows a continuity error when it returns, as does one that carried a PCR and whose next is not
/// in it: a packet added later would move every PCR after it. Under no delay the buffer ends with
/// the object carrying the first PCR. The same identity returning, or a clock break within one,
/// adds nothing.
pub struct Release {
	source: crate::Source,
	/// The format of the catalog being read, kept for following another identity.
	format: CatalogFormat,
	/// The identity of the broadcast being read, `None` for one not resolved through an origin.
	identity: Option<moq_net::Identity>,
	/// How many publishers took over the release, numbering the one being read.
	takeovers: u64,
	/// What has gone out, for declaring the next switch of publisher.
	sent: seam::Sent,
	catalog: Option<crate::catalog::Consumer<super::Ext>>,
	/// The catalog last subscribed has delivered a snapshot.
	cataloged: bool,
	/// The passthrough track, once a catalog names it.
	track: Option<Track>,
	clock: Clock,
	/// When the track was subscribed. Nothing it delivers reached the release before then,
	/// however long the cache held it.
	subscribed: Instant,
	feed: Feed,
	/// Where the track read before its identity went stopped, for that identity's return.
	resume: Option<Resume>,
	/// Another identity being acquired while this one keeps playing.
	pending: Option<Pending>,
	/// Wakes the release when the follow stops waiting for the pending identity.
	follow_timer: Option<Pin<Box<Sleep>>>,
	/// An object has gone out.
	released: bool,
	/// The clock the identity being read started on. Until an object timed on it or later has
	/// gone out, it joins only at a group start.
	joined: u64,
	/// Timeline restarts and gaps counted by tracks read before the current one, whose own
	/// counts start over.
	restarts: u64,
	gaps: u64,
	delay: Duration,
	jitter: jitter::Buffer<(), Held>,
	/// The path lost something since the last object read: a group cut short or skipped, an
	/// object dropped late, or a switch of track, so the next one read is no successor to spread
	/// up to.
	lost: bool,
	/// The track's gaps when the last object was read.
	skipped: u64,
	/// The object going out, a run at a time.
	spread: Option<Going>,
	/// The PID whose PCRs placed the run last returned.
	pcr_pid: Option<u16>,
	timer: Option<Pin<Box<Sleep>>>,
	estimate_timer: Option<Pin<Box<Sleep>>>,
	/// When a read last found nothing due: the output had caught up then ([`Self::shed`]).
	caught_up: Option<Instant>,
	/// The clock the run last returned was timed on ([`Self::discontinuity`]).
	discontinuity: u64,
	playback: Option<Playback>,
}

enum Feed {
	Reading,
	Ended,
	/// Report the error after every timed run of the departing publisher has gone out.
	Left(crate::Error),
	/// Drain data already read on the old clock before admitting the new track.
	Switching {
		resume_clock: bool,
		clean: bool,
	},
}

/// The identity and reader of the track chosen from the catalog.
struct Track {
	path: moq_net::Path,
	name: String,
	source: ExportSource,
}

/// An object waiting in the jitter buffer.
struct Held {
	frame: Frame,
	/// It follows a loss, so the object before it on the wire is not its predecessor.
	after_loss: bool,
	pcr_pid: Option<u16>,
	/// The clock it was timed on, counting every restart since the release began.
	restart: u64,
	/// The publisher it was read from.
	source: seam::Source,
	/// What counts its payload once it has gone out.
	bill: moq_net::stats::Bill,
}

/// The object going out.
struct Going {
	/// The packets declaring the switch of publisher it opens, until they go out ahead of it.
	/// They are not the source's, so they go unbilled.
	markers: Option<Bytes>,
	spread: Spread,
	restart: u64,
	pcr_pid: Option<u16>,
	bill: moq_net::stats::Bill,
}

impl Drop for Going {
	/// What went out is billed, whether the object finished or the release was dropped with it
	/// part-way.
	fn drop(&mut self) {
		self.bill.deliver(self.spread.sent() as u64);
	}
}

/// Another publisher identity a stitch carries the release into, acquired while the current one
/// keeps playing.
struct Pending {
	playback: Option<Playback>,
	source: crate::Source,
	identity: Option<moq_net::Identity>,
	catalog: Option<crate::catalog::Consumer<super::Ext>>,
	/// Its catalog has delivered a snapshot.
	cataloged: bool,
	/// The PCR PID and program its catalog declares.
	declared: Option<(Option<u16>, Option<u16>)>,
	track: Option<Track>,
	subscribed: Instant,
	/// The first object of a group its track delivered, from which it takes over.
	first: Option<(Frame, Instant)>,
	/// When the current identity stops playing while it is still acquired.
	until: Instant,
}

/// Why a pending identity will not take over.
enum Rejected {
	/// Its broadcast ended before delivering a group.
	Ended,
	Failed(crate::Error),
}

/// An object's runs, each due at its first byte's time on the way from the object's time to the next's.
pub(super) struct Spread {
	frame: Frame,
	start: Instant,
	span: Duration,
	/// The next object's timestamp, from which each run's own is interpolated.
	end: Option<moq_net::Timestamp>,
	runs: usize,
	sent: usize,
}

impl Spread {
	/// Spread `frame` from `start` to `next`, the successor's deadline and timestamp, if its
	/// interval on the source's clock is a PCR interval and the jitter clock, which runs within
	/// [`MAX_DRIFT`](jitter::MAX_DRIFT) of the source's, has not stretched it further.
	pub(super) fn new(frame: Frame, start: Instant, next: Option<(Instant, moq_net::Timestamp)>) -> Self {
		let next = next.filter(|(at, end)| {
			*at >= start
				&& at.duration_since(start) <= SPREAD.mul_f64(1.0 + jitter::MAX_DRIFT)
				&& end.scale() == frame.timestamp.scale()
				&& end.value() > frame.timestamp.value()
				&& end
					.checked_sub(frame.timestamp)
					.and_then(|interval| interval.as_micros())
					.is_ok_and(|micros| micros <= SPREAD.as_micros())
		});
		Self::paced(frame, start, next)
	}

	/// Spread an already settled slot on its own byte clock.
	pub(super) fn paced(frame: Frame, start: Instant, next: Option<(Instant, moq_net::Timestamp)>) -> Self {
		let runs = match next {
			Some(_) => frame.payload.len().div_ceil(RUN).max(1),
			None => 1,
		};
		Self {
			span: next.map_or(Duration::ZERO, |(at, _)| at.duration_since(start)),
			end: next.map(|(_, end)| end),
			frame,
			start,
			runs,
			sent: 0,
		}
	}

	/// How far into the object run `i` starts, as a fraction of its bytes.
	fn share(&self, i: usize, of: u128) -> u128 {
		of * (i * RUN) as u128 / self.frame.payload.len().max(1) as u128
	}

	/// When run `i` is due: the time of its first byte, at the object's rate to the next.
	fn due(&self, i: usize) -> Instant {
		let offset = self.share(i, self.span.as_nanos());
		self.start.saturating_add(Duration::from_nanos(offset as u64))
	}

	/// A due run, optionally including the rest due by `now`.
	pub(super) fn take(&mut self, now: Instant, coalesce: bool) -> Option<Frame> {
		let end = if coalesce {
			self.runs
		} else {
			self.runs.min(self.sent + 1)
		};
		let due = (self.sent..end).take_while(|&i| self.due(i) <= now).count();
		if due == 0 {
			return None;
		}
		if self.runs == 1 {
			self.sent = 1;
			return Some(self.frame.clone());
		}
		let (from, to) = (self.sent * RUN, ((self.sent + due) * RUN).min(self.frame.payload.len()));
		let mut timestamp = self.frame.timestamp;
		if let (Some(end), Some(scale)) = (self.end, timestamp.scale()) {
			let (start, end) = (timestamp.value(), end.value());
			let value = start + self.share(self.sent, (end - start) as u128) as u64;
			timestamp = moq_net::Timestamp::new(value, scale).unwrap_or(timestamp);
		}
		self.sent += due;
		Some(Frame {
			timestamp,
			decode: None,
			duration: None,
			payload: self.frame.payload.slice(from..to),
			keyframe: self.frame.keyframe && from == 0,
		})
	}

	fn done(&self) -> bool {
		self.sent == self.runs
	}

	pub(super) fn sent(&self) -> usize {
		if self.done() {
			self.frame.payload.len()
		} else {
			self.sent * RUN
		}
	}

	/// When the next run is due, until the object has gone out.
	pub(super) fn deadline(&self) -> Option<Instant> {
		(!self.done()).then(|| self.due(self.sent))
	}

	pub(super) fn poll_take(
		&mut self,
		timer: &mut Option<Pin<Box<Sleep>>>,
		waiter: &kio::Waiter,
		coalesce: bool,
	) -> Poll<Frame> {
		loop {
			if let Some(run) = self.take(kio::clock::now(), coalesce) {
				return Poll::Ready(run);
			}
			std::task::ready!(poll_deadline(timer, self.deadline().expect("an unsent run"), waiter));
		}
	}
}

impl Release {
	/// Subscribe to the catalog of `source`, waiting for a Hang passthrough or MSFTS track.
	///
	/// Play a finished recording from the start, or join a live broadcast at the edge.
	/// A nonzero `delay` paces the output on the source PCR (see [`Release`]).
	#[cfg(feature = "async")]
	pub async fn new(mut source: crate::Source, catalog_format: CatalogFormat, delay: Duration) -> crate::Result<Self> {
		// The catalog answering settles the broadcast the release reads, which a cold claim moves.
		let catalog = source.catalog(catalog_format).await?;
		// A stitch lowers this release's priority alone, and the jitter buffer drops what arrives
		// late or a stalled output sheds, so only what goes out counts.
		source.isolate();
		source.bill();
		let mut jitter = jitter::Buffer::new(delay);
		jitter.expect([()]);
		let release = Self {
			identity: source.broadcast().info().identity.clone(),
			takeovers: 0,
			sent: seam::Sent::default(),
			source,
			format: catalog_format,
			catalog: Some(catalog),
			cataloged: false,
			track: None,
			clock: Clock::default(),
			subscribed: kio::clock::now(),
			feed: Feed::Reading,
			resume: None,
			pending: None,
			follow_timer: None,
			released: false,
			joined: 0,
			restarts: 0,
			gaps: 0,
			delay,
			jitter,
			lost: false,
			skipped: 0,
			spread: None,
			pcr_pid: None,
			timer: None,
			estimate_timer: None,
			caught_up: None,
			discontinuity: 0,
			playback: None,
		};
		Ok(release)
	}

	/// Read the track from the oldest group the delay still reaches instead of the live edge,
	/// and anchor the clock on the first object, for a test that writes a broadcast whole first.
	#[cfg(test)]
	pub(super) fn with_replay(mut self) -> Self {
		self.playback = Some(Playback::First);
		self.jitter.set_playback(Playback::First);
		self
	}

	/// How many objects were dropped for missing their deadline.
	pub fn dropped(&self) -> u64 {
		self.jitter.dropped()
	}

	/// The source's clock rate off ours, as last measured, as a fraction: positive runs fast.
	pub fn drift(&self) -> Option<f64> {
		self.jitter.drift()
	}

	/// How many times the source's clock was measured further off ours than the release follows.
	pub fn out_of_tolerance(&self) -> u64 {
		self.jitter.out_of_tolerance()
	}

	/// The PID whose PCRs placed the run last returned, as the catalog or the multiplex's PMT
	/// named it when the run was read: a PMT read ahead that moves the clock does not change it.
	pub fn pcr_pid(&self) -> Option<u16> {
		self.pcr_pid
	}

	/// Snapshot how the release clock is keeping up with the source.
	pub fn stats(&self) -> super::stats::Release {
		let mut stats = super::stats::Release::of(&self.jitter);
		stats.gaps = self.gaps;
		if let Some(track) = &self.track {
			stats.gaps += track.source.skips();
		}
		stats
	}

	/// How many objects are waiting in the jitter buffer.
	#[cfg(test)]
	pub(super) fn buffered(&self) -> usize {
		self.jitter.len()
	}

	/// Whether the release clock heard of an upstream gap.
	#[cfg(test)]
	pub(super) fn gapped(&self) -> bool {
		self.jitter.gapped()
	}

	/// The clock counter of the run last returned. It changes where the runs' timestamps start
	/// a new clock (a PCR clock break, or a switch to another publisher identity), so a pacer
	/// downstream re-anchors there.
	pub fn discontinuity(&self) -> u64 {
		self.discontinuity
	}

	/// The next run of packets, at its time: whole TS packets, verbatim but for a run declaring a
	/// switch of publisher (see [`Release`]), stamped with the PCR time of its first byte. Returns
	/// `None` once the track, or a catalog that never named one, ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Frame>>> {
		let poll = self.poll_run(waiter);
		if poll.is_pending() {
			self.caught_up = Some(kio::clock::now());
		}
		poll
	}

	fn poll_run(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Frame>>> {
		if self.spread.is_none() {
			self.shed();
		}
		loop {
			self.poll_pending(waiter)?;
			if !matches!(self.feed, Feed::Switching { .. }) {
				while let Some(catalog) = self.catalog.as_mut() {
					match catalog.poll_next(waiter) {
						Poll::Ready(Ok(Some(snapshot))) => {
							self.cataloged = true;
							let target =
								Self::target(self.format, &snapshot.value, catalog.mpeg2ts(), self.source.path())?;
							self.update_catalog(target, &snapshot.value)?;
						}
						Poll::Ready(Ok(None)) => self.catalog = None,
						Poll::Ready(Err(err)) => self.leave(err)?,
						Poll::Pending => {
							if !self.cataloged && self.playback.is_none() && catalog.poll_caught_up(waiter).is_ready() {
								self.playback = Some(Playback::Live);
							}
							break;
						}
					}
				}
			}
			if self.playback.is_none()
				&& matches!(self.feed, Feed::Reading)
				&& let Some(track) = &mut self.track
			{
				match track.poll_playback(self.catalog.is_none(), self.delay, waiter) {
					Poll::Ready(Ok(playback)) => {
						self.playback = Some(playback);
						self.jitter.set_playback(playback);
					}
					Poll::Ready(Err(err)) => self.leave(err)?,
					Poll::Pending => return Poll::Pending,
				}
			}
			self.fill(waiter)?;
			if let Feed::Switching { resume_clock, .. } = self.feed
				&& self.clock.is_empty()
				&& self.pending.as_ref().is_none_or(|pending| pending.first.is_some())
			{
				self.switch_clock(resume_clock)?;
				continue;
			}
			break;
		}
		// A stall that left nothing buffered gave the shed above no deadline to judge: what the
		// fill just read is judged now, and the fill reads on past what was shed.
		if self.spread.is_none() && self.shed() {
			self.fill(waiter)?;
		}

		if self.spread.is_none()
			&& let Poll::Ready(ready) = self.jitter.poll_next(waiter)
		{
			let ready = ready?;
			self.released = true;
			// No delay releases an object as it arrives, ahead of its deadline, and none is spread
			// up to an object that follows a loss, whose interval the source spent elsewhere.
			let (start, next) = match self.delay.is_zero() {
				true => (kio::clock::now(), None),
				false => (
					ready.deadline,
					self.jitter.front_deadline().zip(
						self.jitter
							.peek(&())
							.filter(|held| !held.after_loss && !self.jitter.follows_loss(&()))
							.map(|held| held.frame.timestamp),
					),
				),
			};
			let Held {
				frame,
				restart,
				source,
				bill,
				pcr_pid,
				..
			} = ready.item;
			let markers = match self.sent.breaks(&source) {
				true => self.markers(&frame, &source, pcr_pid),
				false => None,
			};
			self.sent.note(source, &frame.payload);
			self.spread = Some(Going {
				markers,
				spread: Spread::new(frame, start, next),
				restart,
				pcr_pid,
				bill,
			});
		}
		if let Some(going) = self.spread.as_mut() {
			if let Some(payload) = going.markers.take() {
				self.discontinuity = going.restart;
				self.pcr_pid = going.pcr_pid;
				return Poll::Ready(Ok(Some(Frame {
					timestamp: going.spread.frame.timestamp,
					decode: None,
					duration: None,
					payload,
					keyframe: false,
				})));
			}
			let run = std::task::ready!(going.spread.poll_take(&mut self.timer, waiter, true));
			self.discontinuity = going.restart;
			self.pcr_pid = going.pcr_pid;
			if going.spread.done() {
				self.spread = None;
				self.timer = None;
			}
			return Poll::Ready(Ok(Some(run)));
		}
		// What another identity still acquiring takes over from is no end.
		let ended = self.pending.is_none()
			&& match &self.track {
				Some(_) => matches!(self.feed, Feed::Ended | Feed::Left(_)) && self.clock.is_empty(),
				None => self.catalog.is_none(),
			};
		if !(ended && self.jitter.is_empty()) {
			return Poll::Pending;
		}
		match std::mem::replace(&mut self.feed, Feed::Ended) {
			Feed::Left(err) => Poll::Ready(Err(err)),
			_ => Poll::Ready(Ok(None)),
		}
	}

	/// The packets declaring the seam ahead of `frame`, the first to go out from `source`, from
	/// what is buffered of it.
	fn markers(&self, frame: &Frame, source: &seam::Source, pcr_pid: Option<u16>) -> Option<Bytes> {
		let queued = (self.jitter.held(&()))
			.take_while(|held| held.source.number == source.number)
			.map(|held| (Some(held.frame.timestamp), &held.frame.payload[..]));
		// The clock holds what was read after all of that, from the publisher being read.
		let reading = (source.number == self.takeovers).then(|| self.clock.held());
		let buffered: Vec<_> = queued.chain(reading.into_iter().flatten()).collect();
		let last = buffered.iter().filter_map(|(timestamp, _)| *timestamp).next_back();
		let settled = last
			.and_then(|last| last.checked_sub(frame.timestamp).ok())
			.and_then(|span| Duration::try_from(span).ok())
			.is_some_and(|span| span >= SPREAD);
		let payloads = std::iter::once(&frame.payload[..]).chain(buffered.into_iter().map(|(_, payload)| payload));
		self.sent.markers(pcr_pid, payloads, settled)
	}

	/// Shed what a stalled reader fell more than half the delay behind on: every object due by
	/// now, which would otherwise go out at once, carrying on with the objects still to come.
	///
	/// It is behind by how long the jitter buffer's front has been overdue since a read last
	/// found nothing due. Once the input has ended, the tail goes out late if it must: the end of
	/// the stream is not a missed deadline. Under no delay every object is due as it arrives.
	/// Returns whether it shed.
	fn shed(&mut self) -> bool {
		if self.delay.is_zero() || self.playback == Some(Playback::Recording) || !matches!(self.feed, Feed::Reading) {
			return false;
		}
		let (Some(caught_up), Some(due)) = (self.caught_up, self.jitter.front_deadline()) else {
			return false;
		};
		let now = kio::clock::now();
		let behind = now.saturating_duration_since(due.max(caught_up));
		if behind <= self.delay / 2 {
			return false;
		}
		tracing::warn!(?behind, "MPEG-TS passthrough output fell behind its source, shedding");
		self.jitter.shed(now);
		// The next object read follows what was shed, so nothing spreads up to it.
		self.lost = true;
		true
	}

	/// Acquire the pending identity, if any, and stop reading the current one once the pending
	/// one delivers a group start or the follow runs out. The switch happens once what the
	/// current one read has gone out ([`Self::switch_clock`]).
	fn poll_pending(&mut self, waiter: &kio::Waiter) -> crate::Result<()> {
		let Some(pending) = self.pending.as_mut() else {
			return Ok(());
		};
		if let Err(rejected) = pending.poll(self.format, self.delay, waiter) {
			return self.reject_pending(rejected);
		}
		let ready = pending.first.is_some();
		let until = pending.until;
		match &self.feed {
			Feed::Reading => {
				let expired = poll_deadline(&mut self.follow_timer, until, waiter).is_ready();
				if ready || expired {
					if let Some(track) = self.track.as_mut() {
						track.source.stop();
					}
					self.catalog = None;
					self.feed = Feed::Switching {
						resume_clock: false,
						clean: false,
					};
				}
			}
			Feed::Ended | Feed::Left(_) if ready => {
				self.feed = Feed::Switching {
					resume_clock: false,
					clean: matches!(self.feed, Feed::Ended),
				};
			}
			// The current identity's return gives way to the replacement.
			&Feed::Switching {
				resume_clock: true,
				clean,
			} => {
				self.resume = None;
				self.feed = Feed::Switching {
					resume_clock: false,
					clean,
				};
			}
			Feed::Ended | Feed::Left(_) | Feed::Switching { .. } => {}
		}
		Ok(())
	}

	/// Drop the pending identity, which will not take over. One that went or ended leaves the
	/// current identity playing, or ending as it would have if it stopped for it; any other
	/// failure fails the release.
	fn reject_pending(&mut self, rejected: Rejected) -> crate::Result<()> {
		let left = match rejected {
			Rejected::Failed(err) if !super::follower::left(&err) => return Err(err),
			Rejected::Failed(err) => Some(err),
			Rejected::Ended => None,
		};
		tracing::warn!(err = ?left, "replacement went before it served, keeping the current identity");
		self.pending = None;
		self.follow_timer = None;
		match self.feed {
			Feed::Reading => self.source.priority(0)?,
			// The current identity's input already stopped for it.
			Feed::Switching {
				resume_clock: false, ..
			} => {
				self.feed = match left {
					Some(err) => Feed::Left(err),
					None => Feed::Ended,
				}
			}
			Feed::Switching { .. } | Feed::Ended | Feed::Left(_) => {}
		}
		Ok(())
	}

	fn fill(&mut self, waiter: &kio::Waiter) -> crate::Result<()> {
		while let Some(track) = self.track.as_mut() {
			if self.jitter.full(&(), waiter) {
				if matches!(self.feed, Feed::Reading) {
					let _ = track.source.poll_received(waiter);
				}
				break;
			}
			let mut ready = self.clock.next(self.delay.is_zero())?;
			if ready.is_none() && !matches!(self.feed, Feed::Reading) {
				let clean = matches!(self.feed, Feed::Ended | Feed::Switching { clean: true, .. });
				if !clean && self.clock.discard_unclocked() {
					self.gaps += 1;
				}
				self.clock.finish()?;
				ready = self.clock.next(self.delay.is_zero())?;
			}
			if let Some(Timed {
				frame,
				arrived,
				read,
				restart,
				after_loss,
				delivered,
				provisional,
				pcr_pid,
			}) = ready
			{
				// Judge lateness by when the object landed, including time spent waiting for a PCR.
				let lost = std::mem::take(&mut self.lost);
				let arrived = arrived.max(self.subscribed);
				let restart = self.restarts + restart;
				let arrival = Arrival {
					arrived,
					read,
					deadline_floor: provisional.then(|| arrived.saturating_add(self.delay)),
					decode: frame.timestamp.try_into()?,
					restart,
					sync: frame.keyframe || (self.released && self.discontinuity >= self.joined),
					leading: false,
					bytes: frame.payload.len(),
					delivered,
					item: Held {
						frame,
						after_loss: after_loss || lost,
						pcr_pid,
						restart,
						source: seam::Source {
							number: self.takeovers,
							identity: self.identity.clone(),
						},
						bill: track.source.bill(),
					},
				};
				if self.jitter.push((), arrival)? == Push::Late {
					self.lost = true;
					tracing::warn!(track = %track.name, dropped = self.jitter.dropped(), "object missed its deadline; dropped");
				}
				continue;
			}
			if !matches!(self.feed, Feed::Reading) {
				break;
			}
			match track.source.poll_event(waiter) {
				Poll::Ready(Ok(Some(Event::Frame { frame, arrived }))) => {
					let skipped = track.source.skips();
					let after_loss = skipped != self.skipped;
					self.skipped = skipped;
					self.clock.push(frame, arrived, after_loss, track.source.take_heard())?;
				}
				Poll::Ready(Ok(Some(Event::Cut { .. }))) => self.clock.loss()?,
				Poll::Ready(Ok(Some(Event::GroupEnd | Event::FrameEnd { .. }))) => {}
				Poll::Ready(Ok(None)) => self.feed = Feed::Ended,
				Poll::Ready(Err(err)) => self.leave(err)?,
				Poll::Pending => {
					if !self.extrapolate(waiter)? {
						break;
					}
				}
			}
		}
		Ok(())
	}

	fn extrapolate(&mut self, waiter: &kio::Waiter) -> crate::Result<bool> {
		let Some((timestamp, item)) = self.clock.estimate()? else {
			self.estimate_timer = None;
			return Ok(false);
		};
		let mut deadline = self
			.jitter
			.projected(&(), self.restarts + item.restart, timestamp.try_into()?)
			.unwrap_or_else(|| item.read.saturating_add(self.delay));
		if !self.clock.has_rate() {
			deadline = deadline.max(item.arrived.max(self.subscribed).saturating_add(self.delay));
		}
		if poll_deadline(&mut self.estimate_timer, deadline, waiter).is_pending() {
			return Ok(false);
		}
		self.clock.extrapolate(timestamp);
		Ok(true)
	}

	/// The catalog or track failed with `err`. Only a publisher that left is survivable: reading
	/// stops at once, what the jitter buffer holds goes out on its clock, and then the release
	/// reports `err`, so a [`Follower`](super::Follower) waits for a return only once the output
	/// before the gap has gone out, rather than leaving it buffered to go out late behind the gap.
	fn leave(&mut self, err: crate::Error) -> crate::Result<()> {
		if !super::follower::left(&err) {
			return Err(err);
		}
		self.catalog = None;
		self.feed = Feed::Left(err);
		Ok(())
	}

	/// Choose the first supported whole-stream track in catalog order.
	fn target(
		format: CatalogFormat,
		catalog: &Catalog<super::Ext>,
		msfts: &[moq_msf::Track],
		base: &moq_net::Path,
	) -> crate::Result<Option<Target>> {
		match format {
			CatalogFormat::Hang => {
				catalog.ext.mpegts.validate_catalog(catalog, base)?;
				Ok(catalog.ext.mpegts.passthrough.as_ref().map(|track| Target {
					path: base.clone(),
					name: track.track.clone(),
					pcr_pid: track.pcr_pid,
					program: None,
				}))
			}
			CatalogFormat::Msf => {
				let track = msfts.iter().find(|track| {
					track.mpeg2ts_packet_size == Some(188)
						&& matches!(
							track.mpeg2ts_mode.as_deref(),
							Some("unmodified-program" | "unmodified-multiplex")
						)
				});
				let Some(track) = track else {
					if msfts.is_empty() {
						return Ok(None);
					}
					return Err(unsupported!("the MSF catalog has no unmodified 188-byte MPEG-TS track").into());
				};
				let path = match &track.namespace {
					Some(namespace) => {
						let path = moq_net::Path::new(namespace)
							.map_err(|_| unsupported!("invalid MSF namespace `{namespace}`"))?;
						if crate::catalog::msf::names_catalog(&path, base) {
							base.clone()
						} else {
							path
						}
					}
					None => base.clone(),
				};
				Ok(Some(Target {
					path,
					name: track.name.clone(),
					pcr_pid: track.mpeg2ts_pcr_pid,
					program: track.mpeg2ts_program_number,
				}))
			}
		}
	}

	fn update_catalog(&mut self, target: Option<Target>, catalog: &Catalog<super::Ext>) -> crate::Result<()> {
		let Some(target) = target else {
			if self.track.is_none() {
				refuse_demultiplexed(catalog)?;
			}
			return Ok(());
		};
		self.clock.declare(target.pcr_pid, target.program)?;
		match &self.track {
			// A returning identity resumes its cursor; a new identity starts at its live edge.
			None => {
				self.track = Some(Track::subscribe(
					&self.source,
					target,
					self.delay,
					self.resume.take(),
					self.playback,
				));
				self.subscribed = kio::clock::now();
			}
			Some(track) => track.check(&target)?,
		}
		Ok(())
	}

	fn switch_clock(&mut self, resume_clock: bool) -> crate::Result<()> {
		if let Some(track) = self.track.take() {
			self.gaps += track.source.skips();
		}
		self.skipped = 0;
		self.estimate_timer = None;
		if resume_clock {
			self.clock.loss()?;
		} else {
			self.lost = true;
			self.restarts += self.clock.restarts + 1;
			self.clock = Clock::default();
		}
		self.feed = Feed::Reading;
		if let Some(pending) = self.pending.take() {
			self.take_over(pending)?;
		}
		Ok(())
	}

	/// Carry on into `pending`, which delivered a group start, on the fresh clock
	/// [`Self::switch_clock`] opened.
	fn take_over(&mut self, pending: Pending) -> crate::Result<()> {
		let Pending {
			source,
			identity,
			catalog,
			cataloged,
			declared,
			track,
			subscribed,
			first,
			..
		} = pending;
		let (Some(mut track), Some((frame, arrived))) = (track, first) else {
			unreachable!("only a pending identity that delivered a group start takes over");
		};
		tracing::info!(track = %track.name, identity = ?identity, "the replacement took over the release");
		self.source = source;
		self.identity = identity;
		self.takeovers += 1;
		self.playback = pending.playback;
		self.jitter
			.set_playback(self.playback.expect("a pending identity delivered its first object"));
		self.catalog = catalog;
		self.cataloged = cataloged;
		self.resume = None;
		self.follow_timer = None;
		self.joined = self.restarts;
		if let Some((pcr_pid, program)) = declared {
			self.clock.declare(pcr_pid, program)?;
		}
		self.skipped = track.source.skips();
		self.subscribed = subscribed;
		let delivered = track.source.take_heard();
		self.track = Some(track);
		self.clock.push(frame, arrived, false, delivered)
	}
}

impl Track {
	/// Resume a returning identity, or start at the live edge until the initial answer
	/// establishes that we can read the entire recording.
	fn subscribe(
		source: &crate::Source,
		target: Target,
		delay: Duration,
		resume: Option<Resume>,
		playback: Option<Playback>,
	) -> Self {
		let Target { path, name, .. } = target;
		let source = ExportSource::for_mpeg2ts(source, &name, path.clone(), export::subscribed(delay));
		let source = export::delivery(source, delay, playback);
		let source = match resume {
			Some(resume) => source.resuming(&resume),
			None => export::at_edge(source, playback),
		};
		Self { path, name, source }
	}

	/// Choose once before reading even the first PCR. A finished catalog lets the
	/// track start directly in history, without sending a live subscription.
	fn poll_playback(&mut self, ended: bool, delay: Duration, waiter: &kio::Waiter) -> Poll<crate::Result<Playback>> {
		if std::task::ready!(self.source.poll_recording(ended, waiter))? {
			self.source.replay();
			Poll::Ready(Ok(Playback::Recording))
		} else {
			self.source.confirm_live(delay);
			Poll::Ready(Ok(Playback::Live))
		}
	}

	/// Refuse a catalog that moved the track being read.
	fn check(&self, target: &Target) -> crate::Result<()> {
		if self.name != target.name || self.path != target.path {
			return Err(unsupported!("the passthrough track moved from `{}` to `{}`", self.name, target.name).into());
		}
		Ok(())
	}
}

impl Pending {
	/// Read the catalog for the track, then the track up to its first group start, failing as
	/// the identity goes or ends before delivering one.
	fn poll(&mut self, format: CatalogFormat, delay: Duration, waiter: &kio::Waiter) -> Result<(), Rejected> {
		while let Some(catalog) = self.catalog.as_mut() {
			match catalog.poll_next(waiter) {
				Poll::Ready(Ok(Some(snapshot))) => {
					self.cataloged = true;
					let target = Release::target(format, &snapshot.value, catalog.mpeg2ts(), self.source.path())
						.map_err(Rejected::Failed)?;
					let Some(target) = target else {
						if self.track.is_none() {
							refuse_demultiplexed(&snapshot.value).map_err(Rejected::Failed)?;
						}
						continue;
					};
					self.declared = Some((target.pcr_pid, target.program));
					match &self.track {
						None => {
							self.track = Some(Track::subscribe(&self.source, target, delay, None, self.playback));
							self.subscribed = kio::clock::now();
						}
						Some(track) => track.check(&target).map_err(Rejected::Failed)?,
					}
				}
				Poll::Ready(Ok(None)) if self.track.is_none() => return Err(Rejected::Ended),
				Poll::Ready(Ok(None)) => self.catalog = None,
				Poll::Ready(Err(err)) => return Err(Rejected::Failed(err)),
				Poll::Pending => {
					if !self.cataloged && self.playback.is_none() && catalog.poll_caught_up(waiter).is_ready() {
						self.playback = Some(Playback::Live);
					}
					break;
				}
			}
		}
		if self.playback.is_none()
			&& let Some(track) = &mut self.track
		{
			match track.poll_playback(self.catalog.is_none(), delay, waiter) {
				Poll::Ready(result) => self.playback = Some(result.map_err(Rejected::Failed)?),
				Poll::Pending => return Ok(()),
			}
		}
		while self.first.is_none()
			&& let Some(track) = self.track.as_mut()
		{
			match track.source.poll_event(waiter) {
				Poll::Ready(Ok(Some(Event::Frame { frame, arrived }))) if frame.keyframe => {
					self.first = Some((frame, arrived));
				}
				// What comes before a group start is no place to join the multiplex.
				Poll::Ready(Ok(Some(_))) => {}
				Poll::Ready(Ok(None)) => return Err(Rejected::Ended),
				Poll::Ready(Err(err)) => return Err(Rejected::Failed(err)),
				Poll::Pending => break,
			}
		}
		Ok(())
	}
}

/// Refuse a broadcast whose catalog names no passthrough track but lists demultiplexed media,
/// which a release cannot write, rather than wait on it for a track that never comes.
fn refuse_demultiplexed(catalog: &Catalog<super::Ext>) -> crate::Result<()> {
	let demultiplexed = !(catalog.video.renditions.is_empty()
		&& catalog.audio.renditions.is_empty()
		&& catalog.text.renditions.is_empty()
		&& catalog.ext.mpegts.tracks.is_empty());
	if demultiplexed {
		return Err(unsupported!("the broadcast is demultiplexed, with no passthrough track to release").into());
	}
	Ok(())
}

pub(super) fn poll_deadline(timer: &mut Option<Pin<Box<Sleep>>>, wake: Instant, waiter: &kio::Waiter) -> Poll<()> {
	if wake <= kio::clock::now() {
		return Poll::Ready(());
	}
	let timer = timer.get_or_insert_with(|| Box::pin(kio::clock::sleep_until(wake)));
	if timer.deadline() != wake {
		timer.as_mut().reset(wake);
	}
	waiter.poll_future(timer.as_mut())
}

struct Target {
	path: moq_net::Path,
	name: String,
	pcr_pid: Option<u16>,
	program: Option<u16>,
}

impl super::follower::sealed::Followed for Release {
	type Ext = super::Ext;

	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Frame>>> {
		Release::poll_next(self, waiter)
	}

	fn cataloged(&self) -> bool {
		match &self.pending {
			Some(pending) => pending.cataloged,
			None => self.cataloged,
		}
	}

	/// The current identity still plays while another is acquired, and what it read still goes
	/// out once it stops.
	fn draining(&self) -> bool {
		matches!(self.feed, Feed::Switching { .. })
			|| (self.pending.is_some() && matches!(self.feed, Feed::Reading))
			|| !self.jitter.is_empty()
			|| self.spread.is_some()
	}

	/// The source of the identity being acquired, if any, else of the one playing.
	fn source(&self) -> &crate::Source {
		self.pending.as_ref().map_or(&self.source, |pending| &pending.source)
	}

	fn identity(&self) -> Option<&moq_net::Identity> {
		match &self.pending {
			Some(pending) => pending.identity.as_ref(),
			None => self.identity.as_ref(),
		}
	}

	/// A publisher that left with another identity acquired is no departure: that one takes over.
	fn departed(&self) -> Option<&crate::Error> {
		match &self.feed {
			Feed::Left(err) if self.pending.is_none() => Some(err),
			_ => None,
		}
	}

	fn depart(&mut self, err: crate::Error) -> crate::Result<()> {
		self.leave(err)
	}

	/// The same identity returning stops reading the old track, drains all received runs on its
	/// clock, and resumes at the cursor. Another identity is acquired while the current one keeps
	/// playing, for up to `follow`, and starts a new clock from its first group start
	/// ([`Release::poll_pending`]).
	fn followed(
		&mut self,
		broadcast: &moq_net::broadcast::Consumer,
		catalog: crate::catalog::Consumer<super::Ext>,
		follow: Duration,
	) -> crate::Result<()> {
		let same = self.identity.is_some() && broadcast.info().identity == self.identity;
		if !same {
			let now = kio::clock::now();
			self.pending = Some(Pending {
				playback: self.playback.and_then(Playback::replacement),
				source: self.source.switched(broadcast),
				identity: broadcast.info().identity.clone(),
				catalog: Some(catalog),
				cataloged: false,
				declared: None,
				track: None,
				subscribed: now,
				first: None,
				until: now.saturating_add(follow),
			});
			self.follow_timer = None;
			return Ok(());
		}
		// The identity playing came back while another was acquired: it carries on instead.
		if self.pending.take().is_some() {
			self.follow_timer = None;
			self.source.priority(0)?;
		}
		self.source.pin(broadcast);
		let resume_clock = !matches!(
			self.feed,
			Feed::Switching {
				resume_clock: false,
				..
			}
		);
		if let Some(track) = self.track.as_mut() {
			if resume_clock {
				self.resume = Some(track.source.resume());
			}
			track.source.stop();
		}
		let clean = matches!(self.feed, Feed::Ended | Feed::Switching { clean: true, .. });
		self.feed = Feed::Switching { resume_clock, clean };
		self.catalog = Some(catalog);
		self.cataloged = false;
		Ok(())
	}

	fn catalog_format(&self) -> CatalogFormat {
		self.format
	}
}
