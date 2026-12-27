use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioConfig, VideoConfig};

use super::super::{grid, renditions, segments};
use super::config::{DEFAULT_AUDIO_BITRATE, MIN_SEGMENT_GROUPS};
use super::fetch::{Fetch, Size};
use super::follow::Follow;
use super::init::LoadInit;
use super::media::{Capture, FEED_MAX_DELAY, Handle, feed};
use super::read::{First, GroupRead, GroupTrack, Reach, is_cache_miss, is_gone_publisher, is_unservable, net_errors};
use super::snapshot::broken;
use super::watch::{Probe, Step, WatchMedia};
use super::{MAX_SEGMENT_GROUPS, Rendition, index};
use crate::Result;

impl Rendition {
	/// The rows this identity lists itself, oldest first.
	pub(crate) fn rows(&self) -> Vec<segments::Row> {
		self.live.window().segments
	}

	/// The segment open for its parts to be served, if any.
	pub(crate) fn open_segment(&self) -> Option<u64> {
		self.live.open_segment()
	}

	/// The current CMAF init segment, whatever its hash, built on first request and cached.
	pub(crate) async fn latest_init(&self) -> Result<Option<Bytes>> {
		let mut load = LoadInit::default();
		kio::wait(|waiter| self.poll_latest_init(waiter, &mut load)).await
	}

	/// Fetch and transmux the segment numbered `segment` on the track tagged `tag`, whatever the
	/// run.
	pub(crate) async fn numbered(&self, tag: &str, segment: u64) -> Result<Option<Bytes>> {
		let Some(mut fetch) = self.fetch_numbered(tag, segment)? else {
			return Ok(None);
		};
		kio::wait(|waiter| fetch.poll(self, waiter)).await
	}

	/// Fetch and transmux `row`'s groups.
	pub(crate) async fn fetch(&self, row: &segments::Row) -> Result<Option<Bytes>> {
		let mut fetch = Fetch::new(row.clone());
		kio::wait(|waiter| fetch.poll(self, waiter)).await
	}

	/// Start fetching the segment `id` names without awaiting it, as a request still under way
	/// does, or `None` when nothing would be fetched.
	pub(crate) fn start_segment(self: &Arc<Self>, id: &segments::Id) -> Result<Option<segments::Parts>> {
		self.share(id, true, true)
	}

	/// Fetch the listed segment numbered `segment`.
	pub(crate) async fn listed_segment(&self, segment: u64) -> Result<Option<Bytes>> {
		let tag = self
			.live
			.window()
			.segments
			.into_iter()
			.find(|row| row.segment == segment)
			.map_or_else(|| self.tag.clone(), |row| row.tag);
		self.numbered(&tag, segment).await
	}

	/// Fetch the listed segment starting at `time` milliseconds.
	pub(crate) async fn listed_segment_at(&self, time: u64) -> Result<Option<Bytes>> {
		let tag = self
			.live
			.window()
			.segments
			.into_iter()
			.find(|row| super::super::span(row.media).as_millis() as u64 == time)
			.map_or_else(
				|| self.segment_tag(self.media.source().and_then(|source| source.identity).as_ref()),
				|row| row.tag,
			);
		let Some(mut fetch) = self.fetch_at(&tag, segments::At::Pts(time))? else {
			return Ok(None);
		};
		kio::wait(|waiter| fetch.poll(self, waiter)).await
	}
}

use moq_net::frame::Frame;

/// Decode the code `local` would send on a moq-lite stream reset.
fn over_lite(local: &moq_net::Error) -> moq_net::Error {
	moq_net::Error::from(moq_net::StreamError::from_code(
		moq_net::StreamError::from(local).to_code(),
	))
}

/// Decode INTERNAL_ERROR, which is what `ietf::error::to_stream_code` sends for a miss.
fn over_ietf_miss() -> moq_net::Error {
	moq_net::Error::from(moq_net::StreamError::from_code(0))
}

fn produce_origin() -> moq_net::origin::Producer {
	let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	std::mem::forget(driver);
	producer
}

/// A one-second join interval.
fn interval() -> Duration {
	Duration::from_secs(1)
}

