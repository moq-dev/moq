//! The peer list sources: LAN discovery and the connect API.

use std::{path::PathBuf, time::Duration};

use anyhow::Context;
use url::Url;

#[cfg(doc)]
use super::Config;
use super::{
	Cluster,
	config::{LanAdvertise, LanConfig},
	dial::{DialCommand, DialCommands, DialTarget, lan_verified, parse_api_peer_list},
	lan,
	peer::{Peer, take_cost},
};

/// How often the relay re-checks an http(s) `--cluster-api-url` endpoint. The
/// cache suppresses the actual network round-trip while the cached
/// list is still fresh (per the response's `Cache-Control`), so this is the floor
/// on responsiveness, not on origin load: a tighter `max-age` means more of these
/// ticks turn into real conditional GETs.
const CONNECT_API_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Advertise this listener on the LAN: fingerprint when the certificate was
/// generated, node URL when configured, secret when shared.
pub(super) async fn lan_discovery(
	advertise: &LanAdvertise,
	node: Option<Url>,
	secret: Option<&std::path::Path>,
	app: moq_tokio::mdns::App,
) -> anyhow::Result<moq_tokio::mdns::Discovery> {
	let mut config = moq_tokio::mdns::Config::new(app, advertise.port);
	if let Some(fingerprint) = &advertise.fingerprint {
		config = config.with_fingerprint(fingerprint.clone());
	}
	if let Some(url) = node {
		lan_verified(&url).context("invalid --cluster-node")?;
		// The advertisement is multicast in the clear. The secret authenticates the
		// record, it does not hide it, so anything in the query is handed to every
		// listener on the network.
		//
		// An allowlist rather than a `jwt` denylist: `cost` is the only query param a
		// peer needs off the advertised URL, and listing what may go out means the
		// next credential-bearing param is refused the day it is added instead of
		// leaking until someone remembers to ban it.
		let published: Vec<String> = url
			.query_pairs()
			.map(|(key, _)| key.into_owned())
			.filter(|key| key != "cost")
			.collect();
		anyhow::ensure!(
			published.is_empty(),
			"`--cluster-node` carries query parameters that `--cluster-lan` would broadcast in the clear ({}). \
			 Only `?cost=` may be advertised; pass credentials with `--cluster-token` instead.",
			published.join(", ")
		);
		// Every LAN peer skips an advertised cost that is malformed or 0, so refuse it here.
		take_cost(&mut url.clone()).context("invalid --cluster-node")?;
		config = config.with_node(url);
	}
	if let Some(secret) = secret {
		let secret = moq_tokio::secret::Secret::read(secret).context("invalid --cluster-lan-secret")?;
		config = config.with_secret(secret);
	}
	Ok(config.advertise().await?)
}

/// The http(s) URL a `--cluster-api-url` source names, or `None` for a local
/// file path, which needs no TLS client.
pub(super) fn connect_api_url(source: &str) -> anyhow::Result<Option<Url>> {
	let Ok(url) = Url::parse(source) else { return Ok(None) };
	if url.scheme() == "http" {
		anyhow::ensure!(
			moq_net::loopback::contains(&url),
			"--cluster-api-url requires HTTPS except on loopback"
		);
	}
	Ok(matches!(url.scheme(), "http" | "https").then_some(url))
}

impl Cluster {
	/// Dial every process that advertises itself on the LAN.
	///
	/// Each candidate is [`Peer::urls`](moq_tokio::mdns::Peer::urls) in order
	/// (node first) on `/.cluster/<credential>`, with the advertised fingerprint
	/// pinned. The lower discovery id dials; the other waits inbound. A LAN dial
	/// never carries `?jwt=`: [`Config::token`] is for non-LAN peers
	/// only. A node URL without verified TLS is skipped.
	pub(super) async fn run_mdns(
		commands: DialCommands,
		mut discovery: moq_tokio::mdns::Discovery,
		lan: LanConfig,
	) -> anyhow::Result<()> {
		use moq_tokio::mdns::Event;

		let mut adverts = lan::Adverts::default();
		while let Some(event) = discovery.recv().await {
			match event {
				Event::Found(peer) => {
					if !discovery.should_dial(&peer.id) {
						continue;
					}
					let target = match DialTarget::from_lan_peer(&peer, &lan) {
						Ok(target) => target,
						Err(err) => {
							tracing::warn!(%err, "invalid LAN peer advertisement; skipping");
							continue;
						}
					};
					let _ = commands.try_push(adverts.found(peer.id, target));
				}
				Event::Lost(id) => {
					if let Some(command) = adverts.lost(&id) {
						let _ = commands.try_push(command);
					}
				}
				_ => continue,
			}
		}

		// Discovery only ends if the daemon or its channel died. The relay would
		// otherwise keep serving, still reporting ready, while permanently blind to
		// LAN peers. Startup refuses to come up without mDNS, so losing it later is
		// the same failure arriving late.
		anyhow::bail!("LAN discovery stopped unexpectedly");
	}

