//! What `moq` does when the relay's publish grant leaves out a broadcast it was told to
//! publish: an explicit publish fails naming it, and optional feedback only warns.

use std::io::{Seek, Write};
use std::process::Stdio;
use std::time::Duration;

use moq_mux::container::ts;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStderr, Command};

const TIMEOUT: Duration = Duration::from_secs(20);
/// About 2.9 seconds of HEVC and Opus at a constant 400 kb/s.
const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts")
	.split_at(188 * 771)
	.0;
/// Bytes fed every [`PACE`], which keeps [`CLIP`] near real time.
const CHUNK: usize = 188 * 40;
const PACE: Duration = Duration::from_millis(150);
/// The part of [`CLIP`] that has its catalog and the start of the first of its two video groups.
const HEAD: usize = 188 * 120;

struct Relay {
	url: String,
	fingerprint: String,
}

/// A relay whose sessions may read anything but publish only beneath `room`.
async fn relay() -> Relay {
	kio::clock::host_time(); // real sockets and processes
	moq_tokio::crypto::install_default();
	let mut config = moq_relay::test_config();
	config.auth.public.clear();
	config.auth.public_subscribe = vec![moq_auth::Prefix::all()];
	config.auth.public_publish = vec!["room".parse().unwrap()];
	let fixture = moq_relay::TestRelay::start(config).await.unwrap();
	let ready = fixture.relay.ready();
	tokio::spawn(fixture.relay.run());
	ready.wait().await.unwrap();
	Relay {
		url: fixture.url.to_string(),
		fingerprint: fixture.fingerprint,
	}
}

/// `moq` with piped logs, free of this test process's own environment.
fn clean() -> Command {
	let mut command = super::moq();
	// The guards on the host clock are for tests, not the binaries they run.
	command.env_remove("KIO_DENY_HOST_TIMERS");
	command.env_remove("KIO_DENY_HOST_WALL");
	// A `MOQ_*` variable in the developer's shell must not reconfigure the child.
	for (name, _) in std::env::vars_os() {
		if name.to_string_lossy().starts_with("MOQ_") {
			command.env_remove(name);
		}
	}
	command
		.env("NO_COLOR", "1")
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.kill_on_drop(true);
	command
}

fn moq(relay: &Relay, broadcast: &str, args: &[&str]) -> Command {
	let mut command = clean();
	command
		.args(["--connect", &relay.url, "--connect-tls-fingerprint", &relay.fingerprint])
		.args(["--broadcast", broadcast])
		.args(args);
	command
}

/// Wait for `child` to exit by itself, returning its status and everything it logged.
async fn exited(mut child: Child) -> (std::process::ExitStatus, String) {
	let mut stderr = child.stderr.take().unwrap();
	let mut errors = String::new();
	let (status, read) = kio::clock::timeout(TIMEOUT, async {
		tokio::join!(child.wait(), stderr.read_to_string(&mut errors))
	})
	.await
	.expect("moq never exited");
	read.unwrap();
	(status.unwrap(), errors)
}

/// `child` failed, and its verdict names `broadcast`.
async fn assert_refused(child: Child, broadcast: &str) {
	let (status, errors) = exited(child).await;
	assert!(!status.success(), "moq published nothing and exited {status}: {errors}");
	let verdict = format!("Error: publishing outside our grant: broadcast={broadcast}");
	assert!(errors.lines().any(|line| line == verdict), "{errors}");
}

/// Import [`CLIP`] into `broadcast` at about real time, then end its input. Only [`HEAD`] is fed
/// until `joined`.
async fn import(
	relay: &Relay,
	broadcast: &str,
	flags: &[&str],
	joined: impl Future<Output = ()> + Send + 'static,
) -> Child {
	let args = [&["import"], flags, &["ts"]].concat();
	let mut child = moq(relay, broadcast, &args).spawn().unwrap();
	let mut stdin = child.stdin.take().unwrap();
	tokio::spawn(async move {
		let (head, rest) = CLIP.split_at(HEAD);
		if stdin.write_all(head).await.is_err() {
			return;
		}
		joined.await;
		let mut pace = kio::clock::interval(PACE);
		for chunk in rest.chunks(CHUNK) {
			pace.tick().await;
			if stdin.write_all(chunk).await.is_err() {
				return;
			}
		}
	});
	child
}

