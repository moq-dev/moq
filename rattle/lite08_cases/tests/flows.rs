//! What sessions do for each other, over one hop and over several.
#![cfg(not(miri))]

mod net;

use lite08_cases::{Change, Cut, Did, Do, End, Finish, In, Msg, Note, Op, Order, Piece, Reply, Span, Start, State, Track};
use net::*;

fn span(from: Start, end: End) -> Span {
	Span { from, end, order: Order::Ascending }
}

fn fetch(fetch: u64, span: Span) -> Do {
	Do::Fetch { fetch, path: "cam".into(), track: "video".into(), span, is_probe: false, timing: false }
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
	net.ask(tap, fetch(8, span(Start::Key(1), End::Before(2))));
	let link = net.link_of(tap);
	net.flight(link, 0);
	net.assert_open();
	// Nothing goes out until the credential is decided, whatever came.
	assert!(!net.notes(tap).iter().any(|it| matches!(it, Note::Opened { .. } | Note::Group { .. })));
	net.allow(tap, true);
	net.flight(link, 1);
	net.assert_open();
	assert_eq!(net.live(tap, 7)[&2].next, 1);
	assert_eq!(net.fetched(tap, 8), Some(vec![1]), "{:#?}", net.log);
	assert!(net.notes(tap).iter().any(|it| matches!(it, Note::Granted { verdict: Some(_), .. })));
	assert!(net.notes(tap).iter().any(|it| matches!(it, Note::Heard(_))));
	net.finish_group(2);
	net.op(0, Op::Finish);
	net.run();
	assert!(net.notes(tap).iter().any(|it| matches!(it, Note::Finish { source: 7, last_key: Some(2), .. })));
	net.close();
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
	// The same of the past.
	let past = net.ask(tap, fetch(8, span(Start::Key(1), End::Before(2))));
	net.run();
	assert_eq!(net.fetched(tap, 8), Some(vec![1]));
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
	let got: Vec<_> = net.notes(tap).iter().filter_map(|it| match it {
		Note::Datagram { source: 7, piece } => Some(piece.clone()),
		_ => None,
	}).collect();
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
	let Do::Subscribe { source, path, track, start, priority, max_delay, .. } = subscribe(7) else { unreachable!() };
	net.ask(tap, Do::Subscribe { source, path, track, start, priority, max_delay, timing: true });
	net.run();
	let before = net.bytes[1];
	net.group(1);
	for index in 0..20 {
		net.frame(1, piece(1, index, 1000));
	}
	net.finish_group(1);
	net.run();
	let times: Vec<_> = net.notes(tap).iter().filter_map(|it| match it {
		Note::Time { source: 7, key: 1, delta } => Some(*delta),
		_ => None,
	}).collect();
	assert_eq!(times.len(), 20);
	assert!(net.bytes[1] - before < 1000, "a payload went to a relay");
	assert_eq!(count(net.notes(tap), |it| matches!(it, Note::Frame { .. })), 0);

	// The same of the past, before and after the content is there.
	let timed = |id| Do::Fetch {
		fetch: id,
		path: "cam".into(),
		track: "video".into(),
		span: span(Start::Key(1), End::Before(2)),
		is_probe: false,
		timing: true,
	};
	net.ask(tap, timed(8));
	net.run();
	assert!(net.bytes[1] - before < 2000, "a payload went to a relay");
	net.ask(tap, fetch(9, span(Start::Key(1), End::Before(2))));
	net.run();
	assert!(net.bytes[1] - before > 20_000, "{:#?}", net.log);
	assert_eq!(net.fetched(tap, 9), Some(vec![1]));
	net.ask(tap, timed(10));
	net.run();
	for id in [8, 10] {
		let sizes = net.notes(tap).iter().find_map(|it| match it {
			Note::Group { fetch, pieces, .. } if *fetch == id => Some((pieces.len(), pieces.iter().map(|it| it.bytes.len()).sum::<usize>())),
			_ => None,
		});
		assert_eq!(sizes, Some((20, 0)), "fetch {id}");
	}
	net.assert_open();
	net.close();
}

