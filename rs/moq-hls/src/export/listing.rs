//! Listing a broadcast's renditions: the master playlist, the DASH manifest, and what each waits for.

use std::{sync::Arc, task::Poll, time::Duration};

#[cfg(doc)]
use super::Config;
use super::{
	Broadcaster, Include, limit, master, mpd,
	rendition::{Kind, Rendition, vod},
	source::{Source, Sources},
};

impl Broadcaster {
	/// The same visible renditions as the master, with the include each belongs to, if any.
	#[cfg(feature = "server")]
	pub(crate) fn siblings(&self) -> Vec<(Arc<Rendition>, Option<Arc<Include>>)> {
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
	fn listed_with_includes(&self, recorded: bool) -> impl Iterator<Item = (Arc<Rendition>, Option<Arc<Include>>)> {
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
			let at = at.as_deref();
			let least = rendition.name.len() + at.map_or(0, |at| at.id.len()) + query.map_or(0, str::len);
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
				Kind::Audio => audio.push(rendition.audio_variant(uri, at.map(|at| &*at.id))),
			}
		}
		for room in room {
			room.warn("master");
		}
		(video, audio, sources)
	}

	/// Render the DASH manifest (MPD) from the current renditions' segments, or `None` while nothing is listable yet (every `SegmentTimeline`
	/// would be empty, which players reject).
	///
	/// Live broadcasts render a `dynamic` presentation anchored at the catalog's declared
	/// wall clock (or, absent one, at an anchor estimated from the first segment's arrival); a
	/// finished broadcast renders `static`. `query` propagates to every child URL exactly as
	/// in [`master_playlist`](Self::master_playlist).
	///
	/// A disabled rendition is left out, as in the master playlist. Each representation names
	/// its init by a hash of the bytes, so a rendition is left out until its init is known. An
	/// inline-parameter-set codec only learns it from media, so rendering starts building each
	/// missing init in the background and a later render lists that rendition; no render waits
	/// on one.
	///
	/// Fails with [`CatalogFailed`](crate::Error::CatalogFailed) once the catalog failed, rather
	/// than turning a truncated presentation `static`. A rendition whose own media track failed is
	/// left out instead, and its [`Rendition`] listings fail.
	pub fn manifest(&self, query: Option<&str>) -> crate::Result<Option<String>> {
		Ok(self.manifest_with_sources(query)?.map(|(body, _)| body))
	}

	/// The manifest and the bindings of representations with a rendered timeline.
	pub(crate) fn manifest_with_sources(&self, query: Option<&str>) -> crate::Result<Option<(String, Sources)>> {
		let mut sources = Sources([Source::new(self.broadcast.info())].into());
		if let Some(err) = self.renditions.failure() {
			return Err(err);
		}
		let mut video = Vec::new();
		let mut audio = Vec::new();
		let mut availability_start = None;
		// A failure left out of the listing, answered if no other rendition lists, now or once
		// its init is built.
		let mut skipped = None;
		let mut listable = false;
		// An enabled rendition whose init is still building, which a later render lists.
		let mut pending = false;
		for rendition in self.renditions.snapshot() {
			// Every rendition shares the catalog's one root clock, so any of them can
			// supply the declared wall anchor.
			if availability_start.is_none() {
				availability_start = rendition.wall_clock(moq_net::Timestamp::ZERO);
			}
			if !rendition.is_enabled() || !rendition.autoselect() || rendition.is_minted() {
				continue;
			}
			// Without its init there is nothing to name in `initialization`, so it is left out
			// of this render.
			rendition.start_init();
			pending |= rendition.init_pending();
			let representation = match rendition.representation() {
				Ok(representation) => {
					listable = true;
					representation
				}
				// Its own playlist answers the error, while its siblings stay listed.
				Err(err) if rendition.failed_alone() => {
					skipped.get_or_insert(err);
					continue;
				}
				Err(err) => return Err(err),
			};
			// The MPD renderer omits empty timelines, even when their init is ready.
			if representation.as_ref().is_some_and(|rep| !rep.segments.is_empty()) {
				rendition.add_sources(&mut sources);
			}
			match rendition.kind {
				Kind::Video => video.extend(representation),
				Kind::Audio => audio.extend(representation),
			}
		}

		if let (false, Some(err)) = (listable, skipped) {
			return Err(err);
		}
		let representations = || video.iter().chain(&audio);
		if representations().all(|rep| rep.segments.is_empty()) {
			return Ok(None);
		}
		// Static only once every representation is final and no init is still building, so
		// neither a listed nor a pending rendition stops being refreshed early.
		let finished = !pending && representations().all(|rep| rep.ended);
		if !finished {
			// A dynamic presentation needs pts 0 anchored to the wall clock. The fallback is
			// set whenever a segment has been listed.
			availability_start = availability_start.or_else(|| self.renditions.anchor());
			if availability_start.is_none() {
				return Ok(None);
			}
		}

		// Every representation shares one depth, so advertise what the shortest live one still lists.
		let window = representations()
			.filter(|rep| !rep.ended && !rep.segments.is_empty())
			.map(|rep| rep.depth)
			.min()
			.unwrap_or_else(|| self.renditions.window());
		let body = mpd::render_manifest(
			&mpd::Manifest {
				identity: self.token.clone(),
				availability_start,
				publish: self.clock.wall(),
				window,
				finished,
				video,
				audio,
			},
			query,
		);
		Ok(Some((body, sources)))
	}

	/// Build video inits until one enabled video rendition is listable, or none is left that
	/// could be. A DASH player picks its adaptation sets from the first manifest it loads, so that
	/// one must not lack video only because no init was built yet, while any one built init is
	/// enough to render at once. Bounding the wait is the caller's policy.
	#[cfg_attr(
		not(any(test, feature = "server")),
		expect(dead_code, reason = "only the server and export tests wait for video init")
	)]
	#[cfg_attr(any(test, feature = "server"), kio::wrapper)]
	pub(crate) fn poll_video_init(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.renditions.poll_video_init(waiter)
	}

	/// Resolve once the broadcast has something the DASH manifest lists (its first complete
	/// segment, or an already-ended track); a reconfigured rendition's predecessor's segments
	/// don't count. Renditions start their segments together, so the readiness of the first
	/// rendition that can be served stands in for the broadcast's. Bounding the wait is the caller's policy.
	#[cfg_attr(
		not(any(test, feature = "server")),
		expect(dead_code, reason = "only the server and export tests wait for a representation")
	)]
	pub(crate) async fn represented(&self) {
		let renditions = self.renditions.snapshot();
		kio::wait(|waiter| {
			match renditions
				.iter()
				.find(|rendition| rendition.autoselect() && rendition.poll_servable(waiter))
			{
				Some(rendition) => rendition.poll_represented(waiter),
				None => Poll::Ready(()),
			}
		})
		.await;
	}
}
