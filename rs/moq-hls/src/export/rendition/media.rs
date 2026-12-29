//! A rendition's hold on its media track: binding the broadcast that serves it and querying the track.

use std::sync::{Arc, Mutex};
use std::task::{Poll, ready};
use std::time::Duration;

use kio::clock::Wall;

use super::super::{Source, Sources, segments};
use super::Rendition;
use super::read::{GroupTrack, is_unservable};
use crate::Result;

/// How far behind the live edge a reader keeping up still asks for a group: a cursor's feed always,
/// and the media watcher once it caught up. A segment is listed only once a later one starts, so a
/// cursor keeping up fetches it at the live edge; the budget only has to cover a burst (a publisher
/// catching up) and a cursor that fell behind, which fetches anything older itself. The default zero
/// would deliver only the newest group of a burst.
pub(super) const FEED_MAX_DELAY: Duration = Duration::from_secs(30);

/// Join with every group within `max` of the live edge, giving up on one further behind. Narrowing
/// `max` later keeps where it joined.
pub(super) fn feed(max: Duration) -> moq_net::track::Subscription {
	let range = moq_net::track::Range::from(moq_net::track::Start::Live {
		min: None,
		max: Some(max),
	})
	.with_order(moq_net::track::Order::Ascending);
	moq_net::track::Subscription::default().with_ranges([range])
}

/// The broadcast serving this rendition's media. A sibling that ends ends the rendition: it is
/// never rebound onto whatever serves the path next.
pub(super) struct Media {
	catalog: Source,
	pub(super) lazy: bool,
	named: bool,
	pub(super) handle: Mutex<Handle>,
	pub(super) track: String,
	/// The rendition reads another broadcast than the catalog's.
	pub(super) sibling: bool,
}

pub(super) struct Handle {
	pub(super) binding: Arc<moq_mux::Binding>,
	/// The query pinning the track instance. Even an info query creates publisher demand, so a
	/// lazy rendition holds it only while serving media.
	pub(super) capture: Capture,
}

/// A rendition's query on its track.
#[expect(clippy::large_enum_variant, reason = "one per rendition, held in place")]
pub(super) enum Capture {
	/// Nothing asked yet, a lazy rendition released it, or the lookup failed: the next read
	/// looks the track up again.
	Idle,
	/// The query, through the binding, which follows a cold claim onto its job until it answers.
	Capturing {
		opening: moq_mux::binding::Open<Query>,
		/// The last query that failed, kept since End refuses any later lookup so reads of the
		/// track still see its failure.
		failed: Arc<Mutex<Option<(moq_net::broadcast::Consumer, moq_net::track::Resolving)>>>,
	},
	/// The query and the broadcast it answered on, pinning that track instance.
	Ready {
		broadcast: moq_net::broadcast::Consumer,
		resolving: moq_net::track::Resolving,
	},
}

/// Queries a track's info, answering with the query itself, which pins the instance.
pub(super) struct Query {
	broadcast: moq_net::broadcast::Consumer,
	resolving: Option<moq_net::track::Resolving>,
	failed: Arc<Mutex<Option<(moq_net::broadcast::Consumer, moq_net::track::Resolving)>>>,
}

impl kio::Task for Query {
	type Output = moq_net::Result<moq_net::track::Resolving>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let resolving = self.resolving.as_ref().expect("answers once");
		let answer = ready!(resolving.poll_ok(waiter));
		let resolving = self.resolving.take().expect("answers once");
		Poll::Ready(match answer {
			Ok(_) => Ok(resolving),
			Err(err) => {
				*self.failed.lock().expect("failed lock poisoned") = Some((self.broadcast.clone(), resolving));
				Err(err)
			}
		})
	}
}

