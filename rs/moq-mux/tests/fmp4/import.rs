use crate::support::fmp4_import::*;
use crate::support::*;
use ::hang::catalog::Container;
use mp4_atom::{Decode, Encode};

/// Like [`run_fmp4`], republishing each fragment as CMAF.
fn run_fmp4_passthrough(data: &[u8]) -> moq_mux::catalog::hang::Catalog {
	run_fmp4_with(data, true)
}

fn run_fmp4_select(data: &[u8], select: moq_mux::select::Broadcast) -> moq_mux::catalog::hang::Catalog {
	let _clock = crate::support::mock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

	let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_select(select);

	// A dropped track's moof fragments must be skipped, not raise `UnknownTrack`.
	// (The test files end on a malformed fragment, so other decode errors are expected
	// and ignored; only `UnknownTrack` would mean the skip path regressed.)
	let buf = bytes::BytesMut::from(data);
	if let Err(err) = fmp4.decode(&buf) {
		assert!(
			!matches!(
				err,
				moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::UnknownTrack(_))
			),
			"a skipped track's fragment raised UnknownTrack: {err:?}"
		);
	}

	catalog.snapshot()
}

/// An H.264 sample entry whose size disagrees with its SPS publishes the SPS's, which is what a
/// decoder outputs.
#[test]
fn h264_size_comes_from_the_sps() {
	let avcc = mp4_atom::Avcc::new(crate::support::h264::SPS_FIELD, crate::support::h264::PPS).unwrap();
	let config = video_config(mp4_atom::Codec::Avc1(mp4_atom::Avc1 {
		avcc,
		visual: mp4_atom::Visual {
			width: 320,
			height: 239,
			..Default::default()
		},
		..Default::default()
	}));
	assert_eq!((config.coded_width, config.coded_height), (Some(320), Some(240)));
}

/// An avc3 picture resizes in band, so its entry's size stays the ceiling unless the SPS exceeds it.
#[test]
fn avc3_size_keeps_the_entry_ceiling() {
	for ((width, height), expected) in [((640, 480), (640, 480)), ((320, 239), (320, 240))] {
		let avcc = mp4_atom::Avcc::new(crate::support::h264::SPS_FIELD, crate::support::h264::PPS).unwrap();
		let config = video_config(mp4_atom::Codec::Avc3(mp4_atom::Avc3 {
			avcc,
			visual: mp4_atom::Visual {
				width,
				height,
				..Default::default()
			},
			..Default::default()
		}));
		let expected = (Some(expected.0), Some(expected.1));
		assert_eq!((config.coded_width, config.coded_height), expected);
	}
}

/// An avcC whose first SPS is malformed takes its size and field coding from the next SPS that
/// parses, not from the sample entry.
#[test]
fn h264_size_comes_from_the_first_parseable_sps() {
	let mut avcc = mp4_atom::Avcc::new(crate::support::h264::SPS_FIELD, crate::support::h264::PPS).unwrap();
	// A header and profile bytes with no seq_parameter_set_id or anything after it.
	avcc.sequence_parameter_sets.insert(0, vec![0x67, 0xf4, 0x00, 0x15]);
	let config = video_config(mp4_atom::Codec::Avc1(mp4_atom::Avc1 {
		avcc,
		visual: mp4_atom::Visual {
			width: 320,
			height: 239,
			..Default::default()
		},
		..Default::default()
	}));
	assert_eq!((config.coded_width, config.coded_height), (Some(320), Some(240)));
	assert!(config.interlaced);
}

#[test]
fn audio_metadata_overrides() {
	let _clock = crate::support::mock();
	let (init, ..) = bbb_init();
	for cmaf in [false, true] {
		for (lang, label) in [
			(Some("es"), None),
			(None, Some("Spanish")),
			(Some("es"), Some("Spanish")),
			(None, None),
		] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let mut import = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(cmaf);
			if let Some(lang) = lang {
				import = import.with_audio_lang(lang);
			}
			if let Some(label) = label {
				import = import.with_audio_label(label);
			}
			import = import
				.with_audio_lang("")
				.with_audio_label("  ")
				.with_audio_lang("  ")
				.with_audio_label("");
			import.decode(&init).unwrap();
			let snapshot = catalog.snapshot();
			let audio = snapshot.audio.renditions.values().next().unwrap();
			assert_eq!(audio.lang.as_deref(), lang);
			assert_eq!(audio.label.as_deref(), label);
			assert_eq!(matches!(audio.container, Container::Cmaf { .. }), cmaf);
		}
	}
}

/// The audio `mdhd` language publishes as a BCP-47 tag, under any caller override.
#[test]
fn audio_lang_from_mdhd() {
	let _clock = crate::support::mock();
	let (init, ..) = bbb_init();
	let (ftyp, mut moov) = decode_init(&init);
	for (mdhd, lang, published) in [
		("ger", None, Some("de")),
		("yue", None, Some("yue")),
		("und", None, None),
		("ger", Some("es"), Some("es")),
	] {
		for trak in &mut moov.trak {
			trak.mdia.mdhd.language = mdhd.into();
		}
		let mut init = Vec::new();
		ftyp.encode(&mut init).unwrap();
		moov.encode(&mut init).unwrap();

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut import = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		if let Some(lang) = lang {
			import = import.with_audio_lang(lang);
		}
		import.decode(&init).unwrap();
		let snapshot = catalog.snapshot();
		let audio = snapshot.audio.renditions.values().next().unwrap();
		assert_eq!(audio.lang.as_deref(), published, "{mdhd} under {lang:?}");
	}
}

#[test]
fn test_bbb_catalog() {
	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");
	let catalog = run_fmp4(data);

	assert_eq!(catalog.video.renditions.len(), 1);
	assert_eq!(catalog.audio.renditions.len(), 1);

	let video = catalog.video.renditions.values().next().unwrap();
	assert_eq!(video.codec.to_string(), "avc1.64001f");
	assert_eq!(video.coded_width, Some(1280));
	assert_eq!(video.coded_height, Some(720));
	assert!(matches!(video.container, Container::Legacy));

	let audio = catalog.audio.renditions.values().next().unwrap();
	assert_eq!(audio.codec.to_string(), "mp4a.40.2");
	assert_eq!(audio.sample_rate, 44100);
	assert_eq!(audio.channel_count, 2);
	assert!(matches!(audio.container, Container::Legacy));
}

#[test]
fn aac_without_decoder_specific_info_is_rejected() {
	let _clock = crate::support::mock();
	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");
	let (ftyp, mut moov) = decode_init(data);

	let dec_config = moov
		.trak
		.iter_mut()
		.find_map(|trak| match &mut trak.mdia.minf.stbl.stsd.codecs[0] {
			mp4_atom::Codec::Mp4a(mp4a) => Some(&mut mp4a.esds.es_desc.dec_config),
			_ => None,
		})
		.expect("bbb has an AAC track");
	dec_config.dec_specific = None;

	let mut init = Vec::new();
	ftyp.encode(&mut init).unwrap();
	moov.encode(&mut init).unwrap();

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	let err = fmp4.decode(&init).unwrap_err();

	assert!(matches!(
		err,
		moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::MissingDecoderSpecific)
	));
}

#[test]
fn aac_decoder_specific_info_is_preserved() {
	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");
	let (ftyp, mut moov) = decode_init(data);
	let expected = vec![0x12, 0x10, 0x56, 0xe5, 0x00];

	let dec_specific = moov
		.trak
		.iter_mut()
		.find_map(|trak| match &mut trak.mdia.minf.stbl.stsd.codecs[0] {
			mp4_atom::Codec::Mp4a(mp4a) => mp4a.esds.es_desc.dec_config.dec_specific.as_mut(),
			_ => None,
		})
		.expect("bbb has an AAC DecoderSpecificInfo");
	dec_specific.raw = expected.clone();

	let mut init = Vec::new();
	ftyp.encode(&mut init).unwrap();
	moov.encode(&mut init).unwrap();

	let catalog = run_fmp4(&init);
	let audio = catalog.audio.renditions.values().next().expect("AAC rendition");
	assert_eq!(audio.description.as_deref(), Some(expected.as_slice()));
}

#[test]
fn dropping_import_retires_catalog_renditions() {
	let _clock = crate::support::mock();
	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

	{
		let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		let mut cursor = std::io::Cursor::new(data);
		mp4_atom::Ftyp::decode(&mut cursor).unwrap();
		mp4_atom::Moov::decode(&mut cursor).unwrap();
		fmp4.decode(&data[..cursor.position() as usize]).unwrap();
		let snapshot = catalog.snapshot();
		assert_eq!(snapshot.video.renditions.len(), 1);
		assert_eq!(snapshot.audio.renditions.len(), 1);
	}

	let snapshot = catalog.snapshot();
	assert!(snapshot.video.renditions.is_empty());
	assert!(snapshot.audio.renditions.is_empty());
}

/// A source that re-initializes (an HLS rendition switching `EXT-X-MAP`) replaces its importer on
/// the same catalog each time. Every dropped generation retires its HLS records along with its
/// renditions, except that one finished with a known end stays listed as bounded history.
#[test]
fn repeated_reinit_keeps_flat_state() {
	let _clock = crate::support::mock();
	let data = BBB_COMPLETE;
	for passthrough in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		for generation in 0..100 {
			let label = format!("passthrough={passthrough} generation={generation}");
			let mut fmp4 =
				moq_mux::container::fmp4::Import::new(broadcast.clone(), catalog.reserve()).with_cmaf(passthrough);
			fmp4.decode(&bytes::BytesMut::from(data)).unwrap();
			let (video, audio) = crate::support::media::live_names(&catalog.snapshot());
			assert_eq!((video.len(), audio.len()), (1, 1), "{label}");
			match generation % 2 == 1 {
				true => drop(fmp4.finish().unwrap()),
				false => drop(fmp4),
			}
			let snapshot = catalog.snapshot();
			let (video, audio) = crate::support::media::live_names(&snapshot);
			assert!(video.is_empty() && audio.is_empty(), "{label}");
			assert!(
				snapshot.video.renditions.len() + snapshot.audio.renditions.len() <= 64,
				"{label}"
			);
		}
	}
}

