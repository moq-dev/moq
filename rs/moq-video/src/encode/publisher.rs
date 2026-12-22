//! Publish already-encoded video frames as a moq video track.

use moq_mux::catalog::hang::CatalogExt;

use crate::Error;

use super::Encoded;
#[cfg(test)]
use super::encoder;

/// Convert the probed rendition into the importer hint published before the first frame.
fn rendition_hint(rendition: hang::catalog::VideoConfig) -> moq_mux::catalog::VideoHint {
	let mut hint = moq_mux::catalog::VideoHint::default();
	hint.codec = Some(rendition.codec);
	hint.coded_width = rendition.coded_width;
	hint.coded_height = rendition.coded_height;
	hint.display_aspect_width = rendition.display_aspect_width;
	hint.display_aspect_height = rendition.display_aspect_height;
	hint.color = rendition.color;
	hint.framerate = rendition.framerate;
	hint.reorder = rendition.reorder;
	hint.bitrate = rendition.bitrate;
	hint.delay = rendition.delay;
	hint.optimize_for_latency = rendition.optimize_for_latency;
	// Authoritative for both the catalog entry and the wire, so dropping it would silently
	// downgrade a caller's selection to the default.
	hint.container = rendition.container;
	hint.preference = rendition.preference;
	hint
}

/// Per-codec splitter + importer pair. Each codec frames its packets and resolves
/// its catalog rendition differently, so the producer holds one of these.
enum Codecs {
	H264 {
		split: moq_mux::codec::h264::Split,
		import: moq_mux::codec::h264::Import,
	},
	H265 {
		split: moq_mux::codec::h265::Split,
		import: moq_mux::codec::h265::Import,
	},
	Av1 {
		split: moq_mux::codec::av1::Split,
		import: moq_mux::codec::av1::Import,
	},
}

/// Publishes already-encoded video frames as a moq track (avc3 / hev1 / av01 depending on the
/// codec), for a caller that runs its own encoder.
///
/// The `moq_mux::codec` importer for the codec handles catalog registration and framing.
/// [`Producer`](super::Producer) runs the encoder too, and follows the uplink's grant.
pub struct Publisher {
	codecs: Codecs,
}

impl Publisher {
	/// Publish `rendition` on `track`, registering it under `reserved`, a
	/// [`catalog::Producer::reserve`](moq_mux::catalog::Producer::reserve)
	/// that carries any per-track hint such as the encoder's GOP duration
	/// ([`Reserved::with_interval`](moq_mux::catalog::Reserved::with_interval)).
	/// The frames fed to [`publish`](Self::publish) must be in that
	/// codec's framing, which is what the [`Encoder`](super::Encoder) the
	/// rendition was probed from emits.
	///
	/// `rendition` comes from [`Config::probe`](super::Config::probe), so it is
	/// what the encoder will actually emit rather than a guess. It is published
	/// immediately, before anything is encoded, which is what lets a subscriber
	/// discover a track an on-demand encoder has not run for yet; because it
	/// already says what the first keyframe says, that keyframe confirms the
	/// catalog instead of correcting it.
	pub fn new<E: CatalogExt>(
		track: moq_net::track::Producer,
		reserved: moq_mux::catalog::Reserved<E>,
		rendition: hang::catalog::VideoConfig,
	) -> Result<Self, Error> {
		let codecs = match &rendition.codec {
			hang::catalog::VideoCodec::H264(_) => Codecs::H264 {
				split: moq_mux::codec::h264::Split::new(),
				import: moq_mux::codec::h264::Import::new(track, reserved, rendition_hint(rendition))?,
			},
			hang::catalog::VideoCodec::H265(_) => Codecs::H265 {
				split: moq_mux::codec::h265::Split::new(),
				import: moq_mux::codec::h265::Import::new(track, reserved, rendition_hint(rendition))?,
			},
			hang::catalog::VideoCodec::AV1(_) => Codecs::Av1 {
				split: moq_mux::codec::av1::Split::new(),
				import: moq_mux::codec::av1::Import::new(track, reserved, rendition_hint(rendition))?,
			},
			// Unreachable via `Config::probe`, which only encodes what `Codec` covers.
			other => {
				return Err(Error::codec(anyhow::anyhow!(
					"{other} is not a codec this producer can publish"
				)));
			}
		};
		Ok(Self { codecs })
	}

