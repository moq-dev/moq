//! Inferred video cut where a return lands mid group.

use super::*;

/// Every frame decodes no later than it presents, each after the last, and the sorted PTS in ms of
/// those that went out, counted from `first`, the least presented.
fn decoded_in_order(timing: &[(u64, u64)], first: u64) -> Vec<u64> {
	for &(pts, dts) in timing {
		assert!(dts <= pts, "DTS {dts} after PTS {pts}: {timing:?}");
	}
	for pair in timing.windows(2) {
		assert!(pair[0].1 < pair[1].1, "DTS steps back: {timing:?}");
	}
	let least = timing.iter().map(|&(pts, _)| pts).min().unwrap_or_default();
	let mut presented: Vec<u64> = timing.iter().map(|&(pts, _)| (pts - least) / 90 + first).collect();
	presented.sort_unstable();
	presented
}

/// B-frame video that declares no `reorder` decodes on a clock inferred from its timestamps. The
/// same identity leaving right after a group's keyframe and first P-frame settles that clock before
/// the group's B-frames are read, so they can't all decode before they present. The first that
/// can't cuts the rest of the group, and the next group goes out whole.
#[tokio::test(start_paused = true)]
async fn a_return_mid_group_never_decodes_inferred_video_after_it_presents() {
	// Three groups of an I, P, and three B-frames, 40 ms apart, in decode order.
	let pts = [0, 160, 80, 40, 120, 200, 360, 280, 240, 320, 400, 560, 480, 440, 520];
	let presented = decoded_in_order(&return_after(&pts, &[7], Some(SPS_PYRAMID)).await, 0);
	for pts in [0, 40, 80, 120, 160, 200, 360, 400, 440, 480, 520, 560] {
		assert!(presented.contains(&pts), "{pts} goes out: {presented:?}");
	}
}

/// A first group that never reorders leaves the inferred clock with no reordering seen, and the
/// first B-frame given a DTS past its PTS cuts the rest of the group; the next goes out whole.
#[tokio::test(start_paused = true)]
async fn a_return_mid_group_cuts_inferred_video_that_first_reorders_after_it() {
	let pts = [0, 40, 80, 120, 160, 200, 320, 240, 280, 360, 400, 440, 480, 520, 560];
	let presented = decoded_in_order(&return_mid_group(&pts).await, 0);
	assert_eq!(presented, kept(&pts, &[240, 280, 360]));
}

/// The same with no depth in the SPS, so only the timestamps bound the inferred clock's lookahead.
#[tokio::test(start_paused = true)]
async fn a_return_mid_group_cuts_inferred_video_with_no_depth() {
	let pts = [0, 40, 80, 120, 160, 200, 320, 240, 280, 360, 400, 440, 480, 520, 560];
	let presented = decoded_in_order(&return_after(&pts, &[7], None).await, 0);
	for pts in [0, 40, 80, 120, 160, 200, 320, 400, 440, 480, 520, 560] {
		assert!(presented.contains(&pts), "{pts} goes out: {presented:?}");
	}
}

/// Leaving with no depth in the SPS after the clock gave out a P-frame but held the B-frames
/// before it settles them on the way out, past the P-frame's DTS: those are checked as a return's
/// would be, so they cut the group there, and the next group recovers.
#[tokio::test(start_paused = true)]
async fn a_departure_flush_cuts_what_would_decode_after_it_presents() {
	let pts = [0, 40, 80, 120, 160, 200, 320, 240, 280, 360, 400, 440, 480, 520, 560];
	let presented = decoded_in_order(&return_after(&pts, &[9], None).await, 0);
	assert_eq!(presented, kept(&pts, &[240, 280, 360]));
}

/// The same with the publisher aborting the open group as it leaves: the cut that reports flushes
/// the clock before the source is lost, so it is checked too.
#[tokio::test(start_paused = true)]
async fn an_aborted_group_flush_cuts_what_would_decode_after_it_presents() {
	let pts = [0, 40, 80, 120, 160, 200, 320, 240, 280, 360, 400, 440, 480, 520, 560];
	let presented = decoded_in_order(&return_with(&pts, &[9], None, true).await, 0);
	for pts in [0, 40, 80, 120, 160, 200, 320, 400, 440, 480, 520, 560] {
		assert!(presented.contains(&pts), "{pts} goes out: {presented:?}");
	}
}

