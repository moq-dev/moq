use super::*;

/// Each step of a completion, in the order it ran.
#[derive(Debug, PartialEq, Eq)]
enum Step {
	Synchronized,
	Completed { reusable: bool },
}

struct Recorder(Arc<Mutex<Vec<Step>>>);

impl vulkan::Complete for Recorder {
	fn complete(self: Box<Self>, reusable: bool) {
		self.0.lock().unwrap().push(Step::Completed { reusable });
	}
}

/// A slot goes back only after its stream drained, even when the completion
/// signal never queued, and is reusable only when both succeeded.
#[test]
fn every_completion_synchronizes_first() {
	for signal_queued in [true, false] {
		for synchronized in [true, false] {
			let steps = Arc::new(Mutex::new(Vec::new()));
			complete(Box::new(Recorder(steps.clone())), signal_queued, || {
				steps.lock().unwrap().push(Step::Synchronized);
				synchronized
			});
			assert_eq!(
				*steps.lock().unwrap(),
				[
					Step::Synchronized,
					Step::Completed {
						reusable: signal_queued && synchronized
					}
				],
				"signal queued: {signal_queued}, synchronized: {synchronized}"
			);
		}
	}
}
