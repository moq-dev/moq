//! Per-pad media state: caps -> producer, SEGMENT/running-time policy, frame import.
//!
//! Pure media logic with no GStreamer threading. GStreamer serializes a pad's events and buffers on
//! that pad's own streaming thread, so this type is touched from one thread and needs no generation
//! tagging or cross-thread failure map.

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use moq_net::frame::Frame;

use moq_mux::import;

use super::listed::Listed;
use super::session::CAT;
use super::timeline::{SegmentInfo, classify_segment, frame_micros};

/// Per-pad timeline state. Buffers only map and emit while `Active`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PadState {
	/// No valid SEGMENT seen yet.
	NoSegment,
	/// A valid timeline is anchored.
	Active,
	/// A live timeline broke (discontinuity, non-TIME, or rate != 1.0); buffers drop until a valid
	/// SEGMENT re-anchors the pad.
	Invalid,
}

/// Where a pad's buffers land: a codec importer, a subtitle track, or opaque data.
///
/// Every payload is large (a codec importer, a container producer, a track producer), so each is
/// boxed to keep the enum small.
enum Sink {
	Media(Box<Media>),
	Text(Box<Text>),
	Opaque(Box<moq_net::track::Producer>),
}

impl Sink {
	/// The track name, as the broadcast knows it.
	fn name(&self) -> String {
		match self {
			Sink::Media(media) => media.track.name(),
			Sink::Text(text) => text.producer.name().to_owned(),
			Sink::Opaque(producer) => producer.name().to_owned(),
		}
	}

	/// A watch-only handle to this track's subscriber demand.
	fn demand(&self) -> moq_net::track::Demand {
		match self {
			Sink::Media(media) => media.track.demand(),
			Sink::Text(text) => text.producer.track().demand(),
			Sink::Opaque(producer) => producer.demand(),
		}
	}
}

/// Every configured track name a publication has published, and whether it ended.
///
/// A name always means the same content, and a reader that saw a track end (here or at a relay)
/// never follows the name into a successor. So a publication never publishes an ended name again: a
/// pad that would (a new codec config, a pad requested again, a pad's stream resumed after its EOS)
/// publishes under the first `<name>/<n>` the publication has not used instead, as js/publish does.
/// A publication restarted after EOS is a new broadcast, so it starts a fresh set. Generated names
/// are never reused, so they are not recorded.
#[derive(Clone, Default)]
pub(super) struct Names(std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, bool>>>);

impl Names {
	/// `name`, unless the run ended it: then the first `name/<n>` the run has not used.
	///
	/// A name another pad still publishes is returned as is, so the duplicate fails loudly.
	fn claim(&self, name: &str) -> String {
		let mut names = self.0.lock().unwrap();
		if names.get(name) != Some(&true) {
			names.entry(name.to_owned()).or_insert(false);
			return name.to_owned();
		}
		let mut n = 1u64;
		loop {
			let minted = format!("{name}/{n}");
			if let std::collections::hash_map::Entry::Vacant(entry) = names.entry(minted.clone()) {
				entry.insert(false);
				return minted;
			}
			n += 1;
		}
	}

	fn end(&self, name: String) {
		self.0.lock().unwrap().insert(name, true);
	}
}

/// Keep finished rendition owners until a whole run's catalog has closed.
#[must_use]
#[derive(Default)]
pub(super) struct Closed {
	_track: Option<Sink>,
	/// A finished audio or video track, which no longer has a [`Sink`].
	_media: Option<import::track::Finished>,
	/// A finished text track, which no longer has a [`Sink`].
	_text: Option<moq_mux::container::Finished<moq_mux::catalog::hang::Wire, hang::catalog::TextConfig>>,
	/// The catalog `_track` published in, kept open until the owner drops.
	_catalog: Option<moq_mux::catalog::Producer>,
}

/// An audio or video pad, published through a codec importer.
struct Media {
	track: import::Track,
	/// Audio resumes on any frame, since the importer rolls its groups by media time.
	audio: bool,
	/// Apply a timeline break before the next valid frame, using the normal write error path.
	discontinuity: bool,
	/// Video can start or resume mid-GOP, so deltas drop until a keyframe opens a group. Stays set:
	/// a successful decode may publish nothing (a header-only buffer), and a delta only misses its
	/// keyframe while no group is open.
	keyframe: bool,
	/// An Opus pad's pre-skip, which moves its PTS onto hang's timeline.
	pre_skip: Option<PreSkip>,
}

impl Media {
	/// Publish one frame at `micros` on the media clock. Returns false when a frame is dropped while
	/// waiting for a keyframe at or beyond the live edge.
	fn write(&mut self, data: &Bytes, micros: u64) -> Result<bool> {
		if std::mem::take(&mut self.discontinuity) {
			self.track.discontinuity()?;
			self.keyframe = !self.audio;
		}
		let ts = hang::container::Timestamp::from_micros(micros).ok();
		match self.track.decode(data, ts) {
			Err(moq_mux::Error::MissingKeyframe(_)) if self.keyframe => return Ok(false),
			Err(moq_mux::Error::TimestampRewind(_)) => {
				// A rejected delta leaves its group open; later deltas cannot decode across that gap.
				self.track.cut(None)?;
				self.keyframe = !self.audio;
				return Ok(false);
			}
			result => result?,
		}
		Ok(true)
	}
}

/// Inputs used to build a producer after a pad observes caps.
pub(super) struct ProducerOptions<'a> {
	container: hang::catalog::Container,
	caps: &'a gst::Caps,
	requested: Option<&'a str>,
}

impl<'a> ProducerOptions<'a> {
	pub(super) fn new(caps: &'a gst::Caps) -> Self {
		Self {
			container: hang::catalog::Container::default(),
			caps,
			requested: None,
		}
	}

	pub(super) fn with_container(mut self, container: hang::catalog::Container) -> Self {
		self.container = container;
		self
	}

	pub(super) fn with_track(mut self, track: &'a str) -> Self {
		self.requested = Some(track);
		self
	}
}

/// A subtitle pad. GStreamer hands us one decoded cue per buffer (`text/x-raw`, UTF-8) with the
/// presentation time and duration already resolved by the demuxer, so each buffer becomes one
/// self-contained WebVTT segment in its own group, on the same media clock as audio and video.
///
/// The rendition guard is held for the pad's lifetime: dropping it retires the catalog entry, so a
/// pad that fails or finalizes stops advertising a track nobody is writing to.
///
/// No jitter is estimated. The estimator measures the smallest gap between consecutive frames,
/// which for a codec is the frame duration but for cues is just how close two subtitles happen to
/// sit. That says nothing about how long a consumer must buffer, and feeding it to the catalog
/// would inflate every consumer's playback buffer by an arbitrary amount. Each cue is written and
/// cut immediately, so the absent field says what is true: flushed as produced.
struct Text {
	producer: moq_mux::container::Producer<moq_mux::catalog::hang::Wire, hang::catalog::TextConfig>,
}

