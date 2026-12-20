//! Replay each history on both full checkpoints and a one-record suffix. Record values
//! are their absolute indices, so replaying the wrong suffix is observable too.

use klaw::{Disabled, Explore, Machine};

use super::{Config, Decoder, Encoder, Event, decoder::Codec};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Edit {
	Push,
	Pop(u64),
	Roll,
	// Lose the rest of this group, or join late if no header has arrived yet.
	Lose,
}
use Edit::*;

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct Window(Vec<Edit>);

impl Window {
	fn replay(&self, config: Config) -> Result<bool, &'static str> {
		let limit = config.checkpoint_records;
		let mut encoder = Encoder::new(config);
		let mut decoder = Decoder::<u64>::new(Default::default());
		let mut codec = Codec::new();
		let mut published = 0..0;
		let mut observed = None;
		let mut lost = false;
		let mut skipped = false;
		for &edit in &self.0 {
			let frame = match edit {
				Push => {
					let pending = encoder.push(&published.end).unwrap();
					published.end += 1;
					pending
				}
				Pop(n) => {
					published.start += n;
					encoder.pop(n).unwrap().unwrap()
				}
				Roll => {
					lost = false;
					encoder.snapshot().unwrap()
				}
				Lose => {
					lost = true;
					continue;
				}
			};
			if !lost {
				if frame.keyframe {
					codec = Codec::new();
				}
				decoder.decode(&mut codec, &frame.payload).unwrap();

				// The first header adopts its offset. Thereafter every unseen index is
				// either available now or permanently skipped, even if already evicted.
				let old = observed
					.replace(published.clone())
					.unwrap_or(published.start..published.start);
				let mut events = Vec::new();
				let popped = old.start..old.end.min(published.start);
				if !popped.is_empty() {
					events.push(Event::Pop(popped));
				}
				let mut available = published.start;
				if frame.keyframe
					&& let Some(limit) = limit
				{
					available = available.max(published.end.saturating_sub(limit.get() as u64));
				}
				if old.end < available {
					events.push(Event::Skip(old.end..available));
				}
				for index in old.end.max(available)..published.end {
					events.push(Event::Push { index, value: index });
				}
				let actual: Vec<_> = std::iter::from_fn(|| decoder.next_event()).collect();
				let mut next = old.end;
				for event in &actual {
					match event {
						Event::Push { index, value } => {
							if *index < next || index != value {
								return Err("StrictIndexOrder");
							}
							next = index + 1;
						}
						Event::Skip(_) => skipped = true,
						Event::Pop(_) => {}
					}
				}
				if actual != events {
					return Err("GapAccountingExact");
				}
			}
			frame.commit();
			if encoder.range() != published || decoder.range() != observed.clone().unwrap_or(0..0) {
				return Err("RangeMatchesReconstructed");
			}
		}
		Ok(skipped)
	}
}

impl Machine for Window {
	type Event = Edit;
	type Output = ();

	fn step(&mut self, edit: Edit, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.0.push(edit);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		self.replay(Config::default())?;
		self.replay(Config::default().with_checkpoint_records(1.try_into().unwrap()))?;
		Ok(())
	}
}

impl Explore for Window {
	fn events(&self, out: &mut Vec<Edit>) {
		if self.0.len() == 6 {
			return;
		}
		let mut len = 0;
		let mut lost = false;
		for edit in &self.0 {
			match edit {
				Push => len += 1,
				Pop(n) => len -= n,
				Lose => lost = true,
				Roll => lost = false,
			}
		}
		out.extend([Push, Roll]);
		out.extend((1..=len).map(Pop));
		if !lost {
			out.push(Lose);
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive history replay")]
fn checkpoints() {
	let search = || klaw::checker(Window::default());
	search().check().unwrap();
	assert!(search().find(|w, _| w.0 == [Push, Roll, Push]).unwrap().is_some());
	assert!(
		search()
			.find(|w, _| w.0 == [Push, Lose, Push, Pop(2), Roll] && w.replay(Config::default()) == Ok(true))
			.unwrap()
			.is_some()
	);
}
