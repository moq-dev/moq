use super::*;
use tokio::sync::oneshot;

#[tokio::test(start_paused = true)]
async fn abort_releases_tasks_before_and_after_first_poll() {
	for parked in [false, true] {
		for detached in [false, true] {
			let (started, running) = oneshot::channel();
			let (owned, released) = oneshot::channel::<()>();
			let task = async move {
				let _lease = owned;
				let _ = started.send(());
				std::future::pending::<()>().await;
			};
			let guard: Box<dyn std::any::Any> = if detached {
				Box::new(Detached::spawn(task))
			} else {
				Box::new(AbortOnDrop::new(tokio::spawn(task)))
			};
			if parked {
				running.await.unwrap();
			}
			drop(guard);
			assert!(released.await.is_err());
		}
	}
}
