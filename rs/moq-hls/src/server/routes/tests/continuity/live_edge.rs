//! What LL-HLS lists for the open segment, and the parts of the ones before it, stays listed the
//! same way as a track is replaced, reconfigured, or relabeled.

use super::*;

/// A group with a frame each 200 ms, declared to end at `to`.
fn gop(track: &mut moq_net::track::Producer, from: u64, to: u64) {
	write_group(track, &(from..to).step_by(200).collect::<Vec<_>>(), Some(to));
}

/// The same, still open.
fn open_gop(track: &moq_net::track::Producer, from: u64, to: u64) -> moq_net::group::Producer {
	let mut group = track.append_group(legacy_vp8(from, true)).unwrap();
	for ms in (from + 200..to).step_by(200) {
		group.write_frame(legacy_vp8(ms, false)).unwrap();
	}
	group
}

/// Let the exporter read and cut everything written so far.
async fn settle() {
	kio::clock::sleep(Duration::from_millis(200)).await;
}

impl Edge {
	/// An edge whose catalog declares the 5 fps that [`gop`] writes.
	fn at_5_fps() -> Self {
		let mut edge = Self::new();
		edge.change(|config| config.framerate = Some(5.0));
		edge
	}

	fn change(&mut self, change: impl FnOnce(&mut hang::catalog::VideoConfig)) {
		self.catalog
			.mutate(
				|catalog| change(catalog.video.renditions.get_mut("video0").unwrap()),
				None,
			)
			.unwrap();
	}

	/// Replace the rendition's track by a new one.
	fn replace(&mut self, name: &str) -> moq_net::track::Producer {
		let track = self._broadcast.broadcast().create_track(name, timed()).unwrap();
		self.change(|config| config.track = Some(name.into()));
		track
	}
}

/// How many parts `playlist` lists of segment `segment`.
fn parts(playlist: &str, segment: u64) -> usize {
	let uri = format!(".{segment}.m4s");
	let part = |line: &&str| line.starts_with("#EXT-X-PART:") && line.contains(&uri);
	playlist.lines().filter(part).count()
}

/// The part target `playlist` states.
fn target(playlist: &str) -> Option<&str> {
	playlist
		.lines()
		.find_map(|line| line.strip_prefix("#EXT-X-PART-INF:PART-TARGET="))
}

/// A replacement's segment its predecessor already covered becomes a gap once complete, so its
/// parts are never listed, wherever its first group starts past the segment's line.
#[tokio::test(start_paused = true)]
async fn a_covered_segment_never_lists_its_parts() {
	for start in [2_000, 2_010] {
		let mut edge = Edge::at_5_fps();
		// Covers segment 1, 2 s to 4 s, too.
		gop(&mut edge.track, 0, 4_000);
		edge.wait_playlist(".0.m4s").await;
		let mut next = edge.replace("next");
		gop(&mut next, 0, start);
		settle().await;
		let open = open_gop(&next, start, 3_800);
		settle().await;
		let playlist = edge.playlist().await;
		assert_eq!(parts(&playlist, 1), 0, "open from {start}: {playlist}");
		open.finish_at(4_000).unwrap();
		let _open = open_gop(&next, 4_000, 5_000);
		settle().await;
		let playlist = edge.playlist().await;
		assert_eq!(parts(&playlist, 1), 0, "complete from {start}: {playlist}");
	}
}

/// A segment that starts where the one before it ends is not covered, so its parts are listed
/// while it is open, in whatever units its track counts.
#[tokio::test(start_paused = true)]
async fn an_uncovered_segment_lists_its_parts_at_any_timescale() {
	for scale in [1_000, 1_000_000_000] {
		let scale = moq_net::Timescale::new(scale).unwrap();
		let unit = scale.as_u64() / 1_000;
		let mut edge = Edge::at_5_fps();
		let info = timed().with_timescale(scale);
		let track = edge._broadcast.broadcast().create_track("scaled", info).unwrap();
		edge.change(|config| config.track = Some("scaled".into()));
		let write = |from: u64, to: u64| {
			let frame = |ms: u64| {
				let mut frame = legacy_vp8(ms, ms == from);
				frame.timestamp = moq_net::Timestamp::new(ms * unit, scale).unwrap();
				frame
			};
			let mut group = track.append_group(frame(from)).unwrap();
			for ms in (from + 200..to).step_by(200) {
				group.write_frame(frame(ms)).unwrap();
			}
			group
		};
		// Segment 1 starts at 2.5 s, just where segment 0 ends.
		write(0, 2_500).finish_at(2_500 * unit).unwrap();
		write(2_500, 3_500).finish_at(3_500 * unit).unwrap();
		let _open = write(3_500, 3_900);
		edge.wait_playlist(".0.m4s").await;
		settle().await;
		let playlist = edge.playlist().await;
		assert!(parts(&playlist, 1) > 0, "at {scale:?}: {playlist}");
	}
}

