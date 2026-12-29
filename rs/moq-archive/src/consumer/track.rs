//! One served track: its live feed of what the archive gains, and fills of what it holds.

use std::ops;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use futures_util::future::{self, Either};
use moq_net::track::{FillGroups, Position};
use moq_net::{Timescale, Timestamp, frame, group, track};
use object_store::ObjectStore;

use super::Shared;
use super::index::{Index, Start};
use super::object::{self, Fault, Frame, Object};
use crate::layout::{At, End, Header, SkipSet, Table};
use crate::{Error, Info, Result};

/// One copy of a track, of whole frames or their headers alone, and its live feed: the newest
/// stored sequence once a reader needs it, then everything stored after.
pub(super) struct Live {
	/// Whether it holds whole frames, rather than their headers alone.
	payload: bool,
	producer: track::Producer,
	/// The track's fill handler, through which the feed writes: it starts past history the
	/// fills still serve, so it creates its groups rather than append them.
	requests: track::Requests,
	timescale: Option<Timescale>,
	/// The newest group, kept open since a later object may continue it.
	open: Option<Open>,
	/// The groups that take no more frames, but whose payload was never downloaded: the newest
	/// one, and any older one a reader took before a newer one replaced it.
	unread: Vec<Pending>,
	/// The start and table of the object holding the newest group fed, which bounds the next hole
	/// from below.
	newest: Option<(Start, Arc<Table>)>,
	/// The newest object fed since it started, which a later listing may name again.
	fed: Option<Start>,
	/// How far it got. A fill consumes it only while it waits on the feed.
	reach: kio::Producer<Reach>,
	/// Whether a refresh looked for where to start it since it last stopped.
	attempted: bool,
}

/// What a refresh does with a copy's live feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
	/// Nothing: no reader needs it, so nothing is read for it.
	Idle,
	/// Start it at the newest stored group, unless that is older than the newest one fed before
	/// it paused.
	Starting(Option<u64>),
	/// Feed it every new object, or its table alone while `lazy`: nobody has read the newest group
	/// yet, so nobody takes what follows it.
	Following { lazy: bool },
}

/// How far a live feed got.
#[derive(Default)]
pub(super) enum Reach {
	#[default]
	Waiting,
	/// The newest group, whose stored frames a fill can replay, downloaded for the feed or not.
	Open(u64, kio::Consumer<Progress>),
	Closed(u64),
	/// Nobody read the archive for a while, so the copies of the groups `from` on, through
	/// `last`, the newest fed, were let go of. They and everything past them wait for the next
	/// listing, which may find newer.
	Paused {
		from: u64,
		last: u64,
	},
	Ended,
}

impl Reach {
	/// One past the newest group fed, once it starts.
	fn next(&self) -> Option<u64> {
		match *self {
			Self::Open(sequence, _) | Self::Closed(sequence) => Some(sequence + 1),
			Self::Waiting | Self::Paused { .. } | Self::Ended => None,
		}
	}

	/// Whether it started, so the copy knows its newest group. Until then the track would take the
	/// newest group a fill wrote for its live edge, and resolve a later time to it.
	fn started(&self) -> bool {
		!matches!(self, Self::Waiting)
	}

	/// Whether the feed can write nothing more for this group.
	fn settled(&self, sequence: u64) -> bool {
		match *self {
			Self::Waiting => false,
			Self::Open(open, _) => sequence < open,
			Self::Closed(last) => sequence <= last,
			Self::Paused { from, .. } => sequence < from,
			Self::Ended => true,
		}
	}

	/// Whether what the archive holds from here on is unknown until the next listing.
	fn unlisted(&self, sequence: u64) -> bool {
		matches!(*self, Self::Paused { from, .. } if sequence >= from)
	}

	/// A live copy that already wrote the requested frame.
	fn supplying(&self, sequence: u64, frame: u64) -> Option<&kio::Consumer<Progress>> {
		match self {
			Self::Open(open, progress) if *open == sequence && progress.read().frames() > frame => Some(progress),
			_ => None,
		}
	}
}

/// The live group's cursor survives in fills that started while it was open.
#[derive(Clone, Copy)]
pub(super) enum Progress {
	Open(u64),
	Closed { frames: u64, end: Option<u64> },
}

impl Progress {
	fn frames(self) -> u64 {
		match self {
			Self::Open(frames) | Self::Closed { frames, .. } => frames,
		}
	}
}

struct Open {
	feed: Feed,
	sequence: u64,
	/// The index of the next frame it takes.
	next: u64,
}

/// Where the newest stored group stands in the live feed.
enum Feed {
	/// Its frame 0, which creates the group, has yet to be read.
	Unopened,
	/// Created from its stored headers, and downloaded once a reader takes it.
	Pending(Pending, kio::Producer<Progress>),
	Open(group::Producer, kio::Producer<Progress>),
	/// Refused, its head pruned or its stored timestamps unusable, so the rest of it is skipped.
	Refused,
}

/// A group readers can find, but whose payload is not downloaded until one takes it.
struct Pending {
	sequence: u64,
	/// Its frame 0 with no payload yet, which holds the group's writer, until a download fails.
	/// Fills then serve it, up to the frames recorded here.
	frame: Option<frame::Producer>,
	demand: group::Demand,
	/// The newest timestamp recorded, which the next may not be below.
	latest: Timestamp,
	/// Each object holding it and its entry there, together every frame of it fed so far. The
	/// index may already hold a continuation the feed has yet to see.
	objects: Vec<(Object, usize)>,
	/// Once it takes no more frames, its stored end.
	end: Option<u64>,
}

/// What came of downloading a [`Pending`] group.
enum Loaded {
	Written(group::Producer),
	/// The store failed for now, so its readers did, or the cache let go of it.
	Failed(Pending),
	/// The store pruned it, or what it holds is no group.
	Lost,
}

impl Pending {
	/// Create the group from its first frame's stored header.
	fn new(sequence: u64, first: frame::Info, requests: &track::Requests) -> Result<Self> {
		let latest = first.timestamp;
		let frame = requests.create_frame(first)?;
		Ok(Self {
			sequence,
			demand: frame.group().demand(),
			frame: Some(frame),
			latest,
			objects: Vec::new(),
			end: None,
		})
	}

	/// Write what was `read` of it, or fail its readers.
	fn load(
		mut self,
		read: Result<Option<Load>>,
		timescale: Option<Timescale>,
		requests: &track::Requests,
	) -> Result<Loaded> {
		let sequence = self.sequence;
		// The cache let go of it meanwhile, which says nothing of what is stored.
		if self.demand.poll_closed(&kio::Waiter::noop()).is_ready() {
			self.frame = None;
			return Ok(Loaded::Failed(self));
		}
		match read {
			Ok(Some(load)) => match self.write(&load.objects, timescale) {
				Ok(group) => return Ok(Loaded::Written(group)),
				Err(err) => tracing::warn!(sequence, %err, "archived group is malformed"),
			},
			Ok(None) => drop(self),
			Err(err) => {
				tracing::warn!(sequence, %err, "archived group can't be read");
				self.frame = None;
				return Ok(Loaded::Failed(self));
			}
		}
		requests.drop_groups(sequence..sequence + 1)?;
		Ok(Loaded::Lost)
	}

