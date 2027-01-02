//! What unified streaming `SUBSCRIBE` sessions do for each other, over one hop and over several.
#![cfg(not(miri))]

mod net;

use lite08_cases::{Change, Cut, Did, Do, End, Finish, In, Mode, Msg, Note, Op, Order, Piece, Reply, Start, State, Track};
use net::*;

/// Builds a `SUBSCRIBE_OK` wire message with `scale = 1000`, `priority = 128`, `max_age = None`.
fn sub_ok(start: Option<u64>, end: Option<u64>, track_end: Option<u64>, largest: Option<u64>) -> Vec<u8> {
	let opt = |v: Option<u64>| match v {
		None => 0u8,
		Some(k) => (k + 1) as u8,
	};
	vec![0, 11, 128, 0, 131, 232, 0, 0, 0, opt(start), opt(end), opt(track_end), opt(largest)]
}

/// Builds a `SUBSCRIBE_DROP` wire message (`permanent = true` -> 0, `false` -> 1).
fn sub_drop(start: u8, end: u8, permanent: bool) -> Vec<u8> {
	vec![2, 3, start, end, if permanent { 0 } else { 1 }]
}

/// Builds a complete single-frame uni `GROUP` stream on a `kixel-00` mesh link (`0x20`).
fn mesh_group_one_frame(sub_id: u8, key: u8, prev: Option<u8>, payload_byte: u8) -> Vec<u8> {
	let mut body = vec![sub_id, key];
	match prev {
		None => body.push(1), // Prev::First
		Some(before) => {
			body.push(2); // Prev::Group
			body.push(before);
		}
	}
	body.push(0); // first = 0
	body.push(0); // has_ext = false
	let mut out = vec![0x20, body.len() as u8];
	out.extend(body);
	out.extend([3, payload_byte, 0]); // len=1 (1+2=3), byte, GROUP_END (0)
	out
}

fn count(notes: &[Note], is_it: impl Fn(&Note) -> bool) -> usize {
	notes.iter().filter(|it| is_it(it)).count()
}

fn listen(source: u64) -> Do {
	Do::Listen { source, path: "cam".into(), track: "video".into(), max_delay: None }
}

/// A frame with all that one can have. Its bytes don't inflate, so whoever tried would fail.
fn dressed(key: u64, index: u64) -> Piece {
	Piece { inflated: Some(1000 + index as u32), ext: Some(vec![key as u8, index as u8, 0xee]), ..piece(key, index, 90) }
}

/// A client asks for all that it wants with its first packets, before it knows what it may do. It gets that with the first
/// packets of the server.
#[test]
fn one_round_trip() {
	let mut net = Net::publisher(plain());
	net.whole(1, 2);
	net.group(2);
	net.frames(2, 1);
	let tap = net.client(0);
	net.tap(tap, Do::Watch { remove: vec![], add: vec!["".into()] });
	net.ask(tap, subscribe(7));
	net.ask(tap, pull(8, Start::Key(1), End::BeforeKey(2)));
	let link = net.link_of(tap);
	net.flight(link, 0);
	net.assert_open();
	// Nothing goes out until the credential is decided, whatever came.
	assert!(!net.notes(tap).iter().any(|it| matches!(it, Note::Opened { .. } | Note::Open { .. })));
	net.allow(tap, true);
	net.flight(link, 1);
	net.assert_open();
	assert_eq!(net.live(tap, 7)[&2].next, 1);
	// Group 1 arrived on its uni GROUP stream; run remaining control FIN after ack.
	assert_eq!(net.live(tap, 8)[&1].next, 2);
	net.run();
	assert_eq!(net.pulled(tap, 8), Some(vec![1]), "{:#?}", net.log);
	assert!(net.notes(tap).iter().any(|it| matches!(it, Note::Granted { verdict: Some(_), .. })));
	assert!(net.notes(tap).iter().any(|it| matches!(it, Note::Heard(_))));
	net.finish_group(2);
	net.op(0, Op::Finish);
	net.run();
	assert!(net.notes(tap).iter().any(|it| matches!(it, Note::Finish { source: 7, is_track_end: true, last_key: Some(2), .. })));
	net.close();
}

/// Groups go through three hops of the mesh as they are, with each frame's ext and compressed bytes, and say where they went.
#[test]
fn three_hops_keep_groups() {
	let track = Track { max_age: Some(1 << 40), deflate: true, ext: Some(vec![9, 8, 7]) };
	let mut net = chain(track, 3);
	let tap = net.relay_tap((3, 4), 50);
	net.run();
	net.group(1);
	net.frame(1, dressed(1, 0));
	let stream = net.ask(tap, subscribe(7));
	net.run();
	assert_eq!(net.path(tap, stream), Some(&[1, 2, 3, 4, 50][..]));
	let facts = net.notes(tap).iter().find_map(|it| match it {
		Note::Opened { facts, .. } => Some((facts.deflate, facts.ext.clone())),
		_ => None,
	});
	assert_eq!(facts, Some((true, Some(vec![9, 8, 7]))));
	for index in 1..5 {
		net.frame(1, dressed(1, index));
	}
	net.finish_group(1);
	net.run();
	assert_eq!(net.live(tap, 7)[&1], Seen { first: 0, next: 5, end: Some(Finish::Whole { end_ts: None }) });
	// The same for a bounded historical SUBSCRIBE.
	let past = net.ask(tap, pull(8, Start::Key(1), End::BeforeKey(2)));
	net.run();
	assert_eq!(net.pulled(tap, 8), Some(vec![1]));
	assert_eq!(net.path(tap, past).map(|it| it.last().copied()), Some(Some(50)));
	net.assert_open();
	net.close();
}

/// So do datagrams, with an ext of the track and one of their own.
#[test]
fn three_hops_keep_datagrams() {
	let mut net = chain(Track { ext: Some(vec![5, 5]), ..plain() }, 3);
	let tap = net.relay_tap((3, 4), 50);
	net.run();
	let stream = net.ask(tap, listen(7));
	net.run();
	let sent: Vec<_> = (0..4)
		.map(|at| Piece { ext: (at % 2 == 0).then(|| vec![at as u8; 3]), ..piece(1, at, if at == 3 { 0 } else { 20 }) })
		.collect();
	for it in &sent {
		net.op(0, Op::Datagram(it.clone()));
		net.run();
	}
	let got: Vec<_> = net
		.notes(tap)
		.iter()
		.filter_map(|it| match it {
			Note::Datagram { source: 7, piece } => Some(piece.clone()),
			_ => None,
		})
		.collect();
	assert_eq!(got, sent);
	assert!(net.notes(tap).iter().any(|it| matches!(it, Note::DatagramsOpened { source: 7, ext: Some(ext) } if *ext == [5, 5])));
	assert_eq!(net.path(tap, stream), Some(&[1, 2, 3, 4, 50][..]));
	net.assert_open();
	net.close();
}

/// Without an ext, a hop adds no more than the path and what frames a message.
#[test]
fn a_hop_adds_nothing_to_frames() {
	let sizes: Vec<_> = [0, 1, 2]
		.map(|relays| {
			let mut net = chain(plain(), relays);
			let tap = viewer(&mut net, relays);
			net.ask(tap, subscribe(7));
			net.whole(1, 3);
			net.run();
			let before = net.bytes[tap];
			net.whole(2, 50);
			net.run();
			assert_eq!(net.live(tap, 7)[&2].next, 50);
			net.close();
			net.bytes[tap] - before
		})
		.into();
	assert_eq!(sizes, [sizes[0]; 3]);
}

/// Timing goes through relays that never get a payload, and leaves nothing in what they keep of the track.
#[test]
fn timing_without_payloads() {
	let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 2);
	let tap = viewer(&mut net, 2);
	net.ask(tap, subscribe_full(7, Start::Latest, End::None, Mode::Timing, Order::Ascending, 0, None));
	net.run();
	let before = net.bytes[1];
	net.group(1);
	for index in 0..20 {
		net.frame(1, piece(1, index, 1000));
	}
	net.finish_group(1);
	net.run();
	let times: Vec<_> = net
		.notes(tap)
		.iter()
		.filter_map(|it| match it {
			Note::Time { source: 7, key: 1, delta } => Some(*delta),
			_ => None,
		})
		.collect();
	assert_eq!(times.len(), 20);
	assert!(net.bytes[1] - before < 1000, "a payload went to a relay");
	assert_eq!(count(net.notes(tap), |it| matches!(it, Note::Frame { .. })), 0);

	// The same for bounded timing reads, before and after payload is cached.
	let timed = |id| subscribe_full(id, Start::Key(1), End::BeforeKey(2), Mode::Timing, Order::Ascending, 0, None);
	net.ask(tap, timed(8));
	net.run();
	assert!(net.bytes[1] - before < 2000, "a payload went to a relay");
	net.ask(tap, pull(9, Start::Key(1), End::BeforeKey(2)));
	net.run();
	assert!(net.bytes[1] - before > 20_000, "{:#?}", net.log);
	assert_eq!(net.pulled(tap, 9), Some(vec![1]));
	net.ask(tap, timed(10));
	net.run();
	for id in [8, 10] {
		let count_times = count(net.notes(tap), |it| matches!(it, Note::Time { source, key: 1, .. } if *source == id));
		let count_frames = count(net.notes(tap), |it| matches!(it, Note::Frame { source, .. } if *source == id));
		assert_eq!((count_times, count_frames), (20, 0), "timing pull {id}");
		assert!(net.finished(tap, id).is_some(), "timing pull {id} did not finish");
	}
	net.assert_open();
	net.close();
}

/// Mode::Info resolves span bounds with zero GROUP streams, both on a live track (bare FIN) and an ended track (SUBSCRIBE_END + FIN).
#[test]
fn mode_info_zero_groups_live_and_ended() {
	let mut net = chain(plain(), 2);
	let tap = viewer(&mut net, 2);
	for key in [1, 2, 3, 7] {
		net.whole(key, 2);
	}
	net.run();
	for (id, from, want_start) in [(8, Start::LiveBack(0), 7), (9, Start::Time(3), 3), (10, Start::Key(2), 2)] {
		net.ask(tap, info_probe(id, from, End::Latest, Order::Ascending));
		net.run();
		let (start, end, track_end, largest) = net.opened(tap, id).unwrap_or_else(|| panic!("no OK for {id}"));
		assert_eq!((start, end, track_end, largest), (Some(want_start), Some(8), None, Some(7)), "probe {id}");
		assert_eq!(net.finished(tap, id), Some((false, None, None)), "live Mode::Info must end with bare FIN");
		assert_eq!(count(net.notes(tap), |it| matches!(it, Note::Open { source, .. } if *source == id)), 0);
	}
	// End the track and probe again -> SUBSCRIBE_END + FIN with zero GROUP streams.
	net.op(0, Op::Finish);
	net.run();
	net.ask(tap, info_probe(11, Start::Oldest, End::Latest, Order::Ascending));
	net.run();
	let (start, end, track_end, largest) = net.opened(tap, 11).unwrap();
	assert_eq!((start, end, track_end, largest), (Some(1), Some(8), Some(8), Some(7)));
	assert_eq!(net.finished(tap, 11), Some((true, Some(7), None)), "ended Mode::Info must end with SUBSCRIBE_END");
	assert_eq!(count(net.notes(tap), |it| matches!(it, Note::Open { source: 11, .. })), 0);
	net.assert_open();
	net.close();
}

/// Three relays each think that the next has the broadcast (#13406). The first to see itself in a path resets with CANCELLED,
/// nobody waits forever, and what asked is told that there is no way.
#[test]
fn a_loop_of_three_relays_ends() {
	for what in [subscribe(7), listen(7), pull(7, Start::Key(1), End::Latest)] {
		let mut net = Net::new();
		for name in 1..=3 {
			net.node(name, 1 << 20);
		}
		for (a, b) in [(0, 1), (1, 2), (2, 0)] {
			net.mesh((a, a as u64 + 1), (b, b as u64 + 1));
		}
		net.run();
		let tap = viewer(&mut net, 0);
		net.are_routes_held = true;
		for link in 0..3 {
			let (end, name) = (net.links[link].ends[0], net.links[link].names[0]);
			net.op(end, Op::Claim { link: name, node: 9, cost: 1 });
		}
		net.assert_open();
		net.log.clear();
		net.ask(tap, what.clone());
		net.run();
		let resets: Vec<_> = net.log.iter().filter(|it| it.contains("Reset") || it.contains("Stopped")).collect();
		assert!(resets.iter().any(|it| it.contains("code: 1 }")), "{what:?}: {:#?}", net.log);
		let over = count(net.notes(tap), |it| match it {
			Note::Failed { source: 7, code } | Note::DatagramsOver { source: 7, code: Some(code) } => *code == UNROUTABLE,
			_ => false,
		});
		assert_eq!(over, 1, "{what:?}: {:#?}", net.log);
		net.are_routes_held = false;
		net.run();
		net.assert_open();
		net.close();
	}
}

/// The relay that the live track comes through leaves (GOAWAY), or its connection is lost, in the middle of a group.
/// The rest of it comes the other way, from the frame that is next (`Position(G, k)`).
#[test]
fn failover_in_a_group() {
	for is_cut in [false, true] {
		for frames in 0..4 {
			let mut net = diamond(plain());
			let tap = viewer(&mut net, 3);
			net.whole(1, 3);
			net.ask(tap, subscribe(7));
			net.run();
			net.group(2);
			net.frames(2, frames);
			net.run();
			let before = net.live(tap, 7);
			let through = net.through(3);
			let link = through + 1;
			if is_cut {
				net.cut(link);
			} else {
				net.leave(link, 0);
			}
			net.frames(2, 2);
			net.run();
			net.frames(2, 2);
			net.finish_group(2);
			net.whole(3, 2);
			net.run();
			let live = net.live(tap, 7);
			let whole = Some(Finish::Whole { end_ts: None });
			assert_eq!(live[&2], Seen { first: 0, next: frames + 4, end: whole }, "after {before:?} {:#?}", net.log);
			assert_eq!(live[&3], Seen { first: 0, next: 2, end: whole });
			assert_eq!(net.through(3), 3 - through);
			assert_eq!(count(net.notes(tap), |it| matches!(it, Note::Failed { .. })), 0);
			net.close();
		}
	}
}

/// What a peer may see is taken away in the middle of a group. All that it reads ends at once, and it gets nothing after.
#[test]
fn revoked_in_a_group() {
	let mut net = chain(plain(), 1);
	let (tap, other) = (viewer(&mut net, 1), viewer(&mut net, 1));
	for it in [tap, other] {
		net.ask(it, subscribe(7));
		net.ask(it, listen(8));
		net.ask(it, Do::Tracks { list: 11, path: "cam".into() });
	}
	net.group(1);
	net.frames(1, 2);
	net.run();
	assert_eq!(net.live(tap, 7)[&1].next, 2);
	net.frames(1, 1);
	net.allow(tap, false);
	net.run();
	let known = net.live(tap, 7)[&1].next;
	net.frames(1, 3);
	net.op(0, Op::Datagram(piece(1, 0, 9)));
	net.whole(2, 1);
	net.run();
	let live = net.live(tap, 7);
	assert_eq!((live.len(), live[&1].next), (1, known));
	assert_eq!(net.ended(tap, 7), Some(UNAUTHORIZED));
	assert_eq!(net.ended(tap, 8), Some(UNAUTHORIZED));
	let is_told = |it: &Note| matches!(it, Note::ListOver { list: 11, code: Some(UNAUTHORIZED) });
	assert_eq!((count(net.notes(tap), is_told), count(net.notes(other), is_told)), (1, 0));
	assert_eq!(count(net.notes(tap), |it| matches!(it, Note::Datagram { .. })), 0);
	net.ask(tap, subscribe(9));
	net.run();
	assert_eq!(net.ended(tap, 9), Some(UNAUTHORIZED));
	net.allow(tap, true);
	net.ask(tap, subscribe(10));
	net.run();
	assert_eq!(net.live(tap, 10)[&2].next, 1);
	assert_eq!(net.live(other, 7)[&1].next, 6);
	assert_eq!(count(net.notes(other), |it| matches!(it, Note::Datagram { .. })), 1);
	net.assert_open();
	net.close();
}

/// A relay forgets a peer that is gone only after all that it read, whatever it was reading.
#[test]
fn a_peer_goes_with_all_it_reads() {
	for at in 0..60 {
		let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 1);
		net.whole(1, 2);
		net.group(2);
		net.frames(2, 2);
		let (tap, other) = (viewer(&mut net, 1), viewer(&mut net, 1));
		net.ask(other, subscribe(7));
		for what in [subscribe(7), listen(8), pull(9, Start::Key(1), End::Latest), from(10, Some((2, 1)))] {
			net.ask(tap, what);
		}
		for _ in 0..at {
			let Some(first) = net.ready().first().copied() else { break };
			net.deliver(first);
		}
		net.cut(net.link_of(tap));
		net.frames(2, 1);
		net.finish_group(2);
		net.run();
		assert_eq!(net.live(other, 7)[&2].next, 3, "cut after {at}");
		net.close();
	}
}

