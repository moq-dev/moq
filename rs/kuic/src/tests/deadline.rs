//! Deadlines: what can't reach the peer in time is given up rather than sent, and what still can
//! is resent sooner
//!
//! [`measure`] sends MoQ-shaped media over bufferbloated and reordering paths without a deadline,
//! with the application resetting each group at its deadline, and with
//! [`send::Stream::set_deadline`]. The merge gate runs the short cases; `just rs quic-sim` prints
//! the table.

use proptest::{prelude::*, test_runner::TestCaseError};

use super::*;

mod measure;

const CODE: VarInt = VarInt(6);
const MSG: &[u8] = b"header and payload";
const HEADER: usize = 6;
/// One-way, so a round trip is twice this
const LATENCY: Duration = Duration::from_millis(50);

thread_local! {
	/// Whether this thread's connections send tail probes, to compare against ones that don't
	pub(crate) static TAIL_PROBES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// A pair [`LATENCY`] apart, with the round trip known on both sides
fn connect() -> (Pair, ConnectionHandle, ConnectionHandle) {
	let mut config = server_config();
	config.transport.reset_stream_at = true;
	let mut pair = Pair::new(Default::default(), config);
	pair.latency = LATENCY;
	let (client_ch, server_ch) = pair.connect();
	(pair, client_ch, server_ch)
}

/// Open a client stream holding [`MSG`]
fn open(pair: &mut Pair, ch: ConnectionHandle) -> StreamId {
	let s = pair.client_streams(ch).open(Dir::Uni, Default::default()).unwrap();
	pair.client_send(ch, s).write(&mut &MSG[..]).unwrap();
	s
}

/// Give the client's stream up once its data can't arrive within `after`
fn set(pair: &mut Pair, ch: ConnectionHandle, s: StreamId, after: Duration) {
	let at = pair.time.saturating_add(after);
	pair.client_send(ch, s)
		.set_deadline(Some(send::Deadline::new(at, CODE)))
		.unwrap();
}

/// Transmit what the client has pending and lose it
fn lose(pair: &mut Pair) {
	pair.client.drive(pair.time, pair.server.addr);
	assert!(!pair.client.outbound.is_empty(), "nothing to lose");
	pair.client.outbound.clear();
}

/// What the server reads of the client's next stream, and the code it was reset with, or `None`
/// if it finished or waits for more
fn read(pair: &mut Pair, ch: ConnectionHandle) -> (Vec<u8>, Option<VarInt>) {
	let s = pair.server_streams(ch).accept(Dir::Uni).expect("a stream");
	let mut recv = pair.server_recv(ch, s);
	let mut chunks = recv.test_reader();
	let mut data = Vec::new();
	loop {
		match chunks.try_next(usize::MAX) {
			Poll::Ready(Ok(Some(chunk))) => data.extend_from_slice(&chunk),
			Poll::Ready(Err(recv::Error::Reset(code))) => return (data, Some(code)),
			Poll::Ready(Err(error)) => panic!("reading: {error}"),
			Poll::Ready(Ok(None)) | Poll::Pending => return (data, None),
		}
	}
}

fn given_up(pair: &mut Pair, ch: ConnectionHandle) -> connection::DeadlineStats {
	pair.client_conn_mut(ch).stats().deadline
}

/// Lost data that no longer has time to arrive is not sent again: the stream is reset, and its
/// writer sees it stopped with the deadline's code.
#[test]
fn lost_too_late() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connect();
	let s = open(&mut pair, client_ch);
	set(&mut pair, client_ch, s, 3 * LATENCY);
	lose(&mut pair);
	let retransmitted = crate::sim::retransmitted_stream_bytes();
	let waiter = Counter::new();
	assert!(pair.client_send(client_ch, s).poll_stopped(&waiter).is_pending());
	let written = pair.client_send(client_ch, s).offset();
	assert!(pair.client_send(client_ch, s).poll_acked(&waiter, written).is_pending());
	pair.drive();

	assert_eq!(waiter.wakes(), 2, "both waits end");
	assert_eq!(
		pair.client_send(client_ch, s).poll_acked(&waiter, written),
		Poll::Ready(Err(send::Error::Stopped(CODE)))
	);
	assert_eq!(crate::sim::retransmitted_stream_bytes(), retransmitted);
	assert_eq!(read(&mut pair, server_ch), (Vec::new(), Some(CODE)));
	assert_eq!(given_up(&mut pair, client_ch).streams, 1);
	assert_eq!(pair.client_send(client_ch, s).stopped(), Ok(Some(CODE)));
	assert_eq!(
		pair.client_send(client_ch, s).try_write(&mut &MSG[..]),
		Poll::Ready(Err(send::Error::Stopped(CODE)))
	);
	assert_eq!(pair.client_send(client_ch, s).end(), Ok(Some(send::End::Stopped(CODE))));
}

