use std::collections::{BTreeMap, VecDeque};
use std::sync::{
	Arc,
	atomic::{AtomicU64, Ordering},
};

use bytes::Bytes;
use futures_util::{
	FutureExt, StreamExt,
	future::{AbortHandle, Abortable, BoxFuture},
	stream::FuturesUnordered,
};
use moq_net::{SessionError, auth, setup::Role};

use super::{Caps, Ended, Grant, Granted, Pacer, Source, Verdict, caps, issue, lease, metadata};

/// The most credentials one connection may hold, each of which the decider keeps verifying.
/// moq-net holds a session's AUTH streams to as many.
const MAX_CREDENTIALS: usize = 32;

/// The most streams the connection's own credential is issued on again, past its first: enough
/// for a new one to overlap the one it replaces.
const MAX_REISSUES: usize = 1;

/// A connection owns its lifecycle while each credential owns only its grant.
pub(super) struct Refresh {
	handle: issue::Handle,
	requests: issue::Requests,
	requests_open: bool,
	owner: lease::Consumer,
	source: Option<Box<Source>>,
	/// What admission fixed, except `dial`, `accept`, `push`, and `listen`, the union of the live credentials'.
	admitted: Granted,
	stats: moq_net::stats::Session,
	/// The connection credential's tier, shared with the lease.
	tier: super::LiveTier,
	role: Option<Role>,
	credentials: Keyed<Credential>,
	/// The entry in `credentials` for the connection's own credential, while it holds the
	/// session. Every empty token names it.
	connection: Option<u64>,
	/// How many times a re-check was asked for. A token verified across one is asked about again.
	pushes: AtomicU64,
	/// Whether the session publishes, absent until it first does. Every credential's decider
	/// hears it, since the session may publish what any of them grants.
	publishing: Option<bool>,
	/// One armed watch per credential for a change to its grant, its expiry, or its end,
	/// each handing its consumer back to be watched again. Polling only wakes the watch
	/// that has news, so a connection's cost per event does not grow with its credentials.
	changes: Changes,
	/// One armed watch per issued stream for the peer withdrawing it.
	withdrawals: Withdrawals,
	/// Tokens the decider is verifying, at most `Auth::verifications` counting
	/// `settling`. A sent check runs to completion, even once its token is withdrawn,
	/// so the connection's `end` stays its last request.
	pending: FuturesUnordered<BoxFuture<'static, (Option<Verified>, Option<Settling>)>>,
	/// Decisions that outlived the admission timeout: the token was already refused,
	/// but the decider is still working, so its slot stays held until it answers.
	settling: FuturesUnordered<Settling>,
	/// Tokens waiting for a slot, oldest first. The peer's credit bounds them: each
	/// holds its request until answered or withdrawn, and a withdrawn one never
	/// reaches the decider.
	waiting: VecDeque<Waiting>,
	/// How many waiting tokens survived the last prune: pruning again only once the
	/// queue doubles keeps a push amortized O(1).
	survivors: usize,
	/// The next ID, taken when the client presents a token, so IDs keep that order
	/// however late the decider answers.
	next: u64,
	/// What holds the connection to the union's caps, or `None` on a transport that
	/// cannot, where every capped credential is refused.
	pacer: Option<Pacer>,
	/// The caps of the union of every live credential, which the connection holds.
	caps: Caps,
	/// Each live credential's metadata, shared with the lease.
	metadata: metadata::Live,
}

type Changes = FuturesUnordered<Abortable<BoxFuture<'static, (u64, Change, lease::Consumer)>>>;
/// Each resolves to its credential's ID and the stream's.
type Withdrawals = FuturesUnordered<Abortable<BoxFuture<'static, (u64, u64)>>>;
type Settling = BoxFuture<'static, ()>;

/// The decider's answer to a token the peer still presents.
struct Verified {
	id: u64,
	request: issue::Request,
	result: Result<lease::Consumer, super::Error>,
	/// [`Refresh::pushes`] when the decider was asked.
	pushes: u64,
}

/// A token waiting for a verification slot.
struct Waiting {
	id: u64,
	request: issue::Request,
	facts: moq_auth::Request,
	/// When its admission times out, counted from its arrival.
	deadline: kio::clock::Instant,
}

