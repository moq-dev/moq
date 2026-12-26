use moq_net::link::push::{Error, RefuseCode, Tune};

use super::support::*;

/// A link holds so many tracks each way, refusing the next until one ends.
#[test]
fn a_full_link_refuses_the_next_track() {
	for inbound in [true, false] {
		run(async move {
			let (producer, a, collector) = (end(), relay(1), end());
			let (mut entry, mut exit) = (Side::serving(&a), Side::serving(&a));
			match inbound {
				true => entry = entry.limits(|limits| limits.publishes = 2),
				false => exit = exit.limits(|limits| limits.publishes = 2),
			}
			let _first = connect(Side::client(&producer), entry).await;
			let _second = connect(Side::client(&collector), exit).await;
			let listener = listen(&collector, "", "collector");
			settle().await;
			let source = track("t");
			let held = publish(&producer, offer("x", "1", "agent"), &source).await;
			let _other = publish(&producer, offer("x", "2", "agent"), &source).await;
			settle().await;
			let full = publish(&producer, offer("x", "3", "agent"), &source).await;
			let refused = full.closed().await.unwrap_err();
			assert!(matches!(refused, Error::Refused(RefuseCode::NO_CAPACITY)), "{refused}");
			drop(held);
			settle().await;
			let _next = publish(&producer, offer("x", "4", "agent"), &source).await;
			let mut came = Vec::new();
			for _ in 0..2 {
				let incoming = listener.accept().await;
				came.push(incoming.offer().track.clone());
			}
			assert_eq!(came, ["2", "4"]);
		});
	}
}

/// A track refused for want of room takes none, though its refusal is still on the way.
#[test]
fn a_refused_track_takes_no_room() {
	run(async {
		let (producer, a) = (end(), relay(1));
		let entry = Side::serving(&a).limits(|limits| limits.publishes = 1);
		let _entry = connect(Side::client(&producer), entry).await;
		let listener = listen(&a, "", "a");
		settle().await;
		let source = track("t");
		let held = publish(&producer, offer("x", "1", "agent"), &source).await;
		settle().await;
		let full = publish(&producer, offer("x", "2", "agent"), &source).await;
		kio::clock::sleep(HOP / 2).await;
		let _next = publish(&producer, offer("x", "3", "agent"), &source).await;
		// The second is refused by now, the third is yet to arrive, and a reset takes no time.
		kio::clock::sleep(HOP * 3 / 4).await;
		drop(held);
		let refused = full.closed().await.unwrap_err();
		assert!(matches!(refused, Error::Refused(RefuseCode::NO_CAPACITY)), "{refused}");
		assert_eq!(listener.accept().await.offer().track, "3");
	});
}

/// A link out of room for groups keeps those of the track its listener ranks highest, whatever the
/// publishers say of themselves.
#[test]
fn the_listener_outranks_the_publisher() {
	run(async {
		let (producer, a, collector) = (end(), relay(1), end());
		let _first = connect(
			Side::client(&producer),
			Side::serving(&a).limits(|limits| limits.groups = 4),
		)
		.await;
		let _second = connect(Side::client(&collector), Side::serving(&a)).await;
		let listener = listen(&collector, "", "collector");
		settle().await;
		let info = |priority| {
			moq_net::track::Info::default()
				.with_priority(priority)
				.with_max_age(None)
				.with_timescale(moq_net::Timescale::MILLI)
		};
		let broadcast = moq_net::broadcast::Info::new().produce();
		let loud = broadcast.create_track("loud", info(i8::MAX)).unwrap();
		let quiet = broadcast.create_track("quiet", info(i8::MIN)).unwrap();
		let mut takers = Vec::new();
		let mut pushes = Vec::new();
		for (source, priority) in [(&loud, 0), (&quiet, 1)] {
			pushes.push(publish(&producer, offer("x", source.name(), "agent"), source).await);
			let incoming = listener.accept().await;
			assert_eq!(incoming.info().priority, source.info().priority);
			takers.push(incoming.accept(all().with_priority(priority)));
		}
		settle().await;
		// All of them stay open, so each holds its place.
		let _early = [0, 1, 2, 3].map(|at| open(&loud, at, "loud"));
		settle().await;
		let quiets = [0, 1, 2, 3].map(|at| open(&quiet, at, "quiet"));
		settle().await;
		let _late = [4, 5].map(|at| open(&loud, at, "loud"));
		settle().await;
		for group in quiets {
			group.finish().unwrap();
		}
		for at in 0..4 {
			assert_eq!(next(&mut takers[1]).await, Some(group(at, "quiet")));
		}
		assert!(
			takers[0].poll_recv_group(&kio::Waiter::noop()).is_pending(),
			"every loud group was given up"
		);
		// The publisher lets go of them too, though they never end.
		let _done = loud.finish().unwrap();
		assert_eq!(next(&mut takers[0]).await, None);
		pushes[0].closed().await.unwrap();
	});
}

/// A link with no stream credit left sends the latest group first once it has some, and drops what
/// went stale waiting.
#[test]
fn a_group_waits_for_a_stream() {
	run(async {
		let (producer, a) = (end(), relay(1));
		let mut narrow = transport();
		narrow.max_concurrent_uni_streams = Some(3);
		let _first = connect_over(narrow, Side::client(&producer), Side::serving(&a)).await;
		let listener = listen(&a, "", "a");
		settle().await;
		let source = timed(&producer, "t");
		let _push = publish(&producer, offer("x", "t", "agent"), &source).await;
		let mut taken = listener
			.accept()
			.await
			.accept(Tune::default().with_max_delay(std::time::Duration::from_millis(20)));
		settle().await;
		let held: Vec<_> = (0..3).map(|at| open(&source, at, "held")).collect();
		settle().await;
		for at in 100..200 {
			append(&source, at, "late");
			kio::clock::sleep(std::time::Duration::from_millis(1)).await;
		}
		drop(held);
		settle().await;
		let _done = source.finish().unwrap();
		let mut starts = Vec::new();
		while let Some(group) = taken.recv_group().await.unwrap() {
			starts.push(group.start);
		}
		assert!(starts.contains(&199), "the latest came: {starts:?}");
		assert!(starts.len() < 60, "the stale did not: {starts:?}");
	});
}
