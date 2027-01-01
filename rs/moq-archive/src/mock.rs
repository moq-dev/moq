//! A test object store: any inner store plus an operation log and injected failures.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream::BoxStream;
use futures_util::{StreamExt, TryStreamExt};
use object_store::ObjectStoreExt;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
	CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMode,
	PutMultipartOptions, PutOptions, PutPayload, PutResult, UploadPart,
};

/// One call made against a [`Mock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Op {
	Delimiter(String),
	Get(String),
	Put(String),
	Delete(String),
	/// A multipart upload given up, by its path.
	Abort(String),
	/// A streaming listing, with its prefix and exclusive offset.
	List {
		prefix: String,
		offset: Option<String>,
	},
}

/// Checks the bytes a recorder holds for the store, however it accounts for them itself.
#[derive(Clone)]
struct Audit(Arc<dyn Fn(u64) + Send + Sync>);

impl std::fmt::Debug for Audit {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Audit")
	}
}

/// Bytes counted in [`State::held`] until the call holding them ends.
struct Holding<'a> {
	mock: &'a Mock,
	path: String,
}

impl Drop for Holding<'_> {
	fn drop(&mut self) {
		self.mock.state().held.remove(&self.path);
	}
}

/// A multipart upload, logged as one PUT once it completes.
#[derive(Debug)]
struct Upload {
	mock: Mock,
	location: Path,
	inner: Box<dyn MultipartUpload>,
}

#[async_trait::async_trait]
impl MultipartUpload for Upload {
	fn put_part(&mut self, data: PutPayload) -> UploadPart {
		if self
			.mock
			.state()
			.fail_puts
			.iter()
			.any(|p| self.location.as_ref().contains(p))
		{
			return Box::pin(async { Err(unsupported("put part")) });
		}
		self.inner.put_part(data)
	}

	async fn complete(&mut self) -> object_store::Result<PutResult> {
		let completed = self.inner.complete().await;
		self.mock.state().held.remove(self.location.as_ref());
		let put = completed?;
		self.mock.log(Op::Put(self.location.to_string()));
		self.mock.uploaded(&self.location);
		Ok(put)
	}

	async fn abort(&mut self) -> object_store::Result<()> {
		self.mock.log(Op::Abort(self.location.to_string()));
		self.mock.state().held.remove(self.location.as_ref());
		self.inner.abort().await
	}
}

#[derive(Debug, Default)]
struct State {
	ops: Vec<Op>,
	/// The bytes each successful GET downloads, by path.
	downloads: Vec<(String, Range<u64>)>,
	/// PUTs whose path contains any of these fail.
	fail_puts: Vec<String>,
	/// GETs whose path contains any of these fail, as a store outage would.
	fail_gets: Vec<String>,
	/// GETs whose path contains the pattern wait for a permit before reading.
	stall_gets: Vec<(String, Arc<tokio::sync::Semaphore>)>,
	/// Deletes whose path contains any of these fail.
	fail_deletes: Vec<String>,
	/// Streaming listings end with an error after every entry.
	fail_lists: bool,
	fail_delimiter: bool,
	snapshot: Option<Arc<InMemory>>,
	lose_reply: Option<String>,
	/// The next PUT whose path contains this fails before it stores anything.
	lose_put: Option<String>,
	stall_offset: Option<Path>,
	/// Streaming listings yield entries in descending order, like a backend that promises none.
	unordered: bool,
	/// PUTs whose path contains any of these wait until [`Mock::release`].
	holds: Vec<String>,
	/// Create-only PUTs are not implemented, as on a store without conditional writes.
	no_create: bool,
	/// GETs of a missing key are refused rather than reported Not Found, as under a key scoped to
	/// a prefix.
	deny_missing: bool,
	/// Called at every PUT and GET with [`Self::held`]'s total.
	audit: Option<Audit>,
	/// The bytes a recorder holds for each key it is writing, or read back and has yet to write.
	held: HashMap<String, u64>,
	/// How long a PUT whose path contains the pattern takes.
	put_delay: Option<(String, Duration)>,
	/// Store each object's size in its place.
	discard: bool,
	/// When each key was last PUT through this mock, which [`Mock::expire`] ages.
	uploaded: HashMap<Path, (kio::clock::Instant, Option<kio::clock::Wall>)>,
}

#[derive(Debug, Clone)]
pub(crate) struct Mock {
	inner: Arc<dyn ObjectStore>,
	state: Arc<Mutex<State>>,
	/// Wakes PUTs blocked in [`Self::hold_puts`].
	hold: Arc<tokio::sync::Notify>,
}