impl Waiting {
	fn withdrawn(&self) -> bool {
		self.request.withdrawn()
	}
}

/// Entries by ID, keeping one without an allocation of its own: a connection usually holds one
/// credential, issued on one stream. That one is the oldest unless entries came out of order.
struct Keyed<T> {
	first: Option<(u64, T)>,
	others: BTreeMap<u64, Box<T>>,
}

impl<T> Default for Keyed<T> {
	fn default() -> Self {
		Self {
			first: None,
			others: BTreeMap::new(),
		}
	}
}

impl<T> Keyed<T> {
	fn iter(&self) -> impl Iterator<Item = (u64, &T)> + Clone {
		self.first
			.iter()
			.map(|(id, entry)| (*id, entry))
			.chain(self.others.iter().map(|(id, entry)| (*id, entry.as_ref())))
	}

	fn values(&self) -> impl Iterator<Item = &T> + Clone {
		self.iter().map(|(_, entry)| entry)
	}

	fn into_values(self) -> impl Iterator<Item = T> {
		let first = self.first.into_iter().map(|(_, entry)| entry);
		first.chain(self.others.into_values().map(|entry| *entry))
	}

	fn get_mut(&mut self, id: u64) -> Option<&mut T> {
		match &mut self.first {
			Some((key, entry)) if *key == id => Some(entry),
			_ => self.others.get_mut(&id).map(Box::as_mut),
		}
	}

	/// The highest ID held.
	fn newest(&self) -> Option<u64> {
		let first = self.first.as_ref().map(|(id, _)| *id);
		first.max(self.others.last_key_value().map(|(id, _)| *id))
	}

	fn len(&self) -> usize {
		usize::from(self.first.is_some()) + self.others.len()
	}

	fn is_empty(&self) -> bool {
		self.first.is_none()
	}

	fn insert(&mut self, id: u64, entry: T) {
		// Each ID is inserted once, and live updates mutate in place.
		if self.first.is_none() {
			self.first = Some((id, entry));
		} else {
			self.others.insert(id, Box::new(entry));
		}
	}

	fn remove(&mut self, id: u64) -> Option<T> {
		if self.first.as_ref().is_some_and(|(key, _)| *key == id) {
			let next = self.others.pop_first().map(|(key, entry)| (key, *entry));
			std::mem::replace(&mut self.first, next).map(|(_, entry)| entry)
		} else {
			self.others.remove(&id).map(|entry| *entry)
		}
	}
}

struct Credential {
	/// The token it was verified from in band, or `None` for the connection's own.
	token: Option<Bytes>,
	/// Only asks the decider to re-check: the armed watch owns the consumer it waits on.
	consumer: lease::Consumer,
	/// Whole until [`Refresh::insert`], so every check sees its metadata.
	grant: Grant,
	/// The grant's metadata once inserted: the one copy every tunnel it covers shares.
	metadata: Arc<BTreeMap<String, String>>,
	expires: Option<kio::clock::Instant>,
	/// The streams this was issued on, by when each was presented: one per stream presenting an
	/// in-band token, and one per empty token for the connection's own, which holds the session
	/// before its first.
	issued: Keyed<Issued>,
	/// Watches the grant, once inserted.
	changes: Option<Armed>,
}

/// A credential's grant on one of the peer's AUTH streams.
struct Issued {
	grant: issue::Issued,
	_withdrawal: Armed,
}

/// A watch in [`Refresh`], disarmed once what it watches leaves.
struct Armed(AbortHandle);

impl Drop for Armed {
	fn drop(&mut self) {
		self.0.abort();
	}
}

enum Change {
	Grant(Box<Grant>),
	Ended(lease::Reason),
}

impl Credential {
	fn new(consumer: lease::Consumer) -> Self {
		let grant = consumer.grant();
		Self {
			token: None,
			metadata: Arc::default(),
			expires: grant.deadline(),
			consumer,
			grant,
			issued: Keyed::default(),
			changes: None,
		}
	}

	/// When the client last presented this, `id` naming the credential itself.
	fn presented(&self, id: u64) -> u64 {
		self.issued.newest().unwrap_or(id)
	}

