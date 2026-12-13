use std::{future::Future, pin::Pin};

/// Each identity serving one path, waiting through the gaps between them until stopped.
///
/// A path whose publisher has not started is either unannounced, which [`moq_net::origin::Following`]
/// waits out, or refused by a route covering it, such as a dynamic claim or a relay prefix. That
/// refusal is reported once, then the next call waits for the serving route to change, so a
/// follower started before its publisher logs it and keeps waiting.
pub struct Follower<S> {
	following: moq_net::origin::Following,
	path: moq_net::Path,
	/// Ends the wait. It cannot end on an error instead: once the origin closes, every call fails
	/// at once, so retrying would spin.
	stop: Pin<Box<S>>,
	stopped: bool,
}

impl<S: Future<Output = ()>> Follower<S> {
	/// Follow `path` on `origin` until `stop` resolves.
	pub fn new(origin: &moq_net::origin::Consumer, path: moq_net::Path, stop: S) -> anyhow::Result<Self> {
		Ok(Self {
			following: origin.follow(&path, None)?,
			path,
			stop: Box::pin(stop),
			stopped: false,
		})
	}

	/// The next identity to serve the path, or `None` once stopped. Cancel-safe: an abandoned
	/// call keeps its progress for the next one.
	pub async fn next(&mut self) -> Option<moq_net::broadcast::Consumer> {
		while !self.stopped {
			tokio::select! {
				biased;
				() = self.stop.as_mut() => self.stopped = true,
				change = self.following.available() => match change {
					Ok(Some(broadcast)) => return Some(broadcast),
					Ok(None) => tracing::info!(path = %self.path, "offline, waiting for it to return"),
					Err(err) => tracing::info!(%err, path = %self.path, "not served yet, waiting for a route change"),
				},
			}
		}
		None
	}
}

#[cfg(test)]
mod test;