/// Lost data with time left is sent again as ever, and a deadline that passes once it arrived
/// changes nothing.
#[test]
fn lost_in_time() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connect();
	let s = open(&mut pair, client_ch);
	set(&mut pair, client_ch, s, 20 * LATENCY);
	lose(&mut pair);
	pair.drive();
	pair.time = pair.time.saturating_add(20 * LATENCY);
	pair.client_send(client_ch, s).finish().unwrap();
	pair.drive();

	assert_eq!(read(&mut pair, server_ch), (MSG.to_vec(), None));
	assert_eq!(given_up(&mut pair, client_ch).streams, 0);
	assert_eq!(pair.client_send(client_ch, s).end(), Ok(Some(send::End::Finished)));
}

/// The reset still delivers the prefix the deadline names, whatever was lost of it.
#[test]
fn keeps_the_prefix() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connect();
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &MSG[..HEADER]).unwrap();
	let mut deadline = send::Deadline::new(pair.time.saturating_add(LATENCY), CODE);
	deadline.offset = Some(pair.client_send(client_ch, s).offset());
	pair.client_send(client_ch, s).write(&mut &MSG[HEADER..]).unwrap();
	pair.client_send(client_ch, s).set_deadline(Some(deadline)).unwrap();
	lose(&mut pair);
	pair.drive();

	assert_eq!(read(&mut pair, server_ch), (MSG[..HEADER].to_vec(), Some(CODE)));
}

/// Data that waited past its deadline to be sent at all, as behind a full congestion window, is
/// given up too, and frees the send window it held.
#[test]
fn never_sent() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connect();
	let window = MSG.len() as u64;
	pair.client_conn_mut(client_ch).set_send_window(window);
	let s = open(&mut pair, client_ch);
	set(&mut pair, client_ch, s, 2 * LATENCY);
	let next = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert!(
		pair.client_send(client_ch, next).try_write(&mut &MSG[..]).is_pending(),
		"the first stream holds the window"
	);
	pair.time = pair.time.saturating_add(2 * LATENCY);
	let streams = pair.client_conn_mut(client_ch).stats().frame_tx.stream;
	pair.drive_client();

	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.stream, streams);
	assert_eq!(given_up(&mut pair, client_ch).streams, 1);
	pair.client_send(client_ch, next).write(&mut &MSG[..]).unwrap();
	pair.drive();
	assert_eq!(read(&mut pair, server_ch), (Vec::new(), Some(CODE)));
	assert_eq!(read(&mut pair, server_ch), (MSG.to_vec(), None));
}

/// During an outage nothing but a probe wakes the connection, yet data behind the full congestion
/// window is given up the moment it is late, rather than hold the send window until then.
#[test]
fn given_up_on_time() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = connect();
	let bulk = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, bulk)
		.write(&mut &vec![0; 100_000][..])
		.unwrap();
	let options = send::Options {
		priority: -1,
		..Default::default()
	};
	let s = pair.client_streams(client_ch).open(Dir::Uni, options).unwrap();
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	let after = 7 * LATENCY;
	let late = pair.time.saturating_add(after - LATENCY + Duration::from_nanos(1));
	set(&mut pair, client_ch, s, after);
	lose(&mut pair);
	while given_up(&mut pair, client_ch).streams == 0 {
		pair.time = pair.client.next_wakeup().expect("a wake at the deadline");
		assert!(pair.time <= late, "slept past the deadline");
		pair.client.drive(pair.time, pair.server.addr);
		pair.client.outbound.clear();
	}
	assert_eq!(pair.time, late);
}