#[tokio::test(start_paused = true)]
async fn eviction_after_marker_fetch_acceptance_waits_for_a_successor() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = moq_mux::Source::new(produce_origin().consume(), broadcast.consume());
	let renditions = renditions::Producer::spawned(Duration::from_secs(30));
	let config = AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	let rendition =
		Arc::new(Rendition::audio("audio".into(), &config, &source, interval(), None, renditions.fanout()).unwrap());
	let track = broadcast
		.create_track(
			"audio",
			moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	let finished = track
		.append_group(Frame::new(moq_net::Timestamp::ZERO, Bytes::from_static(&[0])))
		.unwrap()
		.finish()
		.unwrap();
	let mut reader = broadcast
		.consume()
		.meta("audio")
		.unwrap()
		.subscribe(feed(FEED_MAX_DELAY))
		.await
		.unwrap()
		.ordered();
	let mut group = reader.next_group().await.unwrap().unwrap();
	let header = group.next_header().await.unwrap().unwrap();
	let payload = track.consume().fetch_group(0, None).await.unwrap();
	track.evict(finished.start);

	let mut watch = WatchMedia::new(&rendition);
	watch.follow = Some(Follow::new(&rendition));
	watch.groups = Some(index::Reader::Headers(reader, track.consume(), index::Headers::Legacy));
	watch.step = Step::Marker(Probe::Read(payload), Box::new(group), index::Headers::Legacy, header);
	assert!(watch.poll_watch(&kio::Waiter::noop()).is_pending());
	assert!(watch.follow.unwrap().end.is_err());
}

// One request fetches a group per millisecond of the segment, within fixed bounds the catalog's
// interval can't move.
#[tokio::test]
async fn a_segment_request_fetches_a_bounded_number_of_groups() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = moq_mux::Source::new(produce_origin().consume(), broadcast.consume());
	let renditions = renditions::Producer::spawned(Duration::from_secs(30));
	let config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
	let max_groups = |interval| {
		Rendition::video("video".into(), &config, &source, interval, None, renditions.fanout())
			.unwrap()
			.max_groups()
	};
	assert_eq!(
		max_groups(Duration::from_millis(20)),
		MIN_SEGMENT_GROUPS,
		"a 1 s segment"
	);
	assert_eq!(max_groups(Duration::from_secs(4)), 4_000);
	assert_eq!(
		max_groups(Duration::from_secs(3_600)),
		MAX_SEGMENT_GROUPS,
		"an hour declared"
	);
}

#[tokio::test]
async fn a_two_second_grid_lists_one_more_group_than_it_can_fetch() {
	let media = super::super::tests::Groups::with(&["video0"], &[]);
	let rendition = media.rendition("video0");
	assert_eq!(rendition.segment, Duration::from_secs(2));
	let mut follow = Follow::new(&rendition);
	for key in 0..2_005 {
		let at = moq_net::Timestamp::from_micros(key).unwrap();
		assert!(follow.grid.group(key, at, at).is_empty());
	}
	let (_, groups, _) = follow.grid.opened().unwrap();
	assert!(groups.starts().eq(0..2_001));
	assert_eq!(groups.len(), 2_005);
	assert_eq!(groups.last(), Some(2_004));
	// A retired cut before the limit is exact, while even a cut into the unlisted tail
	// retains enough starts to reject the overfull segment.
	assert_eq!(groups.through(1_999).last(), Some(1_999));
	assert!(groups.through(2_003).len() as u64 > rendition.max_groups());
}

// A replacement skips the groups its predecessor read only on the same track: the same name in
// another broadcast numbers its groups afresh.
#[tokio::test]
async fn a_replacement_continues_only_the_same_track() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = moq_mux::Source::new(produce_origin().consume(), broadcast.consume());
	let renditions = renditions::Producer::spawned(Duration::from_secs(30));
	let build = |config: &VideoConfig| {
		Rendition::video("video".into(), config, &source, interval(), None, renditions.fanout()).unwrap()
	};
	let config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
	let previous = build(&config);

	let mut reconfigured = config.clone();
	reconfigured.coded_width = Some(1280);
	assert!(build(&reconfigured).continues(&previous));

	let mut renamed = config.clone();
	renamed.track = Some("other".into());
	assert!(!build(&renamed).continues(&previous));

	let mut elsewhere = config.clone();
	elsewhere.broadcast = Some(moq_net::path::Relative::new("./sibling").unwrap());
	assert!(!build(&elsewhere).continues(&previous));
}

#[tokio::test]
async fn changing_audio_language_preserves_media_identity() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = moq_mux::Source::new(produce_origin().consume(), broadcast.consume());
	let renditions = renditions::Producer::spawned(Duration::from_secs(30));
	let build = |config: &AudioConfig| {
		Rendition::audio("audio".into(), config, &source, interval(), None, renditions.fanout()).unwrap()
	};
	let mut config = AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	let original = build(&config);
	config.lang = Some("es-419".into());
	assert!(original.matches_audio(&config));
	assert_eq!(original.tag, build(&config).tag);
}

