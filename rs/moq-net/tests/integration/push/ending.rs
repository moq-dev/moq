use std::{
	sync::{Arc, Mutex},
	time::Duration,
};

use bytes::Buf as _;
use kio::clock::{now, sim};
use kixel_net::{
	link::{self, Accept, Attach, Service},
	transport::{memory, poll},
};
use moq_net::link::push::{Subscriber, Switch};
use proptest::prelude::*;

use super::support::*;
use crate::support::mock::{MockSession, create_mock_session_pair};

/// The Publish Stream's type, as [`MockSession`] files those that are not of the MoQ service.
const PUBLISH: u8 = 0x32 | 0x80;

/// What a publisher says after its PUBLISH.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Report {
	End(u64),
	Drop(u64),
}

/// The reports in `bytes`, all of them whole.
fn reports(mut bytes: &[u8]) -> Vec<Report> {
	let varint = |bytes: &mut &[u8]| match bytes.get_u8() {
		one if one < 0x80 => u64::from(one),
		two if two < 0xc0 => u64::from(two & 0x3f) << 8 | u64::from(bytes.get_u8()),
		_ => panic!("a number larger than any here"),
	};
	let mut reports = Vec::new();
	while !bytes.is_empty() {
		let (typ, size) = (varint(&mut bytes), varint(&mut bytes));
		assert!(size == 1 || size == 2, "one number");
		let number = varint(&mut bytes);
		reports.push(match typ {
			0 => Report::End(number),
			1 => Report::Drop(number),
			_ => panic!("a report of type {typ}"),
		});
	}
	reports
}

/// What `session` reported on the one Publish Stream it opened.
fn reported(session: &MockSession) -> Vec<Report> {
	let [sent] = &session.bidi_writes(PUBLISH)[..] else {
		panic!("one PUBLISH")
	};
	// Its PUBLISH is short enough for a length of one byte.
	reports(&sent[1 + usize::from(sent[0])..])
}

/// A connection whose resets keep what the peer has yet to read, unless they are `plain`.
fn pair(plain: bool) -> (MockSession, MockSession) {
	pair_over(transport(), plain)
}

fn pair_over(mut config: memory::Config, plain: bool) -> (MockSession, MockSession) {
	config.protocol = Some(kixel_net::ALPN.to_owned());
	let (near, far) = create_mock_session_pair(config);
	if plain {
		near.plain_resets();
		far.plain_resets();
	}
	near.record_bidi_writes();
	(near, far)
}

/// The whole groups left, passing over any cut short.
async fn whole(track: &mut Subscriber) -> Vec<u64> {
	let mut whole = Vec::new();
	while let Some(mut group) = track.recv_group().await.unwrap() {
		loop {
			match group.read_frame().await {
				Ok(Some(_)) => {}
				Ok(None) => break whole.push(group.start),
				Err(_) => break,
			}
		}
	}
	whole
}

/// Run `test` with a link from a publisher to its listener, over each kind of transport.
fn each<F: Future<Output = ()>>(limit: usize, test: impl Fn(Linked) -> F + Copy + 'static) {
	for plain in [false, true] {
		run(async move {
			let (producer, collector) = (end(), end());
			let (near, far) = pair(plain);
			let dialer = Side::client(&producer).limits(|limits| limits.groups = limit);
			let ends = connect_pair((near.clone(), far), dialer, Side::serving(&collector)).await;
			let listener = listen(&collector, "", "collector");
			settle().await;
			let source = track("t");
			let push = publish(&producer, offer("x", "t", "agent"), &source).await;
			let taken = listener.accept().await.accept(all());
			settle().await;
			test(Linked {
				plain,
				near,
				source,
				push,
				taken,
				peer: ends.1.link.clone(),
			})
			.await;
			// A test holds only what it names.
			drop(ends);
		});
	}
}

struct Linked {
	plain: bool,
	/// The publisher's end of the connection.
	near: MockSession,
	source: moq_net::track::Producer,
	push: moq_net::link::push::Publish,
	taken: Subscriber,
	/// The listener's end of the link.
	peer: link::Link<MockSession>,
}

