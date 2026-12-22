//! Exhaustive call-level interleavings. Every prefix runs on fresh tracks,
//! then drops all handles so teardown is checked even halfway through a schedule.
use super::*;
use crate::origin::Link;
use klaw::{Disabled, History};
use std::result::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
	Write(usize),
	Read(usize),
	Pin,
	Unpin,
	Shrink,
	Finish,
	Idle,
	Abort,
	Drop,
	Park,
	Take,
}

use Op::*;

#[derive(Clone, Copy)]
enum Case {
	Lifetime,
	Pressure,
	Session,
	Codec,
}

#[derive(Default)]
struct Seen {
	pinned: bool,
	shrunk: bool,
	expired: bool,
	deferred: bool,
	retired: bool,
	fresh: bool,
	released: bool,
	shed: bool,
	spare: bool,
	floating: bool,
}

fn readable(track: &Producer, key: u64) -> bool {
	let mut group = track.consume().peek_group(key).expect("live edge missing");
	matches!(group.poll_read_frame(&kio::Waiter::noop()), Poll::Ready(Ok(Some(_))))
}

impl History for Case {
	type Event = Op;
	type Observation = Seen;

	fn events(&self, history: &[Op], _: &Seen, out: &mut Vec<Op>) {
		let choices: &[Op] = match self {
			Self::Lifetime => &[Write(1), Read(0), Pin, Unpin, Shrink, Finish, Idle, Abort, Drop],
			Self::Pressure => &[Write(0), Write(1), Read(0), Read(1)],
			Self::Session => &[Write(0), Write(1), Write(2), Shrink],
			Self::Codec => &[Park, Take, Shrink, Write(0), Drop],
		};
		for &op in choices {
			if !history.contains(&op) || matches!(op, Write(_)) {
				out.push(op);
			}
		}
	}

