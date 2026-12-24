//! When to probe a quiet peer, and when it counts as stale
//!
//! QUIC and QMux probe once the peer has been unheard for the probe interval (up to an eighth of it
//! early, see [`Jitter`]) and report it stale after two, so one late or lost probe doesn't.
//!
//! QUIC also needs proof that the peer hears us, which hearing it is not: an endpoint that only
//! acknowledges sends nothing the peer must answer. So the data path asks for an ACK once per
//! interval, on an ACK going out anyway where it can, and the peer is stale once two intervals pass
//! with sends outstanding and none acknowledged. A cut either way is found within three intervals of
//! the last proof. ACK progress restarts the two intervals even while older packets stay queued on a
//! congested path. Only the idle timeout closes a quiet peer.
//!
//! A peer advertising a shorter idle timeout than ours shortens the interval we probe at, never the
//! one it turns stale by, which comes from our own settings.

use crate::{Duration, Instant, Side};

#[derive(Clone, Copy, Debug)]
enum Outbound {
	/// Nothing ack-eliciting is unanswered on the data path; the peer heard us at `acked` or later
	Idle { acked: Instant },
	/// Something is, and went out, or was last followed by ACK progress, at `since`
	InFlight { since: Instant },
}

impl Outbound {
	/// The failed state of a stretch unanswered for too long by `now`
	fn unanswered(self, now: Instant, interval: Duration) -> Option<State> {
		match self {
			Self::InFlight { since } if now - since >= stale_after(interval) => Some(State::Unanswered { since }),
			_ => None,
		}
	}
}

#[derive(Debug)]
enum State {
	Live(Outbound),
	/// Stale for silence alone, which the next packet heard ends
	Unheard(Outbound),
	/// Stale for sends unanswered since then, which only an ACK of something sent later ends
	Unanswered {
		since: Instant,
	},
}

#[derive(Debug)]
pub(super) struct Liveness {
	pub(super) heard: Instant,
	state: State,
}

impl Liveness {
	pub(super) fn new(now: Instant) -> Self {
		Self {
			heard: now,
			state: State::Live(Outbound::Idle { acked: now }),
		}
	}

	pub(super) fn is_stale(&self) -> bool {
		!matches!(self.state, State::Live(_))
	}

	pub(super) fn stale_deadline(&self, interval: Duration) -> Option<Instant> {
		let State::Live(outbound) = self.state else { return None };
		let start = match outbound {
			Outbound::Idle { .. } => self.heard,
			Outbound::InFlight { since } => self.heard.min(since),
		};
		start.checked_add(stale_after(interval))
	}

	/// When the data path next owes a probe to prove the peer hears us, however much we hear: an
	/// interval after it last did, or after the unanswered stretch since began
	///
	/// Unjittered, leaving a peer that probes first the most room for its probe to arrive and draw
	/// ours along with its ACK.
	pub(super) fn outbound_due(&self, interval: Duration) -> Option<Instant> {
		let from = match self.state {
			State::Live(Outbound::Idle { acked }) | State::Unheard(Outbound::Idle { acked }) => acked,
			State::Live(Outbound::InFlight { since })
			| State::Unheard(Outbound::InFlight { since })
			| State::Unanswered { since } => since,
		};
		from.checked_add(interval)
	}

	/// Whether an ACK about to go out alone should carry the PING otherwise due by the end of the
	/// interval
	///
	/// From half of it on: a peer probing at the same interval does so up to an eighth early, so
	/// waiting for all of it would miss that probe's ACK and cost a round trip of our own. With
	/// inbound traffic at any steady spacing up to the interval, some ACK falls in the second half.
	pub(super) fn wants_proof(&self, now: Instant, interval: Duration) -> bool {
		matches!(self.state, State::Live(Outbound::Idle { acked }) | State::Unheard(Outbound::Idle { acked }) if now - acked >= interval / 2)
	}

	/// Start a stretch only once. Retransmissions and probe eviction leave it running.
	#[inline]
	pub(super) fn on_sent(&mut self, now: Instant) {
		if let State::Live(outbound @ Outbound::Idle { .. }) | State::Unheard(outbound @ Outbound::Idle { .. }) =
			&mut self.state
		{
			*outbound = Outbound::InFlight { since: now };
		}
	}

	pub(super) fn on_timeout(&mut self, now: Instant, interval: Duration) {
		if let State::Live(outbound) = self.state {
			self.state = outbound.unanswered(now, interval).unwrap_or(State::Unheard(outbound));
		}
	}