	/// Drive `--cluster-api-url`: an http(s) URL is polled, a local path (or
	/// `file://` URL) is watched for changes. Either way the source yields a JSON
	/// array of peers that's reconciled into the shared dial map.
	pub(super) async fn run_connect_api(
		source: String,
		node: Option<String>,
		commands: DialCommands,
		http: Option<crate::http_client::CachedClient>,
	) {
		match Url::parse(&source) {
			Ok(url) if matches!(url.scheme(), "http" | "https") => {
				let http = http.expect("http(s) connect_api client built at startup");
				Self::run_connect_api_http(url, node, commands, http).await;
			}
			Ok(url) if url.scheme() == "file" => match url.to_file_path() {
				Ok(path) => Self::run_connect_api_file(path, commands).await,
				Err(()) => tracing::error!(%source, "cluster.api.url file URL is not a valid local path"),
			},
			// Anything that isn't a URL we recognize is treated as a filesystem path.
			_ => Self::run_connect_api_file(PathBuf::from(&source), commands).await,
		}
	}

	/// Poll an http(s) endpoint for the peer list on a fixed cadence
	/// ([`CONNECT_API_POLL_INTERVAL`]). Freshness and conditional revalidation are
	/// handled by the single-URL cache owned by `http`.
	/// Fails static: a failed fetch logs and keeps the current dials rather than
	/// tearing the cluster down.
	async fn run_connect_api_http(
		url: Url,
		node: Option<String>,
		commands: DialCommands,
		http: crate::http_client::CachedClient,
	) {
		let mut tick = kio::clock::interval(CONNECT_API_POLL_INTERVAL);
		// A slow fetch must not bank missed ticks into a catch-up burst; just resume
		// the cadence from the next whole interval.
		tick.set_missed_tick_behavior(kio::clock::MissedTickBehavior::Skip);
		loop {
			tick.tick().await;

			let mut req_url = url.clone();
			if let Some(node) = &node {
				req_url.query_pairs_mut().append_pair("node", node);
			}

			match Self::fetch_peer_list(&http, req_url).await {
				Ok(list) => Self::apply_peer_list(list, &commands),
				Err(err) => tracing::warn!(%err, "cluster.api.url fetch failed; keeping current peers"),
			}
		}
	}

	/// Watch a local peer-list file, reconciling whenever it changes. Backed by
	/// [`moq_tokio::watch::Files`] (OS notifications with a polling fallback).
	/// Fails static: a missing or malformed file keeps the current dials, and the
	/// next change triggers a fresh attempt.
	async fn run_connect_api_file(path: PathBuf, commands: DialCommands) {
		// Register first so a rename during the initial read queues another reload.
		// Even if registration fails, load the current list once.
		let watcher = moq_tokio::watch::Files::new(std::slice::from_ref(&path));
		Self::reload_connect_api_file(&path, &commands);

		let mut watcher = match watcher {
			Ok(watcher) => watcher,
			Err(err) => {
				tracing::error!(%err, ?path, "failed to watch cluster.api.url file; updates disabled");
				return;
			}
		};

		loop {
			watcher.changed().await;
			Self::reload_connect_api_file(&path, &commands);
		}
	}

	/// Re-read the peer-list file and reconcile. Any read/parse error keeps the
	/// current dials; the [`Files`](moq_tokio::watch::Files) only
	/// re-invokes this on a real change, so a malformed file isn't re-warned on a
	/// loop.
	fn reload_connect_api_file(path: &std::path::Path, commands: &DialCommands) {
		match std::fs::read_to_string(path) {
			Ok(body) => match serde_json::from_str::<Vec<Peer>>(&body) {
				Ok(list) => Self::apply_peer_list(list, commands),
				Err(err) => {
					tracing::warn!(%err, ?path, "cluster.api.url file is not a JSON array of peers; keeping current peers")
				}
			},
			Err(err) => tracing::warn!(%err, ?path, "failed to read cluster.api.url file; keeping current peers"),
		}
	}

	/// Fetch and parse the peer list from the cache-backed HTTP client.
	pub(super) async fn fetch_peer_list(
		http: &crate::http_client::CachedClient,
		url: Url,
	) -> anyhow::Result<Vec<Peer>> {
		let response = http.get(url).await?;
		anyhow::ensure!(
			response.status.is_success(),
			"cluster.api.url returned {}",
			response.status
		);
		serde_json::from_slice(&response.body).context("cluster.api.url response is not a JSON array of peers")
	}

	/// Queue a freshly fetched peer list for the dial map to reconcile: dial peers
	/// that are new and drop API peers that disappeared. An invalid list queues
	/// nothing, keeping the current dials.
	pub(super) fn apply_peer_list(list: Vec<Peer>, commands: &DialCommands) {
		// Dedupe on stable identity, while retaining the full dial configuration so a
		// cost or credential update replaces the existing session.
		let desired = match parse_api_peer_list(list) {
			Ok(desired) => desired,
			Err(err) => {
				tracing::warn!(%err, "invalid cluster.api.url peer list; keeping current peers");
				return;
			}
		};

		let _ = commands.try_push(DialCommand::Api(desired));
	}
}
