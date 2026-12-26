//! Reads the moq-lite-07 streams a link carried, apart from the code under test.

use std::time::Duration;

use crate::support::lite07::varint;
use crate::support::mock::MockSession;

const GROUP: u8 = 0;
const SUBSCRIBE: u8 = 2;

/// One SUBSCRIBE and what was answered on its stream.
#[derive(Debug)]
pub struct Exchange {
	/// The link it crossed.
	pub link: String,
	/// The max age of each live join it ever asked for, `None` for one without a limit.
	pub live: Vec<Option<Duration>>,
	/// Whether an update retired a range.
	pub retired: bool,
	pub verdicts: Vec<Verdict>,
}

/// A message on the way back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
	/// Where the range with this id starts, `None` for no group there.
	Start(u64, Option<u64>),
	/// The track's exclusive end.
	End(u64),
	Drop(std::ops::Range<u64>),
	Skip(std::ops::Range<u64>),
	Old(std::ops::Range<u64>, Duration),
}

/// The start of every group `sender` opened a stream for, in the order it did.
pub fn groups(sender: &MockSession) -> Vec<u64> {
	let streams = sender.uni_writes(GROUP);
	let starts = streams.iter().filter_map(|stream| {
		let mut buf = stream.as_slice();
		let mut header = message(&mut buf)?;
		let _subscribe = varint(&mut header)?;
		varint(&mut header)
	});
	starts.collect()
}

/// Every subscription `reader` made.
pub fn exchanges(link: &str, reader: &MockSession) -> Vec<Exchange> {
	let replies = reader.bidi_replies(SUBSCRIBE);
	(reader.bidi_writes(SUBSCRIBE).into_iter().zip(replies))
		.map(|(asked, answered)| {
			let (live, retired) = asks(&asked).expect("a whole SUBSCRIBE and its updates");
			Exchange {
				link: link.to_string(),
				live,
				retired,
				verdicts: verdicts(&answered),
			}
		})
		.collect()
}

/// A length-prefixed message off the front of `buf`, unless some of it is yet to be written.
fn message<'a>(buf: &mut &'a [u8]) -> Option<&'a [u8]> {
	let size = varint(buf)? as usize;
	take(buf, size)
}

fn take<'a>(buf: &mut &'a [u8], size: usize) -> Option<&'a [u8]> {
	let (head, rest) = buf.split_at_checked(size)?;
	*buf = rest;
	Some(head)
}

/// An `opt(i)` age in milliseconds.
fn age(buf: &mut &[u8]) -> Option<Option<Duration>> {
	Some(varint(buf)?.checked_sub(1).map(Duration::from_millis))
}

/// The max ages of the live joins in a SUBSCRIBE and the updates after it, and whether one of
/// those retired a range.
fn asks(mut buf: &[u8]) -> Option<(Vec<Option<Duration>>, bool)> {
	let mut live = Vec::new();
	let mut retired = false;
	let mut subscribe = message(&mut buf)?;
	let body = &mut subscribe;
	varint(body)?;
	// The broadcast's path and identity, then when it was minted.
	message(body)?;
	message(body)?;
	take(body, 1)?;
	if varint(body)? != 0 {
		take(body, 1)?;
	}
	message(body)?;
	// The ranges by id, so a retune says which hold a live join.
	let mut joins = Vec::new();
	ranges(body, &mut joins, &mut live)?;
	while !buf.is_empty() {
		let mut update = message(&mut buf)?;
		let body = &mut update;
		for _ in 0..varint(body)? {
			varint(body)?;
			retired = true;
		}
		ranges(body, &mut joins, &mut live)?;
		for _ in 0..varint(body)? {
			let id = varint(body)?;
			take(body, 2)?;
			let max = age(body)?;
			if joins[id as usize] {
				live.push(max);
			}
		}
	}
	Some((live, retired))
}

fn ranges(body: &mut &[u8], joins: &mut Vec<bool>, live: &mut Vec<Option<Duration>>) -> Option<()> {
	for _ in 0..varint(body)? {
		take(body, 2)?;
		let start = anchor(body)?;
		joins.push(start.is_some());
		live.extend(start);
		anchor(body)?;
	}
	Some(())
}

/// An anchor's max age, if it joins live.
fn anchor(body: &mut &[u8]) -> Option<Option<Option<Duration>>> {
	Some(match varint(body)? {
		0 => None,
		1 => varint(body).map(|_| None)?,
		2 => {
			varint(body)?;
			varint(body).map(|_| None)?
		}
		3 => {
			age(body)?;
			Some(age(body)?)
		}
		4 => {
			varint(body)?;
			varint(body)?;
			Some(age(body)?)
		}
		other => panic!("anchor type {other}"),
	})
}

fn verdicts(mut buf: &[u8]) -> Vec<Verdict> {
	let mut verdicts = Vec::new();
	while let (Some(kind), Some(mut body)) = (varint(&mut buf), message(&mut buf)) {
		let mut next = || varint(&mut body).expect("a whole answer");
		verdicts.push(match kind {
			1 => Verdict::End(next()),
			2 => Verdict::Drop(next()..next()),
			3 => Verdict::Skip(next()..next()),
			4 => Verdict::Start(next(), next().checked_sub(1)),
			5 => Verdict::Old(next()..next(), Duration::from_millis(next())),
			other => panic!("answer type {other}"),
		});
	}
	verdicts
}
