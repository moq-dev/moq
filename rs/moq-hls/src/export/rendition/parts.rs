//! One reader drives the shared cuts. Only byte-range metadata survives completed cuts.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::Duration;

use super::super::{grid, segments};
use super::Rendition;
use super::config::PartTarget;
use super::fetch::{Cutting, FetchKey};
use crate::export::playlist::{Part, recent};

#[derive(Default, PartialEq)]
pub(super) struct Index {
	pub(super) resets: u64,
	/// Whether the window ended and every listed segment is cut, so nothing changes again.
	finished: bool,
	caught_up: bool,
	open: Option<u64>,
	listed: Option<u64>,
	cuts: HashMap<FetchKey, Entry>,
}

#[cfg(test)]
mod test;

#[derive(Clone, PartialEq)]
enum Entry {
	Cutting(Vec<Part>),
	Whole(Arc<[Part]>),
	Unavailable,
}

impl Entry {
	fn parts(&self) -> &[Part] {
		match self {
			Self::Cutting(parts) => parts,
			Self::Whole(parts) => parts,
			Self::Unavailable => &[],
		}
	}
}

impl Index {
	fn entry(&self, generation: &Option<Arc<str>>, tag: &Arc<str>, msn: u64, first: Option<u64>) -> Option<&Entry> {
		self.cuts
			.get(&(generation.clone(), tag.clone(), msn, first))
			.or_else(|| {
				self.cuts
					.iter()
					.find_map(|(key, entry)| (key.1 == *tag && key.2 == msn && key.3 == first).then_some(entry))
			})
	}

	pub(super) fn get(
		&self,
		generation: &Option<Arc<str>>,
		tag: &Arc<str>,
		msn: u64,
		groups: &grid::Groups,
		whole: bool,
	) -> Vec<Part> {
		self.entry(generation, tag, msn, groups.first())
			.filter(|entry| !whole || matches!(entry, Entry::Whole(_)))
			.map(|entry| entry.parts().to_vec())
			.unwrap_or_default()
	}

	pub(super) fn edge(&self) -> Option<(u64, usize)> {
		self.cuts
			.iter()
			.filter_map(|(key, entry)| Some((key.2, entry.parts().len().checked_sub(1)?)))
			.max()
	}

	fn is_cutting_msn(&self, msn: u64, open: Option<u64>) -> bool {
		self.cuts
			.iter()
			.filter(|(key, _)| key.2 == msn && Some(msn) != open)
			.any(|(_, entry)| matches!(entry, Entry::Cutting(_)))
	}

	pub(super) fn is_cutting(
		&self,
		generation: &Option<Arc<str>>,
		tag: &Arc<str>,
		msn: u64,
		groups: &grid::Groups,
	) -> bool {
		matches!(
			self.entry(generation, tag, msn, groups.first()),
			Some(Entry::Cutting(_))
		)
	}

	pub(super) fn is_unavailable(
		&self,
		generation: &Option<Arc<str>>,
		tag: &Arc<str>,
		msn: u64,
		groups: &grid::Groups,
	) -> bool {
		matches!(
			self.entry(generation, tag, msn, groups.first()),
			Some(Entry::Unavailable)
		)
	}

	pub(super) fn is_listed_cutting(
		&self,
		generation: &Option<Arc<str>>,
		tag: &Arc<str>,
		msn: u64,
		groups: &grid::Groups,
	) -> bool {
		self.listed.is_none_or(|listed| msn >= listed) && self.is_cutting(generation, tag, msn, groups)
	}
}

impl Rendition {
	/// The target established by a declared cadence or a completed first cut.
	///
	/// Before the first cut, use a non-mutating upper estimate for the shared
	/// `PART-HOLD-BACK`. This keeps sibling media playlists on one value without
	/// pinning the rendition's advertised `PART-TARGET` before its first cut.
	pub(crate) fn known_playlist_target(&self) -> Option<Duration> {
		let estimate = Duration::from_secs_f64(self.part_step().as_secs_f64() / 0.9);
		let (PartTarget::AtLeast(target) | PartTarget::Fixed(target)) =
			*self.part_target.lock().expect("part target lock poisoned");
		Some(target.max(estimate))
	}

