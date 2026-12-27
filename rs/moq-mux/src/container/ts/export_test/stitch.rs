//! Stitching a running export onto a replacement broadcast.

use super::*;

/// A mid-stream stitch awaits the replacement's catalog with no deadline of its own, so even a
/// zero follow switches to a cold replacement once its first snapshot arrives.
#[tokio::test(start_paused = true)]
async fn a_midstream_stitch_awaits_the_replacement_catalog() {
	for follow in [Duration::ZERO, Duration::from_secs(10)] {
		let origin = crate::source::produce_origin();
		let _first = publish_bare(&origin, Some(&moq_net::Identity::random()));
		let mut follower = follower(&origin).await.with_stitch(true).with_follow(follow);
		let identity = moq_net::Identity::random();
		let (_second, mut catalog) = publish_bare(&origin, Some(&identity));
		assert!(
			waits(&mut follower, Duration::from_secs(60)).await,
			"awaiting the replacement's catalog, follow={follow:?}"
		);
		assert!(!follower.export().cataloged(), "follow={follow:?}");

		std::ops::DerefMut::deref_mut(&mut catalog.modify(None).unwrap());
		assert!(
			waits(&mut follower, Duration::from_secs(1)).await,
			"nothing to mux, follow={follow:?}"
		);
		assert!(
			follower.export().cataloged(),
			"the late snapshot switches, follow={follow:?}"
		);
		assert_eq!(follower.export().identity(), Some(&identity));
	}
}

/// Once the follow retires the old catalog, a cancelled replacement still leaves a catalog
/// format to subscribe the next identity with, and that identity can finish cleanly.
#[tokio::test(start_paused = true)]
async fn a_cancelled_replacement_after_the_follow_can_follow_again() {
	use crate::catalog::CatalogFormat;

	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let origin = crate::source::produce_origin();
		let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
		let first = origin.route("live", route()).unwrap();
		let (name, snapshot) = match format {
			CatalogFormat::Hang => (
				hang::Catalog::DEFAULT_NAME,
				serde_json::to_vec(&hang::Catalog::<()>::default()).unwrap(),
			),
			CatalogFormat::Msf => (
				moq_msf::DEFAULT_NAME,
				moq_msf::Catalog::<()>::new(Vec::new()).to_json().unwrap().into_bytes(),
			),
		};
		let mut old_catalog = first
			.broadcast()
			.create_track(name, hang::Catalog::default_track_info())
			.unwrap();
		let mut group = Lazy::new(&old_catalog);
		group.write_frame(Timestamp::ZERO, snapshot).unwrap();
		group.finish().unwrap();
		let source = crate::source::resolved(&origin, "live").await;
		let stream = source.catalog::<()>(format).await.unwrap();
		let follow = Duration::from_secs(10);
		let mut follower = super::super::Follower::new(Export::new(source, stream, std::time::Duration::ZERO))
			.unwrap()
			.with_stitch(true)
			.with_follow(follow);
		assert!(
			waits(&mut follower, Duration::from_secs(1)).await,
			"the original catalog stays open"
		);
		assert!(old_catalog.subscription().is_some());

		let (second, mut catalog) = publish_live::<()>(&origin, route());
		let audio = aac_rendition(&mut second.broadcast().clone(), &mut catalog, "a.aac");
		assert!(
			waits(&mut follower, Duration::from_secs(1)).await,
			"the replacement has no media to commit"
		);
		assert!(follower.export().cataloged(), "the replacement served its snapshot");
		assert!(
			old_catalog.subscription().is_some(),
			"the follow still retains the old catalog"
		);
		tokio::time::advance(follow).await;
		assert!(
			waits(&mut follower, Duration::from_secs(1)).await,
			"still awaiting replacement media after the follow"
		);
		// Observe the origin driver releasing the routed subscription before cancelling B.
		kio::clock::timeout(Duration::from_secs(1), async {
			while old_catalog.subscription().is_some() {
				old_catalog.subscription_changed().await.unwrap();
			}
		})
		.await
		.expect("the expired follow releases the old catalog");

		drop(audio);
		drop(catalog);
		drop(second);
		assert!(
			waits(&mut follower, Duration::from_secs(1)).await,
			"following after the replacement left"
		);

		let identity = moq_net::Identity::random();
		let (_third, mut catalog) = publish_bare(&origin, Some(&identity));
		std::ops::DerefMut::deref_mut(&mut catalog.modify(None).unwrap());
		catalog.finish().unwrap();
		let end = kio::clock::timeout(follow * 2, follower.next())
			.await
			.expect("the final identity ends the export");
		assert!(matches!(end, Ok(None)), "{format:?}: {end:?}");
		assert_eq!(follower.export().identity(), Some(&identity));
		assert_eq!(follower.export().catalog_format(), format);
	}
}