impl Handle {
	/// Query track `name` through the binding, until it answers or fails. The lookup is made on
	/// the first poll: the query installs the identity, and reads pin to it through the query,
	/// since End may refuse any lookup made after this one. When `enforce_named` is set, any
	/// broadcast without a publisher-named (non-minted) identity is refused inside the opener
	/// before requesting the track, including across provisional-pin retries.
	pub(super) fn poll_capture(&mut self, name: &str, enforce_named: bool, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			match &mut self.capture {
				Capture::Idle => {
					let failed = Arc::new(Mutex::new(None));
					let slot = failed.clone();
					let track = name.to_string();
					let opening = self
						.binding
						.open(move |broadcast| {
							// Clear any prior attempt's failure before looking up on a new pin, so
							// a refused lookup on the replacement never reuses the old broadcast's
							// failed query.
							*slot.lock().expect("failed lock poisoned") = None;
							if enforce_named
								&& !broadcast
									.info()
									.identity
									.as_ref()
									.is_some_and(|identity| !identity.is_minted())
							{
								return Err(moq_net::Error::Stream(moq_net::StreamError::NotFound).into());
							}
							let track = broadcast.track(&track)?;
							Ok(Query {
								broadcast: broadcast.clone(),
								resolving: Some(track.info().into_inner()),
								failed: slot.clone(),
							})
						})
						.into_inner();
					self.capture = Capture::Capturing { opening, failed };
				}
				Capture::Capturing { opening, failed } => {
					let result = ready!(opening.poll_ok(waiter));
					let failed = failed.lock().expect("failed lock poisoned").take();
					self.capture = match result {
						Ok((broadcast, resolving)) => Capture::Ready { broadcast, resolving },
						// The binding settled on the broadcast the query failed on, so reads go
						// through that query and see its failure, as any read of the track does.
						Err(_) => match failed {
							Some((broadcast, resolving)) => Capture::Ready { broadcast, resolving },
							// The lookup itself was refused: the next read tries again.
							None => {
								self.capture = Capture::Idle;
								return Poll::Ready(());
							}
						},
					};
				}
				Capture::Ready { .. } => return Poll::Ready(()),
			}
		}
	}
}

impl Media {
	pub(super) fn source_path(&self) -> &moq_net::Path {
		&self.catalog.path
	}

	pub(super) fn bind(
		source: &moq_mux::Source,
		reference: &impl hang::catalog::Reference,
		track: &str,
		lazy: bool,
		named: bool,
	) -> moq_mux::Result<Self> {
		let rel = reference.broadcast();
		let mut handle = Handle {
			binding: Arc::new(source.bind(rel)?),
			capture: Capture::Idle,
		};
		let sibling = source.resolve_reference(rel) != source.resolve_reference(None);
		let enforce_named = named && sibling;
		if !lazy {
			// Ask for the track now: an eager rendition pins it as soon as it answers, while
			// `enforce_named` refuses minted siblings inside the opener before requesting a track.
			let _ = handle.poll_capture(track, enforce_named, &kio::Waiter::noop());
		}
		Ok(Self {
			catalog: Source::new(source.broadcast().info()),
			lazy,
			named,
			handle: Mutex::new(handle),
			track: track.to_string(),
			// `bind` already rejected an escaping reference, so both sides name a path.
			sibling,
		})
	}

	/// Whether incoming rows should be listed: not once the window stopped listing, as it does
	/// when the bound sibling ends.
	pub(super) fn admits(&self, window: &segments::Producer) -> bool {
		self.sync(window);
		window.lists()
	}

	/// End the window when a bound sibling has ended; retain its rows and media for draining.
	pub(super) fn sync(&self, window: &segments::Producer) -> Arc<moq_mux::Binding> {
		self.poll_sync(&kio::Waiter::noop(), window)
	}

	/// Register a sibling broadcast's close and retain its track before new lookups are refused.
	fn poll_sync(&self, waiter: &kio::Waiter, window: &segments::Producer) -> Arc<moq_mux::Binding> {
		let mut handle = self.handle.lock().expect("media lock poisoned");
		let enforce_named = self.sibling && self.named;
		if enforce_named
			&& matches!(
				handle.binding.poll_broadcast(waiter),
				Poll::Ready(Ok(ref broadcast)) if self.is_minted_sibling(broadcast)
			) {
			return handle.binding.clone();
		}
		if !self.lazy && handle.binding.poll_broadcast(waiter).is_ready() {
			let _ = handle.poll_capture(&self.track, enforce_named, waiter);
		}
		// The catalog watcher already owns the lifetime of its own broadcast. Only a
		// sibling can end independently and needs a close waiter per rendition.
		if !self.sibling {
			return handle.binding.clone();
		}
		// Closed for good: a cold claim's broadcast closing hands off to its job instead. Once
		// `Capture::Ready` holds a broadcast, watch that captured broadcast directly so a failed
		// query on a provisional binding still ends the rendition when its broadcast closes.
		let closed = match &handle.capture {
			Capture::Ready { broadcast, .. } => broadcast.poll_closed(waiter).is_ready(),
			_ => {
				matches!(handle.binding.poll_broadcast(waiter), Poll::Ready(Ok(_)))
					&& handle.binding.poll_closed(waiter).is_ready()
			}
		};
		if closed {
			// End and Restart both drain only the pinned identity. Looking its path up again
			// could serve a replacement under the old track's rows.
			window.end();
		}
		handle.binding.clone()
	}

	/// Whether `broadcast` is disallowed because this is a named-only export and `broadcast` is a
	/// sibling without a publisher-named (non-minted) identity.
	fn is_minted_sibling(&self, broadcast: &moq_net::broadcast::Consumer) -> bool {
		self.sibling
			&& self.named
			&& !broadcast
				.info()
				.identity
				.as_ref()
				.is_some_and(|identity| !identity.is_minted())
	}

