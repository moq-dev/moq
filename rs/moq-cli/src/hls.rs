//! HLS endpoints: pull a remote playlist into MoQ (import), or serve MoQ broadcasts
//! over HTTP (export), fetching media groups on demand.

use moq_mux::catalog::Stream as _;
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use axum::http::Method;
use futures_util::FutureExt;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::moq::{ImportTarget, notify_ready};

mod record;

/// Where `export hls` serves when neither `--hls-listen` nor `--output` is given.
const LISTEN: SocketAddr = SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 8089);

/// HLS import (pull a remote playlist) args.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct ImportArgs {
	/// Playlist URL (http/https) or local file path.
	#[usage(value_hint = usage_rs::ValueHint::AnyPath, extensions("m3u8", "m3u"))]
	pub playlist: String,

	/// Publish each fMP4 fragment whole as CMAF instead of splitting it into one frame per
	/// sample. Keeps the source's exact sample timing, but every player has to parse ISO BMFF.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub cmaf: Option<bool>,
}

impl ImportArgs {
	/// The playlist's path when it is a local file.
	pub(crate) fn local_playlist(&self) -> Option<&std::path::Path> {
		(!is_remote(&self.playlist)).then(|| self.playlist.as_ref())
	}
}

fn is_remote(playlist: &str) -> bool {
	playlist.starts_with("http://") || playlist.starts_with("https://")
}

/// HLS export (serve over HTTP, record to a directory) args.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct ExportArgs {
	/// HTTP listener for the HLS endpoints. Defaults to `[::]:8089` unless `--output` records
	/// without serving.
	#[usage(long = "hls-listen", value_name = "ADDR")]
	pub listen: Option<SocketAddr>,

	/// The released `--listen`, refused by name: the MoQ side's `--listen` is another listener.
	#[usage(name = "hls-legacy-listen", long = "listen", hide = true)]
	legacy_listen: Option<String>,

	/// Record the broadcast's playlists and segments into this directory, which must be empty
	/// or absent. Fails if the recording ends abruptly or misses a segment.
	#[usage(long, value_name = "DIR", value_hint = usage_rs::ValueHint::DirPath)]
	pub output: Option<PathBuf>,

	/// TLS certificates, keys, self-signed generation, and optional mTLS roots.
	#[usage(flatten)]
	pub tls: Tls,

	/// Minimum media listed in each rendition's playlist window, at most 256 segments.
	/// A track whose `--max-age` can't serve that much lists less, since a segment is
	/// fetched from the publisher's cache when it is first requested.
	#[usage(long, default = "16s")]
	pub window: moq_tokio::cli::Duration,

	/// Serve live playlists as Low-Latency HLS instead of classic HLS. Fetches recent segments to
	/// index their parts, and needs any CDN in front to key playlists by the full query.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub low_latency: Option<bool>,

	/// Browser CORS policy for the HLS listener.
	#[usage(flatten)]
	pub cors: crate::web::Cors,
}

/// TLS for the HLS HTTP listener, independent of the MoQ listener's environment.
#[derive(usage_rs::Args, Clone, Default)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Tls {
	/// Load the HLS listener's PEM certificate.
	#[usage(long = "hls-tls-cert", env = "MOQ_HLS_TLS_CERT", value_hint = usage_rs::ValueHint::FilePath)]
	pub cert: Vec<PathBuf>,
	/// Load the HLS listener's PEM private key.
	#[usage(long = "hls-tls-key", env = "MOQ_HLS_TLS_KEY", value_hint = usage_rs::ValueHint::FilePath)]
	pub key: Vec<PathBuf>,
	/// Generate the HLS listener's self-signed certificate for these hostnames.
	#[usage(long = "hls-tls-generate", env = "MOQ_HLS_TLS_GENERATE", delimiter = ',')]
	pub generate: Vec<String>,
	/// Trust these PEM roots for optional HLS client certificates.
	#[usage(long = "hls-tls-root", env = "MOQ_HLS_TLS_ROOT", delimiter = ',', value_hint = usage_rs::ValueHint::FilePath)]
	pub root: Vec<PathBuf>,

	// Every released spelling of each listener TLS setting. `MOQ_LISTEN_TLS_*` stay
	// out: they configure the MoQ listener now.
	#[usage(
		name = "hls-legacy-cert",
		long = "tls-cert",
		aliases("server-tls-cert", "listen-tls-cert"),
		env = "MOQ_SERVER_TLS_CERT",
		hide = true
	)]
	legacy_cert: Vec<PathBuf>,

	#[usage(
		name = "hls-legacy-key",
		long = "tls-key",
		aliases("server-tls-key", "listen-tls-key"),
		env = "MOQ_SERVER_TLS_KEY",
		hide = true
	)]
	legacy_key: Vec<PathBuf>,

	#[usage(
		name = "hls-legacy-generate",
		long = "tls-generate",
		aliases("server-tls-generate", "listen-tls-generate"),
		env = "MOQ_SERVER_TLS_GENERATE",
		delimiter = ',',
		hide = true
	)]
	legacy_generate: Vec<String>,

	#[usage(
		name = "hls-legacy-root",
		long = "server-tls-root",
		alias = "listen-tls-root",
		env = "MOQ_SERVER_TLS_ROOT",
		delimiter = ',',
		hide = true
	)]
	legacy_root: Vec<PathBuf>,
}