/// Handling the timeout is enough to get past a deadline, since the caller may have no room to
/// transmit: one left due would have it handle the same timeout forever.
#[test]
fn given_up_without_transmitting() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = connect();
	let s = open(&mut pair, client_ch);
	set(&mut pair, client_ch, s, 2 * LATENCY);
	let now = pair.time.saturating_add(2 * LATENCY);
	let conn = pair.client_conn_mut(client_ch);
	assert!(conn.poll_timeout().is_some_and(|at| at <= now), "due");
	conn.handle_timeout(now);
	assert!(conn.poll_timeout().is_none_or(|at| at > now), "still due");
	assert_eq!(conn.stats().deadline.streams, 1);
}

/// The latest deadline counts, moved either way or withdrawn.
#[test]
fn moves() {
	let _guard = subscribe();
	for (after, kept) in [(Some(20 * LATENCY), true), (None, true), (Some(LATENCY), false)] {
		let (mut pair, client_ch, server_ch) = connect();
		let s = open(&mut pair, client_ch);
		set(&mut pair, client_ch, s, 3 * LATENCY);
		lose(&mut pair);
		match after {
			Some(after) => set(&mut pair, client_ch, s, after),
			None => pair.client_send(client_ch, s).set_deadline(None).unwrap(),
		}
		pair.drive();
		let expected = match kept {
			true => (MSG.to_vec(), None),
			false => (Vec::new(), Some(CODE)),
		};
		assert_eq!(read(&mut pair, server_ch), expected, "{after:?}");
		assert_eq!(given_up(&mut pair, client_ch).streams, u64::from(!kept), "{after:?}");
	}
}

/// Only data is late: a FIN telling the peer that it has every byte goes out regardless.
#[test]
fn bare_fin_is_never_late() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connect();
	let s = open(&mut pair, client_ch);
	set(&mut pair, client_ch, s, 3 * LATENCY);
	pair.drive();
	pair.time = pair.time.saturating_add(10 * LATENCY);
	pair.client_send(client_ch, s).finish().unwrap();
	lose(&mut pair);
	pair.drive();

	assert_eq!(given_up(&mut pair, client_ch).streams, 0);
	assert_eq!(read(&mut pair, server_ch), (MSG.to_vec(), None));
	assert_eq!(pair.client_streams(client_ch).send_streams(), 0, "the FIN arrived");
}

/// A stream its writer finished and let go of is given up all the same, and freed.
#[test]
fn released_stream() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connect();
	let s = open(&mut pair, client_ch);
	set(&mut pair, client_ch, s, 3 * LATENCY);
	pair.client_send(client_ch, s).finish().unwrap();
	lose(&mut pair);
	pair.client_send(client_ch, s).release();
	pair.drive();

	assert_eq!(read(&mut pair, server_ch), (Vec::new(), Some(CODE)));
	assert_eq!(given_up(&mut pair, client_ch).streams, 1);
	assert_eq!(pair.client_streams(client_ch).send_streams(), 0);
}

/// A quiesce promises the peer what was written, which its deadline doesn't take back.
#[test]
fn quiesced_stream_is_delivered() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connect();
	let s = open(&mut pair, client_ch);
	set(&mut pair, client_ch, s, 3 * LATENCY);
	lose(&mut pair);
	let waiter = Counter::new();
	for _ in 0..2 {
		// The second poll sends the reset, once the peer has what it waited for
		assert!(
			pair.client_conn_mut(client_ch)
				.poll_quiesce(&waiter, VarInt(9), &[])
				.is_pending()
		);
		pair.drive();
	}

	assert_eq!(read(&mut pair, server_ch), (MSG.to_vec(), Some(VarInt(9))));
	assert_eq!(given_up(&mut pair, client_ch).streams, 0);
}

