//! Intel/AMD VAAPI hardware H.264 and H.265 decode via the `kodecs-vaapi` crate on Linux.
//!
//! The decode half of [`encode::backend::vaapi`](crate::encode). `kodecs-vaapi` is a
//! focused VA-API H.264 and H.265 codec forked and trimmed from cros-libva +
//! discord/cros-codecs. Its decoder takes one Annex-B access unit with the
//! parameter sets inline and hands back tightly-packed NV12, which this
//! deinterleaves to the CPU I420 the rest of the crate speaks.
//!
//! libva is `dlopen`'d at runtime, so a VAAPI-enabled build needs no libva at
//! build time and the binary carries no `NEEDED libva`. A libva-less host, a
//! missing render node, or a driver with no decode entrypoint for the codec
//! makes `Decoder::new` return an error; under automatic selection
//! [`backend::open`](super::open) then moves on to the next candidate, like the
//! NVDEC backend. When every render node's driver answers that it has no decode
//! entrypoint for the profile the catalog declares, or for H.265 Main at all,
//! that is a refusal of the stream rather than a fault. For H.265, which has no
//! software decoder behind this one, that refusal is what lets a player pick
//! another rendition. The render node is the one the encoder and the GPU resize
//! share, unless that one cannot decode H.265, and `Config::device` can name
//! it; see `frame::vaapi::device`.
//!
//! Progressive 8-bit 4:2:0 only, including Main 10 H.265 with 8-bit samples. The
//! decoder rejects an interlaced or high-bit-depth sequence at its first SPS,
//! which surfaces here as a decode error rather than wrong pixels. Left and top
//! cropping are also rejected.
//!
//! Output trails the input by the reorder depth the stream declares and no
//! more: `kodecs-vaapi` releases a picture as soon as the SPS's reorder limit
//! allows, so a stream without B-frames, which is what this crate's encoders,
//! WebRTC, and openh264 emit, comes out as it decodes. A stream with B-frames
//! keeps pictures in hand, which is why this backend implements
//! [`Backend::flush`] and the layers above call it when the track ends. The
//! decoded frames carry their own timestamps, so the delay itself needs nothing
//! downstream.
//!
//! Under [`Output::Native`](crate::Output::Native) each picture comes back as
//! the zero-copy [`Surface::DmaBuf`] the hardware decoded it into. Measured on
//! Intel Meteor Lake with iHD, a decode target exports at modifier
//! `0x100000000000009`, and the renderer imports that a memory plane at a time,
//! so the pixels reach a texture untouched
//! (`decoded_frames_reach_the_gpu_without_a_download` in the render module
//! draws them). A driver that decodes but cannot export falls back to
//! downloading, which native output permits.
//!
//! [`Output::Cpu`](crate::Output::Cpu) downloads inside the backend rather than
//! leaving it to the generic conversion, because exporting is not free: each
//! picture costs a PRIME export, and its surface stays out of the decoder's
//! recycling pool until the frame drops, since a later picture decoded over it
//! would corrupt one the consumer still holds. A native consumer that draws a
//! picture and lets it go gets the surface decoded into again rather than a new
//! allocation per picture. One that still wants pixels is not stranded:
//! [`Surface::into_i420`](crate::Surface::into_i420) answers, because
//! `kodecs-vaapi` keeps the surface alongside the descriptor and reads it back
//! through `vaDeriveImage` rather than trying to read a tiled buffer as rows.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use kodecs_vaapi::decode::{Config as VaapiConfig, DecodeExportedError, Decoder, ExportError, ExportedFrame};
use kodecs_vaapi::{Display, DrmDeviceIterator, VAEntrypoint, VAProfile};
use moq_net::Timestamp;

use super::submitted::Submitted;
use super::{Backend, Codec, Config, Stream};
use crate::frame::{I420, Surface, vaapi};
use crate::{Error, Frame, Output};

pub(crate) const NAME: &str = "vaapi";

