//! One track's recorder: its runs, in order, into duration-cut objects.

use std::collections::VecDeque;
use std::ops;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use kio::clock::Instant;
use moq_net::track::{Order, Position, Range, Start, Subscription};
use moq_net::{Timescale, group};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};

use super::resume::Resumed;
use super::{Held, Recorded, Shared};
use crate::layout::{self, End, Entry, Frame, Object, SkipRecord, SkipSet};
use crate::{Error, ID_MAX, Info, Result};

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
	while let Some(info) = track.idle(&queue).await? {
		track.end = track.run(&info).await?;
	}
	// Whatever end the track gets next, `.info` is no older than its newest object. Idle
	// refreshes stop here, so an ended archive expires on schedule.
	track.refresh_end().await?;
	let held = track.info.is_some().then(|| Held {
		end: track.end,
		reached: track.reached.unwrap_or(Position::new(0, 0)),
	});
	Ok(Recorded { name, held })
}

/// One of a track's newest stored objects.
struct Newest {
	path: Path,
	/// Its stored bytes, kept to rewrite it under refresh while the track is subscribed. A
	/// resumed one is read at its first rewrite, and none is kept without refresh or once the
	/// track's subscription ended, when each rewrite reads it back instead.
	bytes: Option<Bytes>,
}

/// A track's stored properties and when they were last written.
struct Properties {
	info: Info,
	/// `.info` exactly as stored, kept for a rewrite.
	bytes: Bytes,
	/// When `.info` was last written, unknown for one this run did not write.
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
	/// The newest media object and its end-only continuation, kept together by DVR and rewritten
	/// together by refresh.
	newest: Vec<Newest>,
	/// When the oldest of `newest` was queued, which is no later than it was stored, unknown for
	/// resumed ones.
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
	puts: Vec<(Path, Bytes)>,
	end: Option<End>,
	/// Whether an earlier session stored an `end` that a run continuing the track must delete,
	/// or that an expired track left behind, which goes before `.info` is created.
	stored_end: bool,
}

struct SupersededMedia {
	at: Instant,
	/// Lower bound on (or exact) highest group sequence stored in this superseded media object.
	last: u64,
	path: Path,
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
	path: Path,
}

struct Building {
	object: Object,
	/// Inline upstream skip runs accumulated for this object (version 3+).
	skips: SkipSet,
	/// When it was opened, which cuts an untimed object by wall clock.
	opened: Instant,
	/// The arrival of its oldest frame, which bounds the flush.
	unstored: Instant,
	/// Where its last entry's run in this object starts: the timestamp on a timed track, the
	/// arrival on an untimed one, which splits an oversized group.
	run_pts: u64,
	run_at: Instant,
}