/// A mid-stream stitch keeps the old identity playing while the replacement's catalog request
/// goes unanswered, rather than stalling the program on it.
#[tokio::test(start_paused = true)]
async fn a_midstream_stitch_keeps_the_old_identity_playing_until_it_switches() {
	let origin = crate::source::produce_origin();
	let (broadcast, mut catalog) = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let mut track = aac_rendition(&mut broadcast.broadcast().clone(), &mut catalog, "a.aac");
	let export = open_export(crate::source::resolved(&origin, "live").await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	let mut follower = super::super::Follower::new(export).unwrap().with_stitch(true);

	let second = origin
		.route(
			"live",
			moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0),
		)
		.unwrap();
	let _unanswered = second.broadcast().requests();
	for ms in (0..200).step_by(20) {
		write_aac(&mut track, ms);
	}
	let (frames, end) = drain_follower(&mut follower).await;
	assert!(end.is_none(), "still exporting: {end:?}");
	assert_eq!(pes_count(&frames), 10, "the old identity kept playing");
}

/// A stitch onto a replacement that goes before it resolves leaves the export awaiting its
/// current replacement's catalog, which still completes the switch when it arrives.
#[tokio::test(start_paused = true)]
async fn a_nested_stitch_keeps_awaiting_the_pending_replacement() {
	let origin = crate::source::produce_origin();
	let _first = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let mut follower = follower(&origin)
		.await
		.with_stitch(true)
		.with_follow(Duration::from_secs(10));

	// Switched onto a replacement whose catalog has no snapshot yet.
	let identity = moq_net::Identity::random();
	let (_second, mut catalog) = publish_bare(&origin, Some(&identity));
	assert!(
		waits(&mut follower, Duration::from_secs(2)).await,
		"awaiting the replacement's catalog"
	);

	// Replaced again, but that one's catalog request is never answered before it goes.
	let third = origin
		.route(
			"live",
			moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0),
		)
		.unwrap();
	let unanswered = third.broadcast().requests();
	assert!(
		waits(&mut follower, Duration::from_secs(1)).await,
		"resolving the next replacement"
	);
	drop((third, unanswered));
	assert!(
		waits(&mut follower, Duration::from_secs(30)).await,
		"awaiting the second replacement's catalog again"
	);

	std::ops::DerefMut::deref_mut(&mut catalog.modify(None).unwrap());
	assert!(waits(&mut follower, Duration::from_secs(1)).await, "nothing to mux");
	assert!(
		follower.export().cataloged(),
		"the second replacement served its catalog"
	);
	assert_eq!(follower.export().identity(), Some(&identity));
}

