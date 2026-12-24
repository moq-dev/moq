use std::{future::Future, pin::Pin};

use moq_mux::catalog::{self, CatalogFormat};

/// Each identity serving one path, waiting through the gaps between them until stopped.
///
/// A path whose publisher has not started is either unannounced, which [`moq_net::origin::Following`]
/// waits out, or covered by a route that refuses it, such as a dynamic claim or a relay prefix.
/// A local route's refusal is reported once, then the next call waits for the serving route to
/// change, so a follower started before its publisher logs it and keeps waiting. Over a session,
/// the route is handed out as a broadcast whose tracks fail instead: [`source`](Self::source)
/// waits that out too.
pub struct Follower<S> {
	origin: moq_net::origin::Consumer,
	following: moq_net::origin::Following,
	path: moq_net::Path,
	/// Ends the wait, and `None` once it has. It cannot end on an error instead: once the
	/// origin closes, every call fails at once, so retrying would spin.
	stop: Option<Pin<Box<S>>>,
	/// The source whose catalog is being asked for, kept across a dropped call.
	probing: Option<moq_mux::Source>,
}

impl<S: Future<Output = ()>> Follower<S> {
	/// Follow `path` on `origin` until `stop` resolves.
	pub fn new(origin: &moq_net::origin::Consumer, path: moq_net::Path, stop: S) -> anyhow::Result<Self> {
		Ok(Self {
			origin: origin.clone(),
			following: origin.follow(&path, None)?,
			path,
			stop: Some(Box::pin(stop)),
			probing: None,
		})
	}

	/// The next identity to serve the path, or `None` once stopped. Cancel-safe: an abandoned
	/// call keeps its progress for the next one.
	pub async fn next(&mut self) -> Option<moq_net::broadcast::Consumer> {
		while let Some(stop) = &mut self.stop {
			tokio::select! {
				biased;
				() = stop.as_mut() => self.stop = None,
				change = self.following.available() => match change {
					Ok(Some(broadcast)) => return Some(broadcast),
					Ok(None) => tracing::info!(path = %self.path, "offline, waiting for it to return"),
					Err(err) => tracing::info!(%err, path = %self.path, "not served yet, waiting for a route change"),
				},
			}
		}
		None
	}

	/// A source on the next identity whose catalog answers in `format`, with that catalog, or
	/// `None` once stopped. A caller opening the catalog itself holds this one until then, so both
	/// share one subscription upstream. An identity whose catalog fails, as a relay's route
	/// refusing a path without a publisher does, is skipped for the one that takes the path over
	/// next. Cancel-safe, like [`next`](Self::next).
	pub async fn source(&mut self, format: CatalogFormat) -> Option<(moq_mux::Source, catalog::Consumer)> {
		loop {
			let source = match &self.probing {
				Some(source) => source.clone(),
				None => {
					let broadcast = self.next().await?;
					let source = moq_mux::Source::new(self.origin.clone(), broadcast);
					self.probing = Some(source.clone());
					source
				}
			};
			let stop = self.stop.as_mut()?;
			tokio::select! {
				biased;
				() = stop.as_mut() => self.stop = None,
				catalog = source.catalog(format) => {
					self.probing = None;
					match catalog {
						Ok(catalog) => return Some((source, catalog)),
						// A relay's route refusing a path without a publisher, or a catalog that is
						// not in `format`: either way, only another identity can serve it.
						Err(err) => tracing::warn!(%err, path = %self.path, ?format, "catalog not served, waiting for the next identity"),
					}
				}
			}
		}
	}
}

/// A source on the first identity to serve `path` whose catalog answers in `format`, with that
/// catalog, or `None` once `stop` resolves; see [`Follower::source`].
pub async fn serving(
	origin: &moq_net::origin::Consumer,
	path: moq_net::Path,
	format: CatalogFormat,
	stop: impl Future<Output = ()>,
) -> anyhow::Result<Option<(moq_mux::Source, catalog::Consumer)>> {
	Ok(Follower::new(origin, path, stop)?.source(format).await)
}

#[cfg(test)]
pub(crate) mod test;
