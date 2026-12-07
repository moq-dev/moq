//! A received lite-07 copy's proven gaps checked exhaustively with [`kla`].
//!
//! A state is the history of what a lite-07 subscription delivered to one copy, as the
//! subscriber session applies it: whole groups (with or without a `GROUP_END`, whose span
//! skips the starts it covers), `SUBSCRIBE_SKIP`, `SUBSCRIBE_DROP`, and `SUBSCRIBE_OLD` runs, the
//! track's end, and the pool evicting a group. Each step replays that history on a fresh copy
//! through the real [`track::Producer`] calls the session makes, after the `SUBSCRIBE_START`
//! placing delivery at key 0, with an ordered history
//! reader polled after every call and a second one subscribed once the history ran. The
//! session's fill handler never answers, so nothing but the history accounts for a key.
//!
//! Every reachable history keeps the rules a cache must: a reader passes over a key only
//! where a skip or a `GROUP_END` span proves no group starts (`SkipsProven`), names no gap,
//! since a drop speaks for its subscription alone and a stale verdict for a narrower budget,
//! and nothing answered the fills that alone could give a key up (`NoForgedGap`), and a
//! reader joining once a group landed whole and stayed cached reads it whatever drop or
//! staleness verdict came before, and ends once the end is declared and every key below it is
//! held or proven skipped (`FillsNotSuppressed`).

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use futures::FutureExt;
use kla::{Disabled, Explore, Machine};

use crate::frame::Frame;
use crate::track::{Hole, Item, Position, Received, Subscription};
use crate::{Timestamp, broadcast, group, track};

/// One thing the subscription delivered, as the subscriber session applies it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
	/// A group stream for the key, read whole to a bare FIN.
	Land(u64),
	/// A group stream for the key, read whole to a `GROUP_END` at the exclusive end, whose
	/// span holds no other start.
	Span(u64, u64),
	/// `SUBSCRIBE_SKIP` for the run.
	Skip(u64, u64),
	/// `SUBSCRIBE_DROP` for the run.
	Drop(u64, u64),
	/// `SUBSCRIBE_OLD` for the run, judged under a one-second `Max Age`.
	Old(u64, u64),
	/// The pool evicting the key's group.
	Evict(u64),
	/// `SUBSCRIBE_END` before the group.
	End(u64),
}

/// What a history accounted for, as the rules read it.
#[derive(Default)]
struct Proofs {
	/// Keys a skip or a `GROUP_END` span proved hold no group.
	skipped: BTreeSet<u64>,
	/// Keys whose group landed whole, and was not evicted since.
	cached: BTreeSet<u64>,
	/// The declared end.
	end: Option<u64>,
}

/// What an ordered reader returned, in order.
#[derive(Debug, Default)]
struct Read {
	groups: Vec<u64>,
	gaps: Vec<(Range<u64>, String)>,
	/// One past the highest key it returned or passed.
	at: u64,
	ended: bool,
}

/// A received lite-07 copy, its fill handler, and an early reader.
struct Copy {
	track: track::Producer,
	_requests: track::Requests,
	/// The keys whose group is cached, which alone the pool can evict.
	cached: BTreeSet<u64>,
	/// The starts the wire accounted for, as the session's tail counts them.
	accounted: BTreeSet<u64>,
	/// The end the wire declared.
	end: Option<u64>,
	early: track::Ordered,
	early_read: Read,
}

impl Copy {
	fn new() -> Self {
		let mut track = track::Producer::new(Arc::new(broadcast::Info::default()), "video", track::Info::timed());
		// Staged as a lite-07 subscriber stages its copy. Its readers read history, so the
		// copy need not wait on the upstream's answer about the live edge.
		track.received();
		track.anchored();
		track.proven();
		track.answers_joins();
		// The SUBSCRIBE_START answering a history range: delivery starts at the oldest key.
		track.start_resolved(0).unwrap();
		let requests = track.requests();
		let early = history(&track);
		Self {
			track,
			_requests: requests,
			cached: BTreeSet::new(),
			accounted: BTreeSet::new(),
			end: None,
			early,
			early_read: Read::default(),
		}
	}