/// A datagram whose deadline passed while it waited is dropped unsent, and one with time left or
/// no deadline goes out.
#[test]
fn datagrams() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connect();
	let now = pair.time;
	let mut send = |name: &'static [u8], after: Option<Duration>| {
		let mut datagrams = pair.client_datagrams(client_ch);
		match after {
			Some(after) => datagrams.send_by(name, Default::default(), now.saturating_add(after)),
			None => datagrams.send(name, Default::default()),
		}
		.unwrap();
	};
	send(b"late", Some(2 * LATENCY));
	send(b"in time", Some(4 * LATENCY));
	send(b"whenever", None);
	pair.time = now.saturating_add(2 * LATENCY);
	pair.drive();

	let mut received = Vec::new();
	while let Some(datagram) = pair.server_datagrams(server_ch).recv() {
		received.push(datagram);
	}
	received.sort();
	assert_eq!(received, [&b"in time"[..], b"whenever"]);
	let stats = pair.client_conn_mut(client_ch).stats();
	assert_eq!((stats.deadline.datagrams, stats.frame_tx.datagram), (1, 2));
}

/// The last packet of a burst is resent while its deadline still allows, though the probe timeout
/// falls past it.
#[test]
fn tail_probe() {
	let _guard = subscribe();
	for enabled in [true, false] {
		TAIL_PROBES.set(enabled);
		let (mut pair, client_ch, server_ch) = connect();
		// Settle the round trip's variance, so the peer's ACK delay is what separates the two
		for _ in 0..30 {
			pair.client_conn_mut(client_ch).ping();
			pair.drive();
		}
		let rtt = pair.client_conn_mut(client_ch).stats().path.rtt;
		let sent = pair.time;
		let s = open(&mut pair, client_ch);
		set(&mut pair, client_ch, s, rtt + LATENCY + Duration::from_millis(15));
		lose(&mut pair);
		pair.drive();
		TAIL_PROBES.set(true);

		let stats = given_up(&mut pair, client_ch);
		let expected = match enabled {
			true => (MSG.to_vec(), None),
			false => (Vec::new(), Some(CODE)),
		};
		assert_eq!(read(&mut pair, server_ch), expected, "enabled: {enabled}");
		assert_eq!((stats.probes, stats.streams), (u64::from(enabled), u64::from(!enabled)));
		assert!(pair.time > sent);
	}
}

/// A probe timeout that leaves time to resend is left alone, and an ACK in time cancels the probe.
#[test]
fn tail_probe_only_when_needed() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = connect();
	for _ in 0..30 {
		pair.client_conn_mut(client_ch).ping();
		pair.drive();
	}
	let asked = pair.client_conn_mut(client_ch).stats().frame_tx.immediate_ack;
	let s = open(&mut pair, client_ch);
	set(&mut pair, client_ch, s, 20 * LATENCY);
	lose(&mut pair);
	pair.drive();
	assert_eq!(given_up(&mut pair, client_ch).probes, 0);

	let s = open(&mut pair, client_ch);
	set(&mut pair, client_ch, s, 3 * LATENCY + Duration::from_millis(15));
	let retransmitted = crate::sim::retransmitted_stream_bytes();
	pair.drive();
	assert!(pair.client_conn_mut(client_ch).stats().frame_tx.immediate_ack > asked);
	assert_eq!(given_up(&mut pair, client_ch), Default::default());
	assert_eq!(crate::sim::retransmitted_stream_bytes(), retransmitted);
}

/// One stream of a random run
#[derive(Debug, Clone, Copy)]
struct Spec {
	/// When it is written, from the start
	at: Duration,
	len: usize,
	/// How long it has, if it has a deadline
	within: Option<Duration>,
	/// Whether the reset keeps the first [`HEADER`] bytes
	prefix: bool,
}