#[test]
fn select_video_only() {
	use moq_mux::select::{Broadcast, Video};

	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");
	let catalog = run_fmp4_select(data, Broadcast::default().video(Video::default()));

	// The muxed audio track is dropped; only video is published.
	assert_eq!(catalog.video.renditions.len(), 1);
	assert!(catalog.audio.renditions.is_empty());
}

#[test]
fn select_audio_only() {
	use moq_mux::select::{Audio, Broadcast};

	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");
	let catalog = run_fmp4_select(data, Broadcast::default().audio(Audio::default()));

	assert!(catalog.video.renditions.is_empty());
	assert_eq!(catalog.audio.renditions.len(), 1);
}

#[test]
fn select_nothing_publishes_nothing() {
	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");
	let catalog = run_fmp4_select(data, moq_mux::select::Broadcast::default());

	assert!(catalog.video.renditions.is_empty());
	assert!(catalog.audio.renditions.is_empty());
}

/// Every sample bbb's fragments carry, per role, as a consumer reads it back: its presentation
/// time in microseconds, whether it opens a group, and its bytes.
async fn bbb_samples(passthrough: bool) -> [Vec<(u128, bool, bytes::Bytes)>; 2] {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
	fmp4.decode(BBB_COMPLETE).unwrap();
	let _finished = fmp4.finish().unwrap();
	published(&consumer, &catalog).await
}

/// Unwrapping publishes exactly the samples a consumer would have decoded out of the passthrough
/// fragments: the same bytes at the same presentation times, opening groups at the same samples.
#[tokio::test(start_paused = true)]
async fn unwrapped_samples_match_the_passthrough_fragments() {
	let [video, audio] = bbb_samples(false).await;
	let [cmaf_video, cmaf_audio] = bbb_samples(true).await;
	assert!(!video.is_empty() && !audio.is_empty(), "bbb carries both roles");
	assert_eq!(video, cmaf_video, "video");
	assert_eq!(audio, cmaf_audio, "audio");
}

/// A fragment whose runs are separated by padding and by another track's run publishes each
/// sample's own bytes at its own time, passthrough or unwrapped, whether a run's offset is explicit
/// or continues the run before it, and whether its sizes come from the table or the tfhd defaults.
#[tokio::test(start_paused = true)]
async fn separated_runs_keep_their_samples() {
	let (init, (video_id, video_scale), (audio_id, audio_scale)) = bbb_init();
	let video_tick = video_scale.as_u64() / 24;
	let non_sync = 0x0001_0000;

	// The mdat: video V1 V2, a gap, audio A1 A2, a gap, video V3, then V4 V5 continuing it.
	let layout: [(&str, &[u8]); 6] = [
		("v", &[0xA1; 3]),
		("v", &[0xA2; 3]),
		("gap", &[0xEE; 5]),
		("a", &[0xB1, 0xB1, 0xB2, 0xB2, 0xB2, 0xB2]),
		("gap", &[0xEF; 2]),
		("v", &[0xA3, 0xA3, 0xA3, 0xA4, 0xA4, 0xA4, 0xA5, 0xA5, 0xA5]),
	];
	let at = |index: usize| layout[..index].iter().map(|(_, bytes)| bytes.len()).sum::<usize>();

	// Video sizes and durations come from the tfhd defaults; audio's from its table.
	let video_entry = |flags| mp4_atom::TrunEntry {
		flags: Some(flags),
		..Default::default()
	};
	let audio_entry = |size| mp4_atom::TrunEntry {
		duration: Some(1024),
		size: Some(size),
		..Default::default()
	};
	let mut moof = mp4_atom::Moof {
		mfhd: mp4_atom::Mfhd { sequence_number: 1 },
		traf: vec![
			mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id: video_id,
					default_sample_duration: Some(video_tick as u32),
					default_sample_size: Some(3),
					..Default::default()
				},
				tfdt: Some(mp4_atom::Tfdt {
					base_media_decode_time: video_scale.as_u64(),
				}),
				trun: vec![
					mp4_atom::Trun {
						data_offset: Some(0),
						samples: vec![video_entry(0), video_entry(non_sync)].into(),
					},
					mp4_atom::Trun {
						data_offset: Some(0),
						samples: vec![video_entry(non_sync)].into(),
					},
					// No data_offset: it starts where the run before it ended.
					mp4_atom::Trun {
						data_offset: None,
						samples: vec![video_entry(non_sync), video_entry(non_sync)].into(),
					},
				],
				..Default::default()
			},
			mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id: audio_id,
					..Default::default()
				},
				tfdt: Some(mp4_atom::Tfdt {
					base_media_decode_time: audio_scale.as_u64(),
				}),
				trun: vec![mp4_atom::Trun {
					data_offset: Some(0),
					samples: vec![audio_entry(2), audio_entry(4)].into(),
				}],
				..Default::default()
			},
		],
	};
	// Offsets count from the moof's first byte, so measure it with every offset present.
	let mut buf = Vec::new();
	moof.encode(&mut buf).unwrap();
	let padding = mp4_atom::Any::Unknown(mp4_atom::FourCC::new(b"free"), vec![0; 16]);
	let mut padding_bytes = Vec::new();
	padding.encode(&mut padding_bytes).unwrap();
	let data = (buf.len() + padding_bytes.len() + 8) as i32;
	moof.traf[0].trun[0].data_offset = Some(data + at(0) as i32);
	moof.traf[0].trun[1].data_offset = Some(data + at(5) as i32);
	moof.traf[1].trun[0].data_offset = Some(data + at(3) as i32);
	let mut fragment = Vec::new();
	moof.encode(&mut fragment).unwrap();
	fragment.extend_from_slice(&padding_bytes);
	mp4_atom::Mdat {
		data: layout.iter().flat_map(|(_, bytes)| bytes.iter().copied()).collect(),
	}
	.encode(&mut fragment)
	.unwrap();

	let micros = |ticks: u64, scale: moq_net::Timescale| u128::from(ticks) * 1_000_000 / u128::from(scale.as_u64());
	let video: Vec<_> = (0..5u64)
		.map(|i| {
			let timestamp = micros(video_scale.as_u64() + i * video_tick, video_scale);
			(timestamp, i == 0, bytes::Bytes::from(vec![0xA1 + i as u8; 3]))
		})
		.collect();
	// Audio marks only the frame that opens its group.
	let audio = vec![
		(1_000_000, true, bytes::Bytes::from_static(&[0xB1; 2])),
		(
			micros(audio_scale.as_u64() + 1024, audio_scale),
			false,
			bytes::Bytes::from_static(&[0xB2; 4]),
		),
	];

	for passthrough in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
		fmp4.decode(&init).unwrap();
		for chunk in fragment.chunks(7) {
			fmp4.decode(chunk).unwrap();
		}
		let _finished = fmp4.finish().unwrap();
		let [got_video, got_audio] = published(&consumer, &catalog).await;
		assert_eq!(got_video, video, "video, passthrough {passthrough}");
		assert_eq!(got_audio, audio, "audio, passthrough {passthrough}");
	}
}

/// A run pointing at bytes an earlier sample took is refused, passthrough or unwrapped, whether
/// that sample is in the same track or another, rather than copying or publishing those bytes once
/// per run: a moof of many such runs would multiply its mdat.
#[tokio::test(start_paused = true)]
async fn shared_sample_bytes_are_refused() {
	let (init, (video_id, video_scale), (audio_id, audio_scale)) = bbb_init();
	let traf = |track_id, scale: moq_net::Timescale, runs| mp4_atom::Traf {
		tfhd: mp4_atom::Tfhd {
			track_id,
			default_sample_duration: Some(1024),
			default_sample_size: Some(4),
			..Default::default()
		},
		tfdt: Some(mp4_atom::Tfdt {
			base_media_decode_time: scale.as_u64(),
		}),
		trun: (0..runs)
			.map(|_| mp4_atom::Trun {
				data_offset: Some(0),
				samples: vec![Default::default()].into(),
			})
			.collect(),
		..Default::default()
	};

	// Each traf with its runs' offsets into an 8-byte mdat of 4-byte samples.
	let cases = [
		vec![(traf(video_id, video_scale, 2), vec![0, 0])],
		vec![
			(traf(video_id, video_scale, 1), vec![0]),
			(traf(audio_id, audio_scale, 1), vec![2]),
		],
	];
	for trafs in cases {
		let mut moof = mp4_atom::Moof {
			mfhd: mp4_atom::Mfhd { sequence_number: 1 },
			traf: trafs.iter().map(|(traf, _)| traf.clone()).collect(),
		};
		let mut buf = Vec::new();
		moof.encode(&mut buf).unwrap();
		let data = buf.len() as i32 + 8;
		for (traf, (_, offsets)) in moof.traf.iter_mut().zip(&trafs) {
			for (trun, offset) in traf.trun.iter_mut().zip(offsets) {
				trun.data_offset = Some(data + offset);
			}
		}
		let mut fragment = Vec::new();
		moof.encode(&mut fragment).unwrap();
		mp4_atom::Mdat { data: vec![0xA5; 8] }.encode(&mut fragment).unwrap();

		for passthrough in [false, true] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
			fmp4.decode(&init).unwrap();
			let err = fmp4.decode(&fragment).unwrap_err();
			assert!(
				matches!(
					err,
					moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::InvalidDataOffset)
				),
				"passthrough {passthrough}: {err:?}"
			);
		}
	}
}