/// Whatever pieces a stream comes in, and in whatever order streams come, the same arrives.
#[test]
fn any_order_and_any_pieces() {
	for seed in 1..200 {
		let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 2);
		net.chunk = [1, 2, 7, 50][seed as usize % 4];
		let tap = net.client(2);
		net.allow(tap, true);
		net.whole(1, 2);
		net.ask(tap, subscribe(7));
		net.ask(tap, pull(8, Start::Key(1), End::BeforeKey(2)));
		net.shuffle(seed);
		net.group(2);
		net.frames(2, 2);
		net.whole(3, 3);
		net.shuffle(seed + 1);
		net.finish_group(2);
		net.op(0, Op::Finish);
		net.shuffle(seed + 2);
		let live = net.live(tap, 7);
		for key in [2, 3] {
			assert_eq!(live[&key].end, Some(Finish::Whole { end_ts: None }), "group {key}, seed {seed}");
		}
		assert_eq!(net.pulled(tap, 8), Some(vec![1]), "seed {seed}");
		let is_end = |it: &Note| matches!(it, Note::Finish { source: 7, is_track_end: true, last_key: Some(3), .. });
		assert_eq!(count(net.notes(tap), is_end), 1, "seed {seed}");
		net.assert_open();
		net.close();
	}
}

/// Tracks, credentials, a measured bitrate and a farewell each reach the other side.
#[test]
fn the_rest_of_a_session() {
	let mut net = Net::publisher(plain());
	let tap = viewer(&mut net, 0);
	net.ask(tap, Do::Tracks { list: 5, path: "cam".into() });
	let probe = net.ask(tap, Do::Measure { bitrate: 1000 });
	let token = net.ask(tap, Do::Present { token: vec![1, 2, 3] });
	net.run();
	let notes = net.notes(tap);
	assert!(notes.iter().any(|it| matches!(it, Note::Listed { list: 5, name, is_there: true, .. } if name == "video")), "{:#?}", net.log);
	assert!(notes.iter().any(|it| matches!(it, Note::Synced { list: 5, .. })), "{:#?}", net.log);
	assert!(notes.iter().any(|it| matches!(it, Note::Setup { .. })));
	assert_ne!(probe, token);
	net.op(0, Op::Leave { link: 100 });
	net.run();
	assert!(net.notes(tap).iter().any(|it| matches!(it, Note::Goaway { .. })));
	net.assert_open();
	net.close();
}

/// The frames of a group have an ext if its publisher gave them one, whether its track has one or not. An empty one is one too.
#[test]
fn frames_have_an_ext_of_their_own() {
	for ext in [None, Some(vec![1])] {
		let late = ext.is_some().then_some([None, Some(vec![4]), None]);
		let mut net = chain(Track { max_age: Some(1 << 40), ext, ..plain() }, 2);
		let tap = viewer(&mut net, 2);
		net.ask(tap, subscribe(7));
		let all = [[vec![7], vec![], vec![8, 9]], [vec![], vec![], vec![1]]].map(|it| it.map(Some));
		for (key, exts) in (1..).zip([[None, None, None], all[0].clone(), all[1].clone()].into_iter().chain(late)) {
			net.group(key);
			for index in 0..3 {
				let ext = exts[index as usize].clone();
				net.frame(key, Piece { ext, ..piece(key, index, 50) });
				net.run();
			}
			net.finish_group(key);
		}
		net.run();
		let live = net.live(tap, 7);
		assert!(live.len() >= 3 && live.values().all(|it| it.next == 3), "{live:?}");
		net.ask(tap, pull(8, Start::Key(1), End::Latest));
		net.run();
		assert_eq!(net.pulled(tap, 8), Some(live.into_keys().collect()));
		net.assert_open();
		net.close();
	}
}

/// Whoever only asks where a span is (`Mode::Info`) gets that without a payload on any hop, even where nobody has the track yet.
#[test]
fn a_probe_moves_no_groups() {
	let mut net = chain(plain(), 2);
	for key in 1..5 {
		net.group(10 * key);
		net.frame(10 * key, piece(10 * key, 0, 10_000));
		net.finish_group(10 * key);
	}
	let tap = viewer(&mut net, 2);
	let before = net.bytes.clone();
	let cases = [
		(Start::Time(25), End::Latest, Order::Ascending, (20, 41)),
		(Start::Time(35), End::Latest, Order::Descending, (30, 41)),
		(Start::LiveBack(15), End::BeforeLatest, Order::Descending, (20, 40)),
		(Start::Key(15), End::BeforeKey(35), Order::Ascending, (15, 35)),
	];
	for (id, (from, end, order, at)) in (20..).zip(cases) {
		net.ask(tap, info_probe(id, from, end, order));
		net.run();
		let found = net.opened(tap, id).map(|(s, e, _, _)| (s, e));
		assert_eq!(found, Some((Some(at.0), Some(at.1))), "{from:?} to {end:?}");
		assert_eq!(net.pulled(tap, id), Some(vec![]));
	}
	for end in [1, 2] {
		assert!(net.bytes[end] - before[end] < 1000, "a payload went to {end}");
	}
	// A descending bounded SUBSCRIBE brings each group once (streaming over uni GROUP streams).
	let stream = net.ask(tap, subscribe_full(30, Start::Time(35), End::Latest, Mode::Payload, Order::Descending, 0, None));
	net.tap(tap, Do::Measure { bitrate: 1 });
	net.run();
	assert_eq!(net.pulled(tap, 30), Some(vec![30, 40]));
	assert!(net.bytes[1] - before[1] < 25_000, "{stream} brought more than two groups");
	net.assert_open();
	net.close();
}

/// A name that could forge a line of a log, or mean another path, is refused. The session goes on, and so do its other claims.
#[test]
fn forged_names_are_refused() {
	let mut net = Net::publisher(plain());
	let (tap, other) = (viewer(&mut net, 0), viewer(&mut net, 0));
	net.tap(other, Do::Watch { remove: vec![], add: vec!["".into()] });
	net.run();
	let names = ["a\nb", "a\u{7f}", "a\u{85}b", "a/*", "..", "a/./b", "a.b/\u{a0}\u{445}"];
	for (path, epoch) in names.into_iter().zip(1..) {
		net.tap(tap, Do::Claim { path: path.into(), identity: "x".into(), epoch, cost: 1, priority: 0 });
	}
	net.run();
	let mut heard = Vec::new();
	for note in net.notes(other) {
		if let Note::Heard(Msg::Announce { changes }) = note {
			heard.extend(changes.iter().filter_map(|it| match &it.1 {
				Change::Live(claim) => Some(claim.item.epoch),
				_ => None,
			}));
		}
	}
	heard.sort();
	assert_eq!(heard, [0, 7], "{:#?}", net.log);
	for path in names {
		net.tap(tap, Do::Unclaim { path: path.into(), identity: "x".into(), is_lost: false });
	}
	net.run();
	net.assert_open();
	net.close();
}

/// What a peer changes of its subscription goes for the streams that are on their way to it, and a new group is asked for upstream.
#[test]
fn an_update_reaches_all_it_is_for() {
	let mut net = chain(plain(), 2);
	let tap = viewer(&mut net, 2);
	let stream = net.ask(tap, subscribe(7));
	net.group(4);
	net.frames(4, 1);
	net.run();
	net.log.clear();
	net.tap(tap, Do::Update { stream, priority: 9, order: Order::Ascending, max_delay: Some(50), refresh: Some(4) });
	net.run();
	let ranks: Vec<_> = net.log.iter().filter(|it| it.contains("ranks") && it.contains("subscriber: 9")).collect();
	assert!(ranks.iter().any(|it| it.starts_with("2 ")), "{:#?}", net.log);
	let asked = |net: &mut Net| match net.op(0, Op::Usage) {
		Reply::Usage { asked, .. } => asked,
		other => panic!("{other:?}"),
	};
	assert_eq!(asked(&mut net), None, "that group is there");
	net.tap(tap, Do::Update { stream, priority: 9, order: Order::Ascending, max_delay: Some(50), refresh: Some(5) });
	net.run();
	assert_eq!(asked(&mut net), Some(5));
	net.assert_open();
	net.close();
}

/// Two bounded pulls at once come through different relays, and each says its own `SUBSCRIBE_PATH`.
#[test]
fn each_fetch_says_its_own_path() {
	let mut net = diamond(plain());
	for key in 1..=4 {
		net.whole(key, 2);
	}
	let tap = net.relay_tap((3, 4), 50);
	net.run();
	let part = |id, from| pull(id, Start::Key(from), End::BeforeKey(from + 1));
	let first = net.ask(tap, part(8, 1));
	let link = loop {
		let next = net.ready()[0];
		if (2..4).contains(&next.0) && next.1 == 0 {
			break next.0;
		}
		net.deliver(next);
	};
	net.links[link].is_held[1] = true;
	net.run();
	let via = net.links[link].ends[0] as u64 + 1;
	net.leave(link, 0);
	net.run();
	let second = net.ask(tap, part(9, 3));
	net.run();
	assert_eq!(net.path(tap, second), Some(&[1, 5 - via, 4, 50][..]), "{:#?}", net.log);
	net.links[link].is_held[1] = false;
	net.run();
	assert_eq!(net.path(tap, first), Some(&[1, via, 4, 50][..]), "{:#?}", net.log);
	assert_eq!((net.pulled(tap, 8), net.pulled(tap, 9)), (Some(vec![1]), Some(vec![3])));
	assert!(matches!(net.op(3, Op::Usage), Reply::Usage { paths: 0, fetches: 0, .. }));
	net.close();
}

/// A relay below a tap that plays its upstream, and a client of that relay.
fn below_a_tap() -> (Net, usize, usize) {
	let mut net = Net::new();
	net.node(1, 1 << 20);
	let up = net.relay_tap((0, 1), 50);
	net.run();
	net.op(0, Op::Route { link: 50, msg: Msg::Edited });
	net.op(0, Op::Claim { link: 50, node: 9, cost: 1 });
	let tap = viewer(&mut net, 0);
	(net, up, tap)
}

/// The last request that this end got.
fn asked(net: &Net, end: usize) -> u64 {
	let last = net.notes(end).iter().rev().find_map(|it| match it {
		Note::Asked { stream } => Some(*stream),
		_ => None,
	});
	last.unwrap_or_else(|| panic!("{:#?}", net.log))
}

/// A relay hears of drops before it knows where the span starts. Only drops inside `[start, end)` reach the client.
#[test]
fn a_hole_before_the_first_group_hides_no_other() {
	let (mut net, up, tap) = below_a_tap();
	net.ask(tap, pull(8, Start::LiveBack(100), End::Latest));
	net.run();
	let stream = asked(&net, up);
	// Upstream sends SUBSCRIBE_OK { start: Some(10), end: Some(14), largest: Some(13) }, drop [0, 10) Permanent,
	// drop [12, 13) Permanent, plus uni GROUP streams for 10, 11, 13 (Subscribe ID 0 on upstream link).
	let ctrl = [sub_ok(Some(10), Some(14), None, Some(13)), sub_drop(0, 10, true), sub_drop(12, 13, true)].concat();
	net.tap(up, Do::Say { stream, bytes: ctrl, is_last: true });
	for g in [
		mesh_group_one_frame(0, 10, None, 7),
		mesh_group_one_frame(0, 11, Some(10), 7),
		mesh_group_one_frame(0, 13, Some(12), 7),
	] {
		net.tap(up, Do::Push { bytes: g, is_last: true });
	}
	net.run();
	assert_eq!(net.opened(tap, 8).map(|(s, e, _, _)| (s, e)), Some((Some(10), Some(14))), "{:#?}", net.log);
	assert_eq!(net.drops(tap, 8), [(12, 13, true)], "{:#?}", net.log);
	assert!(net.finished(tap, 8).is_some());
	net.assert_open();
	net.close();
}

/// A relay's upstream says what it won't send of a track's timing (`SUBSCRIBE_DROP`), and drops a bounded pull.
/// Whoever asked the relay gets to know both.
#[test]
fn a_relay_hands_on_what_is_missing() {
	let (mut net, up, tap) = below_a_tap();
	net.ask(tap, subscribe_full(7, Start::Latest, End::None, Mode::Timing, Order::Ascending, 0, None));
	net.run();
	let stream = asked(&net, up);
	assert_ne!(net.tap(up, Do::Say { stream, bytes: sub_ok(Some(1), None, None, Some(1)), is_last: false }), Did::Refused);
	net.run();
	// Groups 3 and 4 dropped (Retryable).
	net.tap(up, Do::Say { stream, bytes: sub_drop(3, 5, false), is_last: false });
	net.run();
	assert!(net.is_dropped(tap, 7, 3) && net.is_dropped(tap, 7, 4), "{:#?}", net.log);
	assert!(!net.is_dropped(tap, 7, 5));

	// Bounded pull [1, 5): upstream sends SUBSCRIBE_OK { start: Some(1), end: Some(5), largest: Some(4) } + Retryable Drop [1, 5) + FIN.
	net.ask(tap, pull(8, Start::Key(1), End::BeforeKey(5)));
	net.run();
	let stream = asked(&net, up);
	let body = [sub_ok(Some(1), Some(5), None, Some(4)), sub_drop(1, 5, false)].concat();
	net.tap(up, Do::Say { stream, bytes: body, is_last: true });
	net.run();
	assert_eq!(net.drops(tap, 8), [(1, 5, false)], "{:#?}", net.log);
	assert!(net.finished(tap, 8).is_some());
	net.assert_open();
	net.close();
}

/// Across two real moq-lite-08 / kixel-00 relays:
/// - a clean bare FIN delivers every frame via plain FIN (`Finish::Closed`) without resetting, while both relay caches store
///   `Cut::Truncated` and late pulls still ask upstream;
/// - an upstream stream reset cleanly between frames or a dropped upstream session propagates across both relays as a stream
///   reset (`Finish::Cut`), never a clean FIN.
#[test]
fn two_relay_bare_fin_and_reset_between_frames() {
	let mut net = chain(plain(), 2);
	let tap = viewer(&mut net, 2);
	net.ask(tap, subscribe(7));
	net.run();

	// Group 1: local publisher declares incomplete -> bare FIN over moq-lite-08 across Relay A (1) -> Relay B (2) -> Tap.
	net.group(1);
	net.frames(1, 5);
	net.truth.get_mut(&1).unwrap().1 = Some(State::Incomplete(Cut::Declared));
	net.op(0, Op::End { key: 1, state: State::Incomplete(Cut::Declared) });
	net.run();

	assert_eq!(net.live(tap, 7)[&1], Seen { first: 0, next: 5, end: Some(Finish::Closed) });
	assert!(!net.is_dropped(tap, 7, 1), "clean bare FIN must not send Drop");
	assert_eq!(net.op(1, Op::Cached { key: 1 }), Reply::Cached(Some(State::Incomplete(Cut::Truncated))));
	assert_eq!(net.op(2, Op::Cached { key: 1 }), Reply::Cached(Some(State::Incomplete(Cut::Truncated))));
	assert!(
		!net.log.iter().any(|it| it.contains("Reset {")),
		"clean bare FIN must not reset any hop: {:#?}",
		net.log
	);

	// Late pull on Relay B for group 1 must still reach upstream (publisher node 0) instead of hitting Cut::Truncated locally.
	let log_before = net.log.len();
	net.ask(tap, pull(8, Start::Key(1), End::BeforeKey(2)));
	net.run();
	assert_eq!(net.pulled(tap, 8), Some(vec![1]));
	assert!(
		net.log[log_before..].iter().any(|it| it.starts_with("0 from 2: Open {")),
		"late pull for Cut::Truncated group must reach upstream: {:#?}",
		&net.log[log_before..]
	);

	// Group 2: upstream opens group 2, delivers 5 complete frames through both relays to Tap, then resets cleanly between frames.
	let before_g2 = net.log.len();
	net.group(2);
	net.frames(2, 5);
	net.run();
	assert_eq!(net.live(tap, 7)[&2], Seen { first: 0, next: 5, end: None });

	let g2_stream = net.log[before_g2..]
		.iter()
		.find_map(|entry| {
			let rest = entry.strip_prefix("1 from 1: Open { stream: ")?;
			let (num, tail) = rest.split_once(", is_bidi: false")?;
			tail.starts_with(" }").then(|| num.parse::<u64>().ok())?
		})
		.unwrap_or_else(|| panic!("no uni group stream for group 2 in {:#?}", &net.log[before_g2..]));

	let before_reset = net.log.len();
	net.op(1, Op::Hear { link: 1, what: In::Reset { stream: g2_stream, code: CANCELLED } });
	net.run();

	assert_eq!(net.live(tap, 7)[&2], Seen { first: 0, next: 5, end: Some(Finish::Cut) });
	assert!(
		net.log[before_reset..].iter().any(|it| it.starts_with("2 from 2: Reset {")),
		"Relay A must reset its moq-lite-08 stream to Relay B: {:#?}",
		&net.log[before_reset..]
	);
	assert!(
		net.log[before_reset..].iter().any(|it| it.starts_with(&format!("{tap} from 0: Reset {{"))),
		"Relay B must reset its moq-lite-08 stream to Tap: {:#?}",
		&net.log[before_reset..]
	);

	// Group 3: dropped upstream session mid-group also resets group 3's stream across Relay A -> Relay B -> Tap (never clean FIN).
	let before_g3 = net.log.len();
	net.group(3);
	net.frames(3, 3);
	net.run();
	assert_eq!(net.live(tap, 7)[&3], Seen { first: 0, next: 3, end: None });
	let g3_to_b = net.log[before_g3..]
		.iter()
		.find_map(|entry| {
			let rest = entry.strip_prefix("2 from 2: Open { stream: ")?;
			let (num, tail) = rest.split_once(", is_bidi: false")?;
			tail.starts_with(" }").then(|| num.parse::<u64>().ok())?
		})
		.unwrap_or_else(|| panic!("no uni group stream for group 3 at Relay B in {:#?}", &net.log[before_g3..]));
	let tap_prefix = format!("{tap} from 0: Open {{ stream: ");
	let g3_to_tap = net.log[before_g3..]
		.iter()
		.find_map(|entry| {
			let rest = entry.strip_prefix(&tap_prefix)?;
			let (num, tail) = rest.split_once(", is_bidi: false")?;
			tail.starts_with(" }").then(|| num.parse::<u64>().ok())?
		})
		.unwrap_or_else(|| panic!("no uni group stream for group 3 at Tap in {:#?}", &net.log[before_g3..]));
	let before_cut = net.log.len();
	net.cut(0);
	net.run();
	net.op(1, Op::Advance(10_000));
	net.run();
	net.op(2, Op::Advance(10_000));
	net.run();
	assert_ne!(net.live(tap, 7)[&3].end, Some(Finish::Closed), "dropped session must never emit Finish::Closed");
	assert_eq!(net.ended(tap, 7), Some(UNROUTABLE));
	assert_eq!(net.op(1, Op::Cached { key: 3 }), Reply::Cached(Some(State::Incomplete(Cut::Truncated))));
	assert_eq!(net.op(2, Op::Cached { key: 3 }), Reply::Cached(Some(State::Incomplete(Cut::Truncated))));
	assert!(
		net.log[before_cut..]
			.iter()
			.any(|it| it == &format!("2 from 2: Reset {{ stream: {g3_to_b}, code: {CANCELLED} }}")),
		"Relay A must reset group 3's moq-lite-08 stream to Relay B: {:#?}",
		&net.log[before_cut..]
	);
	assert!(
		net.log[before_cut..]
			.iter()
			.any(|it| it == &format!("{tap} from 0: Reset {{ stream: {g3_to_tap}, code: {CANCELLED} }}")),
		"Relay B must reset group 3's moq-lite-08 stream to Tap: {:#?}",
		&net.log[before_cut..]
	);
	assert!(
		!net.log[before_cut..]
			.iter()
			.any(|it| it.contains(&format!("stream: {g3_to_tap},")) && it.contains("is_last: true")),
		"dropped upstream session must never send clean FIN on group 3 stream: {:#?}",
		&net.log[before_cut..]
	);

	net.close();
}