	fn wire(&self, role: Option<Role>) -> auth::Grant {
		let mut grant = auth::Grant::default();
		if role != Some(Role::Subscriber) {
			grant.publish = self.grant.publish.path.clone();
		}
		if role != Some(Role::Publisher) {
			grant.subscribe = self.grant.subscribe.path.clone();
		}
		// A SETUP role declares a MoQ direction, which says nothing of tunnels or pushes.
		grant.dial = self.grant.dial.clone();
		grant.accept = self.grant.accept.clone();
		grant.push = self.grant.push.clone();
		grant.listen = self.grant.listen.clone();
		grant.expires = self.grant.expires;
		grant
	}
}

impl Refresh {
	pub(super) fn new(
		lease: &mut super::Lease,
		handle: issue::Handle,
		requests: issue::Requests,
		role: Option<Role>,
	) -> Result<Self, moq_net::Error> {
		let initial = Credential::new(lease.consumer.clone());
		// Admission and protocol setup can observe different live grant versions, so
		// hold this one to the admission's checks too.
		match super::still_valid(&initial.grant) {
			Ok(()) => {}
			Err(lease::Reason::Expired) => return Err(moq_net::Error::Expired),
			Err(_) => return Err(moq_net::Error::Stream(moq_net::StreamError::Unauthorized)),
		}
		// The connection applies the first caps itself, with the window it opens.
		let caps = Caps::of(&initial.grant);
		let mut this = Self {
			handle,
			requests,
			requests_open: true,
			owner: lease.consumer.clone(),
			source: lease.source.take(),
			admitted: lease.token.clone(),
			stats: lease.stats.clone(),
			tier: lease.tier.clone(),
			role,
			credentials: Keyed::default(),
			connection: None,
			pushes: AtomicU64::new(0),
			publishing: None,
			changes: FuturesUnordered::new(),
			withdrawals: FuturesUnordered::new(),
			pending: FuturesUnordered::new(),
			settling: FuturesUnordered::new(),
			waiting: VecDeque::new(),
			survivors: 0,
			next: 0,
			pacer: lease.pacer.clone(),
			caps,
			metadata: lease.metadata.clone(),
		};
		// The same root, mounts, link, role, and cap checks a refreshed grant passes.
		let Some(fresh) = this.checked(&initial.grant) else {
			return Err(moq_net::Error::Stream(moq_net::StreamError::Unauthorized));
		};
		if fresh.tier != this.admitted.tier
			|| fresh.label != this.admitted.label
			|| fresh.publisher != this.admitted.publisher
		{
			this.tier
				.retag(&this.stats, &fresh)
				.map_err(|reason| super::error(&reason))?;
			this.admitted.tier = fresh.tier.clone();
			this.admitted.label = fresh.label.clone();
			this.admitted.publisher = fresh.publisher.clone();
		}
		// A gateway's transport, and a link's, took the caps the lease was built with, so a grant
		// that changed them since reaches it here rather than with the window.
		let paced = matches!(this.pacer, Some(Pacer::Gateway(_))) || matches!(this.handle, issue::Handle::Link(_));
		if paced
			&& caps != lease.caps
			&& let Some(pacer) = &this.pacer
		{
			pacer.pace(caps);
		}
		let id = this.present();
		this.insert(id, initial);
		this.connection = Some(id);
		this.authorize();
		Ok(this)
	}

	/// The ID of a token the client presents now.
	fn present(&mut self) -> u64 {
		let id = self.next;
		self.next += 1;
		id
	}

	/// Hold `credential`, presented as `id`, and watch its grant.
	fn insert(&mut self, id: u64, mut credential: Credential) {
		credential.metadata = Arc::new(std::mem::take(&mut credential.grant.metadata));
		// The answer may predate the session starting or stopping.
		if let Some(publishing) = self.publishing {
			credential.consumer.set_publishing(publishing);
		}
		let consumer = credential.consumer.clone();
		Self::arm_changes(&self.changes, id, &mut credential, consumer);
		self.credentials.insert(id, credential);
	}

	/// Watch `credential`'s grant through `consumer` until it changes, expires, or ends.
	fn arm_changes(changes: &Changes, id: u64, credential: &mut Credential, mut consumer: lease::Consumer) {
		let expires = credential.expires;
		let (watch, handle) = futures_util::future::abortable(
			async move {
				let change = changed(&mut consumer, expires).await;
				(id, change, consumer)
			}
			.boxed(),
		);
		changes.push(watch);
		credential.changes = Some(Armed(handle));
	}

