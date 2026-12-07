//! How a reset or stopped stream ends for the reader and what credit it gives back

use super::*;

const CODE: VarInt = VarInt(7);

/// Every chunk a server stream yields up to its reset, and the reset's code
fn read_all(pair: &mut Pair, ch: ConnectionHandle, s: StreamId) -> (Vec<u8>, VarInt) {
	let mut recv = pair.server_recv(ch, s);
	let mut chunks = recv.test_reader();
	let mut data = Vec::new();
	loop {
		match chunks.next(usize::MAX) {
			Ok(Some(chunk)) => data.extend_from_slice(&chunk),
			Ok(None) => panic!("stream finished"),
			Err(recv::Error::Reset(code)) => {
				// The read that reached the reset freed the stream.
				assert_eq!(recv.received_reset(), Err(recv::Error::Closed));
				return (data, code);
			}
			Err(e) => panic!("read failed: {e}"),
		}
	}
}

/// Opens a client uni stream carrying `data`, delivered and accepted by the server
fn open(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle, data: &[u8]) -> StreamId {
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &data[..]).unwrap();
	pair.drive();
	assert_eq!(pair.server_streams(server_ch).accept(Dir::Uni), Some(s));
	s
}

/// What `received_reset` and `poll_received_reset` report, which must agree
fn observed(pair: &mut Pair, ch: ConnectionHandle, s: StreamId) -> Result<Option<VarInt>, recv::Error> {
	let mut recv = pair.server_recv(ch, s);
	let plain = recv.received_reset();
	let polled = match recv.poll_received_reset(&kio::Waiter::noop()) {
		Poll::Ready(Ok(code)) => Ok(Some(code)),
		Poll::Ready(Err(err)) => Err(err),
		Poll::Pending => Ok(None),
	};
	assert_eq!(plain, polled, "received_reset and poll_received_reset disagree");
	plain
}

/// Both reset observers report the reset as soon as it arrives, before, during and after a
/// partial lease, and free nothing: the lease's unread bytes stay readable, and the stream's
/// state and stream ID credit stay until a read reaches the reset.
#[test]
fn reset_observers_agree_around_a_partial_lease() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected_with(|t| t.limits.max_streams = NonZeroU64::new(1), |_| {});
	let s = open(&mut pair, client_ch, server_ch, b"hello");
	assert_eq!(observed(&mut pair, server_ch, s), Ok(None));

	// Take part of a lease and keep it out across the reset.
	let mut lease = pair.server_recv(server_ch, s).lease(1).unwrap();
	assert_eq!(lease.copy_to_bytes(2), &b"he"[..]);
	assert_eq!(observed(&mut pair, server_ch, s), Ok(None));
	pair.client_send(client_ch, s).reset(CODE).unwrap();
	pair.drive();
	assert_eq!(observed(&mut pair, server_ch, s), Ok(Some(CODE)));
	pair.server_recv(server_ch, s).release(lease);
	assert_eq!(observed(&mut pair, server_ch, s), Ok(Some(CODE)));
	pair.drive();
	assert_eq!(pair.client_streams(client_ch).open(Dir::Uni, Default::default()), None);

	// The rest stays readable, and the read that reaches the reset frees the stream.
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_eq!(chunks.next(usize::MAX).unwrap().unwrap(), &b"llo"[..]);
	assert_eq!(observed(&mut pair, server_ch, s), Ok(Some(CODE)));
	assert_eq!(read_all(&mut pair, server_ch, s), (Vec::new(), CODE));
	assert_eq!(observed(&mut pair, server_ch, s), Err(recv::Error::Closed));
	assert_eq!(pair.server_recv(server_ch, s).lease(1).err(), Some(recv::Error::Closed));
	assert!(pair.server_recv(server_ch, s).stop(CODE).is_err());
	pair.drive();
	assert!(
		pair.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.is_some()
	);
}

/// A reader that abandons a reset stream it observed frees it by stopping it.
#[test]
fn stop_frees_an_observed_reset() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected_with(|t| t.limits.max_streams = NonZeroU64::new(1), |_| {});
	let s = open(&mut pair, client_ch, server_ch, b"hello");
	pair.client_send(client_ch, s).reset(CODE).unwrap();
	pair.drive();
	assert_eq!(observed(&mut pair, server_ch, s), Ok(Some(CODE)));
	assert_eq!(observed(&mut pair, server_ch, s), Ok(Some(CODE)));
	pair.drive();
	assert_eq!(pair.client_streams(client_ch).open(Dir::Uni, Default::default()), None);

	pair.server_recv(server_ch, s).stop(CODE).unwrap();
	assert_eq!(observed(&mut pair, server_ch, s), Err(recv::Error::Closed));
	pair.drive();
	assert!(
		pair.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.is_some()
	);
}

#[test]
fn received_reset_on_closed_streams() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();

	// Never opened
	let unopened = StreamId::new(Side::Client, Dir::Uni, 5);
	assert!(pair.server_recv(server_ch, unopened).received_reset().is_err());

	// Stopped by the reader, even after the peer resets in response
	let s = open(&mut pair, client_ch, server_ch, b"hello");
	pair.server_recv(server_ch, s).stop(CODE).unwrap();
	assert!(pair.server_recv(server_ch, s).received_reset().is_err());
	pair.drive();
	assert!(pair.server_recv(server_ch, s).received_reset().is_err());

	// Finished and fully read
	let s = open(&mut pair, client_ch, server_ch, b"hello");
	pair.client_send(client_ch, s).finish().unwrap();
	pair.drive();
	assert_eq!(pair.server_recv(server_ch, s).received_reset(), Ok(None));
	{
		let mut recv = pair.server_recv(server_ch, s);
		let mut chunks = recv.test_reader();
		assert!(chunks.next(usize::MAX).unwrap().is_some());
		assert_eq!(chunks.next(usize::MAX), Ok(None));
	}
	assert!(pair.server_recv(server_ch, s).received_reset().is_err());
}