/// The exit does not wait for the input to end: the test holds stdin open throughout.
#[tokio::test]
async fn an_import_outside_the_grant_fails_naming_its_broadcast() {
	let relay = relay().await;
	let mut child = moq(&relay, "denied.hang", &["import", "ts"]).spawn().unwrap();
	let _stdin = child.stdin.take().unwrap();
	assert_refused(child, "denied.hang").await;
}

/// The default linger outlasts the wait for the grant, so an input that has already ended
/// still fails instead of exiting as if it had been published.
#[tokio::test]
async fn a_short_import_outside_the_grant_fails_naming_its_broadcast() {
	let relay = relay().await;
	// A file already holds its end, where writing a pipe would race the child's exit.
	let mut input = tempfile::tempfile().unwrap();
	input.write_all(CLIP).unwrap();
	input.rewind().unwrap();
	let child = moq(&relay, "denied.hang", &["import", "ts"])
		.stdin(Stdio::from(input))
		.spawn()
		.unwrap();
	assert_refused(child, "denied.hang").await;
}

/// The grant check never finishes by itself, and must not hold a finished import open.
#[tokio::test]
async fn an_import_inside_the_grant_exits_cleanly_at_eof() {
	let relay = relay().await;
	let child = import(&relay, "room/live.hang", &["--linger", "0s"], std::future::ready(())).await;
	let (status, errors) = exited(child).await;
	assert!(status.success(), "moq exited with {status}: {errors}");
	assert!(!errors.contains("outside our"), "{errors}");
}

/// The source is readable and never appears, so only the output's name can end the process.
#[cfg(feature = "transcode")]
#[tokio::test]
async fn a_transcode_output_outside_the_grant_fails_naming_it() {
	let relay = relay().await;
	let args = ["transcode", "--output", "denied.hang"];
	let child = moq(&relay, "room/live.hang", &args).spawn().unwrap();
	assert_refused(child, "denied.hang").await;
}

/// Wait for the warning naming the viewer's feedback, then keep draining the pipe.
async fn warned(lines: &mut Lines<BufReader<ChildStderr>>) {
	let mut seen = String::new();
	kio::clock::timeout(TIMEOUT, async {
		while let Some(line) = lines.next_line().await.unwrap() {
			if line.contains("WARN") && line.contains("feedback is outside") && line.contains("viewers/alice.echo") {
				return;
			}
			seen.push_str(&line);
			seen.push('\n');
		}
		panic!("moq exited without warning: {seen}");
	})
	.await
	.expect("moq never warned");
}

/// A viewer whose catalog solicits feedback at `viewers`, outside its grant, warns and still
/// reads the broadcast to its end. Most of [`CLIP`] is published after that warning, so a viewer
/// that starts late still joins during the first group.
async fn echo_warns(args: &[&str]) -> Vec<u8> {
	let relay = relay().await;
	let mut viewer = moq(&relay, "room/live.hang", args)
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	let mut stderr = BufReader::new(viewer.stderr.take().unwrap()).lines();
	let mut stdout = viewer.stdout.take().unwrap();
	let output = tokio::spawn(async move {
		let mut output = Vec::new();
		stdout.read_to_end(&mut output).await.unwrap();
		output
	});
	let (join, joined) = tokio::sync::oneshot::channel::<()>();
	let publisher = import(&relay, "room/live.hang", &["--echo-path", "../viewers"], async {
		let _ = joined.await;
	})
	.await;

	warned(&mut stderr).await;
	let _ = join.send(());
	let mut rest = String::new();
	let status = kio::clock::timeout(TIMEOUT, async {
		while let Some(line) = stderr.next_line().await.unwrap() {
			rest.push_str(&line);
			rest.push('\n');
		}
		viewer.wait().await.unwrap()
	})
	.await
	.expect("the viewer never reached the end of the broadcast");
	assert!(status.success(), "the viewer exited with {status}: {rest}");
	drop(publisher);
	output.await.unwrap()
}

