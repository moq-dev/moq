//! Replay real subscriptions. Each packet carries its own sample value so a
//! stale tail cannot pass for a fresh packet with the right timestamp.
use super::*;
use crate::decode::{Decoded, backend};
use klaw::{Disabled, History};
use moq_net::Timestamp;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
	Pipeline,
	Primed,
	Plc,
}

struct Stub {
	codec: Codec,
	held: Option<Decoded>,
	ready: VecDeque<Decoded>,
}

impl backend::Backend for Stub {
	fn decode(&mut self, packet: &[u8]) -> Result<Submitted, Error> {
		let value = match packet {
			[id] => f32::from(*id),
			[] if self.conceals() => -1.,
			_ => panic!("unexpected packet"),
		};
		let output = Decoded {
			samples: vec![value; 160],
			activity: Activity::Active,
		};
		match self.codec {
			Codec::Plc => self.ready.push_back(output),
			Codec::Pipeline | Codec::Primed => self.ready.extend(self.held.replace(output)),
		}
		Ok(Ok(()))
	}

	fn receive(&mut self) -> Result<Option<Decoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.ready.extend(self.held.take());
		Ok(())
	}

	fn reset(&mut self) -> Result<(), Error> {
		self.ready.clear();
		self.held = None;
		Ok(())
	}

	fn sample_rate(&self) -> u32 {
		8000
	}

	fn layout(&self) -> Layout {
		Layout::Mono
	}

	fn conceals(&self) -> bool {
		self.codec == Codec::Plc
	}

	fn delay(&self) -> usize {
		if self.codec == Codec::Primed { 80 } else { 0 }
	}

	fn name(&self) -> &str {
		"history"
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
	Packet,
	Hole(u64),
	Missing,
	End,
}

#[derive(Debug, PartialEq, Eq)]
enum Item {
	Frame(u128, i32, usize),
	Gap,
	End(u128),
}

#[derive(Clone, Copy)]
struct Audio {
	start: Start,
	codec: Codec,
}

fn packet(ms: u64, id: Option<u8>) -> moq_net::frame::Frame {
	let timestamp = Timestamp::from_micros(ms * 1000).unwrap();
	let payload = id.into_iter().collect::<Bytes>();
	let mut buf = bytes::BytesMut::new();
	hang::container::Frame { timestamp, payload }.encode(&mut buf).unwrap();
	moq_net::frame::Frame::new(timestamp, buf.freeze())
}

impl Audio {
	async fn run(&self, ops: &[Op], output: Output, backlog_offset: u8) -> Vec<Read> {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		for id in 1..=2 {
			track
				.append_group(packet((id - 1) * 20, Some(backlog_offset + id as u8)))
				.unwrap()
				.finish()
				.unwrap();
		}
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 8000, 1);
		let options = Options {
			start: self.start,
			output,
			estimate: false,
			delay: Delay {
				max: Some(Duration::from_secs(10)),
				..Default::default()
			},
			..Options::new()
		};
		let mut prepared = Consumer::prepare(&catalog, options).unwrap();
		prepared.decoder = Decoder::from_backend(Box::new(Stub {
			codec: self.codec,
			held: None,
			ready: VecDeque::new(),
		}));
		let mut consumer = prepared
			.subscribe(&moq_mux::Binding::new(broadcast.consume()), "audio")
			.await
			.unwrap();
		let mut at = 40;
		for (i, op) in ops.iter().enumerate() {
			let id = Some(i as u8 + 3);
			match op {
				Op::End => {
					let mut group = track.append_group(packet(at, None)).unwrap();
					if self.codec == Codec::Primed {
						group
							.write_frame(packet(at, Some(backlog_offset + i as u8 + 3)))
							.unwrap();
					}
					group.finish().unwrap();
					at += 40;
					continue;
				}
				Op::Hole(ms) => at += ms,
				Op::Missing => {
					at += 140;
					let writer = track.requests();
					let from = track.largest().unwrap().group + 1;
					let group = writer.create_group(packet(at, id)).unwrap();
					writer.drop_groups(from..group.start).unwrap();
					group.finish().unwrap();
					at += 20;
					continue;
				}
				Op::Packet => {}
			}
			track.append_group(packet(at, id)).unwrap().finish().unwrap();
			at += 20;
		}
		// A prefix ending at a marker must drain while the publisher is
		// still paused. Finishing first could hide a missing flush.
		let mut items = Vec::new();
		if ops.last() == Some(&Op::End) {
			loop {
				let read = consumer.read().await.unwrap().expect("open track");
				let ended = matches!(read, Read::End { .. });
				items.push(read);
				if ended {
					break;
				}
			}
		}
		let _finished = track.finish().unwrap();
		while let Some(item) = consumer.read().await.unwrap() {
			items.push(item);
		}
		items
	}
}

