//! A follower continuing an export across routes and replacements.

use super::*;

/// A custom stream need not carry a physical catalog track, and may be non-fused.
#[tokio::test(start_paused = true)]
async fn custom_selected_catalog_drives_export_and_follow() {
	use crate::catalog::{Stream, hang::Catalog};
	use std::task::Poll;

	struct Once {
		snapshot: Option<Catalog>,
		ended: bool,
	}
	impl Stream for Once {
		type Ext = ();

		fn poll_next(&mut self, _: &kio::Waiter) -> Poll<crate::Result<Option<moq_json::Timed<Catalog>>>> {
			assert!(!self.ended, "an ended catalog must not be polled again");
			let snapshot = self.snapshot.take();
			self.ended = snapshot.is_none();
			Poll::Ready(Ok(
				snapshot.map(|catalog| moq_json::Timed::new(catalog, moq_net::Timestamp::ZERO))
			))
		}
	}

	let origin = crate::source::produce_origin();
	let mut export: Option<Export<crate::catalog::Select<Once>>> = None;
	for payload in [b"first".as_slice(), b"next".as_slice()] {
		let broadcast = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
		let mut snapshot = Catalog::default();
		let mut producers = Vec::new();
		for (name, payload) in [("keep", payload), ("drop", b"unselected".as_slice())] {
			let track = broadcast
				.broadcast()
				.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.audio))
				.unwrap();
			let mut config = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
			config.description = Some(Bytes::from_static(&[0x11, 0x90]));
			config.container = Container::Legacy;
			snapshot.audio.renditions.insert(name.into(), config);
			let mut producer = Producer::new(track, HangWire::legacy(Kind::Data));
			producer
				.write(Frame {
					timestamp: Timestamp::ZERO,
					decode: None,
					duration: None,
					payload: Bytes::copy_from_slice(payload),
					keyframe: true,
				})
				.unwrap();
			let producer = producer.finish().unwrap();
			producers.push(producer);
		}
		let stream = Once {
			snapshot: Some(snapshot),
			ended: false,
		}
		.select(crate::select::Broadcast::default().audio(crate::select::Audio::default().name("keep")));
		let source = crate::source::resolved(&origin, "live").await;
		let mut current = match export.take() {
			None => Export::new(source, stream)
				.with_delay(crate::container::export::Delay::Fixed(RECORDING_MAX_AGE))
				.unwrap()
				.with_replay(),
			Some(previous) => previous.follow(source.broadcast(), stream).unwrap(),
		};
		let (frames, end) = drain_to_end(&mut current).await;
		end.unwrap();
		let bytes: Vec<u8> = frames.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
		assert_packet_aligned(&bytes);
		let mut packets = TsPacketReader::new(Cursor::new(&bytes));
		let mut pmt = false;
		while let Some(packet) = packets.read_ts_packet().unwrap() {
			if let Some(TsPayload::Pmt(program)) = packet.payload {
				pmt = true;
				assert_eq!(program.es_info.len(), 1);
			}
		}
		assert!(pmt);
		let mut pes = PesPacketReader::new(TsPacketReader::new(Cursor::new(&bytes)));
		let packet = pes.read_pes_packet().unwrap().unwrap();
		assert_eq!(&packet.data[7..], payload);
		assert!(pes.read_pes_packet().unwrap().is_none());
		assert!(current.next().await.unwrap().is_none());
		export = Some(current);
		drop((broadcast, producers));
	}
}

