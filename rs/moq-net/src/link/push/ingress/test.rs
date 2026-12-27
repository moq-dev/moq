use kixel_net::transport::{
	memory,
	poll::{SendStream as _, Session as _},
};

use super::*;

/// The Publish Stream of a publisher that says `bytes`, and what the peer writes it with.
fn said(bytes: &[u8]) -> (memory::SendStream, Reader<RecvStream, Version>, [memory::Session; 2]) {
	let noop = kio::Waiter::noop();
	let (near, far) = memory::pair(Default::default());
	let Poll::Ready(Ok(mut send)) = near.poll_open_uni(&noop, Default::default()) else {
		panic!("no stream")
	};
	if !bytes.is_empty() {
		assert!(send.poll_write(&noop, bytes).is_ready());
	}
	let Poll::Ready(Ok(recv)) = far.poll_accept_uni(&noop) else {
		panic!("no stream")
	};
	(send, Reader::new(RecvStream::new(recv), Version::Kixel), [near, far])
}

fn counted() -> kio::Shared<Counted> {
	kio::Shared::new(Counted::new(1))
}

/// A track ends once the count is reached, and not before its FIN.
#[test]
fn a_track_ends_at_its_count() {
	let noop = kio::Waiter::noop();
	let counted = counted();
	// PUBLISH_DROP for the group at 5, and PUBLISH_END after 2.
	let (mut send, mut reader, _pair) = said(&[1, 1, 5, 0, 1, 2]);
	let mut publisher = Publisher::Sending;
	drop(Arrival::new(counted.clone(), 5));
	assert!(publisher.poll(&mut reader, &counted, &noop).is_pending());
	assert_eq!(counted.read().total(), 1);
	send.finish().unwrap();
	assert!(publisher.poll(&mut reader, &counted, &noop).is_pending());
	let _open = Arrival::new(counted.clone(), 6);
	assert!(matches!(
		publisher.poll(&mut reader, &counted, &noop),
		Poll::Ready(Ok(Ok(())))
	));
	assert!(
		publisher.poll(&mut reader, &counted, &noop).is_pending(),
		"it ends once"
	);
}

/// Anything but reports, one count, and a FIN breaks the protocol.
#[test]
fn a_malformed_end_is_refused() {
	for bytes in [
		&[][..],
		&[1, 1, 5],
		&[0, 1, 0, 1, 1, 5],
		&[0, 1, 0, 0],
		&[2, 1, 0],
		&[0, 1],
	] {
		let (mut send, mut reader, _pair) = said(bytes);
		send.finish().unwrap();
		let mut publisher = Publisher::Sending;
		let over = publisher.poll(&mut reader, &counted(), &kio::Waiter::noop());
		assert!(matches!(over, Poll::Ready(Err(_))), "{bytes:?}");
	}
}

/// A publisher that resets the stream cut the track, whether or not it gave a count.
#[test]
fn a_reset_cuts_the_track() {
	for bytes in [&[][..], &[0, 1, 0]] {
		let (mut send, mut reader, _pair) = said(bytes);
		let mut publisher = Publisher::Sending;
		assert!((publisher.poll(&mut reader, &counted(), &kio::Waiter::noop())).is_pending());
		send.reset(StreamError::Cancel.to_code());
		let over = publisher.poll(&mut reader, &counted(), &kio::Waiter::noop());
		assert!(matches!(over, Poll::Ready(Ok(Err(_)))), "{bytes:?}");
	}
}
