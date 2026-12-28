//! Which segments an identity lists, and handing the rest over to its replacement.

use std::sync::{Arc, Mutex, Weak};
use std::task::Poll;
use std::time::Duration;

use hang::catalog::{Reference, VideoConfig};

use super::super::segments;
use super::Rendition;
use super::config::{Config, PartTarget};
use super::init::Run;
use super::snapshot::broken;

/// Where a retired rendition stops listing its segments, for its replacement to take over.
pub(crate) struct Handoff {
	/// The first segment it will not list. Every track of the broadcast numbers its segments on
	/// the same grid, so the replacement's segments continue the numbering.
	next: u64,
	/// Its `EXT-X-TARGETDURATION`, which a replacement serving the same playlist URI keeps.
	target_duration: u64,
	part_target: Arc<Mutex<PartTarget>>,
	/// The retired identity, whose lineage the replacement takes (see [`Rendition::after`]).
	retired: Arc<Rendition>,
	/// It lists or still waits to list a segment, which the replacement keeps listing.
	lists: bool,
}

/// The retired identities whose segments a rendition still serves, oldest first: those its playlist
/// lists ahead of its own, and those it dropped too recently for its players to be done with. Only
/// the newest identity owns any, so dropping it never recurses through them.
pub(super) enum Lineage {
	Owned(Vec<Arc<Rendition>>),
	/// Replaced in turn: the replacement owns them, and requests in flight here still reach them.
	Replaced(Vec<Weak<Rendition>>),
}

impl Default for Lineage {
	fn default() -> Self {
		Self::Owned(Vec::new())
	}
}

impl Lineage {
	fn list(&self) -> Vec<Arc<Rendition>> {
		match self {
			Self::Owned(list) => list.clone(),
			Self::Replaced(list) => list.iter().filter_map(Weak::upgrade).collect(),
		}
	}

	/// Hand every identity to a replacement.
	fn take(&mut self) -> Vec<Arc<Rendition>> {
		let list = self.list();
		*self = Self::Replaced(list.iter().map(Arc::downgrade).collect());
		list
	}

	fn release(&mut self, released: &[Arc<Rendition>]) {
		let kept = |held: *const Rendition| !released.iter().any(|gone| std::ptr::eq(Arc::as_ptr(gone), held));
		match self {
			Self::Owned(list) => list.retain(|held| kept(Arc::as_ptr(held))),
			Self::Replaced(list) => list.retain(|held| kept(held.as_ptr())),
		}
	}
}

/// Which segments a rendition lists, shared by its media watcher and [`Rendition::retire`] so a
/// replacement starts exactly where a retired identity stops.
#[derive(Default)]
pub(super) struct Claim {
	/// Segments numbered below this are a predecessor's (see [`Rendition::after`]).
	pub(super) start: u64,
	/// A predecessor claimed segments, so the first one listed starts a discontinuity, even once
	/// none of theirs is left to list.
	pub(super) broken: bool,
	/// The first segment this identity will not list: the one after its open segment, else the
	/// one after the newest it listed. Final once a retired identity's window closes.
	pub(super) next: u64,
	/// The last listed end, including media credited past a grid line before a resize.
	pub(super) covered: Option<moq_net::Timestamp>,
	/// Set by [`Rendition::retire`]: only the groups it had already read are listed.
	pub(super) retired: bool,
	/// A segment waits on a later one to start before it is listed: one numbered from
	/// [`start`](Self::start), since those before it are skipped.
	pub(super) pending: bool,
	/// The newest group this identity read from its track.
	pub(super) seen: Option<u64>,
	/// Set by [`Rendition::retire`] to [`seen`](Self::seen), or to the group before a
	/// [`handover`](Rendition::handover): the groups this identity still lists are those up to it,
	/// and a replacement on the same track lists only groups past it.
	pub(super) boundary: Option<u64>,
	/// Retired, where the replacement starts: the first group past the boundary.
	pub(super) theirs_at: Option<At>,
	/// The oldest group no completed segment holds, and the open segment if one is: what a retire
	/// can still hand over.
	pub(super) unplaced: Option<(u64, Option<u64>)>,
	/// The picture size the newest group declared in band.
	pub(super) size: Option<(u32, u32)>,
	/// The newest group declaring a picture size other than the one before it: every later group
	/// read shares its size.
	pub(super) resized: Option<Resize>,
}

/// A group whose keyframe changed the picture size in band.
#[derive(Clone, Copy)]
pub(super) struct Resize {
	pub(super) group: u64,
	pub(super) at: At,
	pub(super) size: (u32, u32),
}

