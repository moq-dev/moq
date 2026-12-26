use std::collections::VecDeque;

use hang::catalog::VideoConfig;

/// The reorder depth `config` declares, or `None` when it declares none.
///
/// Refuses a depth its codec and level cannot reach, so a declared clock never holds more frames
/// than a conforming decoder's picture buffer.
pub(crate) fn depth(config: &VideoConfig) -> crate::Result<Option<usize>> {
	let Some(reorder) = config.reorder else {
		return Ok(None);
	};
	let max = crate::codec::video::max_reorder(config);
	if u32::from(reorder) > max {
		return Err(ReorderError::Depth {
			reorder,
			max,
			codec: config.codec.to_string(),
		}
		.into());
	}
	Ok(Some(usize::from(reorder)))
}

/// The lower bound on a group's leading decode times.
#[derive(Clone, Copy)]
pub(crate) enum Floor {
	/// The first tick available on this timeline.
	At(i128),
	/// The preceding stream can still advance, so leave only one tick per leading frame.
	Pending,
}

/// One group's decode clock, at its rendition's declared reorder depth.
///
/// The n-th frame of a group in decode order decodes at the group's (n - depth)-th presentation
/// slot. Once the group's first depth + 1 frames are read, no frame still to come can be presented
/// below the earliest of them, so from then on each frame is released as it is read: it takes the
/// least slot not yet taken, which a later frame could undercut only by following more than depth
/// frames in presentation order. A tick is the caller's timescale, the finest its container
/// writes: 90 kHz for MPEG-TS, 1 ms for FLV.
///
/// The first depth frames decode a step apart up to that earliest slot ([`Self::step`]), the
/// stream's frame period where the groups before show it, so a receiver decodes them at frame
/// rate rather than all at once, and a DTS can fall before the timeline's zero. The step depends
/// only on the presentation slots released, never the catalog's framerate, so exports that join
/// one stream apart agree on every DTS from the second full group both read.
///
/// Distinct source timestamps can round onto one tick. A frame then moves up to the tick after
/// every frame presented before it, so each keeps its own presentation slot and order; exact ties
/// take successive free ticks in decode order.
///
/// A frame reordered deeper than declared fails rather than move the timeline.
pub(crate) struct DeclaredClock<T> {
	depth: usize,
	/// The group's earliest PTS, once enough frames are read that none to come can precede it.
	earliest: Option<u64>,
	/// Frames still to be released that decode before [`Self::earliest`].
	leading: usize,
	/// Frames read but not yet released, in decode order, with their PTS.
	held: VecDeque<(T, u64)>,
	/// Presentation slots not yet taken, ascending.
	slots: Vec<u64>,
	/// The largest depth + 1 PTS read, ascending, with their source timestamps in nanoseconds:
	/// all a deeper reorder or a tie is checked against.
	highest: Vec<(u64, u128)>,
	/// The last DTS released.
	last: Option<i128>,
	/// A flush fixed the group's earliest slot before enough frames were read to know it, so a
	/// later frame of the group may present below it.
	forced: bool,
	/// The leading frames' spacing, once [`Self::earliest`] is known.
	step: u64,
	/// The previous group's last DTS, which this group's leading frames decode after, unless the
	/// timeline restarted since.
	prior_dts: Option<i128>,
	/// The previous group's least step between presentation slots, if it released two.
	prior_step: Option<u64>,
	/// The least DTS the caller can carry, for the leading frames to fit above.
	floor: Option<Floor>,
	/// The last presentation slot released.
	last_slot: Option<u64>,
	/// The least step between the presentation slots released.
	slot_step: Option<u64>,
}

impl<T> DeclaredClock<T> {
	/// A clock for one group of a rendition reordering at most `depth` frames, from [`depth`].
	pub(crate) fn new(depth: usize) -> Self {
		Self {
			depth,
			earliest: None,
			leading: depth,
			held: VecDeque::new(),
			slots: Vec::new(),
			highest: Vec::new(),
			last: None,
			forced: false,
			step: 1,
			prior_dts: None,
			prior_step: None,
			floor: None,
			last_slot: None,
			slot_step: None,
		}
	}

