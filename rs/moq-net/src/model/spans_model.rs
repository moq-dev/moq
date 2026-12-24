//! Group spans and frame timestamps checked exhaustively with [`kla`].
//!
//! A state is the history of producer calls a track accepted, timed or scale-less (whose
//! frames each sit at their group's key, so only an end makes a span past it). Each step replays that
//! history on a fresh track through the real [`track::Producer`] and [`group::Producer`] and
//! adds one more call, which is disabled when the producer refuses it. Groups are opened as a
//! publisher does and as a lite session opens a whole received group, so a peer's
//! overlapping spans are explored too: every reachable history replays without a panic. A
//! refused call may abort its group, which only removes a span; the model drops that side
//! effect (`track::test` checks a refused start leaves nothing behind). The rules then read
//! the spans the accepted history produced.
//!
//! Every reachable history keeps each group's timestamps nondecreasing from its start and its
//! end at or past them (`FramesOrdered`, `EndCoversFrames`), starts no group inside a finished
//! group's `[start, end)` (`StartOutsideSpans`), and lands no frame at or past a later group's
//! start (`FramesBeforeSuccessor`): the moq-lite-07 span rule. TEMPORARY MIGRATION, delete in 0.23:
//! where either group was received, a frame may share that start, but never pass it (see
//! [`track::Rule::Received`]).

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