/// Over any path, each stream either arrives whole or is reset with its deadline's code, never
/// before it, and what is given up leaves nothing held. That nothing late is ever sent is asserted
/// as every packet is built.
#[test]
fn any_path() {
	let link = (
		0.0..0.2,
		0.0..0.2,
		0u64..40,
		proptest::option::of((50_000u64..1_000_000, 5_000u32..100_000)),
	)
		.prop_map(|(loss, reorder, delay, bottleneck)| {
			let mut link = Link::default();
			link.loss = loss;
			link.reorder = reorder;
			link.reorder_delay = Duration::from_millis(delay);
			link.bottleneck = bottleneck.map(|(rate, buffer)| Bottleneck::new(rate, buffer, false));
			link
		});
	let spec = (
		0u64..500,
		HEADER..30_000,
		proptest::option::of(0u64..600),
		any::<bool>(),
	)
		.prop_map(|(at, len, within, prefix)| Spec {
			at: Duration::from_millis(at),
			len,
			within: within.map(Duration::from_millis),
			prefix,
		});
	let cases = (any::<u64>(), link.clone(), link, proptest::collection::vec(spec, 1..12));
	super::sim::sweep(cases, |(seed, to_server, to_client, mut specs)| {
		specs.sort_by_key(|spec| spec.at);
		entropy::reseed(seed);
		let (mut pair, client_ch, server_ch) = connect();
		pair.to_server = to_server;
		pair.to_client = to_client;
		let start = pair.time;
		let mut ids = Vec::new();
		let mut ended = vec![None; specs.len()];
		let mut read = vec![0; specs.len()];
		while ended.iter().any(Option::is_none) {
			while let Some(spec) = specs
				.get(ids.len())
				.filter(|spec| start.saturating_add(spec.at) <= pair.time)
			{
				let s = pair
					.client_streams(client_ch)
					.open(Dir::Uni, Default::default())
					.unwrap();
				let mut send = pair.client_send(client_ch, s);
				send.write(&mut &[1; HEADER][..]).unwrap();
				let header = send.offset();
				send.write(&mut &vec![1; spec.len - HEADER][..]).unwrap();
				if let Some(within) = spec.within {
					let at = start.saturating_add(spec.at + within);
					let mut deadline = send::Deadline::new(at, CODE);
					deadline.offset = spec.prefix.then_some(header);
					send.set_deadline(Some(deadline)).unwrap();
				}
				send.finish().unwrap();
				ids.push(s);
			}
			prop_assert!(pair.time - start < Duration::from_secs(120), "stalled");
			let next = specs.get(ids.len()).map(|spec| start.saturating_add(spec.at));
			let now = pair.time;
			let stepped = pair.step();
			while pair.server_streams(server_ch).accept(Dir::Uni).is_some() {}
			for (index, &s) in ids.iter().enumerate() {
				if ended[index].is_some() {
					continue;
				}
				let mut recv = pair.server_recv(server_ch, s);
				let mut chunks = recv.test_reader();
				ended[index] = loop {
					match chunks.try_next(usize::MAX) {
						Poll::Ready(Ok(Some(chunk))) => read[index] += chunk.len(),
						Poll::Ready(Ok(None)) => break Some((now, None)),
						Poll::Ready(Err(recv::Error::Reset(code))) => break Some((now, Some(code))),
						// Not opened yet, as its first packet was lost
						Poll::Ready(Err(_)) | Poll::Pending => break None,
					}
				};
			}
			let arrivals = [&pair.client, &pair.server].map(|side| side.inbound.front().map(|x| x.0));
			let due = next.filter(|&at| at <= pair.time);
			if !stepped && due.is_none() && ended.iter().any(Option::is_none) {
				let Some(at) = arrivals.into_iter().chain([next]).flatten().min() else {
					return Err(TestCaseError::fail("deadlocked"));
				};
				pair.time = pair.time.max(at);
			}
		}
		let mut resets = 0;
		for ((spec, ended), read) in specs.iter().zip(&ended).zip(&read) {
			let (at, code) = ended.unwrap();
			let Some(code) = code else {
				prop_assert_eq!(*read, spec.len);
				continue;
			};
			resets += 1;
			prop_assert_eq!(code, CODE);
			prop_assert!(!spec.prefix || *read >= HEADER);
			let Some(within) = spec.within else {
				return Err(TestCaseError::fail("reset without a deadline"));
			};
			prop_assert!(
				at >= start.saturating_add(spec.at + within),
				"reset before its deadline"
			);
		}
		for link in [&mut pair.to_server, &mut pair.to_client] {
			*link = Link::default();
		}
		pair.drive();
		let stats = given_up(&mut pair, client_ch);
		// The peer may have read a stream whole though the reset was on its way
		prop_assert!(stats.streams >= resets, "{stats:?}, {resets} seen");
		prop_assert_eq!(pair.client_streams(client_ch).send_streams(), 0);
		Ok(())
	});
}
