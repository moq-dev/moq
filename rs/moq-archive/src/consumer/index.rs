//! One track's object keys, listed once, extended after its newest key, and listed whole again
//! to drop what the store pruned.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{self, Bound};
use std::sync::Mutex;
use std::time::Duration;

use futures_util::TryStreamExt;
use kio::clock::Wall;
use moq_net::Timescale;
use object_store::path::Path;
use object_store::{ObjectMeta, ObjectStore, ObjectStoreExt};

use crate::layout::{self, End, Name, SkipRecord, SkipSet};
use crate::{Error, Info, Result};

/// Where an object starts: its first sequence and that sequence's first frame index.
pub(super) type Start = (u64, u64);

/// A media object's key and storage timestamp, independent of playback time.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Stored {
	pub path: Path,
	pub modified: Wall,
}

pub(super) type Listing = (Start, Stored);

/// What one listing of a track's directory found.
#[derive(Default)]
pub(super) struct Listed {
	/// The objects new since the cursor, oldest first.
	pub objects: Vec<Listing>,
	/// The track's `end`, when asked for.
	pub end: Option<End>,
}

/// A track's stored objects, by where each starts.
///
/// Retention deletes objects that a listing after the newest key never sees, so the whole
/// directory is listed again once the objects added since its last whole listing outnumber the
/// ones that listing found, and whenever a read finds one gone. The index then holds at most
/// about twice what the store retains, for one listed key per added object.
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq, Hash))]
pub(super) struct Index {
	pub dir: Path,
	pub timescale: Option<Timescale>,
	/// Each object's key. A group's sequence is its start, so these sort by time too.
	objects: BTreeMap<Start, Stored>,
	pub retention: Option<Duration>,
	/// Object timestamps need not follow key order. Drain just the due entries on access,
	/// including after the final listing, without scanning the whole track for each fill.
	deadlines: BTreeSet<(Wall, Start)>,
	/// Every object before this has its entry in `deadlines`, wherever the newest object is now.
	armed: Start,
	/// A retained object's final group whose continuation was pruned. At
	/// most one such group per object, forgotten with the object itself.
	torn: BTreeMap<Start, u64>,
	/// `.info`, which a listing of the whole directory starts after.
	origin: Path,
	/// The newest key the live feed took, which the next listing starts after.
	cursor: Path,
	/// The newest start ever indexed. Only objects after it are added, so one dropped up to it,
	/// because the store pruned it or a read found it gone, never comes back from a stale listing.
	known: Option<Start>,
	/// How many objects the last whole listing found, and how many listings added since.
	listed: usize,
	added: usize,
	/// The skip runs the track's skip-only records hold.
	pub skips: SkipSet,
	/// The runs each skip-only record read holds, by key, so a record retention pruned drops its
	/// runs from `skips`.
	records: BTreeMap<Path, Vec<ops::Range<u64>>>,
	/// The track's skip-only record directory, `.skips/<track>`.
	skips_dir: Path,
	/// The newest skip-only record read, which the next listing of them starts after.
	skips_cursor: Option<Path>,
	/// Whether a whole listing of the objects dropped some since the records were last listed
	/// whole, so the next listing of them covers the whole directory too.
	skips_due: bool,
	/// The keys of holes every version 3 bound answered as not found, which a skip-only record
	/// listed later turns skipped.
	pub lost: SkipSet,
}

impl Index {
	pub fn new(dir: Path, skips_dir: Path, info: &Info) -> Result<Self> {
		let origin = crate::path::push(&dir, layout::TRACK_INFO)?;
		Ok(Self {
			dir,
			skips: SkipSet::default(),
			records: BTreeMap::new(),
			skips_dir,
			skips_cursor: None,
			skips_due: false,
			lost: SkipSet::default(),
			timescale: info.timescale,
			objects: BTreeMap::new(),
			retention: None,
			deadlines: BTreeSet::new(),
			armed: Start::default(),
			torn: BTreeMap::new(),
			cursor: origin.clone(),
			origin,
			known: None,
			listed: 0,
			added: 0,
		})
	}

