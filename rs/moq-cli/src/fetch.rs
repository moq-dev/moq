//! `moq fetch`: write one group of a track to stdout, the MoQ counterpart of the
//! relay's HTTP `/fetch/<broadcast>/<track>?group=N`.

use std::task::Poll;
use std::time::Duration;

use anyhow::Context;
use base64::Engine;
use kio::clock::Instant;
use kio::clock::timeout_at;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::args::MoqSide;

/// How long discovery, lookup, and every frame read may take in total, matching
/// the relay's HTTP `/fetch`.
const TIMEOUT: Duration = Duration::from_secs(30);

/// How long to look for names to suggest, so a slow listing never holds up the diagnostic itself.
const SUGGEST_TIMEOUT: Duration = Duration::from_secs(3);

/// Read one group of a track and write it to stdout.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Args {
	/// The track name, taken literally: a `/` in it is part of the name.
	pub track: String,

	/// The start of the group to read, in the track's timescale; the newest group when omitted.
	#[usage(long)]
	pub group: Option<u64>,

	/// Print one JSON object per frame instead of the concatenated payloads.
	#[usage(long)]
	pub json: bool,

	/// Wait up to 30 seconds for the broadcast to be announced instead of failing at once.
	#[usage(long)]
	pub wait: bool,
}

/// One frame of `--json` output.
#[derive(serde::Serialize)]
struct Frame {
	group: u64,
	frame: u64,
	size: u64,
	/// Padded standard base64.
	payload: String,
}

/// Fetch the group `args` names from the broadcast `--broadcast` names and write it to stdout.
pub async fn run(moq: MoqSide, args: Args, net: crate::Net) -> anyhow::Result<()> {
	let mut stdout = tokio::io::stdout();
	fetch(&moq, &args, &net, Instant::now().saturating_add(TIMEOUT), &mut stdout).await
}

/// Fetch one group of `track`: the one that starts at `start`, or the newest when `None`,
/// with the live subscription that delivers it, when one does. Keep that while reading: the
/// group carries no demand of its own (see [`moq_net::track::Subscriber::newest_group`]).
async fn fetch_group(
	binding: &moq_mux::Binding,
	name: &str,
	start: Option<u64>,
) -> moq_mux::Result<(moq_net::group::Consumer, Option<moq_net::track::Subscriber>)> {
	// Through the binding, which follows a cold claim onto its job.
	if let Some(start) = start {
		let track = name.to_string();
		let (_, group) = binding
			.open(move |broadcast| Ok(broadcast.track(&track)?.fetch_group(start, None).into_inner()))
			.await?;
		return Ok((group, None));
	}
	let (_, mut subscriber) = binding.subscribe(name, None).await?;
	let group = subscriber
		.newest_group()
		.await?
		.ok_or(moq_net::Error::Stream(moq_net::StreamError::NotFound))?;
	Ok((group, Some(subscriber)))
}

