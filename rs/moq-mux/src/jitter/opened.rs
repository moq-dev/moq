use super::*;

const DELAY: Duration = Duration::from_millis(100);

/// What the runs reached, so none of the cases below goes untested.
#[derive(Debug, Default)]
struct Reached {
	/// Pushes onto the previous generation while the current one had frames queued.
	lagging: u64,
	/// Pushes, sheds and handoffs that took the earliest frame out.
	pushed: u64,
	shed: u64,
	handoff: u64,
}

/// A seeded generator, so a failure replays.
pub(super) struct Random(pub(super) u64);

impl Random {
	pub(super) fn below(&mut self, end: u64) -> u64 {
		self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
		(self.0 >> 33) % end
	}
}

fn check(engine: &Engine<u16, u64>) -> Option<Instant> {
	engine.previous.as_ref()?;
	let scan = engine.current().map(|(_, deadline)| deadline).min();
	assert_eq!(engine.opened(), scan);
	scan
}

/// Four tracks cross each jump one by one, handed to other publishers and back, with frames late,
/// out of order, discarded and shed.
async fn run(seed: u64, reached: &mut Reached) {
	let mut random = Random(seed);
	let start = kio::clock::now();
	let mut buffer = Buffer::<u16, u64>::new(DELAY);
	let waiter = kio::Waiter::noop();
	// Where each jump moved the timeline, and how many of them each track has crossed.
	let mut jumps = vec![10_000];
	let mut crossed = BTreeMap::<u16, usize>::new();
	// Each publisher's tracks are its own four keys, from this one.
	let (mut playing, mut newest) = (0, 0);

	for item in 0..300 {
		let before = check(&buffer);
		let op = random.below(100);
		match op {
			0..60 => {
				let replacing = buffer.is_committed() || (buffer.has_pending() && random.below(2) == 0);
				let key = if replacing { newest } else { playing } + random.below(4) as u16;
				let crossed = crossed.entry(key).or_default();
				if random.below(4) == 0 {
					*crossed = jumps.len() - 1;
				}
				let now = kio::clock::now();
				let elapsed = (now - start).as_millis() as u64;
				let late = if random.below(8) == 0 { 150 } else { 0 };
				let arrival = Arrival {
					arrived: now,
					read: now,
					deadline_floor: None,
					decode: Timestamp::from_millis(jumps[*crossed] + elapsed + random.below(60) - late)
						.unwrap()
						.try_into()
						.unwrap(),
					restart: *crossed as u64,
					sync: random.below(3) > 0,
					leading: random.below(8) == 0,
					bytes: 0,
					delivered: Delivered::default(),
					item,
				};
				// A source the buffer refuses ends its run, as it ends the export.
				if buffer.push(key, arrival).is_err() {
					return;
				}
				if let Some(previous) = &buffer.previous
					&& before.is_some()
					&& let Some((generation, _, _, last, ..)) =
						buffer.tracks.get(&key).and_then(|track| track.queue.back())
					&& (*generation, *last) == (previous.clock.generation, item)
				{
					reached.lagging += 1;
				}
			}
			60..75 => tokio::time::advance(Duration::from_millis(random.below(40))).await,
			75..90 => {
				while let Poll::Ready(next) = buffer.poll_next(&waiter) {
					let Ok(ready) = next else { return };
					if random.below(3) == 0 {
						buffer.discard(&ready);
					}
				}
			}
			90..94 => jumps.push(10_000 + random.below(20) * 1_000),
			94 => buffer.shed(kio::clock::now().saturating_add(Duration::from_millis(random.below(150)))),
			_ if buffer.is_committed() && random.below(2) == 0 => buffer.cancel(),
			_ if buffer.is_committed() => {
				buffer.adopted();
				playing = newest;
			}
			_ if buffer.has_pending() => match buffer.poll_pending(&waiter) {
				Poll::Ready(Ok(ready)) if random.below(2) == 0 => buffer.commit(ready).unwrap(),
				Poll::Ready(Ok(ready)) => buffer.hold_pending(ready),
				Poll::Ready(Err(_)) => buffer.cancel(),
				Poll::Pending => {}
			},
			_ if buffer.pending_failed() => buffer.cancel(),
			_ => {
				newest += 4;
				buffer.start(newest..newest + 4, newest..newest + 4);
			}
		}
		if let Some(pending) = buffer.pending() {
			check(&pending.engine);
		}
		let after = check(&buffer);
		if buffer.previous.is_some() && before.is_some() && after.is_none_or(|after| Some(after) > before) {
			match op {
				0..60 => reached.pushed += 1,
				94 => reached.shed += 1,
				95.. => reached.handoff += 1,
				_ => {}
			}
		}
	}
}

/// The kept earliest deadline is the one a scan of every queued frame finds, whatever is pushed,
/// released, dropped or handed off around a jump.
#[test]
fn the_kept_deadline_is_the_earliest_queued() {
	let mut reached = Reached::default();
	for seed in 0..200 {
		tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.start_paused(true)
			.build()
			.unwrap()
			.block_on(run(seed, &mut reached));
	}
	let Reached {
		lagging,
		pushed,
		shed,
		handoff,
	} = reached;
	assert!(lagging > 0 && pushed > 0 && shed > 0 && handoff > 0, "{reached:?}");
}