	/// Whether a reader waits on it, watching for one.
	fn poll_wanted(&mut self, waiter: &kio::Waiter) -> bool {
		while let Poll::Ready(Ok(_)) = self.demand.poll_wanted_changed(waiter) {}
		self.demand.wanted()
	}

	/// Write every frame recorded, whose payloads `objects` hold, returning the writer for more.
	fn write(self, objects: &[(Object, usize)], timescale: Option<Timescale>) -> Result<group::Producer> {
		let mut frames = objects
			.iter()
			.flat_map(|(object, position)| object.frames(*position, true));
		let mut first = self.frame.ok_or(moq_net::Error::Dropped)?;
		if let Some(payload) = frames.next().and_then(|frame| frame.payload) {
			first.write(payload)?;
		}
		let mut group = first.finish()?;
		for frame in frames {
			let timestamp = timestamp(frame.timestamp, timescale, self.sequence)?;
			write(&mut group, frame, timestamp)?;
		}
		Ok(group)
	}
}

/// The stored payload of a group a reader took before it was downloaded.
pub(super) struct Load {
	pub sequence: u64,
	/// The objects holding it, and its entry in each.
	pub objects: Vec<(Object, usize)>,
}

pub(super) enum Update {
	Media(Object),
	LostContinuation(Start),
}

impl Live {
	/// Answer `request` with a copy of the track `info` describes.
	pub fn new(request: track::Request, info: track::Info) -> Self {
		let (payload, timescale) = (!request.meta(), info.timescale);
		// Handled before the track is accepted, which would drop a fetch nothing handles. The store
		// serves a fill from any frame of a stored group.
		let requests = request.requests().partial_groups();
		// Until the feed looks, the copy is empty whatever the store holds.
		requests.await_edge();
		let producer = request.accept(info);
		Self {
			payload,
			producer,
			requests,
			timescale,
			open: None,
			unread: Vec::new(),
			newest: None,
			fed: None,
			reach: kio::Producer::new(Reach::default()),
			attempted: false,
		}
	}

	/// The copy's fill handler.
	pub fn requests(&self) -> &track::Requests {
		&self.requests
	}

	/// Whether a reader needs the feed started from what is already listed, or the payload of a
	/// group it holds, watching for one.
	pub fn poll_wanted(&mut self, waiter: &kio::Waiter) -> bool {
		while let Poll::Ready(Ok(_)) = self.producer.poll_subscription_changed(waiter) {}
		while let Poll::Ready(Ok(_)) = self.reach.poll_wanted_changed(waiter, self.reach.wanted()) {}
		let mut taken = false;
		for pending in self.pending() {
			taken |= pending.poll_wanted(waiter);
		}
		taken || (!self.attempted && matches!(self.stage(), Stage::Starting(_)))
	}

	/// The groups whose payload was never downloaded.
	fn pending(&mut self) -> impl Iterator<Item = &mut Pending> {
		let open = self.open.as_mut().and_then(|open| match &mut open.feed {
			Feed::Pending(pending, _) => Some(pending),
			Feed::Unopened | Feed::Open(..) | Feed::Refused => None,
		});
		self.unread.iter_mut().chain(open)
	}

	/// What to download for the readers of groups that weren't yet.
	pub fn loads(&mut self) -> Vec<Load> {
		self.pending()
			.filter(|pending| pending.demand.wanted())
			.map(|pending| Load {
				sequence: pending.sequence,
				objects: pending.objects.clone(),
			})
			.collect()
	}

	/// Write group `sequence` from `read`, what [`Self::loads`] asked for it downloaded: `None` once
	/// the store pruned any of it. Nothing may be pushed between the two.
	///
	/// A group the store fails to serve fails the readers it has, and the next one asks a fill for
	/// it.
	pub fn load(&mut self, sequence: u64, read: Result<Option<Load>>) -> Result<()> {
		let requests = &self.requests;
		if let Some(open) = &mut self.open
			&& open.sequence == sequence
		{
			open.feed = match std::mem::replace(&mut open.feed, Feed::Refused) {
				Feed::Pending(pending, progress) => match pending.load(read, self.timescale, requests)? {
					Loaded::Written(group) => Feed::Open(group, progress),
					Loaded::Failed(pending) => Feed::Pending(pending, progress),
					Loaded::Lost => Feed::Refused,
				},
				feed => feed,
			};
			self.reached(sequence);
			return Ok(());
		}
		let Some(position) = self.unread.iter().position(|pending| pending.sequence == sequence) else {
			return Ok(());
		};
		let pending = self.unread.remove(position);
		let end = pending.end;
		match pending.load(read, self.timescale, requests)? {
			Loaded::Written(group) => {
				if let Err(err) = finish(group, end) {
					tracing::warn!(sequence, %err, "archived group is malformed");
				}
			}
			Loaded::Failed(pending) => self.unread.insert(position, pending),
			Loaded::Lost => {}
		}
		Ok(())
	}

	/// What a refresh starting now does with the feed.
	pub fn refresh(&mut self) -> Stage {
		let stage = self.stage();
		match stage {
			Stage::Idle => self.unsettle(),
			Stage::Starting(_) | Stage::Following { .. } => self.attempted = true,
		}
		stage
	}

	/// Look for where to start again for the next reader, since the store may gain groups a feed
	/// nobody needs is not fed. Until then the copy can't say it is empty.
	fn unsettle(&mut self) {
		if self.attempted && matches!(*self.reach.read(), Reach::Waiting) {
			self.attempted = false;
			self.requests.await_edge();
		}
	}

	fn stage(&self) -> Stage {
		let paused = match *self.reach.read() {
			Reach::Open(newest, _) | Reach::Closed(newest) => {
				let lazy = match &self.open {
					Some(open) => matches!(open.feed, Feed::Pending(..)),
					None => self.unread.last().is_some_and(|pending| pending.sequence == newest),
				};
				return Stage::Following { lazy };
			}
			Reach::Ended => return Stage::Idle,
			Reach::Waiting => None,
			Reach::Paused { last, .. } => Some(last),
		};
		match self.reach.wanted() || self.producer.subscription().is_some() {
			true => Stage::Starting(paused),
			false => Stage::Idle,
		}
	}

	/// Whether the feed runs, rather than waiting to start or start over.
	pub fn is_started(&self) -> bool {
		self.reach.read().next().is_some()
	}

	/// Whether the feed runs though nobody reads the copy, so it may pause.
	pub fn is_unread(&self) -> bool {
		self.is_started() && !self.producer.demand().wanted()
	}

	/// Let go of the newest group, whose copy ages while the archive isn't listed, and start over
	/// at the newest stored group on the next listing. Only while nobody reads the track.
	///
	/// Retention keeps the newest object whatever its age, so with it every group that object
	/// starts is let go of: only a listing tells whether it still is the newest.
	pub fn pause(&mut self, index: &Index) {
		self.unsettle();
		let next = self.reach.read().next();
		let (Some(next), Some((_, newest))) = (next, &self.newest) else {
			return;
		};
		let last = next - 1;
		let from = newest
			.entries
			.first()
			.filter(|_| index.retention.is_some())
			.map_or(last, |entry| entry.sequence);
		for entry in newest.entries.iter().filter(|entry| entry.sequence >= from) {
			self.requests.expire_at(entry.sequence, kio::clock::wall());
		}
		// Dropping its writer gives the open group up.
		self.open = None;
		self.unread.clear();
		if let Ok(mut reach) = self.reach.write() {
			*reach = Reach::Paused { from, last };
		}
		self.fed = None;
		self.attempted = false;
		self.requests.await_edge();
	}

