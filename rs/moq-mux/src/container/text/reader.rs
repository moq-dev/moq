use std::task::{Poll, ready};

use hang::Catalog;
use hang::catalog::TextConfig;

use super::{Cue, Decoder};
use crate::catalog::Stream;
use crate::container::ExportSource;
use crate::container::consumer::Event;

/// Reads one text rendition's cues in start order, each once every cue starting before it is final.
///
/// It reads the first text rendition in a catalog-narrowed stream whose format a [`Decoder`]
/// supports, warning when several are listed, keeps it while the catalog lists it, and follows it
/// as the catalog moves it to another track, as the Annex-B exporters follow their rendition.
pub(crate) struct Reader<S: Stream> {
	source: crate::Source,
	catalog: Option<S>,
	delay: crate::container::Delay,
	track: Option<Track>,
	/// Cues decoded but not yet settled, in start order.
	queue: Vec<Cue>,
	/// Cues a replaced source left, all final, released before any of its successor's.
	ready: std::collections::VecDeque<Cue>,
	/// The latest frame timestamp read, which a replacement source resumes past.
	playhead: Option<moq_net::Timestamp>,
}

struct Track {
	name: String,
	config: TextConfig,
	source: ExportSource,
	decoder: Decoder,
	/// The source ended: every queued cue is final.
	ended: bool,
}

impl<S: Stream> Reader<S> {
	pub fn new(source: crate::Source, catalog: S) -> Self {
		Self {
			source,
			catalog: Some(catalog),
			delay: crate::container::Delay::default(),
			track: None,
			queue: Vec::new(),
			ready: Default::default(),
			playhead: None,
		}
	}

	pub fn with_delay(mut self, delay: crate::container::Delay) -> Self {
		self.delay = delay;
		self
	}

	/// The next settled cue, or `None` once the catalog and the rendition both end.
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Cue>>> {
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
			if let Some(cue) = self.settled() {
				return Poll::Ready(Ok(Some(cue)));
			}
			let Some(track) = self.track.as_mut().filter(|track| !track.ended) else {
				return if self.catalog.is_none() {
					Poll::Ready(Ok(None))
				} else {
					Poll::Pending
				};
			};
			match ready!(track.source.poll_event(waiter))? {
				Some(Event::Frame { frame, .. }) => {
					// A replacement source starts where the previous one left off.
					if self.playhead.is_some_and(|playhead| frame.timestamp < playhead) {
						continue;
					}
					self.playhead = Some(frame.timestamp);
					let cues = track.decoder.decode(&frame)?;
					self.queue(cues);
				}
				Some(Event::FrameEnd { end, .. }) => {
					let cue = track.decoder.end(end);
					self.queue(cue);
				}
				Some(Event::GroupEnd | Event::Cut { .. }) => track.decoder.group_end(),
				None => track.ended = true,
			}
		}
	}

	fn queue(&mut self, cues: impl IntoIterator<Item = Cue>) {
		for cue in cues {
			let start = cue.start;
			let at = self.queue.partition_point(|queued| queued.start <= start);
			self.queue.insert(at, cue);
		}
	}

	/// The earliest queued cue, once nothing earlier can still arrive.
	fn settled(&mut self) -> Option<Cue> {
		if let Some(cue) = self.ready.pop_front() {
			return Some(cue);
		}
		let first = self.queue.first()?;
		let track = self.track.as_ref();
		let ready = match track {
			None => true,
			Some(track) if track.ended => true,
			Some(track) => track.decoder.ready(first.start),
		};
		ready.then(|| self.queue.remove(0))
	}

	fn update_catalog(&mut self, catalog: &Catalog) -> crate::Result<()> {
		let mut catalog = catalog.clone();
		self.source.retain_selectable(&mut catalog);

		let picked = catalog
			.text
			.renditions
			.iter()
			.filter(|(name, config)| {
				Decoder::supports(&config.format) && crate::catalog::hang::supported_text(name, &config.container)
			})
			.collect::<Vec<_>>();
		if picked.len() > 1 {
			tracing::warn!(
				count = picked.len(),
				"multiple text renditions in catalog snapshot; keeping the one being read, else the first. Narrow with --text-name to pick one."
			);
		}
		// Keep the rendition being read while the catalog lists it, so a later rendition sorting
		// first doesn't take over partway through the file.
		let current = self.track.as_ref().map(|track| track.name.as_str());
		let keep = picked.iter().position(|(name, _)| Some(name.as_str()) == current);
		let Some((name, config)) = picked.into_iter().nth(keep.unwrap_or(0)) else {
			// Cues already decoded still go out; the rendition only stops adding more.
			if let Some(track) = self.track.as_mut() {
				track.ended = true;
			}
			return Ok(());
		};

		if self
			.track
			.as_ref()
			.is_some_and(|track| track.name == *name && track.config == *config && !track.ended)
		{
			return Ok(());
		}

		let Some(source) = ExportSource::for_text(&self.source, name, config, self.delay)? else {
			unreachable!("invalid broadcast references were removed above");
		};
		let previous = self.track.take();
		let previous = match previous {
			// The same rendition on a new track keeps its decoding state and queue.
			Some(previous) if previous.name == *name && previous.config.format == config.format => Some(previous),
			// Nothing more reaches what the old rendition queued, so it is all final.
			previous => {
				self.ready.extend(self.queue.drain(..));
				previous.filter(|previous| previous.name == *name)
			}
		};
		let (source, decoder) = match previous {
			Some(previous) if previous.config.format == config.format => {
				(source.continuing(&previous.source), previous.decoder)
			}
			Some(previous) => (source.continuing(&previous.source), Decoder::new(&config.format)?),
			None => (source, Decoder::new(&config.format)?),
		};
		self.track = Some(Track {
			name: name.clone(),
			config: config.clone(),
			source,
			decoder,
			ended: false,
		});
		Ok(())
	}
}
