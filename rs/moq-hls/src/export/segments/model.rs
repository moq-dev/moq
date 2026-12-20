//! Exhaustively drive a rendition's window through the real [`Producer`], read by a recording
//! [`Cursor`] opened at any point, against a log of every row appended. Cursors never touch the
//! window or each other, so one stands for any number.
//!
//! A cut window never changes again; between bursts of rows, the playlist numbers each row it
//! lists as its media sequence plus its offset, even across the grid's capped jump after a pause;
//! and a cursor emits each row at most once, in order, skipping only expired gaps and, before it
//! emits any row, rows already listed when it opened whose media the source no longer serves; it
//! refuses rather than skips any other row it misses. Each read must return what the log says is
//! next, so a cursor that stalls on an available row or ends before a listed one breaks the rule
//! too.
//!
//! The numbering holds only between bursts: the export pushes a burst's rows one at a time, so a
//! render racing one can list a jump (<https://github.com/moq-dev/moq/issues/12386>).

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use klaw::{Disabled, Explore, Machine};

use super::{Cursor, MAX_SEGMENTS, Next, Phase, Producer, Row, State};
use crate::export::grid::Groups;

/// Every segment lasts two seconds.
const LENGTH: Duration = Duration::from_secs(2);
/// The most ops that grow a window evicting by duration, appending rows or restarting the run;
/// one paused past [`MAX_SEGMENTS`] rows takes three.
const GROWTH: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
	/// The next segment, with media.
	Media,
	/// The next segment, a gap.
	Gap,
	/// A segment numbered at or below the newest: the publisher restarted its timeline.
	Rewind,
	/// A pause: as the grid does past its cap, numbers skipped, then as many gaps as the window
	/// holds.
	Pause,
	/// A new publisher run drops the window.
	Clear,
	End,
	Fail,
	Cut,
	/// The cursor opens on the window as it is now.
	Open,
	/// The cursor reads its next row, whose media the source serves if set.
	Read(bool),
}

const OPS: [Op; 11] = [
	Op::Media,
	Op::Gap,
	Op::Rewind,
	Op::Pause,
	Op::Clear,
	Op::End,
	Op::Fail,
	Op::Cut,
	Op::Open,
	Op::Read(true),
	Op::Read(false),
];

impl Op {
	fn grows(self) -> bool {
		matches!(self, Op::Media | Op::Gap | Op::Rewind | Op::Pause | Op::Clear)
	}
}

/// A row as appended: its reset epoch, number, and whether it holds media.
#[derive(Clone, Copy, Debug)]
struct Logged {
	epoch: u64,
	segment: u64,
	media: bool,
}

/// A cursor and what the model knows about it.
#[derive(Clone, Debug)]
struct Reader {
	cursor: Cursor,
	/// The reset epoch it opened in.
	epoch: u64,
	/// The append position the window had reached when it opened.
	opened: u64,
	/// The first position it has not emitted or skipped past.
	expected: u64,
	/// The newest segment it emitted.
	emitted: Option<u64>,
	/// It emitted a row, a gap included, so no listed row may be skipped anymore.
	read: bool,
	/// It failed or ended, so it reads no further.
	done: bool,
	/// Witnesses: it emitted media from the recording's retention, skipped an unserved listed
	/// row, or was refused for lost media.
	retained: bool,
	skipped: bool,
	lagged: bool,
}

/// A frozen window: its sequence, rows, and whether it ended or failed.
type Frozen = (u64, u64, Vec<Row>, bool, bool);

/// The window under one duration, as the real producer left it, and the model's log.
#[derive(Clone)]
struct Window {
	duration: Duration,
	state: State,
	closed: bool,
	/// Every row appended from position `base` on: none before it is reachable anymore.
	log: Vec<Logged>,
	base: u64,
	next: u64,
	reader: Option<Reader>,
	cut: Option<Frozen>,
	/// Whether the readers' witnesses tell states apart.
	witness: bool,
	/// Whether a pause may grow it past [`MAX_SEGMENTS`] rows.
	pause: bool,
	/// Witness: the cut window refused a row.
	refused: bool,
}

