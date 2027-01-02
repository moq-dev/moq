use crate::cid_generator::HashedConnectionIdGenerator;
use std::{
	collections::{BTreeMap, BTreeSet},
	convert::TryInto,
	iter, mem,
	net::{Ipv4Addr, Ipv6Addr, SocketAddr},
	num::{NonZeroU32, NonZeroU64},
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, Ordering},
	},
	task::Poll,
};

use assert_matches::assert_matches;
use bytes::{Buf, Bytes, BytesMut};
use hex_literal::hex;
use rustls::{
	RootCertStore,
	pki_types::{CertificateDer, PrivateKeyDer},
};
use tracing::info;

use super::*;
use crate::{
	Duration, Instant,
	cid_generator::{CidGenerator, RandomConnectionIdGenerator},
	congestion::{self, Controller, Factory, Metrics},
	connection::{Connection, Error as ConnectionError, waits::Counter},
	endpoint::{Accepting, Arrival, ConnectionHandle, DatagramEvent, Dial, Endpoint, Incoming, Received},
	frame::FrameType,
	packet::{FixedLengthConnectionIdParser, Header, InitialHeader, PartialDecode, SpaceId},
	range_set::ArrayRangeSet,
	transport_parameters::TransportParameters,
};
mod util;
use util::*;

mod ack_frequency;
mod address_discovery;
pub(crate) mod allocation;
mod characterize;
mod datagram_room;
mod key_limits;
mod multipath;
mod orig_dst_cid;
mod outage;
mod path_schedules;
mod probe;
mod provider;
mod quiesce;
mod rate;
mod realtime;
mod receive_ts;
mod recovery_model;
mod restart;
mod retired_cids;
mod rtt_window;
mod scream;
mod sim;
mod token;
mod unacked;
mod unprotected;

/// A datagram sent once the connection is lost, even while its close is still to be written,
/// fails with the loss instead of being queued for a packet that never goes out.
/// Which client datagram a `close_before_the_server_has_the_finished` run loses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LostFlight {
	None,
	/// The one carrying the Finished, sent before the close.
	Finished,
	/// The first close, which the client resends for the server's retransmitted handshake.
	Close,
}

/// A client that closes as soon as it is `Connected`, before its Finished has left, still lets
/// the server complete the handshake and read the application close.
/// Hands the client the server's flight without letting it transmit, as a pacer would.
fn connect_before_the_finished_leaves(pair: &mut Pair, config: client::Config) -> ConnectionHandle {
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();

	let mut buf = Vec::new();
	while let Some((recv_time, ecn, packet)) = pair.client.inbound.pop_front() {
		let server = pair.server.addr;
		let Some(DatagramEvent::ConnectionEvent(_, event)) = pair.client.endpoint.handle(
			recv_time,
			Received {
				remote: server,
				local_ip: None,
				ecn,
				data: packet,
				arrival: None,
			},
			&mut buf,
		) else {
			panic!("expected a connection event");
		};
		pair.client_conn_mut(client_ch).handle_event(event);
	}

	let client = pair.client_conn_mut(client_ch);
	assert!(has_handshake_data(client));
	assert!(is_connected(client));
	client_ch
}

/// A client certificate flight that fits the close packet but crowds out the coalesced 1-RTT close
/// falls back to the plain close, instead of resending the flight on every poll of a one-datagram
/// budget and never reaching the close.
fn close_before_the_server_has_the_finished(lost: LostFlight) {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = connect_before_the_finished_leaves(&mut pair, client_config());

	const REASON: &str = "whee";
	let now = pair.time;
	let server = pair.server.addr;
	if lost == LostFlight::Finished {
		pair.client.drive(now, server);
		assert!(!pair.client.outbound.is_empty());
		pair.client.outbound.clear();
	}
	pair.client_conn_mut(client_ch).close(now, VarInt(42), REASON.into());
	if lost == LostFlight::Close {
		pair.client.drive(now, server);
		assert!(!pair.client.outbound.is_empty());
		pair.client.outbound.clear();
	}
	pair.drive();

	let server_ch = pair.server.assert_accept();
	let server = pair.server_conn_mut(server_ch);
	assert!(has_handshake_data(server));
	assert!(is_confirmed(server));
	assert!(is_connected(server));
	assert_matches!(server.error(),
                    Some(ConnectionError::ApplicationClosed(
                        ApplicationClose { error_code: VarInt(42), reason }
                    )) if reason == REASON);
}

/// A reset answering a locally closed connection drains it without reporting a loss beyond the
/// local close's own
/// The token a secret gives a connection ID, computed outside this crate: changing it would leave
/// the connections open across an upgrade unanswered.
/// After a restart every peer's next packet draws a reset at once, so a reset secret answers
/// 1000 connections a second, still dropping a packet that arrives within 1ms of the last reset
/// The client reads CONNECTION_CLOSE after the server forgets the connection.
/// The client's reply triggers a reset before the application polls.
/// The application consumes the peer's close reason before the reset is processed.
/// Process CONNECTION_CLOSE followed by two resets in one batch. The first reset ends draining;
/// the second reaches the Drained state.
/// Leave the server's CONNECTION_CLOSE unread until the server discards its connection state.
fn server_closes_and_forgets(pair: &mut Pair, server_ch: ConnectionHandle, reason: &'static str) {
	pair.drive(); // Flush post-handshake traffic so the close is the only unread datagram.
	let now = pair.time;
	pair.server_conn_mut(server_ch).close(now, VarInt(42), reason.into());
	pair.drive_server();
	assert!(
		!pair.client.inbound.is_empty(),
		"server should have sent its CONNECTION_CLOSE"
	);

	while pair.server.known_connections() > 0 {
		pair.time = pair
			.server
			.next_wakeup()
			.expect("server should have its close timer armed");
		pair.drive_server();
	}

	// Use the client's read time so the reset reaches Draining. With the original timestamp,
	// the draining deadline would expire before the reset is processed.
	for (recv_time, _, _) in &mut pair.client.inbound {
		*recv_time = pair.time;
	}
}

/// Verify that stateless resets are rate-limited
/// A server that defers accepting an Initial has the handshake idle timeout to do so, not the
/// shorter idle timeout.
/// Verify that datagrams arriving while a connection is in the `Accepting` state (between
/// `start_accept` and `finish_accept`) are buffered in `incoming_buffers` and replayed into the
/// connection after `finish_accept`. Drives through the full handshake and clean shutdown to
/// confirm no endpoint state is leaked.
/// Verify that attempts in the `Accepting` state count toward `max_incoming`, so a second
/// connection attempt is refused while the first attempt is still between `start_accept`
/// and `finish_accept`.
/// The shared byte budget bounds what pending attempts hold, first datagram included, so Initials
/// stop being taken once it is spent however many slots remain.
/// An Initial larger than one attempt may hold is dropped, though the shared budget has room.
/// A retried Initial with a zero-length destination CID has nothing but its four-tuple to match a
/// retransmit on, which must reach the pending attempt rather than start a second one.
/// With zero-length CIDs a single `0x40` byte routes by four-tuple to a pending attempt, so a flood
/// of them must be bounded by what each buffered datagram holds, not by its few wire bytes.
/// Verify that when the handshake fails (here via ALPN mismatch) after `start_accept` has
/// reserved endpoint state, `finish_accept` releases the reserved CIDs and buffer, leaving no
/// endpoint state behind.
/// A server that asks for a second ClientHello (HelloRetryRequest) knows the name from the first,
/// but its handshake data waits for the protocol, which only the second one settles.
/// A server accepted before the rest of a multi-packet ClientHello arrives learns the client's
/// stream limits later, and must wake a core caller whose earlier open found none.
/// Each side tells its endpoint once that the connection stopped being active, before it drains,
/// so a shutdown waiting on every connection can stop at the first of these
/// A handshake the peer never answered stops being active as soon as it closes, so a shutdown
/// need not sit out the closing period for a close nobody will answer
/// Once the peer has answered, a close stays active until the peer's close comes back
/// A server whose very first Initial carries the client's CONNECTION_CLOSE is no longer active
/// the moment it accepts, so it tells its endpoint it is draining and arms its close timer. A
/// shutdown waiting on every connection would otherwise wait on it with nothing left to end it.
/// A client stopped past its idle timeout, as by SIGSTOP or a VM pause, times out on resuming
/// rather than letting the datagrams buffered while it was stopped revive the connection.
/// A connection closed while its congestion window is saturated must still deliver
/// CONNECTION_CLOSE to the peer promptly, rather than leaving the peer to discover the close via
/// its idle timeout (see https://github.com/quinn-rs/quinn/issues/2785)
fn test_flow_control(config: transport::Config, window_size: usize) {
	let _guard = subscribe();
	let stream_limited = config.stream_receive_window().into_inner() == window_size as u64;
	let mut pair = Pair::new(
		Default::default(),
		server::Config {
			transport: config,
			..server_config()
		},
	);
	let (client_ch, server_ch) = pair.connect();
	let msg = vec![0xAB; window_size + 10];

	// Stream reset before read
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	info!("writing");
	assert_eq!(pair.client_send(client_ch, s).write(&mut &msg[..]), Ok(window_size));
	assert_eq!(
		pair.client_send(client_ch, s).try_write(&mut &msg[window_size..]),
		Poll::Pending
	);
	pair.drive();
	info!("resetting");
	pair.client_send(client_ch, s).reset(VarInt(42)).unwrap();
	pair.drive();

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_eq!(chunks.next(usize::MAX).err(), Some(recv::Error::Reset(VarInt(42))));

	// Happy path
	info!("writing");
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert_eq!(pair.client_send(client_ch, s).write(&mut &msg[..]), Ok(window_size));
	assert_eq!(
		pair.client_send(client_ch, s).try_write(&mut &msg[window_size..]),
		Poll::Pending
	);

	pair.drive();
	let mut cursor = 0;
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	loop {
		match chunks.try_next(usize::MAX) {
			Poll::Ready(Ok(Some(chunk))) => {
				cursor += chunk.len();
			}
			Poll::Ready(Ok(None)) => {
				panic!("end of stream");
			}
			Poll::Pending => {
				break;
			}
			Poll::Ready(Err(e)) => {
				panic!("{}", e);
			}
		}
	}

	info!("finished reading");
	assert_eq!(cursor, window_size);
	// Lose the grant that releases the exhausted window. Count the frame, so a data loss or
	// an unrelated ACK cannot satisfy the activation proof.
	let grants = |pair: &mut Pair| {
		let stats = pair.server_conn_mut(server_ch).stats().frame_tx;
		if stream_limited {
			stats.max_stream_data
		} else {
			stats.max_data
		}
	};
	let before = grants(&mut pair);
	pair.to_client.loss = 1.0;
	drive_until(&mut pair, |pair| grants(pair) > before);
	let lost = grants(&mut pair);
	assert_eq!(
		pair.client_send(client_ch, s).try_write(&mut &msg[..]),
		Poll::Pending,
		"the dropped grant did not reach the sender"
	);
	pair.to_client.loss = 0.0;
	pair.drive();
	assert!(grants(&mut pair) > lost, "flow-control credit was retransmitted");
	info!("writing");
	assert_eq!(pair.client_send(client_ch, s).write(&mut &msg[..]), Ok(window_size));
	assert_eq!(
		pair.client_send(client_ch, s).try_write(&mut &msg[window_size..]),
		Poll::Pending
	);

	pair.drive();
	let mut cursor = 0;
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	loop {
		match chunks.try_next(usize::MAX) {
			Poll::Ready(Ok(Some(chunk))) => {
				cursor += chunk.len();
			}
			Poll::Ready(Ok(None)) => {
				panic!("end of stream");
			}
			Poll::Pending => {
				break;
			}
			Poll::Ready(Err(e)) => {
				panic!("{}", e);
			}
		}
	}
	assert_eq!(cursor, window_size);

	info!("finished reading");
}