/// A rendition the catalog lists only after another identity took the path reads the identity
/// the export resolved, never the replacement, even on an unnamed route.
#[tokio::test(start_paused = true)]
async fn a_late_rendition_never_reads_a_replacement() {
	let origin = crate::source::produce_origin();
	let (old, mut old_catalog) = publish_live::<()>(&origin, Default::default());
	let mut export = open_export(crate::source::resolved(&origin, "live").await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	assert!(drain_frames(&mut export).await.is_empty(), "nothing listed yet");

	// Another identity takes the path, its audio ten seconds ahead.
	let (new, mut new_catalog) = publish_live::<()>(&origin, Default::default());
	let mut new_audio = aac_rendition(&mut new.broadcast().clone(), &mut new_catalog, "a.aac");
	for ms in (10_000..10_200).step_by(20) {
		write_aac(&mut new_audio, ms);
	}

	let mut old_audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
	for ms in (0..200).step_by(20) {
		write_aac(&mut old_audio, ms);
	}
	let pts = audio_pts(&drain_frames(&mut export).await);
	assert_eq!(pts.len(), 10, "the old identity's audio went out: {pts:?}");
	assert!(
		pts.iter().all(|&pts| pts < 60_200 * 90),
		"nothing of the replacement: {pts:?}"
	);
}

/// An SI entry repointed after another identity took the path reads the identity the export
/// resolved, never the replacement, even on an unnamed route.
#[tokio::test(start_paused = true)]
async fn a_repointed_si_entry_never_reads_a_replacement() {
	let sdt_a = make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 8]);
	let sdt_b = make_long_section(0x42, 1, 1, 0, 0, &[0xbb; 8]);
	let sdt_new = make_long_section(0x42, 1, 2, 0, 0, &[0xcc; 8]);
	let entry = |track: &str| tscat::SiEntry {
		track: track.to_string(),
		interval: Some(Duration::from_secs(1)),
		..Default::default()
	};
	let si_track = |broadcast: &mut moq_net::broadcast::Producer, name: &str, sdt: &[u8]| {
		let mut track = broadcast.create_track(name, timed()).unwrap();
		write_si(&mut track, Bytes::copy_from_slice(sdt));
		track
	};

	let origin = crate::source::produce_origin();
	let (old, mut catalog) = publish_live::<tscat::Ext>(&origin, Default::default());
	let mut video = h264_rendition(&mut old.broadcast().clone(), &mut catalog, "video.avc1");
	let _a = si_track(&mut old.broadcast().clone(), "a.si", &sdt_a);
	let _b = si_track(&mut old.broadcast().clone(), "b.si", &sdt_b);
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.si
		.entry(0x0011)
		.or_default()
		.insert(0x42, entry("a.si"));
	let mut export = open_ts(
		crate::source::resolved(&origin, "live").await,
		crate::catalog::CatalogFormat::Hang,
		RECORDING_MAX_AGE,
	)
	.await
	.unwrap()
	.with_replay();
	for ms in (0..1_000).step_by(40) {
		write_h264(&mut video, ms);
	}
	let before: Vec<u8> = drain_frames(&mut export)
		.await
		.iter()
		.flat_map(|f| f.payload.iter().copied())
		.collect();

	// Another identity takes the path with its own `b.si`, and only then is the entry repointed.
	let new = origin.route("live", Default::default()).unwrap();
	let _new_b = si_track(&mut new.broadcast().clone(), "b.si", &sdt_new);
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.si
		.get_mut(&0x0011)
		.unwrap()
		.insert(0x42, entry("b.si"));
	for ms in (1_000..3_000).step_by(40) {
		write_h264(&mut video, ms);
	}
	let after: Vec<u8> = drain_frames(&mut export)
		.await
		.iter()
		.flat_map(|f| f.payload.iter().copied())
		.collect();

	let contains = |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);
	assert!(contains(&before, &sdt_a), "the original entry went out (control)");
	assert!(contains(&after, &sdt_b), "the repointed entry reads the old identity");
	assert!(!contains(&after, &sdt_new), "nothing of the replacement");
}

