use super::*;

/// A flight starting below the requested frame still has to discard that
/// prefix. Its in-flight tail is never handed to the caller of peek.
#[test]
fn peeking_past_a_partial_flight_prefix_does_not_expose_it() {
	let group = Info { start: 0 }.produce();
	let mut reader = group.consume();
	reader.set_ride(Some(Ride::aboard(true, 1)));
	let mut frame = group
		.create_frame(frame::Info {
			size: 2,
			timestamp: Timestamp::from_millis(0).unwrap(),
		})
		.unwrap();
	frame.write(bytes::Bytes::from_static(b"a")).unwrap();
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_peek_frame(&waiter).is_pending());
	assert_eq!(reader.index(), 1);
	assert!(!reader.cursor.partial);
	frame.write(bytes::Bytes::from_static(b"b")).unwrap();
	let mut group = frame.finish().unwrap();
	group.put_at(1, "next");
	assert!(matches!(reader.poll_peek_frame(&waiter), Poll::Ready(Ok(Some(info))) if info.size == 4));
	assert_eq!(reader.index(), 1);
}