	/// Once a refresh fed what it read, the copy knows its live edge, and a feed that found
	/// nothing to start over at settles where it paused.
	pub fn settle(&mut self) {
		if !self.attempted {
			return;
		}
		self.requests.settle_edge();
		if let Ok(mut reach) = self.reach.write()
			&& let Reach::Paused { last, .. } = *reach
		{
			*reach = Reach::Closed(last);
		}
	}

	/// Watch how far it gets. Consuming it asks for the feed.
	pub fn reach(&self) -> kio::ConsumerPassive<Reach> {
		self.reach.passive().consume_passive()
	}

	/// Feed `objects`' entries from sequence `from` on, in order, answering the holes between
	/// them by the skips the objects and the track's skip-only records, which `index` holds.
	pub fn push(&mut self, objects: &[Update], from: u64, index: &mut Index) -> Result<()> {
		// A reader woken by a new group looks only once all of it that is stored is declared.
		let _hold = kio::hold();
		self.check_continuation(index)?;
		// A newly listed successor lifts the exemption on the former newest object.
		if index.retention.is_some()
			&& let Some((start, previous)) = &self.newest
		{
			let gone = !index.contains(*start);
			for entry in &previous.entries {
				if gone {
					self.requests.expire_at(entry.sequence, kio::clock::wall());
				} else if let Some(at) = index.deadline(entry.sequence) {
					self.requests.expire_at(entry.sequence, at);
				}
			}
		}
		let mut next = self.reach.read().next();
		let starting = next.is_none();
		let mut last = None;
		for (at, update) in objects.iter().enumerate() {
			let object = match update {
				// A read that found an object gone relisted the track, so a feed may start past what the
				// next listing names as new.
				Update::Media(Object { start, .. }) | Update::LostContinuation(start) if self.fed >= Some(*start) => {
					continue;
				}
				Update::Media(object) => object,
				Update::LostContinuation(start) => {
					self.lost(start.0)?;
					continue;
				}
			};
			self.fed = Some(object.start);
			for (position, entry) in object.table.entries.iter().enumerate() {
				if entry.sequence < from {
					continue;
				}
				// An arbitrarily long run of continuations shares one deadline. Finish
				// writing a group already handed out even if new lookups can no longer see it.
				let deadline = match last {
					Some((sequence, at)) if sequence == entry.sequence => at,
					_ => {
						let at = index.deadline(entry.sequence);
						last = Some((entry.sequence, at));
						at
					}
				};
				if deadline.is_some_and(|at| kio::clock::wall() >= at)
					&& self.open.as_ref().is_none_or(|open| open.sequence != entry.sequence)
				{
					continue;
				}
				// Readers ask fills for everything older, which the held `requests` keeps owed.
				if let Some(next) = next
					&& next < entry.sequence
				{
					let lower = self.newest.as_ref().map(|(_, table)| &**table);
					self.hole(Hole::new(next..entry.sequence, lower, Some(&object.table), index))?;
				}
				self.newest = Some((object.start, object.table.clone()));
				let first = object.table.first(position);
				// Retention can prune a continuation no listing saw.
				if starting
					&& let Some(open) = &self.open
					&& open.sequence == entry.sequence
					&& open.next != first
				{
					self.lost(entry.sequence)?;
				}
				self.entry(&objects[at..], object, position)?;
				if let Some(at) = deadline {
					self.requests.expire_at(entry.sequence, at);
				}
				next = Some(entry.sequence + 1);
			}
			self.check_continuation(index)?;
		}
		if let Some(next) = next {
			self.reached(next - 1);
		}
		Ok(())
	}

	/// Publish that the feed got to group `newest`.
	fn reached(&self, newest: u64) {
		if let Ok(mut reach) = self.reach.write() {
			*reach = match &self.open {
				Some(Open {
					sequence,
					feed: Feed::Open(_, progress) | Feed::Pending(_, progress),
					..
				}) => Reach::Open(*sequence, progress.consume()),
				_ => Reach::Closed(newest),
			};
		}
	}

	/// A fill can discover and lose a continuation before the live cursor
	/// ever lists it. Check under the index lock before closing its predecessor.
	fn check_continuation(&mut self, index: &Index) -> Result<()> {
		if let Some((start, _)) = self.newest
			&& let Some(sequence) = index.torn(start)
		{
			self.lost(sequence)?;
		}
		Ok(())
	}

	fn lost(&mut self, sequence: u64) -> Result<()> {
		if let Some(open) = &mut self.open
			&& open.sequence == sequence
			&& let Feed::Open(..) | Feed::Pending(..) = std::mem::replace(&mut open.feed, Feed::Refused)
		{
			self.requests.drop_groups(sequence..sequence + 1)?;
		}
		Ok(())
	}

	/// Feed `object`'s entry at `position`. `rest` is every object left to feed, from it on.
	fn entry(&mut self, rest: &[Update], object: &Object, position: usize) -> Result<()> {
		let entry = &object.table.entries[position];
		let (sequence, first) = (entry.sequence, object.table.first(position));
		if self.open.as_ref().is_some_and(|open| open.sequence != sequence) {
			self.close(None)?;
		}
		let requests = &self.requests;
		// The archive can't serve the group, though it may have had it.
		let drop = || -> Result<()> {
			let end = sequence.checked_add(1).ok_or(Error::Overflow)?;
			requests.drop_groups(sequence..end)?;
			Ok(())
		};
		// The group stays in `open` while it is written, so a failure aborts it with the track
		// rather than dropping it.
		let open = match &mut self.open {
			Some(open) => {
				if open.next != first && !matches!(open.feed, Feed::Refused) {
					return Err(Error::Sequence);
				}
				open
			}
			None => {
				// A group is created from its frame 0, so one whose head was pruned is gone, as a
				// fill reads it.
				let feed = match first {
					0 => Feed::Unopened,
					_ => {
						drop()?;
						Feed::Refused
					}
				};
				self.open.insert(Open {
					feed,
					sequence,
					next: first,
				})
			}
		};
		// A payload not downloaded with the table waits for a reader, and with it the whole group,
		// which is written in order.
		let whole = match open.feed {
			Feed::Unopened => self.payload && holds(rest, position),
			Feed::Open(..) => self.payload,
			Feed::Pending(..) | Feed::Refused => false,
		};
		let mut created = false;
		for frame in object.frames(position, whole) {
			open.next += 1;
			let timestamp = match open.feed {
				Feed::Refused => continue,
				_ => timestamp(frame.timestamp, self.timescale, entry.sequence)?,
			};
			match &mut open.feed {
				Feed::Refused => {}
				// A group starts at its frame 0, so one stored under another key can't be served
				// under the key the archive indexes it by.
				Feed::Unopened if timestamp.value() != sequence => {
					tracing::warn!(sequence, "archived group's first frame is not at its key, refusing it");
					drop()?;
					open.feed = Feed::Refused;
				}
				Feed::Unopened if self.payload && !whole => {
					let first = frame::Info {
						size: frame.size,
						timestamp,
					};
					let pending = Pending::new(sequence, first, requests)?;
					created = true;
					open.feed = Feed::Pending(pending, kio::Producer::new(Progress::Open(0)));
				}
				Feed::Unopened => {
					created = true;
					let group = match frame.payload {
						Some(payload) => requests.create_group(moq_net::frame::Frame::new(timestamp, payload))?,
						None => requests.create_header(moq_net::frame::Info {
							size: frame.size,
							timestamp,
						})?,
					};
					open.feed = Feed::Open(group, kio::Producer::new(Progress::Open(0)));
				}
				Feed::Open(group, _) if decreases(timestamp, group.latest()) => {
					tracing::warn!(sequence, "archived group's timestamps decrease, refusing it");
					// Given up for now: a reader still owed it asks a fill, which refuses it.
					open.feed = Feed::Refused;
					created = false;
				}
				Feed::Pending(pending, _) if decreases(timestamp, Some(pending.latest)) => {
					tracing::warn!(sequence, "archived group's timestamps decrease, refusing it");
					open.feed = Feed::Refused;
					created = false;
				}
				Feed::Open(group, _) => write(group, frame, timestamp)?,
				Feed::Pending(pending, _) => pending.latest = timestamp,
			}
		}
		if let Feed::Pending(pending, _) = &mut open.feed {
			pending.objects.push((object.only(position), position));
			requests.store_group(sequence, pending.latest, entry.end);
		}
		if let Some(end) = entry.end {
			self.close(Some(end))?;
		} else if let Feed::Open(_, progress) | Feed::Pending(_, progress) = &open.feed
			&& let Ok(mut progress) = progress.write()
		{
			*progress = Progress::Open(open.next);
		}
		// Given up only once a newer group holds the live edge. A later reader asks a fill for it.
		if created {
			self.unread
				.retain(|pending| pending.sequence == sequence || pending.demand.wanted());
		}
		Ok(())
	}

