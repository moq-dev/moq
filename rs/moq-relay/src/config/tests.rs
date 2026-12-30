use super::*;
use crate::Builder;
use std::sync::Arc;

/// The environment with none of the relay's own variables set, current or released.
fn clean() -> test_env::Env {
	let props = crate::settings().props.iter();
	let vars: Vec<&str> = props.flat_map(|prop| prop.envs.iter().copied()).collect();
	test_env::Env::without(&vars)
}

/// The relay's configuration from `toml` as its file, the environment, and `args`.
fn load(toml: &str, args: &[&str]) -> anyhow::Result<Config> {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("relay.toml");
	std::fs::write(&path, toml).unwrap();
	let args = args.iter().map(std::ffi::OsString::from);
	Config::parse(
		[std::ffi::OsString::from("moq-relay"), path.into()]
			.into_iter()
			.chain(args),
	)
}

/// Merge `toml` into `config` as an embedder does, beside the process environment.
fn merge_file(config: &mut Config, cli: &usage_rs::config::CliLayer, toml: &str) {
	let value = toml::from_str::<toml::Value>(toml).unwrap();
	let source = moq_tokio::cli::FileSource {
		path: std::path::Path::new("relay.toml"),
		value: &value,
	};
	let env = usage_rs::config::EnvLayer::from_process();
	config.merge_into(cli, &env, Some(source)).unwrap();
}

/// Resolve `config` with nothing added to it.
fn settle(config: Config) -> anyhow::Result<Config> {
	Builder::from(config).resolve().map(|resolved| resolved.config)
}

/// Resolve `body` alone, which must be accepted.
fn resolve(body: &str) -> Config {
	let config: Config = toml::from_str(body).expect("parse");
	settle(config).unwrap_or_else(|err| panic!("{body}: {err}"))
}

/// Resolve `body` alone, which must be refused naming `needle`.
fn refuse(body: &str, needle: &str) {
	let config: Config = toml::from_str(body).expect("parse");
	let err = settle(config).expect_err(body).to_string();
	assert!(err.contains(needle), "{body}: {err}");
}

/// A value of every shape a file can carry past an absent flag, none of them a default.
const SETTINGS: &str = r#"
[listen]
version = []
preferred_v4 = "192.0.2.1:443"
tls.generate = ["localhost"]
lb = { id = "ab", nonce = 8 }
[connect]
timeout = "2m"
tls = { system_roots = true, root = ["mesh.pem"] }
[quic]
max_streams = 4
receive_window = 67108864
congestion_control = "cubic"
qlog = "/tmp/moq-qlog"
[limits.peer.quic]
max_streams = 64
receive_window = 2000
send_window = 1000
ping_interval = "500ms"
[cluster]
tier = "region"
max_hops = 8
connect = ["https://a.example/?cost=1", { url = "https://b.example/", cost = 2, token = "secret", upstream = true }]
lan = { enabled = true, app = "custom", priority = -1 }
[auth]
url = "https://auth.example.com/"
root = ["file.pem"]
public = "anon"
public_subscribe = "file"
public_publish = "uploads"
[web]
ws = false
https = { cert = ["a.pem", "b.pem"], key = ["a.key", "b.key"] }
[stats]
mode = "full"
enabled = false
prefix = ".custom"
[cache]
duration = "30s"
[internal]
listen = "127.0.0.1:9101"
"#;

#[cfg(unix)]
const UNIX_SETTINGS: &str = r#"
[listen.unix]
bind = "/run/moq/internal.sock"
allow.uid = [1001]
"#;
#[cfg(not(unix))]
const UNIX_SETTINGS: &str = "";

/// `value`, a list of one read as its element: a setting serializes either way.
fn single(value: &toml::Value) -> &toml::Value {
	match value {
		toml::Value::Array(list) if list.len() == 1 => &list[0],
		value => value,
	}
}

/// Every leaf of `value` under its dotted key.
fn leaves(prefix: &str, value: &toml::Value, found: &mut std::collections::BTreeMap<String, toml::Value>) {
	match value {
		toml::Value::Table(table) => {
			for (key, value) in table {
				let dot = if prefix.is_empty() { "" } else { "." };
				leaves(&format!("{prefix}{dot}{key}"), value, found);
			}
		}
		leaf => drop(found.insert(prefix.to_owned(), leaf.clone())),
	}
}

/// Assert `config` holds every one of `expected`, each naming a source that contains its text.
fn assert_settings(config: &Config, expected: &std::collections::BTreeMap<String, (toml::Value, &str)>) {
	let mut actual = Default::default();
	leaves("", &toml::Value::try_from(config).unwrap(), &mut actual);
	for (key, (value, from)) in expected {
		let empty = toml::Value::Array(Vec::new());
		assert_eq!(single(actual.get(key).unwrap_or(&empty)), single(value), "{key}");
		let source = config.source(key).unwrap_or_else(|| panic!("{key} has no source"));
		assert!(source.contains(from), "{key}: {source:?} should name {from:?}");
	}
}