// ---- Unified streaming SUBSCRIBE zero-HoLB, failover, Max Delay, credit, bounded, retraction, and backpressure tests

/// Schedule 1: Cached group 5 arrives immediately on its uni GROUP stream while missing group 4 is pulled upstream.
#[test]
fn cached_group_streams_immediately_while_missing_pulls_upstream() {
	let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 2);
	net.whole(4, 3);
	net.whole(5, 3);
	let warm = viewer(&mut net, 2);
	// Warm Relay 2's cache with ONLY group 5 (not group 4).
	net.ask(warm, pull(1, Start::Key(5), End::BeforeKey(6)));
	net.run();
	assert_eq!(net.pulled(warm, 1), Some(vec![5]));
	assert_eq!(net.op(2, Op::Cached { key: 5 }), Reply::Cached(Some(DONE)));
	assert_eq!(net.op(2, Op::Cached { key: 4 }), Reply::Cached(None));

	// Hold Relay 1 <-> Relay 2 link (link 1) so upstream pull for group 4 cannot finish yet.
	net.links[1].is_held = [true, true];
	let tap = viewer(&mut net, 2);
	net.ask(tap, pull(7, Start::Key(4), End::BeforeKey(6)));
	net.run();

	// Cached group 5 MUST have arrived completely on its uni GROUP stream while group 4 is still blocked upstream!
	let seen = net.live(tap, 7);
	assert_eq!(seen.get(&5), Some(&Seen { first: 0, next: 3, end: Some(Finish::Whole { end_ts: None }) }), "{seen:?}");
	assert!(!seen.contains_key(&4), "group 4 is still blocked upstream");
	assert_eq!(net.finished(tap, 7), None, "must stay open waiting for group 4");

	// Release Relay 1 <-> Relay 2 -> missing group 4 streams in and [4, 6) finishes cleanly.
	net.links[1].is_held = [false, false];
	net.run();
	assert_eq!(net.pulled(tap, 7), Some(vec![4, 5]));
	assert_eq!(net.completion_order(tap, 7), vec![5, 4]);
	net.assert_open();
	net.close();
}

/// Schedule 2: Under congestion, frame 0 of partial group 5 streams downstream immediately while groups 8 and 7
/// arrive out of order and complete ahead of group 5.
#[test]
fn partial_group_streams_immediately_while_later_groups_complete_out_of_order() {
	let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 2);
	// Make group 5 large enough (multiple frames) so we can deliver frame 0 and hold the rest on its uni stream.
	net.group(5);
	for idx in 0..6 {
		net.frame(5, piece(5, idx, 120));
	}
	net.finish_group(5);
	net.whole(7, 2);
	net.whole(8, 2);
	net.run();

	let tap = viewer(&mut net, 2);
	// Use small chunk BEFORE sending the request so Publisher splits group 5's frames across chunks.
	net.chunk = 140;
	net.ask(tap, subscribe_full(7, Start::Key(5), End::BeforeKey(9), Mode::Payload, Order::Ascending, 0, None));

	// Deliver until Publisher -> Relay 1 opens group 5's uni stream (first uni stream for Ascending [5, 9)).
	let mut g5_uni: Option<u64> = None;
	for _ in 0..500 {
		if let Some(s) = net.pending_uni_streams(0, 1).first().copied() {
			g5_uni = Some(s);
			break;
		}
		let ready = net.ready();
		if ready.is_empty() {
			break;
		}
		net.deliver(ready[0]);
	}
	let g5_uni = g5_uni.expect("Publisher must open uni stream for group 5");
	// Deliver Open + stream type + GROUP header + first frame chunk of group 5 from Publisher -> Relay 1, then congest!
	for _ in 0..5 {
		let live_check = net.live(tap, 7);
		if live_check.get(&5).is_some_and(|s| s.next >= 1) {
			break;
		}
		net.deliver((0, 1, Some(g5_uni)));
	}
	// Congest remaining frames of group 5's uni stream between Publisher and Relay 1!
	net.links[0].held_streams[1].insert(g5_uni);
	net.chunk = usize::MAX;
	net.run();

	// Frame 0 of partial group 5 MUST have streamed all the way to Tap immediately, while groups 7 and 8 completed ahead of it!
	let partial = net.live(tap, 7);
	assert!(partial.get(&5).is_some_and(|s| s.next >= 1 && s.end.is_none()), "group 5 frame 0 must stream immediately: {partial:?}");
	assert_eq!(partial.get(&7).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }), "group 7 must complete ahead of group 5");
	assert_eq!(partial.get(&8).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }), "group 8 must complete ahead of group 5");
	assert_eq!(net.finished(tap, 7), None);

	// Release congestion on group 5's uni stream -> remaining frames arrive and group 5 finishes last!
	net.links[0].held_streams[1].remove(&g5_uni);
	net.run();
	assert_eq!(net.pulled(tap, 7), Some(vec![5, 7, 8]));
	assert_eq!(net.live(tap, 7)[&5], Seen { first: 0, next: 6, end: Some(Finish::Whole { end_ts: None }) });
	let order = net.completion_order(tap, 7);
	assert_eq!(order.last(), Some(&5), "group 5 must complete AFTER groups 7 & 8: {order:?}");
	net.assert_open();
	net.close();
}

/// Schedule 3: Mid-group upstream loss after frame `k` of a pulled group resumes on an alternate relay at
/// `Position(key, k)` without truncation or duplicate frames.
#[test]
fn mid_group_pull_failover_resumes_at_position_without_truncation() {
	let mut net = diamond(Track { max_age: Some(1 << 40), ..plain() });
	net.group(5);
	for idx in 0..6 {
		net.frame(5, piece(5, idx, 100));
	}
	net.finish_group(5);
	net.run();

	let tap = viewer(&mut net, 3);
	net.chunk = 120;
	net.ask(tap, pull(7, Start::Key(5), End::BeforeKey(6)));

	// Deliver packets until Tap has received 2..=4 frames of group 5 (mid-group!), then cut the chosen middle relay's link!
	let mut cut_link = None;
	for _ in 0..5_000 {
		let live = net.live(tap, 7);
		if live.get(&5).is_some_and(|s| s.next >= 2 && s.next < 6 && s.end.is_none()) {
			let through = net.through(3);
			cut_link = Some(through + 1);
			break;
		}
		let ready = net.ready();
		if ready.is_empty() {
			break;
		}
		net.deliver(ready[0]);
	}
	let link = cut_link.expect("Tap must stream partial group 5 before upstream loss");
	net.chunk = usize::MAX;
	net.cut(link);
	net.run();

	// Relay 3 must resume the pull on the alternate middle relay at `Position(5, k)` and finish group 5 intact!
	assert_eq!(net.pulled(tap, 7), Some(vec![5]), "{:#?}", net.log);
	assert_eq!(
		net.live(tap, 7)[&5],
		Seen { first: 0, next: 6, end: Some(Finish::Whole { end_ts: None }) },
		"group 5 must complete with zero duplicates and zero truncation"
	);
	assert_eq!(count(net.notes(tap), |it| matches!(it, Note::Failed { .. })), 0);
	net.close();
}

/// Schedule 4:
/// - Historical backfill with tight `Max Delay` (`Start = Time(10m ago), End = None, Max Delay = 500 ms`) delivers history
///   below `Live Key` without expiring it while applying `Max Delay` to live groups;
/// - `Start = Position(G, k), End = None` expires stale reconnect backlog from `G` onward under `Max Delay`;
/// - Concurrent historical backfill does not starve live high-priority groups (or `GOAWAY`) of uni stream credit.
#[test]
fn max_delay_exempts_history_expires_reconnect_backlog_and_credit_protects_live() {
	// Part A: Historical backfill exempt from Max Delay, live groups NOT exempt.
	{
		let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 1);
		for key in [100, 200, 300] {
			net.whole(key, 2);
		}
		// Group 400 is the live edge; establish it and let 1000ms elapse (> 500ms Max Delay!).
		net.group(400);
		net.frames(400, 1);
		net.run();
		net.op(0, Op::Advance(1_000));
		net.op(1, Op::Advance(1_000));

		let tap = viewer(&mut net, 1);
		// Start = Time(0) (10m ago relative to 400), End = None, Max Delay = 500 ms.
		net.ask(tap, subscribe_full(7, Start::Time(0), End::None, Mode::Payload, Order::Ascending, 0, Some(500)));
		net.run();

		// All historical groups 100, 200, 300 (< live_edge 400) MUST arrive without expiring under 500ms Max Delay!
		let live = net.live(tap, 7);
		for key in [100, 200, 300] {
			assert_eq!(live.get(&key).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }), "historical group {key} expired!");
		}
		assert_eq!(live.get(&400).map(|s| s.next), Some(1));

		// Now congest group 400 (at/above live_edge!), publish group 500, advance 600ms (> 500ms):
		// a new live group 400 frame / slow stream at/above live_edge MUST expire under Max Delay!
		net.group(500);
		net.frames(500, 1);
		net.op(0, Op::Advance(600));
		net.op(1, Op::Advance(600));
		net.frames(400, 1);
		net.run();
		assert!(
			net.is_dropped(tap, 7, 400) || net.live(tap, 7)[&400].end == Some(Finish::Cut),
			"live group 400 must expire under 500ms Max Delay: log={:#?}",
			net.log
		);
		assert_eq!(net.live(tap, 7)[&500].next, 1, "latest group 500 never expires");
		net.assert_open();
		net.close();
	}

	// Part B: Open-ended `Start = Position(G, k), End = None` applies Max Delay from `G` onward (expires stale reconnect backlog).
	{
		let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
		net.whole(10, 2);
		net.whole(20, 2);
		// Warm live track on publisher with a viewer so groups 10, 20, 30 have arrival timestamps in LiveTrack.
		let warm = viewer(&mut net, 0);
		net.ask(warm, subscribe(1));
		net.run();
		net.whole(30, 2);
		net.run();
		// Advance 600ms (> 500ms Max Delay) after group 30 arrived -> groups 10 and 20 are stale reconnect backlog!
		net.op(0, Op::Advance(600));

		let tap = viewer(&mut net, 0);
		net.ask(tap, subscribe_full(7, Start::Position { group: 10, frame: 0 }, End::None, Mode::Payload, Order::Ascending, 0, Some(500)));
		net.run();

		assert!(net.is_dropped(tap, 7, 10), "stale reconnect backlog group 10 must expire under Max Delay");
		assert!(net.is_dropped(tap, 7, 20), "stale reconnect backlog group 20 must expire under Max Delay");
		assert_eq!(net.live(tap, 7).get(&30).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }), "live edge 30 must deliver");
		net.assert_open();
		net.close();
	}

	// Part C: Concurrent low-priority historical backfill must NOT starve high-priority live groups or GOAWAY of uni stream credit.
	{
		let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
		for key in 1..=12 {
			net.whole(key, 1);
		}
		let tap = viewer(&mut net, 0);
		let link = net.link_of(tap);
		let name = net.links[link].names[0];
		// Tight uni stream credit limit = 4 (includes control headroom + live headroom).
		net.op(0, Op::SetUniLimit { link: name, limit: Some(4) });
		// Start low-priority historical backfill [1, 12) and hold ALL its uni streams so none get acked yet!
		net.ask(tap, subscribe_full(1, Start::Key(1), End::BeforeKey(12), Mode::Payload, Order::Ascending, -10, None));
		// Also open high-priority live subscription.
		net.ask(tap, subscribe_full(2, Start::Latest, End::None, Mode::Payload, Order::Ascending, 10, None));
		net.run();

		// Now hold link -> tap delivery for any new backfill streams by testing with fresh unacked backfill + live + GOAWAY:
		// Open a second low-priority backfill while holding its uni streams on the wire, then publish a new live group 13 + GOAWAY.
		net.ask(tap, subscribe_full(3, Start::Key(1), End::BeforeKey(12), Mode::Payload, Order::Ascending, -10, None));
		// Deliver ONLY the client request (side 0) so server opens backfill uni streams up to its non-live budget.
		net.flight(link, 0);
		let backfill_streams = net.pending_uni_streams(link, 1);
		assert!(!backfill_streams.is_empty(), "backfill should open uni streams up to non-live cap");
		// Hold every backfill uni stream so none are acked yet!
		for s in &backfill_streams {
			net.links[link].held_streams[1].insert(*s);
		}
		// Now publish a new high-priority live group 13 AND send GOAWAY!
		net.whole(13, 1);
		net.op(0, Op::Leave { link: name });
		net.run();

		// Live group 13 AND GOAWAY MUST both arrive immediately despite all backfill uni streams being unacked!
		assert_eq!(net.live(tap, 2).get(&13).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }), "live group 13 was starved by backfill!");
		assert!(net.notes(tap).iter().any(|it| matches!(it, Note::Goaway { .. })), "GOAWAY was starved by backfill!");

		// Release backfill streams and verify clean completion.
		net.links[link].held_streams[1].clear();
		net.run();
		assert_eq!(net.pulled(tap, 3).map(|v| v.len()), Some(11));
		net.assert_open();
		net.close();
	}
}