/// A switch onto an identity that is itself replaced before the switched export requests a
/// track still reads the identity it switched to.
#[tokio::test(start_paused = true)]
async fn a_switch_reads_the_identity_it_followed() {
	let origin = crate::source::produce_origin();
	let (_old, _old_catalog) = publish_live::<()>(&origin, Default::default());
	let export = open_export(crate::source::resolved(&origin, "live").await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();

	let (followed, mut followed_catalog) = publish_live::<()>(&origin, Default::default());
	let mut followed_audio = aac_rendition(&mut followed.broadcast().clone(), &mut followed_catalog, "a.aac");
	for ms in (0..200).step_by(20) {
		write_aac(&mut followed_audio, ms);
	}
	let broadcast = origin.consume().request("live", None).await.unwrap();

	// Replaced again, ten seconds ahead, before the switched export requests its track.
	let (newer, mut newer_catalog) = publish_live::<()>(&origin, Default::default());
	let mut newer_audio = aac_rendition(&mut newer.broadcast().clone(), &mut newer_catalog, "a.aac");
	for ms in (10_000..10_200).step_by(20) {
		write_aac(&mut newer_audio, ms);
	}

	let stream = crate::catalog::Consumer::new(&broadcast, Default::default())
		.await
		.unwrap();

	let mut export = export.follow(broadcast, stream).unwrap();
	let pts = audio_pts(&drain_frames(&mut export).await);
	assert_eq!(pts.len(), 10, "the followed identity's audio went out: {pts:?}");
	assert!(
		pts.iter().all(|&pts| pts < 60_200 * 90),
		"nothing of the newer identity: {pts:?}"
	);
}

/// A PMT revision, or a PMT move, that no slot laid before a switch reached no receiver: the
/// replacement's PMT, or PAT, follows the last one out by one version.
#[tokio::test(start_paused = true)]
async fn a_switch_follows_the_last_table_out() {
	for moved in [false, true] {
		let origin = crate::source::produce_origin();
		let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);

		let (old, mut old_catalog) = publish_live::<tscat::Ext>(&origin, route());
		let mut audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
		let source = crate::source::resolved(&origin, "live").await;
		let mut export = open_ts(source, crate::catalog::CatalogFormat::Hang, RECORDING_MAX_AGE)
			.await
			.unwrap()
			.with_replay();
		for ms in (0..200).step_by(20) {
			write_aac(&mut audio, ms);
		}
		let mut frames = drain_frames(&mut export).await;
		{
			let mut guard = old_catalog.modify(None).unwrap();
			if moved {
				guard.ext.mpegts.program = Some(tscat::Program {
					transport_stream_id: 1,
					program_number: 1,
					pmt_pid: 0x30,
				});
			} else {
				guard.ext.mpegts.program_descriptors = vec![tscat::Descriptor {
					tag: 0x80,
					data: Bytes::from_static(&[0xaa; 4]),
				}];
			}
		}
		frames.extend(drain_frames(&mut export).await);

		let (new, mut new_catalog) = publish_live::<tscat::Ext>(&origin, route());
		let mut audio = aac_rendition(&mut new.broadcast().clone(), &mut new_catalog, "b.aac");
		let replacement = origin.consume().request("live", None).await.unwrap();
		let stream = crate::catalog::Consumer::new(&replacement, Default::default())
			.await
			.unwrap();
		let mut export = export.follow(replacement, stream).unwrap();
		for ms in (0..200).step_by(20) {
			write_aac(&mut audio, ms);
		}
		frames.extend(drain_frames(&mut export).await);
		let _finished = audio.finish().unwrap();
		new_catalog.finish().unwrap();
		let (rest, end) = drain_to_end(&mut export).await;
		frames.extend(rest);
		end.unwrap();

		let mut versions: Vec<u8> = match moved {
			true => pats(&frames).iter().map(|&(version, _)| version).collect(),
			false => pmts(&frames).iter().map(|(version, _)| *version).collect(),
		};
		versions.dedup();
		assert_eq!(versions, [0, 1], "moved: {moved}");
		drop((old, old_catalog));
	}
}

