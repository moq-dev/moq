use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::oneshot;

use super::*;
use crate::KeySize;
use crate::libsrt::{cases, listening, receive, receive_peer, receiver, send, sender, unused_addr};

/// Parse the advertised key length and KM response key length from an SRT HSv5 conclusion response.
fn conclusion_key_lens(datagram: &[u8]) -> Option<(usize, usize)> {
	// Control packet (bit 15 set), type 0 (Handshake), 64-byte fixed header + extensions.
	if datagram.len() < 64 || u16::from_be_bytes([datagram[0], datagram[1]]) != 0x8000 {
		return None;
	}
	let version = u32::from_be_bytes(datagram[16..20].try_into().ok()?);
	let shake_type = i32::from_be_bytes(datagram[36..40].try_into().ok()?);
	if version != 5 || shake_type != -1 {
		return None;
	}
	let header_key_len = usize::from(u16::from_be_bytes([datagram[20], datagram[21]])) << 3;
	let mut ext = &datagram[64..];
	while ext.len() >= 4 {
		let kind = u16::from_be_bytes([ext[0], ext[1]]);
		let len = usize::from(u16::from_be_bytes([ext[2], ext[3]])) * 4;
		if kind == 0 || ext.len() < 4 + len {
			break;
		}
		let body = &ext[4..4 + len];
		// SRT_CMD_KMRSP (4): byte 15 holds Klen/4.
		if kind == 4 && body.len() >= 16 {
			return Some((header_key_len, usize::from(body[15]) * 4));
		}
		ext = &ext[4 + len..];
	}
	None
}

/// Forward UDP traffic between the caller and `listener`, capturing the first HSv5 KMRSP key sizes
/// echoed by the remote libsrt listener.
async fn key_size_tap(
	listener: SocketAddr,
) -> (
	SocketAddr,
	oneshot::Receiver<(usize, usize)>,
	tokio::task::JoinHandle<()>,
) {
	let front = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let back = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	back.connect(listener).await.unwrap();
	let addr = front.local_addr().unwrap();
	let (tx, rx) = oneshot::channel();
	let task = tokio::spawn(async move {
		let mut tx = Some(tx);
		let mut caller = None;
		let (mut up, mut down) = ([0u8; 2048], [0u8; 2048]);
		loop {
			tokio::select! {
				Ok((len, from)) = front.recv_from(&mut up) => {
					caller = Some(from);
					let _ = back.send(&up[..len]).await;
				}
				Ok(len) = back.recv(&mut down) => {
					if tx.is_some()
						&& let Some(lens) = conclusion_key_lens(&down[..len])
						&& let Some(tx) = tx.take()
					{
						let _ = tx.send(lens);
					}
					if let Some(caller) = caller {
						let _ = front.send_to(&down[..len], caller).await;
					}
				}
			}
		}
	});
	(addr, rx, task)
}

#[tokio::test]
async fn call_ffmpeg() {
	kio::clock::host_time();
	for (remote, key, rejection) in cases("passphrase=shared-secret&pbkeylen=16") {
		let (addr, mut peer) = listening(unused_addr(), async |addr| sender(addr, "listener", remote).await).await;
		let client = Client::new(addr, "live", Config::default()).unwrap();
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

/// Another process can take FFmpeg's port before it binds, which moves it to another one.
#[tokio::test]
async fn call_ffmpeg_whose_port_was_taken() {
	kio::clock::host_time();
	let taken = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let first = taken.local_addr().unwrap();
	let (addr, mut peer) = listening(first, async |addr| sender(addr, "listener", "").await).await;
	assert_ne!(addr, first);
	let client = Client::new(addr, "live", Config::default()).unwrap();
	receive(client.call(Mode::Request, None).await.unwrap()).await;
	peer.kill().await.unwrap();
}

#[tokio::test]
async fn call_ffmpeg_key_sizes() {
	kio::clock::host_time();
	for (key_size, expected_len) in [(KeySize::Aes192, 24usize), (KeySize::Aes256, 32usize)] {
		let mut encryption = crate::Encryption::new("shared-secret".parse().unwrap());
		encryption.key_size = key_size;
		let remote = format!("passphrase=shared-secret&pbkeylen={expected_len}");

		// Pull (m=request): libsrt listener sends encrypted data to our caller.
		{
			let (listener, mut peer) =
				listening(unused_addr(), async |addr| sender(addr, "listener", &remote).await).await;
			let (tap_addr, negotiated, tap) = key_size_tap(listener).await;
			let client = Client::new(tap_addr, "live", Config::default()).unwrap();
			let socket = client.call(Mode::Request, Some(&encryption)).await.unwrap();
			let (header_len, km_len) = kio::clock::timeout(Duration::from_secs(3), negotiated)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(header_len, expected_len, "pull header key length for {key_size:?}");
			assert_eq!(km_len, expected_len, "pull KM key length for {key_size:?}");
			receive(socket).await;
			peer.kill().await.unwrap();
			tap.abort();
		}

		// Push (m=publish): our caller sends encrypted data to the libsrt listener.
		{
			let (listener, mut peer) = listening(unused_addr(), async |addr| receiver(addr, "listener", &remote)).await;
			let (tap_addr, negotiated, tap) = key_size_tap(listener).await;
			let client = Client::new(tap_addr, "live", Config::default()).unwrap();
			let mut socket = client.call(Mode::Publish, Some(&encryption)).await.unwrap();
			let (header_len, km_len) = kio::clock::timeout(Duration::from_secs(3), negotiated)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(header_len, expected_len, "push header key length for {key_size:?}");
			assert_eq!(km_len, expected_len, "push KM key length for {key_size:?}");
			send(&mut socket).await;
			receive_peer(&mut peer).await;
			drop(socket);
			peer.kill().await.unwrap();
			tap.abort();
		}
	}
}