	/// How many objects it holds.
	#[cfg(test)]
	pub fn len(&self) -> usize {
		self.objects.len()
	}

	pub fn timed(&self) -> bool {
		self.timescale.is_some()
	}

	/// Add the objects a listing found that are newer than any indexed before.
	fn add(&mut self, objects: &[Listing]) {
		for (start, stored) in objects {
			if Some(*start) > self.known {
				self.objects.insert(*start, stored.clone());
				self.known = Some(*start);
				self.added += 1;
			} else if let Some(existing) = self.objects.get_mut(start) {
				// The recorder can refresh its newest objects under the same immutable keys,
				// even one already armed since the store deleted others around it.
				let modified = existing.modified.max(stored.modified);
				if let Some(age) = self.retention
					&& let Some(at) = existing.modified.checked_add(age)
					&& self.deadlines.remove(&(at, *start))
					&& let Some(at) = modified.checked_add(age)
				{
					self.deadlines.insert((at, *start));
				}
				existing.modified = modified;
			}
		}
		// Arm an object once, when the newest group no longer needs it. Deleting the newest
		// object moves `protected` back, before objects already armed.
		if let Some(age) = self.retention
			&& let Some(protected) = self.protected()
			&& self.armed < protected
		{
			for (&start, stored) in self.objects.range(self.armed..protected) {
				if let Some(at) = stored.modified.checked_add(age) {
					self.deadlines.insert((at, start));
				}
			}
			self.armed = protected;
		}
	}

	/// Keep the newest object, including the head when it continues a split group.
	fn protected(&self) -> Option<Start> {
		let (&last, _) = self.objects.last_key_value()?;
		Some(
			self.objects
				.range(..=(last.0, 0))
				.next_back()
				.map_or(last, |(&head, _)| head),
		)
	}

	/// When a group leaves the track cache. Every object holding it must still be available.
	pub fn deadline(&self, sequence: u64) -> Option<Wall> {
		let age = self.retention?;
		// The first object of a split group may also contain older groups.
		// Only the split group needs those earlier frames.
		let Some((&last, _)) = self.objects.last_key_value() else {
			return Some(Wall::now());
		};
		if sequence >= last.0 {
			return None;
		}
		let Some((&head, _)) = self.objects.range(..=(sequence, 0)).next_back() else {
			return Some(Wall::now());
		};
		self.objects
			.range(head..=(sequence, u64::MAX))
			.filter_map(|(_, stored)| stored.modified.checked_add(age))
			.min()
	}

	pub fn expire(&mut self, mut evict: impl FnMut(&Path)) {
		if self.retention.is_none() {
			return;
		}
		let now = Wall::now();
		let protected = self.protected();
		while let Some(&(at, start)) = self.deadlines.first()
			&& at <= now
		{
			self.deadlines.pop_first();
			// The store can remove the newest before an older object, promoting a fallback.
			if Some(start) >= protected {
				// Arm it again once a newer object replaces it.
				self.armed = self.armed.min(start);
				continue;
			}
			if let Some(stored) = self.objects.get(&start) {
				evict(&stored.path);
				self.discard(start);
			}
		}
	}

	pub fn expired(&self, sequence: u64) -> bool {
		self.deadline(sequence).is_some_and(|at| Wall::now() >= at)
	}

	pub fn contains(&self, start: Start) -> bool {
		self.objects.contains_key(&start)
	}

	/// The newest start ever indexed, when the next refresh should list the whole directory,
	/// which [`Self::reconcile`] then reconciles up to.
	fn due(&self) -> Option<Option<Start>> {
		(self.added > self.listed).then_some(self.known)
	}