	/// The clock for the next group, at the depth its rendition declares, spacing its leading
	/// frames by this group's cadence. The group must be fully released.
	pub(crate) fn next(self, depth: usize) -> Self {
		debug_assert!(self.held.is_empty(), "the group is fully released");
		match self.last {
			Some(last) => Self {
				prior_dts: Some(last),
				// A group that released one slot shows no cadence, and its last DTS may be a
				// leading one, so an older cadence could cross it.
				prior_step: self.slot_step,
				..Self::new(depth)
			},
			// A clock restarted at the group's start released nothing of its own.
			None => Self {
				prior_dts: self.prior_dts,
				prior_step: self.prior_step,
				..Self::new(depth)
			},
		}
	}

	/// The clock for a group starting after `prior`'s, at `depth`.
	pub(crate) fn after(prior: Option<Self>, depth: usize) -> Self {
		match prior {
			Some(prior) => prior.next(depth),
			None => Self::new(depth),
		}
	}

	/// Restart the clock at the same declared depth on a new timeline, keeping the cadence.
	pub(crate) fn restart(self) -> Self {
		Self {
			prior_step: self.slot_step.or(self.prior_step),
			..Self::new(self.depth)
		}
	}

	/// Constrain the leading frames before releasing the first one.
	pub(crate) fn floor(&mut self, floor: Floor) {
		self.floor = Some(floor);
	}

	/// The spacing of the leading frames before the earliest slot.
	///
	/// After a group, the leading frames step at its cadence, narrowed so all of them fit after its
	/// last DTS: depth steps of `gap / (depth + 1)` stay strictly below the gap, so DTS never steps
	/// back across groups however the frame period changes, and a stall between groups never
	/// stretches them. A group that showed no cadence leaves a tick, so exports that read it
	/// differently agree again from the next group. With no group before on this timeline, the
	/// cadence of the one before the restart, or else the least step between the frames held.
	/// A gap that leaves no tick per leading frame is a step back the source never marked, which
	/// restarts the timeline.
	fn step(&mut self, earliest: u64) -> u64 {
		let depth = self.depth as i128;
		if let Some(prior) = self.prior_dts
			&& i128::from(earliest) - prior <= depth
		{
			self.prior_dts = None;
		}
		let step = match (self.prior_dts, self.prior_step) {
			(Some(prior), Some(cadence)) => {
				let fit = (i128::from(earliest) - prior) / (depth + 1);
				u64::try_from(fit).unwrap_or(u64::MAX).min(cadence)
			}
			(Some(_), None) => 1,
			(None, Some(cadence)) => cadence,
			(None, None) => (self.slots.windows(2))
				.map(|pair| pair[1] - pair[0])
				.filter(|&step| step > 0)
				.min()
				.unwrap_or(1),
		};
		let step = match self.floor {
			Some(Floor::Pending) => 1,
			Some(Floor::At(floor)) if depth > 0 => {
				let fit = (i128::from(earliest) - floor) / depth;
				u64::try_from(fit).unwrap_or(0).min(step)
			}
			_ => step,
		};
		step.max(1)
	}

	/// Whether a flush fixed the group's earliest slot before enough frames were read to know it,
	/// so the rest of the group may no longer fit the clock.
	pub(crate) fn forced(&self) -> bool {
		self.forced
	}

	/// A complete fetched group can show cadence even when all its frames
	/// decoded before the first slot. A live flush cannot assume the same.
	pub(crate) fn finish_cadence(&mut self) -> Option<u64> {
		debug_assert!(self.held.is_empty());
		if self.slot_step.is_none() {
			// With at most one slot released, highest still holds the whole group.
			self.slot_step = self.highest.windows(2).map(|pair| pair[1].0 - pair[0].0).min();
		}
		self.cadence()
	}

	/// Observed presentation spacing for estimating a group tail without a successor.
	pub(crate) fn cadence(&self) -> Option<u64> {
		self.slot_step.or(self.prior_step)
	}

	/// The last presentation slot seen, including any tick added to resolve a tie.
	pub(crate) fn latest(&self) -> Option<u64> {
		self.highest.last().map(|&(tick, _)| tick)
	}

	/// The frame held longest, the next in decode order.
	pub(crate) fn front(&self) -> Option<&T> {
		self.held.front().map(|(item, _)| item)
	}

	/// The newest frame still waiting for its decode slot.
	pub(crate) fn last_mut(&mut self) -> Option<&mut T> {
		self.held.back_mut().map(|(item, _)| item)
	}

	/// How many frames are held.
	pub(crate) fn len(&self) -> usize {
		self.held.len()
	}

