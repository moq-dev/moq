use std::time::Duration;

use moq_net::{
	link::push::{Error, RefuseCode, Tune},
	track::Order,
};

use super::support::*;

/// A track crosses every relay on the way, whole and in order, and its publisher hears that the
/// listener has it.
#[test]
fn a_track_reaches_the_listener() {
	run(async {
		let (producer, a, b, collector) = (end(), relay(1), relay(2), end());
		let _first = connect(Side::client(&producer), Side::serving(&a)).await;
		let _second = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _third = connect(Side::client(&collector), Side::serving(&b)).await;
		let listener = listen(&collector, "logs", "collector");
		settle().await;

		let source = track("stderr");
		append(&source, 0, "a");
		append(&source, 10, "b");
		let push = publish(&producer, offer("logs/agent", "stderr", "agent").with_epoch(7), &source).await;
		let incoming = listener.accept().await;
		assert_eq!(incoming.offer().path, path("logs/agent"));
		assert_eq!(incoming.offer().track, "stderr");
		assert_eq!(incoming.offer().identity, identity("agent"));
		assert_eq!(incoming.offer().epoch, 7);
		assert_eq!(incoming.info().timescale, source.info().timescale);
		assert_eq!(incoming.info().max_age, None);
		let mut taken = incoming.accept(all());
		assert_eq!(push.accepted().await.unwrap(), all());
		append(&source, 20, "c");
		let _done = source.finish().unwrap();
		assert_eq!(rest(&mut taken).await, [group(0, "a"), group(10, "b"), group(20, "c")]);
		push.closed().await.unwrap();
		assert_eq!(push.accepted().await.unwrap(), all(), "it was taken, though it is over");
	});
}

/// Frames arrive as they are written, not once their group ends.
#[test]
fn an_open_group_streams() {
	run(async {
		let (producer, a, collector) = (end(), relay(1), end());
		let _first = connect(Side::client(&producer), Side::serving(&a)).await;
		let _second = connect(Side::client(&collector), Side::serving(&a)).await;
		let listener = listen(&collector, "", "collector");
		settle().await;

		let source = track("t");
		let _push = publish(&producer, offer("x", "t", "agent"), &source).await;
		let mut taken = listener.accept().await.accept(all());
		let mut group = open(&source, 5, "one");
		let mut read = taken.recv_group().await.unwrap().unwrap();
		assert_eq!(&read.read_frame().await.unwrap().unwrap().payload.to_vec(), b"one");
		let at = moq_net::Timestamp::from_millis(6).unwrap();
		group.write_frame(moq_net::frame::Frame::new(at, &b"two"[..])).unwrap();
		let frame = read.read_frame().await.unwrap().unwrap();
		assert_eq!((frame.timestamp, &*frame.payload.to_vec()), (at, &b"two"[..]));
		group.finish().unwrap();
		assert!(read.read_frame().await.unwrap().is_none());
	});
}

/// Each track is taken or refused by itself, and a refused one sends no group: the listener that
/// turned it away is never handed one, nor is a stream opened for it.
#[test]
fn a_track_is_refused_alone() {
	run(async {
		let (producer, a, collector) = (end(), relay(1), end());
		// Room for nothing but control streams, so any group would show as one stuck.
		let _first = connect(Side::client(&producer), Side::serving(&a)).await;
		let _second = connect(Side::client(&collector), Side::serving(&a)).await;
		let listener = listen(&collector, "", "collector");
		settle().await;

		let (good, bad) = (track("good"), track("bad"));
		append(&good, 0, "yes");
		append(&bad, 0, "no");
		let wanted = publish(&producer, offer("x", "good", "agent"), &good).await;
		let unwanted = publish(&producer, offer("x", "bad", "agent"), &bad).await;
		let mut taken = None;
		for _ in 0..2 {
			let incoming = listener.accept().await;
			match incoming.offer().track.as_str() {
				"good" => taken = Some(incoming.accept(all())),
				_ => incoming.refuse(RefuseCode::UNINTERESTED),
			}
		}
		let refused = unwanted.accepted().await.unwrap_err();
		assert!(matches!(refused, Error::Refused(RefuseCode::UNINTERESTED)), "{refused}");
		wanted.accepted().await.unwrap();
		assert_eq!(next(&mut taken.unwrap()).await, Some(group(0, "yes")));
		assert!(bad.subscription().is_none(), "nothing reads the refused track");
	});
}

/// An application's own codes cross every hop, and a dropped offer is a plain refusal.
#[test]
fn a_refusal_keeps_its_code() {
	run(async {
		let (producer, a, b, collector) = (end(), relay(1), relay(2), end());
		let _first = connect(Side::client(&producer), Side::serving(&a)).await;
		let _second = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _third = connect(Side::client(&collector), Side::serving(&b)).await;
		let listener = listen(&collector, "", "collector");
		settle().await;
		let source = track("t");
		for code in [Some(RefuseCode(0x40)), Some(RefuseCode(u32::MAX)), None] {
			let push = publish(&producer, offer("x", "t", "agent"), &source).await;
			let incoming = listener.accept().await;
			match code {
				Some(code) => incoming.refuse(code),
				None => drop(incoming),
			}
			match push.closed().await {
				Err(Error::Refused(got)) => assert_eq!(got, code.unwrap_or(RefuseCode::REFUSED)),
				other => panic!("{other:?}"),
			}
		}
	});
}

