use std::collections::{BTreeMap, VecDeque};
use std::sync::{
	Arc,
	atomic::{AtomicU64, Ordering},
};

use futures::{
	FutureExt, StreamExt,
	future::{AbortHandle, Abortable, BoxFuture},
	stream::FuturesUnordered,
};
use moq_net::{SessionError, auth, setup::Role};

use super::{Caps, Ended, Grant, Granted, Pacer, Source, Verdict, caps, issue, lease, metadata};

/// A connection owns its lifecycle while each credential owns only its grant.
pub(super) struct Refresh {
	handle: issue::Handle,
	requests: issue::Requests,
	requests_open: bool,
	owner: lease::Consumer,
	source: Option<Box<Source>>,
	/// What admission fixed, except `dial` and `accept`, the union of the live credentials'.
	admitted: Granted,
	stats: moq_net::stats::Session,
	/// The connection credential's tier, shared with the lease.
	tier: super::LiveTier,
	role: Option<Role>,
	credentials: Keyed<Credential>,
	/// The entry in `credentials` for the connection's own credential, while it holds the
	/// session. Every empty token names it, however many streams present one.
	connection: Option<u64>,
	/// How many times a re-check was asked for. A token verified across one is asked about again.
	pushes: AtomicU64,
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
	/// Only asks the decider to re-check: the armed watch owns the consumer it waits on.
	consumer: lease::Consumer,
	/// Whole until [`Refresh::insert`], so every check sees its metadata.
	grant: Grant,
	/// The grant's metadata once inserted: the one copy every tunnel it covers shares.
	metadata: Arc<BTreeMap<String, String>>,
	expires: Option<kio::clock::Instant>,
	/// The streams this was issued on, by when each was presented: one for an in-band token, and
	/// one per empty token for the connection's own, which holds the session before its first.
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
		// A SETUP role declares a MoQ direction, which says nothing of tunnels.
		grant.dial = self.grant.dial.clone();
		grant.accept = self.grant.accept.clone();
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
		if !this.valid(&initial.grant) {
			return Err(moq_net::Error::Stream(moq_net::StreamError::Unauthorized));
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
		let consumer = credential.consumer.clone();
		Self::arm_changes(&self.changes, id, &mut credential, consumer);
		self.credentials.insert(id, credential);
	}

