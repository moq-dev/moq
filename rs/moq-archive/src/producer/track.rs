//! One track's recorder: its runs, in order, into bounded objects.

use std::collections::VecDeque;
use std::ops;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use kio::clock::Instant;
use moq_net::track::{Order, Position, Range, Start, Subscription};
use moq_net::{Timescale, group};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};

use super::budget::{Charge, Claim};
use super::resume::Resumed;
use super::{Config, Held, Recorded, Shared};
use crate::layout::{self, End, Entry, Frame, Object, SkipRecord, SkipSet};
use crate::store::{Stop, WriteResult};
use crate::{Error, ID_MAX, Info, Result, Store};

/// Record each run of the track `name` reported through `queue`, until the queue closes with the
/// broadcast's listing or a finish. Reports the last run's clean end, none when it stopped
/// without finishing, or the stored end when no run recorded anything.
pub(super) async fn record<S: ObjectStore>(
	shared: Arc<Shared<S>>,
	name: String,
	queue: kio::Queue<moq_net::track::Info>,
	stored: Option<Resumed>,
) -> Result<Recorded> {
	let mut track = Track::new(shared, &name, stored)?;
	let mut refused = None;
	let outcome = match track.record(&queue).await {
		Ok(()) => match track.end {
			Some(end) => Held::Finished(end),
			None => Held::Unfinished(track.reached.unwrap_or(Position::new(0, 0))),
		},
		Err(stop) => {
			refused = Some(stop.report(&name)?);
			// Leave the queue closed in the listing map. Even a re-add or Finisher must
			// not resume a refused track or mark its unwritten frames as stored.
			queue.close();
			Held::Refused
		}
	};
	let held = track.info.is_some().then_some(outcome);
	// A run that never got to delete an earlier `end` recorded nothing past it.
	let stored = track.end.filter(|_| track.stored_end);
	Ok(Recorded {
		name,
		held,
		stored,
		refused,
	})
}

/// One of a track's newest stored objects, which each refresh reads back to rewrite.
#[derive(Clone, Copy)]
pub(super) struct Newest {
	pub start: layout::Start,
	/// Its stored size.
	pub size: u64,
}

/// A write owed to the store.
struct Put {
	path: Path,
	bytes: Bytes,
	/// What holding `bytes` costs, released once the write settles.
	_charge: Charge,
}

/// A track's stored properties and when they were last written.
struct Properties {
	info: Info,
	/// `.info` exactly as stored, kept for a rewrite.
	bytes: Bytes,
	/// When `.info` was last written or a refresh last failed, unknown for one this run did
	/// not write.
	written: Option<Instant>,
	/// Whether an object was stored since that write, or since resuming a track holding some.
	owed: bool,
}

struct Track<S> {
	shared: Arc<Shared<S>>,
	name: String,
	dir: Path,
	/// Sibling `.skips/<track>` directory for write-once skip-only records.
	skips_dir: Path,
	/// The stored properties, once read on resume or written.
	info: Option<Properties>,
	timescale: Option<Timescale>,
	/// The first position not stored yet, unknown until something is. It moves past a group
	/// that ended unstored, so it is where reading continues, not where storage ends.
	next: Option<Position>,
	/// Just past the last queued frame or group end, as resume reads it back from the newest
	/// object. Unknown until something is.
	reached: Option<Position>,
	/// The object being filled.
	object: Option<Building>,
	/// All objects holding the newest group, kept and refreshed together.
	newest: Vec<Newest>,
	/// When the oldest of `newest` was queued, which is no later than it was stored, or a refresh
	/// last failed, unknown for resumed ones.
	newest_written: Option<Instant>,
	/// Highest group sequence in `newest`, used to supersede skips once `newest` is superseded.
	newest_last: Option<u64>,
	/// Media objects a newer one superseded, oldest first, with their supersession time and last group.
	superseded: VecDeque<SupersededMedia>,
	/// Highest group sequence of any media object ever superseded (survives media pruning).
	superseded_high: Option<u64>,
	/// Supersession time of the most recently pruned media object.
	pruned_at: Option<Instant>,
	/// Skip-only records tracked by DVR, tied to the media timeline they cover; the highest
	/// sequence (`seq + 1 == next_skip`) is never pruned so `next_skip` stays monotonic on resume.
	retained_skips: Vec<RetainedSkip>,
	/// Highest group sequence flushed into a media object (or loaded on resume).
	flushed_high: Option<u64>,
	/// Next monotonic sequence number for skip-only records.
	next_skip: u64,
	/// Unstored skips not attached inline to `object`, waiting for a following media entry or skip flush.
	skips: SkipSet,
	/// Arrival of the oldest unstored skip in `skips`.
	skips_unstored: Option<Instant>,
	/// Writes owed to the store, in order.
	puts: Vec<Put>,
	/// What `object` and `skips` cost together.
	held: Charge,
	/// The track's place in line for the next frame, only ever while it holds nothing else.
	claim: Option<Claim>,
	end: Option<End>,
	/// Whether an earlier session stored an `end` that a run continuing the track must delete,
	/// or that an expired track left behind, which goes before `.info` is created.
	stored_end: bool,
}

struct SupersededMedia {
	at: Instant,
	/// Lower bound on (or exact) highest group sequence stored in this superseded media object.
	last: u64,
	start: layout::Start,
}

pub(super) fn superseded(seq: u64, next_skip: u64) -> bool {
	seq + 1 < next_skip
}

struct RetainedSkip {
	seq: u64,
	/// Highest skipped key in this record (`run.end - 1` of its last run).
	high: u64,
	/// When the media object covering or following `high` was superseded, if any.
	superseded_at: Option<Instant>,
}