/// Every setting a file names arrives as written and names the file, an empty list and `false`
/// alike: presence comes from the source, never from whether a value looks empty. The environment
/// beats the file, and the command line beats both.
#[test]
fn settings_merge_by_precedence() {
	/// A key, its variable and value, its flags, and how each reads.
	type Row = (
		&'static str,
		[&'static str; 2],
		&'static str,
		&'static [&'static str],
		&'static str,
	);
	const OVERRIDES: [Row; 8] = [
		(
			"stats.mode",
			["MOQ_STATS_MODE", "aggregate"],
			"'aggregate'",
			&["--stats-mode=off"],
			"'off'",
		),
		(
			"stats.enabled",
			["MOQ_STATS_ENABLED", "true"],
			"true",
			&["--stats-enabled=false"],
			"false",
		),
		(
			"cluster.max_hops",
			["MOQ_CLUSTER_MAX_HOPS", "6"],
			"6",
			&["--cluster-max-hops=4"],
			"4",
		),
		(
			"listen.lb.id",
			["MOQ_LISTEN_LB_ID", "cd"],
			"'cd'",
			&["--listen-lb-id=ee"],
			"'ee'",
		),
		(
			"quic.congestion_control",
			["MOQ_QUIC_CONGESTION_CONTROL", "unlimited"],
			"'unlimited'",
			&["--quic-congestion-control=bbr"],
			"'bbr'",
		),
		(
			"auth.root",
			["MOQ_AUTH_ROOT", "env.pem"],
			"['env.pem']",
			&["--auth-root=cli.pem", "--auth-root=other.pem"],
			"['cli.pem', 'other.pem']",
		),
		(
			"auth.public",
			["MOQ_AUTH_PUBLIC", ""],
			"''",
			&["--auth-public=anyone"],
			"'anyone'",
		),
		(
			"auth.public_subscribe",
			["MOQ_AUTH_PUBLIC_SUBSCRIBE", "from-env,other"],
			"['from-env', 'other']",
			&["--auth-public-subscribe=demo"],
			"'demo'",
		),
	];
	let env = OVERRIDES
		.iter()
		.fold(clean(), |env, (_, [var, value], ..)| env.set(var, value));
	if !env.isolate() {
		return;
	}
	let file = format!("{SETTINGS}{UNIX_SETTINGS}");
	let mut named = Default::default();
	leaves("", &toml::from_str(&file).unwrap(), &mut named);
	let mut expected: std::collections::BTreeMap<_, _> = named
		.iter()
		.map(|(key, value)| (key.clone(), (value.clone(), key.rsplit('.').next().unwrap())))
		.collect();
	let parse = |value: &str| toml::from_str::<toml::Table>(&format!("it = {value}")).unwrap()["it"].clone();

	let mut args = Vec::new();
	for (key, [var, _], value, flags, _) in OVERRIDES {
		let over = expected.insert(key.into(), (parse(value), var));
		assert!(over.is_some(), "{key}: the file must set it too");
		args.extend_from_slice(flags);
	}
	// The static peers merge as they are spelled, but record no source.
	assert!(expected.remove("cluster.connect").is_some());
	let config = load(&file, &[]).unwrap();
	let peer = cluster::Peer::new("https://b.example/").with_cost(2);
	let peer = peer.with_token("secret").with_upstream(true);
	assert_eq!(
		config.cluster.connect,
		[cluster::Peer::new("https://a.example/?cost=1"), peer]
	);
	assert_settings(&config, &expected);
	let public = config
		.auth
		.public_grant()
		.expect("a set but empty variable is the empty prefix");
	assert_eq!(public.publish.path, moq_auth::Prefixes::all());

	for (key, _, _, flags, value) in OVERRIDES {
		let flag = flags[0].split('=').next().unwrap();
		expected.insert(key.into(), (parse(value), flag));
	}
	assert_settings(&load(&file, &args).unwrap(), &expected);
}

/// "Anyone may do anything" is the empty prefix, however a source spells it.
#[test]
fn the_empty_public_prefix_covers_everything() {
	if !clean().isolate() {
		return;
	}
	for (toml, args) in [
		("", &["--auth-public", ""][..]),
		("", &["--auth-public="]),
		("[auth]\npublic = \"\"\n", &[]),
		("[auth]\npublic = [\"\"]\n", &[]),
	] {
		let auth = load(toml, args).unwrap().auth;
		auth.validate(false).expect("public rules admit anonymous sessions");
		let grant = auth.public_grant().expect("a public rule");
		assert_eq!(grant.publish.path, moq_auth::Prefixes::all(), "{toml}{args:?}");
		assert_eq!(grant.subscribe.path, moq_auth::Prefixes::all(), "{toml}{args:?}");
	}
}

// The backslash is what a quoting renderer would escape, so a substring scrub would miss it.
const MALFORMED_URL: &str = r"https://user:fixture-pass@example:bad/?jwt=fixture\x";

/// What the relay refuses to start on, as a file, its arguments, and what the refusal names. A
/// released spelling configures nothing, so a relay that booted anyway would serve on defaults,
/// its bind and certificate silently absent.
const REFUSED: &[(&str, &[&str], &[&str])] = &[
	// Renames, even set to the old default.
	(
		"",
		&["--cluster-connect-api=peers.json"],
		&["--cluster-connect-api", "--cluster-api-url"],
	),
	(
		"",
		&["--cluster-connect-api-tls-root=api.pem"],
		&["--cluster-connect-api-tls-root", "--cluster-api-root"],
	),
	("[cluster]\nconnect_api = 'peers.json'", &[], &["[cluster.api] url"]),
	("[cluster]\nconnect_api_tls_root = []", &[], &["[cluster.api] root"]),
	(
		"",
		&[
			"--server-bind=[::]:4443",
			"--server-tls-cert=cert.pem",
			"--server-tls-key=cert.key",
		],
		&[
			"--server-bind / MOQ_SERVER_BIND -> --listen / MOQ_LISTEN",
			"--tls-cert / MOQ_SERVER_TLS_CERT -> --listen-tls-cert / MOQ_LISTEN_TLS_CERT",
			"--tls-key / MOQ_SERVER_TLS_KEY -> --listen-tls-key / MOQ_LISTEN_TLS_KEY",
		],
	),
	(
		"[server]\nlisten = '[::]:443'\n[server.quic]\nmax_streams = 4096\n[client.quic]\nmax_streams = 64",
		&[],
		&[
			"[server] -> [listen]",
			"listen -> bind",
			"[server.quic] -> [quic]",
			"[client.quic] -> [quic]",
			"both directions",
		],
	),
	// A flag and a table are refused together, so an operator fixes both at once.
	(
		"[server.quic]\nmax_streams = 4096",
		&["--server-bind=[::]:4443"],
		&[
			"--server-bind / MOQ_SERVER_BIND -> --listen / MOQ_LISTEN",
			"[server.quic] -> [quic]",
		],
	),
	// `[connect]` is only the dial template: its target belongs in `[cluster]`.
	("", &["--connect=https://peer.example/"], &["--cluster-connect"]),
	("", &["--connect-token=secret"], &["--cluster-token"]),
	("[connect]\nurl = 'https://peer.example/'", &[], &["unknown field"]),
	("[connect]\ntokens = ['secret']", &[], &["unknown field"]),
	("[client]\nconnect = 'https://peer.example/'", &[], &["cluster.connect"]),
	("[client]\nurl = 'https://peer.example/'", &[], &["cluster.connect"]),
	// A 0.14 `[auth]` key is unknown like any other, never a tailored refusal.
	("[auth]\nkey = 'x'", &[], &["key"]),
	("[auth]\nkey_dir = 'x'", &[], &["key_dir"]),
	("[auth]\nauth_api = 'x'", &[], &["auth_api"]),
	("[auth]\ndomains = 'x'", &[], &["domains"]),
	("[auth]\nmtls_tier = 'x'", &[], &["mtls_tier"]),
	("[auth.tls]\nroot = ['ca.pem']", &[], &["tls"]),
	("", &["--auth-public=anon", "--auth-key=root.jwk"], &["--auth-key"]),
	// The SETUP extensions are no setting: the relay always offers `ietf` on its own links.
	("[listen.extensions]\nietf = true", &[], &["extensions"]),
	("[connect.extensions]\nsolicit = false", &[], &["extensions"]),
	// Values out of range. A zero peer stream limit or window would wedge the connection.
	("[limits.peer]\nmax_streams = 64", &[], &["max_streams"]),
	("[limits.peer.quic]\nmax_streams = 0", &[], &["max_streams"]),
	("[limits.peer.quic]\nmax_local_streams = 0", &[], &["max_local_streams"]),
	("[quic]\nmax_local_streams = 0", &[], &["max_local_streams"]),
	("[limits.peer.quic]\nreceive_window = 0", &[], &["receive_window"]),
	("[limits.peer.quic]\nsend_window = 0", &[], &["send_window"]),
	("", &["--limits-peer-quic-max-streams=0"], &["max-streams"]),
	("", &["--limits-peer-quic-receive-window=0"], &["receive-window"]),
	("", &["--limits-peer-quic-send-window=0"], &["send-window"]),
	(
		"[quic]\ncongestion_control = 'delay'",
		&[],
		&["kbr", "bbr", "cubic", "unlimited"],
	),
	("", &["--listen-lb-nonce=8"], &["--listen-lb-id"]),
	// A wildcard public rule names the prefix to write instead.
	("", &["--auth-public=anon/**"], &["`anon` covers `anon`"]),
	("[auth]\npublic = '**'", &[], &["the empty prefix covers every path"]),
	(
		"",
		&["--auth-url", MALFORMED_URL],
		&["invalid port number", "--auth-url"],
	),
	(
		r"auth.url = 'https://user:fixture-pass@example:bad/?jwt=fixture\x'",
		&[],
		&["invalid port number", "auth.url"],
	),
];