#[tokio::test]
async fn pending_reads_preserve_a_later_authorization_refusal() {
	let origin = moq_tokio::origin::spawn();
	let broadcast = origin
		.route("room/live", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let dynamic = origin
		.claim("room/secret", moq_net::origin::RouteOptions::default())
		.unwrap();
	let source = moq_mux::Source::new(origin.consume(), broadcast.broadcast().consume());
	let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.broadcast = Some(moq_net::path::Relative::new("./secret").unwrap());
	let renditions = renditions::Producer::spawned(Duration::from_secs(30));
	let rendition =
		Arc::new(Rendition::video("video".into(), &config, &source, interval(), None, renditions.fanout()).unwrap());
	let request = dynamic.requested().await.unwrap();
	let row = segments::Row {
		index: 0,
		segment: 0,
		tag: rendition.tag.clone(),
		groups: grid::Groups::one(0),
		duration: Duration::from_secs(1),
		pts: moq_net::Timestamp::ZERO,
		media: moq_net::Timestamp::ZERO,
		end: Duration::from_secs(1),
		discontinuity: 0,
		broken: false,
		stop: false,
		complete: true,
		content: None,
		original: None,
	};
	let segment = rendition.fetch(&row);
	tokio::pin!(segment);
	// The cursor waits on a window with no rows, which the refusal neither fills nor ends.
	let mut cursor = rendition.segments();
	let next = cursor.next();
	tokio::pin!(next);
	tokio::select! {
		biased;
		_ = &mut segment => panic!("the reference request has not been answered"),
		_ = &mut next => panic!("the reference request has not been answered"),
		_ = std::future::ready(()) => {}
	}
	request.reject(moq_net::Error::Stream(moq_net::StreamError::Unauthorized));
	for read in [segment.await, next.await.map(|_| None)] {
		assert!(matches!(
			read,
			Err(crate::Error::Mux(moq_mux::Error::Moq(moq_net::Error::Stream(
				moq_net::StreamError::Unauthorized
			))))
		));
	}
}

// End may land while capture's query installs a dynamically served track. The handle must
// stay on that identity rather than repeat a lookup End refuses, or its retained media is lost.
#[test]
fn capture_keeps_the_queried_track_when_end_lands_during_the_query() {
	struct Serve {
		broadcast: moq_net::broadcast::Producer,
		dynamic: std::sync::Mutex<moq_net::broadcast::Requests>,
		track: std::sync::Mutex<Option<moq_net::track::Producer>>,
		// Kept alive here, since a list only holds it weakly.
		waiter: std::sync::OnceLock<kio::Waiter>,
	}
	impl Serve {
		fn poll(&self) -> Poll<moq_net::Result<moq_net::track::Request>> {
			let waiter = self.waiter.get().expect("waiter set");
			self.dynamic.lock().unwrap().poll_requested_track(waiter)
		}
	}
	impl std::task::Wake for Serve {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			// The lookup before the query wakes us too, so poll until the request lands.
			let Poll::Ready(Ok(request)) = self.poll() else {
				return;
			};
			let track = request.accept(moq_net::track::Info::default());
			let group = track
				.append_group(Frame::new(
					moq_net::Timestamp::unscaled(0),
					Bytes::from_static(b"retained"),
				))
				.unwrap();
			group.finish().unwrap();
			self.broadcast.close();
			*self.track.lock().unwrap() = Some(track);
		}
	}

	let broadcast = moq_net::broadcast::Info::new().produce();
	let serve = Arc::new(Serve {
		dynamic: std::sync::Mutex::new(broadcast.requests()),
		broadcast,
		track: Default::default(),
		waiter: Default::default(),
	});
	let waiter = kio::Waiter::new(std::task::Waker::from(serve.clone()));
	assert!(serve.waiter.set(waiter).is_ok());
	assert!(serve.poll().is_pending());

	let consumer = serve.broadcast.consume();
	let mut handle = Handle {
		binding: Arc::new(moq_mux::Binding::new(consumer.clone())),
		capture: Capture::Idle,
	};
	assert!(handle.poll_capture("video", false, &kio::Waiter::noop()).is_ready());
	assert!(serve.track.lock().unwrap().is_some(), "the query was served");
	assert!(consumer.track("video").is_err(), "End refuses new lookups");

	let Capture::Ready { resolving: query, .. } = &handle.capture else {
		panic!("the queried track is kept");
	};
	let mut fetch = query.track().fetch_group(0, None).into_inner();
	let Poll::Ready(group) = kio::Task::poll(&mut fetch, &kio::Waiter::noop()) else {
		panic!("the retained group is cached");
	};
	group.expect("the retained group drains after End");
}

