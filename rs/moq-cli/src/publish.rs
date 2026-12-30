use anyhow::Context;
use moq_mux::container::{flv, fmp4, mp4, ts};

mod file;
mod sniff;
pub(crate) mod testsrc;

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
	/// AV1 (Linux only: VA-API, or V4L2 on a Jetson Orin).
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

/// When a captured or generated medium produces a track.
#[derive(usage_rs::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
	/// Encode for the whole publish.
	On,
	/// Encode only while subscribed. Captured video captures only then too; captured audio
	/// keeps capturing and retains raw PCM up to `--max-age`, encoding it once subscribed.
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
	#[usage(long, conflicts = "--software", value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub hardware: Option<bool>,

	/// Force the software encoder (openh264 or kodecs-h264 when built in).
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub software: Option<bool>,

	/// Audio bitrate ceiling in bits per second (Opus). Capture adapts below this ceiling when
	/// the uplink grant is constrained. Raw-file publishing keeps a fixed target. Omit for the
	/// codec default.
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
		if self.software.unwrap_or_default() {
			moq_video::encode::Backend::Software
		} else if self.hardware.unwrap_or_default() {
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

	/// Capture a whole display, by the id `moq devices` reports on macOS,
	/// Windows, or X11. Bare `--display` captures the main display, or on
	/// Wayland opens the system portal picker (requires the `pipewire`
	/// feature), which a source picked earlier skips until its grant in
	/// `$XDG_STATE_HOME/moq/portal/` is deleted.
	#[usage(long, group = "video-source", alias = "screen")]
	pub display: Option<Option<String>>,

	/// Capture a single window, by the id `moq devices` reports on macOS,
	/// Windows, or X11. Bare `--window` opens the Linux system portal picker
	/// (requires the `pipewire` feature); no window id is needed. A window
	/// picked earlier skips it until its grant in `$XDG_STATE_HOME/moq/portal/`
	/// is deleted.
	#[usage(long, group = "video-source")]
	pub window: Option<Option<String>>,

	/// Capture every window of an application, by the app id `moq devices`
	/// reports (a bundle id, or the executable's path for an unbundled app).
	/// Windows opened later are included. macOS only.
	#[usage(long, group = "video-source")]
	pub app: Option<String>,

	/// Hide the mouse cursor. Display/window/app capture only.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub no_cursor: Option<bool>,

	/// Do not publish the on-demand JPEG thumbnail rendition.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub no_thumbnail: Option<bool>,

	/// Preferred capture width in pixels. Cameras keep the nearest supported
	/// mode without stretching the picture to the requested size.
	#[usage(long)]
	pub width: Option<u32>,

	/// Preferred capture height in pixels, subject to the same limits as --width.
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
	#[usage(long, group = "audio-source", value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub system_audio: Option<bool>,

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
	#[usage(long = "no-video", hide = true, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	no_video: Option<bool>,

	/// The released spelling of `--audio off`.
	#[usage(long = "no-audio", hide = true, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	no_audio: Option<bool>,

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
	#[usage(long = "loop", value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub looping: Option<bool>,

	/// Wait for a subscriber before pacing the files, rather than encoding from startup.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub demand: Option<bool>,

	/// Write versioned newline-delimited playback metrics, including the exact start instant and a
	/// final summary record.
	#[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath, extensions("ndjson"))]
	pub metrics: Option<std::path::PathBuf>,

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
/// Test source options: scrolling color bars under a UTC wall clock and frame counter, and a
/// 440 Hz beep on every second, with no file or device.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct TestsrcArgs {
	/// Picture width in pixels, an even number.
	#[usage(long, default = "1280")]
	pub width: u32,

	/// Picture height in pixels, an even number.
	#[usage(long, default = "720")]
	pub height: u32,

	/// Pictures per second. An encoder that can't keep up skips some.
	#[usage(long, default = "30")]
	pub fps: u32,

	/// Maximum video bitrate in bits per second. Omit to derive one from the resolution.
	///
	/// When publishing to a relay, the encoder backs off below this while the uplink is
	/// congested and climbs back afterwards; it never encodes above it.
	#[usage(long)]
	pub bitrate: Option<u64>,

	/// Finish the broadcast after this long rather than publishing until stopped.
	#[usage(long)]
	pub duration: Option<moq_tokio::cli::Duration>,

	/// Wait for a subscriber before starting, then encode video only while watched.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub demand: Option<bool>,

	/// The beep: on encodes it for the whole publish; demand only while subscribed; off
	/// publishes no audio.
	#[usage(long, value_enum, default = "on")]
	pub audio: Mode,
}

