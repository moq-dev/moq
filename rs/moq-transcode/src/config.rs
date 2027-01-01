//! Transcoder configuration: the rung ladder and catalog wiring.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use moq_net::path::Relative;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::Ladder;

/// An audio target offered for each language and label in the source catalog.
/// AAC uses the platform encoder on macOS and Windows, and a pure-Rust one elsewhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioRung {
	/// Output codec.
	pub codec: moq_audio::encode::Codec,
	/// Target bits per second, or the encoder's default.
	pub bitrate: Option<moq_net::bandwidth::Rate>,
	/// Mono or stereo. By default keep mono and downmix wider sources to stereo.
	pub layout: Option<moq_audio::Layout>,
}

impl AudioRung {
	/// Use the codec's default bitrate and follow the source channel count up to stereo.
	pub fn new(codec: moq_audio::encode::Codec) -> Self {
		Self {
			codec,
			..Self::default()
		}
	}
}

/// Transcoder configuration for [`run`](crate::run).
///
/// `#[non_exhaustive]`: build via `Config::default()` and set fields, so future
/// knobs don't break callers.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// Offer JPEG previews from the shared video decode on demand. Off by default.
	pub thumbnail: bool,

	/// Candidate output renditions, lowest first. Never upscale. A source cheaper than a
	/// smaller rung scales every smaller rung's bitrate down by one factor, so each stays below
	/// the source's and above the next smaller one's, and drops those left under 32 kb/s. The
	/// scale follows the source in coarse steps, so a small change in its bitrate renames no
	/// rung. At equal size a rung must undercut a known source bitrate or convert fields to
	/// progressive video. A [codec fallback](Self::codec_fallback) skips both rules.
	///
	/// The surviving ladder is still ascending. Build it with [`Ladder::new`](crate::Ladder::new), which
	/// takes the rungs in any order and refuses an ambiguous ladder.
	pub ladder: Ladder,

	/// Whether rungs whose codec differs from the source are fallbacks for players that cannot
	/// decode the source. Fallbacks are kept at the source's size and any bitrate and ranked one
	/// [preference](hang::catalog::VideoConfig::preference) below the source.
	pub codec_fallback: bool,

	/// Distinct audio targets, empty by default. With [`Self::source`], a source of the
	/// same language, label and codec serves a target if it also meets any requested
	/// layout and bitrate cap.
	pub audio: Vec<AudioRung>,

	/// Where the source broadcast lives relative to the output broadcast, e.g.
	/// `"."` when the output is published at `<source>/transcode.hang`. When
	/// set, the derivative catalog references the source renditions (all video
	/// and audio) through this path so players fetch them from the source
	/// directly. `None` omits them from the derivative catalog.
	pub source: Option<Relative>,

	/// The source decoder.
	pub decoder: Decoder,

	/// Filter the source once before scaling any rung, preserving frame rate and timestamps.
	pub deinterlace: crate::Deinterlace,

	/// The rung encoders.
	pub encoder: Encoder,

	/// Native output keeps frames on the GPU when the decoder, filters and
	/// scaler support it. CPU output downloads at the decoder and scales on the CPU.
	pub output: moq_video::Output,

	/// How long each rung holds its encoder, on demand by default.
	pub lifecycle: Lifecycle,
}

/// When rungs open and close their encoders.
///
/// A rung whose last live viewer leaves finishes its open group, aborting it after eight seconds
/// without a decoded frame, then releases its share of the source decode.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Lifecycle {
	/// Open an encoder when a rung gains demand and close it once demand ends.
	OnDemand {
		/// How long each audio or video rung keeps encoding after live demand ends, for returning
		/// demand to reuse. [`crate::active::Rendition::frames`] includes video encoded meanwhile.
		linger: Duration,
	},

	/// [`Self::OnDemand`] without a linger, on a budget of video encoder sessions. A hardware
	/// encoder refuses sessions past a device limit, which a device shared with other work
	/// reaches sooner, so past the budget an encoder waits for one to close instead.
	Limited(Sessions),

	/// Keep each video rung's encoder open while the rung has no demand, so a viewer rarely waits
	/// for one. They open one at a time once the ladder is published, and close as their rungs
	/// retire. Fetched groups and audio still open their own.
	///
	/// Each costs an idle hardware session, so leave room on the device for every rung of every
	/// source, and one more to probe a new rung. Past that limit, encoders open on demand, and a
	/// ladder following a source change closes an idle encoder of its own to probe with.
	Warm {
		/// As in [`Self::OnDemand`]: how long a rung keeps encoding, not how long its encoder
		/// stays open.
		linger: Duration,
	},
}

