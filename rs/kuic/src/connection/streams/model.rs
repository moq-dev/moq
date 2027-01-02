//! Interleave MAX_DATA, MAX_STREAM_DATA, writes, FIN, STOP_SENDING and RESET_STREAM_AT.
//! Opening with one byte of credit lets either limit become the only blocker.

use super::*;
use crate::{Side, VarInt, transport_parameters::TransportParameters};
use kla::{Disabled, Explore, Machine};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Event {
	Connection,
	Stream,
	Write,
	Finish,
	Stop,
	Reset,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Sender(Vec<Event>);

impl Machine for Sender {
	type Event = Event;
	type Output = ();

	fn step(&mut self, event: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.0.push(event);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let mut s = StreamsState::new(Side::Client, 0u32.into(), 0u32.into(), 16, VarInt::MAX, VarInt::MAX);
		s.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_data: 1u32.into(),
			initial_max_stream_data_uni: 1u32.into(),
			reset_stream_at: true,
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let id = Streams::new(&mut s, &mut pending, false)
			.open(Dir::Uni, Default::default())
			.unwrap();
		let mut written = 0;
		let mut prefix = None;
		let mut finished = false;
		let mut stopped = false;
		let mut final_size = None;
		let mut limit = 1;
		let mut connection = 1;
		for &event in &self.0 {
			let reset = final_size.is_some();
			let mut tx = send::Stream {
				id,
				state: &mut s,
				pending: &mut pending,
				closed: false,
			};
			match event {
				Event::Connection => {
					connection = 3;
					s.received_max_data(3u32.into());
					s.received_max_data(0u32.into());
				}
				Event::Stream => {
					if !finished && !reset {
						limit = 3;
					}
					s.received_max_stream_data(id, 3).unwrap();
					s.received_max_stream_data(id, 0).unwrap();
				}
				Event::Write => {
					let poll = tx.try_write(&mut &b"x"[..]);
					if finished || stopped || reset {
						assert!(matches!(poll, Poll::Ready(Err(_))));
					} else if written == limit.min(connection) {
						assert!(poll.is_pending());
					} else {
						assert_eq!(poll, Poll::Ready(Ok(1)));
						written += 1;
						prefix.get_or_insert_with(|| tx.offset());
					}
				}
				Event::Finish => {
					let ok = tx.finish().is_ok();
					assert_eq!(ok, !reset && !stopped && !finished);
					finished |= ok;
				}
				Event::Stop => {
					s.received_stop_sending(id, 1u32.into()).unwrap();
					stopped = true;
				}
				Event::Reset => {
					let offset = prefix.unwrap_or_else(|| tx.offset());
					assert_eq!(tx.reset_at(offset, 0u32.into()).is_ok(), !reset);
					// No packets go out in this model. Only a promised prefix counts.
					final_size.get_or_insert(u64::from(!stopped && written > 0));
				}
			}
			assert_eq!(s.max_data, connection);
			assert_eq!(s.data_sent, final_size.unwrap_or(written));
			if let Some(send) = s.send[&id].as_deref() {
				assert_eq!(send.max_data, limit);
				assert_eq!(s.buffered_data, send.pending.buffered());
				assert_eq!(send.peer_stopped(), stopped);
				assert_eq!(send.is_reset(), final_size.is_some());
				if let Some(final_size) = final_size {
					let frame = send.reset_frame(id, true).unwrap();
					let reliable = u64::from(!stopped && written > 0);
					assert_eq!(u64::from(frame.final_offset), final_size);
					assert_eq!(frame.reliable_size.map_or(0, u64::from), reliable);
					assert_eq!(send.pending.offset(), reliable);
				}
			}
		}
		Ok(())
	}
}

impl Explore for Sender {
	fn events(&self, out: &mut Vec<Event>) {
		if self.0.len() < 6 {
			for e in [
				Event::Write,
				Event::Finish,
				Event::Stop,
				Event::Reset,
				Event::Connection,
				Event::Stream,
			] {
				if e == Event::Write || !self.0.contains(&e) {
					out.push(e);
				}
			}
		}
	}
	fn quiet(&self) -> Result<(), &'static str> {
		assert_eq!(self.0.len(), 6);
		Ok(())
	}
}

#[test]
fn final_size_outlives_reliable_prefix() {
	use Event::*;
	kla::checker(Sender::default()).check().unwrap();
	assert!(
		kla::checker(Sender::default())
			.find(|s, _| s.0 == [Write, Connection, Stream, Write, Reset, Stop])
			.unwrap()
			.is_some()
	);
}
