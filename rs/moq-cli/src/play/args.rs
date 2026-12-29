//! The `play` verb's command-line surface.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use moq_mux::catalog::CatalogFormat;

use crate::subscribe::{CatalogFormatArg, Mode, SelectArgs};

use moq_mux::container::DELAY_MAX;

/// How far playback trails the live edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delay {
	/// Follow the larger of the audio and video estimates.
	Auto,
	/// Held at exactly this.
	Fixed(Duration),
}

impl FromStr for Delay {
	type Err = humantime::DurationError;

	fn from_str(value: &str) -> Result<Self, Self::Err> {
		match value {
			"auto" => Ok(Self::Auto),
			value => humantime::parse_duration(value).map(Self::Fixed),
		}
	}
}

impl fmt::Display for Delay {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Auto => f.write_str("auto"),
			Self::Fixed(delay) => humantime::format_duration(*delay).fmt(f),
		}
	}
}

/// Where to present decoded video.
#[derive(usage_rs::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Render {
	#[default]
	Window,
	Terminal,
	Kitty,
	Halfblock,
}

/// The channels `--output-audio` mixes to.
#[derive(usage_rs::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channels {
	Mono,
	Stereo,
}

/// Play one MoQ broadcast in a window, in a terminal, or through a speaker alone.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Args {
	/// Publish viewer feedback under this name when the watched catalog solicits it.
	///
	/// Deprecated: 0.23.0 replaces `.echo` broadcasts with feedback over `LISTEN`/`PUBLISH`.
	#[usage(long, value_name = "NAME")]
	pub echo: Option<crate::report::EchoName>,
	/// Catalog format, detected from the broadcast suffix when omitted.
	#[usage(long, value_enum)]
	pub catalog_format: Option<CatalogFormatArg>,

	/// How far playback trails the live edge: `auto`, or a fixed duration.
	///
	/// The first video picture appears immediately while the buffer fills. Paced playback
	/// then trails the live edge by this delay. `auto` measures how unevenly audio and
	/// video arrive and follows the larger target, giving bursty streams a buffer deep
	/// enough to play through bursts. A duration fixes the delay and sets the video
	/// staleness budget. Audio also waits for the configured stretch window. The
	/// speaker holds the delay, with a 50ms floor under it, so a smaller value than that
	/// does not reach the picture either.
	#[usage(long, default = "auto")]
	pub delay: Delay,

	/// Minimum automatic playback delay. Requires `--delay auto` and must be at most 10s.
	#[usage(long, value_name = "DURATION")]
	pub delay_min: Option<moq_tokio::cli::Duration>,

	/// Maximum automatic playback delay. Requires `--delay auto` and must be at most 10s.
	/// A cap can skip media that arrives too late for the configured schedule.
	#[usage(long, value_name = "DURATION")]
	pub delay_max: Option<moq_tokio::cli::Duration>,

	/// How far audio may trail the clock before it skips onto it, or `0` to turn the time stretch off.
	///
	/// After a stall, audio slows down and falls behind the clock rather than dropping what
	/// arrives late, then speeds up until it is back on it; audio that trails by more than this
	/// skips onto the clock, as video does. Zero plays received audio unaltered: late audio is
	/// skipped, an underrun is silence, and drift against the publisher's clock is corrected by
	/// a small skip or pad. Video stays on the clock either way.
	#[usage(long, default = "200ms")]
	pub stretch: moq_tokio::cli::Duration,

	/// How far future media may arrive ahead of playback without advancing the clock.
	///
	/// Set it for media published faster than real time, such as a text-to-speech burst, so it
	/// plays from the start at normal speed instead of skipping to the newest frame. It adds no
	/// startup delay. Leave it at zero for live streams.
	#[usage(long, default = "0")]
	pub lookahead: moq_tokio::cli::Duration,

	/// Video output. Terminal detects Kitty graphics and otherwise draws truecolor half-blocks.
	///
	/// A window, and sound with any output, need a build with the `play` feature.
	#[usage(long, value_enum, default = "window")]
	pub render: Render,

	/// Rendition selection by track name or codec.
	#[usage(flatten)]
	pub select: SelectArgs,

	/// Write what played to this file as NDJSON.
	///
	/// Through the speaker, one JSON sample every 250ms: the playhead, the playout target, the
	/// render quanta the speaker played and how many were quiet, the received audio trimmed
	/// and accelerated away, and the gaps and stalls since the line before, in the metric
	/// schema of `test/audio-quality`, whose analyzer reduces it to underruns, trims, and
	/// silence. Audio only, so it needs `--video off`.
	///
	/// With `--output-video` or `--output-audio`, the shared metrics envelope carries one `frame` line per picture written (its
	/// index, PTS, presentation time on the wall clock and on a monotonic clock from the start
	/// of playback, and the width and height it was decoded at, before any scaling) and a final
	/// `summary` line: the transport, version, and peer's implementation, the catalog's clock,
	/// each medium's rendition, codec, decoder, and counts, every video rendition the player
	/// switched to, and the audio skipped, sped up, and run dry.
	#[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath, extensions("ndjson"))]
	pub metrics: Option<PathBuf>,

	/// Write every picture to this YUV4MPEG2 file as it is presented, instead of showing it.
	///
	/// Needs no display. The file holds one size, the largest rendition playback may switch to,
	/// and pictures of any other are stretched to it; `--metrics` records the size each was
	/// decoded at. Pick one rendition with `--video-name` to capture it alone. Without this,
	/// video is not played.
	#[usage(long, value_name = "Y4M", value_hint = usage_rs::ValueHint::FilePath, extensions("y4m"))]
	pub output_video: Option<PathBuf>,

	/// Write the audio to this 48 kHz 16-bit WAV file as it plays, instead of a speaker.
	///
	/// Needs no audio device. The file runs from the player's start, silence included, so its
	/// timeline is the player's clock. Without it alongside `--output-video`, audio is not played.
	#[usage(long, value_name = "WAV", value_hint = usage_rs::ValueHint::FilePath, extensions("wav"))]
	pub output_audio: Option<PathBuf>,

	/// The channels `--output-audio` mixes every rendition to: `stereo` unless set.
	#[usage(long, value_enum)]
	pub output_audio_channels: Option<Channels>,

	/// The video decoder: `auto` (hardware first), `hardware`, `software`, or a
	/// backend name like `nvdec`, `vaapi`, or `kodecs-h264`.
	///
	/// `software` decodes H.264, plus VP8 and VP9 in a build with the `vpx` feature. H.265 and
	/// AV1 have no software decoder. Software ignores `--vaapi-device` and `--v4l2-decoder`.
	#[usage(long, default = "auto")]
	pub decoder: String,

	/// The render node the decoder opens, such as `/dev/dri/renderD129`: VA-API
	/// opens it, and NVDEC the NVIDIA GPU behind it. Defaults to the first that
	/// encodes, decodes, and scales. Linux only.
	#[usage(long, env = "MOQ_VAAPI_DEVICE", value_hint = usage_rs::ValueHint::FilePath, conflicts = "--v4l2-decoder")]
	pub vaapi_device: Option<std::path::PathBuf>,

	/// The V4L2 M2M decoder node, such as `/dev/video10`. Defaults to the first
	/// that decodes H.264. Linux only.
	#[usage(long, env = "MOQ_V4L2_DECODER", value_hint = usage_rs::ValueHint::FilePath)]
	pub v4l2_decoder: Option<std::path::PathBuf>,
}