/// With no `receive_window` set, one peer can make the other buffer at most 4 MiB across all of its
/// streams, however many it opens.
/// Runs `pair` idle well past `idle_timeout`, asserting neither side closes or turns stale, and
/// returns the gaps between the instants either side sends: each probes once the other has been
/// unheard for its interval, so whichever side probes first sets the cadence.
fn idle_keep_alive_gaps(
	pair: &mut Pair,
	client_ch: ConnectionHandle,
	server_ch: ConnectionHandle,
	idle_timeout: Duration,
) -> Vec<Duration> {
	let end = pair.time.saturating_add(20 * idle_timeout);
	let sent = |pair: &mut Pair| {
		pair.client_conn_mut(client_ch).stats().path.sent_packets
			+ pair.server_conn_mut(server_ch).stats().path.sent_packets
	};
	let mut last_sent = sent(pair);
	let mut last = pair.time;
	let mut gaps = Vec::new();
	while pair.time < end {
		if !pair.step()
			&& let Some(time) = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup())
		{
			pair.time = time;
		}
		assert!(!pair.client_conn_mut(client_ch).is_closed());
		assert!(!pair.server_conn_mut(server_ch).is_closed());
		assert!(
			!pair.client_conn_mut(client_ch).is_stale(),
			"client stale at {:?}",
			pair.time
		);
		assert!(
			!pair.server_conn_mut(server_ch).is_stale(),
			"server stale at {:?}",
			pair.time
		);
		// Packets both sides send at one instant, a probe and its answer, are one exchange.
		let now = sent(pair);
		if now != last_sent && pair.time > last {
			gaps.push(pair.time - last);
			last = pair.time;
		}
		last_sent = now;
	}
	gaps
}

/// A peer advertising the smallest idle timeout the wire carries still idles on three probe
/// timeouts, so it draws PINGs no faster than those allow, and the connection stays up.
/// The derived interval follows the local idle timeout whenever it is the smaller one.
/// An explicit PING interval no shorter than the negotiated idle timeout falls back to the derived
/// interval. An unset interval also derives from the peer's shorter idle timeout.
/// The largest idle timeout the wire carries derives a keep-alive too far out to schedule for the
/// end that sets it, which must not panic it or a peer without one.
/// A server writing as soon as it accepts, before the client's Finished, sends that 0.5-RTT data
/// in its first flight: the client reads it the moment its own handshake completes, having sent
/// the server nothing more.
/// Make `datagram` a slice of a larger receive batch, and return the rest of the batch
fn batched(datagram: &mut BytesMut) -> Bytes {
	let mut batch = BytesMut::from(&datagram[..]);
	batch.resize(64 * 1024, 0);
	*datagram = batch.split_to(datagram.len());
	batch.freeze()
}

/// A loss probe ended short by a datagram that fills a whole probe, but not one behind a PING,
/// ends the GSO batch instead of repeating its tiny size for the stream data queued behind.
/// The first probe carries the lost stream data and any STOP_SENDING,
/// whether the control frame rode with the data or in a later packet.
/// Where a lost STOP_SENDING goes relative to the lost stream data
#[derive(Clone, Copy, PartialEq)]
enum ControlFrame {
	SamePacket,
	LaterPacket,
}

fn tail_loss_probe_resends(control: Option<ControlFrame>) {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let stopped = control.map(|_| {
		let s = pair
			.server_streams(server_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		pair.server_send(server_ch, s).write(&mut &b"hi"[..]).unwrap();
		pair.drive();
		assert_eq!(pair.client_streams(client_ch).accept(Dir::Uni), Some(s));
		s
	});
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &b"hello"[..]).unwrap();
	pair.client_send(client_ch, s).finish().unwrap();
	if control == Some(ControlFrame::LaterPacket) {
		pair.drive_client();
	}
	if let Some(stopped) = stopped {
		pair.client_recv(client_ch, stopped).stop(VarInt(42)).unwrap();
	}
	pair.drive_client();
	// It is all lost, and so is every ACK the server sends from here on
	let packets = if control == Some(ControlFrame::LaterPacket) {
		2
	} else {
		1
	};
	assert_eq!(pair.server.inbound.len(), packets);
	pair.server.inbound.clear();
	pair.to_client.loss = 1.0;
	let before = pair.server_conn_mut(server_ch).stats().frame_rx;

	// Only the first probe reaches the server
	let start = pair.time;
	loop {
		pair.drive_client();
		if !pair.server.inbound.is_empty() {
			break;
		}
		assert!(pair.step(), "the connection went idle");
		assert!(pair.time - start < Duration::from_secs(10), "the client never probed");
	}
	pair.server.inbound.truncate(1);
	pair.to_server.loss = 1.0;
	while !pair.server.inbound.is_empty() {
		assert!(pair.step(), "the connection went idle");
	}

	let after = pair.server_conn_mut(server_ch).stats().frame_rx;
	assert!(after.stream > before.stream, "the first probe left out the data");
	assert_eq!(
		after.stop_sending - before.stop_sending,
		u64::from(control.is_some()),
		"the first probe left out the control frame"
	);
	assert_eq!(after.ping, before.ping, "the probe carried data, so it needed no PING");
}

/// Writes more than a congestion window to a stream in a group at `stream`, queues datagrams in
/// a group at `datagram`, and returns how many datagrams the first flight carried.
fn first_flight_datagrams(stream: i64, datagram: i64) -> usize {
	const DATAGRAMS: usize = 8;
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let conn = pair.server_conn_mut(server_ch);
	let streams = conn.send_groups().open(stream);
	let datagrams = conn.send_groups().open(datagram);
	let s = conn
		.streams()
		.open(
			Dir::Uni,
			send::Options {
				group: Some(&streams),
				priority: 0,
			},
		)
		.unwrap();
	conn.send_stream(s).write(&mut &[0; 256 * 1024][..]).unwrap();
	for _ in 0..DATAGRAMS {
		let options = send::Options {
			group: Some(&datagrams),
			priority: 0,
		};
		conn.datagrams().send(Bytes::from(vec![1; 100]), options).unwrap();
	}

	// One congestion-limited flight.
	pair.drive_server();
	pair.drive_client();
	assert!(pair.client_streams(client_ch).accept(Dir::Uni).is_some());
	let mut first = 0;
	while pair.client_datagrams(client_ch).recv().is_some() {
		first += 1;
	}

	// Nothing is dropped, only ordered.
	pair.drive();
	let mut rest = 0;
	while pair.client_datagrams(client_ch).recv().is_some() {
		rest += 1;
	}
	assert_eq!(first + rest, DATAGRAMS);
	first
}

/// A datagram of the advertised maximum size is a valid frame, so its queue metadata
/// overflowing the receive buffer drops it rather than closing the connection.
/// RFC 9221's `max_datagram_frame_size` counts the frame type and length, so a 1200-byte limit
/// (quicly's) carries a 1197-byte payload behind a 2-byte length
/// Ensures that exchanging data on a client-initiated bidirectional stream works past the initial
/// stream window.
/// A server counts the client's first datagram toward its anti-amplification budget as it crossed
/// the wire, AEAD tag included
/// A server left less anti-amplification budget than its worst-case packet still probes a lost
/// Handshake at its actual size, with a PING when its queued CRYPTO does not fit
/// As [`amplification_limited_server_probes_handshake`], with the client's Initial ACK lost too:
/// the server's Initial probe, padded to 1200 bytes, cannot fit, so the Handshake one stands in
/// As [`amplification_limited_server_probes_handshake_for_initial`], with a budget that holds a
/// Handshake packet at its worst-case size but not a padded Initial, and a congestion window too
/// full for either: the Handshake probe stands in all the same, which no window holds back
/// The ACK-eliciting frame a server's probe carries
enum Probe {
	Ping,
	Crypto,
}

