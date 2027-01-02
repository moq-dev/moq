//! Rendition selection: which half of the pipeline still needs a track, and
//! which catalog snapshot it may pick one from.

use std::collections::{HashMap, HashSet};

use hang::catalog::Reference;
use moq_mux::catalog;

/// A half of the player: the picture or the speaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
	Video,
	Audio,
}

/// The track a rendition plays from: its resolved broadcast path and its name there.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Track {
	/// Resolved rather than as written, since several references name one broadcast.
	broadcast: Option<moq_net::Path>,
	name: String,
}

impl Track {
	/// Whether `other` is on the same broadcast, and so on the same timeline.
	pub(super) fn same_broadcast(&self, other: &Self) -> bool {
		self.broadcast == other.broadcast
	}

	/// The track the rendition `id`, configured by `config` in `source`'s catalog, plays from.
	pub(super) fn of(source: &moq_mux::Source, config: &impl Reference, id: &str) -> Self {
		Self {
			broadcast: source.resolve_reference(config.broadcast()),
			name: config.track(id).to_string(),
		}
	}

	/// A track on the catalog's own broadcast, for tests.
	#[cfg(test)]
	pub(super) fn named(name: &str) -> Self {
		Self {
			broadcast: None,
			name: name.to_string(),
		}
	}
}

/// Why a half picks a replacement while the rendition it plays plays on, which it stops only
/// once the replacement is ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Switch {
	/// The viewport turned away from the rendition, so only one shaped like it is better.
	Turn,
	/// The catalog moved the rendition to another track, so any replacement is wanted, whichever
	/// way the window turns. It stays wanted until one starts: a failed attempt tries again from
	/// the next snapshot.
	Move,
	/// A rendition ranked above the one playing had a broadcast still pending when that one was
	/// picked, and it has landed, so only one ranked above the rendition playing is better.
	Upgrade,
	/// The receive estimate moved so that another rendition is the best it funds, so only one
	/// ranked above the rendition playing under the new budget is better.
	Bandwidth,
	/// The same broadcast identity reconnected over a new session, so open a fresh rendition on
	/// the new source while the old session's buffered media finishes draining.
	Reconnect,
}

impl Switch {
	/// Whether the rendition playing is still on its track, so its end is a finish: only a move
	/// or a reconnect left it.
	fn keeps_track(self) -> bool {
		!matches!(self, Self::Move | Self::Reconnect)
	}
}

/// Where the next rendition a half opens joins its track, which only lookahead moves off the
/// live edge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Join {
	/// Nothing has played yet, so it reaches back for the opening of a burst already arriving.
	#[default]
	Cold,
	/// A rendition played, so audio reaches back to continue where that one ended, while video
	/// joins at the live edge.
	Continue,
	/// The half was paused or muted since, so it joins at the live edge.
	Live,
}

/// Which catalog snapshot a half last read. A half reads a snapshot once, so a track that ends
/// with nothing newer on offer stays stopped rather than resubscribing to the rendition it just
/// finished, and doing it again every time that resubscription ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Read {
	#[default]
	Unread,
	/// Every enabled rendition in the snapshot was considered.
	Full(u64),
	/// The snapshot was read for a turn or an upgrade, which skipped the renditions no better
	/// than the one playing, so the half reads it again in full once that one ends.
	Narrowed(u64),
}

impl Read {
	fn covers(self, snapshot: u64) -> bool {
		matches!(self, Self::Full(read) | Self::Narrowed(read) if read == snapshot)
	}

	/// What is left read once the rendition playing ends: the renditions a turn or an upgrade
	/// skipped are no worse than nothing.
	fn ended(self) -> Self {
		match self {
			Self::Narrowed(_) => Self::Unread,
			read => read,
		}
	}
}

/// A rendition a half plays: the task playing it, the track it plays from, and `data`, what
/// the player holds for it, such as the handle that stops it when dropped.
pub(super) struct Running<D> {
	pub(super) task: u64,
	pub(super) track: Track,
	pub(super) data: D,
}