	pub(crate) fn last_part(&self) -> Option<(u64, usize)> {
		let index = self.parts.read().clone();
		if index.resets != self.live.resets() || self.live.finished() {
			return None;
		}
		let edge = |index: &Index| index.edge().or_else(|| index.listed.map(|msn| (msn, 0)));
		// A replacement nobody requested yet indexes nothing, while its predecessor still leads.
		edge(&index).or_else(|| {
			self.lineage()
				.iter()
				.rev()
				.filter(|previous| !previous.live.finished())
				.find_map(|previous| {
					let index = previous.parts.read().clone();
					(index.resets == previous.live.resets()).then(|| edge(&index))?
				})
		})
	}

	/// The segments its predecessors still have open, each with its identity: the playlist keeps
	/// listing one until that predecessor lists or drops it.
	///
	/// Read before the rows, so a segment listed in between is found in either.
	pub(super) fn inherited_opens(&self) -> Vec<(Arc<Rendition>, segments::Open)> {
		let open = |previous: Arc<Rendition>| {
			let window = previous.live.window();
			let open = window.open.filter(|_| !window.closed)?;
			Some((previous, open))
		};
		self.lineage().into_iter().filter_map(open).collect()
	}

	/// What a predecessor's index holds of the segment `key` names.
	fn inherited_entry(&self, key: &FetchKey) -> Option<Entry> {
		self.lineage().iter().find_map(|previous| {
			let index = previous.parts.read().clone();
			(index.resets == previous.live.resets())
				.then(|| index.entry(&key.0, &key.1, key.2, key.3).cloned())
				.flatten()
		})
	}

	pub(crate) fn ended(&self) -> bool {
		self.live.finished()
	}

	pub(crate) fn resets(&self) -> u64 {
		self.live.resets()
	}

