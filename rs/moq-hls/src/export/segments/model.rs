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
//! A separate history search reads real parts across group placement, listing, and resize.

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use klaw::{Disabled, Explore, Machine};

use super::{At, Cursor, Cutting, Expiry, Id, Instant, MAX_SEGMENTS, Next, Opened, Phase, Producer, Row, State};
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
	/// Media expires sooner than the window lasts.
	expiry: Option<Expiry>,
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
		broken: false,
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

/// The oldest position held, for the playlist or only for a recording.
fn oldest(state: &State) -> u64 {
	let first = state.produced - state.rows.len() as u64;
	state.retained.iter().map(|(at, _)| *at).fold(first, u64::min)
}

fn reader(state: &State) -> Reader {
	Reader {
		cursor: Cursor::open(state),
		epoch: state.resets,
		opened: state.produced,
		expected: oldest(state),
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
			expiry: None,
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

	/// The oldest position any cursor may still reach: one opening now starts at the oldest held.
	fn reachable(&self) -> u64 {
		let first = oldest(&self.state);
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
		live.push_all([row(segment, media)], self.duration, self.expiry);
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
				Phase::Unserved => 4,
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

/// Each window: one evicting by duration, one evicting only past [`MAX_SEGMENTS`] rows after a
/// pause, and one listing a single row, since its media expires, while a recording keeps more.
fn models(witness: bool) -> [Model; 3] {
	let mut expiring = Model::new(Duration::from_secs(4), false, witness);
	expiring.window.expiry = Some(Expiry {
		max_age: LENGTH,
		segment: LENGTH,
	});
	[
		Model::new(Duration::from_secs(4), false, witness),
		Model::new(Duration::from_secs(3_600), true, witness),
		expiring,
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
	found("a late cursor reads media that left the playlist", 2, |r, w| {
		r.retained && r.opened == w.state.produced
	});
	found("a pause jumps a cursor past expired gaps", 1, |r, _| {
		r.emitted.is_some_and(|e| e > MAX_SEGMENTS as u64)
	});
	found("a cut window refuses later rows", 0, |_, w| w.refused);
	found("the window lists past the grid's jump", 1, |_, w| {
		let first = w.state.produced - w.state.rows.len() as u64;
		w.state.rows.front().is_some_and(|row| row.segment > first)
	});
}

/// What moves a window's removed rows through their grace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
	/// The next segment, with media lasting this many [`LENGTH`]s.
	Media(u32),
	Gap,
	/// A burst of gaps that replaces the whole playlist.
	Pause,
	Rewind,
	Clear,
	/// The replacement's playlist drops this closed window's rows.
	Remove,
	/// The clock moves by one [`LENGTH`].
	Wait,
}

/// A media row as players know it, from the playlists alone.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Known {
	segment: u64,
	/// Where it starts, and how long it lasts, in [`LENGTH`]s.
	at: u64,
	lasts: u32,
	/// The longest playlist that listed it.
	listed: Duration,
	/// When it left the playlist.
	left: Option<Instant>,
}

impl Known {
	fn until(&self) -> Option<Instant> {
		Some(self.left?.saturating_add(LENGTH * self.lasts + self.listed))
	}
}

/// A window's removed rows, checked against what players saw listed.
#[derive(Clone, Debug)]
struct Graced {
	window: Duration,
	expiry: Option<Expiry>,
	state: State,
	closed: bool,
	now: Instant,
	/// The next segment and where it starts.
	next: u64,
	at: u64,
	known: Vec<Known>,
	/// Rows from before the last reset, which nothing serves.
	gone: Vec<Known>,
	growth: usize,
	broken: Option<&'static str>,
}

impl std::fmt::Debug for State {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let grace: Vec<_> = (self.grace.iter())
			.map(|entry| (entry.row.segment, entry.until))
			.collect();
		f.debug_struct("State")
			.field("rows", &self.rows.iter().map(|row| row.segment).collect::<Vec<_>>())
			.field("listed", &self.listed)
			.field("grace", &grace)
			.field("removed", &self.removed)
			.finish()
	}
}

impl Graced {
	fn new(window: Duration, expiry: Option<Expiry>) -> Self {
		Self {
			window,
			expiry,
			state: Producer::new(0).state.read().clone(),
			closed: false,
			now: Instant::ZERO,
			next: 0,
			at: 0,
			known: Vec::new(),
			gone: Vec::new(),
			growth: 0,
			broken: None,
		}
	}

	fn row(&mut self, media: Option<u32>) -> Row {
		let lasts = media.unwrap_or(1);
		let pts = moq_net::Timestamp::from_secs(self.at * LENGTH.as_secs()).unwrap();
		let row = Row {
			duration: LENGTH * lasts,
			pts,
			media: pts,
			end: LENGTH * (self.at as u32 + lasts),
			..row(self.next, media.is_some())
		};
		self.next += 1;
		self.at += u64::from(lasts);
		row
	}

	fn apply(&mut self, step: Step) -> Result<(), &'static str> {
		let resets = self.state.resets;
		let burst = match step {
			Step::Media(lasts) => vec![self.row(Some(lasts))],
			Step::Gap => vec![self.row(None)],
			Step::Pause => (0..4).map(|_| self.row(None)).collect(),
			Step::Rewind => {
				self.next -= 1;
				self.at -= 1;
				vec![self.row(Some(1))]
			}
			Step::Clear => {
				self.state.reset();
				Vec::new()
			}
			Step::Remove => {
				self.closed = true;
				self.state.removed = Some(self.now);
				Vec::new()
			}
			Step::Wait => {
				self.now = self.now.saturating_add(LENGTH);
				Vec::new()
			}
		};
		if !burst.is_empty() {
			self.state.push_all(burst.clone(), self.window, self.expiry, self.now);
		}
		if self.state.resets != resets {
			self.gone = std::mem::take(&mut self.known);
		}

		// What the next playlist lists.
		let window = self.state.window().segments;
		let listed = |known: &Known| !self.closed && window.iter().any(|row| row.segment == known.segment);
		for known in &mut self.known {
			match (listed(known), known.left) {
				(false, None) => known.left = Some(self.now),
				(true, Some(_)) => return Err("RemovedStaysUnlisted"),
				_ => (),
			}
		}
		for row in burst.iter().filter(|row| !row.stop) {
			let known = Known {
				segment: row.segment,
				at: row.pts.as_secs().unwrap() / LENGTH.as_secs(),
				lasts: (row.duration.as_secs() / LENGTH.as_secs()) as u32,
				listed: Duration::ZERO,
				left: None,
			};
			self.gone
				.retain(|gone| gone.segment != known.segment && gone.at != known.at);
			self.known.push(known);
		}
		let span = window.iter().map(|row| row.duration).sum();
		for known in self.known.iter_mut().filter(|known| known.left.is_none()) {
			known.listed = known.listed.max(span);
		}
		self.check()?;
		// The clock never goes back, so what expired stays so.
		self.known
			.retain(|known| known.until().is_none_or(|until| self.now <= until));
		Ok(())
	}

	/// Whether each way to address `known` finds it at `now`, if they agree.
	fn serves(&self, known: &Known, now: Instant) -> Result<bool, &'static str> {
		let time = known.at * LENGTH.as_millis() as u64;
		let state = &self.state;
		let found = [
			state.row("model", known.segment, now).map(|row| row.segment),
			state.row_at("model", time, now).map(|row| row.segment),
			state
				.holds("model", At::Sequence(known.segment), now)
				.then_some(known.segment),
			state.holds("model", At::Pts(time), now).then_some(known.segment),
		];
		match found {
			[None, None, None, None] => Ok(false),
			found if found == [Some(known.segment); 4] => Ok(true),
			_ => Err("AddressesAgree"),
		}
	}

	fn check(&self) -> Result<(), &'static str> {
		for known in &self.known {
			let Some(until) = known.until() else {
				if !self.serves(known, self.now)? {
					return Err("ListedIsServed");
				}
				continue;
			};
			let past = until.saturating_add(Duration::from_nanos(1));
			if self.now <= until && !(self.serves(known, self.now)? && self.serves(known, until)?) {
				return Err("ServedThroughGrace");
			}
			if self.serves(known, past.max(self.now))? {
				return Err("ServedPastGrace");
			}
		}
		for gone in &self.gone {
			if self.serves(gone, self.now)? {
				return Err("ResetServesNothing");
			}
		}
		Ok(())
	}

	/// What its future depends on, up to shifting time and numbering.
	fn key(&self) -> impl PartialEq + Hash {
		let left = |at: Instant| at.saturating_duration_since(self.now);
		let known: Vec<_> = (self.known.iter())
			.map(|known| {
				(
					self.next - known.segment,
					self.at - known.at,
					known.lasts,
					known.listed,
					known.until().map(left),
				)
			})
			.collect();
		let rows: Vec<_> = (self.state.rows.iter().zip(&self.state.listed))
			.map(|(row, listed)| (self.next - row.segment, row.stop, row.duration, *listed))
			.collect();
		let grace: Vec<_> = (self.state.grace.iter())
			.filter(|entry| self.now <= entry.until)
			.map(|entry| (self.next - entry.row.segment, left(entry.until)))
			.collect();
		let gone: Vec<_> = self
			.gone
			.iter()
			.map(|gone| self.next.wrapping_sub(gone.segment))
			.collect();
		(
			known,
			rows,
			grace,
			gone,
			self.closed,
			self.next.min(1),
			self.growth,
			self.broken,
		)
	}
}

