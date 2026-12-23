//! Node clones share locks and stream queues. Use the short input prefix as the
//! exact state key and replay it into a fresh node for each observation.

use klaw::{Disabled, Explore, Fair, Machine, Property};

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Input {
	Connect,
	Offer,
	Snapshot,
	Withdraw,
	GoAway,
	CloseOld,
	CloseNew,
	Stale,
	Fresh,
	Flush,
}

use Input::*;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Turnover {
	old: &'static [Input],
	new: &'static [Input],
	epoch: u64,
	trace: Vec<Input>,
	/// Whether real routing or serving work still needs a flush.
	unflushed: bool,
}

fn claims(floor: u64, change: Change) -> Msg {
	Msg::Claims {
		origin: id(7),
		changes: vec![(cast("room"), change)],
		floor,
	}
}

fn offer() -> Msg {
	Msg::Route {
		origin: id(7),
		offer: relay::Offer::own(id(7), id(7), false),
	}
}

impl Turnover {
	fn pending(&self) -> bool {
		matches!(self.trace.last(), Some(Offer | Snapshot | Withdraw))
	}

	fn check(&self) -> Result<bool, &'static str> {
		let node = Node::new(id(1), true, Deadlines::new(Instant::ZERO));
		let connect = |tag| {
			let stream = node.connect(tag, port(Role::Routing(id(7)))).unwrap();
			assert!(matches!(stream.try_wire(), Some(Msg::Ask(_))));
			stream.recv(Msg::Edited).unwrap();
			stream
		};
		let old = connect(1);
		old.recv(offer()).unwrap();
		old.recv(claims(1, live(1))).unwrap();
		old.flush();
		confirm(&old);
		let mut replacement: Option<Stream> = None;
		let mut known = Some(1);
		let mut new_up = false;
		let mut old_up = true;
		let mut draining = false;
		for input in &self.trace {
			let new = || replacement.as_ref().expect("connected");
			match input {
				Connect => replacement = Some(connect(2)),
				Offer => {
					new().recv(offer()).unwrap();
					new_up = true;
				}
				Snapshot => {
					new()
						.recv(claims(if self.epoch == 1 { 1 } else { 3 }, live(self.epoch)))
						.unwrap();
					known = Some(self.epoch);
				}
				Withdraw => {
					old.recv(claims(2, Change::Ended)).unwrap();
					if known == Some(1) {
						known = None;
					}
				}
				GoAway => {
					old.goaway();
					draining = true;
				}
				CloseOld => {
					old.finished();
					old_up = false;
					if !new_up {
						draining = false;
						known = None;
					}
				}
				CloseNew => {
					new().finished();
					new_up = false;
					if !old_up {
						known = None;
					}
				}
				Stale => old.stale(true),
				Fresh => old.stale(false),
				Flush => match &replacement {
					Some(stream) => stream.flush(),
					_ => old.flush(),
				},
			}
			if old_up {
				confirm(&old);
			}
			if let Some(stream) = &replacement
				&& new_up
			{
				confirm(stream);
			}
		}

