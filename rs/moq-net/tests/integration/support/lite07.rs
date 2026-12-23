//! Reading what a side wrote on its lite-07 Announce and Group Streams.

/// The first byte of a lite-07 Announce Stream, and its ANNOUNCE_START and
/// ANNOUNCE_REQUEST messages.
pub const ANNOUNCE_STREAM: u8 = 3;
pub const ANNOUNCE_START: u64 = 0;
pub const ANNOUNCE_REQUEST: u64 = 5;

/// A lite-07 varint off the front of `buf`: as many leading ones as bytes follow.
fn varint(buf: &mut &[u8]) -> Option<u64> {
	let first = *buf.first()?;
	let more = first.leading_ones() as usize;
	let rest = buf.get(1..1 + more)?;
	let lead = match more {
		8 => 0,
		more => u64::from(first & (0xff >> (more + 1))),
	};
	let value = rest.iter().fold(lead, |value, byte| (value << 8) | u64::from(*byte));
	*buf = &buf[1 + more..];
	Some(value)
}

/// How many messages of `kind` `transport`'s side has sent on its lite-07 Announce Stream.
pub fn sent(transport: &super::mock::MockSession, kind: u64) -> usize {
	let mut count = 0;
	for stream in transport.uni_writes(ANNOUNCE_STREAM) {
		let mut buf = stream.as_slice();
		while let (Some(typ), Some(size)) = (varint(&mut buf), varint(&mut buf)) {
			let Some(rest) = buf.get(size as usize..) else {
				break;
			};
			buf = rest;
			count += usize::from(typ == kind);
		}
	}
	count
}

/// The start of the group whose lite-07 Group Stream `buf` opens, and how many bytes its type
/// and GROUP header take; `None` for another stream.
pub fn group_header(buf: &[u8]) -> Option<(u64, usize)> {
	const GROUP_STREAM: u64 = 0;
	let mut rest = buf;
	if varint(&mut rest)? != GROUP_STREAM {
		return None;
	}
	let size = varint(&mut rest)? as usize;
	let header = buf.len() - rest.len() + size;
	let _subscribe = varint(&mut rest)?;
	Some((varint(&mut rest)?, header))
}
