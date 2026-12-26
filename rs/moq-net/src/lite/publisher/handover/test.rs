//! Subscriptions of one track continuing one another, each reading its own route's copy.

use super::super::serve_group_test::lite_run;
use super::*;
use crate::Timestamp;
use crate::frame::Frame;
use crate::lite::test_transport::*;

type SubscribeWriter = Writer<crate::transport::boxed::SendStream, Version>;

/// The SUBSCRIBE of subscription `id` by way of `node`, continuing `continues`.
fn subscribe(id: u64, node: u64, continues: Option<lite::Continues>) -> lite::Subscribe<'static> {
	lite::Subscribe {
		id,
		broadcast: crate::Path::from_static("room"),
		identity: Some("live".parse().unwrap()),
		node: Some(crate::route::NodeName::new(crate::NodeId::new(node).unwrap())),
		track: "test".into(),
		priority: 0,
		max_delay: None,
		ranges: vec![lite::Range::OPEN],
		order: crate::track::Order::Ascending,
		meta: false,
		continues,
	}
}

/// One subscription being served from its route's copy of the track.
struct Served {
	copy: track::Producer,
	run: TrackRun,
	writer: SubscribeWriter,
}

impl Served {
	fn settle(&mut self) {
		while self.run.poll_step(&mut self.writer, &kio::Waiter::noop()).is_ready() {}
	}
}

/// Every subscription one peer made over a session.
#[derive(Default)]
struct Peer {
	handovers: Handovers,
	log: Log,
	compression: crate::track::Compression,
}

impl Peer {
	/// Serve `msg` from a copy of its own.
	fn serve(&self, msg: &lite::Subscribe<'static>) -> Served {
		self.handovers.join(msg);
		let info = track::Info::timed().with_compression(self.compression);
		let copy = track::Producer::new(Default::default(), "test", info);
		let subscriber = copy.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
		let (mut run, writer, _) = lite_run(Version::Lite07, SinkSession::new(self.log.clone()), subscriber);
		run.handover = self.handovers.get(msg.id);
		if let Some(handover) = &run.handover {
			handover.describe(run.track.info());
		}
		Served { copy, run, writer }
	}

	/// The subscription a route leaves, and the one continuing it from group `from`.
	fn pair(&self, from: u64) -> (Served, Served) {
		let earlier = self.serve(&subscribe(0, 7, None));
		let later = self.serve(&subscribe(1, 8, Some(lite::Continues { id: 0, from })));
		(earlier, later)
	}

	/// Each Group Stream's bytes, and whether it FINed or was reset.
	fn streams(&self) -> BTreeMap<usize, (Vec<u8>, Option<Sent>)> {
		let mut streams = BTreeMap::<_, (Vec<u8>, Option<Sent>)>::new();
		for (id, sent) in self.log.trail() {
			let stream = streams.entry(id).or_default();
			match sent {
				Sent::Write(bytes) => stream.0.extend(bytes),
				end => stream.1 = Some(end),
			}
		}
		streams
	}

	/// How often `payload` crossed, over every Group Stream.
	fn crossed(&self, payload: &[u8]) -> usize {
		(self.streams().values())
			.map(|(bytes, _)| bytes.windows(payload.len()).filter(|at| *at == payload).count())
			.sum()
	}

	/// Whether every Group Stream ended whole, with a GROUP_END then a FIN.
	fn whole(&self) -> bool {
		(self.streams().values()).all(|(bytes, end)| bytes[bytes.len() - 2] == 0 && *end == Some(Sent::Finish))
	}
}

fn frame(millis: u64, payload: &'static [u8]) -> Frame {
	Frame::new(Timestamp::from_millis(millis).unwrap(), payload)
}