		let new = || replacement.as_ref().unwrap().key();
		let room = cast("room");
		// Keep the finished handle alive across reconnect. It must have lost
		// authority even before Drop and cannot consume a new stream's traffic.
		for stream in std::iter::once(&old).chain(&replacement) {
			if self
				.trace
				.contains(&if stream.key() == old.key() { CloseOld } else { CloseNew })
				&& (stream.recv(offer()).is_ok() || stream.try_wire().is_some() || stream.try_serve().is_some())
			{
				return Err("ClosedSession");
			}
		}
		let current = new_up && self.trace.contains(&Snapshot);
		let epoch = if current {
			Some(self.epoch)
		} else if old_up && !self.trace.contains(&Withdraw) {
			Some(1)
		} else {
			None
		};
		{
			let mut state = node.lock();
			state.catch_up();
			let best = state.router.best(id(7));
			let stale = self.trace.contains(&Stale) && !self.trace.contains(&Fresh);
			let expected = if new_up && (!old_up || stale) {
				Some(new())
			} else {
				old_up.then_some(old.key())
			};
			if best.map(|(key, _)| key) != expected
				&& !(new_up && old_up && !stale && best.is_some_and(|(key, _)| key == new()))
			{
				return Err("SurvivingRoute");
			}
			// A stale session recovers, whereas GOAWAY names the neighbour
			// on both parallel routes as long as it remains heard.
			for candidate in state.router.usable(id(7)) {
				if candidate.offer.draining != (draining || stale && candidate.via == old.key()) {
					return Err("Demotion");
				}
			}
			let shown = state
				.router
				.shown()
				.get(&(room.1.clone(), room.0.clone()))
				.filter(|s| s.available);
			if shown.map(|s| s.item.epoch) != known {
				return Err("LatestEpoch");
			}
			if let Some(Next::Via(key)) = state.router.step(id(7), &room, None)
				&& ((key == old.key() && (!old_up || epoch != Some(1))) || (key != old.key() && !current))
			{
				return Err("StaleAuthority");
			}
		}
		if !self.pending() {
			let forward = node.poll_forward(9, None, &room, &kio::Waiter::noop());
			let want = match (epoch, known) {
				(Some(_), _) => Poll::Ready(Some(Via::Route { node: id(7) })),
				(None, Some(_)) => Poll::Pending, // route arrived before its snapshot
				(None, None) => Poll::Ready(None),
			};
			if forward != want {
				return Err("FlushedForwarding");
			}
		}
		let state = node.lock();
		Ok(state.router.pending() || !state.redrawn.is_empty() || !state.rerouted.is_empty())
	}
}

impl Machine for Turnover {
	type Event = Input;
	type Output = &'static str;

	fn step(&mut self, input: Input, out: &mut Vec<Self::Output>) -> Result<(), Disabled> {
		if input != Flush {
			let stream = if self.old.first() == Some(&input) {
				&mut self.old
			} else {
				&mut self.new
			};
			*stream = &stream[1..];
		}
		self.trace.push(input);
		match self.check() {
			Ok(unflushed) => self.unflushed = unflushed,
			Err(rule) => out.push(rule),
		}
		Ok(())
	}
}

impl Explore for Turnover {
	fn events(&self, out: &mut Vec<Input>) {
		out.extend(self.old.first());
		out.extend(self.new.first());
		if self.pending() {
			out.push(Flush);
		}
	}

	fn transition(&self, _: &Input, _: &Self, out: &[Self::Output]) -> Result<(), &'static str> {
		out.first().map_or(Ok(()), |rule| Err(*rule))
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

impl Fair for Turnover {
	type Class = ();

	fn fairness(&self, event: &Input) -> Option<()> {
		(*event == Flush).then_some(())
	}

	fn strong(_: &()) -> bool {
		false
	}
}

#[test]
#[cfg_attr(miri, ignore = "replays every stream interleaving")]
fn turnover() {
	// floor 1 = epoch 1, floor 2 = withdrawn, floor 3 = epoch 2.
	for (old, new, epoch, witness) in [
		(
			&[Withdraw, GoAway, CloseOld][..],
			&[Connect, Offer, Snapshot][..],
			2,
			&[Connect, Offer, Snapshot, Withdraw, Flush][..],
		),
		(
			&[Stale, Fresh, CloseOld],
			&[Connect, Offer, Snapshot, CloseNew],
			1,
			&[Connect, Offer, Snapshot, Stale, CloseNew],
		),
	] {
		let init = Turnover {
			old,
			new,
			epoch,
			trace: Vec::new(),
			unflushed: false,
		};
		assert!(!init.check().unwrap());
		klaw::checker(init.clone())
			.find(|s, _| s.unflushed)
			.unwrap()
			.expect("pending work");
		for prefix in [witness, &[old[0], old[1], CloseOld, Connect, Offer, Snapshot, Flush]] {
			klaw::checker(init.clone())
				.find(|s, _| s.trace == prefix)
				.unwrap()
				.expect("turnover witness");
		}
		klaw::checker(init)
			.live(&[Property::settles("Flushed", |s: &Turnover| !s.unflushed)])
			.unwrap();
	}
}
