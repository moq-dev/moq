//! Interleave publisher streams with reads. Drain each replay to Pending or EOF
//! to catch stalls even at prefixes where no further read is scheduled.
//! Separate the order, hole, expiry and startup cases to bound the search.
use crate::container::{Container, Delay, Frame, Kind, Playout, Read, Writer};
use moq_net::{Timestamp, frame, track};
use std::{task::Poll, time::Duration};

struct Video;

fn ts(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

impl Container for Video {
	type Error = crate::Error;

	fn kind(&self) -> Kind {
		Kind::Video
	}

	fn write(&self, _: &mut Writer<'_>, _: &[Frame]) -> crate::Result<()> {
		unreachable!("publisher writes transport frames directly")
	}

	fn end(&self, f: &Frame) -> Option<Timestamp> {
		f.payload.is_empty().then_some(f.timestamp)
	}

	fn decode(&self, f: frame::Frame) -> crate::Result<Vec<Frame>> {
		// The transport time never decreases. Two pictures in one packet
		// deliberately reverse presentation order.
		if f.timestamp == ts(30) {
			return Ok(vec![
				Frame::new(ts(30), b"P".as_slice()),
				Frame::new(ts(10), b"B".as_slice()),
			]);
		}
		Ok(vec![Frame::new(f.timestamp, f.payload)])
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
	Open,
	Pictures,
	Trailing,
	Close,
	Cut,
	Next,
	Advance,
	Third,
	ReadPair,
	Marker,
	Skip,
	Lost,
	ReadOne,
	Tick,
	Finish,
	Abort,
}
use Op::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
	Picture(u64, u64, u8),
	Gap,
	End(u64, u64),
	Eof,
	Failure,
}
use Item::*;

fn poll(reader: &mut super::Consumer<Video>) -> Option<Item> {
	let Poll::Ready(result) = reader.poll_read(&kio::Waiter::noop()) else {
		return None;
	};
	Some(match result {
		Ok(Some(Read::Frame { group, frame })) => Picture(group, frame.timestamp.value(), frame.payload[0]),
		Ok(Some(Read::End { group, end })) => End(group, end.value()),
		Ok(Some(Read::Gap { .. })) => Gap,
		Ok(None) => Eof,
		Err(_) => Failure,
	})
}

#[derive(Clone, Copy, Debug)]
enum Case {
	Order,
	Hole,
	Expiry,
	Backlog { min: u64, warmup: u64 },
}

#[derive(Debug, PartialEq, Eq)]
struct Trace {
	ops: Vec<Op>,
	items: Vec<Item>,
}

impl klaw::History for Case {
	type Event = Op;
	type Observation = Trace;

	fn events(&self, h: &[Op], _: &Trace, out: &mut Vec<Op>) {
		if matches!(h.last(), Some(Finish | Abort)) {
			return;
		}
		let has = |op| h.contains(&op);
		if !has(Open) {
			out.push(Open);
		}
		if !has(Next) && (has(Open) || matches!(self, Self::Order)) {
			out.push(Next);
		}
		if has(Open) && !has(ReadOne) && !has(ReadPair) {
			out.push(ReadOne);
			if has(Pictures) && !has(Close) {
				out.push(ReadPair);
			}
		}
		let closed = has(Close) || has(Cut);
		match self {
			Self::Order => {
				if has(Open) && !closed {
					if !has(Pictures) {
						out.push(Pictures);
					} else if !has(Trailing) {
						out.push(Trailing);
					}
					out.push(Close);
					if (has(ReadOne) || has(ReadPair)) && !has(Trailing) {
						out.push(Cut);
					}
				}
				if has(Next) && !has(Marker) {
					out.push(Marker);
				}
				if closed && has(Marker) {
					out.extend([Finish, Abort]);
				}
			}
			Self::Hole => {
				if has(Open) && !closed {
					out.push(Close);
				}
				if !has(Skip) && !has(Lost) {
					out.extend([Skip, Lost]);
				}
				if closed && has(Next) && (has(Skip) || has(Lost)) {
					out.extend([Finish, Abort]);
				}
			}
			Self::Expiry => {
				if has(Next) && !has(Advance) {
					out.push(Advance);
				}
				if has(Open) && !has(Tick) {
					out.push(Tick);
				}
			}
			Self::Backlog { .. } => {
				if has(Next) && !has(Third) {
					out.push(Third);
				}
			}
		}
	}

	fn quiet(&self, _: &Trace) -> Result<(), &'static str> {
		Ok(())
	}

	fn replay(&self, h: &[Op], _: &mut klaw::ReplayCx) -> Result<Trace, klaw::Disabled> {
		use kio::clock::sim;
		sim::run_seeded(0, async {
			let track = moq_net::broadcast::Info::new()
				.produce()
				.create_track(
					"video",
					hang::container::track_info(0)
						.with_timescale(moq_net::Timescale::MILLI)
						.with_max_age(None),
				)
				.unwrap();
			let (min, max, warmup) = match *self {
				Self::Expiry => (0, 20, 0),
				Self::Backlog { min, warmup } => (min, 60, warmup),
				_ => (0, 500, 0),
			};
			let ms = Duration::from_millis;
			let playout = Playout::new(Delay::default().with_min(ms(min)).with_max(ms(max)), ms(warmup));
			// Keep all groups available to the mux even when its own startup budget is small.
			let mut reader = playout.consumer(track.subscribe(track::Subscription::from(track::Range::ALL)), Video);
			let requests = track.requests();
			requests.skip_groups(1..if matches!(self, Self::Hole) { 50 } else { 100 });
			if matches!(self, Self::Hole) {
				requests.skip_groups(51..100);
			}
			requests.skip_groups(101..200);
			let mut first = None;
			let mut next = None;
			let mut owner = Some(track);
			let mut finished = None;
			let mut items = Vec::new();
			let packet = |at, bytes: &'static [u8]| frame::Frame::new(ts(at), bytes);
			for &op in h {
				match op {
					Open => {
						let group = requests.create_group(packet(0, b"I")).unwrap();
						if matches!(self, Self::Backlog { .. }) {
							group.finish().unwrap();
						} else {
							first = Some(group);
						}
					}
					Pictures => first.as_mut().unwrap().write_frame(packet(30, b"PB")).unwrap(),
					Trailing => first.as_mut().unwrap().write_frame(packet(40, b"")).unwrap(),
					Close => {
						first.take().unwrap().finish().unwrap();
					}
					Cut => first.take().unwrap().abort(),
					Next => {
						let group = requests.create_group(packet(100, b"N")).unwrap();
						if matches!(self, Self::Expiry) {
							next = Some(group);
						} else {
							group.finish().unwrap();
						}
					}
					Advance => next.as_mut().unwrap().write_frame(packet(130, b"A")).unwrap(),
					Third => {
						requests.create_group(packet(200, b"T")).unwrap().finish().unwrap();
					}
					Marker => {
						requests.create_group(packet(200, b"")).unwrap().finish().unwrap();
					}
					Skip => requests.skip_groups(50..51),
					Lost => requests.drop_groups(50..51).unwrap(),
					Tick => sim::advance(ms(25)).await,
					ReadPair => {
						for _ in 0..2 {
							items.extend(poll(&mut reader));
						}
					}
					ReadOne => items.extend(poll(&mut reader)),
					Finish => finished = Some(owner.take().unwrap().finish().unwrap()),
					Abort => drop(owner.take()),
				}
			}
			// At most one output per operation plus a second picture and a gap.
			while let Some(item) = poll(&mut reader) {
				items.push(item);
				if matches!(item, Eof | Failure) || items.len() > h.len() + 2 {
					break;
				}
			}
			drop(finished);
			Ok(Trace { ops: h.to_vec(), items })
		})
	}

	fn invariant(&self, t: &Trace) -> Result<(), &'static str> {
		let h = &t.ops;
		let has = |op| h.contains(&op);
		let mut expected = Vec::new();
		let read_before = |op| h.iter().take_while(|&&e| e != op).any(|&e| e == ReadOne);
		let start = match self {
			Self::Backlog { min, warmup } if has(Next) && !read_before(Next) => {
				let edge = if has(Third) && !read_before(Third) { 200 } else { 100 };
				if edge <= 60 + warmup || edge < 100 + min + warmup {
					0
				} else if edge == 200 && min + warmup == 0 {
					200
				} else {
					100
				}
			}
			Self::Expiry if has(Next) && !read_before(Next) => 100,
			_ => 0,
		};
		if has(Open) && start == 0 {
			expected.push(Picture(0, 0, b'I'));
			// A cut discards packets published after the only read. Already decoded
			// pictures (including the B picture left by ReadPair) must drain.
			if has(Pictures) && (!has(Cut) || !read_before(Pictures)) {
				expected.extend([Picture(0, 30, b'P'), Picture(0, 10, b'B')]);
			}
		}
		let resumed = has(Next)
			&& has(Open)
			&& match self {
				Self::Order => has(Close) || has(Cut),
				Self::Hole => has(Close) && (has(Skip) || has(Lost)),
				Self::Expiry => start > 0 || has(Advance),
				Self::Backlog { .. } => true,
			};
		if resumed {
			if start == 0 && (has(Cut) || has(Lost) || has(Advance)) {
				expected.push(Gap);
			}
			if start <= 100 {
				expected.push(Picture(100, 100, b'N'));
			}
			if has(Advance) {
				expected.push(Picture(100, 130, b'A'));
			}
			if has(Third) {
				expected.push(Picture(200, 200, b'T'));
			}
			if has(Marker) {
				expected.push(End(200, 200));
			}
		}
		if has(Finish) {
			expected.push(Eof);
		}
		if has(Abort) {
			expected.push(Failure);
		}

		if t.items == expected {
			return Ok(());
		}
		eprintln!("{t:?} expected {expected:?}");
		if resumed && has(Advance) && !t.items.contains(&Picture(100, 100, b'N')) {
			return Err("NoStallBehindExpiredGroup");
		}
		if t.items.contains(&Gap) != expected.contains(&Gap) {
			return Err("NoSilentLoss");
		}
		if t.items
			.iter()
			.chain(&expected)
			.any(|i| matches!(i, End(..) | Gap | Eof | Failure))
		{
			return Err("EndDrainsPrecedingMedia");
		}
		Err("OrderedGroupAndDecodeOrder")
	}
}