impl ExportArgs {
	/// The released spellings in use, each paired with what replaced it.
	pub(super) fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = self.tls.deprecated();
		if self.legacy_listen.is_some() {
			found.flag("--listen", None, "--hls-listen");
		}
		found
	}
}

impl Tls {
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = moq_tokio::cli::Deprecated::default();
		if !self.legacy_cert.is_empty() {
			found.flag(
				"--listen-tls-cert, --tls-cert, --server-tls-cert",
				Some("MOQ_SERVER_TLS_CERT"),
				"--hls-tls-cert / MOQ_HLS_TLS_CERT",
			);
		}
		if !self.legacy_key.is_empty() {
			found.flag(
				"--listen-tls-key, --tls-key, --server-tls-key",
				Some("MOQ_SERVER_TLS_KEY"),
				"--hls-tls-key / MOQ_HLS_TLS_KEY",
			);
		}
		if !self.legacy_generate.is_empty() {
			found.flag(
				"--listen-tls-generate, --tls-generate, --server-tls-generate",
				Some("MOQ_SERVER_TLS_GENERATE"),
				"--hls-tls-generate / MOQ_HLS_TLS_GENERATE",
			);
		}
		if !self.legacy_root.is_empty() {
			found.flag(
				"--listen-tls-root, --server-tls-root",
				Some("MOQ_SERVER_TLS_ROOT"),
				"--hls-tls-root / MOQ_HLS_TLS_ROOT",
			);
		}
		found
	}

	fn into_config(self) -> anyhow::Result<moq_tokio::tls::cli::Listen> {
		let deprecated = self.deprecated();
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		let mut config = moq_tokio::tls::cli::Listen::default();
		config.cert = self.cert;
		config.key = self.key;
		config.generate = self.generate;
		config.root = self.root;
		Ok(config)
	}
}

/// Pull a remote HLS/LL-HLS playlist (URL or file path) into the Origin under `target.name`,
/// announced under `identity`. Once the playlist ends, serve the finished broadcast for the linger.
pub async fn import(target: ImportTarget, args: ImportArgs, identity: moq_net::Identity) -> anyhow::Result<()> {
	let ImportTarget { origin, name, ingest } = target;
	// A budget of its own, so this import's newest groups never crowd out another publisher's.
	let origin = match ingest.live_edges {
		Some(limit) => origin.with_live_edges(Some(limit)),
		None => origin,
	};
	// Held through the linger, so the finished broadcast stays announced while it serves the tail.
	let route = origin
		.route(
			&name,
			moq_net::origin::RouteOptions::hidden().with_identity(identity, 0),
		)
		.context("failed to create broadcast")?;

	let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), ingest.catalog())?;
	// Announced once the catalog first goes out, which waits for every rendition's init: a
	// relay queries a broadcast's tracks the moment it is announced, and keeps the refusals of a
	// publisher that cannot serve its declared tracks yet.
	let mut listed = catalog.consume()?;

	let mut config = moq_hls::import::Config::new(playlist_url(&args.playlist)?);
	config.cmaf = args.cmaf.unwrap_or_default();
	let mut importer = moq_hls::import::Import::new(route.broadcast().clone(), catalog, config)?;

	tracing::info!(%name, "importing HLS");

	let ran = crate::moq::until_stopped(&ingest.stop, async {
		importer.init().await?;
		notify_ready();
		run_announced(&mut importer, &mut listed, &route).await
	})
	.await;
	// A failure returns, dropping the import's tracks unfinished. A stop ends the content where
	// the import got to, finishing its tracks like the playlist's end.
	ran.transpose()?;

	// The playlist ended: serve the finished broadcast for the linger, so a subscriber that
	// arrives after the end still gets the tail. A stop skips it.
	let finished = importer.finish()?;
	// The other tracks finished, so they still linger; the failed ones fail the import after.
	let failed = finished.failed().to_vec();
	let linger = ingest.linger;
	tracing::info!(?linger, "playlist ended; serving the finished broadcast");
	let tail = moq_mux::Linger::new([route.broadcast().clone()], finished, linger);
	crate::moq::until_stopped(&ingest.stop, tail.wait()).await;
	anyhow::ensure!(failed.is_empty(), "tracks failed: {}", failed.join(", "));
	Ok(())
}

