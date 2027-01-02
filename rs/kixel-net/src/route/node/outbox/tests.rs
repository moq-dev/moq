use super::*;
use crate::route::node::Attr;

const ORIGIN: NodeName = NodeName {
	relay: crate::NodeId::new(9).unwrap(),
	marked: false,
};
const FAR: NodeName = NodeName {
	relay: crate::NodeId::new(7).unwrap(),
	marked: false,
};

impl Outbox {
	/// Queue `batch` as the router's next flush.
	fn flushed(&mut self, batch: impl IntoIterator<Item = Queued<crate::Identity, Attr>>) {
		let flush = self.flush + 1;
		for queued in batch {
			self.push(queued, flush);
		}
	}
}

/// An outbox that coalesces from the first change.
fn eager() -> Outbox {
	Outbox {
		eager: true,
		..Outbox::default()
	}
}

fn hop(relay: u64, session: u64) -> Hop {
	Hop {
		node: NodeName::new(crate::NodeId::new(relay).unwrap()),
		session,
	}
}

fn offer(path: &[Hop]) -> Offer {
	Offer {
		min_rtt: None,
		path: path.into(),
		draining: false,
		priority: 0,
		cost: path.len() as u64,
		marked: false,
	}
}

fn cast(path: &str) -> Broadcast {
	(Path::new(path).unwrap(), "i".parse().unwrap())
}

fn live(epoch: u64, unavailable: bool) -> Change {
	Change::Live(Claim {
		min_rtt: None,
		hops: None,
		item: Attr::new(epoch),
		cost: 0,
		priority: 0,
		draining: false,
		unavailable,
		chain: Vec::new(),
		marked: false,
	})
}

fn queued(msg: Msg, existed: &[bool]) -> Queued<crate::Identity, Attr> {
	Queued {
		msg,
		existed: crate::route::relay::Held::Each(existed.into()),
		clear: Clear::None,
	}
}

fn route(outbox: &mut Outbox, offer: Option<Offer>, existed: bool) {
	outbox.flushed([queued(Msg::Route { origin: ORIGIN, offer }, &[existed])]);
}

fn claims(outbox: &mut Outbox, changes: Vec<(Broadcast, Change)>, existed: &[bool], floor: Rev) {
	outbox.flushed([update(ORIGIN, changes, existed, floor)]);
}

fn sent(outbox: &mut Outbox) -> Vec<Msg> {
	std::iter::from_fn(|| outbox.pop()).collect()
}

/// An outbox whose peer holds the route `path` to [`ORIGIN`], and its claims of `held`.
fn holding(path: &[Hop], held: &[&str]) -> Outbox {
	let mut outbox = eager();
	route(&mut outbox, Some(offer(path)), false);
	let changes: Vec<_> = held.iter().map(|path| (cast(path), live(1, false))).collect();
	let existed = vec![false; changes.len()];
	claims(&mut outbox, changes, &existed, 1);
	sent(&mut outbox);
	outbox
}

#[test]
fn a_second_dead_on_a_route_the_first_ended_is_dropped() {
	let path = [hop(9, 0), hop(5, 1), hop(1, 2)];
	let mut outbox = holding(&path, &[]);
	// The first names a session the route crosses; the router offers it again around it,
	// then names another session the route it held crossed.
	outbox.flushed([queued(Msg::Dead { hop: path[1], far: FAR }, &[])]);
	let around = offer(&[hop(9, 0), hop(6, 1), hop(1, 3)]);
	route(&mut outbox, Some(around.clone()), true);
	outbox.flushed([queued(Msg::Dead { hop: path[2], far: FAR }, &[])]);
	let msgs = sent(&mut outbox);
	assert_eq!(
		msgs,
		[
			Msg::Dead { hop: path[1], far: FAR },
			Msg::Route {
				origin: ORIGIN,
				offer: Some(around)
			},
		]
	);
	assert!(outbox.is_empty());
}

#[test]
fn a_dead_naming_no_route_the_peer_holds_is_never_queued() {
	let mut outbox = eager();
	// The route naming it is still queued, so it would reach the peer after the notice.
	route(&mut outbox, Some(offer(&[hop(9, 0), hop(1, 1)])), false);
	outbox.flushed([queued(
		Msg::Dead {
			hop: hop(1, 1),
			far: FAR,
		},
		&[],
	)]);
	outbox.flushed([queued(
		Msg::Dead {
			hop: hop(4, 4),
			far: FAR,
		},
		&[],
	)]);
	assert_eq!(outbox.pending(), 1, "only the route");
}

/// However its floor compares, a route withdrawn and offered again ends at the peer first,
/// so the peer drops its copy as the router assumed, and the new copy starts from it.
#[test]
fn a_withdrawn_route_offered_again_ends_first() {
	let path = [hop(9, 0), hop(1, 1)];
	for floor in [0, 1, 5] {
		let mut outbox = holding(&path, &["a"]);
		route(&mut outbox, None, true);
		let again = offer(&path);
		route(&mut outbox, Some(again.clone()), false);
		claims(&mut outbox, vec![(cast("b"), live(2, false))], &[false], floor);
		assert_eq!(
			sent(&mut outbox),
			[
				Msg::Route {
					origin: ORIGIN,
					offer: None
				},
				Msg::Route {
					origin: ORIGIN,
					offer: Some(again)
				},
				Msg::Claims {
					origin: ORIGIN,
					changes: vec![(cast("b"), live(2, false))],
					floor
				},
			],
			"floor {floor}"
		);
	}
}

