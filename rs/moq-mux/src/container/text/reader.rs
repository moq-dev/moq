use std::task::{Poll, ready};
use std::time::Duration;

use hang::Catalog;
use hang::catalog::TextConfig;
use moq_net::Timestamp;

use super::{Cue, Decoder, Error, Queue};
use crate::catalog::Stream;
use crate::catalog::schedule::{Schedule, Update};
use crate::container::ExportSource;
use crate::container::consumer::Event;

/// Reads one text rendition's cues in start order, each once every cue starting before it is final.
///
/// It reads the first text rendition in a catalog-narrowed stream whose format a [`Decoder`]
/// supports, warning when several are listed, keeps it while the catalog lists it, and follows it
/// as the catalog moves it to another track, as the Annex-B exporters follow their rendition.
pub(crate) struct Reader<S: Stream> {
	source: crate::Source,
	/// The rendition each catalog update picks.
	catalog: Schedule<S, Option<Pick>>,
	delay: crate::container::Delay,
	track: Option<Track>,
	/// Cues decoded but not yet settled.
	queue: Queue,
	/// The latest frame time read, which a replacement source resumes past.
	playhead: Option<Duration>,
	/// The error that ended the track being read, until a catalog update yet to apply replaces it.
	failed: Option<crate::Error>,
}

/// The rendition a catalog snapshot has the reader read.
#[derive(Clone, PartialEq)]
struct Pick {
	name: String,
	config: TextConfig,
}

struct Track {
	pick: Pick,
	source: ExportSource,
	decoder: Decoder,
	/// The playhead as this track took over from another, before which it adds nothing.
	resumed: Option<Duration>,
	/// Frames are dropped until one reaches `resumed`. Later ones may step back, as a transcript's
	/// final revision does.
	joining: bool,
	/// The track ended, failed, or left the catalog: every queued cue is final.
	ended: bool,
	/// The catalog stopped listing it, rather than the track ending.
	unlisted: bool,
}

impl<S: Stream> Reader<S> {
	pub fn new(source: crate::Source, catalog: S) -> Self {
		Self {
			source,
			catalog: Schedule::new(catalog),
			delay: crate::container::Delay::default(),
			track: None,
			queue: Queue::default(),
			playhead: None,
			failed: None,
		}
	}

	pub fn with_delay(mut self, delay: crate::container::Delay) -> Self {
		self.delay = delay;
		self
	}

	/// Whether catalog updates wait for their media, rather than apply on arrival.
	fn timed(&self) -> bool {
		self.delay.max.is_none()
	}