#[test]
fn a_cache_miss_that_crossed_a_session_is_still_a_cache_miss() {
	for local in [
		moq_net::Error::Stream(moq_net::StreamError::NotFound),
		moq_net::Error::Stream(moq_net::StreamError::Old),
		moq_net::Error::Stream(moq_net::StreamError::Evicted),
	] {
		assert!(is_cache_miss(&local), "{local:?} locally");
		let lite = over_lite(&local);
		assert!(is_cache_miss(&lite), "{local:?} over lite ({lite:?})");
		// IETF has no stream-reset value for a miss, so one stays 500.
		assert!(!is_cache_miss(&over_ietf_miss()), "{local:?} over ietf must not 404");
	}
}

#[test]
fn a_real_failure_is_not_a_cache_miss() {
	for err in [
		moq_net::Error::Stream(moq_net::StreamError::Unauthorized),
		moq_net::Error::ProtocolViolation,
		moq_net::Error::Timeout,
		moq_net::Error::from(moq_net::SessionError::Unauthorized),
		moq_net::Error::from(moq_net::StreamError::DeliveryTimeout),
	] {
		assert!(!is_cache_miss(&err), "{err:?} locally");
		assert!(!is_cache_miss(&over_lite(&err)), "{err:?} over lite");
	}
}

#[test]
fn a_cache_miss_is_recognised_through_the_mux_error_layers() {
	let lite = over_lite(&moq_net::Error::Stream(moq_net::StreamError::NotFound));
	assert!(net_errors(&moq_mux::Error::Moq(lite.clone())).any(is_cache_miss));
	assert!(net_errors(&moq_mux::Error::Hang(hang::Error::Moq(lite.clone()))).any(is_cache_miss));
	assert!(net_errors(&moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::Moq(lite))).any(is_cache_miss));

	let denied = moq_net::Error::Stream(moq_net::StreamError::Unauthorized);
	assert!(!net_errors(&moq_mux::Error::Moq(denied.clone())).any(is_cache_miss));
	assert!(!net_errors(&moq_mux::Error::Hang(hang::Error::Moq(denied))).any(is_cache_miss));
	assert!(!net_errors(&moq_mux::Error::UnknownFormat("nope".to_string())).any(is_cache_miss));
}

// A group the row's subscription reports dropped, as a peer's SUBSCRIBE_DROP does, is a
// missing row: the media is unavailable.
#[tokio::test]
async fn a_dropped_gap_is_a_missing_row() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast.create_track("video", None).expect("a new track");
	track.requests().drop_groups(0..1).unwrap();
	let source = GroupTrack {
		broadcast: broadcast.consume(),
		track: track.consume(),
		timed: false,
	};
	let mut span = source.span(0, 0);
	let got =
		std::future::poll_fn(|cx| span.poll_group(&kio::Waiter::new(cx.waker().clone()), 0, &source.broadcast)).await;
	assert!(matches!(got, Ok(Err(_))), "a dropped group is a missing row");
}

// On a live timeline, a segment's span refuses a cached group once it is past the track's
// max age, as a `fetch_group` of it does, rather than serving media no live reader may get:
// whether it declared its end or only its successor past the span bounds it.
#[tokio::test(start_paused = true)]
async fn a_span_refuses_a_group_past_max_age_as_a_fetch_does() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(Duration::from_secs(1));
	let track = broadcast.create_track("video", info).expect("a new track");
	let at = |ms: u64| Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), Bytes::from_static(b"x"));
	track.append_group(at(0)).unwrap().finish_at(1_000).unwrap();
	kio::clock::sleep(Duration::from_secs(5)).await;
	track.append_group(at(5_000)).unwrap().finish_at(6_000).unwrap();
	let source = GroupTrack {
		broadcast: broadcast.consume(),
		track: track.consume(),
		timed: true,
	};
	let mut fetch = source.lookup(0);
	let fetched =
		std::future::poll_fn(|cx| fetch.poll_group(&kio::Waiter::new(cx.waker().clone()), 0, &source.broadcast)).await;
	let mut span = source.span(0, 0);
	let spanned =
		std::future::poll_fn(|cx| span.poll_group(&kio::Waiter::new(cx.waker().clone()), 0, &source.broadcast)).await;
	assert!(
		matches!(fetched, Ok(Err(moq_net::Error::Stream(moq_net::StreamError::Old)))),
		"{:?}",
		fetched.map(|got| got.map(|_| ()))
	);
	assert!(
		matches!(spanned, Ok(Err(moq_net::Error::Stream(moq_net::StreamError::Old)))),
		"{:?}",
		spanned.map(|got| got.map(|_| ()))
	);
	// The fresh group is still served either way.
	let mut fresh = source.span(5_000, 5_000);
	let fresh =
		std::future::poll_fn(|cx| fresh.poll_group(&kio::Waiter::new(cx.waker().clone()), 5_000, &source.broadcast))
			.await;
	assert!(matches!(fresh, Ok(Ok(_))), "{:?}", fresh.map(|got| got.map(|_| ())));

	// A segment's last group without a GROUP_END, as a lite-06 publisher's, ages by its
	// successor past the span's end: served within the max age, refused once past it.
	track.append_group(at(7_000)).unwrap().finish().unwrap();
	track.append_group(at(8_000)).unwrap().finish().unwrap();
	let spanned = async || {
		let mut span = source.span(7_000, 7_000);
		std::future::poll_fn(|cx| span.poll_group(&kio::Waiter::new(cx.waker().clone()), 7_000, &source.broadcast))
			.await
	};
	let got = spanned().await;
	assert!(matches!(got, Ok(Ok(_))), "{:?}", got.map(|got| got.map(|_| ())));
	kio::clock::sleep(Duration::from_secs(2)).await;
	let got = spanned().await;
	assert!(
		matches!(got, Ok(Err(moq_net::Error::Stream(moq_net::StreamError::Old)))),
		"{:?}",
		got.map(|got| got.map(|_| ()))
	);
}

