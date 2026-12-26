//! The credentials peer dials present, and their rotation.

use std::path::PathBuf;

use anyhow::Context;

#[cfg(doc)]
use super::Config;
use super::{
	Cluster,
	dial::{DialTarget, PeerTarget},
};

/// The shared cluster token, which every dial that presents it follows live.
pub(super) type ClusterTokens = tokio::sync::watch::Receiver<Option<String>>;

/// The shared cluster credential, read from [`Config::token`] at startup and
/// again whenever the file changes, so a rotated or renewed token reaches every
/// live peer session without a restart.
#[derive(Clone, Default)]
pub(super) struct ClusterToken(pub(super) Option<PathBuf>);

impl ClusterToken {
	/// The current token, or `None` when unset or the file is empty.
	pub(super) fn read(&self) -> anyhow::Result<Option<String>> {
		let Some(path) = &self.0 else { return Ok(None) };
		let token = std::fs::read_to_string(path)
			.with_context(|| format!("failed to read cluster token {}", path.display()))?;
		let token = token.trim();
		Ok((!token.is_empty()).then(|| token.to_string()))
	}
}

/// The credential one peer dial presents, following its sources live: the peer's
/// own token, else the shared cluster token. A LAN dial presents neither; it
/// authenticates with its mDNS credential in the request path.
#[derive(Clone)]
pub(super) struct Credential {
	pub(super) peer: PeerTarget,
	/// `None` for a LAN dial, which never presents [`Config::token`].
	pub(super) cluster: Option<ClusterTokens>,
}

impl Credential {
	/// What a dial of `peer` presents: its own token, else `cluster`.
	pub(super) fn new(peer: PeerTarget, cluster: &ClusterTokens) -> Self {
		let lan = peer.borrow().lan;
		Self {
			peer,
			cluster: (!lan).then(|| cluster.clone()),
		}
	}

	/// How to dial the peer now. A change since the last [`Self::current`] still wakes
	/// [`Self::changed`].
	pub(super) fn target(&self) -> DialTarget {
		self.peer.borrow().clone()
	}

	/// The tokens to present now, marking every source seen.
	pub(super) fn current(&mut self) -> Vec<moq_net::auth::Token> {
		let own = self.peer.borrow_and_update().token.clone();
		let shared = self
			.cluster
			.as_mut()
			.and_then(|cluster| cluster.borrow_and_update().clone());
		// Both sources hold only non-empty tokens, which always parse.
		own.or(shared)
			.and_then(|token| token.parse().ok())
			.into_iter()
			.collect()
	}

	/// Resolve once the peer is to be dialed as `dialed` was not, its token aside.
	pub(super) async fn moved(&mut self, dialed: &DialTarget) {
		if self.peer.wait_for(|next| !next.same_dial(dialed)).await.is_err() {
			std::future::pending::<()>().await;
		}
	}

	/// Resolve once a source changes, though its token may not have. A source whose sender is gone
	/// never changes again.
	pub(super) async fn changed(&mut self) {
		async fn changed<T>(source: &mut tokio::sync::watch::Receiver<T>) {
			if source.changed().await.is_err() {
				std::future::pending::<()>().await;
			}
		}
		match &mut self.cluster {
			Some(cluster) => tokio::select! {
				() = changed(&mut self.peer) => {}
				() = changed(cluster) => {}
			},
			None => changed(&mut self.peer).await,
		}
	}
}

impl Cluster {
	/// Publish the cluster token to `rotated` whenever its file changes, until the
	/// relay drains. An unreadable or empty file keeps the last token, so a rotation
	/// caught mid-write never strands a peer, and the next change reads it again.
	pub(super) async fn run_token_rotation(
		token: ClusterToken,
		mut files: moq_tokio::watch::Files,
		rotated: tokio::sync::watch::Sender<Option<String>>,
		mut shutdown: crate::shutdown::Observer,
	) {
		loop {
			tokio::select! {
				biased;
				() = shutdown.started() => return,
				() = files.changed() => {}
			}
			Self::reload_token(&token, &rotated);
		}
	}

	/// Publish the cluster token file's current token to `rotated`, if it changed.
	///
	/// Only a token replaces a token. A rewrite that truncates before it writes
	/// (`echo $JWT > token`) reads empty in between, which no read can tell apart from
	/// a file left empty on purpose, and taking it as a removal would replace every
	/// peer session with one presenting nothing, then again once the write lands.
	pub(super) fn reload_token(token: &ClusterToken, rotated: &tokio::sync::watch::Sender<Option<String>>) {
		match token.read() {
			Ok(Some(current)) => {
				rotated.send_if_modified(|token| {
					let changed = token.as_deref() != Some(current.as_str());
					*token = Some(current);
					changed
				});
			}
			Ok(None) => tracing::debug!("the cluster token file is empty; keeping the current token"),
			Err(err) => tracing::warn!(err = format!("{err:#}"), "keeping the current cluster token"),
		}
	}
}
