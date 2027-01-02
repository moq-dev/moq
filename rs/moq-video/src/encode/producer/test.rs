use std::time::Duration;

use moq_net::Timestamp;

use super::*;
use crate::encode::backend::probe;
use crate::encode::encoder;

fn config(kind: encoder::Backend, ceiling: Rate) -> Config {
	let mut config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
	config.backend = kind;
	config.bitrate = Some(ceiling);
	config
}

/// The rendition the probe backend would declare, if it emitted H.264: it emits the frame's
/// timestamp instead, which publishes nothing, so the declared shape never gets corrected.
fn rendition() -> hang::catalog::VideoConfig {
	hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::H264(hang::catalog::H264 {
		in_band: true,
		profile: 0x64,
		constraints: 0,
		level: 0x1f,
	}))
}

/// A producer on the probe backend, publishing `name` with no encoder open yet.
fn probed(
	probe: &probe::Scope,
	broadcast: &moq_net::broadcast::Producer,
	catalog: &moq_mux::catalog::Producer,
	name: &str,
	ceiling: Rate,
	bandwidth: moq_net::bandwidth::Allocator,
	lower: Option<Rung>,
) -> Producer {
	let track = broadcast
		.create_track(name, catalog.track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let config = config(probe.backend(probe::NAME), ceiling);
	Producer::with_track(track, catalog, config, rendition(), bandwidth, lower).unwrap()
}

/// A mid-gray frame at `micros`, advancing it by one frame at 30 fps.
fn frame(micros: &mut u64) -> Frame {
	let size = crate::Size::new(320, 240);
	let i420 = crate::I420::new(size, vec![0x80; crate::I420::len(size).unwrap()]).unwrap();
	let frame = Frame::new(Timestamp::from_micros(*micros).unwrap(), crate::Surface::I420(i420));
	*micros += 33_333;
	frame
}

/// Watch the track `name`, until the returned viewer drops.
async fn watch(broadcast: &moq_net::broadcast::Producer, name: &str) -> moq_net::track::Subscriber {
	broadcast.consume().track(name).unwrap().subscribe(None).await.unwrap()
}

fn enabled(catalog: &moq_mux::catalog::Producer, name: &str) -> bool {
	catalog.snapshot().video.renditions[name].enabled
}

fn events(probe: &probe::Scope, name: &str) -> usize {
	probe.take().iter().filter(|(event, _)| *event == name).count()
}

/// A watched producer retunes to a falling grant between frames, and climbs back to its
/// ceiling after congestion clears although the grant never changes again, retrying a step
/// the encoder refused rather than waiting for the next change.
#[tokio::test(start_paused = true)]
async fn follows_a_falling_and_recovering_grant() {
	let probe = probe::Scope::new();
	let ceiling = Rate::from_mbps(4);
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(ceiling)).unwrap();
	let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut producer = probed(&probe, &broadcast, &catalog, "video", ceiling, bandwidth, None);
	let _viewer = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let mut micros = 0;

	producer.write(frame(&mut micros)).await.unwrap();
	assert_eq!(producer.bitrate(), Some(ceiling));

	estimate.set(Some(Rate::from_mbps(1))).unwrap();
	for _ in 0..3 {
		tokio::time::advance(Duration::from_millis(33)).await;
		producer.write(frame(&mut micros)).await.unwrap();
	}
	let fallen = probe.bitrates();
	assert!(!fallen.is_empty(), "the encoder never followed the grant down");
	assert!(fallen.iter().all(|&bps| bps <= 1_000_000), "{fallen:?}");
	assert!(producer.bitrate().unwrap() <= Rate::from_mbps(1));

	// The last grant change: the link recovers a second later.
	tokio::time::advance(Duration::from_secs(1)).await;
	estimate.set(Some(ceiling)).unwrap();
	probe.refuse_once(ceiling.as_bps());
	let _ = probe.take();

	// A minute of frames is far past anything the ramp still needs.
	for _ in 0..600 {
		tokio::time::advance(Duration::from_millis(100)).await;
		producer.write(frame(&mut micros)).await.unwrap();
	}
	let recovered = probe.bitrates();
	assert_eq!(
		recovered.last(),
		Some(&ceiling.as_bps()),
		"the ramp stalled: {recovered:?}"
	);
	assert_eq!(producer.bitrate(), Some(ceiling));
	assert!(
		events(&probe, "set_bitrate") > recovered.len(),
		"the refused step was never retried: {recovered:?}"
	);

	let _finished = producer.finish(None).await.unwrap();
}

/// A rung the grant cannot fund stops encoding, drops what is written, and advertises itself
/// disabled; resumed, it opens a fresh encoder and advertises itself again.
#[tokio::test(start_paused = true)]
async fn disables_and_reenables_its_rendition() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		unlimited.clone(),
		None,
	);
	let ceiling = Rate::from_mbps(2);
	let mut high = probed(
		&probe,
		&broadcast,
		&catalog,
		"high",
		ceiling,
		unlimited,
		Some(low.rung()),
	);
	let _viewer = watch(&broadcast, "high").await;
	let mut micros = 0;

	high.write(frame(&mut micros)).await.unwrap();
	assert!(enabled(&catalog, "high"));
	let _ = probe.take();

	high.apply(rate::Target::Disabled).await.unwrap();
	assert!(!enabled(&catalog, "high"));
	assert_eq!(high.bitrate(), None);
	let disabled = probe.take();
	assert!(disabled.iter().any(|(event, _)| *event == "flush"), "{disabled:?}");
	assert!(disabled.iter().any(|(event, _)| *event == "drop"), "{disabled:?}");

	high.write(frame(&mut micros)).await.unwrap();
	assert_eq!(events(&probe, "encode"), 0, "a disabled rung encodes nothing");

	let resumed = Rate::from_mbps(1);
	high.apply(rate::Target::Enabled(resumed)).await.unwrap();
	assert!(enabled(&catalog, "high"));
	assert_eq!(high.bitrate(), Some(resumed));
	assert_eq!(probe.bitrates(), [resumed.as_bps()]);
	assert_eq!(events(&probe, "open"), 1);

	high.write(frame(&mut micros)).await.unwrap();
	assert_eq!(events(&probe, "encode"), 1);

	let _high = high.finish(None).await.unwrap();
	let _low = low.finish(None).await.unwrap();
}

