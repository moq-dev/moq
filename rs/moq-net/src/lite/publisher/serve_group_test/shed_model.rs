//! ShedNoWider. Retuning once or twice cannot widen
//! the budget of a hole held for placement or for the first START.

use super::*;
use klaw::{Disabled, Explore, Machine};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Shed {
	initial: Option<(bool, Option<u64>)>,
	retuned: Vec<Option<u64>>,
}

impl Shed {
	async fn replay(&self, resolved: bool, asked: Option<u64>) {
		let mut track = track_producer("test");
		track.received();
		track.await_edge();
		track.request_start(Some(0)).unwrap();
		let live = |max: Option<u64>| lite::Range {
			start: Some(lite::Anchor::Live {
				min: Some(Duration::ZERO),
				max: max.map(Duration::from_millis),
			}),
			..lite::Range::OPEN
		};
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[live(asked)]);
		write_group(&mut track, 0, 0);
		track.give_up(1..2, crate::track::Hole::superseded());
		// Resolved, the drop waits for the first START, which the unknown edge holds back;
		// unresolved, it waits for delivery to resolve.
		if resolved {
			track.start_resolved(0).unwrap();
		}
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(starts(&responses(&mut writer, &log).await), [], "no range is answered");

		for &max in &self.retuned {
			run.update(lite::SubscribeUpdate {
				wanted_group: None,
				priority: 0,
				max_delay: None,
				ranges: lite::Applied::Edit {
					retired: Vec::new(),
					added: Vec::new(),
					retuned: vec![(0, live(max))],
				},
				order: Order::Descending,
			});
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert!(starts(&responses(&mut writer, &log).await).is_empty());
		}
		if !resolved {
			track.start_resolved(0).unwrap();
		}
		track.finish_at(track::Position::group(2)).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let answered = responses(&mut writer, &log).await;
		let drop = answered.iter().find_map(|msg| match msg {
			lite::SubscribeResponse::Old(old) if old.groups == (1..2) => Some(Some(old.max_age)),
			lite::SubscribeResponse::Drop(drop) if drop.groups == (1..2) => Some(None),
			_ => None,
		});
		match (asked, drop.expect("missing verdict")) {
			(None, None) => {}
			// A narrowing retune may tighten the verdict; with none it names exactly what was asked.
			(Some(limit), Some(named)) if self.retuned.iter().flatten().any(|&max| max < limit) => {
				assert!(named <= Duration::from_millis(limit), "{self:?}: {answered:?}")
			}
			(Some(limit), Some(named)) => assert_eq!(named, Duration::from_millis(limit), "{self:?}: {answered:?}"),
			_ => panic!("wrong verdict for {self:?}: {answered:?}"),
		}
	}
}

impl Machine for Shed {
	type Event = (bool, Option<u64>);
	type Output = ();
	fn step(&mut self, event: Self::Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		if self.initial.is_some() {
			self.retuned.push(event.1);
		}
		let (resolved, asked) = *self.initial.get_or_insert(event);
		kio::clock::sim::run_seeded(0, self.replay(resolved, asked));
		Ok(())
	}
}

impl Explore for Shed {
	fn quiet(&self) -> Result<(), &'static str> {
		if self.retuned.len() == 2 {
			Ok(())
		} else {
			Err("PrematureStop")
		}
	}

	fn events(&self, out: &mut Vec<Self::Event>) {
		if self.retuned.len() == 2 {
			return;
		}
		for max in [None, Some(100), Some(1000)] {
			out.push((false, max));
			if self.initial.is_none() {
				out.push((true, max));
			}
		}
	}
}

#[test]
fn lite07_a_held_unjudged_drop_keeps_the_narrowest_max_age() {
	let stats = klaw::checker(Shed::default()).check().unwrap();
	assert_eq!(stats.distinct, 1 + 6 * (1 + 3 + 9));
}