impl Default for Lifecycle {
	/// On demand, without a linger.
	fn default() -> Self {
		Self::OnDemand { linger: Duration::ZERO }
	}
}

impl Lifecycle {
	/// How long a rung keeps encoding after live demand ends.
	pub(crate) fn linger(&self) -> Duration {
		match self {
			Self::OnDemand { linger } | Self::Warm { linger } => *linger,
			Self::Limited(_) => Duration::ZERO,
		}
	}

	/// The budget video encoders share, if any.
	pub(crate) fn sessions(&self) -> Option<&Sessions> {
		match self {
			Self::Limited(sessions) => Some(sessions),
			Self::OnDemand { .. } | Self::Warm { .. } => None,
		}
	}

	/// Whether idle video rungs keep their encoders.
	pub(crate) fn is_warm(&self) -> bool {
		matches!(self, Self::Warm { .. })
	}
}

/// Which implementation decodes the source, and on what hardware.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Decoder {
	/// The decoder implementation. The default prefers hardware and falls back to
	/// software (H.264 only; H.265 sources need a hardware decoder).
	pub backend: moq_video::decode::Backend,

	/// The hardware it opens; see [`decode::Config::device`](moq_video::decode::Config::device).
	/// Name the encoders' device too, so a decoded frame reaches them without a copy.
	pub device: moq_video::Device,

	/// Idle hardware decoders shared by every transcoder whose config holds a clone: each
	/// transcoder adds one per source track it moves to while there is room, and its decoder
	/// goes back when nobody watches. `None` (the default) creates a decoder whenever a rung
	/// gains demand.
	pub pool: Option<moq_video::decode::Pool>,
}

/// Which implementation encodes the rungs, and on what hardware.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Encoder {
	/// The encoder implementation. The default prefers hardware (NVENC on Linux, VideoToolbox on
	/// macOS, Media Foundation on Windows) and falls back to software for H.264 when a software
	/// encoder feature (`openh264` or `kodecs-h264-encode`) is enabled.
	pub backend: moq_video::encode::Backend,

	/// The hardware it opens; see [`encode::Config::device`](moq_video::encode::Config::device).
	pub device: moq_video::Device,

	/// The quantizers every rung's rate control may pick between; see
	/// [`encode::Config::qp`](moq_video::encode::Config::qp). The default keeps each backend's
	/// own floor and no ceiling.
	///
	/// A ceiling lets a rung spend past the bitrate the catalog advertises for it, which is its
	/// ladder bitrate or [less under a cheaper source](Config::ladder). A player choosing a
	/// rendition, and the ladder keeping smaller rungs below the source, compare only that
	/// advertised number, so a rung with a ceiling can still cost more than its source.
	///
	/// [`Transcoder::new`](crate::Transcoder::new) refuses bounds no encoder opens with.
	pub qp: moq_video::encode::Qp,
}

impl Config {
	/// The source decoder: the configured implementation and device,
	/// delivering frames where the resize expects them, at native size.
	pub(crate) fn decoder(&self) -> moq_video::decode::Config {
		let mut decoder = moq_video::decode::Config::new();
		decoder.backend = self.decoder.backend.clone();
		decoder.output = self.output;
		decoder.deinterlace = self.deinterlace;
		decoder.device = self.decoder.device.clone();
		decoder.pool = self.decoder.pool.clone();
		decoder
	}