/// A rung whose resumed encoder refuses the funded rate stays disabled rather than open at a
/// ceiling the grant cannot fund, and from then on resumes only at its full ceiling.
#[tokio::test(start_paused = true)]
async fn a_refused_resume_waits_for_the_ceiling() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		unlimited.clone(),
		None,
	);
	let ceiling = Rate::from_mbps(2);
	let mut high = probed(
		&probe,
		&broadcast,
		&catalog,
		"high",
		ceiling,
		unlimited,
		Some(low.rung()),
	);
	let _viewer = watch(&broadcast, "high").await;
	let mut micros = 0;

	high.write(frame(&mut micros)).await.unwrap();
	high.apply(rate::Target::Disabled).await.unwrap();
	let _ = probe.take();

	let funded = Rate::from_mbps(1);
	probe.refuse_once(funded.as_bps());
	high.apply(rate::Target::Enabled(funded)).await.unwrap();
	assert!(!enabled(&catalog, "high"), "a refused resume stays disabled");
	assert_eq!(high.bitrate(), None);

	// A grant that would now retune fine still funds less than the ceiling.
	let _ = probe.take();
	high.apply(rate::Target::Enabled(funded)).await.unwrap();
	assert!(!enabled(&catalog, "high"));
	assert_eq!(
		events(&probe, "open"),
		0,
		"a partial grant no longer reopens the encoder"
	);

	high.apply(rate::Target::Enabled(ceiling)).await.unwrap();
	assert!(enabled(&catalog, "high"));
	assert_eq!(high.bitrate(), Some(ceiling));
	let resumed = probe.take();
	assert!(resumed.iter().all(|(event, _)| *event != "set_bitrate"), "{resumed:?}");

	let _high = high.finish(None).await.unwrap();
	let _low = low.finish(None).await.unwrap();
}

/// A rung disabled under congestion whose viewers left re-enables once the grant funds it
/// again, dropping what is written and opening no encoder, so a viewer can switch back; the next
/// frame written then opens its encoder.
#[tokio::test(start_paused = true)]
async fn an_unwatched_rung_re_enables_once_funded() {
	let probe = probe::Scope::new();
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(4))).unwrap();
	let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		moq_net::bandwidth::Allocator::unlimited(),
		None,
	);
	let ceiling = Rate::from_mbps(2);
	let mut high = probed(
		&probe,
		&broadcast,
		&catalog,
		"high",
		ceiling,
		bandwidth,
		Some(low.rung()),
	);
	let viewer = watch(&broadcast, "high").await;
	let mut micros = 0;
	high.write(frame(&mut micros)).await.unwrap();

	// Disabled while the link was congested, as the grant would have.
	high.apply(rate::Target::Disabled).await.unwrap();
	high.defer_resume();
	assert!(!enabled(&catalog, "high"));
	let _ = probe.take();

	// Nobody watches it now, and the link has recovered: following the grant re-enables it.
	drop(viewer);
	tokio::time::advance(Duration::from_secs(1)).await;
	high.write(frame(&mut micros)).await.unwrap();
	assert!(enabled(&catalog, "high"));
	assert_eq!(
		events(&probe, "open"),
		0,
		"an encoder opened for a rendition nobody watches"
	);

	let _viewer = watch(&broadcast, "high").await;
	high.write(frame(&mut micros)).await.unwrap();
	assert_eq!(events(&probe, "open"), 1);
	assert!(high.bitrate().is_some());

	let _high = high.finish(None).await.unwrap();
	let _low = low.finish(None).await.unwrap();
}

/// A rung whose lower rendition ended has nothing to fall back to, so an encoder reopened at a
/// rate it refuses keeps the ceiling rather than disabling the last rendition.
#[tokio::test(start_paused = true)]
async fn a_rung_without_a_lower_rendition_keeps_encoding() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		unlimited.clone(),
		None,
	);
	let ceiling = Rate::from_mbps(2);
	let mut high = probed(
		&probe,
		&broadcast,
		&catalog,
		"high",
		ceiling,
		unlimited,
		Some(low.rung()),
	);
	let _viewer = watch(&broadcast, "high").await;
	let mut micros = 0;
	high.write(frame(&mut micros)).await.unwrap();
	let funded = Rate::from_kbps(1_200);
	high.apply(rate::Target::Enabled(funded)).await.unwrap();
	high.discontinuity().await.unwrap();

	let _low = low.finish(None).await.unwrap();
	probe.refuse_once(funded.as_bps());
	high.write(frame(&mut micros)).await.unwrap();
	assert!(enabled(&catalog, "high"));
	assert_eq!(high.bitrate(), Some(ceiling));

	let _high = high.finish(None).await.unwrap();
}

