mod bitrate;
mod held;
mod languages;
mod reload;
mod segments;
use super::fuzz::fmp4_parts;
use super::*;
use moq_mux::catalog::Stream as _;
use moq_net::broadcast;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

/// The playlists and media an import reads from disk.
struct Files(tempfile::TempDir);

impl Files {
	fn new() -> Self {
		Self(tempfile::tempdir().unwrap())
	}

	fn write(&self, name: &str, body: impl AsRef<[u8]>) {
		std::fs::write(self.0.path().join(name), body).unwrap();
	}

	fn read(&self, name: &str) -> Vec<u8> {
		std::fs::read(self.0.path().join(name)).unwrap()
	}

	fn remove(&self, name: &str) {
		std::fs::remove_file(self.0.path().join(name)).unwrap();
	}

	fn url(&self, name: &str) -> Url {
		Url::from_file_path(self.0.path().join(name)).unwrap()
	}

	/// One keyframe at each of `stamps` (in microseconds) in its own `{prefix}{index}.m4s`, after
	/// `{prefix}init.mp4`.
	fn write_synth(&self, muxer: &moq_mux::container::fmp4::Muxer, prefix: &str, stamps: &[u64]) {
		self.write(&format!("{prefix}init.mp4"), muxer.init().unwrap().unwrap());
		for (index, &micros) in stamps.iter().enumerate() {
			let frame = moq_mux::container::Frame::new(
				moq_net::Timestamp::from_micros(micros).unwrap(),
				Bytes::from_static(&[0x78, 0x00, 0x00, 0x00]),
			)
			.with_keyframe(true)
			.with_duration(Some(moq_net::Timestamp::from_micros(20_000).unwrap()));
			let fragment = muxer.fragment(index as u32, &[frame], None).unwrap();
			self.write(&format!("{prefix}{index}.m4s"), fragment);
		}
	}
}

/// An import of `entry` into a broadcast of its own.
fn import(entry: Url, cmaf: bool) -> (Import, CatalogProducer, broadcast::Consumer) {
	let mut broadcast = broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = CatalogProducer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut cfg = Config::new(entry);
	cfg.cmaf = cmaf;
	(Import::new(broadcast, catalog.clone(), cfg).unwrap(), catalog, consumer)
}

/// A media playlist of `segments` under `init`.
fn listing(init: &str, segments: &str) -> String {
	format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"{init}\"\n{segments}")
}

fn http_response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
	let mut response = format!(
		"HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
		body.len()
	);
	for (name, value) in headers {
		response.push_str(&format!("{name}: {value}\r\n"));
	}
	response.push_str("\r\n");
	[response.as_bytes(), body].concat()
}

/// The next request `listener` receives, and the stream to answer it on.
async fn accept(listener: &TcpListener) -> (TcpStream, String) {
	let (mut stream, _) = listener.accept().await.unwrap();
	let mut request = Vec::new();
	while !request.ends_with(b"\r\n\r\n") && stream.read_buf(&mut request).await.unwrap() > 0 {}
	(stream, String::from_utf8(request).unwrap())
}

fn request_path(request: &str) -> &str {
	request.split_whitespace().nth(1).unwrap_or("")
}

/// A listener on a real socket, and the origin it answers at.
async fn listen() -> (TcpListener, String) {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let origin = format!("http://{}", listener.local_addr().unwrap());
	(listener, origin)
}

/// Answer one connection per canned response, in order, returning each request.
fn serve(listener: TcpListener, responses: Vec<Vec<u8>>) -> tokio::task::JoinHandle<Vec<String>> {
	tokio::spawn(async move {
		let mut requests = Vec::new();
		for response in responses {
			let (mut stream, request) = accept(&listener).await;
			stream.write_all(&response).await.unwrap();
			requests.push(request);
		}
		requests
	})
}

/// Files over HTTP, which a test may change between reloads.
#[derive(Default)]
struct Routes {
	/// Anything absent answers 404.
	files: Mutex<HashMap<String, Vec<u8>>>,
	requested: Mutex<Vec<String>>,
	/// Asking for this path notifies the first, then waits for the second.
	gate: Option<(&'static str, Notify, Notify)>,
}

impl Routes {
	fn set(&self, path: &str, body: impl Into<Vec<u8>>) {
		self.files.lock().unwrap().insert(path.to_string(), body.into());
	}