	/// Whether a frame presented at `pts` would follow more than the depth frames read before it
	/// in presentation order, which [`Self::push`] refuses.
	pub(crate) fn reorders_past(&self, pts: u64) -> bool {
		self.highest.len() - self.highest.partition_point(|&(prior, _)| prior <= pts) > self.depth
	}

	/// Hold the group's next frame in decode order, presented at `pts` ticks, read from `source`.
	pub(crate) fn push(&mut self, item: T, pts: u64, source: moq_net::Timestamp) -> crate::Result<()> {
		if self.held.len() > self.depth {
			return Err(ReorderError::Undrained.into());
		}
		let source = source.as_nanos()?;
		// Only `highest` matters: a frame below all of it reorders past the depth.
		let mut pts = pts;
		for &(tick, prior) in &self.highest {
			if prior <= source && tick >= pts {
				pts = tick.checked_add(1).ok_or(ReorderError::Tie)?;
			}
		}
		if (self.highest.iter()).any(|&(tick, prior)| prior > source && tick <= pts) {
			return Err(ReorderError::Tie.into());
		}
		if self.reorders_past(pts) {
			return Err(ReorderError::Reordered(self.depth).into());
		}
		let at = self.highest.partition_point(|&(prior, _)| prior <= pts);
		self.highest.insert(at, (pts, source));
		if self.highest.len() > self.depth + 1 {
			self.highest.remove(0);
		}
		let at = self.slots.partition_point(|&slot| slot <= pts);
		self.slots.insert(at, pts);
		self.held.push_back((item, pts));
		Ok(())
	}

	/// The next frame with its DTS in signed ticks and its PTS, past the tick it was pushed at if a
	/// tie moved it, once the group's earliest slot is known, or at once when `flush` because the
	/// group ended.
	pub(crate) fn pop(&mut self, flush: bool) -> crate::Result<Option<(T, i128, u64)>> {
		if self.held.is_empty() || (self.earliest.is_none() && !flush && self.held.len() <= self.depth) {
			return Ok(None);
		}
		if self.earliest.is_none() && self.held.len() <= self.depth {
			self.forced = true;
		}
		let earliest = match self.earliest {
			Some(earliest) => earliest,
			None => {
				let earliest = self.slots[0];
				self.step = self.step(earliest);
				*self.earliest.insert(earliest)
			}
		};
		let dts = match self.leading {
			0 => {
				let slot = self.slots.remove(0);
				// A forced group's later frame can take a slot below the last.
				if let Some(step) = (self.last_slot.replace(slot)).and_then(|last| slot.checked_sub(last)) {
					self.slot_step = Some(self.slot_step.map_or(step, |least| least.min(step)));
				}
				i128::from(slot)
			}
			leading => {
				self.leading -= 1;
				i128::from(earliest) - leading as i128 * i128::from(self.step)
			}
		};
		let (item, pts) = self.held.pop_front().expect("the held queue is nonempty");
		if dts > i128::from(pts) || self.last.is_some_and(|last| dts <= last) {
			return Err(ReorderError::Presentation.into());
		}
		self.last = Some(dts);
		Ok(Some((item, dts, pts)))
	}
}

/// Video whose frames do not fit the reorder depth it declares, so no decode clock can be
/// authored for it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ReorderError {
	/// The declared depth is deeper than the codec and level allow.
	#[error("video reorder depth {reorder} exceeds the {max} that {codec} can reach")]
	Depth {
		/// The declared depth.
		reorder: u8,
		/// The deepest the codec and level allow.
		max: u32,
		/// The codec string.
		codec: String,
	},
	/// A sequence header declares a deeper reorder than the track already declared.
	#[error("video reorder depth {reorder} exceeds the {declared} the track declared")]
	Deepened {
		/// The depth the track declared.
		declared: u8,
		/// The deeper depth the sequence header declares.
		reorder: u8,
	},
	/// A frame presents earlier than the declared depth lets it.
	#[error("video reorders past its declared depth {0}")]
	Reordered(usize),
	/// The presentation slots leave no decode time at or before a frame's presentation.
	#[error("video presentation slots cannot author increasing DTS at or before PTS")]
	Presentation,
	/// A timestamp collision cannot be resolved in presentation order.
	#[error("video has no free tick in presentation order")]
	Tie,
	/// A frame was read before the clock released the ones ahead of it.
	#[error("the decode clock must be drained before reading another frame")]
	Undrained,
}

#[cfg(test)]
mod test;
