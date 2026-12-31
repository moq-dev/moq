use moq_net::Timestamp;

/// The presentation window a config declares, half-open in [`timescale`](Self::timescale) units.
///
/// A track that finishes cleanly stays listed, with the bounds its config left open filled in from
/// what it wrote. See [`RenditionConfig::window`](super::RenditionConfig::window).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Window {
	/// Inclusive presentation start.
	pub start: Option<u64>,
	/// Exclusive presentation end.
	pub end: Option<u64>,
	/// Units per second for both bounds.
	pub timescale: u32,
}

impl Default for Window {
	/// Open at both ends, in milliseconds.
	fn default() -> Self {
		Self {
			start: None,
			end: None,
			timescale: 1_000,
		}
	}
}

impl Window {
	/// Whether a track that presented `span` has nothing outside the window.
	pub(super) fn holds(&self, span: Span) -> bool {
		let within = |at: Option<u64>, holds: &dyn Fn(Timestamp) -> bool| {
			at.is_none_or(|at| units(at, self.timescale).is_some_and(holds))
		};
		within(self.start, &|start| span.start.is_none_or(|at| !before(at, start)))
			&& within(self.end, &|end| span.end.is_some_and(|at| !before(end, at)))
	}

	/// Set the inclusive start (or clear it with `None`).
	pub fn with_start(mut self, start: impl Into<Option<u64>>) -> Self {
		self.start = start.into();
		self
	}

	/// Set the exclusive end (or clear it with `None`).
	pub fn with_end(mut self, end: impl Into<Option<u64>>) -> Self {
		self.end = end.into();
		self
	}

	/// Set the units per second both bounds count in.
	pub fn with_timescale(mut self, timescale: u32) -> Self {
		self.timescale = timescale;
		self
	}

	/// The exclusive end.
	pub(super) fn closes(&self) -> Option<Timestamp> {
		units(self.end?, self.timescale)
	}

	/// Fill the bounds left undeclared from a finished track's `span`, rounded outwards so the window
	/// covers it. `None` when nobody knows the end, which is never guessed.
	pub(super) fn close(mut self, span: Span) -> Option<Self> {
		let units = |at: Timestamp, up: bool| -> Option<u64> {
			let scale = u128::from(at.scale()?.as_u64());
			let units = u128::from(at.value()) * u128::from(self.timescale);
			let units = match up {
				true => units.div_ceil(scale),
				false => units / scale,
			};
			u64::try_from(units).ok()
		};
		let end = match self.end {
			Some(end) => end,
			None => units(span.end?, true)?.max(self.start.unwrap_or(0)),
		};
		if self.start.is_none() {
			// A barge-in may have ended the track before anything it wrote.
			self.start = span
				.start
				.and_then(|start| units(start, false))
				.map(|start| start.min(end));
		}
		self.end = Some(end);
		Some(self)
	}
}

/// `at` units of `1 / timescale` seconds.
fn units(at: u64, timescale: u32) -> Option<Timestamp> {
	Timestamp::new(at, moq_net::Timescale::new(timescale.into()).ok()?).ok()
}

/// The media an export reading a rendition with a [`Window`] leaves out.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Clip {
	pub start: Option<Timestamp>,
	pub end: Option<Timestamp>,
}

impl Clip {
	pub fn of<C: super::RenditionConfig<()>>(config: &C) -> Self {
		let window = config.window().unwrap_or_default();
		let bound = |at: Option<u64>| at.and_then(|at| units(at, window.timescale));
		Self {
			start: bound(window.start),
			end: bound(window.end),
		}
	}

	/// Cut the interval from `start` to `end` to the window, returning whether any of it is left.
	pub fn intersect(&self, start: &mut Timestamp, end: &mut Timestamp) -> bool {
		let onto = |bound: Timestamp, at: &Timestamp| at.scale().and_then(|scale| bound.convert(scale).ok());
		if let Some(bound) = self.start.filter(|bound| before(*start, *bound)) {
			*start = onto(bound, start).unwrap_or(*start);
		}
		if let Some(bound) = self.end.filter(|bound| before(*bound, *end)) {
			*end = onto(bound, end).unwrap_or(*end);
		}
		before(*start, *end)
	}

	/// Whether something presenting at `at` is before the window.
	pub fn precedes(&self, at: Timestamp) -> bool {
		self.start.is_some_and(|start| before(at, start))
	}

	/// Whether something ending at `end` runs past the window.
	pub fn cuts(&self, end: Timestamp) -> bool {
		self.end.is_some_and(|bound| before(bound, end))
	}

	/// Whether something presenting at `at` is past the window.
	pub fn passes(&self, at: Timestamp) -> bool {
		self.end.is_some_and(|end| !before(at, end) && at.scale().is_some())
	}
}

