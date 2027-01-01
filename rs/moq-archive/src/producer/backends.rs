//! The same recording on every backend, including the S3 HTTP adapter rather than a listing fake.

use moq_net::frame::Frame;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};

use axum::extract::Query;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::TryStreamExt;
use moq_net::{Timescale, Timestamp, broadcast, track};
use object_store::aws::{AmazonS3, AmazonS3Builder, S3ConditionalPut};
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path;
use percent_encoding::percent_decode_str;
use reqwest as _; // Enable rustls for object_store's S3 client without a second provider.

use super::*;

const VIDEO: &str = "video/1080p";
const CHAT: &str = "chat.json";

/// A source with `groups` one-second video groups, and the chat's groups as `(sequence, frames)`.
/// Both are published before the recorder reads them, so neither sets a publisher max age.
fn source(groups: u64, chat: &[(u64, &[&str])]) -> (broadcast::Producer, [track::Producer; 2]) {
	let source = broadcast::Info::new().produce();
	let video = source
		.create_track(
			VIDEO,
			track::Info::default()
				.with_timescale(Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	for sequence in 0..groups {
		let pts = |frame: u64| Timestamp::from_millis(sequence * 1_000 + frame * 500).unwrap();
		let mut group = video
			.append_group(Frame::new(pts(0), format!("v{sequence}.0")))
			.unwrap();
		group.write_frame(Frame::new(pts(1), format!("v{sequence}.1"))).unwrap();
		group.finish().unwrap();
	}
	let text = source
		.create_track(CHAT, track::Info::default().with_max_age(None))
		.unwrap();
	for (sequence, frames) in chat {
		let at = moq_net::Timestamp::unscaled(*sequence);
		let (first, rest) = frames.split_first().expect("a group holds a frame");
		let mut group = text.append_group(Frame::new(at, first.to_string())).unwrap();
		for frame in rest {
			group.write_frame(Frame::new(at, frame.to_string())).unwrap();
		}
		group.finish().unwrap();
	}
	(source, [video, text])
}

fn path<S: ObjectStore>(store: &Store<S>, track: &str, name: &str) -> Path {
	Path::parse(format!(
		"{}/{}/{name}",
		store.prefix(),
		crate::path::encode_track(track).unwrap()
	))
	.unwrap()
}

/// Finish only once the recorder owns each track, so TRACKS cannot miss it.
#[expect(clippy::disallowed_methods, reason = "the real backends progress on tokio time")]
async fn finish(tracks: &mut [track::Producer]) {
	tokio::time::timeout(Duration::from_secs(10), async {
		for track in tracks {
			while track.subscription_changed().await.unwrap().is_none() {}
			drop(track.clone().finish().unwrap());
		}
	})
	.await
	.expect("the producer subscribes to every track");
}

/// Wait until every one of `paths` is stored, without moving the archive clock. It lists, since
/// a store may refuse a missing key's HEAD rather than report it Not Found.
#[expect(clippy::disallowed_methods, reason = "the real backends progress on tokio time")]
async fn stored<S: ObjectStore>(store: &Store<S>, paths: &[Path]) {
	tokio::time::timeout(Duration::from_secs(10), async {
		loop {
			let listed: Vec<Path> = store
				.inner()
				.list(Some(store.prefix()))
				.map_ok(|meta| meta.location)
				.try_collect()
				.await
				.unwrap();
			if paths.iter().all(|path| listed.contains(path)) {
				break;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the producer stores the objects");
}

/// Finish the first input tracks to flush all their groups, but keep the broadcast open and
/// cancel before end markers. The second run resumes both, continuing the untimed group.
#[expect(clippy::disallowed_methods, reason = "the real backends progress on tokio time")]
async fn record<S: ObjectStore + Clone>(store: &Store<S>, config: Config) {
	let (first, mut tracks) = source(4, &[(0, &["c0"])]);
	let run = tokio::spawn(Producer::new(store.clone(), first.consume(), config.clone()).run());
	finish(&mut tracks).await;
	stored(
		store,
		&[
			path(store, VIDEO, "0000000000000000000-0000000000000000000"),
			path(store, CHAT, "0000000000000000000-0000000000000000000"),
		],
	)
	.await;
	let first_objects = objects(store).await;
	assert_eq!(
		decode(
			&first_objects,
			"video%2F1080p/0000000000000000000-0000000000000000000",
			true,
		),
		[
			(0, vec!["v0.0".into(), "v0.1".into()]),
			(1000, vec!["v1.0".into(), "v1.1".into()]),
			(2000, vec!["v2.0".into(), "v2.1".into()]),
			(3000, vec!["v3.0".into(), "v3.1".into()]),
		],
		"the first run stores all four groups before it is cancelled",
	);
	assert!(!first_objects.contains_key(".end"));
	assert!(!first_objects.contains_key("video%2F1080p/end"));
	assert!(!first_objects.contains_key("chat%2Ejson/end"));

	run.abort();
	assert!(run.await.unwrap_err().is_cancelled());

	let (second, mut tracks) = source(6, &[(0, &["c0", "c1"]), (1, &["c2"])]);
	let run = tokio::spawn(Producer::new(store.clone(), second.consume(), config.clone()).run());
	finish(&mut tracks).await;
	second.close();
	let summary = tokio::time::timeout(Duration::from_secs(10), run)
		.await
		.expect("the producer ends with its broadcast")
		.unwrap()
		.unwrap();
	let ends = [(CHAT, Some(Position::group(2))), (VIDEO, Some(Position::group(5001)))];
	assert_eq!(summary.tracks().collect::<Vec<_>>(), ends);

	// Complete now, so a retry reads the same ends back from the store.
	let retried = Producer::new(store.clone(), second.consume(), config).run();
	let retried = tokio::time::timeout(Duration::from_secs(10), retried)
		.await
		.expect("a complete prefix records nothing")
		.unwrap();
	assert_eq!(retried.tracks().collect::<Vec<_>>(), ends);
}

/// Every object under the store's prefix, by path relative to it.
async fn objects<S: ObjectStore>(store: &Store<S>) -> BTreeMap<String, Bytes> {
	let metas: Vec<_> = store.inner().list(Some(store.prefix())).try_collect().await.unwrap();
	let mut objects = BTreeMap::new();
	for meta in metas {
		let bytes = store.inner().get(&meta.location).await.unwrap().bytes().await.unwrap();
		let key = meta.location.as_ref().strip_prefix("rec/").unwrap().to_string();
		objects.insert(key, bytes);
	}
	objects
}

fn decode(objects: &BTreeMap<String, Bytes>, key: &str, timed: bool) -> Vec<(u64, Vec<String>)> {
	let object = crate::layout::Object::decode(objects[key].clone(), timed).unwrap();
	object
		.entries
		.iter()
		.map(|entry| {
			let frames = entry.frames.iter();
			let frames = frames.map(|frame| String::from_utf8(frame.payload.to_vec()).unwrap());
			(entry.sequence, frames.collect())
		})
		.collect()
}

#[tokio::test]
async fn recordings_are_byte_identical_on_every_backend() {
	// Only archive time is held still: socket I/O and the S3 client's timers stay real.
	// Idle and mid-group flushing are covered on a paused clock in producer::tests.
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let memory = Store::new(InMemory::new(), "rec");
	record(&memory, Config::default()).await;
	let expected = objects(&memory).await;
	assert_eq!(
		expected.keys().map(String::as_str).collect::<Vec<_>>(),
		[
			".end",
			"chat%2Ejson/.info",
			"chat%2Ejson/0000000000000000000-0000000000000000000",
			"chat%2Ejson/0000000000000000000-0000000000000000001",
			"chat%2Ejson/end",
			"video%2F1080p/.info",
			"video%2F1080p/0000000000000000000-0000000000000000000",
			"video%2F1080p/0000000000000004000-0000000000000000000",
			"video%2F1080p/end",
		]
	);
	assert_eq!(
		decode(&expected, "chat%2Ejson/0000000000000000000-0000000000000000000", false),
		[(0, vec!["c0".into()])],
	);
	assert_eq!(
		decode(&expected, "chat%2Ejson/0000000000000000000-0000000000000000001", false),
		[(0, vec!["c1".into()]), (1, vec!["c2".into()])],
		"the resumed group continues in its own object"
	);
	assert_eq!(
		decode(&expected, "video%2F1080p/0000000000000004000-0000000000000000000", true),
		[
			(4000, vec!["v4.0".into(), "v4.1".into()]),
			(5000, vec!["v5.0".into(), "v5.1".into()])
		],
		"the resumed timed track continues after its last stored group"
	);

	let dir = tempfile::tempdir().unwrap();
	let local = Store::new(LocalFileSystem::new_with_prefix(dir.path()).unwrap(), "rec");
	record(&local, Config::default()).await;
	assert_eq!(objects(&local).await, expected, "local disk");

	let server = Server::new(false).await;
	record(&server.store, Config::default()).await;
	assert_eq!(objects(&server.store).await, expected, "S3");
	{
		let requests = server.requests.lock().unwrap();
		assert!(
			requests
				.iter()
				.any(|request| request.method == Method::PUT && request.conditional),
			"timed objects are created conditionally"
		);
		assert!(
			requests
				.iter()
				.any(|request| request.uri.path().contains("chat%252Ejson")),
			"a percent-encoded key survives URL encoding"
		);
	}

	let limited = Server::new(true).await;
	record(&limited.store, Config::default().with_exclusive(true)).await;
	assert_eq!(
		objects(&limited.store).await,
		expected,
		"S3 without conditional create, refusing missing keys"
	);
	let requests = limited.requests.lock().unwrap();
	assert!(!requests.iter().any(|request| request.conditional));
}

/// A refreshing recording overwrites `.info` with plain PUTs on the S3 adapter, in create-only
/// and exclusive mode alike, and stores exactly what one that never refreshes stores.
#[tokio::test]
async fn info_refresh_overwrites_on_s3() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let memory = Store::new(InMemory::new(), "rec");
	record(&memory, Config::default()).await;
	let expected = objects(&memory).await;

	// Held clock: `.info` is created, then rewritten by the resumed run, whose ages are unknown.
	let refresh = Config::default().with_info_refresh(Duration::from_nanos(1));
	for (limited, config) in [(false, refresh.clone()), (true, refresh.with_exclusive(true))] {
		let server = Server::new(limited).await;
		record(&server.store, config).await;
		assert_eq!(objects(&server.store).await, expected, "limited: {limited}");
		let requests = server.requests.lock().unwrap();
		for track in ["video%252F1080p", "chat%252Ejson"] {
			let puts: Vec<bool> = requests
				.iter()
				.filter(|request| {
					request.method == Method::PUT && request.uri.path().ends_with(&format!("{track}/.info"))
				})
				.map(|request| request.conditional)
				.collect();
			// The first write is create-only unless exclusive; every rewrite is a plain overwrite.
			assert_eq!(puts.first(), Some(&!limited), "limited: {limited}, {track}");
			assert!(puts.len() >= 2, "limited: {limited}, {track} is rewritten");
			assert!(
				puts[1..].iter().all(|conditional| !conditional),
				"limited: {limited}, {track}"
			);
		}
	}
}

struct Request {
	method: Method,
	uri: Uri,
	conditional: bool,
}

/// The S3 behavior the adapter needs, over the bucket's objects by decoded key. Anything else is
/// a 400, which the client reports at once rather than retrying.
struct Bucket {
	objects: Mutex<BTreeMap<String, Bytes>>,
	limited: bool,
}

impl Bucket {
	fn serve(&self, method: &Method, uri: &Uri, headers: &HeaderMap, body: Bytes) -> Response {
		let unsupported = [header::IF_MATCH, header::IF_MODIFIED_SINCE];
		if unsupported.iter().any(|name| headers.contains_key(name)) {
			return StatusCode::BAD_REQUEST.into_response();
		}
		let Some(path) = uri.path().strip_prefix("/archive") else {
			return StatusCode::NOT_FOUND.into_response();
		};
		let key = percent_decode_str(path.trim_start_matches('/')).decode_utf8().unwrap();
		match (method, key.as_ref(), uri.query()) {
			(&Method::GET, "", Some(_)) => self.list(uri),
			(_, "", _) | (_, _, Some(_)) => StatusCode::BAD_REQUEST.into_response(),
			(&Method::PUT, key, None) => self.put(key, headers, body),
			(&Method::GET | &Method::HEAD, key, None) => self.get(key, headers),
			_ => StatusCode::BAD_REQUEST.into_response(),
		}
	}

	fn put(&self, key: &str, headers: &HeaderMap, body: Bytes) -> Response {
		let create = headers.contains_key(header::IF_NONE_MATCH);
		if create && self.limited {
			return StatusCode::NOT_IMPLEMENTED.into_response();
		}
		let mut objects = self.objects.lock().unwrap();
		if create && objects.contains_key(key) {
			return StatusCode::PRECONDITION_FAILED.into_response();
		}
		let etag = etag(&body);
		objects.insert(key.to_string(), body);
		[(header::ETAG, etag)].into_response()
	}

	fn get(&self, key: &str, headers: &HeaderMap) -> Response {
		match self.objects.lock().unwrap().get(key) {
			// axum sets Content-Length, and drops the body for a HEAD.
			Some(body) => match headers.get(header::RANGE) {
				Some(range) => {
					let range = range.to_str().unwrap().strip_prefix("bytes=").unwrap();
					let (first, last) = range.split_once('-').unwrap();
					let first: usize = first.parse().unwrap();
					let end = body.len().min(last.parse::<usize>().unwrap() + 1);
					let range = format!("bytes {first}-{}/{}", end - 1, body.len());
					let headers = [(header::ETAG, etag(body)), (header::CONTENT_RANGE, range)];
					(StatusCode::PARTIAL_CONTENT, headers, body.slice(first..end)).into_response()
				}
				None => ([(header::ETAG, etag(body))], body.clone()).into_response(),
			},
			None if self.limited => StatusCode::FORBIDDEN.into_response(),
			None => StatusCode::NOT_FOUND.into_response(),
		}
	}

	fn list(&self, uri: &Uri) -> Response {
		let Query(mut query) = Query::<HashMap<String, String>>::try_from_uri(uri).unwrap();
		let version = query.remove("list-type");
		let prefix = query.remove("prefix").unwrap_or_default();
		let delimiter = query.remove("delimiter");
		let after = query.remove("start-after").unwrap_or_default();
		if version.as_deref() != Some("2") || !query.is_empty() {
			return StatusCode::BAD_REQUEST.into_response();
		}
		let mut xml = String::from("<ListBucketResult>");
		let mut directories = BTreeSet::new();
		let objects = self.objects.lock().unwrap();
		for (key, body) in objects.iter() {
			let Some(name) = key.strip_prefix(&prefix).filter(|_| *key > after) else {
				continue;
			};
			if let Some((directory, _)) = delimiter.as_ref().and_then(|delimiter| name.split_once(delimiter)) {
				directories.insert(directory);
				continue;
			}
			let (size, etag) = (body.len(), etag(body));
			write!(
				xml,
				"<Contents><Key>{key}</Key><Size>{size}</Size><ETag>{etag}</ETag>\
				<LastModified>2026-01-01T00:00:00.000Z</LastModified></Contents>"
			)
			.unwrap();
		}
		for directory in directories {
			let delimiter = delimiter.as_deref().unwrap_or_default();
			write!(
				xml,
				"<CommonPrefixes><Prefix>{prefix}{directory}{delimiter}</Prefix></CommonPrefixes>"
			)
			.unwrap();
		}
		xml.push_str("</ListBucketResult>");
		([(header::CONTENT_TYPE, "application/xml")], xml).into_response()
	}
}

fn etag(body: &Bytes) -> String {
	let mut hasher = DefaultHasher::new();
	body.hash(&mut hasher);
	format!("\"{:016x}\"", hasher.finish())
}

/// An in-memory S3 endpoint, recording each request it serves. A `limited` one answers a
/// create-only PUT with 501 Not Implemented and a missing key's GET or HEAD with 403 Forbidden, as Backblaze B2 does under a key scoped to a prefix.
struct Server {
	store: Store<AmazonS3>,
	requests: Arc<Mutex<Vec<Request>>>,
	task: tokio::task::JoinHandle<()>,
}

impl Server {
	async fn new(limited: bool) -> Self {
		// The S3 client is reqwest on rustls, which has no provider of its own.
		moq_crypto::provider::install_default();
		let bucket = Arc::new(Bucket {
			objects: Mutex::default(),
			limited,
		});
		let requests = Arc::new(Mutex::new(Vec::new()));
		let seen = requests.clone();
		let app = axum::Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
			let conditional = headers.get(header::IF_NONE_MATCH).is_some_and(|value| value == "*");
			let response = bucket.serve(&method, &uri, &headers, body);
			seen.lock().unwrap().push(Request {
				method,
				uri,
				conditional,
			});
			std::future::ready(response)
		});
		let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
			.await
			.unwrap();
		let endpoint = format!("http://{}", listener.local_addr().unwrap());
		let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let store = AmazonS3Builder::new()
			.with_bucket_name("archive")
			.with_region("us-east-1")
			.with_endpoint(endpoint)
			.with_allow_http(true)
			.with_skip_signature(true)
			.with_conditional_put(S3ConditionalPut::ETagMatch)
			.build()
			.unwrap();
		Self {
			store: Store::new(store, "rec"),
			requests,
			task,
		}
	}
}

impl Drop for Server {
	fn drop(&mut self) {
		self.task.abort();
	}
}
