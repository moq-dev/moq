use super::*;
use crate::{
	catalog::hang::Wire,
	container::{Frame, Kind},
	report::Reports,
};
use hang::catalog::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};
use moq_net::Timestamp;

#[test]
fn results_preserve_unwind_safety() {
	fn safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	safe::<Config>();
	safe::<Report>();
	safe::<Publisher>();
}

fn player() -> Config {
	Config::new(
		|config| {
			if matches!(config.codec, VideoCodec::H264(_)) {
				vec!["avc"]
			} else {
				vec![]
			}
		},
		|_| vec!["opus"],
	)
}

#[derive(PartialEq)]
enum Case {
	Clean,
	Live,
	Stale,
	Unhealthy,
	NoStats,
	Unsupported,
	Silent,
	Paused,
	LateAudio,
	Disabled,
	Gap,
	Skew,
	Jump,
}

async fn run(case: Case) -> Report {
	let origin = crate::source::produce_origin();
	let route = origin.route("live", Default::default()).unwrap();
	let mut broadcast = route.broadcast().clone();
	let reports = Reports::default();
	let ingest = crate::Ingest {
		report: (case != Case::NoStats).then(|| reports.clone()),
		..Default::default()
	};
	let mut catalog = catalog::Producer::new(&mut broadcast, ingest.catalog()).unwrap();
	let codec = if case == Case::Unsupported {
		VideoCodec::Unknown("future".into())
	} else {
		"avc3.42001e".parse().unwrap()
	};
	let mut video = VideoConfig::new(codec);
	video.container = hang::catalog::Container::Legacy;
	let mut audio = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	audio.container = hang::catalog::Container::Legacy;
	audio.enabled = case != Case::LateAudio;
	let mut video = catalog
		.video(
			broadcast.create_track("v", catalog.track_info(0)).unwrap(),
			Wire::legacy(Kind::Video),
			video,
		)
		.unwrap();
	let mut audio = catalog
		.audio(
			broadcast.create_track("a", catalog.track_info(0)).unwrap(),
			Wire::legacy(Kind::Audio),
			audio,
		)
		.unwrap();
	let config = Config {
		window: if case == Case::Stale {
			Duration::from_secs(8)
		} else {
			Duration::from_secs(3)
		},
		..player()
	};
	let resolved = origin.consume().request("live", None).await.unwrap();
	let check = config.check(origin.consume(), resolved);
	let publish = async {
		for (i, mut demand) in [video.demand(), audio.demand()].into_iter().enumerate() {
			if i == 1 && case == Case::LateAudio {
				clock::sleep(Duration::from_millis(100)).await;
				let mut config = audio.modify().unwrap();
				config.enabled = true;
				config.commit().unwrap();
			}
			while !demand.wanted() {
				demand.wanted_changed().await.unwrap();
			}
		}
		let mut transport = stats::Transport::default();
		transport.rtt = Some(if case == Case::Unhealthy {
			Duration::from_secs(1)
		} else {
			Duration::from_millis(20)
		});
		reports.update(transport.clone());
		clock::sleep(Duration::from_millis(50)).await;
		for i in 0u64..6 {
			let at = |extra: u64| Timestamp::from_millis(i * 20 + extra).unwrap();
			let sync = i % 3 == 0;
			if case != Case::Silent {
				// Non-IDR H.264 slices even at group starts, as with intra refresh.
				let payload = bytes::Bytes::from_static(&[0, 0, 1, 0x41, 0x80]);
				let jump = if (case == Case::Jump && i >= 2) || (case == Case::Gap && i >= 3) {
					2000
				} else {
					0
				};
				if case == Case::Gap && i == 3 {
					video.cut(None).unwrap();
					let track = video.track();
					let from = track.largest().unwrap().group + 1;
					let to = crate::start::key(track, at(jump)).unwrap();
					track.requests().drop_groups(from..to).unwrap();
				}
				video.write(Frame::new(at(jump), payload).with_keyframe(sync)).unwrap();
			}
			let skew = if matches!(case, Case::Skew | Case::LateAudio) {
				500
			} else {
				0
			};
			audio
				.write(Frame::new(at(skew), bytes::Bytes::from_static(&[248, 0])).with_keyframe(sync))
				.unwrap();
			clock::sleep(Duration::from_millis(20)).await;
		}
		if case == Case::Paused {
			audio.discontinuity().unwrap();
			video
				.write(
					Frame::new(Timestamp::from_millis(600).unwrap(), bytes::Bytes::from_static(b"v"))
						.with_keyframe(true),
				)
				.unwrap();
		}
		reports.update(transport);
		if case == Case::Disabled {
			drop(audio.finish().unwrap());
			let mut config = video.modify().unwrap();
			config.enabled = false;
			config.commit().unwrap();
		} else if case == Case::Clean {
			drop(video.finish().unwrap());
			clock::sleep(Duration::from_millis(10)).await;
			drop(audio.finish().unwrap());
			clock::sleep(Duration::from_millis(10)).await;
			catalog.finish().unwrap();
			route.withdraw();
			std::future::pending::<()>().await;
		}
		std::future::pending::<()>().await;
	};
	tokio::select! {
		report = check => report,
		() = publish => unreachable!(),
	}
}

