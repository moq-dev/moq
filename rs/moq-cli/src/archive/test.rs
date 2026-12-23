use super::*;
use moq_net::frame::Frame;

use moq_net::{Timescale, Timestamp, track};

/// Every file under `dir`, relative to it.
fn files(dir: &std::path::Path) -> Vec<String> {
	let mut files = Vec::new();
	let mut pending = vec![dir.to_path_buf()];
	while let Some(next) = pending.pop() {
		for entry in std::fs::read_dir(next).unwrap() {
			let path = entry.unwrap().path();
			if path.is_dir() {
				pending.push(path);
			} else {
				// Joined with `/` like the object keys, whatever the host's separator.
				let relative = path.strip_prefix(dir).unwrap().components();
				let parts: Vec<_> = relative.map(|part| part.as_os_str().to_string_lossy()).collect();
				files.push(parts.join("/"));
			}
		}
	}
	files.sort();
	files
}

/// `export archive` records each broadcast announced under its prefix into its own
/// `<path>/@<token>`, and leaves out what is announced elsewhere.
#[tokio::test(start_paused = true)]
async fn each_broadcast_records_under_its_own_key_prefix() {
	let dir = tempfile::tempdir().unwrap();
	let url = Url::from_directory_path(dir.path()).unwrap();

	let origin = moq_tokio::origin::spawn();
	let args = ExportArgs {
		store: url,
		retention: None,
		retention_grace: None,
	};
	let recording = tokio::spawn(export(origin.consume(), "live".into(), args, CancellationToken::new()));

	let info = track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(Duration::from_secs(3600));
	let mut identities = Vec::new();
	let mut broadcasts = Vec::new();
	for path in ["live/a", "live/b", "other"] {
		let broadcast = origin.route(path, moq_net::origin::RouteOptions::hidden()).unwrap();
		let track = broadcast.broadcast().create_track("video", info.clone()).unwrap();
		let group = track
			.append_group(Frame::new(Timestamp::from_millis(0).unwrap(), path))
			.unwrap();
		group.finish().unwrap();
		broadcast.announce().unwrap();
		identities.push(broadcast.identity());
		broadcasts.push((broadcast, track));
	}

	// Each recording ends with its broadcast, once it subscribed.
	for (broadcast, mut track) in broadcasts.drain(..2) {
		kio::clock::timeout(Duration::from_secs(10), track.subscription_changed())
			.await
			.expect("the export subscribes")
			.unwrap();
		let _track = track.finish().unwrap();
		broadcast.broadcast().close();
	}
	let complete = [
		format!("live/a/@{}/.end", moq_hls::export::token(&identities[0])),
		format!("live/b/@{}/.end", moq_hls::export::token(&identities[1])),
	];
	kio::clock::timeout(Duration::from_secs(10), async {
		while !complete.iter().all(|end| dir.path().join(end).exists()) {
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("both recordings complete");
	recording.abort();

	let files = files(dir.path());
	for (path, identity) in [("live/a", &identities[0]), ("live/b", &identities[1])] {
		let identity = moq_hls::export::token(identity);
		for file in [".end", "video/.info", "video/end"] {
			assert!(files.contains(&format!("{path}/@{identity}/{file}")), "{files:?}");
		}
		assert!(
			files.contains(&format!(
				"{path}/@{identity}/video/0000000000000000000-0000000000000000000"
			)),
			"{files:?}"
		);
	}
	assert!(!files.iter().any(|file| file.starts_with("other")), "{files:?}");
}

/// Publish `path` with one group and announce it, hidden like a broadcast a relay serves.
fn publish(
	origin: &moq_net::origin::Producer,
	path: &str,
	timescale: Timescale,
) -> (moq_net::origin::Route, moq_net::track::Producer) {
	let info = track::Info::default()
		.with_timescale(timescale)
		.with_max_age(Duration::from_secs(3600));
	let broadcast = origin.route(path, moq_net::origin::RouteOptions::hidden()).unwrap();
	let track = broadcast.broadcast().create_track("video", info).unwrap();
	let group = track
		.append_group(Frame::new(Timestamp::from_millis(0).unwrap(), path))
		.unwrap();
	group.finish().unwrap();
	broadcast.announce().unwrap();
	(broadcast, track)
}

/// Wait for `file` under `dir`, which the export writes once it subscribed and the broadcast ended.
async fn complete(dir: &std::path::Path, file: String) {
	kio::clock::timeout(Duration::from_secs(10), async {
		while !dir.join(&file).exists() {
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{file} is written"));
}

/// End `broadcast` once the export subscribed to its track.
async fn finish((broadcast, mut track): (moq_net::origin::Route, moq_net::track::Producer)) {
	kio::clock::timeout(Duration::from_secs(10), track.subscription_changed())
		.await
		.expect("the export subscribes")
		.unwrap();
	let _track = track.finish().unwrap();
	broadcast.broadcast().close();
}

/// A recording that fails, here a track re-added with another timescale than its stored
/// one, is dropped alone: the other broadcast records and the export keeps running.
#[tokio::test(start_paused = true)]
async fn a_failed_recording_leaves_the_others_recording() {
	let dir = tempfile::tempdir().unwrap();
	let args = ExportArgs {
		store: Url::from_directory_path(dir.path()).unwrap(),
		retention: None,
		retention_grace: None,
	};
	let origin = moq_tokio::origin::spawn();
	let recording = tokio::spawn(export(origin.consume(), "live".into(), args, CancellationToken::new()));

	// `live/a` already holds a recording whose track has another timescale.
	let bad = publish(&origin, "live/a", Timescale::MILLI);
	let stored = dir
		.path()
		.join(format!("live/a/@{}/video", moq_hls::export::token(&bad.0.identity())));
	std::fs::create_dir_all(&stored).unwrap();
	std::fs::write(
		stored.join(".info"),
		moq_archive::Info::new(0, Some(moq_net::Timescale::new(90_000).unwrap()))
			.unwrap()
			.encode()
			.unwrap(),
	)
	.unwrap();
	let good = publish(&origin, "live/b", Timescale::MILLI);
	let good_end = format!("live/b/@{}/.end", moq_hls::export::token(&good.0.identity()));

	finish(good).await;
	complete(dir.path(), good_end).await;
	assert!(!recording.is_finished(), "one broadcast's failure ended the export");

	// A broadcast announced after the failure records too.
	let later = publish(&origin, "live/c", Timescale::MILLI);
	let later_end = format!("live/c/@{}/.end", moq_hls::export::token(&later.0.identity()));
	finish(later).await;
	complete(dir.path(), later_end).await;
	assert!(!recording.is_finished());
	recording.abort();
	drop(bad);
}

/// A handler refusing a listed path, as a dynamic claim does before its publisher starts,
/// leaves the others recording and waits for the path to be served.
#[tokio::test(start_paused = true)]
async fn a_refused_path_waits_for_its_publisher() {
	let dir = tempfile::tempdir().unwrap();
	let args = ExportArgs {
		store: Url::from_directory_path(dir.path()).unwrap(),
		retention: None,
		retention_grace: None,
	};
	let origin = moq_tokio::origin::spawn();
	let claim = origin
		.claim("live/a", moq_net::origin::RouteOptions::default())
		.unwrap();
	let recording = tokio::spawn(export(origin.consume(), "live".into(), args, CancellationToken::new()));

	let request = kio::clock::timeout(Duration::from_secs(10), claim.requested())
		.await
		.expect("the export follows the listed path")
		.unwrap();
	request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));

	let good = publish(&origin, "live/b", Timescale::MILLI);
	let good_end = format!("live/b/@{}/.end", moq_hls::export::token(&good.0.identity()));
	finish(good).await;
	complete(dir.path(), good_end).await;
	assert!(!recording.is_finished(), "a refused path ended the export");

	// Idle until the follower of `live/a` took the refusal and waits for a route change;
	// publishing earlier would race it into resolving the publisher on its first ask.
	kio::clock::sleep(Duration::from_secs(1)).await;
	let late = publish(&origin, "live/a", Timescale::MILLI);
	let late_end = format!("live/a/@{}/.end", moq_hls::export::token(&late.0.identity()));
	finish(late).await;
	complete(dir.path(), late_end).await;
	recording.abort();
	drop(claim);
}

/// A track dropped unfinished, then its route dropped, ends only its own recording. The
/// archive stores no end for the dropped track and returns `Ok`, so this does not reach the
/// failure isolation the tests above pin.
#[tokio::test(start_paused = true)]
async fn a_dropped_track_leaves_the_others_recording() {
	let dir = tempfile::tempdir().unwrap();
	let args = ExportArgs {
		store: Url::from_directory_path(dir.path()).unwrap(),
		retention: None,
		retention_grace: None,
	};
	let origin = moq_tokio::origin::spawn();
	let recording = tokio::spawn(export(origin.consume(), "live".into(), args, CancellationToken::new()));

	let (gone, mut track) = publish(&origin, "live/a", Timescale::MILLI);
	kio::clock::timeout(Duration::from_secs(10), track.subscription_changed())
		.await
		.expect("the export subscribes")
		.unwrap();
	drop(track);
	drop(gone);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!recording.is_finished(), "a dropped publisher ended the export");

	let good = publish(&origin, "live/b", Timescale::MILLI);
	let good_end = format!("live/b/@{}/.end", moq_hls::export::token(&good.0.identity()));
	finish(good).await;
	complete(dir.path(), good_end).await;
	assert!(!recording.is_finished());
	recording.abort();
}

/// `import archive` republishes a recording `export archive` wrote under the given name and
/// identity, serving its stored groups.
#[tokio::test(start_paused = true)]
async fn an_exported_broadcast_imports() {
	let dir = tempfile::tempdir().unwrap();
	let url = Url::from_directory_path(dir.path()).unwrap();

	let source = moq_net::broadcast::Info::new().produce();
	// Both groups are written before the recorder reads them, so the superseded one must
	// stay fresh.
	let info = track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(None);
	let video = source.create_track("video", info).unwrap();
	for sequence in 0..2 {
		let pts = Timestamp::from_millis(sequence * 1000).unwrap();
		video
			.append_group(Frame::new(pts, format!("frame {sequence}")))
			.unwrap()
			.finish()
			.unwrap();
	}
	let _video = video.finish().unwrap();
	let recording =
		tokio::spawn(moq_archive::Producer::new(open(&url).unwrap(), source.consume(), Default::default()).run());
	// Its objects, then the markers once the broadcast ends.
	kio::clock::timeout(Duration::from_secs(10), async {
		while files(dir.path()).len() < 2 {
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the recording stores its track");
	source.close();
	recording.await.unwrap().unwrap();

	let origin = moq_tokio::origin::spawn();
	let args = ImportArgs {
		store: url,
		refresh: None,
	};
	let identity = moq_net::Identity::random();
	let _import = tokio::spawn(import(origin.clone(), "replay".into(), args, identity.clone()));
	let mut announced = origin.consume().announced();
	kio::clock::timeout(Duration::from_secs(10), async {
		loop {
			if let Some(moq_net::announce::Event::Present(announce)) = announced.next().await {
				assert_eq!(announce.prefix.as_str(), "replay");
				assert_eq!(announce.route.identity(), &identity);
				break;
			}
		}
	})
	.await
	.expect("the replay is announced");
	let broadcast = origin.consume().request("replay", None).await.unwrap();
	let track = broadcast.track("video").unwrap();
	let mut group = track.fetch_group(0, None).await.unwrap();
	let frame = group.read_frame().await.unwrap().unwrap();
	assert_eq!(&frame.payload[..], b"frame 0");
}

/// A stream announced again while its last recording drains records again once that
/// recording ends.
#[test]
fn a_re_announced_identity_is_recorded() {
	let mut running = Running::default();
	let pinned = (moq_net::Path::from_static("live/b"), moq_net::Identity::random());
	assert!(running.start(&pinned));
	assert!(!running.start(&pinned));
	assert!(running.done(&pinned));
	assert!(!running.done(&pinned));
	assert!(running.start(&pinned));
}

/// Announcements that resolve the same broadcast record it once at a time, while another
/// identity at the path records beside it.
#[tokio::test]
async fn a_resolved_broadcast_is_recorded_once() {
	let origin = moq_tokio::origin::spawn();
	let path = moq_net::Path::from_static("live/a");
	let newest = origin.route(&path, moq_net::origin::RouteOptions::hidden()).unwrap();
	let older = origin.route(&path, moq_net::origin::RouteOptions::hidden()).unwrap();

	let claims = Claims::default();
	let claim = claims.claim(&path, &newest.broadcast().consume()).expect("first claim");
	assert!(claims.claim(&path, &newest.broadcast().consume()).is_none());
	let beside = claims
		.claim(&path, &older.broadcast().consume())
		.expect("another identity");

	drop(claim);
	assert!(claims.claim(&path, &newest.broadcast().consume()).is_some());
	drop(beside);
	assert!(claims.0.lock().unwrap().is_empty());
}

/// A stream records under its identity's token: one short hex segment whatever the identity
/// holds, even 256 bytes that percent-encoded would pass a filesystem's name limit.
#[test]
fn an_identity_keys_one_segment() {
	let identity = moq_net::Identity::random();
	let pinned = (moq_net::Path::from_static("live/a"), identity.clone());
	assert_eq!(
		key(&Path::from("rec"), &pinned, None).unwrap().as_ref(),
		format!("rec/live/a/@{}", moq_hls::export::token(&identity))
	);
	for identity in ["a/b?%23#", "音声\"\n&", "~0123", &"é".repeat(128)] {
		let pinned = (moq_net::Path::from_static("live/a"), identity.parse().unwrap());
		let key = key(&Path::from("rec"), &pinned, None).unwrap();
		assert_eq!(key.parts().count(), 4);
		let part = key.parts().next_back().unwrap();
		assert_eq!(part.as_ref(), format!("@{}", moq_hls::export::token(&pinned.1)));
		assert_eq!(part.as_ref().len(), 17);

		// The store key is itself URL-encoded when naming the recording to import.
		for base in ["file:///", "s3://bucket/", "gs://bucket/", "az://container/"] {
			let mut url = Url::parse(base).unwrap();
			url.path_segments_mut()
				.unwrap()
				.extend(key.parts().map(|part| part.as_ref().to_owned()));
			assert_eq!(url.query(), None);
			assert_eq!(url.fragment(), None);
			let (_, reopened) = ObjectStoreScheme::parse(&url).unwrap();
			assert_eq!(reopened, key);
		}
	}
}

/// A path segment holding a `/` or `\` keys as one segment of its content.
#[test]
fn an_escaped_segment_keys_one_segment() {
	let identity = moq_net::Identity::random();
	let pinned = (moq_net::Path::from_static(r"live/a\/b\\c"), identity.clone());
	let key = key(&Path::from("rec"), &pinned, None).unwrap();
	assert_eq!(
		key.as_ref(),
		format!("rec/live/a%2Fb%5Cc/@{}", moq_hls::export::token(&identity))
	);
	assert_eq!(key.parts().count(), 4);
}

/// A path segment's key never starts with `@`, so a path that spells out another stream's
/// key prefix records beside it, never inside it.
#[test]
fn keys_are_prefix_free() {
	let identity = moq_net::Identity::random();
	let token = moq_hls::export::token(&identity);
	let victim = key(
		&Path::from("rec"),
		&(moq_net::Path::from_static("live/a"), identity.clone()),
		None,
	)
	.unwrap();
	let hostile = format!("live/a/@{token}");
	let nested = key(
		&Path::from("rec"),
		&(moq_net::Path::new(&hostile).unwrap(), moq_net::Identity::random()),
		None,
	)
	.unwrap();
	assert!(nested.prefix_match(&victim).is_none(), "{nested} is under {victim}");
	assert!(
		nested.as_ref().starts_with(&format!("rec/live/a/%40{token}/@")),
		"{nested}"
	);

	// `%` is escaped too, so an escaped-looking segment keys apart from the `@` one.
	let literal = key(
		&Path::from("rec"),
		&(moq_net::Path::new(&format!("live/a/%40{token}")).unwrap(), identity),
		None,
	)
	.unwrap();
	assert!(literal.as_ref().starts_with("rec/live/a/%2540"), "{literal}");
}

/// A store URL that fails to open is reported without its userinfo or query, whichever
/// layer refuses it.
#[test]
fn a_refused_store_hides_its_credentials() {
	let mut urls = vec![
		// Refused up front: no store reads a password, query, or fragment.
		"s3://user:SECRET@bucket/prefix",
		"file:///rec?token=SECRET",
		"file:///rec#SECRET",
		// Refused by object_store, which quotes the URL it was given.
		"ftp://SECRET@example.com/rec",
		// Recognised, but not a store an archive opens.
		"https://SECRET@example.com/rec",
	];
	if cfg!(feature = "azure") {
		urls.push("az://SECRET@account.example.com/rec");
	}
	for url in urls {
		let url = Url::parse(url).unwrap();
		let Err(err) = open(&url) else {
			panic!("{url} opened");
		};
		let err = format!("{err:#} {err:?}");
		assert!(!err.contains("SECRET"), "{err}");
		assert!(err.contains(&RedactedUrl::new(&url).to_string()), "{err}");
	}
}

/// The name a store that folds case and drops trailing dots and spaces keeps `key` under.
fn folded(key: &str) -> String {
	key.split('/')
		.map(|part| part.to_lowercase().trim_end_matches(['.', ' ']).to_owned())
		.collect::<Vec<_>>()
		.join("/")
}

/// Distinct path segments key distinct folders even where the store folds case or drops a
/// trailing dot or space, over every short segment of the bytes the encoding treats apart.
#[test]
fn folded_segments_stay_distinct() {
	let alphabet = ["a", "A", "É", "é", ".", " ", "@", "%", "4", "1", "/"];
	let mut segments = vec![String::new()];
	let mut seen = HashMap::new();
	for _ in 0..4 {
		segments = segments
			.iter()
			.flat_map(|head| alphabet.iter().map(move |tail| format!("{head}{tail}")))
			.collect();
		for segment in &segments {
			let encoded = encode(segment);
			PathPart::parse(&encoded).unwrap();
			assert!(!encoded.starts_with('@'), "{encoded}");
			if let Some(other) = seen.insert(folded(&encoded), segment.clone()) {
				panic!("`{segment}` and `{other}` share a folder");
			}
		}
	}
}

/// A path without uppercase letters, a leading `@`, or a trailing dot or space keeps the folder
/// it always had, so its recordings resume across an upgrade.
#[test]
fn other_segments_keep_their_folder() {
	for byte in (0..=0x7f_u8).filter(|byte| !byte.is_ascii_uppercase()) {
		let segment = format!("a{}é", char::from(byte));
		assert_eq!(encode(&segment), PathPart::from(segment.as_str()).as_ref());
	}
	assert_eq!(encode("event.hang"), "event.hang");
	assert_eq!(encode(".hidden"), ".hidden");
}

/// Only a store that limits names refuses a segment, naming it once its encoding passes the limit.
#[test]
fn a_segment_past_the_name_limit_is_named() {
	let root = Path::from("rec");
	let named = |segment: &str| {
		let path = moq_net::Path::new(&format!("live/{segment}")).unwrap();
		(path, moq_net::Identity::random())
	};
	key(&root, &named(&"A".repeat(85)), Some(FILE_NAME_MAX)).unwrap();

	let long = named(&"A".repeat(86));
	let err = key(&root, &long, Some(FILE_NAME_MAX)).unwrap_err().to_string();
	assert!(err.contains(&format!("`{}`", "A".repeat(86))), "{err}");
	key(&root, &long, None).unwrap();
}

/// Paths differing only in case, or in a trailing dot or space, record into folders of their
/// own, each replaying its own content from the URL the export names.
#[tokio::test(start_paused = true)]
async fn paths_differing_in_case_record_apart() {
	let dir = tempfile::tempdir().unwrap();
	let url = Url::from_directory_path(dir.path()).unwrap();
	let args = ExportArgs {
		store: url.clone(),
		retention: None,
		retention_grace: None,
	};
	let origin = moq_tokio::origin::spawn();
	let recording = tokio::spawn(export(origin.consume(), "live".into(), args, CancellationToken::new()));

	let paths = ["live/cam", "live/Cam", "live/cam.", "live/cam "];
	let mut folders = Vec::new();
	for (path, folder) in paths.into_iter().zip(["cam", "%43am", "cam%2E", "cam%20"]) {
		let broadcast = publish(&origin, path, Timescale::MILLI);
		let identity = broadcast.0.identity();
		let folder = format!("live/{folder}/@{}", moq_hls::export::token(&identity));
		finish(broadcast).await;
		complete(dir.path(), format!("{folder}/.end")).await;
		folders.push((path, identity, folder));
	}
	recording.abort();

	let files = files(dir.path());
	let (store, root) = open_store(&url).unwrap();
	let opened = Folders {
		store,
		root,
		name_max: Some(FILE_NAME_MAX),
		url,
	};
	for (path, identity, folder) in folders {
		// Listed under this exact name, whatever case the filesystem would open it by.
		assert!(files.contains(&format!("{folder}/.end")), "{files:?}");
		let identity = (moq_net::Path::new(path).unwrap(), identity);
		let key = key(&opened.root, &identity, opened.name_max).unwrap();
		assert_eq!(replayed(opened.url(&key)).await, path.as_bytes());
	}
}

/// A path segment the store cannot name ends its own recording, leaving the others recording.
#[tokio::test(start_paused = true)]
async fn a_segment_past_the_name_limit_leaves_the_others_recording() {
	let dir = tempfile::tempdir().unwrap();
	let args = ExportArgs {
		store: Url::from_directory_path(dir.path()).unwrap(),
		retention: None,
		retention_grace: None,
	};
	let origin = moq_tokio::origin::spawn();
	let good = publish(&origin, "live/a", Timescale::MILLI);
	let good_end = format!("live/a/@{}/.end", moq_hls::export::token(&good.0.identity()));
	let recording = tokio::spawn(export(origin.consume(), "live".into(), args, CancellationToken::new()));
	complete(dir.path(), good_end.replace(".end", "video/.info")).await;

	// Nameable as it is, and past the limit once encoded.
	let long = publish(&origin, &format!("live/{}", "A".repeat(100)), Timescale::MILLI);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!recording.is_finished(), "one path's name ended the export");

	// The one already recording ends cleanly, and one announced since records.
	finish(good).await;
	complete(dir.path(), good_end).await;
	let later = publish(&origin, "live/b", Timescale::MILLI);
	let later_end = format!("live/b/@{}/.end", moq_hls::export::token(&later.0.identity()));
	finish(later).await;
	complete(dir.path(), later_end).await;
	assert!(!recording.is_finished());
	recording.abort();

	let files = files(dir.path());
	assert!(
		files
			.iter()
			.all(|file| file.starts_with("live/a/") || file.starts_with("live/b/")),
		"{files:?}"
	);
	drop(long);
}

/// A recording stored under a literal uppercase folder, as every one was before uppercase
/// letters were encoded, replays from that folder's URL.
#[tokio::test(start_paused = true)]
async fn an_unencoded_folder_replays() {
	let dir = tempfile::tempdir().unwrap();
	let folder = dir.path().join("live/Cam/@0123456789abcdef");
	std::fs::create_dir_all(&folder).unwrap();
	let url = Url::from_directory_path(&folder).unwrap();

	let origin = moq_tokio::origin::spawn();
	let (broadcast, track) = publish(&origin, "live/Cam", Timescale::MILLI);
	let (store, _) = open_store(&url).unwrap();
	let store = moq_archive::Store::new(store, Path::from_absolute_path(&folder).unwrap());
	let source = broadcast.broadcast().consume();
	let recording = tokio::spawn(moq_archive::Producer::new(store, source, Default::default()).run());
	finish((broadcast, track)).await;
	recording.await.unwrap().unwrap();
	assert!(files(dir.path()).contains(&"live/Cam/@0123456789abcdef/.end".to_owned()));

	assert_eq!(replayed(url).await, b"live/Cam");
}

/// The first frame of `video` in the recording at `store`, read through `import archive`.
async fn replayed(store: Url) -> Vec<u8> {
	let origin = moq_tokio::origin::spawn();
	let args = ImportArgs { store, refresh: None };
	let mut import = tokio::spawn(import(
		origin.clone(),
		"replay".into(),
		args,
		moq_net::Identity::random(),
	));
	let mut announced = origin.consume().announced();
	kio::clock::timeout(Duration::from_secs(10), async {
		loop {
			tokio::select! {
				event = announced.next() => {
					if let Some(moq_net::announce::Event::Present(_)) = event {
						break;
					}
				}
				ended = &mut import => panic!("the import ended early: {ended:?}"),
			}
		}
	})
	.await
	.expect("the replay is announced");
	let broadcast = origin.consume().request("replay", None).await.unwrap();
	let track = broadcast.track("video").unwrap();
	let mut group = track.fetch_group(0, None).await.unwrap();
	let frame = group.read_frame().await.unwrap().unwrap();
	import.abort();
	frame.payload.to_vec()
}
