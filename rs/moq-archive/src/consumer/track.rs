//! One served track: its live feed of what the archive gains, and fills of what it holds.

use std::ops;
use std::sync::Arc;
use std::task::Poll;

use futures::future::{self, Either};
use moq_net::track::{FillGroups, Position};
use moq_net::{Timescale, Timestamp, group, track};
use object_store::ObjectStore;

use super::index::{self, Index, Start};
use super::loader::{Line, Loader};
use crate::layout::{At, End, Entry, Frame, Object, SkipSet};
use crate::{Error, Info, Result};

/// A track's live feed: its newest stored sequence when found, then everything stored after.
pub(super) struct Live {
	producer: track::Producer,
	/// The track's fill handler, through which the feed writes: it starts past history the
	/// fills still serve, so it creates its groups rather than append them.
	requests: track::Requests,
	timescale: Option<Timescale>,
	/// The newest group, kept open since a later object may continue it.
	open: Option<Open>,
	/// The object holding the newest group fed, which bounds the next hole from below.
	newest: Option<Arc<Object>>,
	/// How far it got, which a fill waiting past every stored group watches.
	reach: kio::Producer<Reach>,
}

/// How far a live feed got.
#[derive(Default)]
pub(super) enum Reach {
	#[default]
	Waiting,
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
	Open(group::Producer, kio::Producer<Progress>),
	/// Refused, its head pruned or its stored timestamps unusable, so the rest of it is skipped.
	Refused,
}

impl Feed {
	fn take(&mut self) -> Option<(group::Producer, kio::Producer<Progress>)> {
		match std::mem::replace(self, Self::Refused) {
			Self::Open(group, progress) => Some((group, progress)),
			Self::Unopened | Self::Refused => None,
		}
	}
}

pub(super) enum Update {
	Media(Arc<Object>),
	LostContinuation(u64),
}

impl Live {
	pub fn new(producer: track::Producer, requests: track::Requests) -> Self {
		let timescale = producer.info().timescale;
		Self {
			producer,
			requests,
			timescale,
			open: None,
			newest: None,
			reach: kio::Producer::new(Reach::default()),
		}
	}

	pub fn is_started(&self) -> bool {
		self.reach.read().next().is_some()
	}

	/// The newest group fed before it paused, while it is.
	pub fn paused(&self) -> Option<u64> {
		match *self.reach.read() {
			Reach::Paused { last, .. } => Some(last),
			_ => None,
		}
	}

	/// Let go of the newest group, whose copy ages while the archive isn't listed, and start over
	/// at the newest stored group on the next listing. Only while nobody reads the track.
	///
	/// `retention` keeps the newest object whatever its age, so with it every group that object
	/// starts is let go of: only a listing tells whether it still is the newest.
	pub fn pause(&mut self, retention: bool) {
		let next = self.reach.read().next();
		let (Some(next), Some(newest)) = (next, &self.newest) else {
			return;
		};
		let last = next - 1;
		let from = newest
			.entries
			.first()
			.filter(|_| retention)
			.map_or(last, |entry| entry.sequence);
		for entry in newest.entries.iter().filter(|entry| entry.sequence >= from) {
			self.requests.expire_at(entry.sequence, kio::clock::wall());
		}
		if let Some((group, _)) = self.open.take().and_then(|mut open| open.feed.take()) {
			group.abort();
		}
		if let Ok(mut reach) = self.reach.write() {
			*reach = Reach::Paused { from, last };
		}
	}

	/// Settle a feed a listing found nothing to start over at where it paused.
	pub fn resume(&mut self) {
		if let Some(last) = self.paused()
			&& let Ok(mut reach) = self.reach.write()
		{
			*reach = Reach::Closed(last);
		}
	}

	/// Watch how far it gets.
	pub fn reach(&self) -> kio::Consumer<Reach> {
		self.reach.consume()
	}

