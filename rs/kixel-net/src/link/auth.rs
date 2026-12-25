//! What each end's credentials earn it, and the Auth Streams that say so.

use std::{
	collections::BTreeMap,
	task::{Poll, ready},
	time::Duration,
};

use super::{CloseCode, Credential, Error, Reader, Refusal, ResetCode, Verdict, Writer, violation};
use crate::{
	auth::Grant,
	clock::{Deadline, Deadlines},
	transport::poll::{BiStreams, Session},
	wire::{self, AuthReply},
};

/// The credential in an end's SETUP, or the lack of one.
pub(super) const CONNECTION: u64 = 0;

/// What this end asked the peer about one of its own credentials.
struct Asking {
	/// `None` for the one its SETUP carried.
	credential: Option<Credential>,
	/// The peer's latest answer.
	verdict: Option<Verdict>,
}

/// Both ends' credentials and what they earn.
pub(super) struct State {
	/// The peer's, by an ID of this end's. `None` until decided.
	issued: BTreeMap<u64, Option<Verdict>>,
	/// This end's.
	asking: BTreeMap<u64, Asking>,
	next: u64,
}

impl State {
	pub fn new(grant: Option<Grant>) -> Self {
		let asking = Asking {
			credential: None,
			verdict: None,
		};
		Self {
			issued: BTreeMap::from([(CONNECTION, grant.map(Verdict::Granted))]),
			asking: BTreeMap::from([(CONNECTION, asking)]),
			next: CONNECTION + 1,
		}
	}

	fn id(&mut self) -> u64 {
		let id = self.next;
		self.next += 1;
		id
	}

	fn union<'a>(verdicts: impl Iterator<Item = Option<&'a Verdict>>) -> Grant {
		Grant::union(verdicts.filter_map(|verdict| match verdict {
			Some(Verdict::Granted(grant)) => Some(grant),
			Some(Verdict::Refused(_)) | None => None,
		}))
	}

	/// Everything the peer may do.
	pub fn issued(&self) -> Grant {
		Self::union(self.issued.values().map(Option::as_ref))
	}

	/// Whether what the peer's SETUP earns it is decided.
	pub fn decided(&self) -> bool {
		self.issued.get(&CONNECTION).is_some_and(Option::is_some)
	}

	/// Everything this end may do.
	pub fn granted(&self) -> Grant {
		Self::union(self.asking.values().map(|asking| asking.verdict.as_ref()))
	}

	/// Whether the peer answered what this end's SETUP earns it.
	pub fn answered(&self) -> bool {
		(self.asking.get(&CONNECTION)).is_some_and(|asking| asking.verdict.is_some())
	}

	/// Decide what the peer's credential `id` earns, unless the peer withdrew it or was told
	/// it is refused, which is the last word on its stream.
	pub fn decide(&mut self, id: u64, verdict: Verdict) -> bool {
		match self.issued.get_mut(&id) {
			None | Some(Some(Verdict::Refused(_))) => false,
			Some(issued) => {
				*issued = Some(verdict);
				true
			}
		}
	}

	/// Ask the peer about another of this end's credentials.
	pub fn present(&mut self, credential: Option<Credential>) -> u64 {
		let id = self.id();
		let verdict = None;
		self.asking.insert(id, Asking { credential, verdict });
		id
	}

	/// How long until the peer's next grant lapses, zero once one has.
	fn lapses(&self) -> Option<Duration> {
		let expires = self.issued.values().filter_map(|verdict| match verdict {
			Some(Verdict::Granted(grant)) => grant.expires,
			_ => None,
		});
		Some(expires.min()?.saturating_duration_since(kio::clock::wall()))
	}

	/// Refuse whatever the peer was granted that lapsed.
	fn lapse(&mut self) {
		let now = kio::clock::wall();
		for verdict in self.issued.values_mut() {
			if let Some(Verdict::Granted(grant)) = verdict
				&& grant.expires.is_some_and(|expires| expires <= now)
			{
				*verdict = Some(Verdict::Refused(Refusal::new(CloseCode::EXPIRED_CREDENTIAL, "expired")));
			}
		}
	}
}

