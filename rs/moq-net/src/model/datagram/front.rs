//! A front's datagram tracks, whose readers follow the route serving the front.
//!
//! Each reader holds a consumer of the serving source's own track, which already gives every
//! reader of a name one buffer and one upstream subscription. A front only moves its readers:
//! a new source first detaches every one of them from the old, ending its subscription even if
//! none is polled, and only then joins them to the new. A read therefore costs what it does
//! without a front, and touches nothing the front's readers share.
//!
//! No lock here is held while calling into a source, which may be another origin's front.

use std::{
	cmp::Reverse,
	collections::{BTreeMap, HashMap},
	sync::Arc,
	task::{Poll, ready},
};

use super::{Consumer, DEFAULT_PRIORITY, Delivered, Info, Track};
use crate::{Error, Result, broadcast, stats, util::SendCell};

/// What a front serves from, and how far its word on a track goes.
#[derive(Clone)]
pub(crate) struct Source {
	pub broadcast: broadcast::Consumer,
	/// Published on this origin: its word on a track is the verdict.
	pub local: bool,
	/// Of a carried identity, so asking again gets the same track.
	pub carried: bool,
	/// A peer's claim, whose route may move without another source.
	pub claim: bool,
}

/// The datagram tracks read through one front.
#[derive(Clone)]
pub(crate) struct Front(kio::Lock<SendCell<Table>>);

#[derive(Default)]
struct Table {
	/// `None` between routes, and once concluded.
	source: Option<Source>,
	/// Whether the serving source is a claim whose identity lost the path.
	claim_lost: bool,
	/// No source will replace the last one: readers follow it to its end.
	concluded: bool,
	/// Bumped as the source changes.
	epoch: u64,
	/// Bumped as the table moves while the serving route still wins.
	moves: u64,
	next: u64,
	/// Woken as another source starts serving; see [`Front::poll_source`].
	watchers: kio::WaiterList,
	/// Only names being read, so naming endless tracks grows nothing.
	tracks: HashMap<Arc<str>, Entry>,
}

#[derive(Default)]
struct Entry {
	/// What the first accepted source said of the track, which every later one must match.
	info: Option<Info>,
	readers: BTreeMap<u64, Slot>,
}

type Slot = kio::Shared<SendCell<State>>;

/// One reader, as the front moves it between sources.
struct State {
	stats: stats::Scope,
	/// `None` for an observer, which adds no demand.
	priority: Option<i8>,
	delegated: bool,
	/// Held here rather than by each source's consumer, so a switch counts no reader twice.
	reading: Option<stats::Reading>,
	activity: Option<stats::DatagramActivity>,
	/// Keeps the front's broadcast held, so it is not retired under a reader that let go of it.
	alive: Option<kio::Consumer<()>>,
	info: Option<Info>,
	end: Option<Result<()>>,
	/// Bumped as anything below changes, so whoever acted on an older look finds it stale.
	turn: u64,
	upstream: Upstream,
	/// Taken out while read, which never happens under a lock.
	reader: kio::Mutex<Option<Box<Consumer>>>,
	/// How the last source stopped serving it, while it waits for news of another.
	lost: Option<Result<()>>,
	/// The [`Table::epoch`] and [`Table::moves`] it last asked under.
	asked: (u64, u64),
	/// The failed stream it already asked this source again after.
	retried: Option<Error>,
}

#[derive(Clone)]
enum Upstream {
	/// No source: none serves, it lost the track, or it has none for an observer.
	Parked,
	Asking,
	/// Joined, and verified once its info matched.
	Joined {
		track: Track,
		verified: bool,
	},
}

impl State {
	fn new(stats: stats::Scope, priority: Option<i8>, alive: Option<kio::Consumer<()>>, info: Option<Info>) -> Self {
		Self {
			stats,
			priority,
			delegated: false,
			reading: None,
			activity: None,
			alive,
			info,
			end: None,
			turn: 0,
			upstream: Upstream::Parked,
			reader: kio::Mutex::new(None),
			lost: None,
			asked: (0, 0),
			retried: None,
		}
	}

