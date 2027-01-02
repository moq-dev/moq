//! Idle timeout, keep-alive, and RTT probing
//!
//! A reliable transport has no acknowledgments to show the peer is alive, so the idle
//! deadline follows records. Receiving one always restarts it. Sending restarts it at most
//! once per receive (RFC 9000 §10.1): counting every send would let our own keep-alives
//! restart the deadline they exist to test, and a peer that went silent while its socket
//! still accepts writes would never be reclaimed.
//!
//! Keep-alive QX_PINGs go out up to an eighth of the probe interval early, so even a
//! one-way sender whose peer has nothing to say draws an answer before its deadline, and the
//! peer turns stale once unheard for twice the full interval our own settings give (see
//! [`keep_alive`]), even while the transport refuses writes: a peer that neither reads nor speaks is
//! no route to rely on. RTT probes go out on their own interval with the same jitter, since an
//! application that is busy talking is when latency matters and the keep-alive never fires. While
//! the transport refuses writes, the peer is evidently there but slow, so the idle close is deferred
//! by at most one more window.

use std::collections::VecDeque;

use crate::connection::keep_alive::{self, MUX_MIN_IDLE_TIMEOUT};
use crate::{Duration, Instant, transport};

/// The most unanswered probes tracked. A peer that answers retires them at once, so this
/// only fills against one that keeps the session busy while ignoring QX_PING.
const MAX_OUTSTANDING: usize = 64;

#[derive(Debug)]
pub(super) struct Timer {
	/// Fails the handshake if the peer's parameters have not arrived by then
	handshake: Option<Instant>,
	/// The negotiated idle timeout, floored at [`MUX_MIN_IDLE_TIMEOUT`], once the peer's
	/// parameters arrive
	idle: Option<Duration>,
	/// Our own idle timeout, under the same floor, which staleness derives from
	local_idle: Option<Duration>,
	jitter: keep_alive::Jitter,
	rtt_interval: Option<Duration>,
	/// Whether the peer's parameters arrived on a draft that carries QX_PING, so the peer is
	/// probed and can turn stale
	probing: bool,
	/// The configured PING interval; see [`Self::probe_interval`]
	ping_interval: Option<Duration>,
	/// The peer went unheard for [`keep_alive::stale_after`] [`Self::stale_interval`]
	stale: bool,

	last_recv: Instant,
	/// The send that last restarted the idle deadline
	send_reset: Instant,
	/// Whether a send may restart the deadline: a record arrived since the last one did
	send_credit: bool,
	last_ping: Instant,
	/// When the idle close began deferring for transport backpressure
	deferred: Option<Instant>,
	backpressured: bool,

	/// Probes sent and not yet answered, oldest first, with the time each was written
	outstanding: VecDeque<(u64, Instant)>,
	rtt: Option<Duration>,
	pub(super) rtt_window: crate::connection::RttWindow,
}

/// What [`Timer::poll`] found due
#[derive(Debug, Default)]
pub(super) struct Due {
	pub(super) handshake: bool,
	pub(super) idle: bool,
	pub(super) ping: bool,
	/// The peer just turned stale
	pub(super) stale: bool,
}

impl Timer {
	pub(super) fn new(handshake: Option<Duration>, ping_interval: Option<Duration>, now: Instant) -> Self {
		Self {
			handshake: handshake.map(|timeout| now.saturating_add(timeout)),
			idle: None,
			local_idle: None,
			jitter: keep_alive::Jitter::random(),
			rtt_interval: None,
			probing: false,
			ping_interval,
			stale: false,
			last_recv: now,
			send_reset: now,
			send_credit: true,
			last_ping: now,
			deferred: None,
			backpressured: false,
			outstanding: VecDeque::new(),
			rtt: None,
			rtt_window: Default::default(),
		}
	}

	/// Whether the peer went unheard for twice [`Self::stale_interval`]
	pub(super) fn is_stale(&self) -> bool {
		self.stale
	}

	/// Probe at `interval` from now on, if it is shorter than the idle timeout
	pub(super) fn set_ping_interval(&mut self, interval: Duration) {
		self.ping_interval = Some(interval);
	}

	/// Arm the idle timeout, keep-alive, and RTT probing once the peer's parameters arrive, with
	/// the negotiated idle timeout `idle` and our own `local_idle`; `probing` on a draft that carries QX_PING
	pub(super) fn established(
		&mut self,
		idle: Option<Duration>,
		local_idle: Option<Duration>,
		rtt_interval: Option<Duration>,
		probing: bool,
		now: Instant,
	) {
		self.handshake = None;
		// A peer can't set our probe rate with a tiny timeout; see `MUX_MIN_IDLE_TIMEOUT`.
		self.idle = idle.map(|idle| idle.max(MUX_MIN_IDLE_TIMEOUT));
		self.local_idle = local_idle.map(|idle| idle.max(MUX_MIN_IDLE_TIMEOUT));
		self.rtt_interval = rtt_interval.map(|every| self.jitter.probe_after(every));
		self.probing = probing;
		self.last_recv = now;
		self.send_reset = now;
		self.send_credit = true;
		self.last_ping = now;
	}

	/// A record arrived at `now`; returns whether that ended a stale stretch
	pub(super) fn on_recv(&mut self, now: Instant) -> bool {
		self.last_recv = now;
		self.send_credit = true;
		self.deferred = None;
		std::mem::take(&mut self.stale)
	}

