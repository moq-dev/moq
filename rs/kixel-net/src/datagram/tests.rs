use std::task::Poll;

use bytes::Bytes;

use super::{
	Flow,
	flow::{End, Half, Waiting, pair},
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

/// A flow lines up once however much it has, until a turn leaves it empty, and hears of a reset
/// meanwhile.
#[test]
fn a_flow_lines_up_once() {
	let (noop, line) = (&kio::Waiter::noop(), &Waiting::default());
	let (near, far) = pair(1000, MAX_DATAGRAM);
	assert!(far.poll_line(line, noop).is_pending());
	near.send(&b"1"[..]).unwrap();
	let Poll::Ready(Ok(Some(half))) = far.poll_line(line, noop) else {
		panic!("nothing to line up with");
	};
	near.send(&b"2"[..]).unwrap();
	assert!(far.poll_line(line, noop).is_pending(), "in line already");
	assert_eq!(half.take(1000, 1), (Some(Bytes::from_static(b"1")), true));
	assert_eq!(half.take(1000, 1), (Some(Bytes::from_static(b"2")), false));
	assert!(far.poll_line(line, noop).is_pending());

	near.send(&b"3"[..]).unwrap();
	assert!(matches!(far.poll_line(line, noop), Poll::Ready(Ok(Some(_)))));
	near.end(End::Finished);
	assert!(far.poll_line(line, noop).is_pending(), "it still has a turn to take");
	assert_eq!(half.take(1000, 1), (Some(Bytes::from_static(b"3")), false));
	assert!(matches!(far.poll_line(line, noop), Poll::Ready(Ok(None))));

	let (near, far) = pair(1000, MAX_DATAGRAM);
	near.send(&b"lost"[..]).unwrap();
	assert!(matches!(far.poll_line(line, noop), Poll::Ready(Ok(Some(_)))));
	near.end(End::Reset(ResetCode::UNAUTHORIZED));
	assert!(matches!(
		far.poll_line(line, noop),
		Poll::Ready(Err(Error::Reset(ResetCode::UNAUTHORIZED)))
	));
}

/// Only while those in line hold too much between them does a turn shed what is over the flow's
/// share, and it always keeps one datagram.
#[test]
fn a_full_line_sheds_what_is_over_the_share() {
	let (noop, line) = (&kio::Waiter::noop(), &Waiting::default());
	let lined = |datagrams: u8| {
		let (near, far) = pair(1000, MAX_DATAGRAM);
		for n in 0..datagrams {
			near.send(vec![n; 100 - size_of::<Bytes>()]).unwrap();
		}
		let Poll::Ready(Ok(Some(half))) = far.poll_line(line, noop) else {
			panic!("nothing to line up with");
		};
		(near, far, half)
	};
	let (busy, quiet) = (lined(8), lined(1));
	assert_eq!(line.bytes(), 900);
	let turn = |half: &Half, limit, flows| {
		let (payload, lined) = half.take(limit, flows);
		(payload.map(|payload| payload[0]), lined)
	};
	// Far over its share, but there is room.
	assert_eq!(turn(&busy.2, 900, 100), (Some(0), true));
	// Only as much as makes room, and only from the one over its share.
	assert_eq!(turn(&quiet.2, 600, 2), (Some(0), false));
	assert_eq!(turn(&busy.2, 600, 2), (Some(2), true));
	assert_eq!(line.bytes(), 500);
	assert_eq!(turn(&busy.2, 0, 2), (Some(7), false));
	assert_eq!(turn(&busy.2, 0, 2), (None, false));
	assert_eq!(line.bytes(), 0);
}

/// What the flows in line hold is counted however each comes to leave it.
#[test]
fn the_line_counts_what_waits() {
	let (noop, line) = (&kio::Waiter::noop(), &Waiting::default());
	let (near, far) = pair(300, MAX_DATAGRAM);
	near.send(vec![0; 100]).unwrap();
	let Poll::Ready(Ok(Some(half))) = far.poll_line(line, noop) else {
		panic!("nothing to line up with");
	};
	let one = line.bytes();
	near.send(vec![0; 100]).unwrap();
	assert_eq!(line.bytes(), 2 * one);
	near.send(vec![0; 100]).unwrap();
	assert_eq!(line.bytes(), 2 * one, "it lost its oldest");
	half.leave();
	assert_eq!(line.bytes(), 0);
	near.send(vec![0; 100]).unwrap();
	assert_eq!(line.bytes(), 0, "no longer in line");

	assert!(matches!(far.poll_line(line, noop), Poll::Ready(Ok(Some(_)))));
	assert_eq!(line.bytes(), 2 * one);
	near.end(End::Reset(ResetCode::CANCELLED));
	assert_eq!(line.bytes(), 0);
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
