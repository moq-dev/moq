//! Following a catalog rendition's broadcast across the publisher identities that serve it.
//!
//! An announcement is the online and offline signal, so a reader that restarts on each identity
//! follows [`Identities`] rather than pinning one broadcast as a [`Binding`](crate::Binding) does.

use std::task::{Poll, ready};

/// The publisher identities serving a broadcast as each comes online, takes over, and goes.
///
/// [`Source::identities`](crate::Source::identities) follows the catalog path through the origin.
/// [`Source::follow`](crate::Source::follow) follows sibling paths the same way, but the
/// catalog's own broadcast is handed out once and its end never reported, since a reader
/// follows its catalog's end itself.
pub struct Identities(Feed);

/// Follows a referenced path, naming it once if discovery settles with nothing serving it. A relay
/// only leaves out what a session may not read, so a denied reference otherwise waits in silence.
pub(crate) struct Reference {
	following: Box<moq_net::origin::Following>,
	/// The path to name, until it is named or served.
	unserved: Option<moq_net::Path>,
}

impl Reference {
	pub(crate) fn new(origin: &moq_net::origin::Consumer, path: &moq_net::Path) -> Result<Self, moq_net::Error> {
		Ok(Self {
			unserved: Some(path.clone()),
			..Self::unnamed(origin, path)?
		})
	}

	/// Follow a path that is no reference, such as the catalog's own, without naming it.
	pub(crate) fn unnamed(origin: &moq_net::origin::Consumer, path: &moq_net::Path) -> Result<Self, moq_net::Error> {
		Ok(Self {
			following: Box::new(origin.follow(path, None)?),
			unserved: None,
		})
	}

	/// See [`Following::poll_available`](moq_net::origin::Following::poll_available).
	pub(crate) fn poll_available(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<moq_net::broadcast::Consumer>, moq_net::Error>> {
		let next = self.following.poll_available(waiter);
		if next.is_ready() {
			self.unserved = None;
		} else if self.unserved.is_some()
			&& self.following.poll_synced(waiter).is_ready()
			&& let Some(path) = self.unserved.take()
		{
			tracing::warn!(%path, "referenced broadcast is not announced, or this session may not read it");
		}
		next
	}

	/// Ready while discovery has settled with nothing serving the path. Poll
	/// [`Self::poll_available`] first.
	pub(crate) fn poll_unannounced(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.following.poll_synced(waiter)
	}
}

enum Feed {
	/// Every identity announced at a path.
	Following { following: Reference, phase: Phase },
	/// One identity, handed out once.
	Fixed(Option<moq_net::broadcast::Consumer>),
}

/// What an [`Identities`] last reported of its path.
enum Phase {
	/// Nothing yet.
	Discovering,
	/// An identity serves it.
	Live,
	/// Nothing serves it: it is unannounced, went offline, or refused.
	Idle,
}

/// A change to what serves a followed path.
#[derive(Clone)]
#[non_exhaustive]
pub enum Event {
	/// An identity came online or took over.
	Online(moq_net::broadcast::Consumer),
	/// The path went offline.
	Offline,
	/// Discovery settled with nothing serving the path, as when the session may not read it.
	/// Reported at most once, before any other event. An announcement can still follow.
	Unannounced,
}

impl Identities {
	/// Follow every identity announced at a path.
	pub(crate) fn following(following: Reference) -> Self {
		Self(Feed::Following {
			following,
			phase: Phase::Discovering,
		})
	}

	pub(crate) fn fixed(broadcast: moq_net::broadcast::Consumer) -> Self {
		Self(Feed::Fixed(Some(broadcast)))
	}

	/// The next change to the identity serving the path, skipping [`Event::Unannounced`].
	///
	/// Returns each identity as it comes online or takes over, and `None` once the path goes
	/// offline. Fails as [`poll_event`](Self::poll_event) does.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<moq_net::broadcast::Consumer>>> {
		loop {
			return Poll::Ready(Ok(match ready!(self.poll_event(waiter))? {
				Event::Online(broadcast) => Some(broadcast),
				Event::Offline => None,
				Event::Unannounced => continue,
			}));
		}
	}

	/// The next change, including that nothing is announced; see
	/// [`Following::available`](moq_net::origin::Following::available).
	///
	/// Fails once the origin closes, and with any resolution failure, such as a handler refusing
	/// the path; the call after a refusal waits for the serving route to change.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_event(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Event>> {
		let (following, phase) = match &mut self.0 {
			Feed::Following { following, phase } => (following, phase),
			Feed::Fixed(broadcast) => {
				return match broadcast.take() {
					Some(broadcast) => Poll::Ready(Ok(Event::Online(broadcast))),
					None => Poll::Pending,
				};
			}
		};
		loop {
			let event = match following.poll_available(waiter) {
				Poll::Ready(Ok(Some(broadcast))) => {
					*phase = Phase::Live;
					Event::Online(broadcast)
				}
				// Report the end of what was handed out once.
				Poll::Ready(Ok(None)) => match std::mem::replace(phase, Phase::Idle) {
					Phase::Live => Event::Offline,
					Phase::Discovering | Phase::Idle => continue,
				},
				Poll::Ready(Err(err)) => {
					if matches!(phase, Phase::Discovering) {
						*phase = Phase::Idle;
					}
					return Poll::Ready(Err(err.into()));
				}
				Poll::Pending if matches!(phase, Phase::Discovering) => {
					ready!(following.poll_unannounced(waiter));
					*phase = Phase::Idle;
					Event::Unannounced
				}
				Poll::Pending => return Poll::Pending,
			};
			return Poll::Ready(Ok(event));
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::source::{produce_origin, resolved};
	use moq_net::path::Relative;

	/// Let the origin's driver run the fronts that announcements started.
	async fn settle() {
		for _ in 0..10 {
			tokio::task::yield_now().await;
		}
	}

	fn route(identity: &moq_net::Identity) -> moq_net::origin::RouteOptions {
		moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0)
	}