/// Where a half is in playing a rendition, each phase holding what only it has. `O` is a
/// rendition being opened, which replaces the one playing once it is ready.
enum Phase<D, O> {
	/// Nothing plays.
	Idle { opening: Option<O> },
	/// A rendition plays, and its end is a finish.
	Playing { running: Running<D> },
	/// A rendition plays while a replacement is picked, and stops once one is ready. Its end is
	/// a finish unless a move left its track.
	Switching {
		running: Running<D>,
		switch: Switch,
		opening: Option<O>,
	},
	/// The rendition plays out what it holds and ends, as when the catalog moved it; that end is
	/// no finish, so a move back can play the track again. `next` is a replacement already
	/// opened, which plays once it ends, as audio's upgrade does so the two never sound at once.
	Retiring { running: Running<D>, next: Option<O> },
	/// The rendition was stopped, as when the catalog disabled it, and its task is ending.
	Stopping { task: u64, opening: Option<O> },
}

/// One half of the player: its phase, the snapshot it last read, and whether it may play,
/// which every phase keeps.
pub(super) struct Half<D, O> {
	phase: Phase<D, O>,
	read: Read,
	/// Whether this half ever played on this identity, even before a pause or mute.
	pub(super) played: bool,
	/// Cleared while the player is paused, or muted for audio: the half picks nothing.
	enabled: bool,
	join: Join,
}

impl<D, O> Default for Half<D, O> {
	fn default() -> Self {
		Self {
			phase: Phase::Idle { opening: None },
			read: Read::Unread,
			played: false,
			enabled: true,
			join: Join::default(),
		}
	}
}

impl<D, O> Half<D, O> {
	fn take(&mut self) -> Phase<D, O> {
		std::mem::replace(&mut self.phase, Phase::Idle { opening: None })
	}

	/// Allow the half to play or not, returning whether that changed. A disabled half picks
	/// nothing, and one enabled again picks from the snapshot on hand. Stopping what it plays
	/// is the caller's.
	pub(super) fn set_enabled(&mut self, enabled: bool) -> bool {
		if self.enabled == enabled {
			return false;
		}
		self.enabled = enabled;
		self.read = Read::Unread;
		self.join = Join::Live;
		true
	}

	/// Where the next rendition it opens joins.
	pub(super) fn join(&self) -> Join {
		self.join
	}

	/// Whether the half may play.
	pub(super) fn enabled(&self) -> bool {
		self.enabled
	}

	/// Whether a task is driving this half.
	pub(super) fn playing(&self) -> bool {
		!matches!(self.phase, Phase::Idle { .. })
	}

	/// Whether a task is driving this half or a rendition is opening for it.
	pub(super) fn busy(&self) -> bool {
		!matches!(self.phase, Phase::Idle { opening: None })
	}

	/// The rendition playing, unless it was stopped.
	pub(super) fn running(&self) -> Option<&Running<D>> {
		match &self.phase {
			Phase::Playing { running } | Phase::Switching { running, .. } | Phase::Retiring { running, .. } => {
				Some(running)
			}
			Phase::Idle { .. } | Phase::Stopping { .. } => None,
		}
	}

	/// Whether a rendition plays with nothing replacing it, so a better one landing may upgrade it.
	pub(super) fn settled(&self) -> bool {
		matches!(self.phase, Phase::Playing { .. })
	}

	/// Whether a new budget can change the rendition picked now, rather than after a turn or the
	/// end of the rendition playing.
	pub(super) fn steerable(&self) -> bool {
		match &self.phase {
			Phase::Idle { .. } | Phase::Playing { .. } | Phase::Stopping { .. } => true,
			Phase::Switching { switch, .. } => *switch != Switch::Turn,
			Phase::Retiring { .. } => false,
		}
	}

	/// Whether `task` drives this half, rather than being one a replacement already stopped.
	pub(super) fn is_current(&self, task: u64) -> bool {
		match &self.phase {
			Phase::Stopping { task: stopping, .. } => *stopping == task,
			_ => self.running().is_some_and(|running| running.task == task),
		}
	}

	/// The replacement being picked, if any.
	pub(super) fn switching(&self) -> Option<Switch> {
		match &self.phase {
			Phase::Switching { switch, .. } => Some(*switch),
			_ => None,
		}
	}