/// An unwrapped sample presents at `tfdt + the durations before it + its composition offset`, so
/// reordered (B-frame) samples keep decode order on the wire with their own presentation times,
/// and only the sync sample opens a group.
#[tokio::test(start_paused = true)]
async fn unwrapped_samples_present_at_their_composition_time() {
	let (init, (video_id, video_scale), _) = bbb_init();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	fmp4.decode(&init).unwrap();

	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.video.renditions.iter().next().unwrap();
	assert_eq!(config.container, Container::Legacy);
	let mut track = consumer.track(name).unwrap().subscribe(replay()).await.unwrap();

	// I P B in decode order, one frame (1/24 s) apart, the P presenting after the B.
	let tick = video_scale.as_u64() / 24;
	let non_sync = 0x0001_0000;
	let entries = [(tick, 0, 0xA), (2 * tick, non_sync, 0xB), (0, non_sync, 0xC)];
	let moof = mp4_atom::Moof {
		mfhd: mp4_atom::Mfhd { sequence_number: 1 },
		traf: vec![mp4_atom::Traf {
			tfhd: mp4_atom::Tfhd {
				track_id: video_id,
				..Default::default()
			},
			tfdt: Some(mp4_atom::Tfdt {
				base_media_decode_time: video_scale.as_u64(),
			}),
			trun: vec![mp4_atom::Trun {
				data_offset: None,
				samples: entries
					.iter()
					.map(|&(cts, flags, _)| mp4_atom::TrunEntry {
						duration: Some(tick as u32),
						size: Some(2),
						flags: Some(flags),
						cts: Some(cts as i64),
					})
					.collect::<Vec<_>>()
					.into(),
			}],
			..Default::default()
		}],
	};
	let mut fragment = Vec::new();
	moof.encode(&mut fragment).unwrap();
	mp4_atom::Mdat {
		data: entries.iter().flat_map(|&(_, _, byte)| [byte; 2]).collect(),
	}
	.encode(&mut fragment)
	.unwrap();
	fmp4.decode(&fragment).unwrap();
	let _finished = fmp4.finish().unwrap();

	let mut group = track.recv_group().await.unwrap().unwrap();
	let mut frames = Vec::new();
	while let Some(frame) = group.read_frame().await.unwrap() {
		let frame = hang::container::Frame::decode(frame.payload).unwrap();
		frames.push((frame.timestamp.as_micros().unwrap(), frame.payload.to_vec()));
	}
	// 25, 27, and 26 frames at 24 per second, in whole microseconds.
	assert_eq!(
		frames[..3],
		[
			(1_041_666, vec![0xA; 2]),
			(1_125_000, vec![0xB; 2]),
			(1_083_333, vec![0xC; 2]),
		],
		"decode order, each at its composition time"
	);
	assert!(
		track.recv_group().await.unwrap().is_none(),
		"the non-sync samples stay in the sync sample's group"
	);
}

/// Once the video group is open, a forged moof's field-less runs of `u32::MAX` non-sync samples
/// are refused at the moof, before the keyframe scan or sample planning walks them.
#[test]
fn fieldless_runs_do_not_stall_the_segment_scan() {
	let _clock = crate::support::mock();
	let (_, (video_id, video_scale), _) = bbb_init();
	let init = bbb_init_with_edits(video_id, vec![media_edit(0)]);
	let tick = video_scale.as_u64() / 24;

	let traf = |runs: usize| mp4_atom::Traf {
		tfhd: mp4_atom::Tfhd {
			track_id: video_id,
			default_sample_duration: Some(tick as u32),
			default_sample_size: Some(1),
			default_sample_flags: Some(0x0001_0000),
			..Default::default()
		},
		tfdt: Some(mp4_atom::Tfdt {
			base_media_decode_time: tick,
		}),
		trun: vec![
			mp4_atom::Trun {
				data_offset: None,
				samples: mp4_atom::TrunSamples::Inherited {
					count: u32::MAX,
					first_flags: None,
				},
			};
			runs
		],
		..Default::default()
	};
	// Many runs in one traf, and many trafs over a larger mdat: the budget spans the whole moof, so
	// repeating the traf can't multiply it.
	for (trafs, runs, mdat) in [(1, 1000, 6), (1000, 1, 1 << 16)] {
		let moof = mp4_atom::Moof {
			mfhd: mp4_atom::Mfhd { sequence_number: 2 },
			traf: vec![traf(runs); trafs],
		};
		let mut forged = Vec::new();
		moof.encode(&mut forged).unwrap();
		mp4_atom::Mdat { data: vec![0; mdat] }.encode(&mut forged).unwrap();

		for passthrough in [false, true] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
			fmp4.decode(&init).unwrap();
			fmp4.decode(&video_fragment(video_id, 0, tick, &[(0, 0, 0xA)])).unwrap();
			assert!(
				matches!(
					fmp4.decode(&forged),
					Err(moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TooManySamples(_)))
				),
				"{trafs} trafs, passthrough {passthrough}"
			);
		}
	}
}

/// The edit list moves every sample to its presentation time and drops the samples before the
/// edit, priming that fills a frame or straddles one, passthrough or unwrapped. The passthrough
/// init loses the `edts`, so no consumer applies it a second time.
#[tokio::test(start_paused = true)]
async fn audio_presents_from_its_edit() {
	let (_, _, (audio_id, audio_scale)) = bbb_init();
	let micros = |ticks: u64| u128::from(ticks) * 1_000_000 / u128::from(audio_scale.as_u64());
	let empty = mp4_atom::ElstEntry {
		// bbb's movie counts milliseconds.
		segment_duration: 1000,
		media_time: None,
		media_rate: mp4_atom::FixedPoint::from(1),
	};
	// The samples start at 0 and 512, then every 1024 ticks.
	let cases = [
		// Priming of whole frames, as ffmpeg's AAC.
		(vec![media_edit(512)], vec![0, 1024, 2048]),
		// Priming that ends inside a frame drops that frame too, as Apple's AAC.
		(vec![media_edit(1024)], vec![512, 1536]),
		// An empty edit delays the media.
		(vec![empty, media_edit(512)], vec![44_100, 45_124, 46_148]),
	];

	for (entries, expected) in cases {
		for passthrough in [false, true] {
			let init = bbb_init_with_edits(audio_id, entries.clone());
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
			fmp4.decode(&init).unwrap();
			// A fragment wholly before the edit publishes nothing.
			fmp4.decode(&audio_fragment(0, 512, 4)).unwrap();
			fmp4.decode(&audio_fragment_samples(512, 1024, 4, 3)).unwrap();
			let _finished = fmp4.finish().unwrap();

			let snapshot = catalog.snapshot();
			if let Container::Cmaf { init } = &snapshot.audio.renditions.values().next().unwrap().container {
				let (_, moov) = decode_init(init);
				assert!(moov.trak[0].edts.is_none(), "the init keeps no edit list");
			}
			let [_, audio] = published(&consumer, &catalog).await;
			let got: Vec<_> = audio.iter().map(|(timestamp, _, _)| *timestamp).collect();
			let expected: Vec<_> = expected.iter().map(|&ticks| micros(ticks)).collect();
			assert_eq!(got, expected, "{entries:?}, passthrough {passthrough}");
		}
	}
}

/// The edit list drops the video samples before it and keeps every other one at its own
/// presentation time and in decode order, passthrough or unwrapped. A dropped sync sample takes the
/// samples decoding from it along, so the track resumes at the next one.
#[tokio::test(start_paused = true)]
async fn video_drops_the_samples_before_its_edit() {
	let (_, (video_id, video_scale), _) = bbb_init();
	let tick = video_scale.as_u64() / 24;
	let micros = |ticks: u64| u128::from(ticks) * 1_000_000 / u128::from(video_scale.as_u64());
	let sample = |ticks: u64, keyframe: bool, byte: u8| (micros(ticks), keyframe, bytes::Bytes::from(vec![byte; 2]));
	let non_sync = 0x0001_0000;

	let cases = [
		// I, a leading B presenting before it, P, then B, in decode order.
		(
			2 * tick,
			vec![video_fragment(
				video_id,
				0,
				tick,
				&[
					(2 * tick, 0, 0xA),
					(0, non_sync, 0xB),
					(2 * tick, non_sync, 0xC),
					(0, non_sync, 0xD),
				],
			)],
			vec![
				sample(0, true, 0xA),
				sample(2 * tick, false, 0xC),
				sample(tick, false, 0xD),
			],
		),
		// An edit after the first I, as a cut at a non-sync sample writes: the P frames after the
		// edit can't decode without it.
		(
			tick,
			vec![
				video_fragment(
					video_id,
					0,
					tick,
					&[(0, 0, 0xA), (0, non_sync, 0xB), (0, non_sync, 0xC)],
				),
				video_fragment(video_id, 3 * tick, tick, &[(0, 0, 0xD), (0, non_sync, 0xE)]),
			],
			vec![sample(2 * tick, true, 0xD), sample(3 * tick, false, 0xE)],
		),
	];
	for (media_time, fragments, expected) in cases {
		let init = bbb_init_with_edits(video_id, vec![media_edit(media_time)]);
		for passthrough in [false, true] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
			fmp4.decode(&init).unwrap();
			for fragment in &fragments {
				fmp4.decode(fragment).unwrap();
			}
			let _finished = fmp4.finish().unwrap();
			let [video, _] = published(&consumer, &catalog).await;
			assert_eq!(video, expected, "edit at {media_time}, passthrough {passthrough}");
		}
	}
}