/// Which renditions of one kind an export without windows of its own lists, given the ones it could.
///
/// A finished rendition stays until a live one, which declares no end, replaces it: a late reader
/// still finds the last tracks. One with a single bound is left out, rather than played outside it.
pub(crate) fn unwindowed<'a, C: super::RenditionConfig<()>>(mut configs: impl Iterator<Item = &'a C>) -> Unwindowed {
	Unwindowed {
		live: configs.any(|config| config.window().is_none_or(|window| window.end.is_none())),
	}
}

/// See [`unwindowed`].
pub(crate) struct Unwindowed {
	live: bool,
}

impl Unwindowed {
	/// Whether the export lists `config`.
	pub fn lists<C: super::RenditionConfig<()>>(&self, config: &C) -> bool {
		config.window().is_none_or(|window| match (window.start, window.end) {
			(None, None) => true,
			(Some(_), Some(_)) => !self.live,
			_ => false,
		})
	}
}

/// What a finished track presented: its first frame's timestamp and its last frame's exclusive end,
/// as far as the source declared them.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Span {
	pub start: Option<Timestamp>,
	pub end: Option<Timestamp>,
}

/// Follows a track's [`Span`] as it is written.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Reach {
	start: Option<Timestamp>,
	/// The furthest point presented.
	reach: Option<Timestamp>,
	/// Whether something is known to end at `reach`, rather than only start there.
	ends: bool,
}

impl Reach {
	/// Note a frame presented at `at`, for `duration` when its source says.
	pub fn frame(&mut self, at: Timestamp, duration: Option<Timestamp>) {
		if self.start.is_none_or(|start| before(at, start)) {
			self.start = Some(at);
		}
		let end = duration
			.filter(|duration| !duration.is_zero())
			.and_then(|duration| add(at, duration));
		self.raise(end.unwrap_or(at), end.is_some());
	}

	/// Note that what was written ends at `end`, once that is past every frame.
	pub fn end(&mut self, end: Timestamp) {
		if self.reach.is_some_and(|reach| before(reach, end)) {
			self.raise(end, true);
		}
	}

	/// Validate and record an explicit exclusive end.
	///
	/// An endpoint must be strictly past a frame that only presents at the furthest point.
	/// Equality is valid when a duration or an earlier cut already established that point as an
	/// exclusive end. An empty reach has no bound to validate.
	pub fn finish(&mut self, end: Timestamp) -> crate::Result<()> {
		if let Some(reach) = self.reach
			&& (before(end, reach) || (!before(reach, end) && !self.ends))
		{
			return Err(crate::container::InvalidEnd.into());
		}
		self.end(end);
		Ok(())
	}

	/// Note what else its source presented, which lasts until the later of the two.
	pub fn merge(&mut self, other: &Self) {
		if let Some(start) = other.start
			&& self.start.is_none_or(|own| before(start, own))
		{
			self.start = Some(start);
		}
		if let Some(reach) = other.reach {
			self.raise(reach, other.ends);
		}
	}

	/// Without an end of its own, take that of everything the `source` presented.
	pub fn until(&mut self, source: &Self) {
		if !self.ends
			&& let Some(end) = source.span().end
		{
			self.end(end);
		}
	}

	/// Something reaches `at`, and either `ends` or only starts there. What starts there outlasts
	/// what ends there, whichever is noted first.
	fn raise(&mut self, at: Timestamp, ends: bool) {
		match self.reach {
			Some(reach) if before(at, reach) => {}
			Some(reach) if !before(reach, at) => self.ends &= ends,
			_ => (self.reach, self.ends) = (Some(at), ends),
		}
	}

	pub fn span(&self) -> Span {
		Span {
			start: self.start,
			end: self.reach.filter(|_| self.ends),
		}
	}
}

/// Whether `left` presents before `right`, exactly; false when either is unscaled.
fn before(left: Timestamp, right: Timestamp) -> bool {
	let (Some(left_scale), Some(right_scale)) = (left.scale(), right.scale()) else {
		return false;
	};
	u128::from(left.value()) * u128::from(right_scale.as_u64())
		< u128::from(right.value()) * u128::from(left_scale.as_u64())
}

/// `at + duration`, exactly, so an explicit end is held to the whole duration: in their least common
/// scale, or in lowest terms when too large for that. One too large for either rounds up in the finer
/// of their scales.
fn add(at: Timestamp, duration: Timestamp) -> Option<Timestamp> {
	let (left, right) = (u128::from(at.scale()?.as_u64()), u128::from(duration.scale()?.as_u64()));
	let gcd = crate::container::gcd;
	let common = left / gcd(left, right) * right;
	// Each factor is at most the other scale, so neither product passes 2^123.
	let sum = u128::from(at.value()) * (common / left) + u128::from(duration.value()) * (common / right);
	let new =
		|value: u128, scale: u128| Timestamp::from_scale(u64::try_from(value).ok()?, u64::try_from(scale).ok()?).ok();
	let finer = left.max(right);
	new(sum, common)
		.or_else(|| {
			let shared = gcd(sum, common);
			new(sum / shared, common / shared)
		})
		.or_else(|| new(sum.div_ceil(common / finer), finer))
}

#[cfg(test)]
mod test;
