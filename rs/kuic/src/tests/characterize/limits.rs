//! Stream and flow control limits changed while a connection is up

use std::num::NonZeroU64;

use super::*;

/// How many more uni streams the client can open right now, opening them all
fn openable(pair: &mut Pair, ch: ConnectionHandle) -> Vec<StreamId> {
	iter::from_fn(|| pair.client_streams(ch).open(Dir::Uni, Default::default())).collect()
}

/// Finishes each client stream and has the server read it to the end
fn finish_all(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle, streams: &[StreamId]) {
	for &s in streams {
		pair.client_send(client_ch, s).write(&mut &b"x"[..]).unwrap();
		pair.client_send(client_ch, s).finish().unwrap();
	}
	pair.drive();
	while let Some(s) = pair.server_streams(server_ch).accept(Dir::Uni) {
		let mut recv = pair.server_recv(server_ch, s);
		let mut chunks = recv.test_reader();
		while chunks.next(usize::MAX).unwrap().is_some() {}
	}
	pair.drive();
}

#[test]
fn max_concurrent_streams_raised() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected_with(|t| t.limits.max_streams = NonZeroU64::new(1), |_| {});
	assert_eq!(openable(&mut pair, client_ch).len(), 1);

	pair.server_conn_mut(server_ch)
		.set_max_concurrent_streams(Dir::Uni, VarInt(3));
	assert_eq!(pair.server_conn_mut(server_ch).max_concurrent_streams(Dir::Uni), 3);
	pair.drive();
	assert_eq!(openable(&mut pair, client_ch).len(), 2);
}

/// Lowering the limit keeps the credit already issued, and withholds new credit until enough
/// streams close to fall under it
#[test]
fn max_concurrent_streams_lowered() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected_with(|t| t.limits.max_streams = NonZeroU64::new(3), |_| {});
	pair.server_conn_mut(server_ch)
		.set_max_concurrent_streams(Dir::Uni, VarInt(1));
	assert_eq!(pair.server_conn_mut(server_ch).max_concurrent_streams(Dir::Uni), 3);
	pair.drive();

	let streams = openable(&mut pair, client_ch);
	assert_eq!(streams.len(), 3);
	finish_all(&mut pair, client_ch, server_ch, &streams);
	assert_eq!(pair.server_conn_mut(server_ch).max_concurrent_streams(Dir::Uni), 1);
	assert_eq!(openable(&mut pair, client_ch).len(), 1);
}

/// How many bytes a fresh client stream can write, up to `limit`
fn writable(pair: &mut Pair, ch: ConnectionHandle, limit: usize) -> usize {
	let s = pair.client_streams(ch).open(Dir::Uni, Default::default()).unwrap();
	match pair.client_send(ch, s).try_write(&mut &vec![0; limit][..]) {
		Poll::Ready(Ok(n)) => n,
		_ => 0,
	}
}

/// Reads everything the server has buffered on every client uni stream, returning the total
fn read_buffered(pair: &mut Pair, ch: ConnectionHandle, streams: &mut Vec<StreamId>) -> usize {
	streams.extend(iter::from_fn(|| pair.server_streams(ch).accept(Dir::Uni)));
	let mut total = 0;
	for &s in streams.iter() {
		let mut recv = pair.server_recv(ch, s);
		let mut chunks = recv.test_reader();
		while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
			total += chunk.len();
		}
	}
	total
}

const WINDOW: u32 = 4000;

#[test]
fn receive_window_raised() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) =
		connected_with(|t| t.limits.receive_window = NonZeroU64::new(WINDOW.into()), |_| {});
	assert_eq!(writable(&mut pair, client_ch, 2 * WINDOW as usize), WINDOW as usize);
	pair.drive();

	pair.server_conn_mut(server_ch)
		.set_receive_window(VarInt::from_u32(2 * WINDOW));
	pair.drive();
	assert_eq!(writable(&mut pair, client_ch, 2 * WINDOW as usize), WINDOW as usize);
}

