//! An identity that leaves and comes back, or is replaced by another.

use super::*;

/// The same identity back after every route went carries on in the same export, under the
/// program already announced: the PSI keeps its version and the PCR clock continues.
/// Both ways a broadcast ends, a clean finish and a drop, continue alike.
async fn same_identity_returns(finish: bool) {
	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let route = || moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0);

	let (broadcast, mut catalog) = publish_live::<()>(&origin, route());
	let mut track = aac_rendition(&mut broadcast.broadcast().clone(), &mut catalog, "a.aac");
	let mut export = open_export(crate::source::resolved(&origin, "live").await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	let start = kio::clock::now();
	for ms in (0..200).step_by(20) {
		write_aac(&mut track, ms);
	}
	let mut frames = drain_frames(&mut export).await;
	if finish {
		track.finish_in_place().unwrap();
		catalog.finish().unwrap();
	}
	drop((broadcast, catalog, track));
	let (rest, end) = drain_to_end(&mut export).await;
	frames.extend(rest);
	assert_eq!(end.is_ok(), finish, "a finish ends cleanly and a drop fails: {end:?}");

	// Back under the same identity a second later, its media as far on as the wall clock, its
	// catalog listing the track only in its second snapshot.
	kio::clock::sleep(Duration::from_secs(1)).await;
	let (broadcast, mut catalog) = publish_live::<()>(&origin, route());
	std::ops::DerefMut::deref_mut(&mut catalog.modify(None).unwrap());
	let back = origin
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let stream = crate::catalog::Consumer::new(&back, Default::default()).await.unwrap();
	let mut export = export.follow(back, stream).unwrap();
	frames.extend(drain_frames(&mut export).await);
	let mut track = aac_rendition(&mut broadcast.broadcast().clone(), &mut catalog, "a.aac");
	let resumed = start.elapsed().as_millis() as u64;
	for ms in (resumed..resumed + 200).step_by(20) {
		write_aac(&mut track, ms);
	}
	frames.extend(drain_frames(&mut export).await);
	let _finished = track.finish().unwrap();
	catalog.finish().unwrap();
	let (rest, end) = drain_to_end(&mut export).await;
	frames.extend(rest);
	end.unwrap();

	assert_eq!(pes_count(&frames), 20, "every frame of both spans went out");
	// The blocked reader skips obsolete clock slots after each gap in its reads.
	assert_skip_discontinuity(&frames, 2);
	assert_eq!(export.discontinuity(), 0);
	assert!(
		pats(&frames).iter().all(|&(version, _)| version == 0),
		"the PAT keeps its version"
	);
	assert!(
		pmts(&frames).iter().all(|(version, _)| *version == 0),
		"the PMT keeps its version"
	);
}

#[tokio::test(start_paused = true)]
async fn the_same_identity_continues_after_a_finish() {
	same_identity_returns(true).await;
}

#[tokio::test(start_paused = true)]
async fn the_same_identity_continues_after_a_drop() {
	same_identity_returns(false).await;
}

/// A returning route serves the same publisher's catalog and groups keyed by their times.
#[tokio::test(start_paused = true)]
async fn a_return_keeps_catalog_and_group_history() {
	let start = kio::clock::now();
	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let route = moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0);
	let (broadcast, mut catalog) = publish_live::<()>(&origin, route.clone());
	let mut track = aac_rendition(&mut broadcast.broadcast().clone(), &mut catalog, "a.aac");
	let mut groups = track.consume();
	let clock = catalog.snapshot().sync.clock;
	let source = crate::source::resolved(&origin, "live").await;
	let old = source.broadcast();
	let mut export = open_export(source, RECORDING_MAX_AGE).await.unwrap().with_replay();
	// Each group starts at its frame, in the track's microseconds.
	for ms in (0..200).step_by(20) {
		write_aac(&mut track, ms);
		assert_eq!(groups.recv_group().await.unwrap().unwrap().start, (60_000 + ms) * 1_000);
	}
	let mut frames = drain_frames(&mut export).await;
	assert_eq!(pes_count(&frames), 10);

	broadcast.withdraw();
	old.closed().await;
	tokio::time::advance(Duration::from_secs(1)).await;
	broadcast.announce().unwrap();
	assert_eq!(
		catalog.snapshot().sync.clock,
		clock,
		"a return must keep the catalog clock"
	);
	let back = origin
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	assert_eq!(back.info().identity.as_ref(), Some(&identity));
	assert!(!back.is_clone(&old), "the withdrawn front is replaced");
	let stream = crate::catalog::Consumer::new(&back, Default::default()).await.unwrap();
	let mut export = export.follow(back, stream).unwrap();
	let resumed = start.elapsed().as_millis() as u64;
	for ms in (resumed..resumed + 200).step_by(20) {
		write_aac(&mut track, ms);
		assert_eq!(groups.recv_group().await.unwrap().unwrap().start, (60_000 + ms) * 1_000);
	}
	let _finished = track.finish().unwrap();
	catalog.finish().unwrap();
	let (rest, end) = drain_to_end(&mut export).await;
	frames.extend(rest);
	end.expect("the publisher's final finish is clean");
	assert_eq!(pes_count(&frames), 20, "each span goes out exactly once");
	assert_skip_discontinuity(&frames, 1);
	assert_eq!(export.discontinuity(), 0);
	assert!(pats(&frames).iter().all(|&(version, _)| version == 0));
	assert!(pmts(&frames).iter().all(|(version, _)| *version == 0));
}