/// Loses the client's Finished, and its Initial ACK unless `initial_ack_arrives`, then requires
/// the server's probes to fit an anti-amplification budget of `budget` bytes, carrying `probe`
fn probe_within_budget(mut pair: Pair, initial_ack_arrives: bool, budget: u64, probe: Probe) {
	let _guard = subscribe();
	pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	let server_ch = *pair.server.connections.keys().next().unwrap();

	pair.client.drive(pair.time, pair.server.addr);
	for (_, datagram) in pair.client.outbound.drain(..) {
		if initial_ack_arrives && datagram[0] & 0x30 == 0 {
			let initial = &datagram[..initial_packet_len(&datagram)];
			pair.server.inbound.push_back((pair.time, None, initial.into()));
		}
	}
	pair.server.drive(pair.time, pair.client.addr);
	pair.server.outbound.clear();
	assert!(!is_connected(pair.server_conn_mut(server_ch)));
	// The server's first probes go out, and are lost, while the budget still carries them
	advance_until_sent(&mut pair);
	pair.server.outbound.clear();

	let conn = pair.server_conn_mut(server_ch);
	if let Probe::Crypto = probe {
		let room = conn.congestion_window();
		assert!(
			room < budget,
			"the window leaves {room} bytes, letting the probe through anyway"
		);
	}

	conn.set_anti_amplification_budget(budget);
	let before = conn.stats().frame_tx;
	advance_until_sent(&mut pair);

	let sent: Vec<_> = pair.server.outbound.drain(..).collect();
	let total: usize = sent.iter().map(|(_, datagram)| datagram.len()).sum();
	assert!(total as u64 <= budget, "the probes overran the budget");
	for (_, datagram) in &sent {
		assert_eq!(datagram[0] & 0x30, 0x20, "a probe is not a Handshake packet");
	}
	let after = pair.server_conn_mut(server_ch).stats().frame_tx;
	match probe {
		Probe::Ping => assert_eq!(after.ping, before.ping + 1, "the probe elicits no ACK"),
		Probe::Crypto => assert!(after.crypto > before.crypto, "the probe carries no CRYPTO"),
	}
}

/// Advances the server alone until it sends, which the pacer may wake it for before its probe
/// timer does
fn advance_until_sent(pair: &mut Pair) {
	while pair.server.outbound.is_empty() {
		pair.time = pair.server.next_wakeup().expect("the server never probed");
		pair.server.drive(pair.time, pair.client.addr);
	}
}

/// The length of the Initial packet that opens `datagram`, ahead of any coalesced behind it
fn initial_packet_len(datagram: &[u8]) -> usize {
	let varint = |at: usize| -> (u64, usize) {
		let len = 1 << (datagram[at] >> 6);
		let value = datagram[at + 1..at + len]
			.iter()
			.fold(u64::from(datagram[at] & 0x3f), |acc, b| (acc << 8) | u64::from(*b));
		(value, len)
	};
	// flags + version, then each connection ID behind its length
	let mut at = 1 + 4;
	at += 1 + usize::from(datagram[at]);
	at += 1 + usize::from(datagram[at]);
	let (token, len) = varint(at);
	at += len + token as usize;
	let (length, len) = varint(at);
	at + len + length as usize
}

/// Ensures that the client sends an anti-deadlock probe after an incomplete server's first flight
/// A client that has heard only an ACK-only Initial, its ClientHello acknowledged and the server's
/// flight lost, acknowledges it in its probe, so the server can declare that flight lost
/// A server that sends HANDSHAKE_DONE before the client sent its Handshake flight leaves the client
/// no Initial keys, which it would otherwise drop only on sending that flight
/// The ack-eliciting frames the client has sent, which its probes carry
fn client_probes(pair: &mut Pair, ch: ConnectionHandle) -> u64 {
	let stats = pair.client_conn_mut(ch).stats();
	stats.frame_tx.stream + stats.frame_tx.ping + stats.frame_tx.immediate_ack
}

/// Drive the pair for `outage` with the client's packets lost, and the server's too unless
/// `one_way`, the server pinging every `ping` if set. Returns when, from the outage's start, the
/// client sent ack-eliciting frames.
fn probe_through_outage(
	pair: &mut Pair,
	(client_ch, server_ch): (ConnectionHandle, ConnectionHandle),
	outage: Duration,
	one_way: bool,
	ping: Option<Duration>,
) -> Vec<Duration> {
	pair.to_server.loss = 1.0;
	pair.to_client.loss = if one_way { 0.0 } else { 1.0 };
	let start = pair.time;
	let end = start.saturating_add(outage);
	let mut next_ping = ping.map(|_| start);
	let mut sent = client_probes(pair, client_ch);
	let mut probes = Vec::new();
	loop {
		if let (Some(at), Some(every)) = (next_ping, ping)
			&& at <= pair.time
		{
			pair.server_conn_mut(server_ch).ping();
			next_ping = Some(at.saturating_add(every));
		}
		pair.drive_client();
		pair.drive_server();
		let now = client_probes(pair, client_ch);
		if now > sent {
			probes.push(pair.time - start);
			sent = now;
		}
		let next = [pair.client.next_wakeup(), pair.server.next_wakeup(), next_ping]
			.into_iter()
			.flatten()
			.min();
		match next {
			Some(t) if t < end => pair.time = pair.time.max(t),
			_ => break,
		}
	}
	pair.time = end;
	pair.to_server.loss = 0.0;
	pair.to_client.loss = 0.0;
	probes
}

/// Connect `pair` over a 20 ms RTT, the client's last packet a PING whose ACK it has, so no
/// packet the server sends after it acknowledges anything new
fn settled_pair(pair: Pair) -> (Pair, ConnectionHandle, ConnectionHandle) {
	settled_pair_with(pair, client_config())
}

/// [`settled_pair`], the client dialing with `config`
fn settled_pair_with(mut pair: Pair, config: client::Config) -> (Pair, ConnectionHandle, ConnectionHandle) {
	pair.latency = Duration::from_millis(10);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	pair.drive();
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	(pair, client_ch, server_ch)
}

/// Drive the pair until `done` holds, returning when it first did
fn drive_until(pair: &mut Pair, mut done: impl FnMut(&mut Pair) -> bool) -> Instant {
	loop {
		pair.drive_client();
		pair.drive_server();
		if done(pair) {
			return pair.time;
		}
		let next = [pair.client.next_wakeup(), pair.server.next_wakeup()]
			.into_iter()
			.flatten()
			.min()
			.expect("the connection went idle");
		pair.time = pair.time.max(next);
	}
}

/// Assert that each gap between `probes` is about twice the one before for two backoffs, and then
/// holds: an established connection's probe timeout stops at four times its base
fn assert_backs_off(probes: &[Duration]) {
	let gaps: Vec<_> = probes.windows(2).map(|sends| sends[1] - sends[0]).collect();
	assert!(gaps.len() >= 5, "{probes:?}");
	for (backoffs, gaps) in gaps.windows(2).enumerate() {
		let (gap, next) = (gaps[0], gaps[1]);
		match backoffs < 2 {
			true => assert!(next >= gap.mul_f32(1.9), "the client backs off: {probes:?}"),
			false => assert!(
				next >= gap.mul_f32(0.9) && next <= gap.mul_f32(1.1),
				"the client's backoff holds at its cap: {probes:?}"
			),
		}
	}
}

/// A path that drops everything for 5 s with the client's data in flight: the client's probes
/// back off while it hears nothing, and once the server is heard again the next one goes out
/// then, not at the backed-off timer.
/// While only the client's packets are lost, a server heard every 50 ms says nothing of the
/// path the client's probes take, so they back off as if it were silent.
/// A packet the client handles in the instant its data goes out came before the data, so a probe
/// timeout with nothing heard after it still brings the next probe forward.
/// A peer heard from a new address moves the connection to a path with nothing in flight, so
/// there is no probe to bring forward, even when a timer runs before anything is sent on it.
/// A packet from another address, as after a NAT rebinding, doesn't cancel the CONNECTION_CLOSE a
/// closed connection still owes the validated one (RFC 9000 section 10.2.1)
/// A closing endpoint sends only CONNECTION_CLOSE (RFC 9000 §10.2.1), so the PATH_CHALLENGE a
/// migration queued for the previous path never goes out after a close, and the close is the
/// first transmit, as drivers that publish a local close once it is sent rely on.
/// A Version Negotiation packet carries no packet protection, so anyone on the path can send
/// one: it is not the peer heard again, and brings no probe forward.
/// A client's lost Finished is probed at the Handshake space's own PTO, not one
/// still backed off from Initials lost before it (RFC 9002 A.11).
/// A lost ACK of a multi-datagram flight's head is repeated in the next packet the receiver
/// sends in that space, so the sender learns the head arrived without waiting on another ACK.
/// A server whose flight was lost re-sends it when the client repeats its ClientHello, rather than
/// at its own PTO (RFC 9002 §6.2.3)
/// A client that gets the server's Handshake packets without the ServerHello before them asks
/// for it again at once, rather than at its PTO (RFC 9002 §6.2.3)
/// A server's handshake PTO carries its whole lost flight, Initial and Handshake coalesced, so the
/// probe's first datagram alone completes the client's handshake
/// CRYPTO recovered early goes ahead of a flight the anti-amplification limit still holds back,
/// since a client buffers only so far past the offset it is missing
/// A requeued handshake flight goes out in offset order, behind none of its later bytes.
///
/// The client, with a 4 KiB crypto buffer, holds the flight up to the datagram lost at offset
/// 4420. Its retransmission is lost too, and the flight's tail never arrived, so a probe re-sends
/// both; a tail ahead of the retransmission lands past the client's buffer and closes it.
/// A server lacking the client's Finished acknowledges the client's ACK-only Handshake packet in
/// an ack-eliciting one, once: a client that only ACKs the server's PING otherwise never learns
/// its Finished was lost, nor that its address is validated, so its PTO stays backed off (RFC 9002
/// §6.2.1)
/// An ACK buffered behind a lost Finished must not stretch the server's probe timeout past
/// the client's idle deadline. Until HANDSHAKE_DONE the client cannot probe its lost request.
/// With a 300ms initial PTO, the third probe is due after 2.1s, beyond the 2s idle timeout.
/// The handshake timeout governs until the handshake completes.
/// A handshake idle timeout too long to add to an `Instant` never fires, instead of panicking.
/// Once established, a connection whose peer goes silent idles out at the negotiated idle
/// timeout, not the longer handshake idle timeout.
/// The server can send its full anti-amplification allowance across a shallow link.
/// Generate a big fat certificate that can't fit inside the initial anti-amplification limit
fn big_cert_and_key() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
	cert_with_names(1000)
}

