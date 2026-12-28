//! The track-free half of window consumption: frame payloads in, window events out.

use std::collections::VecDeque;

use serde::de::DeserializeOwned;
use serde_json::Value;

use super::consumer::Config;
use super::encoder::MAX_INDEX;
use super::op::{Header, Op};
use crate::{Error, Result};

/// One change to the window, as the consumer sees it.
///
/// The first header delivers its records as one [`Checkpoint`](Self::Checkpoint), even if the
/// first write happened after subscription. Subsequent single appends are [`Push`](Self::Push)
/// events, including those that open a group.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Event<T> {
	/// The unseen suffix of the initial header or a catch-up header. Any pops and skips come first.
	Checkpoint {
		/// Absolute index of the first record in this batch.
		index: u64,
		/// Consecutive records, oldest first. Always nonempty.
		records: Vec<T>,
	},

	/// This record joined the window, at this absolute index.
	Push {
		/// Absolute index assigned to the record.
		index: u64,
		/// The decoded record.
		value: T,
	},

	/// These records left the window.
	Pop(std::ops::Range<u64>),

	/// These records existed but will never be delivered: they were pushed and dropped while this
	/// consumer was behind.
	Skip(std::ops::Range<u64>),
}

/// Decodes one MoQ group's frames while borrowing the continuous window state.
pub struct Group<'a, T> {
	decoder: &'a mut Decoder<T>,
	codec: Codec,
}

/// Group-local decoding state used by both [`Group`] and [`Consumer`](super::Consumer).
pub(super) struct Codec {
	/// Whether the required frame-zero header has been decoded.
	positioned: bool,
}

impl Codec {
	pub(super) fn new() -> Self {
		Self { positioned: false }
	}
}

/// Why a frame was refused, which decides whether [`Consumer`](super::Consumer) reads past it.
#[derive(Debug)]
pub(super) enum Refused {
	/// The frame is malformed or cannot apply, which costs only its group.
	Frame(Error),
	/// The frame is valid but a record is not a `T`. Every later header restates that record, so
	/// reading on would stall in silence.
	Record(Error),
}

impl From<Error> for Refused {
	fn from(err: Error) -> Self {
		Self::Frame(err)
	}
}

/// Reconstructs window events from frame payloads.
///
/// The track-free core of [`Consumer`](super::Consumer). It tracks indices, not contents: it knows
/// where the window starts and how far it has delivered, so only unseen records reach the reader.
///
/// Group rolls are invisible here on purpose. A header restates the window, and this decoder emits
/// only what is new, so a reader sees one continuous stream of edits no matter how often the
/// publisher rolled.
pub struct Decoder<T> {
	/// Absolute index of the window's front, once a group header has positioned us.
	front: u64,

	/// Next index to deliver, or `None` before the first header. A fresh consumer adopts the first
	/// header's offset rather than skipping everything that came before it.
	delivered: Option<u64>,

	/// Events produced by the frames decoded so far, oldest first.
	events: VecDeque<Event<T>>,

	/// Reused key buffers for refusing a frame that repeats a key.
	check: crate::strict::Scratch,
}

impl<T> Decoder<T> {
	/// Create a decoder that has not yet been positioned by a group header.
	pub fn new(_config: Config) -> Self {
		Self {
			front: 0,
			delivered: None,
			events: VecDeque::new(),
			check: Default::default(),
		}
	}

	/// Borrow this decoder for one MoQ group.
	pub fn group(&mut self) -> Group<'_, T> {
		Group {
			decoder: self,
			codec: Codec::new(),
		}
	}

	/// Take the next event produced by the frames decoded so far.
	///
	/// Returns `None` once the queue is drained, which is a request for more frames rather than the
	/// end of anything: [`Group::decode`] refills it. Deliberately not [`Iterator`], whose
	/// `None` a caller would reasonably read as exhausted.
	pub fn next_event(&mut self) -> Option<Event<T>> {
		self.events.pop_front()
	}

	/// Absolute index of the oldest record in the window, and of the next to arrive.
	pub fn range(&self) -> std::ops::Range<u64> {
		self.front..self.delivered.unwrap_or(0)
	}
}

impl<T: DeserializeOwned> Decoder<T> {
	/// Decode one frame, queueing the events it implies.
	pub(super) fn decode(&mut self, group: &mut Codec, bytes: &[u8]) -> std::result::Result<(), Refused> {
		crate::strict::check(bytes, &mut self.check)?;

		if !group.positioned {
			let header = parse::<Header<T>, Header<Value>>(bytes)?;
			self.apply_header(header.offset, header.start.unwrap_or(header.offset), header.records)?;
			group.positioned = true;
			return Ok(());
		}

		match parse::<Op<T>, Op<Value>>(bytes)? {
			Op::Push(record) => self.apply_push(record)?,
			Op::Pop(count) => self.apply_pop(count)?,
		}
		Ok(())
	}