/// Open group `key` on `copy`, holding `frames`.
fn open(copy: &track::Producer, key: u64, frames: &[&'static [u8]]) -> group::Producer {
	let mut group = copy.create_empty(group::Info { start: key }).unwrap();
	for frame in (key..).zip(frames).map(|(at, payload)| self::frame(at, payload)) {
		group.write_frame(frame).unwrap();
	}
	group
}

/// A group both subscriptions want crosses once, on whichever opened a stream for it first.
#[kio::test]
async fn a_counted_group_crosses_once() {
	let peer = Peer::default();
	let (mut earlier, mut later) = peer.pair(0);
	open(&earlier.copy, 0, &[b"first"]).finish_at(9).unwrap();
	earlier.settle();
	open(&later.copy, 0, &[b"first"]).finish_at(9).unwrap();
	open(&later.copy, 10, &[b"second"]).finish_at(19).unwrap();
	later.settle();
	open(&earlier.copy, 10, &[b"second"]).finish_at(19).unwrap();
	earlier.settle();
	assert_eq!((peer.crossed(b"first"), peer.crossed(b"second")), (1, 1));
	assert!(peer.whole());
}

/// Whatever isn't counted crosses again: a group below the first one counted, and any group of a
/// subscription that continues nothing, or something else.
#[kio::test]
async fn an_uncounted_group_crosses_again() {
	let other = lite::Subscribe {
		track: "other".into(),
		..subscribe(1, 8, Some(lite::Continues { id: 0, from: 0 }))
	};
	let nodeless = lite::Subscribe {
		node: None,
		..subscribe(1, 8, Some(lite::Continues { id: 0, from: 0 }))
	};
	let meta = lite::Subscribe {
		meta: true,
		..subscribe(1, 8, Some(lite::Continues { id: 0, from: 0 }))
	};
	for msg in [
		subscribe(1, 8, Some(lite::Continues { id: 0, from: 1 })),
		subscribe(1, 8, None),
		subscribe(1, 8, Some(lite::Continues { id: 5, from: 0 })),
		other,
		nodeless,
		meta,
	] {
		let peer = Peer::default();
		let mut earlier = peer.serve(&subscribe(0, 7, None));
		let mut later = peer.serve(&msg);
		for served in [&mut earlier, &mut later] {
			open(&served.copy, 0, &[b"first"]).finish_at(9).unwrap();
			served.settle();
		}
		assert_eq!(peer.crossed(b"first"), 2, "{msg:?}");
	}
}

/// A stream whose copy stops short, as the route it comes from left, carries on from the later
/// subscription's: at the frame it stopped before, or partway through one.
#[kio::test]
async fn a_stopped_copy_is_carried_on_from_the_later_one() {
	for dies in [false, true] {
		for partial in [false, true] {
			let peer = Peer::default();
			let (mut earlier, mut later) = peer.pair(0);
			let group = open(&earlier.copy, 0, &[b"one"]);
			let mut group = Some(group);
			let mut writing = partial.then(|| {
				let info = crate::frame::Info {
					size: 6,
					timestamp: Timestamp::from_millis(1).unwrap(),
				};
				let mut frame = group.take().unwrap().create_frame(info).unwrap();
				frame.write(b"two".as_slice()).unwrap();
				frame
			});
			earlier.settle();
			let mut continued = open(&later.copy, 0, &[b"one"]);
			later.settle();
			if dies {
				(group, writing) = (None, None);
			}
			earlier.settle();
			continued.write_frame(frame(1, b"twotwo")).unwrap();
			continued.write_frame(frame(2, b"three")).unwrap();
			continued.finish_at(9).unwrap();
			later.settle();
			earlier.settle();
			let case = format!("dies {dies}, partial {partial}");
			assert_eq!(peer.streams().len(), 1, "{case}");
			for payload in [b"one".as_slice(), b"twotwo", b"three"] {
				assert_eq!(peer.crossed(payload), 1, "{case}: {payload:?}");
			}
			assert!(peer.whole(), "{case}");
			drop((group, writing));
		}
	}
}

/// A stream of a compressed track carries on as stored, from either copy.
#[kio::test]
async fn a_stopped_compressed_copy_is_carried_on() {
	let peer = Peer {
		compression: crate::track::Compression::Deflate,
		..Default::default()
	};
	let (mut earlier, mut later) = peer.pair(0);
	let _stalled = open(&earlier.copy, 0, &[b"first"]);
	earlier.settle();
	let mut continued = open(&later.copy, 0, &[b"first"]);
	later.settle();
	earlier.settle();
	continued.write_frame(frame(1, b"second")).unwrap();
	continued.finish_at(9).unwrap();
	later.settle();
	earlier.settle();
	assert_eq!(peer.streams().len(), 1);
	assert!(peer.whole());
}

/// A counted stream that fails leaves the group to the subscription counting it.
#[kio::test]
async fn a_failed_stream_is_sent_again() {
	let peer = Peer::default();
	let (mut earlier, mut later) = peer.pair(0);
	let _open = open(&earlier.copy, 0, &[b"first"]);
	earlier.settle();
	open(&later.copy, 0, &[b"first", b"second"]).finish_at(9).unwrap();
	later.settle();
	assert_eq!(peer.crossed(b"second"), 0, "left to the stream already open");
	// The whole subscription goes, as with a session's grant.
	drop(earlier);
	later.settle();
	assert_eq!((peer.crossed(b"first"), peer.crossed(b"second")), (2, 1));
	assert!(matches!(
		peer.streams()[&0].1,
		Some(Sent::Reset(_) | Sent::ResetAt { .. })
	));
}

/// A subscription that ends keeps the streams another counts open until each group ends, and
/// resets them once no other does.
#[kio::test]
async fn an_ended_subscription_finishes_what_another_counts() {
	for counted in [true, false] {
		let peer = Peer::default();
		let (mut earlier, later) = peer.pair(0);
		let mut group = open(&earlier.copy, 0, &[b"first"]);
		earlier.settle();
		let (mut children, _track) = earlier.run.into_counted().expect("the later one counts the group");
		assert!(children.poll(&kio::Waiter::noop()).is_pending());
		if !counted {
			later.run.handover.as_ref().unwrap().end();
			assert!(children.poll(&kio::Waiter::noop()).is_ready());
			assert_eq!(peer.log.resets().len(), 1, "nothing counts it any more");
			continue;
		}
		group.write_frame(frame(1, b"second")).unwrap();
		group.finish_at(9).unwrap();
		assert!(children.poll(&kio::Waiter::noop()).is_ready());
		assert_eq!((peer.crossed(b"first"), peer.crossed(b"second")), (1, 1));
		assert!(peer.whole());
	}
}

/// A subscription nothing continues ends with its streams.
#[kio::test]
async fn an_uncounted_subscription_ends_at_once() {
	let peer = Peer::default();
	let mut only = peer.serve(&subscribe(0, 7, None));
	let _group = open(&only.copy, 0, &[b"first"]);
	only.settle();
	assert!(only.run.into_counted().is_none());
	assert_eq!(peer.log.resets().len(), 1);
}

/// An `End` partway through a group cuts its stream there, unless another subscription counts it.
#[kio::test]
async fn an_end_never_cuts_a_counted_group() {
	for counted in [true, false] {
		let peer = Peer::default();
		let mut earlier = peer.serve(&subscribe(0, 7, None));
		let bounds = Bounds::new(&[lite::Range::span(Some(0), 0, Some(0), Some(0))], None);
		let TrackRun {
			ctx,
			track,
			steer_tx,
			steerings,
			handover,
			..
		} = earlier.run;
		earlier.run = TrackRun::new(ctx, track, bounds, 0, (steer_tx, steerings));
		earlier.run.handover = handover;
		let _later = counted.then(|| peer.serve(&subscribe(1, 8, Some(lite::Continues { id: 0, from: 0 }))));
		open(&earlier.copy, 0, &[b"first", b"second"]).finish_at(9).unwrap();
		earlier.settle();
		assert_eq!(peer.crossed(b"first"), 1, "counted {counted}");
		assert_eq!(peer.crossed(b"second"), usize::from(counted), "counted {counted}");
	}
}

/// A stream stopped at its End once the subscription counting on it ended is reset: a subscriber
/// yet to learn of that would take a FIN for the whole group.
#[kio::test]
async fn an_end_after_the_counting_subscription_resets() {
	// Which subscription stops at its End, and the first group the later one counts.
	for (stopped, from, counted) in [(0, 0, true), (0, 1, false), (1, 0, true), (1, 1, true)] {
		let peer = Peer::default();
		let (earlier, later) = peer.pair(from);
		let mut served = if stopped == 0 { earlier } else { later };
		let bounds = Bounds::new(&[lite::Range::span(Some(0), 0, Some(0), Some(0))], None);
		let run = served.run;
		served.run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
		served.run.handover = run.handover;
		peer.handovers.leave(1 - stopped);
		open(&served.copy, 0, &[b"first", b"second"]).finish_at(9).unwrap();
		served.settle();
		let case = format!("{stopped} stops, the later counts from {from}");
		assert_eq!(peer.crossed(b"second"), 0, "{case}");
		let finished = peer.streams()[&0].1 == Some(Sent::Finish);
		assert_eq!(finished, !counted, "{case}");
	}
}

/// A peer chaining subscriptions without end links only so many at once.
#[kio::test]
async fn linked_subscriptions_are_bounded() {
	let handovers = Handovers::default();
	for id in 0..3 * MEMBERS as u64 {
		let continues = id.checked_sub(1).map(|id| lite::Continues { id, from: 0 });
		handovers.join(&subscribe(id, 7 + id % 2, continues));
		let family = handovers.get(id).unwrap().family;
		assert_eq!(family.state.read().members.len(), id as usize % MEMBERS + 1);
	}
}

/// What the publisher remembers sending stays bounded, however long the subscriptions last.
#[kio::test]
async fn sent_groups_are_forgotten() {
	let peer = Peer::default();
	let mut only = peer.serve(&subscribe(0, 7, None));
	for key in 0..2 * SENT as u64 {
		open(&only.copy, key, &[b"frame"]).finish_at(key + 1).unwrap();
		only.settle();
	}
	let family = &only.run.handover.as_ref().unwrap().family;
	assert_eq!(family.state.read().streams.len(), SENT);
	assert_eq!(peer.crossed(b"frame"), 2 * SENT);
}
