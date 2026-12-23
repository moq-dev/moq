//! How a gateway publishes the broadcasts it ingests.

use std::{task::Poll, time::Duration};

/// `moq_net::session::Limits::default().live_edges`, which only exists with moq-net's `async`
/// feature; a test holds the two equal.
const LIVE_EDGES: u64 = 256 << 20;

/// How a gateway publishes what it ingests: the media tracks' max age, the allocator they
/// claim on, what their newest groups may hold, and how long a cleanly ended broadcast stays up.
///
/// RTMP, SRT, RTSP, and WebRTC each take one per ingest, so the same knobs mean the same thing
/// across them.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Ingest {
	/// Sessions publish cumulative stats when this handle receives a transport sample.
	pub report: Option<crate::report::Reports>,
	/// Relative path at which each session solicits viewer feedback.
	#[deprecated(note = "Replaced by `feedback` over `LISTEN`/`PUBLISH` in 0.23.0.")]
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	pub echo: Option<hang::catalog::Echo>,

	/// How long a superseded group of an ingested media track stays fresh, or `None` for no
	/// publisher limit. Defaults to [`MAX_AGE`](hang::container::MAX_AGE); see
	/// [`catalog::Config::with_max_age`](crate::catalog::Config::with_max_age).
	pub max_age: Option<Duration>,

	/// The connection allocator each ingested track claims its peak-hold bitrate on, so a
	/// co-resident encoder targets what is left. Defaults to unlimited; see
	/// [`catalog::Config::with_bandwidth`](crate::catalog::Config::with_bandwidth).
	pub bandwidth: moq_net::bandwidth::Allocator,

	/// Bytes the newest group of every track one publisher sends may hold in all, plus the frame
	/// being written. Defaults to 256 MiB, a native session's `session::Limits::live_edges`.
	///
	/// Each publisher a gateway accepts or dials gets a budget of its own, so clones share the
	/// limit's value and never its bytes. A publisher past it loses its own cached frames, never
	/// another's, and keeps publishing. A pool with a floor
	/// ([`cache::Config::with_floor`](moq_net::cache::Config::with_floor)) bills the publisher's
	/// floors here too, and gives up their protection first.
	///
	/// `None` keeps whatever budget the caller's origin handle already has, such as one several
	/// publishers share through
	/// [`origin::Producer::with_live_edges`](moq_net::origin::Producer::with_live_edges).
	pub live_edges: Option<u64>,

	/// How long a broadcast whose source ended cleanly stays up, so a subscriber that
	/// arrives after the end still gets the tail. Defaults to [`Linger::DEFAULT`](crate::Linger::DEFAULT);
	/// zero closes it at once.
	pub linger: Duration,

	/// Requests a clean publisher end, skipping [`linger`](Self::linger).
	/// Clones share the signal. It stays idle until explicitly fired.
	pub stop: Stop,
}

impl Ingest {
	/// The catalog config the ingested tracks are minted under.
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	pub fn catalog(&self) -> crate::catalog::Config {
		let mut config = crate::catalog::Config::default()
			.with_max_age(self.max_age)
			.with_bandwidth(self.bandwidth.clone());
		config.report = self.report.clone();
		config.echo = self.echo.clone();
		config
	}
}

impl Default for Ingest {
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	fn default() -> Self {
		Self {
			report: None,
			echo: None,
			max_age: Some(hang::container::MAX_AGE),
			bandwidth: moq_net::bandwidth::Allocator::unlimited(),
			live_edges: Some(LIVE_EDGES),
			linger: crate::Linger::DEFAULT,
			stop: Stop::default(),
		}
	}
}

/// A one-shot signal requesting that an ingest end as if its source ended cleanly, such as on
/// a process shutdown.
///
/// Once fired, gateways that observe it stop reading their source, finish their
/// tracks and catalog where they got to, and close the broadcast without the
/// [linger](Ingest::linger). Clones share one signal, and it stays fired.
#[derive(Clone, Debug)]
pub struct Stop(kio::Producer<bool>);

impl Default for Stop {
	fn default() -> Self {
		Self(kio::Producer::new(false))
	}
}

impl Stop {
	/// Fire the signal for every clone.
	pub fn stop(&self) {
		if let Ok(mut stopped) = self.0.write() {
			*stopped = true;
		}
	}

	/// Whether the signal fired.
	pub fn is_stopped(&self) -> bool {
		*self.0.read()
	}

	/// Resolves once the signal fires.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_stopped(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.0
			.poll_ref(
				waiter,
				|stopped| if **stopped { Poll::Ready(()) } else { Poll::Pending },
			)
			.map(drop)
	}
}

#[cfg(test)]
mod test;