	/// End the newest group, which takes no more frames. One nobody read yet still waits for a
	/// reader.
	fn close(&mut self, end: Option<u64>) -> Result<()> {
		let Some(open) = self.open.take() else {
			return Ok(());
		};
		let progress = match open.feed {
			Feed::Open(group, progress) => {
				finish(group, end)?;
				progress
			}
			Feed::Pending(mut pending, progress) => {
				pending.end = end;
				self.unread.push(pending);
				progress
			}
			Feed::Unopened | Feed::Refused => return Ok(()),
		};
		if let Ok(mut progress) = progress.write() {
			*progress = Progress::Closed { frames: open.next, end };
		}
		Ok(())
	}

	/// Answer a hole as a fill does, except that one a v2 object bounds reads as skipped.
	fn hole(&self, hole: Hole) -> Result<()> {
		match hole {
			Hole::Recorded { skipped, lost } => {
				for run in skipped {
					self.requests.skip_groups(run);
				}
				for run in lost {
					self.requests.drop_groups(run)?;
				}
			}
			Hole::Unrecorded(range) => self.requests.skip_groups(range),
		}
		Ok(())
	}

	/// End the feed of a complete archive: where the track recorded its end, or for a track that
	/// recorded none, `None`, just past its newest stored group, since nothing more can arrive.
	/// The keys between are answered as a hole the newest object bounds, unless the feed started
	/// below objects the store couldn't read, whose groups fills answer for. A feed no reader needed
	/// yet stays unstarted, ending once one does.
	pub fn end(&mut self, end: Option<End>, index: &mut Index) -> Result<()> {
		if matches!(*self.reach.read(), Reach::Ended) || !(self.is_started() || self.attempted) {
			return Ok(());
		}
		self.check_continuation(index)?;
		self.close(None)?;
		let next = self.reach.read().next().unwrap_or(0);
		// The store couldn't read the newest object to start the feed there.
		let unread =
			(self.newest.as_ref()).is_some_and(|(fed, _)| index.newest(None).is_some_and(|(start, _)| start > *fed));
		let at = match end {
			Some(End::Finish(at)) => at,
			None => At { group: next, frame: 0 },
		};
		self.producer.finish_at(Position::new(at.group, at.frame))?;
		// The end settles over the keys up to it the archive holds nothing for.
		let fin = at.group.checked_add(u64::from(at.frame != 0)).ok_or(Error::Overflow)?;
		if unread {
			// Fills ask the store for them again, so a reader hears of the loss, not of an end.
			self.requests.store_through(fin);
		} else if next < fin {
			let newest = self.newest.as_ref().map(|(_, table)| &**table);
			self.hole(Hole::new(next..fin, newest, None, index))?;
		}
		if let Ok(mut reach) = self.reach.write() {
			*reach = Reach::Ended;
		}
		Ok(())
	}
}

/// Whether every payload of the group in the first of `objects`' entry at `position` was downloaded,
/// in it and in each object after it that continues the group.
fn holds(objects: &[Update], position: usize) -> bool {
	let Some((Update::Media(first), rest)) = objects.split_first() else {
		return false;
	};
	let sequence = first.table.entries[position].sequence;
	let continued = rest.iter().map_while(|update| match update {
		Update::Media(object) if object.table.entries.first()?.sequence == sequence => Some(object),
		_ => None,
	});
	first.holds(position) && continued.into_iter().all(|object| object.holds(0))
}

/// How the keys of a hole, a run the archive holds no group for, read.
pub(super) enum Hole {
	/// Every object bounding it is version 3, which records each skip the source declared: the
	/// recorded runs read as skipped, and the rest, which the source never said it skipped, as
	/// not found.
	Recorded {
		skipped: Vec<ops::Range<u64>>,
		lost: Vec<ops::Range<u64>>,
	},
	/// A version 2 object, which records no skips, bounds it, so it keeps the verdicts it read
	/// before version 3: skipped live, and not found from a fill.
	Unrecorded(ops::Range<u64>),
}

impl Hole {
	/// The hole `range` between the objects holding the groups just below and just above it,
	/// with the track's skip-only runs `index` holds, which also keeps the keys read as not found
	/// for a record listed later to turn skipped. A hole below the oldest stored object has no
	/// `lower`, and one past the newest, up to the end, has no `upper`.
	pub(super) fn new(range: ops::Range<u64>, lower: Option<&Table>, upper: Option<&Table>, index: &mut Index) -> Self {
		let bounds = [lower, upper];
		let recorded = bounds.iter().any(Option::is_some) && bounds.iter().flatten().all(|table| table.skips.is_some());
		if !recorded {
			return Self::Unrecorded(range);
		}
		let mut skipped = SkipSet::default();
		for run in index.skips.within(range.clone()) {
			skipped.insert(run);
		}
		for run in bounds
			.iter()
			.flatten()
			.filter_map(|table| table.skips.as_ref())
			.flatten()
		{
			skipped.insert(run.start.max(range.start)..run.end.min(range.end));
		}
		let mut lost = SkipSet::default();
		lost.insert(range);
		let skipped = skipped.into_vec();
		for run in &skipped {
			lost.remove(run.clone());
		}
		let lost = lost.into_vec();
		for run in &lost {
			index.lost.insert(run.clone());
		}
		Self::Recorded { skipped, lost }
	}
}

