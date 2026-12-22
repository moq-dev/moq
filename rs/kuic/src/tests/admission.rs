//! Send admission between competing writers on a real connection pair, its credit freed by real
//! ACKs that each acknowledge many STREAM frames

use std::task::Poll;

use super::*;
use crate::connection::{send, waits::Counter};

/// The client's send window, which the writers saturate.
const WINDOW: u64 = 16_000;
/// More than a window, so a writer's demand outlasts any one ACK's credit.
const WRITE: usize = 64 * 1024;

/// One writer task: it writes whenever woken, until its write blocks again.
struct Writer {
	id: StreamId,
	waiter: Counter,
	seen: usize,
	written: u64,
}

impl Writer {
	fn run(&mut self, pair: &mut Pair, ch: ConnectionHandle) {
		let data = vec![0; WRITE];
		while let Poll::Ready(written) = pair.client_send(ch, self.id).poll_write(&self.waiter, &mut &data[..]) {
			self.written += written.unwrap() as u64;
		}
		self.seen = self.waiter.wakes();
	}

	fn woken(&self) -> bool {
		self.waiter.wakes() > self.seen
	}
}

/// Control (ungrouped), audio (a higher group), and video (a lower group) all write as fast as
/// they can into a saturated send window. Once each blocks, the credit every round of ACKs frees
/// goes to control alone: audio and video, below it, admit nothing more while it waits.
#[test]
fn freed_credit_follows_priority_under_competing_writers() {
	let _guard = subscribe();
	let big = NonZeroU64::new(1 << 30);
	let server = server::Config {
		transport: transport::Config {
			limits: Limits {
				receive_window: big,
				stream_receive_window: big,
				..Limits::default()
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (ch, _) = pair.connect();
	pair.client_conn_mut(ch).set_send_window(WINDOW);
	let video_group = pair.client_conn_mut(ch).send_groups().open(0);
	let audio_group = pair.client_conn_mut(ch).send_groups().open(1);
	let mut open = |group: Option<&send::Group>| {
		let id = pair
			.client_streams(ch)
			.open(Dir::Uni, send::Options { group, priority: 0 })
			.unwrap();
		Writer {
			id,
			waiter: Counter::new(),
			seen: 0,
			written: 0,
		}
	};
	// Video starts first and takes all the window short of its headroom
	let mut writers = [open(Some(&video_group)), open(Some(&audio_group)), open(None)];
	for writer in &mut writers {
		writer.run(&mut pair, ch);
	}
	let filled: Vec<u64> = writers.iter().map(|w| w.written).collect();
	assert_eq!(filled.iter().sum::<u64>(), WINDOW, "the writers fill the window");
	assert!(
		filled.iter().all(|&written| written > 0),
		"each tier writes at once: {filled:?}"
	);

	for _ in 0..256 {
		let busy = pair.step();
		let mut ran = false;
		for writer in writers.iter_mut().filter(|w| w.woken()) {
			writer.run(&mut pair, ch);
			ran = true;
		}
		if !busy && !ran {
			break;
		}
	}
	let [video, audio, control] = &writers;
	assert!(
		control.written >= filled[2] + 8 * WINDOW,
		"control kept writing: {}",
		control.written
	);
	assert_eq!(
		(audio.written, video.written),
		(filled[1], filled[0]),
		"nothing below control was admitted while it waited"
	);
}

#[test]
fn reserved_headroom_only_suppresses_app_limited_for_a_blocked_writer() {
	let _guard = subscribe();
	for blocked in [false, true] {
		let (mut pair, ch, log) = recorded_pair(Default::default());
		pair.client_conn_mut(ch).set_send_window(WINDOW);
		let group = pair.client_conn_mut(ch).send_groups().open(0);
		let id = pair
			.client_streams(ch)
			.open(
				Dir::Uni,
				send::Options {
					group: Some(&group),
					priority: 0,
				},
			)
			.unwrap();
		let waiter = Counter::new();
		let mut send = pair.client_send(ch, id);
		let mut data = &[42; WRITE][..];
		assert_eq!(send.poll_write(&waiter, &mut data), Poll::Ready(Ok(15_000)));
		if blocked {
			assert!(send.poll_write(&waiter, &mut data).is_pending());
		}
		log.lock().unwrap().clear();
		pair.drive_client();
		if blocked {
			// Let the driver process the first ACK and poll transmit before the writer runs.
			while waiter.wakes() == 0 && pair.step() {}
			assert!(waiter.wakes() > 0);
		}
		let events = log.lock().unwrap();
		assert!(events.iter().any(|e| matches!(e, PacketEvent::Sent { .. })));
		assert_eq!(
			events.iter().any(|e| matches!(e, PacketEvent::AppLimited { .. })),
			!blocked
		);
	}
}

/// An application-side limit change has no timestamp and may run while the socket is blocked.
#[test]
fn window_change_rearms_a_backpressured_driver() {
	let mut pair = Pair::new(Default::default(), server_config());
	let (ch, _) = pair.connect();
	let now = pair.time.saturating_add(Duration::from_millis(100));
	let c = pair.client_conn_mut(ch);
	c.set_send_window(1000);
	let a = c.streams().open(Dir::Uni, Default::default()).unwrap();
	let b = c.streams().open(Dir::Uni, Default::default()).unwrap();
	let dead = Counter::new();
	let live = Counter::new();
	c.send_stream(a).write(&mut &[b'x'; 1000][..]).unwrap();
	assert!(c.send_stream(a).poll_write(&dead, &mut &b"xy"[..]).is_pending());
	assert!(c.send_stream(b).poll_write(&live, &mut &b"z"[..]).is_pending());
	let driver = Counter::new();
	assert!(c.poll_closed(&driver).is_pending());
	c.set_send_window(1001);
	assert_eq!(driver.wakes(), 1);
	assert_eq!(dead.wakes(), 1);
	assert!(c.poll_timeout().unwrap() <= now);
	c.handle_timeout(now);
	assert_eq!(live.wakes(), 0);
	let deadline = c.poll_timeout().unwrap();
	assert!(deadline > now);
	c.handle_timeout(deadline);
	assert_eq!(live.wakes(), 1);
	assert_eq!(c.send_stream(b).write(&mut &b"z"[..]).unwrap(), 1);
}

/// The endpoint timestamps ACKs before the connection task runs. Its queue can outlast a grant.
#[test]
fn queued_ack_does_not_backdate_a_grant() {
	let mut pair = Pair::new(Default::default(), server_config());
	let (ch, _) = pair.connect();
	let c = pair.client_conn_mut(ch);
	c.set_send_window(WINDOW);
	let a = c.streams().open(Dir::Uni, Default::default()).unwrap();
	let b = c.streams().open(Dir::Uni, Default::default()).unwrap();
	let first = Counter::new();
	let second = Counter::new();
	let data = [0; WRITE];
	assert_eq!(c.send_stream(a).write(&mut &data[..]).unwrap(), WINDOW as usize);
	assert!(c.send_stream(a).poll_write(&first, &mut &data[..]).is_pending());
	assert!(c.send_stream(b).poll_write(&second, &mut &data[..]).is_pending());
	pair.drive_client();
	pair.drive_server();
	pair.client.receive_only(pair.time, pair.server.addr);
	assert_eq!(first.wakes(), 1);
	let now = pair.time.saturating_add(Duration::from_millis(100));
	pair.client.drive_outgoing(now);
	assert_eq!(second.wakes(), 0);
	assert!(pair.client_send(ch, a).write(&mut &data[..]).unwrap() > 0);
}