async fn fetch(
	moq: &MoqSide,
	args: &Args,
	net: &crate::Net,
	deadline: Instant,
	out: &mut (impl AsyncWrite + Unpin),
) -> anyhow::Result<()> {
	let url = moq
		.target
		.url
		.clone()
		.context("`fetch` dials a relay: pass --connect <url>")?;
	let broadcast = moq.broadcast.clone().unwrap_or_default();

	// Scoped to the broadcast, so a relay announces it by name even when a hidden
	// segment such as `.stats` would keep it out of an unscoped listing, while
	// direct single-session `consume_broadcast` serves peers that send no
	// announcements or refuse `SUBSCRIBE_NAMESPACE`.
	let scope =
		moq_net::Prefix::try_from(broadcast.as_str()).with_context(|| format!("invalid broadcast `{broadcast}`"))?;
	let origin = moq_tokio::origin::spawn()
		.scope("", &moq_net::Prefixes::from(scope))
		.with_context(|| format!("failed to scope to `{broadcast}`"))?;

	// Subscribe-only: this session reads and never publishes.
	let client = net.client(moq)?.with_reconnect(false);
	let connection = client.clone().with_subscriber(origin.clone()).connect(url.clone());

	// The session above hears only about `broadcast`, so names to suggest take another, which
	// lists only what the relay lets this token see.
	let suggest = async {
		let path = moq_net::Path::new(&broadcast).ok()?;
		let origin = moq_tokio::origin::spawn();
		let connection = client.clone().with_subscriber(origin.clone()).connect(url).await.ok()?;
		let nearby = crate::follow::unannounced(&origin.consume(), &path).await;
		let _ = connection.close().await;
		nearby
	};
	let result = fetch_from(
		Request {
			args,
			path: &broadcast,
			deadline,
		},
		async {
			let connection = connection.clone().await.context("failed to connect")?;
			anyhow::Ok((origin, Some(connection)))
		},
		suggest,
		out,
	)
	.await;
	// Keep an independent handle outside the timed operation: cancellation of a read must
	// still send the session close before the runtime can stop. A deadline that hit during
	// setup stops a dial that established nothing.
	let closed = connection.close().await;
	client.close().await;
	result?;
	closed.context("failed to close fetch connection")
}

/// The operation's selection and one absolute deadline, including setup.
struct Request<'a> {
	args: &'a Args,
	path: &'a str,
	deadline: Instant,
}