/// Run the import to the playlist's end, announcing the broadcast as its catalog first goes out.
///
/// Fails when the playlist ends without the catalog ever naming a track.
async fn run_announced(
	importer: &mut moq_hls::import::Import,
	listed: &mut moq_mux::catalog::Consumer,
	route: &moq_net::origin::Route,
) -> anyhow::Result<()> {
	let run = importer.run();
	tokio::pin!(run);
	let mut ended = false;
	let catalog = tokio::select! {
		catalog = listed.next() => catalog?,
		res = &mut run => {
			res?;
			ended = true;
			// A finite playlist can publish its catalog and end in the same poll, so take what it
			// published rather than reading the end as empty.
			listed.next().now_or_never().transpose()?.flatten()
		}
	};
	anyhow::ensure!(catalog.is_some(), "the playlist ended before it declared a track");
	route.announce().context("failed to announce broadcast")?;
	if !ended {
		run.await?;
	}
	Ok(())
}

fn playlist_url(playlist: &str) -> anyhow::Result<Url> {
	if is_remote(playlist) {
		return Url::parse(playlist).context("invalid HLS playlist URL");
	}

	let path = PathBuf::from(playlist);
	let absolute = if path.is_absolute() {
		path
	} else {
		std::env::current_dir()?.join(path)
	};
	Url::from_file_path(&absolute).map_err(|_| anyhow::anyhow!("invalid HLS playlist path: {}", absolute.display()))
}

/// Serve HLS over HTTP for exactly the broadcast `name` at `/<name>/master.m3u8`.
/// Requests cannot reach any other broadcast, even one beneath `name`. The catalog may
/// reference or include any broadcast the Origin reaches, which plays under `name`.
///
/// Only one catalog is read: the format `catalog` names, else the one `name`'s suffix picks (Hang
/// by default). A recording waits for the broadcast to be served, unless `stop` is cancelled first.
pub async fn export(
	origin: moq_net::origin::Consumer,
	args: ExportArgs,
	name: String,
	catalog: Option<moq_mux::catalog::CatalogFormat>,
	stop: CancellationToken,
) -> anyhow::Result<()> {
	let path = moq_net::Path::new(&name).with_context(|| format!("invalid broadcast name `{name}`"))?;
	let mut config = moq_hls::export::Config::default();
	config.window = args.window.into();
	config.catalog_format = catalog;
	// Serving and recording share one server, which follows the publisher identities: a recording
	// ends at what its identity listed once another takes the broadcast over.
	let server = server(&origin, &path, config, args.low_latency.unwrap_or_default())?;

	let tls = args.tls.into_config()?;
	let listen = match (args.listen, &args.output) {
		(None, Some(_)) => None,
		(listen, _) => Some(listen.unwrap_or(LISTEN)),
	};
	let serving = match listen {
		Some(listen) => Some(serve(server.clone(), listen, tls, &args.cors)?),
		None => {
			anyhow::ensure!(
				!tls.configured(),
				"the HLS listener's TLS flags only apply with `export hls --hls-listen`"
			);
			anyhow::ensure!(
				args.cors.origin.is_empty(),
				"`--cors-origin` only applies to `export hls --hls-listen`"
			);
			anyhow::ensure!(
				!args.low_latency.unwrap_or_default(),
				"`--low-latency` only applies to `export hls --hls-listen`"
			);
			None
		}
	};
	let recording = args.output.map(record::Recording::create).transpose()?;
	notify_ready();

	let recording = async {
		let Some(recording) = recording else {
			return Ok(());
		};
		// Wait for a covering route rather than asking on the spot: a recording started beside
		// its publisher, or over a session that discovers only watched paths, sees no route yet.
		let format = catalog
			.or_else(|| moq_mux::catalog::CatalogFormat::detect(&name))
			.unwrap_or_default();
		if crate::follow::serving(&origin, path, format, stop.cancelled_owned())
			.await?
			.is_none()
		{
			return Ok(());
		}
		let broadcaster = server
			.broadcaster(&name)
			.await
			.with_context(|| format!("broadcast `{name}` went offline before recording"))?;
		tracing::info!(%name, "recording HLS");
		recording.run(&broadcaster).await
	};
	match serving {
		Some(serving) => tokio::try_join!(serving, recording).map(|_| ()),
		None => recording.await,
	}
}