	/// Answer `request`, presented as `stream`, with `credential`'s grant, and watch the peer
	/// withdrawing it.
	fn issue(
		withdrawals: &Withdrawals,
		(id, credential): (u64, &mut Credential),
		(stream, request): (u64, issue::Request),
		role: Option<Role>,
	) {
		let grant = request.accept(credential.wire(role));
		let closed = grant.withdrawn();
		let (watch, handle) = futures_util::future::abortable(
			async move {
				closed.await;
				(id, stream)
			}
			.boxed(),
		);
		withdrawals.push(watch);
		let _withdrawal = Armed(handle);
		credential.issued.insert(stream, Issued { grant, _withdrawal });
	}

	/// Drop the credential `id`, which ended for `reason`, revoking every stream it is still
	/// issued on. Returns the session's end if it was the last.
	fn end(&mut self, id: u64, reason: lease::Reason) -> Option<Ended> {
		let credential = self.credentials.remove(id).expect("observed credential");
		if self.connection == Some(id) {
			self.connection = None;
		}
		let verdict = Verdict::of(reason, &credential.consumer);
		for issued in credential.issued.into_values() {
			issued.grant.revoke(verdict.code(), verdict.reason.to_string());
		}
		self.authorize();
		self.credentials.is_empty().then_some(Ended::Close(verdict))
	}

	/// What the session holds; see [`Lease::granted`](super::Lease::granted).
	pub(super) fn granted(&self) -> &Granted {
		&self.admitted
	}

	/// The caps the connection is held to.
	pub(super) fn caps(&self) -> Caps {
		self.caps
	}

	/// Why `grant` cannot join this session, if it cannot: a cap the transport cannot
	/// enforce, or a grant that does not keep the session's root, routing, and role.
	fn refusal(&self, grant: &Grant) -> Option<String> {
		if self.unenforced(grant) {
			return Some(caps::UNENFORCED.to_string());
		}
		self.checked(grant).is_none().then(|| {
			format!(
				"token must retain root {}, mounts, hidden exclusions, connection routing, and usable SETUP role permissions",
				self.admitted.root
			)
		})
	}

	/// Whether `grant` caps a bitrate this connection cannot be held to.
	fn unenforced(&self, grant: &Grant) -> bool {
		!Pacer::supports(self.pacer.as_ref(), Caps::of(grant))
	}

	fn checked(&self, grant: &Grant) -> Option<Granted> {
		let fresh = self.admitted.recheck(grant).ok()?;
		(!self.unenforced(grant)
			&& super::still_valid(grant).is_ok()
			&& fresh.root == self.admitted.root
			&& fresh.mounts == self.admitted.mounts
			&& fresh.exclude_hidden == self.admitted.exclude_hidden
			&& fresh.link == self.admitted.link
			&& match self.role {
				Some(Role::Publisher) => !grant.publish.path.is_empty(),
				Some(Role::Subscriber) => !grant.subscribe.path.is_empty(),
				Some(_) => false,
				None => {
					!grant.publish.path.is_empty()
						|| !grant.subscribe.path.is_empty()
						|| fresh.tunnels()
						// Only a link carries pushes, so a MoQ session granted nothing else has no use.
						|| (fresh.pushes() && matches!(self.handle, issue::Handle::Link(_)))
				}
			})
		.then_some(fresh)
	}