	/// Whether nothing plays once the rendition being picked fails to open: nothing plays now, or
	/// the catalog moved what does off its track.
	pub(super) fn starved(&self) -> bool {
		self.running().is_none() || self.switching() == Some(Switch::Move)
	}

	/// The rendition being opened, if any.
	pub(super) fn opening(&self) -> Option<&O> {
		match &self.phase {
			Phase::Idle { opening } | Phase::Switching { opening, .. } | Phase::Stopping { opening, .. } => {
				opening.as_ref()
			}
			Phase::Playing { .. } | Phase::Retiring { .. } => None,
		}
	}

	pub(super) fn opening_mut(&mut self) -> Option<&mut O> {
		match &mut self.phase {
			Phase::Idle { opening } | Phase::Switching { opening, .. } | Phase::Stopping { opening, .. } => {
				opening.as_mut()
			}
			Phase::Playing { .. } | Phase::Retiring { .. } => None,
		}
	}

	/// The replacement an upgrade handed over to, waiting for the rendition it replaces to end.
	pub(super) fn next(&self) -> Option<&O> {
		match &self.phase {
			Phase::Retiring { next, .. } => next.as_ref(),
			_ => None,
		}
	}

	/// Drop the replacement an upgrade handed over to, as when the catalog disabled or moved it:
	/// the half picks again once the rendition it would have replaced ends.
	pub(super) fn drop_next(&mut self) {
		if let Phase::Retiring { next, .. } = &mut self.phase {
			*next = None;
		}
	}

	/// Open `opening`, replacing any still opening, which a newer pick overrides. Only a half
	/// that wants a rendition picks one.
	pub(super) fn open(&mut self, opening: O) {
		match &mut self.phase {
			Phase::Idle { opening: slot } | Phase::Switching { opening: slot, .. } => *slot = Some(opening),
			Phase::Playing { .. } | Phase::Retiring { .. } | Phase::Stopping { .. } => {
				debug_assert!(false, "opened a rendition for a half that wanted none")
			}
		}
	}

	/// Drop the rendition being opened, keeping the phase: a half that wants a rendition picks
	/// again from the next snapshot it reads.
	pub(super) fn cancel_opening(&mut self) {
		match &mut self.phase {
			Phase::Idle { opening } | Phase::Switching { opening, .. } | Phase::Stopping { opening, .. } => {
				*opening = None
			}
			Phase::Playing { .. } | Phase::Retiring { .. } => {}
		}
	}

	/// Give up the rendition being picked, which found nothing to open or is no longer wanted.
	/// A turn's or an upgrade's switch ends with it, keeping what plays; a move's or reconnect's
	/// stays wanted, so the next snapshot tries again.
	pub(super) fn give_up(&mut self) {
		self.phase = match self.take() {
			Phase::Idle { .. } => Phase::Idle { opening: None },
			Phase::Switching { running, switch, .. } if switch.keeps_track() => Phase::Playing { running },
			Phase::Switching {
				running,
				switch: switch @ (Switch::Move | Switch::Reconnect),
				..
			} => Phase::Switching {
				running,
				switch,
				opening: None,
			},
			Phase::Stopping { task, .. } => Phase::Stopping { task, opening: None },
			phase => phase,
		};
	}

	/// The viewport turned away from the rendition playing, so pick a replacement shaped like it
	/// from the snapshot on hand. A move stays a move.
	pub(super) fn turn(&mut self) {
		self.read = Read::Unread;
		self.phase = match self.take() {
			Phase::Playing { running } => Phase::Switching {
				running,
				switch: Switch::Turn,
				opening: None,
			},
			phase => phase,
		};
	}

	/// A better-ranked rendition's broadcast landed, so pick a replacement ranked above the
	/// rendition playing from the snapshot on hand while it plays on. A switch already under way
	/// keeps its own pick, which waits on pending broadcasts itself.
	pub(super) fn upgrade(&mut self) {
		self.phase = match self.take() {
			Phase::Playing { running } => {
				self.read = Read::Unread;
				Phase::Switching {
					running,
					switch: Switch::Upgrade,
					opening: None,
				}
			}
			phase => phase,
		};
	}