/// S3 Lifecycle's default minimum transition size. Batch small, fast-forwarded groups
/// until there is this much payload or the wall-clock flush is due.
pub(super) const TARGET: usize = 128 * 1024;

/// Room for one maximum *inflated* moq-net frame (group::check_size) and its table.
/// Charge the in-memory slots even for empty frames. These also cover the encoded
/// table: at most four varints per object, three and an end per entry, two per frame
/// or skip. Each varint and the fixed-width end take at most eight bytes.
pub(super) const CEILING: usize = crate::layout::OBJECT_CEILING;
const SKIP: usize = size_of::<ops::Range<u64>>();

struct Building {
	object: Object,
	/// Inline upstream skip runs accumulated for this object (version 3+).
	skips: SkipSet,
	opened: Instant,
	payload: usize,
	/// Allocated frame and entry slots, filled or not, including space for a group end that may
	/// arrive later.
	table: usize,
}

/// The bytes the slots of `vec` grow by to take one more item: none while one is free, and as many
/// again as it has once it is full.
fn growth<T>(vec: &Vec<T>) -> usize {
	match vec.len() < vec.capacity() {
		true => 0,
		false => vec.capacity().max(1) * size_of::<T>(),
	}
}

/// Add `item` to `vec`, returning the bytes its slots grew by, which are what [`growth`] said.
fn append<T>(vec: &mut Vec<T>, item: T) -> usize {
	let before = vec.capacity();
	if vec.len() == before {
		// Not left to `push`, whose growth is unspecified and so could not be charged beforehand.
		vec.reserve_exact(before.max(1));
	}
	vec.push(item);
	(vec.capacity() - before) * size_of::<T>()
}

impl Building {
	/// An object starting at frame `frame_start`, with a slot for its first entry.
	fn new(frame_start: u64, opened: Instant) -> Self {
		let entries = Vec::with_capacity(1);
		Self {
			table: entries.capacity() * size_of::<Entry>(),
			object: Object {
				frame_start,
				entries,
				skips: None,
			},
			skips: SkipSet::default(),
			opened,
			payload: 0,
		}
	}

	fn bytes(&self) -> usize {
		size_of::<Object>() + self.payload + self.table + self.skips.len() * SKIP
	}

	/// What `table` counts, found the slow way.
	fn slots(&self) -> usize {
		let entries = &self.object.entries;
		let frames: usize = entries.iter().map(|entry| entry.frames.capacity()).sum();
		entries.capacity() * size_of::<Entry>() + frames * size_of::<Frame>()
	}

	/// How much `bytes` grows by with a frame of `size` bytes of group `sequence`.
	fn growth(&self, sequence: u64, size: usize) -> usize {
		size + match self.object.entries.last() {
			Some(last) if last.sequence == sequence => growth(&last.frames),
			_ => growth(&self.object.entries) + size_of::<Frame>(),
		}
	}

	/// Cut before a group's first frame, once there is enough payload and time. The clock says
	/// nothing about keyframes, so only the ceiling here and the flush deadline split a group.
	fn cut_before(
		&self,
		sequence: u64,
		index: u64,
		size: usize,
		timestamp: Option<u64>,
		scale: Option<Timescale>,
		config: &Config,
	) -> bool {
		let boundary = self.object.entries.last().is_none_or(|last| last.sequence != sequence);
		// Only the first entry can start past frame 0.
		if boundary && index != 0 {
			return true;
		}
		if self.bytes() + self.growth(sequence, size) > CEILING {
			return true;
		}
		if !boundary || self.payload < TARGET {
			return false;
		}
		// Wall time advances even if timestamps stall or the track is untimed.
		kio::clock::now().saturating_duration_since(self.opened) >= config.duration
			|| matches!((scale, self.object.timestamp(), timestamp), (Some(scale), Some(first), Some(pts))
				if pts.saturating_sub(first) >= units(config.duration, scale))
	}
}

enum Event {
	Skip(ops::Range<u64>),
	Frame(u64, moq_net::Result<Option<moq_net::frame::Frame>>),
	/// The next frame has to wait until what the track holds is stored.
	Full,
	Next(moq_net::Result<Option<group::Consumer>>),
	Timer,
	Finish,
}

impl<S: ObjectStore> Track<S> {
	fn new(shared: Arc<Shared<S>>, name: &str, stored: Option<Resumed>) -> Result<Self> {
		let dir = layout::track_dir(shared.store.prefix(), name)?;
		let skips_dir = layout::track_skips_dir(shared.store.prefix(), name)?;
		// Groups before a configured start are another archive's, so the subscription begins
		// there until this prefix stores a position of its own.
		let start = shared.config.starts.get(name).copied().map(Position::group);
		let held = Charge::new(shared.share.clone());
		let mut track = Self {
			shared,
			name: name.to_string(),
			dir,
			skips_dir,
			info: None,
			timescale: None,
			next: start,
			reached: None,
			object: None,
			newest: Vec::new(),
			newest_written: None,
			newest_last: None,
			superseded: VecDeque::new(),
			superseded_high: None,
			pruned_at: None,
			retained_skips: Vec::new(),
			flushed_high: None,
			next_skip: 0,
			skips: SkipSet::default(),
			skips_unstored: None,
			puts: Vec::new(),
			held,
			claim: None,
			end: None,
			stored_end: false,
		};
		let stored = match stored {
			None => return Ok(track),
			Some(Resumed::Held(stored)) => stored,
			// Only an `end` or surviving `.skips/<track>/` records may remain, and any `end` is
			// never this track's: a refused run returns none.
			Some(Resumed::Gone { stored_end, next_skip }) => {
				track.stored_end = stored_end;
				track.next_skip = next_skip;
				return Ok(track);
			}
			Some(Resumed::Expired(info)) => return Err(Error::NotFound(info.to_string())),
		};

		track.timescale = stored.info.timescale;
		track.info = Some(Properties {
			info: stored.info,
			bytes: stored.info_bytes,
			written: None,
			owed: stored.next.is_some(),
		});
		track.stored_end = stored.end.is_some();
		track.end = stored.end;
		track.next = stored.next.or(track.next);
		track.reached = stored.next;
		track.newest = stored.newest;
		track.newest_last = stored.flushed_high;
		track.flushed_high = stored.flushed_high;
		track.next_skip = stored.next_skip;
		if track.shared.config.dvr.is_some() {
			// Their age is unknown, so their window starts now.
			let now = kio::clock::now();
			track.superseded_high = stored.superseded.last().map(|start| start.group);
			track.superseded = stored
				.superseded
				.into_iter()
				.map(|start| SupersededMedia {
					at: now,
					last: start.group,
					start,
				})
				.collect();
			let superseded_high = track.superseded_high;
			track.retained_skips = stored
				.skips
				.into_iter()
				.map(|skip| RetainedSkip {
					seq: skip.seq,
					high: skip.high,
					superseded_at: superseded_high.is_some_and(|h| skip.high < h).then_some(now),
				})
				.collect();
		}
		Ok(track)
	}