/// Vary the certificate size to control how many datagrams carry the first flight.
fn cert_with_names(names: usize) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
	let cert = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let mut params = rcgen::CertificateParams::new(
			Some("localhost".into())
				.into_iter()
				.chain((0..names).map(|x| format!("foo_{x}")))
				.collect::<Vec<_>>(),
		)?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok(rcgen::CertifiedKey { cert, signing_key })
	})()
	.unwrap();

	(
		cert.cert.into(),
		PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into()),
	)
}

/// An MTU probe is ack-eliciting data like any other, so a congestion window too small for it
/// holds it back
/// A lost ACK-only packet reached no congestion response, so a late ACK of it proves none
/// spurious, and a real response stays in place
/// A pair whose client overtakes PINGs on demand with [`overtake`], 10 ms apart
///
/// Packet numbers are consecutive, so a skipped one never widens a gap.
fn reordering_pair() -> (Pair, ConnectionHandle) {
	let mut pair = Pair::default();
	// A PING arrives a millisecond or two late, inside the time threshold of 9/8 RTT, which with
	// no delay would bottom out at a millisecond
	pair.latency = Duration::from_millis(10);
	let (client_ch, _) = pair.connect_without_ack_frequency(client_config_with_deterministic_pns());
	pair.drive();
	(pair, client_ch)
}

/// Delivers a client PING behind the later ones `bursts` adds up to, which the server
/// acknowledges a burst at a time, then the late PING's ACK behind one more PING
fn overtake(pair: &mut Pair, client_ch: ConnectionHandle, bursts: &[usize]) {
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let (_, ecn, held) = pair.server.inbound.pop_back().expect("the PING is in flight");
	for &burst in bursts {
		for _ in 0..burst {
			pair.client_conn_mut(client_ch).ping();
			pair.drive_client();
		}
		pair.time = pair.time.saturating_add(Duration::from_millis(1));
	}
	let (arrival, ..) = *pair.server.inbound.back().expect("the later PINGs are in flight");
	pair.server
		.inbound
		.push_back((arrival.saturating_add(Duration::from_millis(1)), ecn, held));
	// The pair idles once no timer runs, with the ACK of the late PING still in flight; one more
	// PING waits behind it
	pair.drive();
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
}

/// A packet overtaken by more than the packet threshold is declared lost, until its late ACK
/// shows the path reorders that far: the same reordering again is no loss (RFC 9002 section
/// 6.1.1), so a path that reorders stops reading as a lossy one
/// Reordering deeper than the cap raises the packet threshold only to the cap, 20: a packet 19
/// later ones overtake is no loss, and one 20 overtake is lost again
/// A path MTU past a 2-byte Length field's 16,383 bytes still carries long-header packets: a
/// server Handshake flight bigger than that, and a client Initial padded to such a `min_mtu`.
/// Like [`Pair::step`], but the server's datagrams that `lose` selects never leave it
///
/// Returns false once neither endpoint has anything scheduled.
fn step_losing_server_datagrams(pair: &mut Pair, lose: impl Fn(&[u8]) -> bool) -> bool {
	step_losing_datagrams(pair, |from, datagram| from == Side::Server && lose(datagram))
}

/// Like [`Pair::step`], but the datagrams that `lose` selects never leave the side it is told sent
/// them, asked once for each in the order they leave
///
/// Returns false once neither endpoint has anything scheduled.
fn step_losing_datagrams(pair: &mut Pair, mut lose: impl FnMut(Side, &[u8]) -> bool) -> bool {
	pair.client.drive(pair.time, pair.server.addr);
	pair.client
		.outbound
		.retain(|(_, datagram)| !lose(Side::Client, datagram));
	pair.drive_client();
	pair.server.drive(pair.time, pair.client.addr);
	pair.server
		.outbound
		.retain(|(_, datagram)| !lose(Side::Server, datagram));
	pair.drive_server();

	match min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()) {
		Some(t) => {
			pair.time = pair.time.max(t);
			true
		}
		None => false,
	}
}

/// A packet that asks for no ACK draws none, marked CE or not (RFC 9000 section 13.2.1), so an
/// exchange over a path that marks both directions ends with the ACK of its last PING
fn setup_ack_frequency_test(max_ack_delay: Duration) -> (Pair, ConnectionHandle, ConnectionHandle) {
	let mut client_config = client_config_with_deterministic_pns();
	let ack_freq_config = transport::ack_frequency::Config {
		ack_eliciting_threshold: 10u32.into(),
		max_ack_delay: Some(max_ack_delay),
		..transport::ack_frequency::Config::default()
	};
	client_config.transport.ack_frequency = Some(ack_freq_config);
	client_config.transport.mtu_discovery = false; // To keep traffic cleaner
	client_config.transport.initial_rtt = Duration::from_millis(10); // To avoid delays from pacing

	let mut pair = Pair::default_with_deterministic_pns();
	pair.latency = Duration::from_millis(10); // Need latency to avoid an RTT = 0
	let (client_ch, server_ch) = pair.connect_with(client_config);
	pair.drive();

	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.ack_frequency, 1);
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.ping, 0);
	(pair, client_ch, server_ch)
}

/// Verify that max ACK delay is counted from the first ACK-eliciting packet
/// A lost ACK_FREQUENCY frame is sent again, though the delay it asked for has not changed
/// A Handshake ACK leaves the timer that sends a pending 1-RTT ACK running
fn stream_chunks(mut recv: recv::Stream<'_>) -> Vec<u8> {
	let mut buf = Vec::new();

	let mut chunks = recv.test_reader();
	while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
		buf.extend(chunk);
	}

	buf
}

/// Verify that an endpoint which receives but does not send ACK-eliciting data still receives ACKs
/// occasionally. This is not required for conformance, but makes loss detection more responsive and
/// reduces receiver memory use.
/// Initials rejected under saturation (here via `max_incoming(0)`) are dropped without
/// sending a response: the client times out rather than receiving a CONNECTION_REFUSED.
/// A path MTU above the default controller's 1200-based initial window still lets the first
/// Initial leave: a window smaller than one datagram would block it, and no ACK would ever come.
/// The MTU a congestion controller learned, as the transport reported it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MtuEvent {
	/// A controller was built for a path at this MTU
	Build(u16),
	/// A controller was told the path MTU changed
	Update(u16),
}

type MtuLog = Arc<Mutex<Vec<MtuEvent>>>;

/// Records the MTU its controller starts at and every update after.
#[derive(Clone)]
struct MtuRecorder(MtuLog);

impl Controller for MtuRecorder {
	fn on_sent(&mut self, _sent: congestion::Sent, _packet: &mut congestion::Packet) {}