#[test]
fn a_route_that_never_reached_the_peer_is_never_sent() {
	let mut outbox = eager();
	route(&mut outbox, Some(offer(&[hop(9, 0), hop(1, 1)])), false);
	claims(&mut outbox, vec![(cast("a"), live(1, false))], &[false], 1);
	route(&mut outbox, None, true);
	assert!(outbox.is_empty());
	assert_eq!(sent(&mut outbox), []);
}

/// Changes that cancel out still carry the floor, which outranks an older copy; with no
/// new floor nothing is sent.
#[test]
fn cancelled_claims_still_advance_the_floor() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &[]);
	claims(&mut outbox, vec![(cast("a"), live(1, false))], &[false], 2);
	claims(&mut outbox, vec![(cast("a"), Change::Ended)], &[true], 3);
	assert_eq!(
		sent(&mut outbox),
		[Msg::Claims {
			origin: ORIGIN,
			changes: Vec::new(),
			floor: 3
		}]
	);
	assert_eq!(sent(&mut outbox), []);
}

/// A claim that ended, started again, then was lost is lost to the peer, never ended.
#[test]
fn the_latest_removal_reason_wins() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["a"]);
	claims(&mut outbox, vec![(cast("a"), Change::Ended)], &[true], 2);
	claims(&mut outbox, vec![(cast("a"), live(2, false))], &[false], 3);
	claims(&mut outbox, vec![(cast("a"), Change::Lost)], &[true], 4);
	assert_eq!(
		sent(&mut outbox),
		[Msg::Claims {
			origin: ORIGIN,
			changes: vec![(cast("a"), Change::Lost)],
			floor: 4
		}]
	);
}

/// What was queued before a marker goes before it, and nothing after it joins it.
#[test]
fn markers_keep_their_place() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &[]);
	claims(&mut outbox, vec![(cast("a"), live(1, false))], &[false], 2);
	outbox.flushed([queued(Msg::Edited, &[])]);
	claims(&mut outbox, vec![(cast("a"), live(2, false))], &[true], 3);
	outbox.flushed([queued(Msg::Synced(Path::empty()), &[])]);
	let claim = |epoch, floor| Msg::Claims {
		origin: ORIGIN,
		changes: vec![(cast("a"), live(epoch, false))],
		floor,
	};
	assert_eq!(
		sent(&mut outbox),
		[claim(1, 2), Msg::Edited, claim(2, 3), Msg::Synced(Path::empty())]
	);
}

/// A run first announced while available and then unavailable is told available first,
/// since a neighbour never takes a run it was first told unavailable.
#[test]
fn a_run_is_told_available_before_unavailable() {
	let mut outbox = eager();
	let announce = |outbox: &mut Outbox, change, existed| {
		let changes = vec![(cast("a"), change)];
		outbox.flushed([queued(Msg::Announce { changes }, &[existed])]);
	};
	announce(&mut outbox, live(1, false), false);
	announce(&mut outbox, live(1, true), true);
	let told = |change| Msg::Announce {
		changes: vec![(cast("a"), change)],
	};
	assert_eq!(sent(&mut outbox), [told(live(1, false)), told(live(1, true))]);
	// A new run first seen unavailable is sent as it is: the neighbour lets the old one go.
	announce(&mut outbox, live(2, true), true);
	assert_eq!(sent(&mut outbox), [told(live(2, true))]);
}

