use bytes::Bytes;
use futures_util::TryStreamExt;
use object_store::path::Path;
use object_store::{GetOptions, GetRange, MultipartUpload, ObjectStore, ObjectStoreExt, PutMode, PutPayload};

use crate::info::Info;
use crate::layout;
use crate::{Error, Result};

/// A backend refusal stops just this track. An inconsistent prefix (for instance a
/// create collision with different content) must still fail the recording.
#[derive(Debug)]
pub(crate) enum Stop {
	Track(object_store::Error),
	Recording(Error),
}

impl Stop {
	/// Log a refusal and return it, or fail on anything else.
	pub(crate) fn report(self, name: &str) -> Result<object_store::Error> {
		match self {
			Self::Track(err) => {
				tracing::error!(track = %name, %err, "archive store refused track");
				Ok(err)
			}
			Self::Recording(err) => Err(err),
		}
	}
}

impl From<object_store::Error> for Stop {
	fn from(err: object_store::Error) -> Self {
		Self::Track(err)
	}
}

impl From<Error> for Stop {
	fn from(err: Error) -> Self {
		Self::Recording(err)
	}
}

/// For a caller that no single track's refusal concerns.
impl From<Stop> for Error {
	fn from(stop: Stop) -> Self {
		match stop {
			Stop::Track(err) => err.into(),
			Stop::Recording(err) => err,
		}
	}
}

pub(crate) type WriteResult<T> = std::result::Result<T, Stop>;

/// What [`Store::rewrite`] copies, and a resume reads, at a time of an object over the ceiling. S3
/// takes no smaller part than 5 MiB, and at most 10,000 of them.
pub(crate) const PART: u64 = 8 * 1024 * 1024;

/// A broadcast's archive: an [`ObjectStore`] and the key prefix it is stored under.
#[derive(Clone, Debug)]
pub struct Store<T> {
	inner: T,
	prefix: Path,
}

impl<T: ObjectStore> Store<T> {
	/// Wrap `inner` with an application-defined recording prefix.
	pub fn new(inner: T, prefix: impl Into<Path>) -> Self {
		Self {
			inner,
			prefix: prefix.into(),
		}
	}

	/// The underlying object store.
	pub(crate) fn inner(&self) -> &T {
		&self.inner
	}

	/// The recording prefix.
	pub fn prefix(&self) -> &Path {
		&self.prefix
	}

	/// Write a track's `.info` with `mode`, returning the bytes stored and whether this wrote
	/// them. A create accepts an existing object with the same parsed properties, and refuses one
	/// in another format version with [`Error::Version`].
	pub(crate) async fn put_info(&self, track: &str, info: &Info, mode: PutMode) -> WriteResult<(Bytes, bool)> {
		let path = self.info_path(track)?;
		let bytes = info.encode()?;
		match self.write(&path, &bytes, mode).await? {
			true => Ok((bytes, true)),
			false => {
				let stored = self.get_bytes(&path).await?;
				let existing = Info::decode(&stored)?;
				if existing.priority != info.priority {
					return Err(Error::Priority {
						existing: existing.priority,
						intended: info.priority,
					}
					.into());
				}
				if existing.timescale != info.timescale {
					return Err(Error::TimescaleMismatch {
						existing: existing.timescale,
						intended: info.timescale,
					}
					.into());
				}
				Ok((stored, false))
			}
		}
	}

	/// Write `bytes`, or return false when a conditional create found an object already there: a
	/// collision the caller must verify, since the first attempt may have committed before losing
	/// its response.
	pub(crate) async fn write(&self, path: &Path, bytes: &Bytes, mode: PutMode) -> WriteResult<bool> {
		let put = || {
			self.inner
				.put_opts(path, PutPayload::from(bytes.clone()), mode.clone().into())
		};
		let mut written = put().await;
		// `object_store` resends an overwrite after a timeout or reset but never a create, which
		// could collide with its own first attempt. Our callers compare the bytes on a collision, so
		// send it once more rather than refuse a track for one lost connection.
		// scan:allow(error-branch, api): an object already gone or already written is success for an idempotent store
		if mode == PutMode::Create && !matches!(written, Ok(_) | Err(object_store::Error::AlreadyExists { .. })) {
			written = put().await;
		}
		// scan:allow(error-branch, api): an object already gone or already written is success for an idempotent store
		match written {
			Ok(_) => Ok(true),
			Err(object_store::Error::AlreadyExists { .. }) => Ok(false),
			Err(err) => Err(err.into()),
		}
	}

