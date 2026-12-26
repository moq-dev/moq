//! QMux stream transfer over an in-memory reliable transport, per draft: the sender fills records
//! (split into one frame per message on draft-00), and the receiver decodes them and reassembles
//! the stream.

use std::{fmt, hint::black_box, task::Poll};

use bytes::{Buf, Bytes};
use kio::clock::Instant;
use kuic::{
	Side,
	connection::mux::{Config, Connection, Version},
	stream::Dir,
};
use swole::bench;

#[expect(
	dead_code,
	reason = "a harness shared by several benches, each using only part of it"
)]
mod common;

use common::{StreamsNow, WriteNow};

/// Bytes per stream, within the default 256 KiB stream window.
const STREAM: usize = 128 << 10;

/// Streams sent per iteration.
const STREAMS: usize = 8;

struct Pair {
	client: Connection,
	server: Connection,
}

impl Pair {
	fn new(version: Version) -> Self {
		let mut config = Config::default();
		config.version = version;
		let mut pair = Self {
			client: Connection::new(config.clone(), Side::Client, Instant::ZERO),
			server: Connection::new(config, Side::Server, Instant::ZERO),
		};
		pair.exchange();
		assert!(pair.client.is_established() && pair.server.is_established());
		pair
	}

	/// Deliver records both ways until neither side has one to write.
	fn exchange(&mut self) {
		let waiter = kio::Waiter::noop();
		loop {
			let mut idle = true;
			while let Poll::Ready(record) = self.client.poll_transmit(&waiter, Instant::ZERO) {
				self.client.transmitted();
				self.server.handle_record(record, Instant::ZERO);
				idle = false;
			}
			while let Poll::Ready(record) = self.server.poll_transmit(&waiter, Instant::ZERO) {
				self.server.transmitted();
				self.client.handle_record(record, Instant::ZERO);
				idle = false;
			}
			if idle {
				return;
			}
		}
	}

	/// Send `data` on a stream of its own, and read it to the end on the server.
	fn transfer(&mut self, data: &Bytes) {
		let id = self.client.streams().open_now(Dir::Uni, Default::default());
		let mut rest = data.clone();
		let mut read = 0;
		let mut accepted = None;
		loop {
			if rest.has_remaining() {
				let mut stream = self.client.send_stream(id);
				stream.write_now(&mut rest);
				if !rest.has_remaining() {
					stream.finish().unwrap();
				}
			}
			self.exchange();
			let id = *accepted.get_or_insert_with(|| self.server.streams().accept_now(Dir::Uni).expect("accepted"));
			let mut recv = self.server.recv_stream(id);
			if let Poll::Ready(Ok(mut lease)) = recv.poll_lease(&kio::Waiter::noop(), 1) {
				let fin = lease.is_fin();
				read += lease.remaining();
				black_box(lease.chunk());
				lease.advance(lease.remaining());
				recv.release(lease);
				if fin {
					break;
				}
			}
		}
		assert_eq!(read, data.len());
		// Hand back the credit and stream count the read freed.
		self.exchange();
	}
}

/// A QMux draft, named by its ALPN.
#[derive(Clone, Copy)]
struct Draft(Version);

impl fmt::Display for Draft {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(self.0.alpn())
	}
}

fn drafts() -> Vec<Draft> {
	Version::ALL.iter().map(|&version| Draft(version)).collect()
}

/// An established pair and the stream each transfer sends.
fn established(draft: Draft) -> (Pair, Bytes) {
	(Pair::new(draft.0), Bytes::from(vec![0x71; STREAM]))
}

#[bench(args = drafts(), setup = established, bytes = |_: Draft| STREAM * STREAMS)]
fn qmux_transfer((pair, data): &mut (Pair, Bytes)) {
	for _ in 0..STREAMS {
		pair.transfer(data);
	}
}

fn main() {
	swole::main();
}
