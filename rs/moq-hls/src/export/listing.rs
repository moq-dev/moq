//! Listing a broadcast's renditions in the master playlist.

use std::{sync::Arc, time::Duration};

#[cfg(doc)]
use super::Config;
use super::{
	Broadcaster, Include, limit, master,
	rendition::{Kind, Rendition, vod},
	source::{Source, Sources},
};

impl Broadcaster {
	/// The same visible renditions as the master, with the include each belongs to, if any.
	#[cfg(feature = "server")]
	pub(crate) fn siblings(&self) -> Vec<(Arc<Rendition>, Option<Arc<super::include::Listed>>)> {
		self.listed_with_includes(false).collect()
	}

	/// The media playlist of one of the [`siblings`](Self::siblings), relative to another media
	/// playlist. An `included` one nests three more directories below the master.
	#[cfg(feature = "server")]
	pub(crate) fn sibling_uri(
		&self,
		rendition: &Rendition,
		at: Option<&Include>,
		query: Option<&str>,
		included: bool,
	) -> String {
		let uri = self.uri(rendition, at, query);
		let prefix = if included { "../../../../../../" } else { "../../../" };
		format!("{prefix}{}", master::quoted_string(&uri))
	}

	/// A rendition's media playlist, relative to the master.
	fn uri(&self, rendition: &Rendition, at: Option<&Include>, query: Option<&str>) -> String {
		match at {
			Some(at) => master::include_uri(&self.token, at, rendition, query),
			None => master::rendition_uri(&self.token, rendition.kind, &rendition.name, query),
		}
	}

	/// Where the media playlists of `range` of the recording start together, for
	/// [`vod::Playlist::with_align`]: where the earliest segment of it any rendition recorded starts,
	/// included ones too. `None` when none of them holds any of it or one may still record more. The
	/// internal range info also carries the start offset for a growing master. That offset is the
	/// latest first media sample relative to the shared start, so audio and video open together even
	/// when their first samples have different timestamps.
	///
	/// It reads the frame headers of each rendition around the first segment and the last, and no
	/// media unless the rendition recorded a single group that declares no end. Bounding the wait is
	/// the caller's policy.
	pub async fn vod_start(&self, range: impl std::ops::RangeBounds<Duration>) -> Option<Duration> {
		self.vod_start_info(range)
			.await
			.and_then(|info| info.complete.then_some(info.start))
	}

	pub(crate) async fn vod_start_info(&self, range: impl std::ops::RangeBounds<Duration>) -> Option<vod::StartInfo> {
		let listed: Vec<_> = self
			.listed_with_includes(true)
			.map(|(rendition, _)| rendition)
			.collect();
		let mut start = vod::Start::new(&listed, range);
		kio::wait(|waiter| start.poll(waiter)).await
	}

	/// The own renditions the master lists, or those a range of the recording may hold.
	fn listed(&self, recorded: bool) -> impl Iterator<Item = Arc<Rendition>> {
		self.renditions.snapshot().into_iter().filter(move |rendition| {
			// One disabled by now may have been enabled when it was recorded.
			(rendition.is_enabled() || recorded) && (rendition.is_advertised() || recorded && rendition.is_recorded())
		})
	}

	/// The renditions the master lists, with the include each belongs to, if any.
	fn listed_with_includes(
		&self,
		recorded: bool,
	) -> impl Iterator<Item = (Arc<Rendition>, Option<Arc<super::include::Listed>>)> {
		let included = (self.include.iter()).flat_map(move |include| include.listed(recorded));
		(self.listed(recorded).map(|rendition| (rendition, None))).chain(included.map(|(r, at)| (r, Some(at))))
	}

	/// Render the multivariant (master) playlist from the current renditions.
	///
	/// `query` is an optional query string (without the leading `?`, e.g. `jwt=<token>`)
	/// appended to every child media-playlist URL, so a credential the master was fetched
	/// with propagates to the rendition playlists a stock player loads next. It is an
	/// argument rather than a [`Config`] field because one broadcaster fans out to viewers
	/// holding different tokens; a credential in `Config` would embed one viewer's in
	/// another's playlist.
	///
	/// A broadcaster obtained from `Server` also lists include renditions from their
	/// catalogs, starting their media only on request. `Broadcaster::new` exports the own
	/// renditions only, so a recorder never demands includes.
	///
	/// Lists only enabled own renditions a player can start, i.e. ones listing at least one segment,
	/// so an early render may list audio alone, or nothing at all. A disabled rendition (catalog `enabled: false`) is left out until
	/// it re-enables, while its media playlist keeps serving.
	pub fn master_playlist(&self, query: Option<&str>) -> String {
		self.master_playlist_with_sources(query).0
	}

	/// [`master_playlist`](Self::master_playlist) with the catalogs and media its variants use.
	pub(crate) fn master_playlist_with_sources(&self, query: Option<&str>) -> (String, Sources) {
		let (video, audio, sources) = self.variants(query, false);
		(master::render_live(&video, &audio), sources)
	}

	/// The variants [`master_playlist`](Self::master_playlist) lists and their sources, or those a
	/// range of the recording may hold.
	pub(crate) fn variants(
		&self,
		query: Option<&str>,
		recorded: bool,
	) -> (Vec<master::VideoVariant>, Vec<master::LiveAudio>, Sources) {
		let mut sources = Sources([Source::new(self.broadcast.info())].into());
		let mut video = Vec::new();
		let mut audio = Vec::new();
		// Rendering applies the exact limit. This one keeps the entries that can't fit from being built.
		let mut room = [limit::Room::new(limit::MASTER), limit::Room::new(limit::MASTER / 2)];
		for (rendition, at) in self.listed_with_includes(recorded) {
			let (id, at) = at.as_deref().map(|include| (&*include.id, &include.at)).unzip();
			// Only an audio rendition without a label is named after its include.
			let named = match rendition.kind {
				Kind::Audio if !rendition.is_labelled() => id.map_or(0, str::len),
				_ => 0,
			};
			let least = rendition.name.len() + at.map_or(0, |at| at.hash.len()) + named + query.map_or(0, str::len);
			let [videos, audios] = &mut room;
			let room = match rendition.kind {
				Kind::Video => videos,
				Kind::Audio => audios,
			};
			if !room.take(least) {
				continue;
			}
			rendition.add_sources(&mut sources);
			let uri = self.uri(&rendition, at, query);
			match rendition.kind {
				Kind::Video => video.push(master::VideoVariant {
					uri,
					bandwidth: rendition.bandwidth(),
					width: rendition.width,
					height: rendition.height,
					codec: rendition.codec.clone(),
				}),
				Kind::Audio => audio.push(rendition.audio_variant(uri, id)),
			}
		}
		for room in room {
			room.warn("master");
		}
		(video, audio, sources)
	}
}
