//! A publisher whose bytes are written out here by hand, by the drafts, so that nothing here agrees with itself alone. Its node says
//! what there is and hears nothing after that, and this answers for it.

use std::collections::BTreeMap;

use moq_host::Out;

use super::{KIXEL, Net, moqt};

/// As moq-lite-08 writes a number.
pub fn leb(mut value: u64) -> Vec<u8> {
	// The first two bits say how many bytes it takes.
	match value {
		0..=0x7f => vec![value as u8],
		0x80..=0x3fff => {
			value |= 0x8000;
			vec![(value >> 8) as u8, value as u8]
		}
		_ => panic!("{value} is too large for a test"),
	}
}

/// One that may not be there.
fn opt(value: Option<u64>) -> Vec<u8> {
	leb(value.map_or(0, |value| value + 1))
}

/// What a relay asks of the publisher.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wish {
	Groups,
	Times,
	Info,
	Datagrams,
	/// What is past, which moq-transport asks for apart.
	Past,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Asked {
	/// What comes back has the next number.
	pub stream: u64,
	/// What the streams of its groups name it by.
	pub id: u8,
	pub wish: Wish,
}

/// The ext and the payload of each.
pub type Frames = Vec<(Vec<u8>, Vec<u8>)>;

pub struct Raw {
	pub node: usize,
	pub peer: usize,
	pub conn: u64,
	pub version: u64,
	next: u64,
	/// How many streams of groups it had.
	streams: u8,
	/// What it says of the track.
	pub ext: Vec<u8>,
	/// How many requests it answered.
	answered: usize,
	/// The frames of its last group, once the track is over.
	last: Option<(u64, Frames)>,
}

impl Raw {
	/// Node `peer` dials `node`, which has the broadcast already.
	pub fn new(net: &mut Net, peer: usize, node: usize, version: u64, is_relay: bool) -> Raw {
		let conn = net.link(peer, node, version, is_relay);
		net.deaf.insert(node);
		Raw { node, peer, conn, version, next: 102, streams: 0, ext: Vec::new(), answered: 0, last: None }
	}

	fn is_ietf(&self) -> bool {
		self.version != KIXEL && self.version >= moqt(0)
	}

	fn draft(&self) -> u64 {
		self.version - moqt(0)
	}

	/// A message of moq-transport.
	fn message(&self, kind: u8, body: &[u8]) -> Vec<u8> {
		assert!(body.len() < 0x80);
		let len = body.len() as u8;
		let len = if self.draft() >= 23 { vec![len] } else { vec![0, len] };
		[&[kind], &len[..], body].concat()
	}

	/// What the relay asks for, the last one last.
	fn asked(&self, net: &Net) -> Vec<Asked> {
		let mut came: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
		for (node, out) in &net.unheard {
			if let (true, Out::Write { stream, bytes }) = (*node == self.node, out) {
				came.entry(*stream).or_default().extend(bytes);
			}
		}
		let wish = |bytes: &[u8]| match (self.is_ietf(), bytes) {
			// The alias is up to us, so it is the number of the request.
			(true, [3, _, id, ..]) if self.draft() >= 23 => Some((*id, Wish::Groups)),
			(true, [3, _, _, id, ..]) => Some((*id, Wish::Groups)),
			// Its bounds take a byte each, as does the delay. An update may follow.
			(true, [22, ..]) => Some((0, Wish::Past)),
			(false, [2 | 34, len, rest @ ..]) if rest.len() >= *len as usize => match rest[*len as usize - 4] {
				0 => Some((rest[0], Wish::Groups)),
				1 => Some((rest[0], Wish::Times)),
				_ => Some((rest[0], Wish::Info)),
			},
			(false, [9 | 41, _, id, ..]) => Some((*id, Wish::Datagrams)),
			_ => None,
		};
		came.iter()
			.filter_map(|(stream, bytes)| {
				let (id, wish) = wish(bytes)?;
				Some(Asked { stream: *stream, id, wish })
			})
			.collect()
	}

	/// Answers what was asked for since. There is one track,
	/// which has no datagrams, starts with group 0, and has nothing that is past. False if there was none.
	pub fn answer(&mut self, net: &mut Net) -> bool {
		let asked = self.asked(net).split_off(self.answered);
		self.answered += asked.len();
		for it in &asked {
			match it.wish {
				Wish::Datagrams | Wish::Past => self.refuse(net, *it),
				_ => match self.last.clone() {
					None => self.accept(net, *it, 0),
					// Whoever asks for what is live gets the last group.
					Some((last, frames)) => {
						self.accept(net, *it, last);
						if it.wish == Wish::Groups {
							self.streams = 0;
							self.group(net, *it, last, &frames);
						}
						self.finish(net, *it, last, &frames);
					}
				},
			}
		}
		!asked.is_empty()
	}

