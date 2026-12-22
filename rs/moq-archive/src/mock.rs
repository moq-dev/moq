//! A test object store: any inner store plus an operation log and injected failures.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::stream::BoxStream;
use futures::{StreamExt, TryStreamExt};
use object_store::ObjectStoreExt;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
	CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMode,
	PutMultipartOptions, PutOptions, PutPayload, PutResult,
};

/// One call made against a [`Mock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Op {
	Delimiter(String),
	Get(String),
	Put(String),
	Delete(String),
	/// A streaming listing, with its prefix and exclusive offset.
	List {
		prefix: String,
		offset: Option<String>,
	},
}

#[derive(Debug, Default)]
struct State {
	ops: Vec<Op>,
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
	/// The next listing of each prefix fails, delimited ones included.
	fail_next: Vec<String>,
	/// Streaming listings wait for a permit before their first entry.
	stall_lists: Option<Arc<tokio::sync::Semaphore>>,
	/// GETs running now, and the most at once.
	reading: usize,
	peak: usize,
	snapshot: Option<Arc<InMemory>>,
	lose_reply: Option<String>,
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

	pub fn fail_puts(&self, pattern: &str) -> &Self {
		self.state().fail_puts.push(pattern.to_string());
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
			copy.put(&meta.location, PutPayload::new()).await.unwrap();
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

	/// Hold every streaming listing until the returned semaphore gets a permit.
	pub fn stall_lists(&self) -> Arc<tokio::sync::Semaphore> {
		let gate = Arc::new(tokio::sync::Semaphore::new(0));
		self.state().stall_lists = Some(gate.clone());
		gate
	}

	/// Fail the next listing of exactly `prefix`, once.
	pub fn fail_next_list(&self, prefix: &str) {
		self.state().fail_next.push(prefix.into());
	}

	fn take_failure(&self, prefix: Option<&Path>) -> bool {
		let prefix = prefix.map(Path::as_ref).unwrap_or_default();
		let mut state = self.state();
		let found = state.fail_next.iter().position(|failing| failing == prefix);
		found.map(|index| state.fail_next.remove(index)).is_some()
	}

	/// How many GETs run now, and the most that ever did at once.
	pub fn reading(&self) -> (usize, usize) {
		let state = self.state();
		(state.reading, state.peak)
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
		if self.take_failure(prefix) {
			return futures::stream::once(async { Err(unsupported("list")) }).boxed();
		}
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
			return futures::stream::pending().boxed();
		}
		let listed = match state.unordered {
			true => futures::stream::once(async move {
				let mut metas: Vec<ObjectMeta> = listed.try_collect().await?;
				metas.sort_by(|a, b| b.location.cmp(&a.location));
				Ok::<_, object_store::Error>(futures::stream::iter(metas.into_iter().map(Ok)))
			})
			.try_flatten()
			.boxed(),
			false => listed,
		};
		let listed = match state.stall_lists.clone() {
			Some(gate) => futures::stream::once(async move {
				gate.acquire().await.expect("stall gate closed").forget();
				listed
			})
			.flatten()
			.boxed(),
			None => listed,
		};
		match state.fail_lists {
			true => listed
				.chain(futures::stream::once(async { Err(unsupported("list")) }))
				.boxed(),
			false => listed,
		}
	}
}

/// Counts a GET until it ends or is dropped.
struct Reading(Mock);

impl Reading {
	fn new(mock: Mock) -> Self {
		let mut state = mock.state();
		state.reading += 1;
		state.peak = state.peak.max(state.reading);
		drop(state);
		Self(mock)
	}
}

impl Drop for Reading {
	fn drop(&mut self) {
		self.0.state().reading -= 1;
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
		if self.state().fail_puts.iter().any(|p| location.as_ref().contains(p)) {
			return Err(unsupported("put"));
		}
		if self.state().no_create && matches!(opts.mode, PutMode::Create) {
			return Err(unsupported("conditional put"));
		}
		self.wait_held(location).await;
		let put = self.inner.put_opts(location, payload, opts).await?;
		self.state().uploaded.insert(
			location.clone(),
			(
				kio::clock::now(),
				kio::clock::Installed::current().map(|clock| clock.wall()),
			),
		);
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
		self.inner.put_multipart_opts(location, opts).await
	}

	async fn get_opts(&self, location: &Path, options: GetOptions) -> object_store::Result<GetResult> {
		self.log(Op::Get(location.to_string()));
		let _reading = Reading::new(self.clone());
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
			got => got,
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
				futures::future::ready(match failed {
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
		if self.take_failure(prefix) || self.state().fail_delimiter {
			return Err(unsupported("list_with_delimiter"));
		}
		self.listing_store().list_with_delimiter(prefix).await
	}

	async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> object_store::Result<()> {
		self.inner.copy_opts(from, to, options).await
	}
}
