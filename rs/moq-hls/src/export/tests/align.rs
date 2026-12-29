//! A live video playlist opens where its broadcast's audio does.

use super::*;

/// Three-second GOPs opening halfway between the lines of a three-second grid, beside audio in
/// 200 ms groups, as a transport stream starting at 1.5 s publishes them.
struct Skewed {
	test: Groups,
	video: Gops,
	audio: Gops,
	open: Option<moq_net::group::Producer>,
	gop: u64,
}

impl Skewed {
	fn new() -> Self {
		Self::with(3_000)
	}

	/// `gop` milliseconds from one key frame, and one line, to the next.
	fn with(gop: u64) -> Self {
		let test = Groups::joined(&["video0"], &["audio0"], Duration::from_millis(gop));
		let (video, audio) = (test.publish("video0"), test.publish("audio0"));
		Self {
			test,
			video,
			audio,
			open: None,
			gop,
		}
	}

	/// Publish the media presented in `[from, to)`, in milliseconds.
	fn feed(&mut self, from: u64, to: u64, audio_from: u64) {
		let start = self.gop / 2;
		for ms in (from..to).step_by(100) {
			if ms >= start && (ms - start).is_multiple_of(self.gop) {
				if let Some(open) = self.open.take() {
					open.finish_at(ms).unwrap();
				}
				self.open = Some(self.video.open(ms));
			} else if let Some(open) = &mut self.open {
				let frame = vp8_frame(ms * 1_000, false);
				let frame = hang::container::Frame {
					timestamp: frame.timestamp,
					payload: frame.payload,
				};
				frame.write_to(open).unwrap();
			}
			if ms >= audio_from.max(start) && ms.is_multiple_of(200) {
				self.audio.open(ms).finish_at(ms + 200).unwrap();
			}
		}
	}
}

/// Where each segment `rendition` lists starts and the last one ends, in milliseconds.
fn starts(rendition: &Rendition) -> Vec<(u64, u128)> {
	let listed = numbers(&rendition.snapshot());
	(rendition.live().window().segments.iter())
		.filter(|row| listed.contains(&row.segment))
		.map(|row| (row.segment, super::super::nanos(row.media) / 1_000_000))
		.collect()
}

async fn served(rendition: &Rendition) -> String {
	within(rendition.playlist(None)).await.unwrap().unwrap()
}

fn sequence(playlist: &str) -> u64 {
	between(playlist, "#EXT-X-MEDIA-SEQUENCE:", "\n").parse().unwrap()
}

// The video's first segment starts 1.5 s before the first audio, which only the next one has.
#[tokio::test(start_paused = true)]
async fn a_live_playlist_omits_leading_video_without_audio() {
	let mut media = Skewed::new();
	media.feed(0, 6_300, 0);
	let (video, audio) = (media.test.rendition("video0"), media.test.rendition("audio0"));
	media.test.listed("audio0", 1).await;
	media.test.listed("video0", 1).await;
	assert_eq!(starts(&audio), [(1, 3_000)]);
	assert_eq!(starts(&video), [(1, 1_500)]);
	assert!(video.is_advertised(), "the master need not wait");
	{
		// The first playlist waits for the segment the audio covers.
		let mut playlist = std::pin::pin!(video.playlist(None));
		let early = kio::clock::timeout(Duration::from_secs(1), &mut playlist).await;
		assert!(early.is_err(), "served {early:?}");
		media.feed(6_300, 9_300, 0);
		assert_eq!(sequence(&within(playlist).await.unwrap().unwrap()), 2);
	}
	assert_eq!(starts(&video), [(2, 4_500)]);
	// A recorder still gets every segment, and a player may still fetch it.
	assert_eq!(video.segments().next().await.unwrap().unwrap().segment, 1);
	assert!(video.numbered(video.tag(), 1).await.unwrap().is_some());
}

// Joining 15 s in, while the uncovered segment is still in the 16 s window, plays near the live edge.
#[tokio::test(start_paused = true)]
async fn a_late_joiner_stays_at_the_live_edge() {
	let mut media = Skewed::new();
	media.feed(0, 16_600, 0);
	media.test.listed("video0", 4).await;
	let joined = media.test.join();
	joined.listed("video0", 4).await;
	joined.listed("audio0", 4).await;
	for (test, edge) in [(&media.test, "first"), (&joined, "joined")] {
		let video = test.rendition("video0");
		assert_eq!(video.live().window().segments[0].segment, 1, "{edge}");
		let playlist = served(&video).await;
		assert_eq!(sequence(&playlist), 2, "{edge}: {playlist}");
		assert!(!playlist.contains("#EXT-X-START"), "{edge}: {playlist}");
		// The newest complete segment is listed, so three targets back is the same as without audio.
		assert_eq!(starts(&video), [(2, 4_500), (3, 7_500), (4, 10_500)], "{edge}");
	}
}