/// A rung re-enabled while unwatched whose encoder then refuses the funded rate disables
/// again rather than send at its ceiling, and from then on resumes only once its slice covers
/// the ceiling.
#[tokio::test(start_paused = true)]
async fn a_refused_lazy_resume_stays_under_the_grant() {
	let probe = probe::Scope::new();
	let ceiling = Rate::from_mbps(2);
	let funded = Rate::from_kbps(1_200);
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(funded)).unwrap();
	let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		moq_net::bandwidth::Allocator::unlimited(),
		None,
	);
	let mut high = probed(
		&probe,
		&broadcast,
		&catalog,
		"high",
		ceiling,
		bandwidth,
		Some(low.rung()),
	);
	let viewer = watch(&broadcast, "high").await;
	let mut micros = 0;
	high.write(frame(&mut micros)).await.unwrap();
	high.apply(rate::Target::Disabled).await.unwrap();
	high.defer_resume();

	// Funded in part, it re-enables unwatched; the viewer's frame that reopens it finds the rate
	// refused.
	drop(viewer);
	tokio::time::advance(Duration::from_secs(1)).await;
	high.write(frame(&mut micros)).await.unwrap();
	assert!(enabled(&catalog, "high"));
	assert_eq!(high.bitrate(), Some(funded));
	let viewer = watch(&broadcast, "high").await;
	probe.refuse_once(funded.as_bps());
	high.write(frame(&mut micros)).await.unwrap();
	assert!(
		!enabled(&catalog, "high"),
		"the rung sent past its grant at the ceiling"
	);
	assert_eq!(high.bitrate(), None);

	// The same partial grant no longer resumes it; one covering the ceiling does.
	drop(viewer);
	for _ in 0..5 {
		tokio::time::advance(Duration::from_secs(1)).await;
		high.write(frame(&mut micros)).await.unwrap();
	}
	assert!(!enabled(&catalog, "high"));
	estimate.set(Some(Rate::from_mbps(4))).unwrap();
	tokio::time::advance(Duration::from_secs(1)).await;
	high.write(frame(&mut micros)).await.unwrap();
	assert!(enabled(&catalog, "high"));
	assert_eq!(high.bitrate(), Some(ceiling));

	let _high = high.finish(None).await.unwrap();
	let _low = low.finish(None).await.unwrap();
}

/// A rung waiting for its ceiling resumes from the grant: not while its slice covers only
/// part of the ceiling, and at once when the slice covers it, including after `set_bitrate`
/// lowers the ceiling to what the slice already funds.
#[tokio::test(start_paused = true)]
async fn a_deferred_resume_follows_the_grant_to_the_ceiling() {
	let probe = probe::Scope::new();
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_kbps(1_500))).unwrap();
	let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		moq_net::bandwidth::Allocator::unlimited(),
		None,
	);
	let ceiling = Rate::from_mbps(2);
	let mut high = probed(
		&probe,
		&broadcast,
		&catalog,
		"high",
		ceiling,
		bandwidth,
		Some(low.rung()),
	);
	let _viewer = broadcast
		.consume()
		.track("high")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let mut micros = 0;

	high.write(frame(&mut micros)).await.unwrap();
	high.apply(rate::Target::Disabled).await.unwrap();
	let funded = Rate::from_mbps(1);
	probe.refuse_once(funded.as_bps());
	high.apply(rate::Target::Enabled(funded)).await.unwrap();
	assert_eq!(high.bitrate(), None);
	let _ = probe.take();

	// The slice funds part of the ceiling: the grant offers resumes, and none opens.
	for _ in 0..30 {
		tokio::time::advance(Duration::from_millis(100)).await;
		high.write(frame(&mut micros)).await.unwrap();
	}
	assert!(!enabled(&catalog, "high"));
	assert_eq!(events(&probe, "open"), 0);

	// A ceiling the slice covers resumes it on the next frame, at that ceiling.
	let lowered = Rate::from_mbps(1);
	high.set_bitrate(lowered).await.unwrap();
	high.write(frame(&mut micros)).await.unwrap();
	assert!(enabled(&catalog, "high"));
	assert_eq!(high.bitrate(), Some(lowered));
	let resumed = probe.take();
	assert!(resumed.iter().any(|(event, _)| *event == "open"), "{resumed:?}");
	assert!(resumed.iter().all(|(event, _)| *event != "set_bitrate"), "{resumed:?}");

	let _high = high.finish(None).await.unwrap();
	let _low = low.finish(None).await.unwrap();
}

/// A resume at the ceiling whose encoder fails to open is tried again a grant's retry step
/// later, not on every frame.
#[tokio::test(start_paused = true)]
async fn a_failed_resume_waits_a_retry_step() {
	let probe = probe::Scope::new();
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		moq_net::bandwidth::Allocator::unlimited(),
		None,
	);
	let ceiling = Rate::from_mbps(2);
	let mut high = probed(
		&probe,
		&broadcast,
		&catalog,
		"high",
		ceiling,
		bandwidth,
		Some(low.rung()),
	);
	let _viewer = broadcast
		.consume()
		.track("high")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let mut micros = 0;

	// Disabled, and resuming only at its ceiling, which the slice covers.
	high.write(frame(&mut micros)).await.unwrap();
	high.apply(rate::Target::Disabled).await.unwrap();
	probe.refuse_once(Rate::from_mbps(1).as_bps());
	high.apply(rate::Target::Enabled(Rate::from_mbps(1))).await.unwrap();
	let _ = probe.take();

	// An encoder that keeps failing to open, written to well inside one retry step: the
	// ceiling resume and the grant's own resume each try once, not once per frame.
	probe.fail_opens(u32::MAX);
	for _ in 0..8 {
		high.write(frame(&mut micros)).await.unwrap();
		tokio::time::advance(moq_mux::rate::RETRY / 10).await;
	}
	let opens = events(&probe, "open");
	assert!((1..=2).contains(&opens), "{opens} opens in one retry step");
	assert!(!enabled(&catalog, "high"));

	// Once the encoder opens again, the next retry resumes the rung at its ceiling.
	probe.fail_opens(0);
	tokio::time::advance(moq_mux::rate::RETRY).await;
	high.write(frame(&mut micros)).await.unwrap();
	assert!(enabled(&catalog, "high"));
	assert_eq!(high.bitrate(), Some(ceiling));

	let _high = high.finish(None).await.unwrap();
	let _low = low.finish(None).await.unwrap();
}

/// A rung must sit above the rendition it falls back to: one that does not fails before its
/// track exists.
#[tokio::test(start_paused = true)]
async fn a_rung_at_or_below_its_lower_rendition_is_refused() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let lower = probed(
		&probe,
		&broadcast,
		&catalog,
		"lower",
		Rate::from_mbps(2),
		unlimited,
		None,
	);

	let mut options = Options::new(config(probe.backend(probe::NAME), Rate::from_mbps(2)));
	options.lower = Some(lower.rung());
	assert!(Producer::new(&broadcast, catalog.clone(), options).await.is_err());
	assert_eq!(catalog.snapshot().video.renditions.len(), 1);
}