	async fn serve(self: Arc<Self>, listener: TcpListener) {
		loop {
			let (mut stream, request) = accept(&listener).await;
			let path = request_path(&request);
			self.requested.lock().unwrap().push(path.to_string());
			if let Some((_, arrived, release)) = self.gate.as_ref().filter(|gate| gate.0 == path) {
				arrived.notify_one();
				release.notified().await;
			}
			let body = self.files.lock().unwrap().get(path).cloned();
			let response = match body {
				Some(body) => http_response("200 OK", &[], &body),
				None => http_response("404 Not Found", &[], b""),
			};
			stream.write_all(&response).await.unwrap();
		}
	}
}

fn sink() -> Sink {
	let mut broadcast = broadcast::Info::new().produce();
	let catalog = CatalogProducer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	Sink::new(broadcast, catalog, false)
}

fn track_state() -> TrackState {
	// Entered for the sink alone: a clock made under it keeps reading it.
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	TrackState::new(
		"video[0]".to_string(),
		Url::parse("https://example.com/media.m3u8").unwrap(),
		select_muxed(),
		sink(),
	)
}

impl Fetcher {
	/// Read `resource` whole, with no bound.
	async fn fetch(&self, resource: &Resource) -> Result<Bytes> {
		self.open(resource)
			.await
			.map_err(Failure::into_error)?
			.hold(usize::MAX)
			.await
	}
}

fn fetcher(entry: &Url) -> Fetcher {
	Fetcher::new(&Config::new(entry.clone())).unwrap()
}

/// `url` carrying a credential in every part a signed URL might put one.
fn signed(url: &Url) -> Url {
	let mut url = url.clone();
	url.set_username("alice").unwrap();
	url.set_password(Some("hunter2")).unwrap();
	url.set_query(Some("jwt=s3cret"));
	url.set_fragment(Some("f4ag"));
	url
}

/// Every credential [`signed`] adds.
const CREDENTIALS: [&str; 5] = ["alice", "hunter2", "jwt", "s3cret", "f4ag"];

/// Fails if any rendering of `err` carries a credential from [`signed`], as text or as the
/// byte list a `Debug`-printed `&[u8]` renders.
fn assert_redacted(err: &Error) {
	let printed = format!("{err} {err:#} {err:?}");
	for fixture in CREDENTIALS {
		let bytes = format!("{:?}", fixture.as_bytes());
		let bytes = bytes.trim_matches(['[', ']']);
		assert!(
			!printed.contains(fixture) && !printed.contains(bytes),
			"error leaked {fixture}: {printed}"
		);
	}
}

/// Bytes 2 to 4 of `url`.
fn ranged_resource(url: Url) -> Resource {
	Resource {
		url,
		range: Some(ResolvedRange { start: 2, length: 3 }),
	}
}

#[test]
fn same_origin_references_are_admitted() {
	let entry = Url::parse("https://example.com/live/master.m3u8").unwrap();
	for reference in [
		"video.m3u8",
		"../a.mp4",
		"/a.mp4",
		"//example.com/a.mp4",
		"https://example.com:443/a.mp4",
		"HTTPS://EXAMPLE.COM/a.mp4",
	] {
		let url = resolve_uri(&entry, reference).unwrap();
		assert!(same_origin(&entry, &url), "{reference}");
	}
}

#[tokio::test]
async fn cross_origin_references_are_refused() {
	let files = Files::new();
	files.write("resource", "sentinel");
	let local = files.url("media.m3u8");
	let remote = Url::parse("https://example.com/live/media.m3u8").unwrap();
	let file = files.url("resource");
	let mut downgraded = remote.clone();
	downgraded.set_scheme("http").unwrap();
	for (entry, reference) in [
		(&remote, "https://other.example/live/a.mp4"),
		(&remote, "//other.example/live/a.mp4"),
		(&remote, downgraded.as_str()),
		(&remote, "https://example.com:8443/live/a.mp4"),
		(&remote, file.as_str()),
		(&local, "https://example.com/live/a.mp4"),
		(&local, "//example.com/live/a.mp4"),
	] {
		// Refused before any I/O: none of these hosts resolve, and the file exists.
		let url = resolve_uri(entry, reference).unwrap();
		let fetcher = fetcher(entry);
		assert!(
			matches!(
				fetcher.playlist(url.clone()).await,
				Err(Failure {
					error: Error::ResourceRefused,
					outcome: Outcome::Fatal
				})
			),
			"{reference} from {entry}"
		);
		assert!(matches!(
			fetcher.fetch(&ranged_resource(url)).await,
			Err(Error::ResourceRefused)
		));
	}
}

#[tokio::test]
async fn redirect_hops_stay_on_the_playlist_origin() {
	// A same-origin hop is followed.
	let (listener, origin) = listen().await;
	let entry = Url::parse(&format!("{origin}/media.m3u8")).unwrap();
	let server = serve(
		listener,
		vec![
			http_response("302 Found", &[("Location", "/moved.m3u8")], b""),
			http_response("200 OK", &[], b"moved"),
		],
	);
	let (body, base) = fetcher(&entry).playlist(entry.clone()).await.unwrap();
	assert_eq!(body, b"moved"[..]);
	assert_eq!(base, entry.join("/moved.m3u8").unwrap());
	server.await.unwrap();

	// A later hop to another origin is refused before it is requested.
	let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	other.set_nonblocking(true).unwrap();
	let location = format!("http://{}/media.m3u8", other.local_addr().unwrap());
	let (listener, origin) = listen().await;
	let entry = Url::parse(&format!("{origin}/media.m3u8")).unwrap();
	let server = serve(
		listener,
		vec![
			http_response("302 Found", &[("Location", "/hop.m3u8")], b""),
			http_response("302 Found", &[("Location", &location)], b""),
		],
	);
	assert!(matches!(
		fetcher(&entry).playlist(entry.clone()).await,
		Err(Failure {
			error: Error::ResourceRefused,
			outcome: Outcome::Fatal
		})
	));
	server.await.unwrap();
	assert_eq!(other.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}

#[tokio::test]
async fn redirected_master_resolves_against_its_final_url() {
	kio::clock::host_time(); // real TCP sockets
	let (listener, origin) = listen().await;
	let master = "#EXTM3U\n\
		#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aac\",NAME=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
		#EXT-X-STREAM-INF:BANDWIDTH=1000,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"aac\"\nvideo.m3u8\n";
	let server = serve(
		listener,
		vec![
			http_response("302 Found", &[("Location", "/new/master.m3u8")], b""),
			http_response("200 OK", &[], master.as_bytes()),
		],
	);
	let (mut import, ..) = import(Url::parse(&format!("{origin}/old/master.m3u8")).unwrap(), false);
	import.ensure_tracks().await.unwrap();
	server.await.unwrap();

	assert_eq!(import.video[0].playlist.as_str(), format!("{origin}/new/video.m3u8"));
	assert_eq!(import.audio[0].playlist.as_str(), format!("{origin}/new/audio.m3u8"));
}

#[tokio::test]
async fn redirected_media_playlist_resolves_against_its_final_url() {
	kio::clock::host_time(); // real TCP sockets
	let (init, fragments) = fmp4_parts(1);
	let (listener, origin) = listen().await;
	let media = listing("init.mp4", "#EXTINF:1,\n0.m4s\n");
	let moved = http_response("302 Found", &[("Location", "/new/video.m3u8")], b"");
	let server = serve(
		listener,
		vec![
			moved.clone(),
			http_response("200 OK", &[], media.as_bytes()),
			http_response("200 OK", &[], &init),
			http_response("200 OK", &[], &fragments[0]),
			// The reload asks the listed URL again, so a moved redirect is followed anew.
			moved,
			http_response("200 OK", &[], media.as_bytes()),
		],
	);
	let entry = Url::parse(&format!("{origin}/old/video.m3u8")).unwrap();
	let fetcher = fetcher(&entry);
	let mut track = TrackState::new("video[0]".to_string(), entry, select_muxed(), sink());
	let mut target_duration = None;
	assert_eq!(track.ingest(&fetcher, &mut target_duration).await.unwrap(), 1);
	assert_eq!(track.ingest(&fetcher, &mut target_duration).await.unwrap(), 0);

	let requests = server.await.unwrap();
	let paths: Vec<_> = requests.iter().map(|request| request_path(request)).collect();
	assert_eq!(
		paths,
		[
			"/old/video.m3u8",
			"/new/video.m3u8",
			"/new/init.mp4",
			"/new/0.m4s",
			"/old/video.m3u8",
			"/new/video.m3u8",
		]
	);
}

#[tokio::test]
async fn admission_failure_ends_import_without_retrying() {
	tokio::time::pause();
	let (mut import, ..) = import(Url::parse("https://example.com/master.m3u8").unwrap(), false);
	import.video.push(TrackState::new(
		"video[0]".to_string(),
		Url::parse("file:///refused.m3u8").unwrap(),
		select_muxed(),
		sink(),
	));
	assert!(matches!(
		futures_util::FutureExt::now_or_never(import.run()),
		Some(Err(Error::ResourceRefused))
	));
}

#[tokio::test]
async fn local_import_allows_local_resources() {
	let files = Files::new();
	files.write("resource", "sentinel");
	let url = files.url("resource");
	let fetcher = fetcher(&url);
	assert_eq!(
		fetcher.playlist(url.clone()).await.unwrap(),
		(Bytes::from_static(b"sentinel"), url.clone())
	);
	assert_eq!(fetcher.fetch(&ranged_resource(url)).await.unwrap(), b"nti"[..]);
}

#[tokio::test]
async fn unsupported_resources_are_refused() {
	let entry = Url::parse("https://example.com/master.m3u8").unwrap();
	for scheme in ["ftp", "data", "custom"] {
		let url = Url::parse(&format!("{scheme}://example.com/resource?token=secret")).unwrap();
		assert!(matches!(
			Fetcher::new(&Config::new(url.clone())),
			Err(Error::ResourceRefused)
		));
		let error = fetcher(&entry).playlist(url).await.unwrap_err().into_error();
		assert!(matches!(error, Error::ResourceRefused));
		assert!(!format!("{error} {error:?}").contains("secret"));
	}
}

/// One variant per resolution, best first, from the video family more players decode.
#[test]
fn a_master_keeps_its_best_variants() {
	// Each variant as its bandwidth, resolution, and codecs, named by its place in the master.
	type Variant = (u64, &'static str, &'static str);
	const AVC: &str = "avc1.4d401f";
	let cases: &[(&[Variant], &[&str])] = &[
		// The audio codec listed first doesn't hide the video.
		(&[(1, "", "mp4a.40.2,avc1.4d401f")], &["0"]),
		(&[(1, "", "mp4a.40.2,hvc1.1.6.L93.B0")], &["0"]),
		(&[(1, "", "mp4a.40.2,hev1.1.6.L93.B0")], &["0"]),
		(&[(1, "", "mp4a.40.2,av01.0.04M.08")], &["0"]),
		(&[(1, "", "mp4a.40.2,vp09.00.10.08")], &["0"]),
		(
			&[(3, "1920x1080", "hvc1.1.6.L120.B0"), (2, "1920x1080", "av01.0.08M.08")],
			&["1"],
		),
		(&[(1, "1280x720", AVC), (3, "1280x720", AVC)], &["1"]),
		(
			&[(1, "640x360", AVC), (5, "1920x1080", AVC), (3, "1280x720", AVC)],
			&["1", "2", "0"],
		),
		// An area past `u64` ranks by its true size: this one would wrap to 0.
		(&[(5, "1920x1080", AVC), (1, "4294967296x4294967296", AVC)], &["1", "0"]),
	];
	for (variants, chosen) in cases {
		let mut master = "#EXTM3U\n".to_string();
		for (index, (bandwidth, resolution, codecs)) in variants.iter().enumerate() {
			let resolution = match resolution {
				&"" => String::new(),
				resolution => format!("RESOLUTION={resolution},"),
			};
			master.push_str(&format!(
				"#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},{resolution}CODECS=\"{codecs}\"\n{index}\n"
			));
		}
		let parsed = Master::parse(master.as_bytes()).unwrap().unwrap();
		let uris: Vec<&str> = select_variants(parsed).iter().map(|variant| variant.uri).collect();
		assert_eq!(uris, *chosen, "{master}");
	}
}

/// A `len`-segment window starting at `media_sequence`, ended with `EXT-X-ENDLIST` or not.
fn window(media_sequence: u64, len: usize, end_list: bool) -> Media<'static> {
	let segments = "0.m4s\n".repeat(len);
	let end = if end_list { "#EXT-X-ENDLIST\n" } else { "" };
	let playlist = format!("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:{media_sequence}\n{segments}{end}");
	Media::parse(playlist.leak().as_bytes()).unwrap()
}

/// Where a track resumes in a window, by the next sequence it wants and whether it ever saw the
/// playlist live.
#[test]
fn a_track_anchors_by_its_position_in_the_window() {
	const EDGE: usize = 10 - ANCHOR_SEGMENTS;
	for (name, next, followed, (first, len, ended), index) in [
		(
			"joining a live window starts near its edge",
			None,
			false,
			(100, 10, false),
			Some(EDGE),
		),
		(
			"a window shorter than the rewind is taken whole",
			None,
			false,
			(0, 2, false),
			Some(0),
		),
		(
			"an empty live window is still joined",
			None,
			false,
			(100, 0, false),
			Some(0),
		),
		("one that already ended is refused", None, false, (100, 10, true), None),
		(
			"one that already ended is refused, however short",
			None,
			false,
			(100, 2, true),
			None,
		),
		(
			"one followed while empty, or before an eviction",
			None,
			true,
			(100, 10, true),
			Some(EDGE),
		),
		("resuming where it left off", Some(105), true, (100, 10, false), Some(5)),
		(
			"resuming in a playlist that ended",
			Some(105),
			true,
			(100, 10, true),
			Some(5),
		),
		(
			"a sequence reset rejoins near the edge",
			Some(500),
			true,
			(100, 10, false),
			Some(EDGE),
		),
		("a reset that also ended", Some(500), true, (100, 10, true), Some(EDGE)),
		(
			"falling behind takes everything left",
			Some(5),
			true,
			(100, 10, false),
			Some(0),
		),
	] {
		let mut track = track_state();
		track.next_sequence = next;
		track.followed = followed;
		match (track.anchor(&window(first, len, ended)), index) {
			(Ok(anchor), Some(index)) => assert_eq!(anchor, index, "{name}"),
			(
				Err(Failure {
					error: Error::PlaylistEnded,
					outcome: Outcome::Fatal,
				}),
				None,
			) => {}
			(other, _) => panic!("{name}: {other:?}"),
		}
		assert_eq!(track.followed, index.is_some(), "{name}");
		// A position outside the window is given up.
		assert_eq!(track.next_sequence, next.filter(|next| *next == 105), "{name}");
	}

	// An evicted track remembers that it saw the playlist live.
	let mut track = track_state();
	track.anchor(&window(100, 10, false)).unwrap();
	track.next_sequence = Some(110);
	track.evict();
	assert_eq!(track.anchor(&window(105, 10, true)).unwrap(), EDGE);

	// A window running past the last sequence is refused before anything is anchored.
	let mut track = track_state();
	let err = track.anchor(&window(u64::MAX, 1, false)).unwrap_err().into_error();
	assert!(matches!(
		err,
		Error::SequenceOverflow {
			kind: SequenceKind::Media,
			value: u64::MAX,
		}
	));
	assert!(!track.followed);
}

#[tokio::test(start_paused = true)]
async fn variantless_master_is_not_treated_as_media() {
	let files = Files::new();
	files.write(
		"master.m3u8",
		"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",URI=\"audio.m3u8\"\n",
	);
	let (mut import, ..) = import(files.url("master.m3u8"), false);
	assert!(matches!(
		import.ensure_tracks().await,
		Err(Failure {
			error: Error::NoVariants,
			outcome: Outcome::Retry
		})
	));
}

/// An offset-less range follows the one before it, in the same resource only.
#[test]
fn byte_ranges_resolve_against_the_one_before() {
	let url = |name: &str| signed(&Url::parse(&format!("https://example.com/{name}")).unwrap());
	let range = |length, offset| Some(ByteRange { length, offset });
	let mut cursor = RangeCursor::default();
	let first = cursor.resolve(url("a.mp4"), range(20, Some(10))).unwrap();
	assert_eq!(first.range.unwrap().start, 10);
	let second = cursor.resolve(url("a.mp4"), range(5, None)).unwrap();
	assert_eq!(second.range.unwrap().start, 30);

	for err in [
		cursor.resolve(url("b.mp4"), range(5, None)).unwrap_err(),
		resolve_map(url("init.mp4"), range(20, None)).unwrap_err(),
	] {
		assert!(matches!(err, Error::MissingByteRangeOffset { .. }), "{err:?}");
		assert_redacted(&err);
	}

	let empty = cursor.resolve(url("a.mp4"), range(0, Some(10))).unwrap_err();
	assert!(
		matches!(
			empty,
			Error::InvalidByteRange {
				start: 10,
				length: 0,
				..
			}
		),
		"{empty:?}"
	);
	assert_redacted(&empty);
}

#[tokio::test]
async fn playlist_parse_error_omits_the_playlist() {
	let err = Media::parse(b"#EXTINF:1,\nseg.m4s?jwt=s3cret\n").unwrap_err();
	assert!(matches!(err, Error::ParsePlaylist(_)));
	assert_redacted(&err);
}

/// A ranged request accepts only the range it asked for, and no error names the signed URL.
#[tokio::test]
async fn a_ranged_response_must_match_its_request() {
	type Check = fn(&Result<Bytes>) -> bool;
	let cases: [(&str, Option<&str>, &[u8], Check); 4] = [
		(
			"206 Partial Content",
			Some("bytes 2-4/6"),
			b"cde",
			|r| matches!(r, Ok(bytes) if bytes == &b"cde"[..]),
		),
		("200 OK", None, b"abcdef", |r| {
			matches!(r, Err(Error::ByteRangeIgnored { status: 200, .. }))
		}),
		("206 Partial Content", Some("bytes 2-4/6"), b"cd", |r| {
			matches!(
				r,
				Err(Error::ByteRangeLengthMismatch {
					expected: 3,
					actual: 2,
					..
				})
			)
		}),
		("206 Partial Content", Some("bytes 3-5/6"), b"def", |r| {
			matches!(r, Err(Error::ByteRangeResponseMismatch { start: 2, end: 4, .. }))
		}),
	];
	for (status, range, body, expected) in cases {
		let (listener, origin) = listen().await;
		let headers: Vec<_> = range.iter().map(|range| ("Content-Range", *range)).collect();
		let server = serve(listener, vec![http_response(status, &headers, body)]);
		let url = signed(&Url::parse(&format!("{origin}/media.mp4")).unwrap());
		let result = fetcher(&url).fetch(&ranged_resource(url)).await;
		assert!(expected(&result), "{status} {range:?}: {result:?}");
		if let Err(err) = &result {
			assert_redacted(err);
		}
		let request = server.await.unwrap().remove(0);
		assert!(request.to_lowercase().contains("range: bytes=2-4\r\n"), "{request}");
	}
}

#[tokio::test]
async fn ranged_http_resource_refuses_overrun_before_the_body_ends() {
	// The body promises far more than the range and stays open after the first bytes, so
	// only a fetch that refuses mid-stream returns before the request timeout.
	let (listener, origin) = listen().await;
	let url = signed(&Url::parse(&format!("{origin}/media.mp4")).unwrap());
	let server = tokio::spawn(async move {
		let (mut stream, _) = accept(&listener).await;
		let head = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-4/6\r\nContent-Length: 1000000\r\n\r\n";
		stream.write_all(head.as_bytes()).await.unwrap();
		stream.write_all(b"cdefgh").await.unwrap();
		// Hold the connection until the client hangs up.
		let _ = stream.read(&mut [0; 1024]).await;
	});

	let err = fetcher(&url).fetch(&ranged_resource(url)).await.unwrap_err();
	server.await.unwrap();
	assert!(matches!(err, Error::ByteRangeLengthMismatch { expected: 3, .. }));
	assert_redacted(&err);
}

/// One file holding the fixture's init and four complete fragments, and a playlist
/// listing the first `count` of them, ended with `EXT-X-ENDLIST` or not. The file is the same
/// whatever `count`, so rewriting the playlist models a live window growing. Only the first
/// segment carries a byte offset; the rest chain off it.
fn recording(count: usize, end_list: bool) -> (Vec<u8>, String) {
	// The fifth moof has no mdat, so stop before it.
	let (init, segments) = fmp4_parts(4);
	let mut playlist = format!(
		"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"media.mp4\",BYTERANGE=\"{}@0\"\n",
		init.len()
	);
	let mut offset = format!("@{}", init.len());
	for segment in &segments[..count] {
		playlist.push_str(&format!(
			"#EXTINF:1,\n#EXT-X-BYTERANGE:{}{offset}\nmedia.mp4\n",
			segment.len()
		));
		offset.clear();
	}
	if end_list {
		playlist.push_str("#EXT-X-ENDLIST\n");
	}
	([vec![init], segments].concat().concat(), playlist)
}

/// [`recording`] on disk as `media.mp4`, listed by `media.m3u8`.
fn recorded(count: usize, end_list: bool) -> Files {
	let (resource, playlist) = recording(count, end_list);
	let files = Files::new();
	files.write("media.mp4", resource);
	files.write("media.m3u8", playlist);
	files
}

/// A live window longer than `ANCHOR_SEGMENTS` is joined mid-playlist, which means the
/// state HLS carries across the whole playlist has to be replayed from the skipped
/// prefix. `EXT-X-MAP` is read only on the segment right after the tag, so
/// without that replay the importer is never built and every segment fails with
/// `MissingMap`; the offset-less byte ranges would not resolve either.
#[tokio::test(start_paused = true)]
async fn joins_mid_window_using_prefix_map_and_byte_ranges() {
	let files = recorded(4, false);
	let (mut import, catalog, _) = import(files.url("media.m3u8"), false);
	import.init().await.unwrap();

	// Four segments and a three-segment rewind, so segment 0 is skipped: the one
	// carrying both the EXT-X-MAP and the only explicit byte offset.
	assert!(import.video[0].generation.is_some());
	assert_eq!(import.video[0].next_sequence, Some(4));
	let snapshot = catalog.snapshot();
	assert_eq!(
		(snapshot.video.renditions.len(), snapshot.audio.renditions.len()),
		(1, 1)
	);
}

/// A cooperative stop may land in the middle of the current fMP4 fragment. The complete
/// fragments before it still finish the tracks and catalog cleanly.
#[tokio::test(start_paused = true)]
async fn a_stop_finishes_after_an_incomplete_fragment() {
	let (init, fragments) = fmp4_parts(2);
	let files = Files::new();
	files.write("init.mp4", init);
	files.write("0.m4s", &fragments[0]);
	files.write("1.m4s", &fragments[1][..fragments[1].len() - 1]);
	files.write(
		"media.m3u8",
		listing("init.mp4", "#EXTINF:1,\n0.m4s\n#EXTINF:1,\n1.m4s\n"),
	);
	let (mut import, ..) = import(files.url("media.m3u8"), false);
	import.init().await.unwrap();
	assert!(import.finish().is_ok());
}

/// A playlist that has already ended when the import joins it is refused before anything is
/// published, rather than importing its last few segments and ending as if they were the whole
/// recording. The refusal is settled, so `run` reports it without spending the retry budget.
#[tokio::test(start_paused = true)]
async fn an_initially_ended_playlist_is_refused() {
	let files = recorded(4, true);
	let (mut import, catalog, _) = import(files.url("media.m3u8"), false);

	assert!(matches!(import.init().await, Err(Error::PlaylistEnded)));
	assert!(import.video[0].generation.is_none(), "nothing was imported");
	assert!(catalog.snapshot().video.renditions.is_empty());

	let run = kio::clock::timeout(Duration::from_secs(5), import.run())
		.await
		.expect("a settled refusal skips the retry budget");
	assert!(matches!(run, Err(Error::PlaylistEnded)));
}

/// Two recorded variants, `low.m3u8` and `high.m3u8`, behind `master.m3u8`.
fn ladder() -> Files {
	let files = recorded(3, false);
	files.write("low.m3u8", recording(3, false).1);
	files.write("high.m3u8", recording(3, false).1);
	files.write(
		"master.m3u8",
		"#EXTM3U\n\
		#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360,CODECS=\"avc1.4d401f\"\nlow.m3u8\n\
		#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f\"\nhigh.m3u8\n",
	);
	files
}

/// One rendition that had already ended is refused even while another is live and ingesting,
/// rather than importing a broadcast without it until the live one ends.
#[tokio::test(start_paused = true)]
async fn an_ended_rendition_beside_a_live_one_is_refused() {
	let files = ladder();
	files.write("high.m3u8", recording(4, true).1);
	let (mut import, ..) = import(files.url("master.m3u8"), false);
	let run = kio::clock::timeout(Duration::from_secs(5), import.run())
		.await
		.expect("the ended rendition ends the import");
	assert!(matches!(run, Err(Error::PlaylistEnded)), "{run:?}");
}

/// A rendition whose playlist ends while a sibling stays live finishes at once, so the caption
/// channels it carried pass to the sibling, rather than holding them until the whole import
/// finishes. It is never fetched again, so losing its playlist cannot evict it.
#[tokio::test(start_paused = true)]
async fn a_rendition_that_ends_beside_a_live_one_finishes_at_once() {
	let files = ladder();
	let (mut import, ..) = import(files.url("master.m3u8"), false);
	import.init().await.unwrap();

	files.write("low.m3u8", recording(4, true).1);
	files.write("high.m3u8", recording(4, false).1);
	let outcome = import.step(OnFailure::Fail).await.unwrap();
	assert!(!outcome.ended, "the live rendition keeps the import going");
	files.remove("low.m3u8");
	for _ in 0..=MAX_RENDITION_FAILURES {
		let [high, low] = &import.video[..] else {
			panic!("both variants are imported")
		};
		assert!(low.ended && low.generation.is_none() && low.finished.is_some());
		assert!(!high.ended && high.generation.is_some() && high.finished.is_none());
		import.step(OnFailure::Fail).await.unwrap();
	}
	let _finished = import.finish().unwrap();
}

/// A followed playlist that gains `EXT-X-ENDLIST` ends the import once its last segment is in,
/// including one published alongside the end, and the finished import keeps serving it,
/// catalog included, while it is held.
#[tokio::test(start_paused = true)]
async fn a_playlist_that_ends_later_finishes_the_import() {
	let files = recorded(3, false);
	let (mut import, _, consumer) = import(files.url("media.m3u8"), false);
	import.init().await.unwrap();
	assert_eq!(
		import.video[0].next_sequence,
		Some(3),
		"the live window was joined whole"
	);
	assert!(!import.video[0].ended);

	files.write("media.m3u8", recording(4, true).1);
	kio::clock::timeout(Duration::from_secs(10), import.run())
		.await
		.expect("an ended playlist ends the import")
		.unwrap();
	assert_eq!(import.video[0].next_sequence, Some(4), "the final segment was imported");
	let _finished = import.finish().unwrap();
	let mut listed = consumer.track("catalog.json").unwrap().subscribe(None).await.unwrap();
	assert!(
		listed.recv_group().await.unwrap().is_some(),
		"the late subscriber reads the catalog"
	);
}

/// A rendition that has stopped making progress is dropped after a few consecutive
/// failures, which closes its recorders and retires its catalog entries.
#[tokio::test(start_paused = true)]
async fn a_persistently_failing_rendition_is_evicted() {
	let files = recorded(2, false);
	let (mut import, ..) = import(files.url("media.m3u8"), false);
	import.init().await.unwrap();

	// The source goes away underneath us.
	files.remove("media.m3u8");
	for _ in 0..MAX_RENDITION_FAILURES {
		assert!(
			import.video[0].generation.is_some(),
			"a transient failure keeps the rendition"
		);
		import.step(OnFailure::Warn).await.unwrap();
	}
	assert!(import.video[0].generation.is_none(), "the dead rendition is retired");
}

/// A segment the importer refuses, malformed or rewound under the same init, ends the import at
/// once, even while a sibling rendition is healthy: it is not retried, and the rendition is not
/// evicted and rejoined as fresh tracks.
#[tokio::test(start_paused = true)]
async fn a_decode_failure_ends_the_import() {
	for (cmaf, malformed) in [(false, false), (false, true), (true, false), (true, true)] {
		let files = Files::new();
		files.write_synth(&synth(true), "video", &[5_000_000, 7_000_000]);
		files.write_synth(&synth(false), "audio", &[5_000_000, 0]);
		if malformed {
			// An mdat without a moof is refused at its header.
			files.write("audio1.m4s", b"\0\0\0\x0cmdatdata");
		}
		files.write(
			"master.m3u8",
			"#EXTM3U\n\
			#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
			#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS=\"avc1.4d401f,opus\",AUDIO=\"aud\"\n\
			video.m3u8\n",
		);
		let first = |kind: &str| listing(&format!("{kind}init.mp4"), &format!("#EXTINF:1,\n{kind}0.m4s\n"));
		for kind in ["video", "audio"] {
			files.write(&format!("{kind}.m3u8"), first(kind));
		}
		let (mut import, ..) = import(files.url("master.m3u8"), cmaf);
		import.init().await.unwrap();

		for kind in ["video", "audio"] {
			let next = format!("{}#EXT-X-DISCONTINUITY\n#EXTINF:1,\n{kind}1.m4s\n", first(kind));
			files.write(&format!("{kind}.m3u8"), next);
		}
		let run = kio::clock::timeout(Duration::from_secs(5), import.run())
			.await
			.expect("a decode failure is not retried");
		assert!(
			matches!(&run, Err(Error::Decode { rendition, .. }) if rendition == "audio[0]"),
			"cmaf={cmaf} malformed={malformed}: {run:?}"
		);
		assert!(import.audio[0].generation.is_some(), "the rendition is kept");
	}
}

/// A segment that fails before the importer reads any of it leaves the generation to retry,
/// while one that fails part way retires it, and the next pass rejoins through a new importer.
#[tokio::test(start_paused = true)]
async fn a_segment_cut_short_retires_its_generation() {
	let files = Files::new();
	files.write_synth(&synth(true), "", &[5_000_000, 7_000_000]);
	let first = listing("init.mp4", "#EXTINF:1,\n0.m4s\n");
	files.write("media.m3u8", &first);
	let (mut import, ..) = import(files.url("media.m3u8"), false);
	import.init().await.unwrap();

	let segment = files.read("1.m4s");
	files.remove("1.m4s");
	let both = format!("{first}#EXTINF:1,\n1.m4s\n");
	files.write("media.m3u8", &both);
	let step = import.step(OnFailure::Warn).await.unwrap();
	assert!(matches!(
		step.failed,
		Some(Failure {
			error: Error::Io(_),
			..
		})
	));
	assert!(
		import.video[0].generation.is_some(),
		"nothing was read, so the importer is intact"
	);

	// The range asks for more than the file holds, so the body ends short after the importer
	// has read all of it.
	files.write("1.m4s", &segment);
	let cut = format!("{first}#EXTINF:1,\n#EXT-X-BYTERANGE:{}@0\n1.m4s\n", segment.len() + 1);
	files.write("media.m3u8", cut);
	let step = import.step(OnFailure::Warn).await.unwrap();
	assert!(matches!(
		step.failed,
		Some(Failure {
			error: Error::ByteRangeLengthMismatch { .. },
			..
		})
	));
	assert!(
		import.video[0].generation.is_none(),
		"a half-read segment retires the importer"
	);

	files.write("media.m3u8", &both);
	let step = import.step(OnFailure::Warn).await.unwrap();
	assert!(step.failed.is_none());
	assert!(import.video[0].generation.is_some());
	drop(import.finish().unwrap());
}

/// A playlist or init segment, which must be held whole, is refused once it passes its bound.
#[tokio::test(start_paused = true)]
async fn oversized_playlist_and_init_are_refused() {
	let files = Files::new();
	files.write("big.m3u8", vec![b'#'; MAX_PLAYLIST_BYTES + 1]);
	files.write("media.mp4", vec![0; MAX_INIT_BYTES + 1]);
	files.write("media.m3u8", listing("media.mp4", "#EXTINF:1,\nmedia.mp4\n"));
	let url = files.url("big.m3u8");
	let playlist = fetcher(&url).playlist(url).await.unwrap_err().into_error();
	let init = import(files.url("media.m3u8"), false).0.init().await.unwrap_err();
	for (err, bound) in [(playlist, MAX_PLAYLIST_BYTES), (init, MAX_INIT_BYTES)] {
		assert!(
			matches!(err, Error::ResourceTooLarge { limit, .. } if limit == bound),
			"{err:?}"
		);
	}
}

#[tokio::test(start_paused = true)]
async fn map_change_replaces_importer_and_catalog_generation() {
	let (init, fragments) = fmp4_parts(2);
	let files = Files::new();
	files.write("init.mp4", &init);
	files.write("other.mp4", &init);
	files.write("0.m4s", &fragments[0]);
	files.write("1.m4s", &fragments[1]);
	let changed = format!("#EXTINF:1,\n0.m4s\n{CHANGED_MAP}#EXTINF:1,\n1.m4s\n");
	files.write("media.m3u8", listing("init.mp4", &changed));
	let (mut import, catalog, _) = import(files.url("media.m3u8"), false);
	import.init().await.unwrap();

	assert_eq!(tracks(&catalog).0.len(), 2, "one video and one audio");
	let generation = import.video[0].generation.as_ref().unwrap();
	assert_eq!(generation.map.url, files.url("other.mp4"));
}

/// Everything `track` still holds, from its first group.
async fn replay(consumer: &broadcast::Consumer, track: &str) -> moq_net::track::Ordered {
	let all = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
		moq_net::track::Start::Live {
			min: None,
			max: Some(Duration::from_secs(3600)),
		},
	)]);
	let track = consumer.track(track).unwrap().subscribe(all).await.unwrap();
	track.ordered()
}