impl PartialEq for Graced {
	fn eq(&self, other: &Self) -> bool {
		self.key() == other.key()
	}
}

impl Eq for Graced {}

impl Hash for Graced {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.key().hash(state);
	}
}

impl Machine for Graced {
	type Event = Step;
	type Output = ();

	fn step(&mut self, step: Step, _: &mut Vec<()>) -> Result<(), Disabled> {
		let grows = step != Step::Wait;
		if self.broken.is_some()
			|| (grows && (self.closed || self.growth == GROWTH))
			|| (step == Step::Rewind && self.next == 0)
		{
			return Err(Disabled);
		}
		self.growth += usize::from(grows);
		self.broken = self.apply(step).err();
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		self.broken.map_or(Ok(()), Err)
	}
}

impl Explore for Graced {
	fn events(&self, out: &mut Vec<Step>) {
		out.extend([
			Step::Media(1),
			Step::Media(3),
			Step::Gap,
			Step::Pause,
			Step::Rewind,
			Step::Clear,
			Step::Remove,
			Step::Wait,
		]);
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

fn graced() -> [Graced; 2] {
	let expiry = Expiry {
		max_age: LENGTH,
		segment: LENGTH,
	};
	[
		Graced::new(Duration::from_secs(4), None),
		Graced::new(Duration::from_secs(4), Some(expiry)),
	]
}

/// A removed row is served, unlisted, for exactly its duration plus the longest playlist that
/// listed it, and never past a reset.
#[test]
#[cfg_attr(miri, ignore = "exhaustive window search")]
fn removed_rows_keep_their_grace() {
	for model in graced() {
		let stats = klaw::checker(model).check().unwrap();
		assert!(stats.distinct > 1_000, "{stats:?}");
	}
}

/// The search reaches rows whose longest playlist was not their last, and rows a pause removed.
#[test]
#[cfg_attr(miri, ignore = "exhaustive window search")]
fn the_grace_search_reaches_each_case() {
	let found = |name: &str, f: fn(&Graced) -> bool| {
		let [model, _] = graced();
		assert!(klaw::checker(model).find(move |m, _| f(m)).unwrap().is_some(), "{name}");
	};
	// Alone in leaving, a row one long was last listed by a playlist at most two long.
	found("a shorter playlist listed a removed row last", |m| {
		let mut left = m.known.iter().filter(|known| known.left == Some(m.now));
		left.next()
			.is_some_and(|known| known.lasts == 1 && known.listed > LENGTH * 2)
			&& left.next().is_none()
	});
	found("a pause removes several rows at once", |m| {
		m.known.iter().filter(|known| known.left == Some(m.now)).count() > 1 && m.state.rows.iter().all(|row| row.stop)
	});
	found("a replacement removes rows", |m| m.closed && !m.known.is_empty());
}

/// One reader may read before or after the grid places more groups. The catalog can
/// retire the rendition at either boundary, leaving the cut's last part to a new URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
	Read,
	Grow,
	List,
	Resize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
	Open,
	Listed(usize),
	Cut(usize),
}

struct Parts;

impl klaw::History for Parts {
	type Event = Action;
	type Observation = Result<Outcome, &'static str>;