impl Args {
	pub(crate) fn catalog_format(&self, broadcast: &str) -> CatalogFormat {
		self.catalog_format
			.map(Into::into)
			.or_else(|| CatalogFormat::detect(broadcast))
			.unwrap_or_default()
	}

	/// The fixed playout delay, or `None` to estimate it.
	fn fixed_delay(&self) -> Option<Duration> {
		match self.delay {
			Delay::Auto => None,
			Delay::Fixed(delay) => Some(delay),
		}
	}

	/// Whether playback writes files rather than opening devices.
	pub(crate) fn files(&self) -> bool {
		self.output_video.is_some() || self.output_audio.is_some()
	}

	/// The PCM `--output-audio` pulls and writes.
	pub(super) fn format(&self) -> moq_watch::audio::Format {
		let mut format = moq_watch::audio::Format::default();
		format.layout = match self.output_audio_channels {
			Some(Channels::Mono) => moq_audio::Layout::Mono,
			Some(Channels::Stereo) | None => moq_audio::Layout::Stereo,
		};
		format
	}

	/// The player these flags ask for, decoding video as `output` asks and playing audio to
	/// `audio`, within `viewers`' slice of the receive estimate.
	pub(super) fn config(
		&self,
		output: moq_video::Output,
		audio: moq_watch::audio::Output,
		viewers: Option<moq_net::bandwidth::Viewers>,
	) -> moq_watch::Config {
		let mut config = moq_watch::Config::new(audio);
		config.delay = match self.delay {
			Delay::Auto => moq_watch::Delay::Auto {
				min: self.delay_min.map(Into::into),
				max: self.delay_max.map(Into::into),
			},
			Delay::Fixed(delay) => moq_watch::Delay::Fixed(delay),
		};
		config.stretch = self.stretch.into();
		config.lookahead = self.lookahead.into();
		config.catalog = self.catalog_format.map(Into::into);
		let mut select = self.select.clone();
		// Playing into files plays only what is written.
		if self.files() {
			if self.output_video.is_none() {
				select.video = Some(Mode::Off);
			}
			if self.output_audio.is_none() {
				select.audio = Some(Mode::Off);
			}
		}
		config.select = select.selection(None);
		// A renderer refuses a GPU surface it cannot import, so the decoder downloads
		// those instead, all of them on a device that imports none.
		config.video.output = output;
		config.video.backend = crate::decoder(&self.decoder);
		config.video.device = crate::device(&self.vaapi_device, &self.v4l2_decoder);
		config.viewers = viewers;
		config
	}

