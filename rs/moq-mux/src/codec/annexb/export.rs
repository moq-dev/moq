use std::task::{Poll, ready};

use bytes::Bytes;
use hang::Catalog;
use hang::catalog::{VideoCodecKind, VideoConfig};

use super as annexb;
use crate::catalog::Stream;
use crate::catalog::schedule::{Schedule, Update};
use crate::container::consumer::Event;
use crate::container::{ExportSource, Resume};

/// Shared single-rendition Annex-B lifecycle.
pub(crate) struct Export<S: Stream, C: Codec> {
	codec: std::marker::PhantomData<C>,
	source: crate::Source,
	/// The rendition each catalog update picks.
	catalog: Schedule<S, Option<Pick>>,
	delay: crate::container::Delay,
	track: Option<Track>,
	/// The latest presentation time written. A switch to another rendition resumes at its first
	/// keyframe past it: a new subscription starts at the rendition's latest group, which for
	/// one re-enabled is the stale group it stopped on.
	playhead: Option<std::time::Duration>,
	/// Where the rendition last read stopped, by name, once the catalog picked none.
	stopped: Option<(String, Resume)>,
	/// The error that ended the track being read, until a catalog update yet to apply replaces it.
	failed: Option<crate::Error>,
}

/// The rendition an export reads: the best ranked of its codec.
#[derive(Clone, PartialEq)]
struct Pick {
	name: String,
	config: VideoConfig,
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
	/// The track ended or failed, so the catalog alone can go on.
	ended: bool,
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
			catalog: Schedule::new(catalog),
			delay: crate::container::Delay::default(),
			track: None,
			playhead: None,
			stopped: None,
			failed: None,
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

	/// Whether catalog updates wait for their media, rather than apply on arrival.
	fn timed(&self) -> bool {
		self.delay.max.is_none()
	}

	/// Poll for the next Annex B access unit, or `None` once the export ends.
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Bytes>>> {
		loop {
			loop {
				let source = &self.source;
				let pick = |catalog| Self::pick(source, catalog);
				match self.catalog.poll_arrived(self.delay.max.is_none(), waiter, pick)? {
					Poll::Ready(Some(update)) => self.update_catalog(update)?,
					Poll::Ready(None) | Poll::Pending => break,
				}
			}
			// In timed mode, don't read media while a catalog update is still in flight.
			if self.timed() && self.catalog.cutoff().is_none() && !self.catalog.caught_up(waiter) {
				return Poll::Pending;
			}
			if let Poll::Ready(bytes) = self.poll_track(waiter)? {
				return Poll::Ready(Ok(Some(bytes)));
			}
			// Everything before the update held was written.
			if self.reached(waiter) {
				if let Some(update) = self.catalog.take() {
					self.update_catalog(update)?;
				}
				continue;
			}
			// No update published so far replaces the track that failed.
			if self.failed.is_some() && self.catalog.caught_up(waiter) {
				return Poll::Ready(self.failed.take().map_or(Ok(None), Err));
			}
			return match self.track.as_ref().is_none_or(|track| track.ended) && !self.catalog.live() {
				true => Poll::Ready(Ok(None)),
				false => Poll::Pending,
			};
		}
	}

	/// The next access unit of the track being read, pending once it ended or was read up to the
	/// catalog update held.
	fn poll_track(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Bytes>> {
		let cutoff = self.catalog.cutoff();
		let timed = self.timed();
		loop {
			// Keep the resume position while the catalog can still move this rendition.
			let Some(track) = self.track.as_mut().filter(|track| !track.ended) else {
				return Poll::Pending;
			};
			let event = match ready!(track.source.poll_until(cutoff, waiter)) {
				Ok(event) => event,
				Err(err) if timed && track.source.lost() => {
					track.ended = true;
					self.failed = Some(err);
					return Poll::Pending;
				}
				Err(err) => return Poll::Ready(Err(err)),
			};
			let frame = match event {
				Some(Event::Frame { frame, .. }) => frame,
				Some(Event::FrameEnd { .. } | Event::GroupEnd | Event::Cut { .. }) => continue,
				None => {
					track.ended = true;
					return Poll::Pending;
				}
			};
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
			return Poll::Ready(Ok(bytes));
		}
	}

	/// Whether the catalog update held is due: the track being read got to it, ended, or is live and
	/// idle while the update moves off it.
	fn reached(&mut self, waiter: &kio::Waiter) -> bool {
		let Some(update) = self.catalog.held() else {
			return false;
		};
		let Some(cutoff) = update.at else {
			return false;
		};
		let Some(track) = self.track.as_mut().filter(|track| !track.ended) else {
			return true;
		};
		let kept = (update.value.as_ref()).is_some_and(|pick| pick.name == track.name && pick.config == track.config);
		track.source.gated(cutoff) || kept || track.source.caught_up(waiter)
	}

	/// The rendition `catalog` has an export read.
	fn pick(source: &crate::Source, mut catalog: Catalog) -> Option<Pick> {
		source.retain_selectable(&mut catalog);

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

		let (name, config) = picked.into_iter().next()?;
		Some(Pick {
			name: name.clone(),
			config: config.clone(),
		})
	}

	fn update_catalog(&mut self, update: Update<Option<Pick>>) -> crate::Result<()> {
		let timed = self.timed();
		let Update { value, since, .. } = update;
		let Some(Pick { name, config }) = value else {
			self.failed = None;
			if let Some(track) = self.track.take().filter(|_| timed) {
				self.stopped = Some((track.name, track.source.resume()));
			}
			return Ok(());
		};

		if let Some(track) = self.track.as_mut().filter(|t| t.name == name) {
			if track.config == config {
				return Ok(());
			}
			// Metadata like a bitrate estimate changes while the rendition reads the same track:
			// rebuilding the source would rejoin at the next keyframe, dropping the rest of the group.
			if track.source.reads(&self.source, &name, &config) && track.source.note_catalog(&config) {
				track.convert = C::convert(&name, &config)?;
				track.config = config;
				return Ok(());
			}
		}

		let Some(source) = ExportSource::for_video_raw(&self.source, &name, &config, self.delay)? else {
			unreachable!("invalid broadcast references were removed above");
		};
		let convert = C::convert(&name, &config)?;
		let source = match &self.track {
			Some(previous) if timed => source.continuing(&previous.source).replacing(since),
			Some(previous) if previous.name == name => source.continuing(&previous.source),
			Some(_) => source,
			// Nothing was listed to read since the last rendition stopped.
			None => match &self.stopped {
				Some((stopped, resume)) if *stopped == name => source.resuming(resume).listed(since),
				_ => source.listed(since),
			},
		};

		self.stopped = None;
		self.failed = None;
		self.track = Some(Track {
			name,
			config,
			source,
			convert,
			joining: true,
			ended: false,
		});

		Ok(())
	}
}

#[cfg(test)]
mod test;
