use super::*;

/// A parser wrapping the group, since it derives `Args`.
#[derive(usage_rs::Cli)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(settings)]
struct Cli {
	#[usage(flatten)]
	routing: Routing,
}

fn routing_from<const N: usize>(args: [&str; N]) -> Routing {
	Cli::parse_from(&args.map(std::ffi::OsStr::new)).unwrap().routing
}

/// The relay traces its whole config, so an inline key never reaches a `Debug`.
#[test]
fn debug_redacts_an_inline_key() {
	let key = "00".repeat(32);
	let forward = Forward {
		key: Some(key.clone().into()),
		..Default::default()
	};
	assert!(!format!("{forward:?}").contains(&key));
}

/// Every released spelling keeps parsing, so the process can name its replacement rather than
/// leave Usage reporting an unexpected argument. None of them configure anything.
#[test]
fn released_spellings_are_reported_not_applied() {
	let routing = routing_from([
		"--server-preferred-v4",
		"192.0.2.1:443",
		"--server-preferred-v6",
		"[2001:db8::1]:443",
		"--server-quic-lb-id",
		"ab",
		"--server-quic-lb-nonce",
		"8",
		"--listen-quic-lb-id",
		"cd",
		"--listen-quic-lb-nonce",
		"9",
	]);
	assert_eq!(routing.preferred_v4, None);
	assert_eq!(routing.preferred_v6, None);
	assert!(routing.lb.id.is_none());
	assert!(routing.lb.nonce.is_none());

	let reported = routing.deprecated().to_string();
	for line in [
		"--server-preferred-v4 / MOQ_SERVER_PREFERRED_V4 -> --listen-preferred-v4 / MOQ_LISTEN_PREFERRED_V4",
		"--server-preferred-v6 / MOQ_SERVER_PREFERRED_V6 -> --listen-preferred-v6 / MOQ_LISTEN_PREFERRED_V6",
		"--server-quic-lb-id / MOQ_SERVER_QUIC_LB_ID -> --listen-lb-id / MOQ_LISTEN_LB_ID",
		"--server-quic-lb-nonce / MOQ_SERVER_QUIC_LB_NONCE -> --listen-lb-nonce / MOQ_LISTEN_LB_NONCE",
		"--listen-quic-lb-id / MOQ_LISTEN_QUIC_LB_ID -> --listen-lb-id / MOQ_LISTEN_LB_ID",
		"--listen-quic-lb-nonce / MOQ_LISTEN_QUIC_LB_NONCE -> --listen-lb-nonce / MOQ_LISTEN_LB_NONCE",
	] {
		assert!(reported.contains(line), "missing {line:?} from {reported}");
	}
}

/// A stream-only server refuses each setting rather than ignoring it, and accepts them once
/// QUIC lives elsewhere.
#[tokio::test]
async fn stream_only_refuses_every_setting() {
	type Set = fn(&mut Routing);
	let cases: [(&str, Set); 3] = [
		("--listen-preferred-v4", |r| {
			r.preferred_v4 = Some("192.0.2.1:443".parse().unwrap())
		}),
		("--listen-preferred-v6", |r| {
			r.preferred_v6 = Some("[2001:db8::1]:443".parse().unwrap())
		}),
		("--listen-lb-id", |r| r.lb.id = Some("ab".parse().unwrap())),
	];
	for (name, set) in cases {
		let stream_only = || {
			let mut config = crate::server::Config::default();
			config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
			set(&mut config.routing);
			config
		};
		match stream_only().init() {
			Err(crate::Error::NoBackend(reason)) => assert!(reason.starts_with(name), "{name}: {reason}"),
			Err(err) => panic!("{name}: {err}"),
			Ok(_) => panic!("{name} was ignored"),
		}
		stream_only().init_streams().expect("streams beside worker-owned QUIC");
	}
}

#[test]
fn cli_load_balancer_survives_the_merge_round_trip() {
	let routing = routing_from(["--listen-lb-id", "ab", "--listen-lb-nonce", "9"]);
	let encoded = toml::Value::try_from(routing).expect("serialize");
	let decoded: Routing = encoded.try_into().expect("deserialize");
	assert_eq!(
		decoded.load_balancer(),
		Some(crate::quic::LoadBalancer {
			id: "ab".parse().unwrap(),
			nonce: 9,
			forward: None,
		})
	);
}

#[test]
fn quic_lb_nonce_without_id_refuses_to_start() {
	let routing: Routing = toml::from_str("[lb]\nnonce = 8").unwrap();
	assert!(
		matches!(routing.validate(), Err(crate::Error::NoBackend(reason)) if reason.contains("requires --listen-lb-id"))
	);
}

#[test]
fn removed_load_balancer_paths_are_refused() {
	for body in [
		"lb_id = \"ab\"",
		"lb_nonce = 8",
		"__cli_lb_id = \"ab\"",
		"load_balancer = { id = \"ab\", nonce = 8 }",
	] {
		assert!(toml::from_str::<Routing>(body).is_err(), "{body}");
	}
}

/// Programmatic configuration keeps the QUIC-LB id and nonce paired.
#[test]
fn load_balancer_is_a_single_typed_value() {
	assert_eq!(Routing::default().load_balancer(), None);

	let routing: Routing = toml::from_str(
		r#"
[lb]
id = "ab"
nonce = 8

[lb.forward]
bind = "10.0.0.1:4443"
key = "forward.key"
peers = "peers.toml"
"#,
	)
	.unwrap();
	assert_eq!(
		routing.load_balancer(),
		Some(crate::quic::LoadBalancer {
			id: "ab".parse().unwrap(),
			nonce: 8,
			forward: Some(crate::quic::Forward {
				bind: "10.0.0.1:4443".parse().unwrap(),
				key: "forward.key".into(),
				peers: "peers.toml".into(),
			}),
		})
	);
}

/// Forwarding needs a server ID and all three of its settings, and a bind its peers can name.
#[test]
fn quic_lb_forward_refuses_a_partial_config() {
	let complete = "[lb]\nid = \"ab\"\n[lb.forward]\nbind = \"10.0.0.1:4443\"\nkey = \"k\"\npeers = \"p\"\n";
	let routing: Routing = toml::from_str(complete).unwrap();
	routing.validate().expect("complete");

	for (body, needle) in [
		(complete.replace("id = \"ab\"\n", ""), "requires --listen-lb-id"),
		(
			complete.replace("bind = \"10.0.0.1:4443\"\n", ""),
			"requires --listen-lb-forward-bind",
		),
		(
			complete.replace("key = \"k\"\n", ""),
			"requires --listen-lb-forward-key",
		),
		(
			complete.replace("peers = \"p\"\n", ""),
			"requires --listen-lb-forward-peers",
		),
		(complete.replace("10.0.0.1", "0.0.0.0"), "needs a specific IP"),
	] {
		let routing: Routing = toml::from_str(&body).unwrap();
		match routing.validate() {
			Err(crate::Error::NoBackend(reason)) => assert!(reason.contains(needle), "{body}: {reason}"),
			other => panic!("{body}: {other:?}"),
		}
	}
}