	pub(crate) fn terminal(&self) -> bool {
		self.render != Render::Window && self.select.video != Some(Mode::Off)
	}

	/// Refuse playback this build has no device for.
	pub(crate) fn supported(&self) -> anyhow::Result<()> {
		if cfg!(feature = "play") || self.files() {
			return Ok(());
		}
		let terminal = cfg!(feature = "play-terminal");
		anyhow::ensure!(
			terminal && self.terminal(),
			"this `moq` was built without a window or speaker (the `play` feature): pass {}--output-video or --output-audio",
			if terminal { "--render terminal, " } else { "" }
		);
		if let Some(flag) = self.select.audio_flag() {
			anyhow::bail!("{flag} needs a speaker, and this `moq` was built without one (the `play` feature)");
		}
		Ok(())
	}

	/// Reject a codec the local decoders can't open.
	///
	/// The selection flags are shared with the stdout exports, which pass bytes
	/// through and so accept every codec the catalog can name. Asking for one of
	/// those here would filter the catalog down to a rendition that then fails to
	/// decode, leaving a blank window rather than an error.
	pub fn validate(&self) -> anyhow::Result<()> {
		use crate::subscribe::VideoCodecArg;
		use moq_video::decode::{Backend, NAMES};

		self.select.validate()?;
		anyhow::ensure!(
			self.select.text_name.is_none(),
			"playback shows no text; remove --text-name"
		);
		anyhow::ensure!(
			self.render == Render::Window || self.select.video != Some(Mode::Off),
			"terminal rendering conflicts with --video off"
		);
		anyhow::ensure!(
			self.metrics.is_none() || self.files() || self.select.video == Some(Mode::Off),
			"--metrics needs audio-only playback (pass --video off) or file output (--output-video, --output-audio)"
		);
		anyhow::ensure!(
			!self.files() || self.render == Render::Window,
			"--render conflicts with --output-video and --output-audio"
		);
		anyhow::ensure!(
			self.output_video.is_none() || self.select.video != Some(Mode::Off),
			"--output-video conflicts with --video off"
		);
		anyhow::ensure!(
			self.output_audio.is_none() || self.select.audio != Some(Mode::Off),
			"--output-audio conflicts with --audio off"
		);
		anyhow::ensure!(
			self.output_audio_channels.is_none() || self.output_audio.is_some(),
			"--output-audio-channels needs --output-audio"
		);

		anyhow::ensure!(
			cfg!(feature = "vpx") || !matches!(self.select.video_codec, Some(VideoCodecArg::Vp8 | VideoCodecArg::Vp9)),
			"`play` was built without the `vpx` feature, so it cannot decode vp8 or vp9; pass --video-codec h264, h265, or av1"
		);
		// The player skips video it cannot decode while it has audio to play, so a decoder that
		// can never open is refused here.
		match crate::decoder(&self.decoder) {
			Backend::Named(name) => anyhow::ensure!(
				NAMES.contains(&name.as_str()),
				"unknown --decoder `{name}`: expected auto, hardware, software, or one of {}",
				NAMES.join(", ")
			),
			Backend::Software => anyhow::ensure!(
				!matches!(self.select.video_codec, Some(VideoCodecArg::H265 | VideoCodecArg::Av1)),
				"--decoder software cannot decode h265 or av1, which need hardware"
			),
			_ => {}
		}
		// The delay is the speaker's ring depth, so a value it cannot hold is
		// refused here rather than after the pipeline has opened a device.
		anyhow::ensure!(
			self.fixed_delay().is_none_or(|delay| delay <= DELAY_MAX),
			"--delay must be at most {DELAY_MAX:?}; it is the depth the speaker buffers"
		);
		anyhow::ensure!(
			matches!(self.delay, Delay::Auto) || (self.delay_min.is_none() && self.delay_max.is_none()),
			"--delay-min and --delay-max require --delay auto"
		);
		let min = self.delay_min.map(Duration::from);
		let max = self.delay_max.map(Duration::from);
		anyhow::ensure!(
			min.is_none_or(|min| min <= DELAY_MAX) && max.is_none_or(|max| max <= DELAY_MAX),
			"--delay-min and --delay-max must be at most {DELAY_MAX:?}"
		);
		anyhow::ensure!(
			min.zip(max).is_none_or(|(min, max)| min <= max),
			"--delay-min must not exceed --delay-max"
		);
		Ok(())
	}
}

#[cfg(test)]
mod test;
