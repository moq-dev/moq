//! Fixed session-outcome counters shared by embedders and relay metrics.

use super::{Path, Registry};
use kio::{Lock, Waiter, WaiterList};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
	collections::{HashMap, VecDeque},
	task::Poll,
};

/// The reason a session was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
// Explicit discriminants keep existing `as` values: `#[serde(other)]` must stay last.
pub enum RefusalKind {
	/// The admission decider could not answer.
	Unavailable = 1,
	/// The admission request cannot be decided.
	Request = 2,
	/// The grant covers none of the requested operations.
	Forbidden = 3,
	/// A membership proof was missing or invalid.
	Membership = 4,
	/// The verified credential expired before admission.
	Expired = 5,
	/// The credential or address is at its limit of live sessions.
	Limit = 6,
	/// The admission decider refused the session, or a kind this version does not know.
	#[serde(other)]
	Refused = 0,
}

impl RefusalKind {
	/// Every currently defined kind, in display order.
	pub const ALL: &'static [Self] = &[
		Self::Refused,
		Self::Unavailable,
		Self::Request,
		Self::Forbidden,
		Self::Membership,
		Self::Expired,
		Self::Limit,
	];
	/// The stable stats and metrics name.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Refused => "refused",
			Self::Unavailable => "unavailable",
			Self::Request => "request",
			Self::Forbidden => "forbidden",
			Self::Membership => "membership",
			Self::Expired => "expired",
			Self::Limit => "limit",
		}
	}
}

/// Sessions refused before admission, with one cumulative count per kind.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Refusals {
	/// The admission decider refused the session.
	pub refused: u64,
	/// The admission decider could not answer.
	pub unavailable: u64,
	/// The admission request cannot be decided.
	pub request: u64,
	/// The grant covers none of the requested operations.
	pub forbidden: u64,
	/// A membership proof was missing or invalid.
	pub membership: u64,
	/// The verified credential expired before admission.
	pub expired: u64,
	/// The credential or address is at its limit of live sessions.
	pub limit: u64,
}

impl Refusals {
	/// The cumulative count for this kind.
	pub fn count(&self, kind: RefusalKind) -> u64 {
		match kind {
			RefusalKind::Refused => self.refused,
			RefusalKind::Unavailable => self.unavailable,
			RefusalKind::Request => self.request,
			RefusalKind::Forbidden => self.forbidden,
			RefusalKind::Membership => self.membership,
			RefusalKind::Expired => self.expired,
			RefusalKind::Limit => self.limit,
		}
	}
	/// Add every kind from another readout.
	pub fn add(&mut self, other: Self) {
		self.refused = self.refused.saturating_add(other.refused);
		self.unavailable = self.unavailable.saturating_add(other.unavailable);
		self.request = self.request.saturating_add(other.request);
		self.forbidden = self.forbidden.saturating_add(other.forbidden);
		self.membership = self.membership.saturating_add(other.membership);
		self.expired = self.expired.saturating_add(other.expired);
		self.limit = self.limit.saturating_add(other.limit);
	}
	/// Whether any cumulative count went backwards.
	pub fn regressed(&self, previous: &Self) -> bool {
		self.refused < previous.refused
			|| self.unavailable < previous.unavailable
			|| self.request < previous.request
			|| self.forbidden < previous.forbidden
			|| self.membership < previous.membership
			|| self.expired < previous.expired
			|| self.limit < previous.limit
	}
}

#[derive(Debug, Default)]
pub(super) struct RefusalCounters {
	refused: AtomicU64,
	unavailable: AtomicU64,
	request: AtomicU64,
	forbidden: AtomicU64,
	membership: AtomicU64,
	expired: AtomicU64,
	limit: AtomicU64,
}

impl RefusalCounters {
	pub(super) fn counter(&self, kind: RefusalKind) -> &AtomicU64 {
		match kind {
			RefusalKind::Refused => &self.refused,
			RefusalKind::Unavailable => &self.unavailable,
			RefusalKind::Request => &self.request,
			RefusalKind::Forbidden => &self.forbidden,
			RefusalKind::Membership => &self.membership,
			RefusalKind::Expired => &self.expired,
			RefusalKind::Limit => &self.limit,
		}
	}
	pub(super) fn snapshot(&self) -> Refusals {
		Refusals {
			refused: self.refused.load(Ordering::Relaxed),
			unavailable: self.unavailable.load(Ordering::Relaxed),
			request: self.request.load(Ordering::Relaxed),
			forbidden: self.forbidden.load(Ordering::Relaxed),
			membership: self.membership.load(Ordering::Relaxed),
			expired: self.expired.load(Ordering::Relaxed),
			limit: self.limit.load(Ordering::Relaxed),
		}
	}
}