/// What a listener asks for reaches the publisher, as often as it changes.
#[test]
fn a_retune_reaches_the_publisher() {
	run(async {
		let (producer, a, b, collector) = (end(), relay(1), relay(2), end());
		let _first = connect(Side::client(&producer), Side::serving(&a)).await;
		let _second = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _third = connect(Side::client(&collector), Side::serving(&b)).await;
		let listener = listen(&collector, "", "collector");
		settle().await;
		let source = track("t");
		let push = publish(&producer, offer("x", "t", "agent"), &source).await;
		let first = Tune::default().with_priority(-3).with_max_delay(Duration::from_secs(2));
		let mut taken = listener.accept().await.accept(first);
		assert_eq!(push.accepted().await.unwrap(), first);
		let second = Tune::default()
			.with_priority(9)
			.with_order(Order::Ascending)
			.with_max_delay(None);
		taken.update(second);
		settle().await;
		let asked = source.subscription().unwrap().ranges[0];
		assert_eq!((asked.priority, asked.order), (9, Order::Ascending));
		append(&source, 0, "a");
		assert_eq!(next(&mut taken).await, Some(group(0, "a")));
	});
}

/// Tracks of one name from two publishers stay two, whether their Identities differ, are the same, or
/// are runs of one.
#[test]
fn duplicates_are_delivered_apart() {
	run(async {
		let (first, second, a, collector) = (end(), end(), relay(1), end());
		let _one = connect(Side::client(&first), Side::serving(&a)).await;
		let _two = connect(Side::client(&second), Side::serving(&a)).await;
		let _out = connect(Side::client(&collector), Side::serving(&a)).await;
		let listener = listen(&collector, "", "collector");
		settle().await;

		let mut pushes = Vec::new();
		for (switch, offer, text) in [
			(&first, offer("x", "t", "alice"), "alice"),
			(&second, offer("x", "t", "bob"), "bob"),
			(&second, offer("x", "t", "bob").with_epoch(1), "bob again"),
			(&first, offer("x", "t", "carol"), "one"),
			(&second, offer("x", "t", "carol"), "two"),
		] {
			let source = track("t");
			append(&source, 0, text);
			let push = publish(switch, offer, &source).await;
			let _done = source.clone().finish().unwrap();
			pushes.push((push, source));
		}
		let mut seen = Vec::new();
		for _ in 0..pushes.len() {
			let mut taken = listener.accept().await.accept(all());
			let offer = taken.offer().clone();
			let [(0, text)] = &rest(&mut taken).await[..] else {
				panic!("one group each")
			};
			seen.push((text.clone(), offer.epoch));
		}
		seen.sort();
		let expected = [("alice", 0), ("bob", 0), ("bob again", 1), ("one", 0), ("two", 0)];
		assert_eq!(seen, expected.map(|(text, epoch)| (text.to_owned(), epoch)));
	});
}

/// Either end hanging up reaches the other.
#[test]
fn hanging_up_reaches_the_other_end() {
	run(async {
		let (producer, a, b, collector) = (end(), relay(1), relay(2), end());
		let _first = connect(Side::client(&producer), Side::serving(&a)).await;
		let _second = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _third = connect(Side::client(&collector), Side::serving(&b)).await;
		let listener = listen(&collector, "", "collector");
		settle().await;
		let source = track("t");

		let push = publish(&producer, offer("x", "t", "agent"), &source).await;
		drop(listener.accept().await.accept(all()));
		assert!(matches!(push.closed().await, Err(Error::Reset(_))));

		let push = publish(&producer, offer("x", "t", "agent"), &source).await;
		let mut taken = listener.accept().await.accept(all());
		drop(push);
		assert!(taken.recv_group().await.is_err());

		// One that was never taken is never handed out late.
		drop(publish(&producer, offer("x", "stale", "agent"), &source).await);
		settle().await;
		let _push = publish(&producer, offer("x", "fresh", "agent"), &source).await;
		assert_eq!(listener.accept().await.offer().track, "fresh");
	});
}

/// A publisher that withdraws a track from a listener on its own switch may go on writing to it, and
/// the listener gets what there was by then alone.
#[test]
fn a_withdrawn_track_ends_where_it_was() {
	run(async {
		let here = end();
		let listener = listen(&here, "", "here");
		let source = track("t");
		let push = publish(&here, offer("x", "t", "agent"), &source).await;
		let mut taken = listener.accept().await.accept(all());
		append(&source, 0, "a");
		append(&source, 10, "b");
		assert_eq!(next(&mut taken).await, Some(group(0, "a")));
		drop(push);
		assert_eq!(next(&mut taken).await, Some(group(10, "b")));
		append(&source, 20, "c");
		assert!(taken.recv_group().await.is_err());
		append(&source, 30, "d");
		let _done = source.finish().unwrap();
		assert!(taken.recv_group().await.is_err(), "it does not come back");
	});
}

/// A group superseded for longer than the listener waits is not worth sending, while the latest is.
#[test]
fn a_late_group_is_dropped() {
	run(async {
		let (producer, a, collector) = (end(), relay(1), end());
		let _first = connect(Side::client(&producer), Side::serving(&a)).await;
		let _second = connect(Side::client(&collector), Side::serving(&a)).await;
		let listener = listen(&collector, "", "collector");
		settle().await;
		let source = track("t");
		for at in 0..10 {
			append(&source, at * 1000, "x");
		}
		let _push = publish(&producer, offer("x", "t", "agent"), &source).await;
		let mut taken = listener
			.accept()
			.await
			.accept(all().with_max_delay(Duration::from_secs(2)));
		let mut starts = Vec::new();
		let _done = source.clone().finish().unwrap();
		while let Some((start, _)) = next(&mut taken).await {
			starts.push(start);
		}
		assert_eq!(starts, [7000, 8000, 9000]);
	});
}
