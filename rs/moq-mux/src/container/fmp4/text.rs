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
	/// The exclusive decode end of the previous fragment, or none after a discontinuity.
	pub end_decode_time: Option<u64>,
	/// The exclusive decode end of the last published sample; the next one may not start before it.
	pub published_end: Option<u64>,
	pub discontinuity: bool,
	/// A final sample with no duration, held until the track's next `tfdt` ends it.
	pub held: Option<Held>,
	/// The held sample a later fragment ended, published once that fragment is validated.
	pub ended: Option<(Sample, Timestamp, bytes::Bytes)>,
	/// Whether the catalog already carries this track's initial fragment span.
	pub jitter_declared: bool,
}

/// The largest text sample held across fragments for its duration: one per track stays within
/// [`MAX_HELD_BYTES`](super::MAX_HELD_BYTES) whatever the track count.
const MAX_UNENDED_BYTES: usize = super::MAX_HELD_BYTES / super::MAX_TRACKS;

#[derive(Clone)]
pub(super) struct Sample {
	pub range: std::ops::Range<usize>,
	/// Its decode time.
	dts: u64,
	source: Timestamp,
	timestamp: Timestamp,
	/// Unknown for a final sample that the next fragment ends.
	duration: Option<Timestamp>,
}

pub(super) enum Held {
	/// Planned in the current moof, before its bytes arrive.
	Planned,
	/// Its bytes arrived, waiting for the track's next `tfdt` to end it.
	Arrived { sample: Sample, data: bytes::Bytes },
}

