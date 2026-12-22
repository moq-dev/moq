//! Under pressure the record may compact after any handout or report.
//! A held handout can still go back unread. A pending drop is not a report.
use super::*;
use klaw::{Disabled, Explore, Machine};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Key {
	#[default]
	Fresh,
	Handed,
	Held,
	Pending,
	Final,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Pressure([Key; 3]);

impl Machine for Pressure {
	type Event = (usize, Key);
	type Output = ();
	fn step(&mut self, (i, next): Self::Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.0[i] = next;
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let mut record = Record::default();
		let mut reader = Standing {
			reports: true,
			..Default::default()
		};
		for (key, state) in (0..).zip(self.0) {
			match state {
				Key::Fresh => {}
				Key::Handed => {
					record.delivered.insert(key);
					reader.handed = Some(key);
				}
				Key::Held => {
					record.delivered.insert(key);
					record.tell(key..key + 1, Report::Final);
					reader.held = Some(key);
				}
				Key::Pending => {
					record.delivered.insert(key);
					record.pending.insert(key..key + 1, Pending::own(Hole::superseded()));
				}
				Key::Final => record.tell(key..key + 1, Report::Final),
			}
		}
		record.fold(&reader, &(), Fold::Debt);
		if let Some(key) = reader.held {
			record.untell(key..key + 1);
		}
		let missing = record.untold(0..3);
		for (key, state) in (0..).zip(self.0) {
			let final_key = state == Key::Final;
			if record.told(key) != final_key || missing.contains(&key) == final_key {
				return Err("FoldPreservesReports");
			}
			if record.report(key..key + 1, &Hole::superseded(), false).is_some() == final_key {
				return Err("NamedOnce");
			}
		}
		Ok(())
	}
}

impl Explore for Pressure {
	fn quiet(&self) -> Result<(), &'static str> {
		if !self.0.contains(&Key::Fresh) {
			Ok(())
		} else {
			Err("PrematureStop")
		}
	}

	fn events(&self, out: &mut Vec<Self::Event>) {
		for (i, key) in self.0.iter().enumerate() {
			if *key != Key::Fresh {
				continue;
			}
			for next in [Key::Handed, Key::Held, Key::Pending, Key::Final] {
				if matches!(next, Key::Handed | Key::Held) && self.0.contains(&next) {
					continue;
				}
				out.push((i, next));
			}
		}
	}
}

#[test]
fn pressure_cannot_fold_an_unreported_key() {
	let stats = klaw::checker(Pressure::default()).check().unwrap();
	assert_eq!(stats.distinct, 27 + 2 * 3 * 9 + 6 * 3);
}
