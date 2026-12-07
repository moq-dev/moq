//! The derivative catalog: the source's renditions by reference, plus the transcript.

use hang::catalog::{TextConfig, TextFormat, TextRole};
use moq_net::path::Relative;

use crate::Error;

/// The transcript track's name in the derivative broadcast.
pub(crate) const TRACK: &str = "transcript";

/// How a player's menu tells the transcript apart from captions the source carries.
const LABEL: &str = "Auto-generated";

/// The derivative catalog's producer, and what it last published.
pub(crate) struct Derived {
	producer: moq_mux::catalog::Producer,
	/// Where the source's renditions are referenced from, when they are passed through.
	source: Option<Relative>,
	/// The source `sync.clock` first published under, which the transcript's times keep.
	clock: Option<Option<hang::catalog::Clock>>,
	/// The last publish's stamp, in the catalog track's scale. Every later one passes it.
	last: Option<moq_net::Timestamp>,
}

/// What the derivative lists beside the source's renditions.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Transcript {
	/// Whether the source has audio to transcribe.
	pub audio: bool,
	/// The language the final segments agreed on.
	pub lang: Option<String>,
}

impl Derived {
	/// Register the (empty) derivative catalog on `output`.
	pub fn new(output: &mut moq_net::broadcast::Producer, source: Option<Relative>) -> Result<Self, Error> {
		Ok(Self {
			producer: moq_mux::catalog::Producer::new(output, moq_mux::catalog::Config::default())?,
			source,
			clock: None,
			last: None,
		})
	}

	/// Publish `source` with `transcript`, stamped at `at` on the source clock.
	///
	/// A stamp that does not pass the last publish lands one unit past it, so the catalog never
	/// rewinds and no change is dropped.
	pub fn publish(
		&mut self,
		source: &moq_mux::catalog::hang::Catalog,
		transcript: &Transcript,
		at: moq_net::Timestamp,
	) -> Result<(), Error> {
		let at = self.stamp(at)?;
		// The transcript's times only mean something under the clock it first published under,
		// so a source that changes its clock keeps the derivative on the first.
		let clock = *self.clock.get_or_insert(source.sync.clock);
		let mut guard = self.producer.modify(at)?;
		populate(&mut guard, source, transcript, self.source.as_ref())?;
		guard.sync.clock = clock;
		guard.commit()?;
		self.last = Some(at);
		Ok(())
	}

	fn stamp(&self, at: moq_net::Timestamp) -> Result<moq_net::Timestamp, Error> {
		let at = match at.scale() {
			Some(_) => at,
			None => moq_net::Timestamp::ZERO,
		};
		let at = hang::Catalog::default_track_info().rescale(at)?;
		match self.last {
			Some(last) if at.value() <= last.value() => {
				let scale = last
					.scale()
					.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
				let next = last
					.value()
					.checked_add(1)
					.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
				Ok(moq_net::Timestamp::new(next, scale)?)
			}
			_ => Ok(at),
		}
	}

	/// End the derivative catalog, once the source ends.
	pub fn finish(&mut self) -> Result<(), Error> {
		Ok(self.producer.finish()?)
	}
}

/// The transcript's catalog entry.
pub(crate) fn entry(lang: Option<String>) -> TextConfig {
	let mut config = TextConfig::new(TextFormat::Transcript);
	config.role = TextRole::Caption;
	config.label = Some(LABEL.to_string());
	config.lang = lang;
	config
}

/// Fill the derivative catalog: the transcript, once the source has audio, and when `rel` is set
/// every source rendition referenced through it, so players fetch those tracks from the source.
fn populate(
	out: &mut moq_mux::catalog::hang::Catalog,
	source: &moq_mux::catalog::hang::Catalog,
	transcript: &Transcript,
	rel: Option<&Relative>,
) -> Result<(), Error> {
	out.video = hang::catalog::Video::default();
	out.audio = hang::catalog::Audio::default();
	out.text = hang::catalog::Text::default();

	if transcript.audio {
		out.text.insert(TRACK, entry(transcript.lang.clone()))?;
	}

	let Some(rel) = rel else {
		return Ok(());
	};

	out.video.display = source.video.display.clone();
	out.video.rotation = source.video.rotation;
	out.video.flip = source.video.flip;
	out.sync.interval = out.sync.interval.or(source.sync.interval);

	// A rendition already referencing another broadcast is skipped: composing relative paths is
	// a follow-up, as in moq-transcode.
	for (name, config) in source
		.video
		.renditions
		.iter()
		.filter(|(_, config)| config.broadcast.is_none())
	{
		let mut config = config.clone();
		config.broadcast = Some(rel.clone());
		out.video.insert(name, config)?;
	}
	for (name, config) in source
		.audio
		.renditions
		.iter()
		.filter(|(_, config)| config.broadcast.is_none())
	{
		let mut config = config.clone();
		config.broadcast = Some(rel.clone());
		out.audio.insert(name, config)?;
	}
	for (name, config) in source
		.text
		.renditions
		.iter()
		.filter(|(_, config)| config.broadcast.is_none())
	{
		let mut config = config.clone();
		config.broadcast = Some(rel.clone());
		if out.text.insert(name, config).is_err() {
			tracing::warn!(rendition = %name, "source text rendition collides with the transcript; skipping");
		}
	}
	Ok(())
}