/// A follower built after EOF keeps an explicit non-default encoding without keeping its reader.
#[tokio::test(start_paused = true)]
async fn a_follower_keeps_msf_after_catalog_eof() {
	use crate::catalog::CatalogFormat;
	use std::task::Poll;

	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let publish = || {
		let options = moq_net::origin::RouteOptions::hidden().with_identity(identity.clone(), 0);
		let broadcast = origin.route("live", options).unwrap();
		let track = broadcast
			.broadcast()
			.create_track(moq_msf::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap();
		let msf = moq_msf::Catalog::<()>::new(Vec::new()).to_json().unwrap();
		let mut group = Lazy::new(&track);
		group.write_frame(moq_net::Timestamp::ZERO, msf).unwrap();
		group.finish().unwrap();
		broadcast.announce().unwrap();
		(broadcast, track)
	};
	let (broadcast, mut track) = publish();
	drop(track.clone().finish().unwrap());
	let source = crate::source::resolved(&origin, "live").await;
	let stream = source.catalog::<()>(CatalogFormat::Msf).await.unwrap();
	let mut export = Export::new(source, stream);
	assert!(export.next().await.unwrap().is_none());
	assert_eq!(export.catalog_format(), CatalogFormat::Msf);
	// The routed subscription is released when the origin driver observes the local drop.
	kio::clock::timeout(Duration::from_secs(1), async {
		while track.subscription().is_some() {
			track.subscription_changed().await.unwrap();
		}
	})
	.await
	.expect("EOF must release the first MSF reader");
	drop((broadcast, track));
	let mut follower = super::super::Follower::new(export)
		.unwrap()
		.with_follow(Duration::from_secs(1));
	let (broadcast, track) = publish();
	// Only the MSF catalog exists, so falling back to the default encoding cannot subscribe.
	kio::clock::timeout(
		Duration::from_secs(1),
		kio::wait(|waiter| {
			if let Poll::Ready(Err(err)) = follower.poll_next(waiter) {
				panic!("MSF return failed: {err:?}");
			}
			if track.subscription().is_some() {
				Poll::Ready(())
			} else {
				Poll::Pending
			}
		}),
	)
	.await
	.expect("MSF catalog resubscribed");
	assert_eq!(follower.export().catalog_format(), CatalogFormat::Msf);
	let track = track.finish().unwrap();
	drop((follower, broadcast, track));
}

/// A failure whose cause is not the publisher leaving is the export's own: the follower fails at
/// once on it, however long the follow.
#[test]
fn a_follower_fails_at_once_on_its_own_failure() {
	let causes = [
		moq_net::Error::MalformedTrack,
		moq_net::Error::Stream(moq_net::StreamError::NotFound),
		moq_net::Error::Stream(moq_net::StreamError::MalformedTrack),
	];
	for cause in causes {
		assert!(
			!super::super::follower::left(&crate::Error::Moq(cause.clone())),
			"{cause}"
		);
	}
}

/// A track that failed to deliver, as `retry` answers, says the publisher left even with the
/// broadcast still announced: a lost route, an ended session, a cancel, or a going away.
/// moq-transport's PUBLISH_DONE has no code for a lost route, so a relay's copy reads there as an
/// unregistered one.
#[test]
fn a_lost_route_says_the_publisher_left() {
	let causes = [
		moq_net::Error::Stream(moq_net::StreamError::Unroutable),
		moq_net::Error::Stream(moq_net::StreamError::Unroutable),
		moq_net::Error::Session(moq_net::SessionError::Cancel),
		moq_net::Error::Stream(moq_net::StreamError::Cancel),
		moq_net::Error::GoingAway,
		moq_net::Error::Stream(moq_net::StreamError::Internal),
		moq_net::Error::Stream(moq_net::StreamError::GoingAway),
		moq_net::Error::Remote(0),
		moq_net::Error::Dropped,
	];
	for cause in causes {
		assert!(
			super::super::follower::left(&crate::Error::Moq(cause.clone())),
			"{cause}"
		);
	}
}

/// A replacement arriving as the follow runs out still has time to answer for its catalog: the
/// stitch carries on into one that answers past the follow.
#[tokio::test(start_paused = true)]
async fn a_follower_awaits_a_replacement_catalog_past_the_follow() {
	let origin = crate::source::produce_origin();
	let first = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let follow = Duration::from_secs(10);
	let mut follower = follower(&origin).await.with_follow(follow).with_stitch(true);
	finish(first);
	assert!(waits(&mut follower, Duration::from_secs(8)).await, "following");

	let (second, unanswered) = publish_silent(&origin);
	assert!(
		waits(&mut follower, Duration::from_secs(4)).await,
		"awaiting the replacement's catalog past the follow"
	);

	let mut catalog = crate::catalog::Producer::<()>::new(&mut second.broadcast().clone(), Default::default()).unwrap();
	std::ops::DerefMut::deref_mut(&mut catalog.modify(catalog.next_timestamp()).unwrap());
	assert!(waits(&mut follower, Duration::from_secs(4)).await, "switched");
	assert!(follower.export().cataloged(), "the replacement served its catalog");
	finish((second, catalog));
	drop(unanswered);
	let end = kio::clock::timeout(follow * 2, follower.next())
		.await
		.expect("the replacement's end ends the export");
	assert!(matches!(end, Ok(None)), "{end:?}");
}

/// A replacement that refuses its catalog while still announced is no return: the follower
/// keeps following, and follows the next identity to serve.
#[tokio::test(start_paused = true)]
async fn a_follower_keeps_following_through_a_refused_return() {
	let origin = crate::source::produce_origin();
	let first = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let follow = Duration::from_secs(10);
	let mut follower = follower(&origin).await.with_follow(follow).with_stitch(true);
	let start = kio::clock::now();
	finish(first);
	assert!(waits(&mut follower, Duration::from_secs(1)).await, "following");

	// Replaced, but the replacement refuses its catalog request.
	let refusing = publish_refusing(&origin, &moq_net::Identity::random());
	assert!(
		waits(&mut follower, Duration::from_secs(2)).await,
		"the refusal keeps it following"
	);
	refusing.abort();

	let mut second = publish_bare(&origin, Some(&moq_net::Identity::random()));
	std::ops::DerefMut::deref_mut(&mut second.1.modify(second.1.next_timestamp()).unwrap());
	assert!(
		waits(&mut follower, Duration::from_secs(1)).await,
		"following the next replacement"
	);
	assert!(follower.export().cataloged(), "the replacement served its catalog");
	finish(second);
	let end = follower.next().await;
	assert!(matches!(end, Ok(None)), "the replacement's clean end: {end:?}");
	assert_eq!(start.elapsed(), Duration::from_secs(4) + follow);
}

/// A stitch whose replacement goes before it resolves is no switch yet: the export stays on
/// its own identity and follows the next replacement instead.
#[tokio::test(start_paused = true)]
async fn a_follower_stitches_onto_the_next_replacement_when_one_goes_before_it_resolves() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let first = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let mut follower = follower(&origin)
		.await
		.with_stitch(true)
		.with_follow(Duration::from_secs(10));

	// Replaced, but the replacement's catalog request is never answered before it goes.
	let second = origin.route("live", route()).unwrap();
	let unanswered = second.broadcast().requests();
	assert!(
		waits(&mut follower, Duration::from_secs(1)).await,
		"resolving the replacement"
	);
	drop((second, unanswered));
	let mut third = publish_bare(&origin, Some(&moq_net::Identity::random()));
	std::ops::DerefMut::deref_mut(&mut third.1.modify(third.1.next_timestamp()).unwrap());
	assert!(
		waits(&mut follower, Duration::from_secs(1)).await,
		"following the next replacement"
	);
	assert!(follower.export().cataloged(), "the replacement served its catalog");

	// Once the first identity is gone too, the third one's end ends the export.
	finish(first);
	finish(third);
	let end = kio::clock::timeout(Duration::from_secs(10), follower.next())
		.await
		.expect("the third identity's end ends the export");
	assert!(matches!(end, Ok(None)), "{end:?}");
}

