//! Lite-07: a one-shot SUBSCRIBE for the first frames of one group, or any run of them.
//!
//! A subscription delivers whole groups, so serving such a request through one asks upstream for
//! every frame of the group and stops the stream partway. This fetches the frames it names
//! instead, so a relay asks for no more than its subscriber did and caches the slice as one.

use super::*;

/// Fetches the frames a SUBSCRIBE names, then streams them.
pub(super) struct SliceServe {
	msg: lite::Subscribe<'static>,
	track: track::Consumer,
	/// The newest group when the SUBSCRIBE arrived; see [`cursor_floor`].
	latest: Option<u64>,
	key: u64,
	frames: Range<u64>,
	peer_fin: bool,
	state: SliceState,
}

enum SliceState {
	Fetch(track::Fetching),
	/// Waiting on the info its frames are described by, known by the time a group is.
	Info(group::Consumer, track::Resolving),
	Serve {
		sub: Box<Subscription>,
		serve: Box<GroupServe>,
		opened: bool,
	},
}

impl SliceServe {
	/// Serve `msg` as the `frames` of group `key` that [`slice`] found it to ask for.
	pub(super) fn new(
		msg: lite::Subscribe<'static>,
		track: &track::Consumer,
		latest: Option<u64>,
		key: u64,
		frames: Range<u64>,
	) -> Self {
		let request = track::FetchOptions {
			options: group::Fetch {
				priority: msg.priority,
				frame_start: frames.start,
				..Default::default()
			},
			end: Some(frames.end),
		};
		let fetching = track.fetch_range(key, request).into_inner();
		Self {
			msg,
			track: track.clone(),
			latest,
			key,
			frames,
			peer_fin: false,
			state: SliceState::Fetch(fetching),
		}
	}

	/// Whether it streams the slice already, so nothing is left to change.
	pub(super) fn serving(&self) -> bool {
		matches!(self.state, SliceState::Serve { .. })
	}

	/// The requester sends no update, so the slice is all it ever asks for.
	pub(super) fn peer_fin(&mut self) {
		self.peer_fin = true;
	}

	pub(super) fn via(&self) -> Option<Via> {
		match &self.state {
			SliceState::Fetch(fetching) => Some(fetching.via()),
			_ => None,
		}
	}

	/// Answer through a subscription instead, with the `update` that arrived, if any.
	pub(super) fn subscribe(self, update: Option<LiveUpdate>) -> SubscribeServe {
		let bounds = Bounds::new(&self.msg.ranges, None);
		let mut serve = SubscribeServe::subscribe(self.msg, bounds, &self.track, self.latest, update, None);
		if self.peer_fin {
			serve.peer_fin();
		}
		serve
	}

	/// Write the reply: `Break` once the slice went out, or `Continue` when only a subscription
	/// can answer.
	///
	/// A fetch that fails is one: the subscription waits for a group yet to be produced, and names
	/// one that never comes. So is a requester that may still update its ranges.
	pub(super) fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		loop {
			match &mut self.state {
				SliceState::Fetch(fetching) => {
					let Ok(group) = ready!(kio::Task::poll(fetching, waiter)) else {
						return Poll::Ready(Ok(ControlFlow::Continue(())));
					};
					let group = group.with_range(self.frames.clone());
					if !self.peer_fin || group.index() != self.frames.start {
						return Poll::Ready(Ok(ControlFlow::Continue(())));
					}
					self.state = SliceState::Info(group, self.track.info().into_inner());
				}
				SliceState::Info(group, info) => {
					let ietf = ready!(shared.peer_setup.poll_ietf(waiter));
					let info = ready!(kio::Task::poll(info, waiter))?;
					crate::ietf::flate::egress(&info, shared.version.has_compression())?;
					writer.buffer(&lite::SubscribeResponse::Start(lite::SubscribeStart {
						id: 0,
						start: Some(self.key),
						largest: lite::Edge::Unknown,
					}))?;

					let steerings = Steerings::new(shared.version, &self.msg.ranges);
					let steer = kio::Producer::new(steerings.steer(self.msg.priority, self.msg.order));
					let sub = Subscription::new(shared, &self.msg, self.track.name(), &info, ietf, &steer);
					sub.outcomes.set_stops(&[(self.key, self.frames.end)]);
					let mut covers = Membership::default();
					covers.set(0, steerings.ranges.get(&0).copied());
					covers.publish();
					let (policy, _) = sub.steer_seen.serving(&covers.frontier, None);
					let serve = Box::new(GroupServe::new(
						sub.group_context(),
						self.key,
						self.frames.start,
						Some(self.frames.end),
						sub.rank(self.key, policy),
						group.clone(),
						None,
					));
					self.state = SliceState::Serve {
						sub: Box::new(sub),
						serve: serve.covered_by(covers),
						opened: false,
					};
				}
				SliceState::Serve { sub, serve, opened } => {
					ready!(writer.poll_flush(waiter))?;
					if !*opened {
						match ready!(serve.poll_open(&mut sub.session, sub.group.as_ref(), waiter)) {
							Ok(()) => *opened = true,
							Err(err) => serve.settle_failed(&err),
						}
					}
					if *opened {
						ready!(kio::Task::poll(serve, waiter));
					}
					// The header did not fit the peer's varint, on a stream it never tied to this.
					if let Some(err) = sub.take_unencodable() {
						return Poll::Ready(Err(err));
					}
					// Failed on a stream that may never say which group it carried.
					let failed = std::mem::take(&mut *sub.outcomes.dropped.lock().unwrap());
					if let Some(Dropped { cause, .. }) = failed.into_iter().next() {
						let hole = match cause {
							GroupDrop::Verdict(hole) => hole,
							GroupDrop::Unjudged(budget) => Hole::stale(budget),
						};
						let groups = self.key..self.key + 1;
						writer.buffer(&lite::SubscribeResponse::given_up(groups, &hole, None, shared.version))?;
					}
					return Poll::Ready(Ok(ControlFlow::Break(())));
				}
			}
		}
	}
}

/// The group and the frames of it `msg` asks for, if it asks for nothing else.
///
/// One continuing another subscription leaves the groups both cover to whichever sends them first,
/// which only a subscription tracks.
pub(super) fn slice(version: Version, msg: &lite::Subscribe<'_>) -> Option<(u64, Range<u64>)> {
	if !version.has_ranges() || msg.continues.is_some() {
		return None;
	}
	let [range] = msg.ranges.as_slice() else {
		return None;
	};
	let (Some(lite::Anchor::Absolute(start)), Some(lite::Anchor::Absolute(end))) = (range.start, range.end) else {
		return None;
	};
	(start.group == end.group && start.group != RESERVED && start.frame < end.frame)
		.then_some((start.group, start.frame..end.frame))
}
