//! The same recording on every backend, including the S3 HTTP adapter rather than a listing fake.

use moq_net::frame::Frame;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, StatusCode, Uri};
use axum::response::IntoResponse;
use bytes::Bytes;
use futures::TryStreamExt;
use moq_net::{Timescale, Timestamp, broadcast, track};
use object_store::aws::{AmazonS3, AmazonS3Builder, S3ConditionalPut};
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path;
use s3s::service::S3ServiceBuilder;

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
async fn finish(tracks: &mut [track::Producer]) {
	for track in tracks {
		while track.subscription_changed().await.unwrap().is_none() {}
		drop(track.clone().finish().unwrap());
	}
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
			path(store, VIDEO, "0000000000000002000-0000000000000000000"),
			path(store, CHAT, "0000000000000000000-0000000000000000000"),
		],
	)
	.await;
	let first_objects = objects(store).await;
	assert_eq!(
		decode(
			&first_objects,
			"video%2F1080p/0000000000000002000-0000000000000000000",
			true,
		),
		[
			(2000, vec!["v2.0".into(), "v2.1".into()]),
			(3000, vec!["v3.0".into(), "v3.1".into()]),
		],
		"the first run stores both groups before it is cancelled",
	);
	assert!(!first_objects.contains_key(".end"));
	assert!(!first_objects.contains_key("video%2F1080p/end"));
	assert!(!first_objects.contains_key("chat%2Ejson/end"));

	run.abort();
	assert!(run.await.unwrap_err().is_cancelled());

	let (second, mut tracks) = source(6, &[(0, &["c0", "c1"]), (1, &["c2"])]);
	let run = tokio::spawn(Producer::new(store.clone(), second.consume(), config).run());
	finish(&mut tracks).await;
	second.close();
	tokio::time::timeout(Duration::from_secs(10), run)
		.await
		.expect("the producer ends with its broadcast")
		.unwrap()
		.unwrap();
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
			"video%2F1080p/0000000000000002000-0000000000000000000",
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

/// An S3 endpoint over a temporary directory, recording each request it serves. A `limited` one
/// answers a create-only PUT with 501 Not Implemented and a missing key's GET or HEAD with 403
/// Forbidden, as Backblaze B2 does under a key scoped to a prefix.
struct Server {
	store: Store<AmazonS3>,
	requests: Arc<Mutex<Vec<Request>>>,
	task: tokio::task::JoinHandle<()>,
	_dir: tempfile::TempDir,
}

impl Server {
	async fn new(limited: bool) -> Self {
		// The S3 client is reqwest on rustls, which has no provider of its own.
		moq_crypto::provider::install_default();
		let dir = tempfile::tempdir().unwrap();
		std::fs::create_dir(dir.path().join("archive")).unwrap();
		let service = S3ServiceBuilder::new(s3s_fs::FileSystem::new(dir.path()).unwrap()).build();
		let requests = Arc::new(Mutex::new(Vec::new()));
		let seen = requests.clone();
		let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
			let service = service.clone();
			let seen = seen.clone();
			async move {
				let method = request.method().clone();
				let conditional = request.headers().get("if-none-match").is_some_and(|value| value == "*");
				seen.lock().unwrap().push(Request {
					method: method.clone(),
					uri: request.uri().clone(),
					conditional,
				});
				if limited && method == Method::PUT && conditional {
					return StatusCode::NOT_IMPLEMENTED.into_response();
				}
				let mut response = service
					.call(request.map(s3s::Body::http_body_unsync))
					.await
					.unwrap()
					.map(Body::new);
				let read = method == Method::GET || method == Method::HEAD;
				if limited && read && response.status() == StatusCode::NOT_FOUND {
					*response.status_mut() = StatusCode::FORBIDDEN;
				}
				response
			}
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
			_dir: dir,
		}
	}
}

impl Drop for Server {
	fn drop(&mut self) {
		self.task.abort();
	}
}