fn row(segment: u64, media: bool) -> Row {
	let pts = moq_net::Timestamp::from_secs(segment * LENGTH.as_secs()).unwrap();
	Row {
		index: segment,
		segment,
		tag: Arc::from("model"),
		original: None,
		groups: if media { Groups::one(segment) } else { Groups::default() },
		duration: LENGTH,
		pts,
		media: pts,
		end: LENGTH * (segment as u32 + 1),
		discontinuity: 0,
		stop: !media,
		complete: media,
		content: None,
	}
}

fn frozen(live: &Producer) -> Frozen {
	let window = live.window();
	(
		window.sequence,
		window.discontinuity,
		window.segments,
		window.ended,
		window.failed.is_some(),
	)
}

fn reader(state: &State) -> Reader {
	Reader {
		cursor: Cursor::open(state),
		epoch: state.resets,
		opened: state.produced,
		expected: state.produced - state.rows.len() as u64,
		emitted: None,
		read: false,
		done: false,
		retained: false,
		skipped: false,
		lagged: false,
	}
}

impl Window {
	fn new(duration: Duration, pause: bool, witness: bool) -> Self {
		let live = Producer::new(0);
		let state = live.state.read().clone();
		Self {
			duration,
			reader: None,
			state,
			closed: false,
			log: Vec::new(),
			base: 0,
			next: 0,
			cut: None,
			witness,
			pause,
			refused: false,
		}
	}

	/// The oldest position any cursor may still reach: one opening now starts at the window's.
	fn reachable(&self) -> u64 {
		let first = self.state.produced - self.state.rows.len() as u64;
		(self.reader.iter())
			.filter(|reader| !reader.done)
			.map(|reader| reader.expected)
			.fold(first, u64::min)
	}

	fn logged(&self, at: u64) -> Logged {
		self.log[(at - self.base) as usize]
	}

	/// The real producer, holding this window.
	fn producer(&self) -> Producer {
		let live = Producer {
			state: kio::Producer::new(self.state.clone()),
		};
		if self.closed {
			live.close();
		}
		live
	}

	fn push(&mut self, live: &Producer, segment: u64, media: bool) {
		live.push(row(segment, media), self.duration);
		let state = live.state.read();
		// A finished window refuses the row.
		if state.produced > self.base + self.log.len() as u64 {
			self.log.push(Logged {
				epoch: state.resets,
				segment,
				media,
			});
			self.next = segment + 1;
		} else if self.cut.is_some() {
			self.refused = true;
		}
	}

