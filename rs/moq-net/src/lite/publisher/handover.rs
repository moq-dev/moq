//! Lite-07: what the subscriptions of one track a SUBSCRIBE continues have sent between them.
//!
//! A relay whose route moves while this session stays its next hop subscribes again naming the new
//! node, and the subscription it leaves may still have groups in flight. The new one names it, so
//! each group crosses once, on whichever of the two opened a stream for it first.

use super::*;

#[cfg(test)]
mod test;

/// How many groups sent a [`Family`] remembers, the latest first. It has to reach back over what a
/// subscriber has yet to receive as it subscribes again, a round trip's worth, and forgetting one
/// only sends it twice.
const SENT: usize = 128;

/// The most open subscriptions one [`Family`] links, since each group is judged against every one. A
/// subscriber links far fewer (see [`super::super::subscriber`]), so only one flooding us exceeds it,
/// and what it asks past that continues nothing.
const MEMBERS: usize = 64;

/// What a subscription has to share with the one it continues, whose groups are the same.
#[derive(PartialEq, Eq)]
struct Key {
	broadcast: crate::Path,
	identity: crate::Identity,
	track: Box<str>,
	meta: bool,
}

/// The session's subscriptions a later one may continue, by Subscribe ID.
#[derive(Default)]
pub(super) struct Handovers(Mutex<HashMap<u64, Handover>>);

impl Handovers {
	/// Take `msg` in, joining the subscription it continues.
	///
	/// Only one naming a node moves between them, so no other keeps any state. A continuation of
	/// a subscription that ended, or of another track, continues nothing.
	pub(super) fn join(&self, msg: &lite::Subscribe<'static>) {
		let (Some(identity), Some(_)) = (&msg.identity, msg.node) else {
			return;
		};
		let key = Key {
			broadcast: msg.broadcast.clone(),
			identity: identity.clone(),
			track: msg.track.as_ref().into(),
			meta: msg.meta,
		};
		let mut held = self.0.lock().unwrap();
		let continued = msg
			.continues
			.and_then(|continues| Some((held.get(&continues.id)?, continues.from)))
			.filter(|(earlier, _)| earlier.family.key == key && earlier.family.state.read().members.len() < MEMBERS)
			.map(|(earlier, from)| (earlier.family.clone(), from));
		let (family, from) = continued.unwrap_or_else(|| {
			let state = Default::default();
			(Arc::new(Family { key, state }), 0)
		});
		let member = {
			let mut state = family.state.lock();
			let id = state.joined;
			state.joined += 1;
			state.members.push(Member {
				id,
				from,
				info: None,
				left: false,
				outlived: None,
				counting: Default::default(),
			});
			id
		};
		held.insert(msg.id, Handover { family, member });
	}

	pub(super) fn get(&self, id: u64) -> Option<Handover> {
		self.0.lock().unwrap().get(&id).cloned()
	}

	/// Let go of subscription `id`, with nothing of its own left to send.
	pub(super) fn leave(&self, id: u64) {
		let Some(handover) = self.0.lock().unwrap().remove(&id) else {
			return;
		};
		let mut state = handover.family.state.lock();
		state.leave(handover.member);
		state.members.retain(|member| member.id != handover.member);
	}
}

struct Family {
	key: Key,
	state: kio::Shared<State>,
}

#[derive(Default)]
struct State {
	/// How many subscriptions ever joined, which numbers the next.
	joined: u64,
	members: Vec<Member>,
	/// Each group with a stream open for it, bounded by the peer's stream credit, and the latest
	/// ones sent whole.
	streams: BTreeMap<u64, Sending>,
	/// The groups sent whole, the oldest first.
	sent: VecDeque<u64>,
}

struct Member {
	id: u64,
	/// The first group it counts from the subscriptions it joined.
	from: u64,
	/// The track as its TRACK_INFO described it, which its groups are framed by.
	info: Option<(Option<crate::Timescale>, crate::track::Compression)>,
	/// Its request ended, so only what another counts on still goes out.
	left: bool,
	/// The first group another subscription that ended counted on it for, if any did.
	outlived: Option<u64>,
	/// The groups it leaves to a stream still open, with the first frame it wants of each.
	counting: BTreeMap<u64, u64>,
}

/// A group one of the subscriptions opened a stream for.
struct Sending {
	/// The subscription that did.
	member: u64,
	/// The first frame the stream carries.
	first: u64,
	progress: Progress,
}