/// A video track joined mid-GOP, at the start or after a `rejoin`, publishes nothing before its next
/// sync sample, passthrough or unwrapped, even when that sample sits inside a fragment, so no group
/// opens on a frame its decoder cannot use.
#[tokio::test(start_paused = true)]
async fn video_joined_mid_gop_starts_at_a_sync_sample() {
	let (_, (video_id, video_scale), _) = bbb_init();
	let tick = video_scale.as_u64() / 24;
	let micros = |ticks: u64| u128::from(ticks) * 1_000_000 / u128::from(video_scale.as_u64());
	let sample = |ticks: u64, keyframe: bool, byte: u8| (micros(ticks), keyframe, bytes::Bytes::from(vec![byte; 2]));
	let non_sync = 0x0001_0000;

	let init = bbb_init_with_edits(video_id, vec![media_edit(0)]);
	let fragments = [
		video_fragment(video_id, 0, tick, &[(0, non_sync, 0xA), (0, non_sync, 0xB)]),
		video_fragment(
			video_id,
			2 * tick,
			tick,
			&[(0, non_sync, 0xC), (0, 0, 0xD), (0, non_sync, 0xE)],
		),
		video_fragment(video_id, 5 * tick, tick, &[(0, 0, 0xF), (0, non_sync, 0x10)]),
	];
	let after_rejoin = [
		video_fragment(video_id, 7 * tick, tick, &[(0, non_sync, 0x11)]),
		video_fragment(video_id, 8 * tick, tick, &[(0, non_sync, 0x12), (0, 0, 0x13)]),
	];
	let expected = vec![
		sample(3 * tick, true, 0xD),
		sample(4 * tick, false, 0xE),
		sample(5 * tick, true, 0xF),
		sample(6 * tick, false, 0x10),
		sample(9 * tick, true, 0x13),
	];
	for passthrough in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
		fmp4.decode(&init).unwrap();
		for fragment in &fragments {
			fmp4.decode(fragment).unwrap();
		}
		fmp4.rejoin().unwrap();
		for fragment in &after_rejoin {
			fmp4.decode(fragment).unwrap();
		}
		let _finished = fmp4.finish().unwrap();
		let [video, _] = published(&consumer, &catalog).await;
		assert_eq!(video, expected, "passthrough {passthrough}");
	}
}

/// Every sample of a group presents after every sample of the groups before it, passthrough or
/// unwrapped: a sync sample that doesn't start after the newest sample continues the open group,
/// a later one presenting at or before the groups before its own is dropped, and with no group open
/// to continue, a sync sample at or before the newest is dropped with the samples decoding from it.
#[tokio::test(start_paused = true)]
async fn video_groups_never_overlap() {
	let (_, (video_id, video_scale), _) = bbb_init();
	let tick = video_scale.as_u64() / 24;
	let non_sync = 0x0001_0000;

	let init = bbb_init_with_edits(video_id, vec![media_edit(0)]);
	// `(cts, flags)` per sample, each fragment decoding from `dts`, in ticks.
	let fragments: [(u64, &[(u64, u32)]); 6] = [
		// Presents 2, 6, 3, 4.
		(0, &[(2, 0), (5, non_sync), (1, non_sync), (1, non_sync)]),
		// A join at 5, below the newest sample: it continues the group. Presents 5, 9, 7, 8.
		(4, &[(1, 0), (4, non_sync), (1, non_sync), (1, non_sync)]),
		// A sync sample past the newest, with a leading picture at it beside pictures that are
		// kept. Presents 10, 9, 15, 11.
		(8, &[(2, 0), (0, non_sync), (5, non_sync), (0, non_sync)]),
		// Past the newest again. Presents 16.
		(12, &[(4, 0)]),
		// Presents 13, with the group before: dropped.
		(13, &[(0, non_sync)]),
		// Presents 17.
		(14, &[(3, non_sync)]),
	];
	// After a rejoin closes the group, `(dts, samples)` the same way.
	let rejoined: [(u64, &[(u64, u32)]); 3] = [
		// A sync sample at 17, the newest, with no group to continue: dropped.
		(15, &[(2, 0)]),
		// Presents 18, decoding from the dropped sync sample: dropped.
		(16, &[(2, non_sync)]),
		// Presents 20, 21.
		(17, &[(3, 0), (3, non_sync)]),
	];
	// One moof of two runs: a sync sample at 23 opening a group, then a leading picture at 21,
	// presenting with the group before, and 25.
	let split: [(u64, &[(u64, u32)]); 2] = [(19, &[(4, 0)]), (20, &[(1, non_sync), (4, non_sync)])];
	let expected = [
		vec![2, 6, 3, 4, 5, 9, 7, 8],
		vec![10, 15, 11],
		vec![16, 17],
		vec![20, 21],
		vec![23, 25],
	];
	for passthrough in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
		fmp4.decode(&init).unwrap();
		let decode = |fmp4: &mut moq_mux::container::fmp4::Import, (dts, samples): (u64, &[(u64, u32)])| {
			let entries: Vec<_> = samples.iter().map(|&(cts, flags)| (cts * tick, flags, 0xA)).collect();
			fmp4.decode(&video_fragment(video_id, dts * tick, tick, &entries))
				.unwrap();
		};
		for fragment in fragments {
			decode(&mut fmp4, fragment);
		}
		fmp4.rejoin().unwrap();
		for fragment in rejoined {
			decode(&mut fmp4, fragment);
		}
		let entries: Vec<Vec<_>> = split
			.iter()
			.map(|(_, samples)| samples.iter().map(|&(cts, flags)| (cts * tick, flags, 0xA)).collect())
			.collect();
		let trafs: Vec<_> = split
			.iter()
			.zip(&entries)
			.map(|(&(dts, _), entries)| (dts * tick, entries.as_slice()))
			.collect();
		fmp4.decode(&track_moof(video_id, tick, &trafs)).unwrap();
		let _finished = fmp4.finish().unwrap();
		let [video, _] = published(&consumer, &catalog).await;
		let presented: Vec<u64> = video
			.iter()
			.map(|(timestamp, _, _)| (timestamp * u128::from(video_scale.as_u64())).div_ceil(1_000_000) as u64 / tick)
			.collect();
		assert_eq!(presented, expected.concat(), "passthrough {passthrough}");
		// Each group starts at its first sample.
		let name = catalog.snapshot().video.renditions.keys().next().unwrap().clone();
		let starts: Vec<u64> = starts(&consumer, &name)
			.await
			.into_iter()
			.map(|start| (u128::from(start) * u128::from(video_scale.as_u64())).div_ceil(1_000_000) as u64 / tick)
			.collect();
		let firsts: Vec<u64> = expected.iter().map(|group| group[0]).collect();
		assert_eq!(starts, firsts, "passthrough {passthrough}");
	}
}

/// A segment's first moof carrying two runs of one audio track opens one group, not one per run,
/// passthrough or unwrapped.
#[tokio::test(start_paused = true)]
async fn audio_runs_in_one_moof_share_a_group() {
	let (init, _, (audio_id, _)) = bbb_init();
	let tick = 1024;
	for passthrough in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
		fmp4.decode(&init).unwrap();
		let name = catalog.snapshot().audio.renditions.keys().next().unwrap().clone();
		let mut track = consumer.track(&name).unwrap().subscribe(replay()).await.unwrap();
		for segment in 0..2u64 {
			fmp4.decode(&styp()).unwrap();
			let dts = segment * 2 * tick;
			let runs: [TrackRun; 2] = [(dts, &[(0, 0, 0xA)]), (dts + tick, &[(0, 0, 0xB)])];
			fmp4.decode(&track_moof(audio_id, tick, &runs)).unwrap();
		}
		let _finished = fmp4.finish().unwrap();
		assert_eq!(
			drain_group_frames(&mut track),
			vec![2, 2],
			"one group per segment, passthrough {passthrough}"
		);
	}
}

/// A sync-led fragment that continues the open group keeps a leading picture below the group's
/// start but past the groups before it when unwrapped: only a fragment that opens a group is a
/// restart when it dips below the latest group's start. Passed through, the fragment is stamped at
/// its earliest presentation time, which would take its group's timestamps backwards, so it is
/// refused.
#[tokio::test(start_paused = true)]
async fn video_continuing_keeps_a_leading_picture_below_its_start() {
	let (_, (video_id, video_scale), _) = bbb_init();
	let tick = video_scale.as_u64() / 24;
	let non_sync = 0x0001_0000;
	let init = bbb_init_with_edits(video_id, vec![media_edit(0)]);
	// Presents 1; then 6 and 9, opening a group at 6; then a sync sample at 8, continuing it, and a
	// leading picture at 4.
	let fragments: [(u64, &[(u64, u32)]); 3] = [
		(0, &[(1, 0)]),
		(1, &[(5, 0), (7, non_sync)]),
		(3, &[(5, 0), (0, non_sync)]),
	];
	for passthrough in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
		fmp4.decode(&init).unwrap();
		for (index, (dts, samples)) in fragments.into_iter().enumerate() {
			let entries: Vec<_> = samples.iter().map(|&(cts, flags)| (cts * tick, flags, 0xA)).collect();
			let result = fmp4.decode(&video_fragment(video_id, dts * tick, tick, &entries));
			match passthrough && index == 2 {
				true => assert!(result.is_err(), "a passed-through fragment below its group's latest"),
				false => result.unwrap(),
			}
		}
		if passthrough {
			continue;
		}
		let _finished = fmp4.finish().unwrap();
		let [video, _] = published(&consumer, &catalog).await;
		let presented: Vec<u64> = video
			.iter()
			.map(|(timestamp, _, _)| (timestamp * u128::from(video_scale.as_u64())).div_ceil(1_000_000) as u64 / tick)
			.collect();
		assert_eq!(presented, [1, 6, 9, 8, 4], "passthrough {passthrough}");
		let name = catalog.snapshot().video.renditions.keys().next().unwrap().clone();
		assert_eq!(starts(&consumer, &name).await.len(), 2, "passthrough {passthrough}");
	}
}

