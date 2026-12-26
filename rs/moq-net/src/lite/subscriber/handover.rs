//! Lite-07: subscriptions one node after another serves over this session, for one track.
//!
//! A route moving while this session stays its next hop leaves a subscription with groups in
//! flight, and the one replacing it continues it: the publisher sends each group once, on
//! whichever of the two opened a stream for it first. Both copies need the group, so a [`Pump`]
//! copies it from the one its stream feeds into each other that counts it.

use super::*;

#[cfg(test)]
mod test;

/// How many group streams a [`Track`] remembers arriving, the latest first: those a subscription
/// joining it may still count, which only the ones it starts among are.
const ARRIVED: usize = 64;

/// How many ended subscriptions a [`Track`] remembers the replacement of. Each is needed only
/// while the streams its publisher had opened arrive. One the publisher answered ends only once its
/// replacement is answered too, a round trip on, with at most [`LINKS`] live, so only a route moving
/// this often before any answer outruns it, which loses the groups in flight on the first. As many
/// as a publisher links.
const ENDED: usize = 64;

/// The most live subscriptions a [`Track`] links, far below what a publisher refuses to. One past it
/// is asked for apart.
const LINKS: usize = 8;

/// What the subscriptions continuing one another share.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
	broadcast: Path,
	identity: crate::Identity,
	track: Box<str>,
	meta: bool,
}

impl Key {
	/// `None` for a subscription naming no node, which never moves between them.
	fn new(serve: &TrackServe) -> Option<Self> {
		serve.node?;
		Some(Self {
			broadcast: serve.path.clone(),
			identity: serve.identity.clone()?,
			track: serve.name.as_str().into(),
			meta: serve.meta,
		})
	}
}

#[derive(Clone, Default)]
pub(super) struct Handovers(kio::Shared<State>);

#[derive(Default)]
struct State {
	tracks: HashMap<Arc<Key>, Track>,
	/// The track of each subscription in one, live or among its [`Track::ended`].
	links: HashMap<u64, Arc<Key>>,
}

#[derive(Default)]
struct Track {
	/// The live subscriptions, in the order they were asked for, which their IDs follow.
	links: Vec<Link>,
	/// Each subscription ended with a replacement still live, with that replacement, the oldest
	/// first.
	ended: VecDeque<(u64, u64)>,
	/// The latest groups with a stream here, on any of them, by arrival.
	arrived: VecDeque<u64>,
	/// Every group from here up with a stream is among `arrived`.
	complete: u64,
}

struct Link {
	id: u64,
	/// The first group it counts from the subscriptions before it.
	from: u64,
	/// Each group it starts partway through, with the first frame it wants.
	starts: Vec<(u64, u64)>,
	/// The copy it feeds, which holds or was lent the frames before those.
	copy: track::Consumer,
	/// The subscription continuing it, until its publisher answers.
	replaced: Option<u64>,
}

impl Link {
	/// Whether it counts a stream of subscription `sender` carrying `hdr`'s group.
	fn counts(&self, sender: u64, hdr: &lite::Group) -> bool {
		self.id != sender && (sender > self.id || hdr.key >= self.from) && hdr.frame_start <= self.first(hdr.key)
	}

	/// How many frames its copy holds of group `key`, when it asked for that one only past some
	/// its copy still holds.
	fn head(&self, key: u64) -> Option<u64> {
		let first = Some(self.first(key)).filter(|first| *first > 0)?;
		self.copy.head_frames(key).filter(|frames| *frames >= first)
	}

	/// The first frame it wants of group `key`.
	fn first(&self, key: u64) -> u64 {
		(self.starts.iter())
			.find(|(group, _)| *group == key)
			.map_or(0, |(_, frame)| *frame)
	}
}

/// How a new subscription continues an earlier one.
pub(super) struct Continued {
	pub(super) wire: lite::Continues,
	/// Groups already received, with the first frame wanted and the live copy lending each.
	pub(super) arrived: Vec<(u64, u64, u64)>,
}

