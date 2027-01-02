//! Admission under a saturated connection: higher-priority writers still get credit, and freed
//! credit reaches waiting writers in rank order without stranding behind one that never uses it.

use std::task::Poll;

use crate::{
	Dir, Instant, Side, StreamId, VarInt,
	connection::{
		spaces::Retransmits,
		streams::{Streams, admission::Blocked, send, state::StreamsState},
		waits::Counter,
	},
	frame::{StreamMeta, StreamMetaVec},
	transport_parameters::TransportParameters,
};

/// The window the saturated limit allows, whose sixteenth is the headroom base.
const WINDOW: u64 = 16_000;
const BASE: u64 = WINDOW / 16;
const PLENTY: u64 = 1 << 40;

/// Which limit the video stream saturates.
#[derive(Debug, Clone, Copy)]
enum Limit {
	SendWindow,
	MaxData,
}

const LIMITS: [Limit; 2] = [Limit::SendWindow, Limit::MaxData];

#[test]
fn a_writer_blocked_on_both_limits_reports_both_before_it_sleeps() {
	for connection_first in [true, false] {
		let mut conn = Conn::new(Limit::MaxData);
		let window = VarInt::from_u64(WINDOW).unwrap();
		conn.state.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_data: window,
			initial_max_stream_data_uni: window,
			..TransportParameters::default()
		});
		let id = conn.open(None, 0);
		let writer = Counter::new();
		assert_eq!(conn.fill(id, &writer), WINDOW);
		assert!(conn.pending.data_blocked);
		assert!(conn.pending.stream_data_blocked.contains(&id));
		for connection in [connection_first, !connection_first] {
			assert_eq!(writer.wakes(), 0);
			if connection {
				conn.free(1);
			} else {
				conn.state
					.received_max_stream_data(id, WINDOW + 1, &mut Retransmits::default())
					.unwrap();
			}
		}
		assert_eq!(writer.wakes(), 1);
		assert_eq!(conn.poll(id, &writer, 1), 1);
	}
}

struct Conn {
	state: StreamsState,
	pending: Retransmits,
	limit: Limit,
}

impl Conn {
	fn new(limit: Limit) -> Self {
		let send_window = match limit {
			Limit::SendWindow => WINDOW,
			Limit::MaxData => PLENTY,
		};
		let mut state = StreamsState::new(
			Side::Server,
			VarInt::MAX,
			VarInt::MAX,
			send_window,
			VarInt::MAX,
			VarInt::MAX,
		);
		state.set_params(&TransportParameters {
			initial_max_streams_uni: 64u32.into(),
			initial_max_data: VarInt::from_u64(match limit {
				Limit::SendWindow => PLENTY,
				Limit::MaxData => WINDOW,
			})
			.unwrap(),
			initial_max_stream_data_uni: VarInt::from_u64(PLENTY).unwrap(),
			..TransportParameters::default()
		});
		Self {
			state,
			pending: Retransmits::default(),
			limit,
		}
	}

	fn group(&mut self, priority: i64) -> send::Group {
		send::Groups { state: &mut self.state }.open(priority)
	}

	fn open(&mut self, group: Option<&send::Group>, priority: i64) -> StreamId {
		Streams::new(&mut self.state, &mut self.pending, false)
			.open(Dir::Uni, send::Options { group, priority })
			.unwrap()
	}