	/// Whether the object at `path` is exactly `bytes`, compared as it downloads, so this holds no
	/// second copy of it.
	pub(crate) async fn holds(&self, path: &Path, bytes: &Bytes) -> Result<bool> {
		let stored = self.inner.get(path).await?;
		let mut rest = &bytes[..];
		let mut chunks = stored.into_stream();
		while let Some(chunk) = chunks.try_next().await? {
			match rest.strip_prefix(&chunk[..]) {
				Some(left) => rest = left,
				None => return Ok(false),
			}
		}
		Ok(rest.is_empty())
	}

	/// Read back the object at `path`, which was stored with `size` bytes. Objects never change, so
	/// one of another size is not the one stored, and could take more memory than `size` allows.
	pub(crate) async fn read(&self, path: &Path, size: u64) -> WriteResult<Bytes> {
		let stored = self.inner.get(path).await?;
		if stored.meta.size != size {
			return Err(Error::Conflict(path.to_string()).into());
		}
		Ok(stored.bytes().await?)
	}

	/// The most [`rewrite`](Self::rewrite) holds of an object of `size` bytes.
	pub(crate) fn rewrite_cost(size: u64) -> usize {
		match size <= layout::OBJECT_CEILING as u64 {
			true => size as usize,
			false => PART as usize,
		}
	}

	/// Write the object at `path`, which was stored with `size` bytes, again as it is. One over the
	/// ceiling, which only an earlier release stored, is copied in parts, and is replaced only once
	/// all of them are written.
	///
	/// A copy that fails aborts its upload, but one dropped midway, or cut off by a crash, cannot:
	/// its parts stay in the bucket, unlisted and billed, until the store's own cleanup rule for
	/// incomplete uploads removes them (S3 and R2 call it `AbortIncompleteMultipartUpload`).
	/// Nothing is spawned to abort it on drop, since that would outlive the recording and still
	/// miss a crash.
	pub(crate) async fn rewrite(&self, path: &Path, size: u64) -> WriteResult<()> {
		if size <= layout::OBJECT_CEILING as u64 {
			let bytes = self.read(path, size).await?;
			self.inner.put(path, PutPayload::from(bytes)).await?;
			return Ok(());
		}
		let mut upload = self.inner.put_multipart(path).await?;
		let copied = self.copy(path, size, upload.as_mut()).await;
		if copied.is_err()
			&& let Err(err) = upload.abort().await
		{
			tracing::debug!(%path, %err, "archive upload not aborted");
		}
		copied
	}

	async fn copy(&self, path: &Path, size: u64, upload: &mut dyn MultipartUpload) -> WriteResult<()> {
		let mut from = 0;
		while from < size {
			let to = size.min(from + PART);
			let options = GetOptions {
				range: Some(GetRange::Bounded(from..to)),
				..Default::default()
			};
			let part = self.inner.get_opts(path, options).await?;
			if part.meta.size != size || part.range != (from..to) {
				return Err(Error::Conflict(path.to_string()).into());
			}
			upload.put_part(part.bytes().await?.into()).await?;
			from = to;
		}
		upload.complete().await?;
		Ok(())
	}

	/// Fetch and validate a track's `.info`.
	#[cfg(test)]
	pub(crate) async fn get_info(&self, track: &str) -> Result<Info> {
		Info::decode(&self.get_bytes(&self.info_path(track)?).await?)
	}