	async fn record(&mut self, queue: &kio::Queue<moq_net::track::Info>) -> WriteResult<()> {
		while let Some(info) = self.idle(queue).await? {
			self.end = self.run(&info).await?;
		}
		// Idle refreshes stop here, so an ended archive expires on schedule.
		self.refresh_end().await
	}

	fn writes_skips(&self) -> bool {
		self.shared.config.version >= 3
	}

	/// Wait for the next run, pruning meanwhile: the queued track info, which the listing keeps
	/// to the newest, or `None` once the listing ended or a finish closed the queue.
	///
	/// A track idles only before its first run or once its subscription ended (finished, removed,
	/// or refused), so nothing new arrives until it is listed again.
	async fn idle(&mut self, queue: &kio::Queue<moq_net::track::Info>) -> WriteResult<Option<moq_net::track::Info>> {
		let mut timer = Timer::default();
		loop {
			// The queue first: once it closes, the broadcast ended or a finish asked, and nothing
			// is refreshed anymore.
			let popped = kio::wait(|waiter| {
				if let Poll::Ready(popped) = queue.poll_pop(waiter) {
					return Poll::Ready(Some(popped));
				}
				// A finish closes the queue next.
				if self.shared.poll_finish(waiter).is_ready() {
					return Poll::Pending;
				}
				let due = [self.prune_at(), self.refresh_at(kio::clock::now())];
				timer.poll(due, waiter).map(|()| None)
			})
			.await;
			match popped {
				Some(Ok(info)) => return Ok(Some(info)),
				Some(Err(kio::Closed)) => return Ok(None),
				None => {
					self.prune().await?;
					self.refresh().await?;
				}
			}
		}
	}

	/// Delete the track's stored `end`, if any.
	async fn forget_end(&self) -> WriteResult<()> {
		let path = crate::path::push(&self.dir, layout::TRACK_END)?;
		// scan:allow(error-branch, api): an object already gone or already written is success for an idempotent store
		match self.shared.store.inner().delete(&path).await {
			Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
			Err(err) => Err(err.into()),
		}
	}

	/// Store the track's properties before its first object, refusing ones that changed.
	async fn properties(&mut self, source: &moq_net::track::Info) -> WriteResult<()> {
		let info = Info::new(source.priority, source.timescale)?;
		if let Some(Properties { info: existing, .. }) = &self.info {
			if existing.priority != info.priority {
				return Err(Error::Priority {
					existing: existing.priority,
					intended: info.priority,
				}
				.into());
			}
			if existing.timescale != info.timescale {
				return Err(Error::TimescaleMismatch {
					existing: existing.timescale,
					intended: info.timescale,
				}
				.into());
			}
		} else {
			// An expired track's surviving `end` goes first, so it never stands beside the new
			// `.info` as this track's end.
			if self.stored_end {
				self.forget_end().await?;
				self.stored_end = false;
			}
			let mode = self.shared.config.put_mode();
			let now = kio::clock::now();
			let (bytes, created) = self.shared.store.put_info(&self.name, &info, mode).await?;
			self.info = Some(Properties {
				info,
				bytes,
				// One already there was written at an unknown time.
				written: created.then_some(now),
				owed: false,
			});
		}
		self.timescale = source.timescale;
		Ok(())
	}

	/// When a refresh is due: an interval after the oldest write among `.info` and the newest
	/// objects, or `now` when one's age is unknown. Not while a frame is in line for room, which
	/// would lose its place to each refresh: the refresh gets in line once that frame is read.
	fn refresh_at(&self, now: Instant) -> Option<Instant> {
		if self.claim.is_some() {
			return None;
		}
		let interval = self.shared.config.info_refresh?;
		let properties = self.info.as_ref()?;
		let oldest = match self.newest.is_empty() {
			true => properties.written,
			false => properties.written.zip(self.newest_written).map(|(a, b)| a.min(b)),
		};
		Some(oldest.map_or(now, |at| at.saturating_add(interval)))
	}