	/// A straggler can arrive after the outbound deadline while the stale timer is stopped.
	pub(super) fn on_heard(&mut self, now: Instant, interval: Duration) -> bool {
		let State::Unheard(outbound) = self.state else {
			return false;
		};
		self.state = outbound.unanswered(now, interval).unwrap_or(State::Live(outbound));
		!self.is_stale()
	}

	/// The peer proved it heard us at `heard_us` or later, acknowledging a packet on the path carrying
	/// data if `data_path`, which is left with ack-eliciting packets in flight if `remaining`. Returns
	/// whether that ended staleness.
	pub(super) fn on_ack_progress(
		&mut self,
		now: Instant,
		heard_us: Instant,
		data_path: bool,
		remaining: bool,
	) -> bool {
		let recovered = self.is_stale();
		let outbound = match self.state {
			// The peer heard us before any of this went unanswered, such as an ACK it first
			// acknowledges long after the path failed
			State::Live(Outbound::InFlight { since }) | State::Unheard(Outbound::InFlight { since })
				if heard_us < since =>
			{
				return false;
			}
			State::Unanswered { since } if heard_us < since => return false,
			// Another path's answers must not keep putting off the probe of an idle data path
			State::Live(idle @ Outbound::Idle { .. }) | State::Unheard(idle @ Outbound::Idle { .. }) if !data_path => {
				idle
			}
			State::Live(Outbound::Idle { acked }) | State::Unheard(Outbound::Idle { acked }) => Outbound::Idle {
				acked: acked.max(heard_us),
			},
			_ if remaining => Outbound::InFlight { since: now },
			_ => Outbound::Idle { acked: heard_us },
		};
		self.state = State::Live(outbound);
		recovered
	}
}

/// How many probe intervals the peer may go unheard before it counts as stale
const STALE_INTERVALS: u32 = 2;

/// The smallest idle timeout a QMux connection runs with, whatever the peer advertises
///
/// QMux has no probe timeout to floor it at, as QUIC does at three of them (RFC 9000 §10.1), so
/// a peer advertising a tiny idle timeout would otherwise set our probe rate. `@moq/qmux` floors
/// at the same value. A second keeps a 1 ms peer to a few probes a second.
pub(crate) const MUX_MIN_IDLE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the peer may go unheard before it counts as stale, probing every `interval`
pub(crate) fn stale_after(interval: Duration) -> Duration {
	interval.saturating_mul(STALE_INTERVALS)
}

/// How much earlier than the probe interval one connection probes
///
/// A shared stall leaves every idle connection last hearing its peer at the same instant, so on
/// a common interval their probes would fire in lockstep from then on. Each connection takes its
/// own share, and only ever probes early: the gap the idle timeout relies on already carries
/// the round trip and the peer's max_ack_delay on top of the interval, whichever side probes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Jitter(u64);

impl Jitter {
	/// The finest step, as a power-of-two share of the interval
	const SHIFT: u32 = 16;
	/// The most taken off the interval, an eighth of it
	const MAX: u64 = 1 << (Self::SHIFT - 3);

	/// The share for `side` of the connection whose client chose `initial_dst_cid`
	///
	/// Each side takes its own, so one of them keeps probing first: on a shared one, two idle ends
	/// that once probed at the same time would hear each other at the same time and do so forever.
	///
	/// That CID is random and already on the wire, so hashing it spreads
	/// connections without revealing anything or drawing from the connection's generator, whose
	/// later draws pick the packet numbers it skips.
	pub(crate) fn new(initial_dst_cid: &[u8], side: Side) -> Self {
		// FNV-1a, the side first so that every later byte spreads it
		let side = [u8::from(side.is_server())];
		let hash = side
			.iter()
			.chain(initial_dst_cid)
			.fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
				(hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
			});
		Self((hash >> 32) % (Self::MAX + 1))
	}

	/// QMux has no initial CID, so draw its share once from the thread RNG.
	pub(super) fn random() -> Self {
		use rand::RngExt;
		Self(crate::entropy::rng().random_range(0..=Self::MAX))
	}

	/// When to probe a peer unheard for `interval`
	///
	/// ACK progress rearms the probe, so this stays a shift and a multiply. An interval past
	/// `u64` nanoseconds, some 584 years, is capped there, which never fires either.
	#[inline]
	pub(crate) fn probe_after(self, interval: Duration) -> Duration {
		let nanos = u64::try_from(interval.as_nanos()).unwrap_or(u64::MAX);
		Duration::from_nanos(self.probe_nanos(nanos))
	}

	#[inline]
	fn probe_nanos(self, nanos: u64) -> u64 {
		nanos - (nanos >> Self::SHIFT) * self.0
	}
}

#[cfg(kani)]
mod proofs;
