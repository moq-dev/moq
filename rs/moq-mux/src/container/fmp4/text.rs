use moq_net::{Timescale, Timestamp};
use mp4_atom::{Any, DecodeMaybe};

use super::{Error, edit::Edit, sample};
use crate::container::text::{self, Cue};
use crate::container::ttml;

/// How a track's samples are serialized.
pub(super) enum Format {
	/// WebVTT (`wvtt`) cue boxes, prefixed with the sample entry's header.
	Vtt { header: String },
	/// One TTML document per sample (`stpp`).
	Ttml,
}

/// Whether an `stpp` sample entry body (ISO/IEC 14496-12 XMLSubtitleSampleEntry) carries TTML text.
///
/// Image subsamples (auxiliary MIME types) and namespaces other than TTML are unsupported.
pub(super) fn stpp(body: &[u8]) -> Result<bool, Error> {
	let (header, strings) = body
		.split_at_checked(8)
		.ok_or(Error::InvalidSubtitle("truncated stpp sample entry"))?;
	if header[6..] != [0, 1] {
		return Err(Error::InvalidSubtitle("external subtitle data reference"));
	}
	// namespace, schema_location, auxiliary_mime_types; encoders may omit the trailing ones.
	let mut strings = strings.split(|&byte| byte == 0);
	let namespace = strings.next().unwrap_or_default();
	let namespace = std::str::from_utf8(namespace).map_err(|_| Error::InvalidSubtitle("invalid stpp namespace"))?;
	let _schema_location = strings.next();
	let mime = strings.next().unwrap_or_default();
	Ok(namespace.split_whitespace().any(|name| name == ttml::NAMESPACE) && mime.is_empty())
}

pub(super) struct Track {
	pub producer: crate::container::Producer<crate::catalog::hang::Wire, hang::catalog::TextConfig>,
	pub format: Format,
	pub defaults: sample::Defaults,
	pub timescale: Timescale,
	/// The edit list, applied to every cue's presentation time.
	pub edit: Edit,
	/// The exclusive decode end of the previous fragment; the next one may not start before it.
	pub end_decode_time: Option<u64>,
	pub discontinuity: bool,
	/// A final sample with no duration, held until the track's next `tfdt` ends it.
	pub unended: Option<Unended>,
	/// The held sample a later fragment ended, published once that fragment is validated.
	pub ended: Option<(Sample, Timestamp, bytes::Bytes)>,
}

/// The largest text sample held across fragments for its duration: one per track stays within
/// [`MAX_HELD_BYTES`](super::MAX_HELD_BYTES) whatever the track count.
const MAX_UNENDED_BYTES: usize = super::MAX_HELD_BYTES / super::MAX_TRACKS;

#[derive(Clone)]
pub(super) struct Sample {
	pub range: std::ops::Range<usize>,
	source: Timestamp,
	timestamp: Timestamp,
	/// Unknown for a final sample that the next fragment ends.
	duration: Option<Timestamp>,
}

pub(super) struct Unended {
	sample: Sample,
	/// Its decode time, which the next fragment's `tfdt` ends.
	dts: u64,
	/// Set once its bytes arrive.
	data: Option<bytes::Bytes>,
}

impl Track {
	pub fn prepare<E: crate::catalog::hang::CatalogExt>(
		&mut self,
		traf: &mp4_atom::Traf,
		resolver: &mut sample::Resolver,
		timebase: &mut crate::catalog::Timebase<E>,
	) -> crate::Result<Vec<Sample>> {
		let mut dts = traf.tfdt.as_ref().ok_or(Error::MissingTfdt)?.base_media_decode_time;
		if self.end_decode_time.is_some_and(|end| dts < end) {
			return Err(Error::InvalidSubtitle("subtitle fragment overlaps the previous one").into());
		}
		if let Some(unended) = self.unended.take() {
			// A discontinuity forgot the end, so this `tfdt` is on another timeline.
			if self.end_decode_time.is_none() {
				return Err(Error::UnendedTextSample.into());
			}
			let data = unended.data.ok_or(Error::InvalidSubtitle(
				"subtitle fragment follows a durationless sample in the same moof",
			))?;
			let duration = Timestamp::new(dts - unended.dts, self.timescale)?;
			self.ended = Some((unended.sample, duration, data));
		}
		let mut samples = Vec::with_capacity(sample::count(traf) as usize);
		for resolved in resolver.resolve(traf, self.defaults)? {
			let sample::Resolved { sample, cts, range } = resolved?;
			// A text sample is staged whole before it is rewritten.
			if range.len() > super::MAX_HELD_BYTES {
				return Err(Error::TextSampleTooLarge(range.len()).into());
			}
			// The resolver refuses a durationless sample that isn't final.
			let duration = sample
				.duration
				.map(|duration| Timestamp::new(duration as u64, self.timescale))
				.transpose()?;
			let pts = dts.checked_add_signed(cts).ok_or(Error::PtsOverflow)?;
			let start = dts;
			if let Some(duration) = duration {
				dts = dts.checked_add(duration.value()).ok_or(Error::PtsOverflow)?;
			}
			let Some(presented) = self.edit.present(pts)? else {
				continue;
			};
			let sample = Sample {
				range,
				source: Timestamp::new(pts, self.timescale)?,
				timestamp: timebase.shift(Timestamp::new(presented, self.timescale)?)?,
				duration,
			};
			if duration.is_none() {
				if sample.range.len() > MAX_UNENDED_BYTES {
					return Err(Error::UnendedTextSampleTooLarge(sample.range.len()).into());
				}
				self.unended = Some(Unended {
					sample: sample.clone(),
					dts: start,
					data: None,
				});
			}
			samples.push(sample);
		}
		self.end_decode_time = Some(dts);
		Ok(samples)
	}