	/// Opening the track settles the binding before it can list rows. The pin survives even
	/// when a lazy watcher releases its track or a replacement takes over the path.
	pub(super) fn source(&self) -> Option<Source> {
		let handle = self.handle.lock().expect("media lock poisoned");
		match handle.binding.poll_broadcast(&kio::Waiter::noop()) {
			Poll::Ready(Ok(broadcast)) => Some(Source::new(broadcast.info())),
			_ => None,
		}
	}

	/// Whether this rendition's settled binding is a sibling broadcast without a publisher-named
	/// identity under `Config::named`.
	pub(super) fn is_minted(&self) -> bool {
		let handle = self.handle.lock().expect("media lock poisoned");
		matches!(
			handle.binding.poll_broadcast(&kio::Waiter::noop()),
			Poll::Ready(Ok(broadcast)) if self.is_minted_sibling(&broadcast)
		)
	}

	/// The settled authorization refusal of this rendition's referenced broadcast.
	pub(super) fn refusal(&self) -> Option<crate::Error> {
		let handle = self.handle.lock().expect("media lock poisoned");
		match handle.binding.poll_broadcast(&kio::Waiter::noop()) {
			Poll::Ready(Err(err @ moq_mux::Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unauthorized)))) => {
				Some(err.into())
			}
			_ => None,
		}
	}

	/// The media track handle on `binding`, with that bound broadcast so a fetch can tell a
	/// gone publisher from a live failure.
	///
	/// `binding` is the handle captured with the rows being served. Collecting the answer
	/// never looks the path up ad hoc: a same-path republish installs a new broadcast whose
	/// group numbering restarts, and those bytes must not be served under rows produced for
	/// the publisher it replaced.
	pub(super) fn poll_track_or_refusal(
		&self,
		binding: &moq_mux::Binding,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<(moq_net::broadcast::Consumer, moq_net::track::Consumer)>>> {
		let track = ready!(self.poll_track(binding, waiter));
		// The bind can be refused while this read waits. Preserve that exact identity's
		// authorization error; other failed or disconnected references stay missing.
		if track.is_none()
			&& let Poll::Ready(Err(
				err @ moq_mux::Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unauthorized)),
			)) = binding.poll_broadcast(&kio::Waiter::noop())
		{
			return Poll::Ready(Err(err.into()));
		}
		Poll::Ready(Ok(track))
	}

	fn poll_track(
		&self,
		binding: &moq_mux::Binding,
		waiter: &kio::Waiter,
	) -> Poll<Option<(moq_net::broadcast::Consumer, moq_net::track::Consumer)>> {
		let Ok(broadcast) = std::task::ready!(binding.poll_broadcast(waiter)) else {
			return Poll::Ready(None);
		};
		if self.is_minted_sibling(&broadcast) {
			return Poll::Ready(None);
		}
		let mut handle = self.handle.lock().expect("media lock poisoned");
		ready!(handle.poll_capture(&self.track, self.sibling && self.named, waiter));
		Poll::Ready(match &handle.capture {
			Capture::Ready { broadcast, resolving } if !self.is_minted_sibling(broadcast) => {
				Some((broadcast.clone(), resolving.track()))
			}
			_ => None,
		})
	}

	/// Resolve the pinned track's addressing before constructing a media read.
	pub(super) fn poll_group_track(
		&self,
		binding: &moq_mux::Binding,
		waiter: &kio::Waiter,
		unmetered: bool,
	) -> Poll<Result<Option<GroupTrack>>> {
		let Some((broadcast, track)) = ready!(self.poll_track_or_refusal(binding, waiter))? else {
			return Poll::Ready(Ok(None));
		};
		let timed = match ready!(track.info().into_inner().poll_ok(waiter)) {
			Ok(info) => info.timescale.is_some(),
			Err(err) if is_unservable(&err, &broadcast) => return Poll::Ready(Ok(None)),
			Err(err) => return Poll::Ready(Err(err.into())),
		};
		Poll::Ready(Ok(Some(GroupTrack {
			broadcast,
			track: if unmetered { track.unmetered() } else { track },
			timed,
		})))
	}
}

impl Rendition {
	/// End the window if the bound sibling ended, registering `waiter` to wake when it does, and
	/// return the binding this rendition's media is fetched through now.
	pub(crate) fn poll_media(&self, waiter: &kio::Waiter) -> Arc<moq_mux::Binding> {
		self.media.poll_sync(waiter, &self.live)
	}

