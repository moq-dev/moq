use str0m::media::Direction;

use super::*;
use crate::peer::{self, Net};

/// Accept an encoder's offer of one Opus track for `broadcast`.
async fn publish(
	server: &Server,
	origin: &moq_net::origin::Producer,
	broadcast: &'static str,
	rate: Option<moq_net::bandwidth::Limit>,
) -> Response {
	let offer = peer::absent(Direction::SendOnly).to_sdp_string();
	let mut request = Request::new(origin, moq_net::Path::from_static(broadcast), &offer);
	request.rate = rate;
	accept(server, request).await.unwrap()
}

/// A capped session's answer bounds the encoder at nine tenths of the cap with TIAS, in
/// a description str0m still parses, and an uncapped one carries no bandwidth line.
#[kio::test]
async fn a_capped_answer_carries_tias() {
	let net = Net::new().await;
	let origin = moq_tokio::origin::spawn();
	let cap = moq_net::bandwidth::Cap::new(moq_net::bandwidth::Rate::from_mbps(1));
	let rate = Some(moq_net::bandwidth::Limit::new(cap));
	let capped = publish(&net.server, &origin, "live/capped", rate).await;
	assert!(capped.answer.contains("\r\nb=TIAS:900000\r\n"), "{}", capped.answer);
	str0m::change::SdpAnswer::from_sdp_string(&capped.answer).expect("str0m parses the capped answer");

	let uncapped = publish(&net.server, &origin, "live/uncapped", None).await;
	assert!(!uncapped.answer.contains("\r\nb="), "{}", uncapped.answer);
}

/// An advertised address reaches the answer as given, its port included, so a NAT can
/// forward another public port to the bound one; a port of 0 takes the bound port.
#[tokio::test]
async fn an_advertised_candidate_keeps_its_port() {
	kio::clock::host_time(); // real sockets
	let config = crate::server::Config {
		ice_candidates: vec!["203.0.113.1:5000".parse().unwrap(), "[2001:db8::1]:0".parse().unwrap()],
		..Default::default()
	};
	let server = Server::bind("127.0.0.1:0".parse().unwrap(), config).await.unwrap();
	let bound = server.local_addr().port();
	let origin = moq_tokio::origin::spawn();
	let response = publish(&server, &origin, "live/nat", None).await;

	let hosts: Vec<_> = response
		.answer
		.lines()
		.filter(|line| line.starts_with("a=candidate:"))
		.map(|line| line.split(' ').skip(4).take(2).collect::<Vec<_>>().join(" "))
		.collect();
	assert_eq!(hosts, ["203.0.113.1 5000".to_string(), format!("2001:db8::1 {bound}")]);
}

/// An encoder reconnecting to the same broadcast while its stale session is still
/// open restarts the broadcast at once: each offer is its own identity, so a fresh
/// request reaches the reconnect, while the stale viewer stays on the old one until
/// it leaves.
#[kio::test]
async fn a_reconnect_replaces_the_stale_session() {
	let net = Net::new().await;
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let _stale_session = publish(&net.server, &origin, "live/cam0", None).await;
	let stale = consumer.request("live/cam0", None).await.unwrap();
	let mut catalog = stale
		.track(hang::Catalog::DEFAULT_NAME)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();

	let _fresh_session = publish(&net.server, &origin, "live/cam0", None).await;
	let stale_viewer = kio::clock::timeout(std::time::Duration::from_secs(10), async {
		loop {
			match catalog.recv_group().await {
				Ok(Some(_)) => continue,
				other => return other.map(|_| ()),
			}
		}
	})
	.await;
	assert!(stale_viewer.is_err(), "the stale viewer ended: {stale_viewer:?}");
	let fresh = consumer.request("live/cam0", None).await.unwrap();
	assert!(!fresh.is_clone(&stale), "viewers reach the reconnected session");
}