#[test]
fn a_gone_publisher_is_unservable_and_an_ietf_miss_is_not() {
	let origin = produce_origin();
	let producer = origin
		.route("live", moq_net::origin::RouteOptions::hidden())
		.expect("publish allowed");
	let live = producer.broadcast().consume();
	let ietf_miss = over_ietf_miss();
	assert!(
		!is_gone_publisher(&ietf_miss, &live),
		"an IETF stream-reset miss on a live publisher must stay 500"
	);
	let cancelled = moq_net::Error::Stream(moq_net::StreamError::Cancel);
	assert!(
		!is_unservable(&cancelled, &live),
		"a CANCELLED stream on a live publisher stays retryable"
	);
	assert!(!is_unservable(&ietf_miss, &live));

	drop(producer);
	let gone = live;
	assert!(is_gone_publisher(&ietf_miss, &gone));
	assert!(is_unservable(&ietf_miss, &gone));
	assert!(is_gone_publisher(&moq_net::Error::Dropped, &gone));
	assert!(is_gone_publisher(&cancelled, &gone));
	assert!(!is_cache_miss(&moq_net::Error::Dropped));
	assert!(!is_cache_miss(&moq_net::Error::Remote(0)));
}

// A wait on a rendition's refusal wakes when its media track fails mid-wait, so the manifest's
// first-video wait drops a video that can no longer be listed.
#[tokio::test(start_paused = true)]
async fn a_refusal_wait_wakes_on_a_media_failure() {
	let origin = moq_tokio::origin::spawn();
	let broadcast = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
	let source = moq_mux::Source::new(origin.consume(), broadcast.broadcast().consume());
	let config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
	let renditions = renditions::Producer::spawned(Duration::from_secs(30));
	let rendition =
		Arc::new(Rendition::video("video".into(), &config, &source, interval(), None, renditions.fanout()).unwrap());
	// On its own task, so only a registered wake polls it again.
	let refused = tokio::spawn({
		let rendition = rendition.clone();
		async move { kio::wait(|waiter| rendition.poll_refused(waiter)).await }
	});
	kio::clock::sleep(Duration::from_millis(10)).await;
	assert!(!refused.is_finished(), "the media has not failed yet");
	rendition.fail(crate::Error::Moq(moq_net::Error::Transport("connection lost".into())));
	kio::clock::timeout(Duration::from_secs(1), refused)
		.await
		.expect("the failure wakes the wait")
		.unwrap();
}

fn sample(ms: u64, duration_ms: Option<u64>, payload: &'static [u8]) -> moq_mux::container::Frame {
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_millis(ms).unwrap(),
		Bytes::from_static(payload),
	)
	.with_keyframe(ms == 0)
	.with_duration(duration_ms.map(|ms| moq_net::Timestamp::from_millis(ms).unwrap()))
}

fn millis(reach: (Option<moq_net::Timestamp>, Option<moq_net::Timestamp>)) -> (Option<u128>, Option<u128>) {
	(
		reach.0.map(|t| t.as_millis().unwrap()),
		reach.1.map(|t| t.as_millis().unwrap()),
	)
}