/// A claim an edit dropped that ended before it was sent again is announced and ended,
/// however far the peer fell behind and whatever is dropped or starts after it.
#[test]
fn a_dropped_claim_that_ends_is_told_and_ended() {
	let told = |change| Msg::Announce {
		changes: vec![(cast("a"), change)],
	};
	let again = |epoch, unavailable| Queued {
		existed: crate::route::relay::Held::Dropped,
		..queued(told(live(epoch, unavailable)), &[])
	};
	let gone = |change| queued(told(change), &[true]);
	let synced = || queued(Msg::Synced(Path::empty()), &[]);
	let edited = || Queued {
		clear: Clear::Prefixes(vec![Path::empty()]),
		..queued(Msg::Edited, &[])
	};
	let [start, end] = [told(live(1, false)), told(Change::Ended)];
	for eager in [false, true] {
		let outbox = || Outbox {
			eager,
			..Outbox::default()
		};
		let mut behind = outbox();
		behind.flushed([edited(), again(1, false)]);
		behind.flushed([gone(Change::Ended)]);
		behind.flushed([queued(told(live(2, false)), &[false])]);
		assert_eq!(
			sent(&mut behind),
			[Msg::Edited, start.clone(), end.clone(), told(live(2, false))]
		);

		// A later edit drops the claim that started again, and not the end, which stays ahead
		// of it: the peer still asks for the claim until then.
		for cut in [false, true] {
			let mut behind = outbox();
			behind.flushed([again(1, false)]);
			if cut {
				behind.flushed([synced()]);
			}
			behind.flushed([gone(Change::Ended)]);
			behind.flushed([queued(told(live(2, false)), &[false])]);
			behind.eager = true;
			behind.flushed([edited()]);
			let mut expected = vec![start.clone(), end.clone(), Msg::Edited];
			if cut {
				expected.insert(1, Msg::Synced(Path::empty()));
			}
			assert_eq!(sent(&mut behind), expected, "cut {cut}");
		}
	}
	// Turned unavailable meanwhile, it goes as the peer takes it. Lost, it is just missing.
	let mut behind = eager();
	behind.flushed([again(1, false)]);
	behind.flushed([queued(told(live(1, true)), &[true])]);
	behind.flushed([gone(Change::Ended)]);
	assert_eq!(sent(&mut behind), [start.clone(), end.clone()]);
	behind.flushed([again(1, false)]);
	behind.flushed([gone(Change::Lost)]);
	assert_eq!(sent(&mut behind), []);
	// Coalesced once the claim alone was sent, its end still follows.
	let mut behind = Outbox::default();
	behind.flushed([again(1, false), gone(Change::Ended)]);
	assert_eq!(behind.pop(), Some(start));
	behind.eager = true;
	behind.flushed([edited()]);
	assert_eq!(sent(&mut behind), [end, Msg::Edited]);
}

/// A peer that read everything is sent what the router queued as queued; once it falls
/// behind, what follows is coalesced against what it was sent.
#[test]
fn a_peer_that_keeps_up_is_sent_each_change_as_queued() {
	let mut outbox = Outbox::default();
	let start = Msg::Route {
		origin: ORIGIN,
		offer: Some(offer(&[hop(9, 0), hop(1, 1)])),
	};
	let a = |epoch, floor| Msg::Claims {
		origin: ORIGIN,
		changes: vec![(cast("a"), live(epoch, false))],
		floor,
	};
	outbox.flushed([queued(start.clone(), &[false]), queued(a(1, 1), &[false])]);
	assert_eq!(sent(&mut outbox), [start, a(1, 1)]);
	// Each claims message carries two changes: enough of them is coalesced, all of it.
	let last = RAW as u64;
	for floor in 2..=last {
		outbox.flushed([queued(a(floor, floor), &[true])]);
	}
	assert_eq!(sent(&mut outbox), [a(last, last)]);
}

/// However many changes one flush carries, a peer that read everything is sent them as
/// queued.
#[test]
fn a_large_flush_to_a_peer_that_kept_up_is_sent_as_queued() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &[]);
	outbox.eager = false;
	let changes: Vec<_> = (0..2 * RAW)
		.map(|i| (cast(&format!("c/{i}")), live(1, false)))
		.collect();
	let snapshot = Msg::Claims {
		origin: ORIGIN,
		changes,
		floor: 2,
	};
	let ask = Msg::Ask(Edit::default());
	outbox.flushed([
		queued(snapshot.clone(), &[false; 2 * RAW]),
		queued(ask.clone(), &[]),
		queued(Msg::Synced(Path::empty()), &[]),
	]);
	assert!(outbox.epochs.is_empty(), "coalesced");
	assert_eq!(sent(&mut outbox), [ask, snapshot, Msg::Synced(Path::empty())]);
}

/// A route the peer was sent, then changed and withdrawn before the rest of it was sent,
/// still ends at the peer.
#[test]
fn a_route_sent_then_withdrawn_ends_at_the_peer() {
	let mut outbox = eager();
	let path = [hop(9, 0), hop(1, 1)];
	route(&mut outbox, Some(offer(&path)), false);
	claims(&mut outbox, vec![(cast("a"), live(1, false))], &[false], 1);
	let start = Msg::Route {
		origin: ORIGIN,
		offer: Some(offer(&path)),
	};
	assert_eq!(outbox.pop(), Some(start));
	route(&mut outbox, Some(offer(&[hop(9, 0), hop(2, 2)])), true);
	route(&mut outbox, None, true);
	let end = Msg::Route {
		origin: ORIGIN,
		offer: None,
	};
	assert_eq!(sent(&mut outbox), [end]);
}

/// A peer on another route may have heard an intermediate floor. Never send a
/// partial revision there or replay a claim that came and went while unread.
#[test]
fn coalescing_sends_one_complete_latest_floor() {
	let add = (cast("b"), live(1, false));
	let remove = (cast("a"), Change::Lost);
	for (first, second) in [
		(
			update(ORIGIN, vec![add.clone()], &[false], 2),
			update(ORIGIN, vec![remove.clone()], &[true], 3),
		),
		(
			update(ORIGIN, vec![remove.clone()], &[true], 2),
			update(ORIGIN, vec![add.clone()], &[false], 3),
		),
		(
			update(
				ORIGIN,
				vec![add.clone(), (cast("c"), live(1, false))],
				&[false, false],
				2,
			),
			update(
				ORIGIN,
				vec![remove.clone(), (cast("c"), Change::Ended)],
				&[true, true],
				3,
			),
		),
	] {
		let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["a"]);
		outbox.flushed([first]);
		outbox.flushed([second]);
		assert_eq!(
			sent(&mut outbox),
			[Msg::Claims {
				origin: ORIGIN,
				changes: vec![remove.clone(), add.clone()],
				floor: 3
			}]
		);
	}
}

