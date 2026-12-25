use anyhow::Context;
use moq_mux::container::{flv, fmp4, mp4, ts};

mod file;
mod sniff;

/// Container format read from stdin on the import (source) side.
#[derive(Clone, Copy)]
pub enum PublishFormat {
	/// Raw H.264 Annex B elementary stream.
	H264,
	/// Fragmented MP4 (CMAF), republished whole as CMAF when `cmaf`.
	Fmp4 { cmaf: bool },
	/// Regular MP4, with its `moov` before or after its media.
	Mp4,
	/// MPEG-TS (transport stream), limited to one `program` of a multiplex when given.
	Ts { program: Option<u16> },
	/// MPEG-TS published whole, paced on `pcr_pid` when given rather than the PMT's clock.
	TsPassthrough { pcr_pid: Option<u16> },
	/// FLV (Flash Video / RTMP).
	Flv,
}

/// Command-line adapter for [`moq_video::encode::Codec`].
#[derive(usage_rs::ValueEnum, Clone, Copy, Default)]
pub enum VideoCodec {
	/// H.264 / AVC (the default; widest support).
	#[default]
	H264,
	/// H.265 / HEVC (hardware-only).
	H265,
	/// AV1 (VA-API on Linux only).
	Av1,
}

impl From<VideoCodec> for moq_video::encode::Codec {
	fn from(codec: VideoCodec) -> Self {
		match codec {
			VideoCodec::H264 => moq_video::encode::Codec::H264,
			VideoCodec::H265 => moq_video::encode::Codec::H265,
			VideoCodec::Av1 => moq_video::encode::Codec::Av1,
		}
	}
}

/// When a captured medium produces a track.
#[cfg(feature = "capture")]
#[derive(usage_rs::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
	/// Capture and encode for the whole publish.
	On,
	/// Encode only while subscribed. Video captures only then too; audio keeps
	/// capturing and retains raw PCM up to `--max-age`, encoding it once subscribed.
	Demand,
	/// Publish no track of this medium.
	Off,
}

/// Shared encoder options for native video and audio publishing (`import capture` and `import raw`).
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct EncodeArgs {
	/// Maximum video bitrate in bits per second. Omit to derive one from the resolution.
	///
	/// When publishing to a relay, the encoder backs off below this while the uplink is
	/// congested and climbs back afterwards; it never encodes above it.
	#[usage(long)]
	pub bitrate: Option<u64>,

	/// Also publish a smaller rendition as `video/NAME`, scaled from each frame to
	/// SCALE of its pixels (0.25 is half the width and height). Repeatable. Each one encodes only
	/// while watched, or from startup for `import raw` without `--demand`. Under congestion the
	/// smallest keeps playing while larger ones pause.
	#[usage(long = "rendition", value_name = "NAME=SCALE")]
	pub renditions: Vec<moq_video::encode::Rendition>,

	/// Video codec to encode. H.265 is hardware-only (VideoToolbox on macOS).
	#[usage(long, value_enum, default = "h264")]
	pub codec: VideoCodec,

	/// Force a hardware encoder (error if none is available).
	#[usage(long, conflicts = "--software")]
	pub hardware: bool,

	/// Force the software encoder (openh264 or kodecs-h264 when built in).
	#[usage(long)]
	pub software: bool,

	/// Target audio bitrate in bits per second (Opus). Omit for the codec default.
	#[usage(long)]
	pub audio_bitrate: Option<u32>,

	/// The render node the encoder opens, such as `/dev/dri/renderD129`: VA-API
	/// opens it, and NVENC the NVIDIA GPU behind it. Defaults to the first that
	/// encodes, decodes, and scales. Linux only.
	#[usage(long, env = "MOQ_VAAPI_DEVICE", value_hint = usage_rs::ValueHint::FilePath, conflicts = "--v4l2-encoder")]
	pub vaapi_device: Option<std::path::PathBuf>,

	/// The V4L2 M2M encoder node, such as `/dev/video11`. Defaults to the first
	/// that encodes H.264. Linux only.
	#[usage(long, env = "MOQ_V4L2_ENCODER", value_hint = usage_rs::ValueHint::FilePath)]
	pub v4l2_encoder: Option<std::path::PathBuf>,
}

impl EncodeArgs {
	/// The encoder implementation `--software` / `--hardware` ask for.
	pub(crate) fn backend(&self) -> moq_video::encode::Backend {
		if self.software {
			moq_video::encode::Backend::Software
		} else if self.hardware {
			moq_video::encode::Backend::Hardware
		} else {
			moq_video::encode::Backend::Auto
		}
	}
}

/// Capture options. Video (camera/screen -> H.264/H.265/AV1) maps to `moq-video`;
/// audio (microphone/system/app -> Opus) to `moq-audio`. Both are captured by
/// default; use `--video off` / `--audio off` to publish only one.
///
/// The video source is one of `--camera` / `--display` / `--window` / `--app`,
/// and the audio source one of `--microphone` / `--system-audio` / `--app-audio`,
/// defaulting to the default camera and microphone. Run `moq devices` to list the ids each one
/// takes.
#[cfg(feature = "capture")]
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(group("video-source"))]
#[usage(group("audio-source"))]
pub struct CaptureArgs {
	/// Capture a camera, by the id `moq devices` reports (an AVFoundation
	/// `uniqueID`, `/dev/videoN` path, `pipewire:` node, or Media Foundation
	/// symbolic link).
	/// Bare `--camera`, or no source flag at all, opens the default camera.
	#[usage(long, group = "video-source")]
	pub camera: Option<Option<String>>,

	/// Capture a whole display, by the id `moq devices` reports. Bare
	/// `--display` captures the main display, or on Wayland opens the system
	/// portal picker (requires the `pipewire` feature), which a source picked
	/// earlier skips until its grant in `$XDG_STATE_HOME/moq/portal/` is
	/// deleted. Wayland accepts only the XWayland `x11:` ids it lists.
	#[usage(long, group = "video-source", alias = "screen")]
	pub display: Option<Option<String>>,

	/// Capture a single window, by the id `moq devices` reports on macOS,
	/// Windows, or X11. Bare `--window` opens the Linux system portal picker
	/// (requires the `pipewire` feature); no window id is needed. A window
	/// picked earlier skips it until its grant in `$XDG_STATE_HOME/moq/portal/`
	/// is deleted.
	#[usage(long, group = "video-source")]
	pub window: Option<Option<String>>,

	/// Capture every window of an application, by the bundle id `moq devices`
	/// reports. Windows opened later are included. macOS only.
	#[usage(long, group = "video-source")]
	pub app: Option<String>,

	/// Hide the mouse cursor. Display/window/app capture only.
	#[usage(long)]
	pub no_cursor: bool,

	/// Do not publish the on-demand JPEG thumbnail rendition.
	#[usage(long)]
	pub no_thumbnail: bool,

	/// Requested capture width. The source snaps to its nearest supported mode.
	#[usage(long)]
	pub width: Option<u32>,

	/// Requested capture height.
	#[usage(long)]
	pub height: Option<u32>,

	/// Capture/encode framerate. Omit to use the source's reported rate.
	#[usage(long)]
	pub fps: Option<u32>,

	/// Capture a microphone, by the id `moq devices` reports. Bare
	/// `--microphone`, or no audio source flag, opens the default input. It is
	/// encoded as voice, which sends nothing while its talker is silent.
	#[usage(long, group = "audio-source")]
	pub microphone: Option<Option<String>>,

	/// Capture the system (desktop) audio instead of a microphone: everything the
	/// machine is playing. macOS and Windows leave out this process, and macOS
	/// needs the Screen Recording permission. Linux records the default output's
	/// monitor and needs the `pipewire` feature. It is encoded as music.
	#[usage(long, group = "audio-source")]
	pub system_audio: bool,

	/// Capture one application's audio instead of a microphone, by the id
	/// `moq devices` reports (a macOS bundle identifier, an executable's path, or
	/// a packaged app's or Flatpak's id), including the processes it started
	/// (except, on macOS, one that is an application of its own, such as a game
	/// from a launcher). Windows needs exactly one copy running; macOS and Linux mix every running
	/// copy and end when the last exits (all Wine programs share one id on Linux).
	/// When it exits, capture reopens like any device, so an app restarted within
	/// the retry window is picked back up. macOS needs the Screen Recording
	/// permission, and Linux the `pipewire` feature. It is encoded as music.
	#[usage(long, group = "audio-source")]
	pub app_audio: Option<String>,

	/// Video mode: on keeps the recent past; demand captures only while subscribed;
	/// off publishes no video. Video probes its source once at startup even in demand mode.
	#[usage(long, value_enum, default = "on")]
	pub video: Mode,

	/// Audio mode: demand (the default) keeps the microphone open and retains raw
	/// audio, encoding it with the recent past once subscribed; on encodes for the
	/// whole publish; off publishes no audio.
	#[usage(long, value_enum, default = "demand")]
	pub audio: Mode,

	/// The released spelling of `--video off`.
	#[usage(long = "no-video", hide = true)]
	no_video: bool,

	/// The released spelling of `--audio off`.
	#[usage(long = "no-audio", hide = true)]
	no_audio: bool,

	/// Shared encoder options.
	#[usage(flatten)]
	pub encode: EncodeArgs,
}

/// What an audio file carries, which tunes the encoder for it.
#[derive(usage_rs::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioKind {
	#[default]
	Music,
	Voice,
}

impl From<AudioKind> for moq_audio::encode::Kind {
	fn from(kind: AudioKind) -> Self {
		match kind {
			AudioKind::Music => Self::Music,
			AudioKind::Voice => Self::Voice,
		}
	}
}

/// Raw file import options: pace YUV4MPEG2 (`.y4m`) video and/or 48 kHz WAV (`.wav`)
/// audio files into the native encoders in real time, with no capture device.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct RawArgs {
	/// Read video from a YUV4MPEG2 file (progressive 8-bit 4:2:0), paced at its header's
	/// framerate as a camera would deliver it.
	#[usage(long, value_name = "Y4M", value_hint = usage_rs::ValueHint::FilePath, extensions("y4m"))]
	pub video_file: Option<std::path::PathBuf>,

	/// Read audio from a 48 kHz mono or stereo WAV file (16-bit PCM or 32-bit float), paced in
	/// real time and encoded as `--audio-kind` says.
	#[usage(long, value_name = "WAV", value_hint = usage_rs::ValueHint::FilePath, extensions("wav"))]
	pub audio_file: Option<std::path::PathBuf>,

	/// What `--audio-file` carries, which tunes Opus for it: `music`, or `voice`, which codes
	/// speech and stops sending through silence.
	#[usage(long, value_enum, default = "music")]
	pub audio_kind: AudioKind,

	/// Start `--video-file` and `--audio-file` over at their end rather than finishing the
	/// broadcast, publishing until stopped.
	#[usage(long = "loop")]
	pub looping: bool,

	/// Wait for a subscriber before pacing the files, rather than encoding from startup.
	#[usage(long)]
	pub demand: bool,

	/// Shared encoder options.
	#[usage(flatten)]
	pub encode: EncodeArgs,
}

impl RawArgs {
	/// Refuse an invocation that names neither a video nor an audio file.
	pub(crate) fn validate(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.video_file.is_some() || self.audio_file.is_some(),
			"nothing to import: pass --video-file, --audio-file, or both"
		);
		Ok(())
	}
}

enum PublishDecoder {
	H264 {
		split: Box<moq_mux::codec::h264::Split>,
		import: Box<moq_mux::codec::h264::Import>,
	},
	Fmp4(Box<fmp4::Import>),
	Mp4(Box<mp4::Import>),
	/// `import ts`: one program, owning its route and catalog, republished on each change of
	/// source.
	Ts(Box<ts::Republish>),
	/// `import ts --program all`: one importer, broadcast, and catalog per program.
	TsPrograms(Box<ts::Programs>),
	/// `import ts --passthrough`: the multiplex whole, on one track.
	TsPassthrough(Box<ts::Passthrough>),
	Flv(Box<flv::Import>),
}

impl PublishDecoder {
	/// Whether the decoder has declared a servable track yet.
	fn has_tracks(&self, catalog: &PublishCatalog) -> bool {
		fn media_has_tracks<E: moq_mux::catalog::hang::CatalogExt>(catalog: &moq_mux::catalog::Producer<E>) -> bool {
			let snapshot = catalog.snapshot();
			!snapshot.video.renditions.is_empty()
				|| !snapshot.audio.renditions.is_empty()
				|| !snapshot.text.renditions.is_empty()
				|| !snapshot.thumbnail.is_empty()
				|| !snapshot.json.tracks.is_empty()
				|| !snapshot.binary.tracks.is_empty()
		}
		fn ts_has_tracks(catalog: &moq_mux::catalog::Producer<ts::Ext>) -> bool {
			if media_has_tracks(catalog) {
				return true;
			}
			let mpegts = &catalog.snapshot().ext.mpegts;
			mpegts.passthrough.is_some()
				|| mpegts
					.tracks
					.values()
					.any(|track| track.verbatim.is_some() || track.pes_packet.is_some())
				|| mpegts
					.si
					.values()
					.flat_map(|tables| tables.values())
					.any(|entry| !entry.track.is_empty())
		}
		match self {
			Self::H264 { .. } | Self::Fmp4(_) | Self::Mp4(_) | Self::Flv(_) => match catalog {
				PublishCatalog::Media(catalog) => media_has_tracks(catalog),
				_ => false,
			},
			Self::Ts(decoder) => ts_has_tracks(decoder.catalog()),
			// `ts::Programs::finish_partial` finishes any announced programs and succeeds cleanly
			// if the input stopped before a PAT or before any program declared a track.
			Self::TsPrograms(_) => true,
			Self::TsPassthrough(_) => match catalog {
				PublishCatalog::Passthrough(catalog) => ts_has_tracks(catalog),
				_ => false,
			},
		}
	}

	/// Decode a chunk of stdin bytes. Each importer buffers any partial trailing
	/// frame internally, so the caller feeds fresh chunks rather than an
	/// accumulating buffer.
	///
	/// A TS import whose source changed returns the change before reading on; see
	/// [`ts::Republish::decode_at`].
	fn decode_chunk(&mut self, chunk: &[u8]) -> anyhow::Result<Option<ts::Republished>> {
		match self {
			Self::H264 { split, import } => {
				let frames = split.decode(chunk, None)?;
				import.decode(frames)?;
			}
			Self::Fmp4(d) => d.decode(chunk)?,
			Self::Mp4(d) => d.decode(chunk)?,
			Self::Ts(d) => return d.decode_at(chunk, None).map_err(suggest_program),
			Self::TsPrograms(d) => d.decode_at(chunk, None)?,
			Self::TsPassthrough(d) => d.decode(chunk)?,
			Self::Flv(d) => d.decode(chunk)?,
		}
		Ok(None)
	}

	/// What each elementary stream has delivered and the audio frame sync lost so far, for
	/// the formats that report it.
	fn stats(&self) -> Option<ts::stats::Snapshot> {
		match self {
			Self::Ts(d) => Some(d.stats()),
			Self::TsPrograms(d) => Some(d.stats()),
			Self::H264 { .. } | Self::Fmp4(_) | Self::Mp4(_) | Self::TsPassthrough(_) | Self::Flv(_) => None,
		}
	}

	/// Flush any buffered trailing frame and close the tracks at end of input.
	/// The H.264 split holds the final access unit until the next start code, so
	/// stdin EOF must flush it explicitly.
	fn finish(self) -> anyhow::Result<FinishedDecoder> {
		Ok(match self {
			Self::H264 { mut split, mut import } => {
				let tail = split.flush(None)?;
				import.decode(tail)?;
				FinishedDecoder::H264(Box::new(import.finish()?))
			}
			Self::Fmp4(d) => FinishedDecoder::Fmp4(Box::new(d.finish()?)),
			Self::Mp4(d) => FinishedDecoder::Mp4(Box::new(d.finish()?)),
			Self::Ts(d) => FinishedDecoder::Ts(Box::new(d.finish()?)),
			Self::TsPrograms(d) => FinishedDecoder::TsPrograms(Box::new(d.finish()?)),
			Self::TsPassthrough(d) => FinishedDecoder::TsPassthrough(Box::new(d.finish()?)),
			Self::Flv(d) => FinishedDecoder::Flv(Box::new(d.finish()?)),
		})
	}

	/// Finish media already decoded after a cooperative stop, discarding incomplete trailing input.
	fn finish_partial(self) -> anyhow::Result<FinishedDecoder> {
		Ok(match self {
			// Drop the Annex-B splitter instead of flushing an incomplete trailing access unit.
			Self::H264 { import, .. } => FinishedDecoder::H264(Box::new(import.finish()?)),
			Self::Fmp4(d) => FinishedDecoder::Fmp4(Box::new(d.finish_partial()?)),
			Self::Mp4(d) => FinishedDecoder::Mp4(Box::new(d.finish_partial()?)),
			Self::Ts(d) => FinishedDecoder::Ts(Box::new(d.finish_partial()?)),
			Self::TsPrograms(d) => FinishedDecoder::TsPrograms(Box::new(d.finish_partial()?)),
			Self::TsPassthrough(d) => FinishedDecoder::TsPassthrough(Box::new(d.finish_partial()?)),
			Self::Flv(d) => FinishedDecoder::Flv(Box::new(d.finish()?)),
		})
	}
}

/// A [`PublishDecoder`] whose tracks finished, holding them so they stay servable.
#[expect(dead_code, reason = "some variants are only held so their tracks stay servable")]
enum FinishedDecoder {
	H264(Box<moq_mux::container::Finished<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>>),
	Fmp4(Box<fmp4::Finished>),
	Mp4(Box<mp4::Finished>),
	Ts(Box<ts::republish::Finished>),
	TsPrograms(Box<ts::programs::Finished>),
	TsPassthrough(Box<ts::passthrough::Finished>),
	Flv(Box<flv::Finished>),
}

impl FinishedDecoder {
	/// The broadcasts a TS import owns; see [`ts::Republish::finish`] and [`ts::Programs::finish`].
	fn broadcasts(&self) -> Vec<moq_net::broadcast::Producer> {
		match self {
			Self::Ts(d) => vec![d.broadcast().clone()],
			Self::TsPrograms(d) => d.broadcasts(),
			_ => Vec::new(),
		}
	}

	/// What each elementary stream delivered, for the formats that report it.
	fn stats(&self) -> Option<ts::stats::Snapshot> {
		match self {
			Self::Ts(d) => Some(d.stats()),
			Self::TsPrograms(d) => Some(d.stats()),
			Self::H264(_) | Self::Fmp4(_) | Self::Mp4(_) | Self::TsPassthrough(_) | Self::Flv(_) => None,
		}
	}