	/// Poll until a finished window's last segment is cut, whose bytes may arrive after the end of
	/// the track. A player never reloads the final playlist, so it must list that segment's parts.
	/// Those bytes may also never arrive, so the caller bounds the wait.
	#[kio::wrapper]
	pub(crate) fn poll_last_cut(&self, waiter: &kio::Waiter) -> Poll<()> {
		// A failure changes the window, and a takeover closes the index.
		self.live.observe(waiter);
		// Without an index still following the window, or a clean end, nothing more is cut.
		let followed = self.watcher.lock().expect("watcher lock poisoned").parts.is_some();
		let window = self.live.window();
		if !followed || !window.ended {
			return Poll::Ready(());
		}
		self.parts
			.poll_ref(waiter, |index| match index.resets == window.resets && index.finished {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(|_| ())
	}

	/// RFC 8216bis 6.2.5.2. A newer part also satisfies the wait, including part zero
	/// after a request beyond the final part of a parent. False means too far ahead.
	#[kio::wrapper]
	pub(crate) fn poll_reload(&self, waiter: &kio::Waiter, reload: Option<(u64, Option<usize>, u64)>) -> Poll<bool> {
		self.poll_media(waiter);
		if self.live.finished() || self.media.refusal().is_some() || self.media.is_minted() {
			return Poll::Ready(true);
		}
		if self.live.poll_closed(waiter).is_ready() {
			return Poll::Ready(true);
		}
		let resets = self.live.resets();
		// A reset releases an old blocking reload. Treat its stale directives as a fresh
		// playlist request so the current row is complete before rendering.
		let reload = reload.filter(|(_, _, reset)| *reset == resets);
		let plain_row = if reload.is_none() {
			let mut window = self.live.window();
			let inherited = self.playlist_rows(&mut window.segments);
			window
				.segments
				.last()
				.cloned()
				.or_else(|| inherited.last().map(|(_, row)| row.clone()))
		} else {
			None
		};
		let result = self.parts.poll_ref(waiter, |index| {
			if resets != index.resets {
				return Poll::Pending;
			}
			if index.finished {
				return Poll::Ready(true);
			}
			let Some(last) = index.listed else { return Poll::Pending };
			// A plain GET must have a complete listed row to render an EXTINF. Match the
			// current row's full key so an old generation's cut cannot satisfy a new URL.
			if let Some(row) = &plain_row
				&& !row.stop && matches!(
				index.entry(&self.generation(), &row.tag, row.segment, row.groups.first()),
				None | Some(Entry::Cutting(_))
			) {
				return Poll::Pending;
			}
			if index.is_cutting_msn(last, index.open) {
				return Poll::Pending;
			}
			// The open segment maps the init of whichever identity has it open.
			if reload.is_some_and(|(msn, _, _)| Some(msn) == index.open) {
				let opens = self.inherited_opens();
				let inherited = opens.iter().find(|(_, open)| Some(open.segment) == index.open);
				let owner = inherited.map_or(self, |(owner, _)| &**owner);
				if owner.built_init(&owner.run()).is_none() {
					return Poll::Pending;
				}
			}
			let Some((msn, part, _)) = reload else {
				return Poll::Ready(true);
			};
			if msn > last.saturating_add(2) && index.caught_up {
				return Poll::Ready(false);
			}
			if last > msn {
				return Poll::Ready(true);
			}
			match part {
				None if last == msn => return Poll::Ready(true),
				Some(n) => {
					let edge = index.edge();
					if edge.is_some_and(|at| at >= (msn, n)) {
						return Poll::Ready(true);
					}
					let Some(current) = edge.filter(|at| at.0 == msn).map(|at| at.1) else {
						return Poll::Pending;
					};
					let target = self.part_target().unwrap_or_else(|| self.part_step());
					let future = (Duration::from_secs(self.target_duration).as_secs_f64() / target.as_secs_f64()).ceil()
						as usize;
					if n > current.saturating_add(future.max(1)) {
						return Poll::Ready(false);
					}
				}
				_ => {}
			}
			Poll::Pending
		});
		result.map(|answer| answer.unwrap_or(true))
	}
}

pub(super) struct Watch {
	rendition: Weak<Rendition>,
	// A completed cursor releases the media. Keep its terminal status in the index
	// so another segment advancing never retries a failed fetch.
	readers: HashMap<FetchKey, segments::Parts>,
}

impl Watch {
	pub(super) fn new(rendition: &Arc<Rendition>) -> Self {
		Self {
			rendition: Arc::downgrade(rendition),
			readers: HashMap::new(),
		}
	}

	fn advance(
		&mut self,
		rendition: &Arc<Rendition>,
		waiter: &kio::Waiter,
		key: &FetchKey,
		previous: Option<Entry>,
		inherited: Option<Entry>,
	) -> Entry {
		// How a predecessor's cut ended needs no media, which may be gone from the cache.
		if let Some(ended @ (Entry::Whole(_) | Entry::Unavailable)) = inherited {
			return ended;
		}
		let mut parts = match previous {
			Some(Entry::Cutting(parts)) => parts,
			Some(done) => return done,
			None => {
				let id = segments::Id {
					generation: key.0.as_deref().map(str::to_owned),
					tag: key.1.to_string(),
					at: segments::At::Sequence(key.2),
				};
				let Ok(Some(reader)) = rendition.parts_unmetered(&id) else {
					return Entry::Unavailable;
				};
				self.readers.insert(key.clone(), reader);
				Vec::new()
			}
		};
		let Some(reader) = self.readers.get_mut(key) else {
			return Entry::Unavailable;
		};
		// Parts it already listed stay listed while this reader catches up. Every reader cuts the
		// same ones, so this one goes on after them.
		if let Some(Entry::Cutting(ahead)) = inherited
			&& ahead.len() > parts.len()
		{
			reader.resume(ahead.len());
			parts = ahead;
		}
		loop {
			match reader.poll_cut(waiter) {
				Poll::Ready(Ok(Cutting::Part(part))) => {
					// A publisher can keep a single GOP open forever. Apply the same
					// per-millisecond work budget as for groups. Never keep driving an
					// oversized cut.
					if parts.len() as u64 >= rendition.max_groups() {
						return Entry::Unavailable;
					}
					let part = Part {
						duration: part.duration,
						independent: part.independent,
						length: part.bytes.len() as u64,
						tag: None,
					};
					parts.push(part);
				}
				Poll::Ready(Ok(Cutting::Whole(_))) => {
					return Entry::Whole(parts.into());
				}
				Poll::Ready(Ok(Cutting::Unavailable) | Err(_)) => {
					return Entry::Unavailable;
				}
				Poll::Pending => return Entry::Cutting(parts),
			}
		}
	}
}

impl kio::Task for Watch {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let Some(rendition) = self.rendition.upgrade() else {
			return Poll::Ready(());
		};
		rendition.live.observe(waiter);
		for previous in rendition.lineage() {
			previous.live.observe(waiter);
			let _ = previous.parts.poll_ref(waiter, |_| Poll::<()>::Pending);
		}
		let generation = rendition.generation();
		let mut window = rendition.live.window();
		let opens = rendition.inherited_opens();
		let inherited = rendition.playlist_rows(&mut window.segments);
		let rows: Vec<_> = inherited
			.iter()
			.map(|(_, row)| row)
			.chain(window.segments.iter())
			.collect();
		let prior = rendition.parts.read().clone();
		if prior.resets != window.resets {
			self.readers.clear();
		}
		let mut next = Index {
			resets: window.resets,
			finished: false,
			caught_up: rendition.caught_up(window.resets),
			open: None,
			..Index::default()
		};
		let mut wanted = Vec::new();
		// Parts stay listed for three target durations, half what a delta update never skips.
		let boundary = Duration::from_secs(rendition.target_duration.saturating_mul(3));
		let recent = recent(boundary, rows.iter().rev().map(|row| row.duration));
		for row in rows.iter().rev().take(recent) {
			if !row.stop {
				let key = (generation.clone(), row.tag.clone(), row.segment, row.groups.first());
				wanted.push((key, row.original.clone()));
			}
		}
		wanted.reverse();
		let last = rows.last().map(|row| row.segment);
		let open = window
			.open
			.iter()
			.chain(opens.iter().map(|(_, open)| open))
			.find(|open| last.and_then(|last| last.checked_add(1)) == Some(open.segment))
			.filter(|_| !window.ended);
		if let Some(open) = open {
			next.open = Some(open.segment);
			let key = (generation.clone(), open.tag.clone(), open.segment, open.groups.first());
			wanted.push((key, None));
		}
		for (key, original) in wanted {
			// A relabel changes no bytes, so a whole cut keeps its parts even once its media is gone.
			// One still cutting starts over, as its reader is keyed by the old label.
			let relabeled = || {
				prior
					.entry(&key.0, &key.1, key.2, key.3)
					.filter(|entry| matches!(entry, Entry::Whole(_)))
			};
			let previous = prior
				.cuts
				.get(&key)
				.or_else(relabeled)
				.filter(|_| prior.resets == window.resets)
				.cloned();
			let inherited = rendition.inherited_entry(&key).or_else(|| {
				// Cut short, it keeps the parts listed while it was open at the URL that still serves them.
				let tag = original?;
				let key = (key.0.clone(), tag.clone(), key.2, key.3);
				let own = prior.entry(&key.0, &key.1, key.2, key.3);
				let own = own.filter(|_| prior.resets == window.resets).cloned();
				let Entry::Cutting(mut parts) = own.or_else(|| rendition.inherited_entry(&key))? else {
					return None;
				};
				for part in &mut parts {
					part.tag = Some(tag.clone());
				}
				Some(Entry::Cutting(parts))
			});
			let mut entry = self.advance(&rendition, waiter, &key, previous, inherited.clone());
			// The predecessor still cuts its open segment from groups it read before they were gone.
			if entry == Entry::Unavailable
				&& next.open == Some(key.2)
				&& let Some(cutting @ Entry::Cutting(_)) = inherited
			{
				entry = cutting;
			}
			if let Some(first) = entry.parts().first()
				&& first.duration >= rendition.part_step()
			{
				let mut target = rendition.part_target.lock().expect("part target lock poisoned");
				target.fix(first.duration);
			}
			next.cuts.insert(key, entry);
		}
		next.listed = last;
		self.readers
			.retain(|key, _| matches!(next.cuts.get(key), Some(Entry::Cutting(_))));
		next.finished = window.ended && self.readers.is_empty();
		// Nothing indexes a closed window again, and a relabel keeps its rows, so publish regardless.
		if (window.closed || rendition.generation() == generation) && rendition.live.resets() == window.resets {
			let mut published = rendition.parts.write_any();
			if Arc::ptr_eq(&published, &prior) && **published != next {
				*published = Arc::new(next);
			}
		}
		if window.closed && self.readers.is_empty() {
			Poll::Ready(())
		} else {
			Poll::Pending
		}
	}
}