/// A switch onto an identity that is itself replaced before it builds its tables still
/// reaches the next program as a switch: its tables carry a new version, every PID's first
/// packet flags the break, and pacing sees a new generation.
#[tokio::test(start_paused = true)]
async fn a_switch_carries_through_an_identity_that_never_built_its_tables() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);

	let (old, mut old_catalog) = publish_live::<()>(&origin, route());
	let mut old_audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
	let mut export = open_export(crate::source::resolved(&origin, "live").await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	for ms in (0..200).step_by(20) {
		write_aac(&mut old_audio, ms);
	}
	let before = drain_frames(&mut export).await;
	assert!(!pats(&before).is_empty(), "the first program went out");

	// Switched to an identity whose catalog lists nothing, so it never builds its tables...
	let (_bare, _bare_catalog) = publish_live::<()>(&origin, route());
	let bare = origin.consume().request("live", None).await.unwrap();
	let stream = crate::catalog::Consumer::new(&bare, Default::default()).await.unwrap();
	let mut export = export.follow(bare, stream).unwrap();
	assert!(
		pats(&drain_frames(&mut export).await).is_empty(),
		"no tables for an empty catalog"
	);

	// ...and then to another.
	let (new, mut new_catalog) = publish_live::<()>(&origin, route());
	let mut new_audio = aac_rendition(&mut new.broadcast().clone(), &mut new_catalog, "b.aac");
	let replacement = origin.consume().request("live", None).await.unwrap();
	let stream = crate::catalog::Consumer::new(&replacement, Default::default())
		.await
		.unwrap();
	let mut export = export.follow(replacement, stream).unwrap();
	for ms in (0..200).step_by(20) {
		write_aac(&mut new_audio, ms);
	}
	let after = drain_frames(&mut export).await;
	assert!(!pats(&after).is_empty(), "the last program went out");
	assert!(
		pats(&after).iter().all(|&(version, _)| version >= 1),
		"the PAT reads as new: {:?}",
		pats(&after)
	);
	assert!(
		pmts(&after).iter().all(|(version, _)| *version >= 1),
		"the PMT reads as new"
	);
	assert_eq!(unflagged(&after), Vec::<u16>::new(), "every PID flags the break");
	assert!(export.discontinuity() >= 1, "pacing sees a new generation");
}