/// A server answering for exactly `name`, whose catalog may draw on anything `origin` reaches.
fn server(
	origin: &moq_net::origin::Consumer,
	name: &moq_net::Path,
	export: moq_hls::export::Config,
	low_latency: bool,
) -> anyhow::Result<moq_hls::Server> {
	let served = origin
		.scope_exact("", std::slice::from_ref(name))
		.with_context(|| format!("failed to scope origin to broadcast `{name}`"))?;
	let mut config = moq_hls::server::Config::from(export);
	config.references = Some(origin.clone());
	config.low_latency = low_latency;
	let (server, driver) = moq_hls::Server::new(served, config);
	tokio::spawn(driver.run());
	Ok(server)
}

/// Bind the HLS listener, returning the server to run.
fn serve(
	server: moq_hls::Server,
	listen: SocketAddr,
	tls: moq_tokio::tls::cli::Listen,
	cors: &crate::web::Cors,
) -> anyhow::Result<impl Future<Output = anyhow::Result<()>> + use<>> {
	let app = cors.layer(server.router(), &[Method::GET])?;
	let tls = if tls.cert.is_empty() && tls.key.is_empty() && tls.generate.is_empty() {
		None
	} else {
		let alpn = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
		Some(
			moq_tokio::tls::Listen::try_from(tls)
				.and_then(|tls| tls.server_config(alpn))
				.context("check --hls-tls-cert, --hls-tls-key, --hls-tls-generate and --hls-tls-root")?,
		)
	};
	let listener = moq_tokio::bind::tcp(listen).with_context(|| format!("failed to bind HLS listener at {listen}"))?;
	tracing::info!(%listen, "serving HLS");
	Ok(crate::web::serve(listener, app, tls))
}

#[cfg(test)]
mod served_test;

#[cfg(test)]
pub(crate) mod test {
	use super::*;

	/// Write bbb's init and fragments to `media.mp4` in `dir`, and a `media.m3u8` listing the first
	/// `segments` of them, ended with `EXT-X-ENDLIST` or not. The media file is the same whatever
	/// `segments`, so rewriting the playlist models a live window that ends.
	pub(crate) fn write_playlist(dir: &std::path::Path, segments: usize, end_list: bool) {
		let data = include_bytes!("../../moq-mux/src/container/fmp4/test_data/bbb.mp4");
		let mut moofs = Vec::new();
		let mut position = 0usize;
		while position + 8 <= data.len() {
			let size = u32::from_be_bytes(data[position..position + 4].try_into().unwrap()) as usize;
			if size < 8 || position + size > data.len() {
				break;
			}
			if &data[position + 4..position + 8] == b"moof" {
				moofs.push(position);
			}
			position += size;
		}
		let init = moofs[0];
		let mut playlist = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n".to_string();
		if segments > 0 {
			playlist += &format!("#EXT-X-MAP:URI=\"media.mp4\",BYTERANGE=\"{init}@0\"\n");
		}
		for window in moofs.windows(2).take(segments) {
			playlist += &format!(
				"#EXTINF:1,\n#EXT-X-BYTERANGE:{}@{}\nmedia.mp4\n",
				window[1] - window[0],
				window[0]
			);
		}
		if end_list {
			playlist += "#EXT-X-ENDLIST\n";
		}

		std::fs::write(dir.join("media.mp4"), &data[..]).unwrap();
		std::fs::write(dir.join("media.m3u8"), playlist).unwrap();
	}