impl Text {
	/// Publish one cue spanning `[start, start + duration)` on the media clock.
	///
	/// A cue with no text after escaping is skipped rather than published: the `vtt` format carries
	/// an explicit end time, so there is nothing for an empty cue to express.
	fn write(&mut self, text: &str, start_micros: u64, duration_micros: u64) -> Result<()> {
		let cue = escape_cue(text);
		if cue.is_empty() {
			return Ok(());
		}

		let payload = format!(
			"WEBVTT\n\n{} --> {}\n{}\n",
			format_timestamp(start_micros),
			format_timestamp(start_micros + duration_micros),
			cue
		);

		self.producer.write(
			moq_mux::container::Frame::new(
				moq_net::Timestamp::from_micros(start_micros)?,
				Bytes::from(payload.into_bytes()),
			)
			.with_keyframe(true),
		)?;
		// One cue per group, so a late joiner tunes in on the current caption.
		self.producer.cut(None)?;
		Ok(())
	}
}

/// Format microseconds as a WebVTT `HH:MM:SS.mmm` timestamp.
fn format_timestamp(micros: u64) -> String {
	let ms = micros / 1000;
	format!(
		"{:02}:{:02}:{:02}.{:03}",
		ms / 3_600_000,
		(ms / 60_000) % 60,
		(ms / 1000) % 60,
		ms % 1000
	)
}

/// Make arbitrary demuxer text safe to drop into a WebVTT cue block.
///
/// Three things in the payload can corrupt the block rather than just render oddly: `<` and `&`
/// open a WebVTT tag or escape, a blank line terminates the cue early (silently truncating a
/// multi-line caption), and a line containing `-->` reads as another cue's timing. Escaping the
/// markup characters covers the first and the third (`-->` becomes `--&gt;`); dropping blank lines
/// covers the second.
///
/// Markup is escaped rather than forwarded, so a source that already carries `<i>` shows the tag
/// instead of italics. That's the deliberate trade: the demuxers we read from (`qtdemux` on tx3g)
/// hand us plain text, and passing arbitrary tags through risks an unbalanced one swallowing the
/// caption. Forwarding a safelist of WebVTT-legal tags is the upgrade path if a source needs it.
fn escape_cue(text: &str) -> String {
	text.trim_end()
		.lines()
		// A blank line would end the cue, so drop it: the surrounding lines stay in one caption.
		.filter(|line| !line.trim().is_empty())
		// `&` first, so it doesn't double-escape the ampersands the others introduce.
		.map(|line| line.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"))
		.collect::<Vec<_>>()
		.join("\n")
}

/// What a CAPS event did to the pad. Distinguishing "nothing to do" from "the build failed" is what
/// lets the caller report a status instead of only logging one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapsOutcome {
	/// The live producer keeps publishing (the caps build the same importer), or the pad already
	/// failed: no producer was built.
	Unchanged,
	/// A producer was built, reserving this track name.
	Active(String),
	/// The build was rejected and only this pad is invalidated.
	Failed(String),
}

/// What a buffer did. Returned rather than stored, like `CapsOutcome`: a mailbox the caller had to
/// remember to empty is what let one failure hide another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
	/// The frame reached the producer.
	Published,
	/// Dropped without invalidating the pad. The reason is logged; it is not the pad's status.
	Dropped,
	/// The first buffer dropped for want of a TIME segment. Reported once per pad, because without a
	/// timeline the pad can never publish and the caller should say so on the bus.
	NoSegment,
	/// The producer rejected the write, invalidating only this pad.
	Failed(String),
}

/// Where a pad's producer is in its life.
enum Producer {
	/// No producer and no catalog slot. `caps` are the ones a finished producer was built from: CAPS
	/// stay sticky across a flush, so a resumed stream rebuilds from them.
	Idle { caps: Option<gst::Caps> },
	/// The requested pad gates the first catalog even before CAPS can name its rendition.
	Reserved {
		slot: Box<moq_mux::catalog::Reserved>,
		caps: Option<gst::Caps>,
	},
	/// CAPS built a producer, which publishes the pad's buffers.
	Publishing(Box<Publishing>),
	/// A producer build or write rejected this pad's caps or bitstream; further buffers are dropped
	/// and the track stays finalized. Isolated to the pad, so the session and other pads keep going.
	/// The reason is not kept here: whichever call failed returns it.
	Failed,
}

/// A live producer and what it was built from.
struct Publishing {
	track: Sink,
	/// The catalog `track` publishes in.
	catalog: moq_mux::catalog::Producer,
	caps: gst::Caps,
	/// Whether `track` has a configured name, which may be requested again. A generated one never is.
	named: bool,
}

/// One sink pad's producer plus its timeline policy.
pub struct Pad {
	producer: Producer,
	wall: Option<std::sync::Arc<super::wall::Wall>>,
	/// The run's, once reserved; until then this pad's own, which still covers renegotiation.
	names: Names,
	state: PadState,
	segment_info: Option<SegmentInfo>,
	/// Kept only to map a buffer PTS to a running time.
	segment: Option<gst::FormattedSegment<gst::ClockTime>>,
	/// Set once we have surfaced "buffers but no TIME segment" on the bus, so it is reported once per
	/// pad rather than per dropped frame.
	no_segment_reported: bool,
}

impl Pad {
	/// A fresh pad with no caps, no segment, and no producer yet.
	pub fn new() -> Self {
		Self {
			producer: Producer::Idle { caps: None },
			wall: None,
			names: Names::default(),
			state: PadState::NoSegment,
			segment_info: None,
			segment: None,
			no_segment_reported: false,
		}
	}

	/// Fill a run's slot once, including a pad visible before its admission confirms.
	pub(super) fn reserve(
		&mut self,
		catalog: &moq_mux::catalog::Producer,
		wall: std::sync::Arc<super::wall::Wall>,
		names: &Names,
	) {
		self.wall = Some(wall);
		self.names = names.clone();
		if let Producer::Idle { caps } = &mut self.producer {
			self.producer = Producer::Reserved {
				slot: Box::new(catalog.reserve()),
				caps: caps.take(),
			};
		}
	}

	/// The live producer's track, if any.
	fn track(&self) -> Option<&Sink> {
		match &self.producer {
			Producer::Publishing(publishing) => Some(&publishing.track),
			_ => None,
		}
	}