/// A replay reaches back the whole delay, which a relay holds each group for. A live export joins at
/// the edge alone, so no backlog it would skip crowds out the newest group, then holds the
/// subscription at the group it started on, so a relay drops none it could still play.
#[tokio::test(start_paused = true)]
async fn a_subscription_states_the_whole_delay() {
	for replay in [false, true] {
		let origin = crate::source::produce_origin();
		let (live, mut catalog) = publish_bare(&origin, None);
		let mut audio = aac_rendition(&mut live.broadcast().clone(), &mut catalog, "a.aac");
		write_aac(&mut audio, 0);
		let delay = Duration::from_secs(2);
		let export = open_export(crate::source::resolved(&origin, "live").await, delay)
			.await
			.unwrap();
		let mut export = match replay {
			true => export.with_replay(),
			false => export,
		};
		let _ = kio::clock::timeout(Duration::from_secs(1), export.next()).await;
		let subscription = audio.track().subscription().unwrap();
		let start = match replay {
			true => moq_net::track::Start::Live {
				min: None,
				max: Some(delay),
			},
			false => moq_net::track::Start::Time(audio.track().largest().unwrap().group),
		};
		assert_eq!(
			subscription.ranges,
			[moq_net::track::Range::from(start).with_order(moq_net::track::Order::Descending)],
			"replay: {replay}"
		);
		drop((live, catalog));
	}
}