	/// An importer initialized on a live playlist of `segments`, which then ends without adding
	/// any, the catalog it lists, and its broadcast. Import refuses a playlist that had already
	/// ended when it joined, so a finite run joins live first.
	async fn joined_then_ended(
		segments: usize,
	) -> anyhow::Result<(
		tempfile::TempDir,
		moq_hls::import::Import,
		moq_mux::catalog::Consumer,
		moq_net::origin::Route,
	)> {
		let dir = tempfile::tempdir()?;
		write_playlist(dir.path(), segments, false);
		let playlist = Url::from_file_path(dir.path().join("media.m3u8")).unwrap();

		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		tokio::spawn(moq_net::clock::run(driver));
		let producer = origin.route("hls", moq_net::origin::RouteOptions::hidden())?;
		let catalog =
			moq_mux::catalog::Producer::new(&mut producer.broadcast().clone(), moq_mux::catalog::Config::default())?;
		let listed = catalog.consume()?;
		let mut importer = moq_hls::import::Import::new(
			producer.broadcast().clone(),
			catalog,
			moq_hls::import::Config::new(playlist),
		)?;
		importer.init().await?;

		write_playlist(dir.path(), segments, true);
		Ok((dir, importer, listed, producer))
	}

	/// A finite playlist can publish its catalog and end in one poll, which the race between
	/// the run and the catalog sees either way round; both must announce. `select!` picks its
	/// first branch at random, so this repeats.
	#[tokio::test(start_paused = true)]
	async fn an_ended_playlist_announces_its_catalog() {
		for _ in 0..32 {
			let (_dir, mut importer, mut listed, producer) = joined_then_ended(1).await.unwrap();
			run_announced(&mut importer, &mut listed, &producer).await.unwrap();
			assert!(producer.is_announced(), "the finished playlist was not announced");
		}
	}

	/// What `run_announced` relies on when the run wins: a run that ended has already published
	/// the catalog it declared, so the listing is ready without waiting.
	#[tokio::test(start_paused = true)]
	async fn a_finished_run_has_published_its_catalog() {
		let (_dir, mut importer, mut listed, _producer) = joined_then_ended(1).await.unwrap();
		importer.run().await.unwrap();
		let catalog = listed.next().now_or_never().expect("published before the run ended");
		assert!(catalog.unwrap().is_some());
	}

	/// A playlist that ends having declared nothing still fails, and announces nothing.
	#[tokio::test(start_paused = true)]
	async fn an_empty_playlist_fails_unannounced() {
		let (_dir, mut importer, mut listed, producer) = joined_then_ended(0).await.unwrap();
		let result = run_announced(&mut importer, &mut listed, &producer).await;
		assert!(!producer.is_announced(), "an empty playlist was announced");
		let err = result.expect_err("an empty playlist imports nothing");
		assert!(format!("{err:#}").contains("before it declared a track"), "{err:#}");
	}

	/// A recording started before its broadcast is announced waits for it instead of failing.
	#[tokio::test(start_paused = true)]
	async fn a_recording_waits_for_its_broadcast() {
		let dir = tempfile::tempdir().unwrap();
		let args = ExportArgs {
			listen: None,
			output: Some(dir.path().join("recording")),
			legacy_listen: None,
			tls: Tls::default(),
			window: std::time::Duration::from_secs(16).into(),
			low_latency: Some(false),
			cors: Default::default(),
		};
		let origin = moq_tokio::origin::spawn();
		let exporting = export(
			origin.consume(),
			args,
			"live".to_string(),
			None,
			CancellationToken::new(),
		);
		let result = kio::clock::timeout(std::time::Duration::from_secs(1), exporting).await;
		assert!(result.is_err(), "the recording gave up: {result:?}");
	}