	/// A watch-only handle to the track's subscriber demand, created eagerly so
	/// subscription state is observable before any frames arrive. Watch it via
	/// [`wanted`](moq_net::track::Demand::wanted) / [`wanted_changed`](moq_net::track::Demand::wanted_changed).
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track().demand()
	}

	/// The published track. A frame that changes the decoder identity, such as a reopen onto
	/// another mode or backend, moves the rendition to a newly named one.
	fn track(&self) -> &moq_net::track::Producer {
		match &self.codecs {
			Codecs::H264 { import, .. } => import.track(),
			Codecs::H265 { import, .. } => import.track(),
			Codecs::Av1 { import, .. } => import.track(),
		}
	}

	/// The group past the largest published while a subscriber asks for one, which the next
	/// frame should open with a keyframe, or `None` while the largest serves.
	#[cfg_attr(
		not(feature = "capture"),
		expect(dead_code, reason = "only capture forces keyframes")
	)]
	pub(crate) fn wanted(&self) -> Option<u64> {
		let track = self.track();
		let asked = track.demand().poll_refresh(&kio::Waiter::noop());
		if !matches!(asked, std::task::Poll::Ready(Ok(()))) {
			return None;
		}
		Some(track.largest().map_or(0, |largest| largest.group.saturating_add(1)))
	}

	/// Publish one already-encoded frame at its own timestamp: one whole access unit
	/// in the producer's codec framing.
	pub fn publish(&mut self, encoded: &Encoded) -> Result<(), Error> {
		let timestamp = Some(encoded.timestamp);
		// The encoder emits one whole access unit per frame, so flush to emit it.
		match &mut self.codecs {
			Codecs::H264 { split, import } => {
				let mut frames = split.decode(&encoded.payload, timestamp)?;
				frames.extend(split.flush(timestamp)?);
				import.decode(frames)?;
			}
			Codecs::H265 { split, import } => {
				let mut frames = split.decode(&encoded.payload, timestamp)?;
				frames.extend(split.flush(timestamp)?);
				import.decode(frames)?;
			}
			Codecs::Av1 { split, import } => {
				let mut frames = split.decode(&encoded.payload, timestamp)?;
				frames.extend(split.flush(timestamp)?);
				import.decode(frames)?;
			}
		}
		Ok(())
	}

	/// Mark a break in the published timeline: whatever is published next does not continue
	/// what came before.
	///
	/// Call this when the encoder stops rather than merely pausing between frames -- a
	/// capture that goes idle, a source switch, anything that will resume on a re-anchored
	/// clock. See [`Producer::discontinuity`](moq_mux::container::Producer::discontinuity)
	/// for what the marker buys a consumer.
	pub fn discontinuity(&mut self) -> Result<(), Error> {
		match &mut self.codecs {
			Codecs::H264 { import, .. } => import.discontinuity()?,
			Codecs::H265 { import, .. } => import.discontinuity()?,
			Codecs::Av1 { import, .. } => import.discontinuity()?,
		}
		Ok(())
	}

	/// Advertise whether this rendition is being encoded, as the catalog's
	/// [`enabled`](hang::catalog::VideoConfig::enabled).
	///
	/// Disable it when the encoder stops for lack of bandwidth (a
	/// [`rate::Target::Disabled`](moq_mux::rate::Target::Disabled)), so viewers select a
	/// lower rendition instead of waiting for frames, and mark the
	/// [`discontinuity`](Self::discontinuity) too. The advertised rendition is otherwise
	/// unchanged, its maximum bitrate included. Enable it again with the keyframe that
	/// resumes it.
	pub fn set_enabled(&mut self, enabled: bool) -> Result<(), Error> {
		match &mut self.codecs {
			Codecs::H264 { import, .. } => import.set_enabled(enabled)?,
			Codecs::H265 { import, .. } => import.set_enabled(enabled)?,
			Codecs::Av1 { import, .. } => import.set_enabled(enabled)?,
		}
		Ok(())
	}

	/// Report capture frames the encoder never saw, in the catalog's stats.
	#[cfg_attr(not(feature = "capture"), expect(dead_code, reason = "only capture skips frames"))]
	pub(crate) fn report_skipped(&self, frames: u64) {
		match &self.codecs {
			Codecs::H264 { import, .. } => import.report_skipped(frames),
			Codecs::H265 { import, .. } => import.report_skipped(frames),
			Codecs::Av1 { import, .. } => import.report_skipped(frames),
		}
	}

	/// Report the encoder's target bitrate, in the catalog's stats.
	pub(crate) fn report_bitrate(&self, bitrate: moq_net::bandwidth::Rate) {
		match &self.codecs {
			Codecs::H264 { import, .. } => import.report_bitrate(bitrate),
			Codecs::H265 { import, .. } => import.report_bitrate(bitrate),
			Codecs::Av1 { import, .. } => import.report_bitrate(bitrate),
		}
	}

	/// Finalize the track.
	///
	/// Consumes the publisher, releasing the splitter. The returned [`Finished`] keeps the track
	/// and its catalog rendition published. A finish that fails drops the track unfinished
	/// instead.
	pub fn finish(self) -> Result<Finished, Error> {
		// Each publish flushed its access unit, so the splitter holds only input storage.
		let track = match self.codecs {
			Codecs::H264 { import, .. } => import.finish()?,
			Codecs::H265 { import, .. } => import.finish()?,
			Codecs::Av1 { import, .. } => import.finish()?,
		};
		Ok(Finished { track })
	}
}

