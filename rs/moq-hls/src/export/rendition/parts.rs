//! How far a playlist lists, for the reloads that block on it and the reports naming it.

use std::task::Poll;

use super::Rendition;

/// The end of a rendition's playlist.
struct Edge {
	/// The newest listed segment.
	listed: Option<u64>,
	/// The newest part it lists, by segment and index.
	part: Option<(u64, usize)>,
}

impl Rendition {
	pub(crate) fn ended(&self) -> bool {
		self.live.finished()
	}

	pub(crate) fn resets(&self) -> u64 {
		self.live.resets()
	}

	/// What a playlist rendered now ends with, or `None` once the rendition failed.
	fn edge(&self) -> Option<Edge> {
		let run = self.run();
		let (snapshot, _) = self.snapshot_as(run.generation.clone(), true).ok()?;
		// Listed once the init its parts decode under is built (see `render_playlist`).
		let open = (snapshot.open.as_ref()).filter(|open| open.map.is_some() || self.built_init(&run).is_some());
		let last = |segment: u64, parts: usize| Some((segment, parts.checked_sub(1)?));
		Some(Edge {
			listed: snapshot.segments.last().map(|segment| segment.segment),
			part: open.and_then(|open| last(open.segment, open.parts.len())).or_else(|| {
				// A gap lists no part.
				let mut newest = snapshot.segments.iter().rev();
				newest.find_map(|segment| last(segment.segment, segment.parts.len()))
			}),
		})
	}

	/// The newest part listed, for a rendition report.
	pub(crate) fn last_part(&self) -> Option<(u64, usize)> {
		if self.live.finished() {
			return None;
		}
		self.edge()?.part
	}

	/// RFC 8216bis 6.2.5.2. A newer part also satisfies the wait, including part zero
	/// after a request beyond the final part of a parent. False means too far ahead.
	#[kio::wrapper]
	pub(crate) fn poll_reload(&self, waiter: &kio::Waiter, reload: Option<(u64, Option<usize>, u64)>) -> Poll<bool> {
		self.poll_media(waiter);
		self.live.observe(waiter);
		for previous in self.lineage() {
			previous.live.observe(waiter);
		}
		if self.live.finished() || self.media.refusal().is_some() || self.media.is_minted() {
			return Poll::Ready(true);
		}
		let resets = self.live.resets();
		let Some(edge) = self.edge() else {
			return Poll::Ready(true);
		};
		// A player that loads no parts needs a complete segment, whatever is open.
		let Some(last) = edge.listed else { return Poll::Pending };
		// A reset releases an old blocking reload, whose directives count from the window before.
		let Some((msn, part, _)) = reload.filter(|(_, _, reset)| *reset == resets) else {
			return Poll::Ready(true);
		};
		if msn > last.saturating_add(2) && self.live.caught_up(resets) {
			return Poll::Ready(false);
		}
		if last > msn {
			return Poll::Ready(true);
		}
		let Some(part) = part else {
			return match last == msn {
				true => Poll::Ready(true),
				false => Poll::Pending,
			};
		};
		if edge.part.is_some_and(|newest| newest >= (msn, part)) {
			return Poll::Ready(true);
		}
		if let Some((_, current)) = edge.part.filter(|(newest, _)| *newest == msn) {
			let ahead =
				f64::from(u32::try_from(self.target_duration).unwrap_or(u32::MAX)) / self.part_target().as_secs_f64();
			if part > current.saturating_add(ahead.ceil() as usize) {
				return Poll::Ready(false);
			}
		}
		Poll::Pending
	}
}