// A fragment carrying all its samples in one frame reaches as far as its samples say, however
// far apart the groups before it were.
#[test]
fn a_whole_fragment_in_one_frame_reaches_its_last_sample() {
	let mut reach = Reach::default();
	reach.add([0, 40, 80].map(|ms| sample(ms, Some(40), b"x")).to_vec());
	assert_eq!(
		millis(reach.finish(Some(Duration::from_secs(2)), Duration::from_secs(2))),
		(Some(80), Some(120))
	);

	// Without durations, the spacing between its samples times the last.
	let mut reach = Reach::default();
	reach.add([0, 40, 80].map(|ms| sample(ms, None, b"x")).to_vec());
	assert_eq!(
		millis(reach.finish(Some(Duration::from_secs(2)), Duration::from_secs(2))),
		(Some(80), Some(120))
	);

	// A lone frame borrows the group spacing, capped at the interval; a marker says where it ends.
	let mut reach = Reach::default();
	reach.add(vec![sample(0, None, b"x")]);
	assert_eq!(
		millis(reach.finish(Some(Duration::from_secs(7)), Duration::from_secs(2))),
		(Some(0), Some(2000))
	);
	let mut reach = Reach::default();
	reach.add(vec![sample(0, None, b"x"), sample(500, None, b"")]);
	assert_eq!(
		millis(reach.finish(None, Duration::from_secs(2))),
		(Some(500), Some(500))
	);

	// A long group read as it arrives keeps a bounded tail, yet times its end as if whole,
	// however its samples are reordered or repeated.
	let mut reach = Reach::default();
	for ms in (0..10_000u64).step_by(40) {
		let reordered = if ms % 120 == 40 {
			ms + 40
		} else if ms % 120 == 80 {
			ms - 40
		} else {
			ms
		};
		reach.add(vec![sample(reordered, None, b"x"), sample(reordered, None, b"x")]);
		assert!(reach.stamps.len() <= 2 * Reach::KEEP + 2);
	}
	assert_eq!(reach.newest().map(|t| t.as_millis().unwrap()), Some(9_960));
	assert_eq!(
		millis(reach.finish(None, Duration::from_secs(2))),
		(Some(9_960), Some(10_000))
	);
}

// A jump in the numbering, from segments skipped across a hand-over, drops the inherited rows
// before it, but never the rendition's own.
#[test]
fn a_numbering_jump_cuts_the_inherited_rows() {
	assert_eq!(broken(&[0, 1, 2, 3], 2), 0);
	assert_eq!(broken(&[0, 1, 5, 6], 2), 2, "between inherited and own");
	assert_eq!(broken(&[0, 3, 4, 5], 2), 1, "between two predecessors");
	assert_eq!(broken(&[0, 3, 7], 2), 2, "the last jump counts");
	assert_eq!(broken(&[0, 1, 2, 9], 2), 0, "own rows are never cut");
	assert_eq!(broken(&[0, 1], 2), 0);
	assert_eq!(broken(&[], 0), 0);
}

