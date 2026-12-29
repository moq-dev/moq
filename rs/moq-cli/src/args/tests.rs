use super::*;
use moq_mux::catalog::CatalogFormat;

/// How far a command line gets.
#[derive(Debug)]
enum Outcome {
	/// It runs.
	Runs,
	/// It is refused before anything binds or dials, the error naming each of these.
	Refused(&'static [&'static str]),
}

use Outcome::{Refused, Runs};

/// `line` split on spaces, `''` standing for an empty argument.
fn argv(line: &str) -> Vec<&str> {
	std::iter::once("moq")
		.chain(line.split_whitespace())
		.map(|arg| if arg == "''" { "" } else { arg })
		.collect()
}

fn parse(line: &str) -> Result<Invocation, ParseError> {
	Invocation::try_parse_from(argv(line))
}

/// Parse `line` and make every check `main` makes before it starts anything.
fn accept(line: &str) -> Result<(), String> {
	let cli = parse(line).map_err(|err| err.to_string())?;
	let checked = cli.validate().and_then(|()| match cli.stages.as_slice() {
		[stage @ (Command::Auth(_) | Command::Completion(_) | Command::Repair(_))] => cli.reject(stage.name()),
		[Command::Fetch(_)] => cli
			.one_shot("fetch")
			.and_then(|()| cli.dial_only("fetch", &["--broadcast"])),
		[Command::Play(play)] => cli
			.unserved()
			.and_then(|()| cli.moq.validate())
			.and_then(|()| play.validate()),
		_ => cli.unserved().and_then(|()| cli.moq.validate()),
	});
	checked.map_err(|err| format!("{err:#}"))
}

/// Check each row of `table`, whose command lines follow `prefix`.
fn check(prefix: &str, table: &[(&str, Outcome)]) {
	for (line, outcome) in table {
		let line = format!("{prefix} {line}");
		match (accept(&line), outcome) {
			(Ok(()), Runs) => {}
			(Err(err), Refused(names)) => {
				for name in *names {
					assert!(err.contains(name), "`{line}` does not mention {name:?}: {err}");
				}
			}
			(result, _) => panic!("`{line}` should be {outcome:?}: {result:?}"),
		}
	}
}

/// The only stage of `line`'s command, which must be an import.
fn import(line: &str) -> Import {
	match parse(line).unwrap().stages.remove(0) {
		Command::Import(import) => import,
		_ => panic!("`{line}` is not an import"),
	}
}

/// The only stage of `line`'s command, which must be an export.
fn export(line: &str) -> Export {
	match parse(line).unwrap().stages.remove(0) {
		Command::Export(export) => export,
		_ => panic!("`{line}` is not an export"),
	}
}

const RELAY: &str = "--connect http://relay --broadcast room";

/// Which flags each source and sink takes, and what a refusal names.
#[test]
fn stage_flags() {
	const TRACK: &[&str] = &["--track"];
	const NEEDS_LISTEN: &[&str] = &["--listen"];
	check(
		RELAY,
		&[
			// A recording always needs a fresh output file.
			("export mp4", Refused(&["--output"])),
			("export mp4 --output .", Refused(&["--output", "already exists"])),
			// Following a returned broadcast: only a transport stream can mark the restart.
			("export ts --follow 10s", Runs),
			("export fmp4 --follow 10s", Refused(&["--follow"])),
			("export mkv --follow 10s", Refused(&["--follow"])),
			("export flv --follow 10s", Refused(&["--follow"])),
			("export h264 --follow 10s", Refused(&["--follow"])),
			("export srt --listen [::]:9000 --follow 10s --stitch", Runs),
			("import srt --listen [::]:9000 --stitch", Refused(&["--stitch"])),
			// A staleness budget is `--delay` where frames are held, `--max-delay` where not.
			("export ts --max-delay 2s", Refused(&["--max-delay"])),
			("import --max-delay 5s ts", Refused(&["--max-delay"])),
			("export rtmp --connect rtmp://host/live/key --delay 2s", Runs),
			("export flv --max-delay 2s", Refused(&["--max-delay"])),
			("export mkv --max-delay 2s", Refused(&["--max-delay"])),
			// CMAF passthrough is `--cmaf`.
			("import fmp4 --cmaf", Runs),
			("import hls in.m3u8 --cmaf", Runs),
			("import fmp4 --passthrough", Refused(&["--passthrough"])),
			("import hls in.m3u8 --passthrough", Refused(&["--passthrough"])),
			// A transport stream copied whole takes nothing that would rewrite it.
			("export ts --passthrough --follow 10s --stitch", Runs),
			("export ts --passthrough --mux-rate 20000000", Refused(&["--mux-rate"])),
			("export ts --passthrough --track video", Refused(TRACK)),
			("import ts --passthrough --pcr-pid 0x21", Runs),
			("import ts --pcr-pid 33", Refused(&["--passthrough"])),
			("import ts --passthrough --program 1", Refused(&["--program"])),
			("import ts --passthrough --pcr-pid 0x1fff", Refused(&["--pcr-pid"])),
			("import ts --passthrough --pcr-pid 0", Refused(&["--pcr-pid"])),
			("import ts --passthrough --pcr-pid clock", Refused(&["--pcr-pid"])),
			("import srt --passthrough --listen [::]:9000", Runs),
			("export srt --passthrough --connect srt://host:9000/live", Runs),
			(
				"import srt --passthrough --listen [::]:9000 --program all",
				Refused(&["--program"]),
			),
			("export srt --listen [::]:9000 --program 2", Refused(&["--program"])),
			("import ts --program 0", Refused(&["--program"])),
			("import ts --program two", Refused(&["--program"])),
			// The WebRTC media socket belongs to the listener.
			("import webrtc --listen 127.0.0.1:8443 --public-addr 1.2.3.4:5", Runs),
			("export webrtc --listen 127.0.0.1:8443 --udp-bind [::]:5000", Runs),
			("export webrtc --listen 127.0.0.1:8443 --max-sessions 100", Runs),
			(
				"export webrtc --connect http://host/whip --max-sessions 100",
				Refused(NEEDS_LISTEN),
			),
			(
				"import webrtc --connect http://host/whep --udp-bind [::]:5000",
				Refused(NEEDS_LISTEN),
			),
			(
				"export webrtc --connect http://host/whip --public-addr 1.2.3.4:5",
				Refused(NEEDS_LISTEN),
			),
			// Raw media comes from at least one file, and a looped one never ends to linger after.
			("import raw", Refused(&["--video-file"])),
			("import raw --video-file in.y4m --audio-file in.wav", Runs),
			("import raw --audio-file in.wav", Runs),
			("import --linger 5s raw --video-file in.y4m", Runs),
			(
				"import --linger 5s raw --video-file in.y4m --loop",
				Refused(&["--linger"]),
			),
			// The test pattern needs nothing, and has an end only when given one.
			("import testsrc", Runs),
			(
				"import testsrc --width 640 --height 360 --fps 25 --bitrate 1000000 --duration 5s --demand --audio off",
				Runs,
			),
			("import testsrc --audio demand", Runs),
			("import testsrc --width 641", Refused(&["--width"])),
			("import testsrc --height 0", Refused(&["--height"])),
			("import testsrc --height 20000", Refused(&["--height"])),
			("import testsrc --fps 0", Refused(&["--fps"])),
			("import testsrc --bitrate 0", Refused(&["--bitrate"])),
			("import testsrc --duration 0s", Refused(&["--duration"])),
			("import --linger 5s testsrc --duration 5s", Runs),
			("import --linger 5s testsrc", Refused(&["--linger"])),
			// Independent importers cannot claim identical content.
			(
				"--identity 0123456789abcdef0123456789abcdef import ts",
				Refused(&["--identity"]),
			),
		],
	);
}

