//! FFmpeg copies a single data packet through libsrt, keeping stdin open until delivery.
use crate::srt::Connection;
use bytes::Bytes;
use std::{net::SocketAddr, process::Stdio, time::Duration};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::UdpSocket,
	process::{Child, Command},
};

use crate::{Encryption, Refused};

#[cfg(test)]
mod test;

fn address_in_use(log: &str) -> bool {
	log.contains("Address already in use")
		|| log.contains("Error number -10048 occurred")
		|| log.contains("WSAEADDRINUSE")
}

/// Run valid calls last to verify the listener survives every refusal.
pub fn cases(explicit: &'static str) -> impl Iterator<Item = (&'static str, Option<Encryption>, Option<Refused>)> {
	let key = Encryption::new("shared-secret".parse().unwrap());
	[
		("passphrase=wrong-secret", Some(key.clone()), Some(Refused::Passphrase)),
		("", Some(key.clone()), Some(Refused::Unencrypted)),
		("passphrase=shared-secret", None, Some(Refused::Encrypted)),
		("passphrase=shared-secret", Some(key.clone()), None),
		(explicit, Some(key), None),
	]
	.into_iter()
}

const DATA: &[u8] = &[0x47; 1316];

/// A loopback port that was free just now, which another process can still take.
pub fn unused_addr() -> SocketAddr {
	std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap()
}

/// Start an FFmpeg listener on `addr`, or on another port if that one is taken, and return
/// where it listens once it answers.
///
/// FFmpeg refuses port 0 and takes no bound socket, so nothing can hold a port for it.
pub async fn listening(mut addr: SocketAddr, start: impl AsyncFn(SocketAddr) -> Child) -> (SocketAddr, Child) {
	// Only a hang reaches the timeout.
	kio::clock::timeout(Duration::from_secs(10), async {
		loop {
			let mut peer = start(addr).await;
			let mut stderr = peer.stderr.take().unwrap();
			let mut log = String::new();
			tokio::select! {
				_ = answers(addr) => {
					tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::stderr()).await });
					return (addr, peer);
				}
				// Ends when FFmpeg exits. `Child::wait` would also close the stdin it reads from.
				read = stderr.read_to_string(&mut log) => {
					read.unwrap();
					assert!(address_in_use(&log), "FFmpeg exited: {log}");
					addr = unused_addr();
				}
			}
		}
	})
	.await
	.expect("FFmpeg never listened")
}

/// Wait for an SRT listener on `addr` to answer an induction, which leaves no state on it.
async fn answers(addr: SocketAddr) {
	let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	socket.connect(addr).await.unwrap();
	let dial = kodecs_srt::Dial {
		remote: addr,
		local: None,
		stream_id: None,
		encryption: None,
	};
	let now = kodecs_srt::Instant::ZERO;
	let mut caller = kodecs_srt::Connection::dial(now, dial, &Default::default(), &mut rand::rng());
	let mut datagram = Vec::new();
	let _induction = caller.poll_transmit(now, 0, 1, &mut datagram).unwrap();
	let mut answer = [0; 1500];
	loop {
		// Refused until the port is bound.
		let _ = socket.send(&datagram).await;
		tokio::select! {
			Ok(_) = socket.recv(&mut answer) => return,
			_ = kio::clock::sleep(Duration::from_millis(20)) => {}
		}
	}
}

/// [`listening`] reads a listener's log. A caller's goes straight to the test's.
fn stderr(mode: &str) -> Stdio {
	match mode {
		"listener" => Stdio::piped(),
		_ => Stdio::inherit(),
	}
}

pub async fn sender(addr: SocketAddr, mode: &str, options: &str) -> Child {
	let mut peer = Command::new("ffmpeg")
		.args([
			"-loglevel",
			"error",
			"-f",
			"data",
			"-raw_packet_size",
			"1316",
			"-i",
			"pipe:0",
			"-map",
			"0",
			"-c",
			"copy",
			"-f",
			"data",
			"-flush_packets",
			"1",
		])
		.arg(format!("srt://{addr}?mode={mode}&streamid=live&{options}"))
		.stdin(Stdio::piped())
		.stderr(stderr(mode))
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	peer.stdin.as_mut().unwrap().write_all(DATA).await.unwrap();
	peer
}

pub fn receiver(addr: SocketAddr, mode: &str, options: &str) -> Child {
	Command::new("ffmpeg")
		.args([
			"-loglevel",
			"error",
			"-f",
			"data",
			"-i",
			&format!("srt://{addr}?mode={mode}&streamid=live&{options}"),
			"-map",
			"0",
			"-c",
			"copy",
			"-f",
			"data",
			"-flush_packets",
			"1",
			"pipe:1",
		])
		.stdout(Stdio::piped())
		.stderr(stderr(mode))
		.kill_on_drop(true)
		.spawn()
		.unwrap()
}

pub async fn send(socket: &mut Connection) {
	socket.send(kio::clock::now(), Bytes::from_static(DATA)).await.unwrap();
}

pub async fn receive(mut socket: Connection) {
	let (_, data) = kio::clock::timeout(Duration::from_secs(3), socket.recv())
		.await
		.unwrap()
		.unwrap();
	assert_eq!(data.as_ref(), DATA);
}

pub async fn receive_peer(peer: &mut Child) {
	let mut buf = vec![0u8; DATA.len()];
	kio::clock::timeout(
		Duration::from_secs(3),
		peer.stdout.as_mut().unwrap().read_exact(&mut buf),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(buf.as_slice(), DATA);
}