	/// The live producer's media track, if it is one.
	fn media_mut(&mut self) -> Option<&mut Media> {
		match &mut self.producer {
			Producer::Publishing(publishing) => match &mut publishing.track {
				Sink::Media(media) => Some(media),
				_ => None,
			},
			_ => None,
		}
	}

	/// An ended pad can no longer resolve its config, but resolved tracks keep their usual lifetime.
	pub(super) fn end_unresolved(&mut self, catalog: &moq_mux::catalog::Producer) -> Result<()> {
		if let Producer::Reserved { caps, .. } = &mut self.producer {
			self.producer = Producer::Idle { caps: caps.take() };
		}
		if let Some(Sink::Media(media)) = self.track() {
			// Read current state, not the gated wire snapshot. An untouched guard emits nothing and
			// avoids cloning every rendition. Drop it before finalize takes the catalog lock again.
			let mut catalog = catalog.clone();
			let resolved = {
				let current = catalog.modify(None)?;
				let name = media.track.name();
				if media.audio {
					current.audio.renditions.contains_key(&name)
				} else {
					current.video.renditions.contains_key(&name)
				}
			};
			if !resolved {
				self.finalize()?;
			}
		}
		Ok(())
	}

	/// The caps to rebuild from when [`end_unresolved`](Self::end_unresolved) finished this pad and its
	/// stream resumes: CAPS stay sticky across a flush, so none arrives to rebuild it.
	pub(super) fn resumable_caps(&self) -> Option<gst::Caps> {
		match &self.producer {
			Producer::Idle { caps } | Producer::Reserved { caps, .. } => caps.clone(),
			Producer::Publishing(_) | Producer::Failed => None,
		}
	}

	/// Whether the pad holds a catalog slot but no producer yet, waiting for caps to build one.
	pub(super) fn awaits_caps(&self) -> bool {
		matches!(self.producer, Producer::Reserved { .. })
	}

	/// True once this pad has been invalidated by a bad caps/bitstream; the caller drops its buffers.
	pub fn is_failed(&self) -> bool {
		matches!(self.producer, Producer::Failed)
	}

	/// A watch-only handle to the active track's subscriber demand, once viewers can find the track.
	///
	/// A media or text rendition is found through the catalog, so its demand waits for a published
	/// catalog that lists it: before then nobody can want it, and an encoder that paused on that
	/// would keep it out of the catalog for good. Opaque data has no catalog entry by design; its
	/// subscribers name the track directly, so its demand is live from negotiation.
	pub(super) fn demand(&self, listed: &Listed) -> Option<moq_net::track::Demand> {
		let track = self.track()?;
		match track {
			Sink::Opaque(_) => {}
			Sink::Media(_) | Sink::Text(_) if listed.contains(&track.name()) => {}
			Sink::Media(_) | Sink::Text(_) => return None,
		}
		Some(track.demand())
	}

	/// (Re)build the producer when the pad's caps change, under `track` when the pad was given a name.
	/// A build failure invalidates only this pad; the caller keeps the session and other pads alive.
	/// Caps that build the same importer keep the live producer, so its readers continue.
	pub(super) fn observe_caps(
		&mut self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
		options: ProducerOptions<'_>,
	) -> CapsOutcome {
		match &mut self.producer {
			Producer::Failed => return CapsOutcome::Unchanged,
			Producer::Publishing(publishing) if same_importer(&publishing.caps, options.caps) => {
				publishing.caps = options.caps.clone();
				return CapsOutcome::Unchanged;
			}
			_ => {}
		}
		let slot = match std::mem::replace(&mut self.producer, Producer::Idle { caps: None }) {
			Producer::Reserved { slot, .. } => *slot,
			// A live producer stays until the build finalizes it.
			previous => {
				self.producer = previous;
				catalog.reserve()
			}
		};
		let caps = options.caps.clone();
		let named = options.requested.is_some();
		match self.build(broadcast, slot, options) {
			Ok((name, track)) => {
				self.producer = Producer::Publishing(Box::new(Publishing {
					track,
					catalog: catalog.clone(),
					caps,
					named,
				}));
				CapsOutcome::Active(name)
			}
			Err(err) => {
				gst::warning!(CAT, "invalidating pad: {err:?}");
				self.fail();
				CapsOutcome::Failed(format!("{err:#}"))
			}
		}
	}

