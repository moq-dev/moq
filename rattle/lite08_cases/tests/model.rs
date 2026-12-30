//! Exhaustive `klaw` multi-hop schedules for unified streaming `SUBSCRIBE`: every order in which clients come and go,
//! groups grow or retract, routes fail over (`GOAWAY` / connection cut), grants revoke, uni stream credit tightens, and
//! streams arrive out of order (including delayed uni `GROUP` acceptance after bounded control `FIN`).
#![cfg(not(miri))]

mod net;

use klaw::{Disabled, History, ReplayCx};
use lite08_cases::{End, Finish, Mode, Note, Op, Order, Start};
use net::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
	/// A client connects and sends an open-ended live SUBSCRIBE before anything comes back.
	Join,
	/// A client sends a bounded SUBSCRIBE [1, Latest] (streaming past + open live group).
	Bounded,
	/// A client sends a Mode::Info probe (zero GROUP streams).
	Probe,
	/// A client sends a low-priority historical backfill with tight Max Delay.
	Backfill,
	Frame,
	/// The open group ends, and the next one begins.
	Group,
	/// Retract the currently open group (`SUBSCRIBE_DROP(Permanent)` + `SKIP 0x3A`).
	Retract,
	/// Advance clocks by 600ms (past 500ms Max Delay).
	Tick,
	/// Of the streams that have something on its way, deliver the first or last ready stream.
	First,
	Last,
	/// All that is on its way arrives.
	Run,
	/// The relay asks the last one to go elsewhere (`GOAWAY`).
	Goaway(usize),
	Cut(usize),
	/// The first client loses its grant, and all that it was reading.
	Revoke,
	/// It disconnects.
	Hangup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	Live,
	Bounded,
	Probe,
	Backfill,
}

struct Model {
	is_diamond: bool,
	is_warm: bool,
	uni_limit: Option<usize>,
	more: Vec<Event>,
}

struct Seen {
	on_its_way: usize,
	clients: usize,
	sources: usize,
	is_cut_open: bool,
	retracted: bool,
}

struct Client {
	tap: usize,
	is_served: bool,
	kind: Kind,
}

const LAST: usize = 3;
/// The connections of the last relay in a diamond.
const BY: [usize; 2] = [2, 3];

fn join(net: &mut Net, kind: Kind, uni_limit: Option<usize>) -> Client {
	let tap = net.client(LAST);
	net.allow(tap, true);
	if let Some(limit) = uni_limit {
		let link = net.link_of(tap);
		let name = net.links[link].names[0];
		net.op(LAST, Op::SetUniLimit { link: name, limit: Some(limit) });
	}
	let what = match kind {
		Kind::Live => subscribe_full(7, Start::Latest, End::None, Mode::Payload, Order::Ascending, 10, None),
		Kind::Bounded => pull(7, Start::Key(1), End::Latest),
		Kind::Probe => info_probe(7, Start::Key(1), End::Latest, Order::Ascending),
		Kind::Backfill => subscribe_full(7, Start::Time(0), End::None, Mode::Payload, Order::Ascending, -10, Some(500)),
	};
	net.ask(tap, what);
	Client { tap, is_served: true, kind }
}

impl History for Model {
	type Event = Event;
	type Observation = Seen;

	fn events(&self, history: &[Event], seen: &Seen, out: &mut Vec<Event>) {
		out.extend([Event::Frame, Event::Group]);
		if seen.on_its_way > 0 {
			out.extend([Event::First, Event::Run]);
		}
		if seen.on_its_way > 1 {
			out.push(Event::Last);
		}
		out.extend(self.more.iter().filter(|it| {
			!history.contains(it)
				&& match it {
					Event::Revoke | Event::Hangup => {
						seen.clients > 0 && !history.contains(&Event::Revoke) && !history.contains(&Event::Hangup)
					}
					Event::Goaway(link) => !history.contains(&Event::Cut(*link)),
					_ => true,
				}
		}));
	}

