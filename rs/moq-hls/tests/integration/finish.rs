//! A publisher that finishes cleanly leaves a complete recording, whichever of its announce
//! `End` and its catalog's EOF reaches the export first.

use crate::support::*;

/// Which reaches the export first.
#[derive(Clone, Copy, Debug)]
enum Order {
	/// The catalog's EOF, then the announce `End`.
	EndAfterEof,
	/// The announce `End`, then the catalog's EOF.
	EndBeforeEof,
}

async fn finish(order: Order) {
	let pair = Pair::connect().await;
	let mut publisher = Publisher::new(&pair.publisher, "live", Default::default());
	let server = pair.server();
	let app = server.router();
	let rendition = rendition(&server, "live").await;
	let mut cursor = rendition.segments();

	publisher.write(0, 13, 1);
	let media = media_uri(&app, "live").await;
	listed(&app, &media, ".2.m4s").await;
	// Reading, as a recorder does, so the cursor's subscription carries every group across.
	let first = kio::clock::timeout(TIMEOUT, cursor.next())
		.await
		.expect("the first segment")
		.expect("records")
		.expect("a segment");
	assert_eq!(first.segment, 0);

	match order {
		Order::EndAfterEof => {
			publisher.finish();
			// The served playlist ends while the broadcast is still announced.
			let playlist = listed(&app, &media, "#EXT-X-ENDLIST").await;
			assert_eq!(numbers(&playlist), [0, 1, 2, 3], "{playlist}");
			publisher.route.broadcast().close();
		}
		Order::EndBeforeEof => {
			let track = publisher.media.take().expect("open");
			publisher.finished = Some(track.finish().expect("finish media"));
			publisher.route.broadcast().close();
			// The served playlist ends once `End` reaches the export, its tail still served.
			listed(&app, &media, "#EXT-X-ENDLIST").await;
			// The media's clean finish already ended the recording, whatever the catalog does.
			publisher.catalog.finish().expect("finish catalog");
		}
	}

	// The final GOP is the last segment, and the recording reads to its end.
	let (read, end) = drain(&mut cursor).await;
	end.unwrap_or_else(|err| panic!("{order:?}: {err}"));
	assert_eq!(read, [1, 2, 3], "{order:?}");
	let again = kio::clock::timeout(TIMEOUT, cursor.next())
		.await
		.expect("the cursor stalled");
	assert!(matches!(again, Ok(None)), "{order:?}: a finished cursor stays finished");

	let playlist = rendition.media_playlist(None).expect("finished").expect("listed");
	assert!(playlist.ends_with("#EXT-X-ENDLIST\n"), "{order:?}: {playlist}");
	assert_eq!(numbers(&playlist), [0, 1, 2, 3], "{order:?}");
}

#[tokio::test(start_paused = true)]
async fn end_after_catalog_eof() {
	finish(Order::EndAfterEof).await;
}

#[tokio::test(start_paused = true)]
async fn end_before_catalog_eof() {
	finish(Order::EndBeforeEof).await;
}

// A reload held as the publisher finishes answers the final playlist with its last segment's
// parts, even while that segment's bytes are still on their way: a player never reloads past
// `EXT-X-ENDLIST`, and hls.js takes the last part listed for the end of the media.
#[tokio::test(start_paused = true)]
async fn the_final_playlist_keeps_its_last_parts() {
	let pair = Pair::connect().await;
	let mut publisher = Publisher::new(&pair.publisher, "live", Default::default());
	let server = pair.low_latency();
	let app = server.router();

	publisher.write(0, 15, 1);
	let media = media_uri(&app, "live").await;
	listed(&app, &media, "part/").await;
	let held = tokio::spawn(async move { get(&app, &format!("{media}?_HLS_msn=3&_HLS_part=2")).await });
	kio::clock::sleep(std::time::Duration::from_millis(100)).await;
	assert!(!held.is_finished(), "part 2 of segment 3 is still open");
	// Large enough that the end of the track overtakes it.
	let mut last = frame(15, 1);
	last.payload = [&last.payload[..], &vec![1; 4 << 20]].concat().into();
	publisher.media.as_mut().expect("open").write(last).expect("write");
	publisher.finish();

	let response = held.await.expect("reload");
	assert_eq!(response.status(), axum::http::StatusCode::OK);
	let playlist = std::str::from_utf8(response.body()).expect("utf-8");
	assert!(playlist.ends_with("#EXT-X-ENDLIST\n"), "{playlist}");
	let parts = playlist.lines().filter(|line| {
		let Some(uri) = line
			.strip_prefix("#EXT-X-PART:")
			.and_then(|line| line.split_once("URI=\""))
			.and_then(|(_, uri)| uri.split_once('"').map(|(uri, _)| uri))
		else {
			return false;
		};
		uri.strip_suffix(".m4s")
			.and_then(|uri| uri.rsplit('.').nth(1))
			.and_then(|segment| segment.parse::<u64>().ok())
			== Some(3)
	});
	assert_eq!(parts.count(), 4, "{playlist}");
}
