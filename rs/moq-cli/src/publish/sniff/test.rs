use std::time::Duration;

use tokio::io::AsyncWriteExt;

use super::super::{Publication, Publish, PublishFormat, Source, decode};

const TS: &[u8] = include_bytes!("../../../../moq-mux/src/container/ts/test_data/bbb.ts");
const FMP4: &[u8] = include_bytes!("../../../../moq-mux/src/container/fmp4/test_data/bbb.mp4");
const MP4: &[u8] = include_bytes!("../../../../moq-mux/src/container/mp4/test_data/faststart.mp4");
const FLV: &[u8] = &[b'F', b'L', b'V', 1, 5, 0, 0, 0, 9, 0, 0, 0, 0];
const MKV: &[u8] = &[
	0x1a, 0x45, 0xdf, 0xa3, 0x01, 0, 0, 0, 0, 0, 0, 0x1f, 0x42, 0x86, 0x81, 1,
];
/// An access unit delimiter, then the start of a SPS.
const H264: &[u8] = &[0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x67, 0x64, 0, 0x1f, 0xac];

const IMPORT_TS: &[PublishFormat] = &[
	PublishFormat::Ts { program: None },
	PublishFormat::TsPassthrough { pcr_pid: None },
];

/// Import `input` as `format`, written `chunk` bytes at a time, returning how it failed or `None`
/// while it still reads. The pipe stays open when `live`, as a live feed's does.
async fn import(format: PublishFormat, input: &[u8], chunk: usize, live: bool) -> Option<String> {
	let origin = moq_tokio::origin::spawn();
	let identity = moq_net::Identity::random();
	let publish = Publish::stdin(&origin, "demo", identity, &format, Default::default()).unwrap();
	run(publish, input, chunk, live).await
}

async fn run(publish: Publish, input: &[u8], chunk: usize, live: bool) -> Option<String> {
	let Source::Stream { decoder, catalog } = publish.source else {
		panic!("expected a stream source");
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
	let decoding = decode(decoder, catalog, stdout, Publication::default());
	let importing = async {
		tokio::select! {
			biased;
			result = decoding => result,
			() = async { feed.await; std::future::pending().await } => unreachable!(),
		}
	};
	kio::clock::timeout(Duration::from_secs(60), importing)
		.await
		.ok()?
		.err()
		.map(|err| format!("{err:#}"))
}

/// Each container in the wrong importer fails naming the right one, whether or not the input ever
/// ends and however small the reads, and the right one is left alone.
#[tokio::test(start_paused = true)]
async fn the_wrong_container_names_the_right_import() {
	let fmp4 = PublishFormat::Fmp4 { cmaf: false };
	let ts = IMPORT_TS[0];
	for (format, input, expected) in [
		(ts, FMP4, "`import fmp4`"),
		(IMPORT_TS[1], FMP4, "`import fmp4`"),
		(ts, MP4, "`import mp4`"),
		(ts, FLV, "`import flv`"),
		(ts, MKV, "does not support"),
		(fmp4, TS, "`import ts`"),
		(fmp4, FLV, "`import flv`"),
		(fmp4, H264, "`import h264`"),
		(fmp4, MP4, "`import mp4`"),
		(PublishFormat::Mp4, TS, "`import ts`"),
		(PublishFormat::Flv, FMP4, "`import fmp4`"),
		(PublishFormat::Flv, TS, "`import ts`"),
		(PublishFormat::H264, TS, "`import ts`"),
		(PublishFormat::H264, FMP4, "`import fmp4`"),
		(PublishFormat::H264, MKV, "does not support"),
	] {
		for live in [true, false] {
			for chunk in [1000, usize::MAX] {
				let err = import(format, input, chunk, live).await;
				let err = err.unwrap_or_else(|| panic!("{expected}, live {live}: nothing failed"));
				assert!(err.contains(expected), "live {live}: {err}");
			}
		}
	}
	for (format, input) in [
		(ts, TS),
		(IMPORT_TS[1], TS),
		(fmp4, crate::publish::tests::AV1),
		(PublishFormat::Mp4, MP4),
		(PublishFormat::Flv, FLV),
		(PublishFormat::H264, H264),
	] {
		assert_eq!(import(format, input, 1000, true).await, None);
	}
}

/// `--program all` waits for programs rather than one catalog, so it checks its input alike.
#[tokio::test(start_paused = true)]
async fn every_program_checks_its_input() {
	for live in [true, false] {
		let origin = moq_tokio::origin::spawn();
		let publish = Publish::ts_programs(origin, moq_net::Path::from_static("demo"), Default::default());
		let err = run(publish, FMP4, 1000, live).await.expect("fMP4 is not TS");
		assert!(err.contains("`import fmp4`"), "live {live}: {err}");
	}
}

/// TS behind less junk than the window still imports, even junk that opens like Annex B as a feed
/// joined mid-packet can, while junk past the window fails a live import.
#[tokio::test(start_paused = true)]
async fn ts_may_start_late_but_must_sync() {
	// Sync bytes a packet apart by chance, which must not count as sync.
	let mut junk: Vec<u8> = (0..70_000u32)
		.map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
		.collect();
	junk[..5].copy_from_slice(&[0, 0, 0, 1, 0x09]);
	(junk[500], junk[688]) = (0x47, 0x47);

	for format in IMPORT_TS {
		let late = [&junk[..60_000], TS].concat();
		assert_eq!(import(*format, &late, 1000, true).await, None);
	}
	let err = import(IMPORT_TS[0], &junk[..60_000], 1000, true).await;
	assert_eq!(err, None, "still inside the window");
	junk[..5].fill(0xff);
	let err = import(IMPORT_TS[0], &junk, 1000, true).await.expect("never syncs");
	assert!(err.contains("not MPEG-TS"), "{err}");
}

/// TS in packets no importer reads names their size, from the first read that shows it.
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
		for format in IMPORT_TS {
			for (chunk, input) in [(1000, &wide[..size * 6]), (usize::MAX, &wide[..])] {
				let err = import(*format, input, chunk, true).await.expect("no importer reads it");
				assert!(err.contains(&format!("MPEG-TS in {size}-byte packets")), "{err}");
			}
		}
		let err = import(PublishFormat::Flv, &wide, 1000, true).await.expect("not FLV");
		assert!(err.contains("`import ts`"), "{err}");
	}
}

/// A box whose size reads as a start code is still MP4, and a program stream is not H.264.
#[tokio::test(start_paused = true)]
async fn a_box_size_is_not_a_start_code() {
	let sized = [0, 0, 0, 1, b'm', b'd', b'a', b't', 0, 0, 0, 0, 0, 0, 1, 0];
	let small = [0, 0, 1, 0x1c, b'f', b'r', b'e', b'e', 0, 0, 0, 0];
	let program = [0, 0, 1, 0xba, 0x44, 0, 4, 0, 4, 1];
	for input in [&sized[..], &small, &program] {
		assert_eq!(super::Container::detect(input), None, "{input:02x?}");
	}
}