	/// The tracks that failed on their own while the rest finished; see [`fmp4::Finished::failed`].
	fn failed(&self) -> &[String] {
		match self {
			Self::Fmp4(d) => d.failed(),
			Self::Mp4(_)
			| Self::H264(_)
			| Self::Ts(_)
			| Self::TsPrograms(_)
			| Self::TsPassthrough(_)
			| Self::Flv(_) => &[],
		}
	}
}

/// Point a multi-program refusal at the flag that resolves it.
fn suggest_program(err: ts::Error) -> anyhow::Error {
	let multiplex = matches!(err, ts::Error::MultiplePrograms { .. });
	let err = anyhow::Error::from(err);
	match multiplex {
		true => err.context("choose one with `--program <n>`, or publish each with `--program all`"),
		false => err,
	}
}

/// The catalog a stdin decoder publishes into.
enum PublishCatalog {
	Media(Box<moq_mux::catalog::Producer>),
	/// `import ts --passthrough`'s, with the `mpegts` extension that names its track.
	Passthrough(Box<moq_mux::catalog::Producer<ts::Ext>>),
	/// A TS import's: each identity's or program's, with the `mpegts` extension, finished by
	/// [`ts::Republish::finish`] or [`ts::Programs::finish`].
	Ts,
}

impl PublishCatalog {
	/// End the catalog tracks cleanly, keeping the renditions they last listed.
	fn finish(&mut self) -> anyhow::Result<()> {
		match self {
			Self::Media(catalog) => catalog.finish()?,
			Self::Passthrough(catalog) => catalog.finish()?,
			Self::Ts => {}
		}
		Ok(())
	}
}

/// The system portal's stored grant, which only a Linux `pipewire` build has.
#[cfg(all(feature = "capture", target_os = "linux", feature = "pipewire"))]
type Grant = crate::portal::Grant;
#[cfg(all(feature = "capture", not(all(target_os = "linux", feature = "pipewire"))))]
type Grant = std::convert::Infallible;

#[expect(
	clippy::large_enum_variant,
	reason = "exactly one Source exists per process, so the gap between its variants is irrelevant"
)]
enum Source {
	/// Decode a container read from stdin.
	Stream {
		decoder: PublishDecoder,
		catalog: PublishCatalog,
	},
	/// Capture from local devices. The per-medium producers are built on their
	/// own capture threads (native camera/screen capture, microphone via cpal), publishing
	/// onto the shared broadcast + catalog; [`Publish::run`] drives them
	/// concurrently.
	#[cfg(feature = "capture")]
	Capture {
		broadcast: moq_net::broadcast::Producer,
		catalog: moq_mux::catalog::Producer,
		video: Option<moq_video::encode::Capture>,
		/// Stores the system portal's grant for the next run, when video comes from its picker.
		grant: Option<Grant>,
		audio: Option<(moq_audio::capture::Config, moq_audio::encode::Options, bool)>,
		/// Withholds the catalog until [`Publish::run`] starts the encoders, so the `stats` and
		/// `echo` sections set before then ride the first catalog rather than an empty one.
		gate: moq_mux::catalog::Reserved,
	},
	/// Pace Y4M and WAV files into the encoders, as [`Self::Capture`] does a camera and
	/// microphone.
	Files {
		broadcast: moq_net::broadcast::Producer,
		catalog: moq_mux::catalog::Producer,
		files: Box<file::Files>,
		/// As [`Self::Capture`]'s.
		gate: moq_mux::catalog::Reserved,
	},
}

/// A stdin or capture publisher: decodes stdin (or captures local devices) into
/// a broadcast that the MoQ side announces.
pub struct Publish {
	source: Source,
	// Keeps the fill surface until finish. `None` for `import ts --program all`,
	// whose programs each own their fill and route.
	broadcast: Option<moq_net::broadcast::Producer>,
	// The route announcing `broadcast`, held while it is up. Created hidden.
	route: Option<moq_net::origin::Route>,
	// Whether a stdin import announces once its catalog lists the tracks; see [`Self::announce`].
	announce: bool,
	// The `--report` track, written beside the decode loop; see [`Self::with_report`].
	report: Option<crate::report::Stats>,
	// How long a stdin import keeps its broadcast up after EOF; see [`Self::with_linger`].
	linger: std::time::Duration,
	// What a stdin TS import sets on each identity it republishes; see [`Self::stdin`].
	sections: Sections,
}

/// A broadcast's announcement, held until its catalog first goes out.
///
/// The catalog withholds its first snapshot until every reserved stream's config is known and
/// at least one track is servable. A relay queries a broadcast's tracks the moment it is
/// announced, so a standby
/// announced any sooner can receive requests for tracks it cannot serve yet.
struct Pending {
	route: moq_net::origin::Route,
	catalog: moq_net::track::Consumer,
}

impl Pending {
	fn new(route: moq_net::origin::Route) -> anyhow::Result<Self> {
		let catalog = route.broadcast().consume().track(hang::Catalog::DEFAULT_NAME)?;
		Ok(Self { route, catalog })
	}

	/// Announce the broadcast if its catalog has gone out, returning whether it has.
	fn announce(&mut self) -> anyhow::Result<bool> {
		if !matches!(
			self.catalog.poll_largest(&kio::Waiter::noop()),
			std::task::Poll::Ready(Some(_))
		) {
			return Ok(false);
		}
		self.route.announce().context("failed to announce broadcast")?;
		Ok(true)
	}
}

impl Publish {
	/// Build a publisher decoding the given container format from stdin into
	/// `broadcast`. After [`announce`](Self::announce), [`run`](Self::run) announces it once the
	/// input has declared its tracks.
	///
	/// Stdin is a live feed with its own zero: the container importers publish its timestamps
	/// so the first frame is live on arrival, verbatim unless `config` pins the catalog clock.
	pub fn new(
		mut broadcast: moq_net::broadcast::Producer,
		format: &PublishFormat,
		config: moq_mux::catalog::Config,
	) -> anyhow::Result<Self> {
		anyhow::ensure!(
			!matches!(format, PublishFormat::Ts { .. }),
			"a TS import publishes through an origin, which republishes it as its source changes"
		);
		if let PublishFormat::TsPassthrough { pcr_pid } = *format {
			// Nothing about the multiplex is described beyond the track that carries it, which the
			// `mpegts` section names.
			let config = config.with_catalog(hang::Catalog::<ts::Ext>::default());
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config)?;
			let mut passthrough = ts::Passthrough::new(broadcast.clone(), catalog.reserve())?;
			if let Some(pid) = pcr_pid {
				passthrough = passthrough.with_pcr_pid(pid);
			}
			let decoder = PublishDecoder::TsPassthrough(Box::new(passthrough));
			return Ok(Self::decode(
				broadcast,
				decoder,
				PublishCatalog::Passthrough(Box::new(catalog)),
			));
		}
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config)?;
		let decoder = match format {
			PublishFormat::H264 => {
				let track = broadcast.unique_track(".avc3", catalog.track_info(hang::catalog::PRIORITY.video));
				let import = moq_mux::codec::h264::Import::new(track, catalog.reserve(), Default::default())?;
				let split = Box::new(moq_mux::codec::h264::Split::new());
				PublishDecoder::H264 {
					split,
					import: Box::new(import),
				}
			}
			PublishFormat::Fmp4 { cmaf } => {
				let fmp4 = fmp4::Import::new(broadcast.clone(), catalog.reserve()).with_cmaf(*cmaf);
				PublishDecoder::Fmp4(Box::new(fmp4))
			}
			PublishFormat::Mp4 => PublishDecoder::Mp4(Box::new(mp4::Import::new(broadcast.clone(), catalog.reserve()))),
			PublishFormat::Ts { .. } | PublishFormat::TsPassthrough { .. } => unreachable!("handled above"),
			// FLV's 32-bit milliseconds wrap after 49 days, which its importer does not follow,
			// so it takes no era.
			PublishFormat::Flv => {
				let flv = flv::Import::new(broadcast.clone(), catalog.reserve());
				PublishDecoder::Flv(Box::new(flv))
			}
		};

		Ok(Self::decode(
			broadcast,
			decoder,
			PublishCatalog::Media(Box::new(catalog)),
		))
	}

	/// A publisher feeding `decoder` from stdin into `broadcast`, described by `catalog`.
	fn decode(broadcast: moq_net::broadcast::Producer, decoder: PublishDecoder, catalog: PublishCatalog) -> Self {
		Self {
			source: Source::Stream { decoder, catalog },
			broadcast: Some(broadcast),
			route: None,
			announce: false,
			report: None,
			linger: moq_mux::Linger::DEFAULT,
			sections: Sections::default(),
		}
	}

	/// Build a publisher decoding `format` from stdin into a new broadcast at `name` on
	/// `origin` under `identity`, retaining its route alongside the decoder's fill handle.
	///
	/// A TS import whose source changes, such as a changeover between two encoders whose clocks
	/// were never locked or whose PATs name another program, finishes the broadcast and republishes
	/// the rest of the input at `name` under a new identity ([`ts::Republish`]). Its first
	/// identity is `identity`.
	pub(super) fn stdin(
		origin: &moq_net::origin::Producer,
		name: &str,
		identity: moq_net::Identity,
		format: &PublishFormat,
		config: moq_mux::catalog::Config,
	) -> anyhow::Result<Self> {
		if let PublishFormat::Ts { program } = *format {
			let mut republish = ts::Republish::new(origin.clone(), moq_net::Path::new(name)?, identity, config)?;
			if let Some(program) = program {
				republish = republish.with_program(program);
			}
			return Ok(Self {
				source: Source::Stream {
					decoder: PublishDecoder::Ts(Box::new(republish)),
					catalog: PublishCatalog::Ts,
				},
				broadcast: None,
				route: None,
				announce: false,
				report: None,
				linger: moq_mux::Linger::DEFAULT,
				sections: Sections::default(),
			});
		}
		let route = origin
			.route(name, moq_net::origin::RouteOptions::hidden().with_identity(identity, 0))
			.context("failed to create broadcast")?;
		let mut result = Self::new(route.broadcast().clone(), format, config)?;
		result.route = Some(route);
		Ok(result)
	}

	/// Build a publisher decoding a multi-program TS from stdin into one broadcast per program,
	/// named after `name` (`event.hang` becomes `event/1.hang`, `event/2.hang`, ...).
	///
	/// The programs aren't known until the PAT arrives, so each broadcast is created then and
	/// announced once its catalog has named a servable track, and [`announce`](Self::announce) has
	/// nothing to do.
	pub fn ts_programs(
		origin: moq_net::origin::Producer,
		name: moq_net::Path,
		config: moq_mux::catalog::Config,
	) -> Self {
		Self {
			source: Source::Stream {
				decoder: PublishDecoder::TsPrograms(Box::new(ts::Programs::new(origin, name, config))),
				catalog: PublishCatalog::Ts,
			},
			broadcast: None,
			route: None,
			announce: false,
			report: None,
			linger: moq_mux::Linger::DEFAULT,
			sections: Sections::default(),
		}
	}

	/// Build a publisher capturing local devices (camera/screen and microphone).
	///
	/// `bandwidth` is the uplink's send estimate, when there is one: the video
	/// encoder follows its share down while the link is congested rather than
	/// overshooting a pipe that can't carry it. Pass `None` to encode at the
	/// configured bitrate regardless.
	///
	/// Audio and video share one allocator, so the video encoder targets what's
	/// left after audio's reservation rather than the whole uplink.
	#[cfg(feature = "capture")]
	pub fn capture(
		route: moq_net::origin::Route,
		args: &CaptureArgs,
		bandwidth: moq_net::bandwidth::Allocator,
		max_age: Option<std::time::Duration>,
	) -> anyhow::Result<Self> {
		let mut broadcast = route.broadcast().clone();
		let config = moq_mux::catalog::Config::default().with_max_age(max_age);
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config)?;
		Self::devices(route, broadcast, catalog, args, bandwidth)
	}

	/// Build a publisher pacing raw Y4M and/or WAV files into the native encoders.
	pub fn raw(
		route: moq_net::origin::Route,
		args: &RawArgs,
		bandwidth: moq_net::bandwidth::Allocator,
		max_age: Option<std::time::Duration>,
	) -> anyhow::Result<Self> {
		let mut broadcast = route.broadcast().clone();
		let config = moq_mux::catalog::Config::default().with_max_age(max_age);
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config)?;
		let files = Box::new(file::Files::open(args, bandwidth)?);
		Ok(Self::capturing(
			route,
			broadcast.clone(),
			Source::Files {
				broadcast,
				gate: catalog.reserve(),
				catalog,
				files,
			},
		))
	}

	/// A capture publishing `source` onto `broadcast`.
	fn capturing(route: moq_net::origin::Route, broadcast: moq_net::broadcast::Producer, source: Source) -> Self {
		Self {
			source,
			broadcast: Some(broadcast),
			route: Some(route),
			announce: false,
			report: None,
			linger: moq_mux::Linger::DEFAULT,
			sections: Sections::default(),
		}
	}

	/// [`capture`](Self::capture) from devices.
	#[cfg(feature = "capture")]
	fn devices(
		route: moq_net::origin::Route,
		broadcast: moq_net::broadcast::Producer,
		catalog: moq_mux::catalog::Producer,
		args: &CaptureArgs,
		bandwidth: moq_net::bandwidth::Allocator,
	) -> anyhow::Result<Self> {
		let video = if args.video == Mode::Off {
			None
		} else {
			Some(args.video_capture(bandwidth.clone())?)
		};
		// A portal source restores the grant an earlier run stored, and stores the next.
		#[cfg(all(target_os = "linux", feature = "pipewire"))]
		let (video, grant) = match (args.portal(), video) {
			(Some(kind), Some(mut video)) => {
				let grant = crate::portal::Grant::new(kind);
				video.capture.source = moq_video::capture::Source::Portal(grant.selection());
				(Some(video), Some(grant))
			}
			(_, video) => (video, None),
		};
		#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
		let grant = None;
		let audio = (args.audio != Mode::Off).then(|| args.audio_capture(bandwidth));
		anyhow::ensure!(video.is_some() || audio.is_some(), "nothing to capture");

		Ok(Self::capturing(
			route,
			broadcast.clone(),
			Source::Capture {
				broadcast,
				gate: catalog.reserve(),
				catalog,
				video,
				grant,
				audio,
			},
		))
	}

	/// Name a media report track in the catalog's `stats` section and write it beside the
	/// decode loop: what each track has written, and what `uplink` measures.
	///
	/// Call it before the importer declares its tracks, so the section rides the first catalog.
	pub fn with_report(mut self, uplink: crate::report::Uplink) -> anyhow::Result<Self> {
		let report = match &self.source {
			Source::Stream { decoder, catalog } => match (decoder, catalog, self.broadcast.as_mut()) {
				(_, PublishCatalog::Media(catalog), Some(broadcast)) => {
					crate::report::Stats::new(broadcast, catalog, uplink)?
				}
				(_, PublishCatalog::Passthrough(catalog), Some(broadcast)) => {
					crate::report::Stats::new(broadcast, catalog, uplink)?
				}
				(PublishDecoder::Ts(republish), _, _) => {
					self.sections.report = Some(uplink.clone());
					report(republish, uplink)?
				}
				_ => anyhow::bail!("`import ts --program all` builds a catalog per program"),
			},
			#[cfg(feature = "capture")]
			Source::Capture { broadcast, catalog, .. } => crate::report::Stats::new(&mut broadcast.clone(), catalog, uplink)?,
			Source::Files { broadcast, catalog, .. } => {
				crate::report::Stats::new(&mut broadcast.clone(), catalog, uplink)?
			}
		};
		self.report = Some(report);
		Ok(self)
	}

	/// Solicit viewer feedback under `echo` in the catalog.
	///
	/// Call it before the importer declares its tracks, so the section rides the first catalog.
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	pub fn with_echo(mut self, echo: hang::catalog::Echo) -> anyhow::Result<Self> {
		match &mut self.source {
			Source::Stream { decoder, catalog } => match (decoder, catalog) {
				(_, PublishCatalog::Media(catalog)) => catalog.mutate(|catalog| catalog.echo = Some(echo), None)?,
				(_, PublishCatalog::Passthrough(catalog)) => {
					catalog.mutate(|catalog| catalog.echo = Some(echo), None)?
				}
				(PublishDecoder::Ts(republish), _) => {
					self.sections.echo = Some(echo.clone());
					republish
						.catalog()
						.clone()
						.mutate(|catalog| catalog.echo = Some(echo), None)?;
				}
				_ => anyhow::bail!("`import ts --program all` builds a catalog per program"),
			},
			#[cfg(feature = "capture")]
			Source::Capture { catalog, .. } => catalog.mutate(|catalog| catalog.echo = Some(echo), None)?,
			Source::Files { catalog, .. } => catalog.mutate(|catalog| catalog.echo = Some(echo), None)?,
		}
		Ok(self)
	}

	/// Keep a stdin import's broadcast up for `linger` after EOF, so a subscriber that read the
	/// final catalog late still gets the tail. Zero closes it at EOF.
	pub fn with_linger(mut self, linger: std::time::Duration) -> Self {
		self.linger = linger;
		self
	}

	/// Advertise the broadcast's path.
	///
	/// A capture announces now. A stdin import announces from [`run`](Self::run), once the input
	/// has declared its tracks: see [`Pending`].
	pub fn announce(&mut self) -> anyhow::Result<()> {
		match (&self.source, &self.route) {
			(_, None) => {}
			(Source::Stream { .. }, Some(_)) => self.announce = true,
			#[cfg(feature = "capture")]
			(Source::Capture { .. }, Some(route)) => route.announce().context("failed to announce broadcast")?,
			(Source::Files { .. }, Some(route)) => route.announce().context("failed to announce broadcast")?,
		}
		Ok(())
	}

	/// Drive the source until stdin EOF (or the capture devices stop).
	pub async fn run(self, stop: moq_mux::Stop) -> anyhow::Result<()> {
		match self.source {
			Source::Stream { decoder, catalog } => {
				let pending = match (&self.route, self.announce) {
					(Some(route), true) => Some(Pending::new(route.clone())?),
					_ => None,
				};
				let publication = Publication {
					stop,
					control: self.route,
					broadcast: self.broadcast,
					pending,
					report: self.report,
					linger: self.linger,
					sections: self.sections,
				};
				// Boxed, as is the capture: debug builds give each branch's future its own stack
				// temporaries, and the platform capture runs on the main thread's 1 MiB on Windows.
				crate::boxed(|| decode(decoder, catalog, tokio::io::stdin(), publication)).await
			}
			#[cfg(feature = "capture")]
			Source::Capture {
				broadcast,
				catalog,
				video,
				grant,
				audio,
				gate,
			} => crate::boxed(|| capture(broadcast, catalog, (video, grant), audio, gate, self.report, stop)).await,
			Source::Files {
				broadcast,
				catalog,
				files,
				gate,
			} => {
				let publish = Files {
					broadcast,
					catalog,
					report: self.report,
					linger: self.linger,
				};
				crate::boxed(|| publish.run(*files, gate, stop)).await
			}
		}
	}
}