pub(crate) struct Vaapi {
	decoder: Decoder,
	export: Export,
	/// Access units the decoder has taken, for the timestamp to give their
	/// pictures: the decoder carries whole microseconds, which would change a
	/// [`Timestamp`] at its own scale.
	submitted: Submitted,
	ready: VecDeque<Frame>,
}

/// Whether pictures are handed out as DMA-BUFs rather than downloaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Export {
	/// [`Config::output`] asked for shared pictures, and none has come back yet,
	/// so a failure is read as the driver being unable to export. See
	/// [`Vaapi::exported`].
	Trying,
	/// A picture has come back as a descriptor, which settles it.
	Exporting,
	/// Downloaded: asked for, or the driver turned out not to export, so a host
	/// that decodes but cannot share what it decoded loses the fast path rather
	/// than the stream.
	Downloading,
}

type Configuration = (kodecs_vaapi::Codec, Option<(VAProfile::Type, String)>);

impl Vaapi {
	pub(super) fn configuration(stream: &Stream) -> Result<Configuration, Error> {
		if stream.interlaced {
			return Err(Error::UnsupportedCodec(format!(
				"{NAME} cannot decode interlaced video"
			)));
		}
		let (codec, required) = match stream.codec {
			Codec::H264 => {
				let required = match stream.h264_profile {
					// `kodecs-vaapi` fails a profile it has no mapping for at the first
					// SPS, whatever the driver offers, so a declared one is refused
					// here.
					Some(profile_idc) => match va_profile(profile_idc) {
						Some(profile) => Some((profile, format!("H.264 profile_idc {profile_idc}"))),
						None => {
							return Err(Error::UnsupportedCodec(format!(
								"VA-API decodes no H.264 profile_idc {profile_idc}"
							)));
						}
					},
					None => None,
				};
				(kodecs_vaapi::Codec::H264, required)
			}
			Codec::H265 => (
				kodecs_vaapi::Codec::H265,
				Some((VAProfile::VAProfileHEVCMain, "H.265 Main".to_owned())),
			),
			other => return Err(Error::codec(anyhow::anyhow!("VAAPI cannot decode {}", other.label()))),
		};
		Ok((codec, required))
	}

	/// VA-API AV1 decode exists but is not wired up in `kodecs-vaapi`, so this
	/// handles H.264 and H.265. `config` carries no hardware scaler request we can
	/// honor: VA-API's scaler is a separate VPP pipeline, so callers scale the
	/// frames themselves.
	pub(crate) fn open(stream: &Stream, config: &Config) -> Result<Box<dyn Backend>, Error> {
		let (codec, required) = Self::configuration(stream)?;
		if let Some((profile, name)) = required
			&& offered(codec, config.device.render(), profile) == Some(false)
		{
			return Err(Error::UnsupportedCodec(format!("no VA-API driver here decodes {name}")));
		}

		let vaapi = VaapiConfig {
			codec,
			device: vaapi::device(codec, config.device.render()),
		};
		let decoder = Decoder::new(vaapi).map_err(|e| Error::codec(anyhow::anyhow!("VAAPI decoder init: {e:?}")))?;

		// The renderer imports the NV12 this exports, so `Render` keeps it too
		// in a build that has the renderer; without one it would only download.
		let exporting = match config.output {
			Output::Native => true,
			Output::Cpu => false,
			Output::Render => cfg!(feature = "render"),
		};
		let export = match exporting {
			true => Export::Trying,
			false => Export::Downloading,
		};
		tracing::info!(
			decoder = NAME,
			codec = stream.codec.label(),
			exporting,
			"opened decoder"
		);
		Ok(Box::new(Self {
			decoder,
			export,
			submitted: Submitted::new(stream.codec),
			ready: VecDeque::new(),
		}))
	}