/// A rung takes the priority below the rendition it falls back to, so the allocator funds
/// that one first.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn a_rung_takes_the_priority_below_its_lower_rendition() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let lower = probed(
		&probe,
		&broadcast,
		&catalog,
		"lower",
		Rate::from_kbps(500),
		unlimited,
		None,
	);

	let mut options = Options::new(config(encoder::Backend::Software, Rate::from_mbps(1)));
	options.lower = Some(lower.rung());
	let higher = Producer::new(&broadcast, catalog, options).await.unwrap();
	// Read back from the track it created.
	assert_eq!(higher.priority, lower.priority - 1);
}

/// A track asked for again after its producer dropped while read is served by a producer on
/// the request, published with the same options, and its reader reads on.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn a_requested_producer_serves_a_renewal() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut requests = broadcast.requests();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let options = Options::new(config(encoder::Backend::Software, Rate::from_mbps(1)));
	// Only a track a handler served is asked for again, so the first producer serves one too.
	let reader = subscribe(&broadcast);
	let request = requests.requested_track().await.unwrap();
	let mut producer = Producer::requested(request, catalog.clone(), options.clone())
		.await
		.unwrap();
	let mut reader = reader.await;
	let mut micros = 0;
	producer.write(frame(&mut micros)).await.unwrap();
	producer.cut().await.unwrap();
	producer.write(frame(&mut micros)).await.unwrap();
	assert!(reader.recv_group().await.unwrap().is_some());
	drop(producer);

	let request = requests.requested_track().await.unwrap();
	assert_eq!(request.name(), "video");
	let mut next = Producer::requested(request, catalog.clone(), options).await.unwrap();
	assert!(catalog.snapshot().video.renditions.contains_key("video"));
	next.write(frame(&mut micros)).await.unwrap();
	let next = next.finish(None).await.unwrap();
	let mut frames = 0;
	while let Some(mut group) = reader.recv_group().await.unwrap() {
		while group.next_frame().await.unwrap().is_some() {
			frames += 1;
		}
	}
	assert!(frames > 0, "the reader reads what the requested producer wrote");
	drop(next);
}

/// A renewal served with options that change its track info ends the track with
/// `MalformedTrack`, so the producer fails rather than advertise a rendition nothing will carry.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn a_requested_producer_refuses_a_renewal_it_would_change() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut requests = broadcast.requests();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	// Published as a higher rung would be, one priority below the default.
	let reader = subscribe(&broadcast);
	let track = requests
		.requested_track()
		.await
		.unwrap()
		.accept(catalog.track_info(hang::catalog::PRIORITY.video - 1));
	let mut reader = reader.await;
	drop(track);

	let request = requests.requested_track().await.unwrap();
	let options = Options::new(config(encoder::Backend::Software, Rate::from_mbps(1)));
	let refused = Producer::requested(request, catalog.clone(), options).await;
	assert!(matches!(refused, Err(Error::Net(moq_net::Error::MalformedTrack))));
	assert!(!catalog.snapshot().video.renditions.contains_key("video"));
	assert!(matches!(reader.recv_group().await, Err(moq_net::Error::MalformedTrack)));
}

/// A rendition the catalog refuses, here a name another producer claims, drops its track
/// unfinished, so a subscriber already waiting on it isn't left waiting.
#[tokio::test(start_paused = true)]
async fn a_refused_rendition_drops_its_track() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let _claim = probed(
		&probe,
		&broadcast,
		&catalog,
		"video",
		Rate::from_mbps(1),
		unlimited.clone(),
		None,
	);

	let other = moq_net::broadcast::Info::new().produce();
	let track = other
		.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut reader = other.consume().track("video").unwrap().subscribe(None).await.unwrap();
	let config = config(probe.backend(probe::NAME), Rate::from_mbps(1));
	assert!(Producer::with_track(track, &catalog, config, rendition(), unlimited, None).is_err());
	assert!(matches!(reader.recv_group().await, Err(moq_net::Error::Dropped)));
}

/// A request names its track, so a requested producer given a name of its own fails and
/// rejects the request, ending the subscriber waiting on it.
#[tokio::test(start_paused = true)]
async fn a_requested_producer_refuses_another_name() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut requests = broadcast.requests();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let pending = broadcast.consume().track("video").unwrap().subscribe(None);
	let request = requests.requested_track().await.unwrap();
	let mut options = Options::new(config(probe.backend(probe::NAME), Rate::from_mbps(1)));
	options.track = Some("other".into());
	assert!(Producer::requested(request, catalog, options).await.is_err());
	assert!(matches!(
		pending.await,
		Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
	));
}

/// Subscribe to `video`, skipping no group however far behind the reader falls.
#[cfg(feature = "openh264")]
/// Subscribe to `video` from its oldest group, resolving once a producer serves it.
fn subscribe(broadcast: &moq_net::broadcast::Producer) -> impl Future<Output = moq_net::track::Subscriber> {
	let history = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
	let pending = broadcast.consume().track("video").unwrap().subscribe(history);
	async move { pending.await.unwrap() }
}

/// The frames in each group `consumer` reads, until the track ends.
#[cfg(feature = "openh264")]
async fn read(mut consumer: moq_net::track::Subscriber) -> Vec<usize> {
	let mut groups = Vec::new();
	while let Some(mut group) = consumer.recv_group().await.unwrap() {
		let mut frames = 0;
		while group.next_frame().await.unwrap().is_some() {
			frames += 1;
		}
		groups.push(frames);
	}
	groups
}