/// The first frame of every buffered group in microseconds, without waiting for another source
/// event. Each group must start at its first frame, in the track's timescale.
fn group_stamps(subscriber: &mut moq_net::track::Ordered) -> (Vec<u64>, Option<moq_net::Error>) {
	let mut out = Vec::new();
	loop {
		let mut group = match subscriber.poll_next_group(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(group))) => group,
			Poll::Pending | Poll::Ready(Ok(None)) => break,
			Poll::Ready(Err(error)) => return (out, Some(error)),
		};
		let frame = match group.poll_read_frame(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(frame))) => frame,
			Poll::Ready(Err(error)) => return (out, Some(error)),
			other => panic!("reading a published group's first frame: {other:?}"),
		};
		assert_eq!(
			group.start,
			frame.timestamp.value(),
			"a group starts at its first frame"
		);
		out.push(frame.timestamp.as_micros().unwrap() as u64);
	}
	(out, None)
}

/// The one track that plays: the only live one, or the only one listed.
fn only_track(catalog: &CatalogProducer) -> String {
	let (live, listed) = tracks(catalog);
	let names = if live.is_empty() { listed } else { live };
	let [name] = &names[..] else { panic!("{names:?}") };
	name.clone()
}

/// The names of the video and audio renditions that have not finished, and of every one.
fn tracks(catalog: &CatalogProducer) -> (Vec<String>, Vec<String>) {
	let snapshot = catalog.snapshot();
	let video = (snapshot.video.renditions.iter()).map(|(name, config)| (name.clone(), config.end));
	let audio = (snapshot.audio.renditions.iter()).map(|(name, config)| (name.clone(), config.end));
	let all: Vec<_> = video.chain(audio).collect();
	let live = all.iter().filter(|(_, end)| end.is_none());
	(
		live.map(|(name, _)| name.clone()).collect(),
		all.iter().map(|(name, _)| name.clone()).collect(),
	)
}