	fn on_ack(&mut self, _ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {}

	fn on_loss(&mut self, _loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {}

	fn on_ce(&mut self, _ce: congestion::Ce) {}

	fn on_mtu_update(&mut self, new_mtu: u16) {
		self.0.lock().unwrap().push(MtuEvent::Update(new_mtu));
	}

	fn window(&self) -> u64 {
		u64::MAX / 2
	}

	fn pace(&mut self, _now: Instant, _bytes: u64) -> Option<Instant> {
		None
	}

	fn metrics(&self) -> Metrics {
		Metrics::default()
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}
}

/// Shares one log among every controller it builds, one per path.
#[derive(Default)]
struct MtuRecorderFactory(MtuLog);

impl Factory for MtuRecorderFactory {
	fn build(self: Arc<Self>, init: congestion::Init) -> Box<dyn Controller> {
		self.0.lock().unwrap().push(MtuEvent::Build(init.mtu));
		Box::new(MtuRecorder(self.0.clone()))
	}
}

/// A peer `max_udp_payload_size` below the initial MTU reaches the congestion controller, which
/// sizes its minimum window and pacing burst by the path MTU.
/// Verify that UDP datagrams are padded to MTU if specified in the transport config.
/// Verify that a large application datagram is sent successfully when an ACK frame too large to fit
/// alongside it is also queued, in exactly 2 UDP datagrams.
/// Verify that datagrams that no longer fit the path MTU are dropped from the send buffer.
/// Ensure that a connection can be made when a preferred address is advertised by the server,
/// regardless of whether the address is actually used.
/// A connection frees the handshake's spaces once the handshake is confirmed, on whichever route
/// it runs, and a handshake packet arriving after that finds no keys and is dropped
/// A CONNECTION_CLOSE frame of type 0x1d must be rejected in an Initial packet
///
/// RFC 9000 §12.4 Table 3 lists CONNECTION_CLOSE with the packet-type marker `ih01`, defined as
/// "Only a CONNECTION_CLOSE frame of type 0x1c can appear in Initial or Handshake packets", and
/// §12.4 requires that "An endpoint MUST treat receipt of a frame in a packet type that is not
/// permitted as a connection error of type PROTOCOL_VIOLATION". §12.5 repeats the rule:
/// "CONNECTION_CLOSE frames signaling application errors (type 0x1d) MUST only appear in the
/// application data packet number space."
/// Releases packets at `rate` bytes per second, one at a time, for test controllers.
#[derive(Debug, Clone, Default)]
struct TestPacer {
	/// When the next packet may leave.
	next: Option<Instant>,
}

impl TestPacer {
	fn on_sent(&mut self, now: Instant, bytes: u16, rate: u64) {
		let start = self.next.map_or(now, |next| next.max(now));
		self.next = Some(start.saturating_add(Duration::from_secs_f64(f64::from(bytes) / rate as f64)));
	}

	fn pace(&self, now: Instant) -> Option<Instant> {
		self.next.filter(|&next| next > now)
	}
}

/// A controller whose window is effectively unbounded but which always paces at a low rate, so
/// the only thing that can ever block a send is the pacer. Counts how many times the connection
/// reports the spec's `C.is_cwnd_limited` signal.
#[derive(Debug)]
struct PacingOnlyController {
	cwnd_limited_reports: Arc<AtomicU64>,
	pacer: TestPacer,
}

impl PacingOnlyController {
	/// 1 Mbit/s in bytes/sec: low enough that a bulk transfer is pacing-blocked almost
	/// continuously.
	const RATE: u64 = 125_000;
}

impl Controller for PacingOnlyController {
	fn on_sent(&mut self, sent: congestion::Sent, _packet: &mut congestion::Packet) {
		self.pacer.on_sent(sent.now, sent.bytes, Self::RATE);
	}

	fn on_cwnd_limited(&mut self) {
		self.cwnd_limited_reports.fetch_add(1, Ordering::Relaxed);
	}

	fn on_ack(&mut self, _ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {}

	fn on_loss(&mut self, _loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {}

	fn on_ce(&mut self, _ce: congestion::Ce) {}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn window(&self) -> u64 {
		u64::MAX / 2
	}

	fn pace(&mut self, now: Instant, _bytes: u64) -> Option<Instant> {
		self.pacer.pace(now)
	}

	fn metrics(&self) -> Metrics {
		let mut metrics = Metrics::new(self.window());
		metrics.pacing_rate = Some(Self::RATE);
		metrics
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(Self {
			cwnd_limited_reports: self.cwnd_limited_reports.clone(),
			pacer: self.pacer.clone(),
		})
	}
}

struct PacingOnlyConfig {
	cwnd_limited_reports: Arc<AtomicU64>,
}

impl Factory for PacingOnlyConfig {
	fn build(self: Arc<Self>, _init: congestion::Init) -> Box<dyn Controller> {
		Box::new(PacingOnlyController {
			cwnd_limited_reports: self.cwnd_limited_reports.clone(),
			pacer: TestPacer::default(),
		})
	}
}

/// `C.is_cwnd_limited` means the sender filled the congestion window. A flow held back by
/// pacing is not cwnd-limited and a paced controller such as BBR3 is pacing-limited by
/// design, so conflating the two pins the signal true and breaks the decisions built on it.
/// A controller that never limits the window or the rate, but reports a small burst, so the
/// burst is the only thing that can bound an aggregate handed to the NIC.
#[derive(Debug, Clone)]
struct FixedQuantumController {
	send_quantum: u64,
}

impl Controller for FixedQuantumController {
	fn on_sent(&mut self, _sent: congestion::Sent, _packet: &mut congestion::Packet) {}

	fn on_ack(&mut self, _ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {}

	fn on_loss(&mut self, _loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {}

	fn on_ce(&mut self, _ce: congestion::Ce) {}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn window(&self) -> u64 {
		u64::MAX / 2
	}

	fn pace(&mut self, _now: Instant, _bytes: u64) -> Option<Instant> {
		None
	}

	fn burst(&self) -> Option<u64> {
		Some(self.send_quantum)
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}
}

impl Factory for FixedQuantumController {
	fn build(self: Arc<Self>, _init: congestion::Init) -> Box<dyn Controller> {
		Box::new((*self).clone())
	}
}

/// `C.send_quantum` bounds the size of one aggregate scheduled and transmitted together, which
/// for a GSO batch means the number of datagrams written in a single call.
/// A jumbo-frame MTU must not let a GSO train outgrow what one IPv4 UDP send can carry, however
/// many datagrams the caller offers.
/// A congestion callback, as the transport reported it. Packets are named by send time, which
/// several packets can share. `LossDone` and `AckDone` end each loss and ACK callback, with its
/// `now`.
#[derive(Debug, Clone, Copy)]
enum PacketEvent {
	Sent { at: Instant },
	Acked { sent: Instant },
	Lost { sent: Instant },
	Congestion { sent: Instant, ecn: bool },
	AppLimited { in_flight: u64 },
	LossDone { now: Instant },
	AckDone { now: Instant },
}

type PacketLog = Arc<Mutex<Vec<PacketEvent>>>;

/// Records the per-packet and starvation callbacks.
#[derive(Clone)]
struct PacketRecorder {
	log: PacketLog,
	window: u64,
	pacing_rate: Option<u64>,
	pacer: TestPacer,
}

impl PacketRecorder {
	fn push(&self, event: PacketEvent) {
		self.log.lock().unwrap().push(event);
	}
}

impl Controller for PacketRecorder {
	fn on_sent(&mut self, sent: congestion::Sent, _packet: &mut congestion::Packet) {
		if let Some(rate) = self.pacing_rate {
			self.pacer.on_sent(sent.now, sent.bytes, rate);
		}
		self.push(PacketEvent::Sent { at: sent.now });
	}

	fn on_ack(&mut self, ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {
		for acked in ack.packets {
			self.push(PacketEvent::Acked { sent: acked.sent });
		}
		self.push(PacketEvent::AckDone { now: ack.now });
	}

	fn on_loss(&mut self, loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {
		for lost in loss.packets {
			self.push(PacketEvent::Lost { sent: lost.sent });
		}
		let newest = loss.packets.last().expect("a loss names its packets");
		self.push(PacketEvent::Congestion {
			sent: newest.sent,
			ecn: false,
		});
		self.push(PacketEvent::LossDone { now: loss.now });
	}

	fn on_ce(&mut self, ce: congestion::Ce) {
		self.push(PacketEvent::Congestion {
			sent: ce.sent,
			ecn: true,
		});
	}

	fn on_app_limited(&mut self, in_flight: u64, _delivery: &mut congestion::Delivery) {
		self.push(PacketEvent::AppLimited { in_flight });
	}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn window(&self) -> u64 {
		self.window
	}

	fn pace(&mut self, now: Instant, _bytes: u64) -> Option<Instant> {
		self.pacer.pace(now)
	}

	fn metrics(&self) -> Metrics {
		let mut metrics = Metrics::new(self.window);
		metrics.pacing_rate = self.pacing_rate;
		metrics
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}
}

/// Gives every controller it builds, one per path per side, a log of its own.
#[derive(Default)]
struct PacketRecorderFactory {
	logs: Mutex<Vec<PacketLog>>,
	/// The congestion window every controller reports; effectively unlimited if unset
	window: Option<u64>,
	/// The rate in bytes/sec every controller paces at; unpaced if unset
	pacing_rate: Option<u64>,
}

impl Factory for PacketRecorderFactory {
	fn build(self: Arc<Self>, _init: congestion::Init) -> Box<dyn Controller> {
		let log = PacketLog::default();
		self.logs.lock().unwrap().push(log.clone());
		Box::new(PacketRecorder {
			log,
			window: self.window.unwrap_or(u64::MAX / 2),
			pacing_rate: self.pacing_rate,
			pacer: TestPacer::default(),
		})
	}
}

/// Asserts no packet is resolved twice: every ACK and loss in one controller's log names the send
/// time of a packet sent and not yet resolved, a loss-driven congestion event names the newest
/// packet just reported lost, and a CE event names a packet sent. Returns the log for
/// scenario-specific checks.
fn check_packet_resolution(log: &PacketLog) -> Vec<PacketEvent> {
	let events = log.lock().unwrap().clone();
	let mut outstanding = BTreeMap::<Instant, usize>::new();
	let mut sent = BTreeSet::new();
	let mut last_lost = None;
	let resolve = |outstanding: &mut BTreeMap<Instant, usize>, at: Instant| {
		let count = outstanding
			.get_mut(&at)
			.unwrap_or_else(|| panic!("packet sent at {at:?} resolved but never outstanding"));
		*count -= 1;
		if *count == 0 {
			outstanding.remove(&at);
		}
	};
	for event in &events {
		match *event {
			PacketEvent::Sent { at } => {
				*outstanding.entry(at).or_default() += 1;
				sent.insert(at);
			}
			PacketEvent::Acked { sent: at } => resolve(&mut outstanding, at),
			PacketEvent::Lost { sent: at } => {
				resolve(&mut outstanding, at);
				last_lost = Some(at);
			}
			PacketEvent::Congestion { sent: at, ecn } => {
				assert!(sent.contains(&at), "congestion names a packet never sent");
				if !ecn {
					assert_eq!(Some(at), last_lost, "loss congestion names another packet");
				}
			}
			PacketEvent::AppLimited { .. } | PacketEvent::LossDone { .. } | PacketEvent::AckDone { .. } => {}
		}
	}
	events
}

/// The handshake loses a server flight and sees ECN marks, and every packet the transport
/// resolves through the controller is one it sent and had not resolved yet.
/// Connects a pair whose controllers record their callbacks, returning the client's log.
fn recorded_pair(factory: PacketRecorderFactory) -> (Pair, ConnectionHandle, PacketLog) {
	let factory = Arc::new(factory);
	let transport = transport::Config {
		// The callback ordering tests need several distinct ACKs from a single flight.
		ack_frequency: Some(Default::default()),
		congestion: factory.clone(),
		..transport::Config::default()
	};

	let mut server_cfg = server_config();
	server_cfg.transport = transport.clone();
	let mut pair = Pair::new(Default::default(), server_cfg);
	let mut client_cfg = client_config();
	client_cfg.transport = transport;
	let (client_ch, _) = pair.connect_with(client_cfg);

	// The client builds its controller before the server hears of it.
	let log = factory.logs.lock().unwrap()[0].clone();
	(pair, client_ch, log)
}

/// An ACK that reveals losses reports them to the controller before itself, as RFC 9002's
/// OnAckReceived orders them, so the loss response shapes that ACK's processing.
/// Counts the congestion events one controller's log reports for CE marks.
fn ce_events(log: &PacketLog) -> usize {
	log.lock()
		.unwrap()
		.iter()
		.filter(|e| matches!(e, PacketEvent::Congestion { ecn: true, .. }))
		.count()
}

/// ACKs keep carrying the CE count after the marks stop, but only an increase is a congestion
/// event, so a controller never answers the same marks twice.
/// A path that starts bleaching the ECN field or re-marking it ECT(1) reports no CE, though the
/// bottleneck marks every packet, and either fails validation, so the sender stops using ECN:
/// bleaching once an ACK's count increase falls short of the marked packets it acknowledges.
/// A PATH_RESPONSE sent off the path goes unmarked, so an ACK of it that raises no ECN count is
/// not taken for bleaching
/// A late packet from the path the client left, acknowledged without raising the largest
/// acknowledged, bounds where its ECN mark can show up, whether or not the server declared it lost
/// first: a CE mark the new path reports afterwards is congestion.
/// A receiver that pads its ACK-only packets counts them in flight. ACKs and losses of them,
/// before and after the peer migrates to a path with a fresh controller, resolve each through
/// its own controller once and leave nothing in flight.
/// An ACK whose largest packet is no longer tracked yields no RTT sample, even when it newly
/// acknowledges an ack-eliciting packet, rather than one timed from an older packet's send.
/// Packets sent to the address a peer left yield no RTT sample for its new one, whose first comes
/// from a packet sent there (RFC 9000 section 9.4).
/// Sends with `send`, lets it deliver, then sends again after an idle gap. With nothing in
/// flight no ACK arrives during the gap, so the empty poll that follows the last ACK must tell
/// the controller of starvation before the resumed send.
fn check_starvation_reported_before_resumed_send(send: impl Fn(&mut Pair, ConnectionHandle)) {
	let _guard = subscribe();
	let (mut pair, client_ch, log) = recorded_pair(Default::default());
	send(&mut pair, client_ch);
	pair.drive();

	pair.time = pair.time.saturating_add(Duration::from_millis(20));
	let resumed_at = pair.time;
	send(&mut pair, client_ch);
	pair.drive_client();

	let events = check_packet_resolution(&log);
	let resumed = events
		.iter()
		.position(|e| matches!(e, PacketEvent::Sent { at, .. } if *at >= resumed_at))
		.expect("resumed send");
	let last_signal = events[..resumed]
		.iter()
		.rfind(|e| matches!(e, PacketEvent::Acked { .. } | PacketEvent::AppLimited { .. }));
	assert_matches!(last_signal, Some(PacketEvent::AppLimited { in_flight: 0 }));
}

/// Writes a backlog that `factory`'s controllers hold back, and checks it never reports
/// starvation.
fn check_blocked_backlog_is_not_app_limited(factory: PacketRecorderFactory) {
	let _guard = subscribe();
	let (mut pair, client_ch, log) = recorded_pair(factory);
	// The handshake can drain the pacer, and how far depends on its random sizes. Refill it so
	// the backlog always starts sending before it is held back.
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	pair.drive();
	let before = log.lock().unwrap().len();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();
	pair.drive_client();

	let events = log.lock().unwrap()[before..].to_vec();
	assert!(events.iter().any(|e| matches!(e, PacketEvent::Sent { .. })));
	assert!(
		!events.iter().any(|e| matches!(e, PacketEvent::AppLimited { .. })),
		"a blocked backlog reported starvation"
	);
}

/// ACKs due now go out alone while the client's `factory` controller holds back the data they
/// would ride with, since an ACK-only packet is not congestion controlled (RFC 9002 §7) and
/// holding it stalls the peer
fn check_acks_go_alone(factory: PacketRecorderFactory) {
	let _guard = subscribe();
	let mut config = client_config();
	config.transport.congestion = Arc::new(factory);
	let mut server = server_config();
	server.transport.ack_frequency = Some(Default::default());
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect_with(config);
	// Refill a pacer the handshake drained, as `check_blocked_backlog_is_not_app_limited` does.
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	pair.drive();

	// A backlog the limit holds back, none of it acknowledged
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();
	pair.drive_client();
	pair.server.inbound.clear();

	// Two PINGs are due an ACK at once
	let before = pair.client_conn_mut(client_ch).stats().frame_tx;
	for _ in 0..2 {
		pair.server_conn_mut(server_ch).ping();
		pair.drive_server();
	}
	pair.drive_client();
	let after = pair.client_conn_mut(client_ch).stats().frame_tx;
	assert!(after.acks > before.acks, "the held data held its ACKs back");
	assert_eq!(after.stream, before.stream, "data went past the limit");
}

/// Drains a backlog that `factory`'s controllers hold back, and returns the client's
/// `(cwnd_blocked, pacing_blocked)` with the span from its first send of the backlog to its last.
///
/// The backlog waits on the controller from its first send to its last, and the simulated
/// clock sends in no time, so the limit that held it must account for that whole span.
fn congestion_waits(factory: PacketRecorderFactory) -> (Duration, Duration, Duration) {
	let _guard = subscribe();
	let (mut pair, client_ch, log) = recorded_pair(factory);
	pair.latency = Duration::from_millis(20);
	// Refill a pacer the handshake drained, as `check_blocked_backlog_is_not_app_limited` does.
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	pair.drive();
	let before = log.lock().unwrap().len();
	// The handshake may have waited on the pacer already.
	let start = pair.client_conn_mut(client_ch).stats().path;

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();
	pair.client_send(client_ch, s).finish().unwrap();
	pair.drive();

	let sent: Vec<Instant> = log.lock().unwrap()[before..]
		.iter()
		.filter_map(|e| match e {
			PacketEvent::Sent { at } => Some(*at),
			_ => None,
		})
		.collect();
	let span = *sent.last().unwrap() - sent[0];
	let end = pair.client_conn_mut(client_ch).stats().path;
	(
		end.cwnd_blocked - start.cwnd_blocked,
		end.pacing_blocked - start.pacing_blocked,
		span,
	)
}

/// A wait ends when its limit clears, though the driver holds transmits back past it, as while
/// its send buffers are full: an ACK that opens the window, the pacer's deadline passing, or the
/// path that imposed it being replaced.
/// The last packet in a poll can drain the application while bytes remain in flight.
/// The bytes the server holds leased, none of them read yet.
fn leased(pair: &mut Pair, server_ch: ConnectionHandle) -> usize {
	pair.server_conn_mut(server_ch).stats().credit.leased as usize
}

/// Write what the client can of `msg` up to `until`, finishing at its end, and lease what the
/// server can, without consuming, until neither makes progress. Returns the bytes newly leased.
fn pump_leased(
	pair: &mut Pair,
	(client_ch, server_ch): (ConnectionHandle, ConnectionHandle),
	s: StreamId,
	(msg, until): (&[u8], usize),
	sent: &mut usize,
) -> usize {
	let mut total = 0;
	loop {
		// Deliver whatever credit the server queued since the last round.
		pair.drive();
		let mut wrote = 0;
		if *sent < until
			&& let Poll::Ready(Ok(n)) = pair.client_send(client_ch, s).try_write(&mut &msg[*sent..until])
		{
			wrote = n;
			*sent += n;
			if *sent == msg.len() {
				pair.client_send(client_ch, s).finish().unwrap();
			}
		}
		pair.drive();

		let before = leased(pair, server_ch);
		let mut recv = pair.server_recv(server_ch, s);
		if let Ok(lease) = recv.lease(0) {
			recv.restore(lease);
		}
		let read = leased(pair, server_ch) - before;
		if read == 0 && wrote == 0 {
			return total;
		}
		total += read;
	}
}

/// A reader that leases without taking holds one stream window, however large the
/// connection's: stream credit returns as bytes are taken, and connection credit once they are
/// released. So a reader that stops taking, as moq-net's ingest does to pace a slow reader,
/// never spends the connection window, which would get its stream evicted.
/// A reader can let the peer send less than the stream window past what it took, so a
/// reader about to stop holds less: credit already granted stays granted, a smaller window
/// limits what is granted next, and a larger one grants at once. Each change reports the
/// connection credit the stream may hold.
/// A window set on a lease applies as the lease is handed back, before the grant that the
/// credit it returns queues: a reader shrinking its window after the hand back could lose the
/// race to a driver sending the old one, and credit granted cannot be taken back.
/// A window set on a bidirectional stream this side opened, before anything arrived on it,
/// holds once the first grant is spent.
/// Lease `want` bytes of `s` once they arrive, driving the pair until they do, and hand them
/// back unread.
fn await_unit(
	pair: &mut Pair,
	(client_ch, server_ch): (ConnectionHandle, ConnectionHandle),
	s: StreamId,
	msg: &[u8],
	sent: &mut usize,
	want: usize,
) {
	for _ in 0..msg.len() {
		if let Poll::Ready(Ok(n)) = pair.client_send(client_ch, s).try_write(&mut &msg[*sent..]) {
			*sent += n;
		}
		pair.drive();
		let mut recv = pair.server_recv(server_ch, s);
		match recv.try_lease(want) {
			Poll::Ready(Ok(lease)) => {
				assert!(lease.remaining() >= want);
				recv.restore(lease);
				return;
			}
			Poll::Ready(Err(err)) => panic!("lease failed: {err}"),
			Poll::Pending => {}
		}
	}
	panic!("{want} bytes never arrived: {sent} sent");
}

/// A reader waiting for a unit larger than its stream window gets room for the unit, and after
/// taking a few bytes, room for the few more its next unit needs, however far below the usual
/// update threshold.
/// A Retry acknowledges the client's first Initial packet without an ACK frame, and the
/// controller hears of it.
/// A 1 MB/s bottleneck with a 20ms RTT and a one-BDP buffer carries a BBR upload, once marking
/// CE at half full and once only tail-dropping when full. BBR answers the marks, so the marking
/// run holds a shorter queue at the dropping run's goodput, and drops at most the one packet its
/// first bandwidth probe can overshoot before that probe's marks come back.
/// A BBR upload learns a 2 MB/s bottleneck at a 50ms RTT, then the connection idles on
/// keep-alives for five minutes. The next 250 KB must be paced near the bandwidth learned before
/// the idle, not at the rate of the keep-alives (#4219).
/// Uploads `total` bytes on a fresh stream from client to server, calling `on_step` after every
/// step, and returns how long it took.
fn upload(
	pair: &mut Pair,
	client_ch: ConnectionHandle,
	server_ch: ConnectionHandle,
	total: usize,
	mut on_step: impl FnMut(&mut Pair),
) -> Duration {
	const CHUNK: [u8; 10_000] = [0; 10_000];

	let start = pair.time;
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let mut unsent = total;
	let mut received = 0;
	let mut server_stream = None;
	loop {
		while unsent > 0 {
			match pair
				.client_send(client_ch, s)
				.try_write(&mut &CHUNK[..unsent.min(CHUNK.len())])
			{
				Poll::Ready(Ok(n)) => unsent -= n,
				Poll::Pending => break,
				Poll::Ready(Err(e)) => panic!("{e}"),
			}
			if unsent == 0 {
				pair.client_send(client_ch, s).finish().unwrap();
			}
		}

		if server_stream.is_none() {
			server_stream = pair.server_streams(server_ch).accept(Dir::Uni);
		}
		if let Some(stream) = server_stream {
			let mut recv = pair.server_recv(server_ch, stream);
			let mut chunks = recv.test_reader();
			while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
				received += chunk.len();
			}
		}

		if received == total || !pair.step() {
			break;
		}
		on_step(pair);
	}
	assert_eq!(received, total);
	pair.time.saturating_duration_since(start)
}

/// Verify that attempts in the `Accepting` state count toward `max_incoming`, so a second
/// connection attempt is refused while the first attempt is still between `start_accept`
/// and `finish_accept`.
#[test]
fn max_incoming_counts_accepts_in_progress() {
	let _guard = subscribe();
	let mut server_config = server_config();
	server_config.max_incoming = 1;
	let mut pair = Pair::new(endpoint::Config::default(), server_config);
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);

	let _client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();

	let incoming = pair.server.pop_waiting_incoming();

	let accepting = pair.server.start_split_accept(incoming, pair.time);
	assert_eq!(pair.server.open_connections(), 0);

	let _refused_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	assert!(pair.server.waiting_incoming.is_empty());
	assert_eq!(pair.server.open_connections(), 0);

	pair.server.finish_split_accept(accepting);
	assert_eq!(pair.server.open_connections(), 1);
}

#[test]
fn a_split_accept_probes_only_if_the_current_socket_prevents_fragmentation() {
	for allow_mtud in [false, true] {
		let mut pair = Pair::new(Default::default(), server_config());
		pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);
		pair.server.set_allow_mtud(!allow_mtud);
		let client = pair.begin_connect(client_config());
		pair.drive_client();
		pair.drive_server();
		let incoming = pair.server.pop_waiting_incoming();
		let accepting = pair.server.start_split_accept(incoming, pair.time);

		// The connection isn't registered yet, so it misses the driver's rebind event.
		pair.server.set_allow_mtud(allow_mtud);
		let server = pair.server.finish_split_accept(accepting);
		pair.drive();
		pair.finish_connect(client, server);
		assert_eq!(
			pair.server_conn_mut(server).stats().path.sent_plpmtud_probes > 0,
			allow_mtud
		);
	}
}

/// The shared byte budget bounds what pending attempts hold, first datagram included, so Initials
/// stop being taken once it is spent however many slots remain.
#[test]
fn first_datagrams_count_toward_the_incoming_byte_budget() {
	let _guard = subscribe();
	let mut server_config = server_config();
	// Room for one 1200-byte Initial, not two
	server_config.incoming_buffer_size_total = 2000;
	let mut pair = Pair::new(endpoint::Config::default(), server_config);
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);

	let _first = pair.begin_connect(client_config());
	let _second = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	assert_eq!(pair.server.waiting_incoming.len(), 1);
	assert!(pair.server.incoming_buffer_bytes() > 1200);

	// Disposing of the attempt frees its bytes for the next Initial, which the client retransmits.
	let incoming = pair.server.pop_waiting_incoming();
	pair.server.reject(incoming);
	assert_eq!(pair.server.incoming_buffer_bytes(), 0);
	pair.time = pair.client.next_wakeup().unwrap();
	pair.drive_client();
	pair.drive_server();
	assert_eq!(pair.server.waiting_incoming.len(), 1);
}

/// An Initial larger than one attempt may hold is dropped, though the shared budget has room.
#[test]
fn an_initial_past_the_per_attempt_limit_is_dropped() {
	let _guard = subscribe();
	let mut server_config = server_config();
	server_config.incoming_buffer_size = 1000;
	let mut pair = Pair::new(endpoint::Config::default(), server_config);
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);

	pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	assert!(pair.server.waiting_incoming.is_empty());
	assert_eq!(pair.server.incoming_buffer_bytes(), 0);
}

/// With zero-length CIDs a single `0x40` byte routes by four-tuple to a pending attempt, so a flood
/// of them must be bounded by what each buffered datagram holds, not by its few wire bytes.
#[test]
fn tiny_datagrams_to_a_pending_attempt_are_bounded_by_what_they_hold() {
	let _guard = subscribe();
	let limit = 64 << 10;
	// Multipath refuses zero-length CIDs
	let mut server_config = one_path_server_config();
	server_config.incoming_buffer_size = limit;
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config),
			cid_generator: Some(Arc::new(RandomConnectionIdGenerator::new(0))),
			..Default::default()
		},
		true,
	)
	.unwrap();
	let mut pair = Pair::new_from_endpoint(Endpoint::new(endpoint::Config::default(), true).unwrap(), server);
	pair.server.handle_incoming = Box::new(|incoming| match incoming.remote_address_validated() {
		true => IncomingConnectionBehavior::Wait,
		false => IncomingConnectionBehavior::Retry,
	});
	pair.begin_connect(client_config());
	// Initial, Retry, then the retried Initial with an empty destination CID
	pair.drive();
	assert_eq!(pair.server.waiting_incoming.len(), 1);
	let before = pair.server.incoming_buffered_datagrams();