	/// `--catalog-format msf` records an un-suffixed broadcast that publishes only an MSF catalog,
	/// segmented on its `maxGroupDuration`.
	#[tokio::test(start_paused = true)]
	async fn a_recording_reads_the_configured_catalog() {
		let origin = moq_tokio::origin::spawn();
		let route = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
		let broadcast = route.broadcast();
		let mut track = moq_msf::Track::new("video0", moq_msf::Packaging::Legacy);
		track.role = Some(moq_msf::Role::Video);
		track.codec = Some("vp8".into());
		track.width = Some(320);
		track.height = Some(240);
		track.max_group_duration = Some(std::time::Duration::from_secs(2));
		let json = moq_msf::Catalog::new(vec![track]).to_json().unwrap();
		let catalog = broadcast
			.create_track(moq_msf::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap();
		catalog
			.append_group(moq_net::frame::Frame::new(
				moq_net::Timestamp::ZERO,
				bytes::Bytes::from(json),
			))
			.unwrap()
			.finish()
			.unwrap();
		let info = moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(hang::container::MAX_AGE);
		let video = broadcast.create_track("video0", info).unwrap();
		for n in 0..3 {
			let timestamp = moq_net::Timestamp::from_secs(n * 2).unwrap();
			let mut buf = bytes::BytesMut::new();
			hang::container::Frame {
				timestamp,
				payload: bytes::Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]),
			}
			.encode(&mut buf)
			.unwrap();
			video
				.append_group(moq_net::frame::Frame::new(timestamp, buf.freeze()))
				.unwrap()
				.finish()
				.unwrap();
		}
		route.announce().unwrap();