	/// Feed `objects`' entries from sequence `from` on, in order, answering the holes between
	/// them by the skips the objects and the track's skip-only records, which `index` holds.
	pub fn push(&mut self, objects: &[Update], from: u64, index: &mut Index) -> Result<()> {
		self.check_continuation(index)?;
		// A newly listed successor lifts the exemption on the former newest object.
		if index.retention.is_some()
			&& let Some(previous) = &self.newest
		{
			let start = previous.start()?;
			let gone = !index.contains((start.group, start.frame));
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
		for update in objects {
			let object = match update {
				Update::Media(object) => object,
				Update::LostContinuation(sequence) => {
					self.lost(*sequence)?;
					continue;
				}
			};
			for (position, entry) in object.entries.iter().enumerate() {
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
					let lower = self.newest.as_deref();
					self.hole(Hole::new(next..entry.sequence, lower, Some(object.as_ref()), index))?;
				}
				self.newest = Some(object.clone());
				let first = match position {
					0 => object.frame_start,
					_ => 0,
				};
				// Retention can prune a continuation no listing saw.
				if starting
					&& let Some(open) = &self.open
					&& open.sequence == entry.sequence
					&& open.next != first
				{
					self.lost(entry.sequence)?;
				}
				self.entry(entry, first)?;
				if let Some(at) = deadline {
					self.requests.expire_at(entry.sequence, at);
				}
				next = Some(entry.sequence + 1);
			}
			self.check_continuation(index)?;
		}
		if let Some(next) = next
			&& let Ok(mut reach) = self.reach.write()
		{
			*reach = match &self.open {
				Some(Open {
					sequence,
					feed: Feed::Open(_, progress),
					..
				}) => Reach::Open(*sequence, progress.consume()),
				_ => Reach::Closed(next - 1),
			};
		}
		Ok(())
	}

	/// A fill can discover and lose a continuation before the live cursor
	/// ever lists it. Check under the index lock before closing its predecessor.
	fn check_continuation(&mut self, index: &Index) -> Result<()> {
		if let Some(object) = &self.newest {
			let start = object.start()?;
			if let Some(sequence) = index.torn((start.group, start.frame)) {
				self.lost(sequence)?;
			}
		}
		Ok(())
	}

	fn lost(&mut self, sequence: u64) -> Result<()> {
		if let Some(open) = &mut self.open
			&& open.sequence == sequence
			&& let Some((group, _)) = open.feed.take()
		{
			group.abort();
			self.requests.drop_groups(sequence..sequence + 1)?;
		}
		Ok(())
	}