enum Progress {
	/// Still going out. A later subscription's copy of the group may carry it on once this one's
	/// stops short.
	Open { spare: Option<group::Consumer> },
	/// Every frame arrived, with where the group ends when it says.
	Sent { end: Option<u64> },
}

impl State {
	fn member(&self, id: u64) -> Option<&Member> {
		self.members.iter().find(|member| member.id == id)
	}

	/// Subscription `id` ended, so it counts on no other.
	fn leave(&mut self, id: u64) {
		let Some(member) = (self.members.iter_mut()).find(|member| member.id == id && !member.left) else {
			return;
		};
		member.left = true;
		member.counting.clear();
		let from = member.from;
		for other in self.members.iter_mut().filter(|member| member.id != id) {
			// See [`Self::covers`].
			let counted = if other.id < id { from } else { 0 };
			other.outlived = Some(other.outlived.map_or(counted, |at| at.min(counted)));
		}
	}

	/// Whether `member` leaves group `key`, wanted from frame `first`, to `sending`: its subscriber
	/// counts every group of a later subscription, and those from its [`Member::from`] of an
	/// earlier one.
	fn covers(&self, key: u64, sending: &Sending, member: &Member, first: u64) -> bool {
		sending.member != member.id
			&& (sending.member > member.id || key >= member.from)
			&& sending.first <= first
			// One not started yet may still find its track described alike.
			&& (member.info.is_none()
				|| (self.member(sending.member)).is_none_or(|sender| sender.info == member.info))
	}

	/// Whether another subscription counts on the stream for `key`, or still may.
	fn wanted(&self, key: u64) -> bool {
		self.streams.get(&key).is_some_and(|sending| {
			(self.members.iter()).any(|member| !member.left && self.covers(key, sending, member, u64::MAX))
		})
	}
}

/// One subscription's place among those it continues, or that continue it.
#[derive(Clone)]
pub(super) struct Handover {
	family: Arc<Family>,
	member: u64,
}

/// Who sends a group.
pub(super) enum Turn {
	/// This subscription, telling the others through the claim.
	Ours(Claim),
	/// This subscription, though another opened a stream the subscriber doesn't count here.
	Apart,
	/// Another's stream, still open: [`Handover::poll_settled`] says how it went.
	Theirs,
	/// Another's stream, which delivered it.
	Sent { end: Option<u64> },
}

impl Handover {
	/// Note what TRACK_INFO said of the track, before serving any group.
	pub(super) fn describe(&self, info: &track::Info) {
		let mut state = self.family.state.lock();
		if let Some(member) = state.members.iter_mut().find(|member| member.id == self.member) {
			member.info = Some((info.timescale, info.compression));
		}
	}

	/// Decide who sends group `key` from frame `first`, which this subscription reads as `spare`.
	pub(super) fn take(&self, key: u64, first: u64, spare: &group::Consumer) -> Turn {
		let mut state = self.family.state.lock();
		let Some(sending) = state.streams.get(&key) else {
			state.streams.insert(
				key,
				Sending {
					member: self.member,
					first,
					progress: Progress::Open { spare: None },
				},
			);
			return Turn::Ours(Claim {
				handover: self.clone(),
				key,
				cut: false,
			});
		};
		let covered = (state.member(self.member)).is_some_and(|member| state.covers(key, sending, member, first));
		if !covered {
			return Turn::Apart;
		}
		if let Progress::Sent { end } = sending.progress {
			return Turn::Sent { end };
		}
		let state = &mut *state;
		// Only a later subscription's copy: an earlier one's comes from the route left behind.
		if let Some(Sending {
			member,
			progress: Progress::Open { spare: held },
			..
		}) = state.streams.get_mut(&key)
			&& *member < self.member
		{
			held.get_or_insert_with(|| spare.clone());
		}
		if let Some(member) = state.members.iter_mut().find(|member| member.id == self.member) {
			member.counting.insert(key, first);
		}
		Turn::Theirs
	}

	/// The lowest group left to a stream still open.
	pub(super) fn counting(&self) -> Option<u64> {
		let state = self.family.state.read();
		let (key, _) = state.member(self.member)?.counting.first_key_value()?;
		Some(*key)
	}