/// A one-track fMP4 muxer for synthesized VP8 video or Opus audio.
fn synth(video: bool) -> moq_mux::container::fmp4::Muxer {
	use hang::catalog::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};
	use moq_mux::container::fmp4::Muxer;

	if video {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(50.0);
		Muxer::video(&config).unwrap()
	} else {
		Muxer::audio(&AudioConfig::new(AudioCodec::Opus, 48_000, 2)).unwrap()
	}
}

/// One rendition fed playlists directly, past its reloads.
struct Fed {
	track: TrackState,
	fetcher: Fetcher,
	catalog: CatalogProducer,
	consumer: broadcast::Consumer,
}

impl Fed {
	fn new(files: &Files, video: bool, cmaf: bool) -> Self {
		let mut broadcast = broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = CatalogProducer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let select = if video {
			select_video_only()
		} else {
			select_audio_only()
		};
		let playlist = files.url("media.m3u8");
		Self {
			fetcher: fetcher(&playlist),
			track: TrackState::new(
				"rendition".to_string(),
				playlist,
				select,
				Sink::new(broadcast, catalog.clone(), cmaf),
			),
			catalog,
			consumer,
		}
	}

	async fn load(&mut self, playlist: &str) -> Result<usize> {
		let playlist = Media::parse(playlist.as_bytes()).unwrap();
		let base = self.track.playlist.clone();
		self.track
			.consume_segments(&self.fetcher, &playlist, &base)
			.await
			.map_err(Failure::into_error)
	}
}

