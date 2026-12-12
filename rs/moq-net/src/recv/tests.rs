use super::*;

#[test]
fn receive_frame_cancellation_keeps_a_terminal() {
	let producer = group::Info { start: 0 }.produce();
	let mut consumer = producer.consume();
	let mut receiving = Group::new(producer);
	let frame = receiving
		.create_object(
			crate::frame::Info {
				size: 2,
				timestamp: crate::Timestamp::ZERO,
			}
			.into(),
		)
		.unwrap();
	drop(frame);
	drop(receiving);
	assert!(matches!(
		consumer.poll_read_frame(&kio::Waiter::noop()),
		std::task::Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
	));
}
#[test]
fn receive_frame_cancellation_preserves_an_explicit_abort() {
	let producer = group::Info { start: 0 }.produce();
	let mut consumer = producer.consume();
	let mut receiving = Group::new(producer);
	let frame = receiving
		.create_object(
			crate::frame::Info {
				size: 2,
				timestamp: crate::Timestamp::ZERO,
			}
			.into(),
		)
		.unwrap();
	receiving.abort(Error::Stream(crate::StreamError::App(42))).unwrap();
	drop(frame);
	assert!(matches!(
		consumer.poll_read_frame(&kio::Waiter::noop()),
		std::task::Poll::Ready(Err(Error::Stream(crate::StreamError::App(42))))
	));
}