/// Schedule 5:
/// - `SUBSCRIBE_OK` arrives immediately on an empty live track;
/// - Bounded `End = Latest` streams an open live group until `GROUP_END` / `GROUP_END_AT` (bare FIN closes control while track stays live);
/// - Delaying subscriber acceptance of an acknowledged uni `GROUP` stream until after bounded control FIN arrives still delivers
///   the group via subscriber-side span accounting;
/// - Future `End = Time(T)` waits live until `T`.
#[test]
fn bounded_open_live_group_delayed_accept_future_time_and_empty_track() {
	// Part A: Empty live track -> SUBSCRIBE_OK arrives immediately.
	{
		let mut net = chain(plain(), 1);
		let tap = viewer(&mut net, 1);
		net.ask(tap, subscribe(7));
		net.ask(tap, pull(8, Start::Oldest, End::Latest));
		net.ask(tap, pull(9, Start::Key(1), End::Time(20)));
		net.run();
		assert_eq!(net.opened(tap, 7), Some((None, None, None, None)), "open-ended empty track must send SUBSCRIBE_OK immediately");
		assert_eq!(net.opened(tap, 8), Some((None, None, None, None)), "snapshot empty track must send SUBSCRIBE_OK immediately");
		assert_eq!(net.finished(tap, 8), Some((false, None, None)), "snapshot empty track must close immediately with bare FIN");
		assert_eq!(net.opened(tap, 9), Some((None, Some(21), None, None)), "future concrete bound empty track must send unclamped Resolved End");
		assert_eq!(net.finished(tap, 9), None, "future bound must wait live");
		// Publish group 5 and then group 25 -> future bound finishes cleanly with bare FIN!
		net.whole(5, 1);
		net.run();
		assert_eq!(net.live(tap, 9)[&5].end, Some(Finish::Whole { end_ts: None }));
		assert_eq!(net.finished(tap, 9), None, "still waiting for key >= 21");
		net.whole(25, 1);
		net.run();
		assert_eq!(net.pulled(tap, 9), Some(vec![5]));
		assert_eq!(net.finished(tap, 9), Some((false, None, None)), "future bound closes with bare FIN while track stays live");
		assert_eq!(net.live(tap, 7)[&25].end, Some(Finish::Whole { end_ts: None }), "track stayed live for open-ended sub");
		net.assert_open();
		net.close();
	}

	// Part B: Bounded End = Latest streams an open live group until GROUP_END_AT, then closes control with bare FIN while track stays live.
	{
		let mut net = chain(plain(), 1);
		let live_tap = viewer(&mut net, 1);
		net.ask(live_tap, subscribe(1));
		net.group(2);
		net.frames(2, 1);
		net.run();

		let bounded_tap = viewer(&mut net, 1);
		net.ask(bounded_tap, pull(7, Start::Latest, End::Latest));
		net.run();
		// Frame 0 arrived while group 2 is still open; bounded sub is NOT finished yet!
		assert_eq!(net.live(bounded_tap, 7)[&2], Seen { first: 0, next: 1, end: None });
		assert_eq!(net.finished(bounded_tap, 7), None);

		// Publish more frames and close group 2 with GROUP_END_AT(10).
		net.frames(2, 2);
		net.finish_group_at(2, 10);
		net.run();
		assert_eq!(net.live(bounded_tap, 7)[&2], Seen { first: 0, next: 3, end: Some(Finish::Whole { end_ts: Some(10) }) });
		assert_eq!(net.finished(bounded_tap, 7), Some((false, None, None)), "bounded End=Latest must close with bare FIN");

		// Track stays live: group 10 (>= end_ts 10) still delivers to live_tap.
		net.whole(10, 1);
		net.run();
		assert_eq!(net.live(live_tap, 1)[&10].end, Some(Finish::Whole { end_ts: None }));
		net.assert_open();
		net.close();
	}

	// Part C: Delaying subscriber acceptance of an acknowledged uni GROUP stream until AFTER bounded control FIN arrives
	// still delivers the group via subscriber-side span accounting.
	{
		let mut net = Net::publisher(plain());
		net.whole(1, 2);
		let tap = viewer(&mut net, 0);
		let link = net.link_of(tap);
		let name = net.links[link].names[0];
		net.ask(tap, pull(7, Start::Key(1), End::BeforeKey(2)));
		// Deliver client request to server so server opens uni stream for group 1 + writes SUBSCRIBE_OK.
		net.flight(link, 0);
		let uni = net.pending_uni_streams(link, 1)[0];
		// Hold the uni GROUP stream so Tap has NOT accepted it yet!
		net.links[link].held_streams[1].insert(uni);
		// Simulate QUIC transport-level ACK of uni stream at server BEFORE subscriber accepts it!
		net.op(0, Op::Acked { link: name, stream: uni ^ 1 });
		// Run control stream to completion -> SUBSCRIBE_OK + bounded control FIN both arrive at Tap BEFORE uni stream!
		net.run();

		assert_eq!(net.opened(tap, 7).map(|(s, e, _, _)| (s, e)), Some((Some(1), Some(2))));
		assert!(net.live(tap, 7).is_empty(), "uni stream has not been accepted yet");
		assert_eq!(net.finished(tap, 7), None, "span accounting must wait until [1, 2) settles!");

		// Now accept the delayed uni GROUP stream -> group 1 delivers intact AND bounded subscription completes!
		net.links[link].held_streams[1].remove(&uni);
		net.run();
		assert_eq!(net.pulled(tap, 7), Some(vec![1]));
		assert_eq!(net.live(tap, 7)[&1], Seen { first: 0, next: 2, end: Some(Finish::Whole { end_ts: None }) });
		assert_eq!(net.finished(tap, 7), Some((false, None, None)));
		net.assert_open();
		net.close();
	}
}

/// Schedule 7: `SUBSCRIBE_DROP(Permanent)` resets open streams with `SKIP` (`0x3A`), caches as empty across hops,
/// and preserves contradicting complete copies, while `SUBSCRIBE_DROP(Retryable)` never caches as empty.
#[test]
fn permanent_drop_retracts_caches_and_preserves_complete_while_retryable_never_caches() {
	// Part A: Multi-hop retraction of an open group -> SKIP (0x3A) reset + Permanent drop + cached as empty across hops.
	{
		let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 2);
		let tap = viewer(&mut net, 2);
		net.ask(tap, subscribe(7));
		net.whole(1, 2);
		net.group(2);
		net.frames(2, 2);
		net.run();
		assert_eq!(net.live(tap, 7)[&2], Seen { first: 0, next: 2, end: None });

		let before_skip = net.log.len();
		net.op(0, Op::Skip { key: 2 });
		net.run();

		// Open uni GROUP streams for group 2 MUST reset with SKIP (0x3A) across hops, and Permanent drop reaches Tap!
		assert!(
			net.log[before_skip..].iter().any(|it| it.contains(&format!("code: {SKIP}"))),
			"retraction must reset open GROUP stream with SKIP (0x3A): {:#?}",
			&net.log[before_skip..]
		);
		assert_eq!(net.drops(tap, 7), [(2, 3, true)], "{:#?}", net.log);

		// A subsequent pull for [2, 3) at Relay 2 must hit its cached empty entry locally (ZERO upstream request to Publisher!).
		let before_pull = net.log.len();
		net.ask(tap, pull(8, Start::Key(2), End::BeforeKey(3)));
		net.run();
		assert_eq!(net.drops(tap, 8), [(2, 3, true)]);
		assert!(net.finished(tap, 8).is_some());
		assert!(
			!net.log[before_pull..].iter().any(|it| it.starts_with("0 from 2: Open {")),
			"Permanent drop must cache as empty across hops without asking origin again: {:#?}",
			&net.log[before_pull..]
		);
		net.assert_open();
		net.close();
	}

	// Part B: Contradicting `SUBSCRIBE_DROP(Permanent)` preserves an already-cached complete copy,
	// while `SUBSCRIBE_DROP(Retryable)` is NEVER cached as empty.
	{
		let (mut net, up, tap) = below_a_tap();
		// Pull group 1 (complete) into relay cache.
		net.ask(tap, pull(1, Start::Key(1), End::BeforeKey(2)));
		net.run();
		let s1 = asked(&net, up);
		net.tap(up, Do::Say { stream: s1, bytes: sub_ok(Some(1), Some(2), None, Some(5)), is_last: true });
		net.tap(up, Do::Push { bytes: mesh_group_one_frame(0, 1, None, 42), is_last: true });
		net.run();
		assert_eq!(net.op(0, Op::Cached { key: 1 }), Reply::Cached(Some(DONE)));

		// Now open a live subscription and have contradicting upstream send SUBSCRIBE_DROP(1, 2, Permanent).
		net.ask(tap, subscribe(2));
		net.run();
		let s2 = asked(&net, up);
		let body = [sub_ok(Some(5), None, None, Some(5)), sub_drop(1, 2, true)].concat();
		net.tap(up, Do::Say { stream: s2, bytes: body, is_last: false });
		net.run();
		// Complete cached copy of group 1 MUST still be preserved!
		assert_eq!(net.op(0, Op::Cached { key: 1 }), Reply::Cached(Some(DONE)), "contradicting Permanent drop must preserve complete copy");

		// Pull [3, 4): upstream replies SUBSCRIBE_DROP(3, 4, Retryable) -> must NEVER cache as empty!
		net.ask(tap, pull(3, Start::Key(3), End::BeforeKey(4)));
		net.run();
		let s3 = asked(&net, up);
		let body = [sub_ok(Some(3), Some(4), None, Some(5)), sub_drop(3, 4, false)].concat();
		net.tap(up, Do::Say { stream: s3, bytes: body, is_last: true });
		net.run();
		assert_eq!(net.drops(tap, 3), [(3, 4, false)]);
		assert!(net.finished(tap, 3).is_some());

		// A second pull for [3, 4) MUST ask upstream again (new Asked stream at `up`)!
		let asked_before = count(net.notes(up), |it| matches!(it, Note::Asked { .. }));
		net.ask(tap, pull(4, Start::Key(3), End::BeforeKey(4)));
		net.run();
		let asked_after = count(net.notes(up), |it| matches!(it, Note::Asked { .. }));
		assert!(asked_after > asked_before, "Retryable drop must never cache as empty");
		let s4 = asked(&net, up);
		net.tap(up, Do::Say { stream: s4, bytes: [sub_ok(Some(3), Some(4), None, Some(5)), sub_drop(3, 4, true)].concat(), is_last: true });
		net.run();
		net.assert_open();
		net.close();
	}
}

/// Transport stream flow control on a slow reader propagates into upstream pull backpressure (`Pause::All`) on large pulled
/// groups so the slow reader drains every frame cleanly without false eviction.
#[test]
fn pull_backpressure_drains_slow_reader_without_eviction() {
	let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 1);
	// Configure a small pull window (250 bytes) on Relay 1 while group 1 has 10 frames x 80 bytes = 800 bytes!
	assert_eq!(net.op(1, Op::SetPullWindow(250)), Reply::Done);
	net.group(1);
	for idx in 0..10 {
		net.frame(1, piece(1, idx, 80));
	}
	net.finish_group(1);
	net.run();

	let tap = viewer(&mut net, 1);
	let tap_link = net.link_of(tap);
	let tap_name = net.links[tap_link].names[0];
	net.chunk = 100;
	net.ask(tap, pull(7, Start::Key(1), End::BeforeKey(2)));

	// Deliver until Relay 1 opens the downstream uni stream for group 1 to Tap.
	let mut down_uni = None;
	for _ in 0..500 {
		if let Some(s) = net.pending_uni_streams(tap_link, 1).first().copied() {
			down_uni = Some(s);
			break;
		}
		let ready = net.ready();
		if ready.is_empty() {
			break;
		}
		net.deliver(ready[0]);
	}
	let down_uni = down_uni.expect("Relay 1 must open downstream uni stream for group 1");
	// Block transport flow control on Relay 1 -> Tap's uni stream (`is_full == true`) while upstream keeps sending!
	net.op(1, Op::BlockStream { link: tap_name, stream: down_uni ^ 1, blocked: true });
	net.chunk = usize::MAX;
	net.run();

	// Upstream MUST have paused via pull backpressure instead of evicting/resetting group 1!
	net.op(1, Op::Advance(6_000));
	net.run();
	assert!(
		!net.log.iter().any(|it| it.contains("Reset {")),
		"pull backpressure must pause upstream instead of evicting group 1: {:#?}",
		net.log
	);

	// Unblock downstream slow reader -> upstream resumes and all 10 frames drain intact!
	net.op(1, Op::BlockStream { link: tap_name, stream: down_uni ^ 1, blocked: false });
	net.run();
	assert_eq!(net.pulled(tap, 7), Some(vec![1]));
	assert_eq!(net.live(tap, 7)[&1], Seen { first: 0, next: 10, end: Some(Finish::Whole { end_ts: None }) });
	net.assert_open();
	net.close();
}

// ---- Round-1 review regression tests (credit reserve, Position failover HoLB, sparse Prev drops,
//      Retryable drop vs held groups, finished-stream preemption, Prev::Unknown completion,
//      declined direct open, omitted Largest Key, Start::Oldest wall-clock, priority ordering, >256 tail drops)

/// Encodes a MoQ leading-ones varint (`moq_coding` format).
fn varint_bytes(v: u64) -> Vec<u8> {
	if v < (1 << 7) {
		vec![v as u8]
	} else if v < (1 << 14) {
		vec![0x80 | ((v >> 8) as u8), v as u8]
	} else if v < (1 << 21) {
		vec![0xc0 | ((v >> 16) as u8), (v >> 8) as u8, v as u8]
	} else if v < (1 << 28) {
		vec![0xe0 | ((v >> 24) as u8), (v >> 16) as u8, (v >> 8) as u8, v as u8]
	} else {
		let mut out = vec![0xff];
		out.extend_from_slice(&v.to_be_bytes());
		out
	}
}

/// Builds a `SUBSCRIBE_OK` wire message for arbitrary `u64` fields (`scale = 1000`, `priority = 128`).
fn sub_ok_u64(start: Option<u64>, end: Option<u64>, track_end: Option<u64>, largest: Option<u64>) -> Vec<u8> {
	let mut body = vec![128, 0, 131, 232, 0, 0, 0];
	for opt in [start, end, track_end, largest] {
		body.extend(varint_bytes(opt.map_or(0, |k| k + 1)));
	}
	let mut out = vec![0];
	out.extend(varint_bytes(body.len() as u64));
	out.extend(body);
	out
}

/// Builds a `SUBSCRIBE_END` wire message for arbitrary `last_key`.
fn sub_end_u64(last_key: Option<u64>) -> Vec<u8> {
	let mut body = Vec::new();
	body.extend(varint_bytes(last_key.map_or(0, |k| k + 1)));
	body.push(0); // end_ts = None
	let mut out = vec![1];
	out.extend(varint_bytes(body.len() as u64));
	out.extend(body);
	out
}

/// Builds a `SUBSCRIBE_DROP` wire message for arbitrary `u64` bounds.
fn sub_drop_u64(start: u64, end: u64, permanent: bool) -> Vec<u8> {
	let mut body = Vec::new();
	body.extend(varint_bytes(start));
	body.extend(varint_bytes(end));
	body.push(if permanent { 0 } else { 1 });
	let mut out = vec![2];
	out.extend(varint_bytes(body.len() as u64));
	out.extend(body);
	out
}

/// Builds a uni `GROUP` stream on a `kixel-00` mesh link (`0x20`) with explicit `Prev` (`None` = Unknown, `Some(None)` = First,
/// `Some(Some(before))` = Group(before)) and optional `GROUP_END` (`finish = false` leaves the stream open mid-group).
/// Also records the frame in `net.truth` so `net.live` / `net.pulled` verify it on `below_a_tap()` tests.
fn mock_mesh_group(
	net: &mut Net,
	sub_id: u64,
	key: u64,
	prev: Option<Option<u64>>,
	payload_byte: u8,
	finish: bool,
) -> Vec<u8> {
	net.truth.insert(
		key,
		(vec![Piece { ts: key, bytes: vec![payload_byte], inflated: None, ext: None }], finish.then_some(DONE)),
	);
	let mut body = Vec::new();
	body.extend(varint_bytes(sub_id));
	body.extend(varint_bytes(key));
	match prev {
		Some(None) => body.push(0), // Prev::First
		None => body.push(1),       // Prev::Unknown
		Some(Some(before)) => {
			body.push(2); // Prev::Group
			body.extend(varint_bytes(before));
		}
	}
	body.push(0); // first = 0
	body.push(0); // has_ext = false
	let mut out = vec![0x20];
	out.extend(varint_bytes(body.len() as u64));
	out.extend(body);
	out.extend([3, payload_byte]); // len=1 (1+2=3), byte
	if finish {
		out.push(0); // GROUP_END
	}
	out
}

/// Finding 1: A single subscription's own historical backfill (`Start = Key(1), End = None`) must NOT starve its own live
/// groups when `live_reserve` holds back backfill credit.
#[test]
fn single_sub_backfill_does_not_starve_its_own_live_groups() {
	let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
	for key in 1..=7 {
		net.whole(key, 1);
	}
	let tap = viewer(&mut net, 0);
	let link = net.link_of(tap);
	let name = net.links[link].names[0];
	// Uni limit 5 -> 1 open Announce + 1 GOAWAY headroom = 2 reserved -> data_budget = 3 -> 1 live_reserve + 2 non-live cap.
	net.op(0, Op::SetUniLimit { link: name, limit: Some(5) });
	net.ask(tap, subscribe_full(7, Start::Key(1), End::None, Mode::Payload, Order::Ascending, 0, None));
	// Deliver client request: `step_live` opens live group 7 first, then `step_past` opens 2 backfill groups (filling non_live_cap)
	// and parks the 3rd historical group in `pending_past`.
	net.flight(link, 0);
	let mut unis = net.pending_uni_streams(link, 1);
	unis.sort_unstable();
	assert_eq!(unis.len(), 3, "expected 1 live + 2 backfill uni streams: {unis:?}");
	// Hold ONLY the 2 backfill uni streams; allow SUBSCRIBE_OK and live group 7 to deliver and ack.
	for &s in &unis[1..] {
		net.links[link].held_streams[1].insert(s);
	}
	net.run();
	assert_eq!(net.live(tap, 7).get(&7).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }));
	// Publish a brand-new live group 8 -> MUST open immediately via `live_reserve` despite 2 unacked + parked `pending_past`!
	net.whole(8, 1);
	net.run();
	assert_eq!(
		net.live(tap, 7).get(&8).and_then(|s| s.end),
		Some(Finish::Whole { end_ts: None }),
		"live group 8 was starved by subscription's own parked backfill: {:#?}",
		net.log
	);
	// Release held backfill streams -> all historical + live groups arrive cleanly.
	net.links[link].held_streams[1].clear();
	net.run();
	for key in 1..=8 {
		assert_eq!(net.live(tap, 7).get(&key).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }), "missing group {key}");
	}
	net.assert_open();
	net.close();
}

/// Finding 2: After a `Position(G, k)` failover where the relay only has `< k` frames of `G`, later groups `G+1, G+2`
/// stream immediately without head-of-line blocking, and `G` expires under `Max Delay` (or delivers once frame `k` arrives).
#[test]
fn position_failover_behind_does_not_hol_block_later_groups_and_expires() {
	// Part A: Zero HoLB + Max Delay expiry on parked `Position(G, k)` group.
	{
		let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
		let warm = viewer(&mut net, 0);
		net.ask(warm, subscribe(1));
		net.group(10);
		net.frames(10, 2); // Only 2 frames so far; still OPEN!
		net.run();

		let tap = viewer(&mut net, 0);
		net.ask(
			tap,
			subscribe_full(7, Start::Position { group: 10, frame: 5 }, End::None, Mode::Payload, Order::Ascending, 0, Some(500)),
		);
		net.run();
		assert!(!net.live(tap, 7).contains_key(&10), "group 10 has < 5 frames so must stay parked");

		// Publish later groups 11 and 12 while group 10 is STILL stalled at frame 2 -> zero HoLB!
		net.whole(11, 2);
		net.whole(12, 2);
		net.run();
		assert_eq!(net.live(tap, 7).get(&11).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }), "group 11 was HoL-blocked by parked group 10");
		assert_eq!(net.live(tap, 7).get(&12).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }), "group 12 was HoL-blocked by parked group 10");

		// Advance past 500ms Max Delay -> parked group 10 MUST expire!
		net.op(0, Op::Advance(600));
		net.run();
		assert!(net.is_dropped(tap, 7, 10), "parked group 10 failed to expire under Max Delay: {:#?}", net.log);
		net.assert_open();
		net.close();
	}

	// Part B: With no Max Delay, once frame 5 arrives on parked group 10, it unparks and streams after groups 11 & 12.
	{
		let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
		let warm = viewer(&mut net, 0);
		net.ask(warm, subscribe(1));
		net.group(10);
		net.frames(10, 2);
		net.run();

		let tap = viewer(&mut net, 0);
		net.ask(tap, subscribe_full(7, Start::Position { group: 10, frame: 5 }, End::None, Mode::Payload, Order::Ascending, 0, None));
		net.whole(11, 2);
		net.run();
		assert_eq!(net.live(tap, 7).get(&11).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }));
		assert!(!net.live(tap, 7).contains_key(&10));

		// Now deliver frames 2..7 and finish group 10 -> unparks at frame 5!
		net.frames(10, 5);
		net.finish_group(10);
		net.run();
		assert_eq!(
			net.live(tap, 7).get(&10),
			Some(&Seen { first: 5, next: 7, end: Some(Finish::Whole { end_ts: None }) })
		);
		net.assert_open();
		net.close();
	}
}

