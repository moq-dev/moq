//! Reading typed catalog updates from a broadcast.

use std::task::{Poll, ready};

use moq_net::Path;
use serde::de::DeserializeOwned;

use super::Catalog;
use super::root::MAX_BYTES;
use crate::Result;

/// Reads typed catalog roots from a catalog track, subscribing to it at catalog priority.
///
/// Reads the one snapshot each group carries and nothing after it. A snapshot that isn't valid JSON
/// is skipped with a warning, and the reader waits for the next group.
pub struct Consumer<E = ()> {
	track: Track,
	// The group whose snapshot is still to be read.
	group: Option<moq_net::group::Consumer>,
	base: Path,
	// Whether the reader holds each update until its timestamp, so it reads every one in order.
	holds: bool,
	edge: Edge,
	_ext: std::marker::PhantomData<E>,
}

/// How far the reader is through the groups its track holds.
#[derive(Default)]
struct Edge {
	/// The newest group handed out or given up on.
	passed: Option<u64>,
	/// The newest group the track reported, cached since each report comes once.
	largest: Option<u64>,
	/// The track reports no newer group: it ended.
	ended: bool,
}

impl Edge {
	/// Ready once no group up to the track's largest is left to hand out.
	fn poll(&mut self, track: &mut moq_net::track::Ordered, waiter: &kio::Waiter) -> Poll<()> {
		while !self.ended {
			match track.poll_largest(waiter) {
				Poll::Ready(Some(largest)) => self.largest = Some(largest.group),
				Poll::Ready(None) => self.ended = true,
				Poll::Pending => break,
			}
		}
		let passed = match self.largest {
			Some(largest) => {
				// Groups the publisher declared skipped are read past without a word.
				let next = self.passed.map_or(0, |passed| passed.saturating_add(1));
				next > largest || track.is_skipped(next..largest.saturating_add(1))
			}
			None => self.ended,
		};
		match passed {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}
	}
}

/// Subscribes to the newest catalog snapshot, applying each on arrival.
fn latest_subscription() -> moq_net::track::Subscription {
	let range =
		moq_net::track::Range::from(moq_net::track::Start::LATEST).with_priority(crate::catalog::PRIORITY.catalog);
	moq_net::track::Subscription::default().with_ranges([range])
}

/// Adapt a resolved catalog subscription: a scale-less catalog track carries no media timeline, so
/// snapshots apply on arrival and older keys or unproven gaps are never held.
fn resolve(mut subscriber: moq_net::track::Subscriber, holds: &mut bool) -> moq_net::track::Ordered {
	if *holds && subscriber.info().timescale.is_none() {
		*holds = false;
		let _ = subscriber.update(latest_subscription());
	}
	subscriber.ordered()
}

/// The consumer's own subscription, resolved by the first read.
enum Track {
	Subscribing(moq_net::track::Subscribing),
	// Boxed: the reader dwarfs the pending subscription.
	Ordered(Box<moq_net::track::Ordered>),
}

impl Track {
	/// The resolved subscription, waiting for it first.
	fn poll_ordered(
		&mut self,
		holds: &mut bool,
		waiter: &kio::Waiter,
	) -> Poll<moq_net::Result<&mut moq_net::track::Ordered>> {
		if let Self::Subscribing(pending) = self {
			let subscriber = ready!(pending.poll_ok(waiter))?;
			*self = Self::Ordered(Box::new(resolve(subscriber, holds)));
		}
		let Self::Ordered(track) = self else {
			unreachable!("resolved above")
		};
		Poll::Ready(Ok(track))
	}

	/// The next group, noting it and every gap below it as passed.
	fn poll_next_group(
		&mut self,
		edge: &mut Edge,
		holds: &mut bool,
		waiter: &kio::Waiter,
	) -> Poll<moq_net::Result<Option<moq_net::group::Consumer>>> {
		use moq_net::track::Item;
		let track = ready!(self.poll_ordered(holds, waiter))?;
		loop {
			match ready!(track.poll_next_item(waiter))? {
				Some(Item::Group(group)) => {
					edge.passed = edge.passed.max(Some(group.start));
					return Poll::Ready(Ok(Some(group)));
				}
				Some(Item::Gap { range, .. }) => edge.passed = edge.passed.max(range.end.checked_sub(1)),
				// An item this version does not know is not a group to read.
				Some(_) => {}
				None => return Poll::Ready(Ok(None)),
			}
		}
	}
}