	/// The next group left to another's stream that settled: `Ok` with where the group ends once
	/// delivered, `Err` once this subscription has to send it after all.
	pub(super) fn poll_settled(&self, waiter: &kio::Waiter) -> Poll<(u64, Result<Option<u64>, ()>)> {
		let next = |state: &State| {
			let member = state.member(self.member)?;
			member.counting.iter().find_map(|(key, first)| {
				let sending = (state.streams.get(key)).filter(|sending| state.covers(*key, sending, member, *first));
				match sending.map(|sending| &sending.progress) {
					Some(Progress::Open { .. }) => None,
					Some(Progress::Sent { end }) => Some((*key, Ok(*end))),
					None => Some((*key, Err(()))),
				}
			})
		};
		let mut settled = None;
		let mut state = ready!(self.family.state.poll(waiter, |state| {
			settled = next(state);
			match settled {
				Some(_) => Poll::Ready(()),
				None => Poll::Pending,
			}
		}));
		let settled = settled.expect("judged above");
		if let Some(member) = state.members.iter_mut().find(|member| member.id == self.member) {
			member.counting.remove(&settled.0);
		}
		Poll::Ready(settled)
	}

	/// The request ended: whether its open streams still have to finish for another subscription.
	pub(super) fn end(&self) -> bool {
		let mut state = self.family.state.lock();
		let owns = (state.streams.iter())
			.filter(|(_, sending)| sending.member == self.member && matches!(sending.progress, Progress::Open { .. }))
			.any(|(key, _)| state.wanted(*key));
		state.leave(self.member);
		owns
	}
}

/// A stream this subscription opens for a group, which others may count on. Dropped before
/// [`Self::sent`], the group is theirs to send.
pub(super) struct Claim {
	handover: Handover,
	key: u64,
	/// Whether the stream stops before the group's end.
	cut: bool,
}

impl Claim {
	/// Whether another subscription counts on the stream, or still may, so it runs to the group's
	/// end wherever its own subscription ends.
	pub(super) fn wanted(&self) -> bool {
		self.handover.family.state.read().wanted(self.key)
	}

	/// Whether another subscription that ended counted on the stream, or would have.
	pub(super) fn outlived(&self) -> bool {
		let state = self.handover.family.state.read();
		(state.member(self.handover.member)).is_some_and(|member| member.outlived.is_some_and(|from| self.key >= from))
	}

	/// The stream stops before the group's end, so it delivers the group to nobody else.
	pub(super) fn cut(&mut self) {
		self.cut = true;
	}

	/// Ready once the stream's own request ended with no other subscription counting on it.
	pub(super) fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.handover
			.family
			.state
			.poll(waiter, |state| {
				let left = state.member(self.handover.member).is_none_or(|member| member.left);
				match left && !state.wanted(self.key) {
					true => Poll::Ready(()),
					false => Poll::Pending,
				}
			})
			.map(drop)
	}

	/// Take a later subscription's copy of the group, once one offers it.
	pub(super) fn poll_spare(&self, waiter: &kio::Waiter) -> Poll<group::Consumer> {
		let offered = |sending: Option<&Sending>| {
			matches!(
				sending.map(|sending| &sending.progress),
				Some(Progress::Open { spare: Some(_) })
			)
		};
		let mut state = ready!(self.handover.family.state.poll(waiter, |state| {
			match offered(state.streams.get(&self.key)) {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		match state.streams.get_mut(&self.key).map(|sending| &mut sending.progress) {
			Some(Progress::Open { spare }) => Poll::Ready(spare.take().expect("offered above")),
			_ => unreachable!("offered above"),
		}
	}

	/// The peer received the whole stream of a group ending at `end`, when it says.
	pub(super) fn sent(self, end: Option<u64>) {
		if self.cut {
			return;
		}
		// A copy never taken goes once the lock does, as the claim, which leaves a group it sent.
		let _spare = {
			let mut state = self.handover.family.state.lock();
			let state = &mut *state;
			let Some(sending) = state.streams.get_mut(&self.key) else {
				return;
			};
			state.sent.push_back(self.key);
			let spare = std::mem::replace(&mut sending.progress, Progress::Sent { end });
			if state.sent.len() > SENT
				&& let Some(oldest) = state.sent.pop_front()
			{
				state.streams.remove(&oldest);
			}
			spare
		};
	}
}

impl Drop for Claim {
	fn drop(&mut self) {
		let mut state = self.handover.family.state.lock();
		let failed = (state.streams.get(&self.key))
			.is_some_and(|sending| matches!(sending.progress, Progress::Open { .. }))
			.then(|| state.streams.remove(&self.key));
		// The copy it holds goes once the lock does.
		drop(state);
		drop(failed);
	}
}
