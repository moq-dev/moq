use crate::codec::h264::Export;
pub(crate) use crate::test_support::annexb_export::*;

#[tokio::test(start_paused = true)]
async fn moved_rendition_joins_the_live_edge_with_a_delay_budget() {
	use crate::container::test_util::{Moving, SPS, marked_frame, marks};
	for finished in [false, true] {
		let mut moving = Moving::new();
		let mut export = Export::new(moving.source().await, moving.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(std::time::Duration::from_secs(10)));
		moving.a.write(marked_frame(0, 0xa1)).unwrap();
		assert_eq!(marks(&next(&mut export).await), [0xa1]);
		if finished {
			moving.a.finish_in_place().unwrap();
			assert!(export.poll_next(&kio::Waiter::noop()).is_pending());
		}
		moving.b.write(marked_frame(30, 0xb1)).unwrap();
		moving.b.write(marked_frame(60, 0xb2)).unwrap();
		moving.point("b", None, SPS);
		assert_eq!(marks(&next(&mut export).await), [0xb2]);
		moving.b.finish_in_place().unwrap();
		moving.catalog.finish().unwrap();
		assert!(export.next().await.unwrap().is_none());
	}
}
