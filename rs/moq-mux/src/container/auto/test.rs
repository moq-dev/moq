//! Exports of sources that hand over whole GOPs at once, on a mocked clock.
#![expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]

use std::time::Duration;

use bytes::BytesMut;

use super::MAX_DECLARED;
use crate::catalog::{CatalogFormat, Consumer};
use crate::container::test_util::{Live, Moving, SPS, marks, origin, video_frame};
use crate::container::{Delay, Frame, flv, fmp4, mkv, ts};

/// Frames a second.
const RATE: u64 = 10;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Format {
	Ts,
	Flv,
	Mkv,
}

const FORMATS: [Format; 3] = [Format::Ts, Format::Flv, Format::Mkv];

/// Export `source` to its end, `delay` behind it or sized from its catalog.
async fn export(format: Format, source: crate::Source, delay: Option<Duration>) -> crate::Result<Vec<u8>> {
	let catalog: Consumer = source.catalog(CatalogFormat::Hang).await?;
	let fixed = |delay| Delay::default().with_min(delay).with_max(delay);
	let mut out = Vec::new();
	match format {
		Format::Ts => {
			let mut export = ts::Export::new(source, catalog, delay.unwrap_or_default());
			if delay.is_none() {
				export = export.with_auto_delay();
			}
			while let Some(frame) = export.next().await? {
				out.extend_from_slice(&frame.payload);
			}
		}
		Format::Flv => {
			let export = flv::Export::new(source, catalog);
			let mut export = match delay {
				Some(delay) => export.with_delay(fixed(delay)),
				None => export.with_auto_delay(),
			};
			while let Some(chunk) = export.next().await? {
				out.extend_from_slice(&chunk);
			}
		}
		Format::Mkv => {
			let export = mkv::Export::new(source, catalog);
			let mut export = match delay {
				Some(delay) => export.with_delay(fixed(delay)),
				None => export.with_auto_delay(),
			};
			while let Some(chunk) = export.next().await? {
				out.extend_from_slice(&chunk);
			}
		}
	}
	Ok(out)
}

/// The mark [`gop`] gives frame `index`.
fn mark(index: u64) -> u8 {
	(index % 200) as u8 + 1
}

/// GOP `number` of `seconds`, its slices carrying a [`mark`] each.
fn gop(number: u64, seconds: u64) -> Vec<Frame> {
	let frames = seconds * RATE;
	(number * frames..(number + 1) * frames)
		.map(|index| {
			let keyframe = index.is_multiple_of(frames);
			let mark = mark(index);
			let nal = [if keyframe { 0x65 } else { 0x41 }, 0x88, mark, mark, mark, mark, 0x80];
			let mut payload = BytesMut::new();
			payload.extend_from_slice(&(nal.len() as u32).to_be_bytes());
			payload.extend_from_slice(&nal);
			let time = |frame: u64| moq_net::Timestamp::from_micros(frame * 1_000_000 / RATE).unwrap();
			Frame::new(time(index), payload.freeze())
				.with_keyframe(keyframe)
				.with_duration(Some(time(1)))
		})
		.collect()
}

/// Import `count` GOPs of `seconds` as fMP4, each one fragment handed over as its last frame ends,
/// and export them as they come. Returns the slices written, and how long the export ran.
async fn fragments(
	format: Format,
	seconds: u64,
	count: u64,
	delay: Option<Duration>,
) -> (crate::Result<Vec<u8>>, Duration) {
	let origin = origin();
	let route = origin.route("live", Default::default()).unwrap();
	let mut broadcast = route.broadcast().clone();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut import = fmp4::Import::new(broadcast, catalog.reserve());
	route.announce().unwrap();
	let source = crate::source::resolved(&origin, "live").await;

	let mut config = Moving::config("live", None, SPS);
	config.framerate = Some(RATE as f64);
	let muxer = fmp4::Muxer::video(&config).unwrap();
	let feed = tokio::spawn(async move {
		import.decode(&muxer.init().unwrap().unwrap()).unwrap();
		for number in 0..count {
			kio::clock::sleep(Duration::from_secs(seconds)).await;
			let fragment = muxer.fragment(number as u32, &gop(number, seconds), None).unwrap();
			import.decode(&fragment).unwrap();
		}
		let finished = import.finish().unwrap();
		catalog.finish().unwrap();
		// Served until the export is through with it.
		std::future::pending::<()>().await;
		drop(finished);
	});
	let began = kio::clock::now();
	let out = kio::clock::timeout(Duration::from_secs(300), export(format, source, delay))
		.await
		.expect("the export ends with its source");
	let took = began.elapsed();
	feed.abort();
	(out.map(|out| marks(&out)), took)
}