/// `export ts --passthrough --rtp` needs a rate filling a datagram a second, a UDP destination
/// with a port, and a delay to pace by.
#[test]
fn rtp_flags() {
	const DESTINATION: &[&str] = &["udp://HOST:PORT"];
	check(
		&format!("{RELAY} export ts"),
		&[
			("--passthrough --rtp udp://[::1]:5004 --rtp-rate 1000000", Runs),
			(
				"--passthrough --rtp udp://239.1.1.1:5004",
				Refused(&["--rtp needs --rtp-rate"]),
			),
			(
				"--passthrough --rtp udp://239.1.1.1:5004 --rtp-rate 0",
				Refused(&["less than a datagram a second"]),
			),
			(
				"--passthrough --rtp udp://239.1.1.1:5004 --rtp-rate 10527",
				Refused(&["less than a datagram a second"]),
			),
			(
				"--passthrough --rtp 239.1.1.1:5004 --rtp-rate 26000000",
				Refused(DESTINATION),
			),
			(
				"--passthrough --rtp udp://239.1.1.1 --rtp-rate 26000000",
				Refused(DESTINATION),
			),
			(
				"--passthrough --rtp udp://239.1.1.1:0 --rtp-rate 26000000",
				Refused(DESTINATION),
			),
			(
				"--passthrough --rtp udp://:5004 --rtp-rate 26000000",
				Refused(DESTINATION),
			),
			(
				"--passthrough --rtp rtp://h:5004 --rtp-rate 26000000",
				Refused(DESTINATION),
			),
			(
				"--passthrough --rtp udp://h:5004 --rtp-rate 26000000 --delay 0s",
				Refused(&["--rtp needs a --delay"]),
			),
			(
				"--passthrough --rtp udp://h:5004 --rtp-rate 26000000 --mux-rate 26000000",
				Refused(&["--mux-rate"]),
			),
			(
				"--passthrough --rtp udp://h:5004 --rtp-rate 26000000 --track audio",
				Refused(&["--track"]),
			),
			("--passthrough --rtp-rate 26000000", Refused(&["--rtp"])),
			("--passthrough --ssrc 7", Refused(&["--rtp"])),
			("--rtp udp://h:5004 --rtp-rate 1", Refused(&["--passthrough"])),
		],
	);
}

/// Which renditions and roles an export carries, and the sinks that take no selection.
#[test]
fn selection_flags() {
	check(
		&format!("{RELAY} export"),
		&[
			("--video on --video-name hd --audio on --audio-codec opus fmp4", Runs),
			("--video off --video-name hd fmp4", Refused(&["--video"])),
			("--video-codec h264 --video off fmp4", Refused(&["--video"])),
			("--audio off --audio-name stereo fmp4", Refused(&["--audio"])),
			("--audio-codec opus --audio off fmp4", Refused(&["--audio"])),
			("--audio off --video off fmp4", Refused(&["--video"])),
			("--video off mkv", Runs),
			("--video off flv", Runs),
			// An elementary stream is video alone.
			("--audio off h264", Runs),
			("--video off h264", Refused(&["--video off"])),
			("--video off h265", Refused(&["--video off"])),
			("--audio-name stereo h264", Refused(&["--audio-name"])),
			("--audio-codec aac h265", Refused(&["--audio-codec"])),
			("--audio on h264", Refused(&["--audio"])),
			// A sidecar is text alone, and the only sink that writes it.
			("--text-name en vtt", Runs),
			("--text-name en subrip --max-delay 1s", Runs),
			("--video off vtt", Refused(&["--video"])),
			("--audio-name stereo subrip", Refused(&["--audio-name"])),
			("--text-name en fmp4", Refused(&["--text-name"])),
			("--text-name en mkv", Refused(&["--text-name"])),
			("--text-name en flv", Refused(&["--text-name"])),
			("--text-name en h264", Refused(&["--text-name"])),
		],
	);
	// A sink that applies no selection refuses every flag of it.
	for sink in [
		"ts",
		"hls --hls-listen 127.0.0.1:8080",
		"rtmp --listen 127.0.0.1:1935",
		"srt --listen 127.0.0.1:9000",
		"webrtc --listen 127.0.0.1:8443",
		"archive file:///tmp/archive",
	] {
		accept(&format!("{RELAY} export {sink}")).unwrap();
		for flag in [
			"--video-name hd",
			"--video-codec h264",
			"--video off",
			"--video on",
			"--audio-name stereo",
			"--audio-codec aac",
			"--audio off",
			"--audio on",
			"--text-name en",
		] {
			let err = accept(&format!("{RELAY} export {flag} {sink}")).unwrap_err();
			assert!(err.contains(argv(flag)[1]), "{flag} {sink}: {err}");
			assert_eq!(err.contains("--track"), sink == "ts", "{flag} {sink}: {err}");
		}
	}
	// Only capture has a mode besides on and off.
	for (command, demand) in [
		("export {} fmp4", false),
		("play {}", false),
		#[cfg(feature = "capture")]
		("import capture {}", true),
	] {
		let runs = |flag: &str| parse(&format!("{RELAY} {}", command.replace("{}", flag))).is_ok();
		for role in ["--video", "--audio"] {
			for (mode, taken) in [
				("on", true),
				("off", true),
				("demand", demand),
				("always", false),
				("true", false),
				("", false),
			] {
				assert_eq!(runs(&format!("{role} {mode}")), taken, "{command} {role} {mode}");
			}
		}
		for flag in ["--no-video", "--no-audio", "--on-demand"] {
			assert!(!runs(flag), "{command} {flag}");
		}
	}
}

/// A captured medium left out takes no source, and one has to stay.
#[cfg(feature = "capture")]
#[test]
fn capture_flags() {
	const VIDEO: &[&str] = &["--video off"];
	const AUDIO: &[&str] = &["--audio off"];
	check(
		&format!("{RELAY} import capture"),
		&[
			("--video off", Runs),
			("--audio off", Runs),
			("--video off --audio off", Refused(&[])),
			("--video off --camera", Refused(VIDEO)),
			("--display --video off", Refused(VIDEO)),
			("--window 123 --video off", Refused(VIDEO)),
			("--video off --app app", Refused(VIDEO)),
			("--audio off --microphone", Refused(AUDIO)),
			("--system-audio --audio off", Refused(AUDIO)),
			("--app-audio 1234 --audio off", Refused(AUDIO)),
		],
	);
}