/// A program that ends while stitching, then returns after the unresolved replacement goes,
/// resumes at normal priority.
#[tokio::test(start_paused = true)]
async fn a_return_after_an_abandoned_switch_restores_priority() {
	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let (old, mut old_catalog) = publish_bare(&origin, Some(&identity));
	let mut old_audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
	write_aac(&mut old_audio, 0);
	let export = open_export(
		crate::source::resolved(&origin, "live").await,
		Duration::from_millis(500),
	)
	.await
	.unwrap()
	.with_replay();
	let mut follower = super::super::Follower::new(export)
		.unwrap()
		.with_follow(Duration::from_secs(10))
		.with_stitch(true);
	assert!(
		follower.next().await.unwrap().is_some(),
		"the old program emitted media"
	);
	pump(&mut follower).await;

	// Replaced, but the replacement's catalog request is never answered.
	let replacement = origin
		.route(
			"live",
			moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0),
		)
		.unwrap();
	let unanswered = replacement.broadcast().requests();
	pump(&mut follower).await;
	assert_eq!(
		old_audio.track().subscription().unwrap().ranges[0].priority,
		-1,
		"the old program yields while acquiring"
	);

	// The old program ends mid-switch. The replacement goes without serving its catalog,
	// allowing the older identity to serve again.
	let _finished = old_audio.finish().unwrap();
	finish((old, old_catalog));
	pump(&mut follower).await;
	drop((replacement, unanswered));
	let (back, mut back_catalog) = publish_bare(&origin, Some(&identity));
	let mut back_audio = aac_rendition(&mut back.broadcast().clone(), &mut back_catalog, "a.aac");
	write_aac(&mut back_audio, 1000);
	pump(&mut follower).await;
	assert_eq!(
		back_audio.track().subscription().unwrap().ranges[0].priority,
		0,
		"the resumed program keeps normal priority"
	);
	drop((back, back_catalog));

	/// Drive the follower for a second, well within the follow.
	async fn pump(follower: &mut super::super::Follower) {
		let until = kio::clock::now().saturating_add(Duration::from_secs(1));
		while let Ok(next) = kio::clock::timeout_at(until, follower.next()).await {
			assert!(next.unwrap().is_some(), "the follower keeps waiting");
		}
	}
}

