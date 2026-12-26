use super::*;
use crate::model::ProduceTest;

/// A session whose peer accepts handovers as `offered` says.
fn session(offered: bool) -> Subscriber {
	let transport = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup).offer_ietf(true);
	let setup = lite::Setup {
		handover: offered,
		ietf: true,
		..Default::default()
	};
	peer_setup.set(setup).unwrap();
	Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(transport),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: Version::Lite07,
		peer_setup,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	})
}

fn video() -> track::Producer {
	let info = track::Info::default().with_timescale(Timescale::MILLI);
	track::Producer::new(Default::default(), "video", info)
}

/// The track `subscriber` reads by way of `node`.
fn by_way_of(subscriber: &Subscriber, node: Option<u64>) -> TrackServe {
	TrackServe {
		validity: crate::model::TestSelection::new().validity(),
		route: None,
		source: None,
		subscriber: subscriber.clone(),
		path: Path::from_static("room"),
		identity: Some("live".parse().unwrap()),
		node: node.map(|node| crate::route::NodeName::new(crate::NodeId::new(node).unwrap())),
		name: "video".to_string(),
		meta: false,
		share: None,
		told: None,
	}
}

fn group(subscribe: u64, key: u64) -> lite::Group {
	lite::Group {
		subscribe,
		key,
		frame_start: 0,
	}
}

/// Only a subscription naming a node continues another, and only to a peer that offered it.
#[kio::test]
async fn a_peer_without_the_offer_is_never_asked() {
	for (offered, node) in [(true, Some(8)), (false, Some(8)), (true, None)] {
		let subscriber = session(offered);
		let ask = |id, node| {
			subscriber.hand_over(
				&by_way_of(&subscriber, node),
				id,
				5,
				&[lite::Range::OPEN],
				&video().consume(),
			)
		};
		assert_eq!(ask(0, Some(7)), None, "nothing to continue yet");
		let expected = (offered && node.is_some()).then_some(lite::Continues { id: 0, from: 5 });
		assert_eq!(ask(1, node), expected, "offered {offered}, node {node:?}");
	}
}

/// The groups counted start past any the earlier copy received but let go of since.
#[kio::test]
async fn a_group_no_longer_held_is_not_counted() {
	let subscriber = session(true);
	let handovers = &subscriber.handovers;
	let join = |id, node, start, held: &[u64]| {
		let serve = by_way_of(&subscriber, Some(node));
		handovers.join(
			&serve,
			id,
			start,
			&[lite::Range::OPEN],
			&video().consume(),
			|_, key, _| held.contains(&key),
		)
	};
	assert!(join(0, 7, 0, &[]).is_none());
	for key in [10, 20, 30, 40] {
		assert_eq!(handovers.arrive(&group(0, key)), [], "nothing counts it yet");
	}
	let continued = join(1, 8, 15, &[10, 30, 40]).unwrap();
	assert_eq!(continued.wire, lite::Continues { id: 0, from: 21 });
	assert_eq!(continued.arrived, [(30, 0, 0), (40, 0, 0)]);
	// Each counts what the other's streams bring from then on.
	assert_eq!(handovers.arrive(&group(0, 50)), [(1, 0)]);
	assert_eq!(handovers.arrive(&group(0, 20)), [], "asked for again");
	assert_eq!(handovers.arrive(&group(1, 60)), [(0, 0)]);
}

/// A live replacement continues a group held by an earlier link even when the latest link
/// has only lent that group's stream and has not received a copy yet.
#[kio::test]
async fn a_live_replacement_continues_an_in_flight_group_from_any_predecessor() {
	let subscriber = session(true);
	let handovers = &subscriber.handovers;
	let held = |id, key, _| id == 0 && key == 117;
	let serve = |node| by_way_of(&subscriber, Some(node));

	assert!(
		handovers
			.join(
				&serve(7),
				0,
				117,
				&[lite::Range::OPEN],
				&video().consume(),
				|_, _, _| false
			)
			.is_none()
	);
	assert_eq!(handovers.arrive(&group(0, 117)), []);
	assert_eq!(
		handovers
			.join(&serve(8), 1, 117, &[lite::Range::OPEN], &video().consume(), held)
			.unwrap()
			.wire,
		lite::Continues { id: 0, from: 117 }
	);
	let continued = handovers
		.join(&serve(9), 2, 117, &[lite::Range::OPEN], &video().consume(), held)
		.unwrap();
	assert_eq!(continued.wire, lite::Continues { id: 1, from: 117 });
}

/// A stream starting partway into a group counts only where the group is wanted from there.
#[kio::test]
async fn a_group_wanted_from_an_earlier_frame_is_not_counted() {
	let subscriber = session(true);
	let handovers = &subscriber.handovers;
	let from = |frame| [lite::Range::span(Some(10), frame, None, None)];
	let join = |id, node, frame| {
		let serve = by_way_of(&subscriber, Some(node));
		handovers.join(&serve, id, 10, &from(frame), &video().consume(), |_, _, _| true)
	};
	join(0, 7, 4);
	join(1, 8, 2);
	let partial = |frame_start| lite::Group {
		frame_start,
		..group(0, 10)
	};
	assert_eq!(handovers.arrive(&partial(4)), []);
	assert_eq!(handovers.arrive(&partial(1)), [(1, 2)]);
}

