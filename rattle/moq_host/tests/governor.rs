//! What all tracks of a node cache together.

mod net;

use std::collections::BTreeMap;

use moq_host::{End, Finish, Got, Governor, Origin, Prev, Since, Track, Wrote};
use net::{Net, Random};

const VERSIONS: std::ops::RangeInclusive<u64> = if cfg!(miri) { 7..=7 } else { 1..=7 };

fn hub(version: u64, budget: u64) -> Net {
	let mut net = Net::new(4);
	net.nodes[1].governor = Some(Governor::new(budget));
	net.link(0, 1, version, false);
	net.link(2, 1, version, false);
	net.link(3, 1, version, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	net
}

fn close(mut net: Net) {
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// With nothing to cache, whoever reads what is live still gets it, also two of them at once, and so does whoever wants what is over.
#[test]
fn without_a_budget_everything_still_gets_through() {
	for version in VERSIONS {
		let mut net = hub(version, 0);
		let number = net.nodes[0].create("room", "cam", "video", false);
		let readers = [2, 3].map(|at| (at, net.nodes[at].subscribe("room", "video")));
		net.run();
		for key in 0..5 {
			net.nodes[0].write(number, key, &[b"one"]);
			net.run();
			for (at, reader) in readers {
				assert_eq!(
					net.nodes[at].poll(reader),
					Got::Group { key, frame: 0 },
					"version {version}"
				);
				assert_eq!(net.nodes[at].frames(reader, key), (vec![b"one".to_vec()], true));
			}
		}
		for (at, reader) in readers {
			net.nodes[at].unsubscribe(reader);
		}
		net.run();
		// moq-lite-01 and -02 have no way to ask for that.
		if version > 2 {
			let late = net.nodes[3].subscribe_from(
				"room",
				"video",
				Since::Position { group: 1, frame: 0 },
				End::BeforeKey(3),
			);
			let mut heard = Vec::new();
			for _ in 0..20 {
				match net.nodes[3].poll(late) {
					Got::Group { key, .. } => heard.push((key, net.nodes[3].frames(late, key).0.len())),
					Got::Pending => net.wait(1_000_000_000),
					Got::Dropped { .. } | Got::Again => {}
					_ => break,
				}
			}
			assert_eq!(heard, [(1, 1), (2, 1)], "version {version}");
		}
		let totals = net.nodes[1].governor.as_ref().unwrap().totals();
		assert_eq!((totals.used, totals.capacity), (0, 0), "version {version}");
		close(net);
	}
}

/// Whoever needs more gets it from those that don't any more, though nobody touches those.
#[test]
#[cfg_attr(miri, ignore = "as slow as all that fills the budget")]
fn an_idle_track_gives_back() {
	const BUDGET: u64 = 1 << 20;
	let mut net = hub(7, BUDGET);
	let frame = vec![1; 16 << 10];
	let numbers: Vec<_> = (0..4)
		.map(|at| net.nodes[0].create("room", "cam", &format!("video{at}"), false))
		.collect();
	let readers: Vec<_> = (0..4)
		.map(|at| net.nodes[2].subscribe("room", &format!("video{at}")))
		.collect();
	net.run();
	for (number, reader) in numbers.iter().zip(&readers) {
		for key in 0..200 {
			net.nodes[0].write(*number, key, &[&frame]);
			net.run();
			assert_eq!(net.nodes[2].poll(*reader), Got::Group { key, frame: 0 });
			net.nodes[2].frames(*reader, key);
		}
		let cached = net.nodes[1].cached("room", &format!("video{}", number - numbers[0]));
		// Each of the others keeps an eighth, and one in sixteen is for tracks yet to come.
		assert!(cached.used > BUDGET / 2, "{cached:?}");
	}
	let totals = net.nodes[1].governor.as_ref().unwrap().totals();
	assert!(totals.used <= BUDGET && totals.used > BUDGET * 3 / 4, "{totals:?}");
	close(net);
}

/// Tracks that come, go, fill and wait in any order, visited late or not, never may hold more than the budget. Once all are visited,
/// that is also so after it went down, and the totals are those of all that ever were.
#[test]
fn any_order_of_tracks_fits_the_budget() {
	for seed in 1..=if cfg!(miri) { 2 } else { 60u64 } {
		let mut random = Random::new(seed);
		let mut origin = Origin::new(1, 1).unwrap();
		origin.publish("room", "cam").unwrap();
		let mut budget = 1 << (12 + random.below(8));
		let mut governor = Governor::new(budget);
		// What a budget that went down still has to get back.
		let mut bound = budget;
		let mut tracks: BTreeMap<u32, (Track, u64)> = BTreeMap::new();
		let mut gone = (0, 0, 0, 0);
		for step in 0..if cfg!(miri) { 60 } else { 400 } {
			match random.below(12) {
				0 | 1 => {
					let number = origin.number("room", "cam", &format!("{step}")).unwrap();
					let mut track = Track::new(&mut origin, number, 0, 4096, 1024).unwrap();
					assert!(track.publish(&mut origin, 0, 0, None, false, 1));
					track.govern(&mut governor);
					tracks.insert(number, (track, 0));
				}
				2 if !tracks.is_empty() => {
					let at = random.below(tracks.len() as u64) as usize;
					let number = *tracks.keys().nth(at).unwrap();
					let (mut track, _) = tracks.remove(&number).unwrap();
					track.ungovern(&mut governor);
					let cached = track.cached();
					gone = (
						gone.0 + cached.charged,
						gone.1 + cached.hits,
						gone.2 + cached.misses,
						gone.3 + cached.evictions,
					);
					assert!(track.close(&mut origin, 1));
				}
				3 => {
					bound = bound.max(budget);
					let most = 1 << (6 + random.below(14));
					budget = random.below(most);
					governor.resize(budget);
					bound = bound.max(budget);
				}
				4 | 5 => {
					// Whoever is told to visit does in its own time.
					let count = random.below(4);
					for _ in 0..count {
						if let Some(number) = governor.next() {
							tracks
								.get_mut(&number)
								.expect("a track that is there")
								.0
								.govern(&mut governor);
						}
					}
				}
				_ if !tracks.is_empty() => {
					let at = random.below(tracks.len() as u64) as usize;
					let (track, key) = tracks.values_mut().nth(at).unwrap();
					for _ in 0..random.below(8) {
						assert!(track.open(*key, if *key == 0 { Prev::First } else { Prev::Group(*key - 1) }, 1));
						let bytes = vec![0; random.below(4000) as usize];
						assert_eq!(track.append(*key, *key, &bytes, None, 1), Wrote::Kept);
						track.end(*key, Finish::Whole { end_ts: None }, 1);
						*key += 1;
						track.step(1);
						track.carry(&mut origin, 1);
					}
					if random.below(3) > 0 {
						track.govern(&mut governor);
					}
				}
				_ => {}
			}
			let held: u64 = tracks.values().map(|(track, _)| track.cached().capacity).sum();
			assert_eq!(held, governor.granted(), "seed {seed}, step {step}");
			assert!(held <= bound, "seed {seed}, step {step}: {held} of {bound}");
			if random.below(10) == 0 {
				for round in 0.. {
					assert!(round < 10_000, "seed {seed}, step {step}: the governor is never quiet");
					let Some(number) = governor.next() else { break };
					tracks
						.get_mut(&number)
						.expect("a track that is there")
						.0
						.govern(&mut governor);
				}
				assert!(governor.granted() <= budget, "seed {seed}, step {step}");
				bound = budget;
			}
		}
		for (track, _) in tracks.values_mut() {
			track.govern(&mut governor);
		}
		let mut sum = (gone.0, gone.1, gone.2, gone.3);
		let mut used = 0;
		for (track, _) in tracks.values() {
			let cached = track.cached();
			sum = (
				sum.0 + cached.charged,
				sum.1 + cached.hits,
				sum.2 + cached.misses,
				sum.3 + cached.evictions,
			);
			used += cached.used;
		}
		let totals = governor.totals();
		assert_eq!(
			(totals.charged, totals.hits, totals.misses, totals.evictions),
			sum,
			"seed {seed}"
		);
		assert_eq!((totals.used, totals.capacity), (used, budget), "seed {seed}");
		for (_, (mut track, _)) in tracks {
			track.ungovern(&mut governor);
			assert!(track.close(&mut origin, 1));
		}
		assert_eq!((governor.granted(), governor.totals().used), (0, 0));
		governor.close();
	}
}

/// The budget goes down to less than two bytes for each track, and by so little that the part of the only busy one is smaller by less
/// than an eighth. It still gives that back.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_busy_track_gives_back_what_the_budget_lost() {
	let mut origin = Origin::new(1, 1).unwrap();
	origin.publish("room", "cam").unwrap();
	let mut governor = Governor::new(1 << 20);
	let mut tracks = BTreeMap::new();
	let mut busy = None;
	for name in 0..400 {
		let number = origin.number("room", "cam", &format!("{name}")).unwrap();
		let mut track = Track::new(&mut origin, number, 0, 4096, 4).unwrap();
		assert!(track.publish(&mut origin, 0, 0, None, false, 1));
		track.govern(&mut governor);
		busy = busy.or(Some(number));
		tracks.insert(number, track);
	}
	let busy = busy.unwrap();
	// A group with one empty frame costs 320 bytes.
	let fill = |tracks: &mut BTreeMap<u32, Track>, governor: &mut Governor, key: u64| {
		let track = tracks.get_mut(&busy).unwrap();
		for key in [key, key + 1] {
			assert!(track.open(key, if key == 0 { Prev::First } else { Prev::Group(key - 1) }, 1));
			assert_eq!(track.append(key, key, &[], None, 1), Wrote::Kept);
			track.end(key, Finish::Whole { end_ts: None }, 1);
			track.step(1);
			track.govern(governor);
		}
		assert_eq!(track.cached().used, 640);
	};
	fill(&mut tracks, &mut governor, 0);
	governor.resize(800);
	assert_eq!(governor.next(), Some(busy));
	// It is still busy when the budget goes down again, before the others gave back theirs.
	fill(&mut tracks, &mut governor, 2);
	assert_eq!(tracks[&busy].cached().capacity, 640);
	governor.resize(600);
	while let Some(number) = governor.next() {
		tracks.get_mut(&number).unwrap().govern(&mut governor);
	}
	// A sixteenth is for tracks yet to come.
	assert_eq!((governor.granted(), tracks[&busy].cached().capacity), (563, 563));
	for (_, mut track) in tracks {
		track.ungovern(&mut governor);
		assert!(track.close(&mut origin, 1));
	}
	governor.close();
}

/// Whoever looks at the memory after so many bytes is told once they were cached, and once there is no governor any more.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_waiter_hears_of_what_was_cached() {
	let mut net = hub(7, 1 << 20);
	let number = net.nodes[0].create("room", "cam", "video", false);
	net.nodes[2].subscribe("room", "video");
	net.run();
	let governor = net.nodes[1].governor.as_mut().unwrap();
	assert!(governor.wait(1, 100_000));
	assert!(governor.wait(2, 300_000));
	assert!(governor.wait(3, 100_000));
	governor.cancel(3);
	assert!(!governor.wait(4, 0));
	assert_eq!(governor.due(), None);
	for key in 0..20 {
		net.nodes[0].write(number, key, &[&[1; 10_000]]);
		net.run();
	}
	let governor = net.nodes[1].governor.as_mut().unwrap();
	assert_eq!((governor.due(), governor.due()), (Some(1), None));
	assert_eq!(governor.close(), [2]);
	governor.close();
	net.nodes[1].governor = None;
	close(net);
}
