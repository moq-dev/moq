//! Give each flush to an uncoalesced reference reader and a slow writer.
//! The latter may send any prefix before the next flush or mute.

use klaw::{Disabled, Machine, Property};

use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Peer {
	route: Option<Offer>,
	floor: Rev,
	claim: Option<super::Claim>,
}

impl Peer {
	fn recv(&mut self, msg: Msg) -> Result<(), &'static str> {
		let changes = match msg {
			Msg::Route {
				origin: ORIGIN,
				offer: None,
			} if self.route.is_some() => {
				*self = Self::default();
				return Ok(());
			}
			Msg::Route {
				origin: ORIGIN,
				offer: Some(route),
			} if self.route.is_none() => {
				// Each offer in this workload starts a fresh route. An update
				// without the preceding withdrawal would retain the old floor.
				self.route = Some(route);
				return Ok(());
			}
			Msg::Claims {
				origin: ORIGIN,
				changes,
				floor,
			} if self.route.is_some() && floor > self.floor => {
				self.floor = floor;
				changes
			}
			Msg::Announce { changes } if self.route.is_none() => changes,
			_ => return Err("RouteResetOrFloor"),
		};
		for (key, change) in changes {
			if key != cast("x") {
				return Err("WrongClaim");
			}
			self.claim = match change {
				Change::Live(claim) => {
					if self.route.is_none()
						&& self
							.claim
							.as_ref()
							.is_some_and(|old| old.item.epoch != claim.item.epoch)
					{
						return Err("RestartWithoutWithdrawal");
					}
					Some(claim)
				}
				Change::Ended | Change::Lost if self.claim.is_some() => None,
				_ => return Err("SpuriousWithdrawal"),
			};
		}
		Ok(())
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Push {
	Route(u64),
	End,
	Claim(Rev),
	Leave(Rev),
	Revoke,
	RemovePrefix,
	Grant,
	Sync,
	Start(u64),
	Withdraw,
}

use Push::*;

impl Push {
	fn message(self, peer: &Peer) -> Queued<crate::Identity, Attr> {
		let held = [peer.claim.is_some()];
		match self {
			Route(session) => queued(
				Msg::Route {
					origin: ORIGIN,
					offer: Some(offer(&[hop(9, 0), hop(7, session)])),
				},
				&[false],
			),
			End => queued(
				Msg::Route {
					origin: ORIGIN,
					offer: None,
				},
				&[true],
			),
			Claim(n) | Leave(n) => {
				let change = if self == Claim(n) {
					live(n, false)
				} else {
					Change::Ended
				};
				update(ORIGIN, vec![(cast("x"), change)], &held, n)
			}
			Revoke => Queued {
				clear: Clear::Routes,
				..queued(Msg::Edited, &[])
			},
			RemovePrefix => Queued {
				clear: Clear::Prefixes(vec![Path::empty()]),
				..queued(Msg::Edited, &[])
			},
			Grant => queued(Msg::Edited, &[]),
			Sync => queued(Msg::Synced(Path::empty()), &[]),
			Start(n) => announce_at("x", "i", live(n, false), held[0]),
			Withdraw => announce_at("x", "i", Change::Ended, held[0]),
		}
	}
}

struct Marker {
	msg: Msg,
	clear: bool,
	want: Peer,
}

#[derive(Default)]
struct Check {
	fast: Peer,
	slow: Peer,
	markers: VecDeque<Marker>,
}

impl Check {
	fn push(&mut self, writer: &mut Outbox, input: Push, flush: u64) -> Result<(), &'static str> {
		let queued = input.message(&self.fast);
		writer.push(queued.clone(), flush);
		match queued.msg {
			Msg::Edited | Msg::Synced(_) => {
				let clear = matches!(input, Revoke | RemovePrefix);
				if clear {
					// Revocation retires every unsent route snapshot. Earlier
					// markers still answer in order, with only the prefix sent.
					let mut visible = self.slow.clone();
					for marker in &mut self.markers {
						if marker.clear {
							visible = Peer::default();
						}
						marker.want = visible.clone();
					}
					self.fast = Peer::default();
				}
				self.markers.push_back(Marker {
					msg: queued.msg,
					clear,
					want: self.fast.clone(),
				});
			}
			msg => self.fast.recv(msg)?,
		}
		Ok(())
	}