	/// The receive estimate now funds another rendition best, so pick a replacement ranked above
	/// the rendition playing under the new budget while it plays on. A switch already under way
	/// is the caller's to pick again or give up.
	pub(super) fn outbid(&mut self) {
		self.phase = match self.take() {
			Phase::Playing { running } => {
				self.read = Read::Unread;
				Phase::Switching {
					running,
					switch: Switch::Bandwidth,
					opening: None,
				}
			}
			phase => phase,
		};
	}

	/// The catalog moved the rendition playing to another track, so pick any replacement from
	/// the snapshot on hand while it plays on.
	pub(super) fn move_off(&mut self) {
		self.read = Read::Unread;
		self.phase = match self.take() {
			Phase::Playing { running } => Phase::Switching {
				running,
				switch: Switch::Move,
				opening: None,
			},
			Phase::Switching { running, opening, .. } => Phase::Switching {
				running,
				switch: Switch::Move,
				opening,
			},
			phase => phase,
		};
	}

	/// The catalog moved the rendition back onto the track it plays, so nothing replaces it and
	/// its end is a finish again.
	pub(super) fn stay(&mut self) {
		self.phase = match self.take() {
			Phase::Switching {
				running,
				switch: Switch::Move,
				..
			} => Phase::Playing { running },
			phase => phase,
		};
	}

	/// The same broadcast identity reconnected, so pick a fresh rendition on the new session while
	/// what is draining plays on.
	pub(super) fn reconnect(&mut self) {
		self.read = Read::Unread;
		self.join = Join::Continue;
		self.phase = match self.take() {
			Phase::Playing { running } | Phase::Switching { running, .. } => Phase::Switching {
				running,
				switch: Switch::Reconnect,
				opening: None,
			},
			Phase::Idle { .. } => Phase::Idle { opening: None },
			Phase::Stopping { task, .. } => Phase::Stopping { task, opening: None },
			Phase::Retiring { running, .. } => Phase::Retiring { running, next: None },
		};
	}

	/// Pick again from the snapshot on hand, as when the viewport changed under a pick.
	pub(super) fn repick(&mut self) {
		self.read = Read::Unread;
	}

	/// Treat the next pick as continuing a timeline that already played.
	pub(super) fn set_continue(&mut self) {
		if self.join == Join::Cold {
			self.join = Join::Continue;
		}
	}

	/// The catalog moved the rendition, which now plays out what it holds and ends, dropping any
	/// replacement an upgrade was opening: the half picks again once it ends. Returns whether it
	/// was playing, and so is told to retire now.
	pub(super) fn retire(&mut self) -> bool {
		let mut retired = false;
		self.phase = match self.take() {
			Phase::Playing { running } | Phase::Switching { running, .. } => {
				retired = true;
				Phase::Retiring { running, next: None }
			}
			phase => phase,
		};
		retired
	}

	/// Retire the rendition an upgrade or reconnect replaces, handing the half to `next`, its
	/// replacement already opened, once it has played out what it holds. Returns whether it was
	/// upgrading or reconnecting, and so is told to retire now; otherwise `next` is dropped.
	pub(super) fn hand_over(&mut self, next: O) -> bool {
		let mut retired = false;
		self.phase = match self.take() {
			Phase::Switching {
				running,
				switch: Switch::Upgrade | Switch::Reconnect,
				..
			} => {
				retired = true;
				Phase::Retiring {
					running,
					next: Some(next),
				}
			}
			phase => phase,
		};
		retired
	}

	/// Stop the rendition playing, dropping what the player holds for it, and return its task and
	/// track unless the catalog moved it off that track, whose end is then no finish. A rendition
	/// still opening carries on.
	fn stop(&mut self) -> Option<(u64, Track)> {
		let (task, opening, finishes) = match self.take() {
			Phase::Playing { running } => (running.task, None, Some(running.track)),
			Phase::Switching {
				running,
				switch,
				opening,
			} => {
				let finishes = switch.keeps_track().then_some(running.track);
				(running.task, opening, finishes)
			}
			Phase::Retiring { running, next } => (running.task, next, None),
			phase => {
				self.phase = phase;
				return None;
			}
		};
		self.phase = Phase::Stopping { task, opening };
		finishes.map(|track| (task, track))
	}
}