const DISCONTINUITY: &str = "#EXT-X-DISCONTINUITY\n";

/// A different `EXT-X-MAP` resource, even with identical bytes.
const CHANGED_MAP: &str = "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"other.mp4\"\n";

/// What a reload does to the track that carried the segment before it.
#[derive(Debug)]
enum Reload {
	/// The same track carries on at the source's times, each keyframe opening its own group.
	Continues,
	/// Nothing is published for it, not even an aborted group.
	Refused,
	/// Another track takes over at the source's times.
	Fresh,
}

/// Source time runs on across a discontinuity or a sequence jump, a new init segment starts a new
/// track, and a rewind under the same init is refused, whether or not the source signalled it.
#[tokio::test(start_paused = true)]
async fn a_reload_keeps_replaces_or_refuses_the_track() {
	const FIRST: &str = "#EXTINF:1,\n0.m4s\n";
	for (before, tags, second, expected) in [
		(FIRST, DISCONTINUITY, 7_000_000, Reload::Continues),
		("", "#EXT-X-MEDIA-SEQUENCE:5\n", 7_000_000, Reload::Continues),
		(FIRST, DISCONTINUITY, 0, Reload::Refused),
		(FIRST, "", 0, Reload::Refused),
		(FIRST, CHANGED_MAP, 0, Reload::Fresh),
		(FIRST, CHANGED_MAP, 7_000_000, Reload::Fresh),
	] {
		for (video, cmaf) in [(false, false), (false, true), (true, false), (true, true)] {
			let label = format!("{tags:?} to {second}: {expected:?}, video={video} cmaf={cmaf}");
			let files = Files::new();
			let third = second + 2_000_000;
			files.write_synth(&synth(video), "", &[5_000_000, second, third]);
			files.write("other.mp4", files.read("init.mp4"));

			let mut fed = Fed::new(&files, video, cmaf);
			fed.load(&listing("init.mp4", FIRST)).await.unwrap();
			let old = only_track(&fed.catalog);
			let mut old_groups = replay(&fed.consumer, &old).await;

			let after = format!("{before}{tags}#EXTINF:1,\n1.m4s\n#EXTINF:1,\n2.m4s\n");
			let result = fed.load(&listing("init.mp4", &after)).await;
			let new = only_track(&fed.catalog);
			let (old_stamps, error) = group_stamps(&mut old_groups);
			assert!(error.is_none(), "{label}: {error:?}");
			match expected {
				Reload::Continues => {
					assert_eq!(result.unwrap(), 2, "{label}");
					assert_eq!(new, old, "{label}");
					assert_eq!(old_stamps, [5_000_000, second, third], "{label}");
				}
				Reload::Refused => {
					assert!(matches!(result, Err(Error::Decode { .. })), "{label}: {result:?}");
					assert_eq!(new, old, "{label}");
					assert_eq!(old_stamps, [5_000_000], "{label}");
				}
				Reload::Fresh => {
					assert_eq!(result.unwrap(), 2, "{label}");
					assert_ne!(new, old, "{label}");
					assert_eq!(old_stamps, [5_000_000], "{label}");
					let (stamps, error) = group_stamps(&mut replay(&fed.consumer, &new).await);
					assert!(error.is_none(), "{label}: {error:?}");
					assert_eq!(stamps, [second, third], "{label}");
				}
			}
		}
	}
}

