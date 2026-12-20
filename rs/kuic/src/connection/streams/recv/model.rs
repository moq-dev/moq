//! All histories of three frames over three offsets, including holes, overlaps, a
//! conflicting final size and reordered reliable resets. Replay keeps the real assembler.

use super::*;
use crate::{Dir, Side};
use bytes::Bytes;
use klaw::{Disabled, Explore, Machine};

const DATA: &[u8] = b"abc";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Frame {
	Data { start: u32, end: u32, fin: bool },
	Reset { end: u32, reliable: u32 },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct History(Vec<Frame>);

impl Machine for History {
	type Event = Frame;
	type Output = ();

	fn step(&mut self, frame: Frame, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.0.push(frame);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let mut stream = Recv::new(DATA.len() as u64);
		let mut seen = [false; DATA.len()];
		let mut high = 0;
		let mut final_size = None;
		let mut reliable = None;
		let mut charged = 0;
		let mut returned = 0;
		for &frame in &self.0 {
			let (end, declares) = match frame {
				Frame::Reset { end, .. } => (end, true),
				Frame::Data { end, fin, .. } => (end, fin),
			};
			let valid =
				final_size.is_none_or(|size| end <= size && (!declares || end == size)) && (!declares || end >= high);
			let result = match frame {
				Frame::Data { start, end, fin } => {
					let data = Bytes::from_static(&DATA[start as usize..end as usize]);
					if valid {
						seen[start as usize..end as usize].fill(true);
					}
					stream
						.ingest(
							frame::Stream {
								id: StreamId::new(Side::Client, Dir::Uni, 0),
								offset: start.into(),
								fin,
								data,
							},
							DATA.len(),
							charged,
							DATA.len() as u64,
						)
						.map(|(spent, _)| (spent, 0))
				}
				Frame::Reset { end, reliable: keep } => {
					if valid {
						reliable = Some(reliable.unwrap_or(end).min(keep));
					}
					stream
						.reset(0u32.into(), end.into(), keep.into(), charged, DATA.len() as u64)
						.map(Option::unwrap_or_default)
				}
			};
			assert_eq!(result.is_ok(), valid);
			if let Ok((spent, freed)) = result {
				charged += spent;
				high = high.max(end);
				if declares {
					final_size = Some(end);
				}
				returned += freed;
				assert_eq!(charged, stream.unread_credit() + returned);
			}
			assert_eq!(stream.final_offset(), final_size.map(u64::from));
			assert_eq!(charged, u64::from(high));
		}
		let keep = reliable.unwrap_or(high) as usize;
		let prefix = seen[..keep].iter().take_while(|&&x| x).count();
		let mut delivered = Vec::new();
		while let Some(chunk) = stream.assembler.read(1) {
			delivered.extend_from_slice(&chunk);
		}
		assert_eq!(delivered, &DATA[..prefix]);
		assert_eq!(stream.unread_credit() as usize, keep - prefix);
		Ok(())
	}
}

impl Explore for History {
	fn events(&self, out: &mut Vec<Frame>) {
		if self.0.len() == 3 {
			return;
		}
		for end in 0..=DATA.len() as u32 {
			for start in 0..=end {
				out.push(Frame::Reset { end, reliable: start });
				for fin in [false, true] {
					out.push(Frame::Data { start, end, fin });
				}
			}
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		assert_eq!(self.0.len(), 3);
		Ok(())
	}
}

#[test]
fn immutable_final_size() {
	klaw::checker(History::default()).check().unwrap();
	assert!(
		klaw::checker(History::default())
			.find(|s, _| matches!(
				s.0.as_slice(),
				[
					Frame::Data {
						start: 2,
						end: 3,
						fin: true
					},
					Frame::Reset { end: 3, reliable: 2 },
					Frame::Reset { end: 3, reliable: 1 }
				]
			))
			.unwrap()
			.is_some()
	);
}

// Only receive credit is relevant to the in-order lease model. Rebuild its contiguous
// assembler from the two offsets, without replaying every packet on every graph edge.
impl Recv {
	pub(in crate::connection::streams) fn contiguous(end: u8, filled: u8, limit: u8, fin: bool) -> Box<Self> {
		let mut recv = Self::new(limit.into());
		recv.end = end.into();
		recv.data_end = recv.end;
		recv.state = RecvState::Recv {
			size: fin.then_some(recv.end),
		};
		if end > 0 {
			recv.assembler
				.insert(0, Bytes::from_static(&[0; 8][..end as usize]), end as usize);
			if filled > 0 {
				assert_eq!(recv.assembler.read(filled.into()).unwrap().len(), filled as usize);
			}
		}
		recv
	}

	pub(in crate::connection::streams) fn shaped_window(&self) -> u64 {
		self.window.unwrap()
	}

	pub(in crate::connection::streams) fn advertised(&self) -> u64 {
		self.sent_max_stream_data
	}
}