	/// The next settled cue, or `None` once the catalog and the rendition both end.
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Cue>>> {
		let timed = self.timed();
		loop {
			loop {
				let source = &self.source;
				let current = self.track.as_ref().map(|track| track.pick.name.as_str());
				let pick = |catalog| Self::pick(source, current, catalog);
				match self.catalog.poll_arrived(timed, waiter, pick)? {
					Poll::Ready(Some(update)) => self.update_catalog(update)?,
					Poll::Ready(None) | Poll::Pending => break,
				}
			}
			// In timed mode, don't read cues while a catalog update is still in flight.
			if timed && self.catalog.cutoff().is_none() && !self.catalog.caught_up(waiter) {
				return Poll::Pending;
			}
			if let Poll::Ready(cue) = self.poll_track(waiter)? {
				return Poll::Ready(Ok(Some(cue)));
			}
			// Everything before the update held was read.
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

	/// The next settled cue of the track being read, pending once it ended or was read up to the
	/// catalog update held.
	fn poll_track(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Cue>> {
		let cutoff = self.catalog.cutoff();
		let timed = self.timed();
		loop {
			if let Some(cue) = self.settled() {
				return Poll::Ready(Ok(cue));
			}
			let Some(track) = self.track.as_mut().filter(|track| !track.ended) else {
				return Poll::Pending;
			};
			let event = match ready!(track.source.poll_until(cutoff, waiter)) {
				Ok(event) => event,
				Err(err) if timed && track.source.lost() => {
					self.failed = Some(err);
					None
				}
				Err(err) => return Poll::Ready(Err(err)),
			};
			// The source passes over most lost groups on its way to the next event.
			if track.source.take_missed()
				&& let Some(cue) = track.decoder.cut()
			{
				self.queue.push(cue)?;
			}
			match event {
				Some(Event::Frame { frame, .. }) => {
					let at = Duration::try_from(frame.timestamp).map_err(|_| Error::Overflow)?;
					if track.joining && track.resumed.is_some_and(|resumed| at < resumed) {
						continue;
					}
					track.joining = false;
					self.playhead = self.playhead.max(Some(at));
					for cue in track.decoder.decode(&frame)? {
						self.queue.push(cue)?;
					}
				}
				Some(Event::FrameEnd { end, .. }) => {
					if let Some(cue) = track.decoder.end(end)? {
						self.queue.push(cue)?;
					}
				}
				Some(Event::GroupEnd) => {
					let end = (track.source.group_end())
						.map(|end| Timestamp::try_from(end).map_err(|_| Error::Overflow))
						.transpose()?;
					track.decoder.group_end(end)?;
				}
				Some(Event::Cut { .. }) => {
					if let Some(cue) = track.decoder.cut() {
						self.queue.push(cue)?;
					}
				}
				None => Self::end(track, &mut self.queue)?,
			}
		}
	}

	/// Nothing more is read of `track`, so every cue it can still give is queued.
	fn end(track: &mut Track, queue: &mut Queue) -> crate::Result<()> {
		track.ended = true;
		track.source.stop();
		if let Some(cue) = track.decoder.cut() {
			queue.push(cue)?;
		}
		Ok(())
	}

	/// The earliest queued cue, once nothing earlier can still arrive.
	fn settled(&mut self) -> Option<Cue> {
		let start = self.queue.first()?.start;
		let at = crate::container::time(start);
		let ready = match &self.track {
			Some(track) if !track.ended => track.decoder.ready(start) || (track.joining && at <= track.resumed),
			// A rendition replacing it may still start before the cue.
			_ => self.catalog.cutoff().is_none_or(|cutoff| at < Some(cutoff)),
		};
		if ready { self.queue.pop() } else { None }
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
		let kept = update.value.as_ref() == Some(&track.pick);
		track.source.gated(cutoff) || kept || track.source.caught_up(waiter)
	}

	/// The rendition `catalog` has the reader read: `current` while it is listed, so one sorting
	/// first doesn't take over partway through the file, else the first.
	fn pick(source: &crate::Source, current: Option<&str>, mut catalog: Catalog) -> Option<Pick> {
		source.retain_selectable(&mut catalog);
		catalog.text.renditions.retain(|name, config| {
			Decoder::supports(&config.format) && crate::catalog::hang::supported_text(name, &config.container)
		});
		let mut renditions = catalog.text.renditions;
		let count = renditions.len();
		let (name, config) = match current.and_then(|name| renditions.remove_entry(name)) {
			Some(kept) => kept,
			None => {
				let first = renditions.pop_first()?;
				if count > 1 {
					tracing::warn!(
						count,
						rendition = first.0,
						"multiple text renditions in catalog snapshot; using the first. \
						 Narrow with catalog::Select to pick one explicitly."
					);
				}
				first
			}
		};
		Some(Pick { name, config })
	}

	fn update_catalog(&mut self, update: Update<Option<Pick>>) -> crate::Result<()> {
		let timed = self.timed();
		let Update { value, at, since } = update;
		let Some(pick) = value else {
			self.failed = None;
			// Cues already decoded still go out; the rendition only stops adding more.
			if let Some(track) = self.track.as_mut().filter(|track| !track.unlisted) {
				track.unlisted = true;
				Self::end(track, &mut self.queue)?;
				// The rendition is written up to where the catalog dropped it.
				if let Some(at) = at {
					self.queue.truncate(at);
				}
			}
			return Ok(());
		};

		if let Some(track) = self.track.as_mut().filter(|track| !track.unlisted) {
			// Metadata like a label or a jitter changes while the rendition reads the same track.
			let kept = track.pick.name == pick.name
				&& track.pick.config.same_identity(&pick.config)
				&& track.source.reads(&self.source, &pick.name, &pick.config);
			if kept {
				track.decoder.reclip(&pick.config);
				track.pick = pick;
				return Ok(());
			}
		}

		let Some(source) = ExportSource::for_text(&self.source, &pick.name, &pick.config, self.delay)? else {
			unreachable!("invalid broadcast references were removed above");
		};
		let source = match &mut self.track {
			None => source.listed(since),
			Some(previous) => {
				// Nothing on the new track says what followed the old one's last cue. Cues it queued
				// past the replacement go out in order with the new one's.
				if !previous.ended {
					Self::end(previous, &mut self.queue)?;
				}
				if let Some(at) = at.filter(|_| !previous.unlisted) {
					self.queue.truncate(at);
				}
				let renamed = previous.pick.name != pick.name;
				match previous.unlisted {
					// Nothing was listed to read since the rendition stopped.
					true if !renamed => source.resuming(&previous.source.resume()).listed(since),
					true => source.listed(since),
					false if timed => source.continuing(&previous.source).replacing(since),
					false if !renamed => source.continuing(&previous.source),
					// The playhead leaves out what the previous rendition covered.
					false => source,
				}
			}
		};
		self.failed = None;
		self.track = Some(Track {
			decoder: Decoder::of(&pick.config)?,
			pick,
			source,
			resumed: self.playhead,
			joining: true,
			ended: false,
			unlisted: false,
		});
		Ok(())
	}
}

#[cfg(test)]
mod test;
