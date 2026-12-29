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
			.filter(|(rendition, _)| rendition.kind != Kind::Text)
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
		let (video, audio, subtitles, sources) = self.variants(query, false);
		(
			master::render(master::Playlist::new(&video, &audio).with_subtitles(&subtitles)),
			sources,
		)
	}

	/// The variants [`master_playlist`](Self::master_playlist) lists and their sources, or those a
	/// range of the recording may hold.
	pub(crate) fn variants(
		&self,
		query: Option<&str>,
		recorded: bool,
	) -> (
		Vec<master::VideoVariant>,
		Vec<master::AudioVariant>,
		Vec<master::TextVariant>,
		Sources,
	) {
		let mut sources = Sources([Source::new(self.broadcast.info())].into());
		let mut video = Vec::new();
		let mut audio = Vec::new();
		let mut subtitles = Vec::new();
		// Rendering applies the exact limit. This one keeps the entries that can't fit from being built.
		let mut room = [
			limit::Room::new(limit::MASTER),
			limit::Room::new(limit::MASTER / 2),
			limit::Room::new(limit::MASTER / 2),
		];
		for (rendition, at) in self.listed_with_includes(recorded) {
			// Included text tracks have no stable relationship to the root media grid and are not
			// admitted into the root master. Root text renditions remain available below.
			if at.is_some() && rendition.kind == Kind::Text {
				continue;
			}
			if recorded && rendition.kind == Kind::Text {
				continue;
			}
			let (id, at) = at.as_deref().map(|include| (&*include.id, &include.at)).unzip();
			// Only an audio rendition without a label is named after its include.
			let named = match rendition.kind {
				Kind::Audio if !rendition.is_labelled() => id.map_or(0, str::len),
				Kind::Text if !rendition.is_labelled() => id.map_or(0, str::len),
				_ => 0,
			};
			let least = rendition.name.len() + at.map_or(0, |at| at.hash.len()) + named + query.map_or(0, str::len);
			let [videos, audios, texts] = &mut room;
			let room = match rendition.kind {
				Kind::Video => videos,
				Kind::Audio => audios,
				Kind::Text => texts,
			};
			if !room.take(least) {
				continue;
			}
			rendition.add_sources(&mut sources);
			let uri = self.uri(&rendition, at, query);
			match rendition.kind {
				Kind::Video => video.push(
					master::VideoVariant::new(uri, rendition.bandwidth(), &rendition.codec)
						.with_resolution(rendition.width, rendition.height),
				),
				Kind::Audio => audio.push(rendition.audio_variant(uri, id)),
				Kind::Text => {
					let name = rendition.label().unwrap_or_else(|| match id {
						Some(id) => format!("{id}/{}", rendition.name),
						None => rendition.name.clone(),
					});
					subtitles.push(
						master::TextVariant::new(name, uri)
							.with_lang(rendition.lang())
							.with_autoselect(rendition.autoselect())
							.with_caption(rendition.caption()),
					);
				}
			}
		}
		for room in room {
			room.warn("master");
		}
		(video, audio, subtitles, sources)
	}
}