	/// Count it among its track's subscriptions, once.
	fn count(&mut self) {
		if self.reading.is_some() {
			return;
		}
		self.reading = Some(self.stats.read_datagrams());
		self.activity = self.stats.datagram_activity();
		if self.info.is_some() {
			self.activity.take_if(|activity| !activity.open());
		}
	}

	fn learn(&mut self, info: Info) {
		if self.info.replace(info).is_none() {
			self.activity.take_if(|activity| !activity.open());
		}
	}

	/// Let go of the source, returning its consumer to drop once nothing is locked.
	#[must_use = "drop it after releasing the locks"]
	fn detach(&mut self) -> Option<Box<Consumer>> {
		self.turn += 1;
		self.upstream = Upstream::Parked;
		self.reader.get_mut().take()
	}

	#[must_use = "drop it after releasing the locks"]
	fn finish(&mut self, end: Result<()>) -> (Option<Box<Consumer>>, Option<kio::Consumer<()>>) {
		let reader = self.detach();
		self.end = Some(end);
		(reader, self.alive.take())
	}

	fn join(&mut self, reader: Box<Consumer>, verified: bool) {
		self.turn += 1;
		self.upstream = Upstream::Joined {
			track: reader.track(),
			verified,
		};
		*self.reader.get_mut() = Some(reader);
	}

	fn parked(&self) -> bool {
		self.end.is_none() && matches!(self.upstream, Upstream::Parked)
	}
}

/// What the end of a source's track means for its reader.
enum Verdict {
	End(Result<()>),
	/// The route lost the track: wait for another source, or news of this one.
	Lose(Result<()>),
	/// Only the stream failed: ask the same source again.
	Retry(Error),
}

/// Judge a source's track ending as `result`, where `concluded` says none will replace it.
/// `closing` marks a source on its way out, whose word is no verdict on the track, and
/// `delivered` a track some source accepted. `retried` is the failure this source was asked again
/// after, which stands when it no longer has the track.
fn judge(
	source: Option<&Source>,
	result: Result<()>,
	closing: bool,
	claim_lost: bool,
	delivered: bool,
	retried: Option<&Error>,
) -> Verdict {
	let Some(source) = source else {
		return Verdict::End(result);
	};
	let err = match result {
		Ok(()) if closing => return Verdict::Lose(Ok(())),
		Ok(()) => return Verdict::End(Ok(())),
		Err(err) => err,
	};
	let absent = crate::track::Refusal::from(err.clone()).is_absent();
	if closing && (err.retryable() || absent) {
		return Verdict::Lose(Err(err));
	}
	if err.unroutable() {
		let strands = (source.carried || source.claim) && !source.local;
		return match strands && (delivered || !claim_lost) {
			true => Verdict::Lose(Err(err)),
			false => Verdict::End(Err(err)),
		};
	}
	if err.closing() {
		return Verdict::Lose(Err(err));
	}
	match retried {
		Some(failed) if absent => Verdict::End(Err(failed.clone())),
		None if err.stream_failed() && source.carried && !source.local => Verdict::Retry(err),
		_ => Verdict::End(Err(err)),
	}
}

impl Default for Front {
	fn default() -> Self {
		Self(kio::Lock::new(SendCell::new(Table::default())))
	}
}

impl Front {
	/// The broadcast the front serves from, if any.
	pub(crate) fn source(&self) -> Option<broadcast::Consumer> {
		self.0.lock().source.as_ref().map(|source| source.broadcast.clone())
	}

	/// The broadcast the front serves from, once it has one. Wakes `waiter` when another takes
	/// over too, so a caller can go on to wait on this one.
	pub(crate) fn poll_source(&self, waiter: &kio::Waiter) -> Poll<broadcast::Consumer> {
		let mut table = self.0.lock();
		waiter.register(&mut table.watchers);
		match &table.source {
			Some(source) => Poll::Ready(source.broadcast.clone()),
			None => Poll::Pending,
		}
	}