	/// Take in a listing of the whole directory, `found`: drop the objects up to `through`, all
	/// indexed before it began, that it no longer holds, since the store pruned them, and add
	/// the newer ones. The cursor stays, so the live feed still takes the new ones.
	fn reconcile(&mut self, through: Option<Start>, found: &[Listing]) {
		let mut previous = None;
		let before = self.objects.len();
		self.objects.retain(|start, stored| {
			let keep = Some(*start) > through || found.binary_search_by_key(start, |(start, _)| *start).is_ok();
			if keep {
				previous = Some(*start);
			} else {
				if let Some(at) = self.retention.and_then(|age| stored.modified.checked_add(age)) {
					self.deadlines.remove(&(at, *start));
				}
				self.torn.remove(start);
				if start.1 != 0
					&& let Some(key) = previous
				{
					self.torn.entry(key).or_insert(start.0);
				}
			}
			keep
		});
		let dropped = self.objects.len() < before;
		self.add(found);
		if dropped {
			self.skips_due = true;
			self.trim_lost();
		}
		self.listed = found.len();
		self.added = 0;
	}

	/// Publish all consequences before a second, cancellable listing.
	fn remove(&mut self, failed: Start) -> bool {
		if !self.discard(failed) {
			return false;
		}
		self.skips_due = true;
		true
	}

	/// Local expiry leaves skip-only records in place.
	fn discard(&mut self, failed: Start) -> bool {
		let Some(stored) = self.objects.remove(&failed) else {
			return false;
		};
		if let Some(at) = self.retention.and_then(|age| stored.modified.checked_add(age)) {
			self.deadlines.remove(&(at, failed));
		}
		self.torn.remove(&failed);
		if failed.1 != 0
			&& let Some((&key, _)) = self.objects.range(..failed).next_back()
		{
			self.torn.entry(key).or_insert(failed.0);
		}
		self.trim_lost();
		true
	}

	/// Note that objects were dropped as pruned.
	fn trim_lost(&mut self) {
		// The keys below the oldest object retained are expired history, so a record retention
		// kept that covers them only that late is passed over, which keeps the set bounded.
		let oldest = self.objects.first_key_value().map_or(0, |(start, _)| start.0);
		self.lost.remove(0..oldest);
	}

	pub fn torn(&self, start: Start) -> Option<u64> {
		self.torn.get(&start).copied()
	}

	/// The newest object, which holds the newest stored sequence, or the newest one holding a
	/// sequence `below` another.
	pub fn newest(&self, below: Option<u64>) -> Option<(Start, Path)> {
		let end = below.map_or(Bound::Unbounded, |below| Bound::Excluded((below, 0)));
		self.objects
			.range((Bound::Unbounded, end))
			.next_back()
			.map(|(start, stored)| (*start, stored.path.clone()))
	}

	/// The object that may hold this frame or the end at this position.
	pub fn at(&self, position: Start) -> Option<(Start, Path)> {
		self.objects
			.range(..=position)
			.next_back()
			.map(|(start, stored)| (*start, stored.path.clone()))
	}

	/// Where the object after the one starting at `start` starts.
	pub fn after(&self, start: Start) -> Option<Start> {
		let after = (Bound::Excluded(start), Bound::Unbounded);
		self.objects.range(after).next().map(|(start, _)| *start)
	}

	/// The objects holding group `sequence` from frame `frame` on, oldest first: the last one
	/// starting at or before it, then each continuing the group. Also the start of the first
	/// object after them, which bounds a gap.
	pub fn holding(&self, sequence: u64, frame: u64) -> (Vec<(Start, Path)>, Option<Start>) {
		let mut holding = Vec::new();
		if let Some(listing) = self.at((sequence, frame)) {
			holding.push(listing);
		}
		let mut after = None;
		for (start, stored) in self.objects.range((sequence, frame.saturating_add(1))..) {
			if start.0 != sequence {
				after = Some(*start);
				break;
			}
			holding.push((*start, stored.path.clone()));
		}
		(holding, after)
	}