/// A discontinuity drains the encoder and marks the break once, however often it is called,
/// and the next frame opens a fresh encoder on a keyframe.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn a_discontinuity_marks_the_break_once() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut options = Options::new(config(encoder::Backend::Software, Rate::from_mbps(1)));
	options.track = Some("video".into());
	let mut producer = Producer::new(&broadcast, catalog, options).await.unwrap();
	let consumer = subscribe(&broadcast).await;
	let mut micros = 0;

	producer.write(frame(&mut micros)).await.unwrap();
	producer.discontinuity().await.unwrap();
	producer.discontinuity().await.unwrap();
	producer.write(frame(&mut micros)).await.unwrap();
	let _finished = producer.finish(None).await.unwrap();

	assert_eq!(read(consumer).await, [1, 1, 1]);
}

/// A disabled rung's last frames reach the track before its break marker, and it resumes on
/// a keyframe, so a subscriber reads the gap as a break rather than a stall.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn a_disabled_rung_resumes_on_a_new_group() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut options = Options::new(config(encoder::Backend::Software, Rate::from_mbps(1)));
	options.track = Some("video".into());
	let mut producer = Producer::new(&broadcast, catalog, options).await.unwrap();
	let consumer = subscribe(&broadcast).await;
	let mut micros = 0;

	producer.write(frame(&mut micros)).await.unwrap();
	producer.apply(rate::Target::Disabled).await.unwrap();
	producer.write(frame(&mut micros)).await.unwrap();
	producer
		.apply(rate::Target::Enabled(Rate::from_kbps(500)))
		.await
		.unwrap();
	producer.write(frame(&mut micros)).await.unwrap();
	let _finished = producer.finish(None).await.unwrap();

	assert_eq!(read(consumer).await, [1, 1, 1]);
}

/// A rung resumed at a ceiling past its declared level publishes a new track, and its
/// bandwidth claim moves there with it rather than watching the track that ended.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn a_resume_past_the_declared_level_moves_the_claim() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut options = Options::new(config(encoder::Backend::Software, Rate::from_mbps(2)));
	options.track = Some("video".into());
	let mut producer = Producer::new(&broadcast, catalog, options).await.unwrap();
	let _viewer = subscribe(&broadcast).await;
	let mut micros = 0;

	producer.write(frame(&mut micros)).await.unwrap();
	let before = producer.reservation().clone();
	producer.apply(rate::Target::Disabled).await.unwrap();
	// 3 Mbps takes H.264 level 2.1, past the 2.0 the 2 Mbps rendition declared.
	producer.set_bitrate(Rate::from_mbps(3)).await.unwrap();
	producer.apply(rate::Target::Enabled(Rate::from_mbps(3))).await.unwrap();
	producer.write(frame(&mut micros)).await.unwrap();

	assert_eq!(producer.demand().name(), "video/1");
	assert!(
		!Arc::ptr_eq(&before, producer.reservation()),
		"the claim still watches the ended track"
	);
	let _finished = producer.finish(None).await.unwrap();
	assert_eq!(Arc::strong_count(&before), 1, "a finished producer still holds a claim");
}

/// A disable that fails partway leaves the catalog and the encoder agreeing, so viewers
/// never wait on a rendition the catalog calls enabled while its frames are dropped.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn a_failed_disable_leaves_the_catalog_and_encoder_agreeing() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let config = config(encoder::Backend::Software, Rate::from_mbps(1));
	let rendition = config.probe().await.unwrap();
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let mut producer = Producer::with_track(track.clone(), &catalog, config, rendition, unlimited, None).unwrap();
	let _viewer = track.subscribe(None);
	let mut micros = 0;

	producer.write(frame(&mut micros)).await.unwrap();
	// Another holder ends the track, so the break marker the disable writes fails.
	drop(track.finish().unwrap());
	let disabled = producer.apply(rate::Target::Disabled).await;

	assert!(disabled.is_err(), "the break marker should fail on a broken track");
	let encoding = matches!(producer.encoding, Encoding::Open(_));
	assert_eq!(
		encoding,
		enabled(&catalog, "video"),
		"the catalog and the encoder disagree"
	);
}

/// A failed input wait can still deliver the previous frame. It must reach
/// the subscriber before the caller sees the error and drops the producer.
#[cfg(feature = "openh264")]
#[tokio::test(start_paused = true)]
async fn a_failed_input_wait_publishes_the_previous_frame() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let backend = probe.backend(probe::PIPELINED);
	let mut options = Options::new(config(backend, Rate::from_mbps(1)));
	options.track = Some("video".into());
	let mut producer = Producer::new(&broadcast, catalog, options).await.unwrap();
	let mut consumer = subscribe(&broadcast).await;
	let mut micros = 0;

	producer.write(frame(&mut micros)).await.unwrap();
	let waiter = kio::Waiter::noop();
	assert!(consumer.poll_recv_group(&waiter).is_pending());
	probe.fail_input();
	assert!(producer.write(frame(&mut micros)).await.is_err());
	let std::task::Poll::Ready(Ok(Some(mut group))) = consumer.poll_recv_group(&waiter) else {
		panic!("the drained group should already be published");
	};
	assert!(matches!(
		group.poll_next_frame(&waiter),
		std::task::Poll::Ready(Ok(Some(_)))
	));
}

/// A lost tail must reach the subscriber as a dropped track: finishing the track anyway would
/// report a truncated stream as a complete one, and only the publisher would ever know.
#[tokio::test(start_paused = true)]
async fn a_lost_tail_drops_the_track() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let mut producer = probed(
		&probe,
		&broadcast,
		&catalog,
		"video",
		Rate::from_mbps(1),
		unlimited,
		None,
	);
	let mut track = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let mut micros = 0;

	// The probe holds this frame back, so only the flush can publish it.
	producer.write(frame(&mut micros)).await.unwrap();
	probe.lose_tail();
	assert!(producer.finish(None).await.is_err());

	let Err(err) = track.recv_group().await else {
		panic!("expected a drop, not a clean end");
	};
	assert!(matches!(err, moq_net::Error::Dropped), "{err}");
}