/// What is playing, and whether anything else still can.
///
/// A track ending is not the end of playback. Audio and video end
/// independently, and either can end while the broadcast plays on: a publisher
/// retires a rendition (a transcode ladder resizing under a source that changed
/// resolution) by naming the replacement in a catalog snapshot and only then
/// finishing the retired track. That snapshot therefore lands while the doomed
/// track is still playing, so it is held onto and read again once the track
/// ends. Playback stops only once the catalog itself is over.
#[derive(Default)]
pub(super) struct Playback {
	/// The newest snapshot, held until every half has read it.
	latest: Option<catalog::hang::Catalog>,
	/// How many snapshots have arrived. A half records this rather than the
	/// catalog itself, so "newer than the one I read" costs a comparison and
	/// survives intermediate snapshots being dropped.
	snapshots: u64,
	/// Whether anything ever played, so a catalog with nothing playable in it
	/// reports why rather than exiting as a success.
	pub(super) played: bool,
	/// Whether any snapshot listed a rendition, so a muted or paused half that nothing else
	/// could stand in for is told apart from a catalog with nothing in it.
	pub(super) offered: bool,
	/// Set once the catalog track ends, which disarms its branch (a stream that
	/// has returned `None` returns it forever, so polling it again spins) and
	/// means no replacement rendition can arrive.
	pub(super) catalog_ended: bool,
	/// Tracks that ended on their own. A name always means the same content, so
	/// one that finished has nothing more to play: selecting it again from a
	/// newer snapshot would only replay its newest group.
	finished: HashSet<Track>,
	/// Tracks whose task failed before its natural end. Their identity cannot heal.
	failed: HashSet<Track>,
	/// The tracks of tasks a replacement or a disabled rendition stopped, by task, whose own
	/// finish still counts if they got there first. A track the catalog moved off is not among
	/// them.
	stopped: HashMap<u64, Track>,
}

impl Playback {
	/// The same broadcast identity reconnected over a new session, so tracks that failed when the
	/// old session dropped are available again.
	pub(super) fn reconnected(&mut self) {
		self.failed.clear();
		self.catalog_ended = false;
	}

	/// Hold onto a snapshot, which may not be read until a track ends.
	pub(super) fn received(&mut self, snapshot: catalog::hang::Catalog) {
		self.snapshots += 1;
		self.offered |= snapshot.video.enabled().next().is_some() || snapshot.audio.enabled().next().is_some();
		self.latest = Some(snapshot);
	}

	/// The newest snapshot, whether or not every half has read it.
	pub(super) fn latest(&self) -> Option<&catalog::hang::Catalog> {
		self.latest.as_ref()
	}

	/// Whether `track` already ended on its own.
	pub(super) fn finished(&self, track: &Track) -> bool {
		self.finished.contains(track)
	}

	pub(super) fn available(&self, track: &Track) -> bool {
		!self.finished(track) && !self.failed.contains(track)
	}

	/// Whether `half` needs a rendition, or a replacement for the one it plays, and hasn't
	/// already looked for one in the snapshot on hand.
	pub(super) fn wants<D, O>(&self, half: &Half<D, O>) -> bool {
		half.enabled
			&& matches!(half.phase, Phase::Idle { .. } | Phase::Switching { .. })
			&& !half.read.covers(self.snapshots)
	}

	/// Claim bandwidth while downloading or about to pick, never while waiting for a new snapshot.
	pub(super) fn claiming<D, O>(&self, half: &Half<D, O>) -> bool {
		half.enabled && (half.busy() || self.wants(half))
	}

	/// Record that `half` read the snapshot on hand, whether or not it found anything playable
	/// in it. `narrowed` if a turn skipped some of it.
	pub(super) fn read<D, O>(&self, half: &mut Half<D, O>, narrowed: bool) {
		half.read = match narrowed {
			true => Read::Narrowed(self.snapshots),
			false => Read::Full(self.snapshots),
		};
	}