	fn info_path(&self, track: &str) -> Result<Path> {
		crate::path::push(&layout::track_dir(&self.prefix, track)?, layout::TRACK_INFO)
	}

	pub(crate) async fn get_bytes(&self, path: &Path) -> Result<Bytes> {
		Ok(self.inner.get(path).await?.bytes().await?)
	}
}

#[cfg(test)]
mod tests {
	use moq_net::Timescale;
	use object_store::memory::InMemory;

	use super::*;

	fn memory() -> Store<InMemory> {
		Store::new(InMemory::new(), "rec")
	}

	#[tokio::test]
	async fn info_create_get_and_idempotent_retry() {
		let store = memory();
		let info = Info::new(1, Some(Timescale::new(1_000).unwrap())).unwrap();
		store.put_info("catalog.json", &info, PutMode::Create).await.unwrap();
		assert_eq!(store.get_info("catalog.json").await.unwrap(), info);

		let path = Path::from("rec/catalog%2Ejson/.info");
		store
			.inner()
			.put(
				&path,
				br#"{ "timescale": 1000, "priority": 1, "version": 2 }"#.as_ref().into(),
			)
			.await
			.unwrap();
		store.put_info("catalog.json", &info, PutMode::Create).await.unwrap();
		let kept = ObjectStoreExt::get(store.inner(), &path)
			.await
			.unwrap()
			.bytes()
			.await
			.unwrap();
		assert_eq!(&kept[..], br#"{ "timescale": 1000, "priority": 1, "version": 2 }"#);
	}

	#[tokio::test]
	async fn malformed_or_unsupported_existing_info_is_refused_and_kept() {
		let store = memory();
		let info = Info::new(0, Some(Timescale::new(1_000).unwrap())).unwrap();
		for (track, existing, check) in [
			(
				"v1",
				&br#"{"version":1,"priority":0,"timescale":1000}"#[..],
				(|err| matches!(err, Error::Version(1))) as fn(&Error) -> bool,
			),
			("v4", br#"{"version":4,"priority":0,"timescale":1000}"#, |err| {
				matches!(err, Error::Version(4))
			}),
			("junk", b"not json", |err| matches!(err, Error::Json(_))),
			("zero", br#"{"version":2,"priority":0,"timescale":0}"#, |err| {
				matches!(err, Error::Timescale(0))
			}),
		] {
			let path = Path::from(format!("rec/{track}/.info"));
			store.inner().put(&path, existing.to_vec().into()).await.unwrap();
			let err = store.put_info(track, &info, PutMode::Create).await.unwrap_err();
			assert!(matches!(&err, Stop::Recording(e) if check(e)), "{track}: {err:?}");
			let kept = store.inner().get(&path).await.unwrap().bytes().await.unwrap();
			assert_eq!(&kept[..], existing, "{track} is not rewritten");
		}
	}

	#[tokio::test]
	async fn info_property_mismatch_is_a_hard_error() {
		let store = memory();
		store
			.put_info(
				"video",
				&Info::new(0, Some(Timescale::new(1_000).unwrap())).unwrap(),
				PutMode::Create,
			)
			.await
			.unwrap();
		assert!(matches!(
			store
				.put_info(
					"video",
					&Info::new(1, Some(Timescale::new(1_000).unwrap())).unwrap(),
					PutMode::Create
				)
				.await,
			Err(Stop::Recording(Error::Priority {
				existing: 0,
				intended: 1
			}))
		));
		assert!(matches!(
			store.put_info("video", &Info::new(0, Some(Timescale::new(2_000).unwrap())).unwrap(), PutMode::Create).await,
			Err(Stop::Recording(Error::TimescaleMismatch {
				existing: Some(existing),
				intended: Some(intended)
			})) if existing.as_u64() == 1000 && intended.as_u64() == 2000
		));
		assert_eq!(
			store.get_info("video").await.unwrap(),
			Info::new(0, Some(Timescale::new(1_000).unwrap())).unwrap()
		);
	}
}
