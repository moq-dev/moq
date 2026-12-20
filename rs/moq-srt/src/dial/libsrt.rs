use super::*;
use crate::libsrt::{cases, receive, sender};

#[tokio::test]
async fn call_ffmpeg() {
	kio::clock::host_time();
	for (remote, key, rejection) in cases("passphrase=shared-secret&pbkeylen=16") {
		// FFmpeg needs a concrete port. SRT retransmits the induction while it starts.
		let addr = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
		let client = Client::new(addr, "live", Config::default()).unwrap();
		let mut peer = sender(addr, "listener", remote).await;
		let encryption = key.map(crate::Encryption::new);
		let result = client.call(Mode::Request, encryption.as_ref()).await;
		if rejection.is_none() {
			receive(result.unwrap()).await;
		} else {
			let Err(crate::Error::Io(err)) = result else {
				panic!("expected a refused call")
			};
			assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused, "{remote}: {err}");
		}
		peer.kill().await.unwrap();
	}
}