/// A leading picture dropped for presenting with the group before takes the sync sample's later
/// leading pictures along, since they may reference it, passthrough or unwrapped: the pictures
/// presenting after the sync sample never do, so they publish.
#[tokio::test(start_paused = true)]
async fn video_drops_the_leading_pictures_after_a_dropped_one() {
	let (_, (video_id, video_scale), _) = bbb_init();
	let tick = video_scale.as_u64() / 24;
	let non_sync = 0x0001_0000;
	let init = bbb_init_with_edits(video_id, vec![media_edit(0)]);
	// Presents 4; then a sync sample at 6 opening a group, leading pictures at 4 (with the group
	// before) and 5 (decoding after it), and 9.
	let fragments: [(u64, &[(u64, u32)]); 2] = [
		(0, &[(4, 0)]),
		(1, &[(5, 0), (2, non_sync), (2, non_sync), (5, non_sync)]),
	];
	for passthrough in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
		fmp4.decode(&init).unwrap();
		for (dts, samples) in fragments {
			let entries: Vec<_> = samples.iter().map(|&(cts, flags)| (cts * tick, flags, 0xA)).collect();
			fmp4.decode(&video_fragment(video_id, dts * tick, tick, &entries))
				.unwrap();
		}
		let _finished = fmp4.finish().unwrap();
		let [video, _] = published(&consumer, &catalog).await;
		let presented: Vec<u64> = video
			.iter()
			.map(|(timestamp, _, _)| (timestamp * u128::from(video_scale.as_u64())).div_ceil(1_000_000) as u64 / tick)
			.collect();
		assert_eq!(presented, [4, 6, 9], "passthrough {passthrough}");
	}
}

/// In a source without `styp`, a video keyframe that continues the open group at a segment
/// boundary still rolls the segment, so the next keyframe starts another and audio rolls with it,
/// passthrough or unwrapped.
#[tokio::test(start_paused = true)]
async fn continuing_keyframe_rolls_the_segment() {
	let (_, (video_id, video_scale), (audio_id, _)) = bbb_init();
	let tick = video_scale.as_u64() / 24;
	let non_sync = 0x0001_0000;
	let init = bbb_init_with_edits(video_id, vec![media_edit(0)]);
	// Video presents 1; 6 and 9, opening a group; a sync sample at 8, continuing it; then 10.
	let video: [(u64, &[(u64, u32)]); 4] = [
		(0, &[(1, 0)]),
		(1, &[(5, 0), (7, non_sync)]),
		(3, &[(5, 0)]),
		(5, &[(5, 0)]),
	];
	for passthrough in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
		fmp4.decode(&init).unwrap();
		let name = catalog.snapshot().audio.renditions.keys().next().unwrap().clone();
		let mut track = consumer.track(&name).unwrap().subscribe(replay()).await.unwrap();
		// An audio fragment after each video one, in that video fragment's segment.
		for (index, (dts, samples)) in video.into_iter().enumerate() {
			let entries: Vec<_> = samples.iter().map(|&(cts, flags)| (cts * tick, flags, 0xA)).collect();
			fmp4.decode(&video_fragment(video_id, dts * tick, tick, &entries))
				.unwrap();
			let audio: TrackRun = (index as u64 * 1024, &[(0, 0, 0xB)]);
			fmp4.decode(&track_moof(audio_id, 1024, &[audio])).unwrap();
		}
		let _finished = fmp4.finish().unwrap();
		assert_eq!(
			drain_group_frames(&mut track),
			vec![1, 1, 1, 1],
			"a group per segment, passthrough {passthrough}"
		);
	}
}

#[test]
fn test_bbb_init_roundtrip() {
	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");
	let catalog = run_fmp4_passthrough(data);

	let video = catalog.video.renditions.values().next().unwrap();
	let Container::Cmaf { init, .. } = &video.container else {
		panic!("expected Cmaf container");
	};
	let (ftyp, moov) = decode_init(init);
	assert_eq!(ftyp.major_brand, mp4_atom::FourCC::new(b"isom"));
	assert_eq!(moov.trak.len(), 1);
	assert_eq!(moov.trak[0].tkhd.track_id, 1);
	assert_eq!(moov.trak[0].mdia.mdhd.timescale, 24000);
	let mvex = moov.mvex.as_ref().unwrap();
	assert_eq!(mvex.trex.len(), 1);
	assert_eq!(mvex.trex[0].track_id, 1);

	// Verify it round-trips through encode/decode
	let mut buf = Vec::new();
	ftyp.encode(&mut buf).unwrap();
	moov.encode(&mut buf).unwrap();
	let (ftyp2, moov2) = decode_init(&buf);
	assert_eq!(ftyp2.major_brand, mp4_atom::FourCC::new(b"isom"));
	assert_eq!(moov2.trak.len(), 1);

	let audio = catalog.audio.renditions.values().next().unwrap();
	let Container::Cmaf { init, .. } = &audio.container else {
		panic!("expected Cmaf container");
	};
	let (ftyp, moov) = decode_init(init);
	assert_eq!(ftyp.major_brand, mp4_atom::FourCC::new(b"isom"));
	assert_eq!(moov.trak.len(), 1);
	assert_eq!(moov.trak[0].tkhd.track_id, 2);
	assert_eq!(moov.trak[0].mdia.mdhd.timescale, 44100);
	let mvex = moov.mvex.as_ref().unwrap();
	assert_eq!(mvex.trex.len(), 1);
	assert_eq!(mvex.trex[0].track_id, 2);
}

#[test]
fn test_av1_catalog() {
	let data = include_bytes!("../../src/container/fmp4/test_data/av1.mp4");
	let catalog = run_fmp4_passthrough(data);

	assert_eq!(catalog.video.renditions.len(), 1);
	assert_eq!(catalog.audio.renditions.len(), 0);

	let video = catalog.video.renditions.values().next().unwrap();
	assert!(video.codec.to_string().starts_with("av01."), "codec: {}", video.codec);
	// The av1C's sequence header leaves the code points unspecified, but AV1 always states the range.
	let color = video.color.as_ref().expect("the range");
	assert_eq!(
		(color.primaries, color.range),
		(None, Some(::hang::catalog::ColorRange::Limited))
	);
	let Container::Cmaf { init, .. } = &video.container else {
		panic!("expected Cmaf container");
	};
	let (ftyp, moov) = decode_init(init);
	assert_eq!(ftyp.major_brand, mp4_atom::FourCC::new(b"isom"));
	assert_eq!(moov.trak.len(), 1);
	let mvex = moov.mvex.as_ref().unwrap();
	assert_eq!(mvex.trex.len(), 1);
	assert_eq!(mvex.trex[0].track_id, moov.trak[0].tkhd.track_id);
}

#[test]
fn test_vp9_catalog() {
	let data = include_bytes!("../../src/container/fmp4/test_data/vp9.mp4");
	let catalog = run_fmp4_passthrough(data);

	assert_eq!(catalog.video.renditions.len(), 1);
	assert_eq!(catalog.audio.renditions.len(), 0);

	let video = catalog.video.renditions.values().next().unwrap();
	assert!(video.codec.to_string().starts_with("vp09."), "codec: {}", video.codec);
	let Container::Cmaf { init, .. } = &video.container else {
		panic!("expected Cmaf container");
	};
	let (ftyp, moov) = decode_init(init);
	assert_eq!(ftyp.major_brand, mp4_atom::FourCC::new(b"isom"));
	assert_eq!(moov.trak.len(), 1);
	let mvex = moov.mvex.as_ref().unwrap();
	assert_eq!(mvex.trex.len(), 1);
	assert_eq!(mvex.trex[0].track_id, moov.trak[0].tkhd.track_id);
}

/// Every fragment restates its decode time, so a stale one puts two different samples on the same
/// timestamp, which a decoder reads as an undeclared hole and resets on. ffmpeg writes exactly that
/// when `frag_every_frame` interleaves audio and video, so refuse the fragment rather than publish
/// the collision.
#[test]
fn non_advancing_fragment_decode_time_is_rejected() {
	let _clock = crate::support::mock();
	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");
	let (ftyp, moov) = decode_init(data);
	let mut init = Vec::new();
	ftyp.encode(&mut init).unwrap();
	moov.encode(&mut init).unwrap();

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	fmp4.decode(&init).unwrap();

	// An advancing pair imports, one AAC frame apart.
	fmp4.decode(&audio_fragment(3072, 1024, 327)).unwrap();
	fmp4.decode(&audio_fragment(4096, 1024, 361)).unwrap();

	// A third fragment repeating the previous decode time is a different sample landing on the
	// same timestamp.
	let err = fmp4.decode(&audio_fragment(4096, 1024, 339)).unwrap_err();
	assert!(
		matches!(
			err,
			moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::NonMonotonicDecodeTime {
				track: 2,
				decode_time,
				previous,
			}) if decode_time == moq_net::Timestamp::from_scale(4096, 44100).unwrap()
				&& previous == decode_time
		),
		"expected a non-monotonic decode time, got {err:?}"
	);
}

#[test]
fn rejected_fragment_keeps_the_first_error() {
	let _clock = crate::support::mock();
	let (ftyp, moov) = decode_init(include_bytes!("../../src/container/fmp4/test_data/bbb.mp4"));
	let mut init = Vec::new();
	ftyp.encode(&mut init).unwrap();
	moov.encode(&mut init).unwrap();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	fmp4.decode(&init).unwrap();
	fmp4.decode(&audio_fragment(4096, 1024, 327)).unwrap();
	let err = fmp4.decode(&audio_fragment(3000, 1024, 327)).unwrap_err();
	for time in [3500, 5120] {
		assert_eq!(
			fmp4.decode(&audio_fragment(time, 1024, 327)).unwrap_err().to_string(),
			err.to_string()
		);
	}
}

/// Like [`audio_fragment`] but carrying `samples` samples, the shape a real segmenter emits.
fn audio_fragment_samples(base_media_decode_time: u64, duration: u32, size: u32, samples: usize) -> Vec<u8> {
	let moof = mp4_atom::Moof {
		mfhd: mp4_atom::Mfhd { sequence_number: 0 },
		traf: vec![mp4_atom::Traf {
			tfhd: mp4_atom::Tfhd {
				track_id: 2,
				default_sample_duration: Some(duration),
				default_sample_size: Some(size),
				..Default::default()
			},
			tfdt: Some(mp4_atom::Tfdt { base_media_decode_time }),
			trun: vec![mp4_atom::Trun {
				data_offset: None,
				samples: vec![mp4_atom::TrunEntry::default(); samples].into(),
			}],
			..Default::default()
		}],
	};

	let mut buf = Vec::new();
	moof.encode(&mut buf).unwrap();
	mp4_atom::Mdat {
		data: vec![0xAA; size as usize * samples],
	}
	.encode(&mut buf)
	.unwrap();
	buf
}