fn update(
	origin: NodeName,
	changes: Vec<(Broadcast, Change)>,
	existed: &[bool],
	floor: Rev,
) -> Queued<crate::Identity, Attr> {
	queued(Msg::Claims { origin, changes, floor }, existed)
}

/// What the outbox tells the peer of the way to [`ORIGIN`]'s claim at `path`.
fn reach(outbox: &mut Outbox, path: &str, reach: Reach) {
	let msg = Msg::Reach {
		origin: ORIGIN,
		broadcast: cast(path),
		reach,
	};
	outbox.flushed([queued(msg, &[true])]);
}

/// The ways `outbox` still has to tell.
fn reaches(outbox: &mut Outbox) -> Vec<(String, Reach)> {
	(sent(outbox).into_iter())
		.filter_map(|msg| match msg {
			Msg::Reach { broadcast, reach, .. } => Some((broadcast.0.to_string(), reach)),
			_ => None,
		})
		.collect()
}

/// A slow peer is told only the way each claim it holds has now, if that is news to it.
#[test]
fn unread_ways_coalesce_to_the_latest() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["a", "b", "c"]);
	for _ in 0..2 * RAW {
		reach(&mut outbox, "a", Reach::Shut);
		reach(&mut outbox, "b", Reach::Detour);
		reach(&mut outbox, "a", Reach::Open);
		// The peer never held it.
		reach(&mut outbox, "d", Reach::Shut);
	}
	assert!(outbox.pending() < 8, "{} pending", outbox.pending());
	assert_eq!(reaches(&mut outbox), [("b".to_owned(), Reach::Detour)]);
	assert!(outbox.is_empty());
	// It knows already.
	reach(&mut outbox, "b", Reach::Detour);
	assert_eq!(reaches(&mut outbox), []);
	reach(&mut outbox, "b", Reach::Open);
	assert_eq!(reaches(&mut outbox), [("b".to_owned(), Reach::Open)]);
}

/// A claim that comes back has a way, whatever the peer was told of it, and is told so even if
/// the peer never hears that it went.
#[test]
fn a_claim_that_comes_back_starts_with_a_way() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["a", "b"]);
	reach(&mut outbox, "a", Reach::Shut);
	reach(&mut outbox, "b", Reach::Shut);
	assert_eq!(reaches(&mut outbox).len(), 2);
	claims(&mut outbox, vec![(cast("a"), Change::Lost)], &[true], 2);
	claims(&mut outbox, vec![(cast("a"), live(1, false))], &[false], 3);
	assert_eq!(reaches(&mut outbox), [("a".to_owned(), Reach::Open)]);
	// Hearing that it went, the peer forgets it by itself.
	claims(&mut outbox, vec![(cast("b"), Change::Lost)], &[true], 4);
	assert_eq!(reaches(&mut outbox), []);
	claims(&mut outbox, vec![(cast("b"), live(1, false))], &[false], 5);
	assert_eq!(reaches(&mut outbox), []);
}

/// Claims that come and go before a slow peer reads leave nothing behind.
#[test]
fn unread_claims_leave_no_ways() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["a"]);
	for floor in 0..2 * RAW as u64 {
		let path = format!("fleeting/{floor}");
		claims(
			&mut outbox,
			vec![(cast(&path), live(1, false))],
			&[false],
			2 * floor + 2,
		);
		reach(&mut outbox, &path, Reach::Shut);
		claims(&mut outbox, vec![(cast(&path), Change::Ended)], &[true], 2 * floor + 3);
	}
	assert_eq!(outbox.pending(), 1);
	assert_eq!(sent(&mut outbox).len(), 1, "the latest floor");
}

/// Even if the writer can only send one message per flush, a busy origin
/// cannot keep another origin's withdrawn route alive.
#[test]
fn claim_churn_cannot_overtake_a_pending_withdrawal() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["a"]);
	outbox.flushed([queued(
		Msg::Route {
			origin: FAR,
			offer: Some(offer(&[hop(7, 0), hop(1, 2)])),
		},
		&[false],
	)]);
	sent(&mut outbox);
	outbox.flushed([update(FAR, vec![(cast("a"), live(1, false))], &[false], 1)]);
	route(&mut outbox, None, true);
	assert!(matches!(
		outbox.pop(),
		Some(Msg::Claims {
			origin: FAR,
			floor: 1,
			..
		})
	));
	for floor in 2..=100 {
		outbox.flushed([update(FAR, vec![(cast("a"), live(floor, false))], &[true], floor)]);
	}
	assert_eq!(
		outbox.pop(),
		Some(Msg::Route {
			origin: ORIGIN,
			offer: None
		})
	);
	assert!(matches!(
		outbox.pop(),
		Some(Msg::Claims {
			origin: FAR,
			floor: 100,
			..
		})
	));
	assert!(outbox.is_empty());
}