/// `init` with a TTML track 2 added, at a 1 kHz timescale.
fn with_ttml(init: &[u8]) -> Vec<u8> {
	use mp4_atom::{Decode as _, Encode as _};

	let mut cursor = std::io::Cursor::new(init);
	let ftyp = mp4_atom::Ftyp::decode(&mut cursor).unwrap();
	let mut moov = mp4_atom::Moov::decode(&mut cursor).unwrap();
	let mut trak = moov.trak[0].clone();
	trak.tkhd.track_id = 2;
	trak.mdia.hdlr.handler = b"subt".into();
	trak.mdia.mdhd.timescale = 1000;
	trak.mdia.minf.stbl.stsd.codecs = vec![mp4_atom::Codec::Metx(mp4_atom::Metx {
		metadata: mp4_atom::MetaData {
			data_reference_index: 1,
		},
		content_encoding: "http://www.w3.org/ns/ttml".into(),
		namespace: String::new(),
		schema_location: String::new(),
		btrt: None,
	})];
	moov.trak.push(trak);
	let mvex = moov.mvex.as_mut().unwrap();
	let mut trex = mvex.trex[0].clone();
	trex.track_id = 2;
	mvex.trex.push(trex);
	let mut output = Vec::new();
	ftyp.encode(&mut output).unwrap();
	moov.encode(&mut output).unwrap();
	// mp4-atom writes TTML's `stpp` entry as the `metx` it shares a layout with.
	let at = output.windows(4).position(|kind| kind == b"metx").unwrap();
	output[at..at + 4].copy_from_slice(b"stpp");
	output
}

