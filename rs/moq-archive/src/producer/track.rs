//! One track's recorder: its runs, in order, into duration-cut objects.

use std::collections::VecDeque;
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
use crate::layout::{self, End, Entry, Frame, Object};
use crate::{Error, Info, Result};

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
	// Whatever end the track gets next, `.info` is no older than its newest object.
	track.refresh(Refresh::End).await?;
	let held = track.info.is_some().then(|| Held {
		end: track.end,
		reached: track.reached.unwrap_or(Position::new(0, 0)),
	});
	Ok(Recorded { name, held })
}

/// What a `.info` rewrite precedes.
#[derive(Clone, Copy)]
enum Refresh {
	/// An object, which rewrites once the last write is older than the interval.
	Object,
	/// The track's end, which rewrites once an object was stored since the last write.
	End,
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
	/// The stored properties, once read on resume or written.
	info: Option<Properties>,
	timescale: Option<Timescale>,
	/// The first position not stored yet, unknown until something is. It moves past a group
	/// that ended unstored, so it is where reading continues, not where storage ends.
	next: Option<Position>,
	/// Just past the last stored frame or group end, which resume reads back from the newest
	/// object. Unknown until something is stored.
	reached: Option<Position>,
	/// The object being filled.
	object: Option<Building>,
	/// The newest media object and its end-only continuation, kept together by DVR.
	newest: Vec<Path>,
	/// Objects a newer one superseded, oldest first, with when.
	superseded: VecDeque<(Instant, Path)>,
	/// Writes owed to the store, in order.
	puts: Vec<(Path, Bytes)>,
	end: Option<End>,
	/// Whether an earlier session stored an `end` that a run continuing the track must delete,
	/// or that an expired track left behind, which goes before `.info` is created.
	stored_end: bool,
}

struct Building {
	object: Object,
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
	Frame(u64, moq_net::Result<Option<moq_net::frame::Frame>>),
	Next(moq_net::Result<Option<group::Consumer>>),
	Timer,
	Finish,
}

