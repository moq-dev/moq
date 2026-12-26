//! Reading what a side wrote on its lite-07 Announce and Group Streams.

/// The first byte of a lite-07 Announce Stream, and its ANNOUNCE_START,
/// ANNOUNCE_END, and ANNOUNCE_REQUEST messages.
pub const ANNOUNCE_STREAM: u8 = 3;
pub const ANNOUNCE_START: u64 = 0;
pub const ANNOUNCE_END: u64 = 1;
pub const ANNOUNCE_REQUEST: u64 = 5;

/// A lite-07 varint off the front of `buf`: as many leading ones as bytes follow.
pub fn varint(buf: &mut &[u8]) -> Option<u64> {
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

/// How many messages of `kind` `transport`'s side has sent on its lite-07 Announce Stream, or on
/// the Route Stream a link has in its place, whose messages take the same numbers.
pub fn sent(transport: &super::mock::MockSession, kind: u64) -> usize {
	// A Route Stream says first which service it is for, and whether its sender would route.
	let header = if transport.is_link() { 2 } else { 0 };
	(transport.uni_writes(ANNOUNCE_STREAM).iter())
		.filter_map(|stream| stream.get(header..))
		.map(|stream| messages(stream).filter(|(typ, _)| *typ == kind).count())
		.sum()
}

/// The type and body of each whole message in `buf`.
fn messages(mut buf: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
	std::iter::from_fn(move || {
		let (typ, size) = (varint(&mut buf)?, varint(&mut buf)?);
		let body = buf.get(..size as usize)?;
		buf = &buf[body.len()..];
		Some((typ, body))
	})
}

/// The relays each SUBSCRIBE_PATH, or DATAGRAMS_PATH on a [`DATAGRAMS_STREAM`], names that the
/// peer of `transport` sent on each bidi stream of `kind`, over a link, since
/// [`record_bidi_writes`](super::mock::MockSession::record_bidi_writes).
pub fn paths(transport: &super::mock::MockSession, kind: u8) -> Vec<Vec<Vec<u64>>> {
	let path = if kind == DATAGRAMS_STREAM { 1 } else { 6 };
	(transport.bidi_replies(kind).iter())
		.map(|reply| {
			(messages(reply).filter(|(typ, _)| *typ == path))
				.map(|(_, mut body)| {
					let count = varint(&mut body).unwrap();
					(0..count).map(|_| varint(&mut body).unwrap()).collect()
				})
				.collect()
		})
		.collect()
}

/// The first byte of a lite-07 Datagrams Stream.
pub const DATAGRAMS_STREAM: u8 = 9;

/// The first byte of a lite-07 Subscribe Stream.
pub const SUBSCRIBE_STREAM: u8 = 2;

/// The first byte of a lite-07 Group Stream.
pub const GROUP_STREAM: u8 = 0;

/// The start of the group whose lite-07 Group Stream `buf` opens, and how many bytes its type
/// and GROUP header take.
pub fn group_header(buf: &[u8]) -> Option<(u64, usize)> {
	let mut rest = buf.get(1..)?;
	let size = varint(&mut rest)? as usize;
	let header = buf.len() - rest.len() + size;
	let _subscribe = varint(&mut rest)?;
	Some((varint(&mut rest)?, header))
}

/// GROUP and SUBSCRIBE both start with a length and Subscribe ID after the stream type.
pub fn subscribe_id(mut rest: &[u8]) -> Option<u64> {
	let size = varint(&mut rest)? as usize;
	let mut body = rest.get(..size)?;
	varint(&mut body)
}