/// A PID filter that stops matching a video track mid-group unselects it, flushing its inferred
/// clock, and one that matches again reads on in the group: the flush is checked as a
/// departure's is, so the B-frames it settles past the P-frame cut the group, and the next one
/// recovers.
#[tokio::test(start_paused = true)]
async fn an_unselected_track_reselected_mid_group_never_decodes_after_it_presents() {
	let origin = crate::source::produce_origin();
	let (route, mut catalog) = publish_live::<tscat::Ext>(&origin, Default::default());
	let mut track = h264_rendition(&mut route.broadcast().clone(), &mut catalog, "v.avc1");
	let select = |catalog: &mut crate::catalog::Producer<tscat::Ext>, pid: u16| {
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot
			.ext
			.mpegts
			.tracks
			.insert("v.avc1".into(), tscat::Track::new(pid));
	};
	select(&mut catalog, 0x100);
	let source = crate::source::resolved(&origin, "live").await;
	let stream = source.catalog::<tscat::Ext>(Default::default()).await.unwrap();
	let mut export = Export::new(source, stream)
		.with_delay(crate::container::export::Delay::Fixed(Duration::from_millis(500)))
		.unwrap()
		.with_tracks([super::super::TrackFilter::Pid(0x100)]);
	let pts = [0, 40, 80, 120, 160, 200, 320, 240, 280, 360, 400, 440, 480, 520, 560];
	let mut out = Vec::new();
	for (index, &at) in pts.iter().enumerate() {
		if index == 9 {
			for pid in [0x101, 0x100] {
				select(&mut catalog, pid);
				kio::clock::sleep(Duration::from_millis(10)).await;
				out.extend(poll_frames(&mut export));
			}
		}
		let keyframe = index.is_multiple_of(5);
		let slice = if keyframe { [0x65u8; 64] } else { [0x41u8; 64] };
		track
			.write(Frame {
				timestamp: Timestamp::from_millis(60_000 + at).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&slice]),
				keyframe,
			})
			.unwrap();
		kio::clock::sleep(Duration::from_millis(40)).await;
		out.extend(poll_frames(&mut export));
	}
	let _finished = track.finish().unwrap();
	catalog.finish().unwrap();
	out.extend(drain_frames(&mut export).await);
	drop(route);

	let bytes: Vec<u8> = out.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let presented = decoded_in_order(&video_pes_timing(&bytes), 0);
	for pts in [0, 40, 80, 120, 160, 200, 320, 400, 440, 480, 520, 560] {
		assert!(presented.contains(&pts), "{pts} goes out: {presented:?}");
	}
}

/// A reorder that shows only after the return, with every frame read above the last DTS given out:
/// with no depth in the SPS, the clock gives PTS 320 its own slot before PTS 280 is read, which
/// leaves PTS 280 none at or below it, so 280 cuts the rest of the group. An SPS that declares the
/// depth leaves it one, so every frame goes out.
#[tokio::test(start_paused = true)]
async fn a_return_mid_group_cuts_a_reorder_that_shows_later() {
	let pts = [0, 40, 80, 120, 160, 200, 240, 320, 280, 440, 480, 520, 560, 600, 640];
	for (sps, dropped) in [(None, &[280, 440][..]), (Some(SPS_IPB), &[])] {
		let presented = decoded_in_order(&return_after(&pts, &[7], sps).await, 0);
		assert_eq!(presented, kept(&pts, dropped));
	}
}

/// A second return before the next keyframe keeps the cut: the group's tail read after it never
/// goes out, and the next group does.
#[tokio::test(start_paused = true)]
async fn a_cut_holds_across_a_second_return() {
	let pts = [0, 40, 80, 120, 160, 200, 320, 240, 280, 360, 400, 440, 480, 520, 560];
	let presented = decoded_in_order(&return_after(&pts, &[7, 9], Some(SPS_IPB)).await, 0);
	assert_eq!(presented, kept(&pts, &[240, 280, 360]));
}

/// A cut of the interrupted group recovers at the next keyframe, so an open GOP after it drops the
/// leading pictures that reference the frames the cut dropped.
#[tokio::test(start_paused = true)]
async fn a_cut_inferred_group_trims_the_next_open_gops_leading_pictures() {
	let pts = [0, 40, 80, 120, 160, 200, 320, 240, 280, 360, 480, 400, 440, 560, 520];
	let presented = decoded_in_order(&return_mid_group(&pts).await, 0);
	assert_eq!(presented, kept(&pts, &[240, 280, 360, 400, 440]));
}

/// The same with a field-coded keyframe: its second field presents after it but the leading
/// pictures after that still reference what the cut dropped, so they go too, and the field stays.
#[tokio::test(start_paused = true)]
async fn a_cut_inferred_group_trims_leading_pictures_past_a_second_field() {
	let pts = [0, 40, 80, 120, 160, 200, 320, 240, 280, 360, 480, 500, 400, 420, 560];
	let presented = decoded_in_order(&return_mid_group(&pts).await, 0);
	assert_eq!(presented, kept(&pts, &[240, 280, 360, 400, 420]));
}

