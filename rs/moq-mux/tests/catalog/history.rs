use crate::support::history::*;
use moq_mux::catalog::{CatalogFormat, Config, Producer, *};

/// A broadcast whose catalog adds the audio rendition named after each of `at`, in milliseconds.
fn published(at: &[u64]) -> (moq_net::broadcast::Producer, Producer) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut producer = Producer::<()>::new(&mut broadcast, Config::default()).unwrap();
	for at in at {
		update(&mut producer, *at);
	}
	(broadcast, producer)
}

/// It starts at the update in force at the span's start and ends with the one in force at its
/// end, or the newest published, whether or not the catalog may still change.
#[tokio::test(start_paused = true)]
async fn a_span_reads_each_update_in_force() {
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let (broadcast, producer) = published(&[1_000, 2_000, 3_000, 4_000]);
		for finished in [false, true] {
			if finished {
				producer.clone().finish().unwrap();
			}
			let all = read(&broadcast, format, None..None).await;
			assert!(all.ends_with(&[1_000, 2_000, 3_000, 4_000]), "{format:?}: {all:?}");
			assert_eq!(read(&broadcast, format, Some(2_500)..Some(3_500)).await, [2_000, 3_000]);
			assert_eq!(read(&broadcast, format, Some(3_000)..Some(3_000)).await, [3_000]);
			assert_eq!(read(&broadcast, format, Some(2_500)..None).await, [2_000, 3_000, 4_000]);
			assert_eq!(read(&broadcast, format, Some(9_000)..None).await, [4_000]);
		}
	}
}

/// An update published while it reads is a later one, which it leaves out.
#[tokio::test(start_paused = true)]
async fn an_update_after_subscribing_is_left_out() {
	let (broadcast, mut producer) = published(&[1_000]);
	let mut history = History::<()>::new(&broadcast.consume(), CatalogFormat::Hang, Some(ms(1_000))..None);
	assert_eq!(history.next().await.unwrap().unwrap().at, ms(1_000));
	assert!(history.next().await.unwrap().is_none());
	update(&mut producer, 2_000);
	assert!(history.next().await.unwrap().is_none());

	// One published before it reached the newest it subscribed to is as late.
	let mut history = History::<()>::new(&broadcast.consume(), CatalogFormat::Hang, Some(ms(1_000))..None);
	assert_eq!(history.next().await.unwrap().unwrap().at, ms(1_000));
	update(&mut producer, 3_000);
	assert_eq!(history.next().await.unwrap().unwrap().at, ms(2_000));
	assert!(history.next().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_missing_catalog_fails() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut history = History::<()>::new(&broadcast.consume(), CatalogFormat::Hang, None..None);
	assert!(history.next().await.is_err());
}