/// Playback takes the shared selection flags, but only for codecs it can decode.
#[test]
fn play_takes_codecs_it_decodes() {
	for codec in ["vp8", "vp9"] {
		let played = accept(&format!("{RELAY} play --video-codec {codec}"));
		match cfg!(feature = "vpx") {
			true => played.unwrap(),
			false => assert!(played.unwrap_err().contains(codec)),
		}
	}
	accept(&format!("{RELAY} play --video-name hd --audio-codec aac")).unwrap();
	let Command::Play(play) = parse("play --video-name hd").unwrap().stages.remove(0) else {
		panic!("not playback");
	};
	assert_eq!(play.delay.to_string(), "auto");
	assert_eq!(play.select.video_name.as_deref(), Some("hd"));
}

/// `--echo` reports what a container export reads from a hang catalog; `--report` and
/// `--echo-path` name what the catalog an import builds carries.
#[test]
fn feedback_flags() {
	const CATALOG_FORMAT: &[&str] = &["--catalog-format"];
	const ECHO: &[&str] = &["echo"];
	const ECHO_PATH: &[&str] = &["--echo-path"];
	check(
		RELAY,
		&[
			("export --echo alice ts", Runs),
			("export --echo alice fmp4", Runs),
			("export --echo alice h264", Runs),
			("export --echo alice hls --hls-listen 127.0.0.1:8080", Refused(ECHO)),
			("export --echo alice report", Refused(ECHO)),
			("export --echo alice echo", Refused(ECHO)),
			("export --echo alice --catalog-format msf fmp4", Refused(&["MSF"])),
			("export --broadcast live.msf --echo alice fmp4", Refused(&["MSF"])),
			(
				"export --broadcast live.msf --catalog-format hang --echo alice fmp4",
				Runs,
			),
			("export --echo '' fmp4", Refused(ECHO)),
			("export --echo a/b fmp4", Refused(ECHO)),
			("export --echo . fmp4", Refused(ECHO)),
			("export --echo .. fmp4", Refused(ECHO)),
			("export --echo * fmp4", Refused(ECHO)),
			("export --echo .alice fmp4", Refused(ECHO)),
			("export --catalog-format hang report", Refused(CATALOG_FORMAT)),
			("export --catalog-format hang echo", Refused(CATALOG_FORMAT)),
			(
				"export --catalog-format hang archive file:///tmp/archive",
				Refused(CATALOG_FORMAT),
			),
			// Beside the broadcast, and below the connection root.
			("import --echo-path viewers ts", Runs),
			("import --broadcast room/live --echo-path ../viewers ts", Runs),
			("import --echo-path ../viewers ts", Refused(ECHO_PATH)),
			(
				"import --broadcast room/live --echo-path ../../viewers ts",
				Refused(ECHO_PATH),
			),
			("import --echo-path * ts", Refused(ECHO_PATH)),
			("import --echo-path viewers/** ts", Refused(ECHO_PATH)),
			("import --echo-path view* ts", Refused(ECHO_PATH)),
		],
	);
	// `viewers` resolves to as many parts as the broadcast has, and the feedback sits one beneath.
	let deep = |parts: usize| vec!["p"; parts].join("/");
	for (parts, fits) in [(moq_net::Path::MAX_PARTS - 1, true), (moq_net::Path::MAX_PARTS, false)] {
		let line = format!("{RELAY} import --broadcast {} --echo-path viewers ts", deep(parts));
		assert_eq!(accept(&line).is_ok(), fits, "{parts} parts");
	}
	for flag in ["--report", "--echo-path viewers"] {
		for source in [
			"ts",
			"fmp4",
			"flv",
			"h264",
			"ts --program 1",
			"hls http://origin/master.m3u8",
			"rtmp --listen 127.0.0.1:1935",
			"rtsp --connect rtsp://camera/stream",
			"raw --video-file in.y4m",
			#[cfg(feature = "capture")]
			"capture",
		] {
			accept(&format!("{RELAY} import {flag} {source}")).unwrap();
		}
		for source in ["ts --program all", "archive file:///recording"] {
			let err = accept(&format!("{RELAY} import {flag} {source}")).unwrap_err();
			assert!(err.contains(argv(flag)[1]), "{flag} {source}: {err}");
		}
	}
}

/// What a MoQ side needs before it starts: a way to reach the network, and one decision on who
/// may use a listener.
#[test]
fn moq_side_flags() {
	const AUTH: &[&str] = &["--auth-url or --auth-public"];
	const LAN: &[&str] = &["--cluster-lan=true"];
	const DIAL_BIND: &[&str] = &["--connect-bind"];
	const PUBLIC: &str = "--listen-tcp-bind 127.0.0.1:0 --auth-public ''";
	check(
		"",
		&[
			("import ts", Refused(&["MoQ side"])),
			("--connect http://relay import ts", Runs),
			("--listen-tcp-bind 127.0.0.1:0 --auth-public '' import ts", Runs),
			#[cfg(unix)]
			("--listen-unix-bind /tmp/moq.sock --auth-public '' export ts", Runs),
			("--cluster-connect https://relay import ts", Runs),
			("--cluster-api-url https://api/peers import ts", Runs),
			// Identity, not an attachment.
			("--cluster-node https://self import ts", Refused(&["MoQ side"])),
			// Exactly one auth source.
			("--listen-tcp-bind 127.0.0.1:0 import ts", Refused(AUTH)),
			(
				"--listen-tcp-bind 127.0.0.1:0 --auth-url http://127.0.0.1:4440/ import ts",
				Runs,
			),
			(
				"--listen-tcp-bind 127.0.0.1:0 --auth-url http://127.0.0.1:4440/ --auth-public '' import ts",
				Refused(&["--auth-url"]),
			),
			// The LAN mesh brings its own listener and credential.
			(
				"--cluster-lan --cluster-lan-secret cluster.key --cluster-lan-app custom import ts",
				Runs,
			),
			("--connect http://relay --cluster-lan-secret k import ts", Refused(LAN)),
			(
				"--connect http://relay --cluster-lan=false --cluster-lan-secret k import ts",
				Refused(LAN),
			),
			(
				"--connect http://relay --cluster-lan-app custom import ts",
				Refused(LAN),
			),
			(
				"--connect http://relay --cluster-lan=false --cluster-lan-app custom import ts",
				Refused(LAN),
			),
			("--cluster-lan --cluster-lan-app Default import ts", Refused(&["app"])),
			// A mesh dial authenticates through a request path, which moq-lite-04 has none of.
			(
				"--cluster-lan --connect-version moq-lite-04 import ts",
				Refused(&["--connect-version"]),
			),
			(
				"--cluster-lan --listen-version moq-lite-04 import ts",
				Refused(&["--listen-version"]),
			),
			(
				"--cluster-lan --connect-version moq-lite-04 --connect-version moq-lite-05 import ts",
				Runs,
			),
			// A fixed dial port serves one dialer, and cluster dials leave a listener's socket.
			(
				"--connect http://relay --connect-bind 127.0.0.1:4443 --cluster-connect https://peer import ts",
				Refused(&["--connect-bind", "--cluster-connect"]),
			),
			(
				"--connect http://relay --connect-bind 127.0.0.1:4443 --cluster-api-url https://api import ts",
				Refused(&["--connect-bind", "--cluster-api-url"]),
			),
			(
				"--connect http://relay --connect-bind 127.0.0.1:0 --cluster-connect https://peer import ts",
				Runs,
			),
			(
				"--connect-bind 127.0.0.1:4443 --cluster-connect https://peer import ts",
				Runs,
			),
			("--connect http://relay --connect-bind 127.0.0.1:4443 import ts", Runs),
			(
				"--listen 127.0.0.1:0 --auth-public '' --cluster-connect https://peer --connect-bind 127.0.0.1:0 import ts",
				Refused(DIAL_BIND),
			),
			("--cluster-lan --connect-bind 127.0.0.1:0 import ts", Refused(DIAL_BIND)),
			// Public rules grant a certificate what they grant anyone, so they need no client CA.
			(
				"--listen 127.0.0.1:0 --listen-tls-root ca.pem --auth-public '' import ts",
				Refused(&["--auth-public ignores"]),
			),
			(
				"--listen 127.0.0.1:0 --listen-tls-root ca.pem --auth-url http://127.0.0.1:4440/ import ts",
				Runs,
			),
		],
	);
	// A listener's own settings need one bound.
	for flag in [
		"--listen-tls-root ca.pem",
		"--listen-tls-cert cert.pem",
		"--listen-tcp-tls",
		"--listen-version moq-lite-02",
		"--auth-public ''",
		"--drain-timeout 500ms",
	] {
		let err = accept(&format!("--connect https://relay {flag} import ts")).unwrap_err();
		assert!(err.contains(argv(flag)[1]), "{flag}: {err}");
	}
	accept(&format!("{PUBLIC} --drain-timeout 500ms import ts")).unwrap();
	let err = accept(&format!("{PUBLIC} --drain-timeout 500ms play")).unwrap_err();
	assert!(err.contains("--drain-timeout"), "{err}");
}