/// Every refusal names what is wrong and none of a URL's secrets. A file an embedder reads itself
/// is refused as well, by its parse or by resolving.
#[test]
fn unusable_settings_are_refused() {
	if !clean().isolate() {
		return;
	}
	for (toml, args, needles) in REFUSED {
		let row = format!("{toml:?} {args:?}");
		let err = load(toml, args).and_then(settle).expect_err(&row);
		let err = format!("{err:#}");
		for needle in *needles {
			assert!(err.contains(needle), "{row}: missing {needle:?} from {err}");
		}
		// A released peer URL points at `[cluster]`, not at a `[connect]` key that is refused.
		assert!(!err.contains("fixture") && !err.contains("-> url"), "{row}: {err}");
		if args.is_empty() {
			let read = toml::from_str::<Config>(toml).map_err(anyhow::Error::from);
			assert!(read.and_then(settle).is_err(), "{row} resolved");
		}
	}
	// The dial template's own keys still resolve.
	let template = [
		"--connect-bind=[::]:0",
		"--connect-timeout=5s",
		"--connect-version=moq-lite-05",
		"--connect-tls-root=ca.pem",
	];
	load("", &template).and_then(settle).unwrap();
	// A nonce with no server id is only seen by the listener when a file sets it.
	let listen = load("[listen.lb]\nnonce = 8\n", &[]).unwrap().listen;
	let mut server = moq_tokio::server::Config::default();
	server.listen = listen.config;
	server.routing = listen.routing;
	let err = server.init().err().expect("a nonce alone started").to_string();
	assert!(err.contains("requires --listen-lb-id"), "{err}");
}

/// The `[listen]` halves share one section: the relay takes the flags `moq` does not, a file's
/// keys reach the half that declares them, and a key neither declares is refused.
#[test]
fn listen_takes_both_halves() {
	if !clean().isolate() {
		return;
	}
	let args = [
		"--listen=127.0.0.1:4443",
		"--listen-lb-id=01",
		"--listen-lb-nonce=8",
		"--listen-lb-forward-bind=127.0.0.1:9000",
		"--listen-lb-forward-key=forward.key",
		"--listen-lb-forward-peers=peers.toml",
		"--listen-preferred-v4=192.0.2.1:443",
		"--listen-preferred-v6=[2001:db8::1]:443",
	];
	let file = r#"
[listen]
bind = "127.0.0.1:4443"
preferred_v4 = "192.0.2.1:443"
preferred_v6 = "[2001:db8::1]:443"
[listen.lb]
id = "01"
nonce = 8
[listen.lb.forward]
bind = "127.0.0.1:9000"
key = "forward.key"
peers = "peers.toml"
"#;
	// The flags beside a file cross the merge's TOML round trip.
	for config in [
		load("", &args),
		load("[listen]\ntimeout = '5s'", &args),
		load(file, &[]),
	] {
		let listen = config.unwrap().listen;
		assert!(listen.config.bind.is_some());
		assert_eq!(listen.routing.preferred_v4, Some("192.0.2.1:443".parse().unwrap()));
		assert_eq!(listen.routing.preferred_v6, Some("[2001:db8::1]:443".parse().unwrap()));
		assert_eq!(listen.routing.lb.id, Some("01".parse().unwrap()));
		assert_eq!(listen.routing.lb.nonce, Some(8));
		let forward = &listen.routing.lb.forward;
		assert_eq!(forward.bind, Some("127.0.0.1:9000".parse().unwrap()));
		assert_eq!(forward.key.as_deref(), Some("forward.key".as_ref()));
		assert_eq!(forward.peers.as_deref(), Some("peers.toml".as_ref()));
	}
	for (toml, key) in [
		("[listen]\npreferred = '192.0.2.1:443'", "preferred"),
		("[listen.lb]\nserver = '01'", "server"),
	] {
		let err = format!("{:#}", load(toml, &[]).unwrap_err());
		assert!(err.contains(&format!("unknown field `{key}`")), "{err}");
	}
}

/// A boolean variable is `true` or `false`, so a typo or `0` is refused rather than guessed at.
#[test]
fn boolean_variables_take_only_true_or_false() {
	if !clean()
		.set("MOQ_STATS_ENABLED", "false")
		.set("MOQ_WEB_WS", "0")
		.isolate()
	{
		return;
	}
	let err = load("", &[]).unwrap_err();
	assert!(format!("{err:?}").contains("--web-ws"), "{err:?}");
	// A flag outranks its variable, so only the other one is read.
	let config = load("", &["--web-ws"]).unwrap();
	assert_eq!((config.web.ws, config.stats.enabled), (Some(true), Some(false)));
}

