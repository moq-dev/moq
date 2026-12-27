//! One rendition: playlists from its media groups on the broadcast's grid, and segments fetched on
//! demand.

mod config;
mod demand;
mod fetch;
mod follow;
mod index;
mod init;
mod lineage;
mod media;
#[cfg(feature = "server")]
mod parts;
mod read;
pub(super) mod since;
mod snapshot;
pub mod vod;
mod watch;

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use hang::catalog::Clock;

use super::driver::Owner;
use super::{renditions, segments};

pub(super) use config::Metadata;
#[cfg(feature = "server")]
pub(crate) use demand::Demand;
pub(crate) use fetch::{Cut, Cutting, Fetch, SharedCut};
pub(crate) use init::LoadInit;

use config::{Config, PartTarget};
use demand::Watcher;
use fetch::FetchKey;
use init::{Building, Run};
use lineage::{Claim, Lineage};
use media::Media;

#[cfg(feature = "server")]
pub(super) fn sources_for(rendition: &Rendition) -> super::Sources {
	rendition.sources()
}

/// The most groups one segment request ever fetches, whatever interval the catalog declares: see
/// [`Rendition::max_groups`]. 20 ms audio groups fill it in about 22 minutes.
pub(crate) const MAX_SEGMENT_GROUPS: u64 = 1 << 16;

/// Whether a rendition carries video or audio.
///
/// Also the first URL path component of a rendition (`/{broadcast}/{kind}/{name}/...`),
/// so video and audio renditions that share a name don't collide.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Kind {
	/// A video rendition.
	Video,
	/// An audio rendition.
	Audio,
}

impl Kind {
	/// Parse a rendition URL path component.
	pub fn parse(value: &str) -> Option<Self> {
		match value {
			"video" => Some(Self::Video),
			"audio" => Some(Self::Audio),
			_ => None,
		}
	}

	/// The URL path component for this kind (`"video"` / `"audio"`).
	pub fn as_str(self) -> &'static str {
		match self {
			Kind::Video => "video",
			Kind::Audio => "audio",
		}
	}
}

/// A single HLS rendition: master-playlist metadata, its window over its media track's groups
/// numbered on the broadcast's grid (which renders its media playlist), and on-demand segment
/// fetching.
pub struct Rendition {
	/// The rendition's catalog ID, also its URL path component.
	pub name: String,
	/// Whether this rendition is video or audio.
	pub kind: Kind,
	metadata: RwLock<Metadata>,
	/// Coded width, for the master playlist `RESOLUTION` (video only).
	pub width: Option<u32>,
	/// Coded height, for the master playlist `RESOLUTION` (video only).
	pub height: Option<u32>,
	/// RFC 6381 codec string for the master playlist `CODECS` attribute.
	pub codec: String,

	config: Config,
	/// Resolves the broadcasts a config names, for the configs this rendition had before.
	source: moq_mux::Source,
	/// The container its media track carries, to decode a group's first frame.
	container: Arc<moq_mux::catalog::hang::Wire>,
	/// The catalog's `sync.interval`, which fixes [`segment`](Self::segment).
	interval: Duration,
	/// The segment length the grid numbers this rendition's segments on (see
	/// [`grid::segment_length`](super::grid::segment_length)).
	segment: Duration,
	/// Fixed `EXT-X-PART-INF:PART-TARGET` for this playlist URI.
	part_target: Arc<Mutex<PartTarget>>,
	/// The [tag](segments::tag) of the media track numbered on [`interval`](Self::interval)'s
	/// grid and muxed under this config, in every segment URL.
	tag: Arc<str>,
	/// `EXT-X-TARGETDURATION`, in whole seconds: twice the interval rounded up (see
	/// [`target_duration`](config::target_duration)), or a predecessor's (see [`after`](Self::after)), until
	/// [`pin`](Self::pin) sets the one its playlist URI keeps while it stays in the catalog.
	target_duration: u64,
	/// Segments listed past the target duration, counted to rate-limit their warning.
	overruns: AtomicU64,
	/// The peak rate, in bits per second, of the whole segments this edge served, which floors an
	/// undeclared [`bandwidth`](Self::bandwidth); zero before any.
	served: AtomicU64,
	/// Payload group lookups made for indexing, apart from delivery to clients.
	pub(super) probes: AtomicU64,
	/// What [`vod`] scans read of its keyframes.
	sizes: vod::Sizes,
	/// The catalog's `sync.clock`: the wall anchor segment times map through. Absent when the
	/// publisher exposes none.
	clock: Option<Clock>,
	/// This rendition's window over its segments.
	live: Arc<segments::Producer>,
	/// The max age of its media track, once its info is known; `None` before, or without one.
	max_age: Mutex<Option<Duration>>,
	/// What every rendition of the broadcast shares: discontinuity counts and the run.
	fanout: Arc<renditions::Fanout>,
	/// Follows the media track's groups into [`live`](Self::live); ends when the rendition drops.
	watcher: Mutex<Watcher>,
	/// Which segments this identity lists. A channel so the media watcher wakes once a
	/// [`retire`](Self::retire) leaves no segment pending.
	claim: kio::Producer<Claim>,
	/// The retired identities this one replaced under the same playlist URI, whose segments its playlist
	/// still lists ahead of its own until the window slides past them (see [`after`](Self::after)).
	/// Each is released once it lists none, or by a restart.
	lineage: Mutex<Lineage>,
	/// The broadcast serving this rendition's media. A sibling is bound when the rendition is
	/// created, and ends the rendition when it ends. Shared with a background init build.
	media: Arc<Media>,
	/// The current publisher run: the embedder's label every segment URL carries (see
	/// [`Broadcaster::set_generation`](super::Broadcaster::set_generation)) and the init, built
	/// on first request. A catalog reconfigure rebuilds the whole rendition, while a new
	/// generation drops the init, since a restarted inline-codec publisher may carry new
	/// parameter sets under the same catalog. Shared state so a render can wait for the init.
	run: kio::Producer<Run>,
	/// Serializes init builds, so concurrent first requests fetch the keyframe group once. A
	/// background build (see [`start_init`](Self::start_init)) holds it for its whole run.
	building: Building,
	/// The background init build; ends when the rendition drops.
	build: Mutex<Option<Owner>>,
	/// Each segment being cut, by its run and first group, so concurrent requests for one segment
	/// share one group fetch and one cut. Weak, so the cut ends once nobody reads it.
	cuts: Mutex<HashMap<FetchKey, Weak<SharedCut>>>,
	/// The media watcher has placed the first live largest group for this reset.
	caught_up: Mutex<Option<u64>>,
	#[cfg(feature = "server")]
	parts: kio::Producer<Arc<parts::Index>>,
}

#[cfg(test)]
mod test;
