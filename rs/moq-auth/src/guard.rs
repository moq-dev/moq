//! Admission and lease enforcement for non-MoQ gateways.
//!
//! [`Admitter`] turns an authorization request into a [`Guard`].  A guard keeps the
//! grant's lease alive while a gateway operation runs and closes it exactly once when
//! the operation or the grant ends.  The module deliberately contains no HTTP or media
//! protocol details, so RTMP, SRT, HLS, WebRTC, and application gateways can share the
//! same checks.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use crate::lease::{Consumer, Reason};
use crate::{Bytes, Error, Grant, Rate, Refusal, Request, Role};
use moq_net::{Path, Prefix, Prefixes};

/// Turns a request into a live lease. Boxed because the auth client is generic over its
/// transport and an [`Admitter`] is not.
type Source = dyn Fn(Request) -> Pin<Box<dyn Future<Output = Result<Consumer, Denied>> + Send>> + Send + Sync;

/// The capabilities a gateway enforces on a grant.
///
/// Every field defaults to `false`.  A grant that names a disabled capability is
/// refused, including on a revalidation, so a gateway never silently widens its policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Capabilities {
	/// Whether the gateway can serve a grant that rewrites its root.
	pub root_rewrite: bool,
	/// Whether the gateway applies read-only mounts.
	pub mounts: bool,
	/// Whether the gateway understands relay link semantics.
	pub link: bool,
	/// Whether the gateway enforces bitrate caps.
	pub rate: bool,
	/// Whether the gateway applies hidden-path exclusions.
	pub hidden: bool,
}

impl Capabilities {
	/// No optional grant capabilities are enforced.
	pub const fn new() -> Self {
		Self {
			root_rewrite: false,
			mounts: false,
			link: false,
			rate: false,
			hidden: false,
		}
	}

	/// Enable root rewriting.
	pub const fn with_root_rewrite(mut self, enabled: bool) -> Self {
		self.root_rewrite = enabled;
		self
	}

	/// Enable mounts.
	pub const fn with_mounts(mut self, enabled: bool) -> Self {
		self.mounts = enabled;
		self
	}

	/// Enable link semantics.
	pub const fn with_link(mut self, enabled: bool) -> Self {
		self.link = enabled;
		self
	}

	/// Enable bitrate caps.
	pub const fn with_rate(mut self, enabled: bool) -> Self {
		self.rate = enabled;
		self
	}

	/// Enable hidden-path exclusions.
	pub const fn with_hidden(mut self, enabled: bool) -> Self {
		self.hidden = enabled;
		self
	}

	/// Validate all grant capabilities this gateway would need to enforce.
	pub fn validate(&self, grant: &Grant) -> Result<(), Denied> {
		if grant.root.is_some() && !self.root_rewrite {
			return Err(Denied::forbidden("gateway cannot enforce grant root rewriting"));
		}
		if !grant.mounts.is_empty() && !self.mounts {
			return Err(Denied::forbidden("gateway cannot enforce grant mounts"));
		}
		if grant.link.is_some() && !self.link {
			return Err(Denied::forbidden("gateway cannot enforce grant link semantics"));
		}
		if (grant.publish.rate.is_some() || grant.subscribe.rate.is_some()) && !self.rate {
			return Err(Denied::forbidden("gateway cannot enforce grant bitrate limits"));
		}
		if !grant.publish.exclude_hidden.is_empty() && !self.hidden {
			return Err(Denied::forbidden("gateway cannot enforce hidden-path exclusions"));
		}
		Ok(())
	}

	/// Check a revalidated grant's validity and capabilities. The caller decides whether a
	/// path narrowing or structural change is safe for its attached protocol session.
	/// Expiry is reported separately so callers can use the lease's standard expiry reason.
	fn validate_update(&self, fresh: &Grant) -> Result<(), Reason> {
		// scan:allow(error-branch, edge): maps errors to refusal reasons and HTTP statuses
		fresh.validate().map_err(|err| match err {
			Error::GrantExpired => Reason::Expired,
			Error::UselessGrant => Reason::Narrowed,
			err => Reason::Session(err.to_string()),
		})?;
		self.validate(fresh).map_err(|_| Reason::Narrowed)?;
		Ok(())
	}
}