	/// Rewrite `.info` and the newest objects together once
	/// [`Config::info_refresh`](super::Config::info_refresh) says they are due, so a track keeps
	/// them, idle or not. Each rewrite is the exact stored bytes, so `.info` keeps every member
	/// they hold, even ones a newer writer added; neither `.info` nor an object ever changes for
	/// its key, so a rewrite replaces nothing. Each object is read back from the store for it, in
	/// room charged beforehand.
	///
	/// A store failure is logged and waits out an interval like a success, so it neither stops
	/// the track's recording nor leaves the timer due.
	async fn refresh(&mut self) -> WriteResult<()> {
		let now = kio::clock::now();
		if !self.refresh_due(now) {
			return Ok(());
		}
		let charge = match self.shared.share.try_charge(self.reread()) {
			Some(charge) => charge,
			None => {
				// Wait only while holding nothing. What this stores may supersede what was due.
				self.close()?;
				self.flush_skips(now)?;
				self.write().await?;
				if !self.refresh_due(now) {
					return Ok(());
				}
				let mut claim = self.shared.share.claim(self.reread());
				let charge = kio::wait(|waiter| {
					if self.shared.poll_finish(waiter).is_ready() {
						return Poll::Ready(None);
					}
					claim.poll(waiter).map(Some)
				})
				.await;
				match charge {
					Some(charge) => charge,
					// Nothing is refreshed past a finish.
					None => return Ok(()),
				}
			}
		};
		let done = self.rewrite(kio::clock::now()).await;
		drop(charge);
		match done {
			Err(Stop::Track(err)) => {
				tracing::warn!(track = %self.name, %err, "archive refresh failed");
				// From the failure, not the attempt: the store's own retries can outlast an interval.
				let failed = Some(kio::clock::now());
				if let Some(properties) = &mut self.info {
					properties.written = failed;
				}
				self.newest_written = failed;
				Ok(())
			}
			done => done,
		}
	}

	fn refresh_due(&self, now: Instant) -> bool {
		self.refresh_at(now).is_some_and(|at| at <= now)
	}

	/// The most a refresh holds: it rewrites the newest objects one at a time.
	fn reread(&self) -> usize {
		let costs = self.newest.iter().map(|newest| Store::<S>::rewrite_cost(newest.size));
		costs.max().unwrap_or(0)
	}

	/// Rewrite `.info` and the newest objects, as [`refresh`](Self::refresh) does once due.
	async fn rewrite(&mut self, now: Instant) -> WriteResult<()> {
		// `.info` first: a crash between leaves the objects older, so they expire before the
		// `.info` that vouches for them, never after it.
		self.rewrite_info(now).await?;
		for newest in &self.newest {
			let path = crate::path::push(&self.dir, &newest.start.name()?)?;
			self.shared.store.rewrite(&path, newest.size).await?;
		}
		self.newest_written = Some(now);
		Ok(())
	}

	/// Under refresh, rewrite `.info` before the track's end if an object was stored since its
	/// last write, so it is no older than the newest object. A store failure is only logged, as
	/// for any refresh: every frame is stored, so the track still gets its end.
	async fn refresh_end(&mut self) -> WriteResult<()> {
		let owed = self.info.as_ref().is_some_and(|properties| properties.owed);
		if self.shared.config.info_refresh.is_none() || !owed {
			return Ok(());
		}
		match self.rewrite_info(kio::clock::now()).await {
			Err(Stop::Track(err)) => {
				tracing::warn!(track = %self.name, %err, "archive refresh failed");
				Ok(())
			}
			done => done,
		}
	}

	/// Rewrite `.info` with its exact stored bytes.
	async fn rewrite_info(&mut self, now: Instant) -> WriteResult<()> {
		let Some(properties) = &mut self.info else {
			return Ok(());
		};
		let path = crate::path::push(&self.dir, layout::TRACK_INFO)?;
		let payload = PutPayload::from(properties.bytes.clone());
		self.shared.store.inner().put(&path, payload).await?;
		properties.written = Some(now);
		properties.owed = false;
		Ok(())
	}