	fn send(&mut self, id: StreamId) -> send::Stream<'_> {
		send::Stream {
			id,
			state: &mut self.state,
			pending: &mut self.pending,
			closed: false,
		}
	}

	/// Poll a write of `bytes`, returning how many were taken, or zero once it waits on `waiter`.
	fn poll(&mut self, id: StreamId, waiter: &kio::Waiter, bytes: u64) -> u64 {
		match self.send(id).poll_write(waiter, &mut &vec![0; bytes as usize][..]) {
			Poll::Ready(written) => written.unwrap() as u64,
			Poll::Pending => 0,
		}
	}

	/// Write until the stream blocks, returning how much it took.
	fn fill(&mut self, id: StreamId, waiter: &kio::Waiter) -> u64 {
		let mut total = 0;
		loop {
			match self.poll(id, waiter, 2 * WINDOW) {
				0 => return total,
				written => total += written,
			}
		}
	}

	/// Send every queued byte, returning the STREAM frames sent.
	fn send_all(&mut self) -> Vec<StreamMeta> {
		let mut sent = Vec::new();
		loop {
			let mut frames = StreamMetaVec::new();
			self.state.write_frames(&mut Vec::new(), 0..1200, true, &mut frames);
			if frames.is_empty() {
				return sent;
			}
			sent.extend(frames);
		}
	}

	/// Acknowledge `frames` in one ACK frame.
	fn ack(&mut self, frames: Vec<StreamMeta>) {
		for frame in frames {
			self.state.received_ack_of(frame, &mut Retransmits::default());
		}
		self.state.end_ack_batch();
	}

	/// Free `bytes` of the saturated limit in one credit event.
	fn free(&mut self, bytes: u64) {
		match self.limit {
			Limit::MaxData => {
				let max = self.state.max_data + bytes;
				self.state.received_max_data(VarInt::from_u64(max).unwrap());
			}
			// One credit event, as an ACK freeing that much of the window is
			Limit::SendWindow => self.state.set_send_window(self.state.send_window + bytes),
		}
	}
}

/// The streams of a session carrying control, audio, and video, with video saturating `limit`.
struct Session {
	conn: Conn,
	control: StreamId,
	audio: StreamId,
	video: StreamId,
	_groups: [send::Group; 2],
}

impl Session {
	fn new(limit: Limit) -> Self {
		let mut conn = Conn::new(limit);
		let audio_group = conn.group(1);
		let video_group = conn.group(0);
		let control = conn.open(None, 0);
		let audio = conn.open(Some(&audio_group), 0);
		let video = conn.open(Some(&video_group), 0);
		Self {
			conn,
			control,
			audio,
			video,
			_groups: [audio_group, video_group],
		}
	}
}

/// Audio and control write at once under a video stream that took all the send window would
/// give it, and each tier keeps its own headroom: video leaves one and a half bases, audio one.
#[test]
fn higher_priority_writes_under_a_saturated_send_window() {
	let mut s = Session::new(Limit::SendWindow);
	let (video, audio, control) = (Counter::new(), Counter::new(), Counter::new());

	let taken = s.conn.fill(s.video, &video);
	assert_eq!(taken, WINDOW - BASE * 3 / 2, "video leaves the tiers above it room");
	assert_eq!(s.conn.poll(s.video, &video, 1), 0, "video waits");

	assert_eq!(s.conn.fill(s.audio, &audio), BASE / 2, "audio writes at once");
	assert_eq!(s.conn.fill(s.control, &control), BASE, "control writes at once");
	assert_eq!(s.conn.state.write_limit(), 0, "every byte is taken");

	// Credit freed while only video waits is granted to it short of the headroom too.
	drop((audio, control));
	let audio = Counter::new();
	s.conn.free(2 * BASE);
	assert_eq!(video.wakes(), 1);
	assert!(
		s.conn.poll(s.audio, &audio, 2 * WINDOW) > 0,
		"audio still writes at once"
	);
}

/// The peer's credit keeps no headroom: a receiver may return credit only once a whole unit
/// arrived, so a grouped writer under an idle higher tier may take the whole window.
#[test]
fn peer_credit_keeps_no_headroom() {
	let mut s = Session::new(Limit::MaxData);
	let video = Counter::new();
	assert_eq!(s.conn.fill(s.video, &video), WINDOW);
}