/// A lowered window is paid down from credit the reader would otherwise return
#[test]
fn receive_window_lowered() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected_with(
		|t| t.limits.receive_window = NonZeroU64::new((2 * WINDOW).into()),
		|_| {},
	);
	assert_eq!(writable(&mut pair, client_ch, 4 * WINDOW as usize), 2 * WINDOW as usize);
	pair.drive();

	pair.server_conn_mut(server_ch)
		.set_receive_window(VarInt::from_u32(WINDOW));
	let mut streams = Vec::new();
	assert_eq!(read_buffered(&mut pair, server_ch, &mut streams), 2 * WINDOW as usize);
	pair.drive();
	assert_eq!(writable(&mut pair, client_ch, 4 * WINDOW as usize), WINDOW as usize);
}

/// The send window bounds unacknowledged data, so lowering it blocks writes until acks drain
/// what is in flight
#[test]
fn send_window_lowered_and_raised() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = connected();
	pair.client_conn_mut(client_ch).set_send_window(1000);
	assert_eq!(writable(&mut pair, client_ch, 4000), 1000);
	assert_eq!(writable(&mut pair, client_ch, 4000), 0);

	pair.client_conn_mut(client_ch).set_send_window(3000);
	assert_eq!(writable(&mut pair, client_ch, 4000), 2000);

	// Acknowledged data frees the window again
	pair.drive();
	assert_eq!(writable(&mut pair, client_ch, 4000), 3000);
}

/// `set_limits` raises every limit it sets in one call
#[test]
fn set_limits_raises_what_it_sets() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected_with(
		|t| {
			t.limits.max_streams = NonZeroU64::new(1);
			t.limits.receive_window = NonZeroU64::new(WINDOW.into());
		},
		|_| {},
	);

	let limits = Limits {
		max_streams: NonZeroU64::new(3),
		receive_window: NonZeroU64::new(2 * WINDOW as u64),
		..Default::default()
	};
	pair.server_conn_mut(server_ch).set_limits(limits).unwrap();
	pair.drive();

	// One stream to fill the wider window, then the two the raised limit leaves
	assert_eq!(writable(&mut pair, client_ch, 4 * WINDOW as usize), 2 * WINDOW as usize);
	assert_eq!(openable(&mut pair, client_ch).len(), 2);
}

/// A stream window changed on a live connection applies as each stream's credit is next
/// extended, while a new stream still starts with the credit the handshake announced
#[test]
fn set_limits_changes_the_stream_window() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected_with(
		|t| t.limits.stream_receive_window = NonZeroU64::new(WINDOW.into()),
		|_| {},
	);
	let mut streams = Vec::new();

	let mut limits = Limits {
		stream_receive_window: NonZeroU64::new(4 * u64::from(WINDOW)),
		..Default::default()
	};
	pair.server_conn_mut(server_ch).set_limits(limits).unwrap();
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let data = vec![0; 8 * WINDOW as usize];
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &data[..]),
		Ok(WINDOW as usize)
	);
	pair.drive();
	assert_eq!(read_buffered(&mut pair, server_ch, &mut streams), WINDOW as usize);
	pair.drive();
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &data[..]),
		Ok(4 * WINDOW as usize)
	);

	limits.stream_receive_window = NonZeroU64::new(100);
	pair.server_conn_mut(server_ch).set_limits(limits).unwrap();
	assert_eq!(writable(&mut pair, client_ch, 2 * WINDOW as usize), WINDOW as usize);
	pair.drive();
	assert_eq!(read_buffered(&mut pair, server_ch, &mut streams), 5 * WINDOW as usize);
	assert!(!pair.server_conn_mut(server_ch).is_closed());
}

/// Limits a peer would reject change nothing, rather than applying the ones that fit
#[test]
fn set_limits_refuses_without_changing_anything() {
	let _guard = subscribe();
	let (mut pair, _, server_ch) = connected_with(|t| t.limits.max_streams = NonZeroU64::new(1), |_| {});

	let limits = Limits {
		max_streams: NonZeroU64::new(3),
		receive_window: NonZeroU64::new(1 << 62),
		..Default::default()
	};
	assert_eq!(
		pair.server_conn_mut(server_ch).set_limits(limits),
		Err(LimitsError::ReceiveWindow)
	);
	assert_eq!(pair.server_conn_mut(server_ch).max_concurrent_streams(Dir::Uni), 1);
}