/// What a file capture publishes onto, and how it ends.
struct Files {
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer,
	report: Option<crate::report::Stats>,
	linger: std::time::Duration,
}

impl Files {
	/// Pace `files` into the encoders, writing the report beside them, then serve the finished
	/// broadcast for the linger once they end. A failure drops every track unfinished.
	async fn run(
		self,
		files: file::Files,
		gate: moq_mux::catalog::Reserved,
		stop: moq_mux::Stop,
	) -> anyhow::Result<()> {
		let Self {
			broadcast,
			mut catalog,
			mut report,
			linger,
		} = self;
		// Held until the encoders have registered their renditions, so the first catalog lists them.
		let publish = crate::boxed(|| files.run(&broadcast, &catalog, &stop, gate));
		let finished = match report.as_mut() {
			Some(report) => tokio::select! {
				finished = publish => finished,
				never = report.run() => match never {},
			},
			None => publish.await,
		}?;
		if let Some(report) = &mut report {
			report.finish();
		}
		catalog.finish()?;
		if stop.is_stopped() {
			return Ok(());
		}
		tracing::info!(?linger, "files ended; serving the finished broadcast");
		let tail = moq_mux::Linger::new([broadcast], (finished, catalog, report), linger);
		crate::moq::until_stopped(&stop, tail.wait()).await;
		Ok(())
	}
}

/// Drive the capture encoders onto the shared broadcast + catalog until the devices stop,
/// writing `report` beside them.
#[cfg(feature = "capture")]
async fn capture(
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer,
	(video, grant): (Option<moq_video::encode::Capture>, Option<Grant>),
	audio: Option<(moq_audio::capture::Config, moq_audio::encode::Options, bool)>,
	gate: moq_mux::catalog::Reserved,
	mut report: Option<crate::report::Stats>,
	stop: moq_mux::Stop,
) -> anyhow::Result<()> {
	// The gate holds the first catalog until the capture's tracks register, so it lists them
	// together with their join interval. The video releases it once its capture driver holds the
	// catalog itself until its renditions register; audio alone releases it once its track
	// registers.
	let (video_gate, audio_gate) = match video {
		Some(_) => (Some(gate), None),
		None => (None, Some(gate)),
	};
	let has_video = video.is_some();
	// Kept to end the content once the devices stop: the encoders finish their own tracks.
	let mut ending = catalog.clone();
	// Each enabled medium publishes its own track onto the shared
	// broadcast + catalog. Both stamp frames on the catalog's
	// advertised clock, so HLS/DASH wall times match the mapping on
	// the wire. In demand mode, video captures only while
	// subscribed and audio retains raw PCM until then.
	// Built on the heap: see `crate::boxed`.
	let mut video_fut = crate::boxed(|| {
		let stop = stop.clone();
		let broadcast = broadcast.clone();
		let catalog = catalog.clone();
		async move {
			match video {
				Some(options) => {
					let (publication, driver) = moq_video::encode::publish_capture(broadcast, catalog, options)?;
					drop(video_gate);
					let run = crate::boxed(|| async move {
						let mut run = crate::boxed(|| driver.run());
						tokio::select! {
							result = &mut run => result,
							() = stop.stopped() => {
								publication.finish();
								run.await
							}
						}
					});
					let result = match grant {
						#[cfg(all(target_os = "linux", feature = "pipewire"))]
						Some(grant) => grant.keep(run).await,
						#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
						Some(never) => match never {},
						None => run.await,
					};
					result.map_err(anyhow::Error::from)
				}
				None => Ok(()),
			}
		}
	});
	let mut audio_fut = crate::boxed(|| async move {
		match audio {
			Some(audio) => publish_audio(broadcast, catalog, audio, audio_gate, stop).await,
			None => Ok(Ok(())),
		}
	});

	// A video failure ends the publish. An audio failure that outlasted its reopens
	// ends only the audio track: the video keeps publishing, and the command reports
	// the audio failure once the video ends.
	let capture = crate::boxed(|| async move {
		tokio::select! {
			result = &mut video_fut => {
				result?;
				audio_fut.await?
			}
			result = &mut audio_fut => {
				let ended = result?;
				if let Err(err) = &ended && has_video {
					tracing::error!(error = %format_args!("{err:#}"), "audio capture ended; video keeps publishing");
				}
				video_fut.await.and(ended)
			}
		}
	});
	// Written beside the encoders, so a capture waiting on its first viewer still reports.
	let result = match report.as_mut() {
		Some(report) => tokio::select! {
			result = capture => result,
			never = report.run() => match never {},
		},
		None => capture.await,
	};
	// A failed capture drops the report and catalog unfinished.
	result?;
	if let Some(mut report) = report {
		report.finish();
	}
	ending.finish()?;
	Ok(())
}

/// Publish the captured audio, reopening the device and its track when the capture fails
/// mid-session, as a USB microphone re-enumerating or a sample-rate change does.
///
/// moq-audio never reopens a failed device, so this loop does. Each reopen publishes a new track,
/// since the failed one is dropped first. Returns once the track closes, or with the last
/// failure once failures outlast [`Reopen::BUDGET`].
///
/// A first open or publication that fails is a setup problem, such as a wrong device id or a
/// denied permission, so it fails the whole publish at once: the outer error. The inner one ends
/// only the audio. `gate`, when given, is released once the first track registers.
#[cfg(feature = "capture")]
async fn publish_audio(
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer,
	(config, encode, on_demand): (moq_audio::capture::Config, moq_audio::encode::Options, bool),
	mut gate: Option<moq_mux::catalog::Reserved>,
	stop: moq_mux::Stop,
) -> anyhow::Result<anyhow::Result<()>> {
	let mut reopen = Reopen::default();
	let mut published = false;
	let result = loop {
		let mut live = None;
		let attempt = async {
			let open = crate::boxed(|| moq_audio::capture::Producer::open(config.clone()));
			let Some(capture) = crate::moq::until_stopped(&stop, open).await else {
				return Ok(());
			};
			let capture = capture?;
			live = Some(kio::clock::Instant::now());
			let mut options = moq_audio::encode::Capture::new(capture.consume());
			options.encode = follow_layout(encode.clone(), options.capture.input());
			options.on_demand = on_demand;
			let (publication, driver) =
				moq_audio::encode::publish_capture(broadcast.clone(), catalog.clone(), options)?;
			published = true;
			drop(gate.take());
			let mut publish = crate::boxed(|| driver.run());
			tokio::select! {
				() = stop.stopped() => {
					publication.finish();
					publish.await
				}
				result = capture.run() => {
					// The capture's failure reaches the driver, which drops its track before the reopen.
					let _ = publish.await;
					result
				}
				result = &mut publish => result,
			}
		};
		let err = match attempt.await {
			Ok(()) => break Ok(()),
			Err(err) => anyhow::Error::from(err),
		};
		if !published {
			return Err(err);
		}
		match reopen.failed(live, kio::clock::Instant::now()) {
			Some(wait) => {
				tracing::warn!(error = %format_args!("{err:#}"), ?wait, "audio capture failed; reopening");
				if crate::moq::until_stopped(&stop, kio::clock::sleep(wait))
					.await
					.is_none()
				{
					break Ok(());
				}
			}
			None => break Err(err.context(format!("audio capture kept failing for {:?}", Reopen::BUDGET))),
		}
	};
	Ok(result)
}

/// Code the channels the opened device delivers, so a mono microphone isn't upmixed to stereo.
#[cfg(any(feature = "capture", test))]
fn follow_layout(
	mut encode: moq_audio::encode::Options,
	input: &moq_audio::encode::Input,
) -> moq_audio::encode::Options {
	encode.config.layout = input.layout;
	encode
}

/// When to reopen a failed audio capture, and when to give up on it.
#[cfg(feature = "capture")]
struct Reopen {
	/// The wait before the next reopen.
	delay: std::time::Duration,
	/// When the current run of failures began, with no healthy capture since.
	failing: Option<kio::clock::Instant>,
}

#[cfg(feature = "capture")]
impl Default for Reopen {
	fn default() -> Self {
		Self {
			delay: Self::MIN,
			failing: None,
		}
	}
}

#[cfg(feature = "capture")]
impl Reopen {
	/// The first wait. It covers a USB device re-enumerating.
	const MIN: std::time::Duration = std::time::Duration::from_millis(500);
	/// The longest wait, so a returning device is picked up within seconds.
	const MAX: std::time::Duration = std::time::Duration::from_secs(4);
	/// A capture that ran this long recovered, so its failure starts a fresh run of retries.
	const HEALTHY: std::time::Duration = std::time::Duration::from_secs(1);
	/// How long failures may persist before the audio track ends.
	const BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

	/// Record a failure at `now` of a capture live since `live` (`None` when it never opened),
	/// returning the wait before the next reopen, or `None` to give up.
	fn failed(&mut self, live: Option<kio::clock::Instant>, now: kio::clock::Instant) -> Option<std::time::Duration> {
		if live.is_some_and(|live| now.saturating_duration_since(live) >= Self::HEALTHY) {
			*self = Self::default();
		}
		let failing = *self.failing.get_or_insert(now);
		if now.saturating_duration_since(failing) >= Self::BUDGET {
			return None;
		}
		let wait = self.delay;
		self.delay = (self.delay * 2).min(Self::MAX);
		Some(wait)
	}
}

/// What a stdin import does around its media: announce, report, and retain the end.
#[derive(Default)]
struct Publication {
	/// Ends the import as if the input ended, skipping the linger.
	stop: moq_mux::Stop,
	/// The route, held while the broadcast is up so its path stays announced.
	control: Option<moq_net::origin::Route>,
	/// The broadcast to keep up after EOF, or `None` when the decoder owns its broadcasts.
	broadcast: Option<moq_net::broadcast::Producer>,
	/// The announcement held until the catalog first goes out.
	pending: Option<Pending>,
	/// `--report`, written beside the read loop, so a stalled input keeps reporting, and ended
	/// with its final counts when the media tracks are.
	report: Option<crate::report::Stats>,
	/// How long the finished broadcasts stay up after EOF.
	linger: std::time::Duration,
	/// What a TS import sets on each identity it republishes.
	sections: Sections,
}

/// The catalog sections a stdin TS import sets again on each identity it republishes.
#[derive(Clone, Default)]
struct Sections {
	/// What `--report` measures, when the import reports.
	report: Option<crate::report::Uplink>,
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	echo: Option<hang::catalog::Echo>,
}

impl Sections {
	/// Set these sections on the identity `republish` just opened, before it declares a track so
	/// they ride its first catalog, returning its report.
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	fn apply(&self, republish: &ts::Republish) -> anyhow::Result<Option<crate::report::Stats>> {
		if let Some(echo) = &self.echo {
			republish
				.catalog()
				.clone()
				.mutate(|catalog| catalog.echo = Some(echo.clone()), None)?;
		}
		self.report
			.as_ref()
			.map(|uplink| report(republish, uplink.clone()))
			.transpose()
	}
}

/// A `--report` track on the current identity of `republish`.
fn report(republish: &ts::Republish, uplink: crate::report::Uplink) -> anyhow::Result<crate::report::Stats> {
	crate::report::Stats::new(&mut republish.broadcast().clone(), republish.catalog(), uplink)
}

/// One publisher identity of a stdin import: the decoder filling its broadcast, and what
/// announces and reports it.
struct Identity {
	decoder: PublishDecoder,
	catalog: PublishCatalog,
	control: Option<moq_net::origin::Route>,
	broadcast: Option<moq_net::broadcast::Producer>,
	pending: Option<Pending>,
	report: Option<crate::report::Stats>,
}

/// The input read so far, and the import's counters logged as they move.
struct Reader<R> {
	started: bool,
	/// Fails the import when its opening bytes are another format.
	sniffer: sniff::Sniffer,
	input: R,
	buffer: bytes::BytesMut,
	// Counters reported so far, so only the change is logged. A live feed is
	// diagnosed by the rate at which these climb, and stdin may never end, so
	// they have to surface as they accumulate rather than at exit.
	log: ts::stats::Log,
	sampled: kio::clock::Instant,
}

/// Decode `input` into the broadcast until EOF.
///
/// At EOF the media tracks finish, then the catalog does, while it still lists them: the
/// renditions retire from the catalog as the decoder drops, which a subscriber would read
/// as removed tracks, and a catalog dropped unfinished reads as a publisher that vanished.
/// The finished broadcasts then stay servable for the linger, so a subscriber that saw the
/// final catalog only at EOF can still request them.
///
/// A change of source ([`ts::Republished`]) ends a TS import's identity there, and the rest of the
/// input publishes a new identity on the same path.
async fn decode(
	decoder: PublishDecoder,
	catalog: PublishCatalog,
	input: impl tokio::io::AsyncRead + Unpin,
	publication: Publication,
) -> anyhow::Result<()> {
	let Publication {
		stop,
		control,
		broadcast,
		pending,
		report,
		linger,
		sections,
	} = publication;
	let sniffer = sniff::Sniffer::new(&decoder);
	let mut identity = Identity {
		decoder,
		catalog,
		control,
		broadcast,
		pending,
		report,
	};
	let mut reader = Reader {
		started: false,
		sniffer,
		input,
		// An empty BytesMut grows to only 64 bytes and clearing it keeps that capacity.
		// Stdin dispatches every read to a blocking thread, so those tiny reads can
		// backpressure a live feed. Reserve a full IO chunk; read_buf still returns
		// whatever is available without waiting to fill it.
		buffer: bytes::BytesMut::with_capacity(64 * 1024),
		log: ts::stats::Log::default(),
		sampled: kio::clock::now(),
	};

	let result = loop {
		let read = tokio::select! {
			biased;
			() = stop.stopped() => {
				// Before the first byte there is no media to flush. An empty EOF would
				// instead ask the decoder to validate a stream that never started.
				if !reader.started {
					return Ok(());
				}
				break Ok(());
			}
			read = identity.read(&mut reader) => read,
		};
		let republished = match read {
			Ok(Some(republished)) => republished,
			Ok(None) => break Ok(()),
			Err(err) => break Err(err),
		};
		if let Err(err) = identity.republished(&sections, republished, &mut reader.log) {
			break Err(err);
		}
	};
	let ended = identity.end(result, &mut reader.log, linger, stop).await;
	ended.map_err(|err| reader.sniffer.explain(err))
}

impl Identity {
	/// Read and decode until EOF, returning `None`, or until a change of source ends the
	/// identity.
	async fn read<R: tokio::io::AsyncRead + Unpin>(
		&mut self,
		reader: &mut Reader<R>,
	) -> anyhow::Result<Option<ts::Republished>> {
		let decoder = &mut self.decoder;
		let pending = &mut self.pending;
		let report = &mut self.report;
		let sections = report.as_ref().map(crate::report::Stats::sections);
		// Run the read/decode loop so an error surfaces to the caller rather than
		// dropping the decoder (and its tracks) with a bare Error::Dropped.
		let read = async {
			loop {
				reader.buffer.clear();
				let n = tokio::io::AsyncReadExt::read_buf(&mut reader.input, &mut reader.buffer).await?;
				if n == 0 {
					return Ok(None); // EOF
				}
				reader.started = true;
				reader.sniffer.push(&reader.buffer)?;
				if let Some(republished) = feed(decoder, pending, &reader.buffer)? {
					return Ok(Some(republished));
				}

				if reader.sampled.elapsed() >= ts::stats::Log::INTERVAL {
					reader.sampled = kio::clock::now();
					if let Some(stats) = decoder.stats() {
						if let Some(sections) = &sections {
							sections.set(|report| report.mpegts = Some(stats.clone()));
						}
						reader.log.sample(stats);
					}
				}
			}
		};
		match report.as_mut() {
			Some(report) => tokio::select! {
				result = read => result,
				never = report.run() => match never {},
			},
			None => read.await,
		}
	}

	/// The source changed, and the importer republished: end this identity's report, and set the
	/// sections on the new identity before it reads the rest of the input.
	fn republished(
		&mut self,
		sections: &Sections,
		republished: ts::Republished,
		log: &mut ts::stats::Log,
	) -> anyhow::Result<()> {
		let mut republished = republished;
		loop {
			let PublishDecoder::Ts(republish) = &self.decoder else {
				unreachable!("only a TS import republishes");
			};
			tracing::warn!(step = %republished.step, identity = %republish.identity(), "the source changed; republishing");
			report_mpegts(&self.report, &republished.stats);
			log.finish(&republished.stats);
			if let Some(report) = &mut self.report {
				report.finish();
			}
			self.report = sections.apply(republish)?;
			*log = ts::stats::Log::default();
			match feed(&mut self.decoder, &mut self.pending, &[])? {
				Some(next) => republished = next,
				None => return Ok(()),
			}
		}
	}

	/// Finish on a clean EOF and serve the finished broadcasts for the linger, or drop every track
	/// unfinished on a failure.
	async fn end(
		self,
		result: anyhow::Result<()>,
		log: &mut ts::stats::Log,
		linger: std::time::Duration,
		stop: moq_mux::Stop,
	) -> anyhow::Result<()> {
		let Self {
			decoder,
			mut catalog,
			control,
			broadcast,
			mut pending,
			mut report,
		} = self;
		// Flush on a clean EOF; on any error (read, decode, or the flush itself) return, which
		// drops the media tracks, then the catalog and report, unfinished.
		let finished = match result {
			Ok(()) => {
				if stop.is_stopped() && !decoder.has_tracks(&catalog) {
					return Ok(());
				}
				// A stopped fMP4 stream may end in the middle of a fragment. Discard only that
				// incomplete fragment so the complete media and catalog tracks can still finish.
				if stop.is_stopped() {
					decoder.finish_partial()
				} else {
					decoder.finish()
				}
			}
			Err(err) => {
				if let Some(stats) = decoder.stats() {
					report_mpegts(&report, &stats);
					log.finish(&stats);
				}
				drop(decoder);
				return Err(err);
			}
		};
		let decoder = finished?;
		// The drain at end of input can publish a frame nothing vouched for, so the
		// final snapshot is only complete after `finish`.
		if let Some(stats) = decoder.stats() {
			report_mpegts(&report, &stats);
			log.finish(&stats);
		}
		// The drain can release the first catalog. Without one the input declared no track, and
		// announcing would only advertise an empty broadcast.
		if let Some(announce) = &mut pending
			&& !stop.is_stopped()
		{
			let declared = announce.announce().and_then(|declared| {
				anyhow::ensure!(declared, "input ended before it declared a track");
				Ok(())
			});
			if let Err(err) = declared {
				drop(decoder);
				return Err(err);
			}
		}
		drop(pending);

		// Finished before the broadcast is, so it lingers with the media.
		if let Some(report) = &mut report {
			report.finish();
		}
		catalog.finish()?;
		let mut broadcasts = decoder.broadcasts();
		broadcasts.extend(broadcast);
		// The other tracks finished, so they still linger; the failed ones fail the import after.
		let failed = decoder.failed().to_vec();
		if !broadcasts.is_empty() {
			tracing::info!(?linger, "input ended; serving the finished broadcast");
			// The decoder and catalog hold the finished tracks, so they go only once it closes.
			let tail = moq_mux::Linger::new(broadcasts, (decoder, catalog, report, control), linger);
			crate::moq::until_stopped(&stop, tail.wait()).await;
		}
		anyhow::ensure!(failed.is_empty(), "tracks failed: {}", failed.join(", "));
		Ok(())
	}
}

