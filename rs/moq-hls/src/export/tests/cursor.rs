use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::{Poll, Wake, Waker},
};

use super::*;

/// How [`evicted_window`] publishes and reads the window.
#[derive(Clone, Copy, Debug)]
struct Setup {
	/// Read through an origin, as the server reads it, rather than straight from the publisher.
	routed: bool,
	/// Keep the track open, its publisher dropping the lost groups for good, rather than
	/// finishing it before they are evicted.
	open: bool,
}

impl Setup {
	const ALL: [Self; 4] = [
		Self {
			routed: false,
			open: false,
		},
		Self {
			routed: true,
			open: false,
		},
		Self {
			routed: false,
			open: true,
		},
		Self {
			routed: true,
			open: true,
		},
	];
}

/// A full window whose rows all lost their media but the last, and that last row's number.
/// Keep the publisher and route alive while the window is read.
async fn evicted_window(setup: Setup) -> (Groups, Gops, Option<moq_net::origin::Route>, u64) {
	let mut test = Groups::with(&["video0"], &[]);
	test.renditions = renditions::Producer::spawned(INTERVAL * segments::MAX_SEGMENTS as u32);
	let route = match setup.routed {
		true => {
			let origin = produce_origin();
			let route = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
			test.broadcast = route.broadcast().clone();
			route.announce().unwrap();
			test.renditions
				.sync(&crate::resolved(&origin, "live").await, &test.catalog);
			Some(route)
		}
		false => {
			test.sync();
			None
		}
	};
	let mut video = test.publish("video0");
	let fresh = segments::MAX_SEGMENTS as u64 - 1;
	// Let the live watcher keep up with a window longer than its 30-second feed.
	let mut lost = Vec::new();
	for i in 0..fresh {
		lost.push(video.open(i * INTERVAL.as_millis() as u64).finish().unwrap());
		if i % 10 == 9 {
			test.listed("video0", i - 1).await;
		}
	}
	video.gop(fresh);
	match setup.open {
		true => {
			// A later group lists the last row while the track stays open.
			video.gop(fresh + 1);
			test.listed("video0", fresh).await;
			let requests = video.track.requests();
			for group in lost {
				video.track.evict(group.start);
				requests.drop_groups(group.start..group.start + 1).unwrap();
			}
		}
		false => {
			video.finish();
			let snapshot = test.finished("video0").await;
			assert_eq!(snapshot.segments.len(), segments::MAX_SEGMENTS);
			for group in lost {
				video.track.evict(group.start);
			}
		}
	}
	(test, video, route, fresh)
}

#[tokio::test(start_paused = true)]
async fn a_late_cursor_yields_across_missing_rows() {
	let setup = Setup {
		routed: false,
		open: false,
	};
	let (test, _video, _route, fresh) = evicted_window(setup).await;
	let rendition = test.rendition("video0");
	// Each cursor must reach fresh media within the simulator's ready-poll limit per turn.
	for peek in [false, true] {
		let mut cursor = rendition.segments();
		kio::clock::sim::run(async {
			if peek {
				assert_eq!(cursor.peek().await.unwrap().unwrap().segment, fresh);
			}
			let segment = cursor.next().await.unwrap().unwrap();
			assert_eq!(segment.segment, fresh);
			assert!(segment.media.is_some());
			assert!(cursor.next().await.unwrap().is_none());
		});
	}
}

/// Whether a poll's waiter was woken, forwarding the wake to the task.
struct Woken {
	woken: AtomicBool,
	task: Waker,
}

impl Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &Arc<Self>) {
		self.woken.store(true, Ordering::SeqCst);
		self.task.wake_by_ref();
	}
}

/// Poll `poll` again within the same task poll whenever it wakes itself, as a cooperative yield
/// does, so the simulator's ready-poll limit for one task poll bounds its total work.
async fn unyielding<T>(mut poll: impl FnMut(&kio::Waiter) -> Poll<T>) -> T {
	std::future::poll_fn(|cx| {
		// Bounded, in case a poll keeps waking itself without doing any work.
		for _ in 0..4096 {
			let woken = Arc::new(Woken {
				woken: AtomicBool::new(false),
				task: cx.waker().clone(),
			});
			let waiter = kio::Waiter::new(Waker::from(woken.clone()));
			match poll(&waiter) {
				Poll::Pending if woken.woken.load(Ordering::SeqCst) => continue,
				polled => return polled,
			}
		}
		panic!("the poll kept waking itself");
	})
	.await
}

// Skipping the rows a window lost costs each about the same, wherever it sits, read straight
// or through an origin, on a finished track or a live one: a row that walked the history below
// it made the whole walk quadratic.
#[tokio::test(start_paused = true)]
async fn skipping_missing_rows_costs_work_linear_in_them() {
	for setup in Setup::ALL {
		let (test, _video, _route, fresh) = evicted_window(setup).await;
		let rendition = test.rendition("video0");
		// 255 missing rows within one task poll's 4,096 ready kio polls: about 9 to 13 each,
		// against over 34,000 in all if each walked the skips below it.
		for peek in [false, true] {
			let mut cursor = rendition.segments();
			kio::clock::sim::run(async {
				if peek {
					let info = unyielding(|waiter| cursor.poll_peek(waiter)).await;
					assert_eq!(info.unwrap().unwrap().segment, fresh, "{setup:?}");
				}
				let segment = unyielding(|waiter| cursor.poll_next(waiter)).await;
				let segment = segment.unwrap().unwrap();
				assert_eq!(segment.segment, fresh, "{setup:?}");
				assert!(segment.media.is_some(), "{setup:?}");
			});
		}
	}
}