	/// Apply `op`, which changes nothing where it can't happen.
	fn apply(&mut self, op: Op) -> Result<(), &'static str> {
		if let Op::Read(served) = op {
			if let Some(mut reader) = self.reader.clone().filter(|r| !r.done) {
				// After a pause, read on through a run of gaps, which the cursor emits alike.
				let result = loop {
					let from = reader.expected;
					if let Err(rule) = read(&mut reader, &self.state, |at| self.logged(at), served) {
						break Err(rule);
					}
					if !self.pause || reader.done || reader.expected == from || self.logged(reader.expected - 1).media {
						break Ok(());
					}
				};
				self.reader = Some(reader);
				result?;
			}
			self.trim();
			return Ok(());
		}
		if op == Op::Open {
			if self.reader.is_none() {
				self.reader = Some(reader(&self.state));
			}
			return Ok(());
		}
		let live = self.producer();
		match op {
			Op::Media => self.push(&live, self.next, true),
			Op::Gap => self.push(&live, self.next, false),
			Op::Rewind => {
				if let Some(newest) = self.next.checked_sub(1) {
					self.push(&live, newest.saturating_sub(1), true);
				}
			}
			Op::Pause => {
				self.push(&live, self.next + 2, false);
				for _ in 1..MAX_SEGMENTS {
					self.push(&live, self.next, false);
				}
			}
			Op::Clear => live.clear(),
			Op::End => live.end(),
			Op::Fail => live.fail(crate::Error::IncompleteRecording),
			Op::Cut => {
				live.cut();
				self.cut.get_or_insert_with(|| frozen(&live));
			}
			Op::Open | Op::Read(..) => unreachable!("handled above"),
		}
		let state = live.state.read();
		self.closed = state.is_closed();
		self.state = state.clone();
		drop(state);
		self.trim();
		if let Some(cut) = &self.cut
			&& frozen(&live) != *cut
		{
			return Err("CutIsFrozen");
		}
		let numbered =
			(self.state.rows.iter().enumerate()).all(|(i, row)| row.segment == self.state.sequence + i as u64);
		if !numbered {
			return Err("PlaylistNumbering");
		}
		Ok(())
	}

	fn trim(&mut self) {
		let reachable = self.reachable().max(self.base);
		self.log.drain(..(reachable - self.base) as usize);
		self.base = reachable;
	}

	/// Everything this window's future depends on, up to shifting every position, segment
	/// number, and reset epoch alike: only their differences steer the window and the cursors.
	fn key(&self, key: &mut Vec<u64>) {
		let state = &self.state;
		let at = |position: u64| position.wrapping_sub(self.base);
		let segment = |segment: u64| self.next.wrapping_sub(segment);
		let epoch = |epoch: u64| state.resets.wrapping_sub(epoch);
		// Runs of consecutive gaps collapse, so a pause's costs no more than one row.
		let mut run: Option<(u64, u64)> = None;
		for row in &state.rows {
			match &mut run {
				Some((_, end)) if row.stop && row.segment == *end + 1 => *end = row.segment,
				_ => {
					key.extend(
						run.take()
							.into_iter()
							.flat_map(|(start, end)| [segment(start), segment(end)]),
					);
					match row.stop {
						true => run = Some((row.segment, row.segment)),
						false => key.extend([segment(row.segment), u64::MAX - 1]),
					}
				}
			}
		}
		key.extend(run.into_iter().flat_map(|(start, end)| [segment(start), segment(end)]));
		// Those no cursor can reach anymore only count.
		let (gone, held): (Vec<_>, Vec<_>) = state.retained.iter().partition(|(held, _)| *held < self.base);
		key.push(gone.len() as u64);
		key.extend(held.iter().map(|(held, _)| at(*held)));
		key.extend([
			u64::MAX,
			at(state.lost_before.max(self.base)),
			segment(state.sequence),
			state.discontinuity,
			at(state.produced),
			state.media_count as u64,
			match state.phase {
				Phase::Live => 0,
				Phase::Ended => 1,
				Phase::Cut => 2,
				Phase::Failed(_) => 3,
			},
			self.cut.is_some() as u64,
			self.closed as u64,
		]);
		{
			let reader = &self.reader;
			match reader {
				None => key.push(u64::MAX),
				// A finished cursor reads no further.
				Some(reader) if reader.done && !self.witness => key.push(u64::MAX - 1),
				Some(reader) => key.extend([
					epoch(reader.epoch),
					epoch(reader.cursor.resets),
					at(reader.cursor.next),
					reader
						.cursor
						.listed
						.map_or(u64::MAX, |listed| at(listed.max(self.base))),
					at(reader.opened.max(reader.expected)),
					at(reader.expected),
					reader.emitted.map_or(u64::MAX, segment),
					reader.read as u64,
					reader.done as u64,
				]),
			}
			if let Some(reader) = reader
				&& self.witness
			{
				key.extend([reader.retained as u64, reader.skipped as u64, reader.lagged as u64]);
			}
			if self.witness {
				key.push(self.refused as u64);
			}
		}
		let mut run: Option<(u64, u64, u64)> = None;
		for logged in &self.log {
			match &mut run {
				Some((e, _, end)) if !logged.media && logged.epoch == *e && logged.segment == *end + 1 => {
					*end = logged.segment
				}
				_ => {
					key.extend(
						run.take()
							.into_iter()
							.flat_map(|(e, s, n)| [epoch(e), segment(s), segment(n)]),
					);
					match logged.media {
						false => run = Some((logged.epoch, logged.segment, logged.segment)),
						true => key.extend([epoch(logged.epoch), segment(logged.segment), u64::MAX - 1]),
					}
				}
			}
		}
		key.extend(run.into_iter().flat_map(|(e, s, n)| [epoch(e), segment(s), segment(n)]));
		key.push(u64::MAX);
	}
}