/// An HTTP-semantic, client-safe admission denial.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
#[non_exhaustive]
pub struct Denied {
	status: Status,
	message: String,
	retry_after: Option<Duration>,
}

impl Denied {
	/// Construct a denial with a safe message and no retry hint.
	pub fn new(status: Status, message: impl Into<String>) -> Self {
		Self {
			status,
			message: message.into(),
			retry_after: None,
		}
	}

	/// A malformed gateway request.
	pub fn bad_request(message: impl Into<String>) -> Self {
		Self::new(Status::BadRequest, message)
	}

	/// An authentication failure.
	pub fn unauthorized(message: impl Into<String>) -> Self {
		Self::new(Status::Unauthorized, message)
	}

	/// A grant does not permit the operation.
	pub fn forbidden(message: impl Into<String>) -> Self {
		Self::new(Status::Forbidden, message)
	}

	/// A temporary admission limit.
	pub fn too_many_requests(message: impl Into<String>, retry_after: Option<Duration>) -> Self {
		Self {
			status: Status::TooManyRequests,
			message: message.into(),
			retry_after,
		}
	}

	/// The HTTP-semantic status category.
	pub fn status(&self) -> Status {
		self.status
	}

	/// The safe message for a client-facing protocol response.
	pub fn message(&self) -> &str {
		&self.message
	}

	/// The optional retry delay.
	pub fn retry_after(&self) -> Option<Duration> {
		self.retry_after
	}

	/// Add a retry delay to this denial.
	pub fn with_retry_after(mut self, retry_after: Duration) -> Self {
		self.retry_after = Some(retry_after);
		self
	}

	/// The conventional HTTP status code for this denial.
	pub const fn code(&self) -> u16 {
		self.status.code()
	}
}

/// HTTP-semantic categories used by [`Denied`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Status {
	/// The request was malformed.
	BadRequest,
	/// Credentials were absent or invalid.
	Unauthorized,
	/// Credentials were valid but did not grant this operation.
	Forbidden,
	/// Admission is temporarily full.
	TooManyRequests,
	/// The authorization service or gateway is temporarily unavailable.
	Unavailable,
	/// The gateway failed internally.
	Internal,
}

impl Status {
	/// The conventional HTTP status code.
	pub const fn code(self) -> u16 {
		match self {
			Self::BadRequest => 400,
			Self::Unauthorized => 401,
			Self::Forbidden => 403,
			Self::TooManyRequests => 429,
			Self::Unavailable => 503,
			Self::Internal => 500,
		}
	}
}

impl std::fmt::Display for Status {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::BadRequest => "bad request",
			Self::Unauthorized => "unauthorized",
			Self::Forbidden => "forbidden",
			Self::TooManyRequests => "too many requests",
			Self::Unavailable => "service unavailable",
			Self::Internal => "internal error",
		})
	}
}

impl From<Refusal> for Denied {
	fn from(refusal: Refusal) -> Self {
		match refusal.reason {
			crate::refusal::Reason::Forbidden => Self::forbidden("access denied"),
			crate::refusal::Reason::Expired => Self::unauthorized("authorization expired"),
			crate::refusal::Reason::Limit => Self::too_many_requests("admission limit reached", None),
			crate::refusal::Reason::Malformed | crate::refusal::Reason::Refused => {
				Self::unauthorized("authorization failed")
			}
		}
	}
}