/// A fragment carrying one TTML cue on track 2 at `decode_time` ms, with no duration.
fn durationless_ttml(decode_time: u64) -> Vec<u8> {
	use mp4_atom::Encode as _;

	let cue = br#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="0s" end="1s">Hello</p></div></body></tt>"#;
	let moof = mp4_atom::Moof {
		mfhd: mp4_atom::Mfhd { sequence_number: 1 },
		traf: vec![mp4_atom::Traf {
			tfhd: mp4_atom::Tfhd {
				track_id: 2,
				default_sample_duration: Some(0),
				..Default::default()
			},
			tfdt: Some(mp4_atom::Tfdt {
				base_media_decode_time: decode_time,
			}),
			trun: vec![mp4_atom::Trun {
				data_offset: None,
				samples: vec![mp4_atom::TrunEntry {
					size: Some(cue.len() as u32),
					..Default::default()
				}]
				.into(),
			}],
			..Default::default()
		}],
	};
	let mut output = Vec::new();
	moof.encode(&mut output).unwrap();
	mp4_atom::Mdat { data: cue.to_vec() }.encode(&mut output).unwrap();
	output
}

/// A contiguous `EXT-X-MAP` change while a TTML cue waits for the fragment that ends it fails
/// only the text track, and the rendition keeps importing under the new init. A segment truncated
/// mid-sample there still stops the import.
#[tokio::test(start_paused = true)]
async fn a_contiguous_map_change_fails_only_a_held_cue() {
	for truncated in [false, true] {
		let files = Files::new();
		files.write_synth(&synth(false), "", &[5_000_000, 5_020_000]);
		files.write("text.mp4", with_ttml(&files.read("init.mp4")));
		let mut segment = files.read("0.m4s");
		match truncated {
			true => segment.truncate(segment.len() - 2),
			false => segment.extend(durationless_ttml(5_000)),
		}
		files.write("0.m4s", segment);

		let mut fed = Fed::new(&files, false, false);
		let before = listing("text.mp4", "#EXTINF:1,\n0.m4s\n");
		fed.load(&before).await.unwrap();
		let text = fed.catalog.snapshot().text.renditions.keys().next().cloned();
		let after = format!("{before}#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n1.m4s\n");
		if truncated {
			let result = fed.load(&after).await;
			assert!(matches!(result, Err(Error::Decode { .. })), "{result:?}");
			continue;
		}
		let mut text = fed
			.consumer
			.track(&text.unwrap())
			.unwrap()
			.subscribe(None)
			.await
			.unwrap()
			.ordered();
		fed.load(&after).await.unwrap();
		let snapshot = fed.catalog.snapshot();
		assert!(snapshot.text.renditions.is_empty());
		assert_eq!(tracks(&fed.catalog).0.len(), 1);
		let (groups, error) = group_stamps(&mut text);
		assert!(groups.is_empty());
		assert!(error.is_some(), "the held cue fails its track");
		assert_eq!(fed.track.failed.len(), 1, "the failed text track is reported");
	}
}