/// A fill, with the track's requests it declares the recorded skips through.
pub(super) struct Fill {
	groups: FillGroups,
	requests: track::Requests,
	/// Whether it takes whole frames, rather than their headers alone.
	payload: bool,
}

impl std::ops::Deref for Fill {
	type Target = FillGroups;

	fn deref(&self) -> &FillGroups {
		&self.groups
	}
}

impl Fill {
	/// Whether it goes on to the payload of every group the object starting at `start` holds,
	/// which one GET then takes with the table.
	fn takes(&self, start: Start, index: &Index) -> bool {
		self.payload
			&& self.groups.frame_end(self.groups.end().saturating_sub(1)).is_none()
			&& start.0 >= self.groups.start().group
			&& index.after(start).is_some_and(|next| next.0 <= self.groups.end())
	}

	/// Answer a hole as the live feed does, except that one a v2 object bounds reads as not found.
	fn hole(&self, hole: Hole) {
		match hole {
			Hole::Recorded { skipped, lost } => {
				for run in skipped {
					// The track records the skip for later readers, and a fetch waiting on this
					// fill is answered directly.
					self.requests.skip_groups(run.clone());
					self.refuse_groups(run, moq_net::Error::Skipped);
				}
				for run in lost {
					self.drop_groups(run);
				}
			}
			Hole::Unrecorded(range) => self.drop_groups(range),
		}
	}
}

/// Serve `fill` from the archive, a group at a time in the fill's order as its readers pick
/// them up, until every group is answered or nobody waits on it.
///
/// A reader takes growing groups from the live feed, with stored frames to catch up if it
/// needs frames the feed shed.
pub(super) async fn serve<S: ObjectStore>(
	shared: Arc<Shared<S>>,
	index: Arc<Mutex<Index>>,
	reach: kio::ConsumerPassive<Reach>,
	requests: track::Requests,
	groups: FillGroups,
	payload: bool,
) {
	let mut fill = Fill {
		groups,
		requests,
		payload,
	};
	while let Some(sequence) = fill.groups.wanted_changed().await {
		// Asking for the feed starts it, since a copy holding only filled groups would misplace later
		// reads; see [`Reach::started`].
		if !reach.read().started() {
			let started = wait(&reach, Reach::started);
			match future::select(std::pin::pin!(fill.unwanted(sequence)), std::pin::pin!(started)).await {
				Either::Right((true, _)) => {}
				Either::Left(_) => continue,
				Either::Right((false, _)) => return,
			}
		}
		shared.expire(&mut index.lock().unwrap());
		let fill = &fill;
		if sequence == fill.start().group && fill.is_time_start() {
			look_up(&shared, &index, &reach, fill, sequence).await;
			continue;
		}
		if !serve_group(&shared, &index, &reach, fill, sequence, sequence).await {
			fill.drop_groups(sequence..sequence + 1);
		}
	}
}

/// Answer `fill`'s start at `pts`, a time in the track's timescale, with the group containing
/// it: the newest group starting at or before it, found among the objects whose keys say they
/// may hold it. A group starts at its key, as the live cache resolves it. Dropped when the
/// archive holds none from the fill's floor through it, and refused, failing the reader until
/// its ranges change, when the store fails or the group found can't be served.
async fn look_up<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	reach: &kio::ConsumerPassive<Reach>,
	fill: &Fill,
	pts: u64,
) {
	if reach.read().unlisted(pts) {
		let listed = wait(reach, |state| !state.unlisted(pts));
		match future::select(std::pin::pin!(fill.unwanted(pts)), std::pin::pin!(listed)).await {
			Either::Right((true, _)) => {}
			Either::Left(_) | Either::Right((false, _)) => return,
		}
	}
	loop {
		match search(shared, index, pts).await {
			Search::Found(sequence) if sequence >= fill.floor() => {
				serve_group(shared, index, reach, fill, pts, sequence).await;
				break;
			}
			// The cache holds a newer group at or before it than the archive does.
			Search::Found(_) | Search::None => {
				fill.drop_groups(fill.floor()..pts + 1);
				return;
			}
			// The index dropped what the store pruned, at least the object found gone, which no
			// listing adds back, so the search starts over on what it retains. Each retry drops an
			// object for good, so only a store pruning what it lists faster than a GET keeps
			// this going, at a GET and at most two LISTs per object it writes.
			Search::Pruned => {}
			Search::Failed => break,
		}
	}
	// Left unanswered while a reader still waits, as when the group found was pruned since.
	if fill.is_wanted(pts) {
		fill.refuse_groups(pts..pts + 1, moq_net::Error::Stream(moq_net::StreamError::Internal));
	}
}

/// Ask for the live feed and wait until it is `ready`: false once it never will be.
async fn wait(reach: &kio::ConsumerPassive<Reach>, ready: impl Fn(&Reach) -> bool) -> bool {
	let reach = reach.consume();
	reach
		.wait(|state| match ready(state) {
			true => Poll::Ready(()),
			false => Poll::Pending,
		})
		.await
		.is_ok()
}

/// How a search for the group containing a time ended.
enum Search {
	/// At the group starting at this sequence.
	Found(u64),
	/// With no group starting at or before it.
	None,
	/// At an object the store pruned since it was listed.
	Pruned,
	/// With a store failure.
	Failed,
}

/// Search the index for the group containing `pts`; see [`look_up`].
async fn search<S: ObjectStore>(shared: &Shared<S>, index: &Mutex<Index>, pts: u64) -> Search {
	let (around, timed) = {
		let index = index.lock().unwrap();
		(index.around(pts), index.timed())
	};
	// Newest first, skipping a group whose head was pruned, which can't be served from its first
	// frame.
	for (start, path) in around {
		let object = match load(shared, index, start, &path, timed, false).await {
			Ok(object) => object,
			Err(Read::Missing) => return Search::Pruned,
			Err(Read::Failed(_)) => return Search::Failed,
		};
		let index = index.lock().unwrap();
		let table = &object.table;
		let found = (table.entries.iter().enumerate().rev())
			.filter(|(position, _)| table.first(*position) == 0)
			.find(|(_, entry)| !entry.frames.is_empty() && entry.sequence <= pts && !index.expired(entry.sequence))
			.map(|(_, entry)| entry.sequence);
		if let Some(sequence) = found {
			return Search::Found(sequence);
		}
	}
	Search::None
}

enum Read {
	Missing,
	/// The object can't be read, and what its groups are refused with: an error that says to ask
	/// again while the store fails, or a final one for an object that never decodes.
	Failed(moq_net::StreamError),
}

/// Read an indexed object's table, with every payload it can bring along when `whole`,
/// reconciling the listing when a failed read finds that retention deleted it.
async fn load<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	start: Start,
	path: &object_store::path::Path,
	timed: bool,
	whole: bool,
) -> std::result::Result<Object, Read> {
	found(object::open(shared, index, path, start, timed, whole).await)
}