	/// The objects that may hold the newest group starting at or before `limit`, in the track's
	/// timescale, newest first: from the newest object starting a group at or before it, or the
	/// oldest object when none does, through the last object starting at or before it. Every later
	/// object holds only later groups. One continuing a group the next object still continues
	/// starts none, so it is skipped.
	pub fn around(&self, limit: u64) -> Vec<(Start, Path)> {
		let last = (limit, u64::MAX);
		let from = self
			.objects
			.range(..=last)
			.rev()
			.find(|(start, _)| start.1 == 0)
			.map_or((0, 0), |(start, _)| *start);

		let mut around = Vec::new();
		let mut objects = self.objects.range(from..=last).peekable();
		while let Some((start, stored)) = objects.next() {
			let continued = start.1 > 0 && objects.peek().is_some_and(|(next, _)| next.0 == start.0);
			if !continued {
				around.push((*start, stored.path.clone()));
			}
		}
		around.reverse();
		around
	}
}

/// Take in the objects new since `index`'s cursor and return them, with the track's `end` when
/// `end` is set. When the index is due, the listing covers the whole directory, dropping what
/// the store pruned.
pub(super) async fn refresh<S: ObjectStore>(store: &S, index: &Mutex<Index>, end: bool) -> Result<Listed> {
	let (dir, from, cursor, through) = {
		let index = index.lock().unwrap();
		let through = index.due();
		let from = if through.is_some() {
			index.origin.clone()
		} else if index.retention.is_some()
			&& let Some((&latest, _)) = index.objects.last_key_value()
		{
			// The recorder rewrites at most its last media object and an end-only
			// continuation. An exclusive offset just before them includes both, even
			// for a group split across a whole recording. A fill may have indexed
			// objects past the live cursor, which the live feed still needs to see.
			let (group, frame) = match latest.1 {
				0 => latest,
				_ => index.objects.keys().rev().nth(1).copied().unwrap_or(latest),
			};
			let mut before = layout::Start { group, frame }.name()?;
			before.pop();
			crate::path::push(&index.dir, &before)?.min(index.cursor.clone())
		} else {
			index.cursor.clone()
		};
		(index.dir.clone(), from, index.cursor.clone(), through)
	};
	let mut listed = list(store, &dir, &from, end).await?;
	let mut index = index.lock().unwrap();
	if let Some(through) = through {
		index.reconcile(through, &listed.objects);
	} else {
		index.add(&listed.objects);
		if from == index.origin {
			index.listed = listed.objects.len();
			index.added = 0;
		}
	}
	if from != cursor {
		listed.objects.retain(|(_, stored)| stored.path > cursor);
	}
	if let Some((_, stored)) = listed.objects.last() {
		index.cursor = stored.path.clone();
	}
	Ok(listed)
}

/// Only exhaustion proves absence. A matching key wins immediately, even on an
/// unordered stream that might fail later.
fn confirmation(path: &Path, next: Option<&Path>) -> Option<bool> {
	match next {
		None => Some(true),
		Some(key) if key == path => Some(false),
		Some(_) => None,
	}
}

async fn missing(
	mut listing: futures_util::stream::BoxStream<'_, object_store::Result<ObjectMeta>>,
	path: &Path,
	mut collect: Option<&mut Vec<ObjectMeta>>,
) -> Result<bool> {
	loop {
		let next = listing.try_next().await?;
		if let Some(gone) = confirmation(path, next.as_ref().map(|meta| &meta.location)) {
			return Ok(gone);
		}
		if let (Some(metas), Some(meta)) = (&mut collect, next) {
			metas.push(meta);
		}
	}
}

