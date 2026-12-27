//! The probe holds two pictures. Each boundary must return the whole
//! presentation sequence, including pictures still held when input stops.
use super::*;
use klaw::{Disabled, History};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Op {
	Key,
	BFrames,
	Gap,
	End,
}

#[derive(Debug, Eq, PartialEq)]
enum Item {
	Frame(u128),
	Gap,
	End(u128),
}

fn unit(ms: u64, end: bool) -> moq_net::frame::Frame {
	let timestamp = Timestamp::from_micros(ms * 1000).unwrap();
	let payload = if end {
		Bytes::new()
	} else {
		Bytes::from_static(b"picture")
	};
	let mut buf = bytes::BytesMut::new();
	hang::container::Frame { timestamp, payload }.encode(&mut buf).unwrap();
	moq_net::frame::Frame::new(timestamp, buf.freeze())
}

struct Video<'a> {
	start: Start,
	runtime: &'a tokio::runtime::Runtime,
}
impl Video<'_> {
	async fn run(&self, ops: &[Op]) -> Vec<Item> {
		let (broadcast, track) = live_track();
		for at in [0, 100] {
			track.append_group(unit(at, false)).unwrap().finish().unwrap();
		}
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog(),
			"video",
			Options {
				start: self.start,
				estimate: false,
				delay: Delay {
					max: Some(Duration::from_secs(10)),
					..Default::default()
				},
				decoder: Config {
					backend: Backend::Named(probe::REORDER_NAME.into()),
					..Config::new()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		for (i, op) in ops.iter().enumerate() {
			let at = (i as u64 + 2) * 100;
			let mut group = if *op == Op::Gap {
				let writer = track.requests();
				let from = track.largest().unwrap().group + 1;
				let group = writer.create_group(unit(at, false)).unwrap();
				writer.drop_groups(from..group.start).unwrap();
				group
			} else {
				track.append_group(unit(at, *op == Op::End)).unwrap()
			};
			if *op == Op::BFrames {
				// Transport timestamps advance in decode order. Legacy carries
				// the picture's presentation time inside the access unit.
				for (decode, present) in [(20, 60), (40, 20), (60, 40)] {
					let mut frame = unit(at + present, false);
					frame.timestamp = Timestamp::from_millis(at + decode).unwrap();
					group.write_frame(frame).unwrap();
				}
			}
			group.finish().unwrap();
		}
		// A prefix ending at a marker must drain while the publisher is
		// still paused. Finishing first could hide a missing flush.
		let mut items = Vec::new();
		if ops.last() == Some(&Op::End) {
			loop {
				let read = consumer.read().await.unwrap().expect("open track");
				let ended = matches!(read, Read::End { .. });
				items.push(Item::from(read));
				if ended {
					break;
				}
			}
		}
		let _finished = track.finish().unwrap();
		while let Some(item) = consumer.read().await.unwrap() {
			items.push(Item::from(item));
		}
		items
	}
}

impl From<Read> for Item {
	fn from(item: Read) -> Self {
		match item {
			Read::Frame(frame) => Item::Frame(frame.timestamp.as_millis().unwrap()),
			Read::Gap { .. } => Item::Gap,
			Read::End { end } => Item::End(end.as_millis().unwrap()),
		}
	}
}

impl History for Video<'_> {
	type Event = Op;
	type Observation = Vec<Item>;
	fn events(&self, ops: &[Op], _: &Vec<Item>, out: &mut Vec<Op>) {
		out.extend([Op::Key, Op::BFrames, Op::Gap]);
		if ops.last() != Some(&Op::End) {
			out.push(Op::End);
		}
	}

	fn replay(&self, ops: &[Op], _: &mut klaw::ReplayCx) -> Result<Vec<Item>, Disabled> {
		let items = self.runtime.block_on(self.run(ops));
		let mut expected = vec![Item::Frame(100)];
		if self.start == Start::Oldest {
			expected.insert(0, Item::Frame(0));
		}
		for (i, op) in ops.iter().enumerate() {
			let at = (i as u128 + 2) * 100;
			match op {
				Op::Key => expected.push(Item::Frame(at)),
				Op::End => expected.push(Item::End(at)),
				Op::Gap => expected.extend([Item::Gap, Item::Frame(at)]),
				Op::BFrames => expected.extend([0, 20, 40, 60].map(|offset| Item::Frame(at + offset))),
			}
		}
		assert_eq!(items, expected, "{:?} {ops:?}", self.start);
		Ok(items)
	}
}

#[test]
fn lifecycle() {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_time()
		.start_paused(true)
		.build()
		.unwrap();
	let video = |start| Video {
		start,
		runtime: &runtime,
	};
	for start in [Start::Oldest, Start::Latest] {
		klaw::history(video(start)).up_to(3).check().unwrap();
	}
	klaw::history(video(Start::Oldest))
		.up_to(2)
		.find(|_, items| items.ends_with(&[Item::End(200), Item::Frame(300)]))
		.unwrap()
		.expect("a frame after an end");
}