fn found<T>(read: std::result::Result<Option<T>, Fault>) -> std::result::Result<T, Read> {
	match read {
		Ok(Some(read)) => Ok(read),
		Ok(None) => Err(Read::Missing),
		Err(Fault::Store(_)) => Err(Read::Failed(moq_net::StreamError::Internal)),
		Err(Fault::Malformed(_)) => Err(Read::Failed(moq_net::StreamError::MalformedTrack)),
	}
}

/// Answer `fill`'s `key` with group `sequence` from the objects holding it, drop the run of
/// sequences around it that the archive does not hold, or refuse it when the store fails or
/// the object doesn't decode. The group is the key's own, or one below it containing a time start.
///
/// Returns false when the archive has passed the group and has nothing to serve.
async fn serve_group<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	reach: &kio::ConsumerPassive<Reach>,
	fill: &Fill,
	key: u64,
	sequence: u64,
) -> bool {
	let frame = fill.frame_start(sequence);
	loop {
		// A refresh indexes objects before the live feed sees them. Let the live feed start
		// the group before accepting an open copy, and take a fresh index after it settles.
		let (settled, ended, unlisted, progress) = {
			let state = reach.read();
			(
				state.settled(sequence),
				matches!(*state, Reach::Ended),
				state.unlisted(sequence),
				state.supplying(sequence, frame).cloned(),
			)
		};
		if let Some(progress) = progress {
			return serve_open(shared, index, &progress, fill, key, sequence, frame).await;
		}
		if !unlisted && serve_stored(shared, index, fill, key, sequence, settled, ended).await {
			return true;
		}
		if settled {
			return false;
		}
		let waiting = wait(reach, |state| {
			state.settled(sequence) || state.supplying(sequence, frame).is_some()
		});
		match future::select(std::pin::pin!(fill.unwanted(key)), std::pin::pin!(waiting)).await {
			Either::Right((true, _)) => {}
			Either::Left(_) | Either::Right((false, _)) => return true,
		}
	}
}

/// Fill an open copy from storage until its readers leave for the live copy or it ends.
async fn serve_open<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	progress: &kio::Consumer<Progress>,
	fill: &Fill,
	key: u64,
	sequence: u64,
	frame: u64,
) -> bool {
	let frame_end = fill.frame_end(sequence);
	let first = read_chunk(shared, index, sequence, frame, frame_end, fill.payload);
	let mut frames = match future::select(std::pin::pin!(fill.unwanted(key)), std::pin::pin!(first)).await {
		Either::Left(_) => return true,
		Either::Right((Ok(frames), _)) => frames,
		Either::Right((Err(Read::Missing), _)) => {
			fill.drop_groups(key..key + 1);
			return true;
		}
		Either::Right((Err(Read::Failed(err)), _)) => {
			fill.refuse_groups(key..key + 1, err.into());
			return true;
		}
	};
	let Some(first) = frames.next() else {
		fill.drop_groups(key..key + 1);
		return true;
	};
	let Ok(Some(mut producer)) = fill.accept_bounded(sequence, None) else {
		return true;
	};
	// The first frame makes a backfill discoverable to its reader.
	let written = timestamp(first.timestamp, producer.timescale(), sequence)
		.and_then(|timestamp| Ok(write(&mut producer, first, timestamp)?));
	if let Err(err) = written {
		tracing::warn!(sequence, %err, "archived group is malformed");
		return true;
	}
	let mut demand = producer.demand();
	let unwanted = async {
		// A reader can still be on its way from the fill to the group, so watch both.
		fill.unwanted(key).await;
		while let Ok(true) = demand.wanted_changed().await {}
	};
	let replay = replay_open(shared, index, progress, &mut producer, frames, frame_end, fill.payload);
	let result = match future::select(std::pin::pin!(unwanted), std::pin::pin!(replay)).await {
		Either::Left(_) => None,
		Either::Right((result, _)) => Some(result),
	};
	match result {
		Some(Ok(end)) => {
			let _ = finish(producer, end);
		}
		Some(Err(err)) => {
			tracing::warn!(sequence, %err, "archived group could not be replayed");
		}
		None => {}
	}
	true
}

/// Write the open group as storage gains its frames, up to `frame_end`, and return its end if it
/// ended first.
async fn replay_open<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	progress: &kio::Consumer<Progress>,
	producer: &mut group::Producer,
	mut frames: std::vec::IntoIter<Frame>,
	frame_end: Option<u64>,
	payload: bool,
) -> Result<Option<u64>> {
	let sequence = producer.start;
	loop {
		for frame in frames {
			let timestamp = timestamp(frame.timestamp, producer.timescale(), sequence)?;
			let info = moq_net::frame::Info {
				size: frame.size,
				timestamp,
			};
			producer.ready(&info).await;
			write(producer, frame, timestamp)?;
		}
		let next = producer.frame_count() as u64;
		if frame_end.is_some_and(|end| next >= end) {
			return Ok(None);
		}
		let state = progress
			.wait(|state| match **state {
				Progress::Open(frames) if frames <= next => Poll::Pending,
				state => Poll::Ready(state),
			})
			.await
			.map_err(|_| moq_net::Error::Dropped)?;
		if let Progress::Closed { frames, end } = state
			&& next == frames
		{
			return Ok(end);
		}
		frames = read_chunk(shared, index, sequence, next, frame_end, payload)
			.await
			.map_err(|read| match read {
				Read::Missing => moq_net::Error::from(moq_net::StreamError::NotFound),
				Read::Failed(err) => moq_net::Error::from(err),
			})?;
		if frames.len() == 0 {
			return Err(moq_net::Error::from(moq_net::StreamError::NotFound).into());
		}
	}
}

/// Read a single object's remaining frames before `frame_end`, so a slow rider holds at most one
/// object ahead.
async fn read_chunk<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	sequence: u64,
	frame: u64,
	frame_end: Option<u64>,
	payload: bool,
) -> std::result::Result<std::vec::IntoIter<Frame>, Read> {
	let (holding, timed) = {
		let index = index.lock().unwrap();
		(index.at((sequence, frame)), index.timed())
	};
	let (start, path) = holding.ok_or(Read::Missing)?;
	// An object starting with the newest group holds nothing else.
	let whole = payload && frame_end.is_none() && start.0 == sequence;
	let object = load(shared, index, start, &path, timed, whole).await?;
	let table = &object.table;
	let position = table
		.entries
		.iter()
		.position(|entry| entry.sequence == sequence)
		.ok_or(Read::Missing)?;
	let first = table.first(position);
	let skip = frame
		.checked_sub(first)
		.and_then(|skip| usize::try_from(skip).ok())
		.filter(|skip| *skip <= table.entries[position].frames.len())
		.ok_or(Read::Missing)?;
	if let Some(end) = frame_end {
		let end = within(end, first, table.entries[position].frames.len());
		return Ok(
			read_frames(shared, index, &object, position, skip..end.max(skip), payload)
				.await?
				.into_iter(),
		);
	}
	let object = match payload {
		true => found(object::read(shared, index, object, position..position + 1, |_| false).await)?,
		false => object,
	};
	Ok(object
		.frames(position, payload)
		.skip(skip)
		.collect::<Vec<_>>()
		.into_iter())
}

/// Where frame `index` of a group falls among the `len` an object holds of it from `first` on.
fn within(index: u64, first: u64, len: usize) -> usize {
	usize::try_from(index.saturating_sub(first)).map_or(len, |at| at.min(len))
}