	/// The only request for groups that isn't over.
	pub fn wanted(&self, net: &Net) -> Asked {
		let mut all = self.asked(net);
		all.retain(|it| it.wish == Wish::Groups && !self.is_over(net, *it));
		assert_eq!(all.len(), 1, "{all:?}");
		all[0]
	}

	/// Whether the relay wants no more of it.
	fn is_over(&self, net: &Net, asked: Asked) -> bool {
		net.unheard.iter().any(|(node, out)| *node == self.node && matches!(out, Out::Reset { stream, .. } if *stream == asked.stream))
	}

	fn write(&self, net: &mut Net, stream: u64, bytes: &[u8]) {
		net.inject(self.peer, self.conn, stream, bytes);
	}

	/// Says what the track is, whose first group is on its way.
	fn accept(&self, net: &mut Net, asked: Asked, first: u64) {
		let (first, ext) = (self.key(first), &self.ext[..]);
		let bytes = if self.is_ietf() {
			// The alias, no parameters, and the properties.
			self.message(4, &[&[asked.id, 0][..], ext].concat())
		} else {
			// The priority, no maximum age, a millisecond a tick, no refresh, and that there is an ext, which is so long.
			let info = [&[128, 0][..], &leb(1000), &[0, 0, 1], &leb(ext.len() as u64), ext].concat();
			// It starts there, and that is the latest.
			let body = [info, opt(Some(first)), opt(None), opt(None), opt(Some(first))].concat();
			[&[0][..], &leb(body.len() as u64), &body].concat()
		};
		self.write(net, asked.stream ^ 1, &bytes);
	}

	/// Has no way to the broadcast itself, for whatever moq-lite-08 or kixel-00 asked last.
	pub fn is_unroutable(&mut self, net: &mut Net) {
		let asked = *self.asked(net).last().expect("a request");
		self.answered += 1;
		net.inject_code(self.peer, self.conn, asked.stream ^ 1, 0x36);
	}

	/// Has nothing of that.
	fn refuse(&self, net: &mut Net, asked: Asked) {
		net.inject_reset(self.peer, self.conn, asked.stream ^ 1);
	}

	/// The key of a group. Those of moq-transport are a count, so that nobody has to wonder what is between two of them.
	pub fn key(&self, index: u64) -> u64 {
		if self.is_ietf() { index } else { index * 10 }
	}

	/// A whole group for this request, with an ext of each frame.
	pub fn group(&mut self, net: &mut Net, asked: Asked, index: u64, frames: &Frames) {
		let key = self.key(index);
		let stream = self.next;
		self.next += 4;
		self.streams += 1;
		let mut bytes = Vec::new();
		if self.is_ietf() {
			// It starts at its first object, has properties, and the default priority.
			bytes.extend([0x71, asked.id, key as u8]);
			for (ext, payload) in frames {
				bytes.extend([0, ext.len() as u8]);
				bytes.extend(ext);
				bytes.push(payload.len() as u8);
				bytes.extend(payload);
			}
			// The group ends there.
			bytes.extend([0, 0, 0, 3]);
		} else {
			// Which group is before this one, if any is.
			let before = if index == 0 { vec![1] } else { [vec![2], leb(self.key(index - 1))].concat() };
			// The first frame, and that they have an ext.
			let head = [vec![asked.id], leb(key), before, vec![0, 1]].concat();
			bytes.extend([if self.version == KIXEL { 32 } else { 0 }, head.len() as u8]);
			bytes.extend(head);
			for (index, (ext, payload)) in frames.iter().enumerate() {
				bytes.extend(leb(payload.len() as u64 + 2));
				if index > 0 {
					bytes.push(1);
				}
				bytes.extend(leb(ext.len() as u64));
				bytes.extend(ext);
				bytes.extend(payload);
			}
			bytes.push(0);
		}
		self.write(net, stream, &bytes);
		net.inject_end(self.peer, self.conn, stream);
	}

	/// The track is over, and this was its last group.
	pub fn finish(&mut self, net: &mut Net, asked: Asked, last: u64, frames: &Frames) {
		self.last = Some((last, frames.clone()));
		let last = self.key(last);
		let bytes = if self.is_ietf() {
			self.message(11, &[2, self.streams, 0])
		} else {
			let body = [opt(Some(last)), opt(None)].concat();
			[&[1, body.len() as u8][..], &body].concat()
		};
		self.write(net, asked.stream ^ 1, &bytes);
		net.inject_end(self.peer, self.conn, asked.stream ^ 1);
	}
}