/// The earlier subscription neither ends nor asks for less until the one continuing it is
/// answered, or ends unanswered.
#[kio::test]
async fn the_earlier_subscription_waits_for_the_answer() {
	for answered in [true, false] {
		let subscriber = session(true);
		let handovers = &subscriber.handovers;
		for (id, node) in [(0, 7), (1, 8)] {
			subscriber.hand_over(
				&by_way_of(&subscriber, Some(node)),
				id,
				0,
				&[lite::Range::OPEN],
				&video().consume(),
			);
		}
		let released = |id| handovers.poll_released(id, &kio::Waiter::noop()).is_ready();
		assert!(!released(0));
		assert!(released(1), "nothing continues it");
		match answered {
			true => handovers.answered(1),
			false => handovers.leave(1),
		}
		assert!(released(0), "answered {answered}");
	}
}

/// A stream arriving after its subscription ended goes to the one that continued it, for as long
/// as that lives.
#[kio::test]
async fn a_late_stream_goes_to_the_continuing_subscription() {
	let subscriber = session(true);
	let handovers = &subscriber.handovers;
	for (id, node) in [(0, 7), (1, 8), (2, 9)] {
		subscriber.hand_over(
			&by_way_of(&subscriber, Some(node)),
			id,
			10,
			&[lite::Range::OPEN],
			&video().consume(),
		);
	}
	assert_eq!(handovers.receiver(&group(0, 10)), None, "still open");
	handovers.leave(0);
	assert_eq!(handovers.receiver(&group(0, 10)), Some(2));
	assert_eq!(handovers.receiver(&group(0, 9)), None, "never counted");
	handovers.leave(2);
	assert_eq!(handovers.receiver(&group(0, 10)), Some(1), "the latest still live");
	handovers.leave(1);
	assert_eq!(handovers.receiver(&group(0, 10)), None);
	let state = handovers.0.read();
	assert!(state.tracks.is_empty() && state.links.is_empty());
}

/// What a session remembers stays bounded, however many groups arrive and routes move.
#[kio::test]
async fn what_is_remembered_is_bounded() {
	let subscriber = session(true);
	let handovers = &subscriber.handovers;
	let moves = (ENDED + ARRIVED) as u64;
	for id in 0..moves {
		subscriber.hand_over(
			&by_way_of(&subscriber, Some(7 + id % 2)),
			id,
			0,
			&[lite::Range::OPEN],
			&video().consume(),
		);
		handovers.arrive(&group(id, id));
		if let Some(earlier) = id.checked_sub(1) {
			handovers.leave(earlier);
		}
	}
	let state = handovers.0.read();
	assert_eq!(state.links.len(), 1 + ENDED);
	let track = state.tracks.values().next().unwrap();
	assert_eq!(track.ended.len(), ENDED);
	assert_eq!((track.links.len(), track.arrived.len()), (1, ARRIVED));
	assert_eq!(
		track.complete,
		moves - ARRIVED as u64,
		"an older group is asked for again"
	);
}

/// Only so many live subscriptions of a track link, and one past that asks for every group itself.
#[kio::test]
async fn linked_subscriptions_are_bounded() {
	let subscriber = session(true);
	let ask = |id| {
		subscriber.hand_over(
			&by_way_of(&subscriber, Some(7 + id % 2)),
			id,
			0,
			&[lite::Range::OPEN],
			&video().consume(),
		)
	};
	for id in 0..LINKS as u64 {
		assert_eq!(ask(id).is_some(), id > 0);
	}
	let past = LINKS as u64;
	assert_eq!(ask(past), None);
	assert_eq!(subscriber.handovers.arrive(&group(past, 0)), [], "apart");
	subscriber.handovers.leave(0);
	assert!(ask(past + 1).is_some());
}

/// Moving many tracks at once forgets the replacement of none.
#[kio::test]
async fn every_track_remembers_its_own() {
	let subscriber = session(true);
	let tracks = 3000;
	for id in 0..2 * tracks {
		let serve = TrackServe {
			name: format!("video{}", id % tracks),
			..by_way_of(&subscriber, Some(7 + id / tracks))
		};
		subscriber.hand_over(&serve, id, 0, &[lite::Range::OPEN], &video().consume());
	}
	(0..tracks).for_each(|id| subscriber.handovers.leave(id));
	for id in 0..tracks {
		assert_eq!(subscriber.handovers.receiver(&group(id, 5)), Some(id + tracks));
	}
}