/// A segment that starts a discontinuity says so from its first part, even once the config is back
/// to what the last listed segment was muxed under.
#[tokio::test(start_paused = true)]
async fn an_open_segment_starts_its_discontinuity_after_a_config_changes_back() {
	for widths in [&[640][..], &[640, 320]] {
		let mut edge = Edge::at_5_fps();
		gop(&mut edge.track, 0, 2_000);
		gop(&mut edge.track, 2_000, 4_000);
		edge.wait_playlist(".1.m4s").await;
		for &width in widths {
			edge.change(|config| config.coded_width = Some(width));
			settle().await;
		}
		let breaks = |playlist: &str| playlist.matches("#EXT-X-DISCONTINUITY\n").count();
		let open = open_gop(&edge.track, 4_000, 6_000);
		settle().await;
		let playlist = edge.playlist().await;
		assert!(parts(&playlist, 2) > 0, "{playlist}");
		assert_eq!(breaks(&playlist), 1, "open after {widths:?}: {playlist}");
		open.finish_at(6_000).unwrap();
		// The segment after it continues it.
		let _open = open_gop(&edge.track, 6_000, 7_000);
		settle().await;
		let playlist = edge.playlist().await;
		assert!(parts(&playlist, 2) > 0 && parts(&playlist, 3) > 0, "{playlist}");
		assert_eq!(breaks(&playlist), 1, "complete after {widths:?}: {playlist}");
	}
}

/// The first generation relabels the listed segments, which keep their parts: those already cut
/// without reading their media again, and those of the open segment as they go on being cut.
#[tokio::test(start_paused = true)]
async fn a_relabel_keeps_the_parts() {
	for (evict, inherit) in [(false, true), (true, true), (true, false)] {
		let mut edge = Edge::at_5_fps();
		// Leaves a refill of the evicted group waiting.
		let _requests = edge.track.requests();
		for at in [0, 2_000, 4_000, 6_000] {
			gop(&mut edge.track, at, at + 2_000);
		}
		edge.wait_playlist(".3.m4s").await;
		let mut next = edge.track.clone();
		if inherit {
			next = edge.replace("next");
			gop(&mut next, 6_000, 8_000);
		}
		let mut open = open_gop(&next, 8_000, 9_000);
		settle().await;
		let counts = |playlist: &str| [2, 3, 4].map(|segment| parts(playlist, segment));
		let before = edge.playlist().await;
		assert_eq!(counts(&before), [4, 4, 1], "{before}");
		if evict {
			edge.track.evict(4_000);
		}
		let broadcaster = edge.server.broadcaster("live").await.unwrap();
		broadcaster.set_generation(Some("run-1")).unwrap();
		settle().await;
		let after = edge.playlist().await;
		assert!(after.contains("seg/run-1."), "{after}");
		assert_eq!(counts(&after), [4, 4, 1], "evict {evict}, inherit {inherit}: {after}");
		for ms in (9_000..9_800).step_by(200) {
			open.write_frame(legacy_vp8(ms, false)).unwrap();
		}
		settle().await;
		let after = edge.playlist().await;
		assert_eq!(counts(&after), [4, 4, 2], "evict {evict}, inherit {inherit}: {after}");
	}
}

/// A replaced track that declared no part target and the replacement that does share one: whichever
/// is slower, and though only the replaced one cuts at first, no part exceeds it and it never changes.
#[tokio::test(start_paused = true)]
async fn a_replacement_shares_a_part_target_that_fits_both_tracks() {
	for (old_ms, next_fps, want) in [(100, 5.0, "0.66667"), (200, 30.0, "0.60000")] {
		let mut edge = Edge::new();
		edge.change(|config| config.framerate = None);
		// In its first segment: nothing is cut yet, so there is no target.
		let mut old = edge.track.append_group(legacy_vp8(0, true)).unwrap();
		edge.server.broadcaster("live").await.unwrap();
		settle().await;
		let replaced = edge.rendition().await;
		// As a playlist request that waits does.
		let _demand = replaced.request(true);
		settle().await;
		let mut next = edge._broadcast.broadcast().create_track("next", timed()).unwrap();
		edge.change(|config| {
			config.track = Some("next".into());
			config.framerate = Some(next_fps);
		});
		settle().await;
		assert!(!Arc::ptr_eq(&edge.rendition().await, &replaced));
		for ms in (old_ms..2_000).step_by(old_ms as usize) {
			old.write_frame(legacy_vp8(ms, false)).unwrap();
		}
		old.finish_at(2_000).unwrap();
		// Nobody asked for the replacement yet, so only its predecessor cuts.
		settle().await;
		let first = edge.wait_playlist(".0.m4s").await;

		let step = (1_000.0 / next_fps) as usize;
		for from in [0, 2_000, 4_000] {
			let frames: Vec<_> = (from..from + 2_000).step_by(step).collect();
			write_group(&mut next, &frames, Some(from + 2_000));
		}
		let last = edge.wait_playlist(".1.m4s").await;
		for playlist in [&first, &last] {
			assert_eq!(target(playlist), Some(want), "{playlist}");
			let durations: Vec<f64> = playlist
				.lines()
				.filter_map(|line| line.strip_prefix("#EXT-X-PART:DURATION="))
				.map(|line| line.split(',').next().unwrap().parse().unwrap())
				.collect();
			let want: f64 = want.parse().unwrap();
			assert!(!durations.is_empty(), "{playlist}");
			assert!(durations.iter().all(|duration| *duration <= want), "{playlist}");
		}
	}
}