/// The encoder still holds its last picture when a finish starts, so the end is checked only once
/// the drain published it: an end past the published frames but not past the held one would list a
/// window that leaves it out. The track is dropped rather than ended there.
#[cfg(feature = "openh264")]
#[tokio::test(start_paused = true)]
async fn an_end_is_checked_against_the_drained_frames() {
	// Frames at 0 and 33,333 us, the second held back until the flush.
	for (end, accepted) in [
		(0, false),
		(1, false),
		(33_332, false),
		(33_333, false),
		(33_334, true),
		(66_666, true),
	] {
		let probe = probe::Scope::new();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut options = Options::new(config(probe.backend(probe::PIPELINED), Rate::from_mbps(1)));
		options.track = Some("video".into());
		let mut producer = Producer::new(&broadcast, catalog.clone(), options).await.unwrap();
		let mut reader = subscribe(&broadcast).await;
		let mut micros = 0;
		producer.write(frame(&mut micros)).await.unwrap();
		producer.write(frame(&mut micros)).await.unwrap();

		let finished = producer.finish(Timestamp::from_micros(end).unwrap()).await;
		let renditions = catalog.snapshot().video.renditions;
		if accepted {
			assert!(finished.unwrap().is_none(), "{end}: history keeps a closed window");
			assert_eq!(renditions["video"].start, Some(0), "{end}");
			// The catalog rounds the end up to its own milliseconds.
			assert_eq!(renditions["video"].end, Some(end.div_ceil(1_000)), "{end}");
			assert_eq!(read(reader).await, [2], "{end}");
			continue;
		}
		assert!(
			matches!(finished, Err(Error::Mux(moq_mux::Error::InvalidEnd(_)))),
			"{end}"
		);
		assert!(renditions.is_empty(), "{end}");
		let err = loop {
			match reader.recv_group().await {
				Ok(Some(_)) => {}
				Ok(None) => panic!("{end}: a refused track read as complete"),
				Err(err) => break err,
			}
		};
		assert!(matches!(err, moq_net::Error::Dropped), "{end}: {err}");
	}
}

/// Without an end the encoder's framerate names none, so the track is parked with the caller.
#[cfg(feature = "openh264")]
#[tokio::test(start_paused = true)]
async fn an_omitted_end_is_not_guessed_from_the_framerate() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut options = Options::new(config(encoder::Backend::Software, Rate::from_mbps(1)));
	options.track = Some("video".into());
	let mut producer = Producer::new(&broadcast, catalog.clone(), options).await.unwrap();
	let _reader = subscribe(&broadcast).await;
	let mut micros = 0;
	for _ in 0..3 {
		producer.write(frame(&mut micros)).await.unwrap();
	}
	let hold = producer.finish(None).await.unwrap();
	assert!(hold.is_some());
	assert_eq!(catalog.snapshot().video.renditions["video"].end, None);
	drop(hold);
	assert!(catalog.snapshot().video.renditions.is_empty());
}

/// Nobody watched, so every write was dropped: with an end there is nothing left to serve, and the
/// rendition advertised since construction goes with its name. Without one it stays parked.
#[tokio::test(start_paused = true)]
async fn an_unwatched_track_with_an_end_leaves_at_once() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let open = || {
		let unlimited = moq_net::bandwidth::Allocator::unlimited();
		let mut producer = probed(
			&probe,
			&broadcast,
			&catalog,
			"video",
			Rate::from_mbps(1),
			unlimited,
			None,
		);
		async move {
			let mut micros = 0;
			for _ in 0..3 {
				producer.write(frame(&mut micros)).await.unwrap();
			}
			producer
		}
	};
	let producer = open().await;
	assert!(catalog.snapshot().video.renditions.contains_key("video"));
	let end = Timestamp::from_millis(100).unwrap();
	assert!(producer.finish(end).await.unwrap().is_none());
	assert!(catalog.snapshot().video.renditions.is_empty());

	// The name is free, and the next track under it is listed again.
	let hold = open().await.finish(None).await.unwrap();
	assert!(hold.is_some());
	assert!(catalog.snapshot().video.renditions.contains_key("video"));
	assert!(
		broadcast
			.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
			.is_none()
	);
}

/// `set_bitrate` lowers the ceiling while the grant is climbing back toward the old one:
/// nothing retunes past the new ceiling, and the encoder recovers to it.
#[tokio::test(start_paused = true)]
async fn a_lowered_ceiling_caps_a_recovering_grant() {
	let probe = probe::Scope::new();
	let old = Rate::from_mbps(4);
	let lowered = Rate::from_mbps(2);
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(1))).unwrap();
	let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut producer = probed(&probe, &broadcast, &catalog, "video", old, bandwidth, None);
	let _viewer = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let mut micros = 0;

	producer.write(frame(&mut micros)).await.unwrap();
	assert!(producer.bitrate().unwrap() <= Rate::from_mbps(1));
	// The link recovers, and the encoder starts climbing back toward the old ceiling.
	tokio::time::advance(Duration::from_secs(1)).await;
	estimate.set(Some(old)).unwrap();
	for _ in 0..3 {
		tokio::time::advance(Duration::from_millis(100)).await;
		producer.write(frame(&mut micros)).await.unwrap();
	}

	producer.set_bitrate(lowered).await.unwrap();
	let _ = probe.bitrates();
	for _ in 0..600 {
		tokio::time::advance(Duration::from_millis(100)).await;
		producer.write(frame(&mut micros)).await.unwrap();
	}
	let applied = probe.bitrates();
	assert!(applied.iter().all(|&bps| bps <= lowered.as_bps()), "{applied:?}");
	assert_eq!(producer.bitrate(), Some(lowered));
	assert_eq!(producer.reservation().rate(), Some(lowered));
}