/// The frames `wanted` of the entry at `position` alone, their headers unless `payload`.
async fn read_frames<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	object: &Object,
	position: usize,
	wanted: ops::Range<usize>,
	payload: bool,
) -> std::result::Result<Vec<Frame>, Read> {
	match payload {
		true => found(object::read_frames(shared, index, object, position, wanted).await),
		false => Ok(object
			.frames(position, false)
			.skip(wanted.start)
			.take(wanted.len())
			.collect()),
	}
}

/// The index past the last frame of group `sequence` that `object` holds, if it holds any of it.
fn reaches(object: &Object, sequence: u64) -> Option<u64> {
	let table = &object.table;
	let position = table.entries.iter().position(|entry| entry.sequence == sequence)?;
	Some(table.first(position) + table.entries[position].frames.len() as u64)
}

/// Append one stored frame, its header alone when it was read without its payload.
fn write(group: &mut group::Producer, frame: Frame, timestamp: Timestamp) -> moq_net::Result<()> {
	match frame.payload {
		Some(payload) => group.write_frame(moq_net::frame::Frame::new(timestamp, payload)),
		None => group.write_header(moq_net::frame::Info {
			size: frame.size,
			timestamp,
		}),
	}
}

/// Returns false when no complete stored run can be served from this snapshot. Past the newest
/// stored group of a track that `ended`, the keys read as the hole up to its end.
async fn serve_stored<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	fill: &Fill,
	key: u64,
	sequence: u64,
	settled: bool,
	ended: bool,
) -> bool {
	let frame = fill.frame_start(sequence);
	let frame_end = fill.frame_end(sequence);
	let (holding, after, timed, timescale) = {
		let index = index.lock().unwrap();
		// A timed group is read from its first object even for a tail: one whose stored
		// timestamps decrease anywhere is refused, which only the whole stored prefix shows.
		// An untimed one's frames all share its key, so a tail needs only what holds it.
		let timed = index.timed();
		let (holding, after) = index.holding(sequence, if timed { 0 } else { frame });
		if holding.iter().any(|(start, _)| index.torn(*start) == Some(sequence)) {
			drop(index);
			fill.drop_groups(sequence..sequence + 1);
			return true;
		}
		(holding, after, timed, index.timescale)
	};
	// Past every group the index holds, which the recording may yet reach.
	let ahead = after.is_none();

	// What a failed read answers, `keys` once the object can't be read.
	let failed = |read, keys| match read {
		// Retention pruning the newest object says nothing of a group the recording has yet
		// to reach.
		Read::Missing if ahead => false,
		Read::Missing => {
			fill.drop_groups(key..key + 1);
			true
		}
		// The store still lists it, so a later reader asks again.
		Read::Failed(err) => {
			fill.refuse_groups(keys, err.into());
			true
		}
	};
	let mut objects = Vec::with_capacity(holding.len());
	for (start, path) in &holding {
		let whole = fill.takes(*start, &index.lock().unwrap());
		let load = load(shared, index, *start, path, timed, whole);
		let unwanted = std::pin::pin!(fill.unwanted(key));
		match future::select(unwanted, std::pin::pin!(load)).await {
			// Every reader narrowed past it: the fill moves on to the groups it still owes.
			Either::Left(_) => return true,
			Either::Right((Ok(object), _)) => {
				let reached = reaches(&object, sequence);
				objects.push(object);
				// The objects continuing the group past what is asked are left unread.
				if frame_end.is_some_and(|end| reached.is_some_and(|reached| reached >= end)) {
					break;
				}
			}
			// Without its table no key up to the next object can be answered, and keys are
			// timestamps, so asking for each alone would read it again thousands of times.
			Either::Right((Err(read), _)) => {
				let next = match index.lock().unwrap().after(*start) {
					Some(next) => next.0,
					// The newest of an archive that grows no more holds everything up to its end.
					None if ended => fill.end(),
					None => 0,
				};
				return failed(read, start.0.min(key)..next.max(key + 1));
			}
		}
	}

	let Some(first) = objects.first().map(|object| object.table.clone()) else {
		let Some(after) = after else {
			return false;
		};
		// Older than the oldest stored object: pruned, or never stored.
		hole_below(shared, index, fill, key, 0, None, after).await;
		return true;
	};
	let Some(position) = first.entries.iter().position(|entry| entry.sequence >= sequence) else {
		// A gap after the object's last entry.
		let last = first.entries.last().map_or(0, |entry| entry.sequence + 1);
		match (holding.get(1), after) {
			// The objects after it continue the group, whose head is gone, and bound the gap.
			(Some((continued, _)), _) => {
				fill.drop_groups(sequence..sequence + 1);
				hole_below(shared, index, fill, key, last, Some(&first), *continued).await;
			}
			(None, Some(after)) => hole_below(shared, index, fill, key, last, Some(&first), after).await,
			// The tail, which the newest object alone bounds, as the live feed's end answers it.
			(None, None) if ended => {
				let hole = Hole::new(last..sequence + 1, Some(&first), None, &mut index.lock().unwrap());
				fill.hole(hole);
			}
			(None, None) => return false,
		}
		return true;
	};
	let found = &first.entries[position];
	if found.sequence != sequence {
		// A gap between two entries.
		let gap = match position {
			0 => sequence,
			_ => first.entries[position - 1].sequence + 1,
		};
		let hole = Hole::new(
			gap..found.sequence,
			Some(&first),
			Some(&first),
			&mut index.lock().unwrap(),
		);
		fill.hole(hole);
		return true;
	}
	let start = first.first(position);
	// Its head was pruned. A timed group's timestamps then can't be shown never to decrease,
	// even for a tail that starts past it; an untimed one's all share its key.
	if start > frame || (timed && start > 0) {
		fill.drop_groups(sequence..sequence + 1);
		return true;
	}

	// The group's frame headers, with their indices, across every object holding it.
	let mut stored: Vec<(u64, Header)> = (start..).zip(found.frames.iter().copied()).collect();
	let mut end = found.end;
	for object in &objects[1..] {
		let next = start + stored.len() as u64;
		match object.table.entries.first() {
			Some(entry) if end.is_none() && entry.sequence == sequence && object.table.frame_start == next => {
				stored.extend((next..).zip(entry.frames.iter().copied()));
				end = entry.end;
			}
			_ => {
				// A continuation went missing, so the group can't be served whole.
				fill.drop_groups(sequence..sequence + 1);
				return true;
			}
		}
	}

	// Where the read stops short of the group, or of saying where it ends: a group known to end
	// within what is asked is served whole, for the cache to hold as that.
	let reached = start + stored.len() as u64;
	let cut = frame_end.filter(|cut| *cut < reached || (*cut == reached && end.is_none()));
	if !settled
		&& ahead
		&& cut.is_none()
		&& end.is_none()
		&& objects
			.last()
			.and_then(|object| object.table.entries.last())
			.is_some_and(|last| last.sequence == sequence)
	{
		return false;
	}
	if !fill.is_wanted(key) {
		return true;
	}
	// Checked from the group's first stored frame on, skipped ones included, so a read
	// starting mid-group refuses what a whole read does, as the live feed does: a group starts
	// at its frame 0, and its timestamps never decrease.
	let mut latest = None;
	for (index, stored) in &stored {
		// Refused before it is accepted: a group given up after would be asked again.
		let Ok(timestamp) = timestamp(stored.timestamp, timescale, sequence) else {
			tracing::warn!(sequence, "archived group's timestamp is out of range, refusing it");
			fill.refuse_groups(key..key + 1, moq_net::Error::ProtocolViolation);
			return true;
		};
		if *index == 0 && timestamp.value() != sequence {
			tracing::warn!(sequence, "archived group's first frame is not at its key, refusing it");
			fill.refuse_groups(
				key..key + 1,
				moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch),
			);
			return true;
		}
		if decreases(timestamp, latest) {
			tracing::warn!(sequence, "archived group's timestamps decrease, refusing it");
			fill.refuse_groups(
				key..key + 1,
				moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch),
			);
			return true;
		}
		latest = Some(timestamp);
	}
	if latest.zip(end).is_some_and(|(timestamp, end)| timestamp.value() > end) {
		tracing::warn!(sequence, "archived group ends before its last frame, refusing it");
		fill.refuse_groups(
			key..key + 1,
			moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch),
		);
		return true;
	}
	let mut prefix = Vec::new();
	if let Some(cut) = cut {
		for (position, object) in std::iter::once(position).chain(std::iter::repeat(0)).zip(&objects) {
			let (first, len) = (
				object.table.first(position),
				object.table.entries[position].frames.len(),
			);
			let wanted = within(frame, first, len)..within(cut, first, len);
			let read = read_frames(shared, index, object, position, wanted, fill.payload);
			match future::select(std::pin::pin!(fill.unwanted(key)), std::pin::pin!(read)).await {
				Either::Left(_) => return true,
				Either::Right((Ok(read), _)) => prefix.extend(read),
				Either::Right((Err(read), _)) => return failed(read, key..key + 1),
			}
		}
	} else if fill.payload {
		for (position, object) in std::iter::once(position).chain(std::iter::repeat(0)).zip(&mut objects) {
			// A GET goes on through the groups around it the fill still owes.
			let near = |sequence| fill.is_wanted(sequence);
			let read = object::read(shared, index, object.clone(), position..position + 1, near);
			match future::select(std::pin::pin!(fill.unwanted(key)), std::pin::pin!(read)).await {
				Either::Left(_) => return true,
				Either::Right((read, _)) => match self::found(read) {
					Ok(read) => *object = read,
					Err(read) => return failed(read, key..key + 1),
				},
			}
		}
	}
	// Earlier objects can age out while the last continuation is being read.
	let deadline = if shared.retention.is_some() {
		let index = index.lock().unwrap();
		let deadline = index.deadline(sequence);
		if holding.iter().any(|(start, _)| !index.contains(*start))
			|| deadline.is_some_and(|at| kio::clock::wall() >= at)
		{
			drop(index);
			// A time lookup owes the requested timestamp, even if the group started earlier.
			fill.drop_groups(key..key + 1);
			return true;
		}
		deadline
	} else {
		None
	};
	let accepted = match cut {
		Some(_) => fill.accept_bounded(sequence, None),
		None => fill.accept(sequence, None),
	};
	let Ok(Some(mut producer)) = accepted else {
		return true;
	};
	if let Some(at) = deadline {
		fill.requests.expire_at(sequence, at);
	}
	let stored = (std::iter::once(position).chain(std::iter::repeat(0)).zip(&objects))
		.filter(|_| cut.is_none())
		.flat_map(|(position, object)| object.frames(position, fill.payload))
		.skip((frame - start) as usize);
	for stored in prefix.into_iter().chain(stored) {
		let written = timestamp(stored.timestamp, timescale, sequence)
			.map_err(|_| moq_net::Error::ProtocolViolation)
			.and_then(|timestamp| write(&mut producer, stored, timestamp));
		if let Err(err) = written {
			tracing::warn!(sequence, %err, "archived group is malformed");
			return true;
		}
	}
	let _ = finish(producer, end.filter(|_| cut.is_none()));
	true
}