impl From<Error> for Denied {
	// scan:allow(error-branch, edge): maps errors to refusal reasons and HTTP statuses
	fn from(error: Error) -> Self {
		match error {
			Error::Refused(refusal) => refusal.into(),
			Error::GrantExpired => Self::unauthorized("authorization expired"),
			Error::UselessGrant => Self::forbidden("grant does not permit this operation"),
			Error::InvalidRoot(_) | Error::Prefix(_) | Error::RootMismatch(_) | Error::NoAccess(_) => {
				Self::bad_request("invalid gateway path or grant")
			}
			Error::Unavailable(_) => Self::new(Status::Unavailable, "authorization service unavailable"),
			_ if error.is_final_grant() => Self::forbidden("authorization grant cannot be enforced"),
			_ => Self::new(Status::Internal, "authorization failed"),
		}
	}
}

/// A live authorization lease scoped for a gateway operation.
///
/// The accessors and checks read the grant as admitted. A later grant either still covers
/// it, so work held to the admitted paths and caps stays authorized, or [ends](Self::ended)
/// the guard.
pub struct Guard {
	consumer: Consumer,
	/// The grant as admitted, which every later one is compared with.
	grant: Grant,
	/// When the latest grant runs out. Fixed when that grant arrives, so calling
	/// [`ended`](Self::ended) again never restarts the countdown.
	expires: Option<kio::clock::Instant>,
	/// Why the guard ended, once [`ended`](Self::ended) has said so.
	ended: Option<Reason>,
	path: Path,
	role: Option<Role>,
	capabilities: Capabilities,
}

impl std::fmt::Debug for Guard {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Guard")
			.field("path", &self.path)
			.field("role", &self.role)
			.field("grant", &self.grant)
			.finish_non_exhaustive()
	}
}

impl Guard {
	fn new(
		consumer: Consumer,
		grant: Grant,
		path: Path,
		role: Option<Role>,
		capabilities: Capabilities,
	) -> Result<Self, Denied> {
		capabilities.validate(&grant)?;
		validate_role(&grant, role)?;
		Ok(Self {
			expires: grant.deadline(),
			ended: None,
			consumer,
			grant,
			path,
			role,
			capabilities,
		})
	}

	/// The grant as admitted. [`consumer`](Self::consumer) holds the latest one.
	pub fn grant(&self) -> &Grant {
		&self.grant
	}

	/// The effective path. A grant root replaces the dialed path.
	pub fn path(&self) -> &Path {
		&self.path
	}

	/// The resolved stats tier, if the grant names one.
	pub fn tier(&self) -> Option<&str> {
		self.grant.tier.as_deref()
	}

	/// The publish bitrate cap at admission, if any. A later grant below it ends the guard, and
	/// one that raises or removes it changes nothing.
	pub fn publish_rate(&self) -> Option<Rate> {
		self.grant.publish.rate
	}

	/// The subscribe bitrate cap at admission, if any, held like
	/// [`publish_rate`](Self::publish_rate).
	pub fn subscribe_rate(&self) -> Option<Rate> {
		self.grant.subscribe.rate
	}

	/// The underlying lease consumer, for gateways that need to request revalidation.
	pub fn consumer(&self) -> &Consumer {
		&self.consumer
	}

	/// Check whether `path` is authorized for `role` under the admitted grant.
	pub fn check(&self, path: &Path, role: Role) -> Result<(), Denied> {
		let relative = path
			.strip_prefix(&self.path)
			.ok_or_else(|| Denied::forbidden("gateway path is outside the admitted root"))?;
		let allowed = match role {
			Role::Publisher => self.grant.publish.path.matches(relative.as_str()),
			Role::Subscriber => self.grant.subscribe.path.matches(relative.as_str()),
		};
		if !allowed {
			return Err(Denied::forbidden("grant does not permit the requested gateway path"));
		}
		if role == Role::Publisher {
			for excluded in self.grant.publish.exclude_hidden.iter() {
				let Ok(excluded) = Path::new(excluded.as_str()) else {
					return Err(Denied::forbidden("grant contains an invalid hidden exclusion"));
				};
				if relative.strip_prefix(&excluded).is_some_and(|below| below.is_hidden()) {
					return Err(Denied::forbidden("grant excludes hidden gateway paths"));
				}
			}
			for mount in self.grant.mounts.keys() {
				let Ok(mount) = Path::new(mount) else {
					return Err(Denied::forbidden("grant contains an invalid mount"));
				};
				if relative.strip_prefix(&mount).is_some() {
					return Err(Denied::forbidden("grant mounts are read-only"));
				}
			}
		}
		Ok(())
	}

