//! Pluggable video encoder backends.
//!
//! [`Backend`] is the seam between frame input prep (capture + color conversion,
//! owned by [`Encoder`](super::Encoder)) and the codec itself. Every backend
//! takes a raw [`Frame`] and emits Annex-B with in-band parameter sets (SPS/PPS,
//! plus VPS for H.265), or AV1 OBUs with an in-band sequence header, the framing
//! the matching catalog importer expects. Each
//! backend produces exactly one codec, so the producer can route its packets to
//! the right importer.
//!
//! Output is stamped with the timestamp of the frame it was encoded from, not
//! whichever frame happened to be going in. A backend that readies each frame's
//! output as it is submitted just echoes the input timestamp; one that buffers
//! (Media Foundation, MediaCodec) correlates through the codec's own sample clock.
//!
//! [`open`] picks the best backend for a [`Codec`](super::Codec) +
//! [`Backend`](super::Backend): only candidates that support the requested codec are
//! considered, hardware (platform-gated) before the opt-in software fallbacks:
//! OpenH264 (`openh264` feature), then pure-Rust kodecs-h264 (`kodecs-h264-encode`
//! feature).

use super::encoder::{Applied, Backend as Choice, Codec, Config, FrameDrops};
use crate::device::{Device, Drives};
use crate::encode::Encoded;
use crate::{Error, Frame, Size};

#[cfg(feature = "kodecs-h264-encode")]
mod kodecs_h264;
#[cfg(feature = "openh264")]
mod openh264;

#[cfg(test)]
pub(crate) mod probe;

#[cfg(apple)]
mod videotoolbox;

#[cfg(target_os = "windows")]
mod mediafoundation;
#[cfg(any(target_os = "windows", test))]
mod sps_color;

#[cfg(all(target_os = "android", feature = "mediacodec"))]
mod mediacodec;

#[cfg(all(target_os = "linux", feature = "nvidia"))]
mod nvenc;

#[cfg(all(target_os = "linux", feature = "v4l2"))]
mod v4l2;

#[cfg(all(target_os = "linux", feature = "vaapi"))]
mod vaapi;

#[cfg(all(target_os = "linux", feature = "vulkan-video"))]
pub(crate) mod vulkan;

/// An opened video encoder. Submit frames at the configured resolution, then
/// receive zero or more access units in the codec's wire framing, each stamped
/// with the timestamp of the frame it came from and marked when it is a
/// keyframe, whether forced by `cut` or placed by the backend's own GOP cadence.
///
/// A backend that readies output synchronously holds it in a reused queue, so
/// no call allocates to hand it back.
pub(crate) trait Backend {
	/// Submit one frame, opening a group at it (an IDR) when `cut` is set.
	/// Backends place group boundaries on their own every
	/// [`Config::keyframe_interval`] frames, so this is only the encoder's extra
	/// request: a caller's [`Encoder::cut`](super::Encoder::cut), or a
	/// [`Config::join`] that a source slower than its frame rate reached first. It
	/// arrives only on a backend whose [`can_cut`](Self::can_cut) said yes. A
	/// backend that drops the frame carries the cut to the next one it encodes,
	/// or the group waits a whole join for its keyframe.
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error>;

	/// Pop the oldest ready access unit, or `None` while the codec holds the rest.
	fn receive(&mut self) -> Result<Option<Encoded>, Error>;

	/// Mark the end of input, so [`receive`](Self::receive) returns every access
	/// unit the codec still holds. The next frame submitted starts new input.
	///
	/// The caller reaches for this at a boundary the output has to respect, which
	/// on a live track is a group: a codec that pipelines would otherwise carry the
	/// last frames of one group into the next, ahead of its keyframe, where a
	/// consumer joining there cannot decode them.
	///
	/// No default, even though most backends have nothing to hold: a pipelined one
	/// that inherited an empty implementation would drop frames at every boundary
	/// and look like it worked.
	fn flush(&mut self) -> Result<(), Error>;

	/// Submit one frame and collect everything it readied.
	#[cfg(all(test, any(feature = "openh264", apple, all(target_os = "linux", feature = "vaapi"),)))]
	fn encode_all(&mut self, frame: &Frame, cut: bool) -> Result<Vec<Encoded>, Error> {
		self.encode(frame, cut)?;
		self.receive_all()
	}

	/// Flush and collect the tail.
	#[cfg(all(test, any(apple, all(target_os = "linux", feature = "v4l2"))))]
	fn flush_all(&mut self) -> Result<Vec<Encoded>, Error> {
		self.flush()?;
		self.receive_all()
	}

	/// Collect everything ready.
	#[cfg(all(
		test,
		any(
			feature = "openh264",
			feature = "kodecs-h264-encode",
			apple,
			all(target_os = "linux", any(feature = "vaapi", feature = "v4l2"))
		)
	))]
	fn receive_all(&mut self) -> Result<Vec<Encoded>, Error> {
		let mut encoded = Vec::new();
		while let Some(unit) = self.receive()? {
			encoded.push(unit);
		}
		Ok(encoded)
	}

	/// Retune the live encoder to `bitrate` bits per second, taking effect from
	/// roughly the next frame. Called as the congestion controller's estimate
	/// moves, so it must not force an IDR or rebuild the session: a keyframe on
	/// every bandwidth change is exactly the burst a closing uplink can't take.
	///
	/// No default: a backend that can't retune has to say so with
	/// [`Error::BitrateUnsupported`](crate::Error::BitrateUnsupported) rather
	/// than inherit a silent no-op and quietly ignore congestion.
	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error>;

	/// Whether [`encode`](Self::encode) honors `cut`.
	///
	/// Known at open: a V4L2 driver either has the force-keyframe control or
	/// does not, and the encoder refuses a cut up front on one that does not
	/// rather than queue a request the codec ignores. No default, for the same
	/// reason as `set_bitrate`: a backend that cannot cut has to say so, not
	/// inherit a yes and let the refusal surface as a mislaid group boundary.
	fn can_cut(&self) -> bool;

	/// Whether the encoder rehearses the first picture, coding it once and
	/// discarding that before it codes the opening keyframe, and how many flat
	/// pictures to discard after it so the rate buffer refills.
	///
	/// A cold rate control guesses what its first keyframe should cost and sizes
	/// every later one from what it has coded. That shows as a jump in quality at
	/// a group boundary wherever encoders open mid-stream, such as a rung per
	/// viewer or per fetched group. Rehearse only where that was measured, on a
	/// backend that honors a cut and readies each frame's output with the frame.
	fn rehearsal(&self) -> Option<u32> {
		None
	}

	/// Whether [`encode`](Self::encode) scales `surface` to the session size
	/// itself, on the surface's device, so a resizing encoder hands the frame
	/// over at its own size. The default leaves scaling to the encoder.
	fn scales(&self, _surface: &crate::Surface) -> bool {
		false
	}

	/// The size it encodes at when that is not the configured one, which only a
	/// config with a [`resize`](Config::resize) allows: the encoder scales to it.
	fn size(&self) -> Option<Size> {
		None
	}

	/// The encoder name in use, e.g. `"videotoolbox"` (for logging and errors).
	fn name(&self) -> &'static str;

	/// Parameter sets available before the backend has seen a source frame.
	#[cfg(all(target_os = "linux", feature = "vulkan-video"))]
	fn parameter_sets(&self) -> Option<bytes::Bytes> {
		None
	}

	/// The latency and compression controls this backend applied at open for
	/// [`Config::preset`](super::Config::preset).
	///
	/// The default claims nothing, which is the honest answer for a backend that
	/// has not confirmed its controls took effect.
	fn applied(&self) -> Applied {
		Applied::default()
	}
}

#[cfg(test)]
mod callback_refcon_test {
	use std::cell::UnsafeCell;
	use std::ffi::c_void;