		let dir = tempfile::tempdir().unwrap();
		let args = ExportArgs {
			listen: None,
			output: Some(dir.path().join("recording")),
			legacy_listen: None,
			tls: Tls::default(),
			window: std::time::Duration::from_secs(16).into(),
			low_latency: Some(false),
			cors: Default::default(),
		};
		let format = Some(moq_mux::catalog::CatalogFormat::Msf);
		let exporting = tokio::spawn(export(
			origin.consume(),
			args,
			"live".into(),
			format,
			CancellationToken::new(),
		));
		let playlist = dir.path().join("recording/video/video0/media.m3u8");
		// The recording writes from blocking threads, which wake nothing here. Spinning keeps paused
		// time from advancing, so an export that ends early fails here rather than hanging.
		while !std::fs::read_to_string(&playlist).is_ok_and(|text| text.contains("\n0.m4s\n")) {
			assert!(
				!exporting.is_finished(),
				"the export ended before recording the MSF rendition"
			);
			tokio::task::yield_now().await;
		}
		exporting.abort();
	}

	/// A stop mid-pull finishes the live import's tracks and catalog and returns without
	/// waiting through the linger.
	#[tokio::test(start_paused = true)]
	async fn a_stop_finishes_a_live_import_without_lingering() {
		let dir = tempfile::tempdir().unwrap();
		write_playlist(dir.path(), 2, false);
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let mut announced = consumer.announced();
		let mut ingest = moq_mux::Ingest::default();
		ingest.linger = std::time::Duration::MAX;
		let stop = ingest.stop.clone();
		let target = ImportTarget {
			origin,
			name: "hls".to_string(),
			ingest,
		};
		let args = ImportArgs {
			playlist: dir.path().join("media.m3u8").to_str().unwrap().to_string(),
			cmaf: Some(false),
		};
		let importing = tokio::spawn(import(target, args, moq_net::Identity::random()));

		announced.next().await.expect("announced");
		let broadcast = consumer.request("hls", None).await.unwrap();
		let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&broadcast).await.unwrap();
		let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
		let name = catalog.video.renditions.keys().next().expect("a video rendition");
		let mut media = broadcast.track(name).unwrap().subscribe(None).await.unwrap();
		let mut listing = broadcast.track("catalog.json").unwrap().subscribe(None).await.unwrap();

		stop.stop();
		kio::clock::timeout(std::time::Duration::from_secs(60), importing)
			.await
			.expect("the stop waited through the linger")
			.unwrap()
			.unwrap();
		for track in [&mut media, &mut listing] {
			while track.recv_group().await.expect("finished cleanly").is_some() {}
		}
	}

	/// An import publishes under the ingest's `live_edges` in place of the caller's budget, which
	/// `None` keeps.
	#[tokio::test(start_paused = true)]
	async fn an_import_applies_its_live_edge_limit() {
		for limit in [moq_mux::Ingest::default().live_edges, None] {
			let dir = tempfile::tempdir().unwrap();
			write_playlist(dir.path(), 2, false);
			let origin = moq_tokio::origin::spawn().with_live_edges(Some(0));
			let consumer = origin.consume();
			let mut ingest = moq_mux::Ingest::default();
			ingest.live_edges = limit;
			let target = ImportTarget {
				origin,
				name: "hls".to_string(),
				ingest,
			};
			let args = ImportArgs {
				playlist: dir.path().join("media.m3u8").to_str().unwrap().to_string(),
				cmaf: Some(false),
			};
			let importing = tokio::spawn(import(target, args, moq_net::Identity::random()));
			let kept = crate::moq::test::cached(&consumer, "hls", std::time::Duration::from_secs(10)).await;
			assert_eq!(kept, limit.is_some());
			importing.abort();
		}
	}

	/// The next group a subscriber reads after the import stopped: the error it ended with.
	async fn ended_with(track: &mut moq_net::track::Subscriber) -> moq_net::Error {
		loop {
			match track.recv_group().await {
				Ok(Some(_)) => continue,
				Ok(None) => panic!("the track finished cleanly"),
				Err(err) => return err,
			}
		}
	}

	/// An announced import that fails, here on a timestamp reset, drops its tracks and catalog
	/// unfinished, so subscribers see an error rather than a clean end.
	#[tokio::test(start_paused = true)]
	async fn a_failed_import_drops_its_tracks() {
		use moq_mux::container::{Frame, fmp4::Muxer};

		let dir = tempfile::tempdir().unwrap();
		let muxer = Muxer::audio(&hang::catalog::AudioConfig::new(
			hang::catalog::AudioCodec::Opus,
			48_000,
			2,
		))
		.unwrap();
		std::fs::write(dir.path().join("init.mp4"), muxer.init().unwrap().unwrap()).unwrap();
		for (index, micros) in [5_000_000, 0].into_iter().enumerate() {
			let frame = Frame::new(
				moq_net::Timestamp::from_micros(micros).unwrap(),
				bytes::Bytes::from_static(&[0x78, 0x00, 0x00, 0x00]),
			)
			.with_keyframe(true)
			.with_duration(Some(moq_net::Timestamp::from_micros(20_000).unwrap()));
			let fragment = muxer.fragment(index as u32, &[frame], None).unwrap();
			std::fs::write(dir.path().join(format!("{index}.m4s")), fragment).unwrap();
		}
		let live = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n0.m4s\n";
		let playlist = dir.path().join("media.m3u8");
		std::fs::write(&playlist, live).unwrap();

		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let mut announced = consumer.announced();
		let target = ImportTarget {
			origin,
			name: "hls".to_string(),
			ingest: moq_mux::Ingest::default(),
		};
		let args = ImportArgs {
			playlist: playlist.to_str().unwrap().to_string(),
			cmaf: Some(false),
		};
		let importing = tokio::spawn(import(target, args, moq_net::Identity::random()));

		announced.next().await.expect("announced");
		let broadcast = consumer.request("hls", None).await.unwrap();
		let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&broadcast).await.unwrap();
		let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
		let name = catalog.audio.renditions.keys().next().expect("an audio rendition");
		let mut media = broadcast.track(name).unwrap().subscribe(None).await.unwrap();
		let mut listing = broadcast.track("catalog.json").unwrap().subscribe(None).await.unwrap();

		// The source restarts at zero under the same init segment.
		std::fs::write(&playlist, format!("{live}#EXT-X-DISCONTINUITY\n#EXTINF:1,\n1.m4s\n")).unwrap();
		let err = importing.await.unwrap().expect_err("a reset fails the import");
		assert!(format!("{err:#}").contains("failed to decode"), "{err:#}");

		for track in [&mut media, &mut listing] {
			let ended = ended_with(track).await;
			assert!(matches!(ended, moq_net::Error::Dropped), "{ended:?}");
		}
	}
}