#[tokio::test(start_paused = true)]
async fn rust_reporter_and_clean_unannounce() {
	let report = run(Case::Clean).await;
	assert!(report.failures.is_empty(), "{report:#?}");
	assert_eq!(report.unannounce, Unannounce::Clean);
	assert_eq!(report.publisher.verdict, health::Verdict::Healthy);
	assert_eq!(report.publisher.samples.len(), 2);
	assert_eq!(report.publisher.samples[1].renditions["v"].frames, 6);
	assert_eq!(report.skew_us, Some(0));
	assert!(report.catalog_valid);
	assert_eq!(report.renditions["a"].bitrate_bps, Some(800.0));
	assert_eq!(report.renditions["v"].bitrate_bps, Some(2000.0));
}

#[tokio::test(start_paused = true)]
async fn disabling_the_last_rendition_invalidates_earlier_measurements() {
	let report = run(Case::Disabled).await;
	assert_eq!(report.unannounce, Unannounce::NotObserved);
	assert!(report.catalog_valid);
	assert!(report.renditions.is_empty(), "{report:#?}");
	assert_eq!(report.skew_us, None);
	let [failure] = report.failures.as_slice() else {
		panic!("{report:#?}");
	};
	assert_eq!(failure.layer, Layer::Catalog);
	assert_eq!(failure.rendition, None);
}

#[tokio::test(start_paused = true)]
async fn a_replacement_starts_fresh_under_the_same_rendition_id() {
	use crate::container::test_util::{Moving, marked_frame};

	let mut moving = Moving::new();
	let source = moving.source().await;
	let check = player().check(source.origin().clone(), source.broadcast());
	let publish = async {
		let mut demand = moving.a.demand();
		while !demand.wanted() {
			demand.wanted_changed().await.unwrap();
		}
		moving.a.write(marked_frame(0, 1)).unwrap();
		moving.a.write(marked_frame(60, 1)).unwrap();
		let _finished = moving.a.finish().unwrap();
		clock::sleep(Duration::from_millis(50)).await;
		let replacement = Moving::config("b", None, Moving::MAIN_SPS);
		moving
			.catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(Moving::RENDITION.into(), replacement);
		moving.b.write(marked_frame(90, 2)).unwrap();
		std::future::pending::<()>().await;
	};
	let report = tokio::select! {report = check => report, () = publish => unreachable!()};
	assert!(report.failures.is_empty(), "{report:#?}");
	let video = &report.renditions[Moving::RENDITION];
	assert_eq!(video.track, "b");
	assert_eq!(video.frames, 1);
	assert_eq!(video.first_us, Some(3_000_000));
}

#[tokio::test(start_paused = true)]
async fn intra_refresh_outlives_window() {
	let report = run(Case::Live).await;
	assert!(report.failures.is_empty(), "{report:#?}");
	assert_eq!(report.elapsed_us, 3_000_000);
	assert_eq!(report.unannounce, Unannounce::NotObserved);
	assert_eq!(report.publisher.verdict, health::Verdict::Healthy);
	let video = &report.renditions["v"];
	assert_eq!(video.first_sync_us, Some(50_000));
	assert_eq!(video.sync_points, 2);
	assert_eq!(video.sync_interval_us, Some(60_000));
	assert_eq!(video.fps, Some(50.0));
}

#[tokio::test(start_paused = true)]
async fn media_without_stats() {
	let report = run(Case::NoStats).await;
	assert!(report.failures.is_empty(), "{report:#?}");
	assert_eq!(report.publisher.verdict, health::Verdict::Unknown);
	assert_eq!(report.renditions["a"].frames, 6);
	assert_eq!(report.renditions["v"].frames, 6);
	assert_eq!(serde_json::to_value(report).unwrap()["unannounce"], "not_observed");
}

