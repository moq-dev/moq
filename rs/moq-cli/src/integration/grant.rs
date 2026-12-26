//! What `moq` does when the relay's publish grant leaves out a broadcast it was told to
//! publish: an explicit publish fails naming it, and optional feedback only warns.

use std::io::{Seek, Write};
use std::process::Stdio;
use std::time::Duration;

use moq_mux::container::ts;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStderr, ChildStdin, Command};
use tokio::sync::watch;

const TIMEOUT: Duration = Duration::from_secs(20);
/// About 2.9 seconds of HEVC and Opus at a constant 400 kb/s.
const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts")
	.split_at(188 * 771)
	.0;
/// The part of [`CLIP`] that has its catalog and the start of the first of its two video groups.
const HEAD: usize = 188 * 120;
/// All of [`CLIP`]'s first video group, about 2.1 seconds, up to the keyframe that starts the second.
const GROUP: usize = 188 * 533;

use super::Relay;

/// A relay whose sessions may read anything but publish only beneath `room`.
async fn relay() -> Relay {
	let mut config = moq_relay::test_config();
	config.auth.public.clear();
	config.auth.public_subscribe = vec![moq_auth::Prefix::all()];
	config.auth.public_publish = vec!["room".parse().unwrap()];
	Relay::start(config).await
}

/// `moq` with piped logs, free of this test process's own environment.
fn clean() -> Command {
	let mut command = super::moq();
	command
		.env("NO_COLOR", "1")
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::piped());
	command
}

fn moq(relay: &Relay, broadcast: &str, args: &[&str]) -> Command {
	let mut command = clean();
	command
		.args(relay.connect())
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

/// Check both sides of one relay's publish grant. A denied import must fail
/// with stdin still open as well as when a file has already ended.
#[tokio::test]
async fn imports_enforce_the_publish_grant() {
	let relay = relay().await;
	let mut child = moq(&relay, "denied.hang", &["import", "ts"]).spawn().unwrap();
	let _stdin = child.stdin.take().unwrap();
	assert_refused(child, "denied.hang").await;

	// A file already holds its end, where writing a pipe would race the child's exit.
	let mut input = tempfile::tempfile().unwrap();
	input.write_all(CLIP).unwrap();
	input.rewind().unwrap();
	let child = moq(&relay, "denied.hang", &["import", "ts"])
		.stdin(Stdio::from(input))
		.spawn()
		.unwrap();
	assert_refused(child, "denied.hang").await;

	// The grant check must not hold a finished, authorized import open.
	let mut child = moq(&relay, "room/live.hang", &["import", "--linger", "0s", "ts"])
		.spawn()
		.unwrap();
	child.stdin.take().unwrap().write_all(CLIP).await.unwrap();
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

/// What a running viewer has shown so far.
#[derive(Default)]
struct Progress {
	/// It logged the feedback warning, which can precede its media subscriptions.
	warned: bool,
	/// Media packets a TS export has written.
	media: usize,
}

/// Whole TS packets in `output` carrying [`CLIP`]'s video or audio. An export that reads no media
/// can still write clocks, tables, and null packets.
fn media_packets(output: &[u8]) -> usize {
	let media = |packet: &&[u8; 188]| {
		let pid = u16::from_be_bytes([packet[1], packet[2]]) & 0x1fff;
		let payload = packet[3] & 0x10 != 0;
		payload && matches!(pid, 0x100 | 0x101)
	};
	output.as_chunks::<188>().0.iter().filter(media).count()
}

/// Import a TS stream whose catalog solicits feedback at `viewers`.
fn solicit(relay: &Relay, broadcast: &str) -> (Child, ChildStdin) {
	let mut publisher = moq(relay, broadcast, &["import", "--echo-path", "../viewers", "ts"])
		.spawn()
		.unwrap();
	let stdin = publisher.stdin.take().unwrap();
	(publisher, stdin)
}

/// A viewer whose catalog solicits feedback at `viewers`, outside its grant, warns and still
/// reads the broadcast to its end.
async fn echo_warns(relay: &Relay, broadcast: &str, args: &[&str], progress: watch::Sender<Progress>) -> Vec<u8> {
	let mut viewer = moq(relay, broadcast, args).stdout(Stdio::piped()).spawn().unwrap();
	let mut stderr = BufReader::new(viewer.stderr.take().unwrap()).lines();
	let mut stdout = viewer.stdout.take().unwrap();
	let written = progress.clone();
	let output = tokio::spawn(async move {
		let mut output = Vec::new();
		while stdout.read_buf(&mut output).await.unwrap() > 0 {
			written.send_modify(|progress| progress.media = media_packets(&output));
		}
		output
	});
	warned(&mut stderr).await;
	progress.send_modify(|progress| progress.warned = true);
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
	output.await.unwrap()
}

/// Export [`CLIP`], publishing its second group only as the export writes media, so a viewer
/// that stalls before subscribing still joins during the first.
async fn export_echo_warns(relay: &Relay) {
	let broadcast = "room/export.hang";
	let (progress, mut exported) = watch::channel(Progress::default());
	let (_publisher, mut stdin) = solicit(relay, broadcast);
	let publish = async move {
		stdin.write_all(&CLIP[..GROUP]).await.unwrap();
		let mut seen = 0;
		for chunk in CLIP[GROUP..].chunks(188 * 40) {
			seen = exported.wait_for(|progress| progress.media > seen).await.unwrap().media;
			stdin.write_all(chunk).await.unwrap();
		}
	};
	// The delay covers the whole first group, which the export would otherwise skip as late.
	let args = ["export", "--echo", "alice", "ts", "--delay", "3s"];
	let (output, ()) = tokio::join!(echo_warns(relay, broadcast, &args, progress), publish);
	assert!(output.len() > CLIP.len() / 2, "exported only {} bytes", output.len());
}

/// Play [`CLIP`]'s audio, publishing at its own rate once the viewer has warned.
async fn play_echo_warns(relay: &Relay) {
	let broadcast = "room/play.hang";
	let directory = tempfile::tempdir().unwrap();
	let wav = directory.path().join("out.wav");
	let (progress, mut played) = watch::channel(Progress::default());
	let (_publisher, mut stdin) = solicit(relay, broadcast);
	let publish = async move {
		stdin.write_all(&CLIP[..HEAD]).await.unwrap();
		played.wait_for(|progress| progress.warned).await.unwrap();
		// Playback skips late audio when a burst races past its live edge.
		// Feed 40 TS packets per 150 ms at the clip's 400 kb/s.
		let mut pace = kio::clock::interval(Duration::from_millis(150));
		pace.set_missed_tick_behavior(kio::clock::MissedTickBehavior::Delay);
		for chunk in CLIP[HEAD..].chunks(188 * 40) {
			pace.tick().await;
			stdin.write_all(chunk).await.unwrap();
		}
	};
	let args = [
		"play",
		"--echo",
		"alice",
		"--video",
		"off",
		"--output-audio",
		wav.to_str().unwrap(),
	];
	tokio::join!(echo_warns(relay, broadcast, &args, progress), publish);
	// 48 kHz 16-bit stereo: more than a second of it.
	let len = std::fs::metadata(&wav).unwrap().len();
	assert!(len > 48_000 * 4, "played only {len} bytes");
}

/// The viewers need opposite pacing, so each reads its own broadcast: playback skips audio
/// published after a pause, and the export's publisher pauses for its output.
#[tokio::test]
async fn export_and_play_warn_about_feedback_and_keep_reading() {
	let relay = relay().await;
	tokio::join!(export_echo_warns(&relay), play_echo_warns(&relay));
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
