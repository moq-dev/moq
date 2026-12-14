use super::*;
use crate::container::test_util::{Live, video_frame};

/// A well-formed source cannot publish overlapping groups. Inject the malformed batch
/// where the exporter sees it, before any adjustment to its decode time.
#[tokio::test(start_paused = true)]
async fn a_keyframe_before_the_latest_presentation_is_refused() {
	let live = Live::avc3();
	let mut export = Export::new(live.source().await, live.catalog_stream().await);
	export.update_catalog(&live.catalog.snapshot()).unwrap();
	let name = live.track.name();
	let track = export.tracks.get_mut(name).unwrap();
	let mut sequence = 0;
	let mut emit = |frames| {
		emit_fragment(
			name,
			track,
			&mut sequence,
			Batch {
				frames,
				independent: true,
			},
			None,
		)
	};
	emit(vec![video_frame(0, true), video_frame(40_000, false)]).unwrap();
	assert!(matches!(
		emit(vec![video_frame(30_000, true)]),
		Err(crate::Error::Cmaf(Error::TrackRewound { .. }))
	));
}