impl Handovers {
	/// Add subscription `id` of `serve`'s track asking for `ranges` from group `start`, continuing
	/// the one before it. `held` says whether a live copy holds a group from a frame.
	///
	/// Only a subscription naming a node moves between them.
	pub(super) fn join(
		&self,
		serve: &TrackServe,
		id: u64,
		start: u64,
		ranges: &[lite::Range],
		copy: &track::Consumer,
		held: impl Fn(u64, u64, u64) -> bool,
	) -> Option<Continued> {
		let key = Arc::new(Key::new(serve)?);
		let mut state = self.0.lock();
		let state = &mut *state;
		if (state.tracks.get(&key)).is_some_and(|track| track.links.len() >= LINKS) {
			return None;
		}
		let key = (state.tracks.get_key_value(&key)).map_or(key, |(held, _)| held.clone());
		state.links.insert(id, key.clone());
		let track = state.tracks.entry(key).or_default();
		let mut link = Link {
			id,
			from: 0,
			starts: (ranges.iter())
				.filter_map(|range| match range.start {
					Some(lite::Anchor::Absolute(at) | lite::Anchor::Joined { at, .. }) if at.frame > 0 => {
						Some((at.group, at.frame))
					}
					_ => None,
				})
				.collect(),
			copy: copy.clone(),
			replaced: None,
		};
		let continued = track
			.links
			.last_mut()
			.map(|earlier| {
				earlier.replaced = Some(id);
				earlier.id
			})
			.map(|earlier| {
				// A second move may beat the pump into the previous copy. Continue that subscription
				// on the wire, but borrow each group from whichever live copy can already lend it.
				link.from = start.max(track.complete);
				let mut latest: Vec<_> = track.arrived.iter().copied().filter(|key| *key >= link.from).collect();
				latest.sort_unstable();
				let mut arrived = Vec::new();
				for key in latest.into_iter().rev() {
					let first = link.first(key);
					let Some(source) = track
						.links
						.iter()
						.rev()
						.find_map(|old| held(old.id, key, first).then_some(old.id))
					else {
						link.from = key.saturating_add(1);
						break;
					};
					arrived.push((key, first, source));
				}
				arrived.reverse();
				Continued {
					wire: lite::Continues {
						id: earlier,
						from: link.from,
					},
					arrived,
				}
			});
		track.links.push(link);
		continued
	}

	/// The copy of the live subscription of `serve`'s track holding the most frames of group `key`,
	/// among those that resumed past some.
	fn lender(&self, serve: &TrackServe, key: u64) -> Option<track::Consumer> {
		let state = self.0.read();
		(state.tracks.get(&Key::new(serve)?)?.links.iter())
			.filter_map(|link| Some((link.head(key)?, &link.copy)))
			.max_by_key(|(frames, _)| *frames)
			.map(|(_, copy)| copy.clone())
	}

	/// Where subscription `id` resumed a group whose frames before that its copy still holds.
	fn resumed(&self, id: u64) -> Option<Position> {
		let state = self.0.read();
		let track = state.tracks.get(state.links.get(&id)?)?;
		let link = track.links.iter().find(|link| link.id == id)?;
		(link.starts.iter())
			.find(|(group, _)| link.head(*group).is_some())
			.map(|(group, frame)| Position::new(*group, *frame))
	}

	/// The subscription that receives the group `hdr` names: its own, or the replacement of one
	/// that ended.
	pub(super) fn receiver(&self, hdr: &lite::Group) -> Option<u64> {
		let state = self.0.read();
		let track = state.tracks.get(state.links.get(&hdr.subscribe)?)?;
		let (_, by) = track.ended.iter().find(|(ended, _)| *ended == hdr.subscribe)?;
		let link = track.links.iter().find(|link| link.id == *by)?;
		link.counts(hdr.subscribe, hdr).then_some(*by)
	}