/// Finding 3: Dropping a group before its `GROUP` header reaches the subscriber on a track with key gaps
/// (via preemption, `Max Delay` expiry, or receiver `retract_lanes`) preserves `[prev + 1, key)` so bounded reads complete.
#[test]
fn sparse_key_drops_preemption_expiry_and_retraction_settle_bounded_read() {
	// Part A: Preemption of group 2000 on sparse track {0, 2000, 4000} settles bounded read [0, 6000).
	{
		let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
		let warm = viewer(&mut net, 0);
		net.ask(warm, subscribe(99));
		net.run();
		net.whole(0, 2);
		// Keep group 2000 OPEN in LiveTrack so its uni stream stays actively `sending` (preemptable)!
		net.group(2000);
		net.frames(2000, 2);
		net.whole(4000, 2);
		net.run();

		let tap = viewer(&mut net, 0);
		let link = net.link_of(tap);
		let name = net.links[link].names[0];
		// uni_limit = 4 -> 1 open Announce + 1 GOAWAY headroom = 2 reserved -> data_budget = 2 -> 1 live_reserve + 1 non-live cap.
		net.op(0, Op::SetUniLimit { link: name, limit: Some(4) });
		// High-priority live sub (+10) + low-priority bounded read (-10) over [0, 6000).
		net.ask(tap, subscribe_full(2, Start::Latest, End::None, Mode::Payload, Order::Ascending, 10, None));
		net.run();
		net.ask(tap, subscribe_full(1, Start::Key(0), End::BeforeKey(6000), Mode::Payload, Order::Ascending, -10, None));
		// Run until sub 1 opens group 2000 (which stays actively `sending` since group 2000 is still open at publisher!).
		net.run();
		assert!(net.live(tap, 1).contains_key(&2000) && net.live(tap, 1)[&2000].end.is_none(), "group 2000 must be open/sending");

		// Now hold the next live group 5000 (uses reserved live slot -> 2/2) and publish live group 6000 (preempts group 2000!).
		net.whole(5000, 1);
		for s in net.pending_uni_streams(link, 1) {
			net.links[link].held_streams[1].insert(s);
		}
		net.whole(6000, 1);
		net.run();
		// Release held streams and finish group 2000.
		net.links[link].held_streams[1].clear();
		net.finish_group(2000);
		net.run();

		assert!(
			net.log.iter().any(|it| it.contains(&format!("code: {TOO_FAR_BEHIND}"))),
			"group 2000 should be preempted with TOO_FAR_BEHIND: {:#?}",
			net.log
		);
		let drops = net.drops(tap, 1);
		assert!(drops.contains(&(1, 2000, true)), "missing Permanent Prev gap [1, 2000): {drops:?}");
		assert!(drops.contains(&(2000, 2001, false)), "missing Retryable drop [2000, 2001): {drops:?}");
		assert_eq!(net.finished(tap, 1), Some((false, None, None)), "bounded read [0, 6000) hung after sparse preemption");
		net.assert_open();
		net.close();
	}

	// Part B: Max Delay expiry on sparse track {0, 2000, 4000} settles future-bounded read [0, 6000) while track stays live
	// (testing both an in-flight open stream expiring in `Sending` and an unopened group expiring in `step_live`).
	{
		let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
		let tap = viewer(&mut net, 0);
		// Open future-bounded subscription on an empty live track (`live_threshold = Some(0)`).
		net.ask(
			tap,
			subscribe_full(7, Start::Key(0), End::BeforeKey(6000), Mode::Payload, Order::Ascending, 0, Some(500)),
		);
		net.run();
		net.whole(0, 1);
		// Keep group 2000 OPEN so it expires mid-stream under Max Delay once group 4000 arrives and 600ms elapses!
		net.group(2000);
		net.frames(2000, 1);
		net.run();
		net.whole(4000, 1);
		net.op(0, Op::Advance(600));
		net.run();
		net.whole(6000, 1);
		net.run();

		let drops = net.drops(tap, 7);
		assert!(drops.contains(&(1, 2000, true)), "expired group 2000 must emit Permanent Prev gap [1, 2000): {drops:?}");
		assert!(drops.contains(&(2000, 2001, false)), "expired group 2000 must emit Retryable drop: {drops:?}");
		assert_eq!(net.finished(tap, 7), Some((false, None, None)), "future-bounded read hung after sparse Max Delay expiry");
		net.assert_open();
		net.close();
	}

	// Part C: Receiver `retract_lanes` on sparse track marks retracted lane's `Prev` gap so bounded read settles.
	{
		let (mut net, up, tap) = below_a_tap();
		net.ask(tap, subscribe_full(7, Start::Key(0), End::BeforeKey(6000), Mode::Payload, Order::Ascending, 0, None));
		net.run();
		let stream = asked(&net, up);
		// Upstream sends SUBSCRIBE_OK(0, 6000, None, 4000) and opens incomplete uni GROUP 2000 with Prev::First (proves [0, 2000) empty).
		net.tap(up, Do::Say { stream, bytes: sub_ok_u64(Some(0), Some(6000), None, Some(4000)), is_last: false });
		let g2000 = mock_mesh_group(&mut net, 0, 2000, Some(None), 1, false);
		net.tap(up, Do::Push { bytes: g2000, is_last: false });
		net.run();
		// Upstream retracts key 2000 with SUBSCRIBE_DROP(2000, 2001, Permanent), delivers 4000 (Prev=2000) + drop [4001, 6000) + FIN.
		let rest = [sub_drop_u64(2000, 2001, true), sub_drop_u64(4001, 6000, true)].concat();
		net.tap(up, Do::Say { stream, bytes: rest, is_last: true });
		let g4000 = mock_mesh_group(&mut net, 0, 4000, Some(Some(2000)), 2, true);
		net.tap(up, Do::Push { bytes: g4000, is_last: true });
		net.run();

		assert_eq!(net.finished(tap, 7), Some((false, None, None)), "bounded read hung after retract_lanes on sparse Prev gap");
		net.assert_open();
		net.close();
	}
}

/// Finding 4: Merged `Retryable` drops from a slow viewer falling > 64 drops behind must NEVER suppress held groups in `LiveTrack`.
#[test]
fn merged_retryable_drops_do_not_suppress_held_live_groups() {
	let (mut net, up, tap) = below_a_tap();
	let tap_link = net.link_of(tap);
	net.ask(tap, subscribe(7));
	net.run();
	let stream = asked(&net, up);
	net.tap(up, Do::Say { stream, bytes: sub_ok_u64(Some(10), None, None, Some(10)), is_last: false });
	net.run();

	// Hold delivery to `tap` so `tap` falls > 64 drops behind Relay 0's `Drops` ring!
	net.links[tap_link].is_held[1] = true;
	// Deliver complete odd groups 11, 13, 15 AND 70 disjoint Retryable drops on even keys 10, 12, ..., 148!
	let mut drops_bytes = Vec::new();
	for i in 0..70u64 {
		let k = 10 + i * 2;
		drops_bytes.extend(sub_drop_u64(k, k + 1, false));
	}
	net.tap(up, Do::Say { stream, bytes: drops_bytes, is_last: false });
	for k in [11u64, 13, 15] {
		let g = mock_mesh_group(&mut net, 0, k, None, k as u8, true);
		net.tap(up, Do::Push { bytes: g, is_last: true });
	}
	net.run();

	// Release `tap` -> merged Retryable drop span MUST NOT suppress complete held groups 11, 13, 15!
	net.links[tap_link].is_held[1] = false;
	net.run();
	let live = net.live(tap, 7);
	for k in [11u64, 13, 15] {
		assert_eq!(
			live.get(&k).and_then(|s| s.end),
			Some(Finish::Whole { end_ts: None }),
			"held live group {k} was suppressed by merged Retryable drop: {live:?}"
		);
	}
	net.assert_open();
	net.close();
}

/// Finding 5: Preemption skips finished-but-unacked streams (`unread`) and preempts an active lower-priority stream instead.
#[test]
fn preemption_skips_finished_unacked_stream_and_preempts_active_stream() {
	let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
	let warm = viewer(&mut net, 0);
	net.ask(warm, subscribe(99));
	net.run();
	net.whole(1, 1); // Complete group 1: finishes cleanly immediately (`is_finished = true`, enters `unread`).
	// Leave group 2 OPEN as the live edge so its uni stream stays actively `sending` (`is_finished = false`).
	net.group(2);
	net.frames(2, 2);
	net.run();

	let tap = viewer(&mut net, 0);
	let link = net.link_of(tap);
	let name = net.links[link].names[0];
	// uni_limit = 5 -> 1 open Announce + 1 GOAWAY headroom = 2 reserved -> data_budget = 3 -> 1 live_reserve + 2 non-live cap.
	net.op(0, Op::SetUniLimit { link: name, limit: Some(5) });
	// Open low-priority (-10) bounded read [1, 3): group 1 (`is_live=false`, finished -> `unread`) ranks strictly BELOW
	// group 2 (`is_live=true`, open -> actively `sending`), so without skipping `is_finished` preemption would always pick group 1!
	net.ask(tap, subscribe_full(1, Start::Key(1), End::BeforeKey(3), Mode::Payload, Order::Ascending, -10, None));
	net.flight(link, 0);
	let unis = net.pending_uni_streams(link, 1);
	assert_eq!(unis.len(), 2, "expected 2 streams (finished group 1 + active group 2): {unis:?}");
	// Hold both unacked (`unis[0]` finished in `unread`, `unis[1]` actively `sending`).
	for &s in &unis {
		net.links[link].held_streams[1].insert(s);
	}

	// Open high-priority (+10) live sub (takes 3rd slot with group 2 -> 3/3 used, held unacked), then publish live group 4!
	net.ask(tap, subscribe_full(10, Start::Latest, End::None, Mode::Payload, Order::Ascending, 10, None));
	net.flight(link, 0);
	for s in net.pending_uni_streams(link, 1) {
		if !unis.contains(&s) {
			net.links[link].held_streams[1].insert(s);
		}
	}
	net.whole(4, 1);
	net.run();

	// Server MUST skip finished-unacked group 1, preempt active group 2 with TOO_FAR_BEHIND, and deliver live group 4 immediately!
	assert_eq!(
		net.live(tap, 10).get(&4).and_then(|s| s.end),
		Some(Finish::Whole { end_ts: None }),
		"live group 4 stalled because preemption kept picking finished-unacked stream: {:#?}",
		net.log
	);

	// Release everything so the held TOO_FAR_BEHIND reset arrives at tap, and verify clean shutdown.
	net.links[link].held_streams[1].clear();
	net.finish_group(2);
	net.run();
	assert!(
		net.log.iter().any(|it| it.contains(&format!("code: {TOO_FAR_BEHIND}"))),
		"active group 2 should be preempted with TOO_FAR_BEHIND: {:#?}",
		net.log
	);
	assert_eq!(net.finished(tap, 1), Some((false, None, None)));
	net.assert_open();
	net.close();
}

/// Finding 6: Future-bounded subscription over a track yielding `Prev::Unknown` finishes cleanly once the track passes `stop`
/// or ends, emitting `SUBSCRIBE_DROP(Retryable)` for unproven gaps.
#[test]
fn future_bounded_unknown_prev_completes_on_pass_stop_and_track_end() {
	// Part A: Group 5 (`Prev::Unknown`), then group 25 (`Prev::Unknown`) on Start = Oldest, End = Time(20).
	{
		let (mut net, up, tap) = below_a_tap();
		net.ask(tap, subscribe_full(7, Start::Oldest, End::Time(20), Mode::Payload, Order::Ascending, 0, None));
		net.run();
		let stream = asked(&net, up);
		// Upstream answers empty live track.
		net.tap(up, Do::Say { stream, bytes: sub_ok_u64(None, None, None, None), is_last: false });
		net.run();
		// Group 5 (`Prev::Unknown`), then group 25 (`Prev::Unknown`).
		let g5 = mock_mesh_group(&mut net, 0, 5, None, 5, true);
		let g25 = mock_mesh_group(&mut net, 0, 25, None, 25, true);
		net.tap(up, Do::Push { bytes: g5, is_last: true });
		net.tap(up, Do::Push { bytes: g25, is_last: true });
		net.run();

		// During STOP_GRACE (1s), the bounded read stays open so out-of-order predecessors can still arrive.
		assert_eq!(net.finished(tap, 7), None, "bounded read must wait STOP_GRACE before dropping unproven gaps");
		net.op(0, Op::Advance(1_000));
		net.run();

		assert_eq!(net.pulled(tap, 7), Some(vec![5]));
		let drops = net.drops(tap, 7);
		assert!(drops.contains(&(0, 5, false)), "missing Retryable gap [0, 5): {drops:?}");
		assert!(drops.contains(&(6, 21, false)), "missing Retryable gap [6, 21): {drops:?}");
		assert_eq!(net.finished(tap, 7), Some((false, None, None)));
		net.assert_open();
		net.close();
	}

	// Part B: Group 5 (`Prev::Unknown`), then SUBSCRIBE_END(last_key = Some(5)) + FIN.
	{
		let (mut net, up, tap) = below_a_tap();
		net.ask(tap, subscribe_full(7, Start::Oldest, End::Time(20), Mode::Payload, Order::Ascending, 0, None));
		net.run();
		let stream = asked(&net, up);
		net.tap(up, Do::Say { stream, bytes: sub_ok_u64(None, None, None, None), is_last: false });
		net.run();
		let g5 = mock_mesh_group(&mut net, 0, 5, None, 5, true);
		net.tap(up, Do::Push { bytes: g5, is_last: true });
		net.run();
		net.tap(up, Do::Say { stream, bytes: sub_end_u64(Some(5)), is_last: true });
		net.run();

		assert_eq!(net.pulled(tap, 7), Some(vec![5]));
		assert!(net.drops(tap, 7).contains(&(0, 5, false)), "missing Retryable gap [0, 5): {:?}", net.drops(tap, 7));
		assert_eq!(net.finished(tap, 7), Some((true, Some(5), None)));
		net.assert_open();
		net.close();
	}
}

/// Finding 7: Bounded direct `Session::subscribe` still settles cleanly when the engine declines a group (`Took::Stop`) at open.
#[test]
fn bounded_direct_subscribe_settles_when_engine_declines_group_at_open() {
	let mut net = Net::publisher(plain());
	for key in [1u64, 2, 3] {
		net.whole(key, 2);
	}
	let tap = viewer(&mut net, 0);
	net.tap(tap, Do::DeclineGroup(Some(2)));
	net.ask(tap, subscribe_full(7, Start::Key(1), End::BeforeKey(4), Mode::Payload, Order::Ascending, 0, None));
	net.run();

	assert_eq!(net.live(tap, 7)[&1].end, Some(Finish::Whole { end_ts: None }));
	assert_eq!(net.live(tap, 7)[&3].end, Some(Finish::Whole { end_ts: None }));
	assert_eq!(net.finished(tap, 7), Some((false, None, None)), "bounded direct subscribe hung after engine returned Took::Stop");
	net.assert_open();
	net.close();
}

/// Finding 8: A bounded read of historical groups completes immediately without upgrading to live when upstream omits `Largest Key`.
#[test]
fn bounded_read_completes_without_waiting_for_live_when_largest_omitted() {
	let (mut net, up, tap) = below_a_tap();
	net.ask(tap, pull(7, Start::Key(5), End::BeforeKey(10)));
	net.run();
	let stream = asked(&net, up);
	// Upstream answers [5, 10) with `largest = None` (omitted), sends groups 5 & 9 + bare FIN.
	net.tap(up, Do::Say { stream, bytes: sub_ok_u64(Some(5), Some(10), None, None), is_last: true });
	let g5 = mock_mesh_group(&mut net, 0, 5, Some(None), 5, true);
	let g9 = mock_mesh_group(&mut net, 0, 9, Some(Some(5)), 9, true);
	net.tap(up, Do::Push { bytes: g5, is_last: true });
	net.tap(up, Do::Push { bytes: g9, is_last: true });
	net.run();

	assert_eq!(net.pulled(tap, 7), Some(vec![5, 9]));
	assert_eq!(net.finished(tap, 7), Some((false, None, None)), "bounded read hung waiting for live when largest was omitted");
	assert_eq!(count(net.notes(up), |it| matches!(it, Note::Asked { .. })), 1, "must NOT open a second live upstream request");
	net.assert_open();
	net.close();
}

