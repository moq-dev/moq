use super::*;

#[test]
fn receive_frame_cancellation_keeps_a_terminal() {
	let producer = group::Info { start: 0 }.produce();
	let mut consumer = producer.consume();
	let mut receiving = Group::new(producer);
	let frame = receiving
		.create_object(
			crate::frame::Info {
				size: 2,
				timestamp: crate::Timestamp::ZERO,
			}
			.into(),
		)
		.unwrap();
	drop(frame);
	drop(receiving);
	assert!(matches!(
		consumer.poll_read_frame(&kio::Waiter::noop()),
		std::task::Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
	));
}
#[test]
fn receive_frame_cancellation_preserves_an_explicit_abort() {
	let producer = group::Info { start: 0 }.produce();
	let mut consumer = producer.consume();
	let mut receiving = Group::new(producer);
	let frame = receiving
		.create_object(
			crate::frame::Info {
				size: 2,
				timestamp: crate::Timestamp::ZERO,
			}
			.into(),
		)
		.unwrap();
	receiving.abort(Error::Stream(crate::StreamError::App(42))).unwrap();
	drop(frame);
	assert!(matches!(
		consumer.poll_read_frame(&kio::Waiter::noop()),
		std::task::Poll::Ready(Err(Error::Stream(crate::StreamError::App(42))))
	));
}

/// A received group whose stream the transport evicted before any reader took it is lost to
/// the cache as one the pool evicts is: a key-order reader still owed it asks a fill for it,
/// and learns of it as a group or a gap, rather than reading past it with no verdict.
#[test]
fn a_transport_eviction_is_asked_again_not_passed() {
	use std::task::Poll;

	use futures_util::FutureExt;

	use crate::track::{self, Item};

	let waiter = kio::Waiter::noop();
	for victim in [1, 3] {
		let copy = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::timed(),
		);
		copy.received();
		let requests = copy.requests();
		let all = track::Subscription::default().with_ranges([track::Range::from(track::Start::Time(0))]);
		let mut ordered = copy.consume().subscribe(all).now_or_never().unwrap().unwrap().ordered();
		let mut arriving = None;
		// Newest first, as a descending subscription delivers them.
		for key in (0..4).rev() {
			let mut group = copy.create_empty(group::Info { start: key }).unwrap();
			if key == victim {
				arriving = Some(Group::new(group));
				continue;
			}
			let timestamp = crate::Timestamp::from_millis(key).unwrap();
			group.write_frame(frame::Frame::new(timestamp, &b"x"[..])).unwrap();
			group.finish().unwrap();
		}
		let next = |ordered: &mut track::Ordered| match ordered.poll_next_item(&waiter) {
			Poll::Ready(Ok(Some(Item::Group(group)))) => format!("group {}", group.start),
			Poll::Ready(Ok(Some(Item::Gap { range, .. }))) => format!("gap {range:?}"),
			Poll::Ready(other) => format!("{:?}", other.map(|_| ())),
			Poll::Pending => "pending".to_string(),
		};
		assert_eq!(next(&mut ordered), "group 0", "victim {victim}");

		arriving.unwrap().evict();
		for key in 1..victim {
			assert_eq!(next(&mut ordered), format!("group {key}"), "victim {victim}");
		}
		assert_eq!(
			next(&mut ordered),
			"pending",
			"victim {victim}: waits on the evicted group"
		);
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
			panic!("victim {victim}: the evicted group is asked again");
		};
		assert_eq!(fill.start().group, victim);
		fill.drop_groups(victim..victim + 1);
		assert_eq!(
			next(&mut ordered),
			format!("gap {:?}", victim..victim + 1),
			"victim {victim}"
		);
		for key in victim + 1..4 {
			assert_eq!(next(&mut ordered), format!("group {key}"), "victim {victim}");
		}
	}
}

