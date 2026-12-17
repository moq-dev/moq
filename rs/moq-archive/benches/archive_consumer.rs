//! Archive replay per delivered group (within and past the cache), cold seek per track, and
//! one incremental refresh per track.
//! Run with `cargo bench -p moq-archive --bench archive_consumer`.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::{Arc, LazyLock, Mutex};

use bytes::BufMut;
use futures::future::{BoxFuture, join_all};
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt, stream};
use moq_archive::{Consumer, Info, Store, consumer::Config};
use moq_net::track::{Order, Subscription};
use moq_net::{Timescale, broadcast, track, varint};
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
	CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, ObjectStoreExt,
	PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
};
use swole::bench;

static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
	let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
	kio::clock::Manual::new().install(runtime.handle());
	runtime
});

#[derive(Clone, Copy)]
struct Case {
	objects: u64,
	width: u64,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}_objects/{}", self.objects, self.width)
	}
}

fn cases(widths: &[u64]) -> Vec<Case> {
	widths
		.iter()
		.flat_map(|&width| [64, 512, 4096].map(|objects| Case { objects, width }))
		.collect()
}

// One v2 object per ten-tick group. Both frames identify their track and position.
async fn append(store: &impl ObjectStore, track: u64, index: u64) {
	let start = index * 10;
	let mut data = Vec::new();
	for field in [2, 0, 1, start, 1] {
		varint::encode_quic(field, &mut data).unwrap();
	}
	data.put_u64(start + 10);
	for field in [2, start, 16, start + 5, 16] {
		varint::encode_quic(field, &mut data).unwrap();
	}
	for timestamp in [start, start + 5] {
		data.put_u64(track);
		data.put_u64(timestamp);
	}
	let path = Path::from(format!("bench/{track}/{start:019}-{:019}", 0));
	store.put(&path, data.into()).await.unwrap();
}

async fn populate(store: &impl ObjectStore, objects: u64, tracks: u64) {
	let info = Info::new(0, Some(Timescale::MILLI)).unwrap().encode().unwrap();
	for track in 0..tracks {
		store
			.put(&Path::from(format!("bench/{track}/.info")), info.clone().into())
			.await
			.unwrap();
		for index in 0..objects {
			append(store, track, index).await;
		}
	}
}

type Run = BoxFuture<'static, moq_archive::Result<()>>;

async fn open(store: impl ObjectStore, config: Config) -> (broadcast::Producer, Run) {
	let source = broadcast::Info::new().produce();
	let consumer = Consumer::open(Store::new(store, "bench"), source.clone(), config)
		.await
		.unwrap();
	(source, consumer.run().boxed())
}

async fn subscribe(source: &broadcast::Producer, track: u64, time: u64) -> track::Ordered {
	let range = track::Range::from(track::Start::Time(time)).with_order(Order::Ascending);
	let track = source.consume().track(&track.to_string()).unwrap();
	track
		.subscribe(Subscription::default().with_ranges([range]))
		.await
		.unwrap()
		.ordered()
}

async fn check(reader: &mut track::Ordered, track: u64, index: u64) {
	let mut group = reader.next_group().await.unwrap().unwrap();
	let start = index * 10;
	assert_eq!(group.start, start);
	for timestamp in [start, start + 5] {
		let frame = group.read_frame().await.unwrap().unwrap();
		assert_eq!(frame.timestamp.value(), timestamp);
		assert_eq!(&frame.payload[..8], &track.to_be_bytes());
		assert_eq!(&frame.payload[8..], &timestamp.to_be_bytes());
	}
	assert!(group.read_frame().await.unwrap().is_none());
	assert_eq!(group.end(), Some(start + 10));
}

// Keep the serving future alive past the timed call so dropping its index and store is untimed.
async fn serve<T>(run: &mut Run, read: impl Future<Output = T>) -> T {
	tokio::select! {
		biased;
		result = run => panic!("archive stopped: {result:?}"),
		result = read => result,
	}
}

fn finished(cache: u64, case: Case) -> (Case, broadcast::Producer, Run) {
	RUNTIME.block_on(async {
		let store = InMemory::new();
		populate(&store, case.objects, 1).await;
		let (source, run) = open(store, Config::default().with_finished(true).with_cache(cache)).await;
		(case, source, run)
	})
}

fn vod(case: Case) -> (Case, broadcast::Producer, Run) {
	finished(Config::default().cache, case)
}

// About a hundred 160-byte objects (at most 32 shards for 1024 estimated items, so each holds
// three or more), so longer replays insert and evict once per object.
fn tiny(case: Case) -> (Case, broadcast::Producer, Run) {
	finished(16 * 1024, case)
}

#[bench(args = cases(&[1, 8, 32]), setup = vod, items = |c: Case| c.objects * c.width)]
fn drain(vod: (Case, broadcast::Producer, Run)) -> Run {
	replay(vod)
}

#[bench(args = cases(&[1, 8]), setup = tiny, items = |c: Case| c.objects * c.width)]
fn evict(vod: (Case, broadcast::Producer, Run)) -> Run {
	replay(vod)
}