	/// Note a stream for `hdr`'s group arriving, returning each other subscription counting it,
	/// with the first frame it wants.
	pub(super) fn arrive(&self, hdr: &lite::Group) -> Vec<(u64, u64)> {
		if !self.0.read().links.contains_key(&hdr.subscribe) {
			return Vec::new();
		}
		let mut state = self.0.lock();
		let state = &mut *state;
		let Some(track) = (state.links.get(&hdr.subscribe)).and_then(|key| state.tracks.get_mut(key)) else {
			return Vec::new();
		};
		if !track.arrived.contains(&hdr.key) {
			track.arrived.push_back(hdr.key);
			if track.arrived.len() > ARRIVED
				&& let Some(oldest) = track.arrived.pop_front()
			{
				track.complete = track.complete.max(oldest.saturating_add(1));
			}
		}
		(track.links.iter())
			.filter(|link| link.counts(hdr.subscribe, hdr))
			.map(|link| (link.id, link.first(hdr.key)))
			.collect()
	}

	/// The publisher answered subscription `id`, so it took in what that continues.
	pub(super) fn answered(&self, id: u64) {
		let waited = |state: &State| {
			(state.links.get(&id).and_then(|key| state.tracks.get(key)))
				.is_some_and(|track| track.links.iter().any(|link| link.replaced == Some(id)))
		};
		if !waited(&self.0.read()) {
			return;
		}
		let mut state = self.0.lock();
		let state = &mut *state;
		if let Some(track) = state.links.get(&id).and_then(|key| state.tracks.get_mut(key)) {
			track.release(id);
		}
	}

	/// Ready once no subscription waits on its publisher to take over from `id`.
	///
	/// Until then `id` neither ends nor asks for less, or the publisher may cut the groups in
	/// flight on it before it knows another counts them.
	pub(super) fn poll_released(&self, id: u64, waiter: &kio::Waiter) -> Poll<()> {
		self.0
			.poll(waiter, |state| {
				let replaced = (state.links.get(&id).and_then(|key| state.tracks.get(key)))
					.and_then(|track| track.links.iter().find(|link| link.id == id))
					.is_some_and(|link| link.replaced.is_some());
				match replaced {
					true => Poll::Pending,
					false => Poll::Ready(()),
				}
			})
			.map(drop)
	}

	/// The live subscription whose publisher knows it counts group `key` of `sender`'s, so sends
	/// it whole wherever `sender` ends.
	fn counting(&self, sender: u64, key: u64) -> Option<u64> {
		let state = self.0.read();
		let track = state.tracks.get(state.links.get(&sender)?)?;
		if (track.links.iter()).any(|link| link.id == sender && link.replaced.is_some()) {
			return None;
		}
		(track.links.iter().rev())
			.find(|link| link.id != sender && (sender > link.id || key >= link.from))
			.map(|link| link.id)
	}

	fn live(&self, id: u64) -> bool {
		let state = self.0.read();
		let track = state.links.get(&id).and_then(|key| state.tracks.get(key));
		track.is_some_and(|track| track.links.iter().any(|link| link.id == id))
	}

	/// Subscription `id` ended.
	pub(super) fn leave(&self, id: u64) {
		if !self.0.read().links.contains_key(&id) {
			return;
		}
		let mut state = self.0.lock();
		let state = &mut *state;
		let Some(key) = state.links.get(&id).cloned() else {
			return;
		};
		let Some(track) = state.tracks.get_mut(&key) else {
			return;
		};
		if !track.links.iter().any(|link| link.id == id) {
			return;
		}
		track.links.retain(|link| link.id != id);
		track.release(id);
		let Some(latest) = track.links.last().map(|link| link.id) else {
			state.links.remove(&id);
			for (ended, _) in &track.ended {
				state.links.remove(ended);
			}
			state.tracks.remove(&key);
			return;
		};
		for (_, by) in track.ended.iter_mut().filter(|(_, by)| *by == id) {
			*by = latest;
		}
		if latest < id {
			state.links.remove(&id);
			return;
		}
		track.ended.push_back((id, latest));
		if track.ended.len() > ENDED
			&& let Some((oldest, _)) = track.ended.pop_front()
		{
			state.links.remove(&oldest);
		}
	}
}