/// Every boolean flag is `--flag[=BOOL]`: bare means true, only an attached value overrides
/// it, and the next word stays the config file. `moq` holds its own to the same form.
#[test]
fn boolean_flags_share_one_form() {
	if !clean().isolate() {
		return;
	}
	let help = match Config::parse_and_merge(["moq-relay", "--help"]).unwrap() {
		Parsed::Answer(help) => help,
		Parsed::Run(_) => panic!("--help ran"),
	};
	let mut found = Vec::new();
	for meta in spec().root.flags.iter().filter(|meta| !meta.builtin) {
		let flag = meta.flag;
		let name = format!("--{}", flag.longs[0]);
		assert!(
			flag.takes_value,
			"{name} is a switch, so it renders apart from the rest"
		);
		if flag.default_missing != Some(b"true".as_slice()) {
			continue;
		}
		assert!(meta.hide || help.contains(&format!("{name}[=BOOL]")), "{name}: {help}");
		for spelling in [name.clone(), format!("{name}=true"), format!("{name}=false")] {
			let args = [spelling.as_ref(), "relay.toml".as_ref()];
			let cli = Cli::parse_from(&args).unwrap_or_else(|err| panic!("{spelling}: {err:?}"));
			assert_eq!(cli.config.file.as_deref(), Some("relay.toml"), "{spelling}");
		}
		assert!(Cli::parse_from(&[format!("{name}=1").as_ref()]).is_err(), "{name}=1");
		found.push(name);
	}
	for name in [
		"--web-ws",
		"--quic-gso",
		"--quic-mtu-discovery",
		"--connect-websocket-enabled",
	] {
		assert!(found.iter().any(|found| found == name), "{name} is not in {found:?}");
	}

	// Bare is true and `false` overrides, the default-on ones included.
	let on = load("", &["--web-ws", "--quic-gso", "--cluster-standby"]).unwrap();
	assert_eq!(
		(on.web.ws, on.quic.gso, on.cluster.standby),
		(Some(true), Some(true), Some(true))
	);
	let off = load("[web]\nws = true", &["--web-ws=false", "--quic-gso=false"]).unwrap();
	assert_eq!((off.web.resolved_ws(), off.quic.gso), (false, Some(false)));
	assert_eq!(load("", &[]).unwrap().web.ws, None);
	assert!(load("", &[]).unwrap().web.resolved_ws());
}

/// Released variables are refused together, even set to the old default, naming their replacements.
#[test]
fn released_variables_name_their_replacement() {
	let env = clean()
		.set("MOQ_CLUSTER_CONNECT_API", "peers.json")
		.set("MOQ_CLUSTER_CONNECT_API_TLS_ROOT", "api.pem")
		.set("MOQ_LISTEN_QUIC_LB_NONCE", "8");
	if !env.isolate() {
		return;
	}
	let err = Config::parse(["moq-relay", "--listen-quic-lb-id", "ab"])
		.unwrap_err()
		.to_string();
	for needle in [
		"MOQ_CLUSTER_CONNECT_API",
		"--cluster-api-url",
		"MOQ_CLUSTER_CONNECT_API_TLS_ROOT",
		"--cluster-api-root",
		"--listen-quic-lb-id / MOQ_LISTEN_QUIC_LB_ID -> --listen-lb-id / MOQ_LISTEN_LB_ID",
		"--listen-quic-lb-nonce / MOQ_LISTEN_QUIC_LB_NONCE -> --listen-lb-nonce / MOQ_LISTEN_LB_NONCE",
	] {
		assert!(err.contains(needle), "missing {needle:?} from {err}");
	}
}

/// A `MOQ_*` variable the relay does not read is refused, naming it, so a left-over 0.14
/// `MOQ_AUTH_KEY` never boots a relay with its tokens ignored. A declared one beside it is not.
#[test]
fn unknown_variables_are_refused() {
	let env = clean()
		.set("MOQ_LISTEN_TLS_CRET", "cert.pem")
		.set("MOQ_AUTH_KEY", "root.jwk")
		.set("MOQ_CLUSTER_MAX_HOPS", "3");
	if !env.isolate() {
		return;
	}
	let err = Config::parse(["moq-relay"]).unwrap_err().to_string();
	assert!(
		err.contains("MOQ_LISTEN_TLS_CRET") && err.contains("MOQ_AUTH_KEY"),
		"{err}"
	);
	assert!(!err.contains("MOQ_CLUSTER_MAX_HOPS"), "{err}");
}

#[test]
fn a_malformed_url_variable_hides_its_secrets() {
	if !clean().set("MOQ_AUTH_URL", MALFORMED_URL).isolate() {
		return;
	}
	let err = format!("{:#}", Config::parse(["moq-relay"]).unwrap_err());
	assert!(
		err.contains("invalid port number") && err.contains("--auth-url"),
		"{err}"
	);
	assert!(!err.contains("fixture"), "leaked: {err}");
}

#[test]
fn a_quic_lb_nonce_variable_needs_a_server_id() {
	if !clean().set("MOQ_LISTEN_LB_NONCE", "8").isolate() {
		return;
	}
	let err = Config::parse(["moq-relay"]).unwrap_err().to_string();
	assert!(err.contains("--listen-lb-id"), "{err}");
}

/// The relay's own stream limit applies until a file or a flag sets one.
#[test]
fn the_relay_default_applies() {
	if !clean().isolate() {
		return;
	}
	for (toml, args, expected) in [
		("", &[][..], crate::DEFAULT_MAX_STREAMS),
		("[quic]\nmax_streams = 128\n", &[], 128),
		("[quic]\nmax_streams = 128\n", &["--quic-max-streams=4096"], 4096),
	] {
		let config = load(toml, args).and_then(settle).unwrap();
		assert_eq!(config.quic.max_streams, Some(expected), "{toml}{args:?}");
	}
}

/// Help and version come back as answers, not failures, and parsing them never exits. Help offers
/// the dial template's flags but no target to dial.
#[test]
fn help_and_version_are_answers() {
	for flag in ["--help", "-h", "--version", "-V"] {
		let answer = match Config::parse_and_merge(["moq-relay", flag]) {
			Ok(Parsed::Answer(answer)) => answer,
			Ok(Parsed::Run(_)) => panic!("{flag} ran the relay"),
			Err(err) => panic!("{flag} was treated as a failure: {err}"),
		};
		assert!(!answer.trim().is_empty(), "{flag} rendered nothing");
		assert_eq!(answer.contains("--connect-bind"), flag == "--help", "{answer}");
		assert!(
			!answer.contains("--connect <") && !answer.contains("--connect-token"),
			"{answer}"
		);
	}
}

#[test]
fn packaged_service_arguments() {
	let unit = include_str!("../../../../packaging/moq-relay/moq-relay.service");
	let command = unit.lines().find_map(|line| line.strip_prefix("ExecStart=")).unwrap();
	let mut args = command.split_whitespace();
	assert_eq!(args.next(), Some("/usr/bin/moq-relay"));
	let args: Vec<_> = args.map(std::ffi::OsStr::new).collect();
	let cli = Cli::parse_from(&args).expect("packaged service arguments must parse");
	assert_eq!(cli.config.file.as_deref(), Some("/etc/moq-relay/relay.toml"));
}