/// A track ends as soon as word that it did crosses each hop, however many there are.
#[test]
fn an_end_waits_for_nothing_else() {
	for plain in [false, true] {
		run(async move {
			let switches = [end(), relay(1), relay(2), relay(3), end()];
			let [producer, a, b, c, collector] = &switches;
			let _links = [
				connect_pair(pair(plain), Side::client(producer), Side::serving(a)).await,
				connect_pair(pair(plain), Side::mesh(a), Side::mesh(b)).await,
				connect_pair(pair(plain), Side::mesh(b), Side::mesh(c)).await,
				connect_pair(pair(plain), Side::client(collector), Side::serving(c)).await,
			];
			let listener = listen(collector, "", "collector");
			settle().await;
			let source = track("t");
			let push = publish(producer, offer("x", "t", "agent"), &source).await;
			let mut taken = listener.accept().await.accept(all());
			append(&source, 0, "a");
			assert_eq!(next(&mut taken).await, Some(group(0, "a")));
			settle().await;

			let from = now();
			let _done = source.finish().unwrap();
			assert_eq!(next(&mut taken).await, None);
			assert_eq!(now().duration_since(from), HOP * 4);
			push.closed().await.unwrap();
			assert_eq!(now().duration_since(from), HOP * 8);
		});
	}
}

/// A group reset once its header is out needs no word of it, unless the reset may lose the header.
#[test]
fn a_reset_is_reported_where_it_may_lose_the_header() {
	// Whether the header is read by the time of the reset, or still on its way.
	for wait in [HOP * 4, HOP / 2] {
		each(1024, move |mut it| async move {
			let cut = open(&it.source, 1, "cut");
			kio::clock::sleep(wait).await;
			drop(cut);
			append(&it.source, 10, "whole");
			let _done = it.source.finish().unwrap();
			assert_eq!(whole(&mut it.taken).await, [10]);
			it.push.closed().await.unwrap();
			let expected: &[_] = match it.plain {
				false => &[Report::End(2)],
				true => &[Report::Drop(1), Report::End(2)],
			};
			assert_eq!(reported(&it.near), expected);
		});
	}
}

/// A group reset before its header went out is reported on every transport.
#[test]
fn a_reset_ahead_of_the_header_is_reported() {
	each(1, |mut it| async move {
		let first = open(&it.source, 1, "first");
		settle().await;
		// The link has room for one, which the listener wants more, so this gets a stream and
		// loses it at once.
		append(&it.source, 10, "shed");
		settle().await;
		first.finish().unwrap();
		let _done = it.source.finish().unwrap();
		assert_eq!(whole(&mut it.taken).await, [1]);
		it.push.closed().await.unwrap();
		assert_eq!(reported(&it.near), [Report::Drop(10), Report::End(2)]);
	});
}

/// A stream the peer gave up before it read the header is reported on every transport.
#[test]
fn a_stream_stopped_ahead_of_the_header_is_reported() {
	each(1024, |mut it| async move {
		it.near.hold_unis();
		let _open = open(&it.source, 1, "stopped");
		settle().await;
		it.near.drop_unis();
		settle().await;
		append(&it.source, 10, "whole");
		let _done = it.source.finish().unwrap();
		assert_eq!(whole(&mut it.taken).await, [10]);
		it.push.closed().await.unwrap();
		assert_eq!(reported(&it.near), [Report::Drop(1), Report::End(2)]);
	});
}

/// A group both read and reported counts once, so the track does not end ahead of one whose stream
/// is acknowledged but not read yet.
#[test]
fn a_reported_group_counts_once() {
	each(1024, |mut it| async move {
		let cut = open(&it.source, 1, "cut");
		settle().await;
		drop(cut);
		settle().await;
		it.near.hold_unis();
		append(&it.source, 10, "late");
		let _done = it.source.finish().unwrap();
		settle().await;
		assert!(matches!(reported(&it.near).last(), Some(Report::End(2))));
		let end = sim::spawn(async move { whole(&mut it.taken).await });
		settle().await;
		assert!(!end.is_finished(), "a group is still missing");
		it.near.release_unis();
		assert_eq!(end.await.unwrap(), [10]);
		it.push.closed().await.unwrap();
	});
}