/// A track that lost its route is the publisher leaving, so the return that follows is carried
/// on into.
#[tokio::test(start_paused = true)]
async fn a_follower_follows_a_return_after_a_lost_route() {
	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let (broadcast, mut catalog) = publish_bare(&origin, Some(&identity));
	let track = aac_rendition(&mut broadcast.broadcast().clone(), &mut catalog, "a.aac");
	let mut follower = follower(&origin).await.with_follow(Duration::from_secs(10));
	assert!(waits(&mut follower, Duration::from_secs(1)).await, "nothing to mux yet");

	drop(track);
	drop(catalog);
	drop(broadcast);
	let (broadcast, mut catalog) = publish_bare(&origin, Some(&identity));
	let track = aac_rendition(&mut broadcast.broadcast().clone(), &mut catalog, "a.aac");
	assert!(
		waits(&mut follower, Duration::from_secs(3)).await,
		"carried on into the return"
	);
	assert!(follower.export().cataloged(), "the return served its catalog");

	let _finished = track.finish().unwrap();
	finish((broadcast, catalog));
	let end = follower.next().await;
	assert!(matches!(end, Ok(None)), "{end:?}");
}

/// A route covering the path that refuses its catalog, as a parent's does, does not serve the
/// path: a stitch keeps the running export on its own identity until another serves a catalog.
#[tokio::test(start_paused = true)]
async fn a_follower_keeps_a_running_stitch_through_a_route_that_refuses_its_catalog() {
	let origin = crate::source::produce_origin();
	let first = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let mut follower = follower(&origin).await.with_stitch(true);

	let refusing = publish_refusing(&origin, &moq_net::Identity::random());
	assert!(
		waits(&mut follower, Duration::from_secs(10)).await,
		"the refusal leaves the export running"
	);

	let identity = moq_net::Identity::random();
	let mut second = publish_bare(&origin, Some(&identity));
	std::ops::DerefMut::deref_mut(&mut second.1.modify(second.1.next_timestamp()).unwrap());
	assert!(waits(&mut follower, Duration::from_secs(1)).await, "switched");
	assert_eq!(
		super::super::follower::sealed::Followed::identity(follower.export()),
		Some(&identity)
	);

	refusing.abort();
	finish(first);
	finish(second);
	let end = kio::clock::timeout(Duration::from_secs(10), follower.next())
		.await
		.expect("the replacement's end ends the export");
	assert!(matches!(end, Ok(None)), "{end:?}");
}

/// A stitch plays out everything it buffered when its route goes and only one that refuses its
/// catalog is left covering the path, then ends cleanly.
#[tokio::test(start_paused = true)]
async fn a_follower_drains_under_a_route_that_refuses_its_catalog() {
	let mut drained = Vec::new();
	for covered in [false, true] {
		let origin = crate::source::produce_origin();
		let (live, mut catalog) = publish_bare(&origin, Some(&moq_net::Identity::random()));
		let mut audio = aac_rendition(&mut live.broadcast().clone(), &mut catalog, "a.aac");
		for ms in (0..1000).step_by(20) {
			write_aac(&mut audio, ms);
		}
		let export = open_export(crate::source::resolved(&origin, "live").await, Duration::from_secs(2))
			.await
			.unwrap()
			.with_replay();
		let mut follower = super::super::Follower::new(export).unwrap().with_stitch(true);
		let mut out = vec![follower.next().await.unwrap().expect("the first frame").payload];

		let _finished = audio.finish().unwrap();
		finish((live, catalog));
		let _parent = covered.then(|| publish_refusing(&origin, &moq_net::Identity::random()));
		let (rest, end) = drain_follower(&mut follower).await;
		assert!(matches!(end, Some(Ok(()))), "covered {covered}: {end:?}");
		assert!(!rest.is_empty(), "media was still buffered when the route went");
		out.extend(rest.into_iter().map(|frame| frame.payload));
		drained.push(out.concat());
	}
	assert_eq!(drained[0], drained[1], "the covering route costs no media");
}

