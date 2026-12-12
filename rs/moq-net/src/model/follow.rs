use std::task::{Poll, ready};

use super::WeakEntry;
use super::origin_impl::{Announce, Consumer, Moved, Requesting, RouteEvent, RouteKind, Routes};
use crate::{Error, Identity, Path, broadcast};

/// The announcements covering one path, as one broadcast coming online, being replaced, and
/// going offline. Created by [`Consumer::routes`].
///
/// Several routes can cover the path at once, such as the path itself and a prefix above it,
/// and the cursor is rooted at the path, so it presents only the one a request resolves through,
/// ranked as a request ranks them. Another route taking over is a
/// [`Restart`](RouteKind::Restart), unless both carry the same identity: those serve one
/// continuous stream, so it is an [`Update`](RouteKind::Update), as for a job's route that
/// names its claim's identity. An end followed by a start is a gap that ended any
/// request on the old route, even when both routes carry one identity. Routes beneath the path
/// serve other broadcasts and are ignored.
pub(crate) struct Follow {
	announced: Routes,
	/// The route serving the path, as last reported.
	serving: Option<Announce>,
}

impl Follow {
	pub(super) fn new(announced: Routes) -> Self {
		Self {
			announced,
			serving: None,
		}
	}

	/// The next change to the route serving the path, or `None` once the origin closes.
	#[cfg(all(test, feature = "async"))]
	pub async fn next(&mut self) -> Option<RouteEvent> {
		kio::wait(|waiter| self.poll_next(waiter)).await
	}

	/// Poll for the next change, registering `waiter` when there is none yet.
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Option<RouteEvent>> {
		loop {
			let Some(event) = ready!(self.announced.poll_next(waiter)) else {
				return Poll::Ready(None);
			};
			if let Some(event) = self.fold(event) {
				return Poll::Ready(Some(event));
			}
		}
	}

	/// Poll until every source feeding this follower has synced, registering `waiter` until
	/// then. A path [`poll_next`](Self::poll_next) has not started by then is not announced,
	/// rather than not heard yet. See [`Routes::poll_synced`].
	pub fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.announced.poll_synced(waiter)
	}

	/// The route serving the path, which is the one a request resolves.
	fn serving(&self) -> Option<&Announce> {
		self.serving.as_ref()
	}

	/// Apply one event of the cursor, returning what it means for the path, if anything.
	fn fold(&mut self, event: RouteEvent) -> Option<RouteEvent> {
		// Every claim covering the path presents at the cursor's root.
		if !event.announce.prefix.is_empty() {
			return None;
		}
		let kind = match (event.kind, &self.serving) {
			(RouteKind::End | RouteKind::Offline, None) => return None,
			(kind @ (RouteKind::End | RouteKind::Offline), Some(_)) => {
				self.serving = None;
				kind
			}
			(_, None) => RouteKind::Start,
			(RouteKind::Start, Some(before)) => match before.route.identity == event.announce.route.identity {
				true => RouteKind::Update,
				false => RouteKind::Restart,
			},
			(kind, Some(_)) => kind,
		};
		if !matches!(kind, RouteKind::End | RouteKind::Offline) {
			self.serving = Some(event.announce.clone());
		}
		Some(RouteEvent {
			kind,
			announce: event.announce,
		})
	}
}

/// Each identity serving one path, handed out as it takes over. Created by
/// [`Consumer::follow`](crate::origin::Consumer::follow).
pub struct Following {
	consumer: Consumer,
	path: Path,
	/// The only identity handed out, if pinned.
	identity: Option<Identity>,
	follow: Follow,
	/// An identity serves the path that was not handed out yet.
	unseen: bool,
	/// The resolution in flight, kept across a dropped wait so a retry picks it up.
	resolving: Option<Requesting>,
	/// The broadcast handed out last, until the path goes offline, the broadcast ends, or a
	/// resolution is refused.
	last: Option<Last>,
	/// Whether the end of what was handed out is still to be reported.
	handed: Handed,
	/// The last resolution was refused: any change to the serving route, even the same
	/// identity over another route, is worth asking again.
	refused: bool,
	/// With a pluggable router, what it selects for the path, which serves it whenever no
	/// announcement does.
	routed: Option<Routed>,
}

/// What a [`Following`] learns from its origin's router: the same watch a front reads, so
/// it hears of each identity the router picks without announcements or polling.
struct Routed {
	watch: Box<dyn crate::routing::RouteWatch>,
	selected: Selected,
	/// The selection was acted on: resolved, refused, or its broadcast ended. Only a change
	/// asks again.
	used: bool,
	/// The resolution in flight follows the router's selection.
	resolving: bool,
	/// What was handed out last came from the router.
	handed: bool,
}

/// A router's selection for the followed path.
#[derive(Clone, PartialEq, Eq)]
enum Selected {
	Nothing,
	Route(Identity),
	Refused,
}