// Readers advance in lockstep and share each group's fill, so each object is fetched and cached once.
fn replay((case, source, mut run): (Case, broadcast::Producer, Run)) -> Run {
	RUNTIME.block_on(serve(&mut run, async {
		let mut readers = join_all((0..case.width).map(|_| subscribe(&source, 0, 0))).await;
		for index in 0..case.objects {
			for reader in &mut readers {
				check(reader, 0, index).await;
			}
		}
		for reader in &mut readers {
			assert!(reader.next_group().await.unwrap().is_none());
		}
	}));
	run
}

fn cold(case: Case) -> (Case, InMemory) {
	let store = InMemory::new();
	RUNTIME.block_on(populate(&store, case.objects, case.width));
	(case, store)
}

#[bench(args = cases(&[1, 4]), setup = cold, items = |c: Case| c.width)]
fn seek((case, store): (Case, InMemory)) -> (broadcast::Producer, Run) {
	RUNTIME.block_on(async {
		let (source, mut run) = open(store, Config::default().with_finished(true)).await;
		let middle = case.objects / 2;
		serve(&mut run, async {
			for track in 0..case.width {
				let mut reader = subscribe(&source, track, middle * 10 + 7).await;
				check(&mut reader, track, middle).await;
			}
		})
		.await;
		(source, run)
	})
}

struct Growing {
	case: Case,
	run: Run,
	readers: Vec<track::Ordered>,
}

fn growing(case: Case) -> Growing {
	RUNTIME.block_on(async {
		let store = Arc::new(Ranged {
			prefixes: (0..case.width).map(|i| Path::from(format!("bench/{i}"))).collect(),
			..Default::default()
		});
		populate(&store, case.objects, case.width).await;
		let (source, mut run) = open(store.clone(), Config::default()).await;
		let readers = serve(&mut run, async {
			let mut readers = Vec::new();
			for track in 0..case.width {
				let last = case.objects - 1;
				let mut reader = subscribe(&source, track, last * 10).await;
				check(&mut reader, track, last).await;
				readers.push(reader);
				append(&store, track, case.objects).await;
			}
			readers
		})
		.await;
		Growing { case, run, readers }
	})
}

#[bench(args = cases(&[1, 8]), setup = growing, items = |c: Case| c.width)]
fn refresh(mut live: Growing) -> Growing {
	RUNTIME.block_on(async {
		kio::clock::Installed::current()
			.unwrap()
			.advance(Config::default().refresh)
			.unwrap();
		serve(&mut live.run, async {
			for (track, reader) in live.readers.iter_mut().enumerate() {
				check(reader, track as u64, live.case.objects).await;
			}
		})
		.await;
	});
	live
}

// InMemory scans history for delimiter and offset listings. Index only the operations used
// by this append-only fixture so a full rescan in the consumer remains visible.
#[derive(Debug, Default)]
struct Ranged {
	inner: InMemory,
	prefixes: Vec<Path>,
	objects: Mutex<BTreeMap<Path, ObjectMeta>>,
}

impl fmt::Display for Ranged {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str("Ranged")
	}
}

#[async_trait::async_trait]
impl ObjectStore for Ranged {
	async fn put_opts(&self, path: &Path, data: PutPayload, opts: PutOptions) -> Result<PutResult> {
		let result = self.inner.put_opts(path, data, opts).await?;
		let meta = self.inner.head(path).await?;
		self.objects.lock().unwrap().insert(path.clone(), meta);
		Ok(result)
	}

	async fn get_opts(&self, path: &Path, opts: GetOptions) -> Result<GetResult> {
		self.inner.get_opts(path, opts).await
	}

	async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
		assert_eq!(prefix.unwrap().as_ref(), "bench");
		Ok(ListResult {
			common_prefixes: self.prefixes.clone(),
			objects: vec![],
			extensions: Default::default(),
		})
	}

	fn list_with_offset(&self, prefix: Option<&Path>, offset: &Path) -> BoxStream<'static, Result<ObjectMeta>> {
		let dir = prefix.unwrap();
		let objects = self
			.objects
			.lock()
			.unwrap()
			.range((Excluded(offset), Unbounded))
			.take_while(|(path, _)| path.prefix_match(dir).is_some())
			.map(|(_, meta)| Ok(meta.clone()))
			.collect::<Vec<_>>();
		stream::iter(objects).boxed()
	}

	fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
		self.inner.list(prefix)
	}

	async fn put_multipart_opts(&self, _: &Path, _: PutMultipartOptions) -> Result<Box<dyn MultipartUpload>> {
		unreachable!()
	}

	fn delete_stream(&self, _: BoxStream<'static, Result<Path>>) -> BoxStream<'static, Result<Path>> {
		unreachable!()
	}

	async fn copy_opts(&self, _: &Path, _: &Path, _: CopyOptions) -> Result<()> {
		unreachable!()
	}
}

fn main() {
	swole::main();
}