impl From<Read> for Item {
	fn from(item: Read) -> Self {
		match item {
			Read::Frame(frame) => {
				let samples = frame.data.as_chunks::<4>().0;
				let value = f32::from_le_bytes(samples[0]);
				assert!(value < 0. || samples.iter().all(|s| f32::from_le_bytes(*s) == value));
				Item::Frame(frame.timestamp.as_millis().unwrap(), value as i32, samples.len())
			}
			Read::Gap { .. } => Item::Gap,
			Read::End { end } => Item::End(end.as_millis().unwrap()),
		}
	}
}

impl History for Audio {
	type Event = Op;
	type Observation = Vec<Item>;

	fn events(&self, ops: &[Op], _: &Vec<Item>, out: &mut Vec<Op>) {
		out.push(Op::Packet);
		if self.codec != Codec::Primed {
			out.extend([Op::Hole(20), Op::Hole(140), Op::Missing]);
		}
		if ops.last() != Some(&Op::End) {
			out.push(Op::End);
		}
	}

	fn replay(&self, ops: &[Op], _: &mut klaw::ReplayCx) -> Result<Vec<Item>, Disabled> {
		let items: Vec<_> = kio::clock::sim::run_seeded(0, self.run(ops, Output::default(), 0))
			.into_iter()
			.map(Item::from)
			.collect();
		// A half-packet of startup delay is paid back by the final packet
		// in the marker group. Its second half is padding beyond the end.
		let primed = self.codec == Codec::Primed;
		let mut expected = match (self.start, primed) {
			(Start::Latest, _) => vec![Item::Frame(20, 2, 160)],
			(Start::Oldest, true) => vec![Item::Frame(0, 1, 80), Item::Frame(10, 2, 160)],
			(Start::Oldest, false) => vec![Item::Frame(0, 1, 160), Item::Frame(20, 2, 160)],
		};
		let mut at = 40;
		for (i, op) in ops.iter().enumerate() {
			if *op == Op::End {
				expected.push(Item::End(at));
				if primed {
					expected.push(Item::Frame(at - 10, i as i32 + 3, 80));
				}
				at += 40;
				continue;
			}
			let hole = match op {
				Op::Missing => 140,
				Op::Hole(ms) => u128::from(*ms),
				_ => 0,
			};
			let fresh = i > 0 && ops[i - 1] == Op::End;
			let plc = if self.codec == Codec::Plc && !fresh {
				hole.min(CONCEAL_MAX.as_millis())
			} else {
				0
			};
			for offset in (0..plc).step_by(20) {
				expected.push(Item::Frame(at + offset, -1, 160));
			}
			if hole > plc && (!fresh || *op == Op::Missing) {
				expected.push(Item::Gap);
			}
			at += hole;
			let id = i as i32 + 3;
			expected.push(match (primed, fresh) {
				(true, true) => Item::Frame(at, id, 80),
				(true, false) => Item::Frame(at - 10, id, 160),
				_ => Item::Frame(at, id, 160),
			});
			at += 20;
		}
		assert_eq!(items, expected, "{:?} {:?} {ops:?}", self.start, self.codec);
		Ok(items)
	}
}

#[test]
fn lifecycle() {
	let search = |start, codec| klaw::history(Audio { start, codec }).up_to(3);
	for search in [
		search(Start::Oldest, Codec::Pipeline),
		search(Start::Oldest, Codec::Plc).cover("a restart after concealment", |_, items| {
			items.ends_with(&[
				Item::Frame(40, -1, 160),
				Item::Frame(60, 3, 160),
				Item::End(80),
				Item::Frame(140, 5, 160),
			])
		}),
		search(Start::Latest, Codec::Pipeline),
		search(Start::Latest, Codec::Plc),
	] {
		search.check().unwrap();
	}
}

#[test]
fn trimmed_tail_then_fresh_encoder() {
	let audio = Audio {
		start: Start::Oldest,
		codec: Codec::Primed,
	};
	let report = klaw::history(audio)
		.up_to(3)
		.cover("a trimmed tail and a fresh encoder", |_, items| {
			items.ends_with(&[Item::End(40), Item::Frame(30, 3, 80), Item::Frame(80, 4, 80)])
		})
		.check()
		.unwrap();
	let witness = report.witness("a trimmed tail and a fresh encoder").unwrap();

	// Change only the stopped encoder's PCM. The resampler can still
	// release its tail after End, but none can bleed into the restart.
	let resumed = |backlog_offset| {
		let output = Output {
			sample_rate: Some(16000),
			..Output::default()
		};
		kio::clock::sim::run_seeded(0, audio.run(witness, output, backlog_offset))
			.into_iter()
			.filter_map(|read| match read {
				Read::Frame(frame) if frame.timestamp.as_micros().unwrap() >= 40_000 => {
					Some((frame.timestamp, frame.data))
				}
				_ => None,
			})
			.collect::<Vec<_>>()
	};
	let frames = resumed(0);
	assert_eq!(frames[0].0.as_micros().unwrap(), 80_000);
	assert_eq!(frames, resumed(10));
}
