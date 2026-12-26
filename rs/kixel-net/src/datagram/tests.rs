use std::task::Poll;

use bytes::Bytes;

use super::{
	Flow,
	flow::{End, pair},
};
use crate::{link::ResetCode, stream::Error, wire::MAX_DATAGRAM};

fn recv(flow: &Flow) -> Poll<Result<Option<Bytes>, Error>> {
	flow.poll_recv(&kio::Waiter::noop())
}

fn got(payload: &'static [u8]) -> Poll<Result<Option<Bytes>, Error>> {
	Poll::Ready(Ok(Some(Bytes::from_static(payload))))
}

/// A flow without room loses its oldest datagrams, never the newest, however large that is, and
/// each direction has room of its own.
#[test]
fn a_full_flow_loses_the_oldest() {
	let place = size_of::<Bytes>();
	let (near, far) = pair(2 * (place + 1), MAX_DATAGRAM);
	for payload in [&b"1"[..], b"2", b"3"] {
		near.send(payload).unwrap();
	}
	far.send(&b"back"[..]).unwrap();
	assert_eq!(recv(&far), got(b"2"));
	assert_eq!(recv(&far), got(b"3"));
	assert_eq!(recv(&far), Poll::Pending);
	assert_eq!(recv(&near), got(b"back"));

	near.send(&b"small"[..]).unwrap();
	near.send(vec![7; 10 * place]).unwrap();
	assert_eq!(recv(&far), Poll::Ready(Ok(Some(vec![7; 10 * place].into()))));

	// Empty ones take room too.
	for _ in 0..1000 {
		near.send(Bytes::new()).unwrap();
	}
	let held = std::iter::from_fn(|| match recv(&far) {
		Poll::Ready(Ok(Some(payload))) => Some(payload),
		_ => None,
	});
	assert_eq!(held.count(), 2);
}

/// What came before a clean end is still read, and a reset drops it.
#[test]
fn an_end_reaches_the_other_side() {
	let (near, far) = pair(1000, MAX_DATAGRAM);
	near.send(&b"last"[..]).unwrap();
	drop(near);
	assert_eq!(recv(&far), got(b"last"));
	assert_eq!(recv(&far), Poll::Ready(Ok(None)));
	assert_eq!(far.send(&b"late"[..]), Err(Error::Closed));

	let (near, far) = pair(1000, MAX_DATAGRAM);
	near.send(&b"last"[..]).unwrap();
	near.end(End::Reset(ResetCode::UNAUTHORIZED));
	drop(near);
	let cut = Error::Reset(ResetCode::UNAUTHORIZED);
	assert_eq!(recv(&far), Poll::Ready(Err(cut)));
	assert_eq!(far.send(&b"late"[..]), Err(cut));
}