/// A manual retune to the unchanged ceiling hands the encoder back to the grant rather than
/// leaving it at the ceiling the grant cannot fund.
#[tokio::test(start_paused = true)]
async fn a_manual_retune_returns_to_the_grant() {
	let probe = probe::Scope::new();
	let ceiling = Rate::from_mbps(4);
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(1))).unwrap();
	let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut producer = probed(&probe, &broadcast, &catalog, "video", ceiling, bandwidth, None);
	let _viewer = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let mut micros = 0;

	producer.write(frame(&mut micros)).await.unwrap();
	assert!(producer.bitrate().unwrap() <= Rate::from_mbps(1));

	producer.set_bitrate(ceiling).await.unwrap();
	assert_eq!(producer.bitrate(), Some(ceiling));
	for _ in 0..10 {
		tokio::time::advance(Duration::from_millis(100)).await;
		producer.write(frame(&mut micros)).await.unwrap();
	}
	assert!(
		producer.bitrate().unwrap() <= Rate::from_mbps(1),
		"{:?}",
		producer.bitrate()
	);
}

#[tokio::test(start_paused = true)]
async fn unwatched_writes_never_open_an_encoder() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut producer = probed(
		&probe,
		&broadcast,
		&catalog,
		"video",
		Rate::from_mbps(2),
		moq_net::bandwidth::Allocator::unlimited(),
		None,
	);
	let mut micros = 0;
	producer.write(frame(&mut micros)).await.unwrap();
	assert!(probe.take().is_empty());
	assert!(enabled(&catalog, "video"));
}

#[cfg(feature = "openh264")]
#[tokio::test(start_paused = true)]
async fn unwatched_encoder_reopens_on_a_funded_keyframe() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let estimate = moq_net::bandwidth::Producer::new();
	let mut options = Options::new(config(encoder::Backend::Software, Rate::from_mbps(4)));
	options.bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());
	options.track = Some("video".into());
	let mut producer = Producer::new(&broadcast, catalog.clone(), options).await.unwrap();
	let mut micros = 0;
	let mut previous = None;
	for rate in [Rate::from_mbps(1), Rate::from_mbps(2)] {
		producer.write(frame(&mut micros)).await.unwrap();
		assert!(matches!(producer.encoding, Encoding::Idle));
		assert!(enabled(&catalog, "video"));
		estimate.set(Some(rate)).unwrap();
		let viewer = subscribe(&broadcast).await;
		let start = Timestamp::from_micros(micros).unwrap();
		producer.write(frame(&mut micros)).await.unwrap();
		assert_eq!(producer.bitrate(), producer.reservation().rate());
		assert!(producer.bitrate().unwrap() <= rate);
		let wire = moq_mux::catalog::hang::Wire::try_from(&catalog.snapshot().video.renditions["video"]).unwrap();
		let mut reader = moq_mux::container::Consumer::new(viewer, wire);
		loop {
			if let moq_mux::container::Read::Frame { frame, .. } = reader.read().await.unwrap().unwrap() {
				if Some(frame.timestamp) == previous {
					continue;
				}
				assert_eq!(frame.timestamp, start);
				assert!(frame.keyframe);
				previous = Some(start);
				break;
			}
		}
	}
}

/// A rung nobody watches takes writes without opening an encoder.
#[tokio::test(start_paused = true)]
async fn unwatched_rung_writes_never_open_an_encoder() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		unlimited.clone(),
		None,
	);
	let mut high = probed(
		&probe,
		&broadcast,
		&catalog,
		"high",
		Rate::from_mbps(2),
		unlimited,
		Some(low.rung()),
	);
	let mut micros = 0;
	high.write(frame(&mut micros)).await.unwrap();
	assert!(probe.take().is_empty());
	assert!(enabled(&catalog, "high"));
}

/// A retained rung encodes with nobody watching while its grant funds it, stops once a probed
/// grant falls below its band, and reopens at a funded rate once the grant recovers.
#[tokio::test(start_paused = true)]
async fn an_unwatched_retained_rung_encodes_only_while_funded() {
	let probe = probe::Scope::new();
	let ceiling = Rate::from_mbps(2);
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(4))).unwrap();
	let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());
	// A rung only disables while a session probes for it.
	let mut probing = moq_net::fuzz::ProbeTarget::new(&bandwidth);
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		bandwidth.clone(),
		None,
	);
	let mut high = probed(
		&probe,
		&broadcast,
		&catalog,
		"high",
		ceiling,
		bandwidth,
		Some(low.rung()),
	);
	high.retain = true;
	let _viewer = watch(&broadcast, "low").await;
	let full = probing.poll().unwrap();
	assert_eq!(full, 3_125_000, "probe for both ceilings plus headroom");
	let mut micros = 0;

	for _ in 0..3 {
		high.write(frame(&mut micros)).await.unwrap();
	}
	let funded: Vec<_> = probe.take().into_iter().map(|(event, _)| event).collect();
	assert_eq!(funded.iter().filter(|event| **event == "open").count(), 1, "{funded:?}");
	assert_eq!(
		funded.iter().filter(|event| **event == "encode").count(),
		3,
		"{funded:?}"
	);
	assert_eq!(high.bitrate(), Some(ceiling));

	// Funded in part, history nobody watches still stays under the grant.
	// At 2.5 Mbps the media budget is 2 Mbps, including 500 kbps for low.
	let partial = Rate::from_kbps(2_500);
	estimate.set(Some(partial)).unwrap();
	high.write(frame(&mut micros)).await.unwrap();
	assert_eq!(high.bitrate(), Some(Rate::from_kbps(1_500)));
	assert!(enabled(&catalog, "high"));
	let _ = probe.take();

	// 940 kbps remains for high, just under its 1 Mbps boundary.
	estimate.set(Some(Rate::from_kbps(1_800))).unwrap();
	for _ in 0..3 {
		high.write(frame(&mut micros)).await.unwrap();
	}
	assert!(!enabled(&catalog, "high"));
	assert_eq!(high.bitrate(), None);
	let unfunded: Vec<_> = probe.take().into_iter().map(|(event, _)| event).collect();
	assert_eq!(unfunded, ["flush", "drop"]);

	estimate.set(Some(Rate::from_bps(full))).unwrap();
	high.write(frame(&mut micros)).await.unwrap();
	assert!(enabled(&catalog, "high"));
	assert_eq!(high.bitrate(), Some(Rate::from_mbps(1)));
	// The ramp allows a doubling in four seconds.
	tokio::time::advance(Duration::from_secs(4)).await;
	high.write(frame(&mut micros)).await.unwrap();
	assert_eq!(high.bitrate(), Some(ceiling));
	let resumed: Vec<_> = probe.take().into_iter().map(|(event, _)| event).collect();
	assert_eq!(
		resumed.iter().filter(|event| **event == "open").count(),
		1,
		"{resumed:?}"
	);
	assert_eq!(resumed.last(), Some(&"encode"), "{resumed:?}");
}