#[test]
fn ordered_consumer() {
	use Case::*;
	let warm = Backlog { min: 0, warmup: 50 };
	// The longest stream interleaving has three group starts, a packet,
	// a trailing marker, a read, a group close and a track outcome.
	const DEPTH: usize = 8;
	for case in [
		Order,
		Hole,
		Expiry,
		Backlog { min: 0, warmup: 0 },
		warm,
		Backlog { min: 60, warmup: 50 },
	] {
		klaw::history(case).up_to(DEPTH).check().unwrap();
	}
	const I: Item = Picture(0, 0, b'I');
	const N: Item = Picture(100, 100, b'N');
	klaw::history(Order)
		.up_to(DEPTH)
		.find(|_, t| t.ops.starts_with(&[Next, Open]) && t.items == [I, N])
		.unwrap()
		.expect("the next group first");
	klaw::history(Order)
		.up_to(DEPTH)
		.find(|_, t| {
			t.ops.contains(&Cut)
				&& t.ops.contains(&ReadPair)
				&& t.items == [I, Picture(0, 30, b'P'), Picture(0, 10, b'B'), Gap, N]
		})
		.unwrap()
		.expect("a cut after a pair");
	klaw::history(Order)
		.up_to(DEPTH)
		.find(|_, t| t.items == [I, N, End(200, 200), Eof])
		.unwrap()
		.expect("a clean end");
	klaw::history(warm)
		.up_to(DEPTH)
		.find(|_, t| t.items == [N, Picture(200, 200, b'T')])
		.unwrap()
		.expect("a warm start at the next group");
	klaw::history(Expiry)
		.up_to(DEPTH)
		.find(|_, t| t.items == [I, Gap, N, Picture(100, 130, b'A')])
		.unwrap()
		.expect("an expired gap");
}
