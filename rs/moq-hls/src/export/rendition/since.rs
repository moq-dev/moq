//! How far back a rendition's current config reaches, for a live window joining behind the edge.

use std::task::{Poll, ready};

use moq_mux::catalog::{CatalogFormat, Consumer, History, Stream, Subscribing};

use super::Rendition;
use crate::Result;

/// The most updates holding another config one search reads.
const MAX_CHANGES: usize = 1 << 16;

/// How much of the window a rendition joins its config decodes.
pub(super) enum Reached {
	/// All of it, or the catalog has no timeline to place a switch on or ended with its broadcast.
	Whole,
	/// Only what starts at or after this time, in nanoseconds.
	From(u128),
	/// The catalog couldn't say.
	Unknown,
}

/// Finds when the catalog last switched a rendition to the config it decodes under now, reading
/// only the updates in force over the window it joins.
pub(super) struct Since {
	broadcast: moq_net::broadcast::Consumer,
	format: CatalogFormat,
	step: Step,
	reached: Reached,
	/// The last update read has another config.
	other: bool,
	/// The updates read that have another config.
	changes: usize,
	budget: kio::coop::Budget,
}

#[expect(
	clippy::large_enum_variant,
	reason = "one per join, and the reading variant is the working state"
)]
enum Step {
	Subscribing(Subscribing<()>),
	/// Waiting for the newest update, which the window is measured back from.
	Newest(Consumer),
	Reading(History),
}

impl Since {
	/// `None` when the embedder supplies the catalog, so the broadcast has none to read.
	pub(super) fn new(rendition: &Rendition) -> Option<Self> {
		let format = *rendition.fanout.format.get()?;
		let broadcast = rendition.source.broadcast();
		Some(Self {
			step: Step::Subscribing(Subscribing::new(&broadcast, format)),
			broadcast,
			format,
			reached: Reached::Whole,
			other: false,
			changes: 0,
			budget: kio::coop::Budget::new(32),
		})
	}

	/// How far back the config reaches. `rendition` is passed in, so a search waiting here never keeps
	/// it alive.
	pub(super) fn poll(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Reached> {
		Poll::Ready(ready!(self.poll_search(rendition, waiter)).unwrap_or_else(|err| {
			// An ended broadcast refuses the catalog, while the media already held still drains.
			if self.broadcast.is_closed() {
				return Reached::Whole;
			}
			tracing::warn!(rendition = rendition.name, %err, "joining at the live edge without the catalog's history");
			Reached::Unknown
		}))
	}

	fn poll_search(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Reached>> {
		loop {
			ready!(self.budget.poll_yield(waiter));
			match &mut self.step {
				Step::Subscribing(subscribing) => {
					self.step = Step::Newest(ready!(subscribing.poll_ok(waiter))?);
				}
				Step::Newest(consumer) => {
					let newest = ready!(consumer.poll_next(waiter))?.and_then(|update| update.at.as_nanos().ok());
					let Some(newest) = newest else {
						return Poll::Ready(Ok(Reached::Whole));
					};
					let start = newest.saturating_sub(rendition.reach().as_nanos());
					let span = Some(super::super::timestamp(start))..None;
					self.step = Step::Reading(History::new(&self.broadcast, self.format, span));
				}
				Step::Reading(history) => {
					let Some(update) = ready!(history.poll_next(waiter))? else {
						// The update switching to this config is missing.
						if self.other {
							return Poll::Ready(Ok(Reached::Unknown));
						}
						return Poll::Ready(Ok(std::mem::replace(&mut self.reached, Reached::Whole)));
					};
					// One that leaves the rendition out, or moves it to another track, says nothing of the
					// media on this one.
					let Some(config) = (rendition.config_of(&update.value)).filter(|config| rendition.reads(config))
					else {
						continue;
					};
					let other = !rendition.matches(&config);
					if other {
						// Updates that only revise a measurement, such as the bitrate, are not counted.
						self.changes += 1;
						if self.changes > MAX_CHANGES {
							return Poll::Ready(Ok(Reached::Unknown));
						}
					} else if self.other {
						self.reached = update.at.as_nanos().map_or(Reached::Unknown, Reached::From);
					}
					self.other = other;
				}
			}
		}
	}
}