/// A downshift after the link slows. Only one packet of the old rendition got out
/// before it filled MAX_DATA. No more credit arrives from the peer.
#[test]
fn switching_renditions_releases_unsent_credit() {
	let mut s = Session::new(Limit::MaxData);
	let (video, audio) = (Counter::new(), Counter::new());
	assert_eq!(s.conn.fill(s.video, &video), WINDOW);
	let mut frames = StreamMetaVec::new();
	s.conn.state.write_frames(&mut Vec::new(), 0..1200, true, &mut frames);
	let sent = frames[0].offsets.end;
	assert!(sent > 0 && sent < WINDOW);

	let low = s.conn.open(Some(&s._groups[1]), 0);
	assert_eq!(s.conn.poll(s.audio, &audio, 1), 0);
	assert_eq!(audio.wakes(), 0);
	s.conn.send(s.video).reset(0u32.into()).unwrap();
	assert_eq!(audio.wakes(), 1);
	assert!(!s.conn.state.can_send_data_blocked());
	assert_eq!(s.conn.poll(s.audio, &audio, 1), 1);
	assert_eq!(s.conn.poll(low, &video, WINDOW), WINDOW - sent - 1);
	let resumed = s.conn.send_all();
	assert_eq!(resumed[0].id, s.audio);
	assert_eq!(resumed[1].id, low);
	let old = s.conn.state.send[&s.video].as_ref().unwrap();
	assert_eq!(u64::from(old.reset_frame(s.video, false).unwrap().final_offset), sent);
}

/// Freed credit goes to the highest waiting writer, which alone is woken and holds it against a
/// lower writer that polls first.
#[test]
fn freed_credit_wakes_the_highest_waiter_only() {
	for limit in LIMITS {
		let mut s = Session::new(limit);
		let (video, audio, control) = (Counter::new(), Counter::new(), Counter::new());
		s.conn.fill(s.video, &video);
		s.conn.fill(s.audio, &audio);
		s.conn.fill(s.control, &control);
		// Video asks again, so it waits behind audio and control
		assert_eq!(s.conn.poll(s.video, &video, 2 * WINDOW), 0);

		s.conn.free(BASE);
		assert_eq!(
			(control.wakes(), audio.wakes(), video.wakes()),
			(1, 0, 0),
			"{limit:?}: only control wakes"
		);
		assert!(s.conn.state.admission.holds_grant(s.control));
		assert_eq!(
			s.conn.poll(s.video, &video, 1),
			0,
			"{limit:?}: video cannot take control's grant"
		);
		assert!(
			s.conn.poll(s.control, &control, 2 * WINDOW) >= BASE,
			"{limit:?}: control takes its grant"
		);
	}
}

/// A woken writer that takes less than its grant passes the rest down the line.
#[test]
fn unused_grant_passes_to_the_next_waiter() {
	for limit in LIMITS {
		let mut s = Session::new(limit);
		let (video, audio, control) = (Counter::new(), Counter::new(), Counter::new());
		s.conn.fill(s.video, &video);
		s.conn.fill(s.audio, &audio);
		s.conn.fill(s.control, &control);

		s.conn.free(4 * BASE);
		assert_eq!((control.wakes(), audio.wakes()), (1, 0), "{limit:?}");
		// Control wanted plenty when it blocked, but has only a little to write now.
		assert_eq!(s.conn.poll(s.control, &control, 10), 10);
		assert_eq!(audio.wakes(), 1, "{limit:?}: audio gets what control left");
		assert!(s.conn.poll(s.audio, &audio, 2 * WINDOW) > 0, "{limit:?}");
	}
}

/// A top writer that gave up waiting, or whose stream ended, never strands the credit: a lower
/// blocked writer still progresses.
#[test]
fn idle_or_ended_top_writer_passes_credit() {
	#[derive(Debug, Clone, Copy)]
	enum Idle {
		/// Its waiter dropped before the credit came
		Dropped,
		/// Woken, it never polls before its deadline
		Unpolled,
		/// Woken, its stream is reset
		Reset,
		/// Woken, its stream is finished
		Finished,
	}
	for limit in LIMITS {
		for idle in [Idle::Dropped, Idle::Unpolled, Idle::Reset, Idle::Finished] {
			let mut s = Session::new(limit);
			let (video, audio, control) = (Counter::new(), Counter::new(), Counter::new());
			s.conn.fill(s.video, &video);
			s.conn.fill(s.control, &control);
			s.conn.fill(s.audio, &audio);
			assert_eq!(s.conn.poll(s.video, &video, 2 * WINDOW), 0);

			match idle {
				Idle::Dropped => {
					drop(control);
					drop(audio);
					s.conn.free(BASE * 3);
				}
				Idle::Unpolled => {
					s.conn.free(BASE * 3);
					assert_eq!(
						video.wakes(),
						0,
						"{limit:?}: the grants above video cover the freed credit"
					);
					// Video's own poll cannot take the grants either
					assert_eq!(s.conn.poll(s.video, &video, 1), 0);
					// No more credit events. Control's grant passes to audio, then video.
					s.conn.state.settle_grants(Instant::ZERO, false);
					for _ in 0..2 {
						let at = s.conn.state.grant_deadline().unwrap();
						s.conn.state.settle_grants(at, false);
					}
				}
				Idle::Reset | Idle::Finished => {
					s.conn.free(BASE * 3);
					assert_eq!(video.wakes(), 0, "{limit:?}");
					for id in [s.control, s.audio] {
						let mut stream = s.conn.send(id);
						match idle {
							Idle::Reset => stream.reset(0u32.into()).unwrap(),
							_ => stream.finish().unwrap(),
						}
					}
				}
			}
			assert_eq!(video.wakes(), 1, "{limit:?} {idle:?}: video is woken");
			assert!(
				s.conn.poll(s.video, &video, 2 * WINDOW) > 0,
				"{limit:?} {idle:?}: video writes"
			);
		}
	}
}

