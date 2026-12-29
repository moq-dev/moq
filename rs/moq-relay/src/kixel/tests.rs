use super::*;
use crate::Config as RelayConfig;

fn parse(toml: &str, flags: &[&str]) -> anyhow::Result<Config> {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("relay.toml");
	std::fs::write(&path, toml).unwrap();
	let mut args = vec![std::ffi::OsString::from("moq-relay"), path.into()];
	args.extend(flags.iter().map(Into::into));
	Ok(RelayConfig::parse(args)?.kixel)
}

/// A flag overrides the file, which overrides the defaults, and metadata comes from the file.
#[test]
fn settings_merge() {
	if !test_env::Env::without(&[
		"MOQ_KIXEL",
		"MOQ_KIXEL_CLIENT_TUNNELS",
		"MOQ_KIXEL_CLIENT_FLOWS",
		"MOQ_KIXEL_PEER_BUFFER",
	])
	.isolate()
	{
		return;
	}
	let config = parse("", &[]).unwrap();
	assert!(!config.enabled());
	assert_eq!((config.client.tunnels, config.peer.tunnels), (128, 1024));
	assert_eq!((config.client.flows, config.peer.flows), (128, 1024));
	assert!(config.listen(1 << 20, NonZeroU64::MIN).unwrap().is_none());

	let file = "[kixel]\nenabled = true\nmetadata = { user = \"relay\" }\n\
		[kixel.client]\ntunnels = 5\nflows = 6\n[kixel.peer]\nbuffer = \"1KiB\"\n";
	let config = parse(file, &["--kixel-client-tunnels", "7"]).unwrap();
	assert!(config.enabled());
	let resolved = config.resolve().unwrap();
	let (client, peer) = (resolved.client, resolved.peer);
	assert_eq!((client.tunnels.tunnels, client.tunnels.buffer), (7, 64 << 10));
	assert_eq!((client.flows.flows, client.flows.buffer), (6, 64 << 10));
	assert_eq!((peer.tunnels.tunnels, peer.tunnels.buffer), (1024, 1 << 10));
	assert_eq!((peer.flows.flows, peer.flows.buffer), (1024, 1 << 10));
	assert_eq!(resolved.metadata.get("user"), Some("relay"));

	assert_eq!((config.client.pushes, config.peer.pushes), (1024, 8192));
	let file = "[kixel.client]\npushes = 3\n[kixel.peer]\npush_groups = 4\npush_buffer = \"2KiB\"\n";
	let resolved = parse(file, &["--kixel-peer-pushes", "9"]).unwrap().resolve().unwrap();
	assert_eq!((resolved.client.push.publishes, resolved.client.push.groups), (3, 1024));
	let peer = resolved.peer.push;
	assert_eq!((peer.publishes, peer.groups, peer.bytes), (9, 4, 2 << 10));

	assert!(parse("", &["--kixel"]).unwrap().enabled());
	assert!(
		!parse("[kixel]\nenabled = true\n", &["--kixel=false"])
			.unwrap()
			.enabled()
	);
}

/// What no tunnel could run with is refused before anything is bound, on or off.
#[test]
fn unusable_settings_are_refused() {
	let long = "x".repeat(4097);
	for (body, says) in [
		("metadata = { user = \"relay\" }", "requires --kixel"),
		("enabled = true\nmetadata = { \"\" = \"x\" }", "[kixel.metadata]"),
		("enabled = true\nmetadata = { user = \"a\\nb\" }", "[kixel.metadata]"),
		(
			&format!("enabled = true\nmetadata = {{ user = \"{long}\" }}"),
			"[kixel.metadata]",
		),
		("client = { buffer = 0 }", "kixel.client.buffer"),
		("peer = { buffer = \"none\" }", "kixel.peer.buffer"),
		("client = { push_buffer = 0 }", "kixel.client.push_buffer"),
	] {
		let config: RelayConfig = toml::from_str(&format!("[kixel]\n{body}\n")).unwrap();
		let err = format!("{:#}", config.kixel.check().unwrap_err());
		assert!(err.contains(says), "{body}: {err}");
	}
	assert!(toml::from_str::<RelayConfig>("[kixel]\ntunnels = 1\n").is_err());
}