/// A local verb refuses every MoQ-side flag, and `fetch` every one but the dial's, naming it.
#[test]
fn verbs_refuse_flags_they_never_read() {
	let accept_side = [
		"--listen [::]:0",
		"--listen-version moq-lite-02",
		"--listen-tls-generate localhost",
		"--listen-tcp-bind 127.0.0.1:0",
		#[cfg(unix)]
		"--listen-unix-bind /tmp/moq.sock",
		#[cfg(unix)]
		"--listen-unix-allow-uid 1000",
		"--cluster-connect https://relay",
		"--cluster-api-url https://api/peers",
		"--cluster-node https://self",
		"--cluster-token cluster.jwt",
		"--cluster-max-hops 8",
		"--cluster-tier internal",
		"--cluster-lan",
		// The parser takes a boolean spelled false as satisfying what the secret requires.
		"--cluster-lan-secret k --cluster-lan=false",
		"--cluster-lan-app custom --cluster-lan=false",
		"--auth-public ''",
	];
	let dial_side = [
		"--connect https://relay",
		"--connect-tls-insecure",
		"--quic-idle-timeout 10s",
		"--broadcast room",
	];
	let reconnect_side = ["--connect-backoff-initial 2s", "--connect-goaway-redirect follow"];
	for verb in [
		"auth generate --algorithm ES256",
		"completion bash",
		"repair mp4 recording.mp4",
	] {
		accept(verb).unwrap();
		for flag in accept_side.iter().chain(&dial_side) {
			let err = accept(&format!("{flag} {verb}")).unwrap_err();
			assert!(err.contains(argv(flag)[1]), "{flag} {verb}: {err}");
		}
	}
	for flag in accept_side {
		let err = accept(&format!("{flag} fetch data")).unwrap_err();
		assert!(err.contains(argv(flag)[1]), "{flag} fetch: {err}");
	}
	for flag in dial_side {
		accept(&format!("{flag} fetch data")).unwrap();
	}
	for flag in reconnect_side {
		let err = accept(&format!("{flag} fetch data")).unwrap_err();
		assert!(err.contains(argv(flag)[1]), "{flag} fetch: {err}");
	}
}

/// A spelling an earlier release took stops the run, naming what replaced it, wherever it sits
/// and however current the rest of the line is. Carrying on would run on settings nobody wrote.
#[test]
fn released_spellings_name_their_replacement() {
	for (line, new) in [
		(
			"--client-connect http://relay export ts",
			"--client-connect / MOQ_CLIENT_CONNECT -> --connect / MOQ_CONNECT",
		),
		(
			"--client-connect-timeout 9s export ts",
			"--client-connect-timeout / MOQ_CLIENT_CONNECT_TIMEOUT -> --connect-timeout / MOQ_CONNECT_TIMEOUT",
		),
		(
			"--client-tls-fingerprint abcd1234 export ts",
			"--client-tls-fingerprint / MOQ_CLIENT_TLS_FINGERPRINT -> --connect-tls-fingerprint / MOQ_CONNECT_TLS_FINGERPRINT",
		),
		(
			"--connect http://relay --client-quic-gso=false export ts",
			"--client-quic-gso / MOQ_CLIENT_QUIC_GSO -> --quic-gso / MOQ_QUIC_GSO",
		),
		(
			"--server-bind [::]:4443 export ts",
			"--server-bind / MOQ_SERVER_BIND -> --listen / MOQ_LISTEN",
		),
		(
			"--server-tcp-bind 127.0.0.1:4444 export ts",
			"--server-tcp-bind / MOQ_SERVER_TCP_BIND -> --listen-tcp-bind / MOQ_LISTEN_TCP_BIND",
		),
		("--name room import ts", "--name -> --broadcast"),
		("publish ts", "publish -> import"),
		("subscribe ts", "subscribe -> export"),
		("import rtc --listen 127.0.0.1:8443", "import rtc -> import webrtc"),
		("export rtc --listen 127.0.0.1:8443", "export rtc -> export webrtc"),
		("import --latency-max 5s ts", "--latency-max -> --max-age"),
		("export mkv --latency-max 1s", "--latency-max -> --delay"),
		("export mkv --max-age 1s", "--max-age -> --delay"),
		("export flv --latency-max 1s", "--latency-max -> --delay"),
		("export flv --max-age 1s", "--max-age -> --delay"),
		("export ts --latency-max 1s", "--latency-max -> --delay"),
		("export ts --max-age 1s", "--max-age -> --delay"),
		("export ts --linger 10s", "--linger -> --follow"),
		(
			"export rtmp --connect rtmp://host/live/key --max-age 1s",
			"--max-age -> --delay",
		),
		("export fmp4 --max-age 1s", "--max-age -> --max-delay"),
		("export h264 --max-age 1s", "--max-age -> --max-delay"),
		("export h265 --max-age 1s", "--max-age -> --max-delay"),
		("export hls --tls-cert cert.pem", "--hls-tls-cert"),
		("export hls --server-tls-root ca.pem", "--hls-tls-root"),
		("export hls --listen 127.0.0.1:8080", "--hls-listen"),
		("export hls --listen-tls-cert cert.pem", "--hls-tls-cert"),
		("export hls --listen-tls-key key.pem", "--hls-tls-key"),
		("export hls --listen-tls-generate localhost", "--hls-tls-generate"),
		("export hls --listen-tls-root ca.pem", "--hls-tls-root"),
		#[cfg(feature = "capture")]
		("import capture --no-video", "--no-video -> --video off"),
		#[cfg(feature = "capture")]
		("import capture --no-video=false", "--no-video -> --video off"),
		#[cfg(feature = "capture")]
		("import capture --no-audio", "--no-audio -> --audio off"),
		#[cfg(feature = "capture")]
		("import capture --no-audio=false", "--no-audio -> --audio off"),
	] {
		let err = parse(line).err().unwrap_or_else(|| panic!("`{line}` parsed"));
		assert_eq!(err.kind(), ParseErrorKind::ValueValidation, "{line}: {err}");
		assert!(err.to_string().contains(new), "{line}: {err}");
	}
	for (name, value) in CONNECT_SETTINGS {
		parse(&format!("--connect-{name} {value} import ts")).unwrap();
		let old = format!("--{name}");
		let err = parse(&format!("{old} {value} import ts")).err().unwrap().to_string();
		assert!(
			err.contains(&old) && err.contains(&format!("--connect-{name}")),
			"{err}"
		);
	}
}