	/// Serve every reader from `source`, or park them while there is none. Every reader leaves
	/// the source before it first, so no two feed them at once. `claim_lost` is as
	/// [`Self::selected`] takes it.
	pub(crate) fn serve(&self, source: Option<Source>, claim_lost: bool) {
		let _hold = kio::hold();
		let (replaced, left) = {
			let mut table = self.0.lock();
			if table.concluded || (source.is_none() && table.source.is_none()) {
				return;
			}
			table.epoch += 1;
			let left: Vec<_> = table.slots().map(|(_, slot)| slot.lock().detach()).collect();
			(table.source.take(), left)
		};
		drop((replaced, left));
		if source.is_none() {
			return;
		}
		let (mut readers, mut watchers) = {
			let mut table = self.0.lock();
			table.source = source;
			table.claim_lost = claim_lost;
			table.epoch += 1;
			(self.readers(&table, |_| true), table.watchers.take())
		};
		watchers.wake();
		// The first to ask sets what the source asks its own upstream for.
		readers.sort_by_cached_key(|reader| (Reverse(reader.slot.read().priority), reader.id));
		for reader in &readers {
			reader.ask();
		}
	}

	/// The table was read again: `claim_lost` says whether the serving source is a claim whose
	/// identity lost the path. With `stands`, its route still wins, which is the news a reader
	/// the source lost waits for.
	pub(crate) fn selected(&self, claim_lost: bool, stands: bool) {
		let _hold = kio::hold();
		let mut dropped = Vec::new();
		let lost = {
			let mut table = self.0.lock();
			table.claim_lost = claim_lost;
			if !stands || table.source.is_none() {
				return;
			}
			table.moves += 1;
			if claim_lost {
				// Nothing else of the identity answers for a track its claim refused.
				table.end(&mut dropped, |state| match state.info {
					None if state.parked() => state.lost.clone(),
					_ => None,
				});
			}
			self.readers(&table, |state| state.parked() && state.lost.is_some())
		};
		drop(dropped);
		// A closing source cannot answer again. Keep its last result for conclusion.
		if !lost.is_empty() && self.source().is_some_and(|source| !source.is_closing()) {
			for reader in &lost {
				reader.ask();
			}
		}
	}

	/// No source will serve again: readers follow the one they read to its end, and those with
	/// none end with why they lost it, or `err`.
	pub(crate) fn conclude(&self, err: Error) {
		let _hold = kio::hold();
		let mut dropped = Vec::new();
		let source = {
			let mut table = self.0.lock();
			if std::mem::replace(&mut table.concluded, true) {
				return;
			}
			table.end(&mut dropped, |state| {
				(state.parked()).then(|| state.lost.clone().unwrap_or_else(|| Err(err.clone())))
			});
			table.source.take()
		};
		drop((source, dropped));
	}

	/// End every reader with `err`, for a front dropped before it ended.
	pub(crate) fn abort(&self, err: Error) {
		let _hold = kio::hold();
		let mut dropped = Vec::new();
		let source = {
			let mut table = self.0.lock();
			table.concluded = true;
			table.end(&mut dropped, |_| Some(Err(err.clone())));
			table.source.take()
		};
		drop((source, dropped));
	}

	/// Read `name` at `priority`, from the serving source or the next one. `alive` holds the
	/// front's broadcast meanwhile.
	pub(crate) fn join(
		&self,
		name: &str,
		stats: stats::Scope,
		priority: i8,
		counted: bool,
		alive: kio::Consumer<()>,
	) -> Result<Consumer> {
		let _hold = kio::hold();
		let reader = {
			let mut table = self.0.lock();
			if table.concluded {
				return Err(Error::Stream(crate::StreamError::Unroutable));
			}
			let mut state = State::new(stats, Some(priority), Some(alive), table.info(name));
			if counted {
				state.count();
			}
			self.register(&mut table, name.into(), state)
		};
		reader.ask();
		let refused = match &reader.slot.read().end {
			Some(Err(err)) => Some(err.clone()),
			_ => None,
		};
		match refused {
			Some(err) => Err(err),
			None => Ok(Consumer::routed(reader)),
		}
	}

	/// Observe `name` without adding demand, if the serving source has it or it is already read.
	pub(crate) fn observe(
		&self,
		name: &str,
		stats: stats::Scope,
		alive: kio::Consumer<()>,
		follow: bool,
	) -> Option<Consumer> {
		let _hold = kio::hold();
		let (reader, follow) = {
			let mut table = self.0.lock();
			if table.concluded {
				return None;
			}
			let follow = follow || table.tracks.contains_key(name);
			let state = State::new(stats, None, Some(alive), table.info(name));
			(self.register(&mut table, name.into(), state), follow)
		};
		reader.ask_source(follow);
		let read = {
			let state = reader.slot.read();
			state.end.is_none() && (follow || !matches!(state.upstream, Upstream::Parked))
		};
		read.then(|| Consumer::routed(reader))
	}