	/// Record one subscription until its groups end, returning its clean end, if it had one.
	async fn run(&mut self, info: &moq_net::track::Info) -> WriteResult<Option<End>> {
		// History, never a live join: every group from the floor on is delivered or resolved by the
		// publisher, bounded only by its max age, so nothing expires for staleness here.
		let range = match self.next {
			Some(next) => Range::from(Start::Time(next.group)),
			None => Range::ALL,
		};
		let subscription = Subscription::default().with_ranges([range.with_order(Order::Ascending)]);

		let subscribed = match self.shared.broadcast.track(&self.name) {
			Ok(track) => {
				let mut subscribe = std::pin::pin!(track.subscribe(subscription));
				kio::wait(|waiter| {
					if self.shared.poll_finish(waiter).is_ready() {
						return Poll::Ready(None);
					}
					waiter.poll_future(subscribe.as_mut()).map(Some)
				})
				.await
			}
			Err(err) => Some(Err(err)),
		};
		let subscriber = match subscribed {
			// Finished before the run began, so the track stays as it was.
			None => return Ok(self.end),
			Some(Ok(subscriber)) => subscriber,
			Some(Err(_)) => {
				// The track keeps its `.info`, and a refused run that recorded nothing keeps the
				// end the track already had.
				self.properties(info).await?;
				return Ok(self.end);
			}
		};
		// The listing's info may describe an identity the name no longer resolves to, so the
		// subscribed one's properties are what its frames are stored under.
		self.properties(subscriber.info()).await?;
		// This run continues the track, so an end an earlier session stored no longer stands: one
		// left behind by a recorder dropped mid-run could seal the archive short of what it holds.
		if self.stored_end {
			self.forget_end().await?;
			self.stored_end = false;
		}

		// Groups in key order: one the track still owes is waited for until the publisher resolves
		// it, and one it skipped or dropped costs nothing.
		let mut ordered = subscriber.ordered();
		// The group being stored, frame by frame.
		let mut current: Option<Box<group::Consumer>> = None;
		// Whether the skip channel can still yield runs.
		let mut skips_open = self.writes_skips();
		// Whether the groups ended with an error, or a finish stopped reading them.
		let mut stopped = false;
		let mut timer = Timer::default();
		loop {
			self.flush_due(kio::clock::now())?;
			self.recharge();
			self.write().await?;
			// After the owed writes, so every newest object it rewrites is stored already.
			self.refresh().await?;
			self.prune().await?;

			let event = kio::wait(|waiter| {
				// Ahead of every read: nothing read after the finish is stored.
				if self.shared.poll_finish(waiter).is_ready() {
					return Poll::Ready(Event::Finish);
				}
				// Start an empty object with a ready frame before competing for a skip
				// slot. Otherwise a gap before every group costs an extra turn through
				// the budget queue, during which another refresh can come due.
				let mut read = |track: &mut Self, ordered: &mut moq_net::track::Ordered| match current.as_mut() {
					Some(group) => track.poll_frame(group, waiter),
					None => ordered.poll_next_group(waiter).map(Event::Next),
				};
				let empty = self.object.is_none() && self.skips.is_empty();
				if empty && let Poll::Ready(event) = read(self, &mut ordered) {
					return Poll::Ready(event);
				}
				if skips_open && self.claim.is_none() {
					match ordered.poll_next_skip(waiter) {
						Poll::Ready(Some(run)) => return Poll::Ready(Event::Skip(run)),
						Poll::Ready(None) => skips_open = false,
						Poll::Pending => {}
					}
				}
				if !empty && let Poll::Ready(event) = read(self, &mut ordered) {
					return Poll::Ready(event);
				}
				// After the reads, which settle whether a frame in line puts off the refresh.
				let due = [
					self.flush_at(),
					self.skips_flush_at(),
					self.prune_at(),
					self.refresh_at(kio::clock::now()),
				];
				timer.poll(due, waiter).map(|()| Event::Timer)
			})
			.await;

			let now = kio::clock::now();
			match event {
				Event::Skip(run) => {
					if !self.record_skip(run, now).await? {
						stopped = true;
						break;
					}
				}
				Event::Frame(index, read) => self.frame(&mut current, index, read, now)?,
				// Skips of their own only once no object is left to make room with.
				Event::Full if self.object.is_some() => self.close()?,
				Event::Full => self.flush_skips(now)?,
				// A time start names the containing group, so a resumed read can hand back the group
				// it last stored whole, keyed below where it resumes: that group is already stored.
				Event::Next(Ok(Some(group))) if self.next.is_some_and(|next| group.start < next.group) => {}
				Event::Next(Ok(Some(group))) => {
					let start = group.start;
					// A resumed group continues after its stored frames. The clamp also starts a
					// group whose head is held elsewhere at its first frame, rather than lagging
					// behind it.
					let stored = self
						.next
						.filter(|next| next.group == start)
						.map_or(0, |next| next.frame);
					let group = Box::new(group.with_range(stored..));
					current = Some(group);
				}
				Event::Next(Ok(None)) => break,
				Event::Next(Err(_)) | Event::Finish => {
					stopped = true;
					break;
				}
				Event::Timer => {}
			}
		}

		// Nothing is read from here on, so the next frame's place in line goes to another track.
		self.claim = None;

		// A track that stopped without finishing stores no end. A finish marks it later, where
		// storage reached.
		let mut end = match stopped {
			true => None,
			false => kio::wait(|waiter| ordered.poll_finished(waiter))
				.await
				.ok()
				.map(|end| End::Finish(end.into())),
		};
		if skips_open && !stopped {
			let now = kio::clock::now();
			let noop = kio::Waiter::noop();
			while let Poll::Ready(Some(run)) = ordered.poll_next_skip(&noop) {
				if !self.record_skip(run, now).await? {
					end = None;
					break;
				}
				self.flush_due(now)?;
				self.recharge();
				self.write().await?;
			}
		}
		self.close()?;
		self.flush_skips(kio::clock::now())?;
		self.write().await?;
		Ok(end)
	}

	/// Read the next frame of `group` once its payload is charged for, or ask to store what the
	/// track holds first, when the frame has to start another object or finds no room.
	///
	/// A track waits in line only while it holds nothing: one that kept its object while waiting
	/// could keep the room from the track ahead of it, which waits on it in turn.
	fn poll_frame(&mut self, group: &mut group::Consumer, waiter: &kio::Waiter) -> Poll<Event> {
		let index = group.index();
		let next = match group.poll_peek_frame(waiter) {
			Poll::Ready(Ok(Some(next))) => next,
			ended => {
				// Nothing to take a place in line for.
				self.claim = None;
				return ended.map(|ended| Event::Frame(index, ended.map(|_| None)));
			}
		};
		let size = next.size as usize;
		let growth = match &self.object {
			Some(building) => {
				// A frame that fails to convert is refused once read.
				let timestamp = self.stamp(next.timestamp).ok().flatten();
				let (scale, config) = (self.timescale, &self.shared.config);
				if building.cut_before(group.start, index, size, timestamp, scale, config) {
					return Poll::Ready(Event::Full);
				}
				building.growth(group.start, size)
			}
			None => size_of::<Object>() + size_of::<Entry>() + size_of::<Frame>() + size,
		};
		if self.object.is_some() || !self.skips.is_empty() {
			// The frame's group and the object's start can each split a pending run.
			if self.claim.is_some() || !self.held.try_grow(growth + 2 * SKIP) {
				return Poll::Ready(Event::Full);
			}
		} else {
			let share = &self.shared.share;
			let claim = Claim::for_frame(&mut self.claim, growth, |bytes| share.claim(bytes));
			let charge = ready!(claim.poll(waiter));
			self.claim = None;
			self.held.join(charge);
		}
		let read = group.poll_read_frame(waiter);
		if read.is_pending() {
			// The cache evicted it since the peek. Hold no room until it is back.
			self.recharge();
		}
		read.map(|read| Event::Frame(index, read))
	}

