use std::time::Duration;

use tokio::io::AsyncWriteExt;

use super::super::{Pending, Publication, Publish, PublishFormat, Source, decode};

const TS: &[u8] = include_bytes!("../../../../moq-mux/src/container/ts/test_data/bbb.ts");
const FMP4: &[u8] = include_bytes!("../../../../moq-mux/src/container/fmp4/test_data/bbb.mp4");
const MP4: &[u8] = include_bytes!("../../../../moq-mux/src/container/mp4/test_data/faststart.mp4");
const FLV: &[u8] = &[b'F', b'L', b'V', 1, 5, 0, 0, 0, 9, 0, 0, 0, 0];
const MKV: &[u8] = &[
	0x1a, 0x45, 0xdf, 0xa3, 0x01, 0, 0, 0, 0, 0, 0, 0x1f, 0x42, 0x86, 0x81, 1,
];
/// An access unit delimiter, then the start of a SPS.
const H264: &[u8] = &[0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x67, 0x64, 0, 0x1f, 0xac];

const IMPORT_TS: PublishFormat = PublishFormat::Ts { program: None };
const PASSTHROUGH: PublishFormat = PublishFormat::TsPassthrough { pcr_pid: None };
const IMPORT_FMP4: PublishFormat = PublishFormat::Fmp4 { cmaf: false };

#[derive(Debug, PartialEq)]
enum Outcome {
	/// Still waiting for more input.
	Reading,
	Imported,
	Failed(String),
}

impl Outcome {
	#[track_caller]
	fn assert_failed(self, expected: &str) {
		assert!(
			matches!(&self, Self::Failed(err) if err.contains(expected)),
			"expected {expected:?}: {self:?}"
		);
	}
}

/// Import `input` as `format`, written `chunk` bytes at a time, also returning whether it announced.
/// The pipe stays open when `live`, as a live feed's does.
async fn import(format: PublishFormat, input: &[u8], chunk: usize, live: bool) -> (Outcome, bool) {
	let origin = moq_tokio::origin::spawn();
	let mut announced = origin.consume().announced();
	let identity = moq_net::Identity::random();
	let publish = Publish::stdin(&origin, "demo", identity, &format, Default::default()).unwrap();
	let mut seen = false;
	let outcome = tokio::select! {
		biased;
		// Watched throughout, since a failed import retracts what it announced.
		() = async {
			announced.next().await;
			seen = true;
			std::future::pending().await
		} => unreachable!(),
		outcome = run(publish, input, chunk, live) => outcome,
	};
	(outcome, seen)
}

async fn run(publish: Publish, input: &[u8], chunk: usize, live: bool) -> Outcome {
	let Source::Stream { decoder, catalog } = publish.source else {
		panic!("expected a stream source");
	};
	let publication = Publication {
		pending: publish.route.clone().map(|route| Pending::new(route).unwrap()),
		// Keeps the broadcast announced.
		control: publish.route,
		..Default::default()
	};
	let (mut stdin, stdout) = tokio::io::duplex(1024 * 1024);
	let feed = async move {
		for chunk in input.chunks(chunk) {
			// The import stops reading once it fails.
			if stdin.write_all(chunk).await.is_err() {
				return;
			}
			tokio::task::yield_now().await;
		}
		if live {
			std::future::pending::<()>().await;
		}
	};
	let importing = async {
		tokio::select! {
			biased;
			result = decode(decoder, catalog, stdout, publication) => result,
			() = async { feed.await; std::future::pending().await } => unreachable!(),
		}
	};
	match kio::clock::timeout(Duration::from_secs(60), importing).await {
		Err(_) => Outcome::Reading,
		Ok(Ok(())) => Outcome::Imported,
		Ok(Err(err)) => Outcome::Failed(format!("{err:#}")),
	}
}

/// Each container in the wrong importer fails unannounced naming the right one, whether or not the
/// input ever ends and however small the reads.
#[tokio::test(start_paused = true)]
async fn the_wrong_container_names_the_right_import() {
	for (format, input, expected) in [
		(IMPORT_TS, FMP4, "`import fmp4`"),
		(PASSTHROUGH, FMP4, "`import fmp4`"),
		(IMPORT_TS, MP4, "`import mp4`"),
		(IMPORT_TS, FLV, "`import flv`"),
		(IMPORT_TS, MKV, "does not support"),
		(IMPORT_FMP4, TS, "`import ts`"),
		(IMPORT_FMP4, FLV, "`import flv`"),
		(IMPORT_FMP4, H264, "`import h264`"),
		(IMPORT_FMP4, MP4, "`import mp4`"),
		(PublishFormat::Mp4, TS, "`import ts`"),
		(PublishFormat::Flv, FMP4, "`import fmp4`"),
		(PublishFormat::Flv, TS, "`import ts`"),
		(PublishFormat::H264, TS, "`import ts`"),
		(PublishFormat::H264, FMP4, "`import fmp4`"),
		(PublishFormat::H264, MKV, "does not support"),
	] {
		for live in [true, false] {
			for chunk in [188, 1000, usize::MAX] {
				let (outcome, announced) = import(format, input, chunk, live).await;
				outcome.assert_failed(expected);
				assert!(!announced, "{expected}, live {live}, chunk {chunk}");
			}
		}
	}
}