	let mut buf = Vec::new();
	for _ in 0..limit {
		let received = Received {
			remote: pair.client.addr,
			local_ip: None,
			ecn: None,
			data: [0x40][..].into(),
			arrival: None,
		};
		assert!(pair.server.handle(pair.time, received, &mut buf).is_none());
	}
	let tiny = pair.server.incoming_buffered_datagrams() - before;
	assert!(tiny > 0, "datagrams under the limit are still buffered");
	let held = tiny * (1 + mem::size_of::<crate::shared::DatagramConnectionEvent>());
	assert!(held as u64 <= limit, "{tiny} datagrams hold {held} bytes, past {limit}");
}

/// A path MTU past a 2-byte Length field's 16,383 bytes still carries long-header packets: a
/// server Handshake flight bigger than that, and a client Initial padded to such a `min_mtu`.
#[test]
fn long_header_packets_fit_a_large_mtu() {
	let _guard = subscribe();
	const MTU: u16 = 20_000;

	// Two thousand names make a certificate past 16,383 bytes
	let (cert, key) = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let names = iter::once("localhost".into()).chain((0..2000).map(|x| format!("foo_{x}")));
		let mut params = rcgen::CertificateParams::new(names.collect::<Vec<_>>())?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok((
			CertificateDer::from(cert),
			PrivateKeyDer::Pkcs8(signing_key.serialize_der().into()),
		))
	})()
	.unwrap();
	assert!(cert.len() > 16_383);

	for client_min_mtu in [INITIAL_MTU, MTU] {
		let transport = transport::Config {
			initial_mtu: MTU,
			mtu_discovery: false,
			..transport::Config::default()
		};
		let mut server = server_config_with_cert(cert.clone(), key.clone_key());
		server.transport = transport.clone();
		let mut client = client_config_with_certs(vec![cert.clone()]);
		client.transport = transport::Config {
			min_mtu: client_min_mtu,
			..transport
		};
		let endpoint = endpoint::Config {
			max_udp_payload_size: MTU,
			..endpoint::Config::default()
		};

		let mut pair = Pair::new(endpoint, server);
		pair.mtu = MTU.into();
		let (client_ch, server_ch) = pair.connect_with(client);

		assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), MTU);
		assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), MTU);
	}
}