/// An export whose route went before the follower was built has already lost it, so the same
/// identity announcing again is a return to follow.
#[tokio::test(start_paused = true)]
async fn a_follower_built_after_its_route_went_follows_the_return() {
	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let first = publish_bare(&origin, Some(&identity));
	let export = open_export(
		crate::source::resolved(&origin, "live").await,
		std::time::Duration::ZERO,
	)
	.await
	.unwrap();
	let start = kio::clock::now();
	finish(first);
	kio::clock::sleep(Duration::from_secs(1)).await;

	let follow = Duration::from_secs(10);
	let mut follower = super::super::Follower::new(export).unwrap().with_follow(follow);
	assert!(waits(&mut follower, Duration::from_secs(2)).await, "following");
	let mut second = publish_bare(&origin, Some(&identity));
	std::ops::DerefMut::deref_mut(&mut second.1.modify(second.1.next_timestamp()).unwrap());
	assert!(waits(&mut follower, Duration::from_secs(1)).await, "carried on");
	assert!(follower.export().cataloged(), "the return served its catalog");

	// Carried on into the return, so its end starts the follow over.
	finish(second);
	let end = follower.next().await;
	assert!(matches!(end, Ok(None)), "{end:?}");
	assert_eq!(start.elapsed(), Duration::from_secs(4) + follow);
}

/// The same identity coming back within the follow carries the export on: when it ends
/// again, the follow starts over from there.
#[tokio::test(start_paused = true)]
async fn a_follower_continues_on_the_same_identity_returning() {
	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let first = publish_bare(&origin, Some(&identity));
	let follow = Duration::from_secs(10);
	let mut follower = follower(&origin).await.with_follow(follow);
	let start = kio::clock::now();
	finish(first);
	assert!(waits(&mut follower, Duration::from_secs(2)).await, "following");

	let mut second = publish_bare(&origin, Some(&identity));
	std::ops::DerefMut::deref_mut(&mut second.1.modify(second.1.next_timestamp()).unwrap());
	assert!(waits(&mut follower, Duration::from_secs(1)).await, "carried on");
	assert!(follower.export().cataloged(), "the return served its catalog");
	finish(second);
	let end = follower.next().await.unwrap();
	assert!(end.is_none());
	assert_eq!(start.elapsed(), Duration::from_secs(3) + follow);
}

/// The route going and another of the same identity taking over after a gap that ended the
/// export's request, with the follower unpolled across it, is its own identity returning: the
/// export carries on through the new route under the program already announced, flagging
/// the PCR only if the schedule skips empty slots.
#[tokio::test(start_paused = true)]
async fn a_follower_continues_through_a_same_identity_handoff_after_a_gap() {
	let origin = crate::source::produce_origin();
	let identity = moq_net::Identity::random();
	let route = moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0);
	let exact = origin.route("pool/job", route.clone()).unwrap();
	let mut catalog = crate::catalog::Producer::<()>::new(&mut exact.broadcast().clone(), Default::default()).unwrap();
	let mut track = aac_rendition(&mut exact.broadcast().clone(), &mut catalog, "a.aac");
	let source = crate::source::resolved(&origin, "pool/job").await;
	let export = open_export(source, RECORDING_MAX_AGE).await.unwrap().with_replay();
	let mut follower = super::super::Follower::new(export)
		.unwrap()
		.with_follow(Duration::from_secs(10));
	let start = kio::clock::now();
	for ms in (0..200).step_by(20) {
		write_aac(&mut track, ms);
	}
	let (mut frames, end) = drain_follower(&mut follower).await;
	assert!(end.is_none(), "still exporting: {end:?}");

	// Left unpolled across the handoff, and long enough for the first route's retraction to
	// end the export's request before the second arrives.
	drop(track);
	drop(catalog);
	drop(exact);
	kio::clock::sleep(Duration::from_secs(1)).await;
	let hidden = moq_net::origin::RouteOptions::hidden().with_identity(identity.clone(), 0);
	let served = origin.route("pool/job", hidden).unwrap();
	let mut catalog = crate::catalog::Producer::<()>::new(&mut served.broadcast().clone(), Default::default()).unwrap();
	let mut track = aac_rendition(&mut served.broadcast().clone(), &mut catalog, "a.aac");
	served.announce().unwrap();
	let resumed = start.elapsed().as_millis() as u64;
	for ms in (resumed..resumed + 200).step_by(20) {
		write_aac(&mut track, ms);
	}
	let _finished = track.finish().unwrap();
	catalog.finish().unwrap();
	let (rest, end) = drain_follower(&mut follower).await;
	frames.extend(rest);
	assert!(
		matches!(end, Some(Ok(()))),
		"the second route's broadcast ends the export: {end:?}"
	);

	assert_eq!(pes_count(&frames), 20, "every frame of both routes went out");
	assert_skip_discontinuity(&frames, 1);
	assert_eq!(follower.export().discontinuity(), 0);
	assert!(
		pats(&frames).iter().all(|&(version, _)| version == 0),
		"the PAT keeps its version"
	);
	assert!(
		pmts(&frames).iter().all(|(version, _)| *version == 0),
		"the PMT keeps its version"
	);
}