/// Take in the skip-only records new since `index`'s skip cursor, in write order, and return the
/// runs they turn skipped among the keys [`Index::lost`] holds. After objects were pruned, the
/// listing covers the whole directory, dropping the runs of each record retention deleted too.
///
/// A record that fails to read fails the refresh, unless a listing confirms retention deleted it
/// since it was listed.
pub(super) async fn refresh_skips<S: ObjectStore>(store: &S, index: &Mutex<Index>) -> Result<Vec<ops::Range<u64>>> {
	let (dir, cursor) = {
		let mut index = index.lock().unwrap();
		let cursor = match std::mem::take(&mut index.skips_due) {
			true => None,
			false => index.skips_cursor.clone(),
		};
		(index.skips_dir.clone(), cursor)
	};
	let metas: Vec<_> = match &cursor {
		Some(cursor) => store.list_with_offset(Some(&dir), cursor).try_collect().await?,
		None => store.list(Some(&dir)).try_collect().await?,
	};
	let mut records = Vec::with_capacity(metas.len());
	for meta in metas {
		if meta.location.prefix_match(&dir).is_none_or(|parts| parts.count() != 1) {
			return Err(Error::Path(meta.location.to_string()));
		}
		let filename = meta
			.location
			.filename()
			.ok_or_else(|| Error::Path(meta.location.to_string()))?;
		records.push((layout::parse_skip(filename)?, meta.location));
	}
	records.sort();
	if cursor.is_none() {
		let mut index = index.lock().unwrap();
		let before = index.records.len();
		index
			.records
			.retain(|path, _| records.binary_search_by(|(_, listed)| listed.cmp(path)).is_ok());
		if index.records.len() < before {
			let mut skips = SkipSet::default();
			for run in index.records.values().flatten() {
				skips.insert(run.clone());
			}
			index.skips = skips;
		}
	}
	let mut late = Vec::new();
	for (_, path) in records {
		if index.lock().unwrap().records.contains_key(&path) {
			continue;
		}
		let record = match store.get(&path).await {
			Ok(got) => SkipRecord::decode(&got.bytes().await?)?,
			Err(err) => {
				if !missing(store.list(Some(&dir)), &path, None).await? {
					return Err(err.into());
				}
				// Retention deleted it since it was listed.
				continue;
			}
		};
		let mut index = index.lock().unwrap();
		for run in &record.skips {
			index.skips.insert(run.clone());
			let taken = index.lost.take_range(run.clone());
			late.extend(taken);
		}
		index.records.insert(path.clone(), record.skips);
		if index.skips_cursor.as_ref().is_none_or(|cursor| path > *cursor) {
			index.skips_cursor = Some(path);
		}
	}
	Ok(late)
}

/// Confirm that the object starting at `failed`, which a read failed on, is gone, and if so drop
/// it and every other object the store pruned, by a listing of the whole directory. Returns
/// whether it is gone; true without listing when another read dropped it already.
///
/// A store scoped to a prefix may refuse a read of a missing key rather than report it missing,
/// and any read may fail for a while, so the failure itself proves nothing. Only a listing from
/// the indexed object before it that ends without its key drops it; one that finds it stops
/// there, keeping it for the next read without listing the whole track. A listing of the key
/// itself would not do: some stores list under a prefix as a directory, finding nothing. So a
/// key the store lists but fails to serve, as a listing lagging its deletes would, fails each
/// read until the listing catches up.
///
/// Retention prunes the oldest objects first, so the failed one is usually the oldest indexed,
/// whose confirming listing covers the whole directory and reconciles it too.
pub(super) async fn pruned<S: ObjectStore>(store: &S, index: &Mutex<Index>, failed: Start) -> Result<bool> {
	let (dir, offset, path, origin, through) = {
		let index = index.lock().unwrap();
		let Some(stored) = index.objects.get(&failed) else {
			return Ok(true);
		};
		let offset = match index.objects.range(..failed).next_back() {
			Some((_, before)) => before.path.clone(),
			None => index.origin.clone(),
		};
		(
			index.dir.clone(),
			offset,
			stored.path.clone(),
			index.origin.clone(),
			index.known,
		)
	};
	// Object stores promise no listing order, so only the listing's end shows it gone.
	let listing = store.list_with_offset(Some(&dir), &offset);
	let mut metas = Vec::new();
	if !missing(listing, &path, (offset == origin).then_some(&mut metas)).await? {
		return Ok(false);
	}

	let (listed, through) = match offset == origin {
		true => (Ok(parse(&dir, metas)?.0), through),
		false => {
			let through = {
				let mut index = index.lock().unwrap();
				if !index.remove(failed) {
					return Ok(true);
				}
				index.known
			};
			(
				list(store, &dir, &origin, false).await.map(|listed| listed.objects),
				through,
			)
		}
	};
	let mut index = index.lock().unwrap();
	match listed {
		Ok(objects) => index.reconcile(through, &objects),
		// It is gone either way; the next read that finds another gone lists again.
		Err(err) => tracing::warn!(%dir, %err, "archived track is unavailable to list"),
	}
	Ok(true)
}

