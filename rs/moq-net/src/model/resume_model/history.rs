//! Every short history of one reader, where [`super::case`] samples long ones.
//!
//! `reader_model` follows a reader of the whole track. These are what it leaves out: the ranges
//! and local bounds a reader edits as it goes, groups a route gives up or refuses to fetch, the
//! drops reported for them, and expiry, across a switch between two routes. The rule is the
//! model's own: the reader gets what one plain cursor on the track would, and says what it
//! passed (`MatchesTrack`), whether the track then ends or goes on.

use super::*;
use klaw::{Disabled, History};

/// Written whole, group 1 has two frames and group 2 has three.
const WHOLE: usize = 3;

/// A reader of the first groups' histories, joining before anything else happens.
struct Edits {
	spec: Spec,
	/// What every history starts with, so a search splits by its first event.
	first: Option<Op>,
}

/// What a history came to, for the goals to ask.
#[derive(Debug, Default)]
struct Seen {
	broken: bool,
	/// The reader was told it lost a group.
	dropped: bool,
	/// An edit left out a group it had read.
	left: bool,
	/// Its read of a bounded range ended, though the track had not.
	ended: bool,
	/// A route refused to fetch a group.
	refused: bool,
	/// It took a group only the second route had whole.
	moved: bool,
}

impl Edits {
	/// Every event of `history`, the first included.
	fn whole<'a>(&'a self, history: &'a [Op]) -> impl Iterator<Item = &'a Op> + Clone {
		self.first.iter().chain(history)
	}

	/// Play `history`, then have every route catch up and, for `finish`, end the track.
	fn play(&self, history: &[Op], finish: bool) -> Seen {
		kio::clock::sim::run(async {
			let mut model = Model::new(false);
			model.up(0, 0);
			let join = Op::Join {
				reader: 0,
				spec: self.spec,
			};
			let mut seen = Seen::default();
			for op in std::iter::once(&join).chain(self.whole(history)) {
				if let Err(err) = async {
					model.apply(op).await?;
					model.settle().await
				}
				.await
				{
					eprintln!("{err}");
					seen.broken = true;
					return seen;
				}
			}
			if let Some(reader) = &model.readers[0] {
				let routes = &model.identities[0].routes;
				let whole = |slot: usize, group| routes[slot].as_ref().is_some_and(|copy| copy.complete(group));
				seen.ended = matches!(reader.end, Some(Ok(())));
				seen.moved = reader.handed.iter().any(|group| whole(1, *group) && !whole(0, *group));
			}
			if let Err(err) = model.conclude(finish).await {
				eprintln!("{err}");
				seen.broken = true;
			}
			if let Some(reader) = &model.readers[0] {
				seen.dropped = !reader.dropped.is_empty();
				seen.left = !reader.released.is_empty();
			}
			seen.refused = model.refused;
			seen
		})
	}
}

impl History for Edits {
	type Event = Op;
	type Observation = Seen;

	fn events(&self, history: &[Op], _: &Seen, out: &mut Vec<Op>) {
		let identity = 0;
		let mut up = [true, false];
		for op in self.whole(history) {
			match *op {
				Op::Up { slot, .. } => up[slot] = true,
				Op::Down { slot, .. } => up[slot] = false,
				_ => {}
			}
		}
		for (slot, up) in up.into_iter().enumerate() {
			if !up {
				out.push(Op::Up { identity, slot });
				continue;
			}
			out.push(Op::Down { identity, slot });
			for group in 0..3 {
				let write = |frames| Op::Write {
					identity,
					slot,
					group: Some(group),
					frames,
				};
				out.extend([write(WHOLE), Op::GiveUp { identity, slot, group }]);
				if group == 1 {
					out.push(write(1));
				}
			}
		}
		// A route that came back starts over, but the same edit twice in a row changes nothing.
		let down = self.whole(history).any(|before| matches!(before, Op::Down { .. }));
		out.retain(|op| down || self.whole(history).all(|before| before != op));
		let reader = 0;
		for range in [None, Some((0, 1)), Some((1, 3))] {
			out.push(Op::Ranges { reader, range });
			out.push(Op::Bounds { reader, range });
		}
		out.push(Op::Expire);
		out.retain(|op| self.whole(history).last() != Some(op));
	}

	fn replay(&self, history: &[Op], _: &mut klaw::ReplayCx) -> Result<Seen, Disabled> {
		let (on, over) = (self.play(history, false), self.play(history, true));
		Ok(Seen {
			broken: on.broken || over.broken,
			dropped: on.dropped,
			left: on.left,
			ended: on.ended,
			refused: on.refused,
			moved: on.moved,
		})
	}

	fn invariant(&self, seen: &Seen) -> Result<(), &'static str> {
		match seen.broken {
			true => Err("MatchesTrack"),
			false => Ok(()),
		}
	}

	fn quiet(&self, _: &Seen) -> Result<(), &'static str> {
		Ok(())
	}
}

fn edits(ordered: bool, first: Option<Op>) -> Edits {
	let spec = Spec {
		ordered,
		budget: Budget::Hour,
		range: None,
		// An ordered read reports its drops in turn.
		drops: !ordered,
	};
	Edits { spec, first }
}

/// Search every history of up to `depth` events, which must meet each case the model leaves out.
fn search(ordered: bool, depth: usize) {
	klaw::history(edits(ordered, None))
		.up_to(depth)
		.cover("told of a loss", |_, seen| seen.dropped)
		.cover("left a read group out", |_, seen| seen.left)
		.cover("ended with its range", |_, seen| seen.ended)
		.cover("refused a fetch", |_, seen| seen.refused)
		.cover("read on from the next route", |_, seen| seen.moved)
		.check()
		.unwrap_or_else(|err| panic!("{err}"));
}

#[test]
#[cfg_attr(miri, ignore = "replays reader histories")]
fn a_reader_editing_its_ranges_matches_the_track() {
	search(false, 2);
}

#[test]
#[cfg_attr(miri, ignore = "replays reader histories")]
fn an_ordered_reader_editing_its_ranges_matches_the_track() {
	search(true, 2);
}

/// The same searches three events deeper. `just test resume-reader` runs them.
mod sweep {
	use super::*;
	use std::sync::Mutex;

	/// Search every history of up to `depth` events, those starting alike on one thread.
	fn split(ordered: bool, depth: usize) {
		let mut firsts = Vec::new();
		edits(ordered, None).events(&[], &Seen::default(), &mut firsts);
		let next = Mutex::new(firsts.into_iter());
		let threads = std::thread::available_parallelism().map_or(1, |cores| cores.get());
		std::thread::scope(|scope| {
			for _ in 0..threads {
				scope.spawn(|| {
					loop {
						let Some(first) = next.lock().unwrap().next() else {
							break;
						};
						let checked = klaw::history(edits(ordered, Some(first.clone())))
							.up_to(depth - 1)
							.check();
						match checked {
							Ok(report) => println!("ordered {ordered}, {first:?}: {:?}", report.stats),
							Err(err) => panic!("after {first:?}: {err}"),
						}
					}
				});
			}
		});
	}

	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn edited() {
		split(false, 5);
	}

	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn edited_ordered() {
		split(true, 5);
	}
}
