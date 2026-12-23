//! A stream keeps its slot, under the peer's limit or our own, until no state of it is left.

use bytes::Bytes;
use klaw::{Disabled, Explore, Machine};

use super::*;
use crate::connection::{stats::FrameStats, waits::Counter};
use crate::{Side, VarInt, transport_parameters::TransportParameters};

const BI: usize = Dir::Bi as usize;

/// A server allowing `max` streams a side, whose peer allows any number.
fn server(max: u32) -> StreamsState {
	let mut state = StreamsState::new(
		Side::Server,
		max.into(),
		max.into(),
		1024 * 1024,
		VarInt::from_u32(1024 * 1024),
		VarInt::from_u32(1024 * 1024),
	);
	state.set_params(&TransportParameters {
		initial_max_streams_uni: VarInt::from_u32(1 << 20),
		initial_max_streams_bidi: VarInt::from_u32(1 << 20),
		initial_max_data: VarInt::from_u32(1 << 20),
		initial_max_stream_data_uni: VarInt::from_u32(1 << 20),
		..TransportParameters::default()
	});
	state
}

/// The peer's data at `offset`.
fn data(state: &mut StreamsState, id: StreamId, offset: u64, data: &'static [u8], fin: bool) {
	let data = Bytes::from_static(data);
	let len = data.len();
	let frame = frame::Stream { id, offset, fin, data };
	let _ = state.received(frame, len, &mut Retransmits::default()).unwrap();
}

/// The peer ends its half with a byte missing.
fn end_with_gap(state: &mut StreamsState, id: StreamId) {
	data(state, id, 1, b"x", true);
}

fn peer_reset(state: &mut StreamsState, id: StreamId) {
	let frame = frame::ResetStream {
		id,
		error_code: 0u32.into(),
		final_offset: 0u32.into(),
		reliable_size: None,
	};
	let _ = state.received_reset(frame, &mut Retransmits::default()).unwrap();
}

fn stop(state: &mut StreamsState, pending: &mut Retransmits, id: StreamId) -> Result<(), recv::Error> {
	recv::Stream { id, state, pending }.stop(0u32.into())
}

fn reset(state: &mut StreamsState, pending: &mut Retransmits, id: StreamId) {
	let mut stream = send::Stream::new(id, state, pending, false);
	stream.reset(0u32.into()).unwrap();
	stream.release();
}

/// Write a packet of the control frames owed.
fn packet(state: &mut StreamsState, pending: &mut Retransmits) -> ThinRetransmits {
	let mut sent = ThinRetransmits::default();
	state.write_control_frames(&mut Vec::new(), pending, &mut sent, &mut FrameStats::default(), 1200);
	sent
}

/// The peer acknowledges a packet.
fn ack(state: &mut StreamsState, pending: &mut Retransmits, sent: ThinRetransmits) {
	let Some(sent) = sent.get() else {
		return;
	};
	for (&id, &size) in &sent.reset_stream {
		state.reset_acked(id, size, pending);
	}
	for frame in &sent.stop_sending {
		state.stop_sending_acked(frame.id);
	}
	state.end_ack_batch();
	state.queue_max_stream_id(pending);
}

/// The peer hears of no new slot while a STOP_SENDING is owed, however often it is lost.
#[test]
fn stopped_streams_return_slots_once_acknowledged() {
	const MAX: u32 = 16;
	let mut state = server(MAX);
	let mut pending = Retransmits::default();
	for index in 0..MAX.into() {
		let id = StreamId::new(Side::Client, Dir::Uni, index);
		end_with_gap(&mut state, id);
		stop(&mut state, &mut pending, id).unwrap();
		assert_eq!(stop(&mut state, &mut pending, id), Err(recv::Error::Closed));
	}
	for _ in 0..3 {
		assert!(!state.queue_max_stream_id(&mut pending));
		assert_eq!(pending.stop_sending.len(), MAX as usize);
		let lost = packet(&mut state, &mut pending);
		assert!(pending.stop_sending.is_empty());
		assert!(pending.requeue(lost, &state));
	}
	let sent = packet(&mut state, &mut pending);
	ack(&mut state, &mut pending, sent);
	assert!(pending.max_stream_id[Dir::Uni as usize]);
	assert_eq!(state.max_remote[Dir::Uni as usize], u64::from(2 * MAX));
	assert!(state.recv.is_empty());
}

