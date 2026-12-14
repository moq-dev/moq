use super::*;
use crate::container::mp4::index::tests::{mp4_box, video};

async fn captions(consumer: &moq_net::broadcast::Consumer, catalog: &crate::catalog::Producer) -> Vec<Published> {
	let snapshot = catalog.snapshot();
	assert_eq!(snapshot.text.renditions.len(), 1);
	let (name, config) = snapshot.text.renditions.iter().next().unwrap();
	assert_eq!(config.format, hang::catalog::TextFormat::Cea608);
	assert_eq!(config.channel.as_deref(), Some("CC1"));
	let replay = crate::container::test_util::within(std::time::Duration::from_secs(30));
	let track = consumer.track(name).unwrap().subscribe(replay).await.unwrap();
	let wire = crate::catalog::hang::Wire::legacy(crate::container::Kind::Data);
	let mut reader = crate::container::Consumer::new(track, wire);
	let origin = published(consumer, catalog).await[0][0].0;
	let mut frames = Vec::new();
	while let Some(frame) = reader.read_frame().await.unwrap() {
		frames.push((
			frame.timestamp.as_micros().unwrap() - origin,
			frame.keyframe,
			frame.payload,
		));
	}
	frames
}

#[tokio::test(start_paused = true)]
async fn cea608_matches_fragmented_mp4_in_presentation_order() {
	for hevc in [false, true] {
		// I0, P3, B1, B2, I4. Each picture carries a distinct pair.
		let samples = [b"\x94\x20", b"DD", b"BB", b"CC", b"EE"].map(|pair| {
			let mut nal = crate::codec::cea608::sei(&[(0, *pair)]);
			if hevc {
				nal.splice(..1, [39 << 1, 1]);
			}
			[&(nal.len() as u32).to_be_bytes()[..], &nal].concat()
		});
		let offsets = [100, 300, 0, 0, 100];
		let mut tables = stbl(5);
		tables.stsz.samples = mp4_atom::StszSamples::Identical {
			count: 5,
			size: samples[0].len() as u32,
		};
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 5] });
		tables.ctts = Some(mp4_atom::Ctts {
			entries: offsets
				.map(|sample_offset| mp4_atom::CttsEntry {
					sample_count: 1,
					sample_offset,
				})
				.into(),
		});
		let mut file = video(moov(tables, vec![]));
		let trak = &mut file.trak[0];
		if hevc {
			let hvcc = mp4_atom::Hvcc::decode_body(&mut crate::codec::h265::fixtures::hvcc()).unwrap();
			trak.mdia.minf.stbl.stsd.codecs = vec![mp4_atom::Codec::Hvc1(mp4_atom::Hvc1 {
				hvcc,
				visual: mp4_atom::Visual {
					width: 64,
					height: 64,
					..Default::default()
				},
				..Default::default()
			})];
		}
		let mut data = mp4_box(b"mdat", &samples.concat());
		file.encode(&mut data).unwrap();
		let (mut regular, catalog, consumer) = import();
		for chunk in data.chunks(7) {
			regular.decode(chunk).unwrap();
		}
		let _finished = regular.finish().unwrap();
		let actual = captions(&consumer, &catalog).await;
		assert_eq!(published(&consumer, &catalog).await[0][0].2, samples[0]);

		let mut trak = file.trak.remove(0);
		let tables = &mut trak.mdia.minf.stbl;
		*tables = mp4_atom::Stbl {
			stsd: std::mem::take(&mut tables.stsd),
			..Default::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut fragmented = fmp4::Import::new(broadcast, catalog.reserve());
		fragmented.decode(&empty_moov(vec![trak])).unwrap();
		let run = std::array::from_fn::<_, 5, _>(|i| {
			(
				offsets[i] as u64,
				if i == 0 || i == 4 { 0 } else { 0x10000 },
				samples[i].as_slice(),
			)
		});
		fragmented
			.decode(&fmp4::import_test::payload_fragment(0, 100, &run))
			.unwrap();
		let _finished = fragmented.finish().unwrap();
		assert_eq!(actual, captions(&consumer, &catalog).await);
		assert_eq!(
			actual,
			[
				(0, true, Bytes::from_static(b"\x94\x20")),
				(100_000, false, Bytes::from_static(b"BB")),
				(200_000, false, Bytes::from_static(b"CC")),
				(300_000, false, Bytes::from_static(b"DD")),
				(400_000, true, Bytes::from_static(b"EE")),
			]
		);
	}
}