/// Finding 9: `Start = Oldest` resolves `Resolved Start` to the oldest group's actual key (e.g. wall-clock epoch ms)
/// across both `Mode::Info` and `Mode::Payload` (live and ended, multi-hop).
#[test]
fn oldest_resolves_to_actual_first_group_key_on_wall_clock_track() {
	let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 2);
	let t0 = 1_700_000_000_000u64;
	let t1 = 1_700_000_002_000u64;
	net.whole(t0, 2);
	net.whole(t1, 2);
	net.run();
	let tap = viewer(&mut net, 2);

	// Mode::Info (live) -> Resolved Start MUST be Some(t0), NOT Some(0)!
	net.ask(tap, info_probe(1, Start::Oldest, End::Latest, Order::Ascending));
	net.run();
	assert_eq!(net.opened(tap, 1), Some((Some(t0), Some(t1 + 1), None, Some(t1))));
	assert_eq!(net.finished(tap, 1), Some((false, None, None)));
	assert_eq!(count(net.notes(tap), |it| matches!(it, Note::Open { source: 1, .. })), 0);

	// Mode::Payload bounded (Start::Oldest, End::Latest) -> Resolved Start = Some(t0) and delivers both groups.
	net.ask(tap, pull(2, Start::Oldest, End::Latest));
	net.run();
	assert_eq!(net.opened(tap, 2), Some((Some(t0), Some(t1 + 1), None, Some(t1))));
	assert_eq!(net.pulled(tap, 2), Some(vec![t0, t1]));

	// Mode::Payload open-ended (Start::Oldest, End::None) -> Resolved Start = Some(t0).
	net.ask(tap, subscribe_full(3, Start::Oldest, End::None, Mode::Payload, Order::Ascending, 0, None));
	net.run();
	assert_eq!(net.opened(tap, 3), Some((Some(t0), None, None, Some(t1))));

	// End track and probe Mode::Info again -> Resolved Start = Some(t0), Track End = Some(t1 + 1).
	net.op(0, Op::Finish);
	net.run();
	net.ask(tap, info_probe(4, Start::Oldest, End::Latest, Order::Ascending));
	net.run();
	assert_eq!(net.opened(tap, 4), Some((Some(t0), Some(t1 + 1), Some(t1 + 1), Some(t1))));
	assert_eq!(net.finished(tap, 4), Some((true, Some(t1), None)));
	net.assert_open();
	net.close();
}

/// Finding 11: A low-priority live subscription (`priority = -100`) MUST NOT preempt a high-priority backfill (`priority = 100`).
#[test]
fn low_priority_live_cannot_preempt_high_priority_backfill() {
	let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
	for key in 1..=4 {
		net.group(key);
		for idx in 0..6 {
			net.frame(key, piece(key, idx, 100));
		}
		net.finish_group(key);
	}
	net.whole(10, 1);

	let tap = viewer(&mut net, 0);
	let link = net.link_of(tap);
	let name = net.links[link].names[0];
	// uni_limit = 5 -> 1 open Announce + 1 GOAWAY headroom = 2 reserved -> data_budget = 3 -> 1 live_reserve + 2 non-live cap.
	net.op(0, Op::SetUniLimit { link: name, limit: Some(5) });
	// Open LOW-priority live subscription (-100) first.
	net.ask(tap, subscribe_full(2, Start::Latest, End::None, Mode::Payload, Order::Ascending, -100, None));
	net.run();

	// Start HIGH-priority backfill (+100) for [1, 5) and block its 2 open uni streams so they remain actively `sending`.
	net.chunk = 120;
	net.ask(tap, subscribe_full(1, Start::Key(1), End::BeforeKey(5), Mode::Payload, Order::Ascending, 100, None));
	net.flight(link, 0);
	let backfill_unis = net.pending_uni_streams(link, 1);
	assert_eq!(backfill_unis.len(), 2, "high-priority backfill should fill non-live cap (2): {backfill_unis:?}");
	for &s in &backfill_unis {
		net.op(0, Op::BlockStream { link: name, stream: s ^ 1, blocked: true });
		net.links[link].held_streams[1].insert(s);
	}
	net.chunk = usize::MAX;

	// Publish live group 11 (uses reserved live slot -> 3/3) and hold it, then publish live group 12 (waits at priority -100!).
	net.whole(11, 1);
	for s in net.pending_uni_streams(link, 1) {
		if !backfill_unis.contains(&s) {
			net.links[link].held_streams[1].insert(s);
		}
	}
	net.whole(12, 1);
	net.run();

	// Priority -100 live waiter MUST NOT preempt any priority +100 backfill stream!
	assert!(
		!net.log.iter().any(|it| it.contains(&format!("code: {TOO_FAR_BEHIND}"))),
		"low-priority live subscription preempted high-priority backfill: {:#?}",
		net.log
	);

	// Unblock backfill + release held streams -> ALL high-priority backfill groups 1..=4 deliver intact with zero drops!
	for &s in &backfill_unis {
		net.op(0, Op::BlockStream { link: name, stream: s ^ 1, blocked: false });
	}
	net.links[link].held_streams[1].clear();
	net.run();
	assert_eq!(net.pulled(tap, 1), Some(vec![1, 2, 3, 4]));
	assert!(net.drops(tap, 1).is_empty(), "high-priority backfill lost groups: {:?}", net.drops(tap, 1));
	assert_eq!(net.live(tap, 2).get(&12).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }));
	net.assert_open();
	net.close();
}

/// Finding 12: More than 256 disjoint tail missing ranges on a bounded subscription are ALL emitted via `SUBSCRIBE_DROP`
/// with zero silent drops, so the receiver's span accounting always settles cleanly.
#[test]
fn over_256_disjoint_tail_drops_all_emitted_without_truncation() {
	let (mut net, up, tap) = below_a_tap();
	// Establish an empty live line from Relay 0 to mock upstream `up` first, then open bounded [0, 600) on that live line.
	net.ask(tap, subscribe(1));
	net.run();
	let stream = asked(&net, up);
	net.tap(up, Do::Say { stream, bytes: sub_ok_u64(None, None, None, None), is_last: false });
	net.run();
	net.ask(tap, subscribe_full(7, Start::Key(0), End::BeforeKey(600), Mode::Payload, Order::Ascending, 0, None));
	net.run();
	// Deliver 300 even groups 0, 2, 4, ..., 598 with `Prev::Unknown` in batches so the live ring (depth 32) never evicts
	// before Relay 0 forwards each group to `tap`, leaving 300 disjoint missing odd keys (1, 3, 5, ..., 599 > 256!).
	for batch in 0..30u64 {
		for offset in 0..10u64 {
			let k = (batch * 10 + offset) * 2;
			let g = mock_mesh_group(&mut net, 0, k, None, (k & 0xff) as u8, true);
			net.tap(up, Do::Push { bytes: g, is_last: true });
		}
		net.run();
	}
	// Now publish group 600 (`Prev::Unknown`) -> passes stop = 600; after STOP_GRACE expires, must emit ALL 300 odd-key drops!
	let g600 = mock_mesh_group(&mut net, 0, 600, None, 1, true);
	net.tap(up, Do::Push { bytes: g600, is_last: true });
	net.run();
	assert_eq!(net.finished(tap, 7), None, "bounded read must wait STOP_GRACE before dropping unproven gaps");
	net.op(0, Op::Advance(1_000));
	net.run();

	assert_eq!(net.pulled(tap, 7).map(|v| v.len()), Some(300));
	let drops = net.drops(tap, 7);
	assert_eq!(drops.len(), 300, "all 300 disjoint odd-key drops must be emitted without truncation");
	assert_eq!(net.finished(tap, 7), Some((false, None, None)), "bounded read hung after >256 disjoint drops");
	net.assert_open();
	net.close();
}

/// Finding 10 & 13: Long-lived open subscription stays bounded and leak-free across > 1100 single-key permanent retractions.
#[test]
fn many_permanent_retractions_stay_bounded_and_clean() {
	let (mut net, up, tap) = below_a_tap();
	net.ask(tap, subscribe(7));
	net.run();
	let stream = asked(&net, up);
	net.tap(up, Do::Say { stream, bytes: sub_ok_u64(Some(0), None, None, Some(0)), is_last: false });
	net.run();
	// Send 1100 single-key permanent retractions (> MAX_RETRACTED = 1024) in batches.
	for batch in 0..22u64 {
		let mut bytes = Vec::new();
		for offset in 0..50u64 {
			let k = batch * 50 + offset + 1;
			bytes.extend(sub_drop_u64(k, k + 1, true));
		}
		net.tap(up, Do::Say { stream, bytes, is_last: false });
		net.run();
	}
	assert!(net.is_dropped(tap, 7, 1) && net.is_dropped(tap, 7, 1100));
	net.assert_open();
	net.close();
}

/// R2 Findings 1 & 8: A blocked high-priority historical backfill waiter MUST NOT starve or preempt a lower-priority live
/// group out of `live_reserve`.
#[test]
fn blocked_high_priority_backfill_cannot_starve_or_preempt_live_reserve() {
	let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
	for key in 1..=5 {
		net.group(key);
		for idx in 0..6 {
			net.frame(key, piece(key, idx, 100));
		}
		net.finish_group(key);
	}
	net.whole(10, 1);

	let tap = viewer(&mut net, 0);
	let link = net.link_of(tap);
	let name = net.links[link].names[0];
	// uni_limit = 5 -> 2 reserved (Announce + GOAWAY) -> data_budget = 3 -> 1 live_reserve + 2 non_live_cap.
	net.op(0, Op::SetUniLimit { link: name, limit: Some(5) });

	// Start HIGH-priority backfill (+100) for [1, 6); it fills non_live_cap (2) and parks group 3 waiting at priority +100.
	net.chunk = 120;
	net.ask(tap, subscribe_full(1, Start::Key(1), End::BeforeKey(6), Mode::Payload, Order::Ascending, 100, None));
	net.flight(link, 0);
	let backfill_unis = net.pending_uni_streams(link, 1);
	assert_eq!(backfill_unis.len(), 2, "high-priority backfill should occupy both non-live slots: {backfill_unis:?}");
	for &s in &backfill_unis {
		net.op(0, Op::BlockStream { link: name, stream: s ^ 1, blocked: true });
		net.links[link].held_streams[1].insert(s);
	}
	net.chunk = usize::MAX;
	net.run();

	// Now open a LOWER-priority live subscription (-100) and publish live groups 11 & 12 while backfill is still blocked & waiting!
	net.ask(tap, subscribe_full(2, Start::Latest, End::None, Mode::Payload, Order::Ascending, -100, None));
	net.run();
	net.whole(11, 1);
	net.run();
	net.whole(12, 1);
	net.run();

	assert_eq!(
		net.live(tap, 2).get(&11).and_then(|s| s.end),
		Some(Finish::Whole { end_ts: None }),
		"live group 11 was starved by blocked high-priority backfill waiter"
	);
	assert_eq!(
		net.live(tap, 2).get(&12).and_then(|s| s.end),
		Some(Finish::Whole { end_ts: None }),
		"live group 12 was starved or preempted by blocked high-priority backfill waiter"
	);
	assert!(
		!net.log.iter().any(|it| it.contains(&format!("code: {TOO_FAR_BEHIND}"))),
		"blocked backfill waiter illegally preempted live_reserve: {:#?}",
		net.log
	);

	// Unblock backfill -> groups 1..=5 all finish intact.
	for &s in &backfill_unis {
		net.op(0, Op::BlockStream { link: name, stream: s ^ 1, blocked: false });
	}
	net.links[link].held_streams[1].clear();
	net.run();
	assert_eq!(net.pulled(tap, 1), Some(vec![1, 2, 3, 4, 5]));
	net.assert_open();
	net.close();
}

/// R2 Finding 2: A single open-ended subscription with >256 historical groups held unacked MUST reserve `LIVE_SENDING_RESERVE`
/// (64) sending slots for live groups so live delivery is never stalled by backfill on the same subscription.
#[test]
fn single_subscription_backfill_cannot_starve_live_sending_slots() {
	let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
	for key in 1..=260 {
		net.whole(key, 1);
	}
	let tap = viewer(&mut net, 0);
	let link = net.link_of(tap);
	// Ask for Start::Key(1), End::None with unlimited transport uni credit.
	net.ask(tap, subscribe_full(7, Start::Key(1), End::None, Mode::Payload, Order::Ascending, 0, None));
	net.flight(link, 0);
	let initial_unis = net.pending_uni_streams(link, 1);
	// History alone must cap at MAX_SENDING - LIVE_SENDING_RESERVE (192), plus 1 live group (260) = at most 193 open!
	assert!(
		initial_unis.len() <= 193,
		"historical backfill consumed live reserve slots (opened {} uni streams > 193)",
		initial_unis.len()
	);
	// Hold all initially opened uni streams so they remain unacked inside `sending`/`unread`.
	for &s in &initial_unis {
		net.links[link].held_streams[1].insert(s);
	}
	net.run();

	// Publish new live group 261 -> MUST open and deliver immediately using reserved live slots!
	net.whole(261, 2);
	net.run();
	assert_eq!(
		net.live(tap, 7).get(&261).and_then(|s| s.end),
		Some(Finish::Whole { end_ts: None }),
		"live group 261 stalled behind historical backfill on the same subscription"
	);

	// Release held historical streams -> remaining history drains and delivers cleanly.
	net.links[link].held_streams[1].clear();
	net.run();
	assert_eq!(net.live(tap, 7).len(), 261);
	net.assert_open();
	net.close();
}

/// R2 Findings 3 & 11: Out-of-order predecessors arriving after a `>= stop` group are delivered intact instead of being
/// falsely dropped, and bounded completion respects `Prev` proofs and `Max Delay` / `STOP_GRACE`.
#[test]
fn out_of_order_predecessor_delivered_before_stop_grace_on_bounded_read() {
	// Part A: Group 21 (`Prev::Group(19)`) arrives BEFORE group 19 (`Prev::First`) on [0, 21).
	{
		let (mut net, up, tap) = below_a_tap();
		net.ask(tap, subscribe_full(7, Start::Key(0), End::Time(20), Mode::Payload, Order::Ascending, 0, None));
		net.run();
		let stream = asked(&net, up);
		net.tap(up, Do::Say { stream, bytes: sub_ok_u64(None, None, None, None), is_last: false });
		net.run();
		// Push group 21 with `Prev::Group(19)` FIRST.
		let g21 = mock_mesh_group(&mut net, 0, 21, Some(Some(19)), 21, true);
		net.tap(up, Do::Push { bytes: g21, is_last: true });
		net.run();
		// [20, 21) is proven empty, but keys < 20 are unproven -> bounded read MUST remain open!
		assert_eq!(net.finished(tap, 7), None, "bounded read closed prematurely before group 19 arrived");
		// Group 19 arrives 200ms later (< STOP_GRACE) with `Prev::First`.
		net.op(0, Op::Advance(200));
		let g19 = mock_mesh_group(&mut net, 0, 19, Some(None), 19, true);
		net.tap(up, Do::Push { bytes: g19, is_last: true });
		net.run();

		assert_eq!(net.pulled(tap, 7), Some(vec![19]), "out-of-order group 19 was falsely dropped");
		// Group 19 carries `Prev::First` proving [0, 19) empty; [20, 21) is emitted as a Permanent drop.
		let drops = net.drops(tap, 7);
		assert_eq!(drops, vec![(20, 21, true)], "expected Permanent drop [20, 21): {drops:?}");
		assert_eq!(net.finished(tap, 7), Some((false, None, None)));
		net.assert_open();
		net.close();
	}

	// Part B: Group 22 (`Prev::Unknown`) arrives BEFORE group 15 (`Prev::Unknown`) with `max_delay = Some(500)`.
	{
		let (mut net, up, tap) = below_a_tap();
		net.ask(tap, subscribe_full(7, Start::Key(0), End::Time(20), Mode::Payload, Order::Ascending, 0, Some(500)));
		net.run();
		let stream = asked(&net, up);
		net.tap(up, Do::Say { stream, bytes: sub_ok_u64(None, None, None, None), is_last: false });
		net.run();
		let g22 = mock_mesh_group(&mut net, 0, 22, None, 22, true);
		net.tap(up, Do::Push { bytes: g22, is_last: true });
		net.run();
		assert_eq!(net.finished(tap, 7), None);
		net.op(0, Op::Advance(200));
		let g15 = mock_mesh_group(&mut net, 0, 15, None, 15, true);
		net.tap(up, Do::Push { bytes: g15, is_last: true });
		net.run();
		assert_eq!(net.live(tap, 7).get(&15).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }));
		assert_eq!(net.finished(tap, 7), None, "must wait until max_delay (500ms) elapses");
		net.op(0, Op::Advance(300));
		net.run();
		assert_eq!(net.pulled(tap, 7), Some(vec![15]));
		assert!(net.drops(tap, 7).contains(&(0, 15, false)));
		assert!(net.drops(tap, 7).contains(&(16, 21, false)));
		assert_eq!(net.finished(tap, 7), Some((false, None, None)));
		net.assert_open();
		net.close();
	}
}