	fn register(&self, table: &mut Table, name: Arc<str>, state: State) -> Reader {
		let id = table.next;
		table.next += 1;
		let slot = kio::Shared::new(SendCell::new(state));
		let entry = table.tracks.entry(name.clone()).or_default();
		entry.readers.insert(id, slot.clone());
		Reader(Reading {
			front: self.clone(),
			name,
			id,
			slot,
		})
	}

	fn readers(&self, table: &Table, wanted: impl Fn(&State) -> bool) -> Vec<Reading> {
		(table.tracks.iter())
			.flat_map(|(name, entry)| entry.readers.iter().map(move |(id, slot)| (name, id, slot)))
			.filter(|(_, _, slot)| wanted(&slot.read()))
			.map(|(name, id, slot)| Reading {
				front: self.clone(),
				name: name.clone(),
				id: *id,
				slot: slot.clone(),
			})
			.collect()
	}
}

/// What ending readers let go of, dropped once nothing is locked.
type Dropped = Vec<(Option<Box<Consumer>>, Option<kio::Consumer<()>>)>;

impl Table {
	fn slots(&self) -> impl Iterator<Item = (&u64, &Slot)> {
		self.tracks.values().flat_map(|entry| &entry.readers)
	}

	fn info(&self, name: &str) -> Option<Info> {
		self.tracks.get(name)?.info
	}

	/// End each reader `end` gives a result for.
	fn end(&mut self, dropped: &mut Dropped, end: impl Fn(&State) -> Option<Result<()>>) {
		self.tracks.retain(|_, entry| {
			entry.end(dropped, &end);
			!entry.readers.is_empty()
		});
	}

	fn remove(&mut self, name: &str, id: u64) {
		if let Some(entry) = self.tracks.get_mut(name) {
			entry.readers.remove(&id);
			if entry.readers.is_empty() {
				self.tracks.remove(name);
			}
		}
	}
}

impl Entry {
	fn end(&mut self, dropped: &mut Dropped, end: impl Fn(&State) -> Option<Result<()>>) {
		self.readers.retain(|_, slot| {
			let mut state = slot.lock();
			let Some(end) = end(&state) else { return true };
			dropped.push(state.finish(end));
			false
		});
	}
}

/// Names one reader, keeping nothing of its source.
#[derive(Clone)]
pub(crate) struct Reading {
	front: Front,
	name: Arc<str>,
	id: u64,
	slot: Slot,
}

impl Reading {
	/// Join the serving source's track, if one serves, leaving whatever it read before.
	fn ask(&self) {
		self.ask_source(true);
	}

	/// Only an initial observation may fail for lack of a track on a nested front.
	fn ask_source(&self, follow: bool) {
		let _hold = kio::hold();
		// Claimed under the table's lock, so the latest claim is of the latest source.
		let (source, turn, stats, mut priority, left) = {
			let table = self.front.0.lock();
			let Some(source) = table.source.as_ref() else { return };
			let mut state = self.slot.lock();
			if state.end.is_some() {
				return;
			}
			let left = state.detach();
			state.upstream = Upstream::Asking;
			state.lost = None;
			if state.asked.0 != table.epoch {
				state.retried = None;
			}
			state.asked = (table.epoch, table.moves);
			(
				source.broadcast.clone(),
				state.turn,
				state.stats.clone(),
				state.priority,
				left,
			)
		};
		drop(left);
		let joined = match priority {
			Some(priority) => (source.datagrams_join(&self.name, stats, priority, false)).map(Some),
			None => Ok(source.datagrams_observe(&self.name, stats, follow)),
		};
		let mut reader = match joined {
			Ok(Some(reader)) => Box::new(reader),
			Ok(None) => return self.absent(turn),
			Err(err) => return self.settle(turn, Err(err)),
		};
		let mut delegated = false;
		// Its owner may have changed what it wants meanwhile.
		let turn = loop {
			let mut state = self.slot.lock();
			if state.turn != turn {
				drop(state);
				return;
			}
			if state.delegated && !delegated {
				drop(state);
				let _ = reader.delegate();
				delegated = true;
				continue;
			}
			if state.priority == priority {
				state.join(reader, false);
				break state.turn;
			}
			priority = state.priority;
			drop(state);
			reader.demand(priority.unwrap_or(DEFAULT_PRIORITY));
		};
		// A source that already answered is checked now, whoever polls the reader.
		let _ = self.poll_verify(turn, &kio::Waiter::noop());
	}

