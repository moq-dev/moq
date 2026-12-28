//! Reads the moq-lite-07 streams a link carried, apart from the code under test.

use std::time::Duration;

use crate::support::lite07::varint;
use crate::support::mock::{MockSession, WriteEvent};
use moq_net::clock::Instant;

const GROUP: u8 = 0;
const SUBSCRIBE: u8 = 2;

/// A decoded request message and when its first byte left the writer.
#[derive(Clone, Debug)]
pub struct Ask {
	pub at: Duration,
	pub order: usize,
	pub retire: Vec<u64>,
	pub ranges: Vec<Range>,
	pub ages: Vec<(u64, Option<Duration>)>,
}

/// A range declaration in a SUBSCRIBE or SUBSCRIBE_UPDATE.
#[derive(Clone, Debug)]
pub struct Range {
	pub id: u64,
	pub start: Anchor,
	pub end: Anchor,
}

/// The part of an anchor needed by the oracle to track its covered span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchor {
	pub point: Option<u64>,
	pub live: Option<Option<Duration>>,
	pub kind: AnchorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorKind {
	None,
	Time,
	Absolute,
	Live,
	Joined,
}

/// One SUBSCRIBE and what was answered on its stream.
#[derive(Debug)]
pub struct Exchange {
	pub link: String,
	pub live: Vec<Option<Duration>>,
	pub asks: Vec<Ask>,
	pub verdicts: Vec<Timed<Verdict>>,
}

/// A message retained with its simulated send instant and cross-direction order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timed<T> {
	pub at: Duration,
	pub order: usize,
	pub value: T,
}

/// A message on the way back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
	/// The range, where it starts, and the largest group the sender named, if any.
	Start(u64, Option<u64>, Option<u64>),
	End(u64),
	Drop(std::ops::Range<u64>),
	Skip(std::ops::Range<u64>),
	Old(std::ops::Range<u64>, Duration),
}

/// Each group `sender` opened a stream for, by when its header left.
pub fn groups(sender: &MockSession, epoch: Instant) -> Vec<(Duration, u64)> {
	let streams = sender.uni_events(GROUP);
	let sent = streams.iter().filter_map(|stream| {
		let (at, _, header) = messages(stream, epoch).into_iter().next()?;
		let mut header = header.as_slice();
		let _subscribe = varint(&mut header)?;
		Some((at, varint(&mut header)?))
	});
	sent.collect()
}

/// Every subscription `reader` made. Empty or reset replies remain exchanges.
pub fn exchanges(link: &str, reader: &MockSession, epoch: Instant) -> Vec<Exchange> {
	reader
		.bidi_events(SUBSCRIBE)
		.into_iter()
		.map(|[asked, answered]| {
			let (asks, live) = asks(&asked, epoch).unwrap_or_else(|| {
				panic!(
					"a whole SUBSCRIBE and its updates: {:?}",
					asked
						.iter()
						.flat_map(|event| event.bytes.iter())
						.copied()
						.collect::<Vec<_>>()
				)
			});
			Exchange {
				link: link.to_string(),
				live,
				asks,
				verdicts: verdicts(&answered, epoch),
			}
		})
		.collect()
}

fn message<'a>(buf: &mut &'a [u8]) -> Option<&'a [u8]> {
	let size = varint(buf)? as usize;
	take(buf, size)
}

fn take<'a>(buf: &mut &'a [u8], size: usize) -> Option<&'a [u8]> {
	let (head, rest) = buf.split_at_checked(size)?;
	*buf = rest;
	Some(head)
}

/// Decode complete length-prefixed messages and retain the first write that carried each one.
fn messages(events: &[WriteEvent], epoch: Instant) -> Vec<(Duration, usize, Vec<u8>)> {
	let mut events = events.to_vec();
	events.sort_by_key(|event| event.order);
	let mut bytes = Vec::new();
	let mut marks = Vec::new();
	let mut out = Vec::new();
	for event in events {
		for byte in event.bytes {
			bytes.push(byte);
			marks.push((event.at.saturating_duration_since(epoch), event.order));
		}
		loop {
			let mut input = bytes.as_slice();
			let Some(size) = varint(&mut input).map(|size| size as usize) else {
				break;
			};
			let header = bytes.len() - input.len();
			if input.len() < size {
				break;
			}
			let at = marks[0];
			out.push((at.0, at.1, input[..size].to_vec()));
			bytes.drain(..header + size);
			marks.drain(..header + size);
		}
	}
	out
}