	/// `running` started playing for `half`, stopping the rendition it replaces.
	pub(super) fn started<D, O>(&mut self, half: &mut Half<D, O>, running: Running<D>) {
		self.played = true;
		half.played = true;
		let replaced = match half.take() {
			Phase::Playing { running } => Some(running),
			Phase::Switching { running, switch, .. } if switch.keeps_track() => Some(running),
			// A move left the track, and a stopped task's end is no finish.
			Phase::Switching { .. } | Phase::Retiring { .. } | Phase::Idle { .. } | Phase::Stopping { .. } => None,
		};
		// Dropping the rest of what it held stops it.
		if let Some(replaced) = replaced {
			self.stopped.insert(replaced.task, replaced.track);
		}
		// A turn's or an upgrade's replacement started from a narrowed read, which stays narrowed:
		// once the replacement ends, the renditions the switch skipped are read again.
		half.phase = Phase::Playing { running };
		half.join = Join::Continue;
	}

	/// Stop the rendition `half` plays, as when the catalog disabled it. Its task still drives
	/// the half until it ends, and its track is finished if the task got to its end first.
	pub(super) fn stop<D, O>(&mut self, half: &mut Half<D, O>) {
		if let Some((task, track)) = half.stop() {
			self.stopped.insert(task, track);
		}
	}

	/// Record `task` ending, `finished` if its track ended on its own rather than being stopped.
	/// The half it drives picks again; one a replacement already stopped changes nothing but
	/// whether its own track finished first.
	pub(super) fn ended<D, O>(&mut self, half: &mut Half<D, O>, task: u64, finished: bool) {
		if let Some(track) = self.stopped.remove(&task)
			&& finished
		{
			self.finished.insert(track);
		}
		if !half.is_current(task) {
			return;
		}
		let (finishes, opening) = match half.take() {
			Phase::Playing { running } => (Some(running.track), None),
			Phase::Switching {
				running,
				switch,
				opening,
			} if switch.keeps_track() => (Some(running.track), opening),
			Phase::Switching { opening, .. } | Phase::Stopping { opening, .. } => (None, opening),
			// The replacement it handed over to plays now, from the read the upgrade narrowed. A
			// snapshot that arrived meanwhile was checked against it, and one that disabled or moved
			// it dropped it, so it covers that snapshot too rather than being picked over.
			Phase::Retiring { next: Some(next), .. } => {
				half.phase = Phase::Idle { opening: Some(next) };
				half.read = Read::Narrowed(self.snapshots);
				return;
			}
			Phase::Retiring { .. } | Phase::Idle { .. } => (None, None),
		};
		if let Some(track) = finishes
			&& finished
		{
			self.finished.insert(track);
		}
		// A rendition still opening plays once ready, with nothing left to replace.
		half.phase = Phase::Idle { opening };
		half.read = half.read.ended();
	}

	pub(super) fn failed_task<D, O>(&mut self, half: &mut Half<D, O>, task: u64, track: Track) {
		self.failed.insert(track);
		// Do not fall back on the snapshot we read, even after a narrowed pick.
		// A newer snapshot may already have named the replacement. Do this before
		// ended so an upgrade already handed over keeps its own narrowed read.
		if let Read::Narrowed(read) = half.read {
			half.read = Read::Full(read);
		}
		self.ended(half, task, false);
	}

	/// The snapshot to pick renditions from, if either half still needs one.
	pub(super) fn pending<V, VO, A, AO>(
		&self,
		video: &Half<V, VO>,
		audio: &Half<A, AO>,
	) -> Option<&catalog::hang::Catalog> {
		let snapshot = self.latest.as_ref()?;
		(self.wants(video) || self.wants(audio)).then_some(snapshot)
	}

	/// Whether the catalog is still worth reading.
	///
	/// Deliberately blind to what is playing: the snapshot that retires a
	/// rendition arrives while both halves are still running, and it is the only
	/// warning we get.
	pub(super) fn following(&self) -> bool {
		!self.catalog_ended
	}

	/// True once nothing is playing or opening and nothing more can start.
	///
	/// A snapshot no half has read yet still can: the last thing a catalog says
	/// before it ends may be the rendition that replaces the one just retired.
	pub(super) fn done<V, VO, A, AO>(&self, video: &Half<V, VO>, audio: &Half<A, AO>) -> bool {
		self.catalog_ended && !video.busy() && !audio.busy() && self.pending(video, audio).is_none()
	}
}

#[cfg(test)]
mod tests;
