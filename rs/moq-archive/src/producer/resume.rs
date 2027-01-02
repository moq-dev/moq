//! What a prefix already holds, so a restarted producer continues each track after its last
//! stored frame.

use std::collections::{BTreeMap, HashMap};

use bytes::Bytes;
use futures_util::TryStreamExt;
use futures_util::stream::{self, BoxStream};
use moq_net::track::Position;
use object_store::path::Path;
use object_store::{GetOptions, GetRange, ObjectMeta, ObjectStore, ObjectStoreExt};

use super::Shared;
use super::budget::MIN;
use super::track::Newest;
use crate::consumer::object::TABLE_READ;
use crate::layout::{self, End, Name, SkipRecord, Start, Summary};
use crate::store::PART;
use crate::{Error, ID_MAX, Info, Result, Store};

/// One skip-only record loaded on resume for DVR retention tracking.
pub(super) struct StoredSkip {
	pub seq: u64,
	/// Highest skipped key covered by this record (`run.end - 1` of its last run).
	pub high: u64,
}

/// One track directory as found.
pub(super) enum Resumed {
	/// A readable track.
	Held(Stored),
	/// `.info` expired, as under a lifecycle rule, while objects remain. A run listing the track
	/// fails with [`Error::NotFound`] at this path, since a fresh `.info` cannot vouch for them.
	Expired(Path),
	/// `.info` and every object expired, leaving at most a stale `end` (which a returning track
	/// deletes before creating `.info`) and/or surviving `.skips/<track>/` records whose sequence
	/// numbers a returning track continues past.
	Gone { stored_end: bool, next_skip: u64 },
}

/// One track as stored.
pub(super) struct Stored {
	pub info: Info,
	/// `.info` exactly as stored, which a refresh rewrites.
	pub info_bytes: Bytes,
	/// Media objects a newer media object superseded, oldest first, with their starting group.
	pub superseded: Vec<Start>,
	/// The objects holding the newest group, including any end-only continuation.
	pub newest: Vec<Newest>,
	/// Skip-only records loaded for DVR retention (empty when DVR is disabled).
	pub skips: Vec<StoredSkip>,
	/// Where the track continues, past the last stored frame or declared group end.
	pub next: Option<Position>,
	/// The highest group sequence stored in any media object.
	pub flushed_high: Option<u64>,
	/// The next monotonic sequence number for a skip-only record.
	pub next_skip: u64,
	/// How its last run ended, when the producer that stored it saw that.
	pub end: Option<End>,
}

/// A prefix as found.
pub(super) enum Prefix {
	/// Every track directory by name, to continue.
	Open(HashMap<String, Resumed>),
	/// The broadcast's `.end` says nothing more is recorded: each readable track's clean end.
	Complete(BTreeMap<String, Option<Position>>),
}

/// Read what the prefix holds, charging the producer's share for each media object's table and skip record
/// while it is read.
pub(super) async fn load<S: ObjectStore>(shared: &Shared<S>) -> Result<Prefix> {
	let store = &shared.store;
	let dvr = shared.config.dvr.is_some();
	let prefix = store.prefix();
	let scope = (!prefix.as_ref().is_empty()).then_some(prefix);
	let listed = store.inner().list_with_delimiter(scope).await?;

	// Any object beside the broadcast's `.end` is foreign, wherever the listing puts it.
	let mut ended = false;
	for object in &listed.objects {
		match object.location.filename() {
			Some(layout::BROADCAST_END) => ended = true,
			_ => return Err(Error::Path(object.location.to_string())),
		}
	}
	if ended {
		return Ok(Prefix::Complete(load_ends(store, listed.common_prefixes).await?));
	}

	let mut skips_dir = None;
	let mut tracks = HashMap::new();
	for dir in listed.common_prefixes {
		let segment = dir.filename().ok_or_else(|| Error::Path(dir.to_string()))?;
		if segment == layout::SKIPS_DIR {
			skips_dir = Some(dir);
			continue;
		}
		let name = layout::parse_track(segment)?;
		let track = load_track(shared, &dir).await?;
		tracks.insert(name, track);
	}

	if let Some(skips_root) = skips_dir {
		let mut entries = store.inner().list(Some(&skips_root));
		let mut by_track: HashMap<String, Vec<(u64, u64)>> = HashMap::new();
		while let Some(entry) = entries.try_next().await? {
			let (track_name, seq) = {
				let mut parts = entry
					.location
					.prefix_match(&skips_root)
					.ok_or_else(|| Error::Path(entry.location.to_string()))?;
				let (Some(track_seg), Some(file_seg), None) = (parts.next(), parts.next(), parts.next()) else {
					return Err(Error::Path(entry.location.to_string()));
				};
				(
					layout::parse_track(track_seg.as_ref())?,
					layout::parse_skip(file_seg.as_ref())?,
				)
			};
			by_track.entry(track_name).or_default().push((seq, entry.size));
		}
		for (name, mut records) in by_track {
			records.sort();
			let next_skip = next_skip(records.last().map(|(seq, _)| *seq))?;
			match tracks.get_mut(&name) {
				Some(Resumed::Held(track)) => {
					track.next_skip = next_skip;
					if dvr {
						let dir = layout::track_skips_dir(prefix, &name)?;
						for (seq, size) in records {
							let path = crate::path::push(&dir, &layout::skip_name(seq)?)?;
							// No release stored a larger one.
							if size > MIN {
								return Err(Error::Conflict(path.to_string()));
							}
							let Some(_charge) = shared.charge(size as usize).await else {
								// All positions are known. Sealing needs no DVR retention history.
								return Ok(Prefix::Open(tracks));
							};
							let high = SkipRecord::decode_high(&store.read(&path, size).await?)?;
							track.skips.push(StoredSkip { seq, high });
						}
					}
				}
				Some(Resumed::Gone { next_skip: slot, .. }) => *slot = next_skip,
				Some(Resumed::Expired(_)) => {}
				None => {
					// A lifecycle rule may have expired the track's directory while `.skips/<track>/`
					// records remain; ignore them unless the track returns, in which case continue
					// past their sequence numbers without create-only collisions.
					tracks.insert(
						name,
						Resumed::Gone {
							stored_end: false,
							next_skip,
						},
					);
				}
			}
		}
	}

	Ok(Prefix::Open(tracks))
}

