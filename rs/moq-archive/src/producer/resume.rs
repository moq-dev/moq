//! What a prefix already holds, so a restarted producer continues each track after its last
//! stored frame.

use std::collections::HashMap;

use bytes::Bytes;
use futures::TryStreamExt;
use moq_net::track::Position;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};

use crate::layout::{self, End, Name, Object, Start};
use crate::{Error, Info, Result, Store};

/// One track directory as found.
pub(super) enum Resumed {
	/// A readable track.
	Held(Stored),
	/// `.info` expired, as under a lifecycle rule, while objects remain. A run listing the track
	/// fails with [`Error::NotFound`] at this path, since a fresh `.info` cannot vouch for them.
	Expired(Path),
	/// `.info` and every object expired, leaving only a stale `end`, which a returning track
	/// deletes before it creates `.info`, or nothing at all.
	Gone,
}

/// One track as stored.
pub(super) struct Stored {
	pub info: Info,
	/// `.info` exactly as stored, which a refresh rewrites.
	pub info_bytes: Bytes,
	/// Objects a newer media object superseded, oldest first.
	pub superseded: Vec<Path>,
	/// The newest media object and any end-only continuation.
	pub newest: Vec<Path>,
	/// Where the track continues, past the last stored frame or declared group end.
	pub next: Option<Position>,
	/// How its last run ended, when the producer that stored it saw that.
	pub end: Option<End>,
}

/// Every track directory by name, or `None` when the broadcast's `.end` says it is complete.
pub(super) async fn load<S: ObjectStore>(store: &Store<S>) -> Result<Option<HashMap<String, Resumed>>> {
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

	let mut tracks = HashMap::new();
	for dir in listed.common_prefixes {
		let segment = dir.filename().ok_or_else(|| Error::Path(dir.to_string()))?;
		let name = layout::parse_track(segment)?;
		let track = load_track(store, &dir).await?;
		tracks.insert(name, track);
	}
	Ok(Some(tracks))
}

async fn load_track<S: ObjectStore>(store: &Store<S>, dir: &Path) -> Result<Resumed> {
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
	let mut objects: Vec<(Start, Path)> = Vec::new();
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
			Name::Object(start) => objects.push((start, entry.location)),
		}
	}
	let Some((info, info_bytes)) = info else {
		return Ok(match objects.is_empty() {
			true => Resumed::Gone,
			false => Resumed::Expired(info_path),
		});
	};
	let timed = info.timescale.is_some();
	let end = match end_path {
		Some(path) => Some(End::decode(&store.inner().get(&path).await?.bytes().await?)?),
		None => None,
	};
	objects.sort();

	let mut retained = 0;
	let next = match objects.last() {
		Some((start, path)) => {
			let object = Object::decode(store.inner().get(path).await?.bytes().await?, timed)?;
			if object.start()? != *start {
				return Err(Error::Path(path.to_string()));
			}
			// An end-only object is written immediately after the media it closes.
			retained = if object.is_end_only() { 2 } else { 1 };
			Some(object.next()?)
		}
		None => None,
	};

	let newest = objects.split_off(objects.len().saturating_sub(retained));
	Ok(Resumed::Held(Stored {
		info,
		info_bytes,
		superseded: objects.into_iter().map(|(_, path)| path).collect(),
		newest: newest.into_iter().map(|(_, path)| path).collect(),
		next,
		end,
	}))
}
