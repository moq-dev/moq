//! What a prefix already holds, so a restarted producer continues each track after its last
//! stored frame.

use std::collections::HashMap;

use bytes::Bytes;
use futures_util::TryStreamExt;
use moq_net::track::Position;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};

use super::budget::{MIN, Share};
use super::track::Newest;
use crate::consumer::object;
use crate::layout::{self, End, Name, SkipRecord, Start};
use crate::{Error, Info, Result, Store};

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
	/// The newest media object and any end-only continuation.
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

/// Every track directory by name, or `None` when the broadcast's `.end` says it is complete.
pub(super) async fn load<S: ObjectStore>(
	store: &Store<S>,
	share: &Share,
	dvr: bool,
) -> Result<Option<HashMap<String, Resumed>>> {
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
		return Ok(None);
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
		let track = load_track(store, share, &dir, dvr).await?;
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
							let _charge = share.charge(size as usize).await;
							let record = SkipRecord::decode(&store.read(&path, size).await?)?;
							let high = record.skips.last().ok_or(Error::Empty)?.end - 1;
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

	Ok(Some(tracks))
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

async fn load_track<S: ObjectStore>(store: &Store<S>, share: &Share, dir: &Path, dvr: bool) -> Result<Resumed> {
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
			// Its table alone, which fits the charge even if an earlier release stored a larger object.
			let _charge = share.charge(size.min(MIN) as usize).await;
			let (table, _) = object::table(store.inner(), &path, timed, false, u64::MAX).await?;
			if table.start()? != start {
				return Err(Error::Path(path.to_string()));
			}
			// An end-only object is written immediately after the media it closes.
			retained = if table.entries.first().is_some_and(|entry| entry.frames.is_empty()) {
				2
			} else {
				1
			};
			flushed_high = table.entries.last().map(|entry| entry.sequence);
			Some(table.next()?)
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