	/// The source has no track for an observer, which waits for one.
	fn absent(&self, turn: u64) {
		let mut table = self.front.0.lock();
		let mut state = self.slot.lock();
		if state.turn != turn {
			return;
		}
		let dropped = match table.concluded {
			true => state.finish(Err(Error::Stream(crate::StreamError::Unroutable))),
			false => (state.detach(), None),
		};
		let ended = state.end.is_some();
		// A passive lookup can miss after its reader was promoted. Ask with its new demand.
		let promoted = !ended && state.priority.is_some();
		drop(state);
		if ended {
			table.remove(&self.name, self.id);
		}
		drop(table);
		drop(dropped);
		if promoted {
			self.ask();
		}
	}

	/// Check the info of the track joined at `turn` against what the front's others said. Ready
	/// once it is checked, or no longer the one being read.
	fn poll_verify(&self, turn: u64, waiter: &kio::Waiter) -> Poll<()> {
		let track = match &self.slot.read().upstream {
			Upstream::Joined { track, verified: false } => track.clone(),
			_ => return Poll::Ready(()),
		};
		match ready!(track.poll_info(waiter)) {
			Ok(info) => self.verify(turn, info),
			Err(err) => self.settle(turn, Err(err)),
		}
		Poll::Ready(())
	}

	fn verify(&self, turn: u64, info: Info) {
		let _hold = kio::hold();
		let mut dropped = Vec::new();
		let mut table = self.front.0.lock();
		let mut state = self.slot.lock();
		if state.turn != turn {
			return;
		}
		let Some(entry) = table.tracks.get_mut(&self.name) else {
			return;
		};
		if *entry.info.get_or_insert(info) == info {
			state.learn(info);
			if let Upstream::Joined { verified, .. } = &mut state.upstream {
				*verified = true;
			}
			return;
		}
		drop(state);
		// A source of the same identity claims the same track, so any difference is refused
		// rather than reinterpreted.
		entry.end(&mut dropped, |_| {
			Some(Err(Error::Stream(crate::StreamError::NotSupported)))
		});
		table.tracks.remove(&self.name);
		drop(table);
		drop(dropped);
	}

	/// The track joined at `turn` ended as `result`: end the reader, or wait or ask again.
	fn settle(&self, turn: u64, result: Result<()>) {
		let _hold = kio::hold();
		let source = self.front.0.lock().source.clone();
		// Read before the locks below. A source replaced since moved the turn too.
		let closing = source.as_ref().is_some_and(|source| source.broadcast.is_closing());
		let mut table = self.front.0.lock();
		let mut state = self.slot.lock();
		if state.turn != turn {
			return;
		}
		let serving = source.filter(|_| !table.concluded);
		let verdict = judge(
			serving.as_ref(),
			result,
			closing,
			table.claim_lost,
			state.info.is_some(),
			state.retried.as_ref(),
		);
		let (dropped, again) = match verdict {
			Verdict::End(end) => {
				let dropped = state.finish(end);
				drop(state);
				table.remove(&self.name, self.id);
				(dropped, false)
			}
			Verdict::Lose(end) => {
				let left = state.detach();
				state.lost = Some(end);
				// News that came before the loss will not come again.
				let again = !closing && state.asked != (table.epoch, table.moves);
				drop(state);
				((left, None), again)
			}
			Verdict::Retry(err) => {
				state.retried = Some(err);
				let left = state.detach();
				drop(state);
				((left, None), true)
			}
		};
		drop(table);
		drop(dropped);
		if again {
			self.ask();
		}
	}