/// Bidirectional streams start with the smaller window they are given, whichever end opens them.
/// Reading past a header brings the rest, unless the reader set a smaller window first.
#[test]
fn a_bidirectional_stream_starts_with_its_initial_window() {
	const STREAM: u64 = 4000;
	const INITIAL: u64 = 500;
	const PACED: u64 = 700;
	const HEADER: usize = 10;
	let _guard = subscribe();
	let limits = Limits {
		stream_receive_window: NonZeroU64::new(STREAM),
		initial_bidi_window: NonZeroU64::new(INITIAL),
		..Default::default()
	};
	let (mut pair, client_ch, server_ch) = connected_with(|t| t.limits = limits, |_| {});
	let msg = vec![0xAB; 2 * STREAM as usize];
	let client_write = |pair: &mut Pair, s| match pair.client_send(client_ch, s).try_write(&mut &msg[..]) {
		Poll::Ready(Ok(n)) => n as u64,
		_ => 0,
	};

	let uni = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert_eq!(
		client_write(&mut pair, uni),
		STREAM,
		"a one-way stream starts with all of it"
	);

	for (window, want) in [(None, STREAM), (Some(PACED), PACED)] {
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Bi, Default::default())
			.unwrap();
		assert_eq!(client_write(&mut pair, s), INITIAL);
		pair.drive();
		assert_eq!(client_write(&mut pair, s), 0, "nobody reads it yet");

		let take = |pair: &mut Pair, bytes: usize| {
			let mut recv = pair.server_recv(server_ch, s);
			let mut lease = recv.lease(0).unwrap();
			lease.advance(bytes);
			recv.release(lease);
			pair.drive();
		};
		take(&mut pair, HEADER);
		assert_eq!(client_write(&mut pair, s), 0, "a header earns nothing");

		if let Some(window) = window {
			pair.server_recv(server_ch, s).set_window(window);
		}
		take(&mut pair, INITIAL as usize - HEADER);
		assert_eq!(client_write(&mut pair, s), want);
	}

	// The answer to a stream this end opened is held to the same start.
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Bi, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &b"x"[..]).unwrap();
	pair.drive();
	assert_eq!(client_write(&mut pair, s), INITIAL);
	pair.drive();
	assert_matches!(
		pair.server_recv(server_ch, s).try_lease(INITIAL as usize + 1),
		Poll::Pending
	);
	pair.drive();
	assert_eq!(client_write(&mut pair, s), STREAM - INITIAL);
}

/// A bidirectional stream never starts with more than a stream may hold
#[test]
fn an_initial_window_stays_under_the_stream_window() {
	let _guard = subscribe();
	let limits = Limits {
		stream_receive_window: NonZeroU64::new(1000),
		initial_bidi_window: NonZeroU64::new(2000),
		..Default::default()
	};
	let (mut pair, client_ch, _) = connected_with(|t| t.limits = limits, |_| {});
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Bi, Default::default())
		.unwrap();
	assert_eq!(pair.client_send(client_ch, s).write(&mut &[0; 4000][..]).unwrap(), 1000);
}

/// With one stream allowed a side, cancelling each stream makes room for the next at both ends,
/// once the peer acknowledged its end
#[test]
fn cancelled_streams_make_room_once_acknowledged() {
	const CODE: VarInt = VarInt(7);
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected_with(
		|t| t.limits.max_streams = NonZeroU64::new(1),
		|t| t.limits.max_streams = NonZeroU64::new(1),
	);
	for round in 0..20 {
		let id = pair.client_streams(client_ch).open(Dir::Bi, Default::default());
		let id = id.unwrap_or_else(|| panic!("no room in round {round}"));
		assert_eq!(pair.client_streams(client_ch).open(Dir::Bi, Default::default()), None);
		pair.client_send(client_ch, id).write(&mut &b"hello"[..]).unwrap();
		pair.drive();
		assert_eq!(pair.server_streams(server_ch).accept(Dir::Bi), Some(id));

		pair.server_recv(server_ch, id).stop(CODE).unwrap();
		pair.server_send(server_ch, id).reset(CODE).unwrap();
		pair.server_send(server_ch, id).release();
		assert_eq!(pair.server_streams(server_ch).remote_open_streams(Dir::Bi), 1);
		pair.client_recv(client_ch, id).stop(CODE).unwrap();
		pair.client_send(client_ch, id).reset(CODE).unwrap();
		pair.client_send(client_ch, id).release();
		assert_eq!(pair.client_streams(client_ch).open(Dir::Bi, Default::default()), None);
		pair.drive();
		assert_eq!(pair.server_streams(server_ch).remote_open_streams(Dir::Bi), 0);
	}
}