#[tokio::test(start_paused = true)]
async fn an_auto_delay_carries_every_frame_of_a_gop_per_fragment() {
	for format in FORMATS {
		for seconds in [2, 4] {
			let (out, _) = fragments(format, seconds, 6, None).await;
			let expected: Vec<_> = (0..6 * seconds * RATE).map(mark).collect();
			assert_eq!(out.unwrap(), expected, "{format:?}, {seconds} s fragments");
		}
	}
}

/// Rather than run on with no video, and long before the source ends.
#[tokio::test(start_paused = true)]
async fn a_delay_shorter_than_every_fragment_fails() {
	for format in FORMATS {
		for seconds in [2, 4] {
			let delay = Duration::from_millis(500);
			let (out, took) = fragments(format, seconds, 60, Some(delay)).await;
			match out {
				Err(crate::Error::EmptyTrack { delay: reported, .. }) => assert_eq!(reported, delay),
				other => panic!("{format:?}, {seconds} s fragments: {other:?}"),
			}
			assert!(took <= Duration::from_secs(6 * seconds), "{format:?}: took {took:?}");
		}
	}
}

/// Too few fragments to call it while live, so it is settled by the end.
#[tokio::test(start_paused = true)]
async fn a_source_that_ends_with_nothing_written_fails() {
	for format in FORMATS {
		let (out, _) = fragments(format, 2, 1, Some(Duration::from_millis(500))).await;
		assert!(
			matches!(out, Err(crate::Error::EmptyTrack { .. })),
			"{format:?}: {out:?}"
		);
	}
}

/// A joiner is handed a group it may be too late for, which costs nothing once the next is on time.
#[tokio::test(start_paused = true)]
async fn one_late_group_is_not_a_failure() {
	for format in FORMATS {
		let mut live = Live::avc3();
		let source = live.source().await;
		let export = tokio::spawn(export(format, source, Some(Duration::from_millis(500))));
		// The first group in one burst, the rest as they are captured.
		for index in 0..60 {
			if index >= 20 {
				kio::clock::sleep(Duration::from_millis(100)).await;
			}
			live.track.write(video_frame(index * 100_000, index % 20 == 0)).unwrap();
		}
		let _track = live.track.finish().unwrap();
		live.catalog.finish().unwrap();
		let out = kio::clock::timeout(Duration::from_secs(60), export)
			.await
			.unwrap()
			.unwrap();
		assert!(!out.unwrap().is_empty(), "{format:?}");
	}
}

/// A source that ends before it wrote anything has nothing to lose.
#[tokio::test(start_paused = true)]
async fn an_empty_source_is_not_a_failure() {
	for format in FORMATS {
		let mut live = Live::avc3();
		let source = live.source().await;
		let _track = live.track.finish().unwrap();
		live.catalog.finish().unwrap();
		let out = kio::clock::timeout(Duration::from_secs(60), export(format, source, None)).await;
		assert!(out.unwrap().is_ok(), "{format:?}");
	}
}

/// What a publisher declares counts, up to a bound.
#[test]
fn the_delay_is_the_largest_declared_past_the_margin() {
	let ms = Duration::from_millis;
	let size = |declared: &[(Option<Duration>, Option<Duration>)]| super::delay(ms(500), declared.iter().copied());
	assert_eq!(size(&[]), ms(500));
	assert_eq!(size(&[(None, None)]), ms(500));
	assert_eq!(
		size(&[(None, Some(ms(2000))), (Some(ms(300)), Some(ms(1900)))]),
		ms(2700)
	);
	assert_eq!(size(&[(Some(Duration::MAX), Some(ms(1)))]), ms(500) + MAX_DECLARED);
}

/// A disabled rendition owes the output nothing, however it ended.
#[test]
fn a_disabled_rendition_stays_so_until_listed_enabled() {
	let mut catalog = crate::catalog::hang::Catalog::<()>::default();
	let mut config = Moving::config("live", None, SPS);
	config.enabled = false;
	catalog.video.renditions.insert("live".to_string(), config);

	let live = "live".to_string();
	let mut disabled = super::Disabled::<String>::default();
	disabled.update(&catalog, |_| true, str::to_owned);
	assert!(disabled.contains(&live));
	let config = catalog.video.renditions.remove("live").unwrap();
	disabled.update(&catalog, |_| true, str::to_owned);
	assert!(disabled.contains(&live), "retired as its track ended");
	disabled.update(&catalog, |_| false, str::to_owned);
	assert!(!disabled.contains(&live), "forgotten with its track");
	catalog.video.renditions.insert("live".to_string(), config);
	catalog.video.renditions.get_mut("live").unwrap().enabled = true;
	disabled.update(&catalog, |_| true, str::to_owned);
	assert!(!disabled.contains(&live));
}
