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