impl Mock {
	pub fn new(inner: impl ObjectStore) -> Self {
		Self {
			inner: Arc::new(inner),
			state: Default::default(),
			hold: Arc::new(tokio::sync::Notify::new()),
		}
	}

	pub fn memory() -> Self {
		Self::new(InMemory::new())
	}

	/// Share this store's objects, without its log or failures.
	pub fn fork(&self) -> Self {
		Self {
			inner: self.inner.clone(),
			state: Default::default(),
			hold: Arc::new(tokio::sync::Notify::new()),
		}
	}

	/// Call `audit` at every PUT and GET with the bytes held for all of them: each PUT's payload
	/// until it settles, and each object read back until it is PUT again.
	pub fn audit(&self, audit: impl Fn(u64) + Send + Sync + 'static) -> &Self {
		self.state().audit = Some(Audit(Arc::new(audit)));
		self
	}

	/// Make every PUT whose path contains `pattern` take `delay`.
	pub fn delay_puts(&self, pattern: &str, delay: Duration) -> &Self {
		self.state().put_delay = Some((pattern.to_string(), delay));
		self
	}

	/// Store only each object's size, so a test can record more than it holds.
	pub fn discard(&self) -> &Self {
		self.state().discard = true;
		self
	}

	/// Count `bytes` as held for `path`, and audit the total.
	fn hold(&self, path: &Path, bytes: u64) {
		let (audit, total) = {
			let mut state = self.state();
			state.held.insert(path.to_string(), bytes);
			(state.audit.clone(), state.held.values().sum())
		};
		if let Some(Audit(audit)) = audit {
			audit(total);
		}
	}

	/// Every call since the last take.
	pub fn take(&self) -> Vec<Op> {
		std::mem::take(&mut self.state().ops)
	}

	/// Paths of every GET since the last take.
	pub fn gets(&self) -> Vec<String> {
		self.take()
			.into_iter()
			.filter_map(|op| match op {
				Op::Get(path) => Some(path),
				_ => None,
			})
			.collect()
	}

	/// The path and bytes of every successful GET since the last call.
	pub fn downloads(&self) -> Vec<(String, Range<u64>)> {
		std::mem::take(&mut self.state().downloads)
	}

	pub fn fail_puts(&self, pattern: &str) -> &Self {
		self.state().fail_puts.push(pattern.to_string());
		self
	}

	/// End every [`fail_puts`](Self::fail_puts) outage.
	pub fn heal_puts(&self) -> &Self {
		self.state().fail_puts.clear();
		self
	}

	pub fn fail_gets(&self, pattern: &str) -> &Self {
		self.state().fail_gets.push(pattern.to_string());
		self
	}

	/// End every [`fail_gets`](Self::fail_gets) outage.
	pub fn heal_gets(&self) -> &Self {
		self.state().fail_gets.clear();
		self
	}

	/// Hold every GET whose path contains `pattern` until the returned semaphore gets a permit.
	pub fn stall_gets(&self, pattern: &str) -> Arc<tokio::sync::Semaphore> {
		let gate = Arc::new(tokio::sync::Semaphore::new(0));
		self.state().stall_gets.push((pattern.to_string(), gate.clone()));
		gate
	}

	pub fn fail_deletes(&self, pattern: &str) -> &Self {
		self.state().fail_deletes.push(pattern.to_string());
		self
	}

	/// Freeze only LIST visibility. GETs continue to see the current bucket.
	pub async fn snapshot(&self) {
		let copy = Arc::new(InMemory::new());
		let mut listing = self.inner.list(None);
		while let Some(meta) = listing.try_next().await.unwrap() {
			let object = self.inner.get(&meta.location).await.unwrap().bytes().await.unwrap();
			copy.put(&meta.location, object.into()).await.unwrap();
		}
		self.state().snapshot = Some(copy);
	}

	pub fn catch_up(&self) {
		self.state().snapshot = None;
	}

	fn listing_store(&self) -> Arc<dyn ObjectStore> {
		match self.state().snapshot.clone() {
			Some(snapshot) => snapshot,
			None => self.inner.clone(),
		}
	}

	pub fn lose_reply(&self, pattern: &str) {
		self.state().lose_reply = Some(pattern.into());
	}

	pub fn lose_put(&self, pattern: &str) {
		self.state().lose_put = Some(pattern.into());
	}