/// A switch onto an identity replaced after it built its tables but before a slot laid them
/// numbers the next program's from the last PMT out, not from the one that never went.
#[tokio::test(start_paused = true)]
async fn a_switch_past_an_identity_that_laid_no_tables_follows_the_last_pmt_out() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let follow = async |export: Export<_>| {
		let replacement = origin.consume().request("live", None).await.unwrap();
		let stream = crate::catalog::Consumer::new(&replacement, Default::default())
			.await
			.unwrap();
		export.follow(replacement, stream).unwrap()
	};

	let (first, mut first_catalog) = publish_live::<tscat::Ext>(&origin, route());
	let mut audio = aac_rendition(&mut first.broadcast().clone(), &mut first_catalog, "a.aac");
	let source = crate::source::resolved(&origin, "live").await;
	let mut export = open_ts(source, crate::catalog::CatalogFormat::Hang, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	for ms in (0..200).step_by(20) {
		write_aac(&mut audio, ms);
	}
	let mut frames = drain_frames(&mut export).await;

	// Built from what it holds, and replaced before its first slot.
	let (second, mut second_catalog) = publish_live::<tscat::Ext>(&origin, route());
	let mut audio = aac_rendition(&mut second.broadcast().clone(), &mut second_catalog, "b.aac");
	for ms in (0..200).step_by(20) {
		write_aac(&mut audio, ms);
	}
	let mut export = follow(export).await;
	assert!(poll_frames(&mut export).is_empty());

	let (third, mut third_catalog) = publish_live::<tscat::Ext>(&origin, route());
	let mut audio = aac_rendition(&mut third.broadcast().clone(), &mut third_catalog, "c.aac");
	let mut export = follow(export).await;
	for ms in (0..200).step_by(20) {
		write_aac(&mut audio, ms);
	}
	frames.extend(drain_frames(&mut export).await);
	let _finished = audio.finish().unwrap();
	third_catalog.finish().unwrap();
	let (rest, end) = drain_to_end(&mut export).await;
	frames.extend(rest);
	end.unwrap();

	let mut versions: Vec<u8> = pmts(&frames).iter().map(|(version, _)| *version).collect();
	versions.dedup();
	assert_eq!(versions, [0, 1]);
	drop((first, first_catalog, second, second_catalog));
}

/// A program switch must keep the healthy old leg's already held frames while
/// the replacement has not delivered anything that can acquire its clock.
#[tokio::test(start_paused = true)]
async fn a_stitched_switch_keeps_the_healthy_legs_held_frames() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let (old, mut old_catalog) = publish_live::<()>(&origin, route());
	let mut old_audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
	let mut export = open_export(crate::source::resolved(&origin, "live").await, Duration::from_secs(3))
		.await
		.unwrap()
		.with_replay();
	for ms in (0..1000).step_by(20) {
		write_aac(&mut old_audio, ms);
	}
	assert!(export.next().await.unwrap().is_some());
	for ms in (1000..2000).step_by(20) {
		write_aac(&mut old_audio, ms);
	}
	let _ = export.poll_next(&kio::Waiter::noop());
	let held = export.buffered();
	assert!(held > 0, "the old healthy leg has future output buffered");
	let (new, mut new_catalog) = publish_live::<()>(&origin, route());
	let _new_audio = aac_rendition(&mut new.broadcast().clone(), &mut new_catalog, "a.aac");
	let replacement = origin.consume().request("live", None).await.unwrap();
	let stream = crate::catalog::Consumer::new(&replacement, Default::default())
		.await
		.unwrap();
	let export = export.follow(replacement, stream).unwrap();
	assert!(
		export.buffered() >= held,
		"a new identity discarded the healthy old leg before the replacement clock acquired: before={held}, after={}",
		export.buffered()
	);
}