/// A second moov is refused before the first fragment too, while the reservation is still held.
#[test]
fn a_second_moov_is_refused() {
	let _clock = crate::support::mock();
	let (init, _, _) = bbb_init();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());

	fmp4.decode(&init).unwrap();
	let err = fmp4.decode(&init).unwrap_err();
	assert!(
		matches!(
			err,
			moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::DuplicateMoov)
		),
		"{err:?}"
	);
}

#[test]
fn an_unknown_subtitle_track_does_not_refuse_supported_media() {
	let _clock = crate::support::mock();
	use mp4_atom::{DecodeMaybe, Encode};
	let mut cursor = std::io::Cursor::new(include_bytes!("../../src/container/fmp4/test_data/bbb.mp4"));
	let mut input = Vec::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).unwrap() {
		if let mp4_atom::Any::Moov(mut moov) = atom {
			let mut subtitle = moov.trak[0].clone();
			subtitle.tkhd.track_id = 99;
			subtitle.mdia.hdlr.handler = b"sbtl".into();
			moov.trak.push(subtitle);
			moov.encode(&mut input).unwrap();
			break;
		} else {
			atom.encode(&mut input).unwrap();
		}
	}
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	importer.decode(&input).unwrap();
	let _finished = importer.finish().unwrap();
	assert!(!catalog.snapshot().video.renditions.is_empty());
	assert!(catalog.snapshot().text.renditions.is_empty());
}

fn webvtt_input(payload: Vec<u8>, duration: u32) -> Vec<u8> {
	let mut input = webvtt_init("WEBVTT");
	input.extend(webvtt_fragment(250, &[payload], duration));
	input
}

#[tokio::test(start_paused = true)]
async fn webvtt_samples_become_timed_text_with_source_metadata() {
	let mut cue = subtitle_box(b"iden", b"cue-1");
	cue.extend(subtitle_box(b"sttg", b"align:start"));
	cue.extend(subtitle_box(b"payl", b"Hello"));
	let payload = subtitle_box(b"vttc", &cue);
	let input = webvtt_input(payload, 1250);
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	importer.decode(&input).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	assert_eq!(snapshot.text.renditions.len(), 1);
	let (name, config) = snapshot.text.renditions.iter().next().unwrap();
	assert_eq!(config.lang.as_deref(), Some("en"));
	assert_eq!(
		config.label.as_deref(),
		Some("English captions"),
		"hdlr name, not the vlab source"
	);
	assert_eq!(config.role, ::hang::catalog::TextRole::Subtitle);
	let track = consumer
		.track(name)
		.unwrap()
		.subscribe(moq_net::track::Subscription::default())
		.await
		.unwrap();
	let mut reader = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let frame = reader.read_frame().await.unwrap().unwrap();
	assert_eq!(frame.timestamp.as_micros().unwrap(), 250_000);
	assert_eq!(
		&frame.payload[..],
		b"WEBVTT\n\ncue-1\n00:00:00.250 --> 00:00:01.500 align:start\nHello\n\n"
	);
}

#[test]
fn malformed_webvtt_samples_are_refused() {
	let _clock = crate::support::mock();
	let payl = subtitle_box(b"payl", b"hello");
	let mut duplicate = payl.clone();
	duplicate.extend_from_slice(&payl);
	for (payload, duration) in [
		(Vec::new(), 1250),
		(vec![0, 0, 0, 4], 1250),
		(subtitle_box(b"vttc", &[]), 1250),
		(subtitle_box(b"vttc", &duplicate), 1250),
		(subtitle_box(b"vttc", &subtitle_box(b"payl", b"\xff")), 1250),
		// Inline timestamps need `ctim` to anchor them.
		(subtitle_box(b"vttc", &subtitle_box(b"payl", b"a <00:01.000>b")), 1250),
	] {
		let input = webvtt_input(payload, duration);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		assert!(importer.decode(&input).is_err());
	}
}

#[test]
fn empty_and_multiple_webvtt_cues_are_supported() {
	let _clock = crate::support::mock();
	let cue = subtitle_box(b"vttc", &subtitle_box(b"payl", b"hello"));
	let mut multiple = cue.clone();
	multiple.extend(cue);
	for payload in [subtitle_box(b"vtte", &[]), multiple] {
		let input = webvtt_input(payload, 1250);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		importer.decode(&input).unwrap();
		let _finished = importer.finish().unwrap();
		assert_eq!(catalog.snapshot().text.renditions.len(), 1);
	}
}

/// The WebVTT `Kind` header sets the role, and lone CR line terminators are accepted.
#[tokio::test(start_paused = true)]
async fn webvtt_kind_and_lone_cr_terminators() {
	let mut input = webvtt_init("WEBVTT\rKind: captions\r");
	input.extend(webvtt_fragment(
		250,
		&[subtitle_box(b"vttc", &subtitle_box(b"payl", b"Hello\rworld"))],
		1250,
	));
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	importer.decode(&input).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.text.renditions.iter().next().unwrap();
	assert_eq!(config.role, ::hang::catalog::TextRole::Caption);
	let track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let frame = reader.read_frame().await.unwrap().unwrap();
	assert_eq!(
		&frame.payload[..],
		b"WEBVTT\nKind: captions\n\n00:00:00.250 --> 00:00:01.500\nHello\nworld\n\n"
	);
}

/// A text fragment may not start inside the decode span of the previous fragment's samples.
#[test]
fn webvtt_fragment_overlapping_previous_samples_is_refused() {
	let _clock = crate::support::mock();
	let cue = subtitle_box(b"vttc", &subtitle_box(b"payl", b"hello"));
	for (start, valid) in [(1500, false), (2000, true)] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		importer.decode(&webvtt_init("WEBVTT")).unwrap();
		importer
			.decode(&webvtt_fragment(0, &[cue.clone(), cue.clone()], 1000))
			.unwrap();
		let result = importer.decode(&webvtt_fragment(start, std::slice::from_ref(&cue), 1000));
		assert_eq!(result.is_ok(), valid, "start {start}: {result:?}");
	}
}

/// A cue shorter than a millisecond keeps a positive WebVTT duration.
#[tokio::test(start_paused = true)]
async fn webvtt_sub_millisecond_cue_stays_positive() {
	// A 1 MHz track, so the cue can last 400 us.
	let (ftyp, mut moov) = decode_init(&webvtt_init("WEBVTT"));
	moov.trak[0].mdia.mdhd.timescale = 1_000_000;
	let mut init = Vec::new();
	ftyp.encode(&mut init).unwrap();
	moov.encode(&mut init).unwrap();
	init.extend(webvtt_fragment(
		250_200,
		&[subtitle_box(b"vttc", &subtitle_box(b"payl", b"hi"))],
		400,
	));
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	importer.decode(&init).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let name = snapshot.text.renditions.keys().next().unwrap();
	let track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let frame = reader.read_frame().await.unwrap().unwrap();
	assert_eq!(&frame.payload[..], b"WEBVTT\n\n00:00:00.250 --> 00:00:00.251\nhi\n\n");
}

async fn imported_webvtt(payload: Vec<u8>) -> bytes::Bytes {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	importer.decode(&webvtt_input(payload, 1250)).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let name = snapshot.text.renditions.keys().next().unwrap();
	let track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	reader.read_frame().await.unwrap().unwrap().payload
}

#[tokio::test(start_paused = true)]
async fn webvtt_ctim_rebases_inline_timestamps_to_the_sample_clock() {
	let mut cue = subtitle_box(b"ctim", b"00:00:10.000");
	cue.extend(subtitle_box(b"payl", b"Hello <00:00:10.500>world"));
	assert_eq!(
		&imported_webvtt(subtitle_box(b"vttc", &cue)).await[..],
		b"WEBVTT\n\n00:00:00.250 --> 00:00:01.500\nHello <00:00:00.750>world\n\n"
	);
}

#[tokio::test(start_paused = true)]
async fn webvtt_vtta_preserves_comments_in_sample_order() {
	let mut sample = subtitle_box(b"vtta", b"NOTE before");
	sample.extend(subtitle_box(b"vttc", &subtitle_box(b"payl", b"first")));
	sample.extend(subtitle_box(b"vtta", b"NOTE between"));
	sample.extend(subtitle_box(b"vttc", &subtitle_box(b"payl", b"second")));
	assert_eq!(
		&imported_webvtt(sample).await[..],
		b"WEBVTT\n\nNOTE before\n\n00:00:00.250 --> 00:00:01.500\nfirst\n\nNOTE between\n\n00:00:00.250 --> 00:00:01.500\nsecond\n\n"
	);
}

#[test]
fn malformed_webvtt_origins_and_comments_are_refused() {
	let _clock = crate::support::mock();
	let mut duplicate = subtitle_box(b"ctim", b"00:00:10.000");
	duplicate.extend(subtitle_box(b"ctim", b"00:00:10.000"));
	duplicate.extend(subtitle_box(b"payl", b"text"));
	let mut cases = vec![
		subtitle_box(b"vttc", &duplicate),
		subtitle_box(b"vtta", b"not a comment"),
		subtitle_box(b"vtta", b"NOTE invalid\0comment"),
		subtitle_box(b"vtta", b"NOTE 00:00.000 --> 00:01.000"),
		subtitle_box(b"vtta", b"\xff"),
	];
	for origin in [b"bad".as_slice(), b"00:60.000", b"\xff"] {
		let mut cue = subtitle_box(b"ctim", origin);
		cue.extend(subtitle_box(b"payl", b"text"));
		cases.push(subtitle_box(b"vttc", &cue));
	}
	for body in [
		b"before <00:00:09.999>origin".as_slice(),
		b"at <00:00:10.000>origin",
		b"at <00:00:11.250>end",
		b"after <00:00:11.251>end",
	] {
		let mut cue = subtitle_box(b"ctim", b"00:00:10.000");
		cue.extend(subtitle_box(b"payl", body));
		cases.push(subtitle_box(b"vttc", &cue));
	}
	for payload in cases {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		assert!(importer.decode(&webvtt_input(payload, 1250)).is_err());
	}
}