/// A video track whose [`Producer`](super::Producer) or [`Publisher`] finished it: every frame
/// is published, and it can still be watched, but not written to.
///
/// Dropping it releases the track like dropping the producer.
///
/// ```compile_fail,E0599
/// # fn cannot_publish(track: moq_video::encode::Finished, encoded: &moq_video::encode::Encoded) {
/// track.publish(encoded).unwrap();
/// # }
/// ```
#[must_use = "dropping it releases the track and its catalog rendition"]
pub struct Finished {
	track: moq_mux::container::Finished<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>,
}

impl Finished {
	/// A watch-only handle to the track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track.demand()
	}
}

#[cfg(test)]
mod tests;

/// A finished [`Publisher`] keeps its track and rendition published, but not its splitter.
///
/// Bindings keep finished video producers until their broadcast ends, so a long-lived broadcast
/// that retires many encoders would otherwise hold each one's largest access unit. The counting
/// allocator serves this crate's whole unit-test binary, but it counts only on a thread inside
/// [`released`], so other tests are unaffected.
#[cfg(test)]
mod finished {
	use std::alloc::{GlobalAlloc, Layout, System};
	use std::cell::Cell;

	use super::*;

	/// The access unit each source publishes, far above the bookkeeping a finished producer keeps.
	const PAD: usize = 1 << 20;

	thread_local! {
		/// Bytes this thread freed minus those it allocated while measuring. Per thread so concurrent
		/// tests don't mix, and `const` so the allocator can read it without allocating.
		static RELEASED: Cell<Option<isize>> = const { Cell::new(None) };
	}

	fn count(bytes: isize) {
		// `try_with` because TLS is unavailable while a thread is being torn down.
		let _ = RELEASED.try_with(|released| released.set(released.get().map(|n| n + bytes)));
	}

	/// Counts on the measuring thread; every call forwards to the system allocator unchanged.
	struct Counting;

	unsafe impl GlobalAlloc for Counting {
		unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
			count(-(layout.size() as isize));
			unsafe { System.alloc(layout) }
		}

		unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
			count(layout.size() as isize);
			unsafe { System.dealloc(ptr, layout) }
		}

		unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
			count(layout.size() as isize - new_size as isize);
			unsafe { System.realloc(ptr, layout, new_size) }
		}
	}

	#[global_allocator]
	static ALLOCATOR: Counting = Counting;

	/// The heap `f` gives back, net of what it allocates on the way.
	fn released(f: impl FnOnce()) -> isize {
		RELEASED.with(|released| released.set(Some(0)));
		f();
		RELEASED.with(|released| released.replace(None).unwrap())
	}

	/// An H.264 IDR access unit carrying its SPS and PPS, padded to [`PAD`] with filler data.
	fn keyframe() -> bytes::Bytes {
		let mut au = vec![0, 0, 0, 1];
		au.extend_from_slice(&[
			0x67, 0x64, 0x00, 0x1f, 0xac, 0x24, 0x84, 0x01, 0x40, 0x16, 0xec, 0x04, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40,
			0x00, 0x00, 0x0c, 0x23, 0xc6, 0x0c, 0x92,
		]);
		au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xee, 0x32, 0xc8, 0xb0]);
		au.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
		au.extend_from_slice(&[0, 0, 0, 1, 0x0c]);
		au.resize(au.len() + PAD, 0xff);
		au.push(0x80);
		au.into()
	}

	#[tokio::test(start_paused = true)]
	async fn finished_producer_releases_its_splitter() {
		for sources in [1, 4] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let consumer = broadcast.consume();

			let rendition = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::H264(hang::catalog::H264 {
				in_band: true,
				profile: 0x64,
				constraints: 0,
				level: 0x1f,
			}));
			let finished: Vec<_> = (0..sources)
				.map(|_| {
					let track = broadcast.unique_track(".avc3", catalog.track_info(hang::catalog::PRIORITY.video));
					let mut producer = Publisher::new(track, catalog.reserve(), rendition.clone()).unwrap();
					for pts in [0, 33_333] {
						let pts = moq_net::Timestamp::from_micros(pts).unwrap();
						producer.publish(&Encoded::new(pts, keyframe(), true)).unwrap();
					}
					producer.finish().unwrap()
				})
				.collect();

			// Late readers keep the published media, so only what the producers own is measured.
			let snapshot = catalog.snapshot();
			assert_eq!(snapshot.video.renditions.len(), sources);
			let _tracks: Vec<_> = snapshot
				.video
				.renditions
				.keys()
				.map(|name| consumer.track(name).unwrap())
				.collect();

			let released = released(|| drop(finished));
			assert!(
				released < (sources * PAD / 4) as isize,
				"{sources} finished producers still owned {released} bytes"
			);
		}
	}
}
