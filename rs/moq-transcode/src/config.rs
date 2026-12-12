//! Transcoder configuration: the rung ladder and catalog wiring.

use std::num::NonZeroUsize;
use std::sync::Arc;

use moq_net::path::Relative;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::Ladder;

/// Transcoder configuration for [`run`](crate::run).
///
/// `#[non_exhaustive]`: build via `Config::default()` and set fields, so future
/// knobs don't break callers.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// Candidate output renditions, lowest first. Only rungs strictly below the
	/// source survive: a rung is dropped when its short side exceeds the source, when
	/// its bitrate is not below the source bitrate (when known), or when it
	/// matches the source short side without a known source bitrate to undercut. A
	/// 480p source is never transcoded up to 720p.
	///
	/// Filtering drops rungs but never reorders them, so the surviving ladder is
	/// still ascending. Build it with [`Ladder::new`](crate::Ladder::new), which
	/// takes the rungs in any order and refuses an ambiguous ladder.
	pub ladder: Ladder,

	/// Where the source broadcast lives relative to the output broadcast, e.g.
	/// `"."` when the output is published at `<source>/transcode.hang`. When
	/// set, the derivative catalog references the source renditions (all video
	/// and audio) through this path so players fetch them from the source
	/// directly; the transcoder never proxies or subscribes them. `None` omits
	/// them from the derivative catalog.
	pub source: Option<Relative>,

	/// The source decoder.
	pub decoder: Decoder,

	/// The rung encoders.
	pub encoder: Encoder,

	/// Where decoded and resized frames live. Native output keeps GPU-backed
	/// frames on the GPU from decode through encode, scaling on the encoders'
	/// device; CPU output downloads at the decoder and scales on the CPU.
	pub output: moq_video::Output,

	/// How many encoder sessions may be open at once, shared by every transcoder whose
	/// config holds a clone. A hardware encoder refuses sessions past a device limit, which a
	/// device shared with other work reaches sooner, so past the budget an encoder waits for
	/// one to close instead. The default sets no budget.
	pub sessions: Sessions,
}

/// Which implementation decodes the source, and on what hardware.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Decoder {
	/// The decoder implementation. The default prefers hardware and falls back to OpenH264 when
	/// enabled (H.264 only; H.265 sources need a hardware decoder).
	pub backend: moq_video::decode::Backend,

	/// The hardware it opens; see [`decode::Config::device`](moq_video::decode::Config::device).
	/// Name the encoders' device too, so a decoded frame reaches them without a copy.
	pub device: moq_video::Device,
	/// Idle hardware decoders shared by every transcoder whose config holds a clone: each
	/// transcoder adds one for the source track it decodes, and its decoder goes back when
	/// nobody watches. `None` (the default) creates a decoder whenever a rung gains demand.
	pub pool: Option<moq_video::decode::Pool>,
}

/// Which implementation encodes the rungs, and on what hardware.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Encoder {
	/// The encoder implementation. The default prefers hardware (NVENC on Linux, VideoToolbox on
	/// macOS, Media Foundation on Windows) and falls back to OpenH264 when enabled.
	pub backend: moq_video::encode::Backend,

	/// The hardware it opens; see [`encode::Config::device`](moq_video::encode::Config::device).
	pub device: moq_video::Device,

	/// The quantizers every rung's rate control may pick between; see
	/// [`encode::Config::qp`](moq_video::encode::Config::qp). The default keeps each backend's
	/// own floor and no ceiling.
	pub qp: moq_video::encode::Qp,

	/// Keep each rung's encoder open while the rung has no demand, opened when the rung is
	/// published and closed when it retires, so a viewer never waits for one. Each costs an
	/// idle hardware session. Ignored when [`Config::sessions`] sets a budget, which counts
	/// open sessions. `false` (the default) opens an encoder whenever a rung gains demand.
	pub warm: bool,
}