	/// Whether `path` is authorized for `role` under the admitted grant.
	pub fn allows(&self, path: &Path, role: Role) -> bool {
		self.check(path, role).is_ok()
	}

	/// Resolve with why the grant stopped covering the admitted operation: it expired, the
	/// decider ended the lease, or a revalidation narrowed the paths, tightened or added a
	/// bitrate cap, changed the root, mounts, hidden exclusions, or link, or needs a
	/// capability this gateway lacks. Widening the paths or raising or removing a cap keeps it.
	///
	/// Safe to cancel and call again, and repeats the reason once ended. The lease stays open
	/// until [`close`](Self::close), so report the reason there with the bytes moved.
	pub async fn ended(&mut self) -> Reason {
		if let Some(reason) = &self.ended {
			return reason.clone();
		}
		let reason = loop {
			let expires = self.expires;
			let expire = async {
				match expires {
					Some(at) => kio::clock::sleep_until(at).await,
					None => std::future::pending().await,
				}
			};
			tokio::select! {
				// A queued renewal cannot revive a grant whose deadline has passed.
				biased;
				() = expire => break Reason::Expired,
				changed = self.consumer.changed() => match changed {
					Ok(fresh) => {
						if let Err(reason) = self.recheck(&fresh) {
							break reason;
						}
						self.expires = fresh.deadline();
					}
					Err(reason) => break reason,
				},
			}
		};
		self.ended = Some(reason.clone());
		reason
	}

	/// Whether a revalidated grant still covers the operation the guard admitted.
	fn recheck(&self, fresh: &Grant) -> Result<(), Reason> {
		self.capabilities.validate_update(fresh)?;
		if !immutable_update(&self.grant, fresh)
			|| !paths_cover(&self.grant, fresh)
			|| !role_allows(fresh, self.role)
			|| !rate_covers(self.grant.publish.rate, fresh.publish.rate)
			|| !rate_covers(self.grant.subscribe.rate, fresh.subscribe.rate)
		{
			return Err(Reason::Narrowed);
		}
		Ok(())
	}

	/// End the lease with the gateway's close classification and the totals it moved, and
	/// return what ended it: `reason`, or the decider's if it revoked first. Dropping the
	/// guard instead reports [`Reason::Dropped`] with zero bytes.
	pub fn close(self, reason: impl Into<Reason>, bytes: Bytes) -> Reason {
		// The guard has one credential, so its revocation is what ended the operation.
		let reason = match self.consumer.poll_closed(&kio::Waiter::noop()) {
			Poll::Ready(ended) => ended,
			Poll::Pending => reason.into(),
		};
		self.consumer.close(reason, bytes)
	}

	/// Run gateway work while the grant remains valid, for a gateway that counts no bytes.
	///
	/// This is [`ended`](Self::ended) raced against `work`, then [`close`](Self::close) with
	/// zero totals; call those directly to report bytes or another reason. Work is dropped
	/// once the guard ends, and a normal completion reports `done`. Dropping the returned
	/// future drops the lease, which reports `dropped`.
	pub async fn hold<T>(mut self, work: impl Future<Output = T>) -> Result<T, Reason> {
		tokio::select! {
			biased;
			reason = self.ended() => Err(self.close(reason, Bytes::default())),
			result = work => {
				self.close("done", Bytes::default());
				Ok(result)
			},
		}
	}
}

fn immutable_update(previous: &Grant, fresh: &Grant) -> bool {
	previous.root == fresh.root
		&& previous.mounts == fresh.mounts
		&& previous.publish.exclude_hidden == fresh.publish.exclude_hidden
		&& previous.link == fresh.link
}