	fn events(&self, history: &[Action], _: &Self::Observation, out: &mut Vec<Action>) {
		if matches!(history.last(), Some(Action::List | Action::Resize)) {
			return;
		}
		let grown = history.contains(&Action::Grow);
		if !grown {
			out.push(Action::Grow);
		}
		// At 5 fps one part closes per three frames, once its successor arrives.
		if history.iter().filter(|a| **a == Action::Read).count() < 1 + usize::from(grown) {
			out.push(Action::Read);
		}
		out.extend([Action::List, Action::Resize]);
	}

	fn replay(&self, history: &[Action]) -> Result<Self::Observation, Disabled> {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.start_paused(true)
			.build()
			.unwrap();
		// Local media needs no timer. The first tick of paused time means every
		// task stalled, e.g. a lost open update left the reader waiting forever.
		Ok(runtime.block_on(async {
			kio::clock::timeout(Duration::from_millis(1), parts(history))
				.await
				.unwrap_or(Err("Stalled"))
		}))
	}

	fn invariant(&self, result: &Self::Observation) -> Result<(), &'static str> {
		result.map(|_| ())
	}

	fn quiet(&self, result: &Self::Observation) -> Result<(), &'static str> {
		match result {
			Ok(Outcome::Listed(_) | Outcome::Cut(_)) => Ok(()),
			_ => Err("Unfinished"),
		}
	}
}