impl<E: DeserializeOwned + Default> Consumer<E> {
	/// Read a catalog track, compressed or not, for a reader playing `delay` behind the live edge.
	///
	/// Subscribes to it at the catalog's priority, as [`Catalog::default_subscription`] does. A zero `delay` reads only
	/// the newest catalog, for a reader that applies each on arrival. A reader that holds each update
	/// until its media reaches the update's timestamp passes its playout delay instead, and reads
	/// every update in order that it may still need: it starts at the updates within `delay` of the
	/// live edge, and every one that lands from then on is read.
	/// A scale-less catalog track (`Info::timescale == None`) carries no media timeline, so it always
	/// applies on arrival and reads only the newest snapshot.
	pub fn new(track: moq_net::track::Consumer, delay: std::time::Duration) -> Self {
		let start = moq_net::track::Start::Live {
			min: None,
			max: Some(delay),
		};
		Self::subscribe(track, start.into(), !delay.is_zero())
	}

	/// Read every update a catalog track holds, oldest first, then each new one.
	///
	/// For a reader of recorded media, which applies each update once its media reaches the update's
	/// timestamp. A scale-less catalog track has no media timeline, so its updates apply on arrival
	/// and only the newest is read. [`Self::poll_caught_up`] tells the updates already published from
	/// later ones.
	pub fn history(track: moq_net::track::Consumer) -> Self {
		let range = moq_net::track::Range::ALL.with_order(moq_net::track::Order::Ascending);
		Self::subscribe(track, range, true)
	}

	fn subscribe(track: moq_net::track::Consumer, range: moq_net::track::Range, mut holds: bool) -> Self {
		let base = track.broadcast().path.clone();
		let range = range.with_priority(crate::catalog::PRIORITY.catalog);
		let subscription = moq_net::track::Subscription::default().with_ranges([range]);
		let mut track = Track::Subscribing(track.subscribe(subscription).into_inner());
		// Join now when the track already resolves, as an in-process one does, so the publisher sees
		// the reader before its first read. An error stays for that read to report.
		if let Track::Subscribing(pending) = &mut track
			&& let Poll::Ready(Ok(subscriber)) = pending.poll_ok(&kio::Waiter::noop())
		{
			track = Track::Ordered(Box::new(resolve(subscriber, &mut holds)));
		}
		Self {
			track,
			group: None,
			base,
			holds,
			edge: Edge::default(),
			_ext: std::marker::PhantomData,
		}
	}

	/// Wait for the consumer's subscription to resolve, returning the catalog track's info.
	///
	/// Fails with [`Error::Moq`](crate::Error::Moq) if the catalog is refused or missing, on the
	/// same subscription the reads use.
	#[kio::wrapper]
	pub fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<Result<moq_net::track::Info>> {
		Poll::Ready(Ok(ready!(self.track.poll_ordered(&mut self.holds, waiter))?
			.info()
			.clone()))
	}

	/// Get the next catalog update and its timestamp, or `None` when the track ends.
	///
	/// The update takes effect at `at` on the broadcast's media timeline, so a caller holds one it
	/// reads before its media reaches `at`, and applies one read late, or the first it reads, at
	/// once. On a scale-less catalog track `at` is a group key with no time, so the update applies on
	/// arrival.
	///
	/// Fails with [`Error::EscapingBroadcast`](crate::Error::EscapingBroadcast) if any rendition's
	/// `broadcast` reference, include, or echo prefix walks above the root. Such a reference names no broadcast, and the
	/// root is the consumer's authorized subtree, so it is an attempt to reference content the
	/// consumer cannot name. The whole catalog is rejected rather than the one rendition: a
	/// publisher that emits one has a bug (or is hostile), and silently serving the rest hides
	/// that from the operator while the missing rendition surfaces much later as a track that
	/// never fills. A catalog over 1 MiB of JSON or 256 renditions fails the same way, with
	/// [`Error::TooLarge`](crate::Error::TooLarge) or
	/// [`Error::TooManyRenditions`](crate::Error::TooManyRenditions).
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_json::Timed<Catalog<E>>>>> {
		let Some(moq_json::Timed { value, at }) = ready!(self.poll_snapshot(waiter))? else {
			return Poll::Ready(Ok(None));
		};
		let catalog = Catalog::from_value(value)?;
		check_resolvable(&self.base, &catalog)?;
		Poll::Ready(Ok(Some(moq_json::Timed::new(catalog, at))))
	}