/// A link its peer closes has the relay's own drain grace, whichever kind of peer it is.
#[test]
fn a_link_drains_for_as_long_as_the_relay() {
	let config = Config {
		enabled: Some(true),
		..Default::default()
	};
	let grace = Duration::from_secs(3);
	let (tunnels, _routing) = Tunnels::new(&config, NodeId::new(1).unwrap(), grace, None)
		.unwrap()
		.unwrap();
	for limits in [tunnels.resolved.client, tunnels.resolved.peer] {
		assert_eq!(limits.tunnels.drain_timeout, grace);
	}
}

/// A listener learns whether it took a client or a peer only after it opened the window, so each
/// tunnel gets what the smaller allows, however many are left unread.
#[test]
fn a_tunnel_opens_with_its_share_of_the_connection() {
	let resolved = Config::default().resolve().unwrap();
	let window = |client: u64, peer: u64| {
		let config = resolved.listen(client, NonZeroU64::new(peer).unwrap());
		config.initial_window.unwrap().get()
	};
	assert_eq!(window(4 << 20, 64 << 20), 8 << 10);
	assert_eq!(window(64 << 20, 4 << 20), 1 << 10);
	assert_eq!(window(0, 1), 1);
}

/// A link starts at its grant's root, and only another relay's is not local.
#[test]
fn a_link_is_confined_as_its_grant_says() {
	let config = Config {
		enabled: Some(true),
		..Default::default()
	};
	let node = NodeId::new(1).unwrap();
	let (tunnels, _routing) = Tunnels::new(&config, node, Duration::ZERO, None).unwrap().unwrap();
	for (link, local, upstream) in [
		(Some(moq_auth::Link::Peer), false, false),
		(Some(moq_auth::Link::Upstream), false, true),
		(None, true, false),
	] {
		for (path, root) in [("/", ""), ("/room", "room")] {
			let mut grant = moq_auth::Grant::new(moq_net::Prefixes::new(), moq_net::Prefixes::new());
			grant.dial = moq_net::Prefixes::all();
			grant.link = link;
			let lease = auth::Lease::new(path, moq_auth::lease::Consumer::fixed(grant)).unwrap();
			let carried = tunnels.admitted(&lease);
			for attach in [carried.tunnels.attach, carried.datagrams.attach, carried.push.attach] {
				let got = (attach.root.as_str(), attach.local, attach.upstream);
				assert_eq!(got, (root, local, upstream), "{link:?} at {path}");
			}
		}
	}
}

/// The most a grant may say of a connection is the most a dial may, so nothing an auth server says
/// is lost on the way.
#[test]
fn a_dial_says_all_a_grant_may() {
	let full = |bytes: usize| -> BTreeMap<String, String> {
		let entry = |i: usize| (format!("{i:02}"), "é".repeat(31));
		let mut metadata: BTreeMap<_, _> = (0..64).map(entry).collect();
		let used: usize = metadata.iter().map(|(key, value)| key.len() + value.len()).sum();
		metadata.get_mut("00").unwrap().push_str(&"x".repeat(bytes - used));
		metadata
	};
	let lease = |metadata| {
		let mut grant = moq_auth::Grant::new(moq_net::Prefixes::new(), moq_net::Prefixes::new());
		grant.dial = moq_net::Prefixes::all();
		grant.metadata = metadata;
		auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant))
	};
	let lease_full = lease(full(4096)).unwrap();
	let said = said(lease_full.metadata().dialed("").unwrap()).unwrap();
	assert!(
		said.iter()
			.eq(full(4096).iter().map(|(key, value)| (key.as_str(), value.as_str())))
	);

	assert!(lease(full(4097)).is_err());
	assert!(stream::Metadata::new(full(4097)).is_err());
}