	fn pop(&mut self, msg: Msg) -> Result<(), &'static str> {
		match msg {
			Msg::Edited | Msg::Synced(_) => {
				let marker = self.markers.pop_front().ok_or("ExtraMarker")?;
				if marker.clear {
					self.slow = Peer::default();
				}
				if msg != marker.msg || self.slow != marker.want {
					return Err("MarkerSnapshot");
				}
				Ok(())
			}
			msg => self.slow.recv(msg),
		}
	}

	fn drain(mut self, writer: &mut Outbox) -> Result<bool, &'static str> {
		let work = writer.pending();
		// One route, one claim and one way to it per interval, at most one
		// extra partially sent scoped delta (withdrawal then restart).
		let markers = self.markers.len();
		if writer.raw.is_empty() && work > markers + 3 * (markers + 1) {
			return Err("PendingBound");
		}
		// Stop producing at *any* prefix. A reset may emit a withdrawal,
		// offer and claims batch from a single pending origin.
		for popped in 0..=3 * work {
			let Some(msg) = writer.pop() else {
				if self.fast != self.slow || !self.markers.is_empty() || writer.pending() != 0 {
					return Err("DrainedSnapshot");
				}
				return Ok(popped != 0);
			};
			self.pop(msg)?;
		}
		Err("DrainBound")
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Event {
	Flush(usize),
	Pop,
	Mute,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Model {
	script: &'static [Push],
	trace: Vec<Event>,
	sent: usize,
	pending: bool,
}

impl Model {
	/// Keep the input history so cloning never needs test-only copies of
	/// private writer state. Replay at most one short script per transition.
	fn replay(&self) -> Result<bool, &'static str> {
		let mut writer = eager();
		let mut check = Check::default();
		let mut rest = self.script;
		let mut muted = false;
		for (n, event) in self.trace.iter().enumerate() {
			match *event {
				Event::Flush(count) => {
					let (batch, left) = rest.split_at(count);
					rest = left;
					for input in batch {
						check.push(&mut writer, *input, n as u64)?;
					}
				}
				Event::Pop => check.pop(writer.pop().ok_or("MissingDelta")?)?,
				Event::Mute => {
					writer.mute();
					muted = true;
				}
			}
		}
		let work = writer.pending();
		if muted {
			if work != 0 || writer.pop().is_some() {
				return Err("MutedWriter");
			}
			return Ok(false);
		}
		check.drain(&mut writer)
	}
}

impl Machine for Model {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		let next = cx.mutate();
		if let Event::Flush(n) = event {
			next.sent += n;
		}
		next.trace.push(event);
		match next.replay() {
			Ok(pending) => next.pending = pending,
			Err(rule) => cx.rule(Err(rule)),
		}
		Ok(())
	}

	fn events(&self, out: &mut Vec<Event>) {
		out.extend((1..=self.script.len() - self.sent).map(Event::Flush));
		if self.pending {
			out.extend([Event::Pop, Event::Mute]);
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

/// A flush can overflow RAW. Only a later flush converts it, and then
/// only if the writer hasn't made enough room for the incoming revision.
#[test]
fn coalesced_snapshots_at_raw_boundary() {
	for (extra_pop, flush) in [(false, 1), (false, 2), (true, 2)] {
		let mut writer = Outbox::default();
		let mut check = Check::default();
		check.push(&mut writer, Route(1), 1).unwrap();
		let revisions = (RAW as u64 - 2) / 2;
		for floor in 1..=revisions {
			check.push(&mut writer, Claim(floor), 1).unwrap();
		}
		check.push(&mut writer, Sync, 1).unwrap();
		assert_eq!(writer.pending(), RAW);
		check.pop(writer.pop().unwrap()).unwrap();
		if extra_pop {
			check.pop(writer.pop().unwrap()).unwrap();
		}
		check.push(&mut writer, Claim(revisions + 1), flush).unwrap();
		assert_eq!(writer.raw.is_empty(), flush == 2 && !extra_pop);
		assert!(check.drain(&mut writer).unwrap());
	}
}

const REGRANT: &[Push] = &[Route(1), Claim(1), Sync, Revoke, Grant, Route(2), Claim(2), Sync];
const RESTART: &[Push] = &[Start(1), Withdraw, Start(2), Sync, Withdraw];

#[test]
#[cfg_attr(miri, ignore = "all partitions of each burst")]
fn coalesced_snapshots() {
	for script in [
		&[Route(1), Claim(1), End, Route(2), Claim(2), Sync][..],
		&[Route(1), Claim(1), Leave(2), Claim(3), Sync],
		REGRANT,
		RESTART,
		&[Start(1), Sync, RemovePrefix, Grant, Start(2), Sync],
	] {
		let init = Model {
			script,
			trace: vec![],
			sent: 0,
			pending: false,
		};
		use Event::{Flush, Mute, Pop};
		let mut checker = klaw::checker(init)
			.cover("flush after a pop", |s| s.trace == [Flush(1), Pop, Flush(1)])
			.cover("flush after a mute", |s| s.trace == [Flush(1), Mute, Flush(1)])
			.cover("unmuted writer caught up", |s| {
				s.sent == script.len() && !s.pending && !s.trace.contains(&Mute)
			});
		if script == REGRANT {
			// Sync is outstanding when both Edited responses join it.
			checker = checker.cover("edits join an outstanding sync", |s| {
				s.trace == [Flush(3), Pop, Flush(2)] && s.pending
			});
		}
		if script == RESTART {
			// The peer already holds epoch 1. Send its end before epoch 2.
			checker = checker.cover("the old epoch ends first", |s| {
				s.trace == [Flush(1), Pop, Flush(2), Pop] && s.pending
			});
		}
		// Each push takes at most a flush and a pop, as coalescing sends no more than was pushed.
		// The first flush is what left work.
		checker
			.properties(&[Property::leads_to_within(
				"Drains",
				2 * script.len() - 1,
				|s: &Model| s.pending,
				|s| !s.pending,
			)])
			.unwrap();
	}
}