/// R2 Findings 4 & 9: Open-ended live subscription handles 1,500 non-adjacent sparse `Prev::Unknown` groups and 1,500
/// non-adjacent permanent retractions cleanly with O(1) steady-state ledger state.
#[test]
fn open_ended_live_subscription_handles_sparse_groups_and_retractions() {
	let (mut net, up, tap) = below_a_tap();
	net.ask(tap, subscribe(7));
	net.run();
	let stream = asked(&net, up);
	net.tap(up, Do::Say { stream, bytes: sub_ok_u64(Some(0), None, None, Some(0)), is_last: false });
	net.run();
	for batch in 0..150u64 {
		let mut drop_bytes = Vec::new();
		for offset in 0..10u64 {
			let idx = batch * 10 + offset;
			let odd = idx * 2 + 1;
			let even = idx * 2 + 2;
			drop_bytes.extend(sub_drop_u64(odd, odd + 1, true));
			let g = mock_mesh_group(&mut net, 0, even, None, (even & 0xff) as u8, true);
			net.tap(up, Do::Push { bytes: g, is_last: true });
		}
		net.tap(up, Do::Say { stream, bytes: drop_bytes, is_last: false });
		net.run();
	}
	assert_eq!(net.live(tap, 7).get(&3000).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }));
	assert!(net.is_dropped(tap, 7, 2999));
	net.assert_open();
	net.close();
}

/// R2 Finding 5: Cold concrete-bounded read upgrading to live fills any gap `[boundary, live_edge)` via `Past` if the
/// attached live line starts above `boundary`.
#[test]
fn cold_bounded_upgrade_fills_gap_above_boundary() {
	let (mut net, up, tap) = below_a_tap();
	// Reader 6 (`End::Latest`) opens a coalesced `[100, Latest)` lane on cold Relay 0; Reader 7 (`End::BeforeKey(105)`)
	// arrives while that lane is in flight and coalesces onto it.
	net.ask(tap, pull(6, Start::Key(100), End::Latest));
	net.ask(tap, pull(7, Start::Key(100), End::BeforeKey(105)));
	net.run();
	let first_stream = asked(&net, up);
	// Upstream answers the shared `End::Latest` lane (`sub_id = 0`) at `largest = 100` (`end = 101 < 105`) and delivers group 100.
	net.tap(up, Do::Say { stream: first_stream, bytes: sub_ok_u64(Some(100), Some(101), None, Some(100)), is_last: true });
	let g100 = mock_mesh_group(&mut net, 0, 100, Some(None), 100, true);
	net.tap(up, Do::Push { bytes: g100, is_last: true });
	net.run();

	// Reader 6 finishes `[100, 101)`; Reader 7 learned `end = 101 < stop = 105`, so Relay 0 upgrades Reader 7 to live
	// (`sub_id = 1`, with hint `Position(101, 0)`).
	assert_eq!(net.pulled(tap, 6), Some(vec![100]));
	let live_stream = net
		.notes(up)
		.iter()
		.filter_map(|it| match it {
			Note::Asked { stream } if *stream != first_stream => Some(*stream),
			_ => None,
		})
		.next()
		.expect("relay should open live upgrade subscription for [101, 105)");

	// Simulate upstream having moved on to `live_key = 103` (creating a `[101, 103)` gap above `boundary = 101`!).
	net.tap(up, Do::Say { stream: live_stream, bytes: sub_ok_u64(Some(103), None, None, Some(103)), is_last: false });
	for k in [103u64, 104, 105] {
		let g = mock_mesh_group(&mut net, 1, k, Some(Some(k - 1)), k as u8, true);
		net.tap(up, Do::Push { bytes: g, is_last: true });
	}
	net.run();

	// Relay 0 MUST have opened a gap pull (`sub_id = 2`) for `[101, 103)`; upstream serves 101 and 102 on it!
	let gap_stream = net
		.notes(up)
		.iter()
		.filter_map(|it| match it {
			Note::Asked { stream } if *stream != first_stream && *stream != live_stream => Some(*stream),
			_ => None,
		})
		.next()
		.expect("relay must pull [101, 103) gap after live upgrade started at 103");
	net.tap(up, Do::Say { stream: gap_stream, bytes: sub_ok_u64(Some(101), Some(103), None, Some(105)), is_last: true });
	let g101 = mock_mesh_group(&mut net, 2, 101, Some(Some(100)), 101, true);
	let g102 = mock_mesh_group(&mut net, 2, 102, Some(Some(101)), 102, true);
	net.tap(up, Do::Push { bytes: g101, is_last: true });
	net.tap(up, Do::Push { bytes: g102, is_last: true });
	net.run();

	assert_eq!(net.pulled(tap, 7), Some(vec![100, 101, 102, 103, 104]));
	assert_eq!(net.finished(tap, 7), Some((false, None, None)));
	net.assert_open();
	net.close();
}

/// R2 Findings 6 & 10: `Tracked::mark` merges adjacent ranges at `MAX_ACCOUNTED` capacity (16,384) without failing, and a
/// genuine overflow fails ONLY that single subscription instead of tearing down the entire session.
#[test]
fn pull_accounted_overflow_fails_single_subscription_not_session() {
	let (mut net, up, tap) = below_a_tap();
	// Sibling live subscription (`sub_id = 0`) on the same upstream session (must survive!).
	net.ask(tap, subscribe(1));
	net.run();
	let live_stream = asked(&net, up);
	net.tap(up, Do::Say { stream: live_stream, bytes: sub_ok_u64(Some(40_000), None, None, Some(40_000)), is_last: false });
	net.run();

	// Bounded pull [0, 40_000) to upstream (`sub_id = 1`).
	net.ask(tap, pull(2, Start::Key(0), End::BeforeKey(40_000)));
	net.run();
	let pull_stream = net
		.notes(up)
		.iter()
		.filter_map(|it| match it {
			Note::Asked { stream, .. } if *stream != live_stream => Some(*stream),
			_ => None,
		})
		.next()
		.expect("pull stream");
	net.tap(up, Do::Say { stream: pull_stream, bytes: sub_ok_u64(Some(0), Some(40_000), None, Some(40_000)), is_last: false });
	net.run();

	// Fill `Tracked::accounted` to exactly MAX_ACCOUNTED (16,384) disjoint ranges: [0,1), [2,3), ..., [32766,32767).
	for batch in 0..64u64 {
		let mut bytes = Vec::new();
		for offset in 0..256u64 {
			let k = (batch * 256 + offset) * 2;
			bytes.extend(sub_drop_u64(k, k + 1, true));
		}
		net.tap(up, Do::Say { stream: pull_stream, bytes, is_last: false });
		net.run();
	}
	// Send merging range [1, 2) at exact capacity (16,384) -> MUST merge [0,1) + [1,2) + [2,3) -> 16,383 and NOT fail!
	net.tap(up, Do::Say { stream: pull_stream, bytes: sub_drop_u64(1, 2, true), is_last: false });
	net.run();
	assert!(
		!net.log.iter().any(|it| it.contains("code: 18")),
		"merging adjacent range at MAX_ACCOUNTED must not reset pull with MalformedTrack (0x12)"
	);

	// Now push two more non-adjacent ranges to genuinely exceed MAX_ACCOUNTED (16,383 -> 16,384 -> 16,385 = overflow!).
	let mut overflow = sub_drop_u64(32_768, 32_769, true);
	overflow.extend(sub_drop_u64(32_770, 32_771, true));
	net.tap(up, Do::Say { stream: pull_stream, bytes: overflow, is_last: false });
	net.run();

	// Only pull_stream resets with MalformedTrack (0x12 = 18); the upstream session stays open and sibling live sub 1 survives!
	assert!(
		net.log.iter().any(|it| it.contains("code: 18")),
		"exceeding MAX_ACCOUNTED should reset only pull_stream with MalformedTrack (0x12)"
	);
	let g_live = mock_mesh_group(&mut net, 0, 40_000, Some(None), 42, true);
	net.tap(up, Do::Push { bytes: g_live, is_last: true });
	net.run();
	assert_eq!(net.live(tap, 1).get(&40_000).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }));
	net.assert_open();
	net.close();
}

/// R2 Finding 7: A transport-flow-controlled (`BlockStream`) live Group Stream MUST still reset immediately on both
/// `Max Delay` expiry and publisher retraction (`Op::Skip`).
#[test]
fn flow_controlled_group_stream_resets_on_max_delay_and_retraction() {
	// Part A: Max Delay expiry while stream is flow-control blocked.
	{
		let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
		net.group(1);
		net.frames(1, 2);
		let tap = viewer(&mut net, 0);
		let link = net.link_of(tap);
		let name = net.links[link].names[0];
		net.ask(tap, subscribe_full(7, Start::Latest, End::None, Mode::Payload, Order::Ascending, 0, Some(100)));
		net.flight(link, 0);
		let unis = net.pending_uni_streams(link, 1);
		assert_eq!(unis.len(), 1);
		let g1_stream = unis[0];
		net.run();
		// Flow-control block group 1's uni stream on the server while group 1 is still open.
		net.op(0, Op::BlockStream { link: name, stream: g1_stream ^ 1, blocked: true });
		net.frames(1, 1);
		// Publish newer group 2 and advance clock past max_delay (100ms).
		net.whole(2, 1);
		net.op(0, Op::Advance(150));
		net.run();

		assert!(net.drops(tap, 7).contains(&(1, 2, false)), "expired blocked group 1 must emit Retryable drop");
		assert!(
			net.log.iter().any(|it| it.contains(&format!("code: {TOO_FAR_BEHIND}"))),
			"expired blocked group 1 must reset with TOO_FAR_BEHIND: {:#?}",
			net.log
		);
		assert_eq!(net.live(tap, 7).get(&2).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }));
		net.op(0, Op::BlockStream { link: name, stream: g1_stream ^ 1, blocked: false });
		net.finish_group(1);
		net.run();
		net.assert_open();
		net.close();
	}

	// Part B: Publisher retraction (`Op::Skip`) while stream is flow-control blocked.
	{
		let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
		net.group(10);
		net.frames(10, 2);
		let tap = viewer(&mut net, 0);
		let link = net.link_of(tap);
		let name = net.links[link].names[0];
		net.ask(tap, subscribe_full(7, Start::Latest, End::None, Mode::Payload, Order::Ascending, 0, None));
		net.flight(link, 0);
		let unis = net.pending_uni_streams(link, 1);
		assert_eq!(unis.len(), 1);
		let g10_stream = unis[0];
		net.run();
		net.op(0, Op::BlockStream { link: name, stream: g10_stream ^ 1, blocked: true });
		net.frames(10, 1);
		net.op(0, Op::Skip { key: 10 });
		net.run();

		assert!(net.drops(tap, 7).contains(&(10, 11, true)), "retracted blocked group 10 must emit Permanent drop");
		assert!(
			net.log.iter().any(|it| it.contains(&format!("code: {SKIP}"))),
			"retracted blocked group 10 must reset with SKIP (0x3a): {:#?}",
			net.log
		);
		net.op(0, Op::BlockStream { link: name, stream: g10_stream ^ 1, blocked: false });
		net.run();
		net.assert_open();
		net.close();
	}
}

/// R2 Finding 12: Snapshot bounds (`End::Latest` / `End::BeforeLatest`) derive `Resolved End` from `largest` (`largest + 1`
/// / `largest`) and omit `Resolved Start` when the requested start exceeds `largest` (both `Mode::Info` and `Mode::Payload`).
#[test]
fn snapshot_end_derives_resolved_end_from_largest_and_omits_future_start() {
	let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 2);
	for key in 1..=5 {
		net.whole(key, 1);
	}
	net.run();
	let tap_local = viewer(&mut net, 0);
	let tap_relay = viewer(&mut net, 2);

	for tap in [tap_local, tap_relay] {
		// Mode::Info + End::Latest with Start::Key(100) > largest(5)
		net.ask(tap, info_probe(1, Start::Key(100), End::Latest, Order::Ascending));
		// Mode::Info + End::BeforeLatest with Start::Key(100) > largest(5)
		net.ask(tap, info_probe(2, Start::Key(100), End::BeforeLatest, Order::Ascending));
		// Mode::Payload + End::Latest with Start::Key(100) > largest(5)
		net.ask(tap, pull(3, Start::Key(100), End::Latest));
		// Mode::Payload + End::BeforeLatest with Start::Key(100) > largest(5)
		net.ask(tap, pull(4, Start::Key(100), End::BeforeLatest));
		net.run();

		assert_eq!(net.opened(tap, 1), Some((None, Some(6), None, Some(5))));
		assert_eq!(net.opened(tap, 2), Some((None, Some(5), None, Some(5))));
		assert_eq!(net.opened(tap, 3), Some((None, Some(6), None, Some(5))));
		assert_eq!(net.opened(tap, 4), Some((None, Some(5), None, Some(5))));
		for src in 1..=4 {
			assert_eq!(net.finished(tap, src), Some((false, None, None)));
		}
	}

	// End track and re-verify on Mode::Info (ended track).
	net.op(0, Op::Finish);
	net.run();
	net.ask(tap_relay, info_probe(5, Start::Key(100), End::Latest, Order::Ascending));
	net.run();
	assert_eq!(net.opened(tap_relay, 5), Some((None, Some(6), Some(6), Some(5))));
	assert_eq!(net.finished(tap_relay, 5), Some((true, Some(5), None)));
	net.assert_open();
	net.close();
}

/// R2 Finding 13: `Mode::Timing` with snapshot bounds (`End::Latest` and `End::BeforeLatest`) succeeds cleanly on both
/// local publishers and multi-hop relays (cold and warm) without failing `Unroutable`.
#[test]
fn timing_snapshot_latest_and_before_latest_succeed() {
	let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 2);
	for key in 1..=3 {
		net.whole(key, 3);
	}
	net.run();

	let tap_local = viewer(&mut net, 0);
	let tap_relay = viewer(&mut net, 2);

	// Test cold on local publisher (has_live = true) and cold on 2-hop relay, then warm with an active live timing sub.
	for (round, tap) in [(0, tap_local), (1, tap_relay)] {
		let id_latest = 10 + round * 10;
		let id_before = 11 + round * 10;
		net.ask(tap, subscribe_full(id_latest, Start::Key(1), End::Latest, Mode::Timing, Order::Ascending, 0, None));
		net.ask(tap, subscribe_full(id_before, Start::Key(1), End::BeforeLatest, Mode::Timing, Order::Ascending, 0, None));
		net.run();

		assert_eq!(net.opened(tap, id_latest), Some((Some(1), Some(4), None, Some(3))));
		assert_eq!(net.opened(tap, id_before), Some((Some(1), Some(3), None, Some(3))));
		assert_eq!(net.finished(tap, id_latest), Some((false, None, None)));
		assert_eq!(net.finished(tap, id_before), Some((false, None, None)));
		assert_eq!(count(net.notes(tap), |it| matches!(it, Note::Time { source, .. } if *source == id_latest)), 9);
		assert_eq!(count(net.notes(tap), |it| matches!(it, Note::Time { source, .. } if *source == id_before)), 6);
	}

	// Warm relay timing: open live timing subscription on relay 2, then ask snapshot End::Latest & End::BeforeLatest.
	net.ask(tap_relay, subscribe_full(50, Start::Latest, End::None, Mode::Timing, Order::Ascending, 0, None));
	net.run();
	net.ask(tap_relay, subscribe_full(51, Start::Key(1), End::Latest, Mode::Timing, Order::Ascending, 0, None));
	net.ask(tap_relay, subscribe_full(52, Start::Key(1), End::BeforeLatest, Mode::Timing, Order::Ascending, 0, None));
	net.run();
	assert_eq!(net.finished(tap_relay, 51), Some((false, None, None)));
	assert_eq!(net.finished(tap_relay, 52), Some((false, None, None)));
	assert_eq!(count(net.notes(tap_relay), |it| matches!(it, Note::Time { source: 51, .. })), 9);
	assert_eq!(count(net.notes(tap_relay), |it| matches!(it, Note::Time { source: 52, .. })), 6);
	net.assert_open();
	net.close();
}

/// R2 Finding 14: A concrete-bounded read `[5, 6)` of an open group `5` strictly behind `live_edge` (`8`) attaches to live
/// and streams group `5` to `GROUP_END` intact instead of truncating it through cache snapshot fallback.
#[test]
fn bounded_read_of_open_group_behind_live_edge_streams_to_end() {
	// Part A: 2-hop relay whose live line holds open group 5 and finished group 8 (live_edge = 8).
	{
		let mut net = chain(Track { max_age: Some(1 << 40), ..plain() }, 1);
		let live_viewer = viewer(&mut net, 1);
		net.group(5);
		net.frames(5, 2);
		net.ask(live_viewer, subscribe(1));
		net.run();
		net.whole(8, 1);
		net.run();

		// Bounded viewer asks for [5, 6) strictly behind live_edge = 8 while group 5 is still open.
		let bounded = viewer(&mut net, 1);
		net.ask(bounded, pull(7, Start::Key(5), End::BeforeKey(6)));
		net.run();
		assert_eq!(net.live(bounded, 7).get(&5).map(|s| (s.next, s.end)), Some((2, None)));
		assert_eq!(net.finished(bounded, 7), None, "bounded read must stay open while group 5 is still live");

		// Publisher finishes group 5 with 3 more frames -> bounded viewer gets ALL 5 frames + GROUP_END!
		net.frames(5, 3);
		net.finish_group(5);
		net.run();
		assert_eq!(net.live(bounded, 7).get(&5), Some(&Seen { first: 0, next: 5, end: Some(Finish::Whole { end_ts: None }) }));
		assert_eq!(net.finished(bounded, 7), Some((false, None, None)));
		net.assert_open();
		net.close();
	}

	// Part B: Cold local publisher with open group 5 and finished group 8 (live_edge = 8).
	{
		let mut net = Net::publisher(Track { max_age: Some(1 << 40), ..plain() });
		net.group(5);
		net.frames(5, 2);
		net.whole(8, 1);
		net.run();

		let bounded = viewer(&mut net, 0);
		net.ask(bounded, pull(7, Start::Key(5), End::BeforeKey(6)));
		net.run();
		assert_eq!(net.live(bounded, 7).get(&5).map(|s| (s.next, s.end)), Some((2, None)));
		assert_eq!(net.finished(bounded, 7), None);

		net.frames(5, 2);
		net.finish_group(5);
		net.run();
		assert_eq!(net.live(bounded, 7).get(&5), Some(&Seen { first: 0, next: 4, end: Some(Finish::Whole { end_ts: None }) }));
		assert_eq!(net.finished(bounded, 7), Some((false, None, None)));
		net.assert_open();
		net.close();
	}
}