/// A stream a quiesce asked to stop, then read to its end, reads as gone but keeps its slot until
/// the peer acknowledges the STOP_SENDING, and a stop of its own asks no second time.
#[test]
fn quiesced_streams_return_slots_once_acknowledged() {
	for read in [true, false] {
		let mut state = server(1);
		let mut pending = Retransmits::default();
		let id = StreamId::new(Side::Client, Dir::Uni, 0);
		data(&mut state, id, 0, b"x", false);
		assert_eq!(Streams::new(&mut state, &mut pending, false).accept(Dir::Uni), Some(id));
		assert!(state.quiesce(&mut pending, 0u32.into(), &Default::default()));
		if !read {
			stop(&mut state, &mut pending, id).unwrap();
		}
		data(&mut state, id, 1, b"", true);
		if read {
			let mut stream = recv::Stream {
				id,
				state: &mut state,
				pending: &mut pending,
			};
			let mut chunks = stream.test_reader();
			assert_eq!(chunks.next(1).unwrap().unwrap(), &b"x"[..]);
			assert!(chunks.next(1).unwrap().is_none());
		}
		assert_eq!(stop(&mut state, &mut pending, id), Err(recv::Error::Closed));
		assert_eq!(state.credit_stats().leased, 0);
		assert_eq!(pending.stop_sending.len(), 1);
		assert_eq!(state.max_remote[Dir::Uni as usize], 1);

		let sent = packet(&mut state, &mut pending);
		ack(&mut state, &mut pending, sent);
		assert_eq!(state.max_remote[Dir::Uni as usize], 2, "read: {read}");
		assert!(state.recv.is_empty());
	}
}

/// Opens wait on our own limit until every half of a stream is gone, whichever goes last, and
/// tell the peer nothing, since its limit has room.
#[test]
fn opens_wait_on_our_own_limit() {
	#[derive(Clone, Copy, Debug, PartialEq)]
	enum Last {
		ResetAcked,
		StopAcked,
		PeerFin,
		PeerReset,
		Limit,
	}
	for last in [
		Last::ResetAcked,
		Last::StopAcked,
		Last::PeerFin,
		Last::PeerReset,
		Last::Limit,
	] {
		let mut state = server(2);
		let mut pending = Retransmits::default();
		let open = |state: &mut StreamsState, waiter: &kio::Waiter| {
			Streams::new(state, &mut Retransmits::default(), false).poll_open(waiter, Dir::Bi, Default::default())
		};
		let opener = Counter::new();
		let Poll::Ready(Ok(id)) = open(&mut state, &opener) else {
			panic!("room for two");
		};
		assert!(open(&mut state, &opener).is_ready());
		assert!(open(&mut state, &opener).is_pending());
		assert!(!state.owes_streams_blocked());

		reset(&mut state, &mut pending, id);
		let reset = packet(&mut state, &mut pending);
		stop(&mut state, &mut pending, id).unwrap();
		let stopped = packet(&mut state, &mut pending);
		let (mut reset, mut stopped) = (Some(reset), Some(stopped));
		if last != Last::ResetAcked {
			ack(&mut state, &mut pending, reset.take().unwrap());
		}
		if last != Last::StopAcked {
			ack(&mut state, &mut pending, stopped.take().unwrap());
		}
		if matches!(last, Last::ResetAcked | Last::StopAcked) {
			peer_reset(&mut state, id);
		}
		assert_eq!(opener.wakes(), 0, "{last:?}");
		assert!(open(&mut state, &opener).is_pending(), "{last:?}");

		match last {
			Last::ResetAcked => ack(&mut state, &mut pending, reset.unwrap()),
			Last::StopAcked => ack(&mut state, &mut pending, stopped.unwrap()),
			Last::PeerFin => end_with_gap(&mut state, id),
			Last::PeerReset => peer_reset(&mut state, id),
			Last::Limit => state.set_max_concurrent(Dir::Bi, 3u32.into()),
		}
		assert_eq!(opener.wakes(), 1, "{last:?}");
		assert!(open(&mut state, &opener).is_ready(), "{last:?}");
		assert!(open(&mut state, &opener).is_pending(), "{last:?}");
		assert!(!state.owes_streams_blocked());
	}
}