/// How many more uni and bidi streams the server can open right now, opening them all
fn server_openable(pair: &mut Pair, ch: ConnectionHandle) -> [usize; 2] {
	[Dir::Uni, Dir::Bi].map(|dir| iter::from_fn(|| pair.server_streams(ch).open(dir, Default::default())).count())
}

/// `max_local_streams` limits the streams opened here in place of `max_streams`, which alone
/// limits the peer
#[test]
fn max_local_streams_splits_our_limit_from_the_peers() {
	let _guard = subscribe();
	for (local, expected) in [(None, 2), (NonZeroU64::new(1), 1), (NonZeroU64::new(16), 16)] {
		let (mut pair, client_ch, server_ch) = connected_with(
			|t| {
				t.limits.max_streams = NonZeroU64::new(2);
				t.limits.max_local_streams = local;
			},
			|_| {},
		);
		assert_eq!(server_openable(&mut pair, server_ch), [expected; 2], "{local:?}");
		assert_eq!(openable(&mut pair, client_ch).len(), 2, "{local:?}");
	}

	// The peer's limit still applies.
	let (mut pair, _, server_ch) = connected_with(
		|t| t.limits.max_local_streams = NonZeroU64::new(16),
		|t| t.limits.max_streams = NonZeroU64::new(4),
	);
	assert_eq!(server_openable(&mut pair, server_ch), [4; 2]);
}

/// Set on a live connection, it wakes the opens it makes room for and tells the peer nothing.
/// Our opens follow `max_streams` only until then.
#[test]
fn max_local_streams_changed_live() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected_with(|t| t.limits.max_streams = NonZeroU64::new(2), |_| {});
	let set = |pair: &mut Pair, limits: Limits| pair.server_conn_mut(server_ch).set_limits(limits).unwrap();
	let local = |count| Limits {
		max_local_streams: NonZeroU64::new(count),
		..Default::default()
	};
	let both = |count| Limits {
		max_streams: NonZeroU64::new(count),
		..Default::default()
	};
	assert_eq!(server_openable(&mut pair, server_ch), [2; 2]);
	set(&mut pair, both(3));
	assert_eq!(
		server_openable(&mut pair, server_ch),
		[1; 2],
		"follows max_streams until set"
	);
	pair.drive();
	let sent = pair.server_conn_mut(server_ch).stats().frame_tx;

	let waiting = [Counter::new(), Counter::new()];
	for (dir, waiter) in [Dir::Uni, Dir::Bi].into_iter().zip(&waiting) {
		let open = pair
			.server_streams(server_ch)
			.poll_open(waiter, dir, Default::default());
		assert!(open.is_pending());
	}
	set(&mut pair, local(3));
	assert_eq!(waiting.each_ref().map(|w| w.wakes()), [0; 2], "no room yet");
	set(&mut pair, local(5));
	assert_eq!(waiting.each_ref().map(|w| w.wakes()), [1; 2]);
	assert_eq!(server_openable(&mut pair, server_ch), [2; 2]);
	pair.drive();
	let now = pair.server_conn_mut(server_ch).stats().frame_tx;
	assert_eq!(
		(now.max_streams_uni, now.max_streams_bidi),
		(sent.max_streams_uni, sent.max_streams_bidi)
	);
	assert_eq!(openable(&mut pair, client_ch).len(), 3);

	set(&mut pair, both(50));
	assert_eq!(
		server_openable(&mut pair, server_ch),
		[0; 2],
		"max_streams no longer moves it"
	);
	pair.drive();
	assert_eq!(openable(&mut pair, client_ch).len(), 47);

	set(&mut pair, local(4));
	assert_eq!(
		server_openable(&mut pair, server_ch),
		[0; 2],
		"a lower limit withholds opens"
	);
}
