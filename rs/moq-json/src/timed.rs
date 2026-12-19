use moq_net::Timestamp;

/// A value read from a track, and its frame's timestamp.
///
/// Writes take the same pair as two arguments, `(value, at)`. On a timed track `at` is when the
/// value was captured. A new group must start after every previous frame. A timed refresh
/// occupies the tick after the last edit, so later edits must reach that tick and a new snapshot
/// must pass it. Choose a timescale fine enough to separate writes that may open groups.
/// A scale-less track has no time, so there it is [`Timestamp::unscaled`] at
/// a group key: a write that opens a group starts it at that key, which must pass every group the
/// track holds, as [`append_group`](moq_net::track::Producer::append_group) requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timed<P> {
	/// The value.
	pub value: P,

	/// The frame's timestamp: its capture time, or its group key on a scale-less track.
	pub at: Timestamp,
}

impl<P> Timed<P> {
	/// `value` at `at`.
	pub fn new(value: P, at: Timestamp) -> Self {
		Self { value, at }
	}
}