	fn build(
		&mut self,
		broadcast: &moq_net::broadcast::Producer,
		reserved: moq_mux::catalog::Reserved,
		options: ProducerOptions<'_>,
	) -> Result<(String, Sink)> {
		let ProducerOptions {
			container,
			caps,
			requested,
		} = options;
		let structure = caps.structure(0).context("empty caps")?;
		// Renegotiation to new content: finalize the previous producer before replacing it (closed once,
		// not abandoned), so its name has ended and the replacement takes a fresh one.
		self.finalize()?;
		let requested = requested.map(|name| {
			let claimed = self.names.claim(name);
			if claimed != name {
				gst::info!(CAT, "track {name} already ended in this run, publishing as {claimed}");
			}
			claimed
		});
		let requested = requested.as_deref();
		// Opaque data has no codec importer and no catalog entry, so it never reaches the codec match.
		if structure.name() == "application/octet-stream" {
			// A generated name would leave the track unfindable: nothing advertises it.
			let name = requested
				.context("an opaque data pad requires a track name")?
				.to_owned();
			let broadcast = broadcast.clone();
			let request = broadcast
				.reserve_track(name.clone())
				.with_context(|| format!("the track {name} already exists"))?;
			// Raw data declares a short explicit max age for subscribers that buffer its samples.
			let info = moq_net::track::Info::default()
				.with_timescale(moq_net::Timescale::MICRO)
				.with_max_age(std::time::Duration::from_secs(5));
			return Ok((name, Sink::Opaque(Box::new(request.accept(info)))));
		}
		let mut broadcast = broadcast.clone();
		// Every codec converges on one import::Track; only the caps -> importer construction differs. The
		// pad template fixes the structural fields (h264/h265 byte-stream/au, AAC mpegversion=4/stream-format=raw),
		// so negotiation rejects non-conforming caps before they reach here; only fields the template can't
		// pin (the AAC codec_data) are checked below. The importer reserves the pad's track, which it
		// accepts (setting the timescale) inside `Track::new`.
		// Subtitles skip the codec importers entirely: the demuxer already resolved each cue to UTF-8
		// text with a presentation time, so there is nothing to parse, only a text rendition to declare.
		if structure.name().as_str() == "text/x-raw" {
			let name = Self::track_name(&broadcast, requested, ".vtt");
			let text = Self::reserve_text(&mut broadcast, reserved, name.clone(), structure)?;
			return Ok((name, Sink::Text(Box::new(text))));
		}

		let mut pre_skip = None;
		let (track, audio, name): (import::Track, bool, String) = match structure.name().as_str() {
			"video/x-h264" => {
				let (track, name) = Self::reserve_video(
					&mut broadcast,
					reserved,
					requested,
					import::VideoFormat::H264,
					&[],
					container,
				)?;
				(track, false, name)
			}
			"video/x-h265" => {
				let (track, name) = Self::reserve_video(
					&mut broadcast,
					reserved,
					requested,
					import::VideoFormat::H265,
					&[],
					container,
				)?;
				(track, false, name)
			}
			"video/x-av1" => {
				let (track, name) = Self::reserve_video(
					&mut broadcast,
					reserved,
					requested,
					import::VideoFormat::Av01,
					&[],
					container,
				)?;
				(track, false, name)
			}
			"video/x-vp8" => {
				let (track, name) = Self::reserve_video(
					&mut broadcast,
					reserved,
					requested,
					import::VideoFormat::Vp8,
					&[],
					container,
				)?;
				(track, false, name)
			}
			"video/x-vp9" => {
				let (track, name) = Self::reserve_video(
					&mut broadcast,
					reserved,
					requested,
					import::VideoFormat::Vp9,
					&[],
					container,
				)?;
				(track, false, name)
			}
			// MP3: no config blob to parse (the config lives in each frame header), so the importer is
			// built straight from the caps rate/channels. Keyed on `layer == 3`, which positively
			// identifies Layer III: AAC (`audio/mpeg`, no layer field) and MP2 (`layer=2`) fall through
			// to the AAC arm below.
			"audio/mpeg" if structure.get::<i32>("layer").ok() == Some(3) => {
				let rate: i32 = structure.get("rate").context("MP3 caps missing rate")?;
				let channels: i32 = structure.get("channels").context("MP3 caps missing channels")?;
				ensure!(rate > 0, "MP3 caps has non-positive sample rate {rate}");
				ensure!(channels > 0, "MP3 caps has non-positive channel count {channels}");
				let config = moq_mux::codec::mp3::Config {
					sample_rate: rate as u32,
					channel_count: channels as u32,
				};
				// MP3 builds its config from caps, so like Opus it constructs the codec importer
				// directly and lifts it into a `Track` via `.into()`.
				let name = Self::track_name(&broadcast, requested, ".mp3");
				let request = broadcast
					.reserve_track(name.clone())
					.with_context(|| format!("the track {name} already exists"))?;
				let producer = request.accept(hang::container::track_info(hang::catalog::PRIORITY.audio));
				(
					moq_mux::codec::mp3::Import::new(producer, reserved, Self::audio_config(config.into(), container))?
						.into(),
					true,
					name,
				)
			}
			"audio/mpeg" => {
				// AAC: the AudioSpecificConfig rides in caps as codec_data, not in the bitstream.
				let codec_data = structure
					.get::<gst::Buffer>("codec_data")
					.context("AAC caps missing codec_data")?;
				let map = codec_data.map_readable().context("failed to map AAC codec_data")?;
				let (track, name) = Self::reserve_audio(
					&mut broadcast,
					reserved,
					requested,
					import::AudioFormat::Aac,
					map.as_slice(),
					container,
				)?;
				(track, true, name)
			}
			"audio/x-opus" => {
				// The OpusHead lives in the caps. There is no init buffer in the stream, so a
				// head built from channels and rate alone would drop a surround mapping.
				let config = opus_catalog(structure)?;
				pre_skip = PreSkip::new(&config)?;
				let name = Self::track_name(&broadcast, requested, ".opus");
				let request = broadcast
					.reserve_track(name.clone())
					.with_context(|| format!("the track {name} already exists"))?;
				let producer = request.accept(hang::container::track_info(hang::catalog::PRIORITY.audio));
				(
					moq_mux::codec::opus::Import::new(producer, reserved, Self::audio_config(config, container))?
						.into(),
					true,
					name,
				)
			}
			other => anyhow::bail!("unsupported caps: {other}"),
		};
		let media = Media {
			track,
			audio,
			discontinuity: false,
			keyframe: !audio,
			pre_skip,
		};
		Ok((name, Sink::Media(Box::new(media))))
	}

	/// The name this pad publishes under: the one it was given, else a generated `0{suffix}`.
	fn track_name(broadcast: &moq_net::broadcast::Producer, requested: Option<&str>, suffix: &str) -> String {
		requested
			.map(str::to_owned)
			.unwrap_or_else(|| broadcast.unique_name(suffix))
	}

	/// Declare a subtitle rendition: a plain track plus its catalog entry. Unlike the codec paths there
	/// is no config to detect from the bitstream, so the entry is set complete up front, and the
	/// returned guard retires it when the pad goes away.
	fn reserve_text(
		broadcast: &mut moq_net::broadcast::Producer,
		reserved: moq_mux::catalog::Reserved,
		name: String,
		structure: &gst::StructureRef,
	) -> Result<Text> {
		let request = broadcast
			.reserve_track(name.clone())
			.ok_or_else(|| anyhow::anyhow!("the track {name} already exists"))?;
		let producer = request.accept(hang::container::track_info(hang::catalog::PRIORITY.text));

		let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Vtt);
		// A demuxed text track is a subtitle track unless something says otherwise. Claiming
		// `caption` would advertise a transcription of non-speech audio we have no evidence for.
		config.role = hang::catalog::TextRole::Subtitle;
		// GStreamer surfaces the track language as a BCP-47-ish tag when the container carries one.
		config.lang = structure.get::<String>("language-code").ok();

		// Go through the reservation like every codec pad, so the first catalog snapshot waits for
		// this track and dropping the rendition removes it again.
		let producer = reserved.text(
			producer,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
			config,
		)?;