	/// Apply `op` as the session does, or `None` where the copy refuses it.
	fn apply(&mut self, op: Op) -> Option<()> {
		match op {
			Op::Land(key) | Op::Span(key, _) => {
				let Received::Group(mut group) =
					self.track.create_group_at(group::Info { start: key }, 0, 0..0).ok()?
				else {
					return None;
				};
				let frame = Frame::new(Timestamp::from_millis(key).unwrap(), Bytes::from_static(b"x"));
				group.write_frame(frame).ok()?;
				match op {
					Op::Span(_, end) => {
						group.finish_at(end).ok()?;
						self.track.skip_groups(key + 1..end);
					}
					_ => drop(group.finish().ok()?),
				}
				self.cached.insert(key);
			}
			Op::Skip(start, end) => drop(self.track.skip_received(start..end)),
			Op::Drop(start, end) => self.track.drop_received(start..end, Vec::new()),
			Op::Old(start, end) => drop(self.track.give_up(start..end, Hole::stale(Duration::from_secs(1)))),
			Op::Evict(key) => match self.cached.remove(&key) {
				true => self.track.evict(key),
				false => return None,
			},
			Op::End(end) => self.track.finish_at(Position::group(end)).ok()?,
		}
		// The session finishes the copy once its tail accounts for every start below the end.
		self.accounted.extend(match op {
			Op::Land(key) => key..key + 1,
			Op::Span(start, end) | Op::Skip(start, end) | Op::Drop(start, end) | Op::Old(start, end) => start..end,
			Op::Evict(_) | Op::End(_) => 0..0,
		});
		if let Op::End(end) = op {
			self.end = Some(end);
		}
		if let Some(end) = self.end
			&& (0..end).all(|key| self.accounted.contains(&key))
		{
			self.track.finish_shared().ok()?;
		}
		drain(&mut self.early, &mut self.early_read);
		Some(())
	}
}

/// An ordered reader of every group from the oldest, as history: none goes stale.
fn history(track: &track::Producer) -> track::Ordered {
	let all = Subscription::default().with_ranges([track::Range::ALL]);
	track
		.consume()
		.subscribe(all)
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered()
}

/// Read everything `reader` returns now into `read`.
fn drain(reader: &mut track::Ordered, read: &mut Read) {
	let waiter = kio::Waiter::noop();
	while !read.ended {
		match reader.poll_next_item(&waiter) {
			Poll::Ready(Ok(Some(Item::Group(group)))) => {
				read.at = read.at.max(group.start + 1);
				read.groups.push(group.start);
			}
			Poll::Ready(Ok(Some(Item::Gap { range, error, .. }))) => {
				read.at = read.at.max(range.end);
				read.gaps.push((range, error.to_string()));
			}
			Poll::Ready(Ok(None)) => read.ended = true,
			Poll::Ready(Err(err)) => {
				read.gaps.push((read.at..u64::MAX, err.to_string()));
				read.ended = true;
			}
			Poll::Pending => return,
		}
	}
}

/// Replay `ops`, returning what they proved and what each reader read, or `None` if the copy
/// refuses any of them.
fn replay(ops: &[Op]) -> Option<(Proofs, Read, Read)> {
	let mut copy = Copy::new();
	let mut proofs = Proofs::default();
	for &op in ops {
		copy.apply(op)?;
		match op {
			Op::Land(key) => drop(proofs.cached.insert(key)),
			Op::Span(key, end) => {
				proofs.cached.insert(key);
				proofs.skipped.extend(key + 1..end);
			}
			Op::Skip(start, end) => proofs.skipped.extend(start..end),
			Op::Evict(key) => drop(proofs.cached.remove(&key)),
			Op::End(end) => proofs.end = Some(end),
			Op::Drop(..) | Op::Old(..) => {}
		}
	}
	let mut late = history(&copy.track);
	let mut late_read = Read::default();
	drain(&mut late, &mut late_read);
	Some((proofs, copy.early_read, late_read))
}

