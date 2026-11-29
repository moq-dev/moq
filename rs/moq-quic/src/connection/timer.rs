use crate::Instant;

/// A timer of the whole connection
///
/// Each path runs its own [`PathTimer`]s besides.
#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq)]
pub(crate) enum Timer {
	/// When to close the connection after no activity on any path
	///
	/// Handled ahead of every path's timers, so a connection that idled out stops every timer
	/// before loss detection spends a probe or a congestion response on it.
	Idle = 0,
	/// When the close timer expires, the connection has been gracefully terminated.
	Close = 1,
	/// When keys are discarded because they should not be needed anymore
	KeyDiscard = 2,
	/// When pacing will allow us to send a packet
	Pacing = 3,
	/// When to invalidate old CID and proactively push new one via NEW_CONNECTION_ID frame
	PushNewCid = 4,
	/// When a [`KeepAlive`](super::KeepAlive) marks the unheard peer stale
	Stale = 5,
	/// When a [`KeepAlive`](super::KeepAlive) closes on the unheard peer
	Silent = 6,
	/// When the send rate cap allows the keep-alive probe it held back, apart from
	/// [`Self::Pacing`], which a later send in the same transmit would move
	KeepAliveProbe = 7,
}

impl Timer {
	pub(crate) const VALUES: [Self; 8] = [
		Self::Idle,
		Self::Close,
		Self::KeyDiscard,
		Self::Pacing,
		Self::PushNewCid,
		Self::Stale,
		Self::Silent,
		Self::KeepAliveProbe,
	];
}

/// A timer of one path
#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq)]
pub(crate) enum PathTimer {
	/// When to send an ack-eliciting probe packet or declare unacked packets lost
	LossDetection = 0,
	/// When to give up on validating the path's new address
	PathValidation = 1,
	/// When to send a `PING` frame to keep the path alive, or the keep-alive's probe
	KeepAlive = 2,
	/// When to send an immediate ACK if there are unacked ack-eliciting packets of the peer
	MaxAckDelay = 3,
	/// When to abandon a path of a multipath connection that heard nothing for the idle timeout
	Idle = 4,
	/// When to free an abandoned path, once the peer's late packets have had time to arrive
	Discard = 5,
}

impl PathTimer {
	pub(crate) const VALUES: [Self; 6] = [
		Self::LossDetection,
		Self::PathValidation,
		Self::KeepAlive,
		Self::MaxAckDelay,
		Self::Idle,
		Self::Discard,
	];
}

/// A table of data associated with each distinct kind of `Timer`
#[derive(Debug, Copy, Clone, Default)]
pub(crate) struct TimerTable {
	data: [Option<Instant>; Timer::VALUES.len()],
}

impl TimerTable {
	pub(super) fn set(&mut self, timer: Timer, time: Instant) {
		self.data[timer as usize] = Some(time);
	}

	pub(super) fn get(&self, timer: Timer) -> Option<Instant> {
		self.data[timer as usize]
	}

	pub(super) fn stop(&mut self, timer: Timer) {
		self.data[timer as usize] = None;
	}

	pub(super) fn next_timeout(&self) -> Option<Instant> {
		self.data.iter().filter_map(|&x| x).min()
	}

	pub(super) fn is_expired(&self, timer: Timer, after: Instant) -> bool {
		self.data[timer as usize].is_some_and(|x| x <= after)
	}
}

/// A table of data associated with each distinct kind of `PathTimer`
#[derive(Debug, Copy, Clone, Default)]
pub(crate) struct PathTimerTable {
	data: [Option<Instant>; PathTimer::VALUES.len()],
}

impl PathTimerTable {
	pub(super) fn set(&mut self, timer: PathTimer, time: Instant) {
		self.data[timer as usize] = Some(time);
	}

	pub(super) fn get(&self, timer: PathTimer) -> Option<Instant> {
		self.data[timer as usize]
	}

	pub(super) fn stop(&mut self, timer: PathTimer) {
		self.data[timer as usize] = None;
	}

	pub(super) fn next_timeout(&self) -> Option<Instant> {
		self.data.iter().filter_map(|&x| x).min()
	}

	pub(super) fn is_expired(&self, timer: PathTimer, after: Instant) -> bool {
		self.data[timer as usize].is_some_and(|x| x <= after)
	}
}