/// One ACK acknowledging many STREAM frames is one credit event: the writer its first frame
/// woke keeps its grant, and is topped up from the frames after it before anyone below.
#[test]
fn one_ack_of_many_frames_keeps_priority() {
	let mut s = Session::new(Limit::SendWindow);
	let (video, audio, control) = (Counter::new(), Counter::new(), Counter::new());
	s.conn.fill(s.video, &video);
	s.conn.fill(s.audio, &audio);
	s.conn.fill(s.control, &control);
	let frames = s.conn.send_all();
	assert!(frames.len() > 3, "the window went out in many frames");
	// Every writer asks again: control for a little, audio and video for plenty
	assert_eq!(s.conn.poll(s.video, &video, 2 * WINDOW), 0);
	assert_eq!(s.conn.poll(s.audio, &audio, 2 * WINDOW), 0);
	assert_eq!(s.conn.poll(s.control, &control, 3 * BASE), 0);

	s.conn.ack(frames);
	assert_eq!((control.wakes(), audio.wakes(), video.wakes()), (1, 1, 0));
	// Audio leaves one base free and video, left only that, gets nothing; control, keeping no
	// headroom, takes that base on top of its grant
	assert_eq!(
		s.conn.poll(s.video, &video, 1),
		0,
		"video cannot take the grants above it"
	);
	assert_eq!(s.conn.poll(s.control, &control, 2 * WINDOW), 4 * BASE);
	assert_eq!(s.conn.poll(s.audio, &audio, 2 * WINDOW), WINDOW - 4 * BASE);
}

/// A driver can process a whole batch before the writer runs.
#[test]
fn a_grant_outlives_batched_acks() {
	let mut s = Session::new(Limit::SendWindow);
	let (video, audio, control) = (Counter::new(), Counter::new(), Counter::new());
	s.conn.fill(s.video, &video);
	s.conn.fill(s.audio, &audio);
	s.conn.fill(s.control, &control);
	let mut frames = s.conn.send_all();
	assert_eq!(s.conn.poll(s.audio, &audio, 2 * WINDOW), 0);
	assert_eq!(s.conn.poll(s.control, &control, 2 * WINDOW), 0);
	let rest = frames.split_off(1);

	s.conn.ack(frames);
	s.conn.state.settle_grants(Instant::ZERO, false);
	assert_eq!((control.wakes(), audio.wakes()), (1, 0));
	assert!(rest.len() >= 2);
	for frame in rest {
		s.conn.ack(vec![frame]);
	}
	assert!(
		s.conn.state.admission.holds_grant(s.control),
		"the batch keeps control's grant"
	);
	assert_eq!(audio.wakes(), 0, "control takes the whole batch");
	assert_eq!(s.conn.poll(s.control, &control, 2 * WINDOW), WINDOW);
}