	/// The connection credential's grant. moq-net adds every grant issued to a session token
	/// itself, an AUTH token or one a moq-transport read or discovery carried, so each renews
	/// the session; a route token's grant on a PUBLISH_NAMESPACE or PUBLISH stays with the
	/// requests naming it.
	///
	/// The caps cover every live credential, request tokens included: each is a grant the
	/// decider issued to this connection.
	fn authorize(&mut self) {
		// Ahead of the grant, so no tunnel or push a wider one lets through finds nothing said of it.
		self.metadata.set(self.credentials.iter().map(|(id, credential)| {
			let Grant { dial, push, .. } = &credential.grant;
			let held = metadata::Held::new(dial, push, &credential.metadata);
			(credential.presented(id), held)
		}));
		let connection = self.connection.and_then(|id| self.credentials.get_mut(id));
		let mut connection = connection.map_or_else(auth::Grant::default, |held| held.wire(self.role));
		// The credential's own timer removes it; the session's limit has no deadline of its own.
		connection.expires = None;
		self.handle.authorize(&connection);

		let union = |verb: fn(&Grant) -> &moq_net::Prefixes| {
			let live = self.credentials.values().map(|credential| verb(&credential.grant));
			live.flat_map(|prefixes| prefixes.iter().cloned()).collect()
		};
		let (dial, accept) = (union(|grant| &grant.dial), union(|grant| &grant.accept));
		let (push, listen) = (union(|grant| &grant.push), union(|grant| &grant.listen));
		(self.admitted.dial, self.admitted.accept) = (dial, accept);
		(self.admitted.push, self.admitted.listen) = (push, listen);

		// The last credential leaving ends the session, which needs no caps.
		if self.credentials.is_empty() {
			return;
		}
		let caps = Caps::union(self.credentials.values().map(|credential| &credential.grant));
		if caps != self.caps
			&& let Some(pacer) = &self.pacer
		{
			tracing::info!(%caps, "bitrate caps changed");
			pacer.pace(caps);
			self.caps = caps;
		}
	}

	/// Answer the credential the session connected with, asked for again.
	fn reissue(&mut self, request: issue::Request) {
		// The connection's own lease answers it while it lives, even after every earlier such
		// stream was withdrawn. One that asked for a reconnect still answers the first: the
		// drain keeps its grant.
		let ended = self.owner.closed().now_or_never();
		let id = self.present();
		if let Some(connection) = self.connection {
			let held = self.credentials.get_mut(connection).expect("held until it ends");
			let first = held.issued.is_empty();
			if held.issued.len() > MAX_REISSUES {
				request.reject(SessionError::TooManyRequests, "connection credential already presented");
			} else if ended.is_none() || (first && ended == Some(lease::Reason::Reconnect)) {
				// The first stream presents what admission did, so it counts from then.
				let stream = if first { connection } else { id };
				self.share(connection, stream, request);
			} else if let Some(reason) = ended {
				let verdict = Verdict::of(reason, &self.owner);
				request.reject(verdict.code(), "connection credential ended");
			}
			return;
		}
		if let Some(reason) = ended {
			let verdict = Verdict::of(reason, &self.owner);
			request.reject(verdict.code(), "connection credential ended");
			return;
		}
		// The lease may have revalidated to a grant this session can no longer
		// use while another credential keeps the session alive. Validate the
		// exact snapshot that would be issued.
		let credential = Credential::new(self.owner.clone());
		let Some(fresh) = self.checked(&credential.grant) else {
			let reason = match self.unenforced(&credential.grant) {
				true => caps::UNENFORCED,
				false => "connection credential no longer valid",
			};
			request.reject(SessionError::Unauthorized, reason);
			return;
		};
		if self.credentials.len() >= MAX_CREDENTIALS {
			refuse_full(request);
			return;
		}
		if let Err(reason) = self.tier.retag(&self.stats, &fresh) {
			request.reject(SessionError::Unauthorized, reason.to_string());
			return;
		}
		self.admitted.tier = fresh.tier.clone();
		self.admitted.label = fresh.label.clone();
		self.admitted.publisher = fresh.publisher.clone();
		self.connection = Some(id);
		self.admit(id, credential, request);
	}

	/// Answer `request`, presented as `stream`, with the grant of the credential `id`, already held.
	fn share(&mut self, id: u64, stream: u64, request: issue::Request) {
		let held = self.credentials.get_mut(id).expect("held until it ends");
		let before = held.presented(id);
		Self::issue(&self.withdrawals, (id, held), (stream, request), self.role);
		self.metadata.presented(before, stream);
	}

	/// The live credential already verified from `token`.
	fn holding(&self, token: &Bytes) -> Option<u64> {
		let (id, _) = self
			.credentials
			.iter()
			.find(|(_, held)| held.token.as_ref() == Some(token) && held.consumer.closed().now_or_never().is_none())?;
		Some(id)
	}