/// A retained rung's history runs on through a viewer coming and going, broken only where its
/// grant stopped it, after which it resumes on a new group.
#[cfg(feature = "openh264")]
#[tokio::test(start_paused = true)]
async fn a_retained_rung_breaks_only_when_disabled() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(4))).unwrap();
	let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());
	let _probing = moq_net::fuzz::ProbeTarget::new(&bandwidth);
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		unlimited,
		None,
	);
	let mut options = Options::new(config(encoder::Backend::Software, Rate::from_mbps(2)));
	options.track = Some("video".into());
	options.lower = Some(low.rung());
	options.bandwidth = bandwidth;
	options.retain = true;
	let mut high = Producer::new(&broadcast, catalog, options).await.unwrap();
	let mut micros = 0;

	high.write(frame(&mut micros)).await.unwrap();
	let viewer = subscribe(&broadcast).await;
	high.write(frame(&mut micros)).await.unwrap();
	drop(viewer);
	for _ in 0..3 {
		high.write(frame(&mut micros)).await.unwrap();
	}

	estimate.set(Some(Rate::from_kbps(600))).unwrap();
	high.write(frame(&mut micros)).await.unwrap();
	assert_eq!(high.bitrate(), None);
	estimate.set(Some(Rate::from_mbps(4))).unwrap();
	tokio::time::advance(Duration::from_secs(1)).await;
	high.write(frame(&mut micros)).await.unwrap();
	assert!(high.bitrate().is_some());

	let viewer = subscribe(&broadcast).await;
	let _finished = high.finish(None).await.unwrap();
	// A late reader catches up newest first: the resumed frame, the marker where the rung
	// stopped, then the first five, unbroken by the viewer.
	assert_eq!(read(viewer).await, [1, 1, 5]);
}

/// A rung whose last viewer left drains and closes its encoder, then follows the grant down to
/// disabled and back up without opening one, and reopens for the next viewer at a funded rate.
#[tokio::test(start_paused = true)]
async fn an_unwatched_rung_follows_the_grant_without_an_encoder() {
	let probe = probe::Scope::new();
	let ceiling = Rate::from_mbps(2);
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(4))).unwrap();
	let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		moq_net::bandwidth::Allocator::unlimited(),
		None,
	);
	let mut high = probed(
		&probe,
		&broadcast,
		&catalog,
		"high",
		ceiling,
		bandwidth,
		Some(low.rung()),
	);
	let mut micros = 0;
	let viewer = watch(&broadcast, "high").await;
	high.write(frame(&mut micros)).await.unwrap();
	assert_eq!(events(&probe, "open"), 1);

	drop(viewer);
	high.write(frame(&mut micros)).await.unwrap();
	let left: Vec<_> = probe.take().into_iter().map(|(event, _)| event).collect();
	assert_eq!(left, ["flush", "drop"]);
	assert!(enabled(&catalog, "high"));

	// Disabled while the link is congested, as a probed grant would, then funded in part.
	high.apply(rate::Target::Disabled).await.unwrap();
	high.defer_resume();
	assert!(!enabled(&catalog, "high"));
	let funded = Rate::from_kbps(1_200);
	estimate.set(Some(funded)).unwrap();
	for _ in 0..30 {
		tokio::time::advance(Duration::from_millis(100)).await;
		high.write(frame(&mut micros)).await.unwrap();
	}
	assert!(enabled(&catalog, "high"));
	assert!(probe.take().is_empty(), "an encoder ran for a rung nobody watches");

	let _viewer = watch(&broadcast, "high").await;
	let _ = probe.bitrates();
	high.write(frame(&mut micros)).await.unwrap();
	let events: Vec<_> = probe.take().into_iter().map(|(event, _)| event).collect();
	assert_eq!(events.first(), Some(&"open"), "{events:?}");
	assert_eq!(events.last(), Some(&"encode"), "{events:?}");
	assert!(high.bitrate().unwrap() <= funded);
	assert_eq!(
		probe.bitrates().last(),
		high.bitrate().map(|rate| rate.as_bps()).as_ref()
	);
}

/// A rung marks one break however many frames pass unwatched, and its next viewer starts on a
/// new group.
#[cfg(feature = "openh264")]
#[tokio::test(start_paused = true)]
async fn an_unwatched_rung_marks_the_break_once() {
	let probe = probe::Scope::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let unlimited = moq_net::bandwidth::Allocator::unlimited();
	let low = probed(
		&probe,
		&broadcast,
		&catalog,
		"low",
		Rate::from_kbps(500),
		unlimited,
		None,
	);
	let mut options = Options::new(config(encoder::Backend::Software, Rate::from_mbps(1)));
	options.track = Some("video".into());
	options.lower = Some(low.rung());
	let mut high = Producer::new(&broadcast, catalog, options).await.unwrap();
	let mut micros = 0;

	// Never watched, so there is no timeline to break yet.
	high.write(frame(&mut micros)).await.unwrap();
	let viewer = subscribe(&broadcast).await;
	high.write(frame(&mut micros)).await.unwrap();
	drop(viewer);
	for _ in 0..3 {
		high.write(frame(&mut micros)).await.unwrap();
	}
	let viewer = subscribe(&broadcast).await;
	high.write(frame(&mut micros)).await.unwrap();
	let _finished = high.finish(None).await.unwrap();

	assert_eq!(read(viewer).await, [1, 1, 1]);
}