/// The reason a session ended abnormally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
// Explicit discriminants keep existing `as` values: `#[serde(other)]` must stay last.
pub enum Failure {
	/// The transport reached its idle deadline.
	IdleTimeout = 0,
	/// The transport failed.
	Transport = 1,
	/// The session credential expired.
	Expired = 3,
	/// Either side broke a protocol rule.
	ProtocolViolation = 4,
	/// The credential was malformed or does not grant what the session asked for.
	Unauthorized = 5,
	/// The session went past a limit on what it may hold.
	TooManyRequests = 6,
	/// Any other application or internal failure, or a kind this version does not know.
	#[serde(other)]
	Application = 2,
}

impl Failure {
	/// How a session that ended with `err` failed, or `None` for a clean end: anything the
	/// peer is told is "no error", by either side, and a drain that reached its deadline,
	/// which is the draining side ending it on purpose.
	pub(crate) fn of(err: &crate::Error) -> Option<Self> {
		use crate::{Error, SessionError};
		match err {
			Error::IdleTimeout => Some(Self::IdleTimeout),
			Error::Transport(_) => Some(Self::Transport),
			_ => match SessionError::from(err) {
				SessionError::Cancel | SessionError::GoawayTimeout => None,
				SessionError::Expired => Some(Self::Expired),
				SessionError::ProtocolViolation => Some(Self::ProtocolViolation),
				SessionError::Unauthorized | SessionError::MalformedAuthToken => Some(Self::Unauthorized),
				SessionError::TooManyRequests => Some(Self::TooManyRequests),
				_ => Some(Self::Application),
			},
		}
	}

	/// Every currently defined kind, in display order.
	pub const ALL: &'static [Self] = &[
		Self::IdleTimeout,
		Self::Transport,
		Self::Application,
		Self::Expired,
		Self::ProtocolViolation,
		Self::Unauthorized,
		Self::TooManyRequests,
	];
	/// The stable stats and metrics name.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::IdleTimeout => "idle_timeout",
			Self::Transport => "transport",
			Self::Application => "application",
			Self::Expired => "expired",
			Self::ProtocolViolation => "protocol_violation",
			Self::Unauthorized => "unauthorized",
			Self::TooManyRequests => "too_many_requests",
		}
	}
}

/// Admitted sessions ending abnormally, with one cumulative count per kind.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Failures {
	/// The transport reached its idle deadline.
	pub idle_timeout: u64,
	/// The transport failed.
	pub transport: u64,
	/// Any other application or internal failure.
	pub application: u64,
	/// The session credential expired.
	pub expired: u64,
	/// Either side broke a protocol rule.
	pub protocol_violation: u64,
	/// The credential was malformed or does not grant what the session asked for.
	pub unauthorized: u64,
	/// The session went past a limit on what it may hold.
	pub too_many_requests: u64,
}

impl Failures {
	/// The cumulative count for this kind.
	pub fn count(&self, kind: Failure) -> u64 {
		match kind {
			Failure::IdleTimeout => self.idle_timeout,
			Failure::Transport => self.transport,
			Failure::Application => self.application,
			Failure::Expired => self.expired,
			Failure::ProtocolViolation => self.protocol_violation,
			Failure::Unauthorized => self.unauthorized,
			Failure::TooManyRequests => self.too_many_requests,
		}
	}
	/// Add every kind from another readout.
	pub fn add(&mut self, other: Self) {
		self.idle_timeout = self.idle_timeout.saturating_add(other.idle_timeout);
		self.transport = self.transport.saturating_add(other.transport);
		self.application = self.application.saturating_add(other.application);
		self.expired = self.expired.saturating_add(other.expired);
		self.protocol_violation = self.protocol_violation.saturating_add(other.protocol_violation);
		self.unauthorized = self.unauthorized.saturating_add(other.unauthorized);
		self.too_many_requests = self.too_many_requests.saturating_add(other.too_many_requests);
	}
	/// Whether any cumulative count went backwards.
	pub fn regressed(&self, previous: &Self) -> bool {
		self.idle_timeout < previous.idle_timeout
			|| self.transport < previous.transport
			|| self.application < previous.application
			|| self.expired < previous.expired
			|| self.protocol_violation < previous.protocol_violation
			|| self.unauthorized < previous.unauthorized
			|| self.too_many_requests < previous.too_many_requests
	}
}

#[derive(Debug, Default)]
pub(super) struct FailureCounters {
	idle_timeout: AtomicU64,
	transport: AtomicU64,
	application: AtomicU64,
	expired: AtomicU64,
	protocol_violation: AtomicU64,
	unauthorized: AtomicU64,
	too_many_requests: AtomicU64,
}

impl FailureCounters {
	pub(super) fn counter(&self, kind: Failure) -> &AtomicU64 {
		match kind {
			Failure::IdleTimeout => &self.idle_timeout,
			Failure::Transport => &self.transport,
			Failure::Application => &self.application,
			Failure::Expired => &self.expired,
			Failure::ProtocolViolation => &self.protocol_violation,
			Failure::Unauthorized => &self.unauthorized,
			Failure::TooManyRequests => &self.too_many_requests,
		}
	}
	pub(super) fn snapshot(&self) -> Failures {
		Failures {
			idle_timeout: self.idle_timeout.load(Ordering::Acquire),
			transport: self.transport.load(Ordering::Acquire),
			application: self.application.load(Ordering::Acquire),
			expired: self.expired.load(Ordering::Acquire),
			protocol_violation: self.protocol_violation.load(Ordering::Acquire),
			unauthorized: self.unauthorized.load(Ordering::Acquire),
			too_many_requests: self.too_many_requests.load(Ordering::Acquire),
		}
	}
}