	/// Why listings refuse: the referenced media is denied, or the window failed.
	pub(super) fn failure(&self, window: &segments::Window) -> Option<crate::Error> {
		self.media.refusal().or_else(|| window.failed.clone())
	}

	/// Return bound media or its authorization refusal, leaving the window alone.
	pub(crate) fn authorize(&self) -> Result<Arc<moq_mux::Binding>> {
		let binding = self.media.sync(&self.live);
		match self.media.refusal() {
			Some(err) => Err(err),
			None => Ok(binding),
		}
	}

	/// Refuse denied media or a failed window (see [`failure`](Self::failure)).
	pub(crate) fn check(&self) -> Result<()> {
		self.authorize()?;
		match self.live.failure() {
			Some(err) => Err(err),
			None => Ok(()),
		}
	}

	/// Whether this rendition's referenced broadcast is a minted sibling refused under
	/// `Config::named`.
	pub(crate) fn is_minted(&self) -> bool {
		self.media.sync(&self.live);
		self.media.is_minted()
	}

	/// Whether this rendition failed while the catalog did not, so listings leave it out while
	/// its siblings stay available.
	pub(crate) fn failed_alone(&self) -> bool {
		self.fanout.failure().is_none() && (self.is_minted() || self.check().is_err())
	}

	pub(crate) fn add_sources(&self, sources: &mut Sources) {
		let binding = self.media.source();
		// Lazy includes name the catalog by an opaque ID in the URL. A cache needs its
		// path too. Before media resolves, the catalog alone can supply an init.
		if self.media.lazy || binding.is_none() {
			sources.0.insert(self.media.catalog.clone());
		}
		sources.0.extend(binding);
	}

	pub(super) fn sources(&self) -> Sources {
		let mut sources = Sources::default();
		self.add_sources(&mut sources);
		sources
	}

	/// Whether a track query pins this rendition's media identity.
	#[cfg(all(test, feature = "server"))]
	pub(crate) fn pinned(&self) -> bool {
		matches!(
			self.media.handle.lock().expect("media lock poisoned").capture,
			Capture::Capturing { .. } | Capture::Ready { .. }
		)
	}

	/// Poll until the broadcast serving this rendition's media settles: `true` once it resolved,
	/// `false` if it failed, however. A listing advertises only a resolved rendition, so never
	/// one whose authorization is pending or whose media can't be read.
	pub(crate) fn poll_resolved(&self, waiter: &kio::Waiter) -> Poll<bool> {
		self.poll_media(waiter)
			.poll_broadcast(waiter)
			.map(|result| result.is_ok_and(|broadcast| !self.media.is_minted_sibling(&broadcast)))
	}

	/// Whether a listing should wait for this rendition, registering `waiter` for that changing:
	/// not once listings [refuse](Self::poll_refused) it, nor while nothing serves the broadcast it
	/// references, though it is listed if that is announced after all.
	pub(crate) fn poll_servable(&self, waiter: &kio::Waiter) -> bool {
		self.poll_refused(waiter).is_pending() && !self.is_unannounced(waiter)
	}

	/// Whether nothing serves the broadcast this rendition references, registering `waiter` for
	/// that changing. It stays so once the catalog ended.
	pub(crate) fn is_unannounced(&self, waiter: &kio::Waiter) -> bool {
		self.live.unserved()
			|| matches!(
				self.poll_media(waiter).poll_status(waiter),
				Poll::Ready(moq_mux::binding::Status::Unannounced)
			)
	}

	/// Poll until listings of this rendition refuse (see [`check`](Self::check)), waking when its
	/// media is denied or its media track fails.
	pub(crate) fn poll_refused(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.poll_media(waiter);
		let _ = self.live.poll_failed(waiter);
		if self.media.is_minted() || self.check().is_err() {
			Poll::Ready(())
		} else {
			Poll::Pending
		}
	}

	/// The wall-clock time of a media timestamp, when the catalog advertises its broadcast
	/// clock; an unrepresentable result maps to no time rather than a truncated one.
	pub(crate) fn wall_clock(&self, pts: moq_net::Timestamp) -> Option<Wall> {
		let clock = self.clock.as_ref()?;
		clock.wall_clock(pts).ok()
	}

	/// Subscribe to the media track on `binding` once it resolves: `None` when it never will.
	pub(crate) fn poll_subscribe(
		&self,
		binding: &moq_mux::Binding,
		waiter: &kio::Waiter,
	) -> Poll<Option<moq_net::track::Subscribing>> {
		let track = std::task::ready!(self.media.poll_track(binding, waiter));
		let feed = feed(FEED_MAX_DELAY);
		Poll::Ready(track.map(|(_, track)| track.subscribe(feed).into_inner()))
	}
}