/// A fetch of no groups says where its range is, for a live edge and for a time, and brings none.
#[test]
fn a_fetch_of_no_groups_resolves() {
	let mut net = chain(plain(), 2);
	let tap = viewer(&mut net, 2);
	for key in [1, 2, 3, 7] {
		net.whole(key, 2);
	}
	net.run();
	for (id, from, start) in [(8, Start::LiveBack(0), 7), (9, Start::Time(3), 3), (10, Start::Key(2), 2)] {
		let what = Do::Fetch {
			fetch: id,
			path: "cam".into(),
			track: "video".into(),
			span: span(from, End::Latest),
			is_probe: true,
			timing: false,
		};
		net.ask(tap, what);
		net.run();
		let found = net.notes(tap).iter().find_map(|it| match it {
			Note::Resolved { fetch, start, .. } if *fetch == id => Some(*start),
			_ => None,
		});
		assert_eq!(found, Some(Some(start)), "fetch {id} in {:#?}", net.log);
		assert_eq!(net.fetched(tap, id), Some(vec![]));
	}
	net.assert_open();
	net.close();
}

/// Three relays each think that the next has the broadcast (#13406). The first to see itself in a path resets with CANCELLED,
/// nobody waits forever, and what asked is told that there is no way.
#[test]
fn a_loop_of_three_relays_ends() {
	for what in [subscribe(7), listen(7), fetch(7, span(Start::Key(1), End::Latest))] {
		let mut net = Net::new();
		for name in 1..=3 {
			net.node(name, 1 << 20);
		}
		for (a, b) in [(0, 1), (1, 2), (2, 0)] {
			net.mesh((a, a as u64 + 1), (b, b as u64 + 1));
		}
		net.run();
		let tap = viewer(&mut net, 0);
		// The mesh would find the loop by itself, but the request is faster.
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
			Note::Fetched { fetch: 7, is_failed } => *is_failed,
			_ => false,
		});
		assert_eq!(over, 1, "{what:?}: {:#?}", net.log);
		net.are_routes_held = false;
		net.run();
		net.assert_open();
		net.close();
	}
}

/// The relay that the live track comes through leaves, or its connection is lost, in the middle of a group. The rest of it comes
/// the other way, from the frame that is next.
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
			// Frames of the live track come to the last relay on one of its connections.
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
	// Nor may it ask again, until it may.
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
		for what in [subscribe(7), listen(8), fetch(9, span(Start::Key(1), End::Latest)), from(10, Some((2, 1)))] {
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
		net.ask(tap, fetch(8, span(Start::Key(1), End::Before(2))));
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
		assert_eq!(net.fetched(tap, 8), Some(vec![1]), "seed {seed}");
		let is_end = |it: &Note| matches!(it, Note::Finish { source: 7, last_key: Some(3), .. });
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
		// Only a track with an ext may have groups that begin without one and have one later on.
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
		// These compare each frame with what was made.
		let live = net.live(tap, 7);
		assert!(live.len() >= 3 && live.values().all(|it| it.next == 3), "{live:?}");
		net.ask(tap, fetch(8, span(Start::Key(1), End::Latest)));
		net.run();
		assert_eq!(net.fetched(tap, 8), Some(live.into_keys().collect()));
		net.assert_open();
		net.close();
	}
}