/// A waiting writer moves in line when its stream priority changes.
#[test]
fn stream_priority_moves_a_waiting_writer() {
	for limit in LIMITS {
		let mut conn = Conn::new(limit);
		let (a, b) = (conn.open(None, 0), conn.open(None, 0));
		let (wa, wb) = (Counter::new(), Counter::new());
		conn.fill(a, &wa);
		assert_eq!(conn.poll(a, &wa, 1), 0);
		assert_eq!(conn.poll(b, &wb, 1), 0);
		conn.send(b).set_priority(1).unwrap();
		conn.free(1);
		assert_eq!((wa.wakes(), wb.wakes()), (0, 1), "{limit:?}: b now outranks a");
	}
}

/// A waiting writer moves in line when its group's priority changes, or it leaves its group.
#[test]
fn group_changes_move_waiting_writers() {
	#[derive(Debug, Clone, Copy)]
	enum Change {
		GroupPriority,
		Ungroup,
	}
	for limit in LIMITS {
		for change in [Change::GroupPriority, Change::Ungroup] {
			let mut s = Session::new(limit);
			let (video, audio) = (Counter::new(), Counter::new());
			s.conn.fill(s.video, &video);
			s.conn.fill(s.audio, &audio);
			// Video waits before audio, which outranks it
			assert_eq!(s.conn.poll(s.video, &video, 2 * WINDOW), 0);
			assert_eq!(s.conn.poll(s.audio, &audio, 2 * WINDOW), 0);
			match change {
				Change::GroupPriority => send::Groups {
					state: &mut s.conn.state,
				}
				.set_priority(&s._groups[1], 2),
				Change::Ungroup => s.conn.send(s.video).set_group(None).unwrap(),
			}
			s.conn.free(1);
			assert_eq!(
				(video.wakes(), audio.wakes()),
				(1, 0),
				"{limit:?} {change:?}: video now goes first"
			);
		}
	}
}

/// Among equal ranks the writer that waited longest goes first.
#[test]
fn equal_ranks_go_oldest_first() {
	for limit in LIMITS {
		let mut conn = Conn::new(limit);
		let (a, b) = (conn.open(None, 0), conn.open(None, 0));
		let (wa, wb) = (Counter::new(), Counter::new());
		conn.fill(a, &wa);
		assert_eq!(conn.poll(b, &wb, 1), 0);
		assert_eq!(conn.poll(a, &wa, 1), 0);
		conn.free(1);
		assert_eq!((wa.wakes(), wb.wakes()), (0, 1), "{limit:?}: b waited first");
	}
}

#[derive(Debug, Clone)]
enum Op {
	/// A writer polls to write this many bytes
	Poll(usize, u64),
	/// A writer stops polling, dropping its waiter
	Forget(usize),
	/// Credit frees up
	Free(u64),
	/// The executor runs the connection timer.
	Expire,
	/// A writer's stream moves to this priority
	Reprioritize(usize, i64),
	/// The video group moves to this priority
	Regroup(i64),
}

fn op() -> impl proptest::strategy::Strategy<Value = Op> {
	use proptest::prelude::*;
	prop_oneof![
		4 => (0..4usize, 1..3 * BASE).prop_map(|(writer, bytes)| Op::Poll(writer, bytes)),
		1 => (0..4usize).prop_map(Op::Forget),
		2 => (1..2 * BASE).prop_map(Op::Free),
		1 => Just(Op::Expire),
		1 => (0..4usize, -2..3i64).prop_map(|(writer, priority)| Op::Reprioritize(writer, priority)),
		1 => (-1..3i64).prop_map(Op::Regroup),
	]
}