/// The dial settings released without their `connect` prefix, as flags and as variables.
const CONNECT_SETTINGS: [(&str, &str); 6] = [
	("backoff-initial", "2s"),
	("backoff-multiplier", "3"),
	("backoff-max", "2s"),
	("backoff-timeout", "2s"),
	("goaway-redirect", "ignore"),
	("goaway-handover", "2s"),
];

macro_rules! released_environment {
	($($test:ident: $setting:literal,)*) => {
		$(
			#[test]
			fn $test() {
				let (name, value) = CONNECT_SETTINGS[$setting];
				let name = name.replace('-', "_").to_uppercase();
				let old = format!("MOQ_{name}");
				if !test_env::Env::default().set(&old, value).isolate() {
					return;
				}
				let err = parse("import ts").err().expect("released environment must not be ignored").to_string();
				assert!(err.contains(&old) && err.contains(&format!("MOQ_CONNECT_{name}")), "{err}");
			}
		)*
	};
}

// One test each: a variable is set in a child process running that test alone.
released_environment! {
	released_backoff_initial_env: 0,
	released_backoff_multiplier_env: 1,
	released_backoff_max_env: 2,
	released_backoff_timeout_env: 3,
	released_goaway_redirect_env: 4,
	released_goaway_handover_env: 5,
}

/// A value that fails to parse never reaches `RedactedUrl`, so the parse diagnostic must hide
/// it whole while still naming the flag and the parse reason.
#[test]
fn malformed_value_diagnostics_hide_secrets() {
	const PORT: &str = "invalid port number";
	let url = "https://user:fixture-pass@example:bad/?jwt=fixture-query#fixture-frag";
	let key = "rtmp://live.example:bad/app/fixture-key";
	for (line, flag, reason) in [
		(format!("--connect {url} import ts"), "connect", PORT),
		(
			"--connect https://example:bad/?email=a@b&jwt=fixture import ts".to_string(),
			"connect",
			PORT,
		),
		(format!("import rtsp --connect {url}"), "--connect", PORT),
		(format!("import rtmp --connect {key}"), "--connect", PORT),
		(format!("export rtmp --connect {key}"), "--connect", PORT),
		(format!("import srt --connect {url}"), "--connect", PORT),
		(format!("import webrtc --connect {url}"), "--connect", PORT),
		(format!("import archive {url}"), "<STORE>", PORT),
		(format!("export archive {url}"), "<STORE>", PORT),
		(
			"import srt --listen 127.0.0.1:1 --passphrase fixture".to_string(),
			"--passphrase",
			"10 to 79 bytes",
		),
	] {
		let err = parse(&line)
			.err()
			.unwrap_or_else(|| panic!("`{line}` parsed"))
			.to_string();
		assert!(!err.contains("fixture"), "`{line}` leaked: {err}");
		assert!(err.contains(&format!("'[redacted]' for '{flag}': ")), "{line}: {err}");
		assert!(err.contains(reason), "{line}: {err}");
	}
}

#[test]
fn malformed_url_environment_diagnostics_hide_secrets() {
	if !test_env::Env::default()
		.set("MOQ_CONNECT", "https://example:bad/?jwt=fixture")
		.isolate()
	{
		return;
	}
	let err = parse("import ts")
		.err()
		.expect("a malformed MOQ_CONNECT parsed")
		.to_string();
	assert!(!err.contains("fixture"), "{err}");
	assert!(err.contains("'[redacted]' for 'connect': invalid port number"), "{err}");
}

/// An exported `MOQ_CONNECT` configures a MoQ side but does not ask for one, so a local verb
/// still runs in a shell that exports a relay for its usual publishing.
#[test]
fn the_environment_cannot_ask_for_a_moq_side() {
	if !test_env::Env::default().set("MOQ_CONNECT", "https://relay").isolate() {
		return;
	}
	assert!(
		parse("import ts").unwrap().moq.target.url.is_some(),
		"the variable is read"
	);
	accept("auth generate").expect("an exported MOQ_CONNECT was treated as a request");
	accept("--connect https://relay auth generate").expect_err("a typed --connect stopped being refused");
}

/// A `MOQ_*` variable no verb reads is refused, even for a local verb that reads none.
#[test]
fn unknown_env_is_refused() {
	if !test_env::Env::default().set("MOQ_CONECT", "https://relay").isolate() {
		return;
	}
	let err = parse("auth generate")
		.err()
		.expect("an unknown variable was accepted")
		.to_string();
	assert!(err.contains("MOQ_CONECT"), "{err}");
}

/// `export hls` serves on certificates of its own, not the MoQ listener's.
#[test]
fn hls_tls_environment_is_independent_of_the_moq_listener() {
	if !test_env::Env::default()
		.set("MOQ_LISTEN_TLS_CERT", "moq.pem")
		.set("MOQ_HLS_TLS_CERT", "hls.pem")
		.set("MOQ_HLS_TLS_KEY", "hls.key")
		.set("MOQ_HLS_TLS_ROOT", "root.pem")
		.isolate()
	{
		return;
	}
	let path = |name: &str| [std::path::PathBuf::from(name)];
	assert_eq!(parse("export hls").unwrap().moq.server.tls.cert, path("moq.pem"));
	let ExportSink::Hls(hls) = export("export hls").sink else {
		panic!("not HLS");
	};
	assert_eq!(hls.tls.cert, path("hls.pem"));
	assert_eq!(hls.tls.key, path("hls.key"));
	assert_eq!(hls.tls.root, path("root.pem"));
}