/// Import one TTML sample lasting 4 s from source time 100 s, returning its rendition and frame.
async fn imported_ttml(
	timebase: moq_mux::catalog::Timebase,
	broadcast: moq_net::broadcast::Producer,
	catalog: &moq_mux::catalog::Producer,
	consumer: &moq_net::broadcast::Consumer,
) -> (::hang::catalog::TextConfig, moq_mux::container::Frame) {
	let mut input = ttml_init("http://www.w3.org/ns/ttml", "", 1000);
	input.extend(webvtt_fragment(100_000, &[TTML.as_bytes().to_vec()], 4000));
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_timebase(timebase);
	importer.decode(&input).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.text.renditions.iter().next().unwrap();
	let track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	(config.clone(), reader.read_frame().await.unwrap().unwrap())
}

#[tokio::test(start_paused = true)]
async fn ttml_samples_become_timed_text_with_source_metadata() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let (config, frame) = imported_ttml(catalog.timebase(), broadcast, &catalog, &consumer).await;
	assert_eq!(config.format, ::hang::catalog::TextFormat::Ttml);
	assert_eq!(config.lang.as_deref(), Some("en"));
	assert_eq!(config.label.as_deref(), Some("English captions"));
	assert_eq!(config.jitter, Some(std::time::Duration::from_secs(4)));
	assert_eq!(frame.timestamp.as_micros().unwrap(), 100_000_000);
	assert_eq!(
		&frame.payload[..],
		br#"<tt xmlns="http://www.w3.org/ns/ttml" xml:lang="en"><body begin="00:01:40" end="00:01:44"><div begin="00:00:01"><p begin="0.5s" end="2s">Hello</p></div></body></tt>"#
	);
}

/// The source joins a catalog clock another input already fixed, so its TTML times move with it.
#[tokio::test(start_paused = true)]
async fn ttml_follows_a_shifted_source_clock() {
	let wall = kio::clock::wall();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	catalog
		.timebase()
		.place(moq_net::Timestamp::from_secs(10).unwrap(), wall)
		.unwrap();
	let timebase = catalog.timebase();
	timebase
		.place(moq_net::Timestamp::from_secs(100).unwrap(), wall)
		.unwrap();
	let (_, frame) = imported_ttml(timebase, broadcast, &catalog, &consumer).await;
	assert_eq!(frame.timestamp.as_micros().unwrap(), 10_000_000);
	assert_eq!(
		&frame.payload[..],
		br#"<tt xmlns="http://www.w3.org/ns/ttml" xml:lang="en"><body begin="00:00:10" end="00:00:14"><div begin="00:00:01"><p begin="0.5s" end="2s">Hello</p></div></body></tt>"#
	);
}

/// An `stpp` entry naming another XML namespace, or carrying image subsamples, skips only its track.
#[test]
fn unsupported_stpp_tracks_are_skipped() {
	let _clock = crate::support::mock();
	for (namespace, mime) in [("urn:example:not-ttml", ""), ("http://www.w3.org/ns/ttml", "image/png")] {
		let mut input = ttml_init(namespace, mime, 1000);
		input.extend(webvtt_fragment(0, &[TTML.as_bytes().to_vec()], 1000));
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		importer.decode(&input).unwrap();
		let _finished = importer.finish().unwrap();
		assert!(catalog.snapshot().text.renditions.is_empty(), "{namespace} {mime}");
	}
}

/// A document the profile refuses fails the import instead of publishing as TTML.
#[test]
fn ttml_documents_outside_the_profile_are_refused() {
	let _clock = crate::support::mock();
	for document in [
		r#"<tt xmlns="urn:example:not-ttml"/>"#,
		r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" ttp:timeBase="smpte"/>"#,
	] {
		let mut input = ttml_init("http://www.w3.org/ns/ttml", "", 1000);
		input.extend(webvtt_fragment(0, &[document.as_bytes().to_vec()], 1000));
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		assert!(importer.decode(&input).is_err(), "{document}");
	}
}

