//! `moq fetch`: write one group of a track to stdout, the MoQ counterpart of the
//! relay's HTTP `/fetch/<broadcast>/<track>?group=N`.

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
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub json: Option<bool>,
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
	let client = net.client(moq)?.with_subscriber(origin.clone()).with_reconnect(false);

	let connection = client.connect(url);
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

/// Keep setup and all reads under the caller's one absolute deadline.
async fn fetch_from(
	request: Request<'_>,
	setup: impl std::future::Future<Output = anyhow::Result<(moq_net::origin::Producer, Option<moq_tokio::Connection>)>>,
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

		let direct = match connection
			.as_ref()
			.and_then(|conn| conn.live()?.consume_broadcast(path).ok())
		{
			Some(broadcast) => {
				let binding = moq_mux::Source::new(consumer.clone(), broadcast).bind(None)?;
				fetch_group(&binding, &args.track, args.group).await.ok()
			}
			None => None,
		};

		let (mut group, _feed) = match direct {
			Some(found) => found,
			None => {
				// Wait for a covering route: the publisher's announcement may still be in flight.
				let broadcast = following
					.available()
					.await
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
			match args.json.unwrap_or_default() {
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
			let (_, args) = parse(&[], "demo", args);
			let mut out = Vec::new();
			let result = fetch_from(
				Request {
					args: &args,
					path: "demo",
					deadline: Instant::now().saturating_add(timeout),
				},
				std::future::ready(Ok((self.origin.clone(), None))),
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
		crate::Net::default()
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