/// Answer the hole from `from` up to the object starting at `after`, above `lower`, which holds
/// the group just below it, or refuse it when that object can't be read.
async fn hole_below<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	fill: &Fill,
	key: u64,
	from: u64,
	lower: Option<&Table>,
	after: Start,
) {
	// A version 2 object below reads the hole as not found, whatever bounds it above.
	if lower.is_some_and(|lower| lower.skips.is_none()) {
		return fill.drop_groups(from..after.0);
	}
	let (path, timed, whole) = {
		let index = index.lock().unwrap();
		let listing = index.at(after).filter(|(start, _)| *start == after);
		(listing.map(|(_, path)| path), index.timed(), fill.takes(after, &index))
	};
	let upper = match path {
		Some(path) => {
			let load = load(shared, index, after, &path, timed, whole);
			match future::select(std::pin::pin!(fill.unwanted(key)), std::pin::pin!(load)).await {
				// Every reader narrowed past it.
				Either::Left(_) => return,
				Either::Right((Ok(object), _)) => Some(object),
				// Pruned since it was listed, so nothing bounds the hole from above.
				Either::Right((Err(Read::Missing), _)) => None,
				Either::Right((Err(Read::Failed(err)), _)) => {
					fill.refuse_groups(from.min(key)..after.0.max(key + 1), err.into());
					return;
				}
			}
		}
		None => None,
	};
	let Some(upper) = upper else {
		return fill.drop_groups(from..after.0);
	};
	let hole = Hole::new(from..after.0, lower, Some(&upper.table), &mut index.lock().unwrap());
	fill.hole(hole);
}

fn finish(group: group::Producer, end: Option<u64>) -> moq_net::Result<group::Finished> {
	match end {
		Some(end) => group.finish_at(end),
		None =>
		{
			#[expect(
				deprecated,
				reason = "drops the writer instead in 0.23, as a partial group must not claim an end"
			)]
			group.finish()
		}
	}
}

/// The served properties of a track stored with `info`: no max age, since the archive's
/// retention bounds what it holds and the source's would expire archived history.
pub(super) fn info(info: &Info) -> Result<track::Info> {
	Ok(track::Info::default()
		.with_priority(info.priority)
		.with_max_age(None)
		.with_timescale(info.timescale))
}

/// Whether a stored frame's timestamp is below the newest before it in its group. An archive
/// recorded before groups refused that, or from an older lite-05/06 copy, may hold one;
/// its group is refused rather than replayed with times the transport cannot carry.
fn decreases(timestamp: Timestamp, latest: Option<Timestamp>) -> bool {
	latest.is_some_and(|latest| timestamp < latest)
}

/// A stored timestamp on its track, which must be timed exactly when the frame is.
fn timestamp(value: Option<u64>, timescale: Option<Timescale>, sequence: u64) -> Result<Timestamp> {
	match (value, timescale) {
		(Some(value), Some(timescale)) => Timestamp::new(value, timescale).map_err(|_| Error::Id(value)),
		// A scale-less frame's timestamp is its group's key.
		(None, None) => Ok(Timestamp::unscaled(sequence)),
		_ => Err(Error::Timing),
	}
}

#[cfg(test)]
mod test;