		Ok(Text { producer })
	}

	/// Reserve a uniquely named track and hand it to the single-codec importer, which accepts the
	/// request (setting the microsecond timescale) and registers the catalog rendition once the
	/// config resolves.
	///
	/// The track suffix comes from the format itself, so the two can't disagree.
	fn reserve_video(
		broadcast: &mut moq_net::broadcast::Producer,
		reserved: moq_mux::catalog::Reserved,
		requested: Option<&str>,
		format: import::VideoFormat,
		init: &[u8],
		container: hang::catalog::Container,
	) -> Result<(import::Track, String)> {
		let name = Self::track_name(broadcast, requested, format.track_suffix());
		let request = broadcast
			.reserve_track(name.clone())
			.with_context(|| format!("the track {name} already exists"))?;
		let mut video = import::VideoInit::new(format, init.to_vec());
		video.hint.container = container;
		let track = import::Track::video(request, reserved, video)?;
		Ok((track, name))
	}

	/// Reserve a track for a single audio codec. See [`reserve_video`](Self::reserve_video).
	fn reserve_audio(
		broadcast: &mut moq_net::broadcast::Producer,
		reserved: moq_mux::catalog::Reserved,
		requested: Option<&str>,
		format: import::AudioFormat,
		init: &[u8],
		container: hang::catalog::Container,
	) -> Result<(import::Track, String)> {
		let name = Self::track_name(broadcast, requested, format.track_suffix());
		let request = broadcast
			.reserve_track(name.clone())
			.with_context(|| format!("the track {name} already exists"))?;
		let mut audio = import::AudioInit::new(format, init.to_vec());
		audio.container = container;
		let track = import::Track::audio(request, reserved, audio)?;
		Ok((track, name))
	}

	/// Stamp the pad's container onto an audio config built from caps.
	fn audio_config(
		mut config: hang::catalog::AudioConfig,
		container: hang::catalog::Container,
	) -> hang::catalog::AudioConfig {
		config.container = container;
		config
	}

	/// Drops the producer (closing its track) and marks the pad failed so further buffers are dropped.
	/// The reason belongs to whichever call failed, which returns it.
	fn fail(&mut self) {
		if let Err(err) = self.finalize() {
			gst::warning!(CAT, "finalize on failed pad: {err:?}");
		}
		self.producer = Producer::Failed;
	}

	/// Invalidate this producer after a failure detected outside the codec importer.
	pub fn invalidate(&mut self) {
		self.fail();
	}

	/// Record a SEGMENT, re-anchoring the timeline. An `Active` pad enforces continuity against its
	/// previous segment; `NoSegment` and `Invalid` re-anchor from scratch on the next valid one.
	pub fn observe_segment(&mut self, segment: gst::Segment) {
		let info = segment_info(&segment);
		// Skip only a non-Active pad re-seeing the same classification. That stops an Invalidated pad from
		// re-anchoring on the next sticky buffer (Invalid -> prev=None -> classify accepts) and recovering
		// on the same rewound segment. An Active pad always re-runs so it refreshes `self.segment`:
		// `SegmentInfo` omits `start`, so a SEGMENT with the same base/rate but a moved start must still
		// update the segment used for PTS -> running-time mapping.
		if self.segment_info == Some(info) && self.state != PadState::Active {
			return;
		}
		let prev = match self.state {
			PadState::Active => self.segment_info,
			PadState::NoSegment | PadState::Invalid => None,
		};
		self.segment_info = Some(info);
		match classify_segment(prev.as_ref(), &info) {
			Ok(()) => {
				let segment = segment.downcast::<gst::ClockTime>().ok();
				if self.segment.is_some()
					&& self.segment != segment
					&& let Some(media) = self.media_mut()
				{
					media.discontinuity = true;
				}
				self.segment = segment;
				self.state = PadState::Active;
			}
			Err(reason) => {
				gst::warning!(CAT, "rejecting segment: {reason}");
				// A break only invalidates a live timeline; a bad segment before any valid one leaves
				// the pad in NoSegment.
				if self.state == PadState::Active {
					self.state = PadState::Invalid;
				}
			}
		}
	}

	/// Re-anchor on FLUSH. A flushing seek rewinds running time, so the timeline must restart: dropping
	/// the segment moves the pad to NoSegment (the next SEGMENT is accepted fresh via `prev = None`). The
	/// producer is kept (FLUSH is not EOS); its next frame declares the break and resets partial input.
	pub fn flush(&mut self) {
		self.discontinuity();
		self.state = PadState::NoSegment;
		self.segment = None;
		self.segment_info = None;
	}

	/// Restart measurement on the next frame while retaining the current segment.
	pub fn discontinuity(&mut self) {
		if self.segment.is_some()
			&& let Some(media) = self.media_mut()
		{
			media.discontinuity = true;
		}
	}

	/// Maps a buffer PTS to a MoQ timestamp without enforcing frame-level monotonicity: frames arrive in
	/// decode order and B-frames carry non-monotonic presentation timestamps, so a PTS regression is
	/// normal reordering. Timeline breaks are caught at the SEGMENT level (the `Invalid` state).
	fn frame_timestamp(&self, pts: Option<gst::ClockTime>) -> Result<u64, &'static str> {
		frame_timestamp(self.state, self.segment.as_ref(), pts)
	}

	/// Place the run on the wall clock before its first valid timestamp can reach an importer.
	///
	/// `pts` is the one `buffer` publishes at ([`timeline_pts`](Self::timeline_pts)), so the
	/// placement is decided on the timestamp that publishes. It places on the buffer's own PTS,
	/// which its reference timestamp describes and every pad's running time shares.
	pub(super) fn place_wall(
		&self,
		buffer: &gst::BufferRef,
		pts: Option<gst::ClockTime>,
		sample: super::wall::Sample,
	) -> Result<()> {
		let Some(wall) = &self.wall else { return Ok(()) };
		let Some(track) = self.track() else {
			return Ok(());
		};
		let timestamp = if matches!(track, Sink::Opaque(_)) && pts.is_none() && self.state == PadState::Active {
			sample
				.running
				.map(|time| time.useconds())
				.ok_or("no current running time")
		} else {
			self.frame_timestamp(pts)
		};
		let Ok(micros) = timestamp else {
			return Ok(());
		};
		let running = match (self.segment.as_ref(), buffer.pts()) {
			(Some(segment), Some(own)) if pts.is_some() => segment
				.to_running_time_full(own)
				.context("the buffer's PTS has no running time")?,
			// Unstamped opaque data runs at the pipeline's current running time.
			_ => gst::Signed::Positive(gst::ClockTime::from_useconds(micros)),
		};
		wall.place(buffer, running, sample)?;
		Ok(())
	}

	/// Import one buffer into the producer. A failed or producer-less pad drops the buffer; a timeline
	/// drop is logged. Unstamped opaque data on an active timeline uses the element's current running
	/// time. A bad bitstream (or an oversized frame, rejected by moq-net) invalidates only this pad
	/// and says so in the returned outcome. Returns an error when an unstamped opaque buffer has no current
	/// running time, so the caller fails the flow instead of silently dropping data.
	/// The PTS `buffer` publishes at: its own, except an Opus packet's, which moves onto hang's
	/// timeline (see [`PreSkip`]).
	pub(super) fn timeline_pts(&mut self, buffer: &gst::BufferRef) -> Result<Option<gst::ClockTime>> {
		match self.media_mut().and_then(|media| media.pre_skip.as_mut()) {
			Some(pre_skip) => pre_skip.pts(buffer),
			None => Ok(buffer.pts()),
		}
	}

	pub fn push_buffer(
		&mut self,
		data: Bytes,
		pts: Option<gst::ClockTime>,
		duration: Option<gst::ClockTime>,
		current_running_time: Option<gst::ClockTime>,
	) -> std::result::Result<PushOutcome, &'static str> {
		let publishing = match &mut self.producer {
			Producer::Failed => return Ok(PushOutcome::Dropped),
			Producer::Publishing(publishing) => publishing,
			Producer::Idle { .. } | Producer::Reserved { .. } => {
				gst::warning!(CAT, "dropping buffer received before caps");
				return Ok(PushOutcome::Dropped);
			}
		};
		let opaque = matches!(publishing.track, Sink::Opaque(_));
		let timestamp = if opaque && pts.is_none() && self.state == PadState::Active {
			let running_time = current_running_time.ok_or("no current running time for unstamped opaque data")?;
			let nanos = i64::try_from(running_time.nseconds()).map_err(|_| "current running time is out of range")?;
			frame_micros(Some(nanos))
		} else {
			frame_timestamp(self.state, self.segment.as_ref(), pts)
		};
		match timestamp {
			Ok(micros) => {
				// Onto the catalog's clock, which a pre-fixed or shared catalog keeps elsewhere.
				let shifted = self.wall.as_ref().map_or(Ok(micros), |wall| wall.shift(micros));
				let result: Result<()> = match shifted.map(|micros| (micros, &mut publishing.track)) {
					Err(err) => Err(err),
					Ok((micros, track)) => match track {
						Sink::Media(media) => match media.write(&data, micros) {
							Ok(false) => {
								gst::debug!(
									CAT,
									"dropping frame until the next decodable frame at or beyond the live edge"
								);
								return Ok(PushOutcome::Dropped);
							}
							result => result.map(|_| ()),
						},
						Sink::Text(text) => match std::str::from_utf8(&data) {
							// A cue with no duration would never be dismissed, so drop it rather than pin it
							// on screen; the demuxer supplies one for every real subtitle sample.
							Ok(cue) => match duration {
								Some(duration) => text.write(cue, micros, duration.useconds()),
								None => {
									gst::warning!(CAT, "dropping subtitle cue without a duration");
									return Ok(PushOutcome::Dropped);
								}
							},
							Err(err) => Err(anyhow::anyhow!("subtitle cue is not valid UTF-8: {err}")),
						},
						Sink::Opaque(producer) => {
							let Some(ts) = hang::container::Timestamp::from_micros(micros).ok() else {
								gst::warning!(CAT, "dropping frame: timestamp out of range");
								return Ok(PushOutcome::Dropped);
							};
							#[expect(
								deprecated,
								reason = "a buffer's group closes when written, since a reader takes it whole and nothing says when the next comes"
							)]
							producer.write_frame(Frame::new(ts, &data)).map_err(Into::into)
						}
					},
				};
				match result {
					Ok(()) => Ok(PushOutcome::Published),
					Err(err) => {
						let reason = format!("{err:#}");
						gst::warning!(CAT, "invalidating pad: {reason}");
						self.fail();
						Ok(PushOutcome::Failed(reason))
					}
				}
			}
			Err(reason) => {
				gst::warning!(CAT, "dropping frame: {reason}");
				// A pad stuck in NoSegment has no timeline and will never publish; report it once.
				let first = self.state == PadState::NoSegment && !self.no_segment_reported;
				self.no_segment_reported |= first;
				Ok(if first {
					PushOutcome::NoSegment
				} else {
					PushOutcome::Dropped
				})
			}
		}
	}

	/// Consumes the producer so a second call is a no-op (`Track::finish()` is not idempotent). Returns
	/// whether a producer was finalized. The importer accepts its track up front (in `Track::new`), so
	/// `finish()` is safe even when no frame was ever decoded. Unlike a run's end, it drops the
	/// rendition owner at once.
	pub fn finalize(&mut self) -> Result<bool> {
		let (closed, result) = self.finish();
		drop(closed);
		result
	}

	/// Finish once, retaining rendition owners so closing a run cannot publish their removal.
	pub(super) fn finish(&mut self) -> (Closed, Result<bool>) {
		let publishing = match std::mem::replace(&mut self.producer, Producer::Idle { caps: None }) {
			Producer::Publishing(publishing) => publishing,
			Producer::Reserved { caps, .. } => {
				self.producer = Producer::Idle { caps };
				return (Closed::default(), Ok(false));
			}
			unchanged => {
				self.producer = unchanged;
				return (Closed::default(), Ok(false));
			}
		};
		let Publishing {
			track,
			catalog,
			caps,
			named,
		} = *publishing;
		if named {
			self.names.end(track.name());
			if let Sink::Media(media) = &track {
				self.names.end(media.track.demand().name().to_owned());
			}
		}
		let mut text = None;
		let mut media = None;
		let (result, track) = match track {
			Sink::Media(sink) => {
				let result = sink.track.finish().map(|finished| media = Some(finished));
				(result.map_err(anyhow::Error::from), None)
			}
			Sink::Text(sink) => {
				let result = sink.producer.finish().map(|finished| text = Some(finished));
				(result.map_err(anyhow::Error::from), None)
			}
			// `closed` retains its own clone, whose appends the end refuses.
			Sink::Opaque(producer) => (
				producer.clone().finish().map(drop).map_err(anyhow::Error::from),
				Some(Sink::Opaque(producer)),
			),
		};
		self.producer = match result {
			Ok(()) => Producer::Idle { caps: Some(caps) },
			Err(_) => Producer::Failed,
		};
		let closed = Closed {
			_track: track,
			_media: media,
			_text: text,
			_catalog: Some(catalog),
		};
		(closed, result.map(|()| true))
	}
}