/// Whether media in `epoch` from position `from` on is gone from the window and the recording's
/// retention.
fn lost(log: impl Fn(u64) -> Logged, state: &State, epoch: u64, from: u64) -> bool {
	let first = state.produced - state.rows.len() as u64;
	(from..first).any(|at| {
		let logged = log(at);
		logged.epoch == epoch && logged.media && !state.retained.iter().any(|(held, _)| *held == at)
	})
}

/// What a cursor's next read must return, derived from the log rather than the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expected {
	/// The window reset, or media it had yet to read is gone.
	Lagged,
	/// The row at this position, past only expired gaps.
	Ready(u64),
	/// Caught up while rows may still append.
	Pending,
	/// Caught up, and nothing appends anymore.
	Done,
}

fn expected(reader: &Reader, state: &State, log: impl Fn(u64) -> Logged) -> Expected {
	if reader.epoch != state.resets || lost(&log, state, reader.epoch, reader.expected) {
		return Expected::Lagged;
	}
	// Before the window, only retained media remains: the gaps there expired.
	let first = state.produced - state.rows.len() as u64;
	match (reader.expected..state.produced).find(|at| *at >= first || log(*at).media) {
		Some(at) => Expected::Ready(at),
		None if state.live() => Expected::Pending,
		None => Expected::Done,
	}
}

fn read(reader: &mut Reader, state: &State, log: impl Fn(u64) -> Logged, served: bool) -> Result<(), &'static str> {
	let expected = expected(reader, state, &log);
	match (reader.cursor.row(state), expected) {
		(Err(crate::Error::RecordingLagged), Expected::Lagged) => {
			reader.done = true;
			reader.lagged = true;
		}
		(Ok(Next::Pending), Expected::Pending) => {
			if reader.cursor.next != reader.expected {
				return Err("CursorDeliverySound");
			}
		}
		(Ok(Next::Done), Expected::Done) => reader.done = true,
		(Ok(Next::Ready(row)), Expected::Ready(at)) => {
			let logged = log(at);
			if reader.cursor.next != at
				|| logged.segment != row.segment
				|| logged.media == row.stop
				|| reader.emitted.is_some_and(|newest| row.segment <= newest)
			{
				return Err("CursorDeliverySound");
			}
			if row.stop || served {
				reader.retained |= !row.stop && at < state.produced - state.rows.len() as u64;
				reader.cursor.emit();
				reader.read = true;
				reader.emitted = Some(row.segment);
			} else {
				// Only a row listed before the cursor opened, ahead of any row emitted, is skipped.
				let permitted = at < reader.opened && !reader.read;
				match reader.cursor.skip(row.segment) {
					Ok(()) if permitted => reader.skipped = true,
					// Refused, it stays on the row for a retry.
					Err(_) if !permitted => {
						reader.done = true;
						return Ok(());
					}
					_ => return Err("CursorDeliverySound"),
				}
			}
			reader.expected = at + 1;
			if reader.cursor.next != reader.expected {
				return Err("CursorDeliverySound");
			}
		}
		_ => return Err("CursorDeliverySound"),
	}
	Ok(())
}