	/// The next change a follower reports, which must arrive within the origin's update hold.
	async fn followed(follow: &mut Identities) -> Option<moq_net::broadcast::Consumer> {
		kio::clock::timeout(std::time::Duration::from_secs(1), follow.next())
			.await
			.expect("no change")
			.expect("the follow failed")
	}

	/// The follower stays quiet past the origin's update hold.
	async fn quiet(follow: &mut Identities) {
		if kio::clock::timeout(std::time::Duration::from_secs(1), follow.next())
			.await
			.is_ok()
		{
			panic!("expected no change");
		}
	}

	/// A sibling announced after the follow starts it, its end idles it, and its return starts
	/// it again.
	#[tokio::test(start_paused = true)]
	async fn a_follow_starts_late_and_survives_an_end() {
		let origin = produce_origin();
		let _catalog = origin.route("a/pub", Default::default()).unwrap();
		settle().await;
		let source = resolved(&origin, "a/pub").await;
		let mut follow = source.follow(Some(&Relative::new("./source").unwrap())).unwrap();
		quiet(&mut follow).await;

		let first = origin.route("a/source", Default::default()).unwrap();
		let started = followed(&mut follow).await.expect("a start");
		assert_eq!(started.info().path.as_str(), "a/source");

		drop(first);
		assert!(followed(&mut follow).await.is_none(), "an end");
		quiet(&mut follow).await;

		let _second = origin.route("a/source", Default::default()).unwrap();
		let restarted = followed(&mut follow).await.expect("a start");
		assert!(!restarted.is_clone(&started));
	}

	/// Events name an unannounced path once, never after it was served, and wake for a late start.
	#[tokio::test(start_paused = true)]
	async fn events_report_an_unannounced_path_once() {
		let origin = produce_origin();
		let _catalog = origin.route("a/pub", Default::default()).unwrap();
		settle().await;
		let source = resolved(&origin, "a/pub").await;
		let mut follow = source.follow(Some(&Relative::new("./source").unwrap())).unwrap();
		assert!(matches!(follow.event().await, Ok(Event::Unannounced)));

		for _ in 0..2 {
			quiet(&mut follow).await;
			let route = async {
				kio::clock::sleep(std::time::Duration::from_secs(1)).await;
				origin.route("a/source", Default::default()).unwrap()
			};
			let (online, route) = tokio::join!(follow.event(), route);
			assert!(matches!(online, Ok(Event::Online(_))));
			drop(route);
			assert!(matches!(follow.event().await, Ok(Event::Offline)));
		}
	}

	/// A replacement restarts the follow, and its end hands the old identity out again.
	#[tokio::test(start_paused = true)]
	async fn a_follow_restarts_on_a_replacement() {
		let origin = produce_origin();
		let (old_identity, new_identity) = (moq_net::Identity::random(), moq_net::Identity::random());
		let _catalog = origin.route("a/pub", Default::default()).unwrap();
		let _old = origin.route("a/source", route(&old_identity)).unwrap();
		settle().await;
		let source = resolved(&origin, "a/pub").await;
		let rel = Relative::new("./source").unwrap();
		let mut follow = source.follow(Some(&rel)).unwrap();
		let old = followed(&mut follow).await.unwrap();
		assert_eq!(old.info().identity.as_ref(), Some(&old_identity));

		let new = origin.route("a/source", route(&new_identity)).unwrap();
		let replaced = followed(&mut follow).await.unwrap();
		assert_eq!(replaced.info().identity.as_ref(), Some(&new_identity));
		// The old identity still serves the subscriptions already on it.
		assert!(!old.is_closed());

		// The replacement goes and the old identity wins again.
		drop(new);
		let back = followed(&mut follow).await.unwrap();
		assert_eq!(back.info().identity.as_ref(), Some(&old_identity));
	}

	/// A self-reference reads only the catalog identity, whatever replaces it at the path.
	#[tokio::test(start_paused = true)]
	async fn a_follow_of_the_catalog_keeps_its_identity() {
		let origin = produce_origin();
		let old = origin.route("a/pub", Default::default()).unwrap();
		settle().await;
		let source = resolved(&origin, "a/pub").await;
		let mut follow = source.follow(Some(&Relative::new("./pub").unwrap())).unwrap();
		assert!(followed(&mut follow).await.unwrap().is_clone(&source.broadcast()));

		let new = origin.route("a/pub", Default::default()).unwrap();
		quiet(&mut follow).await;
		// Even a takeover before the first poll is visible without moving the catalog pin.
		let mut identities = source.identities().unwrap();
		let current = followed(&mut identities).await.unwrap();
		assert_eq!(current.info().identity.as_ref(), Some(&new.identity()));
		assert!(!current.is_clone(&source.broadcast()));
		// Its end is the catalog's, which the catalog's reader sees.
		drop(old);
		quiet(&mut follow).await;
	}
}
