//! What an export reads off the source catalog to run behind it and to judge its tracks.

use std::collections::{BTreeMap, HashSet};
use std::hash::Hash;
use std::ops::Deref;
use std::time::Duration;

use crate::catalog::hang::{Catalog, CatalogExt};

/// The most a catalog may add to an export's delay. Declared values come from the publisher, and
/// this is well past any real cadence: HLS segments run 2 to 10 seconds.
const MAX_DECLARED: Duration = Duration::from_secs(60);

/// How far behind the source an export at [`Delay::Auto`](super::export::Delay::Auto) runs past what
/// the catalog declares, for network variation and uneven polling. MPEG-TS has a margin of its own.
pub(crate) const MARGIN: Duration = Duration::from_millis(500);

/// The delay an export needs for renditions declaring `(delay, jitter)`: `margin` past the largest
/// sum, which the hang draft has a consumer playing them together buffer.
pub(crate) fn delay(
	margin: Duration,
	renditions: impl IntoIterator<Item = (Option<Duration>, Option<Duration>)>,
) -> Duration {
	let declared = renditions
		.into_iter()
		.map(|(delay, jitter)| delay.unwrap_or_default().saturating_add(jitter.unwrap_or_default()))
		.max()
		.unwrap_or_default();
	if declared > MAX_DECLARED {
		tracing::warn!(?declared, max = ?MAX_DECLARED, "the catalog declares more delay than an export waits");
	}
	margin + declared.min(MAX_DECLARED)
}

/// The renditions the catalog last listed as disabled, which may write nothing: those of the newest
/// snapshot, and the ones the export still has a track on. Kept by whatever `K` the export names
/// its tracks by, as this is asked on every poll.
#[derive(Default)]
pub(crate) struct Disabled<K>(HashSet<K>);

impl<K: Eq + Hash + Deref<Target = str>> Disabled<K> {
	/// Follow a snapshot, before its disabled renditions are dropped. One no longer listed stays as
	/// it was while the export has a track on it (`held`), since a publisher retires a rendition as
	/// its track ends.
	pub fn update<E: CatalogExt>(
		&mut self,
		catalog: &Catalog<E>,
		held: impl Fn(&K) -> bool,
		mut key: impl FnMut(&str) -> K,
	) {
		let video = (catalog.video.renditions.iter()).map(|(name, config)| (name.as_str(), config.enabled));
		let audio = (catalog.audio.renditions.iter()).map(|(name, config)| (name.as_str(), config.enabled));
		let listed: BTreeMap<&str, bool> = video.chain(audio).collect();
		self.0
			.retain(|name| held(name) && listed.get(&**name).is_none_or(|enabled| !enabled));
		let disabled = listed.into_iter().filter(|(_, enabled)| !enabled);
		self.0.extend(disabled.map(|(name, _)| key(name)));
	}

	pub fn contains(&self, name: &K) -> bool {
		self.0.contains(name)
	}
}

#[cfg(test)]
mod test;