/// Drain a reader under the opening tag. The final fragment of a cut can
/// only be read with the new tag, even by a reader started before the cut.
async fn drain(
	mut reader: super::Parts,
	cut: bool,
	mut seen: Vec<bytes::Bytes>,
) -> Result<Vec<bytes::Bytes>, &'static str> {
	loop {
		match kio::wait(|w| reader.poll_cut(w)).await.unwrap() {
			Cutting::Part(part) => seen.push(part.bytes),
			Cutting::Whole(_) if !cut => return Ok(seen),
			Cutting::Unavailable if cut => return Ok(seen),
			_ => return Err("ReaderEnd"),
		}
	}
}

fn identity(state: &State, id: &Id, serves: bool) -> Result<(), &'static str> {
	let now = kio::clock::now();
	if state.serves_open(&id.tag, id.at, now) != serves
		|| state.serves_open("other", id.at, now)
		|| state.serves_open(&id.tag, At::Sequence(2), now)
		|| state.serves_open(&id.tag, At::Pts(0), now)
	{
		return Err("OpenIdentity");
	}
	Ok(())
}

#[test]
fn a_cut_that_loses_its_original_tag_is_caught() {
	let live = Producer::new(0);
	let mut listed = row(0, true);
	let id = Id {
		generation: None,
		tag: listed.tag.to_string(),
		at: At::Sequence(0),
	};
	live.set_open(Some(super::Open {
		tag: listed.tag.clone(),
		segment: listed.segment,
		groups: listed.groups.clone(),
		broken: listed.broken,
	}));
	identity(&live.state.read(), &id, true).unwrap();
	listed.tag = super::cut(&id.tag, listed.groups.last(), listed.end).into();
	listed.original = Some(Arc::from("wrong"));
	live.push(listed, LENGTH);
	live.set_open(None);
	assert_eq!(identity(&live.state.read(), &id, true), Err("OpenIdentity"));
}

