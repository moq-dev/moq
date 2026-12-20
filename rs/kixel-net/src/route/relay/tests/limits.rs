//! Two ordered streams race around a common remote hop. Keep a copy at
//! session 1 on the second stream while the first names session 2 dead.

use klaw::{Disabled, Explore, Machine};

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Input {
	Dead,
	Drain,
	Reopen,
	Longest,
	TooLong,
	Short,
}

use Input::*;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Race(Vec<Input>);

fn route_at(session: u64, via: u64, len: usize) -> Msg<u64, u64> {
	let mut path = vec![
		Hop {
			node: node(9),
			session: 0,
		},
		Hop { node: node(5), session },
	];
	path.extend((3..len).map(|i| Hop {
		node: node(100 + i as u64),
		session: 1,
	}));
	path.push(Hop {
		node: node(via),
		session: 1,
	});
	Msg::Route {
		origin: node(9),
		offer: Some(Offer {
			path: path.into(),
			cost: len as u64,
			priority: 0,
			marked: false,
			draining: false,
		}),
	}
}

impl Machine for Race {
	type Event = Input;
	type Output = ();

	fn step(&mut self, event: Input, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.0.push(event);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let mut r = relay(1);
		let origin = node(9);
		let key = (p("room"), 7);
		for via in [2, 3] {
			open(&mut r, via, Role::Routing(node(via as u64)));
			r.recv(via, route_at(if via == 2 { 2 } else { 1 }, via as u64, 3))
				.unwrap();
			r.recv(
				via,
				Msg::Claims {
					origin,
					changes: vec![(key.clone(), live(MAX_COST - 1))],
					floor: 1,
				},
			)
			.unwrap();
		}
		let mut len = 3;
		for event in &self.0 {
			let (via, msg) = match event {
				Dead => (
					2,
					Msg::Dead {
						hop: Hop {
							node: node(5),
							session: 2,
						},
						far: origin,
					},
				),
				Drain => (3, Msg::Drain { node: node(5) }),
				Reopen => (2, route_at(3, 2, 3)),
				Longest | TooLong | Short => {
					len = match event {
						Longest => 31,
						TooLong => 32,
						_ => 3,
					};
					(3, route_at(1, 3, len))
				}
			};
			r.recv(via, msg).unwrap();
		}
		let dead = self.0.contains(&Dead);
		let draining = self.0.contains(&Drain);
		let mut want = Vec::new();
		if !dead || self.0.contains(&Reopen) {
			want.push(2);
		}
		if !dead && len < 32 {
			want.push(3);
		}
		let ways = r.ways(&key);
		if ways.iter().map(|way| way.next).ne(want.iter().copied().map(Next::Via)) {
			return Err("SessionFloorOrHopLimit");
		}
		if ways
			.iter()
			.any(|way| way.claim.cost != MAX_COST || way.claim.draining != draining)
		{
			return Err("SaturatedCostOrNamedDrain");
		}
		if r.best(origin).map(|(via, _)| via) != want.first().copied() {
			return Err("SelectedRoute");
		}
		Ok(())
	}
}

impl Explore for Race {
	fn events(&self, out: &mut Vec<Input>) {
		for stream in [&[Dead, Reopen][..], &[Longest, TooLong, Short], &[Drain]] {
			out.extend(stream.iter().find(|e| !self.0.contains(e)));
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

#[test]
fn remote_floor_drain_and_limits() {
	let init = Race::default();
	for prefix in [&[Dead, Drain, Reopen][..], &[Drain, Longest, TooLong, Short]] {
		klaw::checker(init.clone())
			.find(|s, _| s.0 == prefix)
			.unwrap()
			.expect("boundary reached");
	}
	klaw::checker(init).check().unwrap();
}
