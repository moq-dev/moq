use std::{future::Future, pin::Pin, task::Poll};

use moq_mux::catalog::CatalogFormat;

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

	/// A source on the next identity whose catalog answers in `format`, or `None` once stopped.
	/// An identity whose catalog fails, as a relay's route refusing a path without a publisher
	/// does, is skipped for the one that takes the path over next. Cancel-safe, like
	/// [`next`](Self::next).
	pub async fn source(&mut self, format: CatalogFormat) -> Option<moq_mux::Source> {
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
				catalog = source.catalog::<()>(format) => {
					self.probing = None;
					match catalog {
						Ok(_) => return Some(source),
						// A relay's route refusing a path without a publisher, or a catalog that is
						// not in `format`: either way, only another identity can serve it.
						Err(err) => tracing::warn!(%err, path = %self.path, ?format, "catalog not served, waiting for the next identity"),
					}
				}
			}
		}
	}
}

/// A source on the first identity to serve `path` whose catalog answers in `format`, or `None`
/// once `stop` resolves; see [`Follower::source`].
pub async fn serving(
	origin: &moq_net::origin::Consumer,
	path: moq_net::Path,
	format: CatalogFormat,
	stop: impl Future<Output = ()>,
) -> anyhow::Result<Option<moq_mux::Source>> {
	Ok(Follower::new(origin, path, stop)?.source(format).await)
}

/// Warn once if `path` is not announced when `connection` first establishes, then wait forever:
/// run it beside whatever waits for the path, which otherwise shows nothing after `connected`.
pub async fn diagnose(
	origin: moq_net::origin::Consumer,
	path: moq_net::Path,
	connection: moq_tokio::Connecting,
) -> anyhow::Result<()> {
	if let Some(nearby) = missing(&origin, &path, connection).await {
		tracing::warn!("{}", describe(&path, "waiting", &nearby));
	}
	std::future::pending().await
}

/// [`unannounced`] once `connection` establishes: an origin with no session yet has nothing to
/// sync, so it would report every path missing. `None` if the dial fails, which its driver reports.
async fn missing<T, E>(
	origin: &moq_net::origin::Consumer,
	path: &moq_net::Path,
	connection: impl IntoFuture<Output = Result<T, E>>,
) -> Option<Vec<String>> {
	connection.await.ok()?;
	unannounced(origin, path).await
}

/// How many announced names a diagnostic suggests.
const NEARBY: usize = 3;

/// Wait for every session on `origin` to deliver its initial announcements, returning `None` once
/// a route covers `path`, or the closest names that are announced when none does.
pub async fn unannounced(origin: &moq_net::origin::Consumer, path: &moq_net::Path) -> Option<Vec<String>> {
	// A hidden route covering a hidden path still counts, though it is never suggested.
	let mut announced = origin.clone().with_hidden(path.is_hidden()).announced();
	let mut nearby: Vec<(usize, String)> = Vec::new();
	kio::wait(|waiter| {
		while let Poll::Ready(event) = announced.poll_next(waiter) {
			match event {
				Some(moq_net::announce::Event::Present(route)) => {
					if path.has_prefix(&route.prefix) {
						return Poll::Ready(None);
					}
					let name = route.prefix.as_str();
					if route.prefix.is_hidden() || name.contains(char::is_control) {
						continue;
					}
					if let Some(distance) = distance(path.as_str(), name) {
						nearby.push((distance, name.to_owned()));
						nearby.sort();
						nearby.truncate(NEARBY);
					}
				}
				Some(moq_net::announce::Event::Absent(route)) => {
					nearby.retain(|(_, name)| name != route.prefix.as_str());
				}
				Some(_) => {}
				None => return Poll::Ready(Some(())),
			}
		}
		announced.poll_synced(waiter).map(Some)
	})
	.await?;
	Some(nearby.into_iter().map(|(_, name)| name).collect())
}

/// "`cam` is not announced; waiting (nearby: `cam.hang`)". It may still exist, since an on-demand
/// broadcast is never announced.
pub fn describe(path: &moq_net::Path, next: &str, nearby: &[String]) -> String {
	let mut text = format!("`{}` is not announced; {next}", crate::display_name(path.as_str()));
	if !nearby.is_empty() {
		let names: Vec<_> = nearby.iter().map(|name| format!("`{name}`")).collect();
		text.push_str(&format!(" (nearby: {})", names.join(", ")));
	}
	text
}

/// How far the announced `name` is from the `wanted` one, or `None` when they are unrelated.
/// Zero when one is the other missing its directory, extension, or trailing segments.
fn distance(wanted: &str, name: &str) -> Option<usize> {
	let extends = |long: &str, short: &str| {
		short.is_empty()
			|| long
				.strip_prefix(short)
				.is_some_and(|rest| rest.starts_with(['.', '/']))
			|| long.strip_suffix(short).is_some_and(|rest| rest.ends_with('/'))
	};
	if extends(name, wanted) || (!name.is_empty() && extends(wanted, name)) {
		return Some(0);
	}
	// A few typos, and fewer in a short name, where any other name is only a few edits away.
	let limit = (wanted.chars().count() / 3).min(3);
	if wanted.len().abs_diff(name.len()) > limit * char::MAX_LEN_UTF8 {
		return None;
	}
	// Levenshtein distance, one row at a time.
	let name: Vec<char> = name.chars().collect();
	let mut row: Vec<usize> = (0..=name.len()).collect();
	for (i, wanted) in wanted.chars().enumerate() {
		let mut diagonal = std::mem::replace(&mut row[0], i + 1);
		for (j, name) in name.iter().enumerate() {
			let substituted = diagonal + usize::from(wanted != *name);
			diagonal = row[j + 1];
			row[j + 1] = substituted.min(diagonal + 1).min(row[j] + 1);
		}
	}
	Some(row[name.len()]).filter(|distance| *distance <= limit)
}

#[cfg(test)]
pub(crate) mod test;