/// Replay `ops` on a fresh track, timed in milliseconds or scale-less, or `None` if the
/// producer refuses any of them.
fn replay(ops: &[Op], timed: bool) -> Option<Vec<Span>> {
	let broadcast = broadcast::Info::new().produce();
	let info = match timed {
		true => track::Info::timed(),
		false => track::Info::default(),
	};
	let track = broadcast.create_track("spans", info)?;
	let frame = |time: u64| {
		let timestamp = match timed {
			true => Timestamp::from_millis(time).unwrap(),
			false => Timestamp::unscaled(time),
		};
		Frame::new(timestamp, Bytes::from_static(b"x"))
	};
	let mut spans: Vec<Span> = Vec::new();
	for op in ops {
		match *op {
			Op::Append(time) | Op::Create(time) | Op::Receive(time) => {
				let producer = match op {
					Op::Append(_) => track.append_group(frame(time)).ok()?,
					Op::Create(_) => track.create_group(frame(time)).ok()?,
					_ => match track.create_group_at(group::Info { start: time }, 0, 0..0).ok()? {
						track::Received::Group(mut producer) => {
							producer.mark_received();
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

/// The accepted calls, the deepest history explored, and whether the track is timed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Spans {
	ops: Vec<Op>,
	depth: usize,
	timed: bool,
}

impl Spans {
	fn new(depth: usize, timed: bool) -> Self {
		Self {
			ops: Vec::new(),
			depth,
			timed,
		}
	}
}

impl Machine for Spans {
	type Event = Op;
	type Output = ();

	fn step(&mut self, op: Op, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.ops.push(op);
		match replay(&self.ops, self.timed) {
			Some(_) => Ok(()),
			None => {
				self.ops.pop();
				Err(Disabled)
			}
		}
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let spans = replay(&self.ops, self.timed).ok_or("HistoryReplays")?;
		for span in &spans {
			if span.frames.first() != Some(&span.start) || !span.frames.is_sorted() {
				return Err("FramesOrdered");
			}
			if span.end.is_some_and(|end| span.frames.iter().any(|&time| time > end)) {
				return Err("EndCoversFrames");
			}
		}
		for a in &spans {
			for b in &spans {
				if a.end.is_some_and(|end| a.start < b.start && b.start < end) {
					return Err("StartOutsideSpans");
				}
				let shares = a.received || b.received;
				let overlaps = |&time: &u64| time > b.start || (time == b.start && !shares);
				if a.start < b.start && a.frames.iter().any(overlaps) {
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
/// at or past them, and no group's span overlaps another's.
#[test]
#[cfg_attr(miri, ignore = "replays tens of thousands of histories")]
fn spans_never_overlap() {
	let stats = kla::checker(Spans::new(4, true)).check().unwrap();
	assert!(stats.distinct > 1_000, "{stats:?}");
}

/// TEMPORARY MIGRATION, delete in 0.23: a received group's frame may share the start above it,
/// whichever lands first, while a local producer's may not, nor may a local group start there.
#[test]
fn only_a_received_group_shares_the_next_start() {
	let takes = |ops: &[Op], last: Op| takes(true, ops, last);
	assert!(takes(&[Op::Receive(1), Op::Frame(0, 2)], Op::Receive(2)));
	assert!(takes(
		&[Op::Receive(1), Op::Frame(0, 2), Op::Finish(0, 2)],
		Op::Receive(2)
	));
	assert!(takes(&[Op::Receive(1), Op::Receive(2)], Op::Frame(0, 2)));
	assert!(takes(
		&[Op::Receive(1), Op::Receive(2), Op::Frame(0, 2)],
		Op::Finish(0, 2)
	));
	for open in [Op::Append, Op::Create] {
		assert!(!takes(&[open(1), Op::Frame(0, 2)], open(2)));
		assert!(!takes(&[open(1), open(2)], Op::Frame(0, 2)));
		assert!(!takes(&[Op::Receive(1), Op::Frame(0, 2)], open(2)));
	}
}

/// A scale-less track's frames sit at their group's key, so its spans overlap only through an
/// end past the next group's key, which every history of four calls refuses as well.
#[test]
#[cfg_attr(miri, ignore = "replays thousands of histories")]
fn scale_less_spans_never_overlap() {
	let stats = kla::checker(Spans::new(4, false)).check().unwrap();
	assert!(stats.distinct > 100, "{stats:?}");
}

/// Apply `ops` from the empty history of a track, timed or scale-less, each one accepted, then
/// return whether the producer takes `last`.
fn takes(timed: bool, ops: &[Op], last: Op) -> bool {
	let mut state = Spans::new(ops.len() + 1, timed);
	for &op in ops {
		state.step(op, &mut Vec::new()).expect("accepted");
	}
	state.step(last, &mut Vec::new()).is_ok()
}

/// The shortest overlaps the search found before producers enforced the span rule, each now
/// refused at the call that would break it: a group starting at 1 finishing at 3 whether a
/// successor starting at 2 came before or after, and a group taking a frame at a later
/// group's start. A lite session's received group is refused alike past that start.
#[test]
fn overlapping_calls_are_refused() {
	let takes = |ops: &[Op], last: Op| takes(true, ops, last);
	assert!(!takes(&[Op::Append(1), Op::Finish(0, 3)], Op::Append(2)));
	assert!(!takes(&[Op::Append(1), Op::Finish(0, 3)], Op::Create(2)));
	assert!(!takes(&[Op::Append(1), Op::Append(2)], Op::Finish(0, 3)));
	assert!(!takes(&[Op::Append(1), Op::Append(2)], Op::Frame(0, 2)));
	assert!(!takes(&[Op::Receive(1), Op::Receive(2)], Op::Finish(0, 3)));
	assert!(!takes(&[Op::Receive(1), Op::Receive(2)], Op::Frame(0, 3)));
	assert!(!takes(&[Op::Receive(1), Op::Frame(0, 3)], Op::Receive(2)));

	// Adjacent spans are fine: an end at the next start, and a start at the previous end.
	assert!(takes(&[Op::Append(1), Op::Append(2)], Op::Finish(0, 2)));
	assert!(takes(&[Op::Append(1), Op::Finish(0, 2)], Op::Append(2)));
	// A peer's GROUP_END skips the starts its span covers, so no later group lands inside it.
	assert!(!takes(&[Op::Receive(1), Op::Finish(0, 3)], Op::Receive(2)));
}

/// Before the scale-less track enforced spans, a group at 1 ending at 3 took a group at 2
/// on either side of its end; both now refuse the call that would break the rule.
#[test]
fn scale_less_overlapping_calls_are_refused() {
	let takes = |ops: &[Op], last: Op| takes(false, ops, last);
	assert!(!takes(&[Op::Append(1), Op::Finish(0, 3)], Op::Append(2)));
	assert!(!takes(&[Op::Create(1), Op::Finish(0, 3)], Op::Create(2)));
	assert!(!takes(&[Op::Create(2), Op::Create(1)], Op::Finish(1, 3)));
	assert!(takes(&[Op::Create(2), Op::Create(1)], Op::Finish(1, 2)));
}