/// One window and its cursor.
#[derive(Clone)]
struct Model {
	window: Window,
	/// The most ops that may grow the window.
	growth_limit: usize,
	/// The ops that grew the window so far.
	growth: usize,
	/// The first rule an op broke.
	broken: Option<&'static str>,
}

impl Model {
	fn new(duration: Duration, pause: bool, witness: bool) -> Self {
		Self {
			window: Window::new(duration, pause, witness),
			growth_limit: if pause { 3 } else { GROWTH },
			growth: 0,
			broken: None,
		}
	}

	fn key(&self) -> Vec<u64> {
		let mut key = vec![self.growth as u64, self.broken.is_some() as u64];
		self.window.key(&mut key);
		key
	}
}

impl PartialEq for Model {
	fn eq(&self, other: &Self) -> bool {
		self.key() == other.key()
	}
}

impl Eq for Model {}

impl Hash for Model {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.key().hash(state);
	}
}

impl std::fmt::Debug for Model {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let window = &self.window;
		let rows: Vec<_> = window.state.rows.iter().map(|row| (row.segment, row.stop)).collect();
		f.debug_struct("Model")
			.field("rows", &rows)
			.field("reader", &window.reader)
			.finish()
	}
}

impl Machine for Model {
	type Event = Op;
	type Output = ();

	/// Bounded by what grows the window: the rows appended and the runs restarted. Every other
	/// op changes a bounded state, or nothing.
	fn step(&mut self, op: Op, _: &mut Vec<()>) -> Result<(), Disabled> {
		if self.broken.is_some() || (op.grows() && self.growth == self.growth_limit) {
			return Err(Disabled);
		}
		let grown = |m: &Self| (m.window.state.produced, m.window.state.resets);
		let before = grown(self);
		if let Err(rule) = self.window.apply(op) {
			self.broken = Some(rule);
		}
		// An op refused for a finished window spends nothing.
		self.growth += (grown(self) != before) as usize;
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		self.broken.map_or(Ok(()), Err)
	}
}

impl Explore for Model {
	fn events(&self, out: &mut Vec<Op>) {
		out.extend(OPS.iter().filter(|op| self.window.pause || **op != Op::Pause));
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

/// Each window: one evicting by duration, and one evicting only past [`MAX_SEGMENTS`] rows after
/// a pause.
fn models(witness: bool) -> [Model; 2] {
	[
		Model::new(Duration::from_secs(4), false, witness),
		Model::new(Duration::from_secs(3_600), true, witness),
	]
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive window search")]
fn windows_and_cursors() {
	for model in models(false) {
		let stats = klaw::checker(model).check().unwrap();
		assert!(stats.distinct > 1_000, "{stats:?}");
	}
}

/// The search reaches each case its rules are about.
#[test]
#[cfg_attr(miri, ignore = "exhaustive window search")]
fn the_search_reaches_each_case() {
	let found = |name: &str, model: usize, f: fn(&Reader, &Window) -> bool| {
		let found = klaw::checker(models(true)[model].clone())
			.find(move |m, _| m.window.reader.as_ref().is_some_and(|r| f(r, &m.window)))
			.unwrap();
		assert!(found.is_some(), "{name}");
	};
	found("a cursor reads media that left the playlist", 0, |r, _| r.retained);
	found("a cursor is refused lost media", 0, |r, w| {
		r.lagged && w.state.resets == 0
	});
	found("a late cursor skips an unserved listed row", 0, |r, _| r.skipped);
	found("a pause jumps a cursor past expired gaps", 1, |r, _| {
		r.emitted.is_some_and(|e| e > MAX_SEGMENTS as u64)
	});
	found("a cut window refuses later rows", 0, |_, w| w.refused);
	found("the window lists past the grid's jump", 1, |_, w| {
		let first = w.state.produced - w.state.rows.len() as u64;
		w.state.rows.front().is_some_and(|row| row.segment > first)
	});
}