/// A hard follow deadline can expose a hole even while A is healthy: its input
/// stops at the deadline, its held tail drains, and B may still not be usable.
#[tokio::test(start_paused = true)]
async fn an_expired_follow_stops_healthy_input_but_drains_its_buffered_tail() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let (old, mut old_catalog) = publish_live::<()>(&origin, route());
	let mut old_audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
	let delay = Duration::from_millis(500);
	let follow = Duration::from_millis(100);
	let selected = Duration::from_millis(1000);
	let deadline = selected + follow;
	let media = Duration::from_millis(2000);
	let step = Duration::from_millis(20);
	let mut export = open_export(crate::source::resolved(&origin, "live").await, delay)
		.await
		.unwrap();
	let mut replacement = None;
	let mut frames = Vec::new();
	let start = kio::clock::now();
	for ms in (0..4000).step_by(20) {
		let elapsed = Duration::from_millis(ms);
		write_aac(&mut old_audio, ms);
		if elapsed == selected {
			let (new, mut catalog) = publish_live::<()>(&origin, route());
			let audio = aac_rendition(&mut new.broadcast().clone(), &mut catalog, "a.aac");
			let target = origin
				.consume()
				.follow("live", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let stream = crate::catalog::Consumer::new(&target, Default::default())
				.await
				.unwrap();
			export.followed(&target, stream, follow).unwrap();
			replacement = Some((new, catalog, audio));
		}
		if elapsed >= media {
			write_aac(&mut replacement.as_mut().unwrap().2, 100_000 + ms - 2000);
		}
		tokio::task::yield_now().await;
		while let std::task::Poll::Ready(next) = export.poll_next(&kio::Waiter::noop()) {
			frames.push((
				start.elapsed(),
				export.discontinuity(),
				next.unwrap().expect("B is still live"),
			));
		}
		// The in-process origin propagates the subscription drop through its request task.
		tokio::task::yield_now().await;
		if elapsed == deadline - step {
			assert!(
				old_audio.track().subscription().is_some(),
				"A remains subscribed until the selected deadline"
			);
		}
		if elapsed == deadline {
			assert_eq!(
				start.elapsed(),
				deadline,
				"subscription propagation did not advance the clock"
			);
			assert!(
				old_audio.track().subscription().is_none(),
				"A stops at the bound while its publisher stays live"
			);
			assert!(export.buffered() > 0, "the selected deadline preserves A's held tail");
		}
		tokio::time::advance(step).await;
	}
	let switch = frames
		.iter()
		.position(|(_, epoch, _)| *epoch == 1)
		.expect("B eventually goes out");
	let old_frames: Vec<_> = frames[..switch].iter().map(|(_, _, frame)| frame.clone()).collect();
	let pts = audio_pts(&old_frames);
	assert_eq!(
		pts.last().copied(),
		Some(61_080 * 90),
		"all A media read before the bound drains"
	);
	assert!(
		frames[switch - 1].0 > deadline,
		"the old tail goes out after its input stops"
	);
	assert!(frames[switch].0 >= media, "B cannot go out before it supplies media");
	let gap = frames[switch].0 - frames[switch - 1].0;
	eprintln!(
		"follow deadline={deadline:?}, last old={:?}, first new={:?}, gap={gap:?}",
		frames[switch - 1].0,
		frames[switch].0
	);
	assert!(gap > delay, "no input can bridge B's post-deadline wait: {gap:?}");
}

/// A publisher that leaves still gets what the export buffered of it out on schedule, and only
/// then does the export report it gone. Reported at once, the tail sat unpolled while a
/// follower waited, and went out late, behind the gap, ahead of whatever came back.
#[tokio::test(start_paused = true)]
async fn a_publisher_that_leaves_drains_its_buffered_tail_before_the_end() {
	let origin = crate::source::produce_origin();
	let (old, mut catalog) = publish_live::<()>(&origin, Default::default());
	let audio = aac_rendition(&mut old.broadcast().clone(), &mut catalog, "a.aac");
	let mut publisher = Some((catalog, audio));
	let delay = Duration::from_millis(500);
	let left = Duration::from_millis(2000);
	let step = Duration::from_millis(20);
	let mut export = open_export(crate::source::resolved(&origin, "live").await, delay)
		.await
		.unwrap();
	let start = kio::clock::now();
	let mut frames = Vec::new();
	let end = loop {
		let elapsed = start.elapsed();
		if elapsed < left {
			write_aac(&mut publisher.as_mut().unwrap().1, elapsed.as_millis() as u64);
		} else if let Some((catalog, audio)) = publisher.take() {
			drop(audio);
			drop(catalog);
		}
		tokio::task::yield_now().await;
		let end = loop {
			match export.poll_next(&kio::Waiter::noop()) {
				std::task::Poll::Ready(Ok(Some(frame))) => frames.push((start.elapsed(), frame)),
				std::task::Poll::Ready(end) => break Some(end),
				std::task::Poll::Pending => break None,
			}
		};
		if let Some(end) = end {
			break end;
		}
		assert!(
			elapsed < left + 4 * delay,
			"the export never reported the publisher gone"
		);
		tokio::time::advance(step).await;
	};
	let ended = start.elapsed();
	assert!(
		matches!(&end, Err(err) if super::super::follower::left(err)),
		"the end reports the publisher leaving: {end:?}"
	);
	let slices: Vec<Frame> = frames.iter().map(|(_, frame)| frame.clone()).collect();
	// When each audio PTS went out, after the publisher left.
	let tail: Vec<(Duration, u64)> = frames
		.iter()
		.zip(audio_pts_by_slice(&slices))
		.filter(|((at, _), _)| *at >= left)
		.flat_map(|((at, _), pts)| pts.into_iter().map(move |pts| (*at, pts)))
		.collect();
	let (last, pts) = *tail.last().expect("a tail went out after the publisher left");
	assert!(
		pts >= (60_000 + left.as_millis() as u64 - 100) * 90,
		"the tail buffered when the publisher left goes out: {tail:?}"
	);
	assert!(
		last >= left + delay - PCR_INTERVAL - step,
		"the tail goes out on schedule, not in a burst: {tail:?}"
	);
	assert!(ended >= last, "the end follows the tail");
}