	/// A platform-independent stand-in for a VideoToolbox callback. The real
	/// callback receives this raw refcon while the session call is still using
	/// its owner, so the state must be reached through `UnsafeCell` rather than
	/// through an aliased `&mut` borrow.
	unsafe extern "C" fn mock_callback(refcon: *mut c_void, value: u8) {
		// SAFETY: the test keeps the allocation alive and invokes the callback
		// only while the owner has synchronized access to it.
		let sink = unsafe { &mut *(*(refcon.cast::<UnsafeCell<Vec<u8>>>())).get() };
		sink.push(value);
	}

	#[test]
	fn callback_refcon_supports_reentrant_mutation() {
		let sink: *mut UnsafeCell<Vec<u8>> = Box::into_raw(Box::new(UnsafeCell::new(Vec::<u8>::new())));
		let refcon = sink.cast::<c_void>();
		// This models the session call mutating its state immediately around a
		// synchronous callback, without creating two Rust references to it.
		unsafe {
			(*sink).get_mut().push(1);
			mock_callback(refcon, 2);
			(*sink).get_mut().push(3);
			assert_eq!(&*(*sink).get(), &[1u8, 2, 3]);
			drop(Box::from_raw(sink));
		}
	}
}

/// Whether one NAL unit (header first, no start code) is a keyframe slice: an
/// H.264 IDR (type 5), or an H.265 IRAP picture (BLA/IDR/CRA, types 16..=23).
#[cfg(any(
	apple,
	target_os = "windows",
	all(target_os = "linux", feature = "v4l2"),
	feature = "kodecs-h264-encode",
	test
))]
fn keyframe_nal(codec: Codec, nal: &[u8]) -> bool {
	let Some(&header) = nal.first() else {
		return false;
	};
	match codec {
		Codec::H264 => header & 0x1f == 5,
		Codec::H265 => (16..=23).contains(&((header >> 1) & 0x3f)),
		Codec::Av1 => unreachable!("AV1 has no NAL units"),
	}
}

/// Whether an access unit is a keyframe, for a backend whose codec API hands back
/// only the bytes. Annex-B is decided by the first slice, since every slice of a
/// picture shares its type; the parameter sets and SEI ahead of it are skipped.
#[cfg(any(
	target_os = "windows",
	all(target_os = "linux", feature = "v4l2"),
	feature = "kodecs-h264-encode",
	test
))]
fn keyframe_unit(codec: Codec, mut annexb: &[u8]) -> bool {
	while let Some((at, len)) = moq_mux::codec::annexb::find_start_code(annexb) {
		annexb = &annexb[at + len..];
		let Some(&header) = annexb.first() else { break };
		let slice = match codec {
			Codec::H264 => (1..=5).contains(&(header & 0x1f)),
			Codec::H265 => (header >> 1) & 0x3f < 32,
			Codec::Av1 => unreachable!("AV1 has no NAL units"),
		};
		if slice {
			return keyframe_nal(codec, annexb);
		}
	}
	false
}

/// Refuses a codec this backend does not encode. Selection already filters on
/// [`Candidate::codecs`], so this answers only an open that went around it.
#[cfg_attr(
	not(any(
		apple,
		target_os = "windows",
		all(target_os = "android", feature = "mediacodec"),
		all(target_os = "linux", any(feature = "nvidia", feature = "vulkan-video"))
	)),
	expect(dead_code, reason = "only the backends short of some codec refuse")
)]
pub(crate) fn refuse_codec(name: &str, codec: Codec) -> Error {
	Error::Unsupported(format!("{name} does not encode {codec}"))
}

/// Every encoder backend this crate has a name for, on any platform.
///
/// Platform-complete on purpose, where the candidate lists this module selects
/// from are gated to what this build compiled. A caller offering
/// [`Backend::Named`](super::Backend) as a choice needs the whole vocabulary, because
/// a name it does not offer is a name nobody can ask for, and whether a given
/// machine has that backend is answered by trying it rather than by the list.
///
/// The test below asserts every candidate compiled into this build appears
/// here, so a rename fails on the platform that renamed it rather than
/// silently leaving a name nothing answers to.
pub const NAMES: &[&str] = &[
	"videotoolbox",
	"mediafoundation",
	"mediacodec",
	"nvenc",
	"vulkan",
	"vaapi",
	"v4l2",
	"openh264",
	"kodecs-h264",
];

/// Whether the backend called `name` reads, in place, the GPU surface this
/// platform's render export hands over: a Vulkan image on Linux, a pixel buffer
/// on Apple platforms, a Direct3D11 texture on Windows.
#[cfg_attr(not(feature = "render"), expect(dead_code, reason = "only the render export asks"))]
pub(crate) fn reads_export(name: &str) -> bool {
	HARDWARE.iter().any(|candidate| {
		#[cfg(target_os = "linux")]
		let reads = candidate.vulkan;
		// Every hardware encoder on these takes the platform's surface.
		#[cfg(not(target_os = "linux"))]
		let reads = cfg!(any(apple, target_os = "windows"));
		candidate.name == name && reads
	})
}

/// The smallest picture a driver encodes. A side it does not name is unknown,
/// which refuses nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Minimum {
	width: Option<u32>,
	height: Option<u32>,
}

impl Minimum {
	/// The error for `config`'s picture being below this, once every encoder in
	/// `tried` refused.
	pub(crate) fn error(self, config: &Config, tried: String) -> Error {
		Error::BelowMinimum {
			codec: config.codec,
			size: config.size(),
			min_width: self.width,
			min_height: self.height,
			tried,
		}
	}
}

/// A backend constructor: name, the codecs it can emit, an opener, and whether it can always cut.
struct Candidate {
	name: &'static str,
	codecs: &'static [Codec],
	open: fn(&Config) -> Result<Box<dyn Backend>, Error>,
	/// Asks the driver, once [`open`](Self::open) has failed, for the minimum the
	/// picture is below. `None` when it is not, or the backend cannot tell.
	below: fn(&Config) -> Option<Minimum>,
	/// Whether every encoder this opens for the codec on the device honors a cut
	/// ([`Backend::can_cut`]), known before opening one. V4L2 asks the host's drivers, and
	/// promises where none encodes the codec, since selection cannot end on it there.
	#[cfg_attr(
		not(any(capture, test)),
		expect(dead_code, reason = "only the capture driver uses it")
	)]
	cuts: fn(Codec, &Device) -> bool,
	/// The kind of [`Device`](crate::Device) it opens, which a named one steers selection by.
	drives: Drives,
	#[cfg(target_os = "linux")]
	vulkan: bool,
}

impl Candidate {
	/// Whether [`Backend::Named`](super::Backend) asking for `name` means this one.
	fn is(&self, name: &str) -> bool {
		// A test's probe is named along with the scope it belongs to.
		#[cfg(test)]
		let name = probe::kind(name);
		self.name == name
	}
}

/// The [`Candidate::below`] of a backend that cannot read its driver's minimum:
/// `kodecs-nvenc` names NVENC's only in its refusal, VideoToolbox reports none for a
/// compression session, and Vulkan Video pads a small picture up to it.
#[cfg_attr(
	not(any(
		apple,
		target_os = "windows",
		all(target_os = "android", feature = "mediacodec"),
		all(
			target_os = "linux",
			any(feature = "nvidia", feature = "vulkan-video", feature = "v4l2")
		),
		feature = "openh264",
		feature = "kodecs-h264-encode",
		test
	)),
	expect(dead_code, reason = "only the backends that cannot read a minimum use it")
)]
fn unknown_minimum(_: &Config) -> Option<Minimum> {
	None
}