#[test]
fn session_limits_merge_without_crossing_peer_policy() {
	if !clean().isolate() {
		return;
	}
	let file = "[limits.client]\nannounces = 7\n[limits.peer]\nannounces = 90\n";
	let config = load(file, &[]).unwrap();
	assert_eq!(config.limits.client.resolve().unwrap().announces, 7);
	assert_eq!(config.limits.peer.resolve().unwrap().announces, 90);
	// Listed tracks keep their own defaults, apart from `announces`.
	assert_eq!(config.limits.client.resolve().unwrap().tracks, 1000);
	assert_eq!(config.limits.peer.resolve().unwrap().tracks, 100000);
	assert_eq!(config.limits.client.resolve().unwrap().ranges, Some(1000));
	assert_eq!(config.limits.peer.resolve().unwrap().ranges, None);
	// Clients are bounded by default; a peer link carrying every publisher is not.
	assert_eq!(config.limits.client.resolve().unwrap().live_edges, Some(256 << 20));
	assert_eq!(config.limits.peer.resolve().unwrap().live_edges, None);
	let config = load(
		file,
		&[
			"--limits-client-announces=0",
			"--limits-peer-tracks=5",
			"--limits-client-ranges=3",
			"--limits-client-live-edges=none",
			"--limits-peer-live-edges=1024",
		],
	)
	.unwrap();
	assert_eq!(config.limits.client.resolve().unwrap().announces, 0);
	assert_eq!(config.limits.peer.resolve().unwrap().announces, 90);
	assert_eq!(config.limits.client.resolve().unwrap().tracks, 1000);
	assert_eq!(config.limits.peer.resolve().unwrap().tracks, 5);
	assert_eq!(config.limits.client.resolve().unwrap().ranges, Some(3));
	assert_eq!(config.limits.client.resolve().unwrap().live_edges, None);
	assert_eq!(config.limits.peer.resolve().unwrap().live_edges, Some(1024));
	// The released zero for no bound fails loudly rather than shedding every live edge.
	let config = load(file, &["--limits-client-live-edges=0"]).unwrap();
	let err = config.limits.client.resolve().unwrap_err().to_string();
	assert!(err.contains("none"), "{err}");
}

/// Settings that span sections are refused together at resolve, naming what is missing.
#[test]
fn cross_section_settings_are_refused() {
	refuse(
		"[runtime]\nworkers = \"shared\"\npin = true\n",
		"runtime.pin requires QUIC workers",
	);
	#[cfg(target_os = "linux")]
	resolve("[runtime]\npin = true\n");
	#[cfg(not(target_os = "linux"))]
	refuse("[runtime]\npin = true\n", "runtime.pin requires QUIC workers");
	#[cfg(uring)]
	resolve("[listen]\nbind = \"127.0.0.1:0\"\n[runtime]\nio_uring = true\n");
	#[cfg(not(uring))]
	refuse(
		"[listen]\nbind = \"127.0.0.1:0\"\n[runtime]\nworkers = 1\nio_uring = true\n",
		"runtime.io_uring",
	);

	for mode in ["off", "aggregate"] {
		refuse(&format!("[stats]\nenabled = true\nmode = '{mode}'"), "--stats-enabled");
	}
	resolve("[stats]\nmode = 'full'\nenabled = true");
	// Any way of joining a cluster makes the stats node required.
	for cluster in [
		"[cluster]\nnode = \"https://a.example\"\n",
		"[cluster]\nconnect = [\"https://b.example\"]\n",
		"[cluster.api]\nurl = \"https://api.example/peers\"\n",
	] {
		resolve(&format!("[stats]\nmode = 'aggregate'\n{cluster}"));
		refuse(&format!("[stats]\nmode = 'full'\n{cluster}"), "--stats-node");
		refuse(&format!("[stats]\nenabled = true\n{cluster}"), "--stats-node");
		resolve(&format!("[stats]\nenabled = true\nnode = \"a\"\n{cluster}"));
		refuse(
			&format!("[stats]\nenabled = true\nnode = \"\"\n{cluster}"),
			"--stats-node",
		);
		// A malformed node was set, so the error names it rather than the missing flag.
		refuse(
			&format!("[stats]\nenabled = true\nnode = \"a//b\"\n{cluster}"),
			"invalid stats.node",
		);
		resolve(cluster);
	}
	resolve("[stats]\nenabled = true\n");
	refuse(
		"[stats]\nenabled = true\nprefix = \".stats*\"\n",
		"invalid stats.prefix",
	);
	for mode in ["off", "aggregate", "full"] {
		refuse(
			&format!("[stats]\nmode = \"{mode}\"\nmax_tiers = 0\n"),
			"stats.max_tiers must be at least 1",
		);
	}

	// A setting only a dialed peer or API reads is refused with none to read it.
	refuse(
		"[cluster.api]\nroot = [\"api.pem\"]\n",
		"--cluster-api-root requires --cluster-api-url",
	);
	refuse(
		"[cluster.api]\nurl = \"http://api.example/peers\"\nroot = [\"api.pem\"]\n",
		"--cluster-api-root requires --cluster-api-url with an https:// URL",
	);
	resolve("[cluster.api]\nurl = \"https://api.example/peers\"\nroot = [\"api.pem\"]\n");
	let auth: Config = toml::from_str("[auth]\nurl = \"http://auth.example/\"\nroot = [\"auth.pem\"]\n").unwrap();
	let err = auth.auth.validate(false).unwrap_err().to_string();
	assert!(
		err.contains("--auth-root requires --auth-url with an https:// URL"),
		"{err}"
	);
	let auth =
		settle(toml::from_str::<Config>("[auth]\nurl = \"https://auth.example/\"\nroot = [\"auth.pem\"]\n").unwrap())
			.unwrap();
	auth.auth.validate(false).unwrap();
	let err = settle(toml::from_str::<Config>("[auth]\nroot = [\"auth.pem\"]\n").unwrap())
		.unwrap_err()
		.to_string();
	assert!(
		err.contains("--auth-root requires --auth-url with an https:// URL"),
		"{err}"
	);
	refuse(
		"[connect.websocket]\nenabled = false\ndelay = \"50ms\"\n",
		"invalid [connect.websocket]",
	);
	for alone in [
		"[cluster]\ntoken = \"cluster.jwt\"\n",
		"[cluster]\nnode = \"https://a.example\"\nconnect = [\"https://a.example\"]\ntoken = \"cluster.jwt\"\n",
		"[cluster]\ntoken = \"cluster.jwt\"\n[cluster.lan]\nenabled = true\n",
	] {
		refuse(alone, "--cluster-token requires a peer to dial");
	}
	for peers in [
		"connect = [\"https://b.example\"]\n",
		"api.url = \"https://api.example/peers\"\n",
	] {
		resolve(&format!("[cluster]\ntoken = \"cluster.jwt\"\n{peers}"));
	}

	// Embedders build a cluster without resolving, so it refuses the same.
	let cluster: cluster::Config = toml::from_str("node = \"https://a.example\"\n").expect("parse");
	let stats: crate::stats::Config = toml::from_str("enabled = true\n").expect("parse");
	let err = cluster::Cluster::new(cluster::Options::new(cluster).with_stats(stats))
		.err()
		.expect("an unnamed clustered stats node must be refused")
		.to_string();
	assert!(err.contains("--stats-node"), "{err}");

	// Cluster dials leave from the QUIC listener, so a dial bind beside one is refused.
	for peers in [
		"[cluster]\nconnect = [\"https://b.example\"]\n",
		"[cluster.api]\nurl = \"https://api.example/peers\"\n",
	] {
		refuse(
			&format!("{peers}[connect]\nbind = \"0.0.0.0:0\"\n"),
			"connect.bind does not apply to cluster dials",
		);
		resolve(peers);
		// A stream-only relay has no QUIC listener, so its dials bind their own socket.
		resolve(&format!(
			"[listen.tcp]\nbind = \"127.0.0.1:0\"\n{peers}[connect]\nbind = \"0.0.0.0:0\"\n"
		));
	}

	// A cluster listener admitting clients without a certificate is refused.
	refuse(
		"[cluster.listen]\nbind = \"127.0.0.1:0\"\ncert = \"c.pem\"\nkey = \"k.pem\"\n",
		"needs --cluster-listen-root",
	);

	// The io_uring workers need an explicit bind, whatever the build.
	refuse(
		"[runtime]\nworkers = 1\nio_uring = true\n",
		"runtime.io_uring requires listen.bind",
	);

	// A stand-in with no relay to hand over to would leave the old one serving.
	refuse(
		"[handoff]\nsupervise = true\n",
		"handoff.supervise needs handoff.socket",
	);
	#[cfg(target_os = "linux")]
	{
		// The QUIC port is handed on as a worker group, which the shared listener is not.
		let quic = "[listen]\nbind = \"127.0.0.1:0\"\n";
		let handoff = "[handoff]\nsocket = \"/run/moq-relay/handoff.sock\"\nsupervise = true\n";
		let shared = "[runtime]\nworkers = \"shared\"\n";
		refuse(
			&format!("{quic}{shared}{handoff}"),
			"handoff.socket requires QUIC workers",
		);
		resolve(&format!("{quic}{handoff}"));
		resolve(&format!("{quic}[runtime]\nworkers = 1\n{handoff}"));
		// With no QUIC listener there is no group to hand on.
		resolve(&format!("[listen.tcp]\nbind = \"127.0.0.1:0\"\n{handoff}"));
		// Static and API peers dial from the QUIC port, which is handed on.
		let workers = format!("{quic}[runtime]\nworkers = 1\n{handoff}");
		for peers in [
			"[cluster]\nconnect = [\"https://b.example\"]\n",
			"[cluster.api]\nurl = \"https://api.example/peers\"\n",
		] {
			resolve(&format!("{workers}{peers}"));
			// On the io_uring workers they dial from one socket of their own, which on a
			// fixed port a successor could not bind beside its predecessor.
			#[cfg(uring)]
			{
				let uring = format!("{quic}[runtime]\nworkers = 1\nio_uring = true\n{handoff}");
				refuse(
					&format!("{uring}{peers}[connect]\nbind = \"0.0.0.0:4444\"\n"),
					"cannot hand on the cluster's dial socket",
				);
				resolve(&format!("{uring}{peers}[connect]\nbind = \"0.0.0.0:0\"\n"));
			}
		}
		let quic = workers;
		// A list naming only this relay dials nothing.
		resolve(&format!(
			"{quic}[cluster]\nnode = \"https://a.example\"\nconnect = [\"https://a.example\"]\n[connect]\nbind = \"0.0.0.0:4444\"\n"
		));
		// The cluster listener's socket is in no handed-on group.
		refuse(
			&format!(
				"{quic}[cluster.listen]\nbind = \"127.0.0.1:0\"\ncert = \"c.pem\"\nkey = \"k.pem\"\nroot = \"ca.pem\"\n"
			),
			"cannot hand on --cluster-listen's socket",
		);
	}
	#[cfg(not(target_os = "linux"))]
	refuse(
		"[handoff]\nsocket = \"/run/moq-relay/handoff.sock\"\n",
		"handoff.socket is Linux-only",
	);
}