/// A publisher that reports groups it never sent ends its own track early, and no other.
#[test]
fn a_wrong_count_harms_one_track() {
	each(1024, |mut it| async move {
		it.near.interject(PUBLISH, &[1, 1, 9]);
		append(&it.source, 1, "a");
		let _done = it.source.finish().unwrap();
		let _ = whole(&mut it.taken).await;
		it.push.closed().await.unwrap();
		assert!(it.peer.poll_closed(&kio::Waiter::noop()).is_pending());
	});
}

/// Nothing but a FIN may follow the count.
#[test]
fn a_report_after_the_count_closes_the_link() {
	each(1024, |mut it| async move {
		it.near.interject(PUBLISH, &[0, 1, 0]);
		let _done = it.source.finish().unwrap();
		assert!(it.taken.recv_group().await.is_err());
		assert!(it.push.closed().await.is_err());
		let closed = it.peer.closed().await;
		assert!(
			matches!(closed, link::Error::Closed { code, .. } if code == link::CloseCode::PROTOCOL_VIOLATION),
			"{closed}"
		);
	});
}

/// A publisher that counts groups it never sends holds its own push open, as one that never ends
/// it does, and either end may still cut it.
#[test]
fn a_count_never_reached_can_be_cut() {
	for publisher in [true, false] {
		run(async move {
			let (producer, collector) = (end(), end());
			// The peer runs no driver for the service, and pushes by hand.
			let config = link::Config::new()
				.with_grant(kixel_net::auth::Grant::all())
				.with_service(Service::MoqPush, Attach::new(producer.node().clone()));
			let (near, far) = memory::pair(transport());
			let (link, driver) = link::connect(near, config, now()).unwrap();
			sim::spawn(async move { drop(driver.run().await) });
			let (peer, driver) = (Accept::new(far).request().await.unwrap())
				.ok(Side::serving(&collector).config(), now())
				.unwrap();
			let _served = Side::serving(&collector).run(peer, driver);
			let listener = listen(&collector, "", "collector");
			settle().await;

			let service = link.service(Service::MoqPush).unwrap();
			let (mut send, mut recv) = service.open_bi(0x32).unwrap().open().await.unwrap();
			// PUBLISH of "t" at "a/b" by "me", and at once PUBLISH_END after 5 streams.
			let said = b"\x13\x03a/b\x01t\x02me\x00\x05\x00\x00\x00\x80\x00\x00\x09\x00\x00\x01\x05";
			let sent = kio::wait(|waiter| poll::SendStream::poll_write(&mut send, waiter, said)).await;
			assert_eq!(sent.unwrap(), said.len());
			poll::SendStream::finish(&mut send).unwrap();
			let mut taken = listener.accept().await.accept(all());
			settle().await;
			assert!(taken.poll_recv_group(&kio::Waiter::noop()).is_pending());
			match publisher {
				true => {
					poll::RecvStream::stop(&mut recv, 0);
					assert!(taken.recv_group().await.is_err());
				}
				false => {
					drop(taken);
					let reset = kio::wait(|waiter| poll::RecvStream::poll_reset(&mut recv, waiter)).await;
					assert!(matches!(reset, memory::Error::Reset(_)), "{reset}");
				}
			}
		});
	}
}