	pub(super) fn on_send(&mut self, now: Instant) {
		if self.send_credit {
			self.send_reset = now;
			self.send_credit = false;
		}
	}

	pub(super) fn set_backpressured(&mut self, backpressured: bool) {
		self.backpressured = backpressured;
	}

	/// When the idle timeout next acts, a full window after the latest of the last receive, the
	/// send that restarted it, and the start of its deferral
	fn idle_at(&self) -> Option<Instant> {
		let since = self.last_recv.max(self.send_reset);
		let since = self.deferred.map_or(since, |deferred| since.max(deferred));
		Some(since.saturating_add(self.idle?))
	}

	/// The interval to probe an unheard peer at, once established on a draft that carries
	/// QX_PING: the configured one if it is shorter than the idle timeout, else one derived from
	/// that timeout, as QUIC does ([`transport::ping_interval`])
	///
	/// With neither an idle timeout nor a configured interval nothing probes, unlike QUIC, so a
	/// server that sleeps between messages stays asleep. The peer can only shorten it: never longer
	/// than [`Self::stale_interval`], or a healthy idle peer would turn stale before its probe.
	fn probe_interval(&self) -> Option<Duration> {
		let stale = self.stale_interval()?;
		Some(transport::ping_interval(self.ping_interval, self.idle).min(stale))
	}

	/// The interval the peer turns stale after twice of: [`Self::probe_interval`], but from our own
	/// idle timeout, so the peer's can speed up probing without deciding when it is stale
	fn stale_interval(&self) -> Option<Duration> {
		let wanted = self.idle.is_some() || self.ping_interval.is_some();
		(self.probing && wanted).then(|| transport::ping_interval(self.ping_interval, self.local_idle))
	}

	/// When the peer turns stale, unless it already is
	fn stale_at(&self) -> Option<Instant> {
		let interval = self.stale_interval().filter(|_| !self.stale)?;
		Some(self.last_recv.saturating_add(keep_alive::stale_after(interval)))
	}

	/// When to probe after the last record or ping, whichever came later
	fn probe_at(&self, interval: Duration) -> Instant {
		self.last_recv
			.max(self.last_ping)
			.saturating_add(self.jitter.probe_after(interval))
	}

	/// The next instant [`Self::poll`] has something to do
	pub(super) fn next(&self) -> Option<Instant> {
		let rtt = self.rtt_interval.map(|every| self.last_ping.saturating_add(every));
		let probe = self.probe_interval().map(|interval| self.probe_at(interval));
		[self.handshake, self.idle_at(), probe, rtt, self.stale_at()]
			.into_iter()
			.flatten()
			.min()
	}

	/// Act on every deadline reached by `now`, leaving [`Self::next`] later than `now` unless the
	/// handshake or idle timeout closes the connection
	pub(super) fn poll(&mut self, now: Instant) -> Due {
		let mut due = Due {
			handshake: self.handshake.is_some_and(|at| now >= at),
			..Due::default()
		};

		let probe = self
			.probe_interval()
			.is_some_and(|interval| now >= self.probe_at(interval));
		let rtt = self
			.rtt_interval
			.is_some_and(|every| now >= self.last_ping.saturating_add(every));
		if probe || rtt {
			// A ping cannot get past a stalled transport, and must not pile up behind it
			due.ping = !self.backpressured;
			self.last_ping = now;
		}
		if self.stale_at().is_some_and(|at| now >= at) {
			self.stale = true;
			due.stale = true;
		}

		if self.idle_at().is_some_and(|at| now >= at) {
			// Defer only once: a peer that died with our buffers full must not hang here forever
			match self.backpressured && self.deferred.is_none() {
				true => self.deferred = Some(now),
				false => due.idle = true,
			}
		}
		debug_assert!(
			due.handshake || due.idle || self.next().is_none_or(|at| at > now),
			"a handled deadline is still due"
		);
		due
	}

	/// Record a probe written at `now`
	pub(super) fn ping_sent(&mut self, seq: u64, now: Instant) {
		if self.outstanding.len() >= MAX_OUTSTANDING {
			self.outstanding.pop_front();
		}
		self.outstanding.push_back((seq, now));
	}

	/// Fold in the response to `seq` received at `now`
	///
	/// A responder may answer several requests with the largest sequence number, so this
	/// retires every request up to `seq` and measures from the newest of them: the one the
	/// peer had to receive before answering.
	pub(super) fn pong(&mut self, seq: u64, now: Instant) {
		let mut newest = None;
		while let Some(&(sent, at)) = self.outstanding.front() {
			if sent > seq {
				break;
			}
			newest = Some(at);
			self.outstanding.pop_front();
		}
		let Some(at) = newest else {
			return;
		};
		let sample = now.saturating_duration_since(at);
		self.rtt_window.observe(now, sample);
		self.rtt = Some(match self.rtt {
			// RFC 6298's smoothing
			Some(rtt) => (rtt * 7 + sample) / 8,
			None => sample,
		});
	}

	pub(super) fn rtt(&self) -> Option<Duration> {
		self.rtt
	}

	pub(super) fn last_seen(&self) -> Instant {
		self.last_recv.max(self.send_reset).max(self.last_ping)
	}
}