/// Following another identity is a full program switch, even while the old one stays up and
/// keeps writing: a new PMT version from the replacement's catalog, whatever its codecs and
/// tracks, every PID's first packet flagging the break, each stream starting on a keyframe,
/// and nothing of the old broadcast after it.
#[tokio::test(start_paused = true)]
async fn another_identity_is_a_full_program_switch() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);

	let (old, mut old_catalog) = publish_live::<()>(&origin, route());
	let mut old_audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
	let mut export = open_export(crate::source::resolved(&origin, "live").await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	for ms in (0..200).step_by(20) {
		write_aac(&mut old_audio, ms);
	}
	let before = drain_frames(&mut export).await;
	assert_eq!(
		pmts(&before).last().map(|(_, types)| types.clone()),
		Some(vec![StreamType::AdtsAac])
	);

	let (new, mut new_catalog) = publish_live::<()>(&origin, route());
	let mut video = h264_rendition(&mut new.broadcast().clone(), &mut new_catalog, "video.avc1");
	let mut new_audio = aac_rendition(&mut new.broadcast().clone(), &mut new_catalog, "b.aac");
	let replacement = origin.consume().request("live", None).await.unwrap();
	let stream = crate::catalog::Consumer::new(&replacement, Default::default())
		.await
		.unwrap();
	let mut export = export.follow(replacement, stream).unwrap();

	// The old identity carries on ten seconds ahead, where none of it may land.
	for ms in (10_000..10_200).step_by(20) {
		write_aac(&mut old_audio, ms);
	}
	for ms in (0..400).step_by(40) {
		write_h264(&mut video, ms);
	}
	for ms in (0..400).step_by(20) {
		write_aac(&mut new_audio, ms);
	}
	let mut after = drain_frames(&mut export).await;
	let _finished = video.finish().unwrap();
	let _finished = new_audio.finish().unwrap();
	new_catalog.finish().unwrap();
	let (rest, end) = drain_to_end(&mut export).await;
	after.extend(rest);
	end.unwrap();

	// Following keeps the previous program's clock tail until the new program
	// actually goes out. No old media remained here, so that prefix is PCR only.
	let switched = after
		.iter()
		.position(|frame| {
			frame
				.payload
				.as_chunks::<188>()
				.0
				.iter()
				.any(|packet| packet[1] & 0x1f == 0 && packet[2] == 0)
		})
		.expect("new PAT");
	assert!(
		after[..switched].iter().all(|frame| frame
			.payload
			.as_chunks::<188>()
			.0
			.iter()
			.all(|packet| packet[3] & 0x30 == 0x20)),
		"only the old clock tail precedes the program switch"
	);
	let after = after.split_off(switched);

	assert!(pats(&before).iter().all(|&(version, _)| version == 0));
	assert!(pmts(&before).iter().all(|(version, _)| *version == 0));
	assert!(!pats(&after).is_empty() && pats(&after).iter().all(|&(version, _)| version == 1));
	let tables = pmts(&after);
	assert!(!tables.is_empty());
	for (version, types) in tables {
		assert_eq!(version, 1, "the replacement's PMT is a new version");
		assert_eq!(types, [StreamType::AdtsAac, StreamType::H264]);
	}
	assert_eq!(
		unflagged(&after),
		Vec::<u16>::new(),
		"every PID's first packet flags the break"
	);
	assert_eq!(export.discontinuity(), 1, "a pacing caller sees the new clock");

	let bytes: Vec<u8> = after.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let (video_pts, audio_pts) = collect_pes_pts(&bytes);
	assert_eq!(
		video_pts.first(),
		Some(&(60_000 * 90)),
		"the video starts on its keyframe"
	);
	assert_eq!(video_pts.len(), 10);
	assert!(
		audio_pts.iter().all(|&pts| pts < 60_400 * 90),
		"nothing of the old broadcast after the break: {audio_pts:?}"
	);
}

/// A switch that keeps the transport stream ID but moves the PMT advances the PAT version,
/// or a demux caching the PAT by version keeps reading the old PMT PID.
#[tokio::test(start_paused = true)]
async fn a_switch_moving_the_pmt_advances_the_pat() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let publish = |pmt_pid: u16| {
		let (broadcast, mut catalog) = publish_live::<tscat::Ext>(&origin, route());
		let track = aac_rendition(&mut broadcast.broadcast().clone(), &mut catalog, "a.aac");
		catalog.modify(None).unwrap().ext.mpegts.program = Some(tscat::Program {
			transport_stream_id: 7,
			program_number: 1,
			pmt_pid,
		});
		(broadcast, catalog, track)
	};

	let (_old, _old_catalog, mut old_track) = publish(0x100);
	let mut export = open_ts(
		crate::source::resolved(&origin, "live").await,
		crate::catalog::CatalogFormat::Hang,
		RECORDING_MAX_AGE,
	)
	.await
	.unwrap()
	.with_replay();
	for ms in (0..200).step_by(20) {
		write_aac(&mut old_track, ms);
	}
	let before = drain_frames(&mut export).await;

	let (_new, mut new_catalog, mut new_track) = publish(0x200);
	let replacement = origin.consume().request("live", None).await.unwrap();
	let stream = crate::catalog::Consumer::new(&replacement, Default::default())
		.await
		.unwrap();
	let mut export = export.follow(replacement, stream).unwrap();
	for ms in (0..200).step_by(20) {
		write_aac(&mut new_track, ms);
	}
	let mut after = drain_frames(&mut export).await;
	let _finished = new_track.finish().unwrap();
	new_catalog.finish().unwrap();
	let (rest, end) = drain_to_end(&mut export).await;
	after.extend(rest);
	end.unwrap();

	assert!(!pats(&before).is_empty() && pats(&before).iter().all(|&pat| pat == (0, 0x100)));
	let after = pats(&after);
	assert!(!after.is_empty());
	assert!(after.iter().all(|&pat| pat == (1, 0x200)), "{after:?}");
}