	/// What `object` and `skips` cost.
	fn cost(&self) -> usize {
		self.object.as_ref().map_or(0, Building::bytes) + self.skips.len() * SKIP
	}

	/// Release what `held` has beyond what the track still holds.
	fn recharge(&mut self) {
		let cost = self.cost();
		debug_assert!(
			self.held.bytes() >= cost,
			"{} of {cost} bytes charged",
			self.held.bytes()
		);
		self.held.shrink_to(cost);
	}

	/// Store the frame read at `index` of the group being stored, or move past that group once it
	/// ended, cleanly or not (aborted, or past the publisher's max age), keeping what it stored.
	fn frame(
		&mut self,
		current: &mut Option<Box<group::Consumer>>,
		index: u64,
		read: moq_net::Result<Option<moq_net::frame::Frame>>,
		now: Instant,
	) -> Result<()> {
		let group = current.as_ref().expect("reading a group");
		let sequence = group.start;
		match read {
			Ok(Some(frame)) => {
				let frame = Frame {
					timestamp: self.stamp(frame.timestamp)?,
					payload: frame.payload,
				};
				self.push(sequence, index, frame, now);
				self.next = Some(Position::new(sequence, index + 1));
			}
			ended => {
				if ended.is_ok()
					&& let Some(end) = group.end()
					&& index > 0 && self.next == Some(Position::new(sequence, index))
				{
					self.group_end(sequence, index, end)?;
				}
				if let Err(err) = ended {
					tracing::debug!(track = %self.name, sequence, %err, "group ended early");
				}
				*current = None;
				self.next = Some(Position::group(sequence + 1));
			}
		}
		Ok(())
	}

	/// Add the end to the last run in memory, or write it at the next index if that run flushed.
	fn group_end(&mut self, sequence: u64, index: u64, end: u64) -> Result<()> {
		if let Some(building) = &mut self.object
			&& let Some(entry) = building.object.entries.last_mut()
			&& entry.sequence == sequence
		{
			entry.end = Some(end);
		} else {
			let object = Object {
				frame_start: index,
				entries: vec![Entry {
					sequence,
					frames: Vec::new(),
					end: Some(end),
				}],
				skips: self.writes_skips().then(Vec::new),
			};
			// A few bytes, written at once.
			self.queue(&object, Charge::new(self.shared.share.clone()))?;
		}
		Ok(())
	}

	/// A frame's timestamp in the track's timescale, which it carries exactly when timed.
	fn stamp(&self, timestamp: moq_net::Timestamp) -> Result<Option<u64>> {
		match (timestamp.scale(), self.timescale) {
			(Some(_), Some(timescale)) => Ok(Some(timestamp.convert(timescale).map_err(|_| Error::Timing)?.value())),
			// A scale-less frame's timestamp is its group's key, which the entry already stores.
			(None, None) => Ok(None),
			_ => Err(Error::Timing),
		}
	}

	/// Record one upstream skip run: inline in the open object when valid, otherwise queued for
	/// the next media entry or a skip-only record.
	/// Returns false when a finish interrupts admission. Only this one range is read ahead.
	async fn record_skip(&mut self, run: ops::Range<u64>, now: Instant) -> WriteResult<bool> {
		let end = run.end.min(ID_MAX + 1);
		if run.start >= end {
			return Ok(true);
		}
		// The parts on either side of an open object may both need a skip-only record.
		// As for frames, settle every held write before waiting for room. Once the object
		// has been stored, the whole run needs just one slot.
		debug_assert!(self.claim.is_none());
		let sides = if self.object.is_some() { 2 } else { 1 };
		if !self.held.try_grow(sides * SKIP) {
			self.close()?;
			self.flush_skips(now)?;
			self.write().await?;
			debug_assert_eq!(self.held.bytes(), 0);
			let Some(charge) = self.shared.charge(SKIP).await else {
				return Ok(false);
			};
			self.held.join(charge);
		}
		// Removing covered media keys can split a late run once per entry.
		if let Some(building) = &self.object {
			let split = (building.object.entries.len() + 1) * SKIP;
			if building.bytes() + split > CEILING || !self.held.try_grow(split) {
				self.close()?;
			}
		}
		let run = run.start..end;
		let flushed_floor = self.flushed_high.map_or(0, |h| h.saturating_add(1));

		if let Some(building) = &mut self.object {
			let first = building.object.entries[0].sequence;
			let last = building.object.entries.last().expect("building has entries").sequence;
			let inline_min = match building.object.frame_start > 0 {
				true => flushed_floor.max(first.saturating_add(1)),
				false => flushed_floor,
			};
			if run.start < inline_min {
				self.skips.insert(run.start..run.end.min(inline_min));
				self.skips_unstored.get_or_insert(now);
			}
			let mid_start = run.start.max(inline_min);
			let mid_end = run.end.min(last);
			if mid_start < mid_end {
				building.skips.insert(mid_start..mid_end);
				let entries = &building.object.entries;
				let first = entries.partition_point(|entry| entry.sequence < mid_start);
				for entry in entries[first..].iter().take_while(|entry| entry.sequence < mid_end) {
					building.skips.remove(entry.sequence..entry.sequence.saturating_add(1));
				}
			}
			let tail_start = run.start.max(last.saturating_add(1));
			if tail_start < run.end {
				self.skips.insert(tail_start..run.end);
				self.skips_unstored.get_or_insert(now);
			}
		} else {
			self.skips.insert(run);
			self.skips_unstored.get_or_insert(now);
		}
		Ok(true)
	}