#[test]
fn changing_offers_cannot_overtake_a_pending_withdrawal() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["a"]);
	let change = |session| {
		queued(
			Msg::Route {
				origin: FAR,
				offer: Some(offer(&[hop(7, 0), hop(1, session)])),
			},
			&[session != 2],
		)
	};
	outbox.flushed([change(2), update(FAR, vec![(cast("a"), live(1, false))], &[false], 1)]);
	route(&mut outbox, None, true);
	assert!(matches!(
		outbox.pop(),
		Some(Msg::Route {
			origin: FAR,
			offer: Some(_)
		})
	));
	outbox.flushed([change(3)]);
	assert!(matches!(outbox.pop(), Some(Msg::Claims { origin: FAR, .. })));
	outbox.flushed([change(4)]);
	assert_eq!(
		outbox.pop(),
		Some(Msg::Route {
			origin: ORIGIN,
			offer: None
		})
	);
	assert_eq!(outbox.pop(), Some(change(4).msg));
	assert!(outbox.is_empty());
}

/// A moves to FAR, then unrelated changes leave both revisions mixed. FAR still
/// has to arrive first even if its newest update came last, or the identity changed.
#[test]
fn mixed_revisions_send_the_replacement_first() {
	for replacement in [cast("a"), (cast("a").0, "other".parse().unwrap())] {
		let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["a", "x"]);
		let far = offer(&[hop(7, 0), hop(1, 2)]);
		outbox.flushed([
			queued(
				Msg::Route {
					origin: FAR,
					offer: Some(far),
				},
				&[false],
			),
			update(FAR, vec![(cast("e"), live(1, false))], &[false], 1),
		]);
		sent(&mut outbox);
		outbox.flushed([update(FAR, vec![(replacement.clone(), live(1, false))], &[false], 2)]);
		claims(&mut outbox, vec![(cast("a"), Change::Lost)], &[true], 2);
		claims(&mut outbox, vec![(cast("d"), live(1, false))], &[false], 3);
		outbox.flushed([update(
			FAR,
			vec![(cast("c"), live(1, false)), (cast("e"), Change::Ended)],
			&[false, true],
			3,
		)]);
		assert!(
			matches!(outbox.pop(), Some(Msg::Claims { origin: FAR, floor: 3, changes })
			if changes.contains(&(replacement, live(1, false))))
		);
		// Another handoff partway through a drain preserves both orders.
		outbox.flushed([update(FAR, vec![(cast("x"), live(1, false))], &[false], 4)]);
		claims(&mut outbox, vec![(cast("x"), Change::Lost)], &[true], 4);
		outbox.flushed([update(FAR, vec![(cast("c"), Change::Ended)], &[true], 5)]);
		assert!(
			matches!(outbox.pop(), Some(Msg::Claims { origin: ORIGIN, floor: 3, changes })
			if changes == [(cast("a"), Change::Lost), (cast("d"), live(1, false))])
		);
		assert!(matches!(
			outbox.pop(),
			Some(Msg::Claims {
				origin: FAR,
				floor: 5,
				..
			})
		));
		assert!(
			matches!(outbox.pop(), Some(Msg::Claims { origin: ORIGIN, floor: 4, changes })
			if changes == [(cast("x"), Change::Lost)])
		);
		assert!(outbox.is_empty());
	}
}

/// Exhaust every directed handoff graph on three origins. A dependency can
/// be reversed only if the destination must itself wait for the source.
#[test]
fn only_cycles_can_break_handoff_order() {
	let ids = [ORIGIN, FAR, NodeName::new(crate::NodeId::new(5).unwrap())];
	let edges = [(0, 1), (1, 0), (0, 2), (2, 0), (1, 2), (2, 1)];
	for mask in 0..1 << edges.len() {
		let moves: Vec<_> = edges
			.iter()
			.enumerate()
			.filter_map(|(i, &edge)| (mask & (1 << i) != 0).then_some(edge))
			.collect();
		let mut outbox = eager();
		for (i, id) in ids.into_iter().enumerate() {
			let path = offer(&[hop(id.relay.get(), 0), hop(1, id.relay.get())]);
			outbox.flushed([queued(
				Msg::Route {
					origin: id,
					offer: Some(path),
				},
				&[false],
			)]);
			let mut held = vec![(cast(&format!("old/{i}")), live(1, false))];
			for &(from, to) in &moves {
				if from == i {
					held.push((cast(&format!("{from}/{to}")), live(1, false)));
				}
			}
			let existed = vec![false; held.len()];
			outbox.flushed([update(id, held, &existed, 1)]);
		}
		sent(&mut outbox);
		for (i, id) in ids.into_iter().enumerate() {
			// Every revision mixes unrelated arrivals and departures.
			let mut changes = vec![
				(cast(&format!("new/{i}")), live(1, false)),
				(cast(&format!("old/{i}")), Change::Ended),
			];
			let mut existed = vec![false, true];
			for &(from, to) in &moves {
				let b = cast(&format!("{from}/{to}"));
				if i == from {
					changes.push((b, Change::Lost));
					existed.push(true);
				} else if i == to {
					changes.push((b, live(1, false)));
					existed.push(false);
				}
			}
			outbox.flushed([update(id, changes, &existed, 2)]);
		}
		let msgs = sent(&mut outbox);
		assert_eq!(msgs.len(), ids.len());
		let at = |i: usize| {
			msgs.iter()
				.position(|msg| matches!(msg, Msg::Claims { origin, floor: 2, .. } if *origin == ids[i]))
				.unwrap()
		};
		for &(from, to) in &moves {
			let third = 3 - from - to;
			let cyclic =
				moves.contains(&(to, from)) || (moves.contains(&(to, third)) && moves.contains(&(third, from)));
			assert!(cyclic || at(to) < at(from), "{from} -> {to} in {moves:?}");
		}
	}
}