	/// The encoder for `rung`: its size, frame rate (30 fps when the source advertises none),
	/// bitrate, codec and declared colour, on the configured implementation, device and quantizers, scaling
	/// frames into the configured output on that same device.
	pub(crate) fn encoder(&self, rung: &crate::catalog::Resolved) -> moq_video::encode::Config {
		let framerate = rung.framerate.unwrap_or(moq_video::FrameRate::new(30, 1).unwrap());
		let mut encoder = moq_video::encode::Config::new(rung.size.width, rung.size.height, framerate);
		encoder.bitrate = Some(rung.bitrate);
		encoder.codec = rung.codec;
		encoder.color = rung.color;
		encoder.backend = self.encoder.backend.clone();
		encoder.device = self.encoder.device.clone();
		encoder.qp = self.encoder.qp;
		// `Device::Auto` scales on the encoder's device, so the scaled frame imports without a copy.
		let mut resize = moq_video::resize::Config::default();
		resize.output = self.output;
		encoder.resize = Some(resize);
		encoder
	}
}

/// A budget of open video encoder sessions for [`Lifecycle::Limited`], shared by its clones:
/// every transcoder whose config holds one.
///
/// Encoders that serve, each rung's live encoder and each fetched group's, share the budget's
/// serving sessions. One more session is kept for probing a new rung's catalog entry, so a
/// catalog update never waits on serving encoders that only the new catalog would retire.
#[derive(Clone, Debug)]
pub struct Sessions {
	serving: Arc<Semaphore>,
	/// One permit, so probes across every clone take turns on the kept session.
	probe: Arc<Semaphore>,
}

impl Sessions {
	/// At most `serving` serving encoders open at once across every clone, plus one probe:
	/// leave room for `serving + 1` sessions on the device.
	pub fn new(serving: NonZeroUsize) -> Self {
		Self {
			serving: Arc::new(Semaphore::new(serving.get())),
			probe: Arc::new(Semaphore::new(1)),
		}
	}

	/// Wait for a serving session, held until the permit drops.
	pub(crate) async fn serve(&self) -> OwnedSemaphorePermit {
		acquire(self.serving.clone()).await
	}

	/// Wait for the probe's session, held until the permit drops.
	pub(crate) async fn probe(&self) -> OwnedSemaphorePermit {
		acquire(self.probe.clone()).await
	}

	/// The serving sessions still free, for tests.
	#[cfg(test)]
	pub(crate) fn available(&self) -> usize {
		self.serving.available_permits()
	}
}

/// Run `open`, which opens a codec, holding `session`, and hand both back.
///
/// Dropping an encoder's open future blocks until its codec thread exits, so under a budget the
/// open runs as a task holding the session: a caller that leaves returns at once, and the codec
/// it opened closes, joining its thread, before the session returns to the budget.
pub(crate) async fn opening<T: Send + 'static>(
	session: Option<OwnedSemaphorePermit>,
	open: impl Future<Output = T> + Send + 'static,
) -> (T, Option<OwnedSemaphorePermit>) {
	let Some(session) = session else {
		return (open.await, None);
	};
	// The result drops before the session if nobody takes it.
	let task = tokio::spawn(async move { (open.await, session) });
	match task.await {
		Ok((opened, session)) => (opened, Some(session)),
		Err(err) => std::panic::resume_unwind(err.into_panic()),
	}
}

async fn acquire(semaphore: Arc<Semaphore>) -> OwnedSemaphorePermit {
	semaphore.acquire_owned().await.expect("the budget is never closed")
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A caller that leaves while a codec opens neither waits for it nor returns its session
	/// before the open ends.
	#[tokio::test]
	async fn an_abandoned_open_holds_its_session_until_it_ends() {
		let sessions = Sessions::new(NonZeroUsize::MIN);
		let (finish, finished) = tokio::sync::oneshot::channel::<()>();
		let mut open = Box::pin(opening(Some(sessions.serve().await), async move {
			let _ = finished.await;
		}));
		// Polled once, so the open is under way, then abandoned.
		tokio::select! {
			biased;
			_ = &mut open => unreachable!("the open has not ended"),
			() = std::future::ready(()) => {}
		}
		drop(open);
		assert_eq!(
			sessions.available(),
			0,
			"the abandoned open gave its session back early"
		);

		finish.send(()).unwrap();
		let _ = sessions.serve().await;
	}
}