/// R3 Finding 1: Reaching `MAX_LEDGER` (4,096) with disjoint `Prev::Unknown` historical groups on an open-ended
/// subscription MUST collapse only `[boundary, live_low)` and deliver ALL remaining historical groups without loss.
#[test]
fn open_ended_backfill_exceeding_max_ledger_delivers_all_groups() {
	let (mut net, up, tap) = below_a_tap();
	// Establish live line at live_key = 10_000 first so `boundary = 10_000` for the backfill subscription.
	net.ask(tap, subscribe(1));
	net.run();
	let live_stream = asked(&net, up);
	net.tap(up, Do::Say { stream: live_stream, bytes: sub_ok_u64(Some(10_000), None, None, Some(10_000)), is_last: false });
	net.run();

	// Open-ended subscription with backfill [0, 10_000) (`Start::Key(0), End::None`).
	net.ask(tap, subscribe_full(7, Start::Key(0), End::None, Mode::Payload, Order::Ascending, 0, None));
	net.run();
	let past_stream = net
		.notes(up)
		.iter()
		.filter_map(|it| match it {
			Note::Asked { stream } if *stream != live_stream => Some(*stream),
			_ => None,
		})
		.next()
		.expect("relay should open [0, 10_000) historical pull");
	net.tap(up, Do::Say { stream: past_stream, bytes: sub_ok_u64(Some(0), Some(10_000), None, Some(10_000)), is_last: false });
	net.run();

	// Deliver 4,500 disjoint even groups (0, 2, 4, ..., 8998) with `Prev::Unknown` (> MAX_LEDGER = 4,096!), interleaving
	// `Retryable` drops for odd keys (which do not merge `Work::ledger` while keeping receiver span accounting O(1)).
	for batch in 0..225u64 {
		let mut drops = Vec::new();
		for offset in 0..20u64 {
			let k = (batch * 20 + offset) * 2;
			let g = mock_mesh_group(&mut net, 1, k, None, (k & 0xff) as u8, true);
			net.tap(up, Do::Push { bytes: g, is_last: true });
			drops.extend(sub_drop_u64(k + 1, k + 2, false));
		}
		net.tap(up, Do::Say { stream: past_stream, bytes: drops, is_last: false });
		net.run();
	}
	net.tap(up, Do::Say { stream: past_stream, bytes: sub_drop_u64(9_000, 10_000, false), is_last: true });
	let g_live = mock_mesh_group(&mut net, 0, 10_000, None, 42, true);
	net.tap(up, Do::Push { bytes: g_live, is_last: true });
	net.run();

	let seen = net.live(tap, 7);
	assert_eq!(seen.len(), 4_501, "all 4,500 disjoint historical groups + live group 10,000 must arrive intact");
	for k in [0u64, 8_190, 8_192, 8_998, 10_000] {
		assert_eq!(seen.get(&k).and_then(|s| s.end), Some(Finish::Whole { end_ts: None }), "missing group {k}");
	}
	net.assert_open();
	net.close();
}

/// `Serve::deadline()` reports both `STOP_GRACE` for future-bounded subscriptions and strict `> max_delay`
/// deadlines for stalled sending streams, using the earliest `arrived_at` across all non-skipped later groups.
#[test]
fn serve_deadline_tracks_stop_grace_and_stalled_max_delay() {
	const BASE: u64 = 1_000_000_000_000; // Node::new starts clock at 1000s.

	// Part A: STOP_GRACE on a future-bounded subscription once live_key crosses `end` with an unproven gap (`Prev::Unknown`).
	{
		let (mut net, up, tap) = below_a_tap();
		// Establish an active live line at group 1 first.
		net.ask(tap, subscribe(1));
		net.run();
		let live_stream = asked(&net, up);
		net.tap(
			up,
			Do::Say {
				stream: live_stream,
				bytes: sub_ok(Some(1), None, None, Some(1)),
				is_last: false,
			},
		);
		net.tap(
			up,
			Do::Push {
				bytes: mesh_group_one_frame(0, 1, None, 1),
				is_last: true,
			},
		);
		net.run();

		// Now subscribe to future-bounded [1, 5): attaches to live line because live_key (1) < end (5).
		net.ask(tap, pull(7, Start::Key(1), End::BeforeKey(5)));
		net.run();
		let deadline_before = match &net.ends[0] {
			Peer::Node(node) => node.deadline(),
			_ => unreachable!(),
		};
		assert_eq!(deadline_before, None, "no STOP_GRACE deadline before live crosses end");

		// Advance clock by 100ms, then upstream sends group 5 with `Prev::Unknown` (leaving [2, 5) unproven!).
		net.op(0, Op::Advance(100));
		let g5_unknown = mock_mesh_group(&mut net, 0, 5, None, 5, true);
		net.tap(
			up,
			Do::Push {
				bytes: g5_unknown,
				is_last: true,
			},
		);
		net.run();
		let deadline_after = match &net.ends[0] {
			Peer::Node(node) => node.deadline(),
			_ => unreachable!(),
		};
		assert_eq!(
			deadline_after,
			Some(BASE + 1_100_000_000),
			"STOP_GRACE deadline must be now (1000.1s) + 1s = 1001.1s"
		);
		// Advancing past STOP_GRACE finishes the future-bounded subscription instead of hanging forever.
		net.op(0, Op::Advance(1_000));
		net.run();
		assert!(
			net.finished(tap, 7).is_some(),
			"future-bounded sub must finish after STOP_GRACE"
		);
		net.assert_open();
		net.close();
	}

	// Part B: Max Delay on a live sending stream uses strict `> delay` (+1ns) and earliest `arrived_at` above key.
	{
		let mut net = Net::publisher(plain());
		let tap = viewer(&mut net, 0);
		net.group(1);
		net.frames(1, 1);
		// Subscribe with max_delay = 500ms (500_000_000 ns).
		net.ask(
			tap,
			subscribe_full(
				8,
				Start::Key(1),
				End::None,
				Mode::Payload,
				Order::Ascending,
				0,
				Some(500),
			),
		);
		net.run();
		assert_eq!(net.live(tap, 8)[&1].next, 1);
		assert_eq!(net.live(tap, 8)[&1].end, None);

		// Open group 3 at t=BASE+200ms -> group 1 deadline = BASE + 200ms + 500ms + 1ns.
		net.op(0, Op::Advance(200));
		net.group(3);
		net.run();
		let d1 = match &net.ends[0] {
			Peer::Node(node) => node.deadline(),
			_ => unreachable!(),
		};
		assert_eq!(
			d1,
			Some(BASE + 700_000_001),
			"strict > delay deadline must be BASE + 200ms + 500ms + 1ns"
		);

		// Advance to BASE+700ms (exact equality, NOT > 500ms): group 1 must still be open!
		net.op(0, Op::Advance(500));
		net.run();
		assert_eq!(
			net.live(tap, 8)[&1].end,
			None,
			"group 1 must not expire at exact == max_delay"
		);

		// Advance by 1ms (BASE+701ms > BASE+700_000_001ns): group 1 must now be reset with TOO_FAR_BEHIND.
		net.op(0, Op::Advance(1));
		net.run();
		assert_eq!(
			net.live(tap, 8)[&1].end,
			Some(Finish::Cut),
			"group 1 must expire past max_delay"
		);
		net.assert_open();
		net.close();
	}
}

/// Outgoing bounded `SUBSCRIBE` arms `FIN_GRACE` (5s) once the control stream ends with unresolved groups,
/// exposes the deadline via `Session::deadline()`, and fails with `MalformedTrack` when elapsed instead of wedging.
#[test]
fn bounded_subscribe_post_fin_grace_deadline_and_timeout() {
	const BASE: u64 = 1_000_000_000_000;
	let (mut net, up, tap) = below_a_tap();
	// Downstream asks relay (node 0) for bounded pull [1, 3).
	net.ask(tap, pull(7, Start::Key(1), End::BeforeKey(3)));
	net.run();
	let stream = asked(&net, up);
	// Upstream sends SUBSCRIBE_OK { start: 1, end: 3, largest: 2 } + control FIN, and only group 1 (never sending group 2).
	net.tap(
		up,
		Do::Say {
			stream,
			bytes: sub_ok(Some(1), Some(3), None, Some(2)),
			is_last: true,
		},
	);
	net.tap(
		up,
		Do::Push {
			bytes: mesh_group_one_frame(0, 1, None, 0xaa),
			is_last: true,
		},
	);
	net.run();

	// Relay must still be waiting for group 2 and expose the 5s FIN_GRACE deadline.
	assert_eq!(net.finished(tap, 7), None);
	assert_eq!(net.ended(tap, 7), None);
	let grace = match &net.ends[0] {
		Peer::Node(node) => node.deadline(),
		_ => unreachable!(),
	};
	assert_eq!(
		grace,
		Some(BASE + 5_000_000_000),
		"relay must expose 5s FIN_GRACE deadline after control FIN"
	);

	// Advancing 4999ms does NOT trip the grace timer yet (only the original upstream request exists).
	net.op(0, Op::Advance(4_999));
	net.run();
	let asked_before = count(net.notes(up), |n| matches!(n, Note::Asked { .. }));
	assert_eq!(asked_before, 1, "grace must not fire before 5s");
	assert_eq!(net.finished(tap, 7), None);

	// Advancing the final 1ms trips FIN_GRACE -> upstream pull fails with MalformedTrack, freeing the
	// Coalescer lane so the relay immediately opens a fresh retry pull for the missing group 2!
	net.op(0, Op::Advance(1));
	net.run();
	let asked_after = count(net.notes(up), |n| matches!(n, Note::Asked { .. }));
	assert_eq!(
		asked_after, 2,
		"FIN_GRACE expiry must fail the wedged pull and retry group 2"
	);
	let retry_stream = asked(&net, up);
	assert_ne!(retry_stream, stream);
	// Upstream drops [2, 3) on the retry -> downstream bounded pull finishes cleanly instead of wedging forever.
	let retry_body = [sub_ok(Some(2), Some(3), None, Some(2)), sub_drop(2, 3, false)].concat();
	net.tap(
		up,
		Do::Say {
			stream: retry_stream,
			bytes: retry_body,
			is_last: true,
		},
	);
	net.run();
	assert!(
		net.finished(tap, 7).is_some(),
		"downstream bounded pull must complete cleanly after retry"
	);
	net.assert_open();
	net.close();
}

#[test]
fn post_fin_grace_tracks_each_readable_lane() {
	for lanes in [1, 2, 32] {
		check_progress(lanes);
	}
}

fn check_progress(lanes: u8) {
	const BASE: u64 = 1_000_000_000_000;
	let (mut net, up, tap) = below_a_tap();
	net.ask(tap, pull(7, Start::Key(1), End::BeforeKey(34)));
	net.run();
	let stream = asked(&net, up);
	net.tap(
		up,
		Do::Say {
			stream,
			bytes: sub_ok(Some(1), Some(34), None, Some(33)),
			is_last: true,
		},
	);
	net.run();
	// The 32nd open group applies Pause::Opens. Already open lanes can still progress.
	let mut lane = 0;
	for key in 1..=lanes {
		let mut group = mesh_group_one_frame(0, key, Some(key - 1), 42);
		group.truncate(group.len() - 2); // The frame payload and GROUP_END have yet to come.
		lane = net.ask(
			up,
			Do::Push {
				bytes: group,
				is_last: false,
			},
		);
		net.run();
	}
	let deadline = |net: &Net| match &net.ends[0] {
		Peer::Node(node) => node.deadline(),
		_ => unreachable!(),
	};
	assert_eq!(deadline(&net), Some(BASE + 5_000_000_000));
	net.op(0, Op::Advance(4_000));
	net.tap(
		up,
		Do::Say {
			stream: lane,
			bytes: vec![42],
			is_last: false,
		},
	);
	net.run();
	// Renew only the lane that made progress. Its siblings still owe their payload.
	let due = if lanes == 1 { 9_000 } else { 5_000 };
	assert_eq!(deadline(&net), Some(BASE + due * 1_000_000));
	net.op(0, Op::Advance(due - 4_001));
	net.run();
	assert_eq!(count(net.notes(up), |n| matches!(n, Note::Asked { .. })), 1);
	net.op(0, Op::Advance(1));
	net.run();
	assert_eq!(count(net.notes(up), |n| matches!(n, Note::Asked { .. })), 2);
	net.assert_open();
	net.close();
}

#[test]
fn expired_groups_reset_before_subscribe_credit_returns() {
	let mut net = Net::publisher(plain());
	net.group(1);
	net.frames(1, 1);
	let tap = viewer(&mut net, 0);
	let link = net.links[net.link_of(tap)].names[0];
	let stream = net.ask(
		tap,
		subscribe_full(
			7,
			Start::Latest,
			End::None,
			Mode::Payload,
			Order::Ascending,
			0,
			Some(100),
		),
	) ^ 1;
	net.run();
	assert_eq!(net.live(tap, 7)[&1].next, 1);
	net.op(
		0,
		Op::BlockStream {
			link,
			stream,
			blocked: true,
		},
	);
	net.whole(2, 1);
	net.op(0, Op::Advance(101));
	net.run();
	assert_eq!(net.live(tap, 7)[&1].end, Some(Finish::Cut));
	assert!(net.drops(tap, 7).is_empty());
	net.op(
		0,
		Op::BlockStream {
			link,
			stream,
			blocked: false,
		},
	);
	net.run();
	assert_eq!(net.drops(tap, 7), [(1, 2, false)]);
	net.assert_open();
	net.close();
}

/// A reader whose own control stream is full can't take a stream, so it leaves that to the next one in line.
#[test]
fn a_reader_with_a_full_control_stream_yields_its_place() {
	let mut net = Net::publisher(Track {
		max_age: Some(1 << 40),
		..plain()
	});
	let tap = viewer(&mut net, 0);
	let link = net.link_of(tap);
	let name = net.links[link].names[0];
	// Two are for control, which leaves one for groups.
	net.op(
		0,
		Op::SetUniLimit {
			link: name,
			limit: Some(3),
		},
	);
	let ask = |source, priority| subscribe_full(source, Start::Latest, End::None, Mode::Payload, Order::Ascending, priority, None);
	let high = net.ask(tap, ask(1, 10));
	net.ask(tap, ask(2, -10));
	net.run();
	// The first one gets the only stream, and wants it again for the next group.
	net.whole(1, 1);
	let held = net.pending_uni_streams(link, 1);
	assert_eq!(held.len(), 1);
	net.links[link].held_streams[1].extend(&held);
	net.whole(2, 1);
	net.run();
	let is_whole = |net: &Net, source, key| net.live(tap, source).get(&key).is_some_and(|it| it.end.is_some());
	assert!(!is_whole(&net, 2, 1));
	let block = |net: &mut Net, blocked| {
		net.op(
			0,
			Op::BlockStream {
				link: name,
				stream: high ^ 1,
				blocked,
			},
		);
	};
	block(&mut net, true);
	net.links[link].held_streams[1].clear();
	net.run();
	assert!(is_whole(&net, 1, 1) && !is_whole(&net, 1, 2));
	assert!(is_whole(&net, 2, 1) && is_whole(&net, 2, 2), "{:#?}", net.log);
	block(&mut net, false);
	net.run();
	assert!(is_whole(&net, 1, 2));
	net.assert_open();
	net.close();
}

/// A subscription with as many open streams as it may have can't take another, so it leaves that to the next one in line.
#[test]
#[cfg_attr(miri, ignore = "opens two hundred streams")]
fn a_reader_with_all_its_streams_yields_its_place() {
	let mut net = Net::publisher(Track {
		max_age: Some(1 << 40),
		..plain()
	});
	for key in 1..=150 {
		net.whole(key, 1);
	}
	let tap = viewer(&mut net, 0);
	let link = net.link_of(tap);
	let name = net.links[link].names[0];
	// Two are for control, 70 for live groups and 140 for older ones.
	net.op(
		0,
		Op::SetUniLimit {
			link: name,
			limit: Some(212),
		},
	);
	let hold = |net: &mut Net| {
		let streams = net.pending_uni_streams(link, 1);
		net.links[link].held_streams[1].extend(&streams);
		streams.len()
	};
	net.ask(
		tap,
		subscribe_full(1, Start::Key(1), End::None, Mode::Payload, Order::Ascending, 10, None),
	);
	net.flight(link, 0);
	// The live edge, and as many older ones as there may be. One more waits.
	assert_eq!(hold(&mut net), 141);
	// That leaves fewer than 64 for live groups, so none for an older one.
	for key in 151..=205 {
		net.whole(key, 1);
	}
	assert_eq!(hold(&mut net), 196);
	net.ask(
		tap,
		subscribe_full(2, Start::Key(1), End::BeforeKey(2), Mode::Payload, Order::Ascending, -10, None),
	);
	net.run();
	assert_eq!(net.pulled(tap, 2), None);
	// One of the older ones is through.
	let first = *net.links[link].held_streams[1].iter().nth(1).unwrap();
	net.links[link].held_streams[1].remove(&first);
	net.run();
	assert_eq!(net.pulled(tap, 2), Some(vec![1]));
	net.links[link].held_streams[1].clear();
	net.run();
	net.assert_open();
	net.close();
}