/// The dialed path without credentials or query, and the transport's stable name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Endpoint {
	/// Request path, including the leading slash.
	pub path: String,
	/// Lowercase transport name.
	pub transport: String,
}

impl Endpoint {
	/// Describe a request after stripping any credentials.
	pub fn new(path: impl Into<String>, transport: impl Into<String>) -> Self {
		Self {
			path: path.into(),
			transport: transport.into(),
		}
	}
}

/// A live session outcome. Times are Unix milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Outcome {
	/// A connection refused before admission.
	#[non_exhaustive]
	Refused {
		/// Time of refusal.
		at: u64,
		/// Cause of refusal.
		reason: RefusalKind,
		/// Endpoint supplied by the embedder.
		endpoint: Option<Endpoint>,
	},
	/// An admitted session ended abnormally.
	#[non_exhaustive]
	Failed {
		/// Time of the last guard's release.
		at: u64,
		/// Abnormal end classification.
		reason: Failure,
		/// Endpoint supplied by the embedder.
		endpoint: Option<Endpoint>,
		/// Time since admission in milliseconds.
		duration_ms: u64,
	},
	/// Overflow since the last interval boundary, excluding individual records.
	#[non_exhaustive]
	Summary {
		/// End of the interval.
		at: u64,
		/// Refusals by cause.
		refused: Refusals,
		/// Failures by cause.
		failed: Failures,
	},
}

fn millis() -> u64 {
	kio::clock::wall()
		.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH)
		.as_millis() as u64
}

pub(super) type Listeners = Lock<HashMap<Path, Vec<Lock<Pending>>>>;

#[derive(Default)]
pub(super) struct Pending {
	events: VecDeque<Outcome>,
	sent: usize,
	overflow: Option<(RefusalCounters, FailureCounters)>,
	waiters: WaiterList,
}

/// One label's live records. Dropping the receiver releases its buffer.
pub struct Outcomes {
	listeners: Listeners,
	label: Path,
	pending: Lock<Pending>,
}

impl Registry {
	/// Hold a label's outcomes until the receiver drops. Only full registries retain outcomes.
	pub fn outcomes(&self, label: impl Into<Path>) -> Option<Outcomes> {
		let listeners = self.full()?.outcomes.clone();
		let label = label.into();
		let pending = Lock::default();
		listeners.lock().entry(label.clone()).or_default().push(pending.clone());
		Some(Outcomes {
			listeners,
			label,
			pending,
		})
	}

	pub(super) fn emit(&self, label: &Path, event: impl FnOnce(u64) -> Outcome) {
		let Some(shared) = self.full() else { return };
		let _hold = kio::hold();
		let listeners = shared.outcomes.lock();
		let Some(readers) = listeners.get(label) else { return };
		let event = event(millis());
		for reader in readers {
			let mut pending = reader.lock();
			if pending.sent < 32 {
				pending.sent += 1;
				pending.events.push_back(event.clone());
				pending.waiters.wake();
			} else {
				let (refused, failed) = pending.overflow.get_or_insert_with(Default::default);
				let count = match event {
					Outcome::Refused { reason, .. } => refused.counter(reason),
					Outcome::Failed { reason, .. } => failed.counter(reason),
					Outcome::Summary { .. } => unreachable!("summaries are only made on drain"),
				};
				count.fetch_add(1, Ordering::Relaxed);
			}
		}
	}
}

impl Outcomes {
	/// Take the next individual event, up to 32 per interval.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &Waiter) -> Poll<Outcome> {
		let mut pending = self.pending.lock();
		if let Some(event) = pending.events.pop_front() {
			return Poll::Ready(event);
		}
		waiter.register(&mut pending.waiters);
		Poll::Pending
	}

	/// Start a new interval after draining individual events, returning any overflow.
	/// While events remain queued the interval stays open, bounding even a stalled reader.
	pub fn flush(&mut self) -> Option<Outcome> {
		let mut pending = self.pending.lock();
		if !pending.events.is_empty() {
			return None;
		}
		pending.sent = 0;
		pending.overflow.take().map(|(refused, failed)| Outcome::Summary {
			at: millis(),
			refused: refused.snapshot(),
			failed: failed.snapshot(),
		})
	}
}

impl Drop for Outcomes {
	fn drop(&mut self) {
		let mut listeners = self.listeners.lock();
		if let Some(readers) = listeners.get_mut(&self.label) {
			readers.retain(|reader| !reader.is_clone(&self.pending));
			if readers.is_empty() {
				listeners.remove(&self.label);
			}
		}
	}
}