/// On a metadata-indexed (`Headers`) rendition where `meta` and `payload` carry separate skip
/// tables, a pause proven skipped via `Step::Recover` on the payload track is retained across
/// exit to `Step::Next` so `stop_before_skipped` places the pending off-grid group identically
/// to a complete edge whose `meta` track saw the skip directly.
#[tokio::test(start_paused = true)]
async fn headers_recovery_retains_payload_skip_for_pending_off_grid_group() {
	let opus_frame = |ms: u64| {
		let mut buf = bytes::BytesMut::new();
		hang::container::Frame {
			timestamp: moq_net::Timestamp::from_millis(ms).unwrap(),
			payload: Bytes::from_static(&[0x78, 0x00, 0x00, 0x00]),
		}
		.encode(&mut buf)
		.unwrap();
		Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), buf.freeze())
	};
	let write_audio = |track: &moq_net::track::Producer, frames: &[u64], end: u64| {
		let mut group = track.append_group(opus_frame(frames[0])).unwrap();
		for &ms in &frames[1..] {
			group.write_frame(opus_frame(ms)).unwrap();
		}
		drop(group.finish_at(end).unwrap());
	};

	enum Pause {
		Complete,
		SingleDrop,
		InterleavedDrops,
	}

	let run_edge = |pause: Pause| async move {
		// Separate broadcasts give `meta` and `payload` independent `Drops` tables, matching
		// a `serve_meta()` / origin-front / lite-07 relay layout.
		let meta_broadcast = moq_net::broadcast::Info::new().produce();
		let payload_broadcast = moq_net::broadcast::Info::new().produce();
		let info = moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let meta_track = meta_broadcast.create_track("audio", info.clone()).unwrap();
		let payload_track = payload_broadcast.create_track("audio", info).unwrap();
		let meta_req = meta_track.requests();
		let payload_req = payload_track.requests();

		let source = moq_mux::Source::new(produce_origin().consume(), payload_broadcast.consume());
		let renditions = renditions::Producer::spawned(Duration::from_secs(30));
		let config = AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		let rendition = Arc::new(
			Rendition::audio(
				"audio".into(),
				&config,
				&source,
				Duration::from_secs(2),
				None,
				renditions.fanout(),
			)
			.unwrap(),
		);

		let meta_reader = meta_broadcast
			.consume()
			.meta("audio")
			.unwrap()
			.subscribe(feed(FEED_MAX_DELAY))
			.await
			.unwrap()
			.ordered();

		let mut watch = WatchMedia::new(&rendition);
		watch.follow = Some(Follow::new(&rendition));
		watch.groups = Some(index::Reader::Headers(
			meta_reader,
			payload_track.consume(),
			index::Headers::Legacy,
		));
		watch.source = Some(GroupTrack {
			broadcast: payload_broadcast.consume(),
			track: payload_track.consume().unmetered(),
			timed: true,
		});
		watch.step = Step::Next;

		// Segment 0 (0..2.0 s) and pending off-grid group 2.5 s (GROUP_END = 3.0 s).
		for track in [&meta_track, &payload_track] {
			write_audio(track, &[0, 500, 1_000, 1_500], 2_000);
			write_audio(track, &[2_500, 2_750], 3_000);
		}
		// Pause 3.0..4.5 s: `payload` always proves `3000..4500` skipped while `meta` sees
		// either the skip directly, one unproven drop, or two drops bridged by a meta skip.
		payload_req.skip_groups(3_000..4_500);
		match pause {
			Pause::Complete => meta_req.skip_groups(3_000..4_500),
			Pause::SingleDrop => meta_req.drop_groups(3_000..4_500).unwrap(),
			Pause::InterleavedDrops => {
				meta_req.drop_groups(3_000..3_500).unwrap();
				meta_req.skip_groups(3_500..4_000);
				meta_req.drop_groups(4_000..4_500).unwrap();
			}
		}
		for track in [&meta_track, &payload_track] {
			write_audio(track, &[4_500, 5_000, 5_500], 6_000);
			write_audio(track, &[6_000, 6_500, 7_000, 7_500], 8_000);
		}
		drop(meta_req);
		drop(payload_req);
		drop(meta_track.finish().unwrap());
		drop(payload_track.finish().unwrap());

		kio::wait(|waiter| watch.poll_watch(waiter)).await.unwrap();
		let rows = rendition.rows();
		let mut bytes = Vec::new();
		for row in &rows {
			bytes.push((
				row.segment,
				row.groups.clone(),
				row.stop,
				rendition.fetch(row).await.unwrap(),
			));
		}
		bytes
	};

	let complete = run_edge(Pause::Complete).await;
	let recovered = run_edge(Pause::SingleDrop).await;
	let interleaved = run_edge(Pause::InterleavedDrops).await;

	assert_eq!(complete.len(), 4, "segments 0..=3 listed");
	assert!(complete.iter().all(|(_, _, stop, _)| !stop), "no gaps: {complete:?}");
	assert_eq!(
		recovered, complete,
		"Headers edge recovering skip from payload must match complete edge segment-for-segment and byte-for-byte"
	);
	assert_eq!(
		interleaved, complete,
		"Headers edge with interleaved meta skip bridging two payload recoveries must match complete edge"
	);
}

#[test]
fn ordered_span_yields() {
	kio::clock::sim::run(async {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let info = moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(hang::container::MAX_AGE);
		let track = broadcast.create_track("video", info).unwrap();
		let last = 4097;
		for start in 0..=last {
			let frame = moq_net::frame::Frame::new(
				moq_net::Timestamp::from_millis(start).unwrap(),
				Bytes::from_static(b"x"),
			);
			track.append_group(frame).unwrap().finish_at(start + 1).unwrap();
		}
		let source = GroupTrack {
			broadcast: broadcast.consume(),
			track: track.consume(),
			timed: true,
		};
		// Exercise both a dense row and a sparse row that skips intervening groups.
		for stride in [1, last as usize] {
			let mut span = source.span(0, last);
			let mut size = Size::default();
			kio::clock::sim::yield_now().await;
			let mut yielded = false;
			for sequence in (0..=last).step_by(stride) {
				let group = std::future::poll_fn(|cx| {
					let result = span.poll_group(&kio::Waiter::new(cx.waker().clone()), sequence, &source.broadcast);
					yielded |= result.is_pending();
					result
				})
				.await
				.unwrap()
				.unwrap();
				assert_eq!(group.start, sequence);
				let mut read = GroupRead::read(&source, group);
				std::future::poll_fn(|cx| {
					read.poll_size(&kio::Waiter::new(cx.waker().clone()), &source.broadcast, &mut size)
				})
				.await
				.unwrap()
				.unwrap();
			}
			assert!(yielded);
			assert_eq!(size.bytes, (0..=last).step_by(stride).count());
		}
	});
}