	pub fn stall_offset(&self, offset: Path) {
		self.state().stall_offset = Some(offset);
	}

	pub fn fail_delimiter(&self) {
		self.state().fail_delimiter = true;
	}

	pub fn fail_lists(&self) -> &Self {
		self.state().fail_lists = true;
		self
	}

	pub fn unordered(&self) -> &Self {
		self.state().unordered = true;
		self
	}

	pub fn no_create(&self) -> &Self {
		self.state().no_create = true;
		self
	}

	pub fn deny_missing(&self) -> &Self {
		self.state().deny_missing = true;
		self
	}

	/// Hold PUTs whose path contains `pattern` until [`release`](Self::release).
	pub fn hold_puts(&self, pattern: &str) -> &Self {
		self.state().holds.push(pattern.to_string());
		self
	}

	/// Unblock every PUT [`hold_puts`](Self::hold_puts) is waiting on.
	pub fn release(&self) {
		self.state().holds.clear();
		self.hold.notify_waiters();
	}

	/// Wait out a [`hold_puts`](Self::hold_puts) gate.
	///
	/// The waiter is armed before the check, so a `release` in between is not missed.
	async fn wait_held(&self, location: &Path) {
		loop {
			let notified = self.hold.notified();
			let held = self
				.state()
				.holds
				.iter()
				.any(|pattern| location.as_ref().contains(pattern));
			if !held {
				return;
			}
			notified.await;
		}
	}

	/// Delete every key last PUT through this mock `age` or longer ago, as a lifecycle rule that
	/// expires each object by its own upload age does.
	pub async fn expire(&self, age: Duration) {
		let now = kio::clock::now();
		let expired: Vec<Path> = {
			let mut state = self.state();
			let expired: Vec<Path> = state
				.uploaded
				.iter()
				.filter(|(_, (at, _))| now.saturating_duration_since(*at) >= age)
				.map(|(path, _)| path.clone())
				.collect();
			for path in &expired {
				state.uploaded.remove(path);
			}
			expired
		};
		for path in expired {
			match self.inner.delete(&path).await {
				Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
				Err(err) => panic!("{err}"),
			}
		}
	}

	fn state(&self) -> std::sync::MutexGuard<'_, State> {
		self.state.lock().unwrap()
	}

	/// Date the object at `location` by now, when it was stored.
	fn uploaded(&self, location: &Path) {
		let wall = kio::clock::Installed::current().map(|clock| clock.wall());
		self.state()
			.uploaded
			.insert(location.clone(), (kio::clock::now(), wall));
	}

	fn log(&self, op: Op) {
		self.state().ops.push(op);
	}

	fn listed(
		&self,
		prefix: Option<&Path>,
		offset: Option<&Path>,
	) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
		self.log(Op::List {
			prefix: prefix.map(ToString::to_string).unwrap_or_default(),
			offset: offset.map(ToString::to_string),
		});
		let store = self.listing_store();
		let listed = match offset {
			Some(offset) => store.list_with_offset(prefix, offset),
			None => store.list(prefix),
		};
		// InMemory uses the host wall clock. Date the listing by
		// the mock PUT times so that hours of storage history take no real time.
		let mock = self.clone();
		let listed = listed
			.map_ok(move |mut meta| {
				if let Some(&(_, Some(wall))) = mock.state().uploaded.get(&meta.location) {
					#[expect(clippy::disallowed_types, reason = "convert kio wall time to object_store metadata")]
					let modified = std::time::SystemTime::from(wall);
					meta.last_modified = modified.into();
				}
				meta
			})
			.boxed();
		let state = self.state();
		if let Some(blocked) = &state.stall_offset
			&& Some(blocked) == offset
		{
			return futures_util::stream::pending().boxed();
		}
		let listed = match state.unordered {
			true => futures_util::stream::once(async move {
				let mut metas: Vec<ObjectMeta> = listed.try_collect().await?;
				metas.sort_by(|a, b| b.location.cmp(&a.location));
				Ok::<_, object_store::Error>(futures_util::stream::iter(metas.into_iter().map(Ok)))
			})
			.try_flatten()
			.boxed(),
			false => listed,
		};
		match state.fail_lists {
			true => listed
				.chain(futures_util::stream::once(async { Err(unsupported("list")) }))
				.boxed(),
			false => listed,
		}
	}
}

fn unsupported(operation: &str) -> object_store::Error {
	object_store::Error::NotImplemented {
		operation: operation.into(),
		implementer: "Mock".into(),
	}
}

