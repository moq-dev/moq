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

/// Play one MoQ broadcast in a window, in a terminal, or through a speaker alone.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Args {
	/// Publish viewer feedback under this name when the watched catalog solicits it.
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

	/// How far audio may trail the clock before it skips onto it, or `0` to turn the time stretch off.
	///
	/// After a stall, audio slows down and falls behind the clock rather than dropping what
	/// arrives late, then speeds up until it is back on it; audio that trails by more than this
	/// skips onto the clock, as video does. Zero plays received audio unaltered: late audio is
	/// skipped, an underrun is silence, and drift against the publisher's clock is corrected by
	/// a small skip or pad. Video stays on the clock either way.
	#[usage(long, default = "200ms")]
	pub stretch: moq_tokio::cli::Duration,

	/// Video output. Terminal detects Kitty graphics and otherwise draws truecolor half-blocks.
	#[usage(long, value_enum, default = "window")]
	pub render: Render,

	/// Rendition selection by track name or codec.
	#[usage(flatten)]
	pub select: SelectArgs,

	/// Write what the speaker played to this file, one JSON sample per line every 250ms.
	///
	/// Each line has the playhead, the playout target, the render quanta the speaker played
	/// and how many were quiet, the received audio trimmed and accelerated away, and the gaps
	/// and stalls since the line before, in the metric schema of `test/audio-quality`, whose
	/// analyzer reduces it to underruns, trims, and silence. Audio only, so it needs
	/// `--video off`.
	#[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath, extensions("ndjson"))]
	pub metrics: Option<PathBuf>,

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

	/// The player these flags ask for, decoding video as `output` asks and playing audio
	/// through `speaker`, within `viewers`' slice of the receive estimate.
	#[cfg(feature = "play")]
	pub(super) fn config(
		&self,
		output: moq_video::Output,
		speaker: moq_watch::audio::Speaker,
		viewers: Option<moq_net::bandwidth::Viewers>,
	) -> moq_watch::Config {
		let mut config = moq_watch::Config::new(moq_watch::audio::Output::Speaker(speaker));
		config.delay = match self.delay {
			Delay::Auto => moq_watch::Delay::Auto,
			Delay::Fixed(delay) => moq_watch::Delay::Fixed(delay),
		};
		config.stretch = self.stretch.into();
		config.catalog = self.catalog_format.map(Into::into);
		config.select = self.select.selection(None);
		// A renderer refuses a GPU surface it cannot import, so the decoder downloads
		// those instead, all of them on a device that imports none.
		config.video.output = output;
		config.video.device = crate::device(&self.vaapi_device, &self.v4l2_decoder);
		config.viewers = viewers;
		config
	}

	pub(crate) fn terminal(&self) -> bool {
		self.render != Render::Window && self.select.video != Some(Mode::Off)
	}

	/// Reject a codec the local decoders can't open.
	///
	/// The selection flags are shared with the stdout exports, which pass bytes
	/// through and so accept every codec the catalog can name. Asking for one of
	/// those here would filter the catalog down to a rendition that then fails to
	/// decode, leaving a blank window rather than an error.
	pub fn validate(&self) -> anyhow::Result<()> {
		use crate::subscribe::VideoCodecArg;

		self.select.validate()?;
		anyhow::ensure!(
			self.render == Render::Window || self.select.video != Some(Mode::Off),
			"terminal rendering conflicts with --video off"
		);
		anyhow::ensure!(
			self.metrics.is_none() || self.select.video == Some(Mode::Off),
			"--metrics needs audio-only playback: pass --video off"
		);

		anyhow::ensure!(
			cfg!(feature = "vpx") || !matches!(self.select.video_codec, Some(VideoCodecArg::Vp8 | VideoCodecArg::Vp9)),
			"`play` was built without the `vpx` feature, so it cannot decode vp8 or vp9; pass --video-codec h264, h265, or av1"
		);
		// The delay is the speaker's ring depth, so a value it cannot hold is
		// refused here rather than after the pipeline has opened a device.
		anyhow::ensure!(
			self.fixed_delay().is_none_or(|delay| delay <= DELAY_MAX),
			"--delay must be at most {DELAY_MAX:?}; it is the depth the speaker buffers"
		);
		Ok(())
	}
}

#[cfg(test)]
mod test;