	/// Watch `credential`'s grant through `consumer` until it changes, expires, or ends.
	fn arm_changes(changes: &Changes, id: u64, credential: &mut Credential, mut consumer: lease::Consumer) {
		let expires = credential.expires;
		let (watch, handle) = futures::future::abortable(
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
		let (watch, handle) = futures::future::abortable(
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
		(!self.valid(grant)).then(|| {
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

	fn valid(&self, grant: &Grant) -> bool {
		let Ok(fresh) = self.admitted.recheck(grant) else {
			return false;
		};
		!self.unenforced(grant)
			&& super::still_valid(grant).is_ok()
			&& fresh.root == self.admitted.root
			&& fresh.mounts == self.admitted.mounts
			&& fresh.exclude_hidden == self.admitted.exclude_hidden
			&& fresh.link == self.admitted.link
			&& match self.role {
				Some(Role::Publisher) => !grant.publish.path.is_empty(),
				Some(Role::Subscriber) => !grant.subscribe.path.is_empty(),
				Some(_) => false,
				None => !grant.publish.path.is_empty() || !grant.subscribe.path.is_empty() || fresh.tunnels(),
			}
	}

	/// The connection credential's grant. moq-net adds every grant issued to a session token
	/// itself, an AUTH token or one a moq-transport read or discovery carried, so each renews
	/// the session; a route token's grant on a PUBLISH_NAMESPACE or PUBLISH stays with the
	/// requests naming it.
	///
	/// The caps cover every live credential, request tokens included: each is a grant the
	/// decider issued to this connection.
	fn authorize(&mut self) {
		// Ahead of the grant, so no tunnel a wider one lets through finds nothing said of it.
		let live = self.credentials.iter();
		(self.metadata).set(live.map(|(id, held)| (held.presented(id), &held.grant.dial, &held.metadata)));
		let connection = self.connection.and_then(|id| self.credentials.get_mut(id));
		let mut connection = connection.map_or_else(auth::Grant::default, |held| held.wire(self.role));
		// The credential's own timer removes it; the session's limit has no deadline of its own.
		connection.expires = None;
		self.handle.authorize(&connection);

		let live = || self.credentials.values().map(|credential| &credential.grant);
		let dial = live().flat_map(|grant| grant.dial.iter().cloned()).collect();
		let accept = live().flat_map(|grant| grant.accept.iter().cloned()).collect();
		(self.admitted.dial, self.admitted.accept) = (dial, accept);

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
			if ended.is_none() || (first && ended == Some(lease::Reason::Reconnect)) {
				// The first stream presents what admission did, so it counts from then.
				let stream = if first { connection } else { id };
				let before = held.presented(connection);
				Self::issue(&self.withdrawals, (connection, held), (stream, request), self.role);
				self.metadata.presented(before, stream);
				return;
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
		if !self.valid(&credential.grant) {
			let reason = match self.unenforced(&credential.grant) {
				true => caps::UNENFORCED,
				false => "connection credential no longer valid",
			};
			request.reject(SessionError::Unauthorized, reason);
			return;
		}
		self.connection = Some(id);
		self.admit(id, credential, request);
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
				facts,
				deadline,
			} = waiting;
			if deadline <= kio::clock::now() {
				refuse(request, super::timed_out());
				continue;
			}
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
					let credential = result.map(Credential::new);
					match credential {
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
				Event::Changed(id, Change::Grant(mut grant), consumer) if self.valid(&grant) => {
					let fresh = self.admitted.recheck(&grant).expect("checked by valid");
					let credential = self.credentials.get_mut(id).expect("observed credential");
					credential.expires = grant.deadline();
					if self.connection == Some(id) {
						self.stats.retag(fresh.tier.clone(), &fresh.label);
						self.tier.set(fresh.tier);
					}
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
mod tests {
	use super::*;
	use futures::FutureExt;
	use std::time::Duration;

	/// Present `token` on `handle` and wait for its first verdict.
	pub(super) async fn added(
		handle: &moq_net::auth::Handle,
		token: impl Into<bytes::Bytes>,
	) -> moq_net::Result<moq_net::auth::Credential> {
		let credential = handle.add(token)?;
		credential.answered().await?;
		Ok(credential)
	}

	fn grant(prefix: &str, seconds: u64) -> Grant {
		let mut grant = Grant::new(prefix.parse::<moq_auth::Prefix>().unwrap(), moq_auth::Prefixes::new());
		grant.expires = Some(kio::clock::wall() + Duration::from_secs(seconds));
		grant
	}

	/// Make the test runtime's clock one that only the test moves, wall time included,
	/// so a grant's life is measured exactly. Call it before anything reads the clock.
	fn manual() -> kio::clock::Installed {
		kio::clock::Manual::new().install(&tokio::runtime::Handle::current())
	}

	/// Whether `future` is still pending once every task has settled. Paused tokio
	/// only fires the watchdog when nothing else can run, and never moves the manual clock.
	async fn settles_pending(future: impl std::future::Future) -> bool {
		#[expect(
			clippy::disallowed_methods,
			reason = "the watchdog runs on paused tokio, beside the installed manual clock"
		)]
		tokio::time::timeout(Duration::from_secs(1), future).await.is_err()
	}

	async fn transports() -> (qmux::Session, qmux::Session) {
		let config = || {
			let mut config = qmux::Config::new(qmux::Version::QMux01);
			config.protocol = qmux::Protocol::Negotiate(
				moq_net::Versions::from("moq-lite-07".parse::<moq_net::Version>().unwrap())
					.alpns()
					.iter()
					.map(|alpn| alpn.to_string())
					.collect(),
			);
			config
		};
		let stream = |io| qmux::transport::Stream::new(io);
		let (client, server) = tokio::io::duplex(64 * 1024);
		let ((client, client_driver), (server, server_driver)) = tokio::try_join!(
			qmux::Session::connect(stream(client), config()),
			qmux::Session::accept(stream(server), config())
		)
		.unwrap();
		tokio::spawn(crate::task::boxed(client_driver));
		tokio::spawn(crate::task::boxed(server_driver));
		(client, server)
	}

	/// A client session and the server session `lease` was prepared for, before supervision.
	pub(super) async fn connect(
		lease: super::super::Lease,
	) -> (moq_net::Session, moq_net::Session, super::super::Lease) {
		connect_origins(lease, moq_tokio::origin::spawn(), moq_tokio::origin::spawn()).await
	}

	/// [`connect`] with the client publishing `published` and the server subscribing into `received`.
	async fn connect_origins(
		lease: super::super::Lease,
		published: moq_net::origin::Producer,
		received: moq_net::origin::Producer,
	) -> (moq_net::Session, moq_net::Session, super::super::Lease) {
		let client = moq_net::Client::new().with_publisher(published.consume());
		let (client, session, lease, _driving) = connect_with(lease, client, received, true).await;
		(client, session, lease)
	}

	/// [`connect`] with a client that declares no SETUP role, wired in both directions.
	pub(super) async fn connect_both(
		lease: super::super::Lease,
	) -> (moq_net::Session, moq_net::Session, super::super::Lease) {
		let origin = moq_tokio::origin::spawn();
		let client = moq_net::Client::new()
			.with_publisher(origin.consume())
			.with_subscriber(origin);
		let (client, session, lease, _driving) = connect_with(lease, client, moq_tokio::origin::spawn(), true).await;
		(client, session, lease)
	}

	/// [`connect_origins`], preparing the lease for in-band AUTH only if `prepare`, as a
	/// gateway's is not. Setting the returned handle to `false` pauses the server's driver.
	async fn connect_with(
		lease: super::super::Lease,
		client: moq_net::Client,
		received: moq_net::origin::Producer,
		prepare: bool,
	) -> (
		moq_net::Session,
		moq_net::Session,
		super::super::Lease,
		kio::Producer<bool>,
	) {
		let (transport, server) = transports().await;
		let driving = kio::Producer::new(true);
		let now = moq_net::clock::Instant::now();
		let client = async {
			let (session, driver) = client
				.with_versions("moq-lite-07".parse::<moq_net::Version>().unwrap().into())
				.connect(now, transport)
				.await
				.unwrap();
			tokio::spawn(crate::task::boxed(moq_net::clock::run(driver)));
			session
		};
		let server = async {
			let mut request = moq_net::Server::new()
				.with_versions("moq-lite-07".parse::<moq_net::Version>().unwrap().into())
				.with_subscriber(received)
				.with_stats(lease.stats.clone())
				.handshake(now, server)
				.await
				.unwrap();
			let lease = match prepare {
				true => lease
					.preparing(request.auth(), request.requests(), request.role())
					.unwrap(),
				false => lease,
			};
			let (session, driver) = request.ok().await.unwrap();
			let gate = driving.consume();
			tokio::spawn(crate::task::boxed(async move {
				let mut driver = std::pin::pin!(moq_net::clock::run(driver));
				kio::wait(|waiter| {
					// A dropped handle leaves the driver running.
					std::task::ready!(gate.poll(waiter, |running| match **running {
						true => std::task::Poll::Ready(()),
						false => std::task::Poll::Pending,
					}))
					.unwrap_or(());
					waiter.poll_future(driver.as_mut())
				})
				.await
			}));
			(session, lease)
		};
		let (client, (session, lease)) = tokio::join!(client, server);
		(client, session, lease, driving)
	}

	async fn sessions(lease: super::super::Lease) -> (moq_net::Session, tokio::task::JoinHandle<lease::Reason>) {
		let (client, session, mut lease) = connect(lease).await;
		let server = tokio::spawn(crate::task::boxed(async move {
			let verdict = match lease.outcome().await {
				Ended::Close(verdict) => verdict,
				Ended::Drain => lease::Reason::Reconnect.into(),
			};
			session.abort(verdict.error());
			let reason = verdict.reason.clone();
			lease.conclude(verdict, Default::default());
			reason
		}));
		(client, server)
	}

	/// What the connection dialed, with an expired credential an attachment must not touch.
	const DIALED: &str = "a=1&jwt=expired";

	/// The credential an attachment carries, asserting the dialed query rode through untouched.
	fn presented(admission: &super::super::Admission) -> &[u8] {
		assert_eq!(admission.request.query.as_deref(), Some(DIALED));
		let token = admission.request.token.as_ref().expect("an attachment carries a token");
		assert_eq!(token.kind, moq_auth::Token::OUT_OF_BAND);
		&token.value
	}

	async fn admission(initial: Grant) -> (super::super::Lease, super::super::Admissions) {
		admission_with(initial, super::super::VERIFICATIONS).await
	}

	/// A session admitted on `initial` whose in-band tokens verify `verifications` at a time.
	async fn admission_with(initial: Grant, verifications: usize) -> (super::super::Lease, super::super::Admissions) {
		let (auth, mut admissions) = super::super::Auth::embedded("test");
		let auth = auth.with_verifications(verifications);
		let mut request = auth.request(moq_auth::Transport::Quic, "/room");
		request.query = Some(DIALED.into());
		let (lease, ()) = tokio::join!(auth.admit(request), async {
			let admission = admissions.next().await.unwrap();
			assert!(!admission.attached(), "a new session arrived as an attachment");
			admission.grant(lease::Consumer::fixed(initial));
		});
		(lease.unwrap(), admissions)
	}

	/// A token at its limit is undecided, so the client presents it again after a backoff and is
	/// admitted once a session frees its place. Any other refusal ends the token.
	#[tokio::test(start_paused = true)]
	async fn an_in_band_token_at_its_limit_is_presented_again() {
		use moq_auth::refusal::Reason;
		let (lease, mut admissions) = admission(grant("a", 3000)).await;
		let (client, _supervising) = sessions(lease).await;
		let mut refuse = async |reason| {
			let admission = admissions.next().await.unwrap();
			assert_eq!(presented(&admission), b"token");
			let mut refusal = moq_auth::Refusal::default();
			refusal.reason = reason;
			admission.refuse(super::super::Error::Refused(refusal));
		};

		let refused = client.auth().add("token").unwrap();
		refuse(Reason::Refused).await;
		assert!(matches!(
			refused.answered().await,
			Err(moq_net::Error::Session(SessionError::Unauthorized))
		));

		let limited = client.auth().add("token").unwrap();
		refuse(Reason::Limit).await;
		let start = kio::clock::now();
		let again = admissions.next().await.unwrap();
		assert_eq!(presented(&again), b"token");
		assert!(kio::clock::now() > start, "presented again without a backoff");
		again.grant(lease::Consumer::fixed(grant("b", 3000)));
		limited.answered().await.unwrap();
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	}

	#[tokio::test(start_paused = true)]
	async fn an_in_band_recheck_cannot_apply_an_invalid_label() {
		let (auth, mut admissions) = super::super::Auth::embedded("test");
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let request = auth.request(moq_auth::Transport::Quic, "/room");
		let (lease, ()) = tokio::join!(auth.admit(request), async {
			admissions.next().await.unwrap().grant(consumer);
		});
		let (client, supervising) = sessions(lease.unwrap()).await;
		let mut invalid = grant("a", 3000);
		invalid.label = Some("project/*".into());
		producer.update(invalid);
		assert!(supervising.await.unwrap().to_string().contains("invalid stats label"));
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	}

	#[tokio::test(start_paused = true)]
	async fn an_invalid_label_added_before_protocol_setup_is_refused() {
		let _clock = manual();
		refused_before_setup(
			|grant| grant.label = Some("project/*".into()),
			SessionError::Unauthorized,
		)
		.await;
	}

	/// Setup holds the grant it reads to the root, mounts, and link admission bound the session to.
	#[tokio::test(start_paused = true)]
	async fn a_moved_root_mount_or_link_before_protocol_setup_is_refused() {
		let _clock = manual();
		type Change = fn(&mut moq_auth::Grant);
		let changes: [Change; 3] = [
			|grant| grant.root = Some("elsewhere".into()),
			|grant| {
				grant.mounts.insert("m".into(), "other".into());
			},
			|grant| grant.link = Some(moq_auth::Link::Peer),
		];
		for change in changes {
			refused_before_setup(change, SessionError::Unauthorized).await;
		}
	}

	/// Setup checks the metadata of the grant it reads, which can postdate admission's checks.
	#[tokio::test(start_paused = true)]
	async fn invalid_metadata_added_before_protocol_setup_is_refused() {
		let _clock = manual();
		refused_before_setup(
			|grant| {
				grant.metadata.insert(String::new(), "alice".into());
			},
			SessionError::Unauthorized,
		)
		.await;
	}

	#[tokio::test(start_paused = true)]
	async fn a_grant_expiring_before_protocol_setup_is_refused_as_expired() {
		let clock = manual();
		refused_before_setup(
			|_| {
				// Expire the grant before the client's independent SETUP deadline.
				clock.advance(Duration::from_secs(2));
			},
			SessionError::Expired,
		)
		.await;
	}

	/// Admit a session, apply `change` to its grant before protocol setup, and check
	/// that setup refuses it as a failure.
	async fn refused_before_setup(change: impl FnOnce(&mut moq_auth::Grant), expected: SessionError) {
		let initial = grant("a", 1);
		let (producer, consumer) = lease::Producer::new(initial.clone());
		let registry = moq_net::stats::Registry::new(Default::default());
		let stats = registry
			.tier(moq_net::stats::Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("room")));
		let lease = super::super::Lease::new("/room", consumer)
			.unwrap()
			.with_stats(stats.clone());
		let (client_transport, server) = transports().await;
		let now = moq_net::clock::Instant::now();
		let origin = moq_tokio::origin::spawn();
		let client = moq_net::Client::new()
			.with_versions("moq-lite-07".parse::<moq_net::Version>().unwrap().into())
			.with_publisher(origin.consume());
		let connecting = async {
			let (session, driver) = client.connect(now, client_transport).await.unwrap();
			(session, tokio::spawn(crate::task::boxed(moq_net::clock::run(driver))))
		};
		let refusing = async {
			let mut request = moq_net::Server::new()
				.with_versions("moq-lite-07".parse::<moq_net::Version>().unwrap().into())
				.with_subscriber(origin)
				.with_stats(stats.clone())
				.handshake(now, server)
				.await
				.unwrap();
			let mut changed = initial;
			change(&mut changed);
			producer.update(changed);
			let error = lease
				.preparing(request.auth(), request.requests(), request.role())
				.err()
				.expect("setup must refuse the grant");
			assert_eq!(SessionError::from(&error), expected);
			request.close(error);
		};
		let ((session, driver), ()) = tokio::join!(connecting, refusing);
		let error = driver.await.unwrap();
		assert_eq!(error.session(), Some(&expected), "{error:?}");
		drop(session);
		drop(stats);
		let presence = registry.snapshot().sessions()[0].1;
		assert_eq!(presence.sessions_ended, 1);
		let failure = if expected == SessionError::Expired {
			moq_net::stats::Failure::Expired
		} else {
			moq_net::stats::Failure::Application
		};
		assert_eq!(
			presence.sessions_failed.count(failure),
			1,
			"an admitted session refused before SETUP is a failure"
		);
	}

	#[tokio::test(start_paused = true)]
	async fn an_invalid_attachment_is_refused_without_losing_the_existing_grant() {
		let (lease, mut admissions) = admission(grant("a", 3000)).await;
		let (client, supervising) = sessions(lease).await;
		let invalid = present(&client, "invalid");
		let mut label = grant("a", 3000);
		label.label = Some("project/*".into());
		admissions.next().await.unwrap().grant(lease::Consumer::fixed(label));
		// A grant the relay cannot use is the decider's fault, and asking again gets the
		// same answer, so the token is refused for good rather than as an outage.
		let refused = invalid.await.unwrap();
		assert!(
			matches!(refused, Err(moq_net::Error::Session(SessionError::Unauthorized))),
			"{refused:?}"
		);
		assert!(
			!supervising.is_finished(),
			"a refused attachment ended the initial grant"
		);
		let auth = client.auth();
		let (result, ()) = tokio::join!(added(&auth, "valid"), async {
			let admission = admissions.next().await.unwrap();
			assert_eq!(presented(&admission), b"valid");
			admission.grant(lease::Consumer::fixed(grant("a", 3000)));
		});
		result.unwrap();
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	#[tokio::test(start_paused = true)]
	async fn an_in_band_token_arrives_as_an_attachment() {
		let (lease, mut admissions) = admission(grant("a", 3000)).await;
		let (client, supervising) = sessions(lease).await;
		let auth = client.auth();
		let (token, ()) = tokio::join!(added(&auth, "replacement"), async {
			let admission = admissions.next().await.unwrap();
			assert!(admission.attached(), "an in-band token arrived as a new session");
			admission.grant(lease::Consumer::fixed(grant("a", 3000)));
		});
		token.unwrap();
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	fn capped(prefix: &str, publish: Option<u64>, subscribe: Option<u64>) -> Grant {
		let mut grant = grant(prefix, 3000);
		grant.publish.rate = publish.map(|bps| moq_auth::Rate::from_bps(bps).unwrap());
		grant.subscribe.rate = subscribe.map(|bps| moq_auth::Rate::from_bps(bps).unwrap());
		grant
	}

	fn rate(bps: u64) -> Option<moq_auth::Rate> {
		Some(moq_auth::Rate::from_bps(bps).unwrap())
	}

	/// A pacer that records every set of caps it applies.
	fn recorder() -> (Pacer, std::sync::Arc<std::sync::Mutex<Vec<Caps>>>) {
		let applied = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let record = applied.clone();
		(Pacer::new(move |caps| record.lock().unwrap().push(caps)), applied)
	}

	/// A session admitted on `initial`, held to its caps by `pacer`.
	pub(super) async fn paced(
		initial: lease::Consumer,
		pacer: Option<Pacer>,
	) -> (super::super::Lease, super::super::Admissions) {
		let (auth, mut admissions) = super::super::Auth::embedded("test");
		let request = auth.request(moq_auth::Transport::Quic, "/room");
		let (lease, ()) = tokio::join!(auth.admit_paced(request, pacer), async {
			admissions.next().await.unwrap().grant(initial);
		});
		(lease.unwrap(), admissions)
	}

	/// A gateway lease whose grant changed its caps after the lease applied them, while
	/// the session's SETUP was pending, holds the transport to the new caps from the start.
	#[tokio::test(start_paused = true)]
	async fn a_gateway_cap_changed_before_setup_reaches_its_transport() {
		use moq_net::bandwidth::{Cap, Limit, Rate};
		let mut publish = Limit::default();
		let limits = super::super::Limits {
			publish: Some(publish.clone()),
			..Default::default()
		};
		let (producer, consumer) = lease::Producer::new(capped("a", Some(8_000), None));
		let lease = super::super::Lease::gateway("/room", consumer, limits).unwrap();
		assert_eq!(publish.get(), Some(Cap::new(Rate::from_bps(8_000))));

		producer.update(capped("a", Some(4_000), None));
		let (_client, _session, lease) = connect(lease).await;
		assert_eq!(publish.get(), Some(Cap::new(Rate::from_bps(4_000))));
		assert_eq!(lease.caps(), Caps::of(&capped("a", Some(4_000), None)));
	}

	/// In-band tokens join the caps: the highest holds, an uncapped grant lifts it, and a
	/// re-check that caps that grant restores the highest. Each change reaches the
	/// live connection.
	#[tokio::test(start_paused = true)]
	async fn the_union_of_credentials_paces_the_connection() {
		let (pacer, applied) = recorder();
		let initial = lease::Consumer::fixed(capped("a", Some(1_000), None));
		let (lease, mut admissions) = paced(initial, Some(pacer)).await;
		assert_eq!(
			lease.caps(),
			Caps {
				publish: rate(1_000),
				subscribe: None
			}
		);
		let (client, supervising) = sessions(lease).await;
		let auth = client.auth();

		let (higher, ()) = tokio::join!(added(&auth, "higher"), async {
			let higher = capped("a", Some(4_000), None);
			admissions.next().await.unwrap().grant(lease::Consumer::fixed(higher));
		});
		// Held, since dropping a token withdraws its credential.
		let _higher = higher.unwrap();
		let (producer, uncapped) = lease::Producer::new(capped("a", None, None));
		let (lifted, ()) = tokio::join!(added(&auth, "uncapped"), async {
			admissions.next().await.unwrap().grant(uncapped);
		});
		let _lifted = lifted.unwrap();
		// The auth server caps the grant it had left uncapped.
		producer.update(capped("a", Some(2_000), None));
		while applied.lock().unwrap().len() < 3 {
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
		let highest = Caps {
			publish: rate(4_000),
			subscribe: None,
		};
		assert_eq!(*applied.lock().unwrap(), [highest, Caps::default(), highest]);
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	/// Without a pacer, a capped in-band token is refused, and the session keeps its grant.
	#[tokio::test(start_paused = true)]
	async fn an_unpaced_session_refuses_a_capped_token() {
		let (lease, mut admissions) = admission(grant("a", 3000)).await;
		let (client, supervising) = sessions(lease).await;
		let auth = client.auth();
		let (result, ()) = tokio::join!(added(&auth, "capped"), async {
			let capped = capped("a", None, Some(8_000));
			admissions.next().await.unwrap().grant(lease::Consumer::fixed(capped));
		});
		assert!(result.is_err(), "the cap was discarded");
		assert!(!supervising.is_finished(), "a refused token ended the session");
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	/// Without a pacer, a re-check that adds a cap ends the session rather than drop it.
	#[tokio::test(start_paused = true)]
	async fn an_unpaced_session_ends_when_rechecked_into_a_cap() {
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let (lease, _admissions) = paced(consumer, None).await;
		let (client, supervising) = sessions(lease).await;
		producer.update(capped("a", Some(8_000), None));
		let reason = supervising.await.unwrap();
		assert_eq!(reason.to_string(), caps::UNENFORCED);
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	}

	/// How a lease ends decides how its session's stats count the end: an expired grant as
	/// `expired`, a shutdown as clean, and any other reason as `application`.
	#[tokio::test(start_paused = true)]
	async fn a_lease_end_counts_by_its_reason() {
		use moq_net::stats::Failure;
		for (reason, failed) in [
			(lease::Reason::Expired, Some(Failure::Expired)),
			(lease::Reason::Shutdown, None),
			(lease::Reason::Refused, Some(Failure::Application)),
		] {
			let (producer, consumer) = lease::Producer::new(grant("a", 3000));
			let registry = moq_net::stats::Registry::new(Default::default());
			let stats = registry
				.tier(moq_net::stats::Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("room")));
			let lease = super::super::Lease::new("/room", consumer).unwrap().with_stats(stats);
			let (client, supervising) = sessions(lease).await;
			producer.revoke(reason.clone());
			supervising.await.unwrap();
			client.closed().await;
			drop(client);
			// The server's driver releases the stats once its transport has closed.
			kio::clock::sleep(Duration::from_secs(1)).await;
			let presence = registry.snapshot().sessions()[0].1;
			assert_eq!(presence.sessions_ended, 1, "{reason}");
			for kind in Failure::ALL {
				let expected = u64::from(failed == Some(*kind));
				assert_eq!(presence.sessions_failed.count(*kind), expected, "{reason}: {kind:?}");
			}
		}
	}

	/// A replacement keeps the session alive past the first credential's expiry.
	#[tokio::test(start_paused = true)]
	async fn a_superseded_expiry_does_not_end_the_session() {
		let (auth, mut admissions) = super::super::Auth::embedded("test");
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let request = auth.request(moq_auth::Transport::Quic, "/room");
		let (lease, ()) = tokio::join!(auth.admit(request), async {
			admissions.next().await.unwrap().grant(consumer);
		});
		let (client, session, mut lease) = connect(lease.unwrap()).await;
		let (close, closing) = tokio::sync::oneshot::channel::<()>();
		let server = tokio::spawn(crate::task::boxed(async move {
			tokio::select! {
				reason = lease.ended() => panic!("the replacement did not keep the session: {reason}"),
				_ = closing => drop(lease.close("closed", Default::default())),
			}
		}));

		let auth = client.auth();
		let (token, ()) = tokio::join!(added(&auth, "replacement"), async {
			admissions
				.next()
				.await
				.unwrap()
				.grant(lease::Consumer::fixed(grant("a", 3000)));
		});
		// Held, since dropping the handle withdraws the replacement.
		let _token = token.unwrap();
		producer.revoke(lease::Reason::Expired);
		tokio::time::advance(Duration::from_secs(1)).await;
		assert!(!server.is_finished(), "the first credential's expiry ended the session");

		close.send(()).unwrap();
		server.await.unwrap();
		drop(session);
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	}

	#[tokio::test(start_paused = true)]
	async fn an_outage_refuses_transiently_and_never_extends_the_expiry() {
		let clock = manual();
		let (lease, mut admissions) = admission(grant("a", 30)).await;
		let (client, mut supervising) = sessions(lease).await;
		let mut adding = present(&client, "replacement");
		for attempt in 0..3 {
			let admission = admissions.next().await.unwrap();
			assert_eq!(presented(&admission), b"replacement", "attempt {attempt}");
			admission.refuse(super::super::Error::Unavailable("auth server down".into()));
			// The refusal may pass, so the client presents the token again after a backoff
			// shorter than each step below, rather than ending it.
			assert!(
				settles_pending(&mut adding).await,
				"a transient refusal ended the token"
			);
			clock.advance(Duration::from_secs(5));
		}
		clock.advance(Duration::from_secs(15) - Duration::from_nanos(1));
		assert!(
			settles_pending(&mut supervising).await,
			"the session ended before its only accepted grant expired"
		);
		clock.advance(Duration::from_nanos(1));
		assert_eq!(supervising.await.unwrap(), lease::Reason::Expired);
		// Not asserted as `Expired`: moq-net's own AUTH deadline lapses at this same
		// instant, and the client's transport can break before the close code lands.
		client.closed().await;
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		adding.abort();
	}

	/// Present `token` in the background, as a peer whose credit allows it.
	fn present(client: &moq_net::Session, token: &'static str) -> tokio::task::JoinHandle<Result<(), moq_net::Error>> {
		let auth = client.auth();
		tokio::spawn(crate::task::boxed(async move { added(&auth, token).await.map(drop) }))
	}

	/// A token past the verification limit waits for a slot rather than being refused,
	/// and reaches the decider once one frees.
	#[tokio::test(start_paused = true)]
	async fn a_token_over_the_limit_waits_for_a_slot() {
		let (lease, mut admissions) = admission_with(grant("a", 3000), 2).await;
		let (client, supervising) = sessions(lease).await;
		let first = present(&client, "first");
		let mut held = vec![admissions.next().await.unwrap()];
		let _second = present(&client, "second");
		held.push(admissions.next().await.unwrap());

		let third = present(&client, "third");
		assert!(
			kio::clock::timeout(Duration::from_secs(5), admissions.next())
				.await
				.is_err(),
			"a token past the limit reached the decider"
		);
		assert!(
			!third.is_finished(),
			"a token past the limit was answered without a slot"
		);

		held.remove(0).grant(lease::Consumer::fixed(grant("a", 3000)));
		first.await.unwrap().unwrap();
		let admission = admissions.next().await.unwrap();
		assert_eq!(presented(&admission), b"third");
		admission.grant(lease::Consumer::fixed(grant("a", 3000)));
		third.await.unwrap().unwrap();
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	/// A waiting token whose admission times out is refused without reaching the
	/// decider, while the check it waited behind keeps its slot past the timeout. The
	/// refusal may pass, so the client keeps presenting both tokens.
	#[tokio::test(start_paused = true)]
	async fn a_waiting_token_times_out_without_reaching_the_decider() {
		let (lease, mut admissions) = admission_with(grant("a", 3000), 1).await;
		let (client, supervising) = sessions(lease).await;
		let slow = present(&client, "slow");
		let held = admissions.next().await.unwrap();
		let waiting = present(&client, "waiting");
		// Past the ten-second admission timeout, and the retries that follow it.
		kio::clock::sleep(Duration::from_secs(30)).await;
		assert!(
			!waiting.is_finished() && !slow.is_finished(),
			"a transient refusal ended a token"
		);
		assert!(
			admissions.next().now_or_never().is_none(),
			"a timed-out check released its slot"
		);

		// Withdrawn, the retried tokens leave the queue. The decider giving up frees the
		// slot for the next token, not the expired one.
		slow.abort();
		waiting.abort();
		let _ = slow.await;
		let _ = waiting.await;
		drop(held);
		let _next = present(&client, "next");
		let admission = admissions.next().await.unwrap();
		assert_eq!(presented(&admission), b"next");
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	#[tokio::test(start_paused = true)]
	async fn renewal_outlives_the_initial_credential_and_withdrawal_ends_only_its_grant() {
		let clock = manual();
		let (lease, mut admissions) = admission(grant("a", 3)).await;
		let (client, mut supervising) = sessions(lease).await;
		let auth = client.auth();
		let (token, ()) = tokio::join!(added(&auth, "replacement"), async {
			let admission = admissions.next().await.unwrap();
			assert_eq!(presented(&admission), b"replacement");
			admission.grant(lease::Consumer::fixed(grant("a", 20)));
		});
		let token = token.unwrap();
		clock.advance(Duration::from_secs(4));
		assert!(
			settles_pending(&mut supervising).await,
			"renewed connection ended with its first credential"
		);
		assert!(token.closed().now_or_never().is_none());
		drop(token);
		assert_eq!(supervising.await.unwrap(), lease::Reason::Dropped);
	}

	/// A session whose owner lease expires in three seconds, recording its stats, with a
	/// replacement token granted on `replacement` and its owner's grant expired, so only
	/// the in-band credential holds it. Returns the owner, which hears how the lease ended.
	async fn renewed(
		clock: &kio::clock::Installed,
		replacement: lease::Consumer,
	) -> (
		lease::Producer,
		moq_net::stats::Registry,
		moq_net::Session,
		moq_net::Session,
		super::super::Lease,
		moq_net::auth::Credential,
	) {
		let (auth, mut admissions) = super::super::Auth::embedded("test");
		let (owner, consumer) = lease::Producer::new(grant("a", 3));
		let request = auth.request(moq_auth::Transport::Quic, "/room");
		let (lease, ()) = tokio::join!(auth.admit(request), async {
			admissions.next().await.unwrap().grant(consumer);
		});
		let registry = moq_net::stats::Registry::new(Default::default());
		let stats = registry
			.tier(moq_net::stats::Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("room")));
		let (client, session, mut lease) = connect(lease.unwrap().with_stats(stats)).await;
		let auth = client.auth();
		let (token, ()) = tokio::join!(
			async {
				tokio::select! {
					reason = lease.ended() => panic!("the lease ended while renewing: {reason}"),
					token = added(&auth, "replacement") => token.unwrap(),
				}
			},
			async { admissions.next().await.unwrap().grant(replacement) },
		);
		clock.advance(Duration::from_secs(4));
		assert!(
			settles_pending(lease.ended()).await,
			"the replacement did not outlive the owner's grant"
		);
		(owner, registry, client, session, lease, token)
	}

	/// A lease that asks its session to reconnect drains it as a shutdown would while the
	/// relay keeps running: the client hears a GOAWAY back to this relay and stays served
	/// until the drain deadline closes it.
	#[tokio::test(start_paused = true)]
	async fn a_reconnect_drains_the_session_with_a_goaway() {
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let lease = super::super::Lease::new("/room", consumer).unwrap();
		let (published, received) = (moq_tokio::origin::spawn(), moq_tokio::origin::spawn());
		let mut routes = received.consume().routes();
		let (client, session, lease) = connect_origins(lease, published.clone(), received).await;
		let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
		let supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		let _route = published.route("a/cam", Default::default()).unwrap();
		let announced = routes.next().await.expect("the broadcast is announced");
		assert_eq!(announced.kind, moq_net::origin::RouteKind::Start);

		assert_eq!(producer.revoke(lease::Reason::Reconnect), lease::Reason::Reconnect);
		let draining = client.draining();
		let goaway = kio::wait(|waiter| draining.poll(waiter))
			.await
			.expect("a GOAWAY before the close");
		assert_eq!(goaway.uri(), "", "the GOAWAY points back at this relay");
		// The client's route ranks last here, so readers prefer the session replacing this one,
		// but it stays: the session keeps its grant while draining.
		let reranked = routes.next().await.expect("the route is reranked");
		assert_eq!(
			reranked.kind,
			moq_net::origin::RouteKind::Update,
			"the session lost its grant while draining"
		);
		assert!(
			reranked.announce.route.draining(),
			"the route does not drain: {reranked:?}"
		);
		assert!(
			settles_pending(routes.next()).await,
			"the session lost its grant while draining"
		);
		kio::clock::sleep(Duration::from_secs(3)).await;
		assert!(
			!supervising.is_finished(),
			"the session is served until the drain deadline"
		);
		supervising.await.unwrap().expect("a drained session is no failure");
		client.closed().await;
	}

	/// Only the connection lease asks the session to reconnect: an in-band credential
	/// outliving it does not hold the drain back.
	#[tokio::test(start_paused = true)]
	async fn a_connection_reconnect_drains_past_an_attachment() {
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let (lease, mut admissions) = paced(consumer, None).await;
		let (client, session, lease) = connect(lease).await;
		let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
		let supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		let auth = client.auth();
		let (token, ()) = tokio::join!(added(&auth, "attached"), async {
			admissions
				.next()
				.await
				.unwrap()
				.grant(lease::Consumer::fixed(grant("a", 3000)));
		});
		let _token = token.unwrap();

		producer.revoke(lease::Reason::Reconnect);
		let draining = client.draining();
		assert!(
			!settles_pending(kio::wait(|waiter| draining.poll(waiter))).await,
			"the attachment held back the GOAWAY"
		);
		supervising.await.unwrap().expect("a drained session is no failure");
	}

	/// An in-band credential revoked with a reconnect while others still cover the
	/// session is withdrawn like any other: the session stays, with no GOAWAY.
	#[tokio::test(start_paused = true)]
	async fn an_attachment_reconnect_withdraws_only_it() {
		let (_producer, consumer) = lease::Producer::new(grant("a", 3000));
		let (lease, mut admissions) = paced(consumer, None).await;
		let (client, session, lease) = connect(lease).await;
		let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
		let mut supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		let auth = client.auth();
		let (attached, consumer) = lease::Producer::new(grant("a", 3000));
		let (token, ()) = tokio::join!(added(&auth, "attached"), async {
			admissions.next().await.unwrap().grant(consumer);
		});
		let _token = token.unwrap();

		attached.revoke(lease::Reason::Reconnect);
		assert!(
			settles_pending(&mut supervising).await,
			"the attachment's reconnect ended the session"
		);
		assert!(
			!matches!(
				client.draining().poll(&kio::Waiter::noop()),
				std::task::Poll::Ready(Ok(_))
			),
			"a GOAWAY was sent"
		);
	}

	/// Keep both ends open despite GOAWAY. An accepted peer, like a client, must
	/// hold the dialed link open until the deadline.
	#[tokio::test(start_paused = true)]
	async fn forced_drain_distinguishes_clients_and_links() {
		let clock = manual();
		let window = Duration::from_secs(5);
		for (accepted, dialed, expected) in [
			(None, false, (1, 0)),
			(None, true, (2, 1)),
			(Some(moq_auth::Link::Peer), true, (2, 2)),
		] {
			let mut grant = grant("a", 3000);
			grant.link = accepted;
			let (_producer, consumer) = lease::Producer::new(grant);
			let lease = super::super::Lease::new("/room", consumer).unwrap();
			let (client, session, lease) = connect(lease).await;
			let (trigger, shutdown) = crate::shutdown::Observer::new(window);
			let serving = shutdown.serve();
			let link = dialed.then(|| shutdown.serve_link());
			let supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
				session, lease, serving, None,
			)));
			let draining = client.draining();
			trigger.start();
			kio::wait(|waiter| draining.poll(waiter)).await.expect("GOAWAY");
			let mut drain = tokio::spawn(async move {
				if let Some(link) = link {
					link.drain_dialed(Some(&client.clone().into()), None).await;
				} else {
					client.closed().await;
				}
			});
			assert!(settles_pending(&mut drain).await);
			clock.advance(window);
			drain.await.unwrap();
			supervising.await.unwrap().unwrap();
			let summary = shutdown.drained().await;
			assert_eq!((summary.forced, summary.forced_links), expected);
		}
	}

	/// A reconnect drain is no shutdown's on its own, but a shutdown starting during it
	/// waits on the session and counts it among those its deadline force-closed.
	#[tokio::test(start_paused = true)]
	async fn a_shutdown_counts_the_reconnect_drain_it_finds() {
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let lease = super::super::Lease::new("/room", consumer).unwrap();
		let (client, session, lease) = connect(lease).await;
		let (trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
		let mut supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		producer.revoke(lease::Reason::Reconnect);
		let draining = client.draining();
		kio::wait(|waiter| draining.poll(waiter))
			.await
			.expect("a GOAWAY before the close");
		assert_eq!(shutdown.draining_count(), 0, "a reconnect alone is no shutdown's drain");

		trigger.start();
		assert!(settles_pending(&mut supervising).await, "the drain ended early");
		assert_eq!(shutdown.draining_count(), 1, "the shutdown does not wait on the drain");
		supervising.await.unwrap().expect("a drained session is no failure");
		assert_eq!(shutdown.drained().await.forced, 1);
	}

	/// A zero final timeout leaves a peer's reconnect grace intact until shutdown.
	#[tokio::test(start_paused = true)]
	async fn final_shutdown_caps_a_peer_reconnect() {
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let lease = super::super::Lease::new("/room", consumer).unwrap();
		let (client, session, lease) = connect(lease).await;
		let (_, external) = crate::shutdown::Observer::new(Duration::from_secs(5));
		let (finish, peers) = crate::shutdown::Observer::new(Duration::ZERO);
		let serving = peers.with_external(&external).serve();
		let supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session, lease, serving, None,
		)));
		producer.revoke(lease::Reason::Reconnect);
		let draining = client.draining();
		kio::wait(|waiter| draining.poll(waiter))
			.await
			.expect("reconnect GOAWAY");
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(!supervising.is_finished());
		finish.start();
		kio::clock::timeout(Duration::from_secs(1), supervising)
			.await
			.expect("final drain waited for reconnect grace")
			.unwrap()
			.unwrap();
	}

	/// The session's last credential revoked with a reconnect drains the session, as the
	/// connection lease does, rather than closing it with no GOAWAY. A connection lease
	/// revoked after its grant expired has already left the session and drains nothing.
	#[tokio::test(start_paused = true)]
	async fn a_last_attachment_reconnect_drains_the_session() {
		let clock = manual();
		let (replacement, consumer) = lease::Producer::new(grant("a", 3000));
		let (owner, _registry, client, session, lease, _token) = renewed(&clock, consumer).await;
		let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
		let mut supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		assert_eq!(owner.revoke(lease::Reason::Reconnect), lease::Reason::Reconnect);
		let draining = client.draining();
		assert!(
			settles_pending(kio::wait(|waiter| draining.poll(waiter))).await,
			"the expired connection lease drained the session"
		);

		replacement.revoke(lease::Reason::Reconnect);
		let goaway = kio::wait(|waiter| draining.poll(waiter))
			.await
			.expect("a GOAWAY before the close");
		assert_eq!(goaway.uri(), "", "the GOAWAY points back at this relay");
		assert!(
			settles_pending(&mut supervising).await,
			"the session is served until the drain deadline"
		);
		clock.advance(Duration::from_secs(5));
		supervising.await.unwrap().expect("a drained session is no failure");
		client.closed().await;
	}

	/// A shutdown drain keeps enforcing the lease: a revocation mid-drain closes the
	/// session at once instead of serving it until the deadline, and is no forced close.
	#[tokio::test(start_paused = true)]
	async fn a_revocation_closes_a_shutdown_draining_session() {
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let (lease, _admissions) = paced(consumer, None).await;
		let (client, session, lease) = connect(lease).await;
		let (trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
		let supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		trigger.start();
		let draining = client.draining();
		kio::wait(|waiter| draining.poll(waiter))
			.await
			.expect("a GOAWAY before the close");

		producer.revoke(lease::Reason::Refused);
		kio::clock::timeout(Duration::from_secs(1), supervising)
			.await
			.expect("the revoked session was served until the drain deadline")
			.unwrap()
			.expect("a revoked session is no failure");
		assert_eq!(shutdown.drained().await.forced, 0, "a revocation is no forced close");
	}

	/// A gateway lease, with no in-band credentials, still expires its session during a
	/// shutdown drain, and drains past its grant once it asks for a reconnect.
	#[tokio::test(start_paused = true)]
	async fn a_gateway_lease_is_enforced_while_draining() {
		let clock = manual();
		let lease = super::super::Lease::new("/room", lease::Consumer::fixed(grant("a", 3))).unwrap();
		let publisher = || moq_net::Client::new().with_publisher(moq_tokio::origin::spawn().consume());
		let (client, session, lease, _driving) =
			connect_with(lease, publisher(), moq_tokio::origin::spawn(), false).await;
		let (trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(10));
		let mut supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		trigger.start();
		let draining = client.draining();
		kio::wait(|waiter| draining.poll(waiter))
			.await
			.expect("a GOAWAY before the close");
		assert!(settles_pending(&mut supervising).await, "the drain ended early");
		clock.advance(Duration::from_secs(4));
		supervising.await.unwrap().expect("an expired session is no failure");
		assert_eq!(shutdown.drained().await.forced, 0, "an expiry is no forced close");

		let (producer, consumer) = lease::Producer::new(grant("a", 3));
		let lease = super::super::Lease::new("/room", consumer).unwrap();
		let (client, session, lease, _driving) =
			connect_with(lease, publisher(), moq_tokio::origin::spawn(), false).await;
		let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(10));
		let mut supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		producer.revoke(lease::Reason::Reconnect);
		let draining = client.draining();
		kio::wait(|waiter| draining.poll(waiter))
			.await
			.expect("a GOAWAY before the close");
		clock.advance(Duration::from_secs(4));
		assert!(
			settles_pending(&mut supervising).await,
			"the reconnecting grant's expiry cut the drain short"
		);
		clock.advance(Duration::from_secs(10));
		supervising.await.unwrap().expect("a drained session is no failure");
	}

	/// A reconnect drain keeps the reconnecting credential's grant while still enforcing
	/// every other one: an attachment expiring mid-drain is withdrawn at once, and a token
	/// whose verdict arrives mid-drain is attached. (A client stops presenting tokens once
	/// it hears the GOAWAY, so the token is presented before it.)
	#[tokio::test(start_paused = true)]
	async fn a_reconnect_drain_still_expires_and_attaches_in_band() {
		let clock = manual();
		let (owner, consumer) = lease::Producer::new(grant("a", 3000));
		let (lease, mut admissions) = paced(consumer, None).await;
		let (client, session, lease) = connect(lease).await;
		let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(10));
		let mut supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		let auth = client.auth();
		let (expiring, ()) = tokio::join!(added(&auth, "expiring"), async {
			admissions
				.next()
				.await
				.unwrap()
				.grant(lease::Consumer::fixed(grant("a", 3)));
		});
		let expiring = expiring.unwrap();
		let late = auth.add("late").unwrap();
		let admission = admissions.next().await.unwrap();
		assert_eq!(admission.request.token.as_ref().unwrap().value, b"late"[..]);

		owner.revoke(lease::Reason::Reconnect);
		let draining = client.draining();
		kio::wait(|waiter| draining.poll(waiter))
			.await
			.expect("a GOAWAY before the close");
		admission.grant(lease::Consumer::fixed(grant("a", 3000)));
		late.answered()
			.await
			.expect("a verdict given mid-drain was not attached");

		clock.advance(Duration::from_secs(4));
		assert!(
			!settles_pending(expiring.closed()).await,
			"an attachment outlived its expiry during the drain"
		);
		assert!(
			settles_pending(&mut supervising).await,
			"the drain ended before its deadline"
		);
		assert!(
			late.closed().now_or_never().is_none(),
			"the drain withdrew a live attachment"
		);
		clock.advance(Duration::from_secs(10));
		supervising.await.unwrap().expect("a drained session is no failure");
	}

	/// A connection lease that asks for a reconnect before the client's setup AUTH was
	/// read still answers it with the grant the drain keeps, rather than refusing it.
	#[tokio::test(start_paused = true)]
	async fn a_reconnect_before_the_setup_auth_still_grants_it() {
		let (owner, consumer) = lease::Producer::new(grant("a", 3000));
		let (lease, _admissions) = paced(consumer, None).await;
		let (client, session, lease) = connect(lease).await;
		owner.revoke(lease::Reason::Reconnect);
		let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
		let _supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		let mut granted = client.auth().grant();
		let grant = kio::wait(|waiter| granted.poll_changed(waiter))
			.await
			.expect("the setup AUTH was never answered")
			.expect("the setup AUTH was refused");
		assert!(!grant.publish.is_empty(), "the setup AUTH was refused");
	}

	/// A shutdown starting while a reconnect drain's deadline close is still in flight
	/// waits on that session and counts it forced.
	#[tokio::test(start_paused = true)]
	async fn a_shutdown_counts_a_reconnect_drain_still_closing() {
		let clock = manual();
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let lease = super::super::Lease::new("/room", consumer).unwrap();
		let publisher = || moq_net::Client::new().with_publisher(moq_tokio::origin::spawn().consume());
		let (client, session, lease, driving) =
			connect_with(lease, publisher(), moq_tokio::origin::spawn(), true).await;
		let (trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
		let mut supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
			session,
			lease,
			shutdown.serve(),
			None,
		)));
		producer.revoke(lease::Reason::Reconnect);
		let draining = client.draining();
		kio::wait(|waiter| draining.poll(waiter))
			.await
			.expect("a GOAWAY before the close");

		// The server driver stalls, so the deadline's close stays in flight.
		*driving.write().unwrap_or_else(|_| panic!("driver gate closed")) = false;
		clock.advance(Duration::from_secs(5));
		assert!(settles_pending(&mut supervising).await, "the close did not stall");
		trigger.start();
		assert!(settles_pending(&mut supervising).await, "the close did not stall");
		assert_eq!(
			shutdown.draining_count(),
			1,
			"the shutdown does not wait on the closing drain"
		);

		*driving.write().unwrap_or_else(|_| panic!("driver gate closed")) = true;
		supervising.await.unwrap().expect("a drained session is no failure");
		assert_eq!(shutdown.drained().await.forced, 1);
	}

	/// A peer that closes a session held only by in-band credentials closes it cleanly:
	/// the close withdraws those credentials, which is its effect, not a verdict.
	#[tokio::test(start_paused = true)]
	async fn a_clean_close_is_not_a_revocation() {
		let clock = manual();
		// The close and the withdrawals it causes wake the supervisor together, and an
		// unbiased select picks between them at random, so repeat until the order is hit.
		for _ in 0..16 {
			let (owner, registry, client, session, lease, _token) =
				renewed(&clock, lease::Consumer::fixed(grant("a", 3000))).await;
			let supervising = tokio::spawn(crate::task::boxed(crate::connection::supervise(
				session,
				lease,
				crate::shutdown::Observer::disabled().serve(),
				None,
			)));
			tokio::task::yield_now().await;
			client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
			assert!(
				supervising.await.unwrap().is_err(),
				"the supervisor ended the session as a revocation"
			);
			assert_eq!(owner.closed().await.0, lease::Reason::from("closed"));
			drop(client);
			// The server's driver releases the stats once its transport has closed.
			#[expect(
				clippy::disallowed_methods,
				reason = "paused tokio settles the driver, beside the installed manual clock"
			)]
			tokio::time::sleep(Duration::from_secs(1)).await;
			let presence = registry.snapshot().sessions()[0].1;
			assert_eq!(presence.sessions_ended, 1);
			assert_eq!(presence.sessions_failed, Default::default());
		}
	}

	/// A peer that withdraws its last credential without closing is closed by the relay.
	#[tokio::test(start_paused = true)]
	async fn a_withdrawn_last_credential_closes_the_session_as_dropped() {
		let clock = manual();
		let (owner, _registry, client, session, lease, token) =
			renewed(&clock, lease::Consumer::fixed(grant("a", 3000))).await;
		drop(token);
		crate::connection::supervise(session, lease, crate::shutdown::Observer::disabled().serve(), None)
			.await
			.expect("the relay closed the session");
		assert_eq!(owner.closed().await.0, lease::Reason::Dropped);
		let closed = client.closed().await;
		assert!(
			matches!(closed, moq_net::Error::Session(SessionError::Unauthorized)),
			"{closed:?}"
		);
	}

	/// A verdict the decider gave before the transport closed outranks the close that
	/// withdrew its credential.
	#[tokio::test(start_paused = true)]
	async fn a_revocation_pending_at_the_close_is_still_reported() {
		let clock = manual();
		let (replacement, consumer) = lease::Producer::new(grant("a", 3000));
		let (owner, _registry, client, session, lease, _token) = renewed(&clock, consumer).await;
		replacement.revoke(lease::Reason::Refused);
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		session.closed().await;
		let supervised =
			crate::connection::supervise(session, lease, crate::shutdown::Observer::disabled().serve(), None).await;
		assert!(supervised.is_err());
		assert_eq!(owner.closed().await.0, lease::Reason::Refused);
	}

	#[tokio::test(start_paused = true)]
	async fn refused_and_different_root_tokens_leave_the_session_grant_unchanged() {
		let (lease, mut admissions) = admission(grant("a", 30)).await;
		let (client, supervising) = sessions(lease).await;
		let auth = client.auth();
		for refusal in [0, 1, 2] {
			let (result, ()) = tokio::join!(added(&auth, "bad"), async {
				let admission = admissions.next().await.unwrap();
				if refusal == 1 {
					let mut other = grant("b", 30);
					other.root = Some("other".into());
					admission.grant(lease::Consumer::fixed(other));
				} else if refusal == 2 {
					let mut other = grant("b", 30);
					other.subscribe = other.publish.access();
					other.publish = Default::default();
					admission.grant(lease::Consumer::fixed(other));
				} else {
					admission.refuse(super::super::Error::Refused(Default::default()));
				}
			});
			assert!(result.is_err());
		}
		assert!(!supervising.is_finished());
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	#[tokio::test(start_paused = true)]
	async fn attached_grants_update_union_and_withdraw_without_widening_setup_role() {
		let (lease, mut admissions) = admission(grant("a", 30)).await;
		let (client, supervising) = sessions(lease).await;
		let auth = client.auth();
		let mut wider = grant("b", 30);
		wider.subscribe.path = ["".parse().unwrap()].into_iter().collect();
		let (producer, consumer) = lease::Producer::new(wider);
		let (token, ()) = tokio::join!(added(&auth, "replacement"), async {
			admissions.next().await.unwrap().grant(consumer);
		});
		let token = token.unwrap();
		assert!(
			token.grant().peek().unwrap().subscribe.is_empty(),
			"publisher SETUP role widened"
		);
		let mut union = auth.grant();
		let current = union.peek().unwrap();
		assert!(current.publish.matches("a/cam"));
		assert!(current.publish.matches("b/cam"));
		producer.update(grant("c", 30));
		let updated = union.changed().await.unwrap().unwrap();
		assert!(updated.publish.matches("c/cam"));
		assert!(!updated.publish.matches("b/cam"));
		drop(token);
		let narrowed = union.changed().await.unwrap().unwrap();
		assert!(narrowed.publish.matches("a/cam"));
		assert!(!narrowed.publish.matches("c/cam"));
		assert!(!supervising.is_finished());
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	#[tokio::test(start_paused = true)]
	async fn an_empty_token_is_refused_once_the_connection_credential_changes_root() {
		let (auth, mut admissions) = super::super::Auth::embedded("test");
		let request = auth.request(moq_auth::Transport::Quic, "/room");
		let (owner, consumer) = lease::Producer::new(grant("a", 3000));
		let (lease, ()) = tokio::join!(auth.admit(request), async {
			admissions.next().await.unwrap().grant(consumer);
		});
		let (client, supervising) = sessions(lease.unwrap()).await;
		let auth = client.auth();
		let (token, ()) = tokio::join!(added(&auth, "replacement"), async {
			admissions
				.next()
				.await
				.unwrap()
				.grant(lease::Consumer::fixed(grant("a", 3000)));
		});
		let _token = token.unwrap();
		let mut moved = grant("a", 3000);
		moved.root = Some("other".into());
		owner.update(moved);
		tokio::task::yield_now().await;
		let result = added(&auth, "").await;
		assert!(
			matches!(result, Err(moq_net::Error::Session(SessionError::Unauthorized))),
			"an empty token reissued a credential the relay removed: {:?}",
			result.map(|token| token.grant().peek())
		);
		assert!(!supervising.is_finished());
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	/// A token the peer withdraws while it waits for a slot never reaches the decider,
	/// while a sent check keeps its slot after its token is withdrawn.
	#[tokio::test(start_paused = true)]
	async fn a_withdrawn_waiting_token_never_reaches_the_decider() {
		let (lease, mut admissions) = admission_with(grant("a", 3000), 1).await;
		let (client, supervising) = sessions(lease).await;
		let sent = present(&client, "sent");
		let held = admissions.next().await.unwrap();
		sent.abort();
		let _ = sent.await;

		let withdrawn = present(&client, "withdrawn");
		kio::clock::sleep(Duration::from_secs(1)).await;
		withdrawn.abort();
		let _ = withdrawn.await;
		let next = present(&client, "next");
		assert!(
			kio::clock::timeout(Duration::from_secs(1), admissions.next())
				.await
				.is_err(),
			"withdrawing a sent check released its slot"
		);

		held.grant(lease::Consumer::fixed(grant("a", 3000)));
		let admission = admissions.next().await.unwrap();
		assert_eq!(presented(&admission), b"next");
		admission.grant(lease::Consumer::fixed(grant("a", 3000)));
		next.await.unwrap().unwrap();
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	/// A credential that is not UTF-8 reaches the decider unchanged.
	#[tokio::test(start_paused = true)]
	async fn a_binary_token_is_attached_unchanged() {
		let (lease, mut admissions) = admission(grant("a", 3000)).await;
		let (client, supervising) = sessions(lease).await;
		let auth = client.auth();
		let binary: &[u8] = &[0xff, 0x00, 0xfe, b'&', b'=', 0x80];
		let (token, ()) = tokio::join!(added(&auth, binary.to_vec()), async {
			let admission = admissions.next().await.unwrap();
			assert!(admission.attached());
			assert_eq!(presented(&admission), binary);
			admission.grant(lease::Consumer::fixed(grant("a", 3000)));
		});
		token.unwrap();
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	#[tokio::test(start_paused = true)]
	async fn public_rule_sessions_refuse_tokens_as_unsupported() {
		let auth = super::super::Config {
			public_publish: vec!["".parse().unwrap()],
			..Default::default()
		}
		.init("test", &moq_tokio::tls::Connect::default(), false)
		.unwrap();
		let lease = auth
			.admit(auth.request(moq_auth::Transport::Quic, "/room"))
			.await
			.unwrap();
		let (client, supervising) = sessions(lease).await;
		assert!(matches!(
			added(&client.auth(), "token").await,
			Err(moq_net::Error::Stream(moq_net::StreamError::NotSupported))
		));
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}

	#[tokio::test(start_paused = true)]
	async fn certificate_sessions_refuse_tokens_as_unsupported_before_admission() {
		let (auth, mut admissions) = super::super::Auth::embedded("test");
		let mut request = auth.request(moq_auth::Transport::Quic, "/room");
		request.tls = Some({
			let mut peer = moq_auth::Peer::new("edge", "ab".repeat(32));
			peer.chain = vec!["ab".repeat(32)];
			peer.issuer = "test".into();
			peer
		});
		let (lease, ()) = tokio::join!(auth.admit(request), async {
			admissions
				.next()
				.await
				.unwrap()
				.grant(lease::Consumer::fixed(grant("a", 30)));
		});
		let (client, supervising) = sessions(lease.unwrap()).await;
		assert!(matches!(
			added(&client.auth(), "replacement").await,
			Err(moq_net::Error::Stream(moq_net::StreamError::NotSupported))
		));
		assert!(admissions.next().now_or_never().is_none());
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		supervising.abort();
		let _ = supervising.await;
	}
}