#[tokio::test(start_paused = true)]
async fn stale_stats_do_not_mask_media() {
	let report = run(Case::Stale).await;
	assert_eq!(report.publisher.verdict, health::Verdict::Unknown);
	assert!(report.publisher.grade.unwrap().stale);
	assert_eq!(report.renditions["v"].frames, 6);
}

#[tokio::test(start_paused = true)]
async fn reports_the_faulty_layer() {
	for (case, layer, evidence) in [
		(Case::Unhealthy, Layer::Health, "unhealthy"),
		(Case::Unsupported, Layer::Codec, "future"),
		(Case::Silent, Layer::Sync, "0 frames"),
		(Case::Skew, Layer::Skew, "500000 us"),
		(Case::LateAudio, Layer::Skew, "500000 us"),
		(Case::Jump, Layer::Timestamp, "2040000 us"),
	] {
		let report = run(case).await;
		assert!(
			report
				.failures
				.iter()
				.any(|f| f.layer == layer && f.evidence.contains(evidence)),
			"{report:#?}"
		);
	}
}

#[tokio::test(start_paused = true)]
async fn invalid_catalog() {
	let origin = crate::source::produce_origin();
	let route = origin.route("live", Default::default()).unwrap();
	let track = route
		.broadcast()
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let mut writer = moq_json::snapshot::Producer::new(track, Default::default());
	writer
		.update(
			&serde_json::json!({"video":{"renditions":{"v":{"codec":"avc1.invalid"}}}}),
			Timestamp::ZERO,
		)
		.unwrap();
	let report = player()
		.discover(origin.consume(), moq_net::Path::from_static("live"))
		.await;
	assert!(!report.catalog_valid);
	assert_eq!(report.failures[0].layer, Layer::Catalog, "{report:?}");
	assert!(!report.failures[0].evidence.is_empty());
}

#[tokio::test(start_paused = true)]
async fn declared_pause_keeps_evidence_without_skew() {
	let report = run(Case::Paused).await;
	assert!(report.failures.is_empty(), "{report:#?}");
	assert!(!report.renditions["a"].active);
	assert_eq!(report.renditions["a"].latest_us, Some(100_000));
	assert_eq!(report.skew_us, None);
}

#[tokio::test(start_paused = true)]
async fn a_delivery_gap_breaks_timestamp_continuity() {
	let report = run(Case::Gap).await;
	assert_eq!(report.renditions["v"].gaps, 1, "{report:#?}");
	assert!(report.failures.iter().any(|f| f.layer == Layer::Media));
	assert!(!report.failures.iter().any(|f| f.layer == Layer::Timestamp));
}

#[tokio::test(start_paused = true)]
async fn discovery_settles_on_the_job_answering_a_cold_claim() {
	use crate::container::test_util::{Link, origin};
	let worker = origin();
	let claim = worker.claim("job", Default::default()).unwrap();
	let viewer = origin();
	let _link = Link::new(&worker, &viewer).await;
	let cold = viewer.consume().request("job/live", None).await.unwrap();
	let serve = async {
		let request = claim.requested().await.unwrap();
		let route = request.route(origin::RouteOptions::hidden()).unwrap();
		let mut broadcast = route.broadcast().clone();
		let catalog = catalog::Producer::new(&mut broadcast, catalog::Config::default()).unwrap();
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		config.container = hang::catalog::Container::Legacy;
		let mut audio = catalog
			.audio(
				broadcast.create_track("a", catalog.track_info(0)).unwrap(),
				Wire::legacy(Kind::Audio),
				config,
			)
			.unwrap();
		audio
			.write(Frame::new(Timestamp::ZERO, bytes::Bytes::from_static(&[248, 0])).with_keyframe(true))
			.unwrap();
		route.announce().unwrap();
		std::future::pending::<()>().await;
	};
	let check = player().discover(viewer.consume(), moq_net::Path::from_static("job/live"));
	let report = tokio::select! {report = check => report, () = serve => unreachable!()};
	assert!(report.failures.is_empty(), "{report:#?}");
	assert_ne!(report.observer.identity, cold.info().identity);
	assert_eq!(report.unannounce, Unannounce::NotObserved);
	assert_eq!(report.renditions["a"].frames, 1);
}
