//! Which presentation window plays, as `@moq/watch`'s `window.ts` chooses it.

use std::collections::BTreeMap;
use std::task::Poll;
use std::time::Duration;

use hang::catalog::{AudioConfig, Reference, VideoConfig};

use crate::playback::Track;

/// The most openings asked about at once, newest first. A publisher schedules a splice or two ahead.
const MAX_PROBES: usize = 8;

/// A rendition carrying a presentation window.
pub(crate) trait Windowed: Reference {
	/// The declared bounds in `timescale` units.
	fn bounds(&self) -> (Option<u64>, Option<u64>, u32);

	/// The inclusive start, zero when undeclared.
	fn opens(&self) -> Duration {
		let (start, _, timescale) = self.bounds();
		time(start, timescale).unwrap_or_default()
	}

	/// The exclusive end, or `None` while it is open.
	fn closes(&self) -> Option<Duration> {
		let (_, end, timescale) = self.bounds();
		time(end, timescale)
	}

	/// Whether the window covers `at`.
	fn covers(&self, at: Duration) -> bool {
		self.opens() <= at && self.closes().is_none_or(|end| at < end)
	}
}

impl Windowed for AudioConfig {
	fn bounds(&self) -> (Option<u64>, Option<u64>, u32) {
		(self.start, self.end, self.timescale)
	}
}

impl Windowed for VideoConfig {
	fn bounds(&self) -> (Option<u64>, Option<u64>, u32) {
		(self.start, self.end, self.timescale)
	}
}

fn time(value: Option<u64>, timescale: u32) -> Option<Duration> {
	let timestamp = moq_net::Timestamp::from_scale(value?, u64::from(timescale)).ok()?;
	Duration::try_from(timestamp).ok()
}

/// A rendition to try: its name, its config, and the track it plays from.
type Candidate<C> = (String, C, Track);

/// Keep the renditions whose window covers `position`, or the next to open when none does. Without
/// a position every window that may still play stays, for [`join`] to choose from.
pub(crate) fn select<C: Windowed>(
	candidates: &mut Vec<Candidate<C>>,
	position: Option<Duration>,
	reached: Option<Duration>,
) {
	// Every rendition of a window that played is over, not just the one that played it.
	candidates.retain(|(_, config, _)| reached.is_none_or(|reached| config.closes().is_none_or(|end| end > reached)));
	let Some(position) = position else { return };
	let position = position.max(reached.unwrap_or_default());
	candidates.retain(|(_, config, _)| config.closes().is_none_or(|end| end > position));
	let next = candidates.iter().map(|(_, config, _)| config.opens()).min();
	let at = position.max(next.unwrap_or_default());
	candidates.retain(|(_, config, _)| config.covers(at));
}

/// Keep the renditions of the turn that is live now: the newest opening whose track carries media
/// and has not finished, or the newest of all when every one finished. Asks one rendition of each
/// opening for its metadata alone, and nothing when only one opening is on offer.
pub(crate) async fn join<C: Windowed>(source: &moq_mux::Source, candidates: &mut Vec<Candidate<C>>) {
	let mut openings = BTreeMap::new();
	for (name, config, _) in candidates.iter() {
		openings.entry(config.opens()).or_insert((name, config));
	}
	let Some(mut at) = openings.last_key_value().map(|(at, _)| *at) else {
		return;
	};
	if openings.len() > 1 {
		let mut probes: Vec<_> = openings
			.into_iter()
			.rev()
			.take(MAX_PROBES)
			.map(|(opens, (name, config))| (opens, Box::pin(live(source, name, config)), None))
			.collect();
		let live = kio::wait(|waiter| {
			for (_, probe, answer) in &mut probes {
				if answer.is_none()
					&& let Poll::Ready(live) = waiter.poll_future(probe.as_mut())
				{
					*answer = Some(live);
				}
			}
			// The newest live turn answered so far: a scheduled one has no media to answer with.
			if let Some((opens, ..)) = probes.iter().find(|(.., answer)| *answer == Some(true)) {
				return Poll::Ready(Some(*opens));
			}
			match probes.iter().all(|(.., answer)| answer.is_some()) {
				true => Poll::Ready(None),
				false => Poll::Pending,
			}
		})
		.await;
		at = live.unwrap_or(at);
	}
	candidates.retain(|(_, config, _)| config.covers(at));
	// The live edge may lie past a declared end, but never past an open one.
	if candidates.iter().any(|(_, config, _)| config.closes().is_none()) {
		candidates.retain(|(_, config, _)| config.closes().is_none());
	}
}

/// Whether a rendition's track carries media and is still being written, once it has a group.
async fn live(source: &moq_mux::Source, name: &str, config: &impl Reference) -> bool {
	let Ok(binding) = source.bind(config.broadcast()) else {
		return false;
	};
	let track = config.track(name).to_string();
	let opening = binding.open(move |broadcast| Ok(broadcast.meta(&track)?.subscribe(None).into_inner()));
	let Ok((_, subscriber)) = opening.await else {
		return false;
	};
	let mut subscriber = subscriber.ordered();
	if kio::wait(|waiter| subscriber.poll_largest(waiter)).await.is_none() {
		return false;
	}
	subscriber.poll_finished(&kio::Waiter::noop()).is_pending()
}

#[cfg(test)]
mod test;