/// A plain RESET_STREAM leaves the unread tail of a lease available before the reset
#[test]
fn partial_read_ends_in_reset() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	let s = open(&mut pair, client_ch, server_ch, b"hello");

	// Part of the stream is read before the reset arrives
	{
		let mut recv = pair.server_recv(server_ch, s);
		let mut chunks = recv.test_reader();
		assert_eq!(chunks.next(2).unwrap().unwrap(), &b"he"[..]);
	}
	pair.client_send(client_ch, s).reset(CODE).unwrap();
	pair.drive();

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_eq!(chunks.next(usize::MAX).unwrap().unwrap(), &b"llo"[..]);
	// The read that reaches the reset carries its code and frees the stream.
	assert_eq!(chunks.next(usize::MAX), Err(recv::Error::Reset(CODE)));
	assert_eq!(recv.received_reset(), Err(recv::Error::Closed));
	assert_eq!(pair.server_recv(server_ch, s).lease(1).err(), Some(recv::Error::Closed));
}

#[test]
fn read_ends_in_finished() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	let s = open(&mut pair, client_ch, server_ch, b"hello");
	pair.client_send(client_ch, s).finish().unwrap();
	pair.drive();

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_eq!(chunks.next(usize::MAX).unwrap().unwrap(), &b"hello"[..]);
	assert_eq!(chunks.next(usize::MAX), Ok(None));
	assert_eq!(chunks.next(usize::MAX), Ok(None));

	assert_eq!(pair.server_recv(server_ch, s).lease(1).err(), Some(recv::Error::Closed));
}

/// The reader sees exactly the code the writer reset with, across the varint range
#[test]
fn reset_codes() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	for code in [VarInt(0), VarInt(63), VarInt(64), VarInt::MAX] {
		let s = open(&mut pair, client_ch, server_ch, b"x");
		pair.client_send(client_ch, s).reset(code).unwrap();
		pair.drive();
		assert_eq!(read_all(&mut pair, server_ch, s), (Vec::new(), code));

		let s = open(&mut pair, client_ch, server_ch, b"x");
		pair.server_recv(server_ch, s).stop(code).unwrap();
		pair.drive();
		assert_eq!(
			pair.client_send(client_ch, s).write(&mut &b"y"[..]),
			Err(send::Error::Stopped(code))
		);
		assert_eq!(pair.client_send(client_ch, s).stopped(), Ok(Some(code)));
	}
}

/// Stream ID credit for a reset stream returns only once a read reaches the reset
#[test]
fn reset_returns_stream_credit_once_read() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected_with(|t| t.limits.max_streams = NonZeroU64::new(1), |_| {});
	let s = open(&mut pair, client_ch, server_ch, b"hello");
	pair.client_send(client_ch, s).reset(CODE).unwrap();
	pair.drive();
	assert_eq!(pair.client_streams(client_ch).open(Dir::Uni, Default::default()), None);

	// Observing the reset is not enough: reading to it frees the stream
	assert_eq!(pair.server_recv(server_ch, s).received_reset(), Ok(Some(CODE)));
	pair.drive();
	assert_eq!(pair.client_streams(client_ch).open(Dir::Uni, Default::default()), None);
	assert_eq!(read_all(&mut pair, server_ch, s), (Vec::new(), CODE));
	pair.drive();
	assert!(
		pair.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.is_some()
	);
}

/// The connection window used by `s`'s unread bytes, which fill it
const WINDOW: u32 = 4000;

/// A connected pair whose server's connection window is filled by an unread client stream
fn blocked() -> (Pair, ConnectionHandle, ConnectionHandle, StreamId) {
	let (mut pair, client_ch, server_ch) =
		connected_with(|t| t.limits.receive_window = NonZeroU64::new(WINDOW.into()), |_| {});
	let s = open(&mut pair, client_ch, server_ch, &[0; WINDOW as usize]);
	// The window is spent, so nothing more can be written
	let other = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert_eq!(
		pair.client_send(client_ch, other).try_write(&mut &b"x"[..]),
		Poll::Pending
	);
	(pair, client_ch, server_ch, s)
}

/// How many bytes a fresh client stream can write
fn writable(pair: &mut Pair, ch: ConnectionHandle) -> usize {
	let s = pair.client_streams(ch).open(Dir::Uni, Default::default()).unwrap();
	match pair.client_send(ch, s).try_write(&mut &[0; 2 * WINDOW as usize][..]) {
		Poll::Ready(Ok(n)) => n,
		_ => 0,
	}
}

#[test]
fn reset_returns_connection_credit() {
	let _guard = subscribe();
	let (mut pair, client_ch, _, s) = blocked();
	pair.client_send(client_ch, s).reset(CODE).unwrap();
	pair.drive();
	assert_eq!(writable(&mut pair, client_ch), WINDOW as usize);
}

#[test]
fn stop_returns_connection_credit() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch, s) = blocked();
	pair.server_recv(server_ch, s).stop(CODE).unwrap();
	pair.drive();
	assert_eq!(writable(&mut pair, client_ch), WINDOW as usize);
}