/// A credential the peer presented, waiting for what it earns. Dropping it refuses it.
#[derive(Debug)]
pub struct Auth {
	credential: Credential,
	issued: Issued,
}

impl Auth {
	/// Who the peer says it is.
	pub fn credential(&self) -> &Credential {
		&self.credential
	}

	/// Grant the peer `grant` on top of what its other credentials earn, until the returned
	/// handle drops.
	pub fn grant(self, grant: Grant) -> Issued {
		self.issued.grant(grant);
		self.issued
	}

	/// Grant the peer nothing for it.
	pub fn refuse(self, refusal: Refusal) {
		self.issued.revoke(refusal);
	}

	/// As [`Issued::poll_withdrawn`].
	pub fn poll_withdrawn(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.issued.poll_withdrawn(waiter)
	}

	/// As [`Issued::withdrawn`].
	#[cfg(feature = "async")]
	pub fn withdrawn(&self) -> impl Future<Output = ()> + Send + 'static {
		self.issued.withdrawn()
	}
}

/// What one of the peer's credentials earns it, revoked when this drops while the link is up.
#[derive(Debug)]
pub struct Issued {
	state: Handle,
	id: u64,
}

impl Issued {
	/// Replace the grant.
	pub fn grant(&self, grant: Grant) {
		self.decide(Verdict::Granted(grant));
	}

	/// End the grant, telling the peer why.
	pub fn revoke(self, refusal: Refusal) {
		self.decide(Verdict::Refused(refusal));
	}

	/// Ready once the peer withdraws the credential, or the link closed.
	pub fn poll_withdrawn(&self, waiter: &kio::Waiter) -> Poll<()> {
		poll_withdrawn(&self.state.0, self.id, waiter)
	}

	/// Wait for the peer to withdraw the credential, or for the link to close. It outlives this
	/// handle.
	#[cfg(feature = "async")]
	pub fn withdrawn(&self) -> impl Future<Output = ()> + Send + 'static {
		let (state, id) = (self.state.0.clone(), self.id);
		kio::wait(move |waiter| poll_withdrawn(&state, id, waiter))
	}

	fn decide(&self, verdict: Verdict) {
		self.state.0.lock().decide(self.id, verdict);
	}
}

fn poll_withdrawn(state: &kio::Shared<super::State>, id: u64, waiter: &kio::Waiter) -> Poll<()> {
	let live = |state: &super::State| state.auth.issued.contains_key(&id) && state.closed.is_none();
	state
		.poll(waiter, |state| match live(state) {
			true => Poll::Pending,
			false => Poll::Ready(()),
		})
		.map(drop)
}

impl Drop for Issued {
	fn drop(&mut self) {
		let mut state = self.state.0.lock();
		// Whoever decides lets go of it as the link closes, which takes nothing back from what the
		// peer sent before.
		if state.closed.is_none() {
			let refusal = Refusal::new(CloseCode::UNAUTHORIZED, "revoked");
			state.decide(self.id, Verdict::Refused(refusal));
		}
	}
}

/// The link's state, held by what its handles hand out.
struct Handle(kio::Shared<super::State>);

impl std::fmt::Debug for Handle {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("..")
	}
}

/// A credential this end presents, withdrawn when this drops.
#[derive(Debug)]
pub struct Presented {
	state: Handle,
	id: u64,
}

impl Presented {
	pub(super) fn new(state: kio::Shared<super::State>, id: u64) -> Self {
		Self {
			state: Handle(state),
			id,
		}
	}

