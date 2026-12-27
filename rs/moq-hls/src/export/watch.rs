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
use super::{include, limit, renditions};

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
		root: kio::Consumer<include::Root>,
		grid: Grid,
	},
}

impl Role {
	/// The sections of `catalog` this role serves and what they cost, or just the cost of an include
	/// over its share.
	fn admit(
		&self,
		path: &moq_net::Path,
		catalog: catalog::hang::Catalog,
	) -> Result<(catalog::hang::Catalog, limit::Cost), limit::Cost> {
		let Self::Include { root, .. } = self else {
			return Ok((catalog, limit::Cost::default()));
		};
		// The catalog is kept to sync again, so without what HLS never reads.
		let mut kept = catalog::hang::Catalog::default();
		kept.video = catalog.video;
		kept.audio = catalog.audio;
		let (cost, share) = (limit::Cost::new(&kept), root.read().share);
		if !cost.fits(share) {
			tracing::warn!(
				%path,
				?cost,
				?share,
				"included catalog is over its share of the broadcast's limit; leaving it out"
			);
			return Err(cost);
		}
		Ok((kept, cost))
	}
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
	/// The latest catalog timestamp, also used when a root update re-admits an include.
	at: Option<u128>,
	state: Watch,
}

enum Watch {
	/// Waiting for the catalog subscription, or the failure it started with.
	Subscribing(catalog::Subscribing<()>),
	/// Waiting out a failed subscription's backoff, unless the broadcast closes first.
	Backoff(kio::clock::Sleep),
	Reading {
		consumer: Box<catalog::Consumer<()>>,
		/// What an include last read, checked again when the root changes.
		latest: Option<Latest>,
	},
	/// The catalog ended having listed nothing here, as a publisher that drops its tracks before its
	/// broadcast leaves a recording: looking for the last update that listed something.
	Recalling {
		history: Box<catalog::History>,
		last: Option<Box<catalog::hang::Catalog>>,
		budget: kio::coop::Budget,
	},
}

/// An include's latest catalog.
enum Latest {
	Listed(Box<catalog::hang::Catalog>, limit::Cost),
	/// Over its share, so not held: read again once this fits.
	LeftOut(hang::catalog::Timeline, limit::Cost),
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
			at: None,
			state,
		}
	}

	/// The next catalog to sync, `Ok(None)` once the stream ends cleanly.
	fn poll_catalog(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<catalog::hang::Catalog>>> {
		let Watch::Reading { consumer, .. } = &mut self.state else {
			unreachable!("reading the catalog");
		};
		consumer.poll_next(waiter).map(|next| {
			next.map(|next| {
				next.map(|timed| {
					self.at = timed.at.as_nanos().ok();
					timed.value
				})
			})
			.map_err(|err| {
				tracing::warn!(%err, "broadcast catalog stream ended with error");
				err.into()
			})
		})
	}

	/// Ready with an include's latest catalog once the root changes what to do with it.
	fn poll_root(&mut self, waiter: &kio::Waiter) -> Poll<Latest> {
		let (Role::Include { root, .. }, Watch::Reading { latest, .. }) = (&self.role, &mut self.state) else {
			return Poll::Pending;
		};
		let Some(current) = latest else { return Poll::Pending };
		let changed = root.poll(waiter, |root| {
			let changed = match &*current {
				Latest::Listed(catalog, cost) => root.sync != catalog.sync || !cost.fits(root.share),
				Latest::LeftOut(sync, cost) => root.sync != *sync || cost.fits(root.share),
			};
			if changed { Poll::Ready(()) } else { Poll::Pending }
		});
		match changed {
			Poll::Ready(Ok(())) => Poll::Ready(latest.take().expect("checked above")),
			_ => Poll::Pending,
		}
	}

	/// Reconcile the renditions with `catalog`.
	fn sync(&mut self, catalog: catalog::hang::Catalog) {
		let (mut catalog, cost) = match self.role.admit(&self.broadcast.info().path, catalog) {
			Ok(admitted) => admitted,
			Err(cost) => return self.leave_out(cost),
		};
		let grid = match &self.role {
			Role::Root { include, grid } => {
				catalog.sync.interval = grid.resolve(catalog.sync.interval);
				if let Some(include) = include {
					include.sync(&self.source, &catalog);
				}
				grid
			}
			Role::Include { root, grid } => {
				catalog.sync = root.read().sync;
				grid
			}
		};
		// A catalog that numbers nothing, such as one listing no media yet, leaves a later
		// declaration free to take over.
		if self.renditions.sync_at(&self.source, &catalog, self.at) {
			grid.numbered(catalog.sync.interval);
		}
		if let (Role::Include { .. }, Watch::Reading { latest, .. }) = (&self.role, &mut self.state) {
			*latest = Some(Latest::Listed(Box::new(catalog), cost));
		}
	}

	/// Whether an include of `cost` is within its share now.
	fn fits(&self, cost: limit::Cost) -> bool {
		match &self.role {
			Role::Root { .. } => true,
			Role::Include { root, .. } => cost.fits(root.read().share),
		}
	}

	/// List nothing of an include that costs more than its share. It has settled all the same, so no
	/// master waits for it.
	fn leave_out(&mut self, cost: limit::Cost) {
		let Role::Include { root, .. } = &self.role else { return };
		let mut empty = catalog::hang::Catalog::default();
		empty.sync = root.read().sync;
		self.renditions.sync_at(&self.source, &empty, self.at);
		// Not kept for an ended broadcast to list again either.
		self.renditions.clear();
		if let Watch::Reading { latest, .. } = &mut self.state {
			*latest = Some(Latest::LeftOut(empty.sync, cost));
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
				Watch::Reading { latest, .. } => {
					let left_out = matches!(latest, Some(Latest::LeftOut(..)));
					let next = match self.poll_catalog(waiter) {
						// One left out may still fit later, when its catalog is read again.
						Poll::Ready(Ok(None)) if left_out => Poll::Pending,
						next => next,
					};
					let Poll::Ready(next) = next else {
						match ready!(self.poll_root(waiter)) {
							Latest::Listed(catalog, _) => self.sync(*catalog),
							Latest::LeftOut(_, cost) if self.fits(cost) => {
								self.state =
									Watch::Subscribing(catalog::Subscribing::new(&self.broadcast, self.format));
							}
							Latest::LeftOut(_, cost) => self.leave_out(cost),
						}
						continue;
					};
					match next {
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
					}
				}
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
								self.at = update.at.as_nanos().ok();
								*last = self
									.role
									.admit(&self.broadcast.info().path, catalog)
									.ok()
									.map(|(catalog, _)| Box::new(catalog));
							}
							continue;
						}
						Ok(None) => {}
						Err(err) => tracing::debug!(%err, "an ended catalog's history can't be read"),
					}
					if let Some(catalog) = last.take() {
						self.sync(*catalog);
					}
					self.finish(Ok(()));
					return Poll::Ready(());
				}
			}
		}
	}
}
