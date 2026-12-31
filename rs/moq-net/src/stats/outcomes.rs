//! Fixed session-outcome counters shared by embedders and relay metrics.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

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
	// scan:allow(error-branch, edge): labels errors for stats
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