#[test]
fn migration_mtu_probes_respect_anti_amplification_limit() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	pair.drive();
	assert_eq!(usize::from(pair.server_conn_mut(server_ch).path_mtu()), DEFAULT_MTU);

	// The server's own counters. From here on everything it receives comes from the client's new
	// address, and everything it sends goes there too, bar the single padded PATH_CHALLENGE it
	// sends to the old address when it migrates.
	let server_stats = |pair: &mut Pair| pair.server_conn_mut(server_ch).stats();
	let before = server_stats(&mut pair);
	assert!(before.min_rtt.is_some());
	let path_responses = |pair: &mut Pair| pair.client_conn_mut(client_ch).stats().frame_tx.path_response;
	let path_responses_before = path_responses(&mut pair);

	// The client shows up at a new IP address, as after a NAT rebinding that changed its public
	// address. The server starts MTU discovery from scratch for the new path.
	pair.client.addr = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), pair.next_port());
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[0xab; 700][..]).unwrap();

	// Until the new path is validated, the server includes a PATH_CHALLENGE in every packet it
	// sends there, padded to `INITIAL_MTU`; only MTU probes are larger. Lose the datagrams of up to
	// `INITIAL_MTU` so the path stays unvalidated, and deliver the probes.
	let lose = |datagram: &[u8]| datagram.len() <= usize::from(INITIAL_MTU);

	// Delivering the client's data from its new address migrates the server onto the new path,
	// where MTU discovery starts over from `INITIAL_MTU`
	assert!(step_losing_server_datagrams(&mut pair, lose));
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), INITIAL_MTU);
	assert_eq!(pair.server_conn_mut(server_ch).min_rtt(), None);

	// Hold the path unvalidated for as long as the server keeps trying to validate it, which ends
	// when its path validation timer expires, because every PATH_CHALLENGE is lost
	while pair.server_conn_mut(server_ch).remote_address() == pair.client.addr {
		let now = server_stats(&mut pair);
		let sent = now.udp_tx.bytes - before.udp_tx.bytes;
		let received = now.udp_rx.bytes - before.udp_rx.bytes;
		info!(sent, received, "bytes exchanged with the unvalidated address");
		// The anti-amplification limit is three times the bytes received on the path.
		// `transmit` still starts a full-size datagram while any of that budget is left, and the
		// PATH_CHALLENGE to the old address is counted here too, so allow two more datagrams of
		// the unvalidated path's `INITIAL_MTU` on top.
		assert!(
			sent < 3 * received + 2 * u64::from(INITIAL_MTU),
			"server sent {sent} bytes to an unvalidated address it received {received} bytes from"
		);
		// MTU probes are not subject to the limit above, so they must wait for validation
		assert_eq!(
			now.path.sent_plpmtud_probes, before.path.sent_plpmtud_probes,
			"server sent an MTU probe to an unvalidated address"
		);
		assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), INITIAL_MTU);
		if !step_losing_server_datagrams(&mut pair, lose) {
			break;
		}
	}
	assert_eq!(
		path_responses(&mut pair),
		path_responses_before,
		"no PATH_CHALLENGE should have reached the client yet"
	);

	// More data from the client lifts the limit, a PATH_CHALLENGE gets through, the path is
	// validated, and MTU discovery runs on it, back up from `INITIAL_MTU`
	pair.client_send(client_ch, s).write(&mut &[0xab; 700][..]).unwrap();
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
	assert!(path_responses(&mut pair) > path_responses_before);
	assert!(server_stats(&mut pair).path.sent_plpmtud_probes > before.path.sent_plpmtud_probes);
	assert_eq!(usize::from(pair.server_conn_mut(server_ch).path_mtu()), DEFAULT_MTU);
}