/// Returns of one identity whose catalogs rename the track on its PID retire each one left
/// out once the next holds the PID: the export keeps one track however many returns come.
#[tokio::test(start_paused = true)]
async fn a_track_renamed_on_its_pid_across_returns_retires_the_one_before() {
	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let route = || moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0);
	let rendition = |broadcast: &mut moq_net::broadcast::Producer,
	                 catalog: &mut crate::catalog::Producer<tscat::Ext>,
	                 name: &str| {
		let track = aac_rendition(broadcast, catalog, name);
		catalog
			.modify(None)
			.unwrap()
			.ext
			.mpegts
			.tracks
			.insert(name.to_string(), tscat::Track::new(0x101));
		track
	};

	let (broadcast, mut catalog) = publish_live::<tscat::Ext>(&origin, route());
	let mut track = rendition(&mut broadcast.broadcast().clone(), &mut catalog, "0.aac");
	let source = crate::source::resolved(&origin, "live").await;
	let mut export = open_ts(source, crate::catalog::CatalogFormat::Hang, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	let start = kio::clock::now();
	for ms in (0..200).step_by(20) {
		write_aac(&mut track, ms);
	}
	drain_frames(&mut export).await;
	drop((broadcast, catalog, track));
	let _ = drain_to_end(&mut export).await;

	for round in 1..=4 {
		kio::clock::sleep(Duration::from_secs(1)).await;
		let (broadcast, mut catalog) = publish_live::<tscat::Ext>(&origin, route());
		let back = origin
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let stream = crate::catalog::Consumer::new(&back, Default::default()).await.unwrap();
		export = export.follow(back, stream).unwrap();
		drain_frames(&mut export).await;
		let mut track = rendition(
			&mut broadcast.broadcast().clone(),
			&mut catalog,
			&format!("{round}.aac"),
		);
		let resumed = start.elapsed().as_millis() as u64;
		for ms in (resumed..resumed + 200).step_by(20) {
			write_aac(&mut track, ms);
		}
		drain_frames(&mut export).await;
		drop((broadcast, catalog, track));
		let _ = drain_to_end(&mut export).await;
	}
	assert_eq!(export.tracks(), 1);
}

/// A track a same-identity return renames on its PID counts its silence from its own listing,
/// not from the last unit of the stale one before it, which retires only once it is listed.
#[tokio::test(start_paused = true)]
async fn a_track_renamed_on_its_pid_across_a_return_is_quiet_from_its_listing() {
	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let route = || moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0);
	let rendition = |broadcast: &mut moq_net::broadcast::Producer,
	                 catalog: &mut crate::catalog::Producer<tscat::Ext>,
	                 name: &str| {
		let track = aac_rendition(broadcast, catalog, name);
		catalog
			.modify(None)
			.unwrap()
			.ext
			.mpegts
			.tracks
			.insert(name.to_string(), tscat::Track::new(0x101));
		track
	};

	let (broadcast, mut catalog) = publish_live::<tscat::Ext>(&origin, route());
	let mut track = rendition(&mut broadcast.broadcast().clone(), &mut catalog, "0.aac");
	let source = crate::source::resolved(&origin, "live").await;
	let mut export = open_ts(source, crate::catalog::CatalogFormat::Hang, Duration::from_secs(1))
		.await
		.unwrap()
		.with_replay();
	let start = kio::clock::now();
	for ms in (0..200).step_by(20) {
		write_aac(&mut track, ms);
	}
	drain_frames(&mut export).await;
	drop((broadcast, catalog, track));
	let _ = drain_to_end(&mut export).await;
	let (before, _) = export.liveness(0x101);

	kio::clock::sleep(Duration::from_secs(10)).await;
	let (broadcast, mut catalog) = publish_live::<tscat::Ext>(&origin, route());
	let back = origin
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let stream = crate::catalog::Consumer::new(&back, Default::default()).await.unwrap();
	let mut export = export.follow(back, stream).unwrap();
	drain_frames(&mut export).await;
	let mut track = rendition(&mut broadcast.broadcast().clone(), &mut catalog, "1.aac");
	let resumed = start.elapsed().as_millis() as u64;
	let mut quiet = Vec::new();
	for ms in (resumed..resumed + 4000).step_by(20) {
		write_aac(&mut track, ms);
		poll_frames(&mut export);
		let (units, since) = export.liveness(0x101);
		if export.listed_on(0x101) == Some("1.aac") && units == before {
			quiet.push(since);
		}
		kio::clock::sleep(Duration::from_millis(20)).await;
	}
	assert!(!quiet.is_empty(), "the track was listed with none of its units out");
	assert!(
		quiet
			.iter()
			.all(|since| since.is_some_and(|since| since < Duration::from_secs(1))),
		"{quiet:?}"
	);
	drop((broadcast, catalog, track));
}

