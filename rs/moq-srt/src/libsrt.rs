//! FFmpeg copies a single data packet through libsrt, keeping stdin open until delivery.
use crate::srt::Connection;
use std::{net::SocketAddr, process::Stdio, time::Duration};
use tokio::{
	io::AsyncWriteExt,
	process::{Child, Command},
};

use crate::{Passphrase, Refused};

/// Run valid calls last to verify the listener survives every refusal.
pub fn cases(explicit: &'static str) -> impl Iterator<Item = (&'static str, Option<Passphrase>, Option<Refused>)> {
	let key: Passphrase = "shared-secret".parse().unwrap();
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
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	peer.stdin.as_mut().unwrap().write_all(DATA).await.unwrap();
	peer
}

pub async fn receive(mut socket: Connection) {
	let (_, data) = kio::clock::timeout(Duration::from_secs(3), socket.recv())
		.await
		.unwrap()
		.unwrap();
	assert_eq!(data.as_ref(), DATA);
}
