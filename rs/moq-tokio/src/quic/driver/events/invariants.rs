use super::*;
use test_env::schedule::{Scenario, Signal};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Step {
	Send(u8),
	Finish,
	Cancel,
	Drain,
}

impl Scenario for Step {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Step::*;
		let (tx, mut rx) = channel(1);
		let (stale, old) = Signal::new();
		let (signal, current) = Signal::new();
		let mut cx = Context::from_waker(&current);
		assert!(rx.poll_recv(&mut Context::from_waker(&old)).is_pending());
		assert!(rx.poll_recv(&mut cx).is_pending());
		let mut tx = Some(tx);
		let mut rx = Some(rx);
		let mut pending = VecDeque::new();
		let mut first = None;
		for step in trace {
			match *step {
				Send(id) => {
					let err = tx
						.as_ref()
						.unwrap()
						.send(ConnectionEvent::Close {
							error_code: id.into(),
							reason: id.to_string(),
						})
						.is_err();
					assert_eq!(err, rx.is_none());
					if !err {
						first.get_or_insert(VarInt::from(id));
						pending.push_back(VarInt::from(id));
					}
				}
				Finish => drop(tx.take()),
				Cancel => drop(rx.take()),
				Drain => {
					assert!(signal.take());
					loop {
						match rx.as_mut().unwrap().poll_recv(&mut cx) {
							Poll::Ready(Some(ConnectionEvent::Close { error_code, .. })) => {
								assert_eq!(pending.pop_front(), Some(error_code))
							}
							Poll::Ready(None) => {
								assert!(tx.is_none());
								drop(rx.take());
								break;
							}
							Poll::Pending => {
								assert!(tx.is_some());
								break;
							}
							_ => unreachable!(),
						}
					}
					assert!(pending.is_empty());
				}
			}
			assert!(!stale.take());
			if let Some(rx) = &rx {
				assert_eq!(rx.close().map(|(code, _)| code), first);
			}
		}
		if tx.is_some() {
			enabled.push(Finish);
			for send in [Send(1), Send(2)] {
				if !trace.contains(&send) {
					enabled.push(send);
				}
			}
		}
		if rx.is_some() {
			// Never let cancellation rescue a stranded receiver after sender exit.
			if tx.is_some() {
				enabled.push(Cancel);
			}
			if signal.take() {
				enabled.push(Drain);
			}
		}
		rx.is_none() && tx.is_none()
	}
}

#[test]
fn first_close_is_sticky_and_sender_exit_drains_fifo() {
	use Step::*;
	Step::check(
		&[Send(2), Send(1), Finish, Drain],
		&[&[Send(1), Drain, Finish, Drain], &[Cancel, Send(2), Finish]],
	);
}