/// Map `pts` onto the timeline `state` and `segment` anchor, in microseconds.
fn frame_timestamp(
	state: PadState,
	segment: Option<&gst::FormattedSegment<gst::ClockTime>>,
	pts: Option<gst::ClockTime>,
) -> Result<u64, &'static str> {
	match state {
		PadState::Active => {
			// to_running_time_full is signed: a buffer before the segment returns Negative, which
			// frame_micros drops; to_running_time would instead clip it to None and lose the reason.
			let running_time = segment
				.zip(pts)
				.and_then(|(segment, pts)| segment.to_running_time_full(pts))
				.and_then(signed_nanos);
			frame_micros(running_time)
		}
		PadState::NoSegment => Err("buffer before a valid SEGMENT"),
		PadState::Invalid => Err("buffer on an invalidated timeline"),
	}
}

/// The mapping fields on an `audio/x-opus` caps structure. Absent fields stay absent:
/// a present field of the wrong type is refused rather than treated as missing.
struct OpusDeclared {
	family: Option<u8>,
	streams: Option<u8>,
	coupled: Option<u8>,
	table: Option<Vec<u8>>,
}

impl OpusDeclared {
	fn any(&self) -> bool {
		self.family.is_some() || self.streams.is_some() || self.coupled.is_some() || self.table.is_some()
	}
}