proptest::proptest! {
	/// Under any interleaving of polls, abandoned waits, and freed credit: grants stay within the
	/// room, a wake always carries a grant, and credit nobody holds is only left over when the
	/// first writer in line may not take it.
	#[test]
	fn grants_never_strand_credit(limit in proptest::sample::select(LIMITS.to_vec()), ops in proptest::collection::vec(op(), 1..200)) {
		let mut s = Session::new(limit);
		// Control, audio, and two video streams at different priorities in the video group
		let video_group = &s._groups[1];
		let lower = s.conn.open(Some(video_group), -1);
		let ids = [s.control, s.audio, s.video, lower];
		let mut waiters: Vec<Counter> = ids.iter().map(|_| Counter::new()).collect();
		let mut now = Instant::ZERO;
		for op in ops {
			let before: Vec<usize> = waiters.iter().map(Counter::wakes).collect();
			match op {
				Op::Poll(i, bytes) => {
					s.conn.poll(ids[i], &waiters[i], bytes);
				}
				Op::Forget(i) => waiters[i] = Counter::new(),
				Op::Free(bytes) => s.conn.free(bytes),
				Op::Expire => now = now.saturating_add(super::GRANT_TTL),
				Op::Reprioritize(i, priority) => s.conn.send(ids[i]).set_priority(priority).unwrap(),
				Op::Regroup(priority) => send::Groups { state: &mut s.conn.state }.set_priority(&s._groups[1], priority),
			}
			let state = &mut s.conn.state;
			state.settle_grants(now, false);
			let room = state.write_limit();
			proptest::prop_assert!(state.admission.granted() <= room);
			let idle = state.admission.is_empty() && state.admission.granted() == 0;
			proptest::prop_assert_eq!(state.admission.is_idle(), idle);
			let rank = |id| state.send[&id].as_ref().map(|stream| (stream.rank(&state.pending), stream.blocked));
			for (i, waiter) in waiters.iter().enumerate() {
				if waiter.wakes() > before[i] {
					proptest::prop_assert!(state.admission.holds_grant(ids[i]), "woke {i} without a grant");
					// No writer still in line for credit outranks one just granted it
					let (granted, _) = rank(ids[i]).unwrap();
					for &other in &ids {
						if let Some((other_rank, Blocked::Waiting)) = rank(other) {
							let outranks = if other_rank.group == granted.group {
								other_rank.stream > granted.stream
							} else {
								other_rank.group.map(|g| std::cmp::Reverse(g.0)) < granted.group.map(|g| std::cmp::Reverse(g.0))
							};
							proptest::prop_assert!(!outranks, "{other} outranks granted {}", ids[i]);
						}
					}
				}
			}
			let free = room - state.admission.granted();
			if let Some((top, _)) = state.admission.top().filter(|_| free > 0) {
				let base = state.headroom_base();
				let headroom = top.headroom(base, |p, cap| state.pending.levels_above(p, cap));
				let window = state.send_window - state.buffered_data - state.admission.granted();
				proptest::prop_assert!(window <= headroom, "credit stranded behind {top:?}");
			}
		}
	}
}

/// A poll without a waiter keeps the place in line of a writer whose earlier poll's waiter
/// still waits, and a writer that only ever polled without one is counted but never woken.
#[test]
fn polls_without_a_waiter_keep_a_live_waiters_place() {
	for limit in LIMITS {
		let mut conn = Conn::new(limit);
		let (a, b) = (conn.open(None, 0), conn.open(None, 0));
		let waiter = Counter::new();
		conn.fill(a, &waiter);
		assert_eq!(conn.poll(b, &kio::Waiter::noop(), 1), 0);
		assert_eq!(conn.poll(a, &kio::Waiter::noop(), 1), 0);
		assert_eq!(conn.state.admission.len(), 2, "{limit:?}: both count as blocked");
		conn.free(1);
		assert_eq!(waiter.wakes(), 1, "{limit:?}: a keeps its place");
	}
}

/// A writer that blocked without a waiter stops counting as blocked once it writes again.
#[test]
fn a_blocked_writer_that_writes_stops_counting() {
	for limit in LIMITS {
		let mut conn = Conn::new(limit);
		let id = conn.open(None, 0);
		let noop = kio::Waiter::noop();
		conn.fill(id, &noop);
		assert_eq!(conn.state.admission.len(), 1, "{limit:?}");
		conn.free(1);
		assert_eq!(conn.poll(id, &noop, 1), 1, "{limit:?}");
		assert_eq!(conn.state.admission.len(), 0, "{limit:?}: no writer waits");
	}
}