	/// Wait until every update the track is known to hold was read, so the next one is still to be
	/// published, or the track ended.
	///
	/// Drive it beside [`Self::poll_next`], which alone moves the reader on. An update that can't be
	/// read counts once `poll_next` passes over it. A track that is live but holds no update yet has
	/// not caught up.
	#[kio::wrapper]
	pub fn poll_caught_up(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// The failed subscription ends the reader, as its next read says.
		let Ok(track) = ready!(self.track.poll_ordered(&mut self.holds, waiter)) else {
			return Poll::Ready(());
		};
		ready!(self.edge.poll(track, waiter));
		match self.group {
			// Handed out but not read yet, which the read parked on it wakes for.
			Some(_) => Poll::Pending,
			None => Poll::Ready(()),
		}
	}

	/// The next group's snapshot, or the newest one's for a reader that doesn't hold them.
	///
	/// A catalog group is one snapshot, so the group is let go once that is read. A group that fails,
	/// or whose snapshot isn't valid JSON, is that group's gap. The track's own error ends the
	/// reader, as does a snapshot over the size limit, which is refused before it is parsed.
	fn poll_snapshot(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_json::Timed<serde_json::Value>>>> {
		loop {
			if !self.holds {
				// Jump to the newest group; a newer one supersedes the rest.
				loop {
					match self.track.poll_next_group(&mut self.edge, &mut self.holds, waiter) {
						Poll::Ready(Ok(Some(group))) => self.group = Some(group),
						Poll::Ready(Ok(None)) | Poll::Pending => break,
						Poll::Ready(Err(err)) => {
							if self.group.is_none() {
								return Poll::Ready(Err(err.into()));
							}
							break;
						}
					}
				}
			}
			let Some(group) = &mut self.group else {
				let Some(group) = ready!(self.track.poll_next_group(&mut self.edge, &mut self.holds, waiter)?) else {
					return Poll::Ready(Ok(None));
				};
				self.group = Some(group);
				continue;
			};
			let start = group.start;
			let read = ready!(group.poll_read_frame(waiter));
			self.group = None;
			// Decoded in two steps, so a catalog needing a newer reader fails with a typed error. Not
			// kept, as no delta follows a snapshot.
			let mut decoder = moq_json::snapshot::Decoder::<serde_json::Value>::new(Default::default());
			let refused = match read {
				Ok(Some(frame)) if frame.payload.len() > MAX_BYTES => {
					return Poll::Ready(Err(crate::Error::TooLarge(MAX_BYTES)));
				}
				Ok(Some(frame)) => match decoder.snapshot(&frame.payload).and_then(|()| decoder.decode()) {
					Ok(value) => {
						let value = value.expect("a snapshot was just applied");
						return Poll::Ready(Ok(Some(moq_json::Timed::new(value, frame.timestamp))));
					}
					Err(err) => err,
				},
				Ok(None) => continue,
				Err(err) => err.into(),
			};
			tracing::warn!(group = start, error = ?refused, "catalog refused; waiting for a newer one");
		}
	}
}

/// Reject the catalog if a track reference, include, or echo prefix walks above the root.
///
/// Every section carrying a relative broadcast path must be included here; a section left out
/// silently exempts its paths from the containment check.
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
fn check_resolvable<E>(base: &Path, catalog: &Catalog<E>) -> Result<()> {
	let video = catalog.video.renditions.iter();
	let audio = catalog.audio.renditions.iter();
	let text = catalog.text.renditions.iter();
	let thumbnail = catalog.thumbnail.renditions.iter();
	let json = catalog.json.tracks.iter();
	let binary = catalog.binary.tracks.iter();

	for rel in video
		.map(|(_, config)| config.broadcast.as_ref())
		.chain(audio.map(|(_, config)| config.broadcast.as_ref()))
		.chain(text.map(|(_, config)| config.broadcast.as_ref()))
		.chain(thumbnail.map(|(_, config)| config.broadcast.as_ref()))
		.chain(json.map(|(_, config)| config.broadcast.as_ref()))
		.chain(binary.map(|(_, config)| config.broadcast.as_ref()))
		.flatten()
		.chain(catalog.include.values().map(|entry| &entry.broadcast))
	{
		if !rel.is_empty() && base.try_resolve(rel).is_none() {
			return Err(crate::Error::EscapingBroadcast(rel.to_string()));
		}
	}

	if let Some(echo) = &catalog.echo
		&& base.try_resolve(&echo.path).is_none()
	{
		return Err(crate::Error::EscapingBroadcast(echo.path.to_string()));
	}
	Ok(())
}

#[cfg(test)]
mod test;