	fn replay(&self, ops: &[Op]) -> Result<Seen, Disabled> {
		let (floor, limit) = match self {
			Self::Session => (Duration::from_secs(5), 35_000),
			_ => (Duration::ZERO, 1 << 30),
		};
		let pool = cache::Pool::new(
			cache::Config::default()
				.with_expiry(cache::DEFAULT_EXPIRY)
				.with_floor(floor),
		);
		let session = |limit| {
			Arc::new(broadcast::Info {
				pool: pool.clone(),
				edges: cache::Edges::new(limit).with_link(Link::Local),
				..Default::default()
			})
		};
		let local = session(Some(limit));
		let other = session(None);
		let mut seen = Seen::default();
		let accounts = {
			let mut a = Producer::new(local.clone(), "low", Info::timed().with_priority(-1));
			let mut b = Producer::new(local.clone(), "high", Info::timed().with_priority(1));
			let mut c = Producer::new(other.clone(), "other", Info::timed());
			let weak = [&a, &b, &c].map(|p| Arc::downgrade(&p.state.read().cache));
			match self {
				Self::Lifetime => {
					finished_group(&mut a, 10_000);
					finished_group(&mut a, 10_000);
					finished_group(&mut b, 10_000);
					let reader = a.consume();
					let mut writer = Some(a);
					let mut pin = None;
					let mut now = crate::clock::Instant::ZERO;
					let mut latest = 0;
					for op in ops {
						match op {
							Write(1) => latest = finished_group(&mut b, 10_000),
							Read(0) => {
								let mut group = reader.peek_group(0).ok_or(Disabled)?;
								assert!(matches!(
									group.poll_read_frame(&kio::Waiter::noop()),
									Poll::Ready(Ok(Some(_)))
								));
							}
							Pin => {
								reader.peek_group(0).ok_or(Disabled)?;
								writer.as_ref().ok_or(Disabled)?;
								pin = Some(reader.pin(0..1).unwrap());
							}
							Unpin => drop(pin.take().ok_or(Disabled)?),
							Shrink => {
								let before = pool.used();
								let held = pool.pins() > 0;
								pool.resize(0);
								seen.shrunk = pool.used() < before;
								if held {
									assert!(reader.peek_group(0).is_some());
									seen.pinned = pool.pins() > 0 && pool.pinned() > 0;
								}
							}
							Finish => drop(writer.take().ok_or(Disabled)?.finish().unwrap()),
							Idle => {
								let ended = writer.is_none();
								// First date undated accesses, then collect the idle population.
								for _ in 0..2 {
									now = now.saturating_add(cache::DEFAULT_EXPIRY * 2);
									pool.poll(now, &kio::Waiter::noop());
								}
								if ended {
									assert!(reader.peek_group(0).is_none(), "ExpiryFreesEndedTracks");
									seen.expired = pin.is_some();
								}
								if pin.is_some() && reader.peek_group(0).is_none() {
									seen.expired = true;
									pin = None;
								}
							}
							Abort | Drop => {
								let mut g = c.append_next().unwrap();
								g.write_frame(Frame::new(g.key_time(), b"x".as_slice())).unwrap();
								if *op == Abort {
									g.abort();
								}
							}
							_ => unreachable!(),
						}
						if pin.is_some() && writer.is_some() && !matches!(op, Idle) {
							assert!(reader.peek_group(0).is_some(), "pinned group was evicted {ops:?}");
						}
						assert!(b.consume().peek_group(latest).is_some(), "LiveEdgeProtected");
						if writer.is_some() {
							assert!(reader.peek_group(1).is_some(), "LiveEdgeProtected");
						}
					}
				}
				Self::Pressure => {
					// One victim per track. The live edges are finished, so no
					// other payment can preempt a payable cold group.
					let mut tracks = [a, b];
					for track in &mut tracks {
						finished_group(track, 50_000);
						finished_group(track, 10_000);
						track.modify().unwrap().charge_debt();
					}
					finished_group(&mut c, 50_000);
					finished_group(&mut c, 10_000);
					let pin = c.consume().pin(0..1).ok_or(Disabled)?;
					let capacity = pool.used();
					pool.resize(capacity);
					let bills = tracks.each_ref().map(|p| p.state.read().cache.extra());
					for &op in ops {
						pool.step(Duration::from_secs(1));
						match op {
							Read(i) => {
								let reader = tracks[i].consume();
								reader.peek_group(0).ok_or(Disabled)?;
								let mut fetch = reader.fetch_group(0, None);
								assert!(matches!(
									kio::Task::poll(&mut *fetch, &kio::Waiter::noop()),
									Poll::Ready(Ok(_))
								));
							}
							Write(i) => {
								// Growth beside the frames goes through the same write
								// ledger, without inserting a third eviction candidate.
								bills[i].add(10_000);
								let mut state = tracks[i].modify().unwrap();
								let Some(slot) = state.data.lookup.get(&0) else {
									return Err(Disabled);
								};
								// Derive the payment from raw counters, apart from the helpers
								// charge_debt calls. No floors or holds, so pins are all it spares.
								let raw = pool.raw_counters();
								assert_eq!((raw.floating, raw.fill_held), (0, 0));
								let pinned = raw.pinned.unsigned_abs();
								let target = capacity.max(pinned);
								let size = slot.cache_size();
								let fresh = slot.cache_accessed() > raw.access_sum / raw.access_count;
								assert_eq!(pool.reclaimable(), raw.used.saturating_sub(pinned));
								let owed = state.data.eviction.debt;
								let rate = if fresh { 1 } else { 2 };
								let payable = raw.used > target && {
									let due = 10_000 * raw.used / target;
									(owed + rate * due).min(raw.used - pinned) >= size
								};
								state.charge_debt();
								assert!(state.data.eviction.debt <= pool.reclaimable());
								let gone = !state.data.lookup.contains_key(&0);
								assert_eq!(gone, payable && !fresh, "EvictionProgressAndFrontier {ops:?}");

								seen.fresh |= fresh && payable;
								seen.deferred |= !payable && state.data.eviction.debt > 0;
								seen.retired |= gone && owed > 0;
								assert!(state.data.lookup.contains_key(&1));
							}
							_ => unreachable!(),
						}
					}
					drop(pin);
				}
				Self::Session => {
					finished_group(&mut a, 10_000);
					finished_group(&mut a, 10_000);
					finished_group(&mut b, 10_000);
					finished_group(&mut c, 10_000);
					finished_group(&mut c, 10_000);
					let mut keys = [1, 0, 1];
					let mut tracks = [a, b, c];
					let mut low = true;
					seen.floating = pool.raw_counters().floating > 0;
					for &op in ops {
						let floors = tracks[0].state.read().floor_len();
						match op {
							Write(i) => {
								if i == 0 && !low {
									return Err(Disabled);
								}
								keys[i] = finished_group(&mut tracks[i], if i == 1 { 30_000 } else { 10_000 });
							}
							Shrink => pool.resize(0),
							_ => unreachable!(),
						}
						if !matches!(op, Shrink) {
							assert!(readable(&tracks[2], keys[2]), "other session shed");
						}
						assert!(readable(&tracks[1], keys[1]), "priority inverted");
						low = readable(&tracks[0], keys[0]);
						seen.floating |= pool.raw_counters().floating > 0;
						assert!(local.edges.used() <= limit);
						let left = tracks.iter().take(2).map(|p| p.state.read().floor_len()).sum::<usize>();
						if !low {
							assert_eq!(left, 0, "shed an edge ahead of a floor");
							seen.shed |= floors > 0;
						}
						seen.released |= floors > 0 && left == 0 && low;
					}
				}
				Self::Codec => {
					// Each encoder lives beside the bill that charged it, as in a group's release.
					let take = |track: &Producer| {
						let bill = track.state.read().cache.extra();
						let encoder = bill.take_encoder();
						(bill, encoder)
					};
					let mut held = Some(take(&a));
					let mut parked = false;
					for op in ops {
						match op {
							Park => {
								let (bill, encoder) = held.take().ok_or(Disabled)?;
								bill.park_encoder(encoder);
								parked = true;
							}
							Take => {
								held = Some(take(&b));
								parked = false;
							}
							Shrink => {
								pool.resize(0);
							}
							Write(0) => {
								finished_group(&mut b, 100);
							}
							Drop => {
								drop(held.take().ok_or(Disabled)?);
								parked = false;
							}
							_ => unreachable!(),
						}
						seen.spare = parked;
					}
				}
			}
			weak
		};
		assert!(
			accounts.iter().all(|account| account.upgrade().is_none()),
			"track debt still owned"
		);
		let kept = if seen.spare {
			crate::model::flate::ENCODER_HEAP
		} else {
			0
		};
		let raw = pool.raw_counters();
		let (used, pinned, pins, floating, held, recorded, proven, access_sum, access_count) = (
			raw.used,
			raw.pinned,
			raw.pins,
			raw.floating,
			raw.fill_held,
			raw.recorded,
			raw.proven,
			raw.access_sum,
			raw.access_count,
		);
		assert_eq!(
			(
				used,
				pinned,
				pins,
				floating,
				held,
				recorded,
				proven,
				access_sum,
				access_count
			),
			(kept, kept as i64, 0, 0, 0, 0, 0, 0, 0),
			"NoLeakedCharges {ops:?}"
		);
		assert_eq!((local.edges.raw_used(), other.edges.raw_used()), (0, 0));
		Ok(seen)
	}
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive production cache histories")]
fn pool_lifetimes() {
	klaw::history(Case::Lifetime, 4)
		.cover("pin above capacity", |_, s| s.pinned)
		.cover("shrink evicts", |_, s| s.shrunk)
		.cover("ended with stalled pin", |_, s| s.expired)
		.check()
		.unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive production cache histories")]
fn pool_pressure() {
	klaw::history(Case::Pressure, 4)
		.cover("payable but fresh", |_, s| s.fresh)
		.cover("carried debt paid", |_, s| s.deferred && s.retired)
		.check()
		.unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive production cache histories")]
fn pool_sessions() {
	klaw::history(Case::Session, 3)
		.cover("floor released without shedding", |_, s| s.released)
		.cover("only low priority shed", |_, s| s.shed)
		.cover("unbudgeted floor", |_, s| s.floating)
		.check()
		.unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "allocates deflate encoders per history")]
fn pool_encoders() {
	klaw::history(Case::Codec, 3)
		.cover("retained spare", |_, s| s.spare)
		.check()
		.unwrap();
}