impl Config {
	/// The source decoder: the configured implementation and device,
	/// delivering frames where the resize expects them, at native size.
	pub(crate) fn decoder(&self) -> moq_video::decode::Config {
		let mut decoder = moq_video::decode::Config::new();
		decoder.backend = self.decoder.backend.clone();
		decoder.output = self.output;
		decoder.device = self.decoder.device.clone();
		decoder.pool = self.decoder.pool.clone();
		decoder
	}

	/// Whether rungs keep their encoder open between demand sessions.
	pub(crate) fn warm(&self) -> bool {
		self.encoder.warm && !self.sessions.is_set()
	}

	/// A rung encoder at `size` and `framerate`: the configured implementation, device and
	/// quantizers, scaling frames into the configured output on that same device.
	pub(crate) fn encoder(&self, size: moq_video::Size, framerate: moq_video::FrameRate) -> moq_video::encode::Config {
		let mut encoder = moq_video::encode::Config::new(size.width, size.height, framerate);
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

/// A budget of open encoder sessions, shared by its clones.
///
/// Encoders that serve, each rung's live encoder and each fetched group's, share the budget's
/// serving sessions. One more session is kept for probing a new rung's catalog entry, so a
/// catalog update never waits on serving encoders that only the new catalog would retire.
#[derive(Clone, Debug, Default)]
pub struct Sessions(Option<Budget>);

#[derive(Clone, Debug)]
struct Budget {
	serving: Arc<Semaphore>,
	/// One permit, so probes across every clone take turns on the kept session.
	probe: Arc<Semaphore>,
}

impl Sessions {
	/// At most `serving` serving encoders open at once across every clone, plus one probe:
	/// leave room for `serving + 1` sessions on the device.
	pub fn new(serving: NonZeroUsize) -> Self {
		Self(Some(Budget {
			serving: Arc::new(Semaphore::new(serving.get())),
			probe: Arc::new(Semaphore::new(1)),
		}))
	}

	/// Whether a budget is set.
	pub(crate) fn is_set(&self) -> bool {
		self.0.is_some()
	}

	/// Wait for a serving session, held until the permit drops; `None` without a budget.
	pub(crate) async fn serve(&self) -> Option<OwnedSemaphorePermit> {
		Some(acquire(self.0.as_ref()?.serving.clone()).await)
	}

	/// Wait for the probe's session, held until the permit drops; `None` without a budget.
	pub(crate) async fn probe(&self) -> Option<OwnedSemaphorePermit> {
		Some(acquire(self.0.as_ref()?.probe.clone()).await)
	}

	/// The serving sessions still free, for tests.
	#[cfg(test)]
	pub(crate) fn available(&self) -> usize {
		self.0
			.as_ref()
			.map_or(usize::MAX, |budget| budget.serving.available_permits())
	}
}

/// Run `open`, which opens a codec, holding `session`, and hand both back.
///
/// A codec keeps opening on its own thread after its open future drops, so under a budget the
/// open runs as a task holding the session: a caller that leaves lets it finish, and the codec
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

	/// A caller that leaves while a codec opens returns its session only once the open ends,
	/// as the codec's own thread keeps opening after the future drops.
	#[tokio::test]
	async fn an_abandoned_open_holds_its_session_until_it_ends() {
		let sessions = Sessions::new(NonZeroUsize::MIN);
		let (finish, finished) = tokio::sync::oneshot::channel::<()>();
		let mut open = Box::pin(opening(sessions.serve().await, async move {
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

	/// Every rung encoder takes the configured quantizers.
	#[test]
	fn a_rung_encoder_takes_the_configured_qp() {
		let mut config = Config::default();
		config.encoder.qp = moq_video::encode::Qp::default().with_min(30).with_max(30);
		let encoder = config.encoder(
			moq_video::Size::new(854, 480),
			moq_video::FrameRate::new(30, 1).unwrap(),
		);
		assert_eq!(encoder.qp, config.encoder.qp);
	}
}