	pub(super) fn poll_info(&self, waiter: &kio::Waiter) -> Poll<Result<Info>> {
		loop {
			let (turn, joined) = {
				let state = self.slot.read();
				match (state.info, &state.end) {
					(Some(info), _) => return Poll::Ready(Ok(info)),
					(None, Some(Err(err))) => return Poll::Ready(Err(err.clone())),
					(None, Some(Ok(()))) => return Poll::Ready(Err(Error::Closed)),
					(None, None) => (state.turn, matches!(state.upstream, Upstream::Joined { .. })),
				}
			};
			let moved = match joined {
				true => self.poll_verify(turn, waiter),
				// Still asking on another thread, whose answer moves the turn.
				false => self.poll_absent(waiter),
			};
			if moved.is_ready() || self.poll_turn(turn, waiter).is_ready() {
				continue;
			}
			return Poll::Pending;
		}
	}

	/// Ready once an observer whose source had no track for it asked again, now that it has:
	/// a source carrying both kinds on one subscription makes it as the stream track is read.
	fn poll_absent(&self, waiter: &kio::Waiter) -> Poll<()> {
		{
			let state = self.slot.read();
			if !state.parked() || state.priority.is_some() || state.lost.is_some() {
				return Poll::Pending;
			}
		}
		let Some(source) = self.front.source() else {
			return Poll::Pending;
		};
		ready!(source.poll_datagrams(&self.name, waiter));
		self.ask();
		Poll::Ready(())
	}

	/// Ready once the reader changed since `turn`.
	fn poll_turn(&self, turn: u64, waiter: &kio::Waiter) -> Poll<()> {
		let _state = ready!(self.slot.poll(waiter, |state| match state.turn == turn {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}));
		Poll::Ready(())
	}

	/// The relays the track comes through on whichever source serves it, waking `waiter` once
	/// another does.
	pub(crate) fn via(&self, waiter: &kio::Waiter) -> Option<crate::model::via::Via> {
		let mut track = None;
		let _ = self.slot.poll(waiter, |state| {
			if let Upstream::Joined { track: joined, .. } = &state.upstream {
				track = Some(joined.clone());
			}
			Poll::<()>::Pending
		});
		Some(track?.via())
	}

	/// Whether both read one track of one front: neither ended, on the same source's track.
	pub(super) fn is_clone(&self, other: &Self) -> bool {
		if !self.front.0.is_clone(&other.front.0) || self.name != other.name {
			return false;
		}
		let joined = |reading: &Self| {
			let state = reading.slot.read();
			match &state.upstream {
				_ if state.end.is_some() => None,
				Upstream::Joined { track, .. } => Some(Some(track.clone())),
				_ => Some(None),
			}
		};
		match (joined(self), joined(other)) {
			(Some(Some(a)), Some(Some(b))) => a.is_clone(&b),
			(Some(None), Some(None)) => true,
			_ => false,
		}
	}

	/// Another reader at the same position, counting its subscription if `counted`.
	pub(super) fn copy(&self, priority: Option<i8>, counted: bool, delegated: bool) -> Reader {
		let _hold = kio::hold();
		let (reader, position, verified, asks) = {
			let mut table = self.front.0.lock();
			let state = self.slot.lock();
			let position = state.reader.lock().as_ref().map(|reader| reader.position());
			let verified = matches!(state.upstream, Upstream::Joined { verified: true, .. });
			let mut copy = State {
				delegated,
				end: state.end.clone(),
				lost: state.lost.clone(),
				asked: state.asked,
				retried: state.retried.clone(),
				alive: state.alive.clone(),
				..State::new(state.stats.clone(), priority, None, state.info)
			};
			if position.is_some() {
				copy.upstream = Upstream::Asking;
			}
			if counted {
				copy.count();
			}
			let ended = state.end.is_some();
			let asks = !ended && position.is_none() && state.lost.is_none();
			drop(state);
			let reader = self.front.register(&mut table, self.name.clone(), copy);
			if ended {
				table.remove(&self.name, reader.0.id);
			}
			(reader, position, verified, asks)
		};
		match position {
			Some(position) => {
				let stats = reader.0.slot.read().stats.clone();
				let joined = Box::new(position.open(stats, priority, delegated));
				let mut state = reader.0.slot.lock();
				if state.turn == 0 {
					state.join(joined, verified);
				} else {
					drop(state);
					drop(joined);
				}
			}
			None if asks => reader.0.ask(),
			None => {}
		}
		reader
	}
}

