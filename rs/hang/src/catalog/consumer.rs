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
	// Decoded in two steps, so a catalog needing a newer reader fails with a typed error.
	decoder: moq_json::snapshot::Decoder<serde_json::Value>,
	base: Path,
	// Whether the reader holds each update until its timestamp, so it reads every one in order.
	holds: bool,
	_ext: std::marker::PhantomData<E>,
}

/// The consumer's own subscription, resolved by the first read.
enum Track {
	Subscribing(moq_net::track::Subscribing),
	// Boxed: the reader dwarfs the pending subscription.
	Ordered(Box<moq_net::track::Ordered>),
}

impl Track {
	/// The resolved subscription, waiting for it first.
	fn poll_ordered(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<&mut moq_net::track::Ordered>> {
		if let Self::Subscribing(pending) = self {
			*self = Self::Ordered(Box::new(ready!(pending.poll_ok(waiter))?.ordered()));
		}
		let Self::Ordered(track) = self else {
			unreachable!("resolved above")
		};
		Poll::Ready(Ok(track))
	}

	fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Option<moq_net::group::Consumer>>> {
		ready!(self.poll_ordered(waiter))?.poll_next_group(waiter)
	}
}

impl<E: DeserializeOwned + Default> Consumer<E> {
	/// Read a catalog track, compressed or not, for a reader playing `delay` behind the live edge.
	///
	/// Subscribes to it at the catalog's priority, as [`Catalog::default_subscription`] does. A zero `delay` reads only
	/// the newest catalog, for a reader that applies each on arrival. A reader that holds each update
	/// until its media reaches the update's timestamp passes its playout delay instead, and reads
	/// every update in order that it may still need: an update stays deliverable until it falls
	/// `delay` behind the live edge.
	pub fn new(track: moq_net::track::Consumer, delay: std::time::Duration) -> Self {
		let base = track.broadcast().path.clone();
		let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: Some(delay),
				max: Some(delay),
			},
		)
		.with_priority(crate::catalog::PRIORITY.catalog)]);
		let mut track = Track::Subscribing(track.subscribe(subscription).into_inner());
		// Join now when the track already resolves, as an in-process one does, so the publisher sees
		// the reader before its first read. An error stays for that read to report.
		if let Track::Subscribing(pending) = &mut track
			&& let Poll::Ready(Ok(subscriber)) = pending.poll_ok(&kio::Waiter::noop())
		{
			track = Track::Ordered(Box::new(subscriber.ordered()));
		}
		Self {
			track,
			group: None,
			decoder: moq_json::snapshot::Decoder::new(Default::default()),
			base,
			holds: !delay.is_zero(),
			_ext: std::marker::PhantomData,
		}
	}

	/// Wait for the consumer's subscription to resolve, returning the catalog track's info.
	///
	/// Fails with [`Error::Moq`](crate::Error::Moq) if the catalog is refused or missing, on the
	/// same subscription the reads use.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<Result<moq_net::track::Info>> {
		Poll::Ready(Ok(ready!(self.track.poll_ordered(waiter))?.info().clone()))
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
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_json::Timed<Catalog<E>>>>> {
		let Some(moq_json::Timed { value, at }) = ready!(self.poll_snapshot(waiter))? else {
			return Poll::Ready(Ok(None));
		};
		let catalog = Catalog::from_value(value)?;
		check_resolvable(&self.base, &catalog)?;
		Poll::Ready(Ok(Some(moq_json::Timed::new(catalog, at))))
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
				while let Poll::Ready(Some(group)) = self.track.poll_next_group(waiter)? {
					self.group = Some(group);
				}
			}
			let Some(group) = &mut self.group else {
				let Some(group) = ready!(self.track.poll_next_group(waiter)?) else {
					return Poll::Ready(Ok(None));
				};
				self.group = Some(group);
				continue;
			};
			let start = group.start;
			let read = ready!(group.poll_read_frame(waiter));
			self.group = None;
			let refused = match read {
				Ok(Some(frame)) if frame.payload.len() > MAX_BYTES => {
					return Poll::Ready(Err(crate::Error::TooLarge(MAX_BYTES)));
				}
				Ok(Some(frame)) => match self
					.decoder
					.snapshot(&frame.payload)
					.and_then(|()| self.decoder.decode())
				{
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
