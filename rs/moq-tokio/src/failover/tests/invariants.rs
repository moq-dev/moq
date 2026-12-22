use super::*;
use std::task::{Context, Poll};
use test_env::schedule::{Scenario, Signal};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Step {
	Complete(usize, bool),
	Drive,
	Cancel,
}

impl Scenario for Step {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Step::*;
		let addresses = [addr("127.0.0.1:1"), addr("127.0.0.1:2")];
		let (mut tx, mut rx): (Vec<_>, Vec<_>) = (0..2)
			.map(|_| {
				let (tx, rx) = oneshot::channel::<bool>();
				(Some(tx), Some(rx))
			})
			.unzip();
		let (signal, waker) = Signal::new();
		let mut cx = Context::from_waker(&waker);
		let mut racing = Some(Box::pin(race(
			Candidates::fixed(addresses),
			Duration::ZERO,
			Attempts::default(),
			|dest| {
				let i = addresses.iter().position(|a| *a == dest).unwrap();
				let result = rx[i].take().unwrap();
				async move {
					if result.await.unwrap() {
						Ok(i)
					} else {
						Err(TestError::Dial("failed"))
					}
				}
			},
		)));
		assert!(racing.as_mut().unwrap().as_mut().poll(&mut cx).is_pending());
		let mut successes = [false; 2];
		for step in trace {
			match *step {
				Complete(i, success) => {
					tx[i].take().unwrap().send(success).unwrap();
					successes[i] = success;
				}
				Drive => {
					assert!(signal.take());
					if let Poll::Ready(result) = racing.as_mut().unwrap().as_mut().poll(&mut cx) {
						match result {
							Ok(i) => assert!(successes[i]),
							Err(TestError::All(failed)) => {
								assert_eq!(successes, [false; 2]);
								assert_eq!(failed.iter().map(|f| f.addr).collect::<Vec<_>>(), addresses);
							}
							_ => unreachable!(),
						}
						drop(racing.take());
					}
				}
				Cancel => drop(racing.take()),
			}
		}
		if racing.is_none() {
			assert!(tx.iter().flatten().all(oneshot::Sender::is_closed));
			return true;
		}
		for (i, pending) in tx.iter().enumerate() {
			if pending.is_some() {
				enabled.extend([Complete(i, true), Complete(i, false)]);
			}
		}
		if tx.iter().all(Option::is_some) {
			enabled.push(Cancel);
		}
		if signal.take() {
			enabled.push(Drive);
		}
		false
	}
}

#[tokio::test(start_paused = true)]
async fn racing_releases_losers_and_reports_failures_in_dial_order() {
	use Step::*;
	Step::check(
		&[Complete(1, true), Drive],
		&[&[Complete(1, false), Drive, Complete(0, false), Drive], &[Cancel]],
	);
}