impl Track {
	fn release(&mut self, id: u64) {
		for link in self.links.iter_mut().filter(|link| link.replaced == Some(id)) {
			link.replaced = None;
		}
	}
}

impl TrackServe {
	/// Resume `subscription`, about to open for `copy`, past the frames of its first group that an
	/// earlier subscription still open resumed past, lending `copy` those.
	///
	/// The publisher sends the rest of that group on the earlier one's stream, which only a
	/// subscription wanting no frame before it counts: asked whole, the rest would cross again.
	pub(super) fn borrow_head(&self, mut subscription: Subscription, copy: &track::Consumer) -> Subscription {
		if !self.subscriber.peer_setup.handover() {
			return subscription;
		}
		if let Some(group) = subscription.start()
			&& let Some(lender) = self.subscriber.handovers.lender(self, group)
		{
			// Only past what the copy got: its pool may have had no room.
			let lent = (copy.borrow_head(group, &lender)).map(|frames| Position::new(group, frames));
			subscription.resume = subscription.resume.max(lent);
		}
		subscription
	}

	/// Keep `subscription`, an edit of the open subscription `id`, resuming where that did while its
	/// copy holds the frames before: a reader joining since takes those from the copy.
	pub(super) fn keep_resumed(&self, id: u64, mut subscription: Subscription) -> Subscription {
		subscription.resume = subscription.resume.or_else(|| self.subscriber.handovers.resumed(id));
		subscription
	}
}

impl Subscriber {
	/// Continue the subscription before `id` of `serve`'s track, when the peer accepts it.
	pub(super) fn hand_over(
		&self,
		serve: &TrackServe,
		id: u64,
		start: u64,
		ranges: &[lite::Range],
		copy: &track::Consumer,
	) -> Option<lite::Continues> {
		if !self.peer_setup.handover() {
			return None;
		}
		let lent = |id: u64, key: u64, first: u64| {
			let group = self.lend(id)?.peek_group(key)?;
			(group.first_frame() <= first).then_some(group)
		};
		let continued = self.handovers.join(serve, id, start, ranges, copy, |id, key, first| {
			lent(id, key, first).is_some()
		})?;
		for (key, first, source) in continued.arrived {
			let hdr = lite::Group {
				subscribe: id,
				key,
				frame_start: first,
			};
			self.pump(hdr, lent(source, key, first));
		}
		Some(continued.wire)
	}

	/// Take in a group stream for the subscription `hdr` names, or for the one continuing that once
	/// it ended, which `hdr` then names.
	///
	/// A SUBSCRIBE sent alongside its TRACK may be served before the TRACK_INFO that says how to
	/// read it: the stream then parks, unread, until the accept opens its group.
	#[expect(clippy::type_complexity, reason = "what a parked stream waits on")]
	pub(super) fn arrive(
		&self,
		hdr: &mut lite::Group,
	) -> Result<Option<(kio::Consumer<SendCell<Parked>>, u64)>, Error> {
		if let Some(receiver) = self.handovers.receiver(hdr) {
			hdr.subscribe = receiver;
		}
		let mut subscribes = self.subscribes.lock();
		let Some(entry) = subscribes.get_mut(&hdr.subscribe) else {
			return Ok(None);
		};
		entry.refuse_duplicate(hdr, self.version)?;
		Ok((!entry.is_ready()).then(|| entry.park(hdr, self.runtime.now())))
	}

	/// Copy the group `hdr` named, which its own subscription received, into each other counting it.
	pub(super) fn share_group(&self, hdr: &lite::Group) {
		let counting = self.handovers.arrive(hdr);
		if counting.is_empty() {
			return;
		}
		let Some(copy) = self.lend(hdr.subscribe) else {
			return;
		};
		let group = copy.peek_group(hdr.key);
		for (subscribe, first) in counting {
			let hdr = lite::Group {
				subscribe,
				key: hdr.key,
				frame_start: first,
			};
			self.pump(hdr, group.clone());
		}
	}