impl std::fmt::Display for Mock {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Mock({})", self.inner)
	}
}

#[async_trait::async_trait]
impl ObjectStore for Mock {
	async fn put_opts(
		&self,
		location: &Path,
		payload: PutPayload,
		opts: PutOptions,
	) -> object_store::Result<PutResult> {
		self.log(Op::Put(location.to_string()));
		self.hold(location, payload.content_length() as u64);
		let _held = Holding {
			mock: self,
			path: location.to_string(),
		};
		let (delay, discard) = {
			let state = self.state();
			let delay = state.put_delay.clone();
			(
				delay.filter(|(pattern, _)| location.as_ref().contains(pattern)),
				state.discard,
			)
		};
		if let Some((_, delay)) = delay {
			kio::clock::sleep(delay).await;
		}
		if self.state().fail_puts.iter().any(|p| location.as_ref().contains(p)) {
			return Err(unsupported("put"));
		}
		if self
			.state()
			.lose_put
			.take_if(|pattern| location.as_ref().contains(pattern.as_str()))
			.is_some()
		{
			return Err(unsupported("lost PUT request"));
		}
		if self.state().no_create && matches!(opts.mode, PutMode::Create) {
			return Err(unsupported("conditional put"));
		}
		self.wait_held(location).await;
		let payload = match discard {
			true => PutPayload::from(format!("{}", payload.content_length())),
			false => payload,
		};
		let put = self.inner.put_opts(location, payload, opts).await?;
		self.uploaded(location);
		if self
			.state()
			.lose_reply
			.take_if(|pattern| location.as_ref().contains(pattern.as_str()))
			.is_some()
		{
			return Err(unsupported("lost PUT response"));
		}
		Ok(put)
	}

	async fn put_multipart_opts(
		&self,
		location: &Path,
		opts: PutMultipartOptions,
	) -> object_store::Result<Box<dyn MultipartUpload>> {
		Ok(Box::new(Upload {
			mock: self.clone(),
			location: location.clone(),
			inner: self.inner.put_multipart_opts(location, opts).await?,
		}))
	}

	async fn get_opts(&self, location: &Path, options: GetOptions) -> object_store::Result<GetResult> {
		self.log(Op::Get(location.to_string()));
		let stall = self
			.state()
			.stall_gets
			.iter()
			.find(|(pattern, _)| location.as_ref().contains(pattern))
			.map(|(_, gate)| gate.clone());
		if let Some(gate) = stall {
			gate.acquire().await.expect("stall gate closed").forget();
		}
		if self.state().fail_gets.iter().any(|p| location.as_ref().contains(p)) {
			return Err(object_store::Error::Generic {
				store: "mock",
				source: "outage".into(),
			});
		}
		match self.inner.get_opts(location, options).await {
			Err(object_store::Error::NotFound { path, source }) if self.state().deny_missing => {
				Err(object_store::Error::PermissionDenied { path, source })
			}
			got => {
				if let Ok(got) = &got {
					// Until the PUT that follows settles.
					self.hold(location, got.range.end - got.range.start);
					let download = (location.to_string(), got.range.clone());
					self.state().downloads.push(download);
				}
				got
			}
		}
	}

	fn delete_stream(
		&self,
		locations: BoxStream<'static, object_store::Result<Path>>,
	) -> BoxStream<'static, object_store::Result<Path>> {
		let state = self.state.clone();
		let locations = locations
			.and_then(move |path| {
				let mut state = state.lock().unwrap();
				state.ops.push(Op::Delete(path.to_string()));
				let failed = state.fail_deletes.iter().any(|p| path.as_ref().contains(p));
				futures_util::future::ready(match failed {
					true => Err(unsupported("delete")),
					false => Ok(path),
				})
			})
			.boxed();
		self.inner.delete_stream(locations)
	}

	fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
		self.listed(prefix, None)
	}

	fn list_with_offset(
		&self,
		prefix: Option<&Path>,
		offset: &Path,
	) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
		self.listed(prefix, Some(offset))
	}

	async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
		self.log(Op::Delimiter(prefix.map(ToString::to_string).unwrap_or_default()));
		if self.state().fail_delimiter {
			return Err(unsupported("list_with_delimiter"));
		}
		self.listing_store().list_with_delimiter(prefix).await
	}

	async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> object_store::Result<()> {
		self.inner.copy_opts(from, to, options).await
	}
}