/// A consumer's place on a front, given up as it drops.
pub(super) struct Reader(Reading);

impl std::ops::Deref for Reader {
	type Target = Reading;

	fn deref(&self) -> &Reading {
		&self.0
	}
}

impl Reader {
	pub(super) fn name(&self) -> &str {
		&self.0.name
	}

	pub(super) fn poll_recv_wire(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Delivered>>> {
		loop {
			let (turn, joined) = {
				let state = self.slot.read();
				if let Some(end) = &state.end {
					return Poll::Ready(end.clone().map(|()| None));
				}
				let joined = match state.upstream {
					Upstream::Parked | Upstream::Asking => None,
					Upstream::Joined { verified, .. } => Some(verified),
				};
				(state.turn, joined)
			};
			let moved = match joined {
				None => self.poll_absent(waiter),
				Some(false) => self.poll_verify(turn, waiter),
				// Read outside the lock, which only a switch on another thread notices.
				Some(true) => match self.with(Some(turn), |reader| reader.poll_recv_wire(waiter)) {
					Some(Poll::Ready(Ok(Some(delivered)))) => return Poll::Ready(Ok(Some(delivered))),
					Some(Poll::Ready(end)) => {
						self.settle(turn, end.map(drop));
						Poll::Ready(())
					}
					Some(Poll::Pending) => Poll::Pending,
					// Switched since the look above.
					None => Poll::Ready(()),
				},
			};
			if moved.is_ready() || self.poll_turn(turn, waiter).is_ready() {
				continue;
			}
			return Poll::Pending;
		}
	}

	pub(super) fn priority(&self) -> Option<i8> {
		self.slot.read().priority
	}

	pub(super) fn counted(&self) -> bool {
		self.slot.read().reading.is_some()
	}

	pub(super) fn delegated(&self) -> bool {
		self.slot.read().delegated
	}

	pub(super) fn set_priority(&mut self, priority: i8, counted: bool) {
		let _hold = kio::hold();
		let asks = {
			let mut state = self.slot.lock();
			state.priority = Some(priority);
			if counted {
				state.count();
			}
			// An observer whose source has no track: ask for it now that it adds demand.
			state.parked() && state.lost.is_none()
		};
		match asks {
			true => self.ask(),
			false => drop(self.with(None, |reader| reader.demand(priority))),
		}
	}

	pub(super) fn delegate(&mut self) -> stats::Scope {
		let stats = {
			let mut state = self.slot.lock();
			state.delegated = true;
			state.stats.clone()
		};
		let _ = self.with(None, |reader| reader.delegate());
		stats
	}

	/// Run `f` on the source's consumer with nothing locked, or `None` without one. A switch
	/// before or during a read discards the result. Only the verified turn may deliver.
	fn with<T>(&mut self, verified: Option<u64>, f: impl FnOnce(&mut Consumer) -> T) -> Option<T> {
		let (turn, mut reader) = {
			let state = self.slot.read();
			if verified.is_some_and(|turn| state.turn != turn) {
				return None;
			}
			(state.turn, state.reader.lock().take()?)
		};
		let result = f(&mut reader);
		let state = self.slot.read();
		if state.turn != turn {
			return None;
		}
		*state.reader.lock() = Some(reader);
		Some(result)
	}
}

impl Drop for Reader {
	fn drop(&mut self) {
		let _hold = kio::hold();
		let mut table = self.front.0.lock();
		table.remove(&self.name, self.id);
		drop(table);
		let mut state = self.slot.lock();
		let left = (state.detach(), state.alive.take(), state.reading.take());
		let activity = state.activity.take().filter(|_| state.info.is_some());
		// Nobody is left to read it, so nothing asks for it again.
		state.end.get_or_insert(Ok(()));
		drop(state);
		if let Some(activity) = activity {
			activity.close();
		}
		drop(left);
	}
}

#[cfg(test)]
mod test;