/// Build the catalog config for `audio/x-opus` caps.
///
/// `streamheader` is the OpusHead itself, including pre-skip and gain the mapping
/// fields cannot carry, so it wins when present. The fields must still agree with
/// it. Without a header, mono and stereo keep the family 0 head built from
/// channels and rate; anything else has to name its mapping, and a table that
/// does not describe those channels is refused.
fn opus_catalog(structure: &gst::StructureRef) -> Result<hang::catalog::AudioConfig> {
	let channels = opus_count(structure, "channels", "channel count")?;
	let rate = opus_count(structure, "rate", "sample rate")?;
	let declared = opus_declared(structure)?;

	if let Some(head) = opus_stream_head(structure)? {
		// RFC 7845 lets a later minor version append fields, so bytes after the head are kept.
		let parsed = moq_mux::codec::opus::Config::parse(&mut head.as_ref())
			.context("Opus caps streamheader is not an OpusHead")?;
		ensure!(
			parsed.channel_count == channels,
			"Opus caps channels {channels} contradict the OpusHead's {}",
			parsed.channel_count
		);
		opus_head_agrees(&parsed, &declared)?;
		// Keep the header bytes. Re-encoding would rewrite a version this parser accepts.
		let mut audio: hang::catalog::AudioConfig = parsed.into();
		audio.description = Some(head);
		return Ok(audio);
	}

	let config = opus_from_fields(rate, channels, &declared)?;
	// `From` drops a head it cannot encode. Refuse that here instead of publishing
	// a surround track with no description.
	config.encode().context("Opus caps do not make an OpusHead")?;
	Ok(config.into())
}

/// Moves Opus packets from GStreamer's timeline onto hang's. `opusenc` (and moqsrc) stamp a packet
/// where its first kept sample plays, clipping the OpusHead pre-skip with `GstAudioClippingMeta`,
/// while a hang frame timestamp counts the pre-skip: each packet lands the pre-skip, less what it
/// clips itself, later.
struct PreSkip {
	/// The OpusHead's pre-skip, in 48 kHz samples.
	total: u64,
	/// The samples of the packets clipped whole at PTS zero just before this one.
	clipped: u64,
}

impl PreSkip {
	/// The pre-skip of an Opus config's OpusHead, or `None` with none to restore.
	fn new(config: &hang::catalog::AudioConfig) -> Result<Option<Self>> {
		let Some(head) = &config.description else {
			return Ok(None);
		};
		let total = moq_mux::codec::opus::Config::parse(&mut head.as_ref())?.pre_skip.into();
		Ok((total > 0).then_some(Self { total, clipped: 0 }))
	}

	/// The hang timestamp of `buffer`, an Opus packet stamped the GStreamer way.
	fn pts(&mut self, buffer: &gst::BufferRef) -> Result<Option<gst::ClockTime>> {
		let Some(pts) = buffer.pts() else {
			return Ok(None);
		};
		let clip = match buffer.meta::<gst_audio::AudioClippingMeta>().map(|meta| meta.start()) {
			None => 0,
			Some(gst::GenericFormattedValue::Default(clip)) => clip.map_or(0, |clip| *clip),
			Some(other) => anyhow::bail!("Opus clipping meta counts {:?}, not samples", other.format()),
		};
		if clip > 0 && pts.is_zero() {
			let samples: u64 = moq_mux::codec::opus::packet_samples(&buffer.map_readable()?)
				.context("malformed Opus packet")?
				.into();
			if clip >= samples {
				// A packet clipped whole plays nothing, so its stamp saturated at zero and lost where
				// it sat: place it after those before it, as a stream starting at zero has them.
				let at = self.clipped;
				self.clipped += samples;
				return Ok(Some(samples_time(at)?));
			}
		}
		self.clipped = 0;
		// Clipping beyond the pre-skip (a seek, an edit) has no hang equivalent: those samples still
		// play, and the packet lands earlier so its kept ones play where GStreamer put them.
		match self.total.checked_sub(clip) {
			Some(late) => Ok(Some(pts + samples_time(late)?)),
			None => pts
				.checked_sub(samples_time(clip - self.total)?)
				.context("Opus clipping meta reaches before zero")
				.map(Some),
		}
	}
}

/// The duration of `samples` at Opus's 48 kHz.
fn samples_time(samples: u64) -> Result<gst::ClockTime> {
	use gst::prelude::MulDiv;
	let nanos = samples
		.mul_div_round(gst::ClockTime::SECOND.nseconds(), 48_000)
		.context("Opus pre-skip overflows the clock")?;
	Ok(gst::ClockTime::from_nseconds(nanos))
}

fn opus_count(structure: &gst::StructureRef, field: &str, what: &str) -> Result<u32> {
	let value: i32 = structure
		.get(field)
		.with_context(|| format!("Opus caps missing {field}"))?;
	ensure!(value > 0, "Opus caps has non-positive {what} {value}");
	Ok(value as u32)
}

fn opus_declared(structure: &gst::StructureRef) -> Result<OpusDeclared> {
	Ok(OpusDeclared {
		family: opus_optional_u8(structure, "channel-mapping-family")?,
		streams: opus_optional_u8(structure, "stream-count")?,
		coupled: opus_optional_u8(structure, "coupled-count")?,
		table: opus_mapping_table(structure)?,
	})
}

fn opus_optional_u8(structure: &gst::StructureRef, field: &str) -> Result<Option<u8>> {
	if !structure.has_field(field) {
		return Ok(None);
	}
	let value: i32 = structure
		.get(field)
		.with_context(|| format!("Opus caps {field} is not an int"))?;
	u8::try_from(value)
		.with_context(|| format!("Opus caps {field} {value} is out of range"))
		.map(Some)
}

fn opus_mapping_table(structure: &gst::StructureRef) -> Result<Option<Vec<u8>>> {
	if !structure.has_field("channel-mapping") {
		return Ok(None);
	}
	let values: gst::Array = structure
		.get("channel-mapping")
		.context("Opus caps channel-mapping is not an array")?;
	let mut table = Vec::with_capacity(values.len());
	for entry in values.as_slice() {
		let value: i32 = entry.get().context("Opus caps channel-mapping entry is not an int")?;
		let value =
			u8::try_from(value).with_context(|| format!("Opus caps channel-mapping entry {value} is out of range"))?;
		table.push(value);
	}
	Ok(Some(table))
}