	/// What the peer says it earns, once that differs from `last`.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_verdict(&self, waiter: &kio::Waiter, last: Option<&Verdict>) -> Poll<Result<Verdict, Error>> {
		let verdict = |state: &super::State| {
			let asking = state.auth.asking.get(&self.id)?;
			asking.verdict.clone().filter(|verdict| Some(verdict) != last)
		};
		let state = ready!(self.state.0.poll(waiter, |state| {
			match verdict(state).is_some() || state.closed.is_some() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		Poll::Ready(verdict(&state).ok_or_else(|| state.closed.clone().unwrap_or(Error::Cancelled)))
	}
}

impl Drop for Presented {
	fn drop(&mut self) {
		let mut state = self.state.0.lock();
		if state.auth.asking.remove(&self.id).is_some() {
			state.revision += 1;
		}
	}
}

/// An Auth Stream this end opened.
enum Presenting<S: Session> {
	Opening(Option<Credential>),
	Open {
		writer: Writer<S>,
		reader: Reader<S>,
	},
	/// The peer said its last on it.
	Done,
}

/// An Auth Stream the peer opened.
struct Deciding<S: Session> {
	writer: Writer<S>,
	/// `None` once the peer ended its side of the connection's own, whose grant stands.
	reader: Option<Reader<S>>,
	/// The credential it presented, once it has.
	id: Option<u64>,
	/// What it was last told.
	sent: Option<Verdict>,
}

/// Runs every Auth Stream of a link.
pub(super) struct Streams<S: Session> {
	presenting: BTreeMap<u64, Presenting<S>>,
	deciding: Vec<Deciding<S>>,
	/// When the next grant lapses.
	lapse: Deadline,
}

impl<S: Session> Streams<S> {
	pub fn new(clock: &Deadlines) -> Self {
		Self {
			presenting: BTreeMap::new(),
			deciding: Vec::new(),
			lapse: Deadline::new(clock),
		}
	}

	/// The peer opened an Auth Stream.
	pub fn accept(&mut self, (send, recv): BiStreams<S>) {
		self.deciding.push(Deciding {
			writer: Writer::<S>::new(send),
			reader: Some(Reader::<S>::new(recv)),
			id: None,
			sent: None,
		});
	}

	pub fn poll(
		&mut self,
		session: &S,
		state: &kio::Shared<super::State>,
		requests: &kio::Queue<Auth>,
		limit: usize,
		clock: &Deadlines,
		waiter: &kio::Waiter,
	) -> Result<(), Error> {
		let lapses = state.read().auth.lapses();
		let lapses = match lapses {
			Some(left) if left.is_zero() => {
				let mut state = state.lock();
				state.auth.lapse();
				state.revision += 1;
				state.auth.lapses()
			}
			lapses => lapses,
		};
		self.poll_presenting(session, state, waiter)?;
		self.poll_deciding(state, requests, limit, waiter)?;
		// Its instant is judged against the wall clock, so only being due counts.
		self.lapse.set(lapses.and_then(|left| clock.now().checked_add(left)));
		let _ = self.lapse.poll(waiter);
		Ok(())
	}

	fn poll_presenting(
		&mut self,
		session: &S,
		state: &kio::Shared<super::State>,
		waiter: &kio::Waiter,
	) -> Result<(), Error> {
		{
			let state = state.read();
			// One its handle withdrew ends with its stream.
			self.presenting.retain(|id, presenting| {
				let live = state.auth.asking.contains_key(id);
				if !live && let Presenting::Open { writer, reader } = presenting {
					writer.reset(ResetCode::CANCELLED);
					reader.stop(ResetCode::CANCELLED);
				}
				live
			});
			for (id, asking) in &state.auth.asking {
				(self.presenting.entry(*id)).or_insert_with(|| Presenting::Opening(asking.credential.clone()));
			}
		}
		for (id, presenting) in &mut self.presenting {
			let mut budget = kio::coop::Budget::new(32);
			while budget.poll_yield(waiter).is_ready() {
				match presenting {
					Presenting::Opening(credential) => {
						let Poll::Ready(stream) = session.poll_open_bi(waiter, super::driver::first()) else {
							break;
						};
						let (send, recv) = stream.map_err(|err| Error::transport(&err))?;
						let mut writer = Writer::<S>::new(send);
						let mut typ = wire::Encoder::default();
						typ.varint(wire::stream::AUTH);
						writer.buffer(&typ.into_inner());
						writer.push(&wire::Auth {
							credential: credential.take().map(|credential| credential.0),
						})?;
						*presenting = Presenting::Open {
							writer,
							reader: Reader::<S>::new(recv),
						};
					}
					Presenting::Open { writer, reader } => {
						// A stopped stream is answered or reset too, which the read hears.
						let _ = writer.poll_flush(waiter);
						let Poll::Ready(recv) = reader.poll_message::<AuthReply>(waiter) else {
							break;
						};
						let (verdict, last) = match recv.optional()? {
							Some(AuthReply::Ok {
								publish,
								subscribe,
								dial,
								accept,
								push,
								listen,
								expires,
							}) => {
								let expires = expires
									.and_then(|expires| kio::clock::wall().checked_add(Duration::from_millis(expires)));
								let grant = Grant::default()
									.with_publish(publish)
									.with_subscribe(subscribe)
									.with_dial(dial)
									.with_accept(accept)
									.with_push(push)
									.with_listen(listen)
									.with_expires(expires);
								(Verdict::Granted(grant), false)
							}
							Some(AuthReply::Error { code, reason }) => {
								(Verdict::Refused(Refusal::new(CloseCode(code), reason)), true)
							}
							None => {
								// A refusal is the last word, so an answer already in is a grant.
								let answered =
									(state.read().auth.asking.get(id)).is_some_and(|asking| asking.verdict.is_some());
								let refusal = match answered {
									true => Refusal::new(CloseCode::UNAUTHORIZED, "ended"),
									false => Refusal::new(CloseCode::NOT_SUPPORTED, "no answer"),
								};
								(Verdict::Refused(refusal), true)
							}
						};
						if last {
							writer.finish();
							*presenting = Presenting::Done;
						}
						let mut state = state.lock();
						if let Some(asking) = state.auth.asking.get_mut(id) {
							asking.verdict = Some(verdict);
						}
						state.revision += 1;
					}
					Presenting::Done => break,
				}
			}
		}
		Ok(())
	}

	fn poll_deciding(
		&mut self,
		state: &kio::Shared<super::State>,
		requests: &kio::Queue<Auth>,
		limit: usize,
		waiter: &kio::Waiter,
	) -> Result<(), Error> {
		let mut presented = Vec::new();
		self.each_deciding(state, |deciding| deciding.poll_read(state, &mut presented, waiter))?;
		// Once those withdrawn are gone, so one may take another's place. The connection's own
		// is always issued, and has a stream besides.
		let issued = state.read().auth.issued.len();
		if self.deciding.len().max(issued) > limit.saturating_add(1) {
			return Err(Error::TooMany("credentials"));
		}
		self.each_deciding(state, |deciding| deciding.poll_answer(state, waiter))?;
		for auth in presented {
			// Refused as it drops, once nobody is left to decide.
			let _ = requests.try_push(auth);
		}
		Ok(())
	}

	/// Poll every stream the peer opened, dropping each that is over along with what it earned.
	fn each_deciding(
		&mut self,
		state: &kio::Shared<super::State>,
		mut poll: impl FnMut(&mut Deciding<S>) -> Result<Poll<()>, Error>,
	) -> Result<(), Error> {
		let mut at = 0;
		while let Some(deciding) = self.deciding.get_mut(at) {
			if poll(deciding)?.is_pending() {
				at += 1;
				continue;
			}
			let deciding = self.deciding.swap_remove(at);
			// The connection's own is decided whether or not the peer asks.
			if let Some(id) = deciding.id.filter(|id| *id != CONNECTION) {
				let mut state = state.lock();
				state.auth.issued.remove(&id);
				state.revision += 1;
			}
		}
		Ok(())
	}
}

impl<S: Session> Deciding<S> {
	/// Read the credential it presents, onto `presented`. Ready once the peer withdrew it.
	fn poll_read(
		&mut self,
		state: &kio::Shared<super::State>,
		presented: &mut Vec<Auth>,
		waiter: &kio::Waiter,
	) -> Result<Poll<()>, Error> {
		while let Some(reader) = &mut self.reader {
			let Poll::Ready(recv) = reader.poll_message::<wire::Auth>(waiter) else {
				return Ok(Poll::Pending);
			};
			match (recv.optional()?, self.id) {
				(Some(_), Some(_)) => return Err(violation("a second AUTH on one stream")),
				(Some(wire::Auth { credential: None }), None) => self.id = Some(CONNECTION),
				(
					Some(wire::Auth {
						credential: Some(bytes),
					}),
					None,
				) => {
					let mut lock = state.lock();
					let id = lock.auth.id();
					lock.auth.issued.insert(id, None);
					drop(lock);
					self.id = Some(id);
					presented.push(Auth {
						credential: Credential(bytes),
						issued: Issued {
							state: Handle(state.clone()),
							id,
						},
					});
				}
				// The connection's own keeps its grant, and this side open to say how that changes.
				(None, Some(CONNECTION)) => self.reader = None,
				// Withdrawn.
				(None, _) => {
					self.writer.finish();
					return Ok(Poll::Ready(()));
				}
			}
		}
		// Nobody hears of the grant any more once the peer stops this side too.
		Ok(self.writer.poll_stopped(waiter).map(drop))
	}

	/// Tell the peer what its credential earns. Ready once there is no more to tell.
	fn poll_answer(&mut self, state: &kio::Shared<super::State>, waiter: &kio::Waiter) -> Result<Poll<()>, Error> {
		let Some(id) = self.id else {
			return Ok(Poll::Pending);
		};
		loop {
			match self.writer.poll_flush(waiter) {
				Poll::Ready(Ok(())) => {}
				Poll::Ready(Err(_)) => return Ok(Poll::Ready(())),
				// Whatever the grant becomes meanwhile is told once, as it stands then.
				Poll::Pending => return Ok(Poll::Pending),
			}
			if matches!(self.sent, Some(Verdict::Refused(_))) {
				self.writer.finish();
				return Ok(Poll::Ready(()));
			}
			let verdict = state.read().auth.issued.get(&id).cloned().flatten();
			let Some(verdict) = verdict.filter(|verdict| Some(verdict) != self.sent.as_ref()) else {
				return Ok(Poll::Pending);
			};
			let reply = match &verdict {
				Verdict::Granted(grant) => {
					let left = |expires: kio::clock::Wall| expires.saturating_duration_since(kio::clock::wall());
					AuthReply::Ok {
						publish: grant.publish.clone(),
						subscribe: grant.subscribe.clone(),
						dial: grant.dial.clone(),
						accept: grant.accept.clone(),
						push: grant.push.clone(),
						listen: grant.listen.clone(),
						expires: (grant.expires)
							.map(|expires| u64::try_from(left(expires).as_millis()).unwrap_or(u64::MAX)),
					}
				}
				Verdict::Refused(refusal) => AuthReply::Error {
					code: refusal.code.0,
					reason: truncate(&refusal.reason, wire::MAX_REASON).to_owned(),
				},
			};
			// A grant no message can carry is refused rather than cut short.
			if self.writer.push(&reply).is_err() {
				let mut state = state.lock();
				let refusal = Refusal::new(CloseCode::NOT_SUPPORTED, "the grant fits no message");
				state.auth.decide(id, Verdict::Refused(refusal));
				state.revision += 1;
				continue;
			}
			self.sent = Some(verdict);
		}
	}
}

/// The most of `text` that fits `max` bytes.
fn truncate(text: &str, max: usize) -> &str {
	&text[..text.floor_char_boundary(max)]
}