	/// Publish a sample whose bytes have arrived, or hold an unended one until it is ended.
	pub fn write(&mut self, sample: &Sample, data: &[u8]) -> crate::Result<()> {
		match sample.duration {
			Some(duration) => self.publish(sample, duration, data),
			None => {
				let unended = self.unended.as_mut().expect("planned unended sample");
				unended.data = Some(bytes::Bytes::copy_from_slice(data));
				Ok(())
			}
		}
	}

	/// Publish the held sample a validated fragment ended.
	pub fn flush(&mut self) -> crate::Result<()> {
		match self.ended.take() {
			// ffmpeg flushes an empty document for each fragment that passes no subtitle time.
			Some((_, duration, _)) if duration.is_zero() => Ok(()),
			Some((sample, duration, data)) => self.publish(&sample, duration, &data),
			None => Ok(()),
		}
	}

	/// Drop the held sample, whose end a rejoin lost.
	pub fn rejoin(&mut self) {
		self.unended = None;
	}

	/// End the track, failing if a sample is still held: nothing follows to end it.
	pub fn finish(&mut self) -> crate::Result<()> {
		let ended = self.producer.end();
		if self.unended.take().is_some() {
			return Err(Error::UnendedTextSample.into());
		}
		ended
	}

	fn publish(&mut self, sample: &Sample, duration: Timestamp, data: &[u8]) -> crate::Result<()> {
		if self.discontinuity {
			self.producer.discontinuity()?;
			self.discontinuity = false;
		}
		let Sample { source, timestamp, .. } = *sample;
		let end = timestamp.checked_add(duration)?;
		let payload = match &self.format {
			Format::Vtt { header } => vtt(header, data, timestamp, end)?,
			Format::Ttml => ttml::rewrite(
				data,
				source,
				timestamp.convert(hang::container::TIMESCALE)?..end.convert(hang::container::TIMESCALE)?,
			)
			.map_err(Error::InvalidSubtitle)?
			.into(),
		};
		self.producer.write(crate::container::Frame {
			timestamp,
			decode: None,
			duration: Some(duration),
			keyframe: true,
			payload,
		})?;
		self.producer.cut(None)?;
		Ok(())
	}
}

fn vtt(header: &str, mut data: &[u8], start: Timestamp, end: Timestamp) -> crate::Result<bytes::Bytes> {
	if data.is_empty() {
		return Err(Error::InvalidSubtitle("empty WebVTT sample").into());
	}
	let mut output = header.to_string();
	while !data.is_empty() {
		let atom = Any::decode_maybe(&mut data)
			.map_err(Error::mp4)?
			.ok_or(Error::InvalidSubtitle("truncated WebVTT sample box"))?;
		let Any::Unknown(kind, body) = atom else {
			return Err(Error::InvalidSubtitle("unsupported WebVTT sample box").into());
		};
		match kind.as_ref() {
			b"vtte" if body.is_empty() => {}
			b"vttc" => {
				let mut body = body.as_slice();
				let mut payload = None;
				let mut id = None;
				let mut settings = None;
				let mut origin = None;
				while !body.is_empty() {
					let atom = Any::decode_maybe(&mut body)
						.map_err(Error::mp4)?
						.ok_or(Error::InvalidSubtitle("truncated WebVTT cue box"))?;
					let Any::Unknown(kind, value) = atom else {
						return Err(Error::InvalidSubtitle("unsupported WebVTT cue box").into());
					};
					let field = match kind.as_ref() {
						b"payl" => &mut payload,
						b"iden" => &mut id,
						b"sttg" => &mut settings,
						b"ctim" => &mut origin,
						_ => return Err(Error::InvalidSubtitle("unsupported WebVTT cue box").into()),
					};
					if field.is_some() {
						return Err(Error::InvalidSubtitle("duplicate WebVTT cue box").into());
					}
					*field =
						Some(String::from_utf8(value).map_err(|_| Error::InvalidSubtitle("invalid WebVTT UTF-8"))?);
				}
				let payload = payload.ok_or(Error::InvalidSubtitle("missing WebVTT cue payload"))?;
				// Inline timestamps sit on the source timeline, which only `ctim` anchors.
				let payload = if let Some(origin) = origin {
					let origin = text::timestamp(&origin).map_err(Error::InvalidSubtitle)?;
					text::rebase(&payload, start..end, origin).map_err(Error::InvalidSubtitle)?
				} else if text::has_timestamp(&payload) {
					return Err(Error::InvalidSubtitle("inline WebVTT timestamp has no cue origin").into());
				} else {
					payload
				};
				text::append(
					&mut output,
					Cue {
						start,
						end,
						body: &payload,
						id: id.as_deref().unwrap_or_default(),
						settings: settings.as_deref().unwrap_or_default(),
					},
				)
				.map_err(Error::InvalidSubtitle)?;
			}
			b"vtta" => {
				let value = std::str::from_utf8(&body).map_err(|_| Error::InvalidSubtitle("invalid WebVTT UTF-8"))?;
				if !value.is_empty() {
					text::comments(&mut output, value).map_err(Error::InvalidSubtitle)?;
				}
			}
			_ => return Err(Error::InvalidSubtitle("unsupported WebVTT sample box").into()),
		}
	}
	Ok(output.into())
}
