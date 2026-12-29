//! Bench hooks into interests, feeds, bandwidth targets, and transfer meters.

use super::*;

/// What a client session fed into an origin hears it should ask its peer about, for
/// the interests bench.
pub struct Interests(crate::model::Interests);

/// Register as a client session fed into `origin` does.
pub fn interests(origin: &crate::origin::Producer) -> Interests {
	Interests(origin.interests())
}

impl Interests {
	/// Take every change heard so far, returning how many there were.
	pub fn drain(&self) -> usize {
		let mut changes = 0;
		while let std::task::Poll::Ready(Some(_)) = self.0.poll_next(&kio::Waiter::noop()) {
			changes += 1;
		}
		changes
	}
}

/// One session's announcement streams, all watching one prefix, for the feeds bench.
pub struct Feeds(Vec<crate::origin::Feed>);

/// Open `streams` streams of one session, each watching everything in `origin`.
pub fn feeds(origin: &crate::origin::Consumer, streams: usize) -> Feeds {
	let feeds = crate::origin::Feeds::default();
	let open = |_| {
		let key = crate::origin::FeedKey {
			prefix: crate::Path::empty(),
			exclude: crate::Hop::UNKNOWN,
			hidden: false,
		};
		feeds.open(key, origin)
	};
	Feeds((0..streams).map(open).collect())
}

impl Feeds {
	/// Have every stream take what it has not heard, returning how many changes that was.
	pub fn drain(&mut self) -> usize {
		self.0
			.iter_mut()
			.map(|feed| std::iter::from_fn(|| feed.try_next()).count())
			.sum()
	}
}

/// Add `n` publisher-side payload bytes on `(path, tier)`, creating the entry
/// when the path is tracked. The stats producer bench marks a share of held
/// paths changed this way, without a media frame. A later [`crate::stats::Registry::report`]
/// drops the entry unless some guard still holds it.
pub fn bump_publisher_bytes(
	registry: &crate::stats::Registry,
	path: impl Into<crate::Path>,
	tier: &crate::stats::Tier,
	n: u64,
) {
	registry.bump_publisher_bytes(path, tier, n);
}

/// A probe target as its session follows it, for the bandwidth bench.
pub struct ProbeTarget(crate::bandwidth::Target);

impl ProbeTarget {
	/// Follow `allocator`'s target.
	pub fn new(allocator: &crate::bandwidth::Allocator) -> Self {
		Self(allocator.target())
	}

	/// Follow `viewers`' target, as the session sending it as PROBE does.
	pub fn viewers(viewers: &crate::bandwidth::Viewers) -> Self {
		Self(viewers.target())
	}

	/// The target in bits per second once it moved, without parking.
	pub fn poll(&mut self) -> Option<u64> {
		match self.0.poll_changed(&kio::Waiter::noop()) {
			std::task::Poll::Ready(target) => Some(target.as_bps()),
			std::task::Poll::Pending => None,
		}
	}
}

/// One session sharing an allocator that follows its sessions' estimates, for the bandwidth bench.
pub struct Sharer {
	estimate: crate::bandwidth::Producer,
	/// The allocator as this session holds it, which [`watch`] counts its subscriptions with.
	pub allocator: crate::bandwidth::Allocator,
	adoption: crate::bandwidth::Adoption,
}

impl Sharer {
	/// Share `allocator`, which has no estimate of its own.
	#[expect(clippy::expect_used, reason = "fuzzing must report invariant violations as crashes")]
	pub fn new(allocator: &crate::bandwidth::Allocator) -> Self {
		let allocator = allocator.adopt(crate::bandwidth::Side::Accepted);
		let adoption = allocator.adoption().expect("an allocator with no estimate of its own");
		Self {
			estimate: Default::default(),
			allocator,
			adoption,
		}
	}

	/// Take a driver turn that samples `rate`.
	pub fn turn(&mut self, rate: crate::bandwidth::Rate, waiter: &kio::Waiter) {
		self.adoption.poll(Some(&self.estimate), waiter);
		// The producer is held here, so it never closes.
		let _ = self.estimate.set(Some(rate));
		self.adoption.publish();
	}
}

/// Subscribe `track` as a session serving `allocator`'s connection does, so the allocator
/// counts the subscription as its own reader, for the bandwidth bench.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
pub fn watch(track: &crate::track::Producer, allocator: &crate::bandwidth::Allocator) -> crate::track::Subscriber {
	let scope = crate::stats::Session::default()
		.with_audience(allocator.audience())
		.egress(crate::Path::default());
	let pending = track.consume().with_stats(scope).subscribe(None).into_inner();
	match pending.poll_ok(&kio::Waiter::noop()) {
		std::task::Poll::Ready(Ok(subscriber)) => subscriber,
		_ => panic!("a local track resolves at once"),
	}
}

/// A payload-byte meter for the stats write-path benchmark.
pub struct Meter(crate::stats::Meter);

impl Meter {
	/// Add publisher-side payload bytes.
	pub fn bytes(&self, n: u64) {
		self.0.bytes(n);
	}
}

/// Build a session-local payload meter without exposing the model's private stats carriers.
pub fn session_meter(registry: &crate::stats::Registry, tier: crate::stats::Tier, label: &str, path: &str) -> Meter {
	let session = registry
		.tier(tier)
		.session(crate::stats::SessionInfo::new(Path::new(label).expect("label fits")));
	Meter(session.egress(Path::new(path).expect("path fits")).meter())
}

/// Build a session-local payload meter narrowed to the track `name`, as a session's egress
/// lookup of a track hands out.
pub fn track_meter(
	registry: &crate::stats::Registry,
	tier: crate::stats::Tier,
	label: &str,
	path: &str,
	name: &str,
) -> Meter {
	let session = registry
		.tier(tier)
		.session(crate::stats::SessionInfo::new(Path::new(label).expect("label fits")));
	Meter(session.egress(Path::new(path).expect("path fits")).track(name).meter())
}

/// Build the original per-path-only payload meter as the benchmark baseline.
pub fn path_meter(registry: &crate::stats::Registry, tier: &crate::stats::Tier, path: &str) -> Meter {
	Meter(registry.publisher_meter(Path::new(path).expect("path fits"), tier))
}