async fn parts(history: &[Action]) -> Result<Outcome, &'static str> {
	use crate::export::tests::{Groups, resize};

	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	let old = test.rendition("video0");
	let window = old.segments().state;
	let id = Id {
		generation: None,
		tag: old.tag().to_owned(),
		at: At::Sequence(0),
	};
	media.group(0, 4);
	let placed = |count| {
		window.wait(move |state| match &state.open {
			Some(open) if open.groups.len() >= count => Poll::Ready(()),
			_ => Poll::Pending,
		})
	};
	placed(1).await.unwrap();
	identity(&window.read(), &id, true)?;
	let mut reader = old.parts(&id).unwrap().ok_or("OpenNotServed")?;
	let mut early = Vec::new();
	let mut end = 800;
	for action in history {
		match action {
			Action::Read => early.push(reader.next().await.unwrap().ok_or("EarlyEnd")?.bytes),
			Action::Grow => {
				media.group(800, 4);
				// The next key places the off-grid group at 800 ms.
				media.group(1_600, 1);
				placed(2).await.unwrap();
				identity(&window.read(), &id, true)?;
				end = 1_800;
			}
			Action::List => media.group(2_000, 1),
			Action::Resize => {
				resize(&mut test, 640);
				media.sized(end, (640, 240));
				media.sized(2_000, (640, 240));
			}
		}
	}
	let cut = match history.last() {
		Some(Action::Resize) => true,
		Some(Action::List) => false,
		_ => return Ok(Outcome::Open),
	};
	let row = window
		.wait(|state| match state.rows.front() {
			Some(row) => Poll::Ready(row.clone()),
			None => Poll::Pending,
		})
		.await
		.unwrap();
	{
		let state = window.read();
		identity(&state, &id, cut)?;
		let last = if history.contains(&Action::Grow) { 1_600 } else { 0 };
		let expected = if cut {
			super::cut(&id.tag, Some(last), Duration::from_millis(end))
		} else {
			id.tag.clone()
		};
		if *row.tag != expected || row.original.as_deref() != cut.then_some(id.tag.as_str()) {
			return Err("ListedIdentity");
		}
		match state.opened(&id.tag, 0, kio::clock::now()) {
			Some(Opened::Cut(found)) if cut && found == row => (),
			Some(Opened::Listed(found)) if !cut && found == row => (),
			_ => return Err("OpenedUnderOriginalTag"),
		}
	}
	// Drop each shared fetch before the next request so the successor has to
	// resolve the URL and mux the bytes afresh.
	let count = early.len();
	let seen = drain(reader, cut, early).await?;
	let current = test.rendition("video0");
	let fresh = current.parts(&id).unwrap().ok_or("OriginalNotServed")?;
	if drain(fresh, cut, Vec::new()).await? != seen {
		return Err("PartBytes");
	}
	if cut && current.start_segment(&id).unwrap().is_some() {
		return Err("CutServedWhole");
	}
	let listed = Id {
		tag: row.tag.to_string(),
		..id
	};
	let whole = current.segment(&listed).await.unwrap().ok_or("ListedNotServed")?;
	let prefix = seen.concat();
	if !whole.starts_with(&prefix) || (whole.len() > prefix.len()) != cut {
		return Err("ListedBytes");
	}
	Ok(if cut {
		Outcome::Cut(count)
	} else {
		Outcome::Listed(count)
	})
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive rendition search")]
fn parts_keep_their_identity() {
	// Grow, two reads, and a listing or resize in every possible order.
	klaw::history(Parts, 4)
		.cover("listed after two parts", |_, result| *result == Ok(Outcome::Listed(2)))
		.cover("cut after two parts", |_, result| *result == Ok(Outcome::Cut(2)))
		.check()
		.unwrap();
}