/// A 90 kHz sample start is not a whole microsecond; the body still begins at the serialized
/// frame timestamp.
#[tokio::test(start_paused = true)]
async fn ttml_body_begins_at_the_serialized_frame_timestamp() {
	let mut input = ttml_init("http://www.w3.org/ns/ttml", "", 90_000);
	input.extend(webvtt_fragment(9_000_001, &[TTML.as_bytes().to_vec()], 360_000));

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	importer.decode(&input).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let name = snapshot.text.renditions.keys().next().unwrap();
	let track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let frame = reader.read_frame().await.unwrap().unwrap();
	assert_eq!(frame.timestamp.as_micros().unwrap(), 100_000_011);
	let payload = std::str::from_utf8(&frame.payload).unwrap();
	assert!(
		payload.contains(r#"<body begin="00:01:40.000011" end="00:01:44.000011">"#),
		"{payload}"
	);
}

/// A fragment's final sample may have no duration. Each such sample ends at its track's next
/// `tfdt`. ffmpeg repeats an empty document at the same decode time for each fragment that passes
/// no subtitle time, and at 25 fps writes a cue that the next fragment ends where it starts; both
/// publish nothing.
#[tokio::test(start_paused = true)]
async fn durationless_ttml_samples_end_at_the_next_fragment() {
	let doc = || TTML.as_bytes().to_vec();
	let mut input = ttml_init("http://www.w3.org/ns/ttml", "", 1000);
	for (decode_time, sample, duration) in [
		(100_000, doc(), 0),
		(101_500, empty(), 0),
		(101_500, empty(), 0),
		(101_500, doc(), 0),
		(102_000, doc(), 0),
		(102_000, doc(), 250),
	] {
		input.extend(webvtt_fragment(decode_time, &[sample], duration));
	}

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	importer.decode(&input).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let name = snapshot.text.renditions.keys().next().unwrap();
	let track = consumer.track(name).unwrap().subscribe(replay()).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let mut spans = Vec::new();
	while let Some(frame) = reader.read_frame().await.unwrap() {
		let start = frame.timestamp.as_millis().unwrap();
		let payload = std::str::from_utf8(&frame.payload).unwrap();
		let body = payload
			.split("<body ")
			.nth(1)
			.unwrap()
			.split('>')
			.next()
			.unwrap()
			.to_string();
		spans.push((start, body));
	}
	assert_eq!(
		spans,
		[
			(100_000, r#"begin="00:01:40" end="00:01:41.5""#.to_string()),
			(101_500, r#"begin="00:01:41.5" end="00:01:42""#.to_string()),
			(102_000, r#"begin="00:01:42" end="00:01:42.25""#.to_string()),
		]
	);
}

/// At each cue start, ffmpeg's live TTML writes documents without cues that run past it, then
/// rewinds the `tfdt` for the cue's document. Samples without cues are dropped, so only cues are
/// checked for overlap, and a cue overlapping another is still refused.
#[tokio::test(start_paused = true)]
async fn ttml_samples_without_cues_are_dropped() {
	let doc = || TTML.as_bytes().to_vec();
	let bare = || br#"<tt xml:lang="" xmlns="http://www.w3.org/ns/ttml" />"#.to_vec();
	let import = |fragments: &[(u64, Vec<u8>, u32)]| {
		let mut input = ttml_init("http://www.w3.org/ns/ttml", "", 1000);
		for (decode_time, sample, duration) in fragments {
			input.extend(webvtt_fragment(*decode_time, std::slice::from_ref(sample), *duration));
		}
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		let result = importer.decode(&input);
		(result, importer, catalog, consumer)
	};

	let (result, importer, catalog, consumer) = import(&[
		(0, bare(), 100),
		(500, bare(), 67),
		(500, doc(), 0),
		(1500, empty(), 0),
		(1500, empty(), 0),
		(1500, bare(), 100),
		(1550, doc(), 450),
	]);
	result.unwrap();
	let _finished = importer.finish().unwrap();
	let name = catalog.snapshot().text.renditions.keys().next().unwrap().clone();
	let track = consumer.track(&name).unwrap().subscribe(replay()).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let mut spans = Vec::new();
	while let Some(frame) = reader.read_frame().await.unwrap() {
		let payload = std::str::from_utf8(&frame.payload).unwrap();
		let body = payload.split("<body ").nth(1).unwrap().split('>').next().unwrap();
		spans.push(body.to_string());
	}
	assert_eq!(
		spans,
		[
			r#"begin="00:00:00.5" end="00:00:01.5""#,
			r#"begin="00:00:01.55" end="00:00:02""#
		]
	);

	// Cues still may not overlap, whether the earlier one has a duration or the next tfdt ends it.
	for fragments in [
		[(0, doc(), 1000), (500, doc(), 1000)],
		[(500, doc(), 0), (400, doc(), 1000)],
	] {
		let (result, ..) = import(&fragments);
		assert!(
			matches!(
				result,
				Err(moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::InvalidSubtitle(
					_
				)))
			),
			"{result:?}"
		);
	}
}

#[tokio::test(start_paused = true)]
async fn declared_boundaries_do_not_split_passthrough_fragments() {
	for passthrough in [false, true] {
		let (init, (video_id, video_scale), _) = bbb_init();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
		import.decode(&init).unwrap();
		let snapshot = catalog.snapshot();
		let name = snapshot.video.renditions.keys().next().unwrap();
		let mut track = consumer.track(name).unwrap().subscribe(replay()).await.unwrap();
		let tick = video_scale.as_u64() / 24;
		let non_sync = 0x0001_0000;
		import
			.decode(&video_fragment(video_id, 0, tick, &[(0, 0, 0xA)]))
			.unwrap();
		import.cut().unwrap();
		import
			.decode(&video_fragment(
				video_id,
				tick,
				tick,
				&[(0, non_sync, 0xB), (0, 0, 0xC)],
			))
			.unwrap();
		import
			.decode(&video_fragment(video_id, 3 * tick, tick, &[(0, non_sync, 0xD)]))
			.unwrap();
		import
			.decode(&video_fragment(video_id, 4 * tick, tick, &[(0, 0, 0xE)]))
			.unwrap();
		let _finished = import.finish().unwrap();
		assert_eq!(
			drain_group_frames(&mut track),
			if passthrough { vec![3, 1] } else { vec![2, 2, 1] }
		);
	}
}

/// A cooperative stop between subtitle fragments discards a durationless TTML cue still waiting
/// for the next fragment's `tfdt`, finishing the track cleanly with already-published cues intact.
#[tokio::test(start_paused = true)]
async fn partial_finish_discards_held_ttml_cue_and_ends_text_track_cleanly() {
	let doc = || TTML.as_bytes().to_vec();
	let mut input = ttml_init("http://www.w3.org/ns/ttml", "", 1000);
	// Fragment 1 holds a durationless cue; fragment 2 ends cue 1 at 101_500 and holds cue 2.
	input.extend(webvtt_fragment(100_000, &[doc()], 0));
	input.extend(webvtt_fragment(101_500, &[doc()], 0));

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	importer.decode(&input).unwrap();
	let finished = importer.finish_partial().unwrap();
	assert!(
		finished.failed().is_empty(),
		"partial finish must not fail text tracks: {:?}",
		finished.failed()
	);

	let snapshot = catalog.snapshot();
	let name = snapshot.text.renditions.keys().next().unwrap();
	let track = consumer.track(name).unwrap().subscribe(replay()).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let mut frames = Vec::new();
	while let Some(frame) = reader.read_frame().await.unwrap() {
		frames.push(frame.timestamp.as_millis().unwrap());
	}
	assert_eq!(frames, [100_000]);
}

/// Published text cues raise catalog `jitter` monotonically (ignoring dropped cue-free documents),
/// including durationless cues as longer spans arrive, and honor `with_jitter`.
#[tokio::test(start_paused = true)]
async fn ttml_declares_fragment_jitter_and_honors_with_jitter() {
	let doc = || TTML.as_bytes().to_vec();
	let bare = || br#"<tt xml:lang="" xmlns="http://www.w3.org/ns/ttml" />"#.to_vec();
	let text_jitter =
		|catalog: &moq_mux::catalog::Producer| catalog.snapshot().text.renditions.values().next().unwrap().jitter;

	// Dropped cue-free documents (as ffmpeg emits before cues) must not lock jitter; a later
	// published durationless cue raises it to its actual span.
	{
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		importer
			.decode(&ttml_init("http://www.w3.org/ns/ttml", "", 1000))
			.unwrap();
		importer.decode(&webvtt_fragment(0, &[bare()], 100)).unwrap();
		importer.decode(&webvtt_fragment(500, &[bare()], 67)).unwrap();
		assert_eq!(text_jitter(&catalog), None);
		importer.decode(&webvtt_fragment(500, &[doc()], 0)).unwrap();
		assert_eq!(text_jitter(&catalog), None);
		importer.decode(&webvtt_fragment(1500, &[empty()], 0)).unwrap();
		assert_eq!(text_jitter(&catalog), Some(std::time::Duration::from_millis(1000)));
	}

	// Durationless cues: jitter rises monotonically to the longest held span and never decreases.
	{
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		importer
			.decode(&ttml_init("http://www.w3.org/ns/ttml", "", 1000))
			.unwrap();
		importer.decode(&webvtt_fragment(0, &[doc()], 0)).unwrap();
		assert_eq!(text_jitter(&catalog), None);
		importer.decode(&webvtt_fragment(500, &[doc()], 0)).unwrap();
		assert_eq!(text_jitter(&catalog), Some(std::time::Duration::from_millis(500)));
		importer.decode(&webvtt_fragment(3500, &[doc()], 0)).unwrap();
		assert_eq!(text_jitter(&catalog), Some(std::time::Duration::from_millis(3000)));
		importer.decode(&webvtt_fragment(4000, &[empty()], 0)).unwrap();
		assert_eq!(text_jitter(&catalog), Some(std::time::Duration::from_millis(3000)));
	}

	// `with_jitter` acts as a floor on text tracks too, while a longer published cue still raises it.
	for (fragment_ms, expected_ms) in [(1000, 2500), (4000, 4000)] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve())
			.with_jitter(std::time::Duration::from_millis(2500));
		importer
			.decode(&ttml_init("http://www.w3.org/ns/ttml", "", 1000))
			.unwrap();
		importer.decode(&webvtt_fragment(0, &[doc()], fragment_ms)).unwrap();
		assert_eq!(
			text_jitter(&catalog),
			Some(std::time::Duration::from_millis(expected_ms)),
			"fragment_ms: {fragment_ms}"
		);
	}

	// Trailing cue-free gaps (`vtte`) in a durationed WebVTT fragment still count toward how late
	// the published cue (`vttc`) arrives once the whole fragment finishes muxing.
	{
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		importer.decode(&webvtt_init("WEBVTT\n")).unwrap();
		let vtte = subtitle_box(b"vtte", &[]);
		let vttc = subtitle_box(b"vttc", &subtitle_box(b"payl", b"Hello"));
		// 4 s fragment: vtte [0..1s], vttc [1..2s], vtte [2..3s], vtte [3..4s].
		// The cue at 1 s waits until 4 s (3 s behind its timestamp).
		importer
			.decode(&webvtt_fragment(0, &[vtte.clone(), vttc, vtte.clone(), vtte], 1000))
			.unwrap();
		assert_eq!(text_jitter(&catalog), Some(std::time::Duration::from_millis(3000)));
	}
}

/// A single text moof with one sample per traf (decode time, composition offset, duration, payload).
fn text_runs(runs: &[(u64, i64, u32, &[u8])]) -> Vec<u8> {
	let mut moof = mp4_atom::Moof {
		mfhd: mp4_atom::Mfhd { sequence_number: 1 },
		traf: runs
			.iter()
			.map(|&(dts, cts, duration, data)| mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id: 1,
					default_sample_duration: Some(duration),
					default_sample_size: Some(data.len() as u32),
					..Default::default()
				},
				tfdt: Some(mp4_atom::Tfdt {
					base_media_decode_time: dts,
				}),
				trun: vec![mp4_atom::Trun {
					data_offset: Some(0),
					samples: vec![mp4_atom::TrunEntry {
						cts: Some(cts),
						..Default::default()
					}]
					.into(),
				}],
				..Default::default()
			})
			.collect(),
	};
	let mut buf = Vec::new();
	moof.encode(&mut buf).unwrap();
	let mut data = Vec::new();
	for (traf, &(_, _, _, payload)) in moof.traf.iter_mut().zip(runs) {
		traf.trun[0].data_offset = Some((buf.len() + 8 + data.len()) as i32);
		data.extend_from_slice(payload);
	}
	buf.clear();
	moof.encode(&mut buf).unwrap();
	mp4_atom::Mdat { data }.encode(&mut buf).unwrap();
	buf
}

#[tokio::test(start_paused = true)]
async fn webvtt_jitter_tracks_received_gaps_across_trafs_in_one_moof() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	importer.decode(&webvtt_init("WEBVTT")).unwrap();
	let gap = subtitle_box(b"vtte", &[]);
	let cue = subtitle_box(b"vttc", &subtitle_box(b"payl", b"Hello"));
	let fragment = text_runs(&[(0, 0, 1000, &cue), (1000, 0, 3000, &gap), (4000, 0, 0, &gap)]);
	let jitter = || catalog.snapshot().text.renditions.values().next().unwrap().jitter;
	// A partial mdat must not count the unread trailing gap. The last traf has no duration.
	let (head, tail) = fragment.split_at(fragment.len() - 2 * gap.len());
	importer.decode(head).unwrap();
	assert_eq!(jitter(), Some(std::time::Duration::from_secs(1)));
	importer.decode(tail).unwrap();
	assert_eq!(jitter(), Some(std::time::Duration::from_secs(4)));
	importer.decode(&webvtt_fragment(4000, &[gap], 5000)).unwrap();
	assert_eq!(jitter(), Some(std::time::Duration::from_secs(4)));
	let _finished = importer.finish().unwrap();
}

#[tokio::test(start_paused = true)]
async fn webvtt_skipped_cue_neither_raises_jitter_nor_starts_a_fragment_span() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	importer.decode(&webvtt_init("WEBVTT")).unwrap();
	let cue = subtitle_box(b"vttc", &subtitle_box(b"payl", b"Hello"));
	importer.decode(&text_runs(&[(0, 1000, 1000, &cue)])).unwrap();
	// The first sample repeats the previous group's presentation timestamp. Only the second
	// opens a new group, so this fragment contributes just that cue's one second.
	importer
		.decode(&text_runs(&[(1000, 0, 10000, &cue), (11000, 0, 1000, &cue)]))
		.unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.text.renditions.iter().next().unwrap();
	assert_eq!(config.jitter, Some(std::time::Duration::from_secs(1)));
	let track = consumer.track(name).unwrap().subscribe(replay()).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let mut times = Vec::new();
	while let Some(frame) = reader.read_frame().await.unwrap() {
		times.push(frame.timestamp.as_millis().unwrap());
	}
	assert_eq!(times, [1000, 11000]);
}

#[tokio::test(start_paused = true)]
async fn webvtt_jitter_does_not_restore_a_removed_rendition_or_stop_import() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	let cue = subtitle_box(b"vttc", &subtitle_box(b"payl", b"Hello"));
	importer.decode(&webvtt_input(cue.clone(), 1000)).unwrap();
	assert_eq!(catalog.snapshot().text.renditions.len(), 1);
	catalog.modify(None).unwrap().text.renditions.clear();
	importer.decode(&webvtt_fragment(1250, &[cue], 2000)).unwrap();
	assert!(catalog.snapshot().text.renditions.is_empty());
	let _finished = importer.finish().unwrap();
}