	fn replay(&self, history: &[Event], cx: &mut ReplayCx) -> Result<Seen, Disabled> {
		let mut net = if self.is_diamond { diamond(plain()) } else { chain(plain(), LAST) };
		let mut clients = Vec::new();
		net.whole(1, 1);
		let mut key = 3u64;
		let mut retracted = std::collections::BTreeSet::new();
		net.group(key);
		if self.is_warm {
			clients.push(join(&mut net, Kind::Live, self.uni_limit));
			net.run();
		}
		let mut cut_at = None;
		for event in history {
			match *event {
				Event::Join => clients.push(join(&mut net, Kind::Live, self.uni_limit)),
				Event::Bounded => clients.push(join(&mut net, Kind::Bounded, self.uni_limit)),
				Event::Probe => clients.push(join(&mut net, Kind::Probe, self.uni_limit)),
				Event::Backfill => clients.push(join(&mut net, Kind::Backfill, self.uni_limit)),
				Event::Frame => {
					if !retracted.contains(&key) {
						net.frames(key, 1);
					}
				}
				Event::Group => {
					if !retracted.contains(&key) {
						if net.truth[&key].0.is_empty() {
							net.frames(key, 1);
						}
						net.finish_group(key);
					}
					key += 2;
					net.group(key);
				}
				Event::Retract => {
					if net.truth.get(&key).is_some_and(|(_, end)| end.is_none()) {
						retracted.insert(key);
						net.op(0, Op::Skip { key });
					}
				}
				Event::Tick => {
					for node in 0..=LAST {
						net.op(node, Op::Advance(600));
					}
				}
				Event::First => net.deliver(net.ready()[0]),
				Event::Last => net.deliver(*net.ready().last().unwrap()),
				Event::Run => net.run(),
				Event::Goaway(link) => net.leave(link, 0),
				Event::Cut(link) => {
					cut_at = Some(key);
					net.cut(link);
				}
				Event::Revoke => {
					net.allow(clients[0].tap, false);
					clients[0].is_served = false;
				}
				Event::Hangup => {
					net.cut(net.link_of(clients[0].tap));
					clients[0].is_served = false;
				}
			}
		}
		let sources = BY.iter().filter(|it| net.links.get(**it).is_some_and(|it| it.is_alive)).count();
		let seen = Seen {
			on_its_way: net.ready().len(),
			clients: clients.len(),
			sources,
			is_cut_open: cut_at.is_some(),
			retracted: !retracted.is_empty(),
		};

		if !retracted.contains(&key) {
			if net.truth[&key].0.is_empty() {
				net.frames(key, 1);
			}
			net.finish_group(key);
		}
		net.op(0, Op::Finish);
		net.run();
		let last_key = net.truth.iter().rev().find(|(k, _)| !retracted.contains(*k)).map(|(k, _)| *k);

		for Client { tap, is_served, kind } in clients {
			let live = net.live(tap, 7);
			if !is_served {
				continue;
			}
			match kind {
				Kind::Probe => {
					cx.require(live.is_empty(), "Mode::Info must deliver zero GROUP streams");
					cx.require(net.opened(tap, 7).is_some(), "Mode::Info must receive SUBSCRIBE_OK");
					cx.require(net.finished(tap, 7).is_some(), "Mode::Info must finish cleanly");
				}
				Kind::Bounded => {
					let is_there = net.pulled(tap, 7).is_some_and(|it| it.contains(&1));
					cx.require(is_there, "a bounded SUBSCRIBE brings group 1 and finishes cleanly");
				}
				Kind::Backfill => {
					// Historical group 1 (< live_edge 3) MUST never expire under Max Delay; track must end cleanly.
					cx.require(
						live.get(&1).and_then(|s| s.end) == Some(Finish::Whole { end_ts: None }),
						"historical group 1 must not expire under Max Delay",
					);
					let is_over = net.notes(tap).iter().any(|it| {
						matches!(it, Note::Finish { source: 7, is_track_end: true, last_key: got, .. } if *got == last_key)
					});
					cx.require(is_over, "backfill subscriber hears that the track ended");
				}
				Kind::Live => {
					let joined_at = net.opened(tap, 7).and_then(|(s, _, _, _)| s).unwrap_or(0);
					let from = live.keys().next().copied().unwrap_or(joined_at);
					let all_retracted =
						live.is_empty() && !retracted.is_empty() && net.truth.range(from..).all(|(k, _)| retracted.contains(k));
					let is_whole = (!live.is_empty() || all_retracted)
						&& net.truth.range(from..).all(|(k, _)| {
							if retracted.contains(k) {
								return net.is_dropped(tap, 7, *k) || live.get(k).is_some();
							}
							let may_lack = cut_at.is_some_and(|newest| *k < newest);
							match live.get(k) {
								Some(it) if it.first == 0 => match it.end {
									Some(Finish::Whole { .. }) => true,
									Some(Finish::Cut) => may_lack,
									Some(Finish::Closed) | None => false,
								},
								Some(_) => false,
								None => may_lack && net.is_dropped(tap, 7, *k),
							}
						});
					let is_over = net.notes(tap).iter().any(|it| {
						matches!(it, Note::Finish { source: 7, is_track_end: true, last_key: got, .. } if *got == last_key)
					});
					if !is_whole || !is_over {
						eprintln!(
							"{history:?}: {tap} has {live:?}, over: {is_over}, ended: {:?}, retracted: {retracted:?}",
							net.ended(tap, 7)
						);
					}
					cx.require(is_whole, "a client gets every group once and whole, or hears what it lacks");
					cx.require(is_over, "a client hears that the track is over");
				}
			}
		}
		net.close();
		Ok(seen)
	}
}