/// A peer that stops every group but reads no word of it is sent no more past a bound, and all of
/// them once it reads again.
#[test]
fn an_unread_publish_stream_holds_groups_back() {
	const GROUPS: u64 = 3000;
	run(async {
		let producer = end();
		let mut config = transport();
		// One message on its way at once.
		config.stream_buffer = 0;
		let (near, far) = pair_over(config, true);
		let (switch, timers) = Switch::new(None, now());
		let config = link::Config::new()
			.with_grant(kixel_net::auth::Grant::all())
			.with_service(Service::MoqPush, Attach::new(producer.node().clone()));
		let (link, driver) = link::connect(near, config, now()).unwrap();
		sim::spawn(async move { drop(driver.run().await) });
		let (port, driver) = producer
			.attach(&link, kixel_net::stream::Role::Client, Default::default(), now())
			.unwrap();
		sim::spawn(driver.run());
		sim::spawn(timers.run());

		// The peer runs no driver for the service, and answers by hand.
		let config = link::Config::new()
			.with_grant(kixel_net::auth::Grant::all())
			.with_service(Service::MoqPush, Attach::new(switch.node().clone()));
		let (peer, driver) = (Accept::new(far).request().await.unwrap()).ok(config, now()).unwrap();
		sim::spawn(async move { drop(driver.run().await) });
		let service = peer.service(Service::MoqPush).unwrap();
		let source = track("t");
		let push = port.publish(offer("x", "t", "agent"), &source).unwrap();
		let (_, (mut send, mut recv)) = service.accept_bi().await.unwrap();
		// PUBLISH_OK: priority 0, ascending, no max delay.
		let answer = [0, 3, 0x80, 1, 0];
		let sent = kio::wait(|waiter| poll::SendStream::poll_write(&mut send, waiter, &answer)).await;
		assert_eq!(sent.unwrap(), answer.len());
		push.accepted().await.unwrap();

		let opened = Arc::new(Mutex::new(0));
		sim::spawn({
			let opened = opened.clone();
			async move {
				while let Ok((_, mut stream)) = service.accept_uni().await {
					*opened.lock().unwrap() += 1;
					poll::RecvStream::stop(&mut stream, 0);
				}
			}
		});
		// None of them ends before it is stopped.
		let mut groups = Vec::new();
		for at in 0..GROUPS {
			groups.push(open(&source, at, "x"));
			// Few enough at once that the link sheds none, which the peer would never see.
			if at % 100 == 0 {
				kio::clock::sleep(HOP * 4).await;
			}
		}
		let _done = source.finish().unwrap();
		settle().await;
		let held = *opened.lock().unwrap();
		assert!((1024..1500).contains(&held), "{held} groups were sent");

		let mut read = Vec::new();
		loop {
			let chunk = kio::wait(|waiter| poll::RecvStream::poll_read_chunk(&mut recv, waiter, usize::MAX)).await;
			let Some(chunk) = chunk.unwrap() else { break };
			read.extend_from_slice(&chunk);
		}
		let reports = reports(&read[1 + usize::from(read[0])..]);
		let (last, drops) = reports.split_last().unwrap();
		assert_eq!(*last, Report::End(GROUPS));
		assert_eq!(drops.len() as u64, GROUPS);
	});
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 1 } else { 48 }))]

	/// Whatever becomes of its groups and whenever, a track ends soon after the last of them, having
	/// lost none that finished, through a relay between two kinds of transport.
	#[test]
	fn a_track_ends_once_its_groups_do(
		plain in any::<[bool; 2]>(),
		groups in proptest::collection::vec((0..15u64, 0..60u64, any::<bool>()), 0..24),
	) {
		run(async move {
			let (producer, a, collector) = (end(), relay(1), end());
			let _first = connect_pair(pair(plain[0]), Side::client(&producer), Side::serving(&a)).await;
			let second = connect_pair(pair(plain[1]), Side::client(&collector), Side::serving(&a)).await;
			let listener = listen(&collector, "", "collector");
			settle().await;
			let source = track("t");
			let push = publish(&producer, offer("x", "t", "agent"), &source).await;
			let mut taken = listener.accept().await.accept(all());
			let read = sim::spawn(async move { (whole(&mut taken).await, now()) });
			let mut expected = Vec::new();
			let mut last = now();
			for (at, (gap, life, finish)) in groups.into_iter().enumerate() {
				let at = at as u64 + 1;
				kio::clock::sleep(Duration::from_millis(gap)).await;
				let group = open(&source, at, "x");
				if finish {
					expected.push(at);
				}
				let life = Duration::from_millis(life);
				last = last.max(now().checked_add(life).unwrap());
				sim::spawn(async move {
					kio::clock::sleep(life).await;
					match finish {
						true => _ = group.finish().unwrap(),
						false => drop(group),
					}
				});
			}
			let _done = source.finish().unwrap();
			let last = last.max(now());
			let (whole, ended) = read.await.unwrap();
			assert_eq!(whole, expected);
			// Each hop hears of a group's end, and then that the track ended.
			assert!(ended.duration_since(last) <= HOP * 6, "{:?}", ended.duration_since(last));
			push.closed().await.unwrap();
			assert!(second.0.link.poll_closed(&kio::Waiter::noop()).is_pending());
		});
	}
}