enum Event {
	Skip(ops::Range<u64>),
	Frame(u64, moq_net::Result<Option<moq_net::frame::Frame>>),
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
		track.newest = stored
			.newest
			.into_iter()
			.map(|path| Newest { path, bytes: None })
			.collect();
		track.newest_last = stored.flushed_high;
		track.flushed_high = stored.flushed_high;
		track.next_skip = stored.next_skip;
		if track.shared.config.dvr.is_some() {
			// Their age is unknown, so their window starts now.
			let now = kio::clock::now();
			track.superseded_high = stored.superseded.last().map(|(group, _)| *group);
			track.superseded = stored
				.superseded
				.into_iter()
				.map(|(last, path)| SupersededMedia { at: now, last, path })
				.collect();
			let superseded_high = track.superseded_high;
			track.retained_skips = stored
				.skips
				.into_iter()
				.map(|skip| RetainedSkip {
					seq: skip.seq,
					high: skip.high,
					superseded_at: superseded_high.is_some_and(|h| skip.high < h).then_some(now),
					path: skip.path,
				})
				.collect();
		}
		Ok(track)
	}

	fn writes_skips(&self) -> bool {
		self.shared.config.version >= 3
	}

	/// Wait for the next run, pruning meanwhile: the queued track info, which the listing keeps
	/// to the newest, or `None` once the listing ended or a finish closed the queue.
	///
	/// A track idles only before its first run or once its subscription ended (finished, removed,
	/// or refused), so nothing new arrives until it is listed again. Its newest objects' bytes are
	/// released meanwhile, and each refresh reads them back, so retired tracks hold no payloads.
	async fn idle(&mut self, queue: &kio::Queue<moq_net::track::Info>) -> Result<Option<moq_net::track::Info>> {
		for newest in &mut self.newest {
			newest.bytes = None;
		}
		loop {
			let mut timer = [self.prune_at(), self.refresh_at(kio::clock::now())]
				.into_iter()
				.flatten()
				.min()
				.map(|at| Box::pin(kio::clock::sleep_until(at)));
			// The queue first: once it closes, the broadcast ended or a finish asked, and nothing
			// is refreshed anymore.
			let popped = kio::wait(|waiter| {
				if let Poll::Ready(popped) = queue.poll_pop(waiter) {
					return Poll::Ready(Some(popped));
				}
				ready_at(&mut timer, waiter).map(|()| None)
			})
			.await;
			match popped {
				Some(Ok(info)) => return Ok(Some(info)),
				Some(Err(kio::Closed)) => return Ok(None),
				None => {
					self.prune().await?;
					self.refresh(false).await?;
				}
			}
		}
	}

	/// Delete the track's stored `end`, if any.
	async fn forget_end(&self) -> Result<()> {
		let path = crate::path::push(&self.dir, layout::TRACK_END)?;
		match self.shared.store.inner().delete(&path).await {
			Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
			Err(err) => Err(err.into()),
		}
	}

	/// Store the track's properties before its first object, refusing ones that changed.
	async fn properties(&mut self, source: &moq_net::track::Info) -> Result<()> {
		let info = Info::new(source.priority, source.timescale)?;
		if let Some(Properties { info: existing, .. }) = &self.info {
			if existing.priority != info.priority {
				return Err(Error::Priority {
					existing: existing.priority,
					intended: info.priority,
				});
			}
			if existing.timescale != info.timescale {
				return Err(Error::TimescaleMismatch {
					existing: existing.timescale,
					intended: info.timescale,
				});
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
	/// objects, or `now` when one's age is unknown.
	fn refresh_at(&self, now: Instant) -> Option<Instant> {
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
	/// its key, so a rewrite replaces nothing. A newest object without bytes is read back, and
	/// kept for the next rewrite only when `retain`.
	async fn refresh(&mut self, retain: bool) -> Result<()> {
		let now = kio::clock::now();
		if !self.refresh_at(now).is_some_and(|at| at <= now) {
			return Ok(());
		}
		// `.info` first: a crash between leaves the objects older, so they expire before the
		// `.info` that vouches for them, never after it.
		self.rewrite_info(now).await?;
		let store = self.shared.store.inner();
		for newest in &mut self.newest {
			let bytes = match &newest.bytes {
				Some(bytes) => bytes.clone(),
				None => {
					let bytes = store.get(&newest.path).await?.bytes().await?;
					if retain {
						newest.bytes = Some(bytes.clone());
					}
					bytes
				}
			};
			store.put(&newest.path, PutPayload::from(bytes)).await?;
		}
		self.newest_written = Some(now);
		Ok(())
	}

	/// Under refresh, rewrite `.info` before the track's end if an object was stored since its
	/// last write, so it is no older than the newest object.
	async fn refresh_end(&mut self) -> Result<()> {
		let owed = self.info.as_ref().is_some_and(|properties| properties.owed);
		if self.shared.config.info_refresh.is_none() || !owed {
			return Ok(());
		}
		self.rewrite_info(kio::clock::now()).await
	}

	/// Rewrite `.info` with its exact stored bytes.
	async fn rewrite_info(&mut self, now: Instant) -> Result<()> {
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
	async fn run(&mut self, info: &moq_net::track::Info) -> Result<Option<End>> {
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
		loop {
			self.flush_due(kio::clock::now())?;
			self.write().await?;
			// After the owed writes, so every newest object it rewrites is stored already.
			self.refresh(true).await?;
			self.prune().await?;

			let mut timer = [
				self.flush_at(),
				self.skips_flush_at(),
				self.prune_at(),
				self.refresh_at(kio::clock::now()),
			]
			.into_iter()
			.flatten()
			.min()
			.map(|at| Box::pin(kio::clock::sleep_until(at)));
			let event = kio::wait(|waiter| {
				// Ahead of every read: nothing read after the finish is stored.
				if self.shared.poll_finish(waiter).is_ready() {
					return Poll::Ready(Event::Finish);
				}
				if skips_open {
					match ordered.poll_next_skip(waiter) {
						Poll::Ready(Some(run)) => return Poll::Ready(Event::Skip(run)),
						Poll::Ready(None) => skips_open = false,
						Poll::Pending => {}
					}
				}
				match current.as_mut() {
					Some(current) => {
						let index = current.index();
						if let Poll::Ready(frame) = current.poll_read_frame(waiter) {
							return Poll::Ready(Event::Frame(index, frame));
						}
					}
					None => {
						// A group the track gave up on is stored as the hole it leaves.
						if let Poll::Ready(next) = ordered.poll_next_group(waiter) {
							return Poll::Ready(Event::Next(next));
						}
					}
				}
				ready_at(&mut timer, waiter).map(|()| Event::Timer)
			})
			.await;

			let now = kio::clock::now();
			match event {
				Event::Skip(run) => self.record_skip(run, now),
				Event::Frame(index, read) => self.frame(&mut current, index, read, now)?,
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

		// A track that stopped without finishing stores no end. A finish marks it later, where
		// storage reached.
		let end = match stopped {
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
				self.record_skip(run, now);
			}
		}
		self.close()?;
		self.flush_skips(kio::clock::now())?;
		self.write().await?;
		Ok(end)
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
				self.push(sequence, index, frame, now)?;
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
			let queued = self.queue(&object)?;
			self.keep_newest(queued);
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
	fn record_skip(&mut self, run: ops::Range<u64>, now: Instant) {
		let end = run.end.min(ID_MAX + 1);
		if run.start >= end {
			return;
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
				for entry in &building.object.entries {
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
	}

	/// Append one frame of `sequence`, cutting the object before it when due.
	fn push(&mut self, sequence: u64, index: u64, frame: Frame, now: Instant) -> Result<()> {
		let config = &self.shared.config;
		if let Some(building) = &self.object {
			let last = building.object.entries.last().map(|entry| entry.sequence);
			let boundary = last != Some(sequence);
			// Only an object's first entry carries a frame start, so a group starting past frame 0
			// opens its own object.
			let cut = (boundary && index != 0)
				|| match (self.timescale, frame.timestamp) {
					(Some(timescale), Some(pts)) => {
						let duration = units(config.duration, timescale);
						let first = building.object.timestamp().expect("a timed object starts timed");
						match boundary {
							true => pts.saturating_sub(first) >= duration,
							// An oversized group splits once its own run here reaches the duration.
							false => pts.saturating_sub(building.run_pts) >= duration,
						}
					}
					_ => {
						let since = match boundary {
							true => building.opened,
							false => building.run_at,
						};
						now.saturating_duration_since(since) >= config.duration
					}
				};
			if cut {
				self.close()?;
			}
		}

		let writes_skips = self.writes_skips();
		let building = self.object.get_or_insert_with(|| Building {
			object: Object {
				frame_start: index,
				entries: Vec::new(),
				skips: None,
			},
			skips: SkipSet::default(),
			opened: now,
			unstored: now,
			run_pts: 0,
			run_at: now,
		});
		let pts = frame.timestamp.unwrap_or(0);
		match building.object.entries.last_mut() {
			Some(last) if last.sequence == sequence => last.frames.push(frame),
			_ => {
				if writes_skips {
					self.skips.remove(sequence..sequence.saturating_add(1));
					let flushed_floor = self.flushed_high.map_or(0, |h| h.saturating_add(1));
					let inline_min = match building.object.frame_start > 0 {
						true => building
							.object
							.entries
							.first()
							.map_or(sequence, |first| flushed_floor.max(first.sequence.saturating_add(1))),
						false => flushed_floor,
					};
					for run in self.skips.take_range(inline_min..sequence) {
						building.skips.insert(run);
					}
					if self.skips.is_empty() {
						self.skips_unstored = None;
					}
				}
				building.run_pts = pts;
				building.run_at = now;
				building.object.entries.push(Entry {
					sequence,
					frames: vec![frame],
					end: None,
				});
			}
		}
		Ok(())
	}

	/// When the object's oldest frame is due in the store.
	fn flush_at(&self) -> Option<Instant> {
		Some(self.object.as_ref()?.unstored.saturating_add(self.shared.config.flush))
	}

	/// When the oldest unstored skip is due in a skip-only record.
	fn skips_flush_at(&self) -> Option<Instant> {
		Some(self.skips_unstored?.saturating_add(self.shared.config.flush))
	}

	/// Store the object once its oldest frame is due, and any unstored skips once due.
	fn flush_due(&mut self, now: Instant) -> Result<()> {
		if self.flush_at().is_some_and(|at| at <= now) {
			self.close()?;
		}
		if self.skips_flush_at().is_some_and(|at| at <= now) {
			self.flush_skips(now)?;
		}
		Ok(())
	}

	/// Store the object for good and start the next one at the following frame.
	fn close(&mut self) -> Result<()> {
		let Some(mut building) = self.object.take() else {
			return Ok(());
		};
		let last = building.object.entries.last().expect("building has entries").sequence;
		if self.writes_skips() {
			building.object.skips = Some(building.skips.into_vec());
		}
		let queued = self.queue(&building.object)?;
		self.flushed_high = Some(self.flushed_high.map_or(last, |h| h.max(last)));
		if self.shared.config.dvr.is_some() {
			let now = kio::clock::now();
			if let Some(superseded_last) = self.newest_last.take() {
				self.superseded_high = Some(self.superseded_high.map_or(superseded_last, |h| h.max(superseded_last)));
				self.superseded
					.extend(self.newest.drain(..).map(|newest| SupersededMedia {
						at: now,
						last: superseded_last,
						path: newest.path,
					}));
				for skip in &mut self.retained_skips {
					if skip.superseded_at.is_none() && skip.high < superseded_last {
						skip.superseded_at = Some(now);
					}
				}
			} else {
				self.newest.clear();
			}
		} else {
			self.newest.clear();
		}
		self.keep_newest(queued);
		self.newest_last = Some(last);
		Ok(())
	}

	/// Add a queued object to `newest`, keeping its bytes only for refresh.
	fn keep_newest(&mut self, (path, bytes): (Path, Bytes)) {
		if self.newest.is_empty() {
			self.newest_written = Some(kio::clock::now());
		}
		let bytes = self.shared.config.info_refresh.is_some().then_some(bytes);
		self.newest.push(Newest { path, bytes });
	}

	/// Flush all pending and late skips into one write-once skip-only record under `.skips/<track>/`.
	fn flush_skips(&mut self, now: Instant) -> Result<()> {
		if !self.writes_skips() || self.skips.is_empty() {
			return Ok(());
		}
		let skips = std::mem::take(&mut self.skips).into_vec();
		let high = skips.last().expect("skips is non-empty").end - 1;
		let record = SkipRecord { skips };
		let seq = self.next_skip;
		let path = crate::path::push(&self.skips_dir, &layout::skip_name(seq)?)?;
		let bytes = record.encode(self.shared.config.version)?;
		let next_skip = seq.checked_add(1).ok_or(Error::Overflow)?;

		self.skips_unstored = None;
		self.next_skip = next_skip;
		self.puts.push((path.clone(), bytes));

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
				path,
			});
		}
		Ok(())
	}

	/// Owe a write of `object`, returning where and what is written.
	fn queue(&mut self, object: &Object) -> Result<(Path, Bytes)> {
		let bytes = object.encode(self.shared.config.version, self.timescale.is_some())?;
		let path = crate::path::push(&self.dir, &object.start()?.name()?)?;
		self.puts.push((path.clone(), bytes.clone()));
		// What resume reads back from the newest object, so a finish now or after a restart agree.
		self.reached = Some(object.next()?);
		Ok((path, bytes))
	}

	/// Perform the owed writes in order.
	async fn write(&mut self) -> Result<()> {
		for (path, bytes) in std::mem::take(&mut self.puts) {
			if let Some(properties) = &mut self.info {
				properties.owed = true;
			}
			let store = self.shared.store.inner();
			let payload = PutPayload::from(bytes.clone());
			match store
				.put_opts(&path, payload, self.shared.config.put_mode().into())
				.await
			{
				Ok(_) => {}
				// Written already, by an earlier attempt that failed to report success. Only a
				// create collides, so an exclusive producer never reads here.
				Err(object_store::Error::AlreadyExists { .. }) => {
					let existing = store.get(&path).await?.bytes().await?;
					if existing != bytes {
						return Err(Error::Conflict(path.to_string()));
					}
				}
				Err(err) => return Err(err.into()),
			}
		}
		Ok(())
	}

	fn prune_at(&self) -> Option<Instant> {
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

	/// Delete the superseded objects and skip-only records whose window and grace have passed.
	async fn prune(&mut self) -> Result<()> {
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
			match self.shared.store.inner().delete(&media.path).await {
				Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
				Err(err) => return Err(err.into()),
			}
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
			let path = self.retained_skips[i].path.clone();
			match self.shared.store.inner().delete(&path).await {
				Ok(()) | Err(object_store::Error::NotFound { .. }) => {
					self.retained_skips.swap_remove(i);
				}
				Err(err) => return Err(err.into()),
			}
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

/// Poll an optional timer, pending forever without one.
fn ready_at(timer: &mut Option<Pin<Box<kio::clock::Sleep>>>, waiter: &kio::Waiter) -> Poll<()> {
	match timer.as_mut() {
		Some(timer) => waiter.poll_future(timer.as_mut()),
		None => Poll::Pending,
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