/// Unset workers settle on what this relay can serve, `auto` does the same, and a
/// count is never replaced.
#[test]
fn auto_workers_settle_on_what_the_relay_serves() {
	use crate::runtime::Workers;

	let workers = |body: &str| resolve(body).runtime.workers;
	let auto = "[runtime]\nworkers = \"auto\"\n";
	let one = Workers::Count(std::num::NonZeroU16::MIN);
	let default = match cfg!(target_os = "linux") {
		true => Workers::Auto,
		false => Workers::Shared,
	};
	for quic in ["", "[listen]\nbind = \"127.0.0.1:0\"\n"] {
		assert_eq!(workers(quic), default, "{quic}");
		assert_eq!(workers(&format!("{quic}{auto}")), Workers::Auto);
	}
	for unserved in [
		"[listen.tcp]\nbind = \"127.0.0.1:0\"\n",
		"[listen]\nbind = \"127.0.0.1:0\"\nlb.id = \"ab\"\n",
	] {
		assert_eq!(workers(unserved), Workers::Shared, "{unserved}");
		assert_eq!(workers(&format!("{unserved}{auto}")), Workers::Shared, "{unserved}");
		assert_eq!(
			workers(&format!("{unserved}[runtime]\nworkers = 1\n")),
			one,
			"{unserved}"
		);
	}
	// io_uring takes `auto`, and is never quietly moved off it.
	#[cfg(uring)]
	{
		let uring = format!("[listen]\nbind = \"127.0.0.1:0\"\n{auto}io_uring = true\n");
		assert_eq!(workers(&uring), Workers::Auto);
	}
}

/// LAN discovery needs a QUIC port and an identity to advertise.
#[cfg(unix)]
#[test]
fn lan_discovery_needs_something_to_advertise() {
	let node = "[cluster]\nnode = \"https://a.example\"\n[cluster.lan]\nenabled = true\n";
	refuse(
		&format!("{node}[listen.unix]\nbind = \"relay.sock\"\n"),
		"needs a QUIC listener",
	);
	refuse("[cluster.lan]\nenabled = true\n", "--cluster-node");
	let workers = format!("{node}[listen.unix]\nbind = \"relay.sock\"\n[runtime]\nworkers = 1\n");
	// Workers serve QUIC on the default address, as the default listener does.
	resolve(&workers);
	resolve(node);

	// A resolver may serve the dialed name with another certificate, so the
	// generated one is not pinned and the node URL is needed again.
	let generated = "[listen.tls]\ngenerate = [\"localhost\"]\n[cluster.lan]\nenabled = true\n";
	let config: Config = toml::from_str(generated).expect("parse");
	let pinned = Builder::from(config.clone()).resolve();
	assert!(pinned.expect("a generated certificate to pin").pins_lan_fingerprint());
	let resolver = Arc::new(rustls::server::ResolvesServerCertUsingSni::new());
	let resolved = Builder::from(config).with_listen_resolver(resolver).resolve();
	let err = resolved.err().expect("nothing to pin").to_string();
	assert!(err.contains("--cluster-node"), "{err}");
}