/// Where a group goes on the grid, and where its first frame's media starts: they differ when its
/// start is below its keyframe.
#[derive(Clone, Copy, Debug)]
pub(super) struct At {
	pub(super) place: moq_net::Timestamp,
	pub(super) media: moq_net::Timestamp,
}

impl Rendition {
	/// Take over from a retired predecessor (see [`retire`](Self::retire)): keep its target
	/// duration and list only the segments it won't. Every track numbers its segments on the
	/// broadcast's grid, so the replacement continues the numbering even on another track.
	///
	/// The playlist URI keeps listing the predecessor's segments, under the
	/// init they were muxed for, until the window slides past them: a server never removes a
	/// segment from the middle or end of a live playlist (RFC 8216 6.2.2). This identity lists its
	/// own behind a discontinuity, once the predecessor has listed all it will, so the two never
	/// interleave.
	pub(crate) fn after(mut self, handoff: Option<&Handoff>) -> Self {
		let Some(handoff) = handoff else {
			return self;
		};
		// The playlist URI stays the same, so it keeps its target duration (RFC 8216 6.2.1).
		self.target_duration = handoff.target_duration;
		let start = handoff.next;
		let mut lineage = handoff.retired.lineage_mut().take();
		if handoff.lists {
			lineage.push(handoff.retired.clone());
		}
		// It keeps its part target too, so the two share one. If it isn't fixed yet, what this
		// catalog declares must fit, and so must the parts a predecessor still lists, whose length
		// only its first cut tells.
		if let Some(declared) = self.part_target() {
			let mut shared = handoff.part_target.lock().expect("part target lock poisoned");
			match lineage.is_empty() {
				true => shared.fix(declared),
				false => shared.raise(declared),
			}
		}
		self.part_target = handoff.part_target.clone();
		self.claim = kio::Producer::new(Claim {
			start,
			// A group still to be placed has no number yet, so it leaves `start` at zero.
			broken: !lineage.is_empty() || start > 0,
			next: start,
			..Claim::default()
		});
		self.live = Arc::new(segments::Producer::new(start));
		self.lineage = Mutex::new(Lineage::Owned(lineage));
		// Only the owner releases them, and it may be replaced before it lists or renders anything.
		self.inherited(&[]);
		self
	}

	/// End the window once its open segment is listed, because the catalog dropped or replaced the
	/// rendition with `successor`'s config. Returns where a replacement takes over.
	///
	/// Its track may go on (a replacement may read it too), so its end can't end the window.
	/// Ending it at once would lose the last segment of every recording, since it is listed only
	/// once a later one starts or the track ends.
	///
	/// It keeps the groups it read before the catalog update, except a [`handover`](Self::handover):
	/// the media and the catalog are separate tracks, so the successor's first group can arrive first.
	pub(crate) fn retire(self: &Arc<Self>, successor: Option<&VideoConfig>) -> Handoff {
		let (next, pending) = {
			let mut claim = self.claim();
			claim.retired = true;
			claim.boundary = claim.seen;
			if let Some(resized) = self.handover(&claim, successor) {
				claim.boundary = resized.group.checked_sub(1);
				claim.theirs_at = Some(resized.at);
				// No group of the open segment is this identity's, so it lists nothing more.
				if let Some((first, open)) = claim.unplaced
					&& first == resized.group
				{
					claim.next = open.unwrap_or(claim.next);
					claim.pending = false;
				}
			}
			(claim.next, claim.pending)
		};
		// Once retired, one that neither lists nor waits to list a segment never will, so the
		// replacement keeps only what this one was keeping: churn can't stack empty identities.
		let lists = pending || !self.live.window().segments.is_empty();
		Handoff {
			next,
			target_duration: self.target_duration,
			part_target: self.part_target.clone(),
			retired: self.clone(),
			lists,
		}
	}

	/// The group `successor`'s first on this track, when this identity read it but has not listed it:
	/// the newest in-band resize, to the picture size `successor` declares in place of this config's.
	///
	/// A track keeps its decoder identity, so the picture size is the only decoder change it carries,
	/// and only its keyframes say where that change starts (see the hang draft's Track Identity).
	fn handover(&self, claim: &Claim, successor: Option<&VideoConfig>) -> Option<Resize> {
		let (Config::Video(current), Some(successor)) = (&self.config, successor) else {
			return None;
		};
		let size = |config: &VideoConfig| config.coded_width.zip(config.coded_height);
		let same_track = successor.track(&self.name) == self.track() && successor.broadcast() == current.broadcast();
		let resized = claim.resized?;
		let (unplaced, _) = claim.unplaced?;
		let resizes = size(successor).is_some_and(|size| size == resized.size) && size(successor) != size(current);
		(same_track && resizes && resized.group >= unplaced).then_some(resized)
	}