	/// Note a cap about to go out that stops subscription `id` partway through group `key`.
	pub(super) fn cap_group(&self, id: u64, key: u64) {
		let counting = self.handovers.counting(id, key);
		let mut subscribes = self.subscribes.lock();
		// Each subscription of a track with object records is sent its own.
		let framing = |id: u64| (subscribes.get(&id)?.framing()).filter(|framing| !self.sends_records(framing));
		// The publisher takes only one framed alike to share its groups.
		let counting = counting.filter(|by| framing(*by).is_some_and(|by| Some(by) == framing(id)));
		if let Some(entry) = subscribes.get_mut(&id) {
			entry.mark_capped(key, counting);
		}
	}

	/// Whether the stream of `hdr`'s group, ending without a GROUP_END, may have stopped at a cap
	/// rather than the group's end.
	pub(super) fn may_cut(&self, hdr: &lite::Group) -> bool {
		let capped = (self.subscribes.lock().get(&hdr.subscribe)).and_then(|entry| entry.capped.get(&hdr.key).copied());
		capped.is_some_and(|counting| counting.is_none_or(|by| !self.handovers.live(by)))
	}

	/// Whether groups framed so may carry object records, state a copy of the frames lacks.
	fn sends_records(&self, framing: &lite::Framing) -> bool {
		framing.ietf.is_some() && self.peer_setup.ietf() != Some(false)
	}

	/// The copy subscription `id` feeds, to copy its groups into another.
	///
	/// None on a track with object records, whose publisher sends each subscription its own groups.
	fn lend(&self, id: u64) -> Option<track::Consumer> {
		match &self.subscribes.lock().get(&id)?.target {
			TrackTarget::Copy(copy) if self.sends_records(&copy.framing) => None,
			TrackTarget::Copy(copy) => Some(copy.producer.consume()),
			_ => None,
		}
	}

	fn pump(&self, hdr: lite::Group, source: Option<group::Consumer>) {
		// Read as stored, which each copy of a compressed track holds.
		let source = source.map(group::Consumer::compressed);
		let _ = self.pumps.try_push(Pump {
			subscriber: self.clone(),
			hdr,
			source,
			state: PumpState::Start,
			budget: kio::coop::Budget::new(32),
		});
	}
}

/// Copies one group from the subscription whose stream carries it into another's copy.
pub(super) struct Pump {
	subscriber: Subscriber,
	/// The group as a stream of the other subscription would open it.
	hdr: lite::Group,
	/// The group being received, unless its copy already let go of it.
	source: Option<group::Consumer>,
	state: PumpState,
	budget: kio::coop::Budget,
}

enum PumpState {
	Start,
	/// Waiting on the TRACK_INFO of the copy it fills.
	Parked {
		parked: kio::Consumer<SendCell<Parked>>,
		ticket: u64,
	},
	Copy {
		group: crate::recv::Group,
		track: Box<track::Producer>,
		reading: Reading,
		/// A frame read ahead of the room for it.
		next: Option<(frame::Header, Option<frame::Consumer>)>,
		frame: Option<(frame::Consumer, frame::Producer)>,
	},
	Done,
}