/// A GROUP_END past the next group's start breaks the span rule, so it is refused as a local
/// `finish_at` is, with [`crate::StreamError::TimestampMismatch`], aborting the group: a relay
/// serves no overlapping span downstream. An end at that start is adjacent, and taken.
#[test]
fn a_group_end_past_the_next_start_is_refused() {
	use crate::track;

	for (end, taken) in [(3, false), (2, true)] {
		let copy = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::timed(),
		);
		copy.received();
		let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
		let open = |key: u64| match copy.create_group_at(group::Info { start: key }, 0, 0..0) {
			Ok(track::Received::Group(group)) => Group::new(group),
			_ => panic!("group {key} opens"),
		};
		let mut lower = open(1);
		lower.write_frame(frame::Frame::new(at(1), &b"x"[..])).unwrap();
		let mut higher = open(2);
		higher.write_frame(frame::Frame::new(at(2), &b"x"[..])).unwrap();
		let handle = lower.handle().clone();
		match taken {
			true => lower.finish_at(end).unwrap(),
			false => assert!(matches!(
				lower.finish_at(end),
				Err(Error::Stream(crate::StreamError::TimestampMismatch))
			)),
		}
		assert_eq!(handle.is_aborted(), !taken, "end {end}");
		higher.finish().unwrap();
	}
}

/// When the successor of a group closed by an old publisher's end marker lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrival {
	/// After the marker.
	InOrder,
	/// Before it, on a stream that overtook the marker: what reset a live group 46 frames in.
	Overtakes,
	/// Both before the reader joins, so the relay asks for them as history.
	History,
}