/// Resetting a route withdraws every claim it held, even when no explicit
/// claim withdrawal is queued. Replacing the route's path preserves those claims.
#[test]
fn route_reset_waits_for_the_replacement() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["a"]);
	route(&mut outbox, Some(offer(&[hop(9, 0), hop(1, 2)])), true);
	sent(&mut outbox);
	let first = update(FAR, vec![(cast("a"), live(2, false))], &[false], 1);
	outbox.flushed([
		queued(
			Msg::Route {
				origin: FAR,
				offer: Some(offer(&[hop(7, 0), hop(1, 3)])),
			},
			&[false],
		),
		first,
	]);
	route(&mut outbox, None, true);
	route(&mut outbox, Some(offer(&[hop(9, 0), hop(1, 4)])), false);
	claims(&mut outbox, vec![(cast("b"), live(2, false))], &[false], 0);
	// An unrelated update puts FAR last in sequence order.
	outbox.flushed([update(FAR, vec![(cast("c"), live(1, false))], &[false], 2)]);
	let msgs = sent(&mut outbox);
	assert_eq!(msgs.len(), 5);
	assert!(matches!(&msgs[1], Msg::Claims { origin: FAR, changes, floor: 2 }
		if changes.contains(&(cast("a"), live(2, false)))));
	assert_eq!(
		msgs[2],
		Msg::Route {
			origin: ORIGIN,
			offer: None
		}
	);
	assert!(matches!(
		msgs[3],
		Msg::Route {
			origin: ORIGIN,
			offer: Some(_)
		}
	));
	assert!(matches!(
		msgs[4],
		Msg::Claims {
			origin: ORIGIN,
			floor: 0,
			..
		}
	));
}

#[test]
fn unrelated_route_end_frees_its_slot_before_an_offer() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["z"]);
	route(&mut outbox, None, true);
	let start = queued(
		Msg::Route {
			origin: FAR,
			offer: Some(offer(&[hop(7, 0), hop(1, 3)])),
		},
		&[false],
	);
	outbox.flushed([
		start.clone(),
		update(FAR, vec![(cast("a"), live(1, false))], &[false], 1),
	]);
	assert_eq!(
		outbox.pop(),
		Some(Msg::Route {
			origin: ORIGIN,
			offer: None
		})
	);
	assert_eq!(outbox.pop(), Some(start.msg));
}

#[test]
fn a_dead_hop_waits_for_an_independent_replacement() {
	let path = [hop(9, 0), hop(1, 1)];
	let mut outbox = holding(&path, &["a"]);
	let start = queued(
		Msg::Route {
			origin: FAR,
			offer: Some(offer(&[hop(7, 0), hop(1, 2)])),
		},
		&[false],
	);
	let replacement = update(FAR, vec![(cast("a"), live(2, false))], &[false], 1);
	let dead = queued(
		Msg::Dead {
			hop: path[1],
			far: ORIGIN,
		},
		&[],
	);
	outbox.flushed([start.clone(), replacement.clone(), dead.clone()]);
	route(&mut outbox, None, true);
	assert_eq!(
		sent(&mut outbox),
		[
			start.msg,
			replacement.msg,
			dead.msg,
			Msg::Route {
				origin: ORIGIN,
				offer: None
			}
		]
	);
}