	/// Apply a logical window range and its decodable suffix.
	fn apply_header(&mut self, offset: u64, start: u64, mut records: Vec<T>) -> Result<()> {
		if offset > MAX_INDEX {
			return Err(Error::Json("window offset exceeds the safe integer range".into()));
		}
		if start < offset {
			return Err(Error::Json("window checkpoint starts before its offset".into()));
		}
		let len = u64::try_from(records.len()).map_err(|_| Error::Json("window length exceeds u64".into()))?;
		let end = start
			.checked_add(len)
			.filter(|end| *end <= MAX_INDEX)
			.ok_or_else(|| Error::Json("window range exceeds the safe integer range".into()))?;

		if let Some(delivered) = self.delivered {
			if offset < self.front || end < delivered {
				return Err(Error::Json("window header moved backwards".into()));
			}
			let popped = self.front..delivered.min(offset);
			if !popped.is_empty() {
				self.events.push_back(Event::Pop(popped));
			}
		}
		// Adopt the first offset. Keep even an arbitrarily large gap in one span.
		let delivered = self.delivered.unwrap_or(offset);
		if delivered < start {
			self.events.push_back(Event::Skip(delivered..start));
		}

		// A roll can carry an ordinary append, including every push with ops disabled.
		let index = delivered.max(start);
		if self.delivered == Some(index) && offset == self.front && end == index + 1 {
			let value = records.pop().expect("the header added one record");
			self.events.push_back(Event::Push { index, value });
		} else if index < end {
			// The overlap fits in the decoded vector since index < end = start + records.len().
			records.drain(..(index - start) as usize);
			self.events.push_back(Event::Checkpoint { index, records });
		}

		self.front = offset;
		self.delivered = Some(end);
		Ok(())
	}

	/// One record joined the back.
	fn apply_push(&mut self, record: T) -> Result<()> {
		let index = self.delivered.expect("group header positioned the decoder");
		let end = index
			.checked_add(1)
			.filter(|end| *end <= MAX_INDEX)
			.ok_or_else(|| Error::Json("window range exceeds the safe integer range".into()))?;
		self.events.push_back(Event::Push { index, value: record });
		self.delivered = Some(end);

		Ok(())
	}

	/// Records left the front.
	fn apply_pop(&mut self, count: u64) -> Result<()> {
		let len = self.delivered.expect("group header positioned the decoder") - self.front;
		if count > len {
			return Err(Error::Json(format!(
				"pop of {count} exceeds the {len} record(s) in the window"
			)));
		}
		if count > 0 {
			self.events.push_back(Event::Pop(self.front..self.front + count));
			self.front += count;
		}

		Ok(())
	}
}

/// Deserialize one whole frame, naming the JSON path of any failure. `Raw` is the same frame with
/// untyped records: one that parses as `Raw` alone was refused for a record's type.
fn parse<T: DeserializeOwned, Raw: DeserializeOwned>(bytes: &[u8]) -> std::result::Result<T, Refused> {
	// Tracking the path allocates for every key walked, which dwarfed the decode itself, so it only
	// runs again to explain a failure. Trailing data has no path, so it keeps the plain error.
	serde_json::from_slice(bytes).map_err(|err| {
		let tracked = serde_path_to_error::deserialize::<_, T>(&mut serde_json::Deserializer::from_slice(bytes));
		let err = Error::Json(tracked.err().map_or_else(|| err.to_string(), |err| err.to_string()));
		match serde_json::from_slice::<Raw>(bytes) {
			Ok(_) => Refused::Record(err),
			Err(_) => Refused::Frame(err),
		}
	})
}

impl<T> Group<'_, T> {
	/// Take the next event produced by this group's frames so far.
	pub fn next_event(&mut self) -> Option<Event<T>> {
		self.decoder.next_event()
	}

	/// Absolute index of the oldest record in the window, and of the next to arrive.
	pub fn range(&self) -> std::ops::Range<u64> {
		self.decoder.range()
	}
}

impl<T: DeserializeOwned> Group<'_, T> {
	/// Decode the next frame in this group.
	pub fn decode(&mut self, payload: &[u8]) -> Result<()> {
		self.decoder
			.decode(&mut self.codec, payload)
			.map_err(|refused| match refused {
				Refused::Frame(err) | Refused::Record(err) => err,
			})
	}
}