	/// Hold `credential`, and answer the `request` that presented it as `id` with its grant.
	fn admit(&mut self, id: u64, credential: Credential, request: issue::Request) {
		self.insert(id, credential);
		// Ahead of the answer, so no tunnel it lets through finds nothing said of it.
		self.authorize();
		let credential = self.credentials.get_mut(id).expect("just inserted");
		Self::issue(&self.withdrawals, (id, credential), (id, request), self.role);
	}

	fn request(&mut self, request: issue::Request) {
		let Some(token) = request.token() else {
			return self.reissue(request);
		};
		let Some(source) = self.source.as_ref() else {
			request.reject(SessionError::Unsupported, "tokens are not verified in band");
			return;
		};
		if source.request.tls.is_some() {
			request.reject(SessionError::Unsupported, "a certificate cannot be renewed in band");
			return;
		}
		// The decider already keeps a token it holds verified, so another stream shares it.
		let held = self.holding(token);
		if let Some(held) = held {
			let stream = self.present();
			return self.share(held, stream, request);
		}
		if self.credentials.len() >= MAX_CREDENTIALS {
			return refuse_full(request);
		}
		// The dialed query stays as dialed: the attached credential rides `token`,
		// whatever bytes it holds.
		let mut facts = source.request.clone();
		facts.token = Some(moq_auth::Token::new(moq_auth::Token::OUT_OF_BAND, token.to_vec()));
		if self.waiting.len() >= 2 * self.survivors.max(1) {
			self.waiting.retain(|waiting| !waiting.withdrawn());
			self.survivors = self.waiting.len();
		}
		let id = self.present();
		self.waiting.push_back(Waiting {
			id,
			request,
			facts,
			deadline: kio::clock::now().saturating_add(super::ATTACH_TIMEOUT),
		});
		self.dispatch();
	}

	/// Send waiting tokens to the decider while slots are free, dropping any the peer
	/// withdrew or whose admission timed out while it waited.
	fn dispatch(&mut self) {
		let Some(source) = self.source.as_ref() else {
			return;
		};
		while self.pending.len() + self.settling.len() < source.auth.verifications() {
			let Some(waiting) = self.waiting.pop_front() else {
				return;
			};
			if waiting.withdrawn() {
				continue;
			}
			let Waiting {
				id,
				request,
				mut facts,
				deadline,
			} = waiting;
			if deadline <= kio::clock::now() {
				refuse(request, super::timed_out());
				continue;
			}
			facts.publishing = self.publishing;
			let mut answer = match source.auth.submit(facts, Some(self.owner.clone())) {
				Ok(answer) => answer,
				Err(err) => {
					refuse(request, err);
					continue;
				}
			};
			let pushes = self.pushes.load(Ordering::Relaxed);
			self.pending.push(Box::pin(async move {
				// Withdrawing the stream cannot cancel the decider's work. Keep its slot
				// until the decider answers so churn cannot bypass the bound.
				let answered = tokio::select! {
					biased;
					answered = &mut answer => Some(answered),
					() = kio::clock::sleep_until(deadline) => None,
				};
				let (result, settling) = match answered {
					Some(answered) => (super::answered_with(answered).map(|(consumer, _)| consumer), None),
					None => {
						let settling: Settling = Box::pin(async move {
							let _ = answer.await;
						});
						(Err(super::timed_out()), Some(settling))
					}
				};
				let verdict = (!request.withdrawn()).then_some(Verified {
					id,
					request,
					result,
					pushes,
				});
				(verdict, settling)
			}));
		}
	}

	/// Refuse the waiting tokens whose admission timed out before a slot freed.
	fn expire(&mut self) {
		let now = kio::clock::now();
		while let Some(waiting) = self.waiting.front()
			&& (waiting.deadline <= now || waiting.withdrawn())
		{
			let waiting = self.waiting.pop_front().expect("peeked");
			if !waiting.withdrawn() {
				refuse(waiting.request, super::timed_out());
			}
		}
	}

	/// Ask the decider about every credential again: the connection's own even while no stream
	/// presents it, and each token being verified once its answer arrives. A token still waiting
	/// for a slot has yet to be asked about at all.
	pub(super) fn revalidate(&self) {
		self.pushes.fetch_add(1, Ordering::Relaxed);
		self.owner.revalidate();
		for (id, credential) in self.credentials.iter() {
			if self.connection != Some(id) {
				credential.consumer.revalidate();
			}
		}
	}

