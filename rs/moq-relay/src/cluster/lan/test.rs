use super::*;
use crate::cluster::LanConfig;

/// What discovery reports for a relay advertising `node`.
fn found(adverts: &mut Adverts, node: &str, credential: &str) -> DialCommand {
	let peer = moq_tokio::mdns::Peer::for_test(node.parse().unwrap(), None, credential);
	let target = DialTarget::from_lan_peer(&peer, &LanConfig::default()).unwrap();
	adverts.found(node.to_string(), target)
}

/// The credential a command dials with, or `None` when it ends the dial.
fn dialed(command: Option<DialCommand>) -> Option<String> {
	match command.expect("a command") {
		DialCommand::Found(target) => Some(target.url.path().rsplit('/').next().unwrap().to_string()),
		DialCommand::Lost(key) => {
			assert_eq!(key, PeerKey::canonicalize("https://relay.example/"));
			None
		}
		_ => panic!("not a LAN command"),
	}
}

/// Withdrawing one spelling of a relay's URL leaves the dial to it, as the spelling still
/// advertised says, and only the last one ends it.
#[test]
fn a_withdrawn_spelling_leaves_the_peer_dialed() {
	for other in [
		"https://RELAY.example/",
		"https://relay.example//",
		"https://relay.example/?cost=5",
	] {
		let mut adverts = Adverts::default();
		let node = "https://relay.example/";
		found(&mut adverts, node, "real");
		assert_eq!(
			dialed(Some(found(&mut adverts, other, "other"))).as_deref(),
			Some("other")
		);
		assert_eq!(dialed(adverts.lost(other)).as_deref(), Some("real"), "{other}");

		// A restart that respells the node outlives the advertisement it replaced.
		found(&mut adverts, other, "restarted");
		assert_eq!(dialed(adverts.lost(node)).as_deref(), Some("restarted"), "{other}");
		assert_eq!(dialed(adverts.lost(other)), None);
		assert!(adverts.0.is_empty());
	}
}

/// A peer this node leaves to dial it has no dial to end, whatever else spells its key.
#[test]
fn an_undialed_spelling_ends_nothing() {
	let mut adverts = Adverts::default();
	found(&mut adverts, "https://relay.example/", "real");
	assert!(adverts.lost("https://RELAY.example/").is_none());
	assert_eq!(adverts.0.len(), 1);
}
