//! Export settings.

use std::time::Duration;

use moq_mux::catalog;

/// Export tuning shared across renditions.
///
/// Construct via [`Config::default`] and set the fields you need, so new options
/// stay additive.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Minimum duration of media listed in each rendition's playlist window. Older segments are
	/// evicted once the remaining ones still cover this span. Past 256 segments they are evicted
	/// however short they are. A track whose max age can't serve that much lists less, so no listed
	/// segment expires, while a recording still keeps this much. Keep it within the publisher's own
	/// cache retention, since a segment is fetched from there when it is first requested. It also
	/// caps segment `Cache-Control: max-age`.
	///
	/// A durable archive gets the same window: a live playlist stays bounded however much its store
	/// retains.
	pub window: Duration,

	/// The catalog to read for every broadcast, its includes too. `None` (the default) picks it
	/// from each broadcast's name: MSF for a `.msf` suffix, else Hang. Only that catalog is ever
	/// subscribed to.
	pub catalog_format: Option<catalog::CatalogFormat>,

	/// Number segments on the fallback interval while the catalog declares no `sync.interval`.
	///
	/// `None` (the default) lists no rendition until the catalog declares one, so every edge
	/// serving a broadcast numbers its segments alike. Set it only for a single-writer or VOD export,
	/// where no other edge has to agree. Declared or fallback, the first interval a broadcaster
	/// numbers any rendition on, its own or an include's, is kept for its life. Set this to at least
	/// the encoder's maximum keyframe interval: an interval shorter than a GOP makes hls.js drop to
	/// a lower rendition when the GOP overruns the segment grid. A zero interval numbers no grid and
	/// is treated as unset.
	pub fallback_interval: Option<Duration>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			window: Duration::from_secs(16),
			catalog_format: None,
			fallback_interval: None,
		}
	}
}
