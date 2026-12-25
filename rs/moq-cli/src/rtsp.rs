//! RTSP import: pull an IP camera's session, reconnecting under a fresh identity per run.

use moq_mux::catalog::Stream as _;
use std::time::Duration;

use anyhow::Context;
use moq_tokio::RedactedUrl;
use url::Url;

use crate::moq::{ImportTarget, notify_ready};

/// The first reconnect delay, and the one a run that published resets to.
const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
/// The longest reconnect delay.
const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// RTSP import args.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct ImportArgs {
	/// Pull `rtsp://[user:pass@]host[:port]/path`, such as an IP camera's stream.
	#[usage(name = "rtsp-connect", long = "connect", value_name = "URL")]
	pub connect: Url,
}

/// Pull `url` into the Origin as `target.name` until a fatal error, reconnecting with backoff.
///
/// Each run is its own broadcast under a fresh identity, with a fresh catalog starting on a
/// keyframe: a new session's RTP time restarts, so it never splices onto the old one.
pub async fn connect_import(target: ImportTarget, url: Url) -> anyhow::Result<()> {
	let client = moq_rtsp::Client::new(url.clone(), Default::default())?;
	let url = RedactedUrl::new(&url);
	tracing::info!(%url, name = %target.name, "RTSP client pulling");
	notify_ready();

	let mut backoff = BACKOFF_INITIAL;
	loop {
		let mut published = false;
		let result = run(&target, &client, &mut published).await;
		// A run that published resets the backoff; one that did not keeps a broken camera from
		// being redialed in a tight loop.
		if published {
			backoff = BACKOFF_INITIAL;
		}
		match result {
			// A restarted timeline: restart the broadcast at once.
			Ok(moq_rtsp::End::Jumped) if published => continue,
			Ok(moq_rtsp::End::Jumped) => tracing::warn!(%url, "RTSP timeline jumped before publishing"),
			Ok(_) => tracing::info!(%url, "RTSP session ended"),
			Err(Failure::Session(err)) if !err.is_final() => tracing::warn!(%url, "RTSP session failed: {err}"),
			Err(Failure::Session(err)) => return Err(err.into()),
			Err(Failure::Local(err)) => return Err(err),
		}

		// A stop ends the pull cleanly rather than redialing.
		if target.ingest.stop.is_stopped() {
			return Ok(());
		}
		tracing::info!(%url, ?backoff, "RTSP reconnecting");
		if crate::moq::until_stopped(&target.ingest.stop, kio::clock::sleep(backoff))
			.await
			.is_none()
		{
			return Ok(());
		}
		backoff = (backoff * 2).min(BACKOFF_MAX);
	}
}

/// Why a run failed: its RTSP session, or something local such as an invalid broadcast name, which
/// a redial cannot fix.
enum Failure {
	Session(moq_rtsp::Error),
	Local(anyhow::Error),
}

impl std::fmt::Display for Failure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Session(err) => write!(f, "{err}"),
			Self::Local(err) => write!(f, "{err:#}"),
		}
	}
}

/// Publish one session as one broadcast, announced once its catalog names a track, setting
/// `published` then.
async fn run(target: &ImportTarget, client: &moq_rtsp::Client, published: &mut bool) -> Result<moq_rtsp::End, Failure> {
	// Each run is a new route under a fresh identity, so a redial replaces the last run.
	// A budget of its own, so this publisher's newest groups never crowd out another's.
	let limited = (target.ingest.live_edges).map(|limit| target.origin.clone().with_live_edges(Some(limit)));
	let origin = limited.as_ref().unwrap_or(&target.origin);
	let route = origin
		.route(&target.name, moq_net::origin::RouteOptions::hidden())
		.context("failed to create broadcast")
		.map_err(Failure::Local)?;
	let mut catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), target.ingest.catalog())
		.map_err(|err| Failure::Local(err.into()))?;

	// A relay asks for a broadcast's tracks the moment it is announced, so wait for the
	// first keyframe to put them in the catalog.
	let announce = async {
		let mut updates = catalog.consume()?;
		// A catalog that ends unpublished leaves nothing to announce; the pull is ending too.
		if updates.next().await?.is_none() {
			return std::future::pending().await;
		}
		route.announce().context("failed to announce broadcast")?;
		tracing::info!(name = %target.name, identity = %route.identity(), "publishing RTSP broadcast");
		*published = true;
		std::future::pending::<anyhow::Result<()>>().await
	};

	enum Selected {
		Pull(Result<(moq_rtsp::End, moq_rtsp::Finished), Failure>),
		Announce(Result<(), Failure>),
		Stop(Result<(), Failure>),
	}

	// Keep the pull's catalog clone separate so the catalog can finish while a stopped pull is
	// still pinned. Dropping that pull then finishes its tracks against the finished catalog.
	let pull_catalog = catalog.clone();
	let selected = {
		let mut pull = std::pin::pin!(client.pull_finished(route.broadcast(), &pull_catalog));
		tokio::select! {
			end = &mut pull => Selected::Pull(end.map_err(Failure::Session)),
			err = announce => Selected::Announce(err.map_err(Failure::Local)),
			() = target.ingest.stop.stopped() => {
				Selected::Stop(catalog.finish().map_err(|err| Failure::Local(err.into())))
			},
		}
	};
	drop(pull_catalog);
	// Closed at once even after a clean end: the pull redials and publishes the next run under a
	// new identity, so a run's end is not the content's, and a retained run's finished catalog
	// would tell readers to stop if the next run dropped.
	let end = match selected {
		Selected::Pull(Ok((end, _finished))) => {
			let finished = catalog.finish();
			drop(_finished);
			route.broadcast().close();
			finished.map_err(|err| Failure::Local(err.into()))?;
			end
		}
		Selected::Pull(Err(err)) | Selected::Announce(Err(err)) => {
			drop(catalog);
			route.broadcast().close();
			return Err(err);
		}
		Selected::Announce(Ok(())) => {
			drop(catalog);
			route.broadcast().close();
			return Err(Failure::Local(anyhow::anyhow!("RTSP announce completed unexpectedly")));
		}
		Selected::Stop(result) => {
			result?;
			route.broadcast().close();
			return Ok(moq_rtsp::End::Closed);
		}
	};
	Ok(end)
}

#[cfg(test)]
mod test;