	/// Append one frame of `sequence`, which [`poll_frame`](Self::poll_frame) found room for.
	fn push(&mut self, sequence: u64, index: u64, frame: Frame, now: Instant) {
		let writes_skips = self.writes_skips();
		let building = self.object.get_or_insert_with(|| Building::new(index, now));
		building.payload += frame.payload.len();
		match building.object.entries.last_mut() {
			Some(last) if last.sequence == sequence => building.table += append(&mut last.frames, frame),
			_ => {
				let frames = vec![frame];
				building.table += frames.capacity() * size_of::<Frame>();
				let entry = Entry {
					sequence,
					frames,
					end: None,
				};
				building.table += append(&mut building.object.entries, entry);
				if writes_skips {
					self.skips.remove(sequence..sequence.saturating_add(1));
					let flushed_floor = self.flushed_high.map_or(0, |h| h.saturating_add(1));
					let inline_min = match building.object.frame_start > 0 {
						true => flushed_floor.max(building.object.entries[0].sequence.saturating_add(1)),
						false => flushed_floor,
					};
					// Leave skips for a skip-only PUT when they might overflow this object.
					if building.bytes() + self.skips.len() * SKIP <= CEILING {
						for run in self.skips.take_range(inline_min..sequence) {
							building.skips.insert(run);
						}
					}
					if self.skips.is_empty() {
						self.skips_unstored = None;
					}
				}
			}
		}
	}

	/// When the object's oldest frame is due in the store.
	fn flush_at(&self) -> Option<Instant> {
		Some(self.object.as_ref()?.opened.saturating_add(self.shared.config.flush))
	}

	/// When the oldest unstored skip is due in a skip-only record.
	fn skips_flush_at(&self) -> Option<Instant> {
		Some(self.skips_unstored?.saturating_add(self.shared.config.flush))
	}

	/// Store the object once its oldest frame is due, and any unstored skips once due.
	fn flush_due(&mut self, now: Instant) -> Result<()> {
		if self.object.as_ref().is_some_and(|building| building.bytes() >= CEILING)
			|| self.flush_at().is_some_and(|at| at <= now)
		{
			self.close()?;
		}
		if self.skips.len() * SKIP >= TARGET || self.skips_flush_at().is_some_and(|at| at <= now) {
			self.flush_skips(now)?;
		}
		Ok(())
	}

	/// Store the object for good and start the next one at the following frame.
	fn close(&mut self) -> Result<()> {
		let Some(mut building) = self.object.take() else {
			return Ok(());
		};
		debug_assert_eq!(building.table, building.slots());
		let charge = self.held.split(building.bytes());
		let last = building.object.entries.last().expect("building has entries").sequence;
		if self.writes_skips() {
			building.object.skips = Some(building.skips.into_vec());
		}
		self.flushed_high = Some(self.flushed_high.map_or(last, |h| h.max(last)));
		if self.shared.config.dvr.is_some() {
			let now = kio::clock::now();
			// A continuation object of the newest split group must remain protected
			// together with its head. Only a strictly newer group supersedes it.
			let superseded_last = self.newest_last.filter(|previous| *previous < last);
			if let Some(superseded_last) = superseded_last {
				self.newest_last = None;
				self.superseded_high = Some(self.superseded_high.map_or(superseded_last, |h| h.max(superseded_last)));
				self.superseded
					.extend(self.newest.drain(..).map(|newest| SupersededMedia {
						at: now,
						last: superseded_last,
						start: newest.start,
					}));
				for skip in &mut self.retained_skips {
					if skip.superseded_at.is_none() && skip.high < superseded_last {
						skip.superseded_at = Some(now);
					}
				}
			} else if self.newest_last.is_none() {
				self.newest.clear();
			}
		} else if self.shared.config.info_refresh.is_some() {
			// Keep the current split group for metadata refresh even when DVR retention is off.
			// A continuation belongs to the same group, while a new group supersedes every
			// object retained for the previous refresh. The frame offset alone cannot tell
			// those cases apart.
			if self.newest_last.is_none_or(|previous| previous < last) {
				self.newest.clear();
			}
		} else {
			self.newest.clear();
		}
		self.queue(&building.object, charge)?;
		self.newest_last = Some(last);
		Ok(())
	}

	/// Flush all pending and late skips into one write-once skip-only record under `.skips/<track>/`.
	fn flush_skips(&mut self, now: Instant) -> Result<()> {
		if !self.writes_skips() || self.skips.is_empty() {
			return Ok(());
		}
		let charge = self.held.split(self.skips.len() * SKIP);
		let skips = std::mem::take(&mut self.skips).into_vec();
		let high = skips.last().expect("skips is non-empty").end - 1;
		let record = SkipRecord { skips };
		let seq = self.next_skip;
		let path = crate::path::push(&self.skips_dir, &layout::skip_name(seq)?)?;
		let bytes = record.encode(self.shared.config.version)?;
		let next_skip = seq.checked_add(1).ok_or(Error::Overflow)?;

		self.skips_unstored = None;
		self.next_skip = next_skip;
		self.puts.push(Put {
			path,
			bytes,
			_charge: charge,
		});

		if self.shared.config.dvr.is_some() {
			// Tie retention to the media timeline: inherit the supersession time of the first
			// superseded media object covering/following `high`, or stay un-superseded while
			// `high` is covered by `newest` or past all flushed media.
			let superseded_at = if let Some(media) = self.superseded.iter().find(|media| media.last > high) {
				Some(media.at)
			} else if self.superseded_high.is_some_and(|h| h > high) {
				Some(self.pruned_at.unwrap_or(now))
			} else {
				None
			};
			self.retained_skips.push(RetainedSkip {
				seq,
				high,
				superseded_at,
			});
		}
		Ok(())
	}