	pub(super) fn claim(&self) -> kio::Mut<'_, Claim> {
		self.claim
			.write()
			.unwrap_or_else(|_| unreachable!("the rendition holds its claim"))
	}

	pub(super) fn lineage_mut(&self) -> std::sync::MutexGuard<'_, Lineage> {
		self.lineage.lock().expect("lineage lock poisoned")
	}

	/// The retired identities whose segments are still served here, oldest first: those the
	/// playlist lists, and those it dropped within their [grace](segments::Producer::row).
	pub(super) fn lineage(&self) -> Vec<Arc<Rendition>> {
		self.lineage_mut().list()
	}

	/// The retired identities whose segments this one's playlist still lists, oldest first.
	pub(super) fn listed_lineage(&self) -> Vec<Arc<Rendition>> {
		let mut lineage = self.lineage();
		lineage.retain(|rendition| !rendition.live.removed());
		lineage
	}

	/// The predecessors' rows listed ahead of `own`, oldest first, each with its identity.
	///
	/// They are trimmed as one window with `own`, as if one identity had listed them all, and up to
	/// the last whose media its own track may expire. Rows before a jump in the numbering are
	/// dropped, as a skip clears one identity's window. A predecessor none of whose rows is left, and
	/// that can list no other, is never listed again, and is released once its grace passes.
	pub(super) fn inherited(&self, own: &[segments::Row]) -> Vec<(Arc<Rendition>, segments::Row)> {
		let (removed, lineage): (Vec<_>, Vec<_>) =
			(self.lineage().into_iter()).partition(|rendition| rendition.live.removed());
		// Predecessors only served hold no more rows than one window's grace does, unless the newest
		// alone does, so churn can't stack them.
		let mut held = 0;
		let mut released: Vec<_> = (removed.into_iter().rev())
			.filter(|rendition| {
				let served = rendition.live.served();
				let full = held > 0 && held + served > segments::MAX_SEGMENTS;
				held += served;
				served == 0 || full
			})
			.collect();
		if lineage.is_empty() {
			self.release(released);
			return Vec::new();
		}
		// Each read whole, so its rows are all it will ever list once it reads closed.
		let windows: Vec<_> = lineage.iter().map(|rendition| rendition.live.window()).collect();
		let listing: Vec<_> = windows
			.iter()
			.map(|window| (window.closed, window.segments.len()))
			.collect();
		let mut rows: std::collections::VecDeque<_> = lineage
			.iter()
			.zip(windows)
			.flat_map(|(rendition, window)| {
				window
					.segments
					.into_iter()
					.map(move |row| (Some(rendition.clone()), row))
			})
			.collect();
		let inherited = rows.len();
		rows.extend(own.iter().map(|row| (None, row.clone())));
		// Records skipped across the hand-over leave a jump the inherited rows can't bridge.
		let numbers: Vec<_> = rows.iter().map(|(_, row)| row.segment).collect();
		let mut trimmed = broken(&numbers, inherited);
		rows.drain(..trimmed);
		// Another track may serve its rows for less long than those before them.
		let expired = rows
			.back()
			.and_then(|(_, newest)| {
				rows.iter().take(rows.len() - 1).rposition(|(rendition, row)| {
					let expiry = rendition.as_ref().and_then(|rendition| rendition.expiry());
					expiry.is_some_and(|expiry| expiry.passes(row, newest))
				})
			})
			.map_or(0, |last| trimmed + last + 1);
		while trimmed < inherited {
			let rest = match rows.get(1) {
				Some((_, second)) => rows
					.back()
					.expect("two rows")
					.1
					.end
					.saturating_sub(super::super::span(second.pts)),
				None => Duration::ZERO,
			};
			if trimmed >= expired && !segments::evicts(self.fanout.window, rows.len(), rest) {
				break;
			}
			rows.pop_front();
			trimmed += 1;
		}
		let listed = match (rows.front(), rows.back()) {
			(Some((_, first)), Some((_, last))) => last.end.saturating_sub(super::super::span(first.pts)),
			_ => Duration::ZERO,
		};
		let rows: Vec<_> = rows
			.into_iter()
			.take(inherited - trimmed)
			.map(|(rendition, row)| (rendition.expect("an inherited row"), row))
			.collect();
		// Rows are trimmed oldest first, so an identity's are all gone once that many are.
		let mut end = 0;
		for (rendition, (closed, len)) in lineage.into_iter().zip(listing) {
			end += len;
			if len > 0 && end > trimmed {
				rendition.live.list(listed);
			} else if closed {
				rendition.live.remove();
				if rendition.live.served() == 0 {
					released.push(rendition);
				}
			}
		}
		if !rows.is_empty() {
			self.live.list(listed);
		}
		self.release(released);
		rows
	}

	fn release(&self, released: Vec<Arc<Rendition>>) {
		if !released.is_empty() {
			self.lineage_mut().release(&released);
		}
	}

	/// Drop the window after its timeline went back, and with it every predecessor: the new
	/// timeline may reuse their segment numbers, under the same tag once a config returns.
	pub(crate) fn rewind(&self) {
		self.live.clear();
		*self.lineage_mut() = Lineage::default();
	}

	/// When its track stops serving what it lists, if ever.
	fn expiry(&self) -> Option<segments::Expiry> {
		let max_age = *self.max_age.lock().expect("max age lock poisoned");
		max_age.map(|max_age| segments::Expiry {
			max_age,
			segment: self.segment,
		})
	}

	/// List a burst of segments under one write lock, unless the bound sibling ended.
	pub(super) fn push_all(&self, rows: Vec<segments::Row>) {
		if !rows.is_empty() && self.media.admits(&self.live) {
			let shortened = self.live.shortened();
			self.live.push_all(rows, self.fanout.window, self.expiry());
			if !shortened && self.live.shortened() {
				tracing::warn!(
					rendition = %self.name,
					window = ?self.fanout.window,
					max_age = ?self.expiry().map(|expiry| expiry.max_age),
					segments = self.live.window().segments.len(),
					"the track's max age can't serve the whole playlist window; listing fewer segments"
				);
			}
			// Release the predecessors this push slid out, even with nobody rendering.
			if !self.lineage().is_empty() {
				self.inherited(&self.live.window().segments);
			}
		}
	}

	/// Start a new publisher run labeled `generation`, dropping the previous run's rows and init.
	///
	/// The rows go first: renders read the run before the rows, so one that sees the new label
	/// never lists the old run's segments under it.
	pub(crate) fn restart(&self, generation: Option<Arc<str>>) {
		// A build parked on the old run's open group would hold `building`, so the new run could
		// never start its own.
		self.build.lock().expect("build lock poisoned").take();
		self.live.clear();
		// A closed window keeps its rows, so it keeps their parts too: nothing would index them again.
		#[cfg(feature = "server")]
		if !self.live.window().closed {
			*self.parts.write_any() = Arc::default();
		}
		// Its predecessors' rows are the previous run's too.
		*self.lineage_mut() = Lineage::default();
		let mut run = self.run_mut();
		*run = Run {
			generation,
			init: None,
			epoch: run.epoch + 1,
		};
	}

	/// Mark this rendition's window ended (its media track finished, or it left the catalog).
	pub(crate) fn end(&self) {
		self.live.end();
	}

	/// End the window at the segments listed now, because another publisher run replaced this
	/// one, and stop following its media: what the replaced run lists later is never listed.
	pub(crate) fn cut(&self) {
		let mut watcher = self.watcher.lock().expect("watcher lock poisoned");
		watcher.stopped = true;
		watcher.idle.take();
		watcher.media.take();
		watcher.parts.take();
		self.live.cut();
		// Wakes a reload held for a cut nothing publishes any more, now that the window shows why.
		#[cfg(feature = "server")]
		let _ = self.parts.close();
	}

	/// Fail this rendition's window with `err`.
	pub(crate) fn fail(&self, err: crate::Error) {
		self.live.fail(err);
	}

	/// A cursor over this rendition's segments, with their media, in order.
	/// For a recorder mirroring the broadcast; see [`segments::Consumer`].
	pub fn segments(self: &Arc<Self>) -> segments::Consumer {
		// Recorders consume every rendition, including audio the automatic player leaves opt-in.
		// Starting the watcher here also covers a recorder attached after the catalog was listed.
		self.watch();
		self.live.subscribe(self.clone())
	}

	/// Close the window after recording its end or failure, so segment cursors drain it.
	/// An unmarked close fails the recording instead of reporting completion.
	pub(crate) fn close(&self) {
		self.live.close();
	}
}

/// Ready once the rendition is retired with no segment left waiting to list, or is gone.
pub(super) fn poll_retired(claim: &kio::Consumer<Claim>, waiter: &kio::Waiter) -> Poll<()> {
	// A closed channel means the rendition is gone, which ends the watch all the same.
	match claim.poll(waiter, |claim| match claim.retired && !claim.pending {
		true => Poll::Ready(()),
		false => Poll::Pending,
	}) {
		Poll::Ready(_) => Poll::Ready(()),
		Poll::Pending => Poll::Pending,
	}
}