#[test]
fn overlapping_dead_hops_both_wait_for_the_replacement() {
	let first = hop(5, 1);
	let shared = hop(3, 1);
	let last = hop(1, 1);
	for nested in [false, true] {
		let mut outbox = holding(&[hop(9, 0), first, hop(7, 2), shared, last], &["p", "z"]);
		let route = |origin, offer: Option<Offer>| {
			let held = offer.is_none();
			queued(Msg::Route { origin, offer }, &[held])
		};
		outbox.flushed([
			route(FAR, Some(offer(&[hop(7, 0), shared, last]))),
			update(FAR, vec![(cast("q"), live(1, false))], &[false], 1),
		]);
		sent(&mut outbox);

		// The shared hop cuts ORIGIN even when FAR sorts first.
		let other = hop(6, 0);
		let start = route(other.node, Some(offer(&[other, last])));
		let replacement = update(other.node, vec![(cast("p"), live(2, false))], &[false], 1);
		outbox.flushed([
			start.clone(),
			replacement.clone(),
			queued(
				Msg::Dead {
					hop: first,
					far: ORIGIN,
				},
				&[],
			),
			route(ORIGIN, None),
			queued(Msg::Dead { hop: shared, far: FAR }, &[]),
			route(FAR, None),
		]);
		if nested {
			// ORIGIN now depends on FAR for z. Visiting the shared hop
			// inside that handoff must still wait for the independent p.
			outbox.flushed([
				route(FAR, Some(offer(&[hop(7, 0), last]))),
				update(FAR, vec![(cast("z"), live(2, false))], &[false], 2),
			]);
		}
		let msgs = sent(&mut outbox);
		assert_eq!(&msgs[..2], &[start.msg, replacement.msg]);
		assert!(msgs.contains(&Msg::Dead { hop: shared, far: FAR }));
		for origin in [ORIGIN, FAR] {
			let end = Msg::Route { origin, offer: None };
			assert_eq!(msgs.iter().filter(|msg| **msg == end).count(), 1);
		}
	}
}

#[test]
fn a_late_restatement_does_not_delay_freeing_another_origins_slot() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["z", "keep"]);
	outbox.flushed([queued(
		Msg::Route {
			origin: FAR,
			offer: Some(offer(&[hop(7, 0), hop(1, 2)])),
		},
		&[false],
	)]);
	sent(&mut outbox);
	claims(&mut outbox, vec![(cast("z"), Change::Ended)], &[true], 2);
	let start = update(FAR, vec![(cast("a"), live(1, false))], &[false], 1);
	outbox.flushed([start.clone()]);
	claims(&mut outbox, vec![(cast("keep"), live(2, false))], &[true], 3);
	let msgs = sent(&mut outbox);
	assert!(
		matches!(&msgs[0], Msg::Claims {origin: ORIGIN, changes, floor: 3} if changes[0] == (cast("z"), Change::Ended))
	);
	assert_eq!(msgs[1], start.msg);
}

#[test]
fn routing_floor_frees_slots_before_starts() {
	let mut outbox = holding(&[hop(9, 0), hop(1, 1)], &["z"]);
	claims(&mut outbox, vec![(cast("z"), Change::Ended)], &[true], 2);
	claims(&mut outbox, vec![(cast("a"), live(1, false))], &[false], 3);
	assert_eq!(
		sent(&mut outbox),
		[Msg::Claims {
			origin: ORIGIN,
			changes: vec![(cast("z"), Change::Ended), (cast("a"), live(1, false))],
			floor: 3,
		}]
	);
}

fn announce_at(path: &str, identity: &str, change: Change, held: bool) -> Queued<crate::Identity, Attr> {
	let changes = vec![((Path::new(path).unwrap(), identity.parse().unwrap()), change)];
	queued(Msg::Announce { changes }, &[held])
}

fn announcements(msg: Msg) -> Vec<(Broadcast, Change)> {
	let Msg::Announce { changes } = msg else {
		panic!("expected an announcement")
	};
	changes
}

#[test]
fn scoped_replacements_share_one_spare_slot() {
	let mut outbox = eager();
	let mut expected = Vec::new();
	for path in ["p", "q"] {
		let start = announce_at(path, "new", live(1, false), false);
		let end = announce_at(path, "old", Change::Ended, true);
		expected.extend(announcements(start.msg.clone()));
		expected.extend(announcements(end.msg.clone()));
		outbox.flushed([start, end]);
	}
	let sent: Vec<_> = sent(&mut outbox).into_iter().flat_map(announcements).collect();
	assert_eq!(sent, expected);
}

#[test]
fn scoped_updates_cannot_starve_a_replaced_departure() {
	let mut outbox = eager();
	let start = announce_at("p", "new", live(1, false), false);
	let end = announce_at("p", "old", Change::Lost, true);
	outbox.flushed([start.clone(), end.clone()]);
	let mut changes = announcements(outbox.pop().unwrap());
	assert_eq!(changes[0], announcements(start.msg)[0]);
	for epoch in 2..=100 {
		outbox.flushed([announce_at("q", "i", live(epoch, false), true)]);
	}
	changes.extend(sent(&mut outbox).into_iter().flat_map(announcements));
	assert_eq!(changes[1], announcements(end.msg)[0]);
	assert_eq!(
		&changes[2..],
		announcements(announce_at("q", "i", live(100, false), true).msg)
	);
}

/// Free slots first, then share a spare slot between replacements before
/// unrelated new starts can consume it.
#[test]
fn announcements_make_room_before_they_arrive() {
	let mut outbox = eager();
	let end = announce_at("a", "i", Change::Ended, true);
	let add = announce_at("b", "i", live(1, false), false);
	let new = announce_at("c", "j", live(1, false), false);
	let old = announce_at("c", "i", Change::Ended, true);
	outbox.flushed([end.clone(), add.clone(), new.clone(), old.clone()]);
	let expected: Vec<_> = [end, new, old, add]
		.into_iter()
		.flat_map(|item| announcements(item.msg))
		.collect();
	let sent: Vec<_> = sent(&mut outbox).into_iter().flat_map(announcements).collect();
	assert_eq!(sent, expected);
}