#[tokio::test]
async fn an_export_whose_echo_is_outside_the_grant_warns_and_keeps_exporting() {
	let output = echo_warns(&["export", "--echo", "alice", "ts"]).await;
	// Most of the clip, though little of it was published before the warning.
	assert!(output.len() > CLIP.len() / 2, "exported only {} bytes", output.len());
}

#[tokio::test]
async fn a_play_whose_echo_is_outside_the_grant_warns_and_keeps_playing() {
	let directory = tempfile::tempdir().unwrap();
	let wav = directory.path().join("out.wav");
	let args = ["play", "--echo", "alice", "--video", "off", "--output-audio"];
	echo_warns(&[args.as_slice(), &[wav.to_str().unwrap()]].concat()).await;
	// 48 kHz 16-bit stereo: more than a second of it.
	let len = std::fs::metadata(&wav).unwrap().len();
	assert!(len > 48_000 * 4, "played only {len} bytes");
}

/// A viewer whose feedback a second token covers is not warned while that token is unanswered.
#[tokio::test]
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
async fn an_echo_waits_for_every_token_before_warning() {
	kio::clock::host_time(); // real sockets and processes
	moq_tokio::crypto::install_default();
	let served = moq_tokio::origin::spawn();
	let route = served.route("live.hang", Default::default()).unwrap();
	let mut broadcast = route.broadcast().clone();
	let mut value = moq_mux::catalog::hang::Catalog::<ts::Ext>::default();
	value.echo = Some(hang::catalog::Echo::new(
		moq_net::path::Relative::new("viewers").unwrap(),
	));
	let config = moq_mux::catalog::Config::default().with_catalog(value);
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
	let mut import = ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(CLIP, None).unwrap();
	route.announce().unwrap();

	let mut config = moq_tokio::server::Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.generate = vec!["localhost".into()];
	config.listen.version = vec!["moq-lite-07".parse().unwrap()];
	let mut listener = config.init().unwrap().listen().await.unwrap();
	let url = format!("moqt://{}/", listener.local_addr().unwrap());

	let mut command = clean();
	let mut viewer = command
		.args([
			"--connect",
			&url,
			"--connect-tls-insecure",
			"--connect-version",
			"moq-lite-07",
		])
		.args(["--connect-token", "view", "--connect-token", "echo"])
		.args(["--broadcast", "live.hang", "export", "--echo", "alice", "ts"])
		.env("RUST_LOG", "info")
		.spawn()
		.unwrap();
	let mut stderr = BufReader::new(viewer.stderr.take().unwrap()).lines();
	let feedback = moq_tokio::origin::spawn();
	let test = async {
		let mut request = listener.accept().await.unwrap();
		let mut requests = request.requests();
		let _session = request
			.with_publisher(served.consume())
			.with_subscriber(feedback.clone())
			.ok()
			.await
			.unwrap();
		// The first token rides SETUP and is answered on an empty one.
		let grant = |publish: &[&str], subscribe: &[&str]| {
			let prefixes = |paths: &[&str]| {
				paths
					.iter()
					.map(|path| path.parse::<moq_net::Prefix>().unwrap())
					.collect()
			};
			let mut grant = moq_net::auth::Grant::default();
			grant.publish = prefixes(publish);
			grant.subscribe = prefixes(subscribe);
			grant
		};
		let mut held = Vec::new();
		let mut echo = None;
		while echo.is_none() || held.is_empty() {
			let request = requests.next().await.unwrap();
			match request.token().is_empty() {
				true => held.push(request.accept(grant(&[], &[""]))),
				false => echo = Some(request),
			}
		}
		let mut log = String::new();
		while !log.contains("publishing feedback") {
			log += &stderr.next_line().await.unwrap().expect("the viewer exited");
		}
		held.push(echo.unwrap().accept(grant(&["viewers"], &[])));
		let mut routes = feedback.consume().with_hidden(true).routes();
		while routes.next().await.unwrap().announce.prefix.as_str() != "viewers/alice.echo" {}
		log
	};
	let mut log = kio::clock::timeout(TIMEOUT, test)
		.await
		.expect("the feedback never crossed");
	viewer.kill().await.unwrap();
	while let Some(line) = stderr.next_line().await.unwrap() {
		log += &line;
	}
	assert!(!log.contains("outside our publish grant"), "{log}");
}