/// A replacement that leaves while it acquires is no switch: the healthy old program plays on.
#[tokio::test(start_paused = true)]
async fn a_replacement_leaving_before_it_commits_keeps_the_old_program() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let (old, mut old_catalog) = publish_live::<()>(&origin, route());
	let mut old_audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
	let mut export = open_export(
		crate::source::resolved(&origin, "live").await,
		Duration::from_millis(500),
	)
	.await
	.unwrap();
	let mut replacement = None;
	let mut frames = Vec::new();
	for ms in (0..4000).step_by(20) {
		write_aac(&mut old_audio, ms);
		if ms == 1000 {
			let (new, mut catalog) = publish_live::<()>(&origin, route());
			let audio = aac_rendition(&mut new.broadcast().clone(), &mut catalog, "a.aac");
			let target = origin
				.consume()
				.follow("live", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let stream = crate::catalog::Consumer::new(&target, Default::default())
				.await
				.unwrap();
			export.source().priority(-1).unwrap();
			export.followed(&target, stream, Duration::from_secs(10)).unwrap();
			replacement = Some((new, catalog, audio));
		}
		if let Some((_, _, audio)) = replacement.as_mut() {
			write_aac(audio, 100_000 + ms);
		}
		// Before the replacement's clock acquires, a delay after its first frame.
		if ms == 1200 {
			let (new, catalog, audio) = replacement.take().unwrap();
			drop(audio);
			drop(catalog);
			drop(new);
		}
		tokio::task::yield_now().await;
		while let std::task::Poll::Ready(next) = export.poll_next(&kio::Waiter::noop()) {
			frames.push(next.unwrap().expect("A is still live"));
		}
		tokio::time::advance(Duration::from_millis(20)).await;
	}
	assert_eq!(
		old_audio.track().subscription().unwrap().ranges[0].priority,
		0,
		"a cancelled switch restores priority"
	);
	assert_eq!(export.discontinuity(), 0, "the replacement never went out");
	let pts = audio_pts(&frames);
	assert!(
		pts.last().is_some_and(|pts| *pts >= 63_000 * 90),
		"A plays on after the replacement left: {pts:?}"
	);
}