/// Real relay examples, packaging and test fixtures use the same loader as an embedding CLI.
#[test]
fn repository_configs_load() {
	let manifest =
		std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
	// Only repository inputs belong here; installed clients and build output below
	// test/ can contain unrelated TOML. Git's tracked list also includes new fixtures.
	// Each glob names its files from this crate, so sh/rs/reads.sh finds the read
	// and a new fixture selects this test.
	for area in [
		"../../demo/relay/**/*.toml",
		"../../packaging/**/*.toml",
		"../../test/**/*.toml",
	] {
		let tracked = std::process::Command::new("git")
			.args(["ls-files", "-z", "--", &format!(":(glob){area}")])
			.current_dir(&manifest)
			.output()
			.expect("list repository fixtures");
		assert!(tracked.status.success());
		let tracked = String::from_utf8(tracked.stdout).unwrap();
		let mut checked = 0;
		// test/mesh-replay/ holds mesh topologies and event scripts, not relay configs; the
		// replay writes each relay's config at run time. test/audio-quality/profiles/ holds
		// moq-shaper profiles.
		for name in tracked.split('\0').filter(|name| {
			!name.is_empty() && !name.contains("/test/mesh-replay/") && !name.contains("/test/audio-quality/profiles/")
		}) {
			let path = manifest.join(name);
			if matches!(
				path.file_name().and_then(|name| name.to_str()),
				// `cases.toml` holds test/quic-interop's expected results.
				Some("Cargo.toml" | "rust-toolchain.toml" | "bunfig.toml" | "cases.toml")
			) {
				continue;
			}
			let result = Config::parse([std::ffi::OsString::from("moq-relay"), path.clone().into()]);
			if path.file_name().unwrap() == "smoke-patterns.toml" {
				let error = result.expect_err("the published pattern fixture must be refused");
				assert!(error.to_string().contains("wildcard"), "{}: {error}", path.display());
			} else {
				result.unwrap_or_else(|error| panic!("{}: {error}", path.display()));
			}
			checked += 1;
		}
		assert!(checked > 0, "no relay fixtures found in {area}");
	}
}

/// Stats enabled from the CLI alone build at the producer's default interval:
/// the parser fills a field it skips with its type's zero, not `Default`.
#[tokio::test]
async fn cli_stats_build_without_an_interval() {
	if !clean().isolate() {
		return;
	}

	let args = [
		std::ffi::OsString::from("moq-relay"),
		std::ffi::OsString::from("--stats-enabled"),
	];
	let config = Config::parse(args).expect("config load");
	assert_eq!(config.stats.enabled, Some(true));
	let _ = cluster::Cluster::new(cluster::Options::default().with_stats(config.stats)).expect("stats build");
}

/// An embedder can flatten the relay's whole flag surface into its own CLI.
///
/// This is the reason [`Config`] derives `Args` rather than `Cli`: a `Cli`
/// cannot be flattened, so declaring the program-level parts on it would force
/// every embedder to re-declare the relay's flags and drift on each one added
/// here.
#[test]
fn the_config_can_be_embedded() {
	/// A stand-in for an embedder's command line: the relay's flags plus one of
	/// its own.
	#[derive(usage_rs::Cli, Clone, Debug)]
	#[usage(unknown_flags = "error", args_override_self = false)]
	#[usage(name = "embedder", version = "0")]
	#[usage(settings)]
	struct Embedder {
		#[usage(flatten)]
		relay: Config,

		#[usage(long = "embedder-only")]
		own: Option<String>,
	}

	if !clean().isolate() {
		return;
	}

	// One argv carries both surfaces, which is the whole point: the embedder does
	// not have to split the relay's flags out of its own.
	let parsed = Embedder::parse_from(&[
		std::ffi::OsStr::new("--listen"),
		std::ffi::OsStr::new("[::]:4443"),
		std::ffi::OsStr::new("--embedder-only"),
		std::ffi::OsStr::new("mine"),
	])
	.expect("the relay's flags parse inside an embedder's CLI");

	assert_eq!(parsed.own.as_deref(), Some("mine"));
	assert_eq!(
		parsed.relay.listen.config.bind.map(|bind| bind.to_string()),
		Some("[::]:4443".to_string()),
		"the flattened relay config received its own flag"
	);
}

/// `--help` describes the program, not the type that happens to declare it.
///
/// Usage renders a `Cli`'s doc comment as the about text, so a doc comment
/// written for developers is printed to users verbatim -- rustdoc link syntax
/// and all. Splitting `Config` out put a private wrapper in that position and
/// leaked its implementation notes into `moq-relay --help`; this pins the
/// description so the next edit there cannot.
#[test]
fn the_help_description_is_written_for_users() {
	let root = Cli::spec().root;
	// What `--help` actually prints: usage renders `long_about.or(about)`, and a
	// doc comment with a second paragraph fills `long_about` with the whole thing.
	// Asserting on `about` alone would pass while the extra paragraphs leaked.
	let shown = root.long_about.or(root.about).expect("the CLI describes itself");

	assert_eq!(
		shown,
		"Top-level relay configuration, loadable from CLI arguments, environment variables, or a TOML file."
	);
	// The tell that a developer-facing doc comment reached this surface.
	for leak in ["[`", "implementation detail"] {
		assert!(
			!shown.contains(leak),
			"{leak:?} leaked into the help description: {shown}"
		);
	}
}

/// The relay refuses to start on a `MOQ_*` variable it doesn't read, so a stale
/// name in the NixOS module would stop every NixOS relay; catch it here first.
#[test]
fn the_nixos_module_sets_only_known_variables() {
	let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
		.join("../../nix/modules/moq-relay.nix");
	let module = std::fs::read_to_string(&path).unwrap();
	let registry = crate::settings();

	let mut unknown = Vec::new();
	for (start, _) in module.match_indices("MOQ_") {
		let rest = &module[start..];
		let end = rest
			.find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
			.unwrap_or(rest.len());
		let name = &rest[..end];
		let known = registry
			.props
			.iter()
			.any(|prop| prop.deprecated.is_none() && prop.envs.contains(&name));
		if !known {
			unknown.push(name);
		}
	}
	assert!(
		unknown.is_empty(),
		"{} sets variables moq-relay doesn't read: {unknown:?}",
		path.display()
	);
}

/// An embedder can merge its relay fragment without parsing the binary CLI again.
#[test]
fn merge_into_relay_fragment() {
	if !clean().isolate() {
		return;
	}
	let (parsed, cli) =
		Cli::parse_from_with_settings(&[std::ffi::OsStr::new("--cluster-max-hops"), std::ffi::OsStr::new("9")])
			.unwrap();
	let mut config = parsed.config;
	merge_file(&mut config, &cli, "[cluster]\nmax_hops = 7\n");
	assert_eq!(config.cluster.max_hops, Some(9));
	assert_eq!(config.source("cluster.max_hops"), Some("--cluster-max-hops"));
}