/// The values an `import` hands its source.
#[test]
fn import_values() {
	let program = |line: &str| match import(line).source {
		ImportSource::Ts(args) => args.program,
		_ => panic!("not a transport stream"),
	};
	assert_eq!(program("import ts"), None);
	assert_eq!(program("import ts --program 2"), Some(TsProgram::One(2)));
	assert_eq!(program("import ts --program all"), Some(TsProgram::All));
	assert!(matches!(
		import("import ts --program 2").source.stdin_format(),
		Some(PublishFormat::Ts { program: Some(2) })
	));

	for (flags, expected) in [("", None), ("--pcr-pid 0x21", Some(0x21)), ("--pcr-pid 33", Some(33))] {
		let format = import(&format!("import ts --passthrough {flags}"))
			.source
			.stdin_format();
		assert!(
			matches!(format, Some(PublishFormat::TsPassthrough { pcr_pid }) if pcr_pid == expected),
			"{flags}"
		);
	}

	let ImportSource::Srt(srt) = import("import srt --listen [::]:9000 --program all").source else {
		panic!("not SRT");
	};
	assert_eq!(srt.program(), Some(moq_srt::Program::All));
	assert!(srt.endpoint.listen.is_some());

	// Unset rather than defaulted here, so the publisher's own default is the only copy.
	assert_eq!(import("import ts").max_age, None);
	for source in ["ts", "rtmp --listen 127.0.0.1:1935"] {
		let line = format!("import --max-age 5s {source}");
		assert_eq!(import(&line).max_age, Some(Duration::from_secs(5).into()), "{source}");
	}

	// `--` separates stages, so `./-name` is how to write a path starting with a dash.
	let ImportSource::Hls(hls) = import("import hls ./-odd.m3u8").source else {
		panic!("not HLS");
	};
	assert_eq!(hls.playlist, "./-odd.m3u8");
}

fn export_mode(line: &str) -> ExportMode {
	let export = export(line);
	export
		.sink
		.subscribe(export.catalog_format, export.select)
		.unwrap()
		.mode
}

/// The values an `export` hands its sink.
#[test]
fn export_values() {
	let secs = |secs| Some(Duration::from_secs(secs));

	for (line, delay) in [("export ts", None), ("export ts --delay 0s", secs(0))] {
		assert_eq!(
			export_mode(line),
			ExportMode::Ts {
				delay,
				follow: Duration::ZERO,
				stitch: false,
				mode: TsMode::Semantic {
					mux_rate: None,
					tracks: Vec::new()
				},
			},
			"{line}"
		);
	}
	assert_eq!(export_mode("export flv --delay 2s"), ExportMode::Flv { delay: secs(2) });
	assert_eq!(
		export_mode("export mkv --delay 2s --fragment-duration 3s"),
		ExportMode::Mkv {
			delay: secs(2),
			fragment_duration: secs(3)
		}
	);
	for (line, max_delay) in [("export fmp4", None), ("export fmp4 --max-delay 2s", secs(2))] {
		assert_eq!(
			export_mode(line),
			ExportMode::Fmp4 {
				max_delay,
				fragment_duration: None
			}
		);
	}
	assert_eq!(
		export_mode("export mp4 --output out.mp4 --max-delay 2s --fragment-duration 3s"),
		ExportMode::Mp4 {
			output: "out.mp4".into(),
			max_delay: secs(2),
			fragment_duration: secs(3)
		}
	);
	for (name, codec) in [("h264", AnnexBCodec::H264), ("h265", AnnexBCodec::H265)] {
		assert_eq!(
			export_mode(&format!("export {name} --max-delay 2s")),
			ExportMode::AnnexB {
				codec,
				max_delay: secs(2)
			}
		);
	}
	for (name, format) in [("vtt", TextFormat::Vtt), ("subrip", TextFormat::Subrip)] {
		assert_eq!(
			export_mode(&format!("export {name} --max-delay 2s")),
			ExportMode::Text {
				format,
				max_delay: secs(2)
			}
		);
	}
	for endpoint in ["--connect rtmp://host/live/key", "--listen [::]:1935"] {
		for (flag, delay) in [("", None), (" --delay 2s", secs(2)), (" --delay 0s", secs(0))] {
			let ExportSink::Rtmp(rtmp) = export(&format!("export rtmp {endpoint}{flag}")).sink else {
				panic!("not RTMP");
			};
			assert_eq!(rtmp.delay.map(Duration::from), delay, "{endpoint}{flag}");
		}
	}

	assert_eq!(
		export_mode("export ts --passthrough --delay 2s --follow 10s --stitch"),
		ExportMode::Ts {
			delay: secs(2),
			follow: Duration::from_secs(10),
			stitch: true,
			mode: TsMode::Passthrough { rtp: None },
		}
	);
	let ExportSink::Srt(srt) = export("export srt --listen [::]:9000 --follow 10s --stitch").sink else {
		panic!("not SRT");
	};
	assert_eq!(
		(Duration::from(srt.follow), srt.stitch),
		(Duration::from_secs(10), Some(true))
	);

	// RTP leaves stdout to another stage.
	let rtp = export("export ts --passthrough --rtp udp://239.1.1.1:5004 --rtp-rate 26000000 --ssrc 7");
	assert!(!rtp.sink.is_stdout());
	assert_eq!(
		rtp.sink.subscribe(rtp.catalog_format, rtp.select).unwrap().mode,
		ExportMode::Ts {
			delay: None,
			follow: Duration::ZERO,
			stitch: false,
			mode: TsMode::Passthrough {
				rtp: Some(RtpArgs {
					destination: "udp://239.1.1.1:5004".into(),
					rate: 26_000_000,
					ssrc: Some(7),
				}),
			},
		}
	);

	let names = export("export --audio-name main --audio-name commentary fmp4")
		.select
		.audio_name;
	assert_eq!(names, ["main", "commentary"]);
	for (flags, video, audio) in [
		("", true, true),
		("--video-name hd --audio-name stereo", true, true),
		("--video-codec h264 --audio-codec opus", true, true),
		("--audio off", true, false),
		("--video off", false, true),
	] {
		let selection = export(&format!("export {flags} fmp4")).select.selection(None);
		assert_eq!(
			(selection.has_video(), selection.has_audio()),
			(video, audio),
			"{flags}"
		);
	}

	for (flag, format) in [("hang", CatalogFormat::Hang), ("msf", CatalogFormat::Msf)] {
		let export = export(&format!("export --catalog-format {flag} hls"));
		assert_eq!(export.catalog_format.map(CatalogFormat::from), Some(format));
	}
	for (line, expected) in [("export hls", false), ("export hls --low-latency", true)] {
		assert!(matches!(export(line).sink, ExportSink::Hls(args) if args.low_latency.unwrap_or_default() == expected));
	}
}

/// Each `--track` filter's meaning, and the ones that match nothing a transport stream has.
#[test]
fn export_ts_tracks() {
	let audio = Some(TrackKind::Audio);
	let language = |kind, code: &str| TrackFilter::Language {
		kind,
		code: code.into(),
	};
	for (filter, expected) in [
		("video", TrackFilter::Kind(TrackKind::Video)),
		("audio:lang=ENG", language(audio, "ENG")),
		("lang=fr", language(None, "fr")),
		("scte35", TrackFilter::Kind(TrackKind::Scte35)),
		("teletext", TrackFilter::Kind(TrackKind::Teletext)),
		("pid=0x1f5", TrackFilter::Pid(501)),
		("pid=502", TrackFilter::Pid(502)),
		("name=a:b=c", TrackFilter::Name("a:b=c".into())),
	] {
		let line = format!("export ts --track {filter} --track video --mux-rate 1000000");
		let ExportMode::Ts {
			mode: TsMode::Semantic { tracks, mux_rate },
			..
		} = export_mode(&line)
		else {
			panic!("expected a semantic TS export");
		};
		assert_eq!(mux_rate, Some(1_000_000));
		assert_eq!(tracks, [expected, TrackFilter::Kind(TrackKind::Video)], "{filter}");
	}
	for bad in [
		"''",
		"unknown",
		"audio:",
		"name=",
		"lang=",
		"lang=e1",
		"audio:lang=english",
		"data:lang=fra",
		"pid=0",
		"pid=0x1fff",
		"pid=-1",
		"pid=not-a-pid",
	] {
		assert!(parse(&format!("export ts --track {bad}")).is_err(), "{bad}");
	}
	assert!(parse("export mkv --track video").is_err(), "only a transport stream");
}

