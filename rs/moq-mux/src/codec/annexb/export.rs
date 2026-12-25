use std::task::{Poll, ready};

use bytes::Bytes;
use hang::Catalog;
use hang::catalog::{VideoCodecKind, VideoConfig};

use super as annexb;
use crate::catalog::Stream;
use crate::container::{ExportSource, MediaSpec};

/// Shared single-rendition Annex-B lifecycle.
pub(crate) struct Export<S: Stream, C: Codec> {
	codec: std::marker::PhantomData<C>,
	source: crate::Source,
	catalog: Option<S>,
	delay: crate::container::Delay,
	track: Option<Track>,
	/// The latest presentation time written. A switch to another rendition resumes at its first
	/// keyframe past it: a new subscription starts at the rendition's latest group, which for
	/// one re-enabled is the stale group it stopped on.
	playhead: Option<std::time::Duration>,
}

struct Track {
	name: String,
	/// The catalog entry this track was last updated from.
	config: VideoConfig,
	source: ExportSource,
	/// A decoder description supplies length-prefix size and any out-of-band parameter sets.
	/// Without one, the payload is already Annex-B.
	convert: Option<Convert>,
	/// Frames are dropped until a keyframe past the playhead.
	joining: bool,
}

pub(crate) struct Convert {
	pub(crate) length_size: usize,
	pub(crate) keyframe_prefix: Bytes,
}

pub(crate) trait Codec {
	const KIND: VideoCodecKind;
	fn convert(name: &str, config: &VideoConfig) -> crate::Result<Option<Convert>>;
}

impl<S: Stream, C: Codec> Export<S, C> {
	pub fn new(source: crate::Source, catalog: S) -> Self {
		Self {
			codec: std::marker::PhantomData,
			source,
			catalog: Some(catalog),
			delay: crate::container::Delay::default(),
			track: None,
			playhead: None,
		}
	}

	/// Set how far behind the live edge the per-track source plays: [`Delay::min`](crate::container::Delay::min) is where it
	/// starts, and [`Delay::max`](crate::container::Delay::max) how late a group may fall before it is skipped.
	///
	/// See [`Consumer`](crate::container::Consumer) for the per-track start and skip behavior.
	/// Defaults to zero for both (start at the live edge, skip aggressively).
	pub fn with_delay(mut self, delay: crate::container::Delay) -> Self {
		self.delay = delay;
		self
	}

	/// Poll for the next Annex B access unit, or `None` once the export ends.
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Bytes>>> {
		while let Some(catalog) = self.catalog.as_mut() {
			match catalog.poll_next(waiter)? {
				Poll::Ready(Some(snapshot)) => self.update_catalog(&snapshot.value.without_ext())?,
				Poll::Ready(None) => {
					self.catalog = None;
					break;
				}
				Poll::Pending => break,
			}
		}

		loop {
			let Some(track) = self.track.as_mut() else {
				if self.catalog.is_none() {
					return Poll::Ready(Ok(None));
				}
				return Poll::Pending;
			};

			match ready!(track.source.poll_read(waiter))? {
				Some(frame) => {
					let timestamp = std::time::Duration::try_from(frame.timestamp)?;
					if track.joining {
						if !frame.keyframe || self.playhead.is_some_and(|playhead| timestamp <= playhead) {
							continue;
						}
						track.joining = false;
					}
					self.playhead = self.playhead.max(Some(timestamp));
					let bytes = match &track.convert {
						None => frame.payload,
						Some(convert) => {
							let prefix = frame.keyframe.then(|| convert.keyframe_prefix.as_ref());
							annexb::from_length_prefixed(&frame.payload, convert.length_size, prefix)?
						}
					};
					if bytes.is_empty() {
						continue;
					}
					return Poll::Ready(Ok(Some(bytes)));
				}
				None => {
					// Keep the resume position while the catalog can still move this rendition.
					return if self.catalog.is_none() {
						Poll::Ready(Ok(None))
					} else {
						Poll::Pending
					};
				}
			}
		}
	}

	fn update_catalog(&mut self, catalog: &Catalog) -> crate::Result<()> {
		let mut catalog = catalog.clone();
		self.source.retain_selectable(&mut catalog);

		// The catalog's ranking, so a publisher's main orientation wins over its secondary one.
		let picked = catalog
			.video
			.ranked()
			.filter(|(_, c)| c.codec.kind() == C::KIND)
			.collect::<Vec<_>>();

		if picked.len() > 1 {
			tracing::warn!(
				count = picked.len(),
				codec = ?C::KIND,
				"multiple matching renditions in catalog snapshot; using the best ranked. \
				 Narrow with catalog::Select to pick one explicitly."
			);
		}

		let Some((name, config)) = picked.into_iter().next() else {
			self.track = None;
			return Ok(());
		};

		if let Some(track) = self.track.as_mut().filter(|t| t.name == *name) {
			if track.config == *config {
				return Ok(());
			}
			// Metadata like a bitrate estimate changes while the rendition reads the same track:
			// rebuilding the source would rejoin at the next keyframe, dropping the rest of the group.
			if track.source.reads(&self.source, name, config) && track.source.note_catalog(config) {
				track.convert = C::convert(name, config)?;
				track.config = config.clone();
				return Ok(());
			}
		}

		let Some(source) = ExportSource::new(&self.source, name, MediaSpec::RawVideo(config), self.delay)? else {
			unreachable!("invalid broadcast references were removed above");
		};
		let convert = C::convert(name, config)?;
		let source = match self.track.as_ref().filter(|track| track.name == *name) {
			Some(previous) => source.continuing(&previous.source),
			None => source,
		};

		self.track = Some(Track {
			name: name.clone(),
			config: config.clone(),
			source,
			convert,
			joining: true,
		});

		Ok(())
	}
}

#[cfg(test)]
mod test;