/// One bidirectional stream, opened by either side, through every order of what ends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Event {
	/// The application stops the receive half
	Stop,
	/// The peer ends the receive half
	End,
	/// The application resets the send half
	Reset,
	/// Every control frame owed goes out
	Send,
	/// Every packet in flight is lost
	Lose,
	/// Every packet in flight is acknowledged
	Ack,
}

/// Where the model holds a control frame to be.
#[derive(Clone, Copy, PartialEq)]
enum Place {
	Unsent,
	Queued,
	Flying,
	Acked,
}

impl Place {
	fn moves(&mut self, from: Self, to: Self) {
		if *self == from {
			*self = to;
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Slot {
	local: bool,
	events: Vec<Event>,
}

const STEPS: usize = 7;

impl Machine for Slot {
	type Event = Event;
	type Output = ();

	fn step(&mut self, event: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.events.push(event);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let mut state = server(1);
		let mut pending = Retransmits::default();
		let id = match self.local {
			true => Streams::new(&mut state, &mut pending, false)
				.open(Dir::Bi, Default::default())
				.unwrap(),
			false => {
				let id = StreamId::new(Side::Client, Dir::Bi, 0);
				data(&mut state, id, 0, b"", false);
				assert_eq!(Streams::new(&mut state, &mut pending, false).accept(Dir::Bi), Some(id));
				id
			}
		};
		let mut flying = Vec::new();
		let (mut stop_frame, mut reset_frame) = (Place::Unsent, Place::Unsent);
		let mut ended = false;
		for &event in &self.events {
			match event {
				Event::Stop => {
					stop(&mut state, &mut pending, id).unwrap();
					stop_frame = Place::Queued;
				}
				Event::End => {
					end_with_gap(&mut state, id);
					ended = true;
				}
				Event::Reset => {
					reset(&mut state, &mut pending, id);
					reset_frame = Place::Queued;
				}
				Event::Send => {
					flying.push(packet(&mut state, &mut pending));
					stop_frame.moves(Place::Queued, Place::Flying);
					reset_frame.moves(Place::Queued, Place::Flying);
				}
				Event::Lose => {
					for sent in flying.drain(..) {
						pending.requeue(sent, &state);
					}
					stop_frame.moves(Place::Flying, Place::Queued);
					reset_frame.moves(Place::Flying, Place::Queued);
				}
				Event::Ack => {
					for sent in flying.drain(..) {
						ack(&mut state, &mut pending, sent);
					}
					stop_frame.moves(Place::Flying, Place::Acked);
					reset_frame.moves(Place::Flying, Place::Acked);
				}
			}
			let recv = !(ended && stop_frame == Place::Acked);
			let send = reset_frame != Place::Acked;
			if state.recv.contains_key(&id) != recv || state.send.contains_key(&id) != send {
				return Err("a half's state is held exactly while something needs it");
			}
			let held = recv || send;
			if state.local_full(Dir::Bi) != (self.local && held) {
				return Err("our own open waits exactly while the stream is held");
			}
			if (state.max_remote[BI] == 1) != (self.local || held) {
				return Err("the peer gets a slot back exactly once the stream is gone");
			}
			if pending.stop_sending.len() != usize::from(stop_frame == Place::Queued) {
				return Err("a STOP_SENDING is queued once");
			}
		}
		Ok(())
	}
}

impl Explore for Slot {
	fn events(&self, out: &mut Vec<Event>) {
		if self.events.len() == STEPS {
			return;
		}
		for once in [Event::Stop, Event::End, Event::Reset] {
			if !self.events.contains(&once) {
				out.push(once);
			}
		}
		out.extend([Event::Send, Event::Lose, Event::Ack]);
	}

	fn quiet(&self) -> Result<(), &'static str> {
		assert_eq!(self.events.len(), STEPS);
		Ok(())
	}
}

#[test]
fn a_slot_outlives_every_half_and_frame() {
	for local in [true, false] {
		let events = Vec::new();
		klaw::checker(Slot { local, events }).check().unwrap();
	}
}
