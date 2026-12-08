//! Transcriber configuration.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use moq_net::path::Relative;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Transcriber configuration for [`run`](crate::run).
///
/// `#[non_exhaustive]`: build with [`Config::new`] and set fields.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// The hosted backend.
	pub deepgram: crate::deepgram::Config,

	/// Where the source broadcast lives relative to the output broadcast, e.g. `"."` when the
	/// output is published at `<source>/transcribe.hang`. When set, the derivative catalog
	/// references every source rendition through it, so players fetch them from the source; the
	/// transcriber never proxies them. `None` lists only the transcript.
	pub source: Option<Relative>,

	/// How much source audio before a requested past time a run transcribes as context.
	pub lead_in: Duration,

	/// How many hosted sessions may be open at once, shared by every transcriber whose config holds
	/// a clone. Past the budget a session waits for one to close. The default sets no budget.
	pub sessions: Sessions,
}

impl Config {
	/// Transcribe with Deepgram, with three seconds of lead-in and no session budget.
	pub fn new(deepgram: crate::deepgram::Config) -> Self {
		Self {
			deepgram,
			source: None,
			lead_in: Duration::from_secs(3),
			sessions: Sessions::default(),
		}
	}
}

/// A budget of open hosted sessions, shared by its clones.
#[derive(Clone, Debug, Default)]
pub struct Sessions(Option<Arc<Semaphore>>);

impl Sessions {
	/// At most `sessions` hosted sessions open at once across every clone.
	pub fn new(sessions: NonZeroUsize) -> Self {
		Self(Some(Arc::new(Semaphore::new(sessions.get()))))
	}

	/// Wait for a session, held until the permit drops; `None` without a budget.
	pub(crate) async fn acquire(&self) -> Option<OwnedSemaphorePermit> {
		let semaphore = self.0.clone()?;
		Some(semaphore.acquire_owned().await.expect("the budget is never closed"))
	}
}