/// A live playlist that declares a segment missing (`EXT-X-GAP`, as the exporter lists a grid
/// slot no group starts in) is followed past it across reloads: the gap's URI, which answers
/// 404, is never requested, the sequence advances over it, and the media after it is delivered
/// as a group of its own. A missing segment it doesn't declare is a failure to retry.
#[tokio::test]
async fn only_a_declared_gap_is_skipped() {
	kio::clock::host_time(); // real TCP sockets
	for cmaf in [false, true] {
		let files = Files::new();
		files.write_synth(&synth(true), "", &[5_000_000, 7_000_000, 9_000_000]);
		let routes = Arc::new(Routes::default());
		for name in ["init.mp4", "0.m4s", "2.m4s"] {
			routes.set(&format!("/{name}"), files.read(name));
		}
		let head = listing("init.mp4", "#EXTINF:2,\n0.m4s\n");
		let gap = format!("{head}#EXT-X-GAP\n#EXTINF:2,\n1.m4s\n");
		let after = format!("{gap}#EXTINF:2,\n2.m4s\n");
		routes.set("/media.m3u8", &*head);

		let (listener, origin) = listen().await;
		let server = tokio::spawn(routes.clone().serve(listener));
		let entry = Url::parse(&format!("{origin}/media.m3u8")).unwrap();
		let (mut import, catalog, consumer) = import(entry, cmaf);
		import.init().await.unwrap();
		let mut track = replay(&consumer, &only_track(&catalog)).await;

		// The reload ends on the gap: nothing is fetched for it, and the cursor moves past it.
		// The next one lists the media after it.
		for (playlist, wrote, next) in [(&gap, None, 2), (&after, Some(1), 3)] {
			routes.set("/media.m3u8", &**playlist);
			let step = import.step(OnFailure::Warn).await.unwrap();
			assert!(step.failed.is_none(), "cmaf={cmaf}: {:?}", step.failed);
			assert!(wrote.is_none_or(|wrote| step.wrote_segments == wrote), "cmaf={cmaf}");
			assert_eq!(import.video[0].next_sequence, Some(next), "cmaf={cmaf}");
		}
		let (groups, terminal) = group_stamps(&mut track);
		assert!(terminal.is_none(), "cmaf={cmaf}: {terminal:?}");
		assert_eq!(groups, [5_000_000, 9_000_000], "cmaf={cmaf}");
		assert!(
			!routes.requested.lock().unwrap().iter().any(|path| path == "/1.m4s"),
			"cmaf={cmaf}: the gap was requested"
		);

		routes.set("/media.m3u8", format!("{after}#EXTINF:2,\n3.m4s\n"));
		let step = import.step(OnFailure::Warn).await.unwrap();
		assert!(step.failed.is_some(), "a 404 for a listed segment is a failure");
		assert_eq!(import.video[0].next_sequence, Some(3), "the missing segment is retried");
		drop(import.finish().unwrap());
		server.abort();
	}
}

/// The import's timebase never withholds the catalog, and an importer replacing a rendition on a
/// new `EXT-X-MAP` after that catalog is out shifts by the same offset as the first one: none,
/// since the first placed the clock. A fresh offset would shift it by its own arrival.
#[tokio::test(start_paused = true)]
async fn a_replacement_importer_keeps_the_offset() {
	let files = Files::new();
	files.write_synth(&synth(false), "", &[5_000_000, 7_000_000]);
	let mut broadcast = broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = CatalogProducer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut catalogs = catalog.consume().unwrap();
	let sink = Sink::new(broadcast, catalog.clone(), false);

	let mut first = sink.importer(&select_muxed());
	first.decode(&files.read("init.mp4")).unwrap();
	first.decode(&files.read("0.m4s")).unwrap();
	assert!(
		matches!(catalogs.poll_next(&kio::Waiter::noop()), Poll::Ready(Ok(Some(_)))),
		"the initial catalog is out while the timebase lives"
	);
	let (stamps, _) = group_stamps(&mut replay(&consumer, &only_track(&catalog)).await);
	assert_eq!(stamps, [5_000_000]);

	// Let the clock run on, so a fresh offset could not land back on the source's timestamps.
	kio::clock::sleep(Duration::from_millis(50)).await;
	let mut second = sink.importer(&select_muxed());
	second.decode(&files.read("init.mp4")).unwrap();
	drop(first);
	second.decode(&files.read("1.m4s")).unwrap();
	let (stamps, _) = group_stamps(&mut replay(&consumer, &only_track(&catalog)).await);
	assert_eq!(stamps, [7_000_000]);
}

/// Resolve `ensure_tracks` against a master playlist written to a temp file.
async fn discover(master: &str) -> Import {
	let files = Files::new();
	files.write("master.m3u8", master);
	let (mut import, ..) = import(files.url("master.m3u8"), false);
	import.ensure_tracks().await.unwrap();
	import
}

#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn discovery_logs_redact_playlist_credentials() {
	let audio = signed(&Url::parse("https://example.com/audio.m3u8").unwrap());
	let master = format!(
		"#EXTM3U\n\
		#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",URI=\"{audio}\"\n\
		#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"aud\"\n\
		video.m3u8?jwt=s3cret#f4ag\n"
	);
	let hls = discover(&master).await;
	assert_eq!(hls.audio[0].playlist, audio);

	assert!(logs_contain("selected master playlist renditions"));
	assert!(logs_contain("audio=\"https://example.com/audio.m3u8\""));
	for credential in CREDENTIALS {
		assert!(!logs_contain(credential), "log leaked {credential}");
	}
}

/// The catalog consumer jumps to the newest snapshot, so this looks while the second
/// rendition's playlist is still withheld: on a pass that publishes early, that read is
/// already the first catalog, and it must list every rendition.
#[tokio::test]
async fn first_catalog_lists_every_rendition() {
	kio::clock::host_time(); // real TCP sockets
	let files = Files::new();
	let routes = Arc::new(Routes {
		gate: Some(("/audio.m3u8", Notify::new(), Notify::new())),
		..Default::default()
	});
	for kind in ["video", "audio"] {
		files.write_synth(&synth(kind == "video"), kind, &[5_000_000]);
		for name in [format!("{kind}init.mp4"), format!("{kind}0.m4s")] {
			routes.set(&format!("/{name}"), files.read(&name));
		}
		let playlist = listing(&format!("{kind}init.mp4"), &format!("#EXTINF:1,\n{kind}0.m4s\n"));
		routes.set(&format!("/{kind}.m3u8"), playlist);
	}
	routes.set(
		"/master.m3u8",
		"#EXTM3U\n\
		#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
		#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"aud\"\n\
		video.m3u8\n",
	);
	let (listener, origin) = listen().await;
	let server = tokio::spawn(routes.clone().serve(listener));
	let (mut import, catalog, _) = import(Url::parse(&format!("{origin}/master.m3u8")).unwrap(), false);
	let mut consumer = catalog.consume().unwrap();

	// Keep the import alive across the read: dropping it tears the catalog track down,
	// and the consumer would see that instead of the snapshot.
	let importing = tokio::spawn(async move {
		let result = import.init().await;
		(result, import)
	});

	// Whether a catalog is out, which must list both renditions if so.
	let mut listed = || match consumer.poll_next(&kio::Waiter::noop()) {
		Poll::Pending => false,
		Poll::Ready(Ok(Some(snapshot))) => {
			let (video, audio) = (snapshot.value.video.renditions, snapshot.value.audio.renditions);
			assert_eq!((video.len(), audio.len()), (1, 1));
			true
		}
		other => panic!("the catalog failed: {other:?}"),
	};
	// Video has finished ingesting: its playlist, init, and segments all precede this fetch.
	let (_, arrived, release) = routes.gate.as_ref().unwrap();
	arrived.notified().await;
	let early = listed();
	release.notify_one();
	let (result, _import) = importing.await.unwrap();
	result.unwrap();
	assert!(early || listed());
	server.abort();
}