	/// Owe a write of `object`, which `charge` covers until it settles.
	fn queue(&mut self, object: &Object, mut charge: Charge) -> Result<()> {
		let bytes = object.encode(self.shared.config.version, self.timescale.is_some())?;
		debug_assert!(bytes.len() <= CEILING);
		charge.shrink_to(bytes.len());
		let start = object.start()?;
		let path = crate::path::push(&self.dir, &start.name()?)?;
		// What resume reads back from the newest object, so a finish now or after a restart agree.
		self.reached = Some(object.next()?);
		if self.newest.is_empty() {
			self.newest_written = Some(kio::clock::now());
		}
		self.newest.push(Newest {
			start,
			size: bytes.len() as u64,
		});
		self.puts.push(Put {
			path,
			bytes,
			_charge: charge,
		});
		Ok(())
	}

	/// Perform the owed writes in order, releasing each one's charge as it settles.
	async fn write(&mut self) -> WriteResult<()> {
		for put in std::mem::take(&mut self.puts) {
			if let Some(properties) = &mut self.info {
				properties.owed = true;
			}
			let (store, mode) = (&self.shared.store, self.shared.config.put_mode());
			if !store.write(&put.path, &put.bytes, mode).await? && !store.holds(&put.path, &put.bytes).await? {
				return Err(Error::Conflict(put.path.to_string()).into());
			}
		}
		Ok(())
	}

	fn prune_at(&self) -> Option<Instant> {
		if self.claim.is_some() {
			return None;
		}
		let dvr = self.shared.config.dvr.as_ref()?;
		let media = self
			.superseded
			.front()
			.map(|media| media.at.saturating_add(dvr.window).saturating_add(dvr.grace));
		// Never prune the highest-sequence skip record (`seq + 1 == next_skip`) so resume always
		// observes the sequence high-water mark and never wraps `next_skip` back to 0.
		let skip = self
			.retained_skips
			.iter()
			.filter(|skip| superseded(skip.seq, self.next_skip))
			.filter_map(|skip| skip.superseded_at)
			.map(|at| at.saturating_add(dvr.window).saturating_add(dvr.grace))
			.min();
		match (media, skip) {
			(Some(a), Some(b)) => Some(a.min(b)),
			(a, b) => a.or(b),
		}
	}

	/// Delete a pruned object. A store failure is only logged. The caller already forgot the
	/// object, since one left overdue would keep the timer due, and a restart lists it again.
	async fn discard(&self, path: &Path) {
		// scan:allow(error-branch, api): an object already gone or already written is success for an idempotent store
		match self.shared.store.inner().delete(path).await {
			Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
			Err(err) => tracing::warn!(track = %self.name, %path, %err, "archive prune failed"),
		}
	}

	/// Delete the superseded objects and skip-only records whose window and grace have passed.
	async fn prune(&mut self) -> Result<()> {
		if self.claim.is_some() {
			return Ok(());
		}
		let Some(dvr) = self.shared.config.dvr.as_ref() else {
			return Ok(());
		};
		let retention = dvr.window.saturating_add(dvr.grace);
		let now = kio::clock::now();
		while self
			.superseded
			.front()
			.is_some_and(|media| media.at.saturating_add(retention) <= now)
		{
			let media = self.superseded.pop_front().expect("a superseded object is due");
			self.pruned_at = Some(media.at);
			let path = crate::path::push(&self.dir, &media.start.name()?)?;
			self.discard(&path).await;
		}
		let next_skip = self.next_skip;
		let mut i = 0;
		while i < self.retained_skips.len() {
			let due = superseded(self.retained_skips[i].seq, next_skip)
				&& self.retained_skips[i]
					.superseded_at
					.is_some_and(|at| at.saturating_add(retention) <= now);
			if !due {
				i += 1;
				continue;
			}
			let skip = self.retained_skips.swap_remove(i);
			let path = crate::path::push(&self.skips_dir, &layout::skip_name(skip.seq)?)?;
			self.discard(&path).await;
		}
		Ok(())
	}
}

/// `duration` in `timescale` units, saturating.
fn units(duration: Duration, timescale: Timescale) -> u64 {
	// Whole seconds and the rest apart, so no product overflows `u128`.
	let scale = u128::from(timescale.as_u64());
	let whole = u128::from(duration.as_secs()).saturating_mul(scale);
	let part = u128::from(duration.subsec_nanos()) * scale / 1_000_000_000;
	u64::try_from(whole.saturating_add(part)).unwrap_or(u64::MAX)
}

/// A sleep until the earliest of some deadlines, which may change with every poll.
#[derive(Default)]
struct Timer {
	armed: Option<(Instant, Pin<Box<kio::clock::Sleep>>)>,
}

impl Timer {
	/// Ready once the earliest of `due` passed, and pending while there is none.
	fn poll<const N: usize>(&mut self, due: [Option<Instant>; N], waiter: &kio::Waiter) -> Poll<()> {
		let Some(at) = due.into_iter().flatten().min() else {
			self.armed = None;
			return Poll::Pending;
		};
		let (_, sleep) = match self.armed.take() {
			Some(armed) if armed.0 == at => self.armed.insert(armed),
			_ => self.armed.insert((at, Box::pin(kio::clock::sleep_until(at)))),
		};
		ready!(waiter.poll_future(sleep.as_mut()));
		self.armed = None;
		Poll::Ready(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The cut duration in track units is exact and saturates instead of overflowing.
	#[test]
	fn units_saturate() {
		let khz = Timescale::new(1_000).unwrap();
		assert_eq!(units(Duration::from_millis(2_500), khz), 2_500);
		assert_eq!(
			units(Duration::new(1, 999_999_999), Timescale::new(1_000_000_000).unwrap()),
			1_999_999_999
		);
		let max = Timescale::new(crate::ID_MAX).unwrap();
		assert_eq!(units(Duration::MAX, max), u64::MAX);
	}
}
