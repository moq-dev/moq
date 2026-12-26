//! Following a broadcast's catalog into its rendition set.

use std::{
	sync::{Arc, Mutex},
	task::{Poll, ready},
	time::Duration,
};

use moq_mux::catalog::{self, Stream};
use rand::RngExt;

#[cfg(doc)]
use super::Config;
use super::{include, renditions};

/// Backoff bounds for the initial catalog subscription.
///
/// The usual failure is a publisher that has announced its broadcast but not yet written its
/// catalog track, so this waits for external state rather than repeating a failed request.
/// Escalating for that reason: a source that stays silent for an hour must not be polled four times
/// a second for an hour.
///
/// Deliberately no give-up budget, and no attempt to judge which failures are worth waiting on. The
/// broadcast closing is what ends the wait, and a relay-side broadcast outlives its publisher's
/// session, so any deadline here is a window in which a publisher outage leaves the broadcaster
/// permanently empty with nothing to recover it.
const CATALOG_RETRY_MIN: Duration = Duration::from_millis(250);
const CATALOG_RETRY_MAX: Duration = Duration::from_secs(5);

/// A catalog subscription handed from the server's cold-claim probe into [`WatchCatalog`], either
/// already accepted or still opening at the probe deadline so publisher demand is not dropped.
#[cfg_attr(
	not(feature = "server"),
	expect(dead_code, reason = "only `server` probes the catalog")
)]
pub(crate) enum InitialCatalog {
	Subscribing(catalog::Subscribing<()>),
	Ready(Box<catalog::Consumer<()>>),
}

/// What a catalog watcher reconciles besides its own rendition set.
pub(super) enum Role {
	/// A root broadcast, following its catalog's includes when an HTTP server serves it, and
	/// choosing the grid its renditions and includes segment on.
	Root {
		include: Option<Box<include::Producer>>,
		grid: Grid,
	},
	/// A broadcast included in a root broadcast. Its renditions take the root catalog's
	/// `sync`, so they share the root's timeline and grid whatever the include declares.
	Include {
		root: kio::Consumer<hang::catalog::Timeline>,
		grid: Grid,
	},
}

/// The join interval a root broadcast and its includes number segments on (see
/// [`Config::fallback_interval`]), shared by their catalog watchers so whichever numbers a
/// rendition first pins it for all.
#[derive(Clone)]
pub(super) struct Grid(Arc<Mutex<Interval>>);

enum Interval {
	/// Until a rendition is numbered: the root catalog's declared `sync.interval`, or the
	/// fallback, if any, while it declares none.
	Unpinned { fallback: Option<Duration> },
	/// The interval a rendition was numbered on, for good. `warned` once a catalog declared
	/// another, so a republish does not repeat the warning.
	Pinned { interval: Duration, warned: bool },
}

impl Grid {
	pub(super) fn new(fallback: Option<Duration>) -> Self {
		Self(Arc::new(Mutex::new(Interval::Unpinned {
			fallback: fallback.filter(|interval| !interval.is_zero()),
		})))
	}

	/// The interval to number segments on for a root catalog declaring `declared`.
	pub(super) fn resolve(&self, declared: Option<Duration>) -> Option<Duration> {
		match &mut *self.0.lock().unwrap() {
			Interval::Unpinned { fallback } => declared.or(*fallback),
			Interval::Pinned { interval, warned } => {
				if !*warned && declared.is_some_and(|declared| declared != *interval) {
					*warned = true;
					tracing::warn!(
						?declared,
						kept = ?interval,
						"keeping the sync interval segments were numbered on"
					);
				}
				Some(*interval)
			}
		}
	}

	/// Keep `interval` for good, since a rendition was numbered on it.
	fn numbered(&self, interval: Option<Duration>) {
		let mut state = self.0.lock().unwrap();
		if let (Interval::Unpinned { .. }, Some(interval)) = (&*state, interval) {
			*state = Interval::Pinned {
				interval,
				warned: false,
			};
		}
	}
}

/// Follows a broadcast's catalog into its rendition set, as a driver task.
pub(super) struct WatchCatalog {
	source: moq_mux::Source,
	renditions: renditions::Producer,
	role: Role,
	/// The source's catalog broadcast, the one its token names and its source holds for good, so
	/// the catalog, the media subscriptions, and the closed check all refer to it.
	broadcast: moq_net::broadcast::Consumer,
	/// The one catalog track it reads.
	format: catalog::CatalogFormat,
	/// The next retry's backoff, before jitter.
	delay: Duration,
	state: Watch,
}

enum Watch {
	/// Waiting for the catalog subscription, or the failure it started with.
	Subscribing(catalog::Subscribing<()>),
	/// Waiting out a failed subscription's backoff, unless the broadcast closes first.
	Backoff(kio::clock::Sleep),
	Reading {
		consumer: Box<catalog::Consumer<()>>,
		/// An include's latest catalog, re-synced when the root's media changes.
		latest: Option<catalog::hang::Catalog>,
	},
	/// The catalog ended having listed nothing here, as a publisher that drops its tracks before its
	/// broadcast leaves a recording: looking for the last update that listed something.
	Recalling {
		history: Box<catalog::History>,
		last: Option<catalog::hang::Catalog>,
		budget: kio::coop::Budget,
	},
}