fn paths_cover(previous: &Grant, fresh: &Grant) -> bool {
	fresh.publish.path.covers(&previous.publish.path)
		&& fresh.subscribe.path.covers(&previous.subscribe.path)
		&& fresh.dial.covers(&previous.dial)
		&& fresh.accept.covers(&previous.accept)
		&& fresh.push.covers(&previous.push)
		&& fresh.listen.covers(&previous.listen)
}

/// Whether work held to the `admitted` cap stays within the `fresh` one.
fn rate_covers(admitted: Option<Rate>, fresh: Option<Rate>) -> bool {
	match (admitted, fresh) {
		(_, None) => true,
		(Some(admitted), Some(fresh)) => admitted <= fresh,
		(None, Some(_)) => false,
	}
}

fn validate_role(grant: &Grant, role: Option<Role>) -> Result<(), Denied> {
	if role_allows(grant, role) {
		Ok(())
	} else {
		Err(Denied::forbidden(
			"grant does not permit the requested gateway direction",
		))
	}
}

fn role_allows(grant: &Grant, role: Option<Role>) -> bool {
	match role {
		Some(Role::Publisher) => !grant.publish.path.is_empty(),
		Some(Role::Subscriber) => !grant.subscribe.path.is_empty(),
		None => !grant.publish.path.is_empty() || !grant.subscribe.path.is_empty(),
	}
}

/// Whether a gateway path contains literal or percent-encoded navigation segments.
fn navigates(path: &str) -> bool {
	path.split('/')
		.any(|segment| matches!(segment.to_ascii_lowercase().replace("%2e", ".").as_str(), "." | ".."))
}

/// Validate a gateway path and reject literal or percent-encoded navigation segments.
pub fn walkable(path: &str) -> Result<Path, Denied> {
	let path = path.strip_prefix('/').unwrap_or(path);
	if navigates(path) {
		return Err(Denied::bad_request("invalid gateway path"));
	}
	let path = Path::new(path).map_err(|_| Denied::bad_request("invalid gateway path"))?;
	Ok(path)
}

fn rebase_fixed(mut grant: Grant, path: &str) -> Result<Grant, Denied> {
	grant.validate().map_err(Denied::from)?;
	let path = walkable(path)?;
	if grant.root.is_some() {
		return Ok(grant);
	}
	let rebase = |prefixes: &Prefixes| -> Result<Prefixes, Denied> {
		Ok(prefixes
			.iter()
			.filter_map(|prefix| prefix.rebase(path.as_str()))
			.collect())
	};
	let publish = rebase(&grant.publish.path)?;
	grant.subscribe.path = rebase(&grant.subscribe.path)?;
	grant.dial = rebase(&grant.dial)?;
	grant.accept = rebase(&grant.accept)?;
	grant.push = rebase(&grant.push)?;
	grant.listen = rebase(&grant.listen)?;
	let exclude_hidden = rebase(&grant.publish.exclude_hidden)?;
	let hidden_root = grant
		.publish
		.exclude_hidden
		.iter()
		.filter_map(|excluded| Path::new(excluded.as_str()).ok())
		.any(|excluded| path.strip_prefix(&excluded).is_some_and(|below| below.is_hidden()));
	grant.publish.path = if hidden_root { Prefixes::new() } else { publish };
	grant.publish.exclude_hidden = exclude_hidden;
	let mut mounts = std::collections::BTreeMap::new();
	for (at, target) in &grant.mounts {
		let at_prefix: Prefix = at
			.parse()
			.map_err(|_| Denied::bad_request("invalid fixed grant mount"))?;
		if let Some(prefix) = at_prefix.rebase(path.as_str()) {
			let at = Path::new(at).map_err(|_| Denied::bad_request("invalid fixed grant mount"))?;
			let target = Path::new(target).map_err(|_| Denied::bad_request("invalid fixed grant mount target"))?;
			let target = match path.strip_prefix(&at) {
				None => target,
				Some(below) => target
					.join(&below)
					.map_err(|_| Denied::bad_request("fixed grant mount target exceeds path limit"))?,
			};
			mounts.insert(prefix.as_str().to_string(), target.as_str().to_string());
		}
	}
	grant.mounts = mounts;
	grant.root = None;
	grant.validate().map_err(Denied::from)?;
	Ok(grant)
}