#[cfg(feature = "transcode")]
#[test]
fn transcode_thumbnail_is_opt_out() {
	for (line, disabled) in [("transcode", false), ("transcode --no-thumbnail", true)] {
		let Command::Transcode(args) = parse(line).unwrap().stages.remove(0) else {
			panic!("not a transcode");
		};
		assert_eq!(args.no_thumbnail.unwrap_or_default(), disabled);
	}
}

#[cfg(feature = "transcode")]
#[test]
fn transcode_warm_encoders_and_decoder_pool() {
	use moq_transcode::Lifecycle;

	let config = |line: &str| {
		let Command::Transcode(args) = parse(line).unwrap().stages.remove(0) else {
			panic!("not a transcode");
		};
		args.config().unwrap()
	};

	let cold = config("transcode");
	assert!(matches!(cold.lifecycle, Lifecycle::OnDemand { linger } if linger.is_zero()));
	assert!(cold.decoder.pool.is_none());

	let warm = config("transcode --encoder-warm --decoder-pool 2");
	assert!(matches!(warm.lifecycle, Lifecycle::Warm { linger } if linger.is_zero()));
	let pool = warm.decoder.pool.unwrap();
	assert_eq!(pool.config().max_idle.get(), 2);
	// The help and doc/bin/cli/transcode.md state this cap.
	assert_eq!(pool.config().max_picture, moq_video::Size::new(1920, 1088));

	let limited = config("transcode --encoder-sessions 2 --decoder-pool 1");
	assert!(matches!(limited.lifecycle, Lifecycle::Limited(_)));

	assert!(parse("transcode --decoder-pool 0").is_err());
	assert!(parse("transcode --encoder-warm --encoder-sessions 2").is_err());
}

/// `--cluster-lan` supplies the listener the user would otherwise spell out, and an explicit
/// one wins, so the mesh shares its port and certificate.
#[test]
fn cluster_lan_fills_in_a_listener() {
	for (flags, lan, bind, generate, tcp_tls) in [
		(
			"--cluster-lan",
			true,
			Some("[::]:0"),
			&["moq-cluster-lan"][..],
			Some(false),
		),
		(
			"--cluster-lan --listen [::]:4443 --listen-tls-generate localhost",
			true,
			Some("[::]:4443"),
			&["localhost"],
			None,
		),
		("--connect https://relay", false, None, &[], None),
	] {
		let moq = parse(&format!("{flags} import ts")).unwrap().moq;
		let server = moq.server_config();
		assert_eq!(moq.lan(), lan, "{flags}");
		assert_eq!(server.bind.map(|bind| bind.to_string()).as_deref(), bind, "{flags}");
		assert_eq!(server.tls.generate, generate, "{flags}");
		assert_eq!(server.tcp.tls, tcp_tls, "{flags}");
	}
	let app = |flags: &str| parse(&format!("{flags} import ts")).unwrap().moq.cluster.lan.app;
	assert_eq!(app("--cluster-lan").unwrap_or_default().as_str(), "default");
	assert_eq!(
		app("--cluster-lan --cluster-lan-app custom").unwrap().as_str(),
		"custom"
	);
}

/// One connection serves several endpoints: the globals are read once, before the first verb,
/// and each `--` starts another stage with its own broadcast.
#[test]
fn stages_share_one_connection() {
	let line = "--connect http://localhost:4444/event --broadcast room.hang \
		import rtmp --listen 0.0.0.0:1935 -- \
		import --broadcast cam2.hang srt --listen 0.0.0.0:9000 -- \
		export --broadcast cam1.hang hls --hls-listen 0.0.0.0:8080";
	accept(line).unwrap();
	let cli = parse(line).unwrap();
	let url = cli.moq.target.url.as_ref().map(ToString::to_string);
	assert_eq!(url.as_deref(), Some("http://localhost:4444/event"));
	let stages: Vec<_> = cli
		.stages
		.iter()
		.map(|stage| (stage.name(), stage.broadcast(&cli.moq)))
		.collect();
	assert_eq!(
		stages,
		[
			("import", "room.hang".to_string()),
			("import", "cam2.hang".to_string()),
			("export", "cam1.hang".to_string()),
		]
	);

	// Unnamed, a broadcast is the one at the connection path.
	let root = parse("--connect http://relay import ts").unwrap();
	assert_eq!(root.stages[0].broadcast(&root.moq), "");

	#[cfg(feature = "capture")]
	accept("--connect http://relay import capture -- import capture").expect("encoders share the allocator");

	let err = accept("--connect http://relay import ts -- auth generate").unwrap_err();
	assert!(err.contains("auth"), "only import and export share an origin: {err}");

	for (rest, kind) in [
		("import rtmp --bogus", ParseErrorKind::UnknownArgument),
		("--connect http://other import fmp4", ParseErrorKind::UnknownArgument),
		("", ParseErrorKind::MissingSubcommand),
		("-- export fmp4", ParseErrorKind::MissingSubcommand),
	] {
		let err = parse(&format!("--connect http://relay import ts -- {rest}"))
			.err()
			.unwrap_or_else(|| panic!("`{rest}` parsed"));
		assert_eq!(err.kind(), kind, "{rest}: {err}");
	}
}

/// Materializing both specs catches invalid relationships, duplicate selectors, and flattened
/// arguments colliding, including those of the token verb, which another crate defines.
#[test]
fn valid() {
	let _ = Cli::to_kdl();
	let _ = Stage::to_kdl();
}

/// The short page stays a screenful of the common flags; the long one groups the rest.
#[test]
fn grouped_help() {
	let help = |flag| parse(flag).err().unwrap().to_string();
	let full = help("--help");
	let mut lines = full.lines();
	for title in ["Connect:", "Listen:", "Auth:", "Cluster:", "Tuning:"] {
		assert!(lines.any(|line| line == title), "{title}");
	}
	let short = help("-h");
	// Optional commands change the command list above the flags.
	assert_eq!(
		short.lines().skip_while(|line| *line != "Flags:").count(),
		30,
		"{short}"
	);
	let flags: Vec<_> = short
		.lines()
		.filter_map(|line| line.trim_start().strip_prefix("--")?.split_whitespace().next())
		.collect();
	assert_eq!(
		flags,
		[
			"broadcast",
			"connect",
			"connect-token",
			"listen",
			"listen-tls-cert",
			"listen-tls-key",
			"listen-tls-generate",
			"auth-url",
			"auth-public",
			"cluster-lan[=BOOL]"
		]
	);
}

