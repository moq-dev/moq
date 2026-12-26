//! Reading typed catalog updates from a broadcast.

use std::task::{Poll, ready};

use bytes::Bytes;
use moq_json::snapshot::Decoder;
use moq_net::frame::Frame;
use moq_net::{Path, Timestamp};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::Catalog;
use super::root::{MAX_BYTES, write_limited};
use crate::Result;

/// Reads typed catalog roots from a catalog track, subscribing to it at catalog priority.
///
/// A group is a snapshot and any merge patches after it. One that holds invalid JSON is skipped with
/// a warning, and the reader waits for the next group.
pub struct Consumer<E = ()> {
	track: Track,
	group: Option<Group>,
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

/// The group being read.
struct Group {
	frames: moq_net::group::Consumer,
	/// The catalog as of the last read, which the next patch applies to. `None` before the snapshot.
	///
	/// Kept as JSON, which is smaller than the parsed value.
	json: Option<Bytes>,
}

/// The catalog one read has put together, parsed only for as long as that takes.
struct Applied {
	value: Decoder<Value>,
	/// Its JSON, or `None` once a patch changed it.
	json: Option<Bytes>,
	/// The bytes of patches since its size was last measured.
	patched: usize,
	at: Timestamp,
}

impl Applied {
	fn snapshot(json: Bytes, at: Timestamp) -> moq_json::Result<Self> {
		let mut value = Decoder::new(Default::default());
		value.snapshot(&json)?;
		Ok(Self {
			value,
			json: Some(json),
			patched: 0,
			at,
		})
	}

	fn patch(&mut self, patch: &[u8], at: Timestamp) -> moq_json::Result<()> {
		self.value.delta(patch)?;
		self.json = None;
		self.patched += patch.len();
		self.at = at;
		Ok(())
	}