/// A stream still parked as its subscription ended moves to the one continuing it.
#[kio::test]
async fn a_parked_stream_goes_to_the_continuing_subscription() {
	let subscriber = session(true);
	for (id, node) in [(0, 7), (1, 8)] {
		subscriber.hand_over(
			&by_way_of(&subscriber, Some(node)),
			id,
			0,
			&[lite::Range::OPEN],
			&video().consume(),
		);
		let entry = TrackEntry::new(None, kio::Producer::new(Tail::proven()));
		subscriber.subscribes.lock().insert(id, entry);
	}
	let incoming = super::super::tests::accounting::Incoming::default();
	incoming.push(&super::super::tests::open_group_bytes(5, b'x'));
	let mut stream = UniServe::incoming(subscriber.clone(), incoming);
	let waiter = &kio::Waiter::noop();
	assert!(stream.poll_serve(waiter).is_pending());
	subscriber.remove_subscribe(0);
	assert!(stream.poll_serve(waiter).is_pending());

	let track = video();
	let accepted = Accepted {
		producer: track.clone(),
		recovery: None,
		framing: lite::Framing::new(track.info(), Version::Lite07),
	};
	let now = subscriber.runtime.now();
	(subscriber.subscribes.lock().get_mut(&1).unwrap()).accept(accepted, Version::Lite07, now);
	let _ = stream.poll_serve(waiter);
	assert_eq!(track.consume().peek_group(5).map(|group| group.frame_count()), Some(1));
}

/// A group of object records is never counted, so one capped may always have been cut.
#[kio::test]
async fn a_capped_group_of_object_records_may_be_cut() {
	for records in [false, true] {
		let subscriber = session(true);
		for (id, node) in [(0, 7), (1, 8)] {
			subscriber.hand_over(
				&by_way_of(&subscriber, Some(node)),
				id,
				0,
				&[lite::Range::OPEN],
				&video().consume(),
			);
			subscriber.handovers.answered(id);
			let track = video();
			let framing = lite::Framing {
				ietf: records.then_some(crate::ietf::Version::Draft18),
				..lite::Framing::new(track.info(), Version::Lite07)
			};
			let entry = TrackEntry::accepted(track, framing, kio::Producer::new(Tail::proven()));
			subscriber.subscribes.lock().insert(id, entry);
		}
		subscriber.cap_group(0, 5);
		assert_eq!(subscriber.may_cut(&group(0, 5)), records);
	}
}

/// A subscription opening on a group an open one resumed partway through takes the frames before
/// that from its copy, so it counts the stream bringing the rest. It asks for the group whole when
/// nothing can be lent.
#[kio::test]
async fn a_later_subscription_borrows_the_head_an_open_one_resumed_past() {
	const GROUP: u64 = 10;
	struct Case {
		offered: bool,
		held: u64,
		resumed: u64,
		start: u64,
		lent: Option<u64>,
	}
	let whole = Case {
		offered: true,
		held: 4,
		resumed: 4,
		start: GROUP,
		lent: Some(4),
	};
	let cases = [
		// The copy went on to receive more.
		Case {
			held: 6,
			lent: Some(6),
			..whole
		},
		Case {
			offered: false,
			lent: None,
			..whole
		},
		Case {
			held: 0,
			lent: None,
			..whole
		},
		Case {
			held: 3,
			lent: None,
			..whole
		},
		// Its stream brings the group whole.
		Case {
			resumed: 0,
			lent: None,
			..whole
		},
		Case {
			start: GROUP - 1,
			lent: None,
			..whole
		},
		whole,
	];
	for Case {
		offered,
		held,
		resumed,
		start,
		lent,
	} in cases
	{
		let subscriber = session(offered);
		let (open, next) = (video(), video());
		if held > 0 {
			let mut group = open.create_empty(group::Info { start: GROUP }).unwrap();
			for _ in 0..held {
				let at = crate::Timestamp::from_millis(GROUP).unwrap();
				group
					.write_frame(crate::frame::Frame::new(at, bytes::Bytes::from_static(b"x")))
					.unwrap();
			}
			group.finish().unwrap();
		}
		let ranges = [lite::Range::span(Some(GROUP), resumed, None, None)];
		subscriber.hand_over(&by_way_of(&subscriber, Some(7)), 0, GROUP, &ranges, &open.consume());

		let case = format!("offered {offered}, held {held}, resumed {resumed}, start {start}");
		let serve = by_way_of(&subscriber, Some(8));
		let asked = Subscription::default().with_ranges([track::Range::groups(start..)]);
		let borrowed = serve.borrow_head(asked.clone(), &next.consume());
		assert_eq!(
			borrowed.resume,
			lent.map(|frames| Position::new(GROUP, frames)),
			"{case}"
		);
		assert_eq!(next.consume().head_frames(GROUP), lent, "{case}");

		// An edit of the open one resumes where it did for as long as its copy holds the head.
		let kept = (offered && resumed > 0 && held >= resumed).then_some(Position::new(GROUP, resumed));
		assert_eq!(serve.keep_resumed(0, asked).resume, kept, "{case}");
		subscriber.handovers.leave(0);
		assert_eq!(
			serve.borrow_head(Subscription::default(), &next.consume()).resume,
			None,
			"{case}"
		);
	}
}