	/// Decodes one access unit into GPU-resident frames, or `None` once the
	/// driver has shown it will not export.
	fn decode_shared(&mut self, access_unit: &Bytes, key: u64) -> Option<Result<(), Error>> {
		if self.export == Export::Downloading {
			return None;
		}

		let exported = match self.decoder.decode_exported(access_unit, key) {
			Ok(exported) => exported,
			Err(DecodeExportedError::Decode(err)) => {
				return Some(Err(Error::codec(anyhow::Error::from(err).context("VAAPI decode"))));
			}
			// The access unit went in, so a refusal leaves its pictures queued for
			// the next `decode` to download rather than decoding it again.
			Err(DecodeExportedError::Export(err)) => return Some(self.refused(err)),
		};
		Some(self.exported(exported))
	}

	/// The same for the stream's tail, so a track that ends does not switch to
	/// downloading for its last few pictures. `None` leaves the tail to a
	/// download, including after a refusal here, which leaves it queued.
	fn flush_shared(&mut self) -> Option<Result<(), Error>> {
		if self.export == Export::Downloading {
			return None;
		}

		let exported = match self.decoder.flush_exported() {
			Ok(exported) => exported,
			Err(err) => return self.refused(err).err().map(Err),
		};
		Some(self.exported(exported))
	}

	/// Decides what a picture `kodecs-vaapi` would not export means. The batch
	/// it came in stays queued in the decoder either way, less a picture that
	/// failed to decode.
	///
	/// A failed sync is that picture failing to decode, which says nothing about
	/// exporting. Any other refusal is the driver's verdict, so every later
	/// picture downloads, starting with the queued ones.
	fn refused(&mut self, err: ExportError) -> Result<(), Error> {
		if let ExportError::Sync(_) = err {
			return Err(Error::codec(anyhow::Error::from(err).context("VAAPI decode")));
		}
		tracing::warn!(%err, "VAAPI cannot hand out decoded surfaces; downloading them instead");
		self.export = Export::Downloading;
		Ok(())
	}

	/// Queues the pictures a shared decode produced, wrapped as DMA-BUFs.
	///
	/// The driver may export them in a layout the renderer cannot import. Native
	/// output permits CPU pictures, so until one picture has come back wrapped, a
	/// refusal is read as this driver answering the question, and every picture
	/// downloads, starting with these.
	///
	/// Once a picture has come back the question is settled, and a later failure
	/// is an error rather than a verdict on the driver.
	fn exported(&mut self, exported: Vec<ExportedFrame>) -> Result<(), Error> {
		if self.export == Export::Trying
			&& let Some(err) = exported.iter().find_map(|frame| vaapi::layout(frame, None).err())
		{
			tracing::warn!(%err, "VAAPI cannot hand out decoded surfaces; downloading them instead");
			self.export = Export::Downloading;
			let downloaded: anyhow::Result<Vec<_>> = exported.iter().map(ExportedFrame::download).collect();
			return self.convert(downloaded.map_err(|err| Error::codec(err.context("VAAPI download")))?);
		}

		let pictures = share(exported).map_err(|err| Error::codec(err.context("VAAPI shared surface")))?;
		// An access unit whose pictures are all still in the DPB proves nothing
		// about exporting, so only a non-empty answer counts.
		if !pictures.is_empty() {
			self.export = Export::Exporting;
		}
		for (key, surface) in pictures {
			let timestamp = self.submitted.restore(key)?;
			self.ready.push_back(Frame::new(timestamp, surface));
		}
		Ok(())
	}
}