/// Whoever only asks where a span is gets that without a payload on any hop, even where nobody has the track yet.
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
		(Start::Key(15), End::Before(35), Order::Ascending, (15, 35)),
	];
	for (id, (from, end, order, at)) in (20..).zip(cases) {
		let (path, track) = ("cam".into(), "video".into());
		net.ask(tap, Do::Fetch { fetch: id, path, track, span: Span { from, end, order }, is_probe: true, timing: false });
		net.run();
		let found = net.notes(tap).iter().find_map(|it| match it {
			Note::Resolved { fetch, start, end } if *fetch == id => Some((*start, *end)),
			_ => None,
		});
		assert_eq!(found, Some((Some(at.0), Some(at.1))), "{from:?} to {end:?}");
		assert_eq!(net.fetched(tap, id), Some(vec![]));
	}
	for end in [1, 2] {
		assert!(net.bytes[end] - before[end] < 1000, "a payload went to {end}");
	}
	// The same holds for where a fetch from the end on starts, which then brings each group once.
	let last = Span { from: Start::Time(35), end: End::Latest, order: Order::Descending };
	let stream = net.ask(tap, fetch(30, last));
	net.tap(tap, Do::Measure { bitrate: 1 });
	net.run();
	assert_eq!(net.fetched(tap, 30), Some(vec![40, 30]));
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
	// Each has an epoch of its own, by which the other client tells them apart.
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
	// Its number was used all the same, so it can be taken back.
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
	net.tap(tap, Do::Update { stream, priority: 9, max_delay: Some(50), refresh: Some(4) });
	net.run();
	let ranks: Vec<_> = net.log.iter().filter(|it| it.contains("ranks") && it.contains("subscriber: 9")).collect();
	assert!(ranks.iter().any(|it| it.starts_with("2 ")), "{:#?}", net.log);
	let asked = |net: &mut Net| match net.op(0, Op::Usage) {
		Reply::Usage { asked, .. } => asked,
		other => panic!("{other:?}"),
	};
	assert_eq!(asked(&mut net), None, "that group is there");
	net.tap(tap, Do::Update { stream, priority: 9, max_delay: Some(50), refresh: Some(5) });
	net.run();
	assert_eq!(asked(&mut net), Some(5));
	net.assert_open();
	net.close();
}