/// Only a relay shares its address with others, so `moq` has none of the flags for it.
#[test]
fn relay_only_listen_flags_are_unknown() {
	for flag in [
		"--listen-lb-id 01",
		"--listen-lb-nonce 8",
		"--listen-lb-forward-bind 127.0.0.1:9000",
		"--listen-lb-forward-key key",
		"--listen-lb-forward-peers peers",
		"--listen-preferred-v4 127.0.0.1:443",
		"--listen-preferred-v6 [::1]:443",
	] {
		let err = parse(&format!("{flag} import ts")).err().expect(flag);
		assert_eq!(err.kind(), ParseErrorKind::UnknownArgument, "{flag}: {err}");
	}
}

/// Every boolean flag of every command is `--flag[=BOOL]`: bare means true, and only an
/// attached value overrides it.
#[test]
fn boolean_flags_share_one_form() {
	fn walk(command: &usage_rs::argv::spec::CommandMeta<'_>, found: &mut Vec<String>) {
		for meta in command.flags.iter().filter(|meta| !meta.builtin) {
			let flag = meta.flag;
			let name = format!("{} --{}", command.cmd.name, flag.longs[0]);
			assert!(
				flag.takes_value,
				"{name} is a switch, so it renders apart from the rest"
			);
			if flag.default_missing == Some(b"true".as_slice()) {
				assert!(flag.require_equals && meta.value_optional, "{name} takes the next word");
				assert_eq!(
					flag.binding_type.map(usage_rs::argv::BindingType::name),
					Some("bool"),
					"{name}"
				);
				found.push(name);
			}
		}
		for command in command.subcommands {
			walk(command, found);
		}
	}
	let mut found = Vec::new();
	walk(Cli::spec().root, &mut found);
	walk(Stage::spec().root, &mut found);
	for name in ["moq --quic-gso", "moq --cluster-lan", "fetch --json", "fmp4 --cmaf"] {
		assert!(found.iter().any(|found| found == name), "{name} is not in {found:?}");
	}

	let fetch = |line: &str| match parse(line).unwrap().stages.remove(0) {
		Command::Fetch(args) => (args.json, args.track),
		_ => panic!("not a fetch"),
	};
	for (flag, json) in [
		("", None),
		("--json", Some(true)),
		("--json=true", Some(true)),
		("--json=false", Some(false)),
	] {
		let line = format!("--connect http://relay fetch {flag} video");
		assert_eq!(fetch(&line), (json, "video".to_string()), "{line}");
	}
	assert!(parse("--connect http://relay fetch --json=1 video").is_err());

	let page = parse("fetch --help").err().unwrap().to_string();
	assert!(page.contains("--json[=BOOL]"), "{page}");
	let page = parse("--help").err().unwrap().to_string();
	for flag in ["--cluster-lan", "--quic-gso", "--connect-tls-insecure"] {
		assert!(page.contains(&format!("{flag}[=BOOL]")), "{flag}: {page}");
	}
}

/// Help and version are answered with their page, in any stage and under a released verb.
///
/// The stage grammar parses each chunk itself rather than through the generated `parse()`, so
/// it has to render them: Usage leaves those variants empty for the caller to take first.
#[test]
fn help_and_version_render_their_page() {
	for (line, kind) in [
		("--help", ParseErrorKind::DisplayHelp),
		("-h", ParseErrorKind::DisplayHelp),
		("--version", ParseErrorKind::DisplayVersion),
		("-V", ParseErrorKind::DisplayVersion),
		("publish --help", ParseErrorKind::DisplayHelp),
		("import fmp4 --help", ParseErrorKind::DisplayHelp),
		("import hls --help", ParseErrorKind::DisplayHelp),
		("export rtmp --help", ParseErrorKind::DisplayHelp),
		("export hls --help", ParseErrorKind::DisplayHelp),
		("auth serve --help", ParseErrorKind::DisplayHelp),
		("import fmp4 -- export --help", ParseErrorKind::DisplayHelp),
		("import fmp4 -- export fmp4 --help", ParseErrorKind::DisplayHelp),
	] {
		let err = parse(line).err().unwrap_or_else(|| panic!("`{line}` parsed"));
		assert_eq!(err.kind(), kind, "{line}");
		let page = err.to_string();
		let expected = match kind {
			ParseErrorKind::DisplayVersion => env!("CARGO_PKG_VERSION"),
			_ => "Usage:",
		};
		assert!(page.contains(expected), "{line}: {page}");
	}
}

/// Help text comes from doc comments, whose links would print raw.
#[test]
fn help_has_no_doc_links() {
	fn walk(cmd: &usage_rs::argv::spec::CommandMeta<'_>, line: &str, seen: &mut Vec<String>) {
		for flag in ["-h", "--help"] {
			let line = format!("{line} {flag}");
			let err = parse(&line).err().unwrap_or_else(|| panic!("`{line}` parsed"));
			assert_eq!(err.kind(), ParseErrorKind::DisplayHelp, "{line}");
			let page = err.to_string();
			assert!(page.contains("Usage:"), "{line}: {page}");
			assert!(!page.contains("[`"), "{line}: {page}");
		}
		seen.push(line.trim_start().to_string());
		for sub in cmd.subcommands {
			walk(sub, &format!("{line} {}", sub.cmd.name), seen);
		}
	}

	let mut seen = Vec::new();
	walk(Cli::spec().root, "", &mut seen);
	// The walk reaches the hidden older names, at both levels.
	for line in ["publish", "subscribe", "import rtc", "export rtc"] {
		assert!(seen.iter().any(|seen| seen == line), "{line} is missing from {seen:?}");
	}
}

/// Every `*-version` flag offers exactly the versions moq-net parses.
///
/// The lists are `choices(...)` literals because Usage reads them at expansion
/// time, so they are copies. This is what keeps a new protocol draft from
/// parsing through `FromStr` while staying unreachable from the command line:
/// add the draft, and this fails until every list has it.
#[test]
fn version_choices_match_the_parser() {
	fn walk<'a>(cmd: &'a usage_rs::argv::spec::CommandMeta<'a>, found: &mut Vec<(&'a str, Vec<&'a str>)>) {
		for flag in cmd.flags {
			let Some(long) = flag.flag.longs.first() else {
				continue;
			};
			if long.ends_with("version") && !flag.choices.is_empty() {
				found.push((long, flag.choices.to_vec()));
			}
		}
		for sub in cmd.subcommands {
			walk(sub, found);
		}
	}

	// As a set: a choice list reads ascending, and that ordering is a presentation call.
	// Every wire code moq-net parses, including the opt-in `-wip` drafts.
	let mut expected: Vec<&str> = moq_net::Version::ALL.iter().map(|version| version.as_str()).collect();
	expected.sort_unstable();
	let mut found = Vec::new();
	walk(Cli::spec().root, &mut found);

	assert!(!found.is_empty(), "no version flag carried a choice list");
	for (long, choices) in &mut found {
		choices.sort_unstable();
		assert_eq!(choices, &expected, "--{long} is out of step with moq-net's versions");
	}
}