/// The broadcast a [`Following`] handed out last, and what it waits on once that closes.
struct Last {
	/// Weak, so it never keeps one the caller let go of from retiring.
	broadcast: broadcast::WeakConsumer,
	/// Once the broadcast closed, waits for its identity to stop serving the path.
	moved: Option<Moved>,
	/// A change resolved to this broadcast while it was still open, so it counts as delivered
	/// only until the broadcast closes.
	absorbed: bool,
}

/// Whether a [`Following`] owes the end of the broadcast it handed out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Handed {
	/// Nothing handed out, or its end already reported.
	Nothing,
	/// A broadcast was handed out and its end is not yet due, even if a refused takeover means
	/// it no longer serves the path.
	Live,
	/// The broadcast handed out stopped serving the path, and its end is owed.
	Ended,
}

impl Following {
	pub(super) fn new(consumer: Consumer, path: Path, identity: Option<Identity>, follow: Follow) -> Self {
		let routed = consumer.watch_route(&path, identity.clone()).map(|watch| Routed {
			watch,
			selected: Selected::Nothing,
			used: false,
			resolving: false,
			handed: false,
		});
		Self {
			consumer,
			path,
			identity,
			follow,
			unseen: false,
			resolving: None,
			last: None,
			handed: Handed::Nothing,
			refused: false,
			routed,
		}
	}

