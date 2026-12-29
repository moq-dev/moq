//! What following a playlist holds beside its text, counted on the heap and swept over how long
//! the playlist is and where the import cursor stands in it.

use super::*;

/// Measure `f` with logging off on this thread. A `traced_test` elsewhere in the process leaves a
/// global subscriber behind, whose formatting would count toward what the import holds.
fn measure<T>(f: impl FnOnce() -> T) -> (T, moq_mux::fuzz::Usage) {
	tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
		moq_mux::fuzz::measure(f)
	})
}

/// A live window of `count` gaps, which import without a fetch. Every name is as long.
fn gaps(count: usize) -> String {
	let mut text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"800@0\"\n".to_string();
	for index in 0..count {
		text.push_str(&format!(
			"#EXT-X-GAP\n#EXT-X-DATERANGE:ID=\"a\",X-ONE=1,X-TWO=2\n#EXTINF:2.0,\n#EXT-X-BYTERANGE:100@0\n{index:08}.m4s\n"
		));
	}
	text
}

/// The most bytes importing `text` from `cursor` holds beside it.
fn imported(text: &str, count: usize, cursor: usize) -> usize {
	let mut track = track_state();
	track.next_sequence = Some(cursor as u64);
	let base = track.playlist.clone();
	let fetcher = fetcher(&base);
	let (consumed, usage) = measure(|| {
		let playlist = Media::parse(text.as_bytes()).unwrap();
		futures_util::FutureExt::now_or_never(track.consume_segments(&fetcher, &playlist, &base))
	});
	assert_eq!(consumed.expect("a gap is not fetched").unwrap(), count - cursor);
	assert_eq!(track.next_sequence, Some(count as u64));
	usage.peak
}

/// Beside the text, an import holds the segment it is on: as much for a long playlist as a short
/// one, wherever its cursor stands.
#[test]
fn an_import_holds_one_segment_beside_the_text() {
	// Allocates what the process does only once.
	imported(&gaps(4), 4, 0);

	let one = imported(&gaps(4), 4, 2);
	for count in [1_000, 8_000, 32_000] {
		let text = gaps(count);
		for cursor in [0, count / 2, count - 3, count] {
			let held = imported(&text, count, cursor);
			assert!(
				held <= one,
				"{count} segments from {cursor}: {held} bytes beside {} of text, {one} for a short playlist",
				text.len()
			);
		}
	}
}

/// A whole reload, fetch included, holds no more than fetching the text does.
#[test]
fn a_reload_holds_what_its_fetch_does() {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap();
	let dir = tempfile::tempdir().unwrap();
	let url = Url::from_file_path(dir.path().join("media.m3u8")).unwrap();
	let fetcher = fetcher(&url);
	let reload = |count: usize| {
		std::fs::write(dir.path().join("media.m3u8"), gaps(count)).unwrap();
		let (fetched, fetch) = measure(|| runtime.block_on(fetcher.playlist(url.clone())));
		drop(fetched.unwrap());

		let mut track = track_state();
		track.playlist = url.clone();
		track.next_sequence = Some(0);
		let (imported, usage) = measure(|| runtime.block_on(track.ingest(&fetcher, &mut None)));
		assert_eq!(imported.unwrap(), count);
		(fetch.peak, usage.peak)
	};
	reload(4);

	let (_, short) = reload(4);
	for count in [1_000, 8_000, 32_000] {
		let (fetch, reload) = reload(count);
		assert!(
			reload <= fetch + short,
			"{count} segments: a reload held {reload} bytes, its fetch {fetch}"
		);
	}
}

/// Choosing from a master playlist holds the variants chosen, not the ones passed over.
#[test]
fn a_selection_holds_only_what_it_chose() {
	let select = |count: usize| {
		let mut text = "#EXTM3U\n".to_string();
		for index in 0..count {
			text.push_str(&format!(
				"#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"other\",NAME=\"{index}\",URI=\"{index}.m3u8\"\n\
				#EXT-X-STREAM-INF:BANDWIDTH={},RESOLUTION=1280x720,CODECS=\"avc1.4d401f\"\n{index}.m3u8\n",
				index + 1
			));
		}
		let (chosen, usage) = measure(|| {
			let master = Master::parse(text.as_bytes()).unwrap().unwrap();
			assert_eq!(master.audio("aud").count(), 0);
			select_variants(master).len()
		});
		assert_eq!(chosen, 1);
		usage.peak
	};
	select(1);

	let one = select(1);
	for count in [1_000, 8_000, 32_000] {
		assert_eq!(select(count), one, "{count} variants");
	}
}