/// Hardware backends, in priority order. Platform-gated so only the ones that
/// could plausibly work on this target are even listed.
const HARDWARE: &[Candidate] = &[
	#[cfg(apple)]
	Candidate {
		name: videotoolbox::NAME,
		codecs: &[Codec::H264, Codec::H265],
		open: videotoolbox::VideoToolbox::open,
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
	#[cfg(target_os = "windows")]
	Candidate {
		name: mediafoundation::NAME,
		codecs: &[Codec::H264, Codec::H265],
		open: mediafoundation::MediaFoundation::open,
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
	#[cfg(all(target_os = "android", feature = "mediacodec"))]
	Candidate {
		name: mediacodec::NAME,
		codecs: &[Codec::H264, Codec::H265],
		open: mediacodec::MediaCodec::open,
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
	#[cfg(all(target_os = "linux", feature = "nvidia"))]
	Candidate {
		name: nvenc::NAME,
		codecs: &[Codec::H264, Codec::H265],
		open: nvenc::Nvenc::open,
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Nvidia,
		#[cfg(target_os = "linux")]
		vulkan: true,
	},
	#[cfg(all(target_os = "linux", feature = "vulkan-video"))]
	Candidate {
		name: vulkan::NAME,
		codecs: &[Codec::H264, Codec::H265],
		open: vulkan::Encoder::open,
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Render,
		vulkan: true,
	},
	#[cfg(all(target_os = "linux", feature = "vaapi"))]
	Candidate {
		name: vaapi::NAME,
		codecs: &[Codec::H264, Codec::H265, Codec::Av1],
		open: vaapi::Vaapi::open,
		below: vaapi::below,
		cuts: |_, _| true,
		drives: Drives::Render,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
	// Last of the Linux hardware encoders: the SoC blocks it drives are the only
	// hardware on a board that has neither an NVIDIA GPU nor a VAAPI stack, so it
	// is never the one being chosen over a faster peer.
	#[cfg(all(target_os = "linux", feature = "v4l2"))]
	Candidate {
		name: v4l2::NAME,
		codecs: &[Codec::H264, Codec::H265, Codec::Av1],
		open: v4l2::open,
		below: unknown_minimum,
		cuts: v4l2::always_cuts,
		drives: Drives::Video,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
];

/// Software fallbacks compiled into this build, in preference order. Only H.264
/// has any: OpenH264 (`openh264` feature), then pure-Rust kodecs-h264
/// (`kodecs-h264-encode` feature). H.265 and AV1 are hardware-only.
const SOFTWARE: &[Candidate] = &[
	#[cfg(feature = "openh264")]
	Candidate {
		name: openh264::NAME,
		codecs: &[Codec::H264],
		open: openh264::Openh264::open,
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
	#[cfg(feature = "kodecs-h264-encode")]
	Candidate {
		name: kodecs_h264::NAME,
		codecs: &[Codec::H264],
		open: kodecs_h264::KodecsH264::open,
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
];

/// Test-only backends. Deliberately in neither list above, so `Auto` /
/// `Hardware` / `Software` can never select one: they exist to be asked for by
/// name.
#[cfg(test)]
const NAMED_ONLY: &[Candidate] = &[
	Candidate {
		name: probe::NAME,
		codecs: &[Codec::H264],
		open: probe::Probe::open,
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
	Candidate {
		name: probe::NO_CUT,
		codecs: &[Codec::H264],
		open: probe::Probe::open_no_cut,
		below: unknown_minimum,
		cuts: |_, _| false,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
	Candidate {
		name: probe::MINIMUM,
		codecs: &[Codec::H264],
		open: |config| match config.size().width < probe::MIN_WIDTH {
			true => Err(Error::codec(anyhow::anyhow!("the driver refused"))),
			false => probe::Probe::open(config),
		},
		below: |config| {
			(config.size().width < probe::MIN_WIDTH).then_some(Minimum {
				width: Some(probe::MIN_WIDTH),
				height: None,
			})
		},
		cuts: |_, _| true,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
	#[cfg(feature = "openh264")]
	Candidate {
		name: probe::PIPELINED,
		codecs: &[Codec::H264],
		open: probe::Pipelined::open,
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	},
];

#[cfg(not(test))]
const NAMED_ONLY: &[Candidate] = &[];

/// A candidate paired with the tier it came from, so [`select`] can tell a
/// software encoder that was asked for from one reached by falling past
/// hardware that refused to open.
struct Attempt<'a> {
	candidate: &'a Candidate,
	hardware: bool,
}

impl<'a> Attempt<'a> {
	fn hardware(candidate: &'a Candidate) -> Self {
		Self {
			candidate,
			hardware: true,
		}
	}

	fn software(candidate: &'a Candidate) -> Self {
		Self {
			candidate,
			hardware: false,
		}
	}
}

/// Open the best encoder for `config.codec` + `config.kind`, trying candidates
/// in priority order and falling back until one succeeds.
pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
	select(attempts(config.codec, &config.backend), config)
}

/// Whether whichever backend [`open`] picks for `codec` + `kind` on `device` honors a cut,
/// answered before opening one: every candidate it may fall to must promise it.
#[cfg_attr(
	not(any(capture, test)),
	expect(dead_code, reason = "only the capture driver uses it")
)]
pub(crate) fn always_cuts(codec: Codec, kind: &Choice, device: &Device) -> bool {
	let mut attempts = attempts(codec, kind);
	// Selection passes over a backend that drives another kind of device than the named one.
	attempts.retain(|attempt| !matches!(device.takes(attempt.candidate.drives), Ok(false)));
	!attempts.is_empty() && attempts.iter().all(|attempt| (attempt.candidate.cuts)(codec, device))
}

/// The encoders [`open`] tries for `codec` + `kind`, in order: each name, and
/// whether it is hardware.
#[cfg_attr(not(feature = "render"), expect(dead_code, reason = "only the render export asks"))]
pub(crate) fn candidates(codec: Codec, kind: &Choice) -> Vec<(&'static str, bool)> {
	attempts(codec, kind)
		.iter()
		.map(|attempt| (attempt.candidate.name, attempt.hardware))
		.collect()
}

/// The first minimum `config`'s picture is below among the encoders [`open`]
/// tries, for a caller that opened them itself and saw every one fail.
#[cfg_attr(not(feature = "render"), expect(dead_code, reason = "only the render export asks"))]
pub(crate) fn below(config: &Config) -> Option<Minimum> {
	attempts(config.codec, &config.backend)
		.iter()
		.filter(|attempt| config.device.takes(attempt.candidate.drives).unwrap_or(false))
		.find_map(|attempt| (attempt.candidate.below)(config))
}

/// The candidates [`open`] tries for `codec` + `kind`, in order.
fn attempts(codec: Codec, kind: &Choice) -> Vec<Attempt<'static>> {
	let supports = move |c: &Candidate| c.codecs.contains(&codec);
	let hardware = HARDWARE.iter().filter(|c| supports(c)).map(Attempt::hardware);
	let software = SOFTWARE.iter().filter(|c| supports(c)).map(Attempt::software);

	match kind {
		Choice::Auto => hardware.chain(software).collect(),
		Choice::Hardware => hardware.collect(),
		Choice::Software => software.collect(),
		Choice::Named(name) => HARDWARE
			.iter()
			.map(Attempt::hardware)
			.chain(SOFTWARE.iter().chain(NAMED_ONLY.iter()).map(Attempt::software))
			.filter(|a| supports(a.candidate) && a.candidate.is(name))
			.collect(),
	}
}

/// Try `attempts` in order and return the first encoder that opens, warning when
/// that means falling past hardware.
///
/// Split out from [`open`] because the candidate lists are platform-gated
/// consts: what `Auto` has to fall back *from* depends on the machine, so a test
/// supplies its own attempts instead of hoping the host has the right GPU.
fn select(attempts: Vec<Attempt>, config: &Config) -> Result<Box<dyn Backend>, Error> {
	// Each entry is "name: why it refused". The names alone say which backends
	// exist, which is what a reader already knows; the reasons say why this
	// machine has none, which is the question being asked.
	let mut tried: Vec<String> = Vec::new();
	let mut refused = Vec::new();
	// The first, so a picture raised to it opens the encoder preferred here.
	let mut below = None;

	for attempt in attempts {
		let name = attempt.candidate.name;

		#[cfg(target_os = "linux")]
		if let Some(device) = config.input
			&& (!attempt.hardware || !attempt.candidate.vulkan)
		{
			let reason = format!("{name}: cannot import external Vulkan {device}");
			if attempt.hardware {
				refused.push(reason.clone());
			}
			tried.push(reason);
			continue;
		}
		match config.device.takes(attempt.candidate.drives) {
			Ok(true) => {}
			Ok(false) => {
				let reason = format!("{name}: does not open {}", config.device);
				if attempt.hardware {
					refused.push(reason.clone());
				}
				tried.push(reason);
				continue;
			}
			// Telling whether this backend drives the named node failed, which
			// counts against this candidate alone, as a failed open would.
			Err(e) => {
				tracing::debug!(encoder = name, error = %e, "encoder unavailable, trying next");
				tried.push(format!("{name}: {e}"));
				if attempt.hardware {
					refused.push(format!("{name}: {e}"));
				}
				continue;
			}
		}
		match (attempt.candidate.open)(config) {
			Ok(backend) => {
				debug_assert!(
					config.frame_drops != FrameDrops::Never || backend.applied().frame_drops == FrameDrops::Never,
					"{name} opened under FrameDrops::Never without confirming it"
				);
				// `Auto` returning a software encoder is otherwise invisible except for
				// its CPU cost, so name each hardware candidate it fell past and why.
				if !attempt.hardware && matches!(&config.backend, Choice::Auto) {
					let refused = match refused.is_empty() {
						true => "none in this build".to_owned(),
						false => refused.join(", "),
					};
					tracing::warn!(
						encoder = name,
						%refused,
						"no hardware encoder available, falling back to software"
					);
				}
				return Ok(backend);
			}
			Err(e) => {
				tracing::debug!(encoder = name, error = %e, "encoder unavailable, trying next");
				tried.push(format!("{name}: {e}"));
				if attempt.hardware {
					refused.push(format!("{name}: {e}"));
				}
				below = below.or_else(|| (attempt.candidate.below)(config));
			}
		}
	}

	if let Some(minimum) = below {
		return Err(minimum.error(config, tried.join(", ")));
	}

	// Nothing was tried at all, so no candidate matched. For a named request
	// that is a name this build does not have: a typo, a feature that is off,
	// or a backend that does not take this codec. Reporting it as "no usable
	// encoder (tried: )" tells the caller nothing, and naming what is here is
	// most of the answer.
	#[cfg(target_os = "linux")]
	if let Some(device) = config.input {
		return Err(Error::NoEncoder(format!(
			"no backend can import external Vulkan {device} (tried: {})",
			tried.join(", ")
		)));
	}
	if tried.is_empty() {
		return Err(missing(config.codec, &config.backend));
	}

	Err(Error::NoEncoder(tried.join(", ")))
}

/// Refuses [`FrameDrops::Never`] on a backend that
/// cannot confirm its rate control never drops a frame, saying `why`, so
/// selection falls past it. Called from the backend's open, before it builds a
/// session where it can.
#[cfg_attr(
	not(any(
		test,
		target_os = "windows",
		all(target_os = "android", feature = "mediacodec"),
		all(target_os = "linux", feature = "v4l2")
	)),
	expect(dead_code, reason = "only the backends that cannot confirm it refuse")
)]
pub(crate) fn refuse_frame_drops(name: &str, why: &str) -> Error {
	Error::Unsupported(format!("{name} cannot rule out frame drops: {why}"))
}

/// Why no encoder this build has answers `codec` + `kind`, naming those it has.
pub(crate) fn missing(codec: Codec, kind: &Choice) -> Error {
	let available = available_names(codec).join(", ");
	match kind {
		Choice::Named(name) => Error::UnknownEncoder {
			name: name.clone(),
			codec,
			available,
		},
		kind => Error::NoEncoder(format!(
			"nothing compiled in for {codec:?} at {kind:?} (this build has: {available})"
		)),
	}
}

/// Returns the encoders this build has for `codec`, in priority order.
///
/// Only the ones a user could ask for: the test-only list is left out, since it
/// exists to be named by a test rather than offered to anybody.
fn available_names(codec: Codec) -> Vec<&'static str> {
	HARDWARE
		.iter()
		.chain(SOFTWARE.iter())
		.filter(|candidate| candidate.codecs.contains(&codec))
		.map(|candidate| candidate.name)
		.collect()
}

#[cfg(test)]
#[cfg_attr(
	not(feature = "openh264"),
	expect(dead_code, reason = "only the `openh264` feature uses it")
)]
pub(crate) mod test_util {
	/// What a scene cost an encoder held to `config.bitrate`, its cap.
	#[derive(Debug)]
	pub(crate) struct Spent {
		/// The mean bitrate after the first second, once rate control has settled.
		pub mean: u64,
		/// The most any one second carried after the first.
		#[cfg_attr(
			all(
				feature = "openh264",
				not(any(
					apple,
					target_os = "windows",
					all(target_os = "linux", any(feature = "nvidia", feature = "vaapi"))
				))
			),
			expect(dead_code, reason = "only the hardware encoders' tests bound the peak")
		)]
		pub peak: u64,
	}

	/// What [`spend`] encodes.
	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	pub(crate) enum Scene {
		/// A detailed picture drifting a pixel a frame.
		Calm,
		/// Fresh noise every frame, which no quantizer below the coarsest codes
		/// under any cap.
		Busy,
		/// The calm picture held still for half the run, then noise: a rate
		/// controller that banked what the still picture left unspent can pour
		/// it into the first busy frames.
		Waking,
	}

	/// Encode three seconds of `scene` and report what it spent, retuning the cap
	/// to `retune` half a second in. `None` when the backend `config` names
	/// cannot open on this machine; once it opens, any failure panics, so an
	/// encoder that opens but cannot encode fails the test instead of skipping it.
	pub(crate) fn spend(config: &crate::encode::Config, scene: Scene, retune: Option<u64>) -> Option<Spent> {
		spend_for(3, config, scene, retune)
	}

	/// [`spend`] over `seconds`, for a rate control whose bursts outlast three.
	pub(crate) fn spend_for(
		seconds: usize,
		config: &crate::encode::Config,
		scene: Scene,
		retune: Option<u64>,
	) -> Option<Spent> {
		let mut encoder = crate::encode::Encoder::new(config).ok()?;
		// Name the encoder measured, which on a host with several picks its own.
		eprintln!("{scene:?} encodes on {}", encoder.applied().controls);
		let size = crate::Size::new(config.width, config.height);
		let fps = config.framerate.rounded() as usize;
		let mut sizes = Vec::new();
		let mut noise = 0x2545_f491_4f6c_dd1du64;
		for index in 0..seconds * fps {
			if let Some(bps) = retune.filter(|_| index == fps / 2) {
				encoder
					.set_bitrate(moq_net::bandwidth::Rate::from_bps(bps))
					.expect("retune the cap");
			}
			let (w, h) = (size.width as usize, size.height as usize);
			let busy = match scene {
				Scene::Calm => false,
				Scene::Busy => true,
				Scene::Waking => index >= seconds * fps / 2,
			};
			// The still picture is the calm one's first frame.
			let shift = if scene == Scene::Waking { 0 } else { index };
			let mut rgba = vec![255u8; w * h * 4];
			for y in 0..h {
				for x in 0..w {
					let i = (y * w + x) * 4;
					let value = if busy {
						noise ^= noise << 13;
						noise ^= noise >> 7;
						noise ^= noise << 17;
						noise as u8
					} else {
						let sx = x + shift;
						(((sx * 7) ^ (y * 13)) & 0xff) as u8 / 2 + ((sx / 9 + y / 5) % 2) as u8 * 64
					};
					rgba[i..i + 3].fill(value);
				}
			}
			let surface = crate::Surface::rgba(&rgba, size).expect("wrap the frame");
			let timestamp =
				moq_net::Timestamp::from_micros(index as u64 * 1_000_000 / fps as u64).expect("frame timestamp");
			let bytes: usize = encoder
				.encode_all(&crate::Frame::new(timestamp, surface))
				.expect("encode a frame")
				.iter()
				.map(|unit| unit.payload.len())
				.sum();
			sizes.push(bytes);
		}
		let settled = &sizes[fps..];
		let bits = |frames: &[usize]| frames.iter().sum::<usize>() as u64 * 8;
		Some(Spent {
			mean: bits(settled) * fps as u64 / settled.len() as u64,
			peak: settled.windows(fps).map(bits).max().unwrap_or(0),
		})
	}

	/// Encode `frames` frames of fresh noise, which no quantizer below the
	/// coarsest codes under a tight cap, then flush. Returns the timestamps fed in
	/// and those of the access units that came out, in order. `None` when the
	/// backend `config` names cannot open on this machine; once it opens, any
	/// failure panics.
	pub(crate) fn noise_units(
		config: &crate::encode::Config,
		frames: u64,
	) -> Option<(Vec<moq_net::Timestamp>, Vec<moq_net::Timestamp>)> {
		let mut encoder = crate::encode::Encoder::new(config).ok()?;
		let size = crate::Size::new(config.width, config.height);
		let interval = 1_000_000 * u64::from(config.framerate.denominator()) / u64::from(config.framerate.numerator());
		let mut noise = 0x2545_f491_4f6c_dd1du64;
		let mut fed = Vec::new();
		let mut units = Vec::new();
		for index in 0..frames {
			let pixels = (0..crate::I420::len(size).expect("frame size"))
				.map(|_| {
					noise ^= noise << 13;
					noise ^= noise >> 7;
					noise ^= noise << 17;
					noise as u8
				})
				.collect();
			let surface = crate::Surface::I420(crate::I420::new(size, pixels).expect("wrap the frame"));
			let timestamp = moq_net::Timestamp::from_micros(index * interval).expect("frame timestamp");
			fed.push(timestamp);
			let coded = encoder
				.encode_all(&crate::Frame::new(timestamp, surface))
				.expect("encode a frame");
			units.extend(coded.into_iter().map(|unit| unit.timestamp));
		}
		let flushed = encoder.flush_all().expect("flush the encoder");
		units.extend(flushed.into_iter().map(|unit| unit.timestamp));
		Some((fed, units))
	}

	/// The sizes a running encoder codes a keyframe and the picture after it at, then
	/// those a new encoder opens the same two pictures with, two seconds into a
	/// drifting, grainy scene. The caller cuts, as a rung does at its source's groups:
	/// `config` joins later than that, since a hardware codec budgets the keyframes of
	/// its own cadence apart. Panics when the backend `config` names cannot open, so
	/// only a test that requires it asks.
	#[cfg(all(target_os = "linux", any(feature = "nvidia", feature = "vaapi")))]
	pub(crate) fn openings(config: &crate::encode::Config) -> [[usize; 2]; 2] {
		const FRAMES: u64 = 60;
		assert!(config.join > std::time::Duration::from_secs(2), "the codec cuts first");
		let size = crate::Size::new(config.width, config.height);
		let picture = |index: u64| {
			let mut noise = 0x2545_f491_4f6c_dd1d ^ (index + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
			let mut pixels = vec![128u8; crate::I420::len(size).expect("frame size")];
			for (at, luma) in pixels[..size.pixels() as usize].iter_mut().enumerate() {
				noise ^= noise << 13;
				noise ^= noise >> 7;
				noise ^= noise << 17;
				let (x, y) = (
					at as u64 % u64::from(size.width) + index,
					at as u64 / u64::from(size.width),
				);
				*luma = (40 + ((x / 8) ^ (y / 8)) % 16 * 6 + (x * 3 + y * 5) % 32 + noise % 8) as u8;
			}
			let surface = crate::Surface::I420(crate::I420::new(size, pixels).expect("wrap the frame"));
			let timestamp = moq_net::Timestamp::from_micros(index * 33_333).expect("frame timestamp");
			crate::Frame::new(timestamp, surface)
		};
		let coded = |encoder: &mut crate::encode::Encoder| {
			std::array::from_fn(|at| {
				let units = encoder
					.encode_all(&picture(FRAMES + at as u64))
					.expect("encode a frame");
				assert!(
					units.len() == 1 && units[0].keyframe == (at == 0),
					"not one keyframe first"
				);
				units[0].payload.len()
			})
		};
		let open = || crate::encode::Encoder::new(config).expect("open the encoder");
		let mut running = open();
		for index in 0..FRAMES {
			running.encode_all(&picture(index)).expect("encode a frame");
		}
		running.cut().expect("cut a keyframe");
		[coded(&mut running), coded(&mut open())]
	}

	/// The size of the second keyframe of a still, detailed picture (dark
	/// strokes on white, like text), the first keyframe rate control holds to a
	/// few frames of the cap, and the controls the encoder applied. Joins every
	/// second at 30 fps. `None` when the backend `config` names cannot open on
	/// this machine. rs/moq-android-test keeps a copy over the public API;
	/// keep the two measuring alike.
	#[cfg(any(
		apple,
		target_os = "windows",
		all(target_os = "linux", any(feature = "nvidia", feature = "v4l2", feature = "vaapi"))
	))]
	pub(crate) fn still_keyframe(config: &crate::encode::Config) -> Option<(usize, String)> {
		let config = crate::encode::Config {
			framerate: crate::FrameRate::new(30, 1).expect("30 fps"),
			join: std::time::Duration::from_secs(1),
			..config.clone()
		};
		let mut encoder = crate::encode::Encoder::new(&config).ok()?;
		let controls = encoder.applied().controls;
		let size = crate::Size::new(config.width, config.height);
		let (w, h) = (size.width as usize, size.height as usize);
		let mut rgba = vec![255u8; w * h * 4];
		for y in 0..h {
			for x in 0..w {
				if y % 14 < 10 && x % 8 < 6 && (x / 8 * 31 + y / 14 * 17 + x % 8 * 3 + y % 14 * 5) % 7 < 3 {
					rgba[(y * w + x) * 4..][..3].fill(30);
				}
			}
		}
		for index in 0..45u64 {
			let surface = crate::Surface::rgba(&rgba, size).expect("wrap the frame");
			let timestamp = moq_net::Timestamp::from_micros(index * 1_000_000 / 30).expect("frame timestamp");
			for unit in encoder
				.encode_all(&crate::Frame::new(timestamp, surface))
				.expect("encode a frame")
			{
				if unit.keyframe && unit.timestamp > moq_net::Timestamp::ZERO {
					return Some((unit.payload.len(), controls));
				}
			}
		}
		panic!("no second keyframe in 45 frames at a 1 s join");
	}

	/// A stream's VUI color description, as the raw code points ISO/IEC 23091-2
	/// assigns them plus the range flag.
	///
	/// Deliberately not mapped onto [`Color`](crate::Color): the mapping is lossy
	/// (several code points share a matrix, and BT.709 and SMPTE 170M define the
	/// same transfer curve under different numbers), so a test that compared
	/// `Color`s could not see a backend drift on the fields `Color` folds away.
	#[derive(Debug, PartialEq, Eq)]
	pub(crate) struct Described {
		pub primaries: u8,
		pub transfer: u8,
		pub matrix: u8,
		pub full_range: bool,
	}

	/// The description we emit for BT.601 and BT.709 limited range, shared by the
	/// backend tests so a backend drifting from the others fails rather than
	/// quietly encoding its own dialect.
	///
	/// BT.601 goes out as SMPTE 170M primaries and matrix (code point 6) with the
	/// BT.709 transfer curve (1). The two curves are defined identically, and
	/// CoreVideo's SMPTE 170M transfer constant is deprecated while Media
	/// Foundation has none at all, so 1 is the only value all five backends can
	/// actually emit.
	pub(crate) const BT601_DESCRIBED: Described = Described {
		primaries: 6,
		transfer: 1,
		matrix: 6,
		full_range: false,
	};

	pub(crate) const BT709_DESCRIBED: Described = Described {
		primaries: 1,
		transfer: 1,
		matrix: 1,
		full_range: false,
	};

	/// The color description an H.264 Annex-B stream carries in its SPS, or `None`
	/// if it carries none and a decoder would have to guess.
	///
	/// Reads the bitstream rather than the encoder's config, so a backend that
	/// quietly drops the VUI (or a driver that ignores it) fails the test instead
	/// of passing on our own bookkeeping.
	pub(crate) fn declared_color(annexb: &[u8]) -> Option<Described> {
		let signal = sps(annexb)?.vui?.video_signal?;
		let colour = signal.colour?;
		// Code point 2 means "unspecified": a flagged description of 2s still
		// leaves the decoder guessing, so it describes nothing.
		if [colour.primaries, colour.transfer, colour.matrix].contains(&2) {
			return None;
		}
		Some(Described {
			primaries: colour.primaries,
			transfer: colour.transfer,
			matrix: colour.matrix,
			full_range: signal.full_range,
		})
	}

	/// The `max_num_reorder_frames` an H.264 Annex-B stream declares in its SPS, or
	/// `None` if it declares no bitstream restriction and a decoder would size its
	/// reorder buffer from the level.
	#[cfg(all(target_os = "linux", feature = "nvidia"))]
	pub(crate) fn declared_reorder(annexb: &[u8]) -> Option<u8> {
		Some(sps(annexb)?.vui?.restriction?.max_num_reorder_frames)
	}

	/// The first SPS in an H.264 Annex-B stream.
	fn sps(annexb: &[u8]) -> Option<kodecs_h264::Sps> {
		// Every 4-byte start code contains a 3-byte one at offset 1, so scanning
		// for the short form finds both.
		let starts: Vec<usize> = (0..annexb.len().saturating_sub(2))
			.filter(|&i| annexb[i..i + 3] == [0, 0, 1])
			.map(|i| i + 3)
			.collect();

		starts.iter().enumerate().find_map(|(n, &start)| {
			// Bound the NAL at the next start code: a trailing slice would
			// leave the SPS parser reading into the following NAL.
			let end = starts.get(n + 1).map_or(annexb.len(), |&next| next - 3);
			let nal = &annexb[start..end];
			match nal.first()? & 0x1f {
				7 => kodecs_h264::Sps::parse(nal, usize::MAX).ok(),
				_ => None,
			}
		})
	}
}