	/// Tell every credential's decider whether the session publishes now; see
	/// [`Lease::set_publishing`](super::Lease::set_publishing). A token being verified hears it
	/// once [held](Self::insert).
	pub(super) fn set_publishing(&mut self, publishing: bool) {
		self.publishing = Some(publishing);
		self.owner.set_publishing(publishing);
		for (id, credential) in self.credentials.iter() {
			if self.connection != Some(id) {
				credential.consumer.set_publishing(publishing);
			}
		}
	}

	/// Waits for the session to stop being covered: the connection lease asked it to
	/// drain for a reconnect, or its last credential ended with the returned reason.
	pub(super) async fn ended(&mut self) -> Ended {
		loop {
			enum Event {
				Request(Option<issue::Request>),
				Verified(Option<Verified>, Option<Settling>),
				Settled,
				Expired,
				/// A credential's change, with the consumer to watch it by again if its grant lives on.
				Changed(u64, Change, lease::Consumer),
				/// The peer withdrew a credential from one stream.
				Withdrawn(u64, u64),
				/// A watch disarmed when what it watched left.
				Disarmed,
			}
			let event = {
				// The oldest waiting token's deadline is the earliest, as they all wait the
				// same timeout from their arrival.
				let expiry = self.waiting.front().map(|waiting| waiting.deadline);
				let expired = async {
					match expiry {
						Some(at) => kio::clock::sleep_until(at).await,
						None => std::future::pending().await,
					}
				};
				tokio::select! {
					biased;
					Some(watched) = self.changes.next(), if !self.changes.is_empty() => match watched {
						Ok((id, change, consumer)) => Event::Changed(id, change, consumer),
						Err(_) => Event::Disarmed,
					},
					// A session's close withdraws every credential at once. A verdict the decider
					// already gave outranks it, while a credential the close alone took leaves
					// the close as the end.
					Some(watched) = self.withdrawals.next(), if !self.withdrawals.is_empty() => match watched {
						Ok((id, stream)) => Event::Withdrawn(id, stream),
						Err(_) => Event::Disarmed,
					},
					Some((verdict, settling)) = self.pending.next(), if !self.pending.is_empty() => Event::Verified(verdict, settling),
					Some(()) = self.settling.next(), if !self.settling.is_empty() => Event::Settled,
					() = expired => Event::Expired,
					request = self.requests.next(), if self.requests_open => Event::Request(request),
				}
			};
			match event {
				Event::Request(Some(request)) => self.request(request),
				Event::Request(None) => self.requests_open = false,
				Event::Disarmed => {}
				Event::Settled => self.dispatch(),
				Event::Expired => self.expire(),
				Event::Verified(verdict, settling) => {
					self.settling.extend(settling);
					self.dispatch();
					let Some(Verified {
						id,
						request,
						result,
						pushes,
					}) = verdict
					else {
						continue;
					};
					// Validate the exact snapshot that is issued, not a later read.
					let credential = result.map(|consumer| Credential {
						token: request.token().cloned(),
						..Credential::new(consumer)
					});
					// Another stream's copy of the token may have been verified meanwhile.
					let held = request.token().and_then(|token| self.holding(token));
					match credential {
						Ok(_) if let Some(held) = held => self.share(held, id, request),
						Ok(_) if self.credentials.len() >= MAX_CREDENTIALS => refuse_full(request),
						Ok(credential) => match self.refusal(&credential.grant) {
							None => {
								// The answer may predate what a push since asked about.
								if pushes != self.pushes.load(Ordering::Relaxed) {
									credential.consumer.revalidate();
								}
								if !credential.grant.metadata.is_empty() {
									log(self.source.as_deref(), &credential.grant.metadata);
								}
								self.admit(id, credential, request);
							}
							Some(refusal) => request.reject(SessionError::Unauthorized, refusal),
						},
						Err(err) => refuse(request, err),
					}
				}
				Event::Changed(id, Change::Grant(mut grant), consumer) if let Some(fresh) = self.checked(&grant) => {
					if self.connection == Some(id) {
						if let Err(reason) = self.tier.retag(&self.stats, &fresh) {
							return Ended::Close(reason.into());
						}
						self.admitted.tier = fresh.tier.clone();
						self.admitted.label = fresh.label.clone();
						self.admitted.publisher = fresh.publisher.clone();
					}
					let credential = self.credentials.get_mut(id).expect("observed credential");
					credential.expires = grant.deadline();
					let metadata = std::mem::take(&mut grant.metadata);
					if *credential.metadata != metadata {
						log(self.source.as_deref(), &metadata);
						credential.metadata = Arc::new(metadata);
					}
					credential.grant = *grant;
					Self::arm_changes(&self.changes, id, credential, consumer);
					// Ahead of the streams' grants, as in `admit`.
					self.authorize();
					let credential = self.credentials.get_mut(id).expect("observed credential");
					for issued in credential.issued.values() {
						issued.grant.update(credential.wire(self.role));
					}
				}
				// The connection lease asking for a reconnect drains the whole session, which
				// keeps that credential's grant until the drain ends while the others stay
				// enforced. So does the session's last credential, whose withdrawal would
				// close it anyway.
				Event::Changed(id, Change::Ended(lease::Reason::Reconnect), _)
					if self.credentials.len() == 1 || self.connection == Some(id) =>
				{
					return Ended::Drain;
				}
				Event::Changed(id, change, _) => {
					let reason = match change {
						Change::Ended(reason) => reason,
						Change::Grant(grant) => match super::still_valid(&grant) {
							Err(reason) => reason,
							Ok(()) if self.unenforced(&grant) => caps::UNENFORCED.into(),
							Ok(()) => lease::Reason::Narrowed,
						},
					};
					if let Some(ended) = self.end(id, reason) {
						return ended;
					}
				}
				Event::Withdrawn(id, stream) => {
					let credential = self.credentials.get_mut(id).expect("observed credential");
					let before = credential.presented(id);
					credential.issued.remove(stream);
					if credential.issued.is_empty() {
						if let Some(ended) = self.end(id, lease::Reason::Dropped) {
							return ended;
						}
					} else {
						self.metadata.presented(before, credential.presented(id));
					}
				}
			}
		}
	}
}

