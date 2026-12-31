//! Links of `@kixel/net`, over each transport a browser has, through a whole relay to a Rust end.
//!
//! The JavaScript half is `test/kixel-net/client.ts`, whose lines pace the two. It needs Bun, so it
//! runs in the interop workflow.

use std::process::Stdio;

use kixel_net::{
	Path,
	link::ResetCode,
	stream::{Dial, Dialed, Error, RefuseCode},
	transport::poll::{RecvStream as _, SendStream as _},
};
use moq_auth::{Prefixes, Transport};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};

use crate::tunnels::{End, Running, spawn, within};

/// One run of the client, killed with the test.
struct Client {
	child: tokio::process::Child,
	lines: Lines<BufReader<tokio::process::ChildStdout>>,
}

impl Client {
	fn spawn(relay: &Running, mode: &str) -> Self {
		let transport = match mode {
			"webtransport" => Transport::WebTransport,
			_ => Transport::WebSocket,
		};
		let mut url = relay.url(transport).clone();
		url.set_path("/js");
		let manifest = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
		let mut child = tokio::process::Command::new("bun")
			.arg(std::path::PathBuf::from(manifest).join("../../test/kixel-net/client.ts"))
			.args([mode, url.as_str()])
			.arg(relay.dir.path().join("cert.pem"))
			.stdout(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.expect("bun");
		let lines = BufReader::new(child.stdout.take().unwrap()).lines();
		Self { child, lines }
	}

	async fn expect(&mut self, line: &str) {
		let said = within(self.lines.next_line()).await.unwrap();
		assert_eq!(said.as_deref(), Some(line), "the client failed");
	}
}

/// Dial `path` from `near`, once the claim of it reached the relay.
async fn dial(near: &End, path: &str) -> (Dialed, Result<kixel_net::stream::RecvStream, Error>) {
	loop {
		let dial = Dial::new(Path::new(path).unwrap()).with_protocol("echo");
		let mut dialed = near.port.dial(dial).unwrap();
		match dialed.answer.accepted().await {
			// The claim may have yet to, as for `tunnels::reached`.
			Err(Error::Refused(RefuseCode::UNROUTABLE)) => tokio::task::yield_now().await,
			answer => return (dialed, answer),
		}
	}
}

async fn run(mode: &str) {
	let relay = spawn(|_| {}).await;
	let rust = End::new(relay.url(Transport::Quic), "/rust").await;
	let accepts = rust.accept("rust");
	let serve = tokio::spawn(async move {
		loop {
			let incoming = accepts.accept().await;
			assert_eq!(incoming.metadata().get("path"), Some("/js"));
			if incoming.path().as_str() != "rust/echo" {
				incoming.refuse(RefuseCode(0x42));
				continue;
			}
			assert_eq!(incoming.protocol(), "echo");
			let (mut send, mut recv) = incoming.accept();
			tokio::spawn(async move {
				// The last one ends with the link.
				while let Ok(Some(mut chunk)) = recv.read_chunk(usize::MAX).await {
					while !chunk.is_empty() {
						if send.write_buf(&mut chunk).await.is_err() {
							return;
						}
					}
				}
				let _ = send.finish();
			});
		}
	});

	let mut client = Client::spawn(&relay, mode);
	client.expect("ready").await;
	{
		// The relay's admission saw the bytes of SETUP, and no URL has them.
		let admitted = relay.admitted.lock().unwrap();
		let (request, _) = admitted.iter().find(|(request, _)| request.path == "/js").unwrap();
		assert_eq!(request.token.as_ref().unwrap().value.to_vec(), b"a token");
		assert_eq!(request.implementation.as_deref(), Some("app/1 lib/2"));
	}

	const BULK: &[u8] = &[7; 700 << 10];
	let (mut echo, answer) = within(dial(&rust, "js/echo")).await;
	let mut recv = answer.unwrap();
	let there = async {
		let mut sending = bytes::Bytes::from_static(BULK);
		while !sending.is_empty() {
			echo.send.write_buf(&mut sending).await.unwrap();
		}
		echo.send.finish().unwrap();
	};
	let back = async {
		let mut heard = Vec::new();
		while let Some(chunk) = recv.read_chunk(usize::MAX).await.unwrap() {
			heard.extend_from_slice(&chunk);
		}
		assert!(heard == BULK, "heard {} bytes back", heard.len());
	};
	within(async { tokio::join!(there, back) }).await;
	let refused = within(dial(&rust, "js/refuse")).await.1.err();
	assert_eq!(refused, Some(Error::Refused(RefuseCode(0x43))));

	// A flow is no tunnel: the client runs no Datagram service, so none reaches what it accepts.
	let mut flow = rust.flow_port.dial(Dial::new(Path::new("js/flow").unwrap())).unwrap();
	assert!(within(flow.accepted()).await.is_err());

	// Keep `Dialed` alive so dropping its send half does not race a 0x0 reset against the grant cut.
	let (_held_dial, held) = within(dial(&rust, "js/held")).await;
	let mut held = held.unwrap();
	client.expect("narrow").await;
	{
		let admitted = relay.admitted.lock().unwrap();
		let (_, lease) = admitted.iter().find(|(request, _)| request.path == "/js").unwrap();
		let mut grant = moq_auth::Grant::new(Prefixes::all(), Prefixes::all());
		grant.dial = Prefixes::from("rust".parse::<moq_auth::Prefix>().unwrap());
		grant.root = Some(String::new());
		grant.metadata.insert("path".to_owned(), "/js".to_owned());
		lease.update(grant);
	}
	assert_eq!(
		within(held.read_chunk(usize::MAX)).await,
		Err(Error::Reset(ResetCode::UNAUTHORIZED)),
	);

	client.expect("drain").await;
	relay.trigger.start();
	client.expect("done").await;
	assert!(within(client.child.wait()).await.unwrap().success());
	assert!(!serve.is_finished(), "the Rust end failed");
	serve.abort();
	drop(rust);
	within(relay.task).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Bun; run by just test js-peers in the interop workflow"]
async fn over_webtransport() {
	kio::clock::host_time(); // real sockets
	run("webtransport").await;
}

#[tokio::test]
#[ignore = "requires Bun; run by just test js-peers in the interop workflow"]
async fn over_qmux_02() {
	kio::clock::host_time(); // real sockets
	run("qmux-02").await;
}

#[tokio::test]
#[ignore = "requires Bun; run by just test js-peers in the interop workflow"]
async fn over_qmux_01() {
	kio::clock::host_time(); // real sockets
	run("qmux-01").await;
}