/// Before any PSI, no layout or failed reader should survive a same-identity return.
async fn cold_same_identity_return(pending: bool) {
	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let route = || moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0);
	let (old, mut old_catalog) = publish_live::<()>(&origin, route());
	let mut old_video = h264_rendition(&mut old.broadcast().clone(), &mut old_catalog, "v.avc1");
	let mut old_audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
	let mut export = open_export(crate::source::resolved(&origin, "live").await, Duration::from_secs(3))
		.await
		.unwrap()
		.with_replay();
	let mut prefix = Vec::new();
	let returned_identity = if pending {
		for ms in (0..400).step_by(40) {
			write_h264(&mut old_video, ms);
		}
		for ms in (0..400).step_by(20) {
			write_aac(&mut old_audio, ms);
		}
		prefix.push(export.next().await.unwrap().unwrap());
		let next_identity = moq_net::Identity::random();
		let (cold, mut catalog) = publish_live::<()>(
			&origin,
			moq_net::origin::RouteOptions::default().with_identity(next_identity.clone(), 0),
		);
		let video = h264_rendition(&mut cold.broadcast().clone(), &mut catalog, "v.avc1");
		let audio = aac_rendition(&mut cold.broadcast().clone(), &mut catalog, "a.aac");
		let _finished = video.finish().unwrap();
		let _finished = audio.finish().unwrap();
		catalog.finish().unwrap();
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
		export.followed(&target, stream, Duration::from_secs(10)).unwrap();
		if let std::task::Poll::Ready(Ok(Some(frame))) = export.poll_next(&kio::Waiter::noop()) {
			prefix.push(frame);
		}
		cold.withdraw();
		next_identity
	} else {
		let _finished = old_video.finish().unwrap();
		let _finished = old_audio.finish().unwrap();
		old_catalog.finish().unwrap();
		assert!(export.next().await.unwrap().is_none());
		old.withdraw();
		identity
	};
	let (back, mut catalog) = publish_live::<()>(
		&origin,
		moq_net::origin::RouteOptions::default().with_identity(returned_identity, 0),
	);
	let mut video = h264_rendition(&mut back.broadcast().clone(), &mut catalog, "v.avc1");
	let mut audio = aac_rendition(&mut back.broadcast().clone(), &mut catalog, "a.aac");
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
	let mut export = export.follow(target, stream).unwrap();
	for ms in (0..400).step_by(40) {
		write_h264(&mut video, ms);
	}
	for ms in (0..400).step_by(20) {
		write_aac(&mut audio, ms);
	}
	let _finished = video.finish().unwrap();
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	let (out, end) = drain_to_end(&mut export).await;
	end.unwrap();
	prefix.extend(out);
	let out = prefix;
	assert!(
		!audio_pts(&out).is_empty(),
		"the returned media goes out, pending={pending}"
	);
	assert!(
		pats(&out).iter().any(|(version, _)| *version == u8::from(pending)),
		"returned program went out"
	);
	assert_eq!(export.discontinuity(), u64::from(pending));
}

#[tokio::test(start_paused = true)]
async fn a_same_identity_return_before_psi_rebuilds_cold_readers() {
	cold_same_identity_return(false).await;
}

#[tokio::test(start_paused = true)]
async fn a_pending_same_identity_return_rebuilds_cold_readers() {
	cold_same_identity_return(true).await;
}