	/// The catalog's JSON, refusing one over the size limit.
	fn measure(&mut self) -> Result<Bytes> {
		self.patched = 0;
		if let Some(json) = &self.json {
			return Ok(json.clone());
		}
		let mut json = Vec::new();
		write_limited(&mut json, self.value.value().expect("a snapshot was applied"))?;
		// Kept while the group is open, so without the room it grew by.
		json.shrink_to_fit();
		let json = Bytes::from(json);
		self.json = Some(json.clone());
		Ok(json)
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
	/// never fills. A catalog over 1 MiB of JSON, patches applied, or over 256 renditions or includes
	/// fails the same way, with [`Error::TooLarge`](crate::Error::TooLarge),
	/// [`Error::TooManyRenditions`](crate::Error::TooManyRenditions), or
	/// [`Error::TooManyIncludes`](crate::Error::TooManyIncludes).
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_json::Timed<Catalog<E>>>>> {
		let Some(moq_json::Timed { value, at }) = ready!(self.poll_value(waiter))? else {
			return Poll::Ready(Ok(None));
		};
		let catalog = Catalog::from_value(value)?;
		check_resolvable(&self.base, &catalog)?;
		Poll::Ready(Ok(Some(moq_json::Timed::new(catalog, at))))
	}

	/// The next frame's catalog, or the newest one for a reader that doesn't hold them.
	///
	/// A group that fails, or holds a frame that isn't valid JSON, is that group's gap. The track's own
	/// error ends the reader, as does a catalog over the size limit.
	fn poll_value(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_json::Timed<Value>>>> {
		if !self.holds {
			// Jump to the newest group; a newer one supersedes the rest.
			while let Poll::Ready(Some(frames)) = self.track.poll_next_group(waiter)? {
				self.group = Some(Group { frames, json: None });
			}
		}
		let mut applied: Option<Applied> = None;
		let mut finished = false;
		loop {
			let Some(group) = &mut self.group else {
				match self.track.poll_next_group(waiter)? {
					Poll::Ready(Some(frames)) => self.group = Some(Group { frames, json: None }),
					Poll::Ready(None) => {
						finished = true;
						break;
					}
					Poll::Pending => break,
				}
				continue;
			};
			let start = group.frames.start;
			let refused = match group.frames.poll_read_frame(waiter) {
				Poll::Ready(Ok(Some(frame))) if frame.payload.len() > MAX_BYTES => {
					self.group = None;
					return Poll::Ready(Err(crate::Error::TooLarge(MAX_BYTES)));
				}
				Poll::Ready(Ok(Some(frame))) => match group.apply(applied.take(), frame) {
					Ok(mut next) => {
						// Measured once for each read, not after each patch.
						if next.patched > MAX_BYTES
							&& let Err(err) = next.measure()
						{
							self.group = None;
							return Poll::Ready(Err(err));
						}
						applied = Some(next);
						if self.holds {
							break;
						}
						continue;
					}
					Err(err) => err,
				},
				Poll::Ready(Ok(None)) => {
					self.group = None;
					continue;
				}
				Poll::Ready(Err(err)) => err.into(),
				Poll::Pending => break,
			};
			tracing::warn!(group = start, error = ?refused, "catalog group refused; waiting for a newer one");
			self.group = None;
		}
		let Some(mut applied) = applied else {
			return match finished {
				true => Poll::Ready(Ok(None)),
				false => Poll::Pending,
			};
		};
		let json = applied.measure().inspect_err(|_| self.group = None)?;
		// A group taken after this catalog's has no snapshot yet.
		if let Some(group) = &mut self.group
			&& group.json.is_some()
		{
			group.json = Some(json);
		}
		let value = applied
			.value
			.decode()
			.map_err(|err| crate::Error::Json(err.to_string()))?;
		Poll::Ready(Ok(value.map(|value| moq_json::Timed::new(value, applied.at))))
	}
}

impl Group {
	/// Apply `frame` to what this read already `applied`, or else to the catalog of the last read.
	fn apply(&mut self, applied: Option<Applied>, frame: Frame) -> moq_json::Result<Applied> {
		let Some(json) = &self.json else {
			let applied = Applied::snapshot(frame.payload, frame.timestamp)?;
			self.json = applied.json.clone();
			return Ok(applied);
		};
		let mut applied = match applied {
			Some(applied) => applied,
			None => Applied::snapshot(json.clone(), frame.timestamp)?,
		};
		applied.patch(&frame.payload, frame.timestamp)?;
		Ok(applied)
	}
}

/// Reject the catalog if a track reference, include, or echo prefix walks above the root.
///
/// Every section carrying a relative broadcast path must be included here; a section left out
/// silently exempts its paths from the containment check.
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
mod test {
	use super::*;
	use std::str::FromStr;

	#[test]
	fn echo_prefix_cannot_escape_the_catalog_root() {
		let base = moq_net::Path::from_static("room/live");
		let mut catalog = Catalog::<()>::from_str(include_str!("../../fixtures/catalog-stats-echo.json")).unwrap();
		assert!(check_resolvable(&base, &catalog).is_ok());
		let echo = catalog.echo.as_mut().unwrap();
		echo.path = moq_net::path::Relative::new("../viewers").unwrap();
		assert!(check_resolvable(&base, &catalog).is_ok());
		catalog.echo.as_mut().unwrap().path = moq_net::path::Relative::new("../../viewers").unwrap();
		assert!(matches!(
			check_resolvable(&base, &catalog),
			Err(crate::Error::EscapingBroadcast(_))
		));
	}

	#[test]
	fn includes_cannot_escape_the_root() {
		let base = moq_net::Path::from_static("room/main.hang");
		for (reference, accepted) in [("./alice.hang", true), ("../alice.hang", true), ("../../escape", false)] {
			let json = serde_json::json!({ "include": { "alice": { "broadcast": reference } } }).to_string();
			let catalog = Catalog::<()>::from_str(&json).unwrap();
			match check_resolvable(&base, &catalog) {
				Ok(()) => assert!(accepted, "{reference} must be refused"),
				Err(crate::Error::EscapingBroadcast(_)) => assert!(!accepted, "{reference} must be accepted"),
				Err(err) => panic!("unexpected error: {err}"),
			}
		}
	}

	#[tokio::test]
	async fn subscribe_validates_echo_prefix_before_yielding() {
		for (reference, accepted) in [("viewers", true), ("../../viewers", false)] {
			let mut info = moq_net::broadcast::Info::new();
			info.path = moq_net::Path::from_static("room/live");
			let broadcast = info.produce();
			let track = broadcast
				.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
				.unwrap();
			let mut consumer = Catalog::<()>::subscribe(&broadcast.consume()).await.unwrap();
			let published = serde_json::json!({ "echo": { "path": reference } }).to_string();
			let group = track
				.append_group(Frame::new(moq_net::Timestamp::ZERO, published))
				.unwrap();
			group.finish().unwrap();
			let result = consumer.next().await;
			if accepted {
				assert!(result.unwrap().unwrap().value.echo.is_some());
			} else {
				assert!(matches!(result, Err(crate::Error::EscapingBroadcast(_))));
			}
		}
	}

	#[tokio::test]
	async fn subscribe_reads_each_root_with_its_timestamp() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
			.unwrap();
		let mut consumer = Catalog::<()>::subscribe(&broadcast.consume()).await.unwrap();
		for (channels, ms) in [(1, 1_500), (2, 3_000)] {
			let mut published = Catalog::default();
			published.audio.renditions.insert(
				"audio".into(),
				crate::catalog::AudioConfig::new(crate::catalog::AudioCodec::Opus, 48_000, channels),
			);
			let at = moq_net::Timestamp::from_millis(ms).unwrap();
			let group = track
				.append_group(Frame::new(at, published.to_json().unwrap()))
				.unwrap();
			group.finish().unwrap();
			assert_eq!(
				consumer.next().await.unwrap(),
				Some(moq_json::Timed::new(published, at)),
				"the update applies at its frame's timestamp"
			);
		}
	}

	/// Updates that arrive together reach a holding reader in order while it may still play them;
	/// an arrival reader takes only the newest.
	#[tokio::test]
	async fn a_holding_reader_reads_every_update_within_its_delay() {
		// A reader `delay` behind the live edge (3s) plays from `3000 - delay`, so it needs the update
		// in effect there and every later one.
		for (delay, expected) in [
			(0, vec![3_000]),
			(999, vec![2_000, 3_000]),
			(1_001, vec![1_000, 2_000, 3_000]),
		] {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let track = broadcast
				.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
				.unwrap();
			let mut consumer = Consumer::<()>::new(
				broadcast.consume().track(Catalog::DEFAULT_NAME).unwrap(),
				std::time::Duration::from_millis(delay),
			);
			for ms in [1_000, 2_000, 3_000] {
				let mut catalog = Catalog::<()>::default();
				catalog.sync.interval = Some(std::time::Duration::from_millis(ms));
				let group = track
					.append_group(Frame::new(
						moq_net::Timestamp::from_millis(ms).unwrap(),
						catalog.to_json().unwrap(),
					))
					.unwrap();
				group.finish().unwrap();
			}
			drop(track.finish().unwrap());

			let mut read = Vec::new();
			while let Some(update) = consumer.next().await.unwrap() {
				read.push(update.at.as_millis().unwrap());
			}
			assert_eq!(read, expected, "a {delay}ms delay");
		}
	}

	#[tokio::test]
	async fn a_refused_catalog_fails_the_subscribe() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let request = broadcast.reserve_track(Catalog::DEFAULT_NAME).unwrap();
		let consumer = broadcast.consume();
		let subscribing = Catalog::<()>::subscribe(&consumer);
		request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
		assert!(matches!(
			subscribing.await,
			Err(crate::Error::Moq(moq_net::Error::Stream(
				moq_net::StreamError::NotFound
			)))
		));
	}

	#[tokio::test]
	async fn a_dropped_track_fails_the_consumer() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
			.unwrap();
		let mut consumer = Catalog::<()>::subscribe(&broadcast.consume()).await.unwrap();
		drop(track);
		assert!(matches!(
			consumer.next().await,
			Err(crate::Error::Moq(moq_net::Error::Dropped))
		));
	}

	#[tokio::test]
	async fn a_newer_version_is_a_typed_refusal() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
			.unwrap();
		let mut consumer = Catalog::<()>::subscribe(&broadcast.consume()).await.unwrap();
		let group = track
			.append_group(Frame::new(moq_net::Timestamp::ZERO, r#"{"version":5,"video":[]}"#))
			.unwrap();
		group.finish().unwrap();
		assert!(matches!(
			consumer.next().await,
			Err(crate::Error::UnsupportedVersion(5))
		));
	}
}