fn asks(events: &[WriteEvent], epoch: Instant) -> Option<(Vec<Ask>, Vec<Option<Duration>>)> {
	let messages = messages(events, epoch);
	let (at, order, subscribe) = messages.first()?.clone();
	let mut body = subscribe.as_slice();
	varint(&mut body)?;
	message(&mut body)?;
	message(&mut body)?;
	take(&mut body, 1)?;
	if varint(&mut body)? != 0 {
		take(&mut body, 1)?;
	}
	message(&mut body)?;
	let mut next = 0;
	let mut live = Vec::new();
	let initial_ranges = ranges(&mut body, &mut next, &mut live)?;
	let mut asks = vec![Ask {
		at,
		order,
		retire: Vec::new(),
		ranges: initial_ranges,
		ages: Vec::new(),
	}];
	for (at, order, update) in messages.into_iter().skip(1) {
		let mut update = update.as_slice();
		let mut retire = Vec::new();
		for _ in 0..varint(&mut update)? {
			retire.push(varint(&mut update)?);
		}
		let ranges = ranges(&mut update, &mut next, &mut live)?;
		let mut ages = Vec::new();
		for _ in 0..varint(&mut update)? {
			let id = varint(&mut update)?;
			take(&mut update, 2)?;
			ages.push((id, age(&mut update)?));
		}
		asks.push(Ask {
			at,
			order,
			retire,
			ranges,
			ages,
		});
	}
	Some((asks, live))
}

fn ranges(body: &mut &[u8], next: &mut u64, live: &mut Vec<Option<Duration>>) -> Option<Vec<Range>> {
	let mut ranges = Vec::new();
	for _ in 0..varint(body)? {
		take(body, 2)?;
		let start = anchor(body)?;
		let end = anchor(body)?;
		if let Some(max) = start.live {
			live.push(max);
		}
		ranges.push(Range { id: *next, start, end });
		*next += 1;
	}
	Some(ranges)
}

fn age(buf: &mut &[u8]) -> Option<Option<Duration>> {
	Some(varint(buf)?.checked_sub(1).map(Duration::from_millis))
}

fn anchor(body: &mut &[u8]) -> Option<Anchor> {
	Some(match varint(body)? {
		0 => Anchor {
			point: None,
			live: None,
			kind: AnchorKind::None,
		},
		1 => Anchor {
			point: Some(varint(body)?),
			live: None,
			kind: AnchorKind::Time,
		},
		2 => {
			let point = varint(body)?;
			varint(body)?;
			Anchor {
				point: Some(point),
				live: None,
				kind: AnchorKind::Absolute,
			}
		}
		3 => {
			age(body)?;
			Anchor {
				point: None,
				live: Some(age(body)?),
				kind: AnchorKind::Live,
			}
		}
		4 => {
			let point = varint(body)?;
			varint(body)?;
			Anchor {
				point: Some(point),
				live: Some(age(body)?),
				kind: AnchorKind::Joined,
			}
		}
		other => panic!("anchor type {other}"),
	})
}

fn verdicts(events: &[WriteEvent], epoch: Instant) -> Vec<Timed<Verdict>> {
	let mut verdicts = Vec::new();
	for (at, order, kind, body) in answer_messages(events, epoch) {
		let mut body = body.as_slice();
		let mut next = || varint(&mut body).expect("a whole answer");
		let value = match kind {
			1 => Verdict::End(next()),
			2 => Verdict::Drop(next()..next()),
			3 => Verdict::Skip(next()..next()),
			4 => {
				let (id, start) = (next(), next().checked_sub(1));
				let largest = match next() {
					0 | 1 => None,
					2 => Some(next()),
					other => panic!("largest type {other}"),
				};
				Verdict::Start(id, start, largest)
			}
			5 => Verdict::Old(next()..next(), Duration::from_millis(next())),
			other => panic!("answer type {other}"),
		};
		verdicts.push(Timed { at, order, value });
	}
	verdicts.sort_by_key(|verdict| verdict.order);
	verdicts
}

/// Decode the unidirectional answer messages, whose stream payload has no outer length prefix.
fn answer_messages(events: &[WriteEvent], epoch: Instant) -> Vec<(Duration, usize, u64, Vec<u8>)> {
	let mut events = events.to_vec();
	events.sort_by_key(|event| event.order);
	let mut bytes = Vec::new();
	let mut marks = Vec::new();
	for event in &events {
		for byte in event.bytes.iter().copied() {
			bytes.push(byte);
			marks.push((event.at.saturating_duration_since(epoch), event.order));
		}
	}
	let mut out = Vec::new();
	let mut offset = 0;
	while offset < bytes.len() {
		let mut input = &bytes[offset..];
		let Some(kind) = varint(&mut input) else { break };
		let Some(size) = varint(&mut input).map(|size| size as usize) else {
			break;
		};
		let header = bytes[offset..].len() - input.len();
		if input.len() < size {
			break;
		}
		let at = marks[offset];
		out.push((at.0, at.1, kind, input[..size].to_vec()));
		offset += header + size;
	}
	out
}