/// An undeclared rendition advertises the peak rate of the whole segments served: a smaller segment,
/// served again, never lowers it, and one a break cut short counts over the whole segment length.
#[tokio::test(start_paused = true)]
async fn an_undeclared_bandwidth_floors_at_the_peak_segment_served() {
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let renditions = renditions::Producer::spawned(Duration::from_secs(30));
	let config = AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	let interval = Duration::from_secs(1);
	let rendition = Rendition::audio("audio".into(), &config, &source, interval, None, renditions.fanout()).unwrap();
	assert_eq!(rendition.segment, interval);
	assert_eq!(rendition.bandwidth(), DEFAULT_AUDIO_BITRATE, "nothing served yet");

	// 1 Mb/s, then 4 Mb/s, then the 1 Mb/s segment again.
	for bytes in [125_000, 500_000, 125_000] {
		rendition.serve(bytes, interval);
	}
	assert_eq!(rendition.bandwidth(), 4_000_000);

	// 600 kB in a tenth of a segment counts as 4.8 Mb/s, not 48.
	rendition.serve(600_000, interval / 10);
	assert_eq!(rendition.bandwidth(), 4_800_000);
	drop(driver);
}

#[kio::test]
async fn fetch_group_retry_given_up() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let track = broadcast.create_track("video", info).unwrap();
	let requests = track.requests();
	let source = GroupTrack {
		broadcast: broadcast.consume(),
		track: track.consume(),
		timed: true,
	};
	let frame = moq_net::frame::Frame::new(moq_net::Timestamp::from_millis(0).unwrap(), Bytes::from_static(b"x"));
	let group = track.append_group(frame).unwrap();
	let mut read = GroupRead::read(&source, source.track.fetch_group(0, None).await.unwrap());
	group.abort();
	let mut size = Size::default();
	let mut poll = || read.poll_size(&kio::Waiter::noop(), &source.broadcast, &mut size);
	assert!(poll().is_pending());
	let _unanswered = requests.requested_fill().await.unwrap().unwrap();
	requests.drop_groups(0..1).unwrap();
	assert!(matches!(
		poll(),
		Poll::Ready(Ok(Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))))
	));
}

/// However many replaced identities a rendition lists, dropping it never recurses through them.
#[tokio::test(start_paused = true)]
async fn a_long_lineage_drops_in_constant_stack() {
	const IDENTITIES: usize = 2_000;
	let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let renditions = renditions::Producer::spawned(Duration::from_secs(60));
	let config = super::super::tests::video_config();
	let build = || {
		let interval = Duration::from_secs(2);
		Rendition::video("video0".into(), &config, &source, interval, None, renditions.fanout()).unwrap()
	};
	let mut current = Arc::new(build());
	for _ in 0..IDENTITIES {
		// Each still waits on a segment, so its replacement keeps it.
		current.claim().pending = true;
		let handoff = current.retire(None);
		current = Arc::new(build().after(Some(&handoff)));
	}

	assert_eq!(current.lineage().len(), IDENTITIES);
	std::thread::Builder::new()
		.stack_size(256 << 10)
		.spawn(move || drop(current))
		.unwrap()
		.join()
		.unwrap();
}

// Groups from before the catalog switched to this config declare the size it had then, which is no
// resize for a successor to take over at. One after the switch still is.
#[tokio::test(start_paused = true)]
async fn media_from_before_a_switch_is_no_resize() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = moq_mux::Source::new(produce_origin().consume(), broadcast.consume());
	let renditions = renditions::Producer::spawned(Duration::from_secs(30));
	let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
	(config.coded_width, config.coded_height) = (Some(320), Some(240));
	let rendition =
		Arc::new(Rendition::video("video".into(), &config, &source, interval(), None, renditions.fanout()).unwrap());
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let track = broadcast.create_track("video", info).unwrap();
	let mut reader = track.consume().subscribe(feed(FEED_MAX_DELAY)).await.unwrap().ordered();

	let mut follow = Follow::new(&rendition);
	follow.after = Some(2_000);
	for (start, width, resized) in [
		(0, 640, None),
		(2_000, 640, None),
		(4_000, 320, Some(4_000)),
		(6_000, 640, Some(6_000)),
	] {
		let at = moq_net::Timestamp::from_millis(start).unwrap();
		let written = track.append_group(Frame::new(at, Bytes::from_static(&[0]))).unwrap();
		drop(written.finish().unwrap());
		let group = index::Group::Payload(reader.next_group().await.unwrap().unwrap());
		let scale = Some(moq_net::Timescale::MILLI);
		let first = First::Media(at, at, Reach::default(), Some((width, 240)), scale);
		assert!(follow.first(&Arc::downgrade(&rendition), group, Some(first)).is_none());
		assert_eq!(
			rendition.claim().resized.map(|resize| resize.group),
			resized,
			"group {start}"
		);
	}
}