/// The accepted history, the keys it names, and the deepest one explored.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Gaps {
	ops: Vec<Op>,
	keys: u64,
	depth: usize,
}

impl Machine for Gaps {
	type Event = Op;
	type Output = ();

	fn step(&mut self, op: Op, _: &mut Vec<()>) -> Result<(), Disabled> {
		// A publisher names each start once: never one it delivered a group stream for.
		if let Op::Skip(start, end) | Op::Drop(start, end) | Op::Old(start, end) = op
			&& (self.ops.iter()).any(|op| matches!(op, Op::Land(key) | Op::Span(key, _) if (start..end).contains(key)))
		{
			return Err(Disabled);
		}
		self.ops.push(op);
		match replay(&self.ops) {
			Some(_) => Ok(()),
			None => {
				self.ops.pop();
				Err(Disabled)
			}
		}
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let (proofs, early, late) = replay(&self.ops).ok_or("HistoryReplays")?;
		for read in [&early, &late] {
			if !read.gaps.is_empty() {
				return Err("NoForgedGap");
			}
			// Every key below where it reached that it returned no group for is proven skipped,
			// or past the end.
			let returned: BTreeSet<u64> = read.groups.iter().copied().collect();
			let reached = match read.ended {
				true => self.keys,
				false => read.at,
			};
			for key in 0..reached {
				let past_end = proofs.end.is_some_and(|end| key >= end);
				if !returned.contains(&key) && !proofs.skipped.contains(&key) && !past_end {
					return Err("SkipsProven");
				}
			}
		}
		for read in [&early, &late] {
			let reached = if read.ended { self.keys } else { read.at };
			if proofs.cached.range(..reached).any(|key| !read.groups.contains(key)) {
				return Err("FillsNotSuppressed");
			}
		}
		// Once the end is declared and every key below it is held or proven skipped, a reader
		// joining reads every held group and ends: no drop or stale verdict holds it back.
		if let Some(end) = proofs.end
			&& (0..end).all(|key| proofs.cached.contains(&key) || proofs.skipped.contains(&key))
			&& (!late.ended || late.groups != proofs.cached.range(..end).copied().collect::<Vec<_>>())
		{
			return Err("FillsNotSuppressed");
		}
		Ok(())
	}
}

impl Explore for Gaps {
	/// Only the depth bound ends a history: every shorter one has an event left to take.
	fn quiet(&self) -> Result<(), &'static str> {
		if self.ops.len() >= self.depth {
			Ok(())
		} else {
			Err("Deadlock")
		}
	}

	fn events(&self, out: &mut Vec<Op>) {
		if self.ops.len() >= self.depth {
			return;
		}
		for key in 0..self.keys {
			out.extend([Op::Land(key), Op::Evict(key), Op::End(key + 1)]);
			for end in key + 1..=self.keys {
				out.extend([Op::Skip(key, end), Op::Drop(key, end), Op::Old(key, end)]);
				if end > key + 1 {
					out.push(Op::Span(key, end));
				}
			}
		}
	}
}

/// Check every history of up to `depth` deliveries naming `keys` keys.
fn explore(keys: u64, depth: usize) -> kla::Stats {
	match kla::checker(Gaps {
		ops: Vec::new(),
		keys,
		depth,
	})
	.check()
	{
		Ok(stats) => stats,
		Err(kla::Error::Violation(violation)) => {
			let ops = &violation.trace.steps.last().expect("the empty history").state.ops;
			let (_, early, late) = replay(ops).unwrap();
			panic!("{}: {ops:?}\nearly {early:?}\nlate {late:?}", violation.rule);
		}
		Err(err) => panic!("{err:?}"),
	}
}

/// Every history of up to three deliveries over two keys keeps a copy's proven gaps sound.
#[test]
#[cfg_attr(miri, ignore = "replays thousands of histories")]
fn proven_gaps_are_sound() {
	let stats = explore(2, 3);
	assert!(stats.distinct > 1_000, "{stats:?}");
}