/// Keep setup and all reads under the caller's one absolute deadline. `suggest` lists the
/// announced names near the path, and runs only once the path turns out not to be.
async fn fetch_from(
	request: Request<'_>,
	setup: impl std::future::Future<Output = anyhow::Result<(moq_net::origin::Producer, Option<moq_tokio::Connection>)>>,
	suggest: impl std::future::Future<Output = Option<Vec<String>>>,
	out: &mut (impl AsyncWrite + Unpin),
) -> anyhow::Result<()> {
	let Request { args, path, deadline } = request;
	let result = timeout_at(deadline, async {
		// Held until the last frame is read; the caller closes the connection afterward.
		let (origin, connection) = setup.await?;
		let consumer = origin.consume();
		// Subscribe to route updates before trying direct consumption so an announcement
		// arriving in parallel is never missed if the peer does not yet serve `path`.
		let mut following = consumer.follow(path, None)?;

		let direct = match connection.as_ref().and_then(|conn| conn.consume_broadcast(path).ok()) {
			Some(broadcast) => {
				let binding = moq_mux::Source::new(consumer.clone(), broadcast).bind(None)?;
				fetch_group(&binding, &args.track, args.group).await.ok()
			}
			None => None,
		};

		let (mut group, _feed) = match direct {
			Some(found) => found,
			None => {
				// The peer's initial announcements decide whether a route covers the path.
				let announced = kio::wait(|waiter| match following.poll_available(waiter) {
					Poll::Ready(available) => Poll::Ready(Some(available)),
					Poll::Pending => following.poll_synced(waiter).map(|()| None),
				})
				.await;
				let available = match announced {
					Some(available) => available,
					None => {
						let path = moq_net::Path::new(path)?;
						let nearby = async {
							// A hidden name is only ever asked for exactly.
							match path.is_hidden() {
								true => Vec::new(),
								false => match kio::clock::timeout(SUGGEST_TIMEOUT, suggest).await {
									Ok(nearby) => nearby.unwrap_or_default(),
									Err(_) => Vec::new(),
								},
							}
						};
						if !args.wait {
							let next = "pass --wait to wait for it";
							anyhow::bail!(crate::follow::describe(&path, next, &nearby.await));
						}
						let warn = async {
							tracing::warn!("{}", crate::follow::describe(&path, "waiting", &nearby.await));
							std::future::pending().await
						};
						tokio::select! {
							available = following.available() => available,
							() = warn => unreachable!("waits forever"),
						}
					}
				};
				let broadcast = available
					.with_context(|| format!("broadcast `{}` not found", crate::display_name(path)))?
					.context("went offline before serving")?;
				let binding = moq_mux::Source::new(consumer, broadcast).bind(None)?;
				fetch_group(&binding, &args.track, args.group)
					.await
					.with_context(|| match args.group {
						Some(start) => format!("group {start} of `{}` not found", args.track),
						None => format!("no group of `{}` found", args.track),
					})?
			}
		};

		let start = group.start;
		let mut index = 0;
		while let Some(frame) = group
			.read_frame()
			.await
			.with_context(|| format!("failed to read group {start} of `{}`", args.track))?
		{
			match args.json {
				true => {
					let mut line = serde_json::to_vec(&Frame {
						group: start,
						frame: index,
						size: frame.payload.len() as u64,
						payload: base64::engine::general_purpose::STANDARD.encode(&frame.payload),
					})?;
					line.push(b'\n');
					out.write_all(&line).await?;
				}
				false => out.write_all(&frame.payload).await?,
			}
			index += 1;
		}
		out.flush().await?;
		anyhow::Ok(())
	})
	.await;

	result.unwrap_or_else(|_| anyhow::bail!("fetch timed out"))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::args::{Command, Invocation};

	/// A millisecond track: the frames written here carry timestamps. It sets no publisher max
	/// age, so a fetch still reaches its superseded groups.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None)
	}

	/// The frames of each finished group on the `data` track.
	fn frames(sequence: u64) -> [Vec<u8>; 2] {
		[
			format!("g{sequence}f0").into_bytes(),
			format!("g{sequence}f1").into_bytes(),
		]
	}

	/// An in-memory origin with the same finished, empty, and live tracks.
	struct Fixture {
		origin: moq_net::origin::Producer,
		_keep: (
			moq_net::origin::Route,
			Vec<moq_net::track::Producer>,
			moq_net::group::Producer,
		),
	}

	impl Fixture {
		async fn new() -> Self {
			let origin = moq_tokio::origin::spawn();
			let broadcast = origin
				.route("demo", moq_net::origin::RouteOptions::default())
				.expect("broadcast");

			let data = broadcast.broadcast().create_track("data", timed()).expect("data track");
			for sequence in 0..3 {
				let at = moq_net::Timestamp::from_millis(sequence).expect("timestamp");
				let mut frames = frames(sequence).into_iter();
				let mut group = data
					.append_group(moq_net::frame::Frame::new(
						at,
						frames.next().expect("a group has frames"),
					))
					.expect("group");
				for frame in frames {
					group.write_frame(moq_net::frame::Frame::new(at, frame)).expect("frame");
				}
				group.finish().expect("close");
			}
			let empty = broadcast
				.broadcast()
				.create_track("empty", timed())
				.expect("empty track");
			let live = broadcast.broadcast().create_track("live", timed()).expect("live track");
			let open = live
				.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::ZERO, b"first".as_ref()))
				.expect("open group");

			Self {
				origin,
				_keep: (broadcast, vec![data, empty, live], open),
			}
		}

		async fn fetch(&self, args: &[&str], timeout: Duration) -> (anyhow::Result<()>, Vec<u8>) {
			self.fetch_path("demo", args, timeout).await
		}

		async fn fetch_path(&self, path: &str, args: &[&str], timeout: Duration) -> (anyhow::Result<()>, Vec<u8>) {
			let (_, args) = parse(&[], path, args);
			let mut out = Vec::new();
			let result = fetch_from(
				Request {
					args: &args,
					path,
					deadline: Instant::now().saturating_add(timeout),
				},
				std::future::ready(Ok((self.origin.clone(), None))),
				std::future::ready(Some(vec!["demo".to_string()])),
				&mut out,
			)
			.await;
			(result, out)
		}
	}

	/// A running relay with a publisher attached, and the flags that reach it.
	struct NetworkFixture {
		/// `--connect`, the TLS pin for the relay's generated certificate, and moq-lite-07,
		/// since a moq-lite-05/06 copy refuses a group asked by key.
		connect: [String; 6],
		/// The relay's HTTP listener, for comparing against `/fetch`.
		http: std::net::SocketAddr,
		/// Kept so the published broadcast, its tracks, and the open group stay live.
		_publisher: (moq_tokio::Connection, Fixture),
		/// Kept so the relay's hidden broadcast and its track stay live.
		_hidden: (moq_net::origin::Route, moq_net::track::Producer),
	}

	impl NetworkFixture {
		/// Publish [`Fixture`]'s `demo` through a relay that also holds `.hidden`.
		async fn new() -> Self {
			moq_tokio::crypto::install_default();
			let fixture = moq_relay::test_relay().await.expect("test relay");
			// A dot-prefixed broadcast on the relay itself, like its `.stats`, which
			// announce listings hide unless asked for by name.
			let hidden = fixture
				.relay
				.cluster()
				.origin
				.route(".hidden", moq_net::origin::RouteOptions::default())
				.expect("hidden broadcast");
			let secret = hidden.broadcast().create_track("data", timed()).expect("hidden track");
			let group = secret
				.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::ZERO, b"secret".as_ref()))
				.expect("group");
			group.finish().expect("close");

			let ready = fixture.relay.ready();
			tokio::spawn(fixture.relay.run());
			ready.wait().await.expect("relay ready");

			let connect = [
				"--connect".to_string(),
				fixture.url.to_string(),
				"--connect-tls-fingerprint".to_string(),
				fixture.fingerprint.clone(),
				"--connect-version".to_string(),
				"moq-lite-07".to_string(),
			];

			let publisher = Fixture::new().await;

			let (moq, _) = parse(&connect, "demo", &[]);
			let connection = net()
				.client(&moq)
				.expect("client")
				.with_publisher(publisher.origin.consume())
				.with_reconnect(false)
				.connect(fixture.url.clone())
				.await
				.expect("publisher connects");

			Self {
				connect,
				http: fixture.http,
				_publisher: (connection, publisher),
				_hidden: (hidden, secret),
			}
		}

		/// Run `moq <connect> --broadcast <broadcast> fetch <args>` with `timeout`,
		/// returning the outcome and what it wrote.
		async fn fetch(&self, broadcast: &str, args: &[&str], timeout: Duration) -> (anyhow::Result<()>, Vec<u8>) {
			let (moq, args) = parse(&self.connect, broadcast, args);
			let mut out = Vec::new();
			let result = super::fetch(&moq, &args, &net(), Instant::now().saturating_add(timeout), &mut out).await;
			(result, out)
		}

		/// The relay's HTTP `/fetch` status and body for the same group.
		async fn curl(&self, query: &str) -> (u16, Vec<u8>) {
			let response = reqwest::get(format!("http://{}/fetch/demo/data{query}", self.http))
				.await
				.expect("HTTP fetch");
			let status = response.status().as_u16();
			(status, response.bytes().await.expect("HTTP body").to_vec())
		}
	}

	/// Parse a fetch invocation the way `main` does.
	fn parse(connect: &[String], broadcast: &str, args: &[&str]) -> (MoqSide, Args) {
		let argv = ["moq"]
			.into_iter()
			.chain(connect.iter().map(String::as_str))
			.chain(["--broadcast", broadcast, "fetch"])
			.chain(args.iter().copied())
			.chain(args.is_empty().then_some("data"));
		let mut cli = Invocation::try_parse_from(argv).expect("parse");
		cli.dial_only("fetch", &["--broadcast"]).expect("only the dial");
		match cli.stages.remove(0) {
			Command::Fetch(args) => (cli.moq, args),
			_ => unreachable!("parsed a fetch"),
		}
	}

	fn net() -> crate::Net {
		crate::Net {
			quic: Default::default(),
		}
	}

	const ENV: &[&str] = &["MOQ_CONNECT"];

	/// A known sequence prints its frames back to back, the same bytes as `/fetch`.
	#[tokio::test(start_paused = true)]
	async fn a_sequence_prints_its_exact_bytes() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let fixture = Fixture::new().await;

		let (result, out) = fixture.fetch(&["data", "--group", "1"], TIMEOUT).await;
		result.expect("fetch");
		assert_eq!(out, frames(1).concat());
	}

	/// No `--group` reads the newest group, as `/fetch` does by default.
	#[tokio::test(start_paused = true)]
	async fn the_default_is_the_newest_group() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let fixture = Fixture::new().await;

		let (result, out) = fixture.fetch(&["data"], TIMEOUT).await;
		result.expect("fetch");
		assert_eq!(out, frames(2).concat());
	}

	/// A hidden broadcast such as `.stats` is fetched by name from a real relay, as
	/// `/fetch` serves it: the relay's announce scoping is what hides it.
	#[tokio::test]
	async fn a_hidden_broadcast_is_fetched_by_name() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let fixture = NetworkFixture::new().await;

		let (result, out) = fixture.fetch(".hidden", &["data"], Duration::from_secs(5)).await;
		result.expect("fetch");
		assert_eq!(out, b"secret");
	}

	/// A name nothing announces fails at once, naming the live one it was close to but never a
	/// hidden one, and a mistyped hidden name suggests nothing.
	#[tokio::test]
	async fn an_unannounced_broadcast_fails_with_nearby_names() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let fixture = NetworkFixture::new().await;
		for (broadcast, expected) in [
			(
				"dema",
				"`dema` is not announced; pass --wait to wait for it (nearby: `demo`)",
			),
			("hidden", "`hidden` is not announced; pass --wait to wait for it"),
			(".hidde", "`.hidde` is not announced; pass --wait to wait for it"),
		] {
			// The 30 second deadline would report a timeout instead.
			let (result, out) = fixture.fetch(broadcast, &["data"], TIMEOUT).await;
			assert_eq!(result.expect_err("nothing serves it").to_string(), expected);
			assert!(out.is_empty());
		}
	}

	/// Suggestions stop at what the session may see: the relay keeps the rest to itself.
	#[tokio::test]
	async fn suggestions_stay_within_the_grant() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		moq_tokio::crypto::install_default();
		let mut config = moq_relay::test_config();
		config.auth.public = vec!["room".parse().unwrap()];
		let fixture = moq_relay::TestRelay::start(config).await.expect("test relay");
		let relay = fixture.relay;
		let connect = [
			"--connect".to_string(),
			fixture.url.to_string(),
			"--connect-tls-fingerprint".to_string(),
			fixture.fingerprint,
		];
		let _routes = ["room/cam1", "roon/cam"].map(|path| {
			let route = relay
				.cluster()
				.origin
				.route(path, moq_net::origin::RouteOptions::default())
				.unwrap();
			route.announce().unwrap();
			route
		});
		let ready = relay.ready();
		tokio::spawn(relay.run());
		ready.wait().await.expect("relay ready");

		let (moq, args) = parse(&connect, "room/cam", &["data"]);
		let deadline = Instant::now().saturating_add(TIMEOUT);
		let err = super::fetch(&moq, &args, &net(), deadline, &mut Vec::new())
			.await
			.expect_err("nothing serves it");
		assert_eq!(
			err.to_string(),
			"`room/cam` is not announced; pass --wait to wait for it (nearby: `room/cam1`)"
		);
	}

	/// A broadcast a peer serves on demand, announcing nothing, is still fetched by name.
	#[tokio::test]
	async fn an_on_demand_broadcast_is_fetched() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		moq_tokio::crypto::install_default();
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("data", timed()).unwrap();
		let group = track
			.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::ZERO, b"quiet".as_ref()))
			.unwrap();
		group.finish().unwrap();
		let path = moq_net::Path::from_static("quiet");
		let quiet = moq_net::origin::Unlisted::new(path.clone(), &broadcast);
		let origin = moq_tokio::origin::spawn();
		let served = origin
			.consume()
			.with_unlisted(move |request| match *request.path() == path {
				true => request.serve_unlisted(quiet.clone()),
				false => request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound)),
			});

		let cli = Invocation::try_parse_from(["moq", "--listen-tcp-bind", "127.0.0.1:0", "import", "ts"]).unwrap();
		let mut listener = cli.moq.server_config().init_streams().unwrap().listen().await.unwrap();
		let connect = [
			"--connect".to_string(),
			format!("tcp://{}/", listener.tcp_local_addr().unwrap()),
		];
		tokio::spawn(async move {
			let mut sessions = Vec::new();
			while let Ok(request) = listener.accept().await {
				sessions.push(request.with_publisher(served.clone()).ok().await);
			}
		});

		for (broadcast, expected) in [
			("quiet", Ok(b"quiet".to_vec())),
			(
				"quite",
				Err("`quite` is not announced; pass --wait to wait for it".to_string()),
			),
		] {
			let (moq, args) = parse(&connect, broadcast, &["data"]);
			let mut out = Vec::new();
			let deadline = Instant::now().saturating_add(TIMEOUT);
			let result = super::fetch(&moq, &args, &net(), deadline, &mut out).await;
			assert_eq!(result.map(|()| out).map_err(|err| err.to_string()), expected);
		}
	}

	/// `--wait` waits out the gap before the publisher starts, up to the deadline.
	#[tokio::test(start_paused = true)]
	async fn wait_waits_for_the_announcement() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let fixture = Fixture::new().await;
		let started = Instant::now();
		let (result, _) = fixture.fetch_path("late", &["data"], TIMEOUT).await;
		let err = result.expect_err("nothing announces it").to_string();
		assert_eq!(
			err,
			"`late` is not announced; pass --wait to wait for it (nearby: `demo`)"
		);
		assert_eq!(Instant::now(), started, "failed without waiting");

		let (result, _) = fixture.fetch_path("late", &["data", "--wait"], TIMEOUT).await;
		assert_eq!(result.expect_err("nothing announces it").to_string(), "fetch timed out");
		assert_eq!(Instant::now() - started, TIMEOUT);

		let publish = async {
			kio::clock::sleep(TIMEOUT / 2).await;
			let late = fixture
				.origin
				.route("late", moq_net::origin::RouteOptions::default())
				.unwrap();
			let track = late.broadcast().create_track("data", timed()).unwrap();
			let group = track
				.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::ZERO, b"late".as_ref()))
				.unwrap();
			group.finish().unwrap();
			late.announce().unwrap();
			(late, track)
		};
		let (_late, (result, out)) = tokio::join!(publish, fixture.fetch_path("late", &["data", "--wait"], TIMEOUT));
		result.expect("fetch");
		assert_eq!(out, b"late");
	}

	/// A missing sequence fails the lookup itself, before any output, as `/fetch`
	/// answers 404 rather than starting a body.
	#[tokio::test(start_paused = true)]
	async fn a_missing_sequence_fails() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let fixture = Fixture::new().await;

		let (result, out) = fixture.fetch(&["data", "--group", "99"], TIMEOUT).await;
		let err = result.expect_err("group 99 does not exist");
		assert_eq!(err.to_string(), "group 99 of `data` not found", "{err:#}");
		assert!(out.is_empty());
	}

	/// A track with no group never resolves "newest", so the deadline ends it.
	#[tokio::test(start_paused = true)]
	async fn a_lookup_times_out() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let fixture = Fixture::new().await;

		let (result, out) = fixture.fetch(&["empty"], TIMEOUT).await;
		let err = result.expect_err("no group ever arrives");
		assert!(err.to_string().contains("timed out"), "{err:#}");
		assert!(out.is_empty());
	}

	/// A group that never finishes is cut off by the same deadline, after the frames
	/// that did arrive.
	#[tokio::test(start_paused = true)]
	async fn a_frame_read_times_out() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let fixture = Fixture::new().await;

		let (result, out) = fixture.fetch(&["live", "--group", "0"], TIMEOUT).await;
		let err = result.expect_err("the group never finishes");
		assert!(err.to_string().contains("timed out"), "{err:#}");
		assert_eq!(out, b"first");
	}

	/// Discovery and reads share the deadline; setup cannot grant a fresh budget.
	#[tokio::test(start_paused = true)]
	async fn setup_and_reads_share_one_deadline() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let fixture = Fixture::new().await;
		let (_, args) = parse(&[], "demo", &["live", "--group", "0"]);
		let started = Instant::now();
		let mut out = Vec::new();
		let result = fetch_from(
			Request {
				args: &args,
				path: "demo",
				deadline: started.saturating_add(TIMEOUT),
			},
			async {
				// Advance simulated discovery time before handing back the ready origin.
				tokio::time::advance(TIMEOUT / 2).await;
				Ok((fixture.origin.clone(), None))
			},
			std::future::ready(None),
			&mut out,
		)
		.await;
		assert_eq!(result.unwrap_err().to_string(), "fetch timed out");
		assert_eq!(out, b"first");
		assert_eq!(Instant::now() - started, TIMEOUT);
	}

	/// A setup that never establishes is bounded by that same deadline.
	#[tokio::test(start_paused = true)]
	async fn setup_is_bounded() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let (_, args) = parse(&[], "demo", &["data"]);
		let started = Instant::now();
		let result = fetch_from(
			Request {
				args: &args,
				path: "demo",
				deadline: started.saturating_add(TIMEOUT),
			},
			std::future::pending(),
			std::future::ready(None),
			&mut Vec::new(),
		)
		.await;
		assert_eq!(result.unwrap_err().to_string(), "fetch timed out");
		assert_eq!(Instant::now() - started, TIMEOUT);
	}

	/// The real HTTP endpoint agrees with the deterministic operation tests.
	#[tokio::test]
	async fn real_relay_matches_http_fetch() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		kio::clock::host_time(); // real HTTP sockets
		for (query, expected) in [("?group=1", (200, frames(1).concat())), ("", (200, frames(2).concat()))] {
			let fixture = NetworkFixture::new().await;
			assert_eq!(fixture.curl(query).await, expected);
		}
		// A group past the live edge of a track fed over lite-07 is waited for, not refused.
		let fixture = NetworkFixture::new().await;
		let waiting = kio::clock::timeout(Duration::from_secs(1), fixture.curl("?group=99")).await;
		assert!(waiting.is_err(), "group 99 may still be produced: {waiting:?}");
	}

	/// Each `--json` line is the whole record and decodes to the frame's bytes.
	#[tokio::test(start_paused = true)]
	async fn json_lines_decode_to_the_frames() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let fixture = Fixture::new().await;

		let (result, out) = fixture.fetch(&["data", "--group", "1", "--json"], TIMEOUT).await;
		result.expect("fetch");

		let lines: Vec<serde_json::Value> = out
			.split(|&byte| byte == b'\n')
			.filter(|line| !line.is_empty())
			.map(|line| serde_json::from_slice(line).expect("a JSON line"))
			.collect();
		assert_eq!(lines.len(), 2);
		for (index, (line, frame)) in lines.iter().zip(frames(1)).enumerate() {
			let payload = base64::engine::general_purpose::STANDARD
				.decode(line["payload"].as_str().expect("payload"))
				.expect("base64");
			assert_eq!(
				*line,
				serde_json::json!({
					"group": 1,
					"frame": index,
					"size": frame.len(),
					"payload": line["payload"],
				})
			);
			assert_eq!(payload, frame);
		}
	}

	/// A listener or cluster flag is refused rather than silently never served.
	#[test]
	fn only_the_dial_is_accepted() {
		if !test_env::Env::without(ENV).isolate() {
			return;
		}
		let cli = Invocation::try_parse_from([
			"moq",
			"--connect",
			"http://relay",
			"--listen-tcp-bind",
			"127.0.0.1:0",
			"fetch",
			"data",
		])
		.expect("parse");
		let err = cli.dial_only("fetch", &["--broadcast"]).unwrap_err().to_string();
		assert!(err.contains("--listen-tcp-bind"), "{err}");
	}
}