/// Set the report's `mpegts` section, when the import reports.
fn report_mpegts(report: &Option<crate::report::Stats>, snapshot: &ts::stats::Snapshot) {
	if let Some(report) = report {
		report.sections().set(|report| report.mpegts = Some(snapshot.clone()));
	}
}

/// Decode `chunk` into `decoder`, announcing `pending` once its catalog goes out, or return the
/// change of source that ended the identity.
fn feed(
	decoder: &mut PublishDecoder,
	pending: &mut Option<Pending>,
	chunk: &[u8],
) -> anyhow::Result<Option<ts::Republished>> {
	if let Some(republished) = decoder.decode_chunk(chunk)? {
		return Ok(Some(republished));
	}
	if let Some(announce) = pending
		&& announce.announce()?
	{
		*pending = None;
	}
	Ok(None)
}

#[cfg(feature = "capture")]
impl CaptureArgs {
	pub(crate) fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = moq_tokio::cli::Deprecated::default();
		if self.no_video {
			found.flag("--no-video", None, "--video off");
		}
		if self.no_audio {
			found.flag("--no-audio", None, "--audio off");
		}
		found
	}

	/// Refuse disabled sources and an invocation with nothing to capture before publishing.
	pub(crate) fn validate(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.video != Mode::Off || self.audio != Mode::Off,
			"--video off and --audio off leave nothing to capture"
		);
		anyhow::ensure!(
			self.video != Mode::Off || !self.video_device_named(),
			"--video off conflicts with --camera, --display, --window, and --app"
		);
		anyhow::ensure!(
			self.audio != Mode::Off || !self.audio_device_named(),
			"--audio off conflicts with --microphone, --system-audio, and --app-audio"
		);
		Ok(())
	}

	/// Whether a flag names a video device.
	fn video_device_named(&self) -> bool {
		self.camera.is_some() || self.display.is_some() || self.window.is_some() || self.app.is_some()
	}

	/// Whether a flag names an audio device.
	fn audio_device_named(&self) -> bool {
		self.microphone.is_some() || self.system_audio || self.app_audio.is_some()
	}

	/// The video source named by the flags, defaulting to the default camera.
	/// The `video-source` arg group makes these mutually exclusive, so the order
	/// here only decides the default.
	fn video_source(&self) -> anyhow::Result<moq_video::capture::Source> {
		use moq_video::capture::Source;

		#[cfg(all(target_os = "linux", feature = "pipewire"))]
		if let Some(kind) = self.portal() {
			return Ok(Source::Portal(moq_video::capture::portal::Selection::new(kind)));
		}

		Ok(if let Some(id) = &self.window {
			match id {
				Some(id) => Source::Window(id.clone()),
				None => anyhow::bail!(
					"bare --window requires Linux with the pipewire feature; use --window <ID> from `moq devices`"
				),
			}
		} else if let Some(id) = &self.app {
			Source::App(id.clone())
		} else if let Some(id) = &self.display {
			match id {
				Some(id) => Source::Display(moq_video::capture::DisplaySelection::new(id.clone())),
				None => Source::Display(moq_video::capture::DisplaySelection::default()),
			}
		} else {
			Source::Camera(self.camera.clone().flatten())
		})
	}

	/// The kind of source the system portal picks for these flags: bare
	/// `--window`, or bare `--display` on Wayland, which has no main display to
	/// name.
	#[cfg(all(feature = "capture", target_os = "linux", feature = "pipewire"))]
	fn portal(&self) -> Option<moq_video::capture::portal::Kind> {
		use moq_video::capture::portal::Kind;

		match (&self.window, &self.display) {
			(Some(None), _) => Some(Kind::Window),
			(None, Some(None)) if std::env::var_os("WAYLAND_DISPLAY").is_some() => Some(Kind::Screen),
			_ => None,
		}
	}

	#[cfg(feature = "capture")]
	fn video_config(&self) -> anyhow::Result<moq_video::capture::Config> {
		let mut config = moq_video::capture::Config::default();
		config.source = self.video_source()?;
		config.width = self.width;
		config.height = self.height;
		config.framerate = self
			.fps
			.map(|fps| moq_video::FrameRate::new(fps, 1))
			.transpose()
			.map_err(anyhow::Error::from)?;
		config.cursor = match self.no_cursor {
			true => moq_video::capture::Cursor::Hidden,
			false => moq_video::capture::Cursor::Drawn,
		};
		Ok(config)
	}

	fn video_capture(&self, bandwidth: moq_net::bandwidth::Allocator) -> anyhow::Result<moq_video::encode::Capture> {
		let mut options = moq_video::encode::Capture::default();
		options.capture = self.video_config()?;
		options.bitrate = self.encode.bitrate.map(moq_net::bandwidth::Rate::from_bps);
		options.codec = self.encode.codec.into();
		options.backend = self.encode.backend();
		options.bandwidth = bandwidth;
		options.on_demand = self.video == Mode::Demand;
		options.device = crate::device(&self.encode.vaapi_device, &self.encode.v4l2_encoder);
		options.renditions = self.encode.renditions.clone();
		options.thumbnail = !self.no_thumbnail;
		Ok(options)
	}

	#[cfg(feature = "capture")]
	/// The audio source named by the flags, defaulting to the default
	/// microphone. The `audio-source` arg group makes these mutually exclusive.
	fn audio_source(&self) -> moq_audio::capture::Source {
		use moq_audio::capture::Source;

		if self.system_audio {
			Source::System
		} else if let Some(id) = &self.app_audio {
			Source::App(id.clone())
		} else {
			Source::Microphone(self.microphone.clone().flatten())
		}
	}

	#[cfg(feature = "capture")]
	fn audio_config(&self) -> moq_audio::capture::Config {
		let mut config = moq_audio::capture::Config::default();
		config.source = self.audio_source();
		config
	}

	#[cfg(feature = "capture")]
	/// The audio encode settings. `track` is left unset so the name derives
	/// from the codec, the way the video side names its track; consumers find
	/// it through the catalog either way. The source sets the kind, as
	/// `@moq/publish`'s microphone and screen sources do.
	fn audio_encode(&self, bandwidth: moq_net::bandwidth::Allocator) -> moq_audio::encode::Options {
		use moq_audio::{capture::Source, encode::Kind};

		let mut options = moq_audio::encode::Options::default();
		options.config.kind = Some(match self.audio_source() {
			Source::Microphone(_) => Kind::Voice,
			_ => Kind::Music,
		});
		options.config.bitrate = self
			.encode
			.audio_bitrate
			.map(|bps| moq_net::bandwidth::Rate::from_bps(bps.into()));
		options.bandwidth = bandwidth;
		options
	}

	#[cfg(feature = "capture")]
	/// The audio counterpart to [`video_capture`](Self::video_capture).
	fn audio_capture(
		&self,
		bandwidth: moq_net::bandwidth::Allocator,
	) -> (moq_audio::capture::Config, moq_audio::encode::Options, bool) {
		(
			self.audio_config(),
			self.audio_encode(bandwidth),
			self.audio == Mode::Demand,
		)
	}
}

#[cfg(test)]
pub(crate) mod tests {
	/// The AV1 init and first fragment, before a final moof without media.
	pub(crate) const AV1: &[u8] = include_bytes!("../../moq-mux/src/container/fmp4/test_data/av1.mp4")
		.split_at(1160)
		.0;

	use std::time::Duration;

	use bytes::BytesMut;
	use moq_mux::catalog::hang::{Catalog, Wire};
	use moq_mux::catalog::{CatalogFormat, Stream as _};
	use moq_mux::container::ts::{self as tscat, Export, Import};
	use moq_mux::container::{Consumer, Frame, Producer};
	use moq_net::Timestamp;

	use super::*;