// Audio starting over a second after the video itself, rather than only its segment.
#[tokio::test(start_paused = true)]
async fn audio_that_starts_late_opens_the_playlist_later() {
	let mut media = Skewed::new();
	media.feed(0, 12_300, 5_000);
	media.test.listed("video0", 3).await;
	media.test.listed("audio0", 2).await;
	let video = media.test.rendition("video0");
	assert_eq!(sequence(&served(&video).await), 3);
	assert_eq!(starts(&media.test.rendition("audio0"))[0], (2, 6_000));
}

// A broadcast of one kind has nothing to line up with.
#[tokio::test(start_paused = true)]
async fn one_kind_alone_lists_everything() {
	for (video, audio) in [(true, false), (false, true)] {
		let mut media = Skewed::new();
		if !video {
			media.test.catalog.video.renditions.clear();
		}
		if !audio {
			media.test.catalog.audio.renditions.clear();
		}
		media.test.sync();
		media.feed(0, 9_300, 0);
		let name = if video { "video0" } else { "audio0" };
		media.test.listed(name, 1).await;
		assert_eq!(sequence(&served(&media.test.rendition(name)).await), 1);
	}
}

// Audio leaving the catalog releases a playlist waiting for it.
#[tokio::test(start_paused = true)]
async fn removed_audio_is_not_waited_for() {
	let mut media = Skewed::new();
	media.feed(0, 6_300, 0);
	media.test.listed("audio0", 1).await;
	media.test.listed("video0", 1).await;
	let video = media.test.rendition("video0");
	let mut playlist = std::pin::pin!(video.playlist(None));
	assert!(
		kio::clock::timeout(Duration::from_secs(1), &mut playlist)
			.await
			.is_err()
	);
	media.test.catalog.audio.renditions.clear();
	media.test.sync();
	assert_eq!(sequence(&within(playlist).await.unwrap().unwrap()), 1);
}

// A served playlist never takes back a segment it dropped, even across a replacement.
#[tokio::test(start_paused = true)]
async fn a_dropped_segment_never_returns() {
	let mut media = Skewed::new();
	media.feed(0, 9_300, 0);
	media.test.listed("audio0", 1).await;
	media.test.listed("video0", 2).await;
	assert_eq!(sequence(&served(&media.test.rendition("video0")).await), 2);
	media.test.catalog.audio.renditions.clear();
	resize(&mut media.test, 1280);
	assert_eq!(sequence(&served(&media.test.rendition("video0")).await), 2);
}

// Both windows slide, so with long GOPs the oldest video segment always starts before the audio:
// leaving it out would halve every playlist for good.
#[tokio::test(start_paused = true)]
async fn long_gops_keep_their_window() {
	let mut media = Skewed::with(10_000);
	let mut fed = 0;
	for edge in 1..8 {
		// The GOP opening segment `edge + 1` passes its line, listing `edge`.
		let to = (edge + 1) * 10_000 + 300;
		media.feed(fed, to, 0);
		fed = to;
		media.test.listed("video0", edge).await;
		if edge == 1 {
			// The first playlist would wait for the segment after this one.
			continue;
		}
		let video = media.test.rendition("video0");
		let playlist = served(&video).await;
		if edge > 3 {
			assert_eq!(numbers(&video.snapshot()), [edge - 1, edge], "{playlist}");
		}
	}
}

// Shorter ones have segments to spare, so a playlist that slid still opens beside the audio.
#[tokio::test(start_paused = true)]
async fn a_sliding_window_still_opens_beside_the_audio() {
	let mut media = Skewed::new();
	media.feed(0, 60_300, 0);
	media.test.listed("video0", 19).await;
	media.test.listed("audio0", 19).await;
	let (video, audio) = (media.test.rendition("video0"), media.test.rendition("audio0"));
	let playlist = served(&video).await;
	assert!(numbers(&video.snapshot()).len() >= 3, "{playlist}");
	assert!(starts(&video)[0].1 >= starts(&audio)[0].1, "{playlist}");
}