	/// The next change to the identity serving the path; see
	/// [`Consumer::follow`](crate::origin::Consumer::follow).
	///
	/// Returns the broadcast of each identity as it comes online or takes over, and `None`
	/// once the path the one handed out last served goes offline, or, when pinned, another
	/// identity takes it over. Returns [`Error::Closed`] once the origin closes, and any other
	/// resolution failure as-is, such as a handler refusing the path; the next call then waits
	/// for the serving route to change, even to another route of the same identity, instead of
	/// asking the refusing route again. An abandoned wait keeps its progress for the next call.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_available(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<broadcast::Consumer>, Error>> {
		loop {
			// Apply every change on hand before reading an answer, so a burst of them hands out
			// only the identity serving the path now. A resolution in flight answers for the
			// routes before the change, such as an end and a start for the identity it resolved,
			// so it starts over.
			if self.settle(waiter)? | self.settle_routed(waiter) {
				self.resolving = None;
			}
			// Report an end before whatever serves next, so a reader drops the old broadcast first.
			if self.handed == Handed::Ended {
				self.handed = Handed::Nothing;
				return Poll::Ready(Ok(None));
			}
			// The broadcast handed out ended while the path is still served: its identity's
			// routes may have gone, and another identity's, beneath the same announcement,
			// taken the path over. It also ends once the caller lets go of it, so only its
			// identity no longer serving the path makes whatever serves it now next, unless a
			// change it absorbed is owed. A refusal forgets it, so only a route change asks again.
			if !self.unseen
				&& self.follow.serving().is_some()
				&& let Some(last) = &mut self.last
				&& let broadcast = last.broadcast.consume()
				&& broadcast.poll_closed(waiter).is_ready()
			{
				let moved = match &broadcast.info().identity {
					_ if last.absorbed => true,
					Some(identity) => last
						.moved
						.get_or_insert_with(|| {
							self.consumer
								.moved(self.path.clone(), identity.clone(), self.identity.is_some())
						})
						.poll(waiter)
						.is_ready(),
					None => true,
				};
				if moved {
					last.moved = None;
					self.unseen = true;
				}
			}
			// Nothing announced serves the path: whatever the router selects does, once.
			let mut pin = self.identity.clone();
			if !self.unseen
				&& self.handed == Handed::Nothing
				&& self.follow.serving().is_none()
				&& let Some(routed) = &mut self.routed
				&& !routed.used
				&& routed.selected != Selected::Nothing
			{
				routed.used = true;
				routed.resolving = true;
				self.unseen = true;
			}
			if !self.unseen {
				return Poll::Pending;
			}
			// A request pinned to the router's pick never joins the front of the identity it
			// replaced, which may not have retired yet. An announcement taking the path over
			// meanwhile is resolved instead.
			if let Some(routed) = &mut self.routed {
				routed.resolving &= self.follow.serving().is_none();
				if let (true, Selected::Route(identity)) = (routed.resolving, &routed.selected) {
					pin = Some(identity.clone());
				}
			}

			let resolving = self
				.resolving
				.get_or_insert_with(|| self.consumer.routing(self.path.clone(), pin));
			let resolved = ready!(kio::Task::poll(resolving, waiter));
			self.resolving = None;
			if let Some(routed) = &mut self.routed {
				let resolving = std::mem::take(&mut routed.resolving);
				routed.used |= resolving;
				routed.handed = resolving && resolved.is_ok();
			}
			// Handed out or refused, this announcement is settled: after a refusal, the next
			// call waits for the serving route to change rather than asking it again. That
			// includes the broadcast handed out last moving off the path, which led here.
			self.unseen = false;
			self.refused = resolved.is_err();
			let broadcast = match resolved {
				Ok(broadcast) => broadcast,
				// `handed` stays: the end of what was handed out is still owed once the path goes
				// offline.
				Err(err) => {
					self.last = None;
					return Poll::Ready(Err(err));
				}
			};

			// Resolving can run ahead of the follower: another identity resolves at once while
			// the origin holds its restart, and that restart then names the identity handed
			// out. The caller freeing it before reading the restart is owed it again.
			let weak = broadcast.weak();
			if let Some(last) = &mut self.last
				&& last.broadcast.same_channel(&weak)
			{
				last.absorbed = true;
				continue;
			}
			self.last = Some(Last {
				broadcast: weak,
				moved: None,
				absorbed: false,
			});
			self.handed = Handed::Live;
			return Poll::Ready(Ok(Some(broadcast)));
		}
	}

	/// Whether the origin closed, so [`Self::poll_available`] only fails from here on.
	pub(crate) fn is_closed(&self) -> bool {
		self.follow.announced.is_closed()
	}

	/// Poll until every source feeding the follower has synced with nothing serving the path
	/// and nothing in flight: the path is not served, rather than not heard of yet.
	pub(crate) fn poll_absent(&self, waiter: &kio::Waiter) -> Poll<()> {
		ready!(self.follow.poll_synced(waiter));
		match self.unseen || self.resolving.is_some() || self.follow.serving().is_some() {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	}

	/// Apply every change on hand, returning whether any came through.
	fn settle(&mut self, waiter: &kio::Waiter) -> Result<bool, Error> {
		let mut changed = false;
		while let Poll::Ready(event) = self.follow.poll_next(waiter) {
			changed |= self.apply(event.ok_or(Error::Closed)?);
		}
		Ok(changed)
	}

	/// Apply what the router selected since, returning whether it changed. What it handed out
	/// ends once it selects something else, an announcement takes the path over, or the
	/// broadcast itself ends; only another selection then asks it again.
	fn settle_routed(&mut self, waiter: &kio::Waiter) -> bool {
		let Some(routed) = &mut self.routed else {
			return false;
		};
		let mut changed = false;
		while let Poll::Ready(update) = routed.watch.poll_route(waiter) {
			let selected = match update {
				Ok(Some(route))
					if (route.local || !self.consumer.local_view())
						&& self.identity.as_ref().is_none_or(|pin| *pin == route.identity) =>
				{
					Selected::Route(route.identity)
				}
				Ok(_) => Selected::Nothing,
				Err(_) => Selected::Refused,
			};
			if selected != routed.selected {
				routed.selected = selected;
				routed.used = false;
				changed = true;
			}
		}
		let ended = routed.handed
			&& (changed
				|| self.follow.serving().is_some()
				|| self
					.last
					.as_ref()
					.is_none_or(|last| last.broadcast.consume().poll_closed(waiter).is_ready()));
		if ended {
			routed.handed = false;
			self.end();
		}
		changed
	}

	/// The broadcast handed out last stopped serving the path: owe its end, and hand out
	/// whatever serves next, even the same identity coming back.
	fn end(&mut self) {
		if self.handed == Handed::Live {
			self.handed = Handed::Ended;
		}
		self.last = None;
	}

	/// Apply one change to the path, returning whether it is one.
	fn apply(&mut self, event: RouteEvent) -> bool {
		match event {
			// Another identity taking over ends a pinned follower's own stream, which is handed
			// out again once it serves the path again.
			RouteEvent {
				kind: RouteKind::Restart,
				announce,
			} if self
				.identity
				.as_ref()
				.is_some_and(|pin| announce.route.identity.as_ref() != Some(pin)) =>
			{
				self.end();
				return false;
			}
			// A pinned resolution refuses any other identity, waiting until its own serves again.
			RouteEvent {
				kind: RouteKind::Start | RouteKind::Restart,
				..
			} => self.unseen = true,
			// An end is a gap that ended every request on the old route, so whatever serves the
			// path next is handed out, even the same identity coming back.
			RouteEvent {
				kind: RouteKind::End | RouteKind::Offline,
				..
			} => {
				self.unseen = false;
				self.end();
			}
			// After a refusal, another route may answer what the last one refused.
			RouteEvent {
				kind: RouteKind::Update,
				..
			} if self.refused => self.unseen = true,
			// The same identity over another route, which its subscriptions ride out.
			RouteEvent {
				kind: RouteKind::Update,
				..
			} => return false,
		}
		true
	}
}

#[cfg(all(test, feature = "async"))]
mod tests;