/// Log an in-band credential's metadata, which nothing above debug level shows.
fn log(source: Option<&Source>, metadata: &BTreeMap<String, String>) {
	let id = source.map(|source| tracing::field::display(&source.request.id));
	tracing::debug!(id, ?metadata, "credential metadata");
}

/// A credential's grant changed, expired, or was revoked by the decider.
async fn changed(consumer: &mut lease::Consumer, expires: Option<kio::clock::Instant>) -> Change {
	// Boxed so a credential that never expires does not reserve room for the timer.
	let mut sleep = expires.map(|at| Box::pin(kio::clock::sleep_until(at)));
	let expire = async {
		match &mut sleep {
			Some(sleep) => sleep.await,
			None => std::future::pending().await,
		}
	};
	tokio::select! {
		biased;
		() = expire => Change::Ended(lease::Reason::Expired),
		changed = consumer.changed() => match changed {
			Ok(grant) => Change::Grant(Box::new(grant)),
			Err(reason) => Change::Ended(reason),
		},
	}
}

/// Refuse a token past the most a connection may hold, which may pass once one is withdrawn.
fn refuse_full(request: issue::Request) {
	request.reject(SessionError::TooManyRequests, "too many credentials");
}

/// Refuse a token the decider did not admit. An auth server that could not decide
/// is no verdict on the token, so the presenter may present it again.
fn refuse(request: issue::Request, err: super::Error) {
	match err {
		super::Error::Unavailable(reason) => {
			tracing::debug!(%reason, "in-band token not verified; auth server unavailable");
			request.reject(SessionError::Internal, "auth server unavailable");
		}
		super::Error::Forbidden(reason) | super::Error::Unenforced { reason, .. } => {
			request.reject(SessionError::Unauthorized, reason)
		}
		err => {
			let code = SessionError::from(&err);
			request.reject(code, "token refused")
		}
	}
}

#[cfg(test)]
mod model;

#[cfg(test)]
mod push_tests;

#[cfg(test)]
mod tunnel_tests;

#[cfg(test)]
mod tests;