/// The right container is left alone.
#[tokio::test(start_paused = true)]
async fn the_right_container_imports() {
	for (format, input) in [
		(IMPORT_TS, TS),
		(PASSTHROUGH, TS),
		(IMPORT_FMP4, crate::publish::tests::AV1),
		(PublishFormat::Mp4, MP4),
		(PublishFormat::Mp4, crate::publish::tests::AV1),
	] {
		for chunk in [188, 1000, usize::MAX] {
			assert_eq!(import(format, input, chunk, true).await, (Outcome::Reading, true));
		}
	}
	// Too short to declare a track.
	for (format, input) in [(PublishFormat::Flv, FLV), (PublishFormat::H264, H264)] {
		assert_eq!(import(format, input, 1000, true).await, (Outcome::Reading, false));
	}
}

/// `--program all` waits for programs rather than one catalog, so it checks its input alike.
#[tokio::test(start_paused = true)]
async fn every_program_checks_its_input() {
	let programs = || {
		let origin = moq_tokio::origin::spawn();
		Publish::ts_programs(origin, moq_net::Path::from_static("demo"), Default::default())
	};
	for live in [true, false] {
		run(programs(), FMP4, 1000, live).await.assert_failed("`import fmp4`");
	}
	run(programs(), H264, 1000, false).await.assert_failed("`import h264`");
	run(programs(), &[0xff; 70_000], 1000, true)
		.await
		.assert_failed("not MPEG-TS");
}

/// TS behind less junk than the window still imports, even junk that opens like Annex B as a feed
/// joined mid-packet can, while a window of junk fails a live import.
#[tokio::test(start_paused = true)]
async fn ts_may_start_late_but_must_sync() {
	let mut junk: Vec<u8> = (0..70_000u32)
		.map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
		.collect();
	junk[..5].copy_from_slice(&[0, 0, 0, 1, 0x09]);
	// Sync bytes a packet apart by chance, which must not count as sync.
	(junk[500], junk[688]) = (0x47, 0x47);

	for format in [IMPORT_TS, PASSTHROUGH] {
		for chunk in [188, 1000, usize::MAX] {
			let late = [&junk[..60_000], TS].concat();
			assert_eq!(import(format, &late, chunk, true).await, (Outcome::Reading, true));
		}
	}
	let (outcome, _) = import(IMPORT_TS, &junk[..60_000], 1000, true).await;
	assert_eq!(outcome, Outcome::Reading, "still inside the window");
	import(IMPORT_TS, &junk, 1000, true)
		.await
		.0
		.assert_failed("`import h264`");
	junk[..5].fill(0xff);
	import(IMPORT_TS, &junk, 1000, true)
		.await
		.0
		.assert_failed("not MPEG-TS");
}

/// TS in packets no importer reads names their size, however much one read shows.
#[tokio::test(start_paused = true)]
async fn wide_ts_packets_are_named() {
	for (size, lead) in [(192, 4), (204, 0)] {
		let wide: Vec<u8> = TS
			.chunks(188)
			.flat_map(|packet| {
				let mut wide = vec![0; lead];
				wide.extend_from_slice(packet);
				wide.resize(size, 0);
				wide
			})
			.collect();
		for format in [IMPORT_TS, PASSTHROUGH] {
			for chunk in [1000, usize::MAX] {
				let (outcome, _) = import(format, &wide, chunk, true).await;
				outcome.assert_failed(&format!("{size}-byte packets"));
			}
		}
		import(PublishFormat::Flv, &wide, 1000, true)
			.await
			.0
			.assert_failed("`import ts`");
	}
}

/// The verdict on a signature does not depend on how much is read with it.
#[test]
fn a_signature_outranks_ts_behind_it() {
	let input = [FLV, TS].concat();
	assert_eq!(super::Container::detect(&input), Some(super::Container::Flv));
	assert_eq!(super::Container::detect(FLV), Some(super::Container::Flv));
}

/// A box whose size reads as a start code is still MP4, and a program stream is not H.264.
#[test]
fn a_box_size_is_not_a_start_code() {
	let sized = [0, 0, 0, 1, b'm', b'd', b'a', b't', 0, 0, 0, 0, 0, 0, 1, 0];
	let small = [0, 0, 1, 0x1c, b'f', b'r', b'e', b'e', 0, 0, 0, 0];
	let program = [0, 0, 1, 0xba, 0x44, 0, 4, 0, 4, 1];
	for input in [&sized[..], &small, &program] {
		assert_eq!(super::Container::detect(input), None, "{input:02x?}");
	}
}