/// TEMPORARY MIGRATION, delete in 0.23: `moq-cli` 0.22.0-0.22.4 closed each video group with an
/// empty frame at the next group's start, then ended the group there. Every group crosses a
/// lite-07 relay whole, marker and End included, out over every version and in either order.
#[kio::test]
async fn a_relay_forwards_a_released_end_marker() {
	/// The frames of each group before its marker, one tick apart.
	const FRAMES: u64 = 46;
	const GROUPS: u64 = 3;

	fn drive<D: crate::clock::Driver + Send + Unpin + 'static>(mut driver: D) {
		drop(kio::clock::sim::spawn(kio::clock::drive(move |now, waiter| {
			crate::clock::Driver::poll(&mut driver, now, waiter)
		})));
	}

	fn origin(hop: u64, relay: bool) -> crate::origin::Producer {
		let mut config = crate::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
		config.proxy = relay;
		let (origin, driver) = crate::origin::Producer::new(config);
		drive(driver);
		origin
	}

	async fn connect(
		version: &str,
		publisher: &crate::origin::Producer,
		subscriber: &crate::origin::Producer,
	) -> (crate::Session, crate::Session) {
		let version: crate::Version = version.parse().unwrap();
		let mut config = crate::transport::memory::Config::default();
		config.protocol = Some(version.alpn().into());
		let (client, server) = crate::transport::memory::pair(config);
		let dial = crate::Client::new()
			.with_versions(version.into())
			.with_subscriber(subscriber.clone());
		let accept = crate::Server::new()
			.with_versions(version.into())
			.with_publisher(publisher);
		futures_util::future::join(
			async {
				let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
				drive(driver);
				session
			},
			async {
				let (session, driver) = accept.accept(kio::clock::now(), server).await.unwrap();
				drive(driver);
				session
			},
		)
		.await
	}

	/// Fail rather than hang the simulated clock.
	async fn within<T>(case: &str, what: impl Future<Output = T>) -> T {
		let timeout = std::time::Duration::from_secs(10);
		let done = kio::clock::timeout(timeout, what).await;
		done.unwrap_or_else(|_| panic!("{case}: stalled"))
	}

	async fn resolve(case: &str, origin: &crate::origin::Producer) -> crate::broadcast::Consumer {
		let mut follow = origin.consume().follow("room", None).unwrap();
		within(case, follow.available()).await.unwrap().unwrap()
	}

	async fn read(case: &str, group: &mut group::Consumer) -> Option<u64> {
		let frame = within(case, group.read_frame()).await;
		let frame = frame.unwrap_or_else(|err| panic!("{case}: group {}: {err}", group.start));
		frame.map(|frame| frame.timestamp.value())
	}

	let frame = |at: u64| frame::Frame::new(crate::Timestamp::from_millis(at).unwrap(), &b"x"[..]);
	for downstream in [
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-20",
		"moq-transport-23",
	] {
		for arrival in [Arrival::InOrder, Arrival::Overtakes, Arrival::History] {
			// A lite-06 subscription is always live from the latest group.
			if arrival == Arrival::History && downstream == "moq-lite-06" {
				continue;
			}
			let case = format!("{downstream} {arrival:?}");
			let publisher = origin(1, false);
			let room = publisher.route("room", crate::origin::RouteOptions::hidden()).unwrap();
			let info = crate::track::Info::timed().with_max_age(None);
			let track = room.broadcast().create_track("video", info).unwrap();
			room.announce().unwrap();
			let (relay, viewer) = (origin(2, true), origin(3, false));
			let _upstream = connect("moq-lite-07", &publisher, &relay).await;
			let _learned = resolve(&case, &relay).await;
			let _downstream = connect(downstream, &relay, &viewer).await;

			// A received group may write the marker this checkout's own producers refuse.
			let open = |index: u64| {
				let start = index * FRAMES;
				let mut group = track.create_empty(group::Info { start }).unwrap();
				group.mark_received();
				for at in start..start + FRAMES {
					group.write_frame(frame(at)).unwrap();
				}
				group
			};
			let close = |mut group: group::Producer| {
				let end = group.start + FRAMES;
				group.write_frame(frame(end)).unwrap();
				group.finish_at(end).unwrap();
			};

			let join = async {
				let ranges = match arrival {
					Arrival::History => crate::track::Range::ALL,
					_ => crate::track::Range::default(),
				};
				let subscription = crate::track::Subscription::default()
					.with_ranges([ranges])
					.with_max(None);
				let video = resolve(&case, &viewer).await.track("video").unwrap();
				within(&case, video.subscribe(subscription)).await.unwrap()
			};
			let mut groups = Vec::new();
			let mut subscriber = match arrival {
				Arrival::History => {
					(0..GROUPS).map(open).for_each(close);
					join.await
				}
				_ => join.await,
			};
			let mut last: Option<group::Producer> = None;
			for index in 0..GROUPS {
				if arrival == Arrival::InOrder
					&& let Some(last) = last.take()
				{
					close(last);
				}
				let next = (arrival != Arrival::History).then(|| open(index));
				let mut group = within(&case, subscriber.recv_group()).await.unwrap().unwrap();
				// The successor's head has crossed both hops before the marker below it is written.
				let head = read(&case, &mut group).await;
				groups.push((group, head));
				if let Some(last) = last.take() {
					close(last);
				}
				last = next;
			}
			if let Some(last) = last {
				close(last);
			}

			groups.sort_by_key(|(group, _)| group.start);
			for (index, (mut group, head)) in groups.into_iter().enumerate() {
				let start = index as u64 * FRAMES;
				assert_eq!(group.start, start, "{case}");
				let mut frames = vec![head.unwrap()];
				while let Some(at) = read(&case, &mut group).await {
					frames.push(at);
				}
				// Lite-06 drops timestamps and Ends: each frame sits at its group's key.
				let timed = downstream != "moq-lite-06";
				let expected: Vec<_> = (start..=start + FRAMES)
					.map(|at| if timed { at } else { start })
					.collect();
				assert_eq!(frames, expected, "{case}: group {start}");
				assert_eq!(group.end(), timed.then_some(start + FRAMES), "{case}: group {start}");
			}
		}
	}
}

/// A timestamp the track refuses is the peer's on a received group, so it keeps the wire code
/// on every path a frame arrives by.
#[test]
fn a_received_mismatch_keeps_its_wire_code() {
	use crate::track;

	let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
	let header = |timestamp| frame::Header::from(frame::Info { size: 1, timestamp });
	let mismatch = |err: Option<Error>| {
		assert!(
			matches!(err, Some(Error::Stream(crate::StreamError::TimestampMismatch))),
			"{err:?}"
		);
	};
	for timestamp in [at(5), crate::Timestamp::unscaled(10)] {
		let copy = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::timed(),
		);
		copy.received();
		let Ok(track::Received::Group(group)) = copy.create_group_at(group::Info { start: 10 }, 0, 0..0) else {
			panic!("the group opens");
		};
		let mut group = Group::new(group);
		group.write_frame(frame::Frame::new(at(10), &b"x"[..])).unwrap();
		mismatch(group.create_object(header(timestamp)).err());
	}
}