/// The first `streamheader` buffer, which is the OpusHead. Later buffers are tags.
fn opus_stream_head(structure: &gst::StructureRef) -> Result<Option<Bytes>> {
	if !structure.has_field("streamheader") {
		return Ok(None);
	}
	let headers: gst::Array = structure
		.get("streamheader")
		.context("Opus caps streamheader is not a buffer list")?;
	let first = headers.first().context("Opus caps streamheader is empty")?;
	let buffer: gst::Buffer = first.get().context("Opus caps streamheader is not buffers")?;
	let map = buffer.map_readable().context("failed to map Opus streamheader")?;
	Ok(Some(Bytes::copy_from_slice(map.as_slice())))
}

/// Refuse mapping fields that disagree with a parsed OpusHead.
fn opus_head_agrees(head: &moq_mux::codec::opus::Config, declared: &OpusDeclared) -> Result<()> {
	let (family, streams, coupled, table) = match &head.mapping {
		Some(mapping) => (
			mapping.family(),
			mapping.streams(),
			mapping.coupled(),
			Some(mapping.table()),
		),
		// Family 0 is one stream, coupled only when stereo, and has no table.
		None => (
			0,
			1,
			u8::try_from(head.channel_count).unwrap_or(0).saturating_sub(1),
			None,
		),
	};
	if let Some(got) = declared.family {
		ensure!(
			got == family,
			"Opus caps channel-mapping-family {got} contradicts the OpusHead family {family}"
		);
	}
	if let Some(got) = declared.streams {
		ensure!(got == streams, "Opus caps stream-count {got} contradicts the OpusHead");
	}
	if let Some(got) = declared.coupled {
		ensure!(got == coupled, "Opus caps coupled-count {got} contradicts the OpusHead");
	}
	if let Some(got) = &declared.table {
		match table {
			Some(expected) => ensure!(
				got.as_slice() == expected,
				"Opus caps channel-mapping contradicts the OpusHead"
			),
			None => anyhow::bail!("Opus caps channel-mapping contradicts a family 0 OpusHead"),
		}
	}
	Ok(())
}

/// A head from the mapping fields alone.
fn opus_from_fields(rate: u32, channels: u32, declared: &OpusDeclared) -> Result<moq_mux::codec::opus::Config> {
	let family = declared.family.unwrap_or(0);
	if family == 0 && declared.table.is_none() {
		if channels > 2 {
			if declared.any() {
				anyhow::bail!("Opus caps channel mapping family 0 does not allow {channels} channels");
			}
			anyhow::bail!(
				"multichannel Opus caps omit channel-mapping-family, stream-count, coupled-count, and channel-mapping"
			);
		}
		if let Some(streams) = declared.streams {
			ensure!(streams == 1, "Opus caps stream-count {streams} contradicts family 0");
		}
		if let Some(coupled) = declared.coupled {
			ensure!(
				u32::from(coupled) + 1 == channels,
				"Opus caps coupled-count {coupled} contradicts family 0"
			);
		}
		return Ok(moq_mux::codec::opus::Config::new(rate, channels));
	}

	let family = declared
		.family
		.context("multichannel Opus caps omit channel-mapping-family")?;
	let streams = declared.streams.context("multichannel Opus caps omit stream-count")?;
	let coupled = declared.coupled.context("multichannel Opus caps omit coupled-count")?;
	let table = declared
		.table
		.as_deref()
		.context("multichannel Opus caps omit channel-mapping")?;
	ensure!(
		table.len() == channels as usize,
		"Opus caps channels {channels} contradict the channel-mapping"
	);
	let mapping = moq_mux::codec::opus::Mapping::new(moq_mux::codec::opus::mapping::Config {
		family,
		streams,
		coupled,
		table,
	})
	.context("Opus caps channel mapping")?;
	let mut config = moq_mux::codec::opus::Config::new(rate, channels);
	config.mapping = Some(mapping);
	Ok(config)
}

/// Media types moqsink can build a producer for, plus `application/octet-stream` for opaque data.
/// Checked synchronously at the CAPS event so an unsupported type is rejected with NotNegotiated. The
/// structural fields (byte-stream/au, AAC mpegversion/stream-format) are pinned by the pad template,
/// so negotiation enforces them.
pub fn caps_supported(caps: &gst::CapsRef) -> bool {
	let Some(s) = caps.structure(0) else { return false };
	matches!(
		s.name().as_str(),
		"video/x-h264"
			| "video/x-h265"
			| "video/x-av1"
			| "video/x-vp8"
			| "video/x-vp9"
			| "audio/mpeg"
			| "audio/x-opus"
			| "text/x-raw"
			| "application/octet-stream"
	)
}

/// Whether `next` builds the same importer as `current`, so the live track continues under it.
///
/// Video configures in band and opaque data carries no config, so only their media type counts. An
/// audio or text pad builds from its whole caps (the codec config, rate, channels, language), which
/// is what a subscriber decodes or selects by, so any change there is new content.
fn same_importer(current: &gst::CapsRef, next: &gst::CapsRef) -> bool {
	let (Some(was), Some(now)) = (current.structure(0), next.structure(0)) else {
		return false;
	};
	let media = now.name().as_str();
	was.name() == now.name() && (media.starts_with("video/") || media == "application/octet-stream" || current == next)
}

fn segment_info(segment: &gst::Segment) -> SegmentInfo {
	match segment.downcast_ref::<gst::ClockTime>() {
		Some(time) => SegmentInfo {
			time_format: true,
			rate: time.rate(),
			base_nanos: time.base().map(|c| c.nseconds()).unwrap_or(0),
		},
		None => SegmentInfo {
			time_format: false,
			rate: segment.rate(),
			base_nanos: 0,
		},
	}
}

/// Flattens a signed running time to nanos, keeping the sign so the timeline can drop negatives.
/// None on overflow of u64 nanos into i64 (unreachable in practice).
fn signed_nanos(running_time: gst::Signed<gst::ClockTime>) -> Option<i64> {
	match running_time {
		gst::Signed::Positive(time) => i64::try_from(time.nseconds()).ok(),
		gst::Signed::Negative(time) => i64::try_from(time.nseconds()).ok().map(|nanos| -nanos),
	}
}

/// A real Annex-B AU (SPS + PPS + IDR) so tests can resolve a rendition and publish a frame.
#[cfg(test)]
pub(crate) fn h264_keyframe_au() -> Bytes {
	let sps: &[u8] = &[
		0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe9, 0xb8, 0x08, 0x08, 0x0a, 0x00, 0x00, 0x07, 0xd0, 0x00,
		0x01, 0xd4, 0xc0, 0x80,
	];
	let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
	let idr: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x21];
	let mut au = Vec::new();
	for nal in [sps, pps, idr] {
		au.extend_from_slice(&[0, 0, 0, 1]);
		au.extend_from_slice(nal);
	}
	Bytes::from(au)
}

#[cfg(test)]
mod test;