	/// The device's own channel count is what gets coded and advertised, keeping the other settings.
	#[tokio::test(start_paused = true)]
	async fn the_capture_layout_reaches_the_catalog() {
		use moq_audio::encode::{Input, Kind, Options, Producer};

		let mut encode = Options::default();
		encode.config.kind = Some(Kind::Voice);
		encode.config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(40_000));
		for channels in [1, 2] {
			let input = Input::new(48_000, moq_audio::Layout::from_channels(channels).unwrap());
			let options = follow_layout(encode.clone(), &input);
			assert_eq!(options.config.kind, encode.config.kind);
			assert_eq!(options.config.bitrate, encode.config.bitrate);

			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let _producer = Producer::new(&broadcast, catalog.clone(), input, &options).unwrap();

			let renditions = catalog.snapshot().audio.renditions;
			let coded: Vec<_> = renditions.values().map(|config| config.channel_count).collect();
			assert_eq!(coded, [channels]);
		}
	}

	/// Each wait in a run of reopens that never open, from the first failure until giving up.
	#[cfg(feature = "capture")]
	fn reopen_waits(reopen: &mut Reopen, mut now: kio::clock::Instant) -> Vec<Duration> {
		let mut waits = Vec::new();
		while let Some(wait) = reopen.failed(None, now) {
			waits.push(wait);
			now = now.saturating_add(wait);
		}
		waits
	}

	#[cfg(feature = "capture")]
	#[test]
	fn a_failing_audio_capture_backs_off_then_gives_up() {
		let ms = Duration::from_millis;
		let waits = reopen_waits(&mut Reopen::default(), kio::clock::Instant::ZERO);
		assert_eq!(waits, [ms(500), ms(1000), ms(2000), ms(4000), ms(4000)]);
		assert!(waits.iter().sum::<Duration>() >= Reopen::BUDGET);
	}

	#[cfg(feature = "capture")]
	#[test]
	fn a_healthy_audio_capture_restarts_its_reopens() {
		let start = kio::clock::Instant::ZERO;
		let mut reopen = Reopen::default();
		reopen_waits(&mut reopen, start);

		// A capture that ran past healthy recovered, however long the failures before it.
		let live = start.saturating_add(Duration::from_secs(60));
		let failed = live.saturating_add(Reopen::HEALTHY);
		assert_eq!(reopen.failed(Some(live), failed), Some(Reopen::MIN));
		assert_eq!(
			reopen.failed(None, failed.saturating_add(Reopen::MIN)),
			Some(Reopen::MIN * 2)
		);
	}

	#[cfg(feature = "capture")]
	#[test]
	fn a_flapping_audio_capture_still_gives_up() {
		// Opens that fail sooner than healthy are no recovery, so the budget still runs out.
		let mut reopen = Reopen::default();
		let mut now = kio::clock::Instant::ZERO;
		let mut attempts = 0;
		while let Some(wait) = reopen.failed(Some(now), now.saturating_add(Reopen::HEALTHY / 2)) {
			now = now.saturating_add(Reopen::HEALTHY / 2 + wait);
			attempts += 1;
			assert!(attempts < 100, "a flapping capture never gave up");
		}
		assert_eq!(attempts, 5);
	}

	#[cfg(feature = "capture")]
	fn capture_args(flags: &[&str]) -> CaptureArgs {
		let mut argv = vec!["moq", "--connect", "http://localhost", "import", "capture"];
		argv.extend_from_slice(flags);
		let cli = crate::args::Invocation::try_parse_from(argv).unwrap();
		let crate::args::Command::Import(import) = cli.stages.into_iter().next().unwrap() else {
			panic!("expected import");
		};
		let crate::args::ImportSource::Capture(args) = import.source else {
			panic!("expected capture");
		};
		args
	}

	pub(super) fn raw_args(flags: &[&str]) -> RawArgs {
		let mut argv = vec!["moq", "--connect", "http://localhost", "import", "raw"];
		argv.extend_from_slice(flags);
		let cli = crate::args::Invocation::try_parse_from(argv).unwrap();
		let crate::args::Command::Import(import) = cli.stages.into_iter().next().unwrap() else {
			panic!("expected import");
		};
		let crate::args::ImportSource::Raw(args) = import.source else {
			panic!("expected raw");
		};
		args
	}

	#[test]
	fn raw_requires_a_file_and_rejects_linger_with_loop() {
		assert!(raw_args(&[]).validate().is_err());
		raw_args(&["--video-file", "in.y4m"]).validate().unwrap();
		raw_args(&["--audio-file", "in.wav"]).validate().unwrap();
		raw_args(&["--video-file", "in.y4m", "--audio-file", "in.wav"])
			.validate()
			.unwrap();
		assert!(
			crate::args::Invocation::try_parse_from([
				"moq",
				"import",
				"--linger",
				"5s",
				"raw",
				"--video-file",
				"in.y4m",
				"--loop",
			])
			.unwrap()
			.validate()
			.is_err()
		);
		crate::args::Invocation::try_parse_from(["moq", "import", "--linger", "5s", "raw", "--video-file", "in.y4m"])
			.unwrap()
			.validate()
			.unwrap();
	}

	#[cfg(feature = "capture")]
	#[test]
	fn capture_window_picker_accepts_following_flags() {
		let args = capture_args(&["--window", "--audio", "off"]);
		assert_eq!(args.audio, Mode::Off);
		assert_eq!(args.window, Some(None));
		assert_eq!(capture_args(&["--window"]).window, Some(None));
	}

	#[cfg(feature = "capture")]
	#[test]
	fn capture_modes_are_independent() {
		use moq_net::bandwidth::Allocator;

		let args = capture_args(&[]);
		assert!(!args.video_capture(Allocator::unlimited()).unwrap().on_demand);
		assert!(args.video_capture(Allocator::unlimited()).unwrap().thumbnail);
		assert!(
			!capture_args(&["--no-thumbnail"])
				.video_capture(Allocator::unlimited())
				.unwrap()
				.thumbnail
		);
		assert!(args.audio_capture(Allocator::unlimited()).2);

		for (video, audio) in [("on", "on"), ("on", "demand"), ("demand", "on"), ("demand", "demand")] {
			let args = capture_args(&["--video", video, "--audio", audio]);
			args.validate().unwrap();
			assert_eq!(
				args.video_capture(Allocator::unlimited()).unwrap().on_demand,
				video == "demand"
			);
			assert_eq!(args.audio_capture(Allocator::unlimited()).2, audio == "demand");
		}
	}

	/// `--rendition` repeats, each `NAME=SCALE` reaching the video capture, and a malformed one
	/// fails parsing.
	#[cfg(feature = "capture")]
	#[test]
	fn renditions_reach_the_video_capture() {
		use moq_net::bandwidth::Allocator;

		let args = capture_args(&["--rendition", "sd=0.25", "--rendition", "ld=0.1"]);
		let renditions = args.video_capture(Allocator::unlimited()).unwrap().renditions;
		let parsed: Vec<_> = renditions.iter().map(|r| (r.name(), r.scale())).collect();
		assert_eq!(parsed, [("sd", 0.25), ("ld", 0.1)]);
		assert!(capture_args(&[]).encode.renditions.is_empty());

		for bad in ["sd", "sd=1", "a/b=0.5"] {
			let argv = [
				"moq",
				"--connect",
				"http://localhost",
				"import",
				"capture",
				"--rendition",
				bad,
			];
			assert!(crate::args::Invocation::try_parse_from(argv).is_err(), "{bad}");
		}
	}

	#[cfg(feature = "capture")]
	#[test]
	fn the_audio_source_sets_its_kind() {
		use moq_audio::encode::Kind;
		use moq_net::bandwidth::Allocator;

		for (flags, kind) in [
			(&[][..], Kind::Voice),
			(&["--microphone"][..], Kind::Voice),
			(&["--system-audio"][..], Kind::Music),
			(&["--app-audio", "1234"][..], Kind::Music),
		] {
			let options = capture_args(flags).audio_capture(Allocator::unlimited()).1;
			assert_eq!(options.config.kind, Some(kind), "{flags:?}");
		}
	}

	#[cfg(feature = "capture")]
	#[test]
	fn capture_off_refuses_selected_sources_and_empty_publications() {
		for medium in ["--video", "--audio"] {
			capture_args(&[medium, "off"]).validate().unwrap();
		}
		for flags in [
			["--video", "off", "--audio", "off"].as_slice(),
			&["--video", "off", "--camera"],
			&["--display", "--video", "off"],
			&["--window", "123", "--video", "off"],
			&["--video", "off", "--app", "app"],
			&["--audio", "off", "--microphone"],
			&["--system-audio", "--audio", "off"],
			&["--app-audio", "1234", "--audio", "off"],
		] {
			let argv = [vec!["moq", "import", "capture"], flags.to_vec()].concat();
			assert!(
				crate::args::Invocation::try_parse_from(argv)
					.unwrap()
					.validate()
					.is_err(),
				"{flags:?}"
			);
		}
	}

	#[cfg(feature = "capture")]
	#[test]
	fn capture_window_id_preserves_native_selection() {
		for id in ["39193", "x11:0x400001"] {
			let config = capture_args(&["--window", id, "--audio", "off"])
				.video_config()
				.unwrap();
			assert!(matches!(config.source, moq_video::capture::Source::Window(value) if value == id));
		}
	}

	#[cfg(feature = "capture")]
	#[test]
	fn capture_window_picker_conflicts_with_other_sources() {
		for flag in ["--camera", "--display", "--app"] {
			assert!(
				crate::args::Invocation::try_parse_from(["moq", "import", "capture", "--window", flag, "other",])
					.is_err()
			);
		}
	}

	#[cfg(all(feature = "capture", target_os = "linux", feature = "pipewire"))]
	#[test]
	fn capture_window_picker_uses_portal() {
		let config = capture_args(&["--window", "--audio", "off"]).video_config().unwrap();
		assert!(matches!(config.source, moq_video::capture::Source::Portal(_)));
	}

	#[cfg(all(feature = "capture", not(all(target_os = "linux", feature = "pipewire"))))]
	#[test]
	fn capture_window_picker_refuses_unsupported_builds() {
		let error = capture_args(&["--window", "--audio", "off"])
			.video_config()
			.unwrap_err();
		assert!(
			error
				.to_string()
				.contains("bare --window requires Linux with the pipewire feature")
		);
	}

	/// Real H.264 + AAC TS, reused to give the manufactured input a video clock
	/// (section-framed verbatim export requires one) and decodable media tracks.
	const BBB: &[u8] = include_bytes!("../../moq-mux/src/container/ts/test_data/bbb.ts");

	/// A libklvanc public-sample SCTE-35 splice_info_section (table_id 0xFC), carried
	/// on a section-framed PID. Same bytes the moq-mux export round-trip test uses.
	const CUE: &[u8] = &[
		0xfc, 0x30, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xf0, 0x0a, 0x05, 0x00, 0x00, 0x2b, 0xb4,
		0x7f, 0xdf, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0xad, 0x25, 0xe8, 0x39,
	];

	/// A whole PES of an undecoded stream (private_stream_1, no PTS), carried on its own PID.
	const PES: &[u8] = &[
		0x00, 0x00, 0x01, 0xBD, 0x00, 0x09, 0x84, 0x00, 0x00, 0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02,
	];

	const SECTION_PID: u16 = 0x102;
	const PES_PID: u16 = 0x104;

	async fn open_export(
		source: moq_mux::Source,
		format: CatalogFormat,
		delay: Duration,
	) -> moq_mux::Result<Export<moq_mux::catalog::Consumer<tscat::Ext>>> {
		let catalog = source.catalog::<tscat::Ext>(format).await?;
		Ok(Export::new(source, catalog, delay))
	}

	/// Drain an exporter, concatenating every frame's payload until output stops. The
	/// producers stay alive (retained tracks), so the stream never hard-ends; pull until a
	/// `next()` blocks, surfaced here as a timeout once the buffered frames are gone.
	async fn drain(mut exporter: Export<moq_mux::catalog::Consumer<tscat::Ext>>) -> Vec<u8> {
		let mut out = Vec::new();
		// Past the export's release delay and the send-ahead window behind it, so the first
		// frame goes out before it ends.
		let wait = RECORDING_MAX_AGE * 3 + Duration::from_secs(1);
		while let Ok(res) = kio::clock::timeout(wait, exporter.next()).await {
			match res.expect("exporter error") {
				Some(frame) => out.extend_from_slice(&frame.payload),
				None => break,
			}
		}
		out
	}

	/// Manufacture a TS feed carrying real video/audio plus one section-framed
	/// verbatim stream (SCTE-35) and one whole-PES stream, by importing
	/// `bbb.ts` into a broadcast that also holds the two ancillary tracks and
	/// re-exporting with the `mpegts` catalog extension.
	/// Let the origin's driver run the fronts that requests and announcements
	/// started: they serve asynchronously, shortly after the call returns.
	async fn settle() {
		for _ in 0..10 {
			tokio::task::yield_now().await;
		}
	}

	async fn manufacture_input() -> Vec<u8> {
		// Create the broadcast on a throwaway origin so the exporter can resolve it by path.
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("cli", moq_net::origin::RouteOptions::default()).unwrap();
		settle().await;
		let config = moq_mux::catalog::Config::default().with_catalog(Catalog::<tscat::Ext>::default());
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), config).unwrap();
		// Reserve before the hand-written tracks below, so their catalog edits are withheld and
		// the import still places the clock, keeping bbb's PTS those tracks are stamped against.
		let reserved = catalog.reserve();

		// Section-framed verbatim stream (SCTE-35, stream_type 0x86).
		let section = broadcast
			.broadcast()
			.unique_track(".scte35", hang::container::track_info(hang::catalog::PRIORITY.text));
		let mut section_track = tscat::Track::new(SECTION_PID);
		section_track.verbatim = Some(tscat::Verbatim::new(0x86, tscat::Framing::Section));
		catalog
			.modify(None)
			.unwrap()
			.ext
			.mpegts
			.tracks
			.insert(section.name().to_string(), section_track);
		let mut section_producer = Producer::new(section, Wire::legacy(moq_mux::container::Kind::Data));
		// The export joins each media track at its newest group, bbb's last at about
		// 1.446 s; stamp the ancillary streams just after it so they clear the keyframe
		// alignment (anything before the first keyframe is dropped on tune-in).
		section_producer
			.write(
				Frame::new(Timestamp::from_millis(1450).unwrap(), bytes::Bytes::from_static(CUE)).with_keyframe(true),
			)
			.unwrap();
		section_producer.cut(None).unwrap();
		let _finished = section_producer.finish().unwrap();

		// Whole-PES stream (undecoded private data, stream_type 0x06).
		let pes = broadcast
			.broadcast()
			.unique_track(".data", hang::container::track_info(hang::catalog::PRIORITY.text));
		let mut pes_track = tscat::Track::new(PES_PID);
		pes_track.pes_packet = Some(tscat::PesPacket::new(0x06));
		catalog
			.modify(None)
			.unwrap()
			.ext
			.mpegts
			.tracks
			.insert(pes.name().to_string(), pes_track);
		let mut pes_producer = Producer::new(pes, Wire::legacy(moq_mux::container::Kind::Data));
		pes_producer
			.write(
				Frame::new(Timestamp::from_millis(1450).unwrap(), bytes::Bytes::from_static(PES)).with_keyframe(true),
			)
			.unwrap();
		pes_producer.cut(None).unwrap();
		let _finished = pes_producer.finish().unwrap();

		// Add the real video/audio (moves `broadcast` into the importer).
		let mut import = Import::new(broadcast.broadcast().clone(), reserved);
		import.decode_at(&BytesMut::from(BBB), None).unwrap();
		let _finished = import.finish().unwrap();

		// `catalog`, the producers, and `import` stay alive: the exporter subscribes to
		// the retained tracks.
		drain(
			open_export(resolved(&origin, "cli").await, CatalogFormat::Hang, RECORDING_MAX_AGE)
				.await
				.unwrap(),
		)
		.await
	}

	/// A stdin TS import of `demo` on an origin of its own, and a reader of its first identity's
	/// broadcast.
	fn ts_stdin() -> (Publish, moq_net::broadcast::Consumer) {
		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		if tokio::runtime::Handle::try_current().is_ok() {
			tokio::spawn(moq_net::clock::run(driver));
		} else {
			// Nothing polls the driver in a sync test, and dropping it would tear the origin down.
			std::mem::forget(driver);
		}
		let publish = Publish::stdin(
			&origin,
			"demo",
			moq_net::Identity::random(),
			&PublishFormat::Ts { program: None },
			Default::default(),
		)
		.unwrap();
		let Source::Stream {
			decoder: PublishDecoder::Ts(republish),
			..
		} = &publish.source
		else {
			panic!("a TS import");
		};
		let consumer = republish.broadcast().consume();
		(publish, consumer)
	}

	/// A source for the broadcast at `path`, resolved through `origin`.
	async fn resolved(origin: &moq_net::origin::Producer, path: &str) -> moq_mux::Source {
		let consumer = origin.consume();
		let broadcast = consumer.request(path, None).await.unwrap();
		moq_mux::Source::new(consumer, broadcast)
	}

	/// The export's delay, long enough to reach the ancillary tracks: these tests publish a
	/// whole feed before exporting it, and the media tracks start at their newest group.
	const RECORDING_MAX_AGE: std::time::Duration = Duration::from_secs(30);
	/// Full CLI round-trip over the hang catalog.
	#[tokio::test(start_paused = true)]
	async fn ts_verbatim_streams_round_trip_through_cli() {
		ts_verbatim_round_trip(CatalogFormat::Hang).await;
	}

	/// The same round-trip over the MSF catalog: the `mpegts` section rides the MSF
	/// track's root, so the export rebuilds the multiplex from either catalog.
	#[tokio::test(start_paused = true)]
	async fn ts_verbatim_streams_round_trip_through_msf() {
		ts_verbatim_round_trip(CatalogFormat::Msf).await;
	}

	/// Full CLI round-trip: a TS feed with undecoded streams goes through `Publish`
	/// (which selects the `mpegts` catalog) and the subscribe-side catalog stream,
	/// and the SCTE-35 section and the whole PES survive with their PIDs and every byte.
	async fn ts_verbatim_round_trip(format: CatalogFormat) {
		// Paused time auto-advances when the exporter parks, so the `drain` timeouts
		// fire instantly instead of waiting on the wall clock.
		let input = manufacture_input().await;

		// Publish side: a TS import uses the `mpegts` catalog, so the verbatim streams land in
		// the broadcast instead of being dropped by the media-only path. The broadcast is created
		// on a throwaway origin so the exporter can resolve it by path, announced once its
		// catalog goes out.
		let origin = moq_tokio::origin::spawn();
		let publish = Publish::stdin(
			&origin,
			"cli",
			moq_net::Identity::random(),
			&PublishFormat::Ts { program: None },
			Default::default(),
		)
		.unwrap();
		let Source::Stream { mut decoder, .. } = publish.source else {
			panic!("expected a stream source");
		};
		decoder.decode_chunk(&input).unwrap();
		let _decoder = decoder.finish().unwrap();

		// Subscribe side: the same catalog stream `run_ts` selects, re-emitting the
		// ancillary streams verbatim.
		let output = drain(
			open_export(resolved(&origin, "cli").await, format, RECORDING_MAX_AGE)
				.await
				.unwrap(),
		)
		.await;

		// Re-import the round-tripped TS and inspect the recovered `mpegts` section.
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let config = moq_mux::catalog::Config::default().with_catalog(Catalog::<tscat::Ext>::default());
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
		let mut import = Import::new(broadcast, catalog.reserve());
		import.decode_at(&BytesMut::from(&output[..]), None).unwrap();
		let _finished = import.finish().unwrap();
		let snapshot = catalog.snapshot();

		let (section_name, section) = snapshot
			.ext
			.mpegts
			.tracks
			.iter()
			.find(|(_, t)| t.verbatim.as_ref().is_some_and(|v| v.stream_type == 0x86))
			.expect("SCTE-35 section survived the round-trip");
		assert_eq!(section.pid, SECTION_PID, "section PID preserved");
		assert_eq!(
			section.verbatim.as_ref().unwrap().framing,
			tscat::Framing::Section,
			"section framing preserved"
		);
		let section_name = section_name.clone();

		let (pes_name, pes) = snapshot
			.ext
			.mpegts
			.tracks
			.iter()
			.find(|(_, t)| t.pes_packet.as_ref().is_some_and(|p| p.stream_type == 0x06))
			.expect("the PES track survived the round-trip");
		assert_eq!(pes.pid, PES_PID, "PES PID preserved");
		let pes_name = pes_name.clone();

		assert_eq!(
			read_frame(&consumer, &section_name).await,
			CUE,
			"SCTE-35 section round-trips byte-for-byte"
		);
		assert_eq!(
			read_frame(&consumer, &pes_name).await,
			PES,
			"the PES round-trips byte-for-byte"
		);
	}

	/// `moq import ts --passthrough` publishes no renditions, only the `mpegts` section naming one
	/// track, and that track reads back as the input from its first group on.
	#[tokio::test(start_paused = true)]
	async fn ts_passthrough_publishes_the_multiplex_on_one_track() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let publish = Publish::new(
			broadcast,
			&PublishFormat::TsPassthrough { pcr_pid: None },
			Default::default(),
		)
		.unwrap();
		let Source::Stream { mut decoder, .. } = publish.source else {
			panic!("expected a stream source");
		};
		for chunk in KYRION.chunks(64 * 1024) {
			decoder.decode_chunk(chunk).unwrap();
		}
		let _decoder = decoder.finish().unwrap();

		let catalog = hang::catalog::Catalog::<ts::Ext>::subscribe(&consumer)
			.await
			.unwrap()
			.next()
			.await
			.unwrap()
			.expect("a catalog")
			.value;
		assert!(catalog.video.renditions.is_empty() && catalog.audio.renditions.is_empty());
		let passthrough = catalog.ext.mpegts.passthrough.expect("the passthrough track");
		assert!(passthrough.random_access);

		let mut track = consumer
			.track(&passthrough.track)
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: None,
						max: Some(RECORDING_MAX_AGE),
					},
				)
				.with_order(moq_net::track::Order::Ascending)]),
			)
			.await
			.unwrap();
		let mut output = Vec::new();
		while let Some(mut group) = track.recv_group().await.unwrap() {
			while let Some(frame) = group.read_frame().await.unwrap() {
				assert!(!frame.payload.is_empty());
				assert_eq!(frame.payload.len() % 188, 0);
				output.extend_from_slice(&frame.payload);
			}
		}
		assert!(!output.is_empty());
		assert!(KYRION.ends_with(&output), "byte-identical from the first group");
	}

	const KYRION: &[u8] = include_bytes!("../../moq-mux/src/container/ts/test_data/kyrion_mpeg2av_ac3.ts");

	fn has_pcr(pkt: &[u8; 188]) -> bool {
		pkt[3] & 0x20 != 0 && pkt[4] > 0 && pkt[5] & 0x10 != 0
	}

	fn pcr_base(pkt: &[u8; 188]) -> u64 {
		pkt[6..11].iter().fold(0u64, |base, byte| base << 8 | u64::from(*byte)) >> 7
	}

	fn shift_pcr(input: &[u8], seconds: u64, flagged: bool) -> Vec<u8> {
		let mut copy = input.to_vec();
		let mut pcrs = copy
			.as_chunks_mut::<188>()
			.0
			.iter_mut()
			.filter(|pkt| has_pcr(pkt))
			.peekable();
		if flagged {
			pcrs.peek_mut().expect("a PCR")[5] |= 0x80;
		}
		for pkt in pcrs {
			let base = pcr_base(pkt);
			let base = ((base + seconds * 90_000) & ((1 << 33) - 1)) << 7 | u64::from(pkt[10] & 0x7f);
			pkt[6..11].copy_from_slice(&base.to_be_bytes()[3..]);
		}
		copy
	}

	fn publish_passthrough(origin: &moq_net::origin::Producer) -> Publish {
		let publish = Publish::stdin(
			origin,
			"pt.hang",
			moq_net::Identity::random(),
			&PublishFormat::TsPassthrough { pcr_pid: Some(33) },
			Default::default(),
		)
		.unwrap();
		publish.route.as_ref().unwrap().announce().unwrap();
		publish
	}

	/// The passthrough track crosses a relay byte for byte on the lite and the IETF wire, through
	/// a flagged PCR jump twenty seconds forward. The next group starts at the jump and all objects
	/// carry only TS packets.
	#[tokio::test]
	async fn ts_passthrough_crosses_a_relay_through_a_flagged_jump() {
		kio::clock::host_time();
		if !test_env::Env::without(&["MOQ_CONNECT", "MOQ_HOP"]).isolate() {
			return;
		}
		// One capture spans the first group and the catalog's wakeup interval. The short second
		// slice carries four PCRs, enough to deliver the jump and some clock progress after it.
		let lead = KYRION;
		let second = shift_pcr(&KYRION[..188 * 160], 24, true);
		let input = [lead, &second].concat();

		moq_tokio::crypto::install_default();
		for version in ["moq-lite-06", "moq-lite-07", "moq-transport-18"] {
			let fixture = moq_relay::test_relay().await.unwrap();
			let ready = fixture.relay.ready();
			tokio::spawn(fixture.relay.run());
			ready.wait().await.unwrap();
			let net = crate::Net {
				quic: Default::default(),
			};
			let url = fixture.url.to_string();
			let client = || {
				let cli = crate::args::Invocation::try_parse_from([
					"moq",
					"--connect",
					&url,
					"--connect-tls-fingerprint",
					&fixture.fingerprint,
					"--connect-version",
					version,
					"fetch",
					"x",
				])
				.unwrap();
				net.client(&cli.moq).unwrap().with_reconnect(false)
			};

			let origin = moq_tokio::origin::spawn();
			let publish = publish_passthrough(&origin);
			let Source::Stream { mut decoder, .. } = publish.source else {
				panic!("expected a stream source");
			};
			let _publisher = client()
				.with_publisher(origin.consume())
				.connect(fixture.url.clone())
				.await
				.unwrap_or_else(|err| panic!("{version}: connecting the publisher: {err}"));
			let remote = moq_tokio::origin::spawn();
			let _subscriber = client()
				.with_subscriber(remote.clone())
				.connect(fixture.url.clone())
				.await
				.unwrap_or_else(|err| panic!("{version}: connecting the subscriber: {err}"));

			// The catalog names the track once the lead opens its first group.
			const WAIT: Duration = Duration::from_secs(10);
			decoder.decode_chunk(lead).unwrap();
			let consumer = kio::clock::timeout(WAIT, remote.consume().follow("pt.hang", None).unwrap().available())
				.await
				.unwrap_or_else(|err| panic!("{version}: waiting for the broadcast: {err}"))
				.unwrap()
				.unwrap();
			let mut catalogs = hang::catalog::Catalog::<ts::Ext>::subscribe(&consumer).await.unwrap();
			let catalog = kio::clock::timeout(WAIT, catalogs.next())
				.await
				.unwrap_or_else(|err| panic!("{version}: waiting for the catalog: {err}"))
				.unwrap()
				.expect("a catalog")
				.value;
			let name = catalog.ext.mpegts.passthrough.expect("the passthrough track").track;

			// Attach before decoding the jump: IETF starts at the publisher's current group
			// when SUBSCRIBE arrives. Drain all groups once the input finishes.
			let mut recording = consumer
				.track(&name)
				.unwrap()
				.subscribe(passthrough_history(RECORDING_MAX_AGE))
				.await
				.unwrap();
			let first = kio::clock::timeout(WAIT, recording.recv_group())
				.await
				.unwrap_or_else(|err| panic!("{version}: waiting for the first group: {err}"))
				.unwrap();
			decoder.decode_chunk(&second).unwrap();
			let _decoder = decoder.finish().unwrap();
			let groups = kio::clock::timeout(WAIT, passthrough_groups(recording, first))
				.await
				.unwrap_or_else(|err| panic!("{version}: waiting for the recording: {err}"));
			let output = groups
				.iter()
				.flat_map(|(_, bytes)| bytes.iter().copied())
				.collect::<Vec<_>>();
			assert!(output.len() > second.len(), "{version}: both sides of the jump crossed");
			assert!(
				input.ends_with(&output),
				"{version}: byte-identical from the first group"
			);
			assert!(
				groups.iter().any(|(_, bytes)| starts_at_pcr_jump(bytes)),
				"{version}: the PCR break started its own group"
			);
		}
	}

	fn passthrough_history(age: Duration) -> moq_net::track::Subscription {
		moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: None,
				max: Some(age),
			},
		)])
	}

	async fn passthrough_groups(
		mut track: moq_net::track::Subscriber,
		mut next: Option<moq_net::group::Consumer>,
	) -> Vec<(u64, Vec<u8>)> {
		let mut groups = Vec::new();
		while let Some(mut group) = next {
			let mut bytes = Vec::new();
			while let Some(frame) = group.read_frame().await.unwrap() {
				assert!(!frame.payload.is_empty());
				assert_eq!(frame.payload.len() % 188, 0);
				bytes.extend_from_slice(&frame.payload);
			}
			groups.push((group.start, bytes));
			next = track.recv_group().await.unwrap();
		}
		groups.sort_by_key(|(start, _)| *start);
		assert!(
			groups.windows(2).all(|pair| pair[0].0 < pair[1].0),
			"each group arrived once"
		);
		groups
	}

	fn starts_at_pcr_jump(bytes: &[u8]) -> bool {
		bytes
			.first_chunk::<188>()
			.is_some_and(|pkt| has_pcr(pkt) && pkt[5] & 0x80 != 0)
	}

	async fn passthrough_link(
		version: moq_net::Version,
		from: &moq_net::origin::Producer,
		to: &moq_net::origin::Producer,
	) -> (moq_net::Session, moq_net::Session) {
		let mut config = moq_net::transport::memory::Config::default();
		config.protocol = Some(version.alpn().into());
		let (client, server) = moq_net::transport::memory::pair(config);
		let client_config = moq_net::Client::new()
			.with_versions(version.into())
			.with_publisher(from.consume());
		let server_config = moq_net::Server::new()
			.with_versions(version.into())
			.with_subscriber(to.clone());
		tokio::join!(
			async {
				let (session, driver) = client_config.connect(kio::clock::now(), client).await.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			},
			async {
				let (session, driver) = server_config.accept(kio::clock::now(), server).await.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			},
		)
	}

	/// Test media deadlines without spending a budget on host scheduling and socket I/O.
	#[tokio::test(start_paused = true)]
	async fn ts_passthrough_paces_both_catalogs_and_keeps_history_across_a_jump_through_a_relay() {
		// Two continuous captures put a catalog window after the first group. The third
		// starts with a flagged jump of twenty seconds, which the import splices rather than
		// carries, so the groups before it stay within a late reader's Max Age.
		let lead = [KYRION, &shift_pcr(KYRION, 4, false)].concat();
		let second = shift_pcr(KYRION, 24, true);
		let version = "moq-lite-07".parse().unwrap();
		let publisher = moq_tokio::origin::spawn();
		let mut config = moq_net::origin::Config::default();
		config.proxy = true;
		let relay = moq_tokio::origin::spawn_config(config);
		let viewer = moq_tokio::origin::spawn();
		let _upstream = passthrough_link(version, &publisher, &relay).await;
		let _downstream = passthrough_link(version, &relay, &viewer).await;
		let publish = publish_passthrough(&publisher);
		let Source::Stream { mut decoder, .. } = publish.source else {
			panic!("expected a stream source");
		};
		decoder.decode_chunk(&lead).unwrap();

		for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
			let delay = Duration::from_millis(250);
			let mut release = ts::Release::new(resolved(&viewer, "pt.hang").await, format, delay)
				.await
				.unwrap();
			let mut previous = None;
			for _ in 0..3 {
				let (pcr, stamp) = loop {
					let run = release.next().await.unwrap().expect("a passthrough run");
					let packet = run.payload.first_chunk::<188>().expect("a whole TS packet");
					if has_pcr(packet) {
						break (pcr_base(packet), run.timestamp.as_micros().unwrap() * 90 / 1000);
					}
				};
				let now = kio::clock::now();
				if let Some((before, then)) = previous {
					// Each qualifying run starts between the previous PCR and the PCR in its first packet.
					assert!(
						u128::from(before) < stamp && stamp <= u128::from(pcr),
						"{format:?}: run timestamp {stamp} outside PCRs {before}..={pcr}"
					);
					assert!(now > then, "{format:?}: successive PCR runs are paced");
				}
				previous = Some((pcr, now));
			}
		}

		decoder.decode_chunk(&second).unwrap();
		let _decoder = decoder.finish().unwrap();
		let source = resolved(&viewer, "pt.hang").await;
		let consumer = source.broadcast();
		for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
			let catalog = moq_mux::catalog::Consumer::<ts::Ext>::new(&consumer, format)
				.await
				.unwrap()
				.next()
				.await
				.unwrap()
				.unwrap()
				.value;
			let name = catalog.ext.mpegts.passthrough.unwrap().track;
			let track = consumer.track(&name).unwrap();
			let mut whole = track.subscribe(passthrough_history(RECORDING_MAX_AGE)).await.unwrap();
			let first = whole.recv_group().await.unwrap();
			let whole = passthrough_groups(whole, first).await;
			let jump = whole.iter().position(|(_, bytes)| starts_at_pcr_jump(bytes)).unwrap();
			let mut late = track
				.subscribe(passthrough_history(Duration::from_secs(10)))
				.await
				.unwrap();
			let first = late.recv_group().await.unwrap();
			let late = passthrough_groups(late, first).await;
			assert!(
				late.ends_with(&whole[jump..]),
				"{format:?}: a late read keeps every group from the jump on"
			);
			assert!(
				late.iter().any(|(start, _)| *start == whole[jump - 1].0),
				"{format:?}: the jump ages out none of the groups before it"
			);
		}
	}

	/// `moq import ts` publishes the feed's own PTS (1.4s into bbb) and anchors the catalog
	/// clock on it, so the first frame is live on arrival.
	#[tokio::test(start_paused = true)]
	async fn ts_import_anchors_the_catalog_clock_on_arrival() {
		let (publish, consumer) = ts_stdin();
		let Source::Stream { mut decoder, .. } = publish.source else {
			panic!("expected a stream source");
		};
		let before = kio::clock::wall();
		decoder.decode_chunk(BBB).unwrap();
		let after = kio::clock::wall();
		let _decoder = decoder.finish().unwrap();

		let catalog = hang::catalog::Catalog::<()>::subscribe(&consumer)
			.await
			.unwrap()
			.next()
			.await
			.unwrap()
			.expect("a catalog")
			.value;
		let clock = catalog.sync.clock.expect("the catalog advertises a clock");
		let (name, config) = catalog.video.renditions.iter().next().expect("a video rendition");
		// The import already finished, so the default live join's zero max would age its last
		// group out as the wall clock passes its span: read the whole clip as history instead.
		let history = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
		let track = consumer.track(name).unwrap().subscribe(history).await.unwrap();
		let container = moq_mux::catalog::hang::Wire::try_from(config).unwrap();
		let first = next_frame(&mut Consumer::new(track, container)).await.timestamp;
		assert!(
			first.as_micros().unwrap() < Duration::from_secs(5).as_micros(),
			"the feed's own PTS: {first:?}"
		);
		// The PES that anchors the mapping need not be this frame: the mux spaces them apart.
		let skew = Duration::from_secs(2);
		let wall = clock.wall_clock(first).unwrap();
		assert!(
			before - skew <= wall && wall <= after + skew,
			"the first frame is live on arrival"
		);
	}

	/// A solicitation waits for the input's tracks rather than publishing a catalog, which
	/// would announce a stdin import before it can serve anything.
	#[tokio::test(start_paused = true)]
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	async fn echo_rides_the_first_catalog() {
		let (publish, consumer) = ts_stdin();
		let echo = hang::catalog::Echo::new(moq_net::path::Relative::new("viewers").unwrap());
		let publish = publish.with_echo(echo.clone()).unwrap();
		let mut track = consumer.track(Catalog::DEFAULT_NAME).unwrap();
		let mut published = || {
			matches!(
				track.poll_largest(&kio::Waiter::noop()),
				std::task::Poll::Ready(Some(_))
			)
		};
		assert!(!published(), "a catalog went out before the input declared a track");

		let Source::Stream { mut decoder, .. } = publish.source else {
			panic!("expected a stream source");
		};
		decoder.decode_chunk(BBB).unwrap();
		let _decoder = decoder.finish().unwrap();
		assert!(published(), "the input's tracks release the catalog");
		let catalog = Catalog::<()>::subscribe(&consumer)
			.await
			.unwrap()
			.next()
			.await
			.unwrap()
			.expect("a catalog")
			.value;
		assert_eq!(catalog.echo, Some(echo));
		assert!(!catalog.video.renditions.is_empty(), "beside the tracks");
	}

	/// A ready TS packet is consumed in one read, without splitting it into blocking
	/// stdin handoffs smaller than the packet itself.
	#[tokio::test(start_paused = true)]
	async fn stdin_reads_whole_available_packets() {
		struct Packets<'a> {
			remaining: &'a [u8],
			reads: usize,
		}
		impl tokio::io::AsyncRead for Packets<'_> {
			fn poll_read(
				mut self: std::pin::Pin<&mut Self>,
				_: &mut std::task::Context<'_>,
				buffer: &mut tokio::io::ReadBuf<'_>,
			) -> std::task::Poll<std::io::Result<()>> {
				self.reads += 1;
				let n = self.remaining.len().min(188).min(buffer.remaining());
				buffer.put_slice(&self.remaining[..n]);
				self.remaining = &self.remaining[n..];
				std::task::Poll::Ready(Ok(()))
			}
		}

		let (publish, _) = ts_stdin();
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let mut input = Packets {
			remaining: BBB,
			reads: 0,
		};
		decode(decoder, catalog, &mut input, Publication::default())
			.await
			.unwrap();
		assert_eq!(
			input.reads,
			BBB.len().div_ceil(188) + 1,
			"one read per available packet, then EOF"
		);
	}

	/// Reports file-backed import throughput, including the blocking IO handoffs used by stdin.
	#[tokio::test]
	#[ignore = "benchmark, run in nightly CI"]
	async fn benchmark_stream_import() {
		use std::io::Write;

		const INPUT: &[u8] = include_bytes!("../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts")
			.split_at(144_948)
			.0;
		let mut null = [0xff; 188];
		null[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
		let padding = null.repeat(INPUT.len() / 188);
		println!("copies,ns_per_byte");
		for copies in [1, 16, 128] {
			let mut file = tempfile::NamedTempFile::new().unwrap();
			file.write_all(INPUT).unwrap();
			for _ in 1..copies {
				file.write_all(&padding).unwrap();
			}
			file.flush().unwrap();
			let input = tokio::fs::File::open(file.path()).await.unwrap();
			let (publish, _) = ts_stdin();
			let Source::Stream { decoder, catalog } = publish.source else {
				panic!("expected a stream source");
			};
			let start = kio::clock::now();
			decode(decoder, catalog, input, Publication::default()).await.unwrap();
			let elapsed = start.elapsed();
			let bytes = INPUT.len() * copies;
			println!("{copies},{:.3}", elapsed.as_nanos() as f64 / bytes as f64);
		}
	}

	/// At stdin EOF the catalog ends cleanly and still lists the renditions, so a
	/// subscriber reads a finished broadcast rather than its tracks being removed.
	#[tokio::test(start_paused = true)]
	async fn eof_finishes_the_catalog_with_its_renditions() {
		let (publish, consumer) = ts_stdin();
		let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&consumer).await.unwrap();

		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		decode(decoder, catalog, BBB, Publication::default()).await.unwrap();
		drop(publish.broadcast);

		let mut last = None;
		loop {
			let next = kio::clock::timeout(Duration::from_secs(1), catalogs.next())
				.await
				.expect("the catalog track ends");
			match next.expect("the catalog ends cleanly") {
				Some(catalog) => last = Some(catalog.value),
				None => break,
			}
		}
		let last = last.expect("a catalog");
		assert_eq!(last.video.renditions.len(), 1, "the video rendition is still listed");
		assert_eq!(last.audio.renditions.len(), 1, "the audio rendition is still listed");
	}

	#[tokio::test(start_paused = true)]
	async fn stopping_stdin_finishes_live_tracks_without_lingering() {
		use tokio::io::AsyncWriteExt;
		let (publish, consumer) = ts_stdin();
		let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&consumer).await.unwrap();
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected stdin");
		};
		let stop = moq_mux::Stop::default();
		let publication = Publication {
			stop: stop.clone(),
			broadcast: publish.broadcast,
			linger: Duration::MAX,
			..Default::default()
		};
		let (mut stdin, input) = tokio::io::duplex(BBB.len());
		stdin.write_all(BBB).await.unwrap();
		let mut import = std::pin::pin!(decode(decoder, catalog, input, publication));
		assert!(futures::poll!(&mut import).is_pending());
		let name = loop {
			let catalog = catalogs.next().await.unwrap().unwrap().value;
			if let Some(name) = catalog.video.renditions.keys().next() {
				break name.clone();
			}
		};
		let mut video = consumer.track(&name).unwrap().subscribe(None).await.unwrap();
		assert!(video.recv_group().await.unwrap().is_some());
		stop.stop();
		assert!(matches!(futures::poll!(&mut import), std::task::Poll::Ready(Ok(()))));
		while video.recv_group().await.unwrap().is_some() {}
		while catalogs.next().await.unwrap().is_some() {}
	}

	#[tokio::test(start_paused = true)]
	async fn stopping_before_the_first_byte_is_clean_for_each_container_import() {
		const TS: PublishFormat = PublishFormat::Ts { program: None };
		const FMP4: PublishFormat = PublishFormat::Fmp4 { cmaf: false };
		const MP4: PublishFormat = PublishFormat::Mp4;
		for format in [&TS, &FMP4, &MP4] {
			let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
			tokio::spawn(moq_net::clock::run(driver));
			let publish = Publish::stdin(
				&origin,
				"early-stop",
				moq_net::Identity::random(),
				format,
				Default::default(),
			)
			.unwrap();
			let Publish {
				source: Source::Stream { decoder, catalog },
				broadcast,
				..
			} = publish
			else {
				panic!("expected a stream source");
			};
			let stop = moq_mux::Stop::default();
			stop.stop();
			let publication = Publication {
				stop,
				broadcast,
				..Default::default()
			};
			let (_stdin, input) = tokio::io::duplex(1);
			assert!(decode(decoder, catalog, input, publication).await.is_ok());
		}
	}

	#[tokio::test(start_paused = true)]
	async fn stopping_after_early_bytes_before_tracks_are_declared_is_clean() {
		use tokio::io::AsyncWriteExt;
		const TS: &[u8] = include_bytes!("../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");
		const MP4: &[u8] = include_bytes!("../../moq-mux/src/container/mp4/test_data/faststart.mp4");
		for (format, bytes) in [
			(PublishFormat::Ts { program: None }, &TS[..188]),
			(PublishFormat::Fmp4 { cmaf: false }, &AV1[..8]),
			(PublishFormat::Mp4, &MP4[..8]),
		] {
			let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
			tokio::spawn(moq_net::clock::run(driver));
			let publish = Publish::stdin(
				&origin,
				"early-bytes",
				moq_net::Identity::random(),
				&format,
				Default::default(),
			)
			.unwrap();
			let Publish {
				source: Source::Stream { decoder, catalog },
				broadcast,
				..
			} = publish
			else {
				panic!("expected a stream source");
			};
			let stop = moq_mux::Stop::default();
			let (mut stdin, input) = tokio::io::duplex(bytes.len());
			stdin.write_all(bytes).await.unwrap();
			let publication = Publication {
				stop: stop.clone(),
				broadcast,
				..Default::default()
			};
			let mut import = std::pin::pin!(decode(decoder, catalog, input, publication));
			assert!(futures::poll!(&mut import).is_pending());
			stop.stop();
			assert!(import.await.is_ok());
		}
	}

	#[tokio::test(start_paused = true)]
	async fn stopping_a_faststart_mp4_mid_file_finishes_decoded_tracks() {
		use tokio::io::AsyncWriteExt;
		let data = include_bytes!("../../moq-mux/src/container/mp4/test_data/faststart.mp4");
		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		tokio::spawn(moq_net::clock::run(driver));
		let publish = Publish::stdin(
			&origin,
			"faststart",
			moq_net::Identity::random(),
			&PublishFormat::Mp4,
			Default::default(),
		)
		.unwrap();
		let Publish {
			source: Source::Stream { decoder, catalog },
			broadcast,
			..
		} = publish
		else {
			panic!("expected a stream source");
		};
		let stop = moq_mux::Stop::default();
		let (mut stdin, input) = tokio::io::duplex(data.len());
		stdin.write_all(&data[..data.len() * 3 / 4]).await.unwrap();
		let publication = Publication {
			stop: stop.clone(),
			broadcast,
			..Default::default()
		};
		let mut import = std::pin::pin!(decode(decoder, catalog, input, publication));
		assert!(futures::poll!(&mut import).is_pending());
		stop.stop();
		assert!(import.await.is_ok());
	}

	/// Cooperatively stopping `import ts --passthrough` mid-stream finishes both the passthrough
	/// track and the catalog cleanly instead of dropping them unfinished.
	#[tokio::test(start_paused = true)]
	async fn stopping_ts_passthrough_mid_stream_finishes_track_and_catalog() {
		use tokio::io::AsyncWriteExt;
		let broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let publish = Publish::new(
			broadcast,
			&PublishFormat::TsPassthrough { pcr_pid: None },
			Default::default(),
		)
		.unwrap();
		let mut catalogs = hang::catalog::Catalog::<ts::Ext>::subscribe(&consumer).await.unwrap();
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let stop = moq_mux::Stop::default();
		let publication = Publication {
			stop: stop.clone(),
			broadcast: publish.broadcast,
			linger: Duration::MAX,
			..Default::default()
		};
		let (mut stdin, input) = tokio::io::duplex(KYRION.len());
		stdin.write_all(KYRION).await.unwrap();
		let mut import = std::pin::pin!(decode(decoder, catalog, input, publication));
		let track_name = tokio::select! {
			res = &mut import => panic!("import ended before stop: {res:?}"),
			name = async {
				loop {
					let cat = catalogs.next().await.unwrap().expect("a passthrough catalog").value;
					if let Some(pt) = cat.ext.mpegts.passthrough {
						break pt.track;
					}
				}
			} => name,
		};
		let mut track = consumer
			.track(&track_name)
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: None,
						max: Some(RECORDING_MAX_AGE),
					},
				)]),
			)
			.await
			.unwrap();
		assert!(track.recv_group().await.unwrap().is_some());

		stop.stop();
		import.await.unwrap();
		while track
			.recv_group()
			.await
			.expect("passthrough track finished cleanly")
			.is_some()
		{}
		while catalogs.next().await.expect("catalog finished cleanly").is_some() {}
	}

	/// Cooperatively stopping a text-only fMP4 import with a held durationless TTML cue finishes
	/// both the text track and catalog cleanly instead of dropping or failing them.
	#[tokio::test(start_paused = true)]
	async fn stopping_text_only_fmp4_mid_stream_finishes_text_track_and_catalog() {
		use mp4_atom::{Decode as _, Encode as _};
		use tokio::io::AsyncWriteExt;

		let mut cursor = std::io::Cursor::new(AV1);
		let ftyp = mp4_atom::Ftyp::decode(&mut cursor).unwrap();
		let mut moov = mp4_atom::Moov::decode(&mut cursor).unwrap();
		let mut trak = moov.trak[0].clone();
		let id = 1;
		trak.tkhd.track_id = id;
		trak.mdia.hdlr.handler = b"subt".into();
		trak.mdia.mdhd.timescale = 1000;
		trak.mdia.minf.stbl.stsd.codecs = vec![mp4_atom::Codec::Metx(mp4_atom::Metx {
			metadata: mp4_atom::MetaData {
				data_reference_index: 1,
			},
			content_encoding: "http://www.w3.org/ns/ttml".into(),
			namespace: String::new(),
			schema_location: String::new(),
			btrt: None,
		})];
		moov.trak = vec![trak];
		let mvex = moov.mvex.as_mut().unwrap();
		let mut trex = mvex.trex[0].clone();
		trex.track_id = id;
		mvex.trex = vec![trex];

		let mut data = Vec::new();
		ftyp.encode(&mut data).unwrap();
		moov.encode(&mut data).unwrap();
		let at = data.windows(4).position(|kind| kind == b"metx").unwrap();
		data[at..at + 4].copy_from_slice(b"stpp");

		let cue =
			br#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="0s" end="1s">Hello</p></div></body></tt>"#;
		for (seq, tfdt) in [(1, 0), (2, 1_000)] {
			let moof = mp4_atom::Moof {
				mfhd: mp4_atom::Mfhd { sequence_number: seq },
				traf: vec![mp4_atom::Traf {
					tfhd: mp4_atom::Tfhd {
						track_id: id,
						default_sample_duration: Some(0),
						..Default::default()
					},
					tfdt: Some(mp4_atom::Tfdt {
						base_media_decode_time: tfdt,
					}),
					trun: vec![mp4_atom::Trun {
						data_offset: None,
						samples: vec![mp4_atom::TrunEntry {
							size: Some(cue.len() as u32),
							..Default::default()
						}]
						.into(),
					}],
					..Default::default()
				}],
			};
			moof.encode(&mut data).unwrap();
			mp4_atom::Mdat { data: cue.to_vec() }.encode(&mut data).unwrap();
		}

		let broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let publish = Publish::new(broadcast, &PublishFormat::Fmp4 { cmaf: false }, Default::default()).unwrap();
		let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&consumer).await.unwrap();
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let stop = moq_mux::Stop::default();
		let publication = Publication {
			stop: stop.clone(),
			broadcast: publish.broadcast,
			linger: Duration::MAX,
			..Default::default()
		};
		let (mut stdin, input) = tokio::io::duplex(data.len());
		stdin.write_all(&data).await.unwrap();
		let mut import = std::pin::pin!(decode(decoder, catalog, input, publication));
		assert!(futures::poll!(&mut import).is_pending());
		let text_name = loop {
			let cat = catalogs.next().await.unwrap().expect("a text catalog").value;
			if let Some(name) = cat.text.renditions.keys().next() {
				break name.clone();
			}
		};
		let mut track = consumer.track(&text_name).unwrap().subscribe(None).await.unwrap();
		assert!(track.recv_group().await.unwrap().is_some(), "cue 1 published");

		stop.stop();
		import.await.unwrap();
		while track.recv_group().await.expect("text track finished cleanly").is_some() {}
		while catalogs.next().await.expect("catalog finished cleanly").is_some() {}
	}

	/// Cooperatively stopping `import ts --program all` before a PAT or before any program
	/// declares a track returns `Ok(())` without announcing an empty broadcast.
	#[tokio::test(start_paused = true)]
	async fn stopping_ts_programs_before_pat_or_tracks_is_clean() {
		use tokio::io::AsyncWriteExt;
		let input = two_programs();
		for prefix in [&input[..100], &input[..3 * 188]] {
			let origin = moq_tokio::origin::spawn();
			let mut announced = origin.consume().announced();
			let publish = Publish::ts_programs(
				origin.clone(),
				moq_net::Path::from_static("event.hang"),
				Default::default(),
			);
			let Source::Stream { decoder, catalog } = publish.source else {
				panic!("expected a stream source");
			};
			let stop = moq_mux::Stop::default();
			let (mut stdin, reader) = tokio::io::duplex(prefix.len());
			stdin.write_all(prefix).await.unwrap();
			let publication = Publication {
				stop: stop.clone(),
				broadcast: publish.broadcast,
				..Default::default()
			};
			let mut import = std::pin::pin!(decode(decoder, catalog, reader, publication));
			assert!(futures::poll!(&mut import).is_pending());
			stop.stop();
			import.await.unwrap();
			assert!(
				kio::clock::timeout(Duration::from_millis(50), announced.next())
					.await
					.is_err(),
				"an early stop must not announce any broadcast"
			);
		}
	}

	/// Cooperatively stopping an Annex-B H.264 stdin import mid-access-unit drops the cut
	/// trailing frame instead of flushing it as a corrupt final frame.
	#[tokio::test(start_paused = true)]
	async fn stopping_h264_mid_access_unit_drops_cut_trailing_frame() {
		use tokio::io::AsyncWriteExt;

		const START: &[u8] = &[0, 0, 0, 1];
		const SPS: &[u8] = &[
			0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x5a, 0x02, 0x27, 0xe5, 0xc3, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04,
			0x00, 0x00, 0x03, 0x00, 0xca, 0x3c, 0x60, 0xc6, 0x58,
		];
		const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0x80];
		const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x11];
		const AUD: &[u8] = &[0x09, 0xf0];
		const CUT_DELTA: &[u8] = &[0x41, 0x9a, 0xde, 0xad];

		let mut data = Vec::new();
		for nal in [SPS, PPS, IDR, AUD, CUT_DELTA] {
			data.extend_from_slice(START);
			data.extend_from_slice(nal);
		}

		let broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let publish = Publish::new(broadcast, &PublishFormat::H264, Default::default()).unwrap();
		let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&consumer).await.unwrap();
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let stop = moq_mux::Stop::default();
		let publication = Publication {
			stop: stop.clone(),
			broadcast: publish.broadcast,
			linger: Duration::MAX,
			..Default::default()
		};
		let (mut stdin, input) = tokio::io::duplex(data.len());
		stdin.write_all(&data).await.unwrap();
		let mut import = std::pin::pin!(decode(decoder, catalog, input, publication));
		assert!(futures::poll!(&mut import).is_pending());

		let video_name = loop {
			let cat = catalogs.next().await.unwrap().expect("an H.264 catalog").value;
			if let Some(name) = cat.video.renditions.keys().next() {
				break name.clone();
			}
		};
		let track = consumer.track(&video_name).unwrap().subscribe(None).await.unwrap();
		let mut reader = Consumer::new(track, Wire::legacy(moq_mux::container::Kind::Data));

		stop.stop();
		import.await.unwrap();

		let mut frames = Vec::new();
		while let Some(read) = reader.read().await.expect("track finished cleanly") {
			if let moq_mux::container::Read::Frame { frame, .. } = read {
				frames.push(frame);
			}
		}
		assert_eq!(frames.len(), 1, "cut trailing AU must not be flushed");
		assert!(frames[0].keyframe);
		while catalogs.next().await.expect("catalog finished cleanly").is_some() {}
	}

	/// Cooperatively stopping an MPEG-TS stdin import mid-PES drops the cut trailing video access
	/// unit instead of flushing it as a corrupt final frame.
	#[tokio::test(start_paused = true)]
	async fn stopping_ts_mid_unbounded_video_pes_drops_cut_trailing_frame() {
		use tokio::io::AsyncWriteExt;

		const TS: &[u8] = include_bytes!("../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");
		let cut = (30..TS.len() / 188)
			.map(|pkts| pkts * 188)
			.find(|&end| {
				let pkt = &TS[end - 188..end];
				let pid = u16::from_be_bytes([pkt[1] & 0x1f, pkt[2]]);
				let pusi = pkt[1] & 0x40 != 0;
				let next = &TS[end..end + 188];
				let next_pid = u16::from_be_bytes([next[1] & 0x1f, next[2]]);
				let next_pusi = next[1] & 0x40 != 0;
				pid == 0x100 && pusi && next_pid == 0x100 && !next_pusi
			})
			.expect("bbb5s.ts must contain a multi-packet video PES after the first keyframe");

		// Reference: decode the same prefix to genuine EOF to prove EOF flushes one extra cut frame.
		let decode_frames = |stop_early: bool| async move {
			let (publish, consumer) = ts_stdin();
			let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&consumer).await.unwrap();
			let Source::Stream { decoder, catalog } = publish.source else {
				panic!("expected a stream source");
			};
			let stop = moq_mux::Stop::default();
			let publication = Publication {
				stop: stop.clone(),
				broadcast: publish.broadcast,
				linger: Duration::ZERO,
				..Default::default()
			};
			let (mut stdin, input) = tokio::io::duplex(cut);
			stdin.write_all(&TS[..cut]).await.unwrap();
			let mut import = std::pin::pin!(decode(decoder, catalog, input, publication));
			assert!(futures::poll!(&mut import).is_pending());
			let video_name = loop {
				let cat = catalogs.next().await.unwrap().expect("a TS catalog").value;
				if let Some(name) = cat.video.renditions.keys().next() {
					break name.clone();
				}
			};
			let track = consumer
				.track(&video_name)
				.unwrap()
				.subscribe(
					moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
						moq_net::track::Start::Live {
							min: None,
							max: Some(RECORDING_MAX_AGE),
						},
					)]),
				)
				.await
				.unwrap();
			let mut reader = Consumer::new(track, Wire::legacy(moq_mux::container::Kind::Data));
			if stop_early {
				stop.stop();
			} else {
				drop(stdin);
			}
			import.await.unwrap();
			let mut frames = Vec::new();
			while let Some(read) = reader.read().await.expect("track finished cleanly") {
				if let moq_mux::container::Read::Frame { frame, .. } = read {
					frames.push(frame.payload);
				}
			}
			while catalogs.next().await.expect("catalog finished cleanly").is_some() {}
			frames
		};

		let flushed = decode_frames(false).await;
		let partial = decode_frames(true).await;
		assert!(!partial.is_empty());
		assert!(
			flushed.len() > partial.len(),
			"EOF flushes the cut trailing AU ({} vs {})",
			flushed.len(),
			partial.len()
		);
		assert_eq!(partial, flushed[..partial.len()]);
	}

	/// After EOF the finished tracks stay servable for the linger, so a subscriber that reads
	/// the final catalog only then still gets the media, and the import returns once it passes.
	#[tokio::test(start_paused = true)]
	async fn a_finished_import_serves_its_tracks_for_the_linger() {
		const LINGER: Duration = Duration::from_secs(30);
		let (publish, consumer) = ts_stdin();
		let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&consumer).await.unwrap();

		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let started = kio::clock::Instant::now();
		let publication = Publication {
			broadcast: publish.broadcast.clone(),
			linger: LINGER,
			..Default::default()
		};
		let mut import = std::pin::pin!(decode(decoder, catalog, BBB, publication));
		let name = tokio::select! {
			res = &mut import => panic!("the import returned before its linger: {res:?}"),
			name = async {
				loop {
					let catalog = catalogs.next().await.unwrap().expect("a catalog before the finish").value;
					if let Some(name) = catalog.video.renditions.keys().next() {
						break name.clone();
					}
				}
			} => name,
		};

		// Subscribe only now, as a subscriber that learned the catalog at EOF does.
		let track = consumer.track(&name).unwrap().subscribe(None);
		let frame = tokio::select! {
			res = &mut import => panic!("the import returned before its linger: {res:?}"),
			frame = async {
				let mut track = track.await.unwrap();
				let mut group = track.recv_group().await.unwrap().expect("a video group");
				group.read_frame().await.unwrap()
			} => frame,
		};
		assert!(frame.is_some(), "the finished track still serves its media");

		import.await.unwrap();
		assert!(started.elapsed() >= LINGER, "returned after {:?}", started.elapsed());
		assert!(consumer.is_closed(), "the broadcast ends with the linger");
	}

	/// `export ts` succeeds once an import it reads ends at EOF or on the first signal, and fails
	/// once the import is dropped mid-stream, either way after waiting out its follow.
	#[tokio::test(start_paused = true)]
	async fn an_export_fails_only_when_its_import_is_dropped() {
		use crate::subscribe::{Subscribe, SubscribeArgs, SubscribeFormat};
		use tokio::io::AsyncWriteExt;

		#[derive(Clone, Copy, Debug, PartialEq)]
		enum End {
			Eof,
			Signal,
			Drop,
		}
		const FOLLOW: Duration = Duration::from_secs(10);
		/// 5 s of H.265 and Opus at a constant 400 kb/s.
		const CLIP: &[u8] = include_bytes!("../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");

		for end in [End::Eof, End::Signal, End::Drop] {
			let origin = moq_tokio::origin::spawn();
			let format = PublishFormat::Ts { program: None };
			let publish = Publish::stdin(
				&origin,
				"demo",
				moq_net::Identity::random(),
				&format,
				Default::default(),
			)
			.unwrap();
			let Source::Stream { decoder, catalog } = publish.source else {
				panic!("expected stdin");
			};
			let stop = moq_mux::Stop::default();
			let publication = Publication {
				stop: stop.clone(),
				linger: Duration::from_secs(1),
				..Default::default()
			};
			let (mut stdin, input) = tokio::io::duplex(CLIP.len());

			let import = async {
				let mut import = Box::pin(decode(decoder, catalog, input, publication));
				// About real time.
				let feed = async {
					for chunk in CLIP.chunks(188 * 40) {
						stdin.write_all(chunk).await.unwrap();
						kio::clock::sleep(Duration::from_millis(150)).await;
					}
				};
				tokio::select! {
					ended = &mut import => panic!("{end:?}: the import ended with stdin open: {ended:?}"),
					() = feed => {}
				}
				let ended = kio::clock::now();
				match end {
					End::Eof => {
						drop(stdin);
						import.await.unwrap();
					}
					End::Signal => {
						stop.stop();
						import.await.unwrap();
					}
					End::Drop => drop(import),
				}
				ended
			};
			let export = async {
				let consumer = origin.consume();
				let mut following = consumer.follow("demo", None).unwrap();
				let resolved = following.available().await.unwrap().unwrap();
				let args = SubscribeArgs {
					format: SubscribeFormat::Ts,
					max_delay: None,
					delay: None,
					follow: FOLLOW,
					stitch: false,
					fragment_duration: None,
					mux_rate: None,
					tracks: Vec::new(),
					passthrough: false,
					rtp: None,
					output: None,
					catalog: None,
					select: Default::default(),
				};
				let source = moq_mux::Source::new(consumer, resolved);
				let mut output = Vec::new();
				let result = Subscribe::new(source, moq_mux::catalog::CatalogFormat::Hang, args)
					.write_ts(&mut output)
					.await;
				(result, output, kio::clock::now())
			};
			let (ended, (result, output, exited)) = tokio::join!(import, export);
			assert!(!output.is_empty(), "{end:?}: the export wrote media: {result:?}");
			assert_eq!(result.is_err(), end == End::Drop, "{end:?}: {result:?}");
			assert!(exited - ended >= FOLLOW, "{end:?}: exited after {:?}", exited - ended);
		}
	}

	/// An fMP4 import whose last TTML cue has no duration, so nothing ever ends it, fails: the
	/// other tracks finish, but `moq import` exits non-zero naming the failed one.
	#[tokio::test(start_paused = true)]
	async fn an_unended_last_cue_fails_the_import() {
		use mp4_atom::{Decode as _, Encode as _};

		let mut cursor = std::io::Cursor::new(AV1);
		let ftyp = mp4_atom::Ftyp::decode(&mut cursor).unwrap();
		let mut moov = mp4_atom::Moov::decode(&mut cursor).unwrap();
		let id = moov.trak.iter().map(|trak| trak.tkhd.track_id).max().unwrap() + 1;
		let mut trak = moov.trak[0].clone();
		trak.tkhd.track_id = id;
		trak.mdia.hdlr.handler = b"subt".into();
		trak.mdia.mdhd.timescale = 1000;
		trak.mdia.minf.stbl.stsd.codecs = vec![mp4_atom::Codec::Metx(mp4_atom::Metx {
			metadata: mp4_atom::MetaData {
				data_reference_index: 1,
			},
			content_encoding: "http://www.w3.org/ns/ttml".into(),
			namespace: String::new(),
			schema_location: String::new(),
			btrt: None,
		})];
		moov.trak.push(trak);
		let mvex = moov.mvex.as_mut().unwrap();
		let mut trex = mvex.trex[0].clone();
		trex.track_id = id;
		mvex.trex.push(trex);
		let mut input = Vec::new();
		ftyp.encode(&mut input).unwrap();
		moov.encode(&mut input).unwrap();
		// mp4-atom writes TTML's `stpp` entry as the `metx` it shares a layout with.
		let at = input.windows(4).position(|kind| kind == b"metx").unwrap();
		input[at..at + 4].copy_from_slice(b"stpp");

		// The last cue has no duration, so only a later fragment could end it.
		let cue =
			br#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="0s" end="1s">Hello</p></div></body></tt>"#;
		let moof = mp4_atom::Moof {
			mfhd: mp4_atom::Mfhd { sequence_number: 1 },
			traf: vec![mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id: id,
					default_sample_duration: Some(0),
					..Default::default()
				},
				tfdt: Some(mp4_atom::Tfdt {
					base_media_decode_time: 0,
				}),
				trun: vec![mp4_atom::Trun {
					data_offset: None,
					samples: vec![mp4_atom::TrunEntry {
						size: Some(cue.len() as u32),
						..Default::default()
					}]
					.into(),
				}],
				..Default::default()
			}],
		};
		moof.encode(&mut input).unwrap();
		mp4_atom::Mdat { data: cue.to_vec() }.encode(&mut input).unwrap();

		let origin = moq_tokio::origin::spawn();
		let publish = Publish::stdin(
			&origin,
			"demo",
			moq_net::Identity::random(),
			&PublishFormat::Fmp4 { cmaf: false },
			Default::default(),
		)
		.unwrap();
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let publication = Publication {
			broadcast: publish.broadcast.clone(),
			..Default::default()
		};
		let err = decode(decoder, catalog, input.as_slice(), publication)
			.await
			.unwrap_err();
		assert!(err.to_string().starts_with("tracks failed: "), "{err:#}");
	}

	/// A stdin import announces only once its input has declared its tracks, so whoever
	/// resolves the broadcast the moment it is announced finds them (#4352).
	#[tokio::test(start_paused = true)]
	async fn an_import_announces_once_its_input_declares_its_tracks() {
		// Longer than the two seconds a TS import measures its mux rate over.
		const TS: &[u8] = include_bytes!("../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");
		const MP4: &[u8] = include_bytes!("../../moq-mux/src/container/mp4/test_data/bframes.mp4");
		for (format, input) in [
			(PublishFormat::Ts { program: None }, TS),
			(PublishFormat::TsPassthrough { pcr_pid: None }, TS),
			(PublishFormat::Fmp4 { cmaf: false }, AV1),
			(PublishFormat::Fmp4 { cmaf: true }, AV1),
			(PublishFormat::Mp4, MP4),
		] {
			let origin = moq_tokio::origin::spawn();
			let consumer = origin.consume();
			let mut announced = consumer.announced();
			let publish = Publish::stdin(
				&origin,
				"demo",
				moq_net::Identity::random(),
				&format,
				Default::default(),
			)
			.unwrap();
			// A TS import announces through its own route.
			let pending = publish.route.clone().map(|route| Pending::new(route).unwrap());
			let Source::Stream { decoder, catalog } = publish.source else {
				panic!("expected a stream source");
			};
			let (mut stdin, input_end) = tokio::io::duplex(input.len());
			let publication = Publication {
				pending,
				..Default::default()
			};
			let mut import = std::pin::pin!(decode(decoder, catalog, input_end, publication));

			tokio::select! {
				res = &mut import => panic!("the import returned before its input ended: {res:?}"),
				event = kio::clock::timeout(Duration::from_secs(5), announced.next()) => {
					assert!(event.is_err(), "announced before any input: {event:?}");
				}
			}

			tokio::io::AsyncWriteExt::write_all(&mut stdin, input).await.unwrap();
			let resolved = tokio::select! {
				res = &mut import => panic!("the import returned before its input ended: {res:?}"),
				_ = kio::clock::sleep(Duration::from_secs(30)) => panic!("never announced"),
				resolved = async {
					let event = announced.next().await.expect("origin closed");
					assert!(matches!(event, moq_net::announce::Event::Present(_)), "{event:?}");
					let broadcast = consumer.request("demo", None).await.unwrap();
					let mut catalogs = hang::catalog::Catalog::<ts::Ext>::subscribe(&broadcast).await.unwrap();
					let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
					// A passthrough carries the multiplex on one track, named in the mpegts section.
					let name = match catalog.ext.mpegts.passthrough {
						Some(passthrough) => passthrough.track,
						None => catalog.video.renditions.keys().next().expect("a video rendition").clone(),
					};
					broadcast.track(&name).unwrap().subscribe(None).await
				} => resolved,
			};
			assert!(resolved.is_ok(), "the announced track serves: {:?}", resolved.err());

			drop(stdin);
			import.await.unwrap();
		}
	}

	/// A stdin failure fails the publish and ends the catalog in error rather than cleanly.
	#[tokio::test(start_paused = true)]
	async fn a_stdin_failure_ends_the_catalog_unfinished() {
		struct Broken;
		impl tokio::io::AsyncRead for Broken {
			fn poll_read(
				self: std::pin::Pin<&mut Self>,
				_cx: &mut std::task::Context<'_>,
				_buf: &mut tokio::io::ReadBuf<'_>,
			) -> std::task::Poll<std::io::Result<()>> {
				std::task::Poll::Ready(Err(std::io::Error::other("stdin failed")))
			}
		}
		let (publish, consumer) = ts_stdin();
		let mut catalog_reader = consumer
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("stream source");
		};
		let err = decode(decoder, catalog, Broken, Publication::default())
			.await
			.unwrap_err();
		assert_eq!(err.to_string(), "stdin failed");
		let ended = catalog_reader.recv_group().await;
		assert!(ended.is_err(), "{:?}", ended.map(|group| group.map(|_| ())));
	}

	/// A source whose clock steps back republishes the path under a new identity, announced once
	/// its catalog goes out, with the sections the first identity's catalog carried. The new
	/// catalog reuses the first identity's mux rate, so an export of it pads without a fresh
	/// measurement window.
	#[tokio::test(start_paused = true)]
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	async fn a_clock_step_republishes_under_a_new_identity() {
		// 5 s of H.264 and AAC at a constant 400 kb/s, its clock on PID 0x100.
		const CLIP: &[u8] = include_bytes!("../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");
		// Its first 1.5 s: short of a measurement window, so only a reused rate is in the catalog.
		const HEAD: &[u8] = CLIP.split_at(400 * 188).0;
		let mut flag = vec![0x47, 0x01, 0x00, 0x20, 183, 0x80];
		flag.resize(188, 0xff);

		let origin = moq_tokio::origin::spawn();
		let mut announced = origin.consume().announced();
		let first = moq_net::Identity::random();
		let publish = Publish::stdin(
			&origin,
			"demo",
			first.clone(),
			&PublishFormat::Ts { program: None },
			Default::default(),
		)
		.unwrap()
		.with_echo(hang::catalog::Echo::new(
			moq_net::path::Relative::new("viewer").unwrap(),
		))
		.unwrap();
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let publication = Publication {
			sections: publish.sections,
			..Default::default()
		};
		let (mut stdin, input_end) = tokio::io::duplex(2 * CLIP.len() + flag.len());
		let mut import = std::pin::pin!(decode(decoder, catalog, input_end, publication));

		// The identity of the next identity announced on the path.
		let mut next = async |import: &mut std::pin::Pin<&mut _>| {
			tokio::select! {
				res = import => panic!("the import returned before its input ended: {res:?}"),
				_ = kio::clock::sleep(Duration::from_secs(30)) => panic!("never announced"),
				identity = async {
					loop {
						use moq_net::announce::Event;
						if let Event::Present(announce) = announced.next().await.unwrap() {
							break announce.route.identity().clone();
						}
					}
				} => identity,
			}
		};
		tokio::io::AsyncWriteExt::write_all(&mut stdin, CLIP).await.unwrap();
		assert_eq!(next(&mut import).await, first);
		let broadcast = origin.consume().request("demo", None).await.unwrap();
		let mut catalogs = hang::catalog::Catalog::<ts::Ext>::subscribe(&broadcast).await.unwrap();
		let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
		let rate = catalog
			.ext
			.mpegts
			.mux_rate
			.expect("the first identity measured its rate");
		drop(catalogs);

		// The encoder restarts its clock and plays the clip again: a rewind, flagged.
		tokio::io::AsyncWriteExt::write_all(&mut stdin, &[&flag[..], HEAD].concat())
			.await
			.unwrap();
		assert_ne!(next(&mut import).await, first, "the new identity has its own identity");
		let broadcast = origin.consume().request("demo", None).await.unwrap();
		let mut catalogs = hang::catalog::Catalog::<ts::Ext>::subscribe(&broadcast).await.unwrap();
		let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
		assert!(catalog.echo.is_some(), "the new identity solicits feedback too");
		assert_eq!(
			catalog.ext.mpegts.mux_rate,
			Some(rate),
			"the new identity reuses the rate"
		);
		// Its first group is already out with the catalog.
		let (name, _) = catalog.video.renditions.iter().next().expect("a video rendition");
		let mut track = broadcast.track(name).unwrap().subscribe(None).await.unwrap();
		track
			.recv_group()
			.await
			.unwrap()
			.expect("the new identity's first group");
		drop(stdin);
		import.await.unwrap();
	}

	/// An unflagged rewind puts its leading PAT/PMT before the step. The replacement carries no
	/// program map over, so it starts at the source's next keyframe after the tables repeat. A
	/// live stitched export joins that first group, rather than waiting for a later one, and the
	/// old program drains through the cut.
	#[tokio::test(start_paused = true)]
	async fn a_stitched_republish_joins_the_first_group() {
		use mpeg2ts::pes::{PesPacketReader, ReadPesPacket};
		use mpeg2ts::ts::TsPacketReader;
		use std::task::Poll;

		const CLIP: &[u8] = include_bytes!("../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");
		let origin = moq_tokio::origin::spawn();
		let mut announced = origin.consume().announced();
		let publish = Publish::stdin(
			&origin,
			"demo",
			moq_net::Identity::random(),
			&PublishFormat::Ts { program: None },
			Default::default(),
		)
		.unwrap();
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("a stream source");
		};
		let mut identity = Identity {
			decoder,
			catalog,
			pending: None,
			control: None,
			broadcast: None,
			report: None,
		};
		let mut log = ts::stats::Log::default();
		let mut follower = None;
		let mut listed = false;
		let mut output = [Vec::new(), Vec::new()];
		for chunk in CLIP.iter().chain(CLIP).copied().collect::<Vec<_>>().chunks(8 * 188) {
			if let Some(republished) = feed(&mut identity.decoder, &mut identity.pending, chunk).unwrap() {
				identity
					.republished(&Sections::default(), republished, &mut log)
					.unwrap();
			}
			while let Some(event) = announced.try_next() {
				listed |= matches!(event, moq_net::announce::Event::Present(_));
			}
			if follower.is_none() && listed {
				let export = open_export(
					resolved(&origin, "demo").await,
					CatalogFormat::Hang,
					Duration::from_secs(1),
				)
				.await
				.unwrap();
				follower = Some(
					ts::Follower::new(export)
						.unwrap()
						.with_follow(Duration::from_secs(30))
						.with_stitch(true),
				);
			}
			if let Some(follower) = &mut follower {
				loop {
					match follower.poll_next(&kio::Waiter::noop()) {
						Poll::Ready(Ok(Some(frame))) => {
							output[follower.export().discontinuity() as usize].extend_from_slice(&frame.payload)
						}
						Poll::Ready(end) => panic!("a live feed ended: {end:?}"),
						Poll::Pending => break,
					}
				}
			}
			tokio::time::advance(Duration::from_micros(30_080)).await;
		}
		let Identity {
			decoder,
			mut catalog,
			control,
			broadcast,
			pending,
			report,
		} = identity;
		let decoder = decoder.finish().unwrap();
		catalog.finish().unwrap();
		drop((decoder, catalog, control, broadcast, pending, report));
		let mut follower = follower.unwrap();
		while let Some(frame) = follower.next().await.unwrap() {
			output[follower.export().discontinuity() as usize].extend_from_slice(&frame.payload);
		}
		assert_eq!(follower.export().discontinuity(), 1, "one program switch");
		let pictures = |bytes: &[u8]| {
			let mut reader = PesPacketReader::new(TsPacketReader::new(std::io::Cursor::new(bytes)));
			let mut pictures = Vec::new();
			while let Some(pes) = reader.read_pes_packet().unwrap() {
				if !pes.header.stream_id.is_video() {
					continue;
				}
				let mut payload = BytesMut::from(pes.data.as_slice());
				let mut nals = moq_mux::codec::annexb::NalIterator::new(&mut payload);
				// HEVC slices only: the export may repeat parameter sets at a keyframe.
				let mut slices = Vec::new();
				let mut keyframe = false;
				let mut all: Vec<_> = nals.by_ref().map(Result::unwrap).collect();
				all.extend(nals.flush().unwrap());
				for nal in all {
					let kind = (nal[0] >> 1) & 0x3f;
					if kind < 32 {
						keyframe |= (16..=23).contains(&kind);
						slices.push(nal);
					}
				}
				pictures.push((pes.header.pts.unwrap().as_u64(), keyframe, slices));
			}
			pictures
		};
		let source = pictures(CLIP);
		let keyframes: Vec<_> = source.iter().filter(|picture| picture.1).collect();
		assert!(
			keyframes.len() >= 2 && keyframes[0].2 != keyframes[1].2,
			"the clip has a second, distinct group"
		);
		let replacement = pictures(&output[1]);
		assert_eq!(
			replacement.first().map(|picture| &picture.2),
			Some(&keyframes[1].2),
			"the export joins the replacement's first group: the source's second keyframe"
		);
		// Compare picture bytes: Hang normalizes PTS to microseconds, which can lose a 90 kHz tick.
		assert_eq!(
			pictures(&output[0])
				.iter()
				.max_by_key(|picture| picture.0)
				.map(|picture| &picture.2),
			source.iter().max_by_key(|picture| picture.0).map(|picture| &picture.2),
			"the old program drains through the cut"
		);
	}

	/// Input that ends before declaring any track fails, rather than announcing a broadcast
	/// with nothing in it. These inputs hold only metadata (a PMT, an FLV header, an AUD)
	/// that configures no track.
	#[tokio::test(start_paused = true)]
	async fn an_import_with_no_track_fails_unannounced() {
		let tables = two_programs()[..3 * 188].to_vec();
		let flv_header = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
		let aud = vec![0, 0, 0, 1, 9, 0xf0];
		for (format, input) in [
			(PublishFormat::Ts { program: None }, Vec::new()),
			(PublishFormat::Ts { program: Some(1) }, tables),
			(PublishFormat::Flv, flv_header),
			(PublishFormat::H264, aud),
		] {
			let origin = moq_tokio::origin::spawn();
			let mut announced = origin.consume().announced();
			let publish = Publish::stdin(
				&origin,
				"demo",
				moq_net::Identity::random(),
				&format,
				Default::default(),
			)
			.unwrap();
			// A TS import announces through its own route.
			let pending = publish.route.clone().map(|route| Pending::new(route).unwrap());
			let Source::Stream { decoder, catalog } = publish.source else {
				panic!("expected a stream source");
			};
			let publication = Publication {
				pending,
				..Default::default()
			};
			let err = decode(decoder, catalog, &input[..], publication).await.unwrap_err();
			assert!(err.to_string().contains("declared"), "{err:#}");
			let event = kio::clock::timeout(Duration::from_secs(1), announced.next()).await;
			assert!(event.is_err(), "announced an empty broadcast: {event:?}");
		}
	}

	/// A PAT listing two programs, then one MP2 PES of each: program 1 on PID `0x61` at 1 s
	/// with fill bytes `0xAA`/`0xBB`, program 2 on PID `0x71` an hour later with `0xCC`/`0xDD`.
	pub(crate) fn two_programs() -> Vec<u8> {
		use mpeg2ts::es::StreamType;
		use mpeg2ts::ts::payload::{Pat, Pmt};
		use mpeg2ts::ts::{
			ContinuityCounter, EsInfo, Pid, ProgramAssociation, TransportScramblingControl, TsHeader, TsPacket,
			TsPacketWriter, TsPayload, VersionNumber, WriteTsPacket,
		};

		let write = |out: &mut Vec<u8>, pid: u16, payload: TsPayload| {
			let packet = TsPacket {
				header: TsHeader {
					transport_error_indicator: false,
					transport_priority: false,
					pid: Pid::new(pid).unwrap(),
					transport_scrambling_control: TransportScramblingControl::NotScrambled,
					continuity_counter: ContinuityCounter::default(),
				},
				adaptation_field: None,
				payload: Some(payload),
			};
			TsPacketWriter::new(out).write_ts_packet(&packet).unwrap();
		};
		let programs = [
			(1, 0x100, 0x61, 90_000, [0xAA, 0xBB]),
			(2, 0x200, 0x71, 3_601 * 90_000, [0xCC, 0xDD]),
		];

		let mut out = Vec::new();
		let pat = Pat {
			transport_stream_id: 1,
			version_number: VersionNumber::default(),
			table: programs
				.iter()
				.map(|&(program_num, pmt_pid, ..)| ProgramAssociation {
					program_num,
					program_map_pid: Pid::new(pmt_pid).unwrap(),
				})
				.collect(),
		};
		write(&mut out, Pid::PAT, TsPayload::Pat(pat));
		for &(program_num, pmt_pid, es_pid, ..) in &programs {
			let pmt = Pmt {
				program_num,
				pcr_pid: Some(Pid::new(es_pid).unwrap()),
				version_number: VersionNumber::default(),
				program_info: Vec::new(),
				es_info: vec![EsInfo {
					stream_type: StreamType::Mpeg1Audio,
					elementary_pid: Pid::new(es_pid).unwrap(),
					descriptors: Vec::new(),
				}],
			};
			write(&mut out, pmt_pid, TsPayload::Pmt(pmt));
		}
		for &(_, _, es_pid, pts, fills) in &programs {
			out.extend(mp2_pes_packet(es_pid, pts, fills));
		}
		out
	}

	/// One TS packet on `pid` holding a PES of two MP2 frames at `pts`, the second confirming
	/// the first so the legacy path publishes it.
	fn mp2_pes_packet(pid: u16, pts: u64, fills: [u8; 2]) -> Vec<u8> {
		let mut payload = Vec::new();
		for fill in fills {
			let mut frame = vec![0xFF, 0xF5, 0x18, 0xC0];
			frame.resize(72, fill);
			payload.extend(frame);
		}
		let mut pes = vec![0x00, 0x00, 0x01, 0xc0];
		let len = 3 + 5 + payload.len();
		pes.extend([(len >> 8) as u8, len as u8, 0x80, 0x80, 0x05]);
		pes.extend([
			0x21 | (((pts >> 30) & 0x07) << 1) as u8,
			(pts >> 22) as u8,
			0x01 | (((pts >> 15) & 0x7f) << 1) as u8,
			(pts >> 7) as u8,
			0x01 | ((pts & 0x7f) << 1) as u8,
		]);
		pes.extend(payload);

		let stuffing = 184 - 1 - pes.len();
		let mut packet = vec![0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x30, stuffing as u8];
		if stuffing > 0 {
			packet.push(0x00);
			packet.resize(5 + stuffing, 0xff);
		}
		packet.extend(pes);
		assert_eq!(packet.len(), 188);
		packet
	}

	/// Plain `import ts` refuses a multiplex, naming its programs and the flag that picks one.
	#[test]
	fn a_multiplex_is_refused_with_the_programs_and_the_flag() {
		let _clock =
			kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
		let (mut publish, _) = ts_stdin();
		let Source::Stream { decoder, .. } = &mut publish.source else {
			panic!("expected a stream source");
		};
		let err = format!("{:#}", decoder.decode_chunk(&two_programs()).unwrap_err());
		assert!(err.contains("--program") && err.contains("programs (1, 2)"), "{err}");
	}

	/// Read the first frame of a verbatim track back as raw bytes.
	async fn read_frame(consumer: &moq_net::broadcast::Consumer, name: &str) -> Vec<u8> {
		let track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
		let mut reader = Consumer::new(track, Wire::legacy(moq_mux::container::Kind::Data));
		let frame = kio::clock::timeout(Duration::from_secs(1), next_frame(&mut reader))
			.await
			.expect("verbatim read timed out");
		frame.payload.to_vec()
	}

	/// The next frame, passing over gaps and ends.
	async fn next_frame<C: moq_mux::container::Container>(reader: &mut Consumer<C>) -> moq_mux::container::Frame
	where
		C::Error: std::fmt::Debug,
	{
		loop {
			let read = reader.read().await.unwrap().expect("a published frame");
			if let moq_mux::container::Read::Frame { frame, .. } = read {
				return frame;
			}
		}
	}
}