/// An import never reads its viewers' feedback, so its listener refuses it rather than
/// republishing it through the uplink that shares its origin.
#[cfg(any(feature = "openh264", feature = "kodecs-h264-encode"))]
#[tokio::test]
async fn a_listening_capture_keeps_viewer_feedback_off_its_uplink() {
	let relay = relay().await;
	let directory = tempfile::tempdir().unwrap();
	let video = directory.path().join("grain.y4m");
	super::adapt::grain(&video);

	let args = ["--listen", "127.0.0.1:0", "--listen-tls-generate", "localhost"];
	let args = [
		args.as_slice(),
		&["--auth-public-publish", "", "import", "--echo-path", "viewers"],
	]
	.concat();
	let mut publisher = moq(&relay, "room/live", &args)
		.args(["raw", "--software", "--loop", "--video-file"])
		.arg(&video)
		.env("RUST_LOG", "info")
		.stdin(Stdio::null())
		.spawn()
		.unwrap();
	let mut stderr = BufReader::new(publisher.stderr.take().unwrap()).lines();
	let listening = async {
		loop {
			let line = stderr.next_line().await.unwrap().expect("moq exited before listening");
			if line.contains(" listening")
				&& let Some((_, port)) = line.split_once("127.0.0.1:")
			{
				return port
					.chars()
					.take_while(char::is_ascii_digit)
					.collect::<String>()
					.parse::<u16>()
					.unwrap();
			}
		}
	};
	let port = kio::clock::timeout(TIMEOUT, listening)
		.await
		.expect("listener never bound");
	tokio::spawn(async move { while let Ok(Some(_)) = stderr.next_line().await {} });

	let client = || {
		let mut config = moq_tokio::connect::Config::default();
		config.tls.insecure = Some(true);
		config.init(Default::default()).unwrap().with_reconnect(false)
	};
	let relayed = moq_tokio::origin::spawn();
	let mut routes = relayed.consume().with_hidden(true).routes();
	let feedback = moq_tokio::origin::spawn();
	let route = feedback
		.route("room/viewers/alice.echo", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	route.announce().unwrap();

	let test = async {
		let _watcher = client()
			.with_subscriber(relayed)
			.connect(relay.url.parse::<url::Url>().unwrap())
			.await
			.unwrap();
		// The uplink works, so feedback in the shared origin would cross it.
		while routes.next().await.unwrap().announce.prefix.as_str() != "room/live" {}

		// This viewer may only publish, so a listener that takes nothing in has no use for it.
		let refused = client()
			.with_publisher(feedback)
			.connect(format!("https://127.0.0.1:{port}/").parse::<url::Url>().unwrap());
		let refused = async {
			match refused.await {
				Ok(viewer) => {
					let _viewer = viewer;
					std::future::pending().await
				}
				Err(err) => err,
			}
		};
		let republished =
			async { while routes.next().await.unwrap().announce.prefix.as_str() != "room/viewers/alice.echo" {} };
		tokio::select! {
			err = refused => assert!(err.to_string().contains("unauthorized"), "{err}"),
			() = republished => panic!("a viewer's feedback reached the relay"),
		}
	};
	kio::clock::timeout(TIMEOUT, test)
		.await
		.expect("the feedback was neither refused nor republished");
}