/// List a track's directory after `cursor`, refusing anything the layout does not name, and
/// read its `end` when `end` is set. `.info` sorts before every object key and `end` sorts after,
/// so listing after `.info` lists everything else. Object stores promise no listing order, so it
/// is sorted here.
pub(super) async fn list<S: ObjectStore>(store: &S, dir: &Path, cursor: &Path, end: bool) -> Result<Listed> {
	let metas: Vec<_> = store.list_with_offset(Some(dir), cursor).try_collect().await?;
	let (objects, end_path) = parse(dir, metas)?;
	let mut listed = Listed { objects, end: None };
	if let Some(path) = super::replay_end(end, end_path) {
		// The producer writes every clean `end` before the broadcast's `.end`, so a track without
		// one stopped without finishing.
		listed.end = Some(End::decode(&store.get(&path).await?.bytes().await?)?);
	}
	Ok(listed)
}

/// Sort a listing of a track's directory into its objects, oldest first, and its `end` key,
/// refusing anything the layout does not name.
fn parse(dir: &Path, metas: Vec<ObjectMeta>) -> Result<(Vec<Listing>, Option<Path>)> {
	let mut objects = Vec::new();
	let mut end = None;
	for meta in metas {
		// A listing is recursive; anything deeper than the track's own entries is foreign.
		if meta.location.prefix_match(dir).is_none_or(|parts| parts.count() != 1) {
			return Err(Error::Path(meta.location.to_string()));
		}
		let filename = meta
			.location
			.filename()
			.ok_or_else(|| Error::Path(meta.location.to_string()))?;
		match Name::parse(filename)? {
			Name::Info => {}
			Name::End => end = Some(meta.location),
			Name::Object(start) => {
				let modified = u64::try_from(meta.last_modified.timestamp()).map_or(Wall::UNIX_EPOCH, |secs| {
					Wall::UNIX_EPOCH.saturating_add(Duration::new(secs, meta.last_modified.timestamp_subsec_nanos()))
				});
				objects.push((
					(start.group, start.frame),
					Stored {
						path: meta.location,
						modified,
					},
				));
			}
		}
	}
	objects.sort();
	Ok((objects, end))
}

/// A track's `.info`, or `None` when it expired, as under a store lifecycle rule. `expired` says
/// an earlier call confirmed that already, so a failed GET alone keeps it so.
///
/// A store scoped to a prefix may refuse a GET of a missing key rather than report it missing,
/// so only a listing of the directory that ends without `.info` confirms it gone, as in
/// [`pruned`]; one that holds it lets the GET's error stand.
pub(super) async fn info<S: ObjectStore>(store: &S, dir: &Path, expired: bool) -> Result<Option<Info>> {
	let path = crate::path::push(dir, layout::TRACK_INFO)?;
	let got = match store.get(&path).await {
		Ok(got) => got,
		Err(_) if expired => return Ok(None),
		Err(err) => {
			if !missing(store.list(Some(dir)), &path, None).await? {
				return Err(err.into());
			}
			return Ok(None);
		}
	};
	Ok(Some(Info::decode(&got.bytes().await?)?))
}

#[cfg(test)]
mod model;
#[cfg(test)]
mod test;