impl TestsrcArgs {
	/// Refuse a picture no encoder takes and a source with nothing in it.
	pub(crate) fn validate(&self) -> anyhow::Result<()> {
		let max = crate::y4m::MAX_SIDE;
		for (flag, side) in [("--width", self.width), ("--height", self.height)] {
			anyhow::ensure!(
				(2..=max).contains(&side) && side % 2 == 0,
				"{flag} {side} must be even and at most {max}"
			);
		}
		moq_video::FrameRate::new(self.fps, 1).context("invalid --fps")?;
		anyhow::ensure!(self.bitrate != Some(0), "--bitrate must be above zero");
		anyhow::ensure!(
			self.duration
				.is_none_or(|duration| !std::time::Duration::from(duration).is_zero()),
			"--duration must be above zero"
		);
		Ok(())
	}
}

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
	/// Pace files or a test pattern into the encoders, as [`Self::Capture`] does a camera and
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
		lifecycle: crate::metrics::Lifecycle,
	) -> anyhow::Result<Self> {
		Self::paced(route, file::Files::open(args, bandwidth, lifecycle)?, max_age)
	}

	/// Build a publisher pacing a generated test pattern and beep into the native encoders.
	pub fn testsrc(
		route: moq_net::origin::Route,
		args: &TestsrcArgs,
		bandwidth: moq_net::bandwidth::Allocator,
		max_age: Option<std::time::Duration>,
	) -> anyhow::Result<Self> {
		Self::paced(route, file::Files::testsrc(args, bandwidth)?, max_age)
	}

	/// Build a publisher pacing `files` into the native encoders.
	fn paced(
		route: moq_net::origin::Route,
		files: file::Files,
		max_age: Option<std::time::Duration>,
	) -> anyhow::Result<Self> {
		let mut broadcast = route.broadcast().clone();
		let config = moq_mux::catalog::Config::default().with_max_age(max_age);
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config)?;
		let files = Box::new(files);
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
					lifecycle: files.metrics_lifecycle(),
				};
				crate::boxed(|| publish.run(*files, gate, stop)).await
			}
		}
	}
}

/// What a paced source publishes onto, and how it ends.
struct Files {
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer,
	report: Option<crate::report::Stats>,
	linger: std::time::Duration,
	lifecycle: crate::metrics::Lifecycle,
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
			lifecycle,
		} = self;
		// Held until the encoders have registered their renditions, so the first catalog lists them.
		let publish = crate::boxed(|| files.run(&broadcast, &catalog, &stop, gate));
		let (finished, mut metrics) = match report.as_mut() {
			Some(report) => tokio::select! {
				finished = publish => finished,
				never = report.run() => match never {},
			},
			None => publish.await,
		}?;
		if let Some(report) = &mut report {
			report.finish();
		}
		if let Err(error) = catalog.finish() {
			if let Some(metrics) = &mut metrics {
				let _ = metrics.finish("error");
			}
			return Err(error.into());
		}
		if stop.is_stopped() {
			if let Some(metrics) = &mut metrics {
				metrics.finish(lifecycle.status(&Ok(())))?;
			}
			return Ok(());
		}
		tracing::info!(?linger, "source ended; serving the finished broadcast");
		let tail = moq_mux::Linger::new([broadcast], (finished, catalog, report), linger);
		crate::moq::until_stopped(&stop, tail.wait()).await;
		if let Some(metrics) = &mut metrics {
			metrics.finish(lifecycle.status(&Ok(())))?;
		}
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
	// advertised clock, so HLS wall times match the mapping on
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
		if self.no_video.is_some() {
			found.flag("--no-video", None, "--video off");
		}
		if self.no_audio.is_some() {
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
		self.microphone.is_some() || self.system_audio.unwrap_or_default() || self.app_audio.is_some()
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
		config.cursor = match self.no_cursor.unwrap_or_default() {
			true => moq_video::capture::Cursor::Hidden,
			false => moq_video::capture::Cursor::Drawn,
		};
		Ok(config)
	}

	fn video_capture(&self, bandwidth: moq_net::bandwidth::Allocator) -> anyhow::Result<moq_video::encode::Capture> {
		let mut options = moq_video::encode::Capture::new(self.video_config()?);
		options.encode.config.bitrate = self.encode.bitrate.map(moq_net::bandwidth::Rate::from_bps);
		options.encode.config.codec = self.encode.codec.into();
		options.encode.config.backend = self.encode.backend();
		options.encode.bandwidth = bandwidth;
		options.on_demand = self.video == Mode::Demand;
		options.encode.device = crate::device(&self.encode.vaapi_device, &self.encode.v4l2_encoder);
		options.renditions = self.encode.renditions.clone();
		options.thumbnail = !self.no_thumbnail.unwrap_or_default();
		Ok(options)
	}

	#[cfg(feature = "capture")]
	/// The audio source named by the flags, defaulting to the default
	/// microphone. The `audio-source` arg group makes these mutually exclusive.
	fn audio_source(&self) -> moq_audio::capture::Source {
		use moq_audio::capture::Source;

		if self.system_audio.unwrap_or_default() {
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
pub(crate) mod tests;