impl Backend for Vaapi {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		// The microseconds ride through the decoder with the picture, so they
		// survive the DPB reordering a stream with B-frames goes through, and name
		// the exact timestamp to give it back.
		let key = self.submitted.key(timestamp)?;
		self.submitted.remember(key, timestamp, &access_unit, keyframe);
		let decoded = match self.decode_shared(&access_unit, key) {
			Some(shared) => shared,
			None => self
				.decoder
				.decode(&access_unit, key)
				.map_err(|e| Error::codec(anyhow::Error::from(e).context("VAAPI decode")))
				.and_then(|decoded| self.convert(decoded)),
		};
		if decoded.is_err() {
			self.submitted.forget(key);
		}
		decoded
	}

	fn receive(&mut self) -> Result<Option<super::Picture>, Error> {
		Ok(self.ready.pop_front().map(Into::into))
	}

	/// Queue the tail held by the DPB at the end of the stream.
	fn flush(&mut self) -> Result<(), Error> {
		let flushed = match self.flush_shared() {
			Some(frames) => frames,
			None => self
				.decoder
				.flush()
				.map_err(|e| Error::codec(anyhow::anyhow!("VAAPI flush: {e:?}")))
				.and_then(|decoded| self.convert(decoded)),
		};
		// The drain released every picture, so none is still owed a timestamp.
		self.submitted.clear();
		flushed
	}

	fn undecoded(&mut self) -> u64 {
		self.submitted.undecoded()
	}

	fn name(&self) -> &str {
		NAME
	}
}

/// The VA profile an H.264 `profile_idc` decodes under, the mapping `kodecs-vaapi`
/// opens its config with; `None` for a profile it can't decode, such as High
/// 4:4:4 Predictive (244), which its SPS parser rejects.
fn va_profile(profile_idc: u8) -> Option<VAProfile::Type> {
	match profile_idc {
		66 => Some(VAProfile::VAProfileH264ConstrainedBaseline),
		77 | 88 => Some(VAProfile::VAProfileH264Main),
		100 | 110 | 122 => Some(VAProfile::VAProfileH264High),
		_ => None,
	}
}

/// Whether a render node a `codec` decoder could open offers VLD decode for
/// `profile`.
///
/// `Some(false)` only when every node answered and none does. A node that can't
/// be asked, such as one whose VA driver is missing, leaves the answer unknown,
/// since a missing driver is a fault rather than the device's refusal.
fn offered(codec: kodecs_vaapi::Codec, named: Option<&Path>, profile: VAProfile::Type) -> Option<bool> {
	let nodes: Vec<PathBuf> = match vaapi::device(codec, named) {
		Some(node) => vec![node],
		None => DrmDeviceIterator::default().collect(),
	};
	if nodes.is_empty() {
		return None;
	}
	for node in nodes {
		let display = Display::open_drm_display(&node).ok()?;
		if display.query_config_profiles().ok()?.contains(&profile)
			&& display
				.query_config_entrypoints(profile)
				.ok()?
				.contains(&VAEntrypoint::VAEntrypointVLD)
		{
			return Some(true);
		}
	}
	Some(false)
}

impl Vaapi {
	/// Deinterleave each decoded picture's NV12 into the CPU I420 the rest of the
	/// crate speaks, keeping the timestamp the picture was coded with.
	fn convert(&mut self, decoded: Vec<kodecs_vaapi::decode::Frame>) -> Result<(), Error> {
		for frame in decoded {
			// Before the conversion can fail, so the error alone reports the picture.
			let timestamp = self.submitted.restore(frame.timestamp)?;
			let i420 = I420::from_nv12(&frame.data, crate::Size::new(frame.width, frame.height))?;
			self.ready.push_back(Frame::new(timestamp, Surface::I420(i420)));
		}
		Ok(())
	}
}

/// Wrap each exported picture as the DMA-BUF surface a renderer imports, with the
/// microseconds the picture was coded with.
fn share(exported: Vec<ExportedFrame>) -> anyhow::Result<Vec<(u64, Surface)>> {
	exported
		.into_iter()
		.map(|frame| {
			let key = frame.timestamp;
			// A decode target names no color space, so the renderer infers one
			// from the frame size exactly as it does for a downloaded picture.
			Ok((key, Surface::DmaBuf(vaapi::adopt(frame, None)?)))
		})
		.collect()
}

#[cfg(test)]
mod test;
#[cfg(test)]
mod vaapi_gpu;