impl<S: ObjectStore> Track<S> {
	fn new(shared: Arc<Shared<S>>, name: &str, stored: Option<Resumed>) -> Result<Self> {
		let dir = layout::track_dir(shared.store.prefix(), name)?;
		let mut track = Self {
			shared,
			name: name.to_string(),
			dir,
			info: None,
			timescale: None,
			next: None,
			reached: None,
			object: None,
			newest: Vec::new(),
			superseded: VecDeque::new(),
			puts: Vec::new(),
			end: None,
			stored_end: false,
		};
		let stored = match stored {
			None => return Ok(track),
			Some(Resumed::Held(stored)) => stored,
			// Only an `end` may survive, and it is never this track's: a refused run returns none.
			Some(Resumed::Gone) => {
				track.stored_end = true;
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
		track.next = stored.next;
		track.reached = stored.next;
		track.newest = stored.newest;
		if track.shared.config.dvr.is_some() {
			// Their age is unknown, so their window starts now.
			let now = kio::clock::now();
			track.superseded = stored.superseded.into_iter().map(|path| (now, path)).collect();
		}
		Ok(track)
	}

	/// Wait for the next run, pruning meanwhile: the queued track info, which the listing keeps
	/// to the newest, or `None` once the listing ended or a finish was asked.
	async fn idle(&mut self, queue: &kio::Queue<moq_net::track::Info>) -> Result<Option<moq_net::track::Info>> {
		loop {
			let mut timer = self.prune_at().map(|at| Box::pin(kio::clock::sleep_until(at)));
			let popped = kio::wait(|waiter| {
				if self.shared.poll_finish(waiter).is_ready() {
					return Poll::Ready(Some(Err(kio::Closed)));
				}
				if let Poll::Ready(popped) = queue.poll_pop(waiter) {
					return Poll::Ready(Some(popped));
				}
				ready_at(&mut timer, waiter).map(|()| None)
			})
			.await;
			match popped {
				Some(Ok(info)) => return Ok(Some(info)),
				Some(Err(kio::Closed)) => return Ok(None),
				None => self.prune().await?,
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

	/// Rewrite `.info` before `next` when [`Config::info_refresh`](super::Config::info_refresh)
	/// says it is due. The rewrite is the exact stored bytes, so it keeps every member they hold,
	/// even ones a newer writer added; `.info` never changes for a track, so it replaces nothing.
	async fn refresh(&mut self, next: Refresh) -> Result<()> {
		let Some(interval) = self.shared.config.info_refresh else {
			return Ok(());
		};
		let Some(properties) = &mut self.info else {
			return Ok(());
		};
		let now = kio::clock::now();
		let due = match next {
			Refresh::Object => properties
				.written
				.is_none_or(|written| now.saturating_duration_since(written) >= interval),
			Refresh::End => properties.owed,
		};
		if !due {
			return Ok(());
		}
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
		// Whether the groups ended with an error, or a finish stopped reading them.
		let mut stopped = false;
		loop {
			self.flush_due(kio::clock::now())?;
			self.write().await?;
			self.prune().await?;

			let mut timer = [self.flush_at(), self.prune_at()]
				.into_iter()
				.flatten()
				.min()
				.map(|at| Box::pin(kio::clock::sleep_until(at)));
			let event = kio::wait(|waiter| {
				// Ahead of every read: nothing read after the finish is stored.
				if self.shared.poll_finish(waiter).is_ready() {
					return Poll::Ready(Event::Finish);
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
		self.close()?;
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
				self.reached = self.next;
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
		self.reached = Some(Position::group(sequence + 1));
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
			};
			let path = self.queue(&object)?;
			self.newest.push(path);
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

		let building = self.object.get_or_insert_with(|| Building {
			object: Object {
				frame_start: index,
				entries: Vec::new(),
			},
			opened: now,
			unstored: now,
			run_pts: 0,
			run_at: now,
		});
		let pts = frame.timestamp.unwrap_or(0);
		match building.object.entries.last_mut() {
			Some(last) if last.sequence == sequence => last.frames.push(frame),
			_ => {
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

	/// Store the object once its oldest frame is due, so its group continues in the next.
	fn flush_due(&mut self, now: Instant) -> Result<()> {
		if self.flush_at().is_some_and(|at| at <= now) {
			self.close()?;
		}
		Ok(())
	}

	/// Store the object for good and start the next one at the following frame.
	fn close(&mut self) -> Result<()> {
		let Some(building) = self.object.take() else {
			return Ok(());
		};
		let path = self.queue(&building.object)?;
		if self.shared.config.dvr.is_some() {
			let now = kio::clock::now();
			self.superseded.extend(self.newest.drain(..).map(|path| (now, path)));
		} else {
			self.newest.clear();
		}
		self.newest.push(path);
		Ok(())
	}

	fn queue(&mut self, object: &Object) -> Result<Path> {
		let bytes = object.encode(self.timescale.is_some())?;
		let path = crate::path::push(&self.dir, &object.start()?.name()?)?;
		self.puts.push((path.clone(), bytes));
		Ok(path)
	}

	/// Perform the owed writes in order.
	async fn write(&mut self) -> Result<()> {
		for (path, bytes) in std::mem::take(&mut self.puts) {
			self.refresh(Refresh::Object).await?;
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
		let (superseded, _) = self.superseded.front()?;
		Some(superseded.saturating_add(dvr.window).saturating_add(dvr.grace))
	}

	/// Delete the superseded objects whose window and grace have passed.
	async fn prune(&mut self) -> Result<()> {
		let now = kio::clock::now();
		while self.prune_at().is_some_and(|at| at <= now) {
			let (_, path) = self.superseded.pop_front().expect("a superseded object is due");
			match self.shared.store.inner().delete(&path).await {
				Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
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