/// A newer route can arrive after B's first frame is held behind A's mux tail,
/// but before B actually goes out. That unselected frame must never use A's metadata.
#[tokio::test(start_paused = true)]
async fn a_newer_pending_identity_discards_the_unemitted_held_replacement() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let (a, mut a_catalog) = publish_live::<()>(&origin, route());
	let mut a_audio = aac_rendition(&mut a.broadcast().clone(), &mut a_catalog, "a.aac");
	let mut export = open_export(crate::source::resolved(&origin, "live").await, Duration::from_secs(3))
		.await
		.unwrap()
		.with_replay();
	for ms in (0..1000).step_by(20) {
		write_aac(&mut a_audio, ms);
	}
	let mut out = vec![export.next().await.unwrap().unwrap()];
	for ms in (1000..4000).step_by(20) {
		write_aac(&mut a_audio, ms);
		tokio::task::yield_now().await;
		if let std::task::Poll::Ready(Ok(Some(frame))) = export.poll_next(&kio::Waiter::noop()) {
			out.push(frame);
		}
	}
	let (b, mut b_catalog) = publish_live::<()>(&origin, route());
	let mut b_audio = aac_rendition(&mut b.broadcast().clone(), &mut b_catalog, "a.aac");
	for ms in (0..1000).step_by(20) {
		write_aac(&mut b_audio, 100_000 + ms);
	}
	let replacement = origin.consume().request("live", None).await.unwrap();
	let catalog = crate::catalog::Consumer::new(&replacement, Default::default())
		.await
		.unwrap();
	let mut export = export.follow(replacement, catalog).unwrap();
	while !export.holding_replacement() && export.discontinuity() == 0 {
		out.push(export.next().await.unwrap().expect("A still has its tail"));
	}
	assert!(export.holding_replacement(), "B must be held behind A's tail");
	let (c, mut c_catalog) = publish_live::<()>(&origin, route());
	let mut c_audio = aac_rendition(&mut c.broadcast().clone(), &mut c_catalog, "a.aac");
	for ms in (0..1000).step_by(20) {
		write_aac(&mut c_audio, 200_000 + ms);
	}
	let replacement = origin.consume().request("live", None).await.unwrap();
	let catalog = crate::catalog::Consumer::new(&replacement, Default::default())
		.await
		.unwrap();
	let mut export = export.follow(replacement, catalog).unwrap();
	let _finished = c_audio.finish().unwrap();
	c_catalog.finish().unwrap();
	let (rest, end) = drain_to_end(&mut export).await;
	out.extend(rest);
	end.unwrap();
	let pts = audio_pts(&out);
	assert!(
		pts.iter().all(|pts| *pts < 160_000 * 90 || *pts >= 260_000 * 90),
		"B leaked into A/C output: {pts:?}"
	);
	assert!(pts.iter().any(|pts| *pts >= 260_000 * 90), "C went out");
	assert_eq!(export.discontinuity(), 1, "B never became an emitted program");
}

/// A valid empty replacement ends only after the old leg's selected follow
/// window and already-buffered output, rather than cutting that output off.
#[tokio::test(start_paused = true)]
async fn an_empty_finished_replacement_drains_the_old_program() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let (old, mut catalog) = publish_live::<()>(&origin, route());
	let mut audio = aac_rendition(&mut old.broadcast().clone(), &mut catalog, "a.aac");
	let mut export = open_export(crate::source::resolved(&origin, "live").await, Duration::from_secs(3))
		.await
		.unwrap()
		.with_replay();
	for ms in (0..1000).step_by(20) {
		write_aac(&mut audio, ms);
	}
	let mut out = vec![export.next().await.unwrap().unwrap()];
	for ms in (1000..2000).step_by(20) {
		write_aac(&mut audio, ms);
	}
	if let std::task::Poll::Ready(Ok(Some(frame))) = export.poll_next(&kio::Waiter::noop()) {
		out.push(frame);
	}
	let (_new, mut empty) = publish_live::<()>(&origin, route());
	empty.finish().unwrap();
	let replacement = origin
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let stream = crate::catalog::Consumer::new(&replacement, Default::default())
		.await
		.unwrap();
	export
		.followed(&replacement, stream, Duration::from_millis(100))
		.unwrap();
	let (rest, end) = drain_to_end(&mut export).await;
	out.extend(rest);
	end.unwrap();
	assert!(
		audio_pts(&out).contains(&(61_980 * 90)),
		"the old buffered tail must go out"
	);
	assert!(
		pats(&out).iter().all(|(version, _)| *version == 0),
		"no program for the empty snapshot"
	);
}
