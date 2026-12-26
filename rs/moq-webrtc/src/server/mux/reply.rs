use super::*;
use crate::ice::{Agent, Socket};
use kio::clock::Instant;

#[tokio::test]
async fn wildcard_replies_from_each_reached_ip() {
	for bind in ["0.0.0.0:0", "[::]:0"] {
		let mux = Mux::bind(
			bind.parse().unwrap(),
			&["127.0.0.1:0".parse().unwrap(), "127.0.0.2:0".parse().unwrap()],
		)
		.await
		.unwrap();
		let (creds, inbound, _registration) = mux.register(None, None).unwrap();
		let now = Instant::now().into_std();
		let mut rtc = crate::session::rtc_config()
			.set_local_ice_credentials(creds.clone())
			.build(now);
		for &local in mux.candidates() {
			rtc.add_local_candidate(str0m::Candidate::host(local, "udp").unwrap());
		}
		let mut remote = IceCreds::new();
		remote.ufrag = "peer".into();
		let mut offerer = crate::session::rtc_config()
			.set_local_ice_credentials(remote)
			.build(now);
		let mut api = offerer.sdp_api();
		api.add_media(
			str0m::media::MediaKind::Audio,
			str0m::media::Direction::RecvOnly,
			None,
			None,
			None,
		);
		let (offer, _) = api.apply().unwrap();
		rtc.sdp_api().accept_offer(offer).unwrap();
		let socket = Socket::new(mux.socket(), mux.candidates().to_vec(), inbound).unwrap();
		let mut agent = Agent::new(rtc, socket).unwrap();
		let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let mut buf = [0; 1500];
		// .3 exercises a forwarded address that is absent from the SDP.
		for last in [2, 1, 3] {
			let dst = SocketAddr::from(([127, 0, 0, last], mux.local_addr().port()));
			let request = tests::binding_request(&creds);
			let id = StunMessage::parse(&request).unwrap().trans_id();
			peer.send_to(&request, dst).await.unwrap();
			loop {
				tokio::select! {
					event = agent.next() => { event.unwrap(); }
					res = peer.recv_from(&mut buf) => {
						let (len, src) = res.unwrap();
						if let Ok(msg) = StunMessage::parse(&buf[..len]) && msg.trans_id() == id {
							assert!(msg.is_successful_binding_response());
							assert_eq!(src, dst, "bound to {bind}");
							break;
						}
					}
				}
			}
		}
	}
}