fn check(model: Model, goals: &[(&'static str, fn(&Seen) -> bool)]) {
	let depth = if cfg!(debug_assertions) { 4 } else { 7 };
	let mut search = klaw::history(model).up_to(depth).parallel();
	for &(name, goal) in goals {
		search = search.cover(name, move |_, seen| goal(seen));
	}
	match search.check() {
		Ok(report) => eprintln!("{} histories", report.stats.distinct),
		Err(error) => panic!("{error}"),
	}
}

/// Clients ask in their first flight through three hops, none of which has the track yet (live, bounded, Mode::Info, revoke).
#[test]
fn cold_joins() {
	let model = Model {
		is_diamond: false,
		is_warm: false,
		uni_limit: None,
		more: vec![Event::Join, Event::Bounded, Event::Probe, Event::Revoke],
	};
	check(model, &[("two clients", |seen| seen.clients == 2)]);
}

/// Each relay before the last one asks it to leave (GOAWAY), or is gone (Cut), in any part of a live or pulled group.
#[test]
fn a_route_ends() {
	for link in BY {
		let model = Model {
			is_diamond: true,
			is_warm: true,
			uni_limit: None,
			more: vec![Event::Goaway(link), Event::Cut(link), Event::Join, Event::Bounded],
		};
		check(model, &[("one route is gone", |seen| seen.sources == 1 && seen.is_cut_open)]);
	}
}

/// A client loses its grant or its connection, which another one doesn't notice.
#[test]
fn a_client_ends() {
	let model = Model {
		is_diamond: true,
		is_warm: true,
		uni_limit: None,
		more: vec![Event::Revoke, Event::Hangup, Event::Join, Event::Goaway(BY[0])],
	};
	check(model, &[("another client", |seen| seen.clients == 2)]);
}

/// Retracting open groups (`SUBSCRIBE_DROP(Permanent)` + `SKIP 0x3A`) interleaved with bounded reads and out-of-order stream delivery.
#[test]
fn open_retraction_and_bounded_accounting() {
	let model = Model {
		is_diamond: false,
		is_warm: true,
		uni_limit: None,
		more: vec![Event::Retract, Event::Bounded, Event::Probe],
	};
	check(model, &[("retracted with client", |seen| seen.retracted && seen.clients >= 2)]);
}

/// Tight uni stream credit + Max Delay clock ticks with concurrent high-priority live and low-priority historical backfill.
#[test]
fn credit_and_max_delay() {
	let model = Model {
		is_diamond: false,
		is_warm: true,
		uni_limit: Some(5),
		more: vec![Event::Backfill, Event::Tick, Event::Join],
	};
	check(model, &[("concurrent live and backfill", |seen| seen.clients >= 2)]);
}