impl Track {
	pub fn prepare<E: crate::catalog::hang::CatalogExt>(
		&mut self,
		traf: &mp4_atom::Traf,
		resolver: &mut sample::Resolver,
		timebase: &mut crate::catalog::Timebase<E>,
	) -> crate::Result<Vec<Sample>> {
		let mut dts = traf.tfdt.as_ref().ok_or(Error::MissingTfdt)?.base_media_decode_time;
		// Overlap is checked as samples publish: ffmpeg's samples without cues overlap the next one.
		// A refused successor leaves the sample held, so finishing still fails its track.
		let mut ended = None;
		match &self.held {
			None => {}
			Some(Held::Planned) => {
				return Err(
					Error::InvalidSubtitle("subtitle fragment follows a durationless sample in the same moof").into(),
				);
			}
			// A discontinuity forgot the end, so this `tfdt` is on another timeline.
			Some(Held::Arrived { .. }) if self.end_decode_time.is_none() => {
				return Err(Error::UnendedTextSample.into());
			}
			Some(Held::Arrived { sample, .. }) => match dts.checked_sub(sample.dts) {
				None => return Err(Error::InvalidSubtitle("subtitle fragment overlaps the previous one").into()),
				Some(span) => ended = Some(Timestamp::new(span, self.timescale)?),
			},
		}
		if let Some(duration) = ended
			&& let Some(Held::Arrived { sample, data }) = self.held.take()
		{
			self.ended = Some((sample, duration, data));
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
				dts: start,
				source: Timestamp::new(pts, self.timescale)?,
				timestamp: timebase.shift(Timestamp::new(presented, self.timescale)?)?,
				duration,
			};
			if duration.is_none() {
				if sample.range.len() > MAX_UNENDED_BYTES {
					return Err(Error::UnendedTextSampleTooLarge(sample.range.len()).into());
				}
				self.held = Some(Held::Planned);
			}
			samples.push(sample);
		}
		self.end_decode_time = Some(dts);
		Ok(samples)
	}

	/// The media span covered by a fragment's samples: how late its earliest cue arrives behind
	/// its timestamp once the fragment finishes muxing.
	pub fn jitter(samples: &[Sample]) -> crate::Result<Option<std::time::Duration>> {
		let Some(first) = samples.first() else {
			return Ok(None);
		};
		let mut earliest = first.timestamp;
		let mut end = earliest;
		for sample in samples {
			if sample.timestamp < earliest {
				earliest = sample.timestamp;
			}
			let reach = match sample.duration {
				Some(duration) => sample.timestamp.checked_add(duration)?,
				None => sample.timestamp,
			};
			end = crate::container::later(end, reach);
		}
		let span: std::time::Duration = end.checked_sub(earliest)?.try_into()?;
		Ok((!span.is_zero()).then_some(span))
	}

	/// Record a fragment's media span on the estimator, and advertise it in the catalog once.
	pub fn observe_jitter(&mut self, jitter: std::time::Duration) -> crate::Result<()> {
		if jitter.is_zero() {
			return Ok(());
		}
		self.producer.reorder(jitter);
		if !self.jitter_declared {
			self.producer.raise_jitter(jitter)?;
			self.jitter_declared = true;
		}
		Ok(())
	}

	/// Publish a sample whose bytes have arrived, or hold an unended one until it is ended.
	///
	/// A sample without cues is dropped: ffmpeg writes empty documents that overlap the next cue.
	pub fn write(&mut self, sample: &Sample, data: &[u8]) -> crate::Result<()> {
		let cues = match self.format {
			Format::Vtt { .. } => vtt_cues(data),
			Format::Ttml => ttml::cues(data),
		};
		if !cues {
			// Rendered over no time only to refuse one that is malformed.
			self.render(sample, sample.timestamp, data)?;
			if sample.duration.is_none() {
				self.held = None;
			}
			return Ok(());
		}
		match sample.duration {
			Some(duration) => self.publish(sample, duration, data),
			None => {
				self.held = Some(Held::Arrived {
					sample: sample.clone(),
					data: bytes::Bytes::copy_from_slice(data),
				});
				Ok(())
			}
		}
	}

	/// Publish the held sample a validated fragment ended, keeping it until it publishes so a
	/// refused one still fails the track when it finishes.
	///
	/// One ended where it starts is shown for no time, so it is dropped like a sample without
	/// cues, once validated: ffmpeg writes a cue starting and ending on one video frame this way.
	pub fn flush(&mut self) -> crate::Result<()> {
		if let Some((sample, duration, data)) = self.ended.clone() {
			match duration.value() {
				0 => drop(self.render(&sample, sample.timestamp, &data)?),
				_ => self.publish(&sample, duration, &data)?,
			}
			self.ended = None;
		}
		Ok(())
	}

	/// Drop the held sample, whose end a rejoin lost.
	pub fn rejoin(&mut self) {
		self.held = None;
		self.ended = None;
	}

	/// End the track, or give up only this track ([`Error::UnendedTextSample`]) if a cue never
	/// published: one is still held with nothing to end it, or a refused moof ended it before it
	/// could flush. Returns whether it failed.
	///
	/// One only planned never arrived, so the input's own refusal or truncation reports it.
	pub fn finish(&mut self) -> crate::Result<bool> {
		let unpublished = self.ended.take().is_some();
		let held = matches!(self.held.take(), Some(Held::Arrived { .. }));
		if unpublished || held {
			// Given up here; its owner drops it so its readers see it end unfinished.
			self.producer.fail();
			return Ok(true);
		}
		self.producer.end()?;
		Ok(false)
	}

	fn publish(&mut self, sample: &Sample, duration: Timestamp, data: &[u8]) -> crate::Result<()> {
		if self.published_end.is_some_and(|end| sample.dts < end) {
			return Err(Error::InvalidSubtitle("subtitle sample overlaps the previous one").into());
		}
		let end = sample.timestamp.checked_add(duration)?;
		let payload = self.render(sample, end, data)?;
		// A durationless sample only learns its span when the next fragment ends it; record and
		// declare that span once its document has validated.
		if sample.duration.is_none() {
			self.observe_jitter(std::time::Duration::try_from(duration)?)?;
		}
		if self.discontinuity {
			self.producer.discontinuity()?;
			self.discontinuity = false;
		}
		self.producer.write(crate::container::Frame {
			timestamp: sample.timestamp,
			decode: None,
			duration: Some(duration),
			keyframe: true,
			payload,
		})?;
		self.producer.cut(None)?;
		self.published_end = Some(sample.dts.checked_add(duration.value()).ok_or(Error::PtsOverflow)?);
		Ok(())
	}

	/// Serialize a sample presenting until `end` on the catalog clock.
	fn render(&self, sample: &Sample, end: Timestamp, data: &[u8]) -> crate::Result<bytes::Bytes> {
		let Sample { source, timestamp, .. } = *sample;
		Ok(match &self.format {
			Format::Vtt { header } => vtt(header, data, timestamp, end)?,
			Format::Ttml => ttml::rewrite(
				data,
				source,
				timestamp.convert(hang::container::TIMESCALE)?..end.convert(hang::container::TIMESCALE)?,
			)
			.map_err(Error::InvalidSubtitle)?
			.into(),
		})
	}
}

/// Whether a WebVTT sample holds a cue: one of only `vtte` and `vtta` boxes presents nothing.
fn vtt_cues(mut data: &[u8]) -> bool {
	if data.is_empty() {
		return true;
	}
	while !data.is_empty() {
		match Any::decode_maybe(&mut data) {
			Ok(Some(Any::Unknown(kind, _))) if matches!(kind.as_ref(), b"vtte" | b"vtta") => {}
			_ => return true,
		}
	}
	false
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
