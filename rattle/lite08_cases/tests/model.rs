//! Every order in which clients come and go, groups grow, and routes and grants end, while what was sent is on its way.
//!
//! After each history the publisher ends the track, and all that is on its way arrives. Then each client that may still see the
//! track must have had every group from its first one on, once and whole, and has to know that the track is over. Only where a
//! connection broke may an older group than the newest one lack its rest, for the relay that takes over may have come too late to
//! have it, and then the client is told so. At last each node must have given back all that it held.
#![cfg(not(miri))]

mod net;

use klaw::{Disabled, History, ReplayCx};
use lite08_cases::{Do, End, Finish, Note, Op, Order, Span, Start};
use net::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
	/// A client connects, and asks before anything came back.
	Join,
	/// The same, for a fetch of all that there is.
	Fetch,
	Frame,
	/// The open group ends, and the next one begins.
	Group,
	/// Of the streams that have something on its way, the next thing of the first one arrives, or of the last one.
	First,
	Last,
	/// All that is on its way arrives.
	Run,
	/// The relay asks the last one to go elsewhere.
	Goaway(usize),
	Cut(usize),
	/// The first client loses its grant, and all that it was reading.
	Revoke,
	/// It disconnects.
	Hangup,
}

struct Model {
	is_diamond: bool,
	/// Whether a client is there already.
	is_warm: bool,
	/// What can happen, once each.
	more: Vec<Event>,
}

struct Seen {
	on_its_way: usize,
	clients: usize,
	/// How many sessions the last relay has the track from.
	sources: usize,
	is_cut_open: bool,
}

struct Client {
	tap: usize,
	/// Whether it still gets what it asked for.
	is_served: bool,
	is_fetch: bool,
}

const LAST: usize = 3;
/// The connections of the last relay.
const BY: [usize; 2] = [2, 3];

fn join(net: &mut Net, is_fetch: bool) -> Client {
	let tap = net.client(LAST);
	net.allow(tap, true);
	let what = if is_fetch {
		let span = Span { from: Start::Key(1), end: End::Latest, order: Order::Ascending };
		Do::Fetch { fetch: 7, path: "cam".into(), track: "video".into(), span, is_probe: false, timing: false }
	} else {
		subscribe(7)
	};
	net.ask(tap, what);
	Client { tap, is_served: true, is_fetch }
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
		let mut key = 3;
		net.group(key);
		if self.is_warm {
			clients.push(join(&mut net, false));
			net.run();
		}
		// The newest group when a connection broke.
		let mut cut_at = None;
		for event in history {
			match *event {
				Event::Join => clients.push(join(&mut net, false)),
				Event::Fetch => clients.push(join(&mut net, true)),
				Event::Frame => net.frames(key, 1),
				Event::Group => {
					if net.truth[&key].0.is_empty() {
						// No group is empty.
						net.frames(key, 1);
					}
					net.finish_group(key);
					key += 2;
					net.group(key);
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
		let seen = Seen { on_its_way: net.ready().len(), clients: clients.len(), sources, is_cut_open: cut_at.is_some() };

		if net.truth[&key].0.is_empty() {
			net.frames(key, 1);
		}
		net.finish_group(key);
		net.op(0, Op::Finish);
		net.run();
		for Client { tap, is_served, is_fetch } in clients {
			// This also compares what came with what was made.
			let live = net.live(tap, 7);
			if !is_served {
				continue;
			}
			if is_fetch {
				let is_there = net.fetched(tap, 7).is_some_and(|it| it.contains(&1));
				cx.require(is_there, "a fetch brings the group that was over before");
				continue;
			}
			let from = live.keys().next().copied().unwrap_or(0);
			let is_whole = !live.is_empty()
				&& net.truth.range(from..).all(|(key, _)| {
					let may_lack = cut_at.is_some_and(|newest| *key < newest);
					match live.get(key) {
						Some(it) if it.first == 0 => match it.end {
							Some(Finish::Whole { .. }) => true,
							Some(Finish::Cut) => may_lack,
							Some(Finish::Closed) | None => false,
						},
						Some(_) => false,
						None => may_lack && net.is_dropped(tap, 7, *key),
					}
				});
			let is_over = net.notes(tap).iter().any(|it| matches!(it, Note::Finish { source: 7, last_key, .. } if *last_key == Some(key)));
			if !is_whole || !is_over {
				eprintln!("{history:?}: {tap} has {live:?}, over: {is_over}, ended: {:?}", net.ended(tap, 7));
			}
			cx.require(is_whole, "a client gets every group once and whole, or hears what it lacks");
			cx.require(is_over, "a client hears that the track is over");
		}
		net.close();
		Ok(seen)
	}
}

fn check(model: Model, goals: &[(&'static str, fn(&Seen) -> bool)]) {
	// A debug build is much slower.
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

/// Clients ask in their first flight through three hops, none of which has the track yet.
#[test]
fn cold_joins() {
	let model = Model { is_diamond: false, is_warm: false, more: vec![Event::Join, Event::Fetch, Event::Revoke] };
	check(model, &[("two clients", |seen| seen.clients == 2)]);
}

/// Each relay before the last one asks it to leave, or is gone, in any part of a group.
#[test]
fn a_route_ends() {
	for link in BY {
		let model = Model {
			is_diamond: true,
			is_warm: true,
			more: vec![Event::Goaway(link), Event::Cut(link), Event::Join],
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
		more: vec![Event::Revoke, Event::Hangup, Event::Join, Event::Goaway(BY[0])],
	};
	check(model, &[("another client", |seen| seen.clients == 2)]);
}