#[test]
fn held_withdrawal_precedes_same_identity_restart() {
	for gone in [Change::Ended, Change::Lost] {
		let mut outbox = eager();
		outbox.flushed([announce_at("p", "i", live(1, false), false)]);
		outbox.pop().unwrap();
		let end = announce_at("p", "i", gone, true);
		let restart = announce_at("p", "i", live(2, false), false);
		outbox.flushed([end.clone(), restart.clone()]);
		assert_eq!(sent(&mut outbox), [end.msg, restart.msg]);
	}
}

#[test]
fn repeated_route_grants_keep_only_the_last_snapshot() {
	let mut outbox = Outbox::default();
	let mut expected = Vec::new();
	for round in 1..=100 {
		if round > 1 {
			outbox.flushed([Queued {
				clear: Clear::Routes,
				..queued(Msg::Edited, &[])
			}]);
			expected.push(Msg::Edited);
		}
		outbox.flushed([queued(Msg::Edited, &[])]);
		expected.push(Msg::Edited);
		route(&mut outbox, Some(offer(&[hop(9, round)])), false);
		claims(&mut outbox, vec![(cast("p"), live(round, false))], &[false], round);
		outbox.flushed([queued(Msg::Synced(Path::empty()), &[])]);
		if round == 100 {
			expected.push(Msg::Route {
				origin: ORIGIN,
				offer: Some(offer(&[hop(9, round)])),
			});
			expected.push(Msg::Claims {
				origin: ORIGIN,
				changes: vec![(cast("p"), live(round, false))],
				floor: round,
			});
		}
		expected.push(Msg::Synced(Path::empty()));
	}
	assert!(outbox.pending() <= expected.len());
	assert_eq!(sent(&mut outbox), expected);
}

#[test]
fn scoped_grant_sequences_preserve_markers_and_only_current_snapshots() {
	use crate::route::relay::{HOP, Port, Role, Router};
	for sequence in 0..64 {
		let mut router = Router::new(ORIGIN, HOP);
		for peer in [1usize, 2] {
			router
				.connect(
					peer,
					Port {
						min_rtt: None,
						cost: 1,
						priority: 0,
						upstream: false,
						local: false,
						view_local: false,
						reach: true,
						role: Role::Endpoint,
					},
				)
				.unwrap();
			router.recv(peer, Msg::Edited).unwrap();
		}
		for path in ["a/x", "a/y", "ab/x", "ab/y"] {
			router
				.recv(1, announce_at(path, "i", live(1, false), false).msg)
				.unwrap();
		}
		router.drain();
		let mut outbox = eager();
		let mut expected = Vec::new();
		let mut active = BTreeSet::new();
		for bit in 0..6 {
			let path = Path::new(if sequence & (1 << bit) == 0 { "a" } else { "ab" }).unwrap();
			let remove = if active.insert(path.clone()) {
				Vec::new()
			} else {
				vec![path.clone()]
			};
			router
				.edit(
					2,
					Edit {
						remove,
						add: vec![path.clone()],
					},
				)
				.unwrap();
			expected.push(Msg::Edited);
			expected.push(Msg::Synced(path));
			outbox.flushed(
				router
					.queued()
					.into_iter()
					.filter_map(|(to, queued)| (to == 2).then_some(queued)),
			);
			assert_eq!(outbox.pending(), expected.len() + 2 * active.len());
		}
		let mut markers = Vec::new();
		let mut seen = BTreeSet::new();
		for msg in sent(&mut outbox) {
			match msg {
				Msg::Announce { changes } => {
					for ((path, _), change) in changes {
						assert!(matches!(change, Change::Live(_)));
						assert!(seen.insert(path));
					}
				}
				Msg::Synced(ref prefix) => {
					if !expected[markers.len() + 1..].contains(&msg) {
						assert_eq!(seen.iter().filter(|path| path.has_prefix(prefix)).count(), 2);
					}
					markers.push(msg);
				}
				_ => markers.push(msg),
			}
		}
		assert_eq!(markers, expected);
	}
}

#[test]
fn removing_a_read_keeps_only_withdrawals_the_peer_can_observe() {
	let mut outbox = eager();
	let end = announce_at("a/x", "i", Change::Ended, true);
	outbox.flushed([
		announce_at("a/y", "i", live(1, false), false),
		queued(Msg::Synced(Path::new("a").unwrap()), &[]),
	]);
	outbox.flushed([
		end.clone(),
		announce_at("a/x", "i", live(2, false), false),
		announce_at("a/y", "i", Change::Lost, true),
	]);
	outbox.flushed([Queued {
		clear: Clear::Prefixes(vec![Path::new("a").unwrap()]),
		..queued(Msg::Edited, &[])
	}]);
	assert_eq!(
		sent(&mut outbox),
		[Msg::Synced(Path::new("a").unwrap()), end.msg, Msg::Edited]
	);
}

mod model;
