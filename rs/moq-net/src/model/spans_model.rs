//! Group spans and frame timestamps checked exhaustively with [`kla`].
//!
//! A state is the history of producer calls a timed track accepted. Each step replays that
//! history on a fresh track through the real [`track::Producer`] and [`group::Producer`] and
//! adds one more call, which is disabled when the producer refuses it. Groups are opened as a
//! publisher does and as a lite session opens a whole received group, so a peer's
//! overlapping spans are explored too: every reachable history replays without a panic. A refused call may
//! abort its group, which only removes a span; the model drops that side effect. The rules
//! then read the spans the accepted history produced.
//!
//! Every reachable history keeps each group's timestamps nondecreasing from its start and its
//! end at or past them (`FramesOrdered`, `EndCoversFrames`). The two span rules, that no group
//! starts inside a finished group's `[start, end)` (`StartOutsideSpans`) and that no frame
//! lands at or past a later group's start (`FramesBeforeSuccessor`), do not hold today:
//! [`spans_overlap`] pins the shortest counterexample to each until
//! `quest/m3/group-span-overlap.md` fixes them.

use bytes::Bytes;
use kla::{Disabled, Explore, Machine};

use crate::{Timestamp, broadcast, frame::Frame, group, track};

/// The media times each call may name, in milliseconds.
const TIMES: [u64; 3] = [1, 2, 3];

/// One producer call, naming a group by the order the history created it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
	/// [`track::Producer::append_group`] with frame 0 at the time.
	Append(u64),
	/// [`track::Producer::create_group`] with frame 0 at the time, in any key order.
	Create(u64),
	/// A group a lite session received from frame 0: admitted as its GROUP header is, then
	/// frame 0 at the time. Its [`Op::Finish`] is a GROUP_END, which also skips the starts
	/// its span covers, as the session does.
	Receive(u64),
	/// [`group::Producer::write_frame`] at the time.
	Frame(usize, u64),
	/// [`group::Producer::finish_at`] ending at the time.
	Finish(usize, u64),
}

/// A group the history created: its start, frame timestamps, and end once finished.
struct Span {
	start: u64,
	frames: Vec<u64>,
	end: Option<u64>,
	producer: Option<group::Producer>,
	received: bool,
}

/// Replay `ops` on a fresh timed track, or `None` if the producer refuses any of them.
fn replay(ops: &[Op]) -> Option<Vec<Span>> {
	let broadcast = broadcast::Info::new().produce();
	let track = broadcast.create_track("spans", track::Info::timed())?;
	let frame = |time: u64| Frame::new(Timestamp::from_millis(time).unwrap(), Bytes::from_static(b"x"));
	let mut spans: Vec<Span> = Vec::new();
	for op in ops {
		match *op {
			Op::Append(time) | Op::Create(time) | Op::Receive(time) => {
				let producer = match op {
					Op::Append(_) => track.append_group(frame(time)).ok()?,
					Op::Create(_) => track.create_group(frame(time)).ok()?,
					_ => match track.create_group_at(group::Info { start: time }, 0, 0..0).ok()? {
						track::Received::Group(mut producer) => {
							producer.write_frame(frame(time)).ok()?;
							producer
						}
						// Another copy of the key is still arriving: this one waits on it.
						track::Received::Held(_) => return None,
					},
				};
				spans.push(Span {
					start: producer.start,
					frames: vec![time],
					end: None,
					producer: Some(producer),
					received: matches!(op, Op::Receive(_)),
				});
			}
			Op::Frame(index, time) => {
				let span = spans.get_mut(index)?;
				span.producer.as_mut()?.write_frame(frame(time)).ok()?;
				span.frames.push(time);
			}
			Op::Finish(index, end) => {
				let span = spans.get_mut(index)?;
				span.producer.take()?.finish_at(end).ok()?;
				span.end = Some(end);
				if span.received {
					track.skip_groups(span.start.saturating_add(1)..end);
				}
			}
		}
	}
	Some(spans)
}

/// The accepted calls, the deepest history explored, and which rules to check.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Spans {
	ops: Vec<Op>,
	depth: usize,
	/// Check the span rules, which today's producers break.
	spans: bool,
}

