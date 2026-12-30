//! Which renditions and programs an export carries.

use super::*;

/// A disabled rendition (catalog `enabled: false`) gets no PMT entry and none of its media
/// is written.
#[tokio::test(start_paused = true)]
async fn export_skips_a_disabled_rendition() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

	let mut rendition = |suffix: &str, enabled: bool, payload: &'static [u8]| {
		let track = broadcast
			.create_track(
				broadcast.unique_name(suffix),
				hang::container::track_info(hang::catalog::PRIORITY.audio),
			)
			.unwrap();
		let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
		cfg.container = Container::Legacy;
		cfg.enabled = enabled;
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(track.name().to_string(), cfg);
		let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
		for i in 0..3u64 {
			producer
				.write(Frame {
					timestamp: Timestamp::from_micros(i * 20_000).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from_static(payload),
					keyframe: true,
				})
				.unwrap();
			producer.cut(None).unwrap();
		}

		producer.finish().unwrap()
	};
	let _on = rendition(".on", true, &[0x01, 0x02, 0x03]);
	let _off = rendition(".off", false, &[0x0f, 0x0f, 0x0f]);

	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let mut saw_pmt = false;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pmt(pmt)) = packet.payload {
			saw_pmt = true;
			assert_eq!(pmt.es_info.len(), 1, "only the enabled rendition is declared");
		}
	}
	assert!(saw_pmt, "missing PMT");

	let mut pes = PesPacketReader::new(TsPacketReader::new(Cursor::new(ts.as_ref())));
	let mut payloads = Vec::new();
	while let Some(packet) = pes.read_pes_packet().unwrap() {
		payloads.push(packet.data[7..].to_vec());
	}
	assert_eq!(payloads, vec![vec![0x01, 0x02, 0x03]; 3]);
}

/// Observe the subscriptions on the upstream side of a real lite session. No producer
/// exists for the excluded streams, so even a short-lived request would reach the handler.
#[tokio::test(start_paused = true)]
async fn selection_only_requests_matches_and_si_at_the_relay() {
	use super::super::{TrackFilter, TrackKind};
	use crate::container::test_util::{Link, origin};
	let publisher = origin();
	let relay = origin();
	let (route, mut catalog) = publish_live::<tscat::Ext>(&publisher, Default::default());
	let mut requests = route.broadcast().requests();
	{
		let mut snapshot = catalog.modify(None).unwrap();
		for (name, language) in [("eng", b"eng"), ("fra", b"fra")] {
			let mut config = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
			config.description = Some(Bytes::from_static(&[0x11, 0x90]));
			snapshot.audio.renditions.insert(name.into(), config);
			let mut entry = tscat::Track::new(if name == "eng" { 501 } else { 502 });
			entry.descriptors.push(tscat::Descriptor {
				tag: 0x0a,
				data: [language.as_slice(), &[0]].concat().into(),
			});
			snapshot.ext.mpegts.tracks.insert(name.into(), entry);
		}
		// This codec would reject the whole export if the filter ran after video_kind.
		snapshot
			.video
			.renditions
			.insert("bad".into(), VideoConfig::new(hang::catalog::VP9::default()));
		for (name, pid) in [("keep", 503), ("skip", 504)] {
			let mut entry = tscat::Track::new(pid);
			entry.pes_packet = Some(tscat::PesPacket::new(0x06));
			snapshot.ext.mpegts.tracks.insert(name.into(), entry);
		}
		snapshot.ext.mpegts.si.entry(0x11).or_default().insert(
			0x42,
			tscat::SiEntry {
				track: "sdt".into(),
				..Default::default()
			},
		);
	}
	let _link = Link::new(&publisher, &relay).await;
	let source = crate::source::resolved(&relay, "live").await;
	let stream = source.catalog::<tscat::Ext>(Default::default()).await.unwrap();
	let mut export = Export::new(source, stream)
		.with_delay(crate::container::export::Delay::Fixed(Duration::from_secs(1)))
		.unwrap()
		.with_replay()
		.with_tracks([
			TrackFilter::Language {
				kind: Some(TrackKind::Audio),
				code: "ENG".into(),
			},
			TrackFilter::Name("keep".into()),
		]);
	let mut wanted = std::collections::BTreeSet::from(["eng", "keep", "sdt"]);
	let mut held = Vec::new();
	let mut audio = None;
	let start = kio::clock::now();
	loop {
		tokio::select! {
			biased;
			request = requests.requested_track() => {
				let request = request.unwrap();
				assert!(wanted.remove(request.name()), "unexpected subscription to {}", request.name());
				let is_audio = request.name() == "eng";
				let track = request.accept(hang::container::track_info(hang::catalog::PRIORITY.audio));
				if is_audio {
					audio = Some(Producer::new(track, HangWire::legacy(Kind::Audio)));
				} else {
					held.push(track);
				}
				if wanted.is_empty() {
					assert_eq!(kio::clock::now(), start, "selection waited for the source rate");
					for ms in (0..120).step_by(20) {
						write_aac(audio.as_mut().unwrap(), ms);
					}
				}
			}
			frame = kio::clock::timeout(DRAIN, export.next()) => {
				let frame = frame.unwrap_or_else(|_| panic!("missing requests: {wanted:?}")).unwrap().unwrap();
				assert!(wanted.is_empty());
				assert_packet_aligned(&frame.payload);
				break;
			}
		}
	}
	assert!(requests.poll_requested_track(&kio::Waiter::noop()).is_pending());
}

#[tokio::test(start_paused = true)]
async fn selection_survives_a_stitched_replacement() {
	let origin = crate::source::produce_origin();
	let publish = || {
		let (route, mut catalog) = publish_bare(&origin, Some(&moq_net::Identity::random()));
		let mut broadcast = route.broadcast().clone();
		let mut keep = aac_rendition(&mut broadcast, &mut catalog, "keep");
		let skip = aac_rendition(&mut broadcast, &mut catalog, "skip");
		for ms in (0..120).step_by(20) {
			write_aac(&mut keep, ms);
		}
		(route, catalog, keep, skip)
	};
	let first = publish();
	let export = open_export(crate::source::resolved(&origin, "live").await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay()
		.with_tracks([super::super::TrackFilter::Name("keep".into())]);
	let mut follower = super::super::Follower::new(export).unwrap().with_stitch(true);
	let (frames, end) = drain_follower(&mut follower).await;
	assert!(!frames.is_empty() && end.is_none());
	assert!(first.2.demand().wanted());
	assert!(!first.3.demand().wanted());
	let second = publish();
	let (frames, end) = drain_follower(&mut follower).await;
	assert!(!frames.is_empty() && end.is_none());
	assert!(second.2.demand().wanted());
	assert!(!second.3.demand().wanted());
}
