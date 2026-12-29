//! Peers that break the protocol, or send what the library would not.

use kio::clock::sim;
use kixel_net::{
	link::{CloseCode, Error},
	transport::{
		memory::{RecvStream, SendStream},
		poll::{RecvStream as _, SendStream as _, Session as _},
	},
};

use crate::stream::support::*;

/// Send `bytes` on a stream of its own.
async fn raw(end: &End, bytes: &[u8]) -> (SendStream, RecvStream) {
	let (mut send, recv) = end.link.session().open_bi(Default::default()).await.unwrap();
	say(&mut send, bytes).await;
	(send, recv)
}

async fn say(send: &mut SendStream, mut bytes: &[u8]) {
	while !bytes.is_empty() {
		send.write_buf(&mut bytes).await.unwrap();
	}
}

async fn answer(recv: &mut RecvStream) -> Vec<u8> {
	let mut bytes = Vec::new();
	while let Some(chunk) = recv.read_chunk(usize::MAX).await.unwrap() {
		bytes.extend_from_slice(&chunk);
	}
	bytes
}

/// Metadata that breaks a rule spoils its own tunnel, on a link that goes on carrying others.
#[test]
fn bad_metadata_refuses_one_dial() {
	sim::run(async {
		let (a, b) = (relay(1), relay(2));
		let (near, _far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _echo = echo(accept(&b, "svc"));
		settle().await;
		// The same key twice.
		let entries = [3, 1, b'k', 0, 1, b'k', 0];
		let (_send, mut recv) = raw(
			&near,
			&[&[0x10, 15, 3, b's', b'v', b'c', 0, 0, 0, 0][..], &entries].concat(),
		)
		.await;
		assert_eq!(answer(&mut recv).await, [1, 1, 5]);
		let mut good = near.port.dial(dial("svc")).unwrap();
		good.answer.accepted().await.unwrap();
	});
}

/// Anything else that is no DIAL, or a stream that ends before one, fails the link.
#[test]
fn a_malformed_dial_fails_the_link() {
	for bytes in [
		&[0x10, 1, 1][..],
		&[0x10, 6, 1, b'/', 0, 0, 0, 0],
		&[0x10],
		&[0x10, 9, 0],
	] {
		sim::run(async {
			let (a, b) = (relay(1), relay(2));
			let (near, far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
			let (mut send, _recv) = raw(&near, bytes).await;
			send.finish().unwrap();
			let closed = near.link.closed().await;
			assert!(
				matches!(
					closed,
					Error::Closed {
						code: CloseCode::PROTOCOL_VIOLATION,
						..
					}
				),
				"{bytes:?}: {closed:?}"
			);
			drop(far);
		});
	}
}

/// So does an answer that is none, or a stream that ends without one.
#[test]
fn a_malformed_answer_fails_the_link() {
	for bytes in [&[][..], &[2, 0], &[0, 1, 0], &[1, 0]] {
		sim::run(async {
			let (a, b) = (relay(1), relay(2));
			let (near, far) = connect(Side::mesh(&a), Side::mesh(&b).bare()).await;
			let mut tunnel = near.port.dial(dial("svc")).unwrap();
			let service = far.link.service(kixel_net::link::Service::Stream).unwrap();
			let (_, (mut send, _recv)) = service.accept_bi().await.unwrap();
			say(&mut send, bytes).await;
			send.finish().unwrap();
			assert!(tunnel.answer.accepted().await.is_err());
			let closed = far.link.closed().await;
			assert!(
				matches!(
					closed,
					Error::Closed {
						code: CloseCode::PROTOCOL_VIOLATION,
						..
					}
				),
				"{closed:?}"
			);
		});
	}
}

/// The answer to a tunnel comes ahead of every byte back, and only once.
#[test]
fn a_dialer_reads_what_follows_the_answer_alone() {
	sim::run(async {
		let (a, b) = (relay(1), relay(2));
		let (near, _far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _echo = echo(accept(&b, "svc"));
		let head = [0x10, 9, 3, b's', b'v', b'c', 0, 0, 0, 0, 1];
		let (mut send, mut recv) = raw(&near, &[&head[..], b"ping"].concat()).await;
		send.finish().unwrap();
		assert_eq!(answer(&mut recv).await, [&[0, 0][..], b"ping"].concat());
	});
}