	fn entry(&mut self, entry: &Entry, first: u64) -> Result<()> {
		let sequence = entry.sequence;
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
		for frame in &entry.frames {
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
				Feed::Unopened => {
					let group = requests.create_group(moq_net::frame::Frame::new(timestamp, frame.payload.clone()))?;
					open.feed = Feed::Open(group, kio::Producer::new(Progress::Open(0)));
				}
				Feed::Open(group, _) if decreases(timestamp, group.latest()) => {
					tracing::warn!(sequence, "archived group's timestamps decrease, refusing it");
					// Given up for now: a reader still owed it asks a fill, which refuses it.
					if let Some((group, _)) = open.feed.take() {
						group.abort();
					}
				}
				Feed::Open(group, _) => {
					group.write_frame(moq_net::frame::Frame::new(timestamp, frame.payload.clone()))?
				}
			}
		}
		if let Some(end) = entry.end {
			self.close(Some(end))?;
		} else if let Feed::Open(_, progress) = &open.feed
			&& let Ok(mut progress) = progress.write()
		{
			*progress = Progress::Open(open.next);
		}
		Ok(())
	}

	fn close(&mut self, end: Option<u64>) -> Result<()> {
		if let Some(mut open) = self.open.take()
			&& let Some((group, progress)) = open.feed.take()
		{
			finish(group, end)?;
			if let Ok(mut progress) = progress.write() {
				*progress = Progress::Closed { frames: open.next, end };
			}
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
	/// The keys between are answered as a hole the newest object bounds.
	pub fn end(&mut self, end: Option<End>, index: &mut Index) -> Result<()> {
		self.check_continuation(index)?;
		self.close(None)?;
		let next = self.reach.read().next().unwrap_or(0);
		let at = match end {
			Some(End::Finish(at)) => at,
			None => At { group: next, frame: 0 },
		};
		self.producer.finish_at(Position::new(at.group, at.frame))?;
		// The end settles over the keys up to it the archive holds nothing for.
		let fin = at.group.checked_add(u64::from(at.frame != 0)).ok_or(Error::Overflow)?;
		if next < fin {
			let newest = self.newest.as_deref();
			self.hole(Hole::new(next..fin, newest, None, index))?;
		}
		if let Ok(mut reach) = self.reach.write() {
			*reach = Reach::Ended;
		}
		Ok(())
	}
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
	pub(super) fn new(
		range: ops::Range<u64>,
		lower: Option<&Object>,
		upper: Option<&Object>,
		index: &mut Index,
	) -> Self {
		let bounds = [lower, upper];
		let recorded =
			bounds.iter().any(Option::is_some) && bounds.iter().flatten().all(|object| object.skips.is_some());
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
			.filter_map(|object| object.skips.as_ref())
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
}

impl std::ops::Deref for Fill {
	type Target = FillGroups;

	fn deref(&self) -> &FillGroups {
		&self.groups
	}
}

impl Fill {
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
	loader: Arc<Loader<S>>,
	index: Arc<index::Shared>,
	reach: kio::Consumer<Reach>,
	requests: track::Requests,
	groups: FillGroups,
) {
	let mut fill = Fill { groups, requests };
	while let Some(sequence) = fill.groups.wanted_changed().await {
		loader.expire(&mut index.lock().unwrap());
		let fill = &fill;
		if sequence == fill.start().group && fill.is_time_start() {
			look_up(&loader, &index, &reach, fill, sequence).await;
			continue;
		}
		if !serve_group(&loader, &index, &reach, fill, sequence, sequence).await {
			fill.drop_groups(sequence..sequence + 1);
		}
	}
}

/// What `read` returns, or `None` once every reader narrowed past group `key`, which stops it: the
/// fill moves on to the groups it still owes.
async fn while_wanted<T>(fill: &Fill, key: u64, read: impl Future<Output = T>) -> Option<T> {
	match future::select(std::pin::pin!(fill.unwanted(key)), std::pin::pin!(read)).await {
		Either::Left(_) => None,
		Either::Right((read, _)) => Some(read),
	}
}

/// Answer `fill`'s start at `pts`, a time in the track's timescale, with the group containing
/// it: the newest group starting at or before it, found among the objects whose keys say they
/// may hold it. A group starts at its key, as the live cache resolves it. Dropped when the
/// archive holds none from the fill's floor through it, and refused, failing the reader until
/// its ranges change, when the store fails or the group found can't be served.
async fn look_up<S: ObjectStore>(
	loader: &Arc<Loader<S>>,
	index: &Arc<index::Shared>,
	reach: &kio::Consumer<Reach>,
	fill: &Fill,
	pts: u64,
) {
	if reach.read().unlisted(pts) {
		let listed = reach.wait(|state| match state.unlisted(pts) {
			true => Poll::Pending,
			false => Poll::Ready(()),
		});
		let Some(Ok(())) = while_wanted(fill, pts, listed).await else {
			return;
		};
	}
	loop {
		let Some(search) = while_wanted(fill, pts, search(loader, index, pts)).await else {
			return;
		};
		match search {
			Search::Found(sequence) if sequence >= fill.floor() => {
				serve_group(loader, index, reach, fill, pts, sequence).await;
				break;
			}
			// Nothing fed yet, as on a track asked before its first object: that object may hold
			// the group containing the time, so wait for it rather than start past it.
			Search::None if matches!(*reach.read(), Reach::Waiting) => {
				let fed = reach.wait(|state| match **state {
					Reach::Waiting => Poll::Pending,
					_ => Poll::Ready(()),
				});
				let Some(Ok(())) = while_wanted(fill, pts, fed).await else {
					return;
				};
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
async fn search<S: ObjectStore>(loader: &Arc<Loader<S>>, index: &Arc<index::Shared>, pts: u64) -> Search {
	let (around, timed) = {
		let index = index.lock().unwrap();
		(index.around(pts), index.timed())
	};
	// Newest first, skipping a group whose head was pruned, which can't be served from its first
	// frame.
	for (start, path) in around {
		let object = match load(loader, index, start, &path, timed, Line::Back).await {
			Ok(object) => object,
			Err(Read::Missing) => return Search::Pruned,
			Err(Read::Failed) => return Search::Failed,
		};
		let index = index.lock().unwrap();
		let found = object
			.entries
			.iter()
			.enumerate()
			.rev()
			.filter(|(position, _)| *position > 0 || object.frame_start == 0)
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
	Failed,
}

/// Read an indexed object, reconciling the listing when a failed read finds that retention
/// deleted it.
async fn load<S: ObjectStore>(
	loader: &Arc<Loader<S>>,
	index: &Arc<index::Shared>,
	start: Start,
	path: &object_store::path::Path,
	timed: bool,
	line: Line,
) -> std::result::Result<Arc<Object>, Read> {
	match loader.object(index, path, start, timed, line).await {
		Ok(Some(object)) => Ok(object),
		Ok(None) => Err(Read::Missing),
		Err(_) => Err(Read::Failed),
	}
}

/// Answer `fill`'s `key` with group `sequence` from the objects holding it, drop the run of
/// sequences around it that the archive does not hold, or refuse it for now when the store
/// fails. The group is the key's own, or one below it containing a time start.
///
/// Returns false when the archive has passed the group and has nothing to serve.
async fn serve_group<S: ObjectStore>(
	loader: &Arc<Loader<S>>,
	index: &Arc<index::Shared>,
	reach: &kio::Consumer<Reach>,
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
			let ended = matches!(*state, Reach::Ended);
			(
				state.settled(sequence),
				ended,
				state.unlisted(sequence),
				state.supplying(sequence, frame).cloned(),
			)
		};
		if let Some(progress) = progress {
			return serve_open(loader, index, &progress, fill, key, sequence, frame).await;
		}
		if !unlisted && serve_stored(loader, index, fill, key, sequence, settled, ended).await {
			return true;
		}
		if settled {
			return false;
		}
		let waiting = reach.wait(|state| {
			let available = state.settled(sequence) || state.supplying(sequence, frame).is_some();
			available.then_some(()).map_or(Poll::Pending, Poll::Ready)
		});
		let Some(Ok(())) = while_wanted(fill, key, waiting).await else {
			return true;
		};
	}
}

/// Fill an open copy from storage until its readers leave for the live copy or it ends.
async fn serve_open<S: ObjectStore>(
	loader: &Arc<Loader<S>>,
	index: &Arc<index::Shared>,
	progress: &kio::Consumer<Progress>,
	fill: &Fill,
	key: u64,
	sequence: u64,
	frame: u64,
) -> bool {
	let first = read_chunk(loader, index, sequence, frame);
	let mut chunk = match while_wanted(fill, key, first).await {
		None => return true,
		Some(Ok(chunk)) => chunk,
		Some(Err(Read::Missing)) => {
			fill.drop_groups(key..key + 1);
			return true;
		}
		Some(Err(Read::Failed)) => {
			fill.refuse_groups(key..key + 1, moq_net::StreamError::Internal.into());
			return true;
		}
	};
	let Some(first) = chunk.next() else {
		fill.drop_groups(key..key + 1);
		return true;
	};
	let Ok(Some(mut producer)) = fill.accept(sequence, None) else {
		return true;
	};
	// The first frame makes a backfill discoverable to its reader.
	let written = media(&producer, first).and_then(|frame| Ok(producer.write_frame(frame)?));
	if let Err(err) = written {
		tracing::warn!(sequence, %err, "archived group is malformed");
		producer.abort();
		return true;
	}
	let mut demand = producer.demand();
	let unwanted = async {
		// A reader can still be on its way from the fill to the group, so watch both.
		fill.unwanted(key).await;
		while let Ok(true) = demand.wanted_changed().await {}
	};
	let replay = replay_open(loader, index, progress, &mut producer, Some(chunk));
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
			producer.abort();
		}
		None => producer.abort(),
	}
	true
}

/// The least a reader takes before an object let go of while waiting for it is read again.
const REREAD: u64 = 1024 * 1024;

/// Write an open group's frames from `chunk` on as its readers take them, and return its end once
/// it closes. However many readers are slow, only a fixed number keep the object they wait to write.
async fn replay_open<S: ObjectStore>(
	loader: &Arc<Loader<S>>,
	index: &Arc<index::Shared>,
	progress: &kio::Consumer<Progress>,
	producer: &mut group::Producer,
	mut chunk: Option<Chunk>,
) -> Result<Option<u64>> {
	let sequence = producer.start;
	loop {
		if let Some(mut read) = chunk.take() {
			let full = loop {
				let Some(frame) = read.peek() else {
					break None;
				};
				let info = moq_net::frame::Info {
					size: frame.payload.len() as u64,
					timestamp: timestamp(frame.timestamp, producer.timescale(), sequence)?,
				};
				if producer.poll_ready(&kio::Waiter::noop(), &info).is_pending() {
					break Some(info);
				}
				let frame = read.next().expect("peeked");
				producer.write_frame(media(producer, frame)?)?;
			};
			if let Some(mut info) = full {
				if let Some(_hold) = loader.hold() {
					producer.ready(&info).await;
					chunk = Some(read);
					continue;
				}
				// Wait for room for several small frames, since going on costs another GET once the
				// cache lets go of the object too.
				info.size = info.size.max(read.remaining().min(REREAD));
				drop(read);
				producer.ready(&info).await;
			}
		}
		let next = producer.frame_count() as u64;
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
		let read = read_chunk(loader, index, sequence, next)
			.await
			.map_err(|read| match read {
				Read::Missing => moq_net::Error::from(moq_net::StreamError::NotFound),
				Read::Failed => moq_net::Error::from(moq_net::StreamError::Internal),
			})?;
		if read.peek().is_none() {
			return Err(moq_net::Error::from(moq_net::StreamError::NotFound).into());
		}
		chunk = Some(read);
	}
}

/// The frames one object holds of a group, from the next one to write.
struct Chunk {
	object: Arc<Object>,
	entry: usize,
	next: usize,
}

impl Chunk {
	fn rest(&self) -> &[Frame] {
		self.object.entries[self.entry]
			.frames
			.get(self.next..)
			.unwrap_or_default()
	}

	fn peek(&self) -> Option<&Frame> {
		self.rest().first()
	}

	fn remaining(&self) -> u64 {
		self.rest().iter().map(|frame| frame.payload.len() as u64).sum()
	}
}

impl Iterator for Chunk {
	type Item = Frame;

	fn next(&mut self) -> Option<Frame> {
		let frame = self.peek().cloned()?;
		self.next += 1;
		Some(frame)
	}
}

/// Read the object holding the group's frame `frame`, from there on, so a slow rider holds at most
/// one object ahead.
async fn read_chunk<S: ObjectStore>(
	loader: &Arc<Loader<S>>,
	index: &Arc<index::Shared>,
	sequence: u64,
	frame: u64,
) -> std::result::Result<Chunk, Read> {
	let (holding, timed) = {
		let index = index.lock().unwrap();
		(index.at((sequence, frame)), index.timed())
	};
	let (start, path) = holding.ok_or(Read::Missing)?;
	let object = load(loader, index, start, &path, timed, Line::Back).await?;
	let entry = object
		.entries
		.iter()
		.position(|entry| entry.sequence == sequence)
		.ok_or(Read::Missing)?;
	let start = if entry == 0 { object.frame_start } else { 0 };
	let next = frame
		.checked_sub(start)
		.and_then(|skip| usize::try_from(skip).ok())
		.filter(|next| *next <= object.entries[entry].frames.len())
		.ok_or(Read::Missing)?;
	Ok(Chunk { object, entry, next })
}

fn media(producer: &group::Producer, frame: Frame) -> Result<moq_net::frame::Frame> {
	let timestamp = timestamp(frame.timestamp, producer.timescale(), producer.start)?;
	Ok(moq_net::frame::Frame::new(timestamp, frame.payload))
}

/// Returns false when no complete stored run can be served from this snapshot. Past the newest
/// stored group of a track that `ended`, the keys read as the hole up to its end.
async fn serve_stored<S: ObjectStore>(
	loader: &Arc<Loader<S>>,
	index: &Arc<index::Shared>,
	fill: &Fill,
	key: u64,
	sequence: u64,
	settled: bool,
	ended: bool,
) -> bool {
	let frame = fill.frame_start(sequence);
	// Held through every object of a group split across several, which nothing may keep while it
	// waits in line for the next.
	let mut turn = None;
	let (holding, after, timed, timescale) = loop {
		let snapshot = {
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
		if snapshot.0.len() < 2 {
			// Nothing to hold across reads, so give up any turn before waiting in line for another.
			turn = None;
			break snapshot;
		}
		// Cached objects are all at hand at once, so nothing waits.
		if turn.is_some() || loader.cached(snapshot.0.iter().map(|(_, path)| path)) {
			break snapshot;
		}
		// Retention may prune while it waits, so look again after.
		turn = while_wanted(fill, key, loader.turn()).await;
		if turn.is_none() {
			return true;
		}
	};
	let line = if turn.is_some() { Line::Held } else { Line::Back };
	// Past every group the index holds, which the recording may yet reach.
	let ahead = after.is_none();

	let mut objects = Vec::with_capacity(holding.len());
	for (start, path) in &holding {
		let load = load(loader, index, *start, path, timed, line);
		let Some(loaded) = while_wanted(fill, key, load).await else {
			return true;
		};
		match loaded {
			Ok(object) => objects.push(object),
			// Retention pruning the newest object says nothing of a group the recording has yet
			// to reach.
			Err(Read::Missing) if ahead => return false,
			Err(Read::Missing) => {
				fill.drop_groups(key..key + 1);
				return true;
			}
			// The store still lists it, so a later reader asks again.
			Err(Read::Failed) => {
				let err = moq_net::Error::Stream(moq_net::StreamError::Internal);
				fill.refuse_groups(key..key + 1, err);
				return true;
			}
		}
	}

	let Some(first) = objects.first() else {
		let Some(after) = after else {
			return false;
		};
		// Older than the oldest stored object: pruned, or never stored.
		hole_below(loader, index, fill, key, 0, true, after).await;
		return true;
	};
	let Some(position) = first.entries.iter().position(|entry| entry.sequence >= sequence) else {
		// A gap after the object's last entry.
		let last = first.entries.last().map_or(0, |entry| entry.sequence + 1);
		let recorded = first.skips.is_some();
		match (holding.get(1), after) {
			// The objects after it continue the group, whose head is gone, and bound the gap.
			(Some((continued, _)), _) => {
				fill.drop_groups(sequence..sequence + 1);
				let after = *continued;
				drop((objects, turn));
				hole_below(loader, index, fill, key, last, recorded, after).await;
			}
			(None, Some(after)) => {
				drop(objects);
				hole_below(loader, index, fill, key, last, recorded, after).await;
			}
			// The tail, which the newest object alone bounds, as the live feed's end answers it.
			(None, None) if ended => {
				let hole = Hole::new(last..sequence + 1, Some(first), None, &mut index.lock().unwrap());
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
			Some(first),
			Some(first),
			&mut index.lock().unwrap(),
		);
		fill.hole(hole);
		return true;
	}
	// Earlier objects can age out while the last continuation is being read.
	let deadline = if loader.retention.is_some() {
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
	let start = match position {
		0 => first.frame_start,
		_ => 0,
	};
	// Its head was pruned. A timed group's timestamps then can't be shown never to decrease,
	// even for a tail that starts past it; an untimed one's all share its key.
	if start > frame || (timed && start > 0) {
		fill.drop_groups(sequence..sequence + 1);
		return true;
	}

	// The group's frames, with their indices, across every object holding it.
	let mut stored: Vec<(u64, &Frame)> = (start..).zip(&found.frames).collect();
	let mut end = found.end;
	for object in &objects[1..] {
		let next = start + stored.len() as u64;
		match object.entries.first() {
			Some(entry) if end.is_none() && entry.sequence == sequence && object.frame_start == next => {
				stored.extend((next..).zip(&entry.frames));
				end = entry.end;
			}
			_ => {
				// A continuation went missing, so the group can't be served whole.
				fill.drop_groups(sequence..sequence + 1);
				return true;
			}
		}
	}

	if !settled
		&& ahead
		&& end.is_none()
		&& objects
			.last()
			.and_then(|object| object.entries.last())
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
	let Ok(Some(mut producer)) = fill.accept(sequence, None) else {
		return true;
	};
	if let Some(at) = deadline {
		fill.requests.expire_at(sequence, at);
	}
	for (index, stored) in stored {
		if index < frame {
			continue;
		}
		let written = timestamp(stored.timestamp, timescale, sequence)
			.map_err(|_| moq_net::Error::ProtocolViolation)
			.and_then(|timestamp| producer.write_frame(moq_net::frame::Frame::new(timestamp, stored.payload.clone())));
		if let Err(err) = written {
			tracing::warn!(sequence, %err, "archived group is malformed");
			producer.abort();
			return true;
		}
	}
	let _ = finish(producer, end);
	true
}

/// Answer the hole from `from` up to the object starting at `after`, or refuse `key` for now when
/// the store fails. `recorded` is false when a version 2 object holds the group just below it; a
/// version 3 one there records only skips below its own last group, so it says nothing more.
async fn hole_below<S: ObjectStore>(
	loader: &Arc<Loader<S>>,
	index: &Arc<index::Shared>,
	fill: &Fill,
	key: u64,
	from: u64,
	recorded: bool,
	after: Start,
) {
	// A version 2 object below reads the hole as not found, whatever bounds it above.
	if !recorded {
		return fill.drop_groups(from..after.0);
	}
	let (path, timed) = {
		let index = index.lock().unwrap();
		let listing = index.at(after).filter(|(start, _)| *start == after);
		(listing.map(|(_, path)| path), index.timed())
	};
	let upper = match path {
		Some(path) => {
			let load = load(loader, index, after, &path, timed, Line::Back);
			match while_wanted(fill, key, load).await {
				None => return,
				Some(Ok(object)) => Some(object),
				// Pruned since it was listed, so nothing bounds the hole from above.
				Some(Err(Read::Missing)) => None,
				Some(Err(Read::Failed)) => {
					fill.refuse_groups(key..key + 1, moq_net::StreamError::Internal.into());
					return;
				}
			}
		}
		None => None,
	};
	let Some(upper) = upper else {
		return fill.drop_groups(from..after.0);
	};
	let hole = Hole::new(from..after.0, None, Some(&upper), &mut index.lock().unwrap());
	fill.hole(hole);
}

fn finish(group: group::Producer, end: Option<u64>) -> moq_net::Result<group::Finished> {
	match end {
		Some(end) => group.finish_at(end),
		None => group.finish(),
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
mod tests {
	use super::*;
	use crate::mock::Mock;

	fn index() -> Index {
		let info = Info::new(0, None).unwrap();
		Index::new(
			object_store::path::Path::from("rec/live"),
			object_store::path::Path::from("rec/.skips/live"),
			&info,
		)
		.unwrap()
	}

	#[tokio::test(start_paused = true)]
	async fn a_caught_up_recovery_finishes_after_its_object_is_pruned() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let live = broadcast.create_track("live", track::Info::default()).unwrap();
		let mut live = Live::new(live.clone(), live.requests());
		let entry = Entry {
			sequence: 0,
			frames: vec![Frame {
				timestamp: None,
				payload: "frame".into(),
			}],
			end: None,
		};
		live.push(
			&[Update::Media(Arc::new(Object {
				frame_start: 0,
				entries: vec![entry],
				skips: None,
			}))],
			0,
			&mut index(),
		)
		.unwrap();
		let progress = live.reach.read().supplying(0, 0).unwrap().clone();
		live.close(None).unwrap();

		let track = broadcast.create_track("recovery", track::Info::default()).unwrap();
		let mut group = track
			.append_group(moq_net::frame::Frame::new(Timestamp::unscaled(0), "frame"))
			.unwrap();
		let loader = Arc::new(Loader::new(crate::Store::new(Mock::memory(), "rec"), 0, None));
		let index = Arc::new(index::Shared::new(index()));
		let end = replay_open(&loader, &index, &progress, &mut group, None).await.unwrap();
		assert_eq!(end, None);
		finish(group, end).unwrap();
	}
}