/// An export joining at an open GOP trims its leading pictures. A return after the GOP's first two
/// frames trims the rest of them rather than cutting the group, so its playable frames go out.
#[tokio::test(start_paused = true)]
async fn a_return_into_a_joined_open_gop_trims_only_its_leading_pictures() {
	let pts = [
		480, 400, 440, 560, 520, 600, 640, 680, 720, 760, 800, 840, 880, 920, 960,
	];
	let presented = decoded_in_order(&return_after(&pts, &[2], Some(SPS_IPB)).await, 480);
	assert_eq!(presented, kept(&pts, &[400, 440]));
}

/// Video that never reorders can't present a later frame below a DTS its clock settled early, so
/// a return mid-group reads on within the group rather than skipping the rest of it.
#[tokio::test(start_paused = true)]
async fn a_return_mid_group_keeps_inferred_video_that_never_reorders() {
	let pts: Vec<u64> = (0..15).map(|index| index * 40).collect();
	let presented = decoded_in_order(&return_mid_group(&pts).await, 0);
	assert_eq!(presented, pts, "every frame goes out once");
}

/// Publish three groups of five H.264 frames at `pts` ms in decode order, under an SPS that
/// declares a depth of one at 25 fps and no catalog `reorder`, the same identity leaving and returning after the second group's first two
/// frames, and return each video PES's (PTS, DTS) the follower exported.
async fn return_mid_group(pts: &[u64]) -> Vec<(u64, u64)> {
	return_after(pts, &[7], Some(SPS_IPB)).await
}

/// [`return_mid_group`], the route going after each of the first `leaves` frames, under `sps`, or one that
/// declares no reordering.
async fn return_after(pts: &[u64], leaves: &[usize], sps: Option<&'static [u8]>) -> Vec<(u64, u64)> {
	return_with(pts, leaves, sps, false).await
}

/// [`return_after`], the publisher first aborting the open group on the way out when `abort`.
async fn return_with(pts: &[u64], leaves: &[usize], sps: Option<&'static [u8]>, abort: bool) -> Vec<(u64, u64)> {
	let origin = crate::source::produce_origin();
	let route = moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let rendition = |route: &moq_net::origin::Route, catalog: &mut crate::catalog::Producer<()>| {
		let track = h264_rendition(&mut route.broadcast().clone(), catalog, "v.avc1");
		// No `reorder` depth: the export infers the decode clock.
		if let Some(sps) = sps {
			let mut catalog = catalog.modify(None).unwrap();
			let config = catalog.video.renditions.get_mut("v.avc1").unwrap();
			config.description =
				Some(crate::codec::h264::build_avcc(&[Bytes::from_static(sps)], &[Bytes::from_static(PPS)]).unwrap());
		}
		track
	};
	let write = |track: &mut Producer<HangWire>, index: usize| {
		let keyframe = index.is_multiple_of(5);
		let slice = if keyframe { [0x65u8; 64] } else { [0x41u8; 64] };
		track
			.write(Frame {
				timestamp: Timestamp::from_millis(60_000 + pts[index]).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&slice]),
				keyframe,
			})
			.unwrap();
	};
	let (mut route_held, mut catalog) = publish_live::<()>(&origin, route.clone());
	let mut track = rendition(&route_held, &mut catalog);
	let source = crate::source::resolved(&origin, "live").await;
	let export = open_export(source, Duration::from_millis(500)).await.unwrap();
	let mut follower = super::super::Follower::new(export)
		.unwrap()
		.with_follow(Duration::from_secs(10));
	let drain = tokio::spawn(async move {
		let (frames, end) = drain_follower(&mut follower).await;
		assert!(matches!(end, Some(Ok(()))), "the return's finish ends it: {end:?}");
		frames
	});
	for (index, &at) in pts.iter().enumerate() {
		if leaves.contains(&index) {
			if abort {
				// A frame given up partway gives up its group, which the export reads as a cut.
				let frame = Frame {
					timestamp: Timestamp::from_millis(60_000 + at).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::new(),
					keyframe: false,
				};
				track.open(frame, 64).unwrap().abort();
				kio::clock::sleep(Duration::from_millis(10)).await;
			}
			drop(track);
			drop(catalog);
			drop(route_held);
			kio::clock::sleep(Duration::from_millis(100)).await;
			(route_held, catalog) = publish_live::<()>(&origin, route.clone());
			track = rendition(&route_held, &mut catalog);
			// Republished from the group's start, as a publisher's cache serves it again.
			for again in index / 5 * 5..index {
				write(&mut track, again);
			}
		}
		write(&mut track, index);
		kio::clock::sleep(Duration::from_millis(40)).await;
	}
	let _finished = track.finish().unwrap();
	catalog.finish().unwrap();
	let frames = drain.await.unwrap();
	drop(route_held);

	let bytes: Vec<u8> = frames.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	video_pes_timing(&bytes)
}