impl Spans {
	fn new(depth: usize, spans: bool) -> Self {
		Self {
			ops: Vec::new(),
			depth,
			spans,
		}
	}
}

impl Machine for Spans {
	type Event = Op;
	type Output = ();

	fn step(&mut self, op: Op, _: &mut Vec<()>) -> Result<(), Disabled> {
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
		let spans = replay(&self.ops).ok_or("HistoryReplays")?;
		for span in &spans {
			if span.frames.first() != Some(&span.start) || !span.frames.is_sorted() {
				return Err("FramesOrdered");
			}
			if span.end.is_some_and(|end| span.frames.iter().any(|&time| time > end)) {
				return Err("EndCoversFrames");
			}
		}
		if !self.spans {
			return Ok(());
		}
		for a in &spans {
			for b in &spans {
				if a.end.is_some_and(|end| a.start < b.start && b.start < end) {
					return Err("StartOutsideSpans");
				}
				if a.start < b.start && a.frames.iter().any(|&time| time >= b.start) {
					return Err("FramesBeforeSuccessor");
				}
			}
		}
		Ok(())
	}
}

impl Explore for Spans {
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
		let groups = self
			.ops
			.iter()
			.filter(|op| matches!(op, Op::Append(_) | Op::Create(_) | Op::Receive(_)))
			.count();
		for time in TIMES {
			out.extend([Op::Append(time), Op::Create(time), Op::Receive(time)]);
			for index in 0..groups {
				out.extend([Op::Frame(index, time), Op::Finish(index, time)]);
			}
		}
	}
}

/// Every history of four calls keeps each group's frames ordered from its start and its end
/// at or past them.
#[test]
#[cfg_attr(miri, ignore = "replays tens of thousands of histories")]
fn frames_stay_within_their_group() {
	let stats = kla::checker(Spans::new(4, false)).check().unwrap();
	assert!(stats.distinct > 1_000, "{stats:?}");
}

/// Apply `ops` from the empty history, each one accepted, and return the rule the result breaks.
fn broken(ops: &[Op]) -> Result<(), &'static str> {
	let mut state = Spans::new(ops.len(), true);
	for &op in ops {
		state.step(op, &mut Vec::new()).expect("accepted");
	}
	state.invariant()
}

/// Today's producers let spans overlap: a group starting at 1 finishes at 3 whether a
/// successor starting at 2 came before or after, and a group keeps taking frames past a later
/// group's start. The search finds each within three calls; the fix flips this to
/// [`kla::Checker::check`] passing.
#[test]
#[cfg_attr(miri, ignore = "replays thousands of histories")]
fn spans_overlap() {
	for rule in ["StartOutsideSpans", "FramesBeforeSuccessor"] {
		let found = kla::checker(Spans::new(3, true))
			.find(|state, _| state.invariant() == Err(rule))
			.unwrap();
		assert!(found.is_some(), "{rule} holds");
	}

	let start = Err("StartOutsideSpans");
	assert_eq!(broken(&[Op::Append(1), Op::Finish(0, 3), Op::Append(2)]), start);
	assert_eq!(broken(&[Op::Append(1), Op::Append(2), Op::Finish(0, 3)]), start);
	assert_eq!(broken(&[Op::Append(1), Op::Finish(0, 3), Op::Create(2)]), start);
	let frames = Err("FramesBeforeSuccessor");
	assert_eq!(broken(&[Op::Append(1), Op::Append(2), Op::Frame(0, 2)]), frames);

	// A peer's GROUP_END skips the starts its span covers, so no later group lands inside
	// it, but one that arrived first is kept, and frames still pass a later start. The
	// track takes both without panicking.
	let mut state = Spans::new(3, true);
	for op in [Op::Receive(1), Op::Finish(0, 3)] {
		state.step(op, &mut Vec::new()).unwrap();
	}
	assert_eq!(state.step(Op::Receive(2), &mut Vec::new()), Err(Disabled));
	assert_eq!(broken(&[Op::Receive(1), Op::Receive(2), Op::Finish(0, 3)]), start);
	assert_eq!(broken(&[Op::Receive(1), Op::Receive(2), Op::Frame(0, 2)]), frames);
}
