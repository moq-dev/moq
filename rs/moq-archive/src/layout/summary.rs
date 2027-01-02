//! What a resume needs of an object's table, read without holding the table.

use bytes::{Buf, Bytes};
use futures_util::{Stream, TryStreamExt};
use moq_net::track::Position;
use moq_net::varint;

use super::{MAX_VERSION, MIN_VERSION, SkipRuns, Start};
use crate::path::check_id;
use crate::{Error, Result};

/// No field takes more bytes.
const FIELD: usize = 8;

/// Where an object starts and ends, as its [`Table`](super::Table) says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Summary {
	/// As [`Table::start`](super::Table::start).
	pub start: Start,
	/// The last entry's group sequence.
	pub last: u64,
	/// As [`Table::next`](super::Table::next).
	pub next: Position,
}

impl Summary {
	/// Read the table an object of `size` bytes leads with from `chunks`, the object's bytes in
	/// order, polling for none past the one the table ends in. It holds one chunk at a time and a
	/// few fields, however long the table. `timed` is as for [`Table::decode`](super::Table::decode).
	///
	/// This refuses all that `Table::decode` does, except for a skip run that covers an entry between
	/// the first and the last: the skips follow the entries, so finding one takes every sequence.
	pub(crate) async fn read(
		chunks: impl Stream<Item = Result<Bytes>> + Unpin,
		size: u64,
		timed: bool,
	) -> Result<Self> {
		let mut fields = Fields {
			chunks,
			chunk: Bytes::new(),
			at: 0,
			size,
		};
		let version = fields.varint().await?;
		if !(MIN_VERSION..=MAX_VERSION).contains(&version) {
			return Err(Error::Version(version));
		}
		let frame_start = check_id(fields.varint().await?)?;
		let entries = fields.count(3).await?;

		// The first entry's sequence, then the last one's so far and where it leaves off.
		let mut first = None;
		let mut reached = None;
		let mut payload = 0u64;
		for _ in 0..entries {
			let gap = fields.varint().await?;
			let floor = match reached {
				None => 0,
				Some((last, _)) => last + 1,
			};
			let sequence = check_id(u64::checked_add(floor, gap).ok_or(Error::Overflow)?)?;
			let end = match fields.varint().await? {
				0 => None,
				1 => Some(fields.fixed().await?),
				_ => return Err(Error::Table),
			};
			if end.is_some_and(|end| end < sequence) {
				return Err(Error::Table);
			}
			let frames = fields.count(if timed { 2 } else { 1 }).await?;
			// Only a group end stored on its own has none.
			if frames == 0 && (end.is_none() || entries != 1 || frame_start == 0) {
				return Err(Error::Table);
			}
			for _ in 0..frames {
				if timed {
					let timestamp = check_id(fields.varint().await?)?;
					if end.is_some_and(|end| timestamp > end) {
						return Err(Error::Table);
					}
				}
				payload = payload.checked_add(fields.varint().await?).ok_or(Error::Overflow)?;
			}
			let next = match end {
				Some(_) => Position::group(sequence + 1),
				None => {
					let index = if first.is_none() { frame_start } else { 0 };
					Position::new(sequence, index.checked_add(frames).ok_or(Error::Overflow)?)
				}
			};
			first.get_or_insert(sequence);
			reached = Some((sequence, next));
		}
		let (Some(first), Some((last, next))) = (first, reached) else {
			return Err(Error::Empty);
		};

		if version >= 3 {
			let mut runs = SkipRuns::default();
			for _ in 0..fields.count(2).await? {
				let run = runs.next(fields.varint().await?, fields.varint().await?)?;
				if run.end > last || run.contains(&first) || (frame_start > 0 && run.start <= first) {
					return Err(Error::Sequence);
				}
			}
		}
		// The payloads fill the rest of the object exactly.
		if fields.at.checked_add(payload) != Some(size) {
			return Err(Error::Table);
		}
		Ok(Self {
			start: Start {
				group: first,
				frame: frame_start,
			},
			last,
			next,
		})
	}
}

/// Reads the fields of an object of `size` bytes from its `chunks`.
struct Fields<S> {
	chunks: S,
	/// What is left of the chunk being read.
	chunk: Bytes,
	/// How far it read.
	at: u64,
	size: u64,
}

impl<S: Stream<Item = Result<Bytes>> + Unpin> Fields<S> {
	async fn varint(&mut self) -> Result<u64> {
		self.field(|buf| varint::decode_quic(buf).ok()).await
	}

	async fn fixed(&mut self) -> Result<u64> {
		self.field(|buf| buf.try_get_u64().ok()).await
	}

	/// A count of items at least `min` bytes each, refused when the rest of the object can't hold it.
	async fn count(&mut self, min: u64) -> Result<u64> {
		let count = self.varint().await?;
		match count > self.size.saturating_sub(self.at) / min {
			true => Err(Error::Table),
			false => Ok(count),
		}
	}

	/// The next field, which `decode` reads or finds cut short, across as many chunks as it spans.
	async fn field(&mut self, decode: impl Fn(&mut &[u8]) -> Option<u64>) -> Result<u64> {
		// The start of a field that earlier chunks cut short, then what this one adds.
		let mut joined = [0; 2 * FIELD];
		let mut cut = 0;
		loop {
			let more = self.chunk.len().min(FIELD);
			joined[cut..cut + more].copy_from_slice(&self.chunk[..more]);
			let mut rest = &joined[..cut + more];
			if let Some(value) = decode(&mut rest) {
				let read = cut + more - rest.len();
				self.chunk.advance(read - cut);
				self.at += read as u64;
				return Ok(value);
			}
			// Too few bytes for a field, so `joined` has all of them. Free the chunk for the next.
			cut += more;
			self.chunk = Bytes::new();
			self.chunk = self.chunks.try_next().await?.ok_or(Error::Table)?;
		}
	}
}

#[cfg(test)]
mod test;