/// A reusable gateway admission and lease builder.
#[derive(Clone)]
pub struct Admitter {
	source: Arc<Source>,
	capabilities: Capabilities,
	product: Arc<str>,
}

impl std::fmt::Debug for Admitter {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Admitter")
			.field("capabilities", &self.capabilities)
			.field("product", &self.product)
			.finish_non_exhaustive()
	}
}

impl Admitter {
	fn new<S, F>(source: S, capabilities: Capabilities, product: impl Into<String>) -> Self
	where
		S: Fn(Request) -> F + Send + Sync + 'static,
		F: Future<Output = Result<Consumer, Denied>> + Send + 'static,
	{
		Self {
			source: Arc::new(move |request| Box::pin(source(request))),
			capabilities,
			product: Arc::from(product.into()),
		}
	}

	/// Build an admitter that asks an auth server, over HTTP or a custom transport.
	#[cfg(feature = "client")]
	pub fn client<T: crate::client::Server>(
		client: crate::Client<T>,
		capabilities: Capabilities,
		product: impl Into<String>,
	) -> Self {
		let source = move |request| {
			let client = client.clone();
			async move { client.connect(request).await.map_err(Denied::from) }
		};
		Self::new(source, capabilities, product)
	}

	/// Build an admitter backed by a fixed in-process grant, scoped to each request's path.
	pub fn fixed(grant: Grant, capabilities: Capabilities, product: impl Into<String>) -> Self {
		let source =
			move |request: Request| std::future::ready(rebase_fixed(grant.clone(), &request.path).map(Consumer::fixed));
		Self::new(source, capabilities, product)
	}

	/// Build an admitter backed by an already-created lease, which it admits once.
	pub fn lease(consumer: Consumer, capabilities: Capabilities, product: impl Into<String>) -> Self {
		let held = Mutex::new(Some(consumer));
		let source = move |_| {
			let consumer = held.lock().unwrap_or_else(PoisonError::into_inner).take();
			std::future::ready(match consumer {
				Some(consumer) if consumer.is_closed() => Err(Denied::unauthorized("gateway lease is closed")),
				Some(consumer) => Ok(consumer),
				None => Err(Denied::unauthorized("gateway lease already admitted")),
			})
		};
		Self::new(source, capabilities, product)
	}

	/// Admit a gateway request and validate its path, role, and grant capabilities.
	pub async fn admit(&self, mut request: Request) -> Result<Guard, Denied> {
		let requested = walkable(&request.path)?;
		let role = request_role(&request);
		request.relay = Some(self.product.to_string());
		let consumer = (self.source)(request).await?;
		let grant = consumer.grant();
		grant.validate().map_err(Denied::from)?;
		self.capabilities.validate(&grant)?;
		let path = match grant.root.as_deref() {
			Some(root) => Path::new(root).map_err(|_| Denied::bad_request("invalid grant root"))?,
			None => requested,
		};
		let guard = Guard::new(consumer, grant, path, role, self.capabilities)?;
		match role {
			Some(role) if guard.check(guard.path(), role).is_err() => {
				Err(Denied::forbidden("grant does not cover the requested gateway path"))
			}
			None if !guard.allows(guard.path(), Role::Publisher) && !guard.allows(guard.path(), Role::Subscriber) => {
				Err(Denied::forbidden("grant does not cover the requested gateway path"))
			}
			_ => Ok(guard),
		}
	}

	/// The capabilities this admitter enforces.
	pub fn capabilities(&self) -> Capabilities {
		self.capabilities
	}

	/// The product token included in requests.
	pub fn product(&self) -> &str {
		&self.product
	}
}

fn request_role(request: &Request) -> Option<Role> {
	request.role
}

#[cfg(test)]
mod tests;