/// Handshake packets the client cannot open yet fill the server's congestion window once its
/// ServerHello is lost, and only the Handshake space has anything in flight to time out. Its probe
/// timeout must still send the ServerHello again, or the handshake never finishes
/// (<https://github.com/moq-dev/moq/issues/13902>).
#[test]
fn lost_server_hello_goes_again_past_a_full_window() {
	let _guard = subscribe();
	entropy::reseed(0);
	// A server flight of about 4,000 bytes, and a ClientHello of about 1,500
	let (cert, key) = cert_with_names(376);
	let alpn = |len: usize| (0..len).map(|x| format!("protocol-{x:04}").into_bytes()).collect();
	let client_crypto = client_crypto_inner(Some(vec![cert.clone()]), Some(alpn(90)));
	let mut server_crypto = server_crypto_with_cert(cert, key);
	server_crypto.alpn_protocols = alpn(1);

	let mut pair = Pair::new(
		endpoint::Config::default(),
		server::Config::new(Arc::new(server_crypto)),
	);
	pair.latency = Duration::from_millis(10);
	let client_ch = pair.begin_connect(client::Config::new(Arc::new(client_crypto)));

	let mut sent = 0;
	while !is_connected(pair.client_conn_mut(client_ch)) {
		assert_eq!(pair.client_conn_mut(client_ch).error(), None);
		assert!(step_losing_datagrams(&mut pair, |from, datagram| {
			// The three that carry the ServerHello, counting what both sides send
			let lost = [3, 7, 15].contains(&sent);
			sent += 1;
			if lost {
				let initial = datagram[0] & 0b1011_0000 == packet::LONG_HEADER_FORM;
				assert!(from == Side::Server && initial && datagram.len() >= usize::from(INITIAL_MTU));
			}
			lost
		}));
	}
	assert!(sent > 15, "a scheduled loss never happened");
}

/// An endpoint without connection IDs of its own, which serves and dials
fn endpoint_without_cids() -> Endpoint {
	// Multipath refuses zero-length CIDs
	let mut server = dialing_server_config();
	one_path(&mut server.transport);
	Endpoint::new(
		endpoint::Config {
			server: Some(server),
			cid_generator: Some(Arc::new(RandomConnectionIdGenerator::new(0))),
			..Default::default()
		},
		true,
	)
	.unwrap()
}

/// Steps the pair until the client's connection `ch` drained
fn drive_client_drained(pair: &mut Pair, ch: ConnectionHandle) {
	while !pair.client.lifecycle.contains(&(ch, Lifecycle::Drained)) {
		pair.step();
		pair.time = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup())
			.expect("the close timer is armed")
			.max(pair.time);
	}
}

/// Asserts a PING from the server's `server_ch` still reaches the client's `client_ch`
fn assert_client_hears(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle) {
	let before = pair.client_conn_mut(client_ch).stats().frame_rx.ping;
	pair.server_conn_mut(server_ch).ping();
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_rx.ping, before + 1);
}

/// A connection without connection IDs that ends leaves the route a redial of the same address
/// took over while it drained (<https://github.com/moq-dev/moq/issues/13967>).
#[test]
fn drained_connection_keeps_the_route_of_its_redial() {
	let _guard = subscribe();
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..Default::default()
		},
		true,
	)
	.unwrap();
	let mut pair = Pair::new_from_endpoint(endpoint_without_cids(), server);
	let (first, _) = pair.connect_with(one_path_client_config());
	let now = pair.time;
	pair.client_conn_mut(first)
		.close(now, VarInt::from_u32(0), String::new());
	pair.drive_client();
	assert!(!pair.client.lifecycle.contains(&(first, Lifecycle::Drained)));

	let second = pair.begin_connect(one_path_client_config());
	drive_client_drained(&mut pair, first);
	pair.drive();
	let server_ch = pair.server.assert_accept();
	pair.finish_connect(second, server_ch);
	assert_client_hears(&mut pair, second, server_ch);
}

/// An incoming connection without connection IDs that ends leaves the route of the outgoing one
/// to the same peer (<https://github.com/moq-dev/moq/issues/13967>).
#[test]
fn drained_incoming_connection_keeps_the_route_of_an_outgoing_one() {
	let _guard = subscribe();
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(dialing_server_config()),
			..Default::default()
		},
		true,
	)
	.unwrap();
	let mut pair = Pair::new_from_endpoint(endpoint_without_cids(), server);
	let (outgoing, server_ch) = pair.connect_with(one_path_client_config());

	let config = one_path_client_config();
	let dial = Dial {
		config: &config,
		remote: pair.client.addr,
		server_name: "localhost",
	};
	let (dialed, conn) = pair.server.connect(pair.time, dial).unwrap();
	pair.server.connections.insert(dialed, conn);
	pair.drive();
	let incoming = pair.client.assert_accept();
	assert_established(pair.client_conn_mut(incoming));

	let now = pair.time;
	pair.client_conn_mut(incoming)
		.close(now, VarInt::from_u32(0), String::new());
	drive_client_drained(&mut pair, incoming);
	assert_client_hears(&mut pair, outgoing, server_ch);
}