#[cfg(test)]
mod tests {
	#![cfg_attr(
		not(feature = "openh264"),
		expect(dead_code, reason = "only the `openh264` feature uses it")
	)]

	use super::*;

	/// A backend that opens and encodes nothing. Stands in for a real candidate so
	/// a selection test needs no [`probe::Scope`]. Confirms
	/// whatever [`Config::frame_drops`] asked for.
	struct Stub(FrameDrops);

	impl Stub {
		fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
			Ok(Box::new(Self(config.frame_drops)))
		}
	}

	impl Backend for Stub {
		fn encode(&mut self, _frame: &Frame, _cut: bool) -> Result<(), Error> {
			Ok(())
		}

		fn receive(&mut self) -> Result<Option<Encoded>, Error> {
			Ok(None)
		}

		fn flush(&mut self) -> Result<(), Error> {
			Ok(())
		}

		fn set_bitrate(&mut self, _bitrate: u64) -> Result<(), Error> {
			Ok(())
		}

		fn can_cut(&self) -> bool {
			true
		}

		fn name(&self) -> &'static str {
			"stub"
		}

		fn applied(&self) -> Applied {
			Applied::default().with_frame_drops(self.0)
		}
	}

	const WORKING: Candidate = Candidate {
		name: "stub",
		codecs: &[Codec::H264],
		open: Stub::open,
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	};

	/// Compiled in but refusing at runtime, the way NVENC does on a host whose
	/// driver libraries aren't on the loader path.
	const REFUSING: Candidate = Candidate {
		name: "driverless",
		codecs: &[Codec::H264],
		open: |_| Err(Error::codec(anyhow::anyhow!("driver libraries not found"))),
		below: unknown_minimum,
		cuts: |_, _| true,
		drives: Drives::Own,
		#[cfg(target_os = "linux")]
		vulkan: false,
	};

	/// Refuses every picture as too small, for a driver minimum of 384x128.
	const TOO_SMALL: Candidate = Candidate {
		name: "wide",
		codecs: &[Codec::H264, Codec::H265],
		open: |_| Err(Error::codec(anyhow::anyhow!("the driver refused"))),
		below: |_| {
			Some(Minimum {
				width: Some(384),
				height: Some(128),
			})
		},
		..WORKING
	};

	/// Hardware whose minimum the picture is below is passed over like any other
	/// refusal, for the next hardware or the software fallback.
	#[test]
	fn a_picture_below_the_minimum_moves_on() {
		for next in [Attempt::hardware(&WORKING), Attempt::software(&WORKING)] {
			let opened = select(vec![Attempt::hardware(&TOO_SMALL), next], &config()).unwrap();
			assert_eq!(opened.name(), "stub");
		}
	}

	/// With nothing left the error carries the minimum of the first encoder that
	/// has one, whatever order the other refusals come in, and every reason.
	#[test]
	fn a_picture_below_every_minimum_names_it() {
		const NARROWER: Candidate = Candidate {
			name: "narrower",
			below: |_| {
				Some(Minimum {
					width: Some(330),
					height: None,
				})
			},
			..TOO_SMALL
		};
		let config = Config {
			codec: Codec::H265,
			..config()
		};
		for attempts in [
			vec![&TOO_SMALL, &REFUSING, &NARROWER],
			vec![&REFUSING, &TOO_SMALL, &NARROWER],
		] {
			let attempts = attempts.into_iter().map(Attempt::hardware).collect();
			let err = select(attempts, &config).err().expect("nothing opens");
			assert!(
				matches!(
					&err,
					Error::BelowMinimum { codec: Codec::H265, size, min_width: Some(384), min_height: Some(128), .. }
						if *size == Size::new(320, 240)
				),
				"{err:?}"
			);
			let message = err.to_string();
			for part in ["320x240", "minimum size of 384x128", "driver libraries not found"] {
				assert!(message.contains(part), "{message}");
			}
		}

		// A side the driver does not name is left out rather than reported as zero.
		let err = select(vec![Attempt::hardware(&NARROWER)], &config).err().unwrap();
		assert!(err.to_string().contains("minimum width of 330 (tried"), "{err}");
	}

	/// Opens like [`WORKING`] but refuses [`FrameDrops::Never`], the way Media
	/// Foundation and MediaCodec do.
	const UNCONFIRMED: Candidate = Candidate {
		name: "unconfirmed",
		open: |config| match config.frame_drops {
			FrameDrops::Never => Err(refuse_frame_drops("unconfirmed", "the vendor decides")),
			_ => Stub::open(config),
		},
		..WORKING
	};

	fn config() -> Config {
		Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	}

	fn never(backend: Choice) -> Config {
		Config {
			backend,
			frame_drops: FrameDrops::Never,
			..config()
		}
	}

	/// Under `Never`, `Auto` falls past a backend that cannot confirm it and
	/// names its refusal among the hardware it fell past; with drops allowed,
	/// that backend opens as it always has.
	#[tracing_test::traced_test]
	#[test]
	fn auto_falls_past_a_backend_that_cannot_rule_out_frame_drops() {
		const CONFIRMING: Candidate = Candidate {
			name: "confirming",
			..WORKING
		};
		let attempts = || vec![Attempt::hardware(&UNCONFIRMED), Attempt::software(&CONFIRMING)];

		let opened = select(attempts(), &never(Choice::Auto)).unwrap();
		assert_eq!(opened.applied().frame_drops, FrameDrops::Never);
		logs_assert(
			|lines: &[&str]| match lines.iter().find(|line| line.contains("falling back to software")) {
				Some(warning) if warning.contains("unconfirmed cannot rule out frame drops: the vendor decides") => {
					Ok(())
				}
				Some(warning) => Err(format!("warning does not name the refusal: {warning}")),
				None => Err("no fallback warning".to_owned()),
			},
		);

		let opened = select(attempts(), &config()).unwrap();
		assert_eq!(opened.applied().frame_drops, FrameDrops::Allowed);
	}

	/// Under `Never`, a named or hardware-only request whose only candidate
	/// cannot confirm it fails with the reason.
	#[test]
	fn a_backend_that_cannot_rule_out_frame_drops_fails_when_chosen() {
		for backend in [Choice::Named("unconfirmed".to_owned()), Choice::Hardware] {
			match select(vec![Attempt::hardware(&UNCONFIRMED)], &never(backend.clone())) {
				Err(Error::NoEncoder(reason)) => assert!(
					reason.contains("unconfirmed cannot rule out frame drops: the vendor decides"),
					"{backend:?}: {reason}"
				),
				Err(other) => panic!("{backend:?}: expected NoEncoder, got {other:?}"),
				Ok(backend) => panic!("expected NoEncoder, opened {}", backend.name()),
			}
		}
	}

	/// The real selection under `Never` opens a backend that confirms it: here
	/// the software one, which turns its frame skipping off.
	#[cfg(feature = "openh264")]
	#[test]
	fn software_rules_out_frame_drops_when_asked() {
		let encoder = open(&never(Choice::Software)).unwrap();
		assert_eq!(encoder.name(), openh264::NAME);
		assert_eq!(encoder.applied().frame_drops, FrameDrops::Never);
	}

	/// Only a selection whose every candidate promises cuts may advertise them, and a
	/// candidate's promise holds for the encoder it opens.
	#[test]
	fn always_cuts_needs_every_candidate_to_promise() {
		let probe = probe::Scope::new();
		let any = Device::Auto;
		assert!(always_cuts(Codec::H264, &probe.backend(probe::NAME), &any));
		assert!(!always_cuts(Codec::H264, &probe.backend(probe::NO_CUT), &any));
		assert!(
			!always_cuts(Codec::H264, &Choice::Named("nonexistent".to_owned()), &any),
			"nothing to open"
		);

		for candidate in NAMED_ONLY {
			let config = Config {
				backend: probe.backend(candidate.name),
				..config()
			};
			let backend = (candidate.open)(&config).unwrap();
			let promised = (candidate.cuts)(Codec::H264, &any);
			assert_eq!(backend.can_cut(), promised, "{}", candidate.name);
		}
	}

	/// Tests share a process under `cargo test`, so no probe opens outside a live scope, and
	/// neither the faults nor the log of one scope reach another.
	#[test]
	fn a_probe_opens_only_in_its_own_scope() {
		let on = |backend: Choice| open(&Config { backend, ..config() });
		for candidate in NAMED_ONLY {
			let unscoped = Choice::Named(candidate.name.to_owned());
			assert!(on(unscoped).is_err(), "{} opened unscoped", candidate.name);
			let ended = probe::Scope::new().backend(candidate.name);
			assert!(on(ended).is_err(), "{} opened in an ended scope", candidate.name);
		}

		let (failing, other) = (probe::Scope::new(), probe::Scope::new());
		failing.fail_opens(1);
		drop(on(other.backend(probe::NAME)).unwrap());
		assert!(failing.take().is_empty());
		assert!(on(failing.backend(probe::NAME)).is_err());
		let events: Vec<_> = other.take().into_iter().map(|(event, _)| event).collect();
		assert_eq!(events, ["open", "drop"]);
	}

	/// A codec left running would record into a test that has already read its log.
	#[test]
	#[should_panic(expected = "a codec outlived its probe scope")]
	fn a_codec_cannot_outlive_its_probe_scope() {
		let probe = probe::Scope::new();
		let _codec = open(&Config {
			backend: probe.backend(probe::NAME),
			..config()
		})
		.unwrap();
		drop(probe);
	}

	/// The V4L2 backend being compiled in costs a selection its cuts only where the host has a
	/// V4L2 encoder that refuses them, for every codec the backend takes.
	#[cfg(all(target_os = "linux", feature = "v4l2"))]
	#[test]
	fn v4l2_keeps_cuts_where_no_node_encodes() {
		for codec in [Codec::H264, Codec::H265, Codec::Av1] {
			let named = Config {
				codec,
				backend: Choice::Named(v4l2::NAME.to_owned()),
				..config()
			};
			let honors = open(&named).map_or(true, |encoder| encoder.can_cut());
			assert_eq!(always_cuts(codec, &Choice::Auto, &Device::Auto), honors, "{codec:?}");
			// V4L2 is passed over, which leaves nothing to open where it is the only encoder.
			let render = Device::Render("/dev/dri/renderD128".into());
			let others = attempts(codec, &Choice::Auto)
				.iter()
				.any(|attempt| attempt.candidate.name != v4l2::NAME);
			assert_eq!(always_cuts(codec, &Choice::Auto, &render), others, "{codec:?}");
		}
	}

	/// A named node passes over the hardware that drives another kind of device
	/// without opening it, and says so when nothing else opens.
	#[test]
	fn a_named_device_passes_over_other_hardware() {
		const RENDER: Candidate = Candidate {
			name: "render",
			open: |_| panic!("opened a render backend for a codec node"),
			drives: Drives::Render,
			..WORKING
		};
		const VIDEO: Candidate = Candidate {
			name: "video",
			drives: Drives::Video,
			..WORKING
		};

		let mut config = config();
		config.device = crate::Device::Video("/dev/video11".into());
		let opened = select(vec![Attempt::hardware(&RENDER), Attempt::hardware(&VIDEO)], &config).unwrap();
		assert_eq!(opened.name(), "stub");

		match select(vec![Attempt::hardware(&RENDER)], &config) {
			Err(Error::NoEncoder(reason)) => assert!(
				reason.contains("render: does not open codec node /dev/video11"),
				"{reason}"
			),
			Err(other) => panic!("expected NoEncoder, got {other:?}"),
			Ok(backend) => panic!("expected NoEncoder, opened {}", backend.name()),
		}
	}

	/// A driver check that cannot read the named node counts against the NVIDIA
	/// candidate alone: selection goes on, and the reason reaches the error.
	#[cfg(target_os = "linux")]
	#[test]
	fn a_failed_driver_check_moves_on() {
		const NVIDIA: Candidate = Candidate {
			name: "nvidia",
			open: |_| panic!("opened NVIDIA for an unreadable node"),
			drives: Drives::Nvidia,
			..WORKING
		};
		const RENDER: Candidate = Candidate {
			name: "render",
			drives: Drives::Render,
			..WORKING
		};

		let mut config = config();
		config.device = crate::Device::Render("/dev/dri/renderD199-absent".into());
		let opened = select(vec![Attempt::hardware(&NVIDIA), Attempt::hardware(&RENDER)], &config).unwrap();
		assert_eq!(opened.name(), "stub");

		match select(vec![Attempt::hardware(&NVIDIA)], &config) {
			Err(Error::NoEncoder(reason)) => assert!(
				reason.contains("nvidia: ") && reason.contains("renderD199-absent"),
				"{reason}"
			),
			Err(other) => panic!("expected NoEncoder, got {other:?}"),
			Ok(backend) => panic!("expected NoEncoder, opened {}", backend.name()),
		}
	}

	#[tracing_test::traced_test]
	#[test]
	fn falling_past_hardware_warns() {
		let backend = select(
			vec![Attempt::hardware(&REFUSING), Attempt::software(&WORKING)],
			&config(),
		)
		.unwrap();
		assert_eq!(backend.name(), "stub");

		// The warning has to name what refused and why, or it says no more than the
		// DEBUG line a user already has to know to go looking for.
		logs_assert(
			|lines: &[&str]| match lines.iter().find(|line| line.contains("falling back to software")) {
				Some(warning) if warning.contains("driverless") && warning.contains("driver libraries not found") => {
					Ok(())
				}
				Some(warning) => Err(format!("warning does not name the refusal: {warning}")),
				None => Err("no fallback warning".to_owned()),
			},
		);
	}

	/// Hardware passed over for driving another device than the named one is
	/// hardware the software pick fell past, so the warning names it too.
	#[tracing_test::traced_test]
	#[test]
	fn falling_past_hardware_for_another_device_warns() {
		const RENDER: Candidate = Candidate {
			name: "render",
			open: |_| panic!("opened a render backend for a codec node"),
			drives: Drives::Render,
			..WORKING
		};

		let mut config = config();
		config.device = crate::Device::Video("/dev/video11".into());
		select(vec![Attempt::hardware(&RENDER), Attempt::software(&WORKING)], &config).unwrap();
		logs_assert(
			|lines: &[&str]| match lines.iter().find(|line| line.contains("falling back to software")) {
				Some(warning) if warning.contains("render: does not open codec node /dev/video11") => Ok(()),
				Some(warning) => Err(format!("warning does not name the passed-over hardware: {warning}")),
				None => Err("no fallback warning".to_owned()),
			},
		);
	}

	#[tracing_test::traced_test]
	#[test]
	fn auto_without_hardware_warns() {
		let backend = select(vec![Attempt::software(&WORKING)], &config()).unwrap();
		assert_eq!(backend.name(), "stub");
		assert!(logs_contain("falling back to software"));
		assert!(logs_contain("none in this build"));
	}

	#[tracing_test::traced_test]
	#[test]
	fn asking_for_software_is_not_a_fallback() {
		let mut config = config();
		config.backend = Choice::Software;
		select(vec![Attempt::software(&WORKING)], &config).unwrap();
		assert!(!logs_contain("falling back to software"));
	}

	/// A name no candidate answers to has to say so. It used to come back as
	/// `NoEncoder("")`, which names neither the mistake nor the alternatives.
	#[test]
	fn an_unknown_name_names_itself_and_the_alternatives() {
		let mut config = config();
		config.backend = Choice::Named("vappi".to_owned());

		match open(&config) {
			Err(Error::UnknownEncoder { name, codec, available }) => {
				assert_eq!(name, "vappi");
				assert_eq!(codec, config.codec);
				#[cfg(feature = "openh264")]
				assert!(available.contains(openh264::NAME), "nothing offered: {available}");
				#[cfg(not(feature = "openh264"))]
				assert!(!available.contains("openh264"), "disabled backend offered: {available}");
				#[cfg(feature = "kodecs-h264-encode")]
				assert!(available.contains(kodecs_h264::NAME), "nothing offered: {available}");
				#[cfg(not(feature = "kodecs-h264-encode"))]
				assert!(
					!available.contains("kodecs-h264"),
					"disabled backend offered: {available}"
				);
			}
			Err(other) => panic!("expected UnknownEncoder, got {other:?}"),
			Ok(backend) => panic!("expected UnknownEncoder, opened {}", backend.name()),
		}
	}

	#[cfg(all(not(feature = "openh264"), not(feature = "kodecs-h264-encode")))]
	#[test]
	fn disabled_software_backend_is_not_selected() {
		let mut config = config();
		config.backend = Choice::Software;
		assert!(matches!(open(&config), Err(Error::NoEncoder(_))));

		for name in ["openh264", "kodecs-h264"] {
			config.backend = Choice::Named(name.to_owned());
			assert!(matches!(open(&config), Err(Error::UnknownEncoder { .. })));
		}
	}

	#[cfg(all(not(feature = "openh264"), feature = "kodecs-h264-encode"))]
	#[test]
	fn kodecs_h264_software_backend_is_selected_without_openh264() {
		let mut config = config();
		config.backend = Choice::Software;
		assert_eq!(open(&config).unwrap().name(), "kodecs-h264");

		config.backend = Choice::Named("openh264".to_owned());
		assert!(matches!(open(&config), Err(Error::UnknownEncoder { .. })));
	}

	/// The reason each candidate refused belongs in the error. Only the DEBUG
	/// line used to carry it, which is no use to a caller holding the `Err`.
	#[test]
	fn every_candidate_refusing_reports_why() {
		let mut config = config();
		config.backend = Choice::Named("driverless".to_owned());

		match select(vec![Attempt::hardware(&REFUSING)], &config) {
			Err(Error::NoEncoder(tried)) => {
				assert!(tried.contains("driverless"), "does not name the backend: {tried}");
				assert!(
					tried.contains("driver libraries not found"),
					"does not carry the reason: {tried}"
				);
			}
			Err(other) => panic!("expected NoEncoder, got {other:?}"),
			Ok(backend) => panic!("expected NoEncoder, opened {}", backend.name()),
		}
	}

	#[tracing_test::traced_test]
	#[test]
	fn hardware_that_opens_is_not_a_fallback() {
		select(
			vec![Attempt::hardware(&WORKING), Attempt::software(&WORKING)],
			&config(),
		)
		.unwrap();
		assert!(!logs_contain("falling back to software"));
	}

	/// Every backend this build compiled has to be in the public name list, or
	/// a caller offering the list as a choice offers a name nothing answers to.
	#[test]
	fn every_compiled_backend_is_named_publicly() {
		for candidate in HARDWARE.iter().chain(SOFTWARE.iter()) {
			assert!(
				NAMES.contains(&candidate.name),
				"{} is compiled in but missing from NAMES",
				candidate.name,
			);
		}
	}

	/// The keyframe is decided by the first slice, past the parameter sets and SEI
	/// that lead an H.264 IDR, and by either start code length.
	#[test]
	fn an_h264_keyframe_is_its_idr_slice() {
		let idr = [
			0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xce, 0, 0, 1, 0x06, 0x05, 0, 0, 1, 0x65, 0x88,
		];
		assert!(keyframe_unit(Codec::H264, &idr));

		let delta = [0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x41, 0x9a];
		assert!(!keyframe_unit(Codec::H264, &delta));

		// Parameter sets with no slice are not a picture at all.
		assert!(!keyframe_unit(Codec::H264, &[0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xce]));
		assert!(!keyframe_unit(Codec::H264, &[]));
	}

	/// Every H.265 IRAP type (BLA, IDR, CRA) is a keyframe; a trailing picture is not.
	#[test]
	fn an_h265_keyframe_is_any_irap_slice() {
		// VPS (32), SPS (33), PPS (34), then the slice, each with a two-byte header.
		let with_slice = |nal_type: u8| {
			let mut annexb = Vec::new();
			for header in [32, 33, 34, nal_type] {
				annexb.extend_from_slice(&[0, 0, 0, 1, header << 1, 0x01, 0xaf]);
			}
			annexb
		};
		for irap in 16..=23 {
			assert!(keyframe_unit(Codec::H265, &with_slice(irap)), "type {irap}");
		}
		for trailing in [0, 1] {
			assert!(!keyframe_unit(Codec::H265, &with_slice(trailing)), "type {trailing}");
		}
	}
}