#[test]
fn equal_groups_take_turns_even_on_partial_grants() {
	for limit in LIMITS {
		let mut conn = Conn::new(limit);
		let a = conn.group(0);
		let b = conn.group(0);
		let low = conn.open(Some(&a), 0);
		let high = conn.open(Some(&a), i64::MAX);
		let peer = conn.open(Some(&b), i64::MIN);
		let (wl, wh, wp) = (Counter::new(), Counter::new(), Counter::new());
		conn.fill(low, &wl);
		assert_eq!(conn.poll(high, &wh, WINDOW), 0);
		assert_eq!(conn.poll(peer, &wp, WINDOW), 0);
		for _ in 0..8 {
			conn.free(16);
			conn.free(16);
			assert_eq!(wl.wakes(), 0);
			let share = match limit {
				Limit::SendWindow => 15,
				Limit::MaxData => 16,
			};
			assert_eq!(conn.fill(high, &wh), share, "{limit:?}");
			assert_eq!(conn.fill(peer, &wp), share, "{limit:?}");
		}
	}
}

#[test]
fn only_local_headroom_blocks_the_send_window() {
	for limit in LIMITS {
		let mut s = Session::new(limit);
		let waiter = Counter::new();
		s.conn.fill(s.video, &waiter);
		assert_eq!(s.conn.state.send_window_full(), matches!(limit, Limit::SendWindow));
		s.conn.send(s.video).finish().unwrap();
		assert!(!s.conn.state.send_window_full());
	}
}

#[test]
fn an_unpolled_grant_keeps_headroom_blocked() {
	let mut conn = Conn::new(Limit::SendWindow);
	let group = conn.group(0);
	let a = conn.open(Some(&group), 1);
	let b = conn.open(Some(&group), 0);
	let (wa, wb) = (Counter::new(), Counter::new());
	conn.fill(a, &wa);
	conn.fill(b, &wb);
	conn.free(16);
	assert_eq!((wa.wakes(), wb.wakes()), (1, 0));
	assert!(conn.state.send_window_full());
	drop(wb);
	assert!(conn.state.send_window_full());
	assert_eq!(conn.poll(a, &wa, WINDOW), 15);
	assert!(!conn.state.send_window_full());

	// A full grant leaves the queue before the writer has had a chance to run.
	assert_eq!(conn.poll(a, &wa, 15), 0);
	conn.free(16);
	assert!(conn.state.send_window_full());
	assert_eq!(conn.poll(a, &wa, 15), 15);
	assert!(!conn.state.send_window_full());
}

#[test]
fn unsuccessful_repoll_preserves_the_group_turn() {
	for limit in LIMITS {
		let mut conn = Conn::new(limit);
		let a = conn.group(0);
		let b = conn.group(0);
		let high = conn.open(Some(&a), 1);
		let low = conn.open(Some(&a), 0);
		let peer = conn.open(Some(&b), -1);
		let (wh, wl, wp) = (Counter::new(), Counter::new(), Counter::new());
		conn.fill(high, &wh);
		conn.fill(low, &wl);
		conn.fill(peer, &wp);
		conn.free(16);
		assert!(conn.fill(high, &wh) > 0);
		assert_eq!(conn.poll(peer, &wp, WINDOW), 0);
		conn.free(16);
		assert_eq!(wp.wakes(), 1, "{limit:?}");
	}
}

/// Neither a top-up nor a batch renews a grant. A lone partial grant needs no driver timer.
#[test]
fn partial_grant_keeps_its_first_deadline() {
	for limit in LIMITS {
		let mut conn = Conn::new(limit);
		let first = conn.open(None, 1);
		let late = conn.open(None, 0);
		let dead = Counter::new();
		let live = Counter::new();
		conn.fill(first, &dead);
		let now = Instant::ZERO.saturating_add(crate::Duration::from_secs(20));
		conn.state.settle_grants(Instant::ZERO, false);
		conn.free(1);
		conn.state.settle_grants(now, false);
		assert_eq!(conn.state.grant_deadline(), None);
		let at = now.saturating_add(super::GRANT_TTL);
		let before = at.saturating_sub(crate::Duration::from_nanos(1));
		for _ in 0..8 {
			conn.free(1);
			conn.state.settle_grants(before, false);
		}
		assert_eq!(conn.poll(late, &live, 9), 0);
		assert_eq!(conn.state.grant_deadline(), Some(at));
		conn.state.settle_grants(at, false);
		assert_eq!(live.wakes(), 1);
		assert_eq!(conn.poll(late, &live, 9), 9);
	}
}