/// The clean end of each track directory of a complete prefix, skipping one whose `.info` expired.
/// Nothing is recorded on top, so no object is read or checked.
async fn load_ends<S: ObjectStore>(store: &Store<S>, dirs: Vec<Path>) -> Result<BTreeMap<String, Option<Position>>> {
	let mut ends = BTreeMap::new();
	for dir in dirs {
		let segment = dir.filename().ok_or_else(|| Error::Path(dir.to_string()))?;
		if segment == layout::SKIPS_DIR {
			continue;
		}
		let name = layout::parse_track(segment)?;
		// Listed first, as on resume: a store may refuse a GET of a key it does not hold. `.info`
		// sorts before every object and `end` after, so a store that lists in order, as S3 does,
		// skips the objects between.
		let info_path = crate::path::push(&dir, layout::TRACK_INFO)?;
		if !lists(store.inner().list(Some(&dir)), &info_path).await? {
			continue;
		}
		let last = Start {
			group: ID_MAX,
			frame: ID_MAX,
		};
		let last = crate::path::push(&dir, &last.name()?)?;
		let end_path = crate::path::push(&dir, layout::TRACK_END)?;
		let end = match lists(store.inner().list_with_offset(Some(&dir), &last), &end_path).await? {
			true => Some(End::decode(&store.inner().get(&end_path).await?.bytes().await?)?.position()),
			false => None,
		};
		ends.insert(name, end);
	}
	Ok(ends)
}

/// Whether a listing names `path`, reading no further once it does.
async fn lists(mut listing: BoxStream<'_, object_store::Result<ObjectMeta>>, path: &Path) -> Result<bool> {
	while let Some(entry) = listing.try_next().await? {
		if entry.location == *path {
			return Ok(true);
		}
	}
	Ok(false)
}

/// The sequence number after the `last` record's.
pub(super) fn next_skip(last: Option<u64>) -> Result<u64> {
	last.map_or(Ok(0), |seq| seq.checked_add(1).ok_or(Error::Overflow))
}

/// Without metadata even an undecodable stale end must not prevent recovery
/// of an otherwise empty track.
pub(super) fn expired(info_path: Path, media: bool, stored_end: bool) -> Resumed {
	if media {
		Resumed::Expired(info_path)
	} else {
		Resumed::Gone {
			stored_end,
			next_skip: 0,
		}
	}
}