/// The same identity leaving partway into a group and returning while what the export buffered
/// still waits out the delay, republishing that group from its start as a publisher's cache
/// serves it again: the follower carries on into the return before the buffer runs dry, and the
/// track reads on right after the last frame it took. The output matches an export the route
/// never left: every frame once, in order, none late, and no break in the timeline.
#[tokio::test(start_paused = true)]
async fn a_follower_carries_on_into_a_return_while_it_plays_out() {
	/// Twenty AAC frames 20 ms apart in groups of ten, through a 500 ms delay, the route going
	/// after the first `leave` and the same identity serving again 100 ms later, from the start of
	/// the group it went in.
	async fn export(leave: Option<u64>) -> (Vec<u64>, u64, u64) {
		let origin = crate::source::produce_origin();
		let route = moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
		let write = |track: &mut Producer<HangWire>, frame: u64| {
			track
				.write(Frame {
					timestamp: Timestamp::from_millis(60_000 + frame * 20).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
					keyframe: frame.is_multiple_of(10),
				})
				.unwrap();
		};
		let (mut route_held, mut catalog) = publish_live::<()>(&origin, route.clone());
		let mut track = aac_rendition(&mut route_held.broadcast().clone(), &mut catalog, "a.aac");
		let source = crate::source::resolved(&origin, "live").await;
		let export = open_export(source, Duration::from_millis(500)).await.unwrap();
		let mut follower = super::super::Follower::new(export)
			.unwrap()
			.with_follow(Duration::from_secs(10));
		let drain = tokio::spawn(async move {
			let (frames, end) = drain_follower(&mut follower).await;
			assert!(matches!(end, Some(Ok(()))), "the return's finish ends it: {end:?}");
			(
				audio_pts(&frames),
				follower.export().dropped(),
				follower.export().discontinuity(),
			)
		});
		for frame in 0..20 {
			if Some(frame) == leave {
				drop(track);
				drop(catalog);
				drop(route_held);
				kio::clock::sleep(Duration::from_millis(100)).await;
				(route_held, catalog) = publish_live::<()>(&origin, route.clone());
				track = aac_rendition(&mut route_held.broadcast().clone(), &mut catalog, "a.aac");
				for again in frame / 10 * 10..frame {
					write(&mut track, again);
				}
			}
			write(&mut track, frame);
			kio::clock::sleep(Duration::from_millis(20)).await;
		}
		let _finished = track.finish().unwrap();
		catalog.finish().unwrap();
		let out = drain.await.unwrap();
		drop(route_held);
		out
	}

	let (pts, dropped, discontinuity) = export(Some(14)).await;
	let (expected, ..) = export(None).await;
	assert_eq!(expected.len(), 20, "every frame goes out once: {expected:?}");
	assert_eq!(pts, expected, "the return carries on exactly where the route went");
	assert_eq!((dropped, discontinuity), (0, 0), "none late, no break");
}