/// Two fetches at once come through different relays, and each says its own.
#[test]
fn each_fetch_says_its_own_path() {
	let mut net = diamond(plain());
	for key in 1..=4 {
		net.whole(key, 2);
	}
	let tap = net.relay_tap((3, 4), 50);
	net.run();
	let part = |id, from| fetch(id, span(Start::Key(from), End::Before(from + 1)));
	// The answer of the first one waits.
	let first = net.ask(tap, part(8, 1));
	let link = loop {
		let next = net.ready()[0];
		// It goes to one of the relays in the middle.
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
	assert_eq!((net.fetched(tap, 8), net.fetched(tap, 9)), (Some(vec![1]), Some(vec![3])));
	// Nothing is left of streams that are over.
	assert!(matches!(net.op(3, Op::Usage), Reply::Usage { paths: 0, fetches: 0, .. }));
	net.close();
}

/// A relay below a tap that plays its upstream, and a client of that relay.
fn below_a_tap() -> (Net, usize, usize) {
	let mut net = Net::new();
	net.node(1, 1 << 20);
	let up = net.relay_tap((0, 1), 50);
	net.run();
	// The tap has a part in the mesh, whose links aren't here.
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

/// What a tap was told of a fetch that it doesn't get, by key.
fn missing(net: &Net, tap: usize, id: u64) -> Vec<(u64, u64, bool)> {
	let mut all: Vec<_> = net.notes(tap).iter().filter_map(|it| match it {
		Note::Missing { fetch, start, end, is_gone } if *fetch == id => Some((*start, *end, *is_gone)),
		_ => None,
	}).collect();
	all.sort();
	all
}

/// A relay hears of holes before it knows with which group the span starts. Only those before that one aren't of the span.
#[test]
fn a_hole_before_the_first_group_hides_no_other() {
	const FETCH_OK: [u8; 13] = [2, 11, 128, 0, 131, 232, 0, 0, 0, 1, 15, 0, 0];
	const LOST: [&[u8]; 2] = [&[1, 3, 0, 10, 1], &[1, 3, 12, 13, 1]];
	// Groups 10, 11 and 13, each of one frame with one byte.
	const GROUPS: [&[u8]; 3] = [
		&[0, 3, 10, 1, 0, 3, 7, 0, 1],
		&[0, 4, 11, 2, 10, 0, 3, 7, 0, 1],
		&[0, 4, 13, 2, 12, 0, 3, 7, 0, 1],
	];
	let (mut net, up, tap) = below_a_tap();
	net.ask(tap, fetch(8, Span { from: Start::LiveBack(100), end: End::Latest, order: Order::Ascending }));
	net.run();
	let stream = asked(&net, up);
	let bytes = [&FETCH_OK[..], LOST[0], GROUPS[0], GROUPS[1], LOST[1], GROUPS[2]].concat();
	net.tap(up, Do::Say { stream, bytes, is_last: true });
	net.run();
	assert!(net.notes(tap).iter().any(|it| matches!(it, Note::Resolved { fetch: 8, start: Some(10), end: Some(14) })), "{:#?}", net.log);
	assert_eq!(missing(&net, tap, 8), [(12, 13, true)], "{:#?}", net.log);
	net.assert_open();
	net.close();
}

/// A relay's upstream says what it won't send of a track's timing, and gives up in the middle of an answer. Whoever asked the relay
/// gets to know both.
#[test]
fn a_relay_hands_on_what_is_missing() {
	const OK: [u8; 11] = [0, 9, 128, 0, 131, 232, 0, 0, 0, 2, 0];
	const FETCH_OK: [u8; 13] = [2, 11, 128, 0, 131, 232, 0, 0, 0, 2, 6, 0, 0];
	let (mut net, up, tap) = below_a_tap();
	let Do::Subscribe { source, path, track, start, priority, max_delay, .. } = subscribe(7) else { unreachable!() };
	net.ask(tap, Do::Subscribe { source, path, track, start, priority, max_delay, timing: true });
	net.run();
	let stream = asked(&net, up);
	assert_ne!(net.tap(up, Do::Say { stream, bytes: OK.to_vec(), is_last: false }), Did::Refused);
	net.run();
	// Groups 3 and 4 never come.
	net.tap(up, Do::Say { stream, bytes: vec![2, 2, 3, 5], is_last: false });
	net.run();
	assert!(net.is_dropped(tap, 7, 3) && net.is_dropped(tap, 7, 4), "{:#?}", net.log);
	assert!(!net.is_dropped(tap, 7, 5));

	net.ask(tap, fetch(8, span(Start::Key(1), End::Before(5))));
	net.run();
	let stream = asked(&net, up);
	net.tap(up, Do::Say { stream, bytes: [&FETCH_OK[..], &[0, 3, 1]].concat(), is_last: true });
	net.run();
	assert_eq!(missing(&net, tap, 8), [(1, 5, true)], "{:#?}", net.log);
	net.assert_open();
	net.close();
}

/// Across two real moq-lite-08 / kixel-00 relays:
/// - a clean bare FIN delivers every frame via plain FIN (`Finish::Closed`) without resetting, while both relay caches store
///   `Cut::Truncated` and late fetches still ask upstream;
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

	// Late fetch on Relay B for group 1 must still reach upstream (publisher node 0) instead of hitting Cut::Truncated locally.
	let log_before = net.log.len();
	net.ask(tap, fetch(8, span(Start::Key(1), End::Before(2))));
	net.run();
	assert_eq!(net.fetched(tap, 8), Some(vec![1]));
	assert!(
		net.log[log_before..].iter().any(|it| it.starts_with("0 from 2: Open {")),
		"late fetch for Cut::Truncated group must reach upstream: {:#?}",
		&net.log[log_before..]
	);

	// Group 2: upstream opens group 2, delivers 5 complete frames through both relays to Tap, then resets cleanly between frames.
	let before_g2 = net.log.len();
	net.group(2);
	net.frames(2, 5);
	net.run();
	assert_eq!(net.live(tap, 7)[&2], Seen { first: 0, next: 5, end: None });

	// Find the unidirectional group stream opened from publisher (0) to Relay A (1) for group 2.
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