impl WatchCatalog {
	pub(super) fn new(
		source: moq_mux::Source,
		broadcast: moq_net::broadcast::Consumer,
		renditions: renditions::Producer,
		role: Role,
		format: catalog::CatalogFormat,
		catalog: Option<InitialCatalog>,
	) -> Self {
		let _ = renditions.fanout().format.set(format);
		let state = match catalog {
			Some(InitialCatalog::Ready(consumer)) => Watch::Reading { consumer, latest: None },
			Some(InitialCatalog::Subscribing(subscribing)) => Watch::Subscribing(subscribing),
			None => Watch::Subscribing(catalog::Subscribing::new(&broadcast, format)),
		};
		Self {
			source,
			renditions,
			role,
			broadcast,
			format,
			delay: CATALOG_RETRY_MIN,
			state,
		}
	}

	/// The next catalog to sync, `Ok(None)` once the stream ends cleanly.
	fn poll_catalog(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<catalog::hang::Catalog>>> {
		let Watch::Reading { consumer, latest } = &mut self.state else {
			unreachable!("reading the catalog");
		};
		if let Poll::Ready(next) = consumer.poll_next(waiter) {
			return Poll::Ready(next.map(|next| next.map(|timed| timed.value)).map_err(|err| {
				tracing::warn!(%err, "broadcast catalog stream ended with error");
				err.into()
			}));
		}
		if let (Role::Include { root, .. }, Some(catalog)) = (&self.role, &latest)
			&& let Poll::Ready(Ok(())) = root.poll(waiter, |sync| match **sync != catalog.sync {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
			return Poll::Ready(Ok(latest.take()));
		}
		Poll::Pending
	}

	/// Reconcile the renditions with `catalog`.
	fn sync(&mut self, mut catalog: catalog::hang::Catalog) {
		let grid = match &self.role {
			Role::Root { include, grid } => {
				catalog.sync.interval = grid.resolve(catalog.sync.interval);
				if let Some(include) = include {
					include.sync(&self.source, &catalog);
				}
				grid
			}
			Role::Include { root, grid } => {
				catalog.sync = *root.read();
				grid
			}
		};
		// A catalog that numbers nothing, such as one listing no media yet, leaves a later
		// declaration free to take over.
		if self.renditions.sync(&self.source, &catalog) {
			grid.numbered(catalog.sync.interval);
		}
		if let (Role::Include { .. }, Watch::Reading { latest, .. }) = (&self.role, &mut self.state) {
			*latest = Some(catalog);
		}
	}

	/// Record the catalog's end in the renditions.
	fn finish(&self, result: crate::Result<()>) {
		let failed = result.is_err();
		self.renditions.finish(result);
		// The root catalog lists the includes: once it fails, stop following and advertising
		// them too. A clean end freezes the final catalog, which keeps its entries, as the own
		// renditions keep their final set.
		if failed
			&& let Role::Root {
				include: Some(include), ..
			} = &self.role
		{
			include.clear();
		}
	}
}

impl kio::Task for WatchCatalog {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			match &mut self.state {
				Watch::Subscribing(subscribing) => {
					self.state = match ready!(subscribing.poll_ok(waiter)) {
						Ok(consumer) => Watch::Reading {
							consumer: Box::new(consumer),
							latest: None,
						},
						Err(err) => {
							tracing::warn!(%err, "failed to subscribe to broadcast catalog, retrying");
							let wait = self.delay.mul_f64(0.5 + kio::clock::rng().random::<f64>() / 2.0);
							self.delay = (self.delay * 2).min(CATALOG_RETRY_MAX);
							Watch::Backoff(kio::clock::sleep(wait))
						}
					};
				}
				Watch::Backoff(sleep) => {
					if self.broadcast.poll_closed(waiter).is_ready() {
						self.renditions.close();
						return Poll::Ready(());
					}
					ready!(waiter.poll_future(std::pin::Pin::new(sleep)));
					self.state = Watch::Subscribing(catalog::Subscribing::new(&self.broadcast, self.format));
				}
				Watch::Reading { .. } => match ready!(self.poll_catalog(waiter)) {
					Ok(Some(catalog)) => self.sync(catalog),
					Ok(None) if self.renditions.recall() => {
						self.state = Watch::Recalling {
							history: Box::new(catalog::History::new(&self.broadcast, self.format, None..None)),
							last: None,
							budget: kio::coop::Budget::new(32),
						};
					}
					Ok(None) => {
						self.finish(Ok(()));
						return Poll::Ready(());
					}
					Err(err) => {
						self.finish(Err(err));
						return Poll::Ready(());
					}
				},
				Watch::Recalling { history, last, budget } => {
					ready!(budget.poll_yield(waiter));
					match ready!(history.poll_next(waiter)) {
						Ok(Some(update)) => {
							let catalog = update.value;
							// One naming includes this broadcast serves lists what they do.
							let includes =
								matches!(self.role, Role::Root { include: Some(_), .. }) && !catalog.include.is_empty();
							if includes || !catalog.video.renditions.is_empty() || !catalog.audio.renditions.is_empty()
							{
								*last = Some(catalog);
							}
							continue;
						}
						Ok(None) => {}
						Err(err) => tracing::debug!(%err, "an ended catalog's history can't be read"),
					}
					if let Some(catalog) = last.take() {
						self.sync(catalog);
					}
					self.finish(Ok(()));
					return Poll::Ready(());
				}
			}
		}
	}
}