/// `Config::load` traces the whole config, and embedders may format it: neither the
/// resolved-value provenance nor any URL field may print a credential.
#[test]
fn debug_redacts_secrets() {
	if !clean().isolate() {
		return;
	}
	let config = Config::parse([
		"moq-relay",
		"--cluster-connect=https://peer.example/?jwt=SECRET1",
		"--cluster-api-url=https://user:SECRET2@api.example/peers?jwt=SECRET3",
		"--auth-url=https://auth:SECRET4@auth.example/",
		// A key pasted where its file belongs.
		"--cluster-lan-secret=SECRET5",
	])
	.unwrap();
	let debug = format!("{config:?}");
	assert!(!debug.contains("SECRET"), "Debug must not leak a credential: {debug}");
	for host in ["peer.example", "api.example", "auth.example"] {
		assert!(debug.contains(host), "Debug keeps the address {host}: {debug}");
	}
	assert_eq!(config.source("auth.url"), Some("--auth-url"));
}

/// The config is plain data: every setting survives a trip through TOML, and equality sees each.
#[test]
fn configs_compare_and_round_trip() {
	if !clean().isolate() {
		return;
	}
	let config = load(SETTINGS, &[]).unwrap();
	assert_eq!(config, config.clone());
	assert_ne!(config, Config::default());
	// Where a setting came from is not part of its value.
	let mut read: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
	assert_eq!(read.source("connect.timeout"), None);
	assert!(config.source("connect.timeout").is_some());
	assert_eq!(read, config);
	read.cluster.max_hops = Some(9);
	assert_ne!(read, config);
}

/// A custom controller has no TOML form, so a config carrying one refuses a file rather than
/// losing it. [`Builder::with_congestion_control`] is where it goes.
#[test]
fn a_custom_controller_in_the_config_refuses_a_file() {
	if !clean().isolate() {
		return;
	}
	let (parsed, cli) = Cli::parse_from_with_settings(&[] as &[&std::ffi::OsStr]).unwrap();
	let mut config = parsed.config;
	config.quic.congestion_control = Some(moq_tokio::quic::CongestionControl::Custom(Arc::new(kongest::Unlimited)));
	let value = toml::Value::Table(Default::default());
	let file = moq_tokio::cli::FileSource {
		path: std::path::Path::new("relay.toml"),
		value: &value,
	};
	let env = usage_rs::config::EnvLayer::from_process();
	let err = config.merge_into(&cli, &env, Some(file)).unwrap_err().to_string();
	assert!(err.contains("Builder::with_congestion_control"), "{err}");
}

/// The tier limit follows CLI > file > the embedder's registry > 64, and every tier up to it
/// is admitted.
#[test]
fn stats_max_tiers_sets_the_registry_limit() {
	use moq_net::{Path, stats::Tier};
	if !clean().isolate() {
		return;
	}
	// The number of tiers a cluster built from `config` admits, trying up to 200.
	let admitted_by = |config: Config, registry| {
		let mut options = cluster::Options::default().with_stats(config.stats);
		options.stats_registry = registry;
		let (cluster, _driver) = cluster::Cluster::new(options).unwrap();
		(0..200)
			.filter(|i| {
				let tier = Tier::new(Path::new(&format!("tier-{i}")).unwrap());
				cluster.stats.try_tier(tier).is_some()
			})
			.count()
	};
	let admitted = |config| admitted_by(config, Default::default());
	let full = "[stats]\nmode = \"full\"\n";
	let file = "[stats]\nmode = \"full\"\nmax_tiers = 100\n";
	assert_eq!(admitted(load(full, &[]).unwrap()), 64);
	assert_eq!(admitted(load(file, &[]).unwrap()), 100);
	assert_eq!(admitted(load(file, &["--stats-max-tiers", "80"]).unwrap()), 80);

	let mut embedded = load(full, &[]).unwrap();
	let mut registry = moq_net::stats::Config::default();
	registry.max_tiers = 7;
	assert_eq!(admitted_by(embedded.clone(), registry.clone()), 7);
	embedded.stats.max_tiers = Some(9);
	assert_eq!(admitted_by(embedded, registry), 9);

	for invalid in ["-1", "many", "99999999999999999999"] {
		assert!(
			load(full, &[&format!("--stats-max-tiers={invalid}")]).is_err(),
			"{invalid}"
		);
	}
	assert!(load("[stats]\nmax_tiers = -1\n", &[]).is_err());
}

#[test]
fn stats_observer_requires_full_mode() {
	for mode in [crate::stats::Mode::Off, crate::stats::Mode::Aggregate] {
		let mut config = Config::default();
		config.stats.mode = Some(mode);
		let mut options = cluster::Options::default().with_stats(config.stats.clone());
		let observer = moq_stats::produce::Observer::new(|_| {});
		options.stats_observer = Some(observer.clone());
		let resolved = Builder::from(config).with_stats_observer(observer).resolve();
		for error in [resolved.err(), cluster::Cluster::new(options).err()] {
			let error = error.expect("unsupported mode").to_string();
			assert!(error.contains("stats observer requires stats.mode=full"), "{error}");
		}
	}
}

/// The entry cap follows CLI > file > the embedder's registry > 256, and reaches the registry.
#[tokio::test(start_paused = true)]
async fn stats_max_entries_per_prefix_sets_the_registry_limit() {
	if !clean().isolate() {
		return;
	}
	// The rows a cluster built from `config` counts 300 broadcasts in one room on.
	let rows = |config: Config, registry| {
		let mut options = cluster::Options::default().with_stats(config.stats);
		options.stats_registry = registry;
		let (cluster, _driver) = cluster::Cluster::new(options).unwrap();
		let session = cluster
			.stats
			.tier(Default::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::empty()));
		let origin = cluster.origin.clone().with_stats(session);
		let _routes: Vec<_> = (0..300)
			.map(|i| origin.route(format!("room/{i}"), Default::default()).unwrap())
			.collect();
		let mut report = moq_net::stats::Report::default();
		cluster.stats.report(&mut report, kio::clock::now());
		// Beside the room's own, which counts the rest.
		report.traffic.len() - 1
	};
	let full = "[stats]\nmode = \"full\"\n";
	let file = "[stats]\nmode = \"full\"\nmax_entries_per_prefix = 100\n";
	assert_eq!(rows(load(full, &[]).unwrap(), Default::default()), 256);
	assert_eq!(rows(load(file, &[]).unwrap(), Default::default()), 100);
	let flag = load(file, &["--stats-max-entries-per-prefix=0"]).unwrap();
	assert_eq!(rows(flag, Default::default()), 0);
	let registry = moq_net::stats::Config::default().with_max_entries_per_prefix(7);
	assert_eq!(rows(load(full, &[]).unwrap(), registry), 7);
}