async fn load_track<S: ObjectStore>(shared: &Shared<S>, dir: &Path) -> Result<Resumed> {
	let store = &shared.store;
	let dvr = shared.config.dvr.is_some();
	let entries: Vec<_> = store.inner().list(Some(dir)).try_collect().await?;

	// Every key read here comes from the listing: a store may refuse, rather than report missing,
	// a GET of a key it does not hold. `.info` is decoded first, so an archive in another format
	// version is refused as such, whatever its other keys look like. The producer writes it before
	// anything else of its track, so only expiry or a manual delete leaves a directory without it.
	let info_path = crate::path::push(dir, layout::TRACK_INFO)?;
	let info = match entries.iter().any(|entry| entry.location == info_path) {
		true => {
			let bytes = store.inner().get(&info_path).await?.bytes().await?;
			Some((Info::decode(&bytes)?, bytes))
		}
		false => None,
	};
	let mut end_path = None;
	let mut objects = Vec::new();
	for entry in entries {
		// A flat listing only returns objects directly under the track; anything deeper is foreign.
		if entry.location.prefix_match(dir).is_none_or(|parts| parts.count() != 1) {
			return Err(Error::Path(entry.location.to_string()));
		}
		let filename = entry
			.location
			.filename()
			.ok_or_else(|| Error::Path(entry.location.to_string()))?;
		match Name::parse(filename)? {
			Name::Info => {}
			Name::End => end_path = Some(entry.location),
			Name::Object(start) => {
				objects.push(Newest {
					start,
					size: entry.size,
				});
			}
		}
	}
	let Some((info, info_bytes)) = info else {
		return Ok(expired(info_path, !objects.is_empty(), end_path.is_some()));
	};
	let timed = info.timescale.is_some();
	let end = match end_path {
		Some(path) => Some(End::decode(&store.inner().get(&path).await?.bytes().await?)?),
		None => None,
	};
	objects.sort_by_key(|object| object.start);

	let mut retained = 0;
	let mut flushed_high = None;
	let next = match objects.last() {
		Some(&Newest { start, size }) => {
			let path = crate::path::push(dir, &start.name()?)?;
			let _charge = shared.charge(size.min(PART) as usize).await.ok_or_else(|| {
				Error::Source(format!(
					"Finisher::finish interrupted resume while waiting for memory to read {path}"
				))
			})?;
			let table = summary(store, &path, size, timed).await?;
			if table.start != start {
				return Err(Error::Path(path.to_string()));
			}
			// An end-only object is written immediately after the media it closes.
			// The newest group may be split across objects. Match the consumer's
			// protected boundary by retaining the object at or before frame zero,
			// then every continuation after it.
			retained = retained_newest(&objects, start);
			flushed_high = Some(table.last);
			Some(table.next)
		}
		None => None,
	};

	let newest = objects.split_off(objects.len().saturating_sub(retained));
	let superseded = match dvr {
		true => objects.iter().map(|object| object.start).collect(),
		false => Vec::new(),
	};
	Ok(Resumed::Held(Stored {
		info,
		info_bytes,
		superseded,
		newest,
		skips: Vec::new(),
		next,
		flushed_high,
		next_skip: 0,
		end,
	}))
}

/// Summarize the table of the object at `path`, which was listed with `size` bytes, however long it
/// is: it is read a part at a time, up to [`PART`], with none kept once the next is asked for.
///
/// Objects never change, so one of another size is not the one listed. It is refused before its
/// body is read, which could take more memory than was charged.
async fn summary<S: ObjectStore>(store: &Store<S>, path: &Path, size: u64, timed: bool) -> Result<Summary> {
	let parts = stream::try_unfold(0, |from| async move {
		if from == size {
			return Ok(None);
		}
		// As much again as was read, since the table's length is stored nowhere.
		let to = size.min(from + from.clamp(TABLE_READ, PART));
		let options = GetOptions {
			range: Some(GetRange::Bounded(from..to)),
			..Default::default()
		};
		let part = store.inner().get_opts(path, options).await?;
		if part.meta.size != size || part.range != (from..to) {
			return Err(Error::Conflict(path.to_string()));
		}
		let bytes = part.bytes().await?;
		// The store cut the part short, so the next one would not follow it.
		if bytes.len() as u64 != to - from {
			return Err(Error::Table);
		}
		Ok(Some((bytes, to)))
	});
	Summary::read(std::pin::pin!(parts), size, timed).await
}

/// Number of listed objects protected by the newest split group, including its head.
fn retained_newest(objects: &[Newest], newest: Start) -> usize {
	let head = Start {
		group: newest.group,
		frame: 0,
	};
	let first = objects
		.partition_point(|candidate| candidate.start <= head)
		.saturating_sub(1);
	objects.len() - first
}

#[cfg(test)]
mod test {
	use super::{Newest, retained_newest};
	use crate::layout::Start;

	fn start(group: u64, frame: u64) -> Start {
		Start { group, frame }
	}

	fn stored(start: Start) -> Newest {
		Newest { start, size: 1 }
	}

	#[test]
	fn split_newest_group_keeps_its_head_and_continuations() {
		let objects = [start(4, 0), start(5, 0), start(5, 12), start(5, 24)].map(stored);
		assert_eq!(retained_newest(&objects, start(5, 24)), 3);
	}

	#[test]
	fn end_only_newest_continuation_keeps_the_previous_group_head() {
		let objects = [start(4, 0), start(4, 18)].map(stored);
		assert_eq!(retained_newest(&objects, start(4, 18)), 2);
	}
}