impl kio::Task for Pump {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			match &mut self.state {
				PumpState::Start => {
					let now = self.subscriber.runtime.now();
					let mut subscribes = self.subscriber.subscribes.lock();
					let Some(entry) = subscribes.get_mut(&self.hdr.subscribe) else {
						return Poll::Ready(());
					};
					// A stream of its own brings the group.
					if entry.tail.read().carries(self.hdr.key) {
						return Poll::Ready(());
					}
					self.state = match entry.is_ready() {
						true => {
							let open = entry.open_lent(&self.hdr, self.subscriber.version, now);
							PumpState::opened(open)
						}
						false => {
							let (parked, ticket) = entry.park_lent(&self.hdr, now);
							PumpState::Parked { parked, ticket }
						}
					};
				}
				PumpState::Parked { parked, ticket } => {
					let ticket = *ticket;
					let opened = ready!(parked.poll(waiter, |parked| match parked.opened.contains_key(&ticket) {
						true => Poll::Ready(()),
						false => Poll::Pending,
					}))
					.is_ok();
					let mut subscribes = self.subscriber.subscribes.lock();
					let entry = subscribes.get_mut(&self.hdr.subscribe).filter(|_| opened);
					self.state = entry.map_or(PumpState::Done, |entry| PumpState::opened(entry.unpark(ticket)));
				}
				PumpState::Copy { .. } => {
					let ended = ready!(self.poll_copy(waiter));
					let PumpState::Copy {
						group,
						track,
						reading,
						frame,
						..
					} = std::mem::replace(&mut self.state, PumpState::Done)
					else {
						unreachable!()
					};
					match ended {
						Ok(end) => {
							if group.end(end).is_ok()
								&& let Some(end) = end
							{
								reading.account(self.hdr.key..end, self.subscriber.runtime.now());
								track.skip_groups(self.hdr.key.saturating_add(1)..end);
							}
						}
						// The rest comes on a stream of its own, or a reader asks for it.
						Err(_) => match frame {
							Some((_, frame)) => frame.evict(),
							None => group.evict(),
						},
					}
					return Poll::Ready(());
				}
				PumpState::Done => return Poll::Ready(()),
			}
		}
	}
}

impl PumpState {
	fn opened(open: Result<Open, Error>) -> Self {
		match open {
			Ok(Open::Group(Opened {
				mut group,
				target: OpenedTarget::Copy(track),
				reading,
				..
			})) => {
				// Its stream was billed as it was received.
				group.unmetered();
				Self::Copy {
					group,
					track,
					reading,
					next: None,
					frame: None,
				}
			}
			// The copy has the group from elsewhere, or takes it no more.
			_ => Self::Done,
		}
	}
}

impl Pump {
	/// Copy every frame, ready with where the group ends once it did.
	fn poll_copy(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<u64>, Error>> {
		let PumpState::Copy {
			group,
			track,
			next,
			frame,
			..
		} = &mut self.state
		else {
			unreachable!()
		};
		let Some(source) = &mut self.source else {
			return Poll::Ready(Err(Error::Lagged));
		};
		// A start below where it is by now is ignored.
		source.skip_to(self.hdr.frame_start);
		loop {
			if let Poll::Ready(err) = track.poll_aborted(waiter) {
				return Poll::Ready(Err(err));
			}
			if let Poll::Ready(err) = group.handle().poll_receive_error(waiter) {
				return Poll::Ready(Err(err));
			}
			ready!(self.budget.poll_yield(waiter));
			if let Some((from, to)) = frame {
				if let Some(chunk) = ready!(from.poll_read_chunk(waiter))? {
					to.write(chunk)?;
					continue;
				}
				let (_, to) = frame.take().expect("read above");
				group.restore(to.finish()?);
			} else if let Some((header, _)) = next {
				ready!(group.poll_admit(waiter, header, crate::model::pace::LOCAL));
				let (header, payload) = next.take().expect("admitted above");
				match payload {
					Some(from) => *frame = Some((from, group.create_object(header)?)),
					None => group.write_header(header)?,
				}
			} else {
				let read = match group.is_meta() {
					true => ready!(source.poll_next_header(waiter))?.map(|header| (header, None)),
					false => ready!(source.poll_next_frame(waiter))?.map(|frame| (frame.header(), Some(frame))),
				};
				let Some(read) = read else {
					// A copy its own subscription cut short is not the group.
					return Poll::Ready(match source.back_cut() {
						true => Err(Error::Lagged),
						false => Ok(source.end()),
					});
				};
				*next = Some(read);
			}
		}
	}
}
