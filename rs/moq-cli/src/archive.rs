//! Archive endpoints: record every broadcast announced under a prefix into an object store
//! (export), or republish one recorded broadcast from one (import), through `moq-archive`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use moq_tokio::RedactedUrl;
use object_store::path::{Path, PathPart};
use object_store::{ObjectStore, ObjectStoreScheme};
use percent_encoding::{AsciiSet, CONTROLS, percent_encode, percent_encode_byte};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::moq::notify_ready;

/// How long a superseded object outlives its DVR window, unless `--retention-grace` says otherwise.
const GRACE: Duration = Duration::from_secs(30);

/// The longest file name ext4, XFS, APFS, and NTFS take. The cloud stores limit only the whole key.
const FILE_NAME_MAX: usize = 255;

/// Bytes percent-encoded anywhere in a key segment, besides every non-ASCII one: what
/// [`PathPart`] encodes, then uppercase letters.
const SEGMENT: &AsciiSet = &CONTROLS
	.add(b'/')
	.add(b'\\')
	.add(b'{')
	.add(b'^')
	.add(b'}')
	.add(b'%')
	.add(b'`')
	.add(b']')
	.add(b'"')
	.add(b'>')
	.add(b'[')
	.add(b'~')
	.add(b'<')
	.add(b'#')
	.add(b'|')
	.add(b'*')
	.add(b'?')
	.add(b'A')
	.add(b'B')
	.add(b'C')
	.add(b'D')
	.add(b'E')
	.add(b'F')
	.add(b'G')
	.add(b'H')
	.add(b'I')
	.add(b'J')
	.add(b'K')
	.add(b'L')
	.add(b'M')
	.add(b'N')
	.add(b'O')
	.add(b'P')
	.add(b'Q')
	.add(b'R')
	.add(b'S')
	.add(b'T')
	.add(b'U')
	.add(b'V')
	.add(b'W')
	.add(b'X')
	.add(b'Y')
	.add(b'Z');

/// `export archive` args.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct ExportArgs {
	/// Where to record: `file:///dir`, `s3://bucket/prefix`, `gs://bucket/prefix`, or `az://container/prefix`.
	/// Each broadcast records under `<broadcast>/@<token>` beneath it, `<token>` hashing its identity
	/// and `<broadcast>` percent-encoded, uppercase letters included. The log names each one's URL.
	pub store: Url,

	/// Keep only this much recent content (a DVR), deleting older objects. Unset keeps everything.
	#[usage(long)]
	pub retention: Option<moq_tokio::cli::Duration>,

	/// How long a deleted object outlives the retention, so readers can finish their downloads.
	/// Defaults to 30s; needs `--retention`.
	#[usage(long)]
	pub retention_grace: Option<moq_tokio::cli::Duration>,
}

/// `import archive` args.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct ImportArgs {
	/// One recorded broadcast: the `url` `export archive` logged for it. A `%` in a stored folder's
	/// name is written `%25` here.
	pub store: Url,

	/// How often a recording still growing is checked for new objects and tracks while it is
	/// being read. Defaults to 1s.
	#[usage(long)]
	pub refresh: Option<moq_tokio::cli::Duration>,
}

/// One stream being recorded: its path, and its route's identity.
type Identity = (moq_net::Path, moq_net::Identity);

/// Record every broadcast announced at or under `prefix` into `args.store`, each stream under
/// `<path>/@<token>`, until the announcements end.
///
/// A broadcast that fails to record, or whose path cannot be followed, is logged and dropped:
/// every other broadcast keeps recording, whatever one publisher does. Only the origin
/// failing, or a task panicking, ends the export. A path not served yet is waited for until
/// `stop` is cancelled.
///
/// A wire that carries no identity has its relay mint one per announcement, so each one records
/// under a key of its own: a restarted export never stitches two streams together.
pub async fn export(
	origin: moq_net::origin::Consumer,
	prefix: String,
	args: ExportArgs,
	stop: CancellationToken,
) -> anyhow::Result<()> {
	let dvr = match (args.retention, args.retention_grace) {
		(Some(window), grace) => Some(moq_archive::producer::Dvr::new(
			window.into(),
			grace.map_or(GRACE, Into::into),
		)),
		(None, Some(_)) => anyhow::bail!("`--retention-grace` needs `--retention`"),
		(None, None) => None,
	};
	let config = moq_archive::producer::Config::default().with_dvr(dvr);
	let (store, root) = open_store(&args.store)?;
	let folders = Folders {
		store,
		root,
		name_max: (args.store.scheme() == "file").then_some(FILE_NAME_MAX),
		url: args.store.clone(),
	};

	// Announcements leave hidden routes out unless asked, and a prefix naming one asks.
	let prefix = moq_net::Path::new(&prefix)?;
	let hidden = prefix.parts().any(|segment| segment.starts_with('.'));
	let mut announced = origin.clone().with_hidden(hidden).announced();
	// A follower per listed path, reporting each identity that serves it, stopped with the export.
	let mut following = tokio::task::JoinSet::new();
	let mut followers: HashMap<moq_net::Path, tokio::task::AbortHandle> = HashMap::new();
	let (served, mut identities) = tokio::sync::mpsc::unbounded_channel::<Identity>();
	let mut recordings = tokio::task::JoinSet::new();
	let mut running = Running::default();
	let claims = Claims::default();

	tracing::info!(%prefix, store = %RedactedUrl::new(&args.store), "recording");
	notify_ready();

	loop {
		let identity = tokio::select! {
			event = announced.next() => {
				match event.context("announcements ended")? {
					moq_net::announce::Event::Present(announce) if announce.prefix.has_prefix(&prefix) => {
						let path = announce.prefix;
						let follower = following.spawn(follow(origin.clone(), path.clone(), served.clone(), stop.clone()));
						if let Some(old) = followers.insert(path, follower) {
							old.abort();
						}
					}
					moq_net::announce::Event::Absent(announce) => {
						if let Some(follower) = followers.remove(&announce.prefix) {
							follower.abort();
						}
					}
					_ => {}
				}
				continue;
			}
			Some(followed) = following.join_next() => {
				match followed {
					Ok(Ok(())) => {}
					// One path cannot be followed, which ends only its own recordings.
					Ok(Err(err)) => tracing::warn!("not recording: {err:#}"),
					// Aborted once its path went absent.
					Err(err) if err.is_cancelled() => {}
					Err(err) => return Err(err).context("follower panicked"),
				}
				continue;
			}
			Some(identity) = identities.recv() => {
				if !running.start(&identity) {
					continue;
				}
				identity
			}
			Some(done) = recordings.join_next() => {
				let (identity, result) = done.context("recording panicked")?;
				// Recorded again if announced anew meanwhile, which fails or not on its own.
				if let Err(err) = result {
					tracing::warn!("recording ended: {err:#}");
				}
				if !running.done(&identity) {
					continue;
				}
				identity
			}
		};
		// Requested now, so an announcement resolves the identity serving it when read, not
		// whichever one serves by the time its task runs.
		let request = origin.request(&identity.0, Some(identity.1.clone()));
		recordings.spawn(record(
			request,
			identity,
			folders.clone(),
			config.clone(),
			claims.clone(),
		));
	}
}

/// Report each identity serving `path` as it comes online or takes over, until `stop` is
/// cancelled. An identity comes again after the path went offline, since a return is announced
/// anew, and a handler refusing the path waits for the route serving it to change.
///
/// Fails when the path cannot be followed, as a recording would; the export drops the path
/// then, as it drops a failed recording.
async fn follow(
	origin: moq_net::origin::Consumer,
	path: moq_net::Path,
	served: tokio::sync::mpsc::UnboundedSender<Identity>,
	stop: CancellationToken,
) -> anyhow::Result<()> {
	let mut following = crate::follow::Follower::new(&origin, path.clone(), stop.cancelled_owned())
		.with_context(|| format!("broadcast `{path}` is unavailable"))?;
	while let Some(broadcast) = following.next().await {
		let Some(identity) = broadcast.info().identity.clone() else {
			continue;
		};
		if served.send((path.clone(), identity)).is_err() {
			break;
		}
	}
	Ok(())
}

/// The broadcasts being recorded. Announcements read after another identity took over all
/// resolve that one, so it is recorded once.
#[derive(Clone, Default)]
struct Claims(Arc<std::sync::Mutex<HashMap<moq_net::Path, Vec<moq_net::broadcast::Consumer>>>>);

impl Claims {
	/// Claim `broadcast` for recording, or `None` when it is recorded already.
	fn claim(&self, path: &moq_net::Path, broadcast: &moq_net::broadcast::Consumer) -> Option<Claim> {
		let mut claims = self.0.lock().unwrap();
		let claimed = claims.entry(path.clone()).or_default();
		if claimed.iter().any(|other| other.is_clone(broadcast)) {
			return None;
		}
		claimed.push(broadcast.clone());
		Some(Claim {
			claims: self.clone(),
			path: path.clone(),
			broadcast: broadcast.clone(),
		})
	}
}

/// A broadcast being recorded, released on drop.
struct Claim {
	claims: Claims,
	path: moq_net::Path,
	broadcast: moq_net::broadcast::Consumer,
}

impl Drop for Claim {
	fn drop(&mut self) {
		let mut claims = self.claims.0.lock().unwrap();
		if let Some(claimed) = claims.get_mut(&self.path) {
			claimed.retain(|other| !other.is_clone(&self.broadcast));
			if claimed.is_empty() {
				claims.remove(&self.path);
			}
		}
	}
}

/// The streams recording, so each records under its key once at a time, and again when it was
/// announced anew meanwhile.
#[derive(Default)]
struct Running(HashMap<Identity, bool>);

impl Running {
	/// Whether to record `identity` now that it was announced.
	fn start(&mut self, identity: &Identity) -> bool {
		match self.0.get_mut(identity) {
			Some(again) => {
				*again = true;
				false
			}
			None => {
				self.0.insert(identity.clone(), false);
				true
			}
		}
	}

	/// Whether to record `identity` again, now that its recording ended.
	fn done(&mut self, identity: &Identity) -> bool {
		match self.0.get_mut(identity) {
			Some(again) if *again => {
				*again = false;
				true
			}
			_ => {
				self.0.remove(identity);
				false
			}
		}
	}
}

/// Where an export records: a folder per stream under `root` in `store`.
#[derive(Clone)]
struct Folders {
	store: Arc<dyn ObjectStore>,
	root: Path,
	/// The longest segment the store can name, when it limits one.
	name_max: Option<usize>,
	/// The URL that opened `store` at `root`.
	url: Url,
}

impl Folders {
	/// The URL `import archive` takes to replay the recording under `key`.
	fn url(&self, key: &Path) -> Url {
		let mut url = self.url.clone();
		if let (Ok(mut segments), Some(folder)) = (url.path_segments_mut(), key.prefix_match(&self.root)) {
			// Encodes each `%` again, as opening the URL decodes it once.
			segments
				.pop_if_empty()
				.extend(folder.map(|part| part.as_ref().to_owned()));
		}
		url
	}
}

/// Record one publisher identity until its broadcast ends, unless another recording has it.
async fn record(
	request: impl Future<Output = Result<moq_net::broadcast::Consumer, moq_net::Error>>,
	identity: Identity,
	folders: Folders,
	config: moq_archive::producer::Config,
	claims: Claims,
) -> (Identity, anyhow::Result<()>) {
	let result = async {
		let path = &identity.0;
		let broadcast = request
			.await
			.with_context(|| format!("broadcast `{path}` is unavailable"))?;
		let Some(_claim) = claims.claim(path, &broadcast) else {
			return Ok(());
		};
		// Fails here rather than in the export, so a path the store cannot name ends only its own recording.
		let key = key(&folders.root, &identity, folders.name_max)
			.with_context(|| format!("broadcast `{path}` has no folder"))?;
		let url = folders.url(&key);
		tracing::info!(%path, identity = %identity.1, %key, url = %RedactedUrl::new(&url), "recording broadcast");
		moq_archive::Producer::new(moq_archive::Store::new(folders.store, key), broadcast, config)
			.run()
			.await
			.with_context(|| format!("recording `{path}` failed"))?;
		Ok(())
	}
	.await;
	(identity, result)
}

/// The key prefix one stream records under: its path's segments, then `@<token>`, the
/// [`token`](moq_hls::export::token) its HLS URLs carry. Hashing the identity with its minted flag
/// keys a minted identity apart from a named one of the same text, and keeps the segment short
/// for an identity of up to 256 bytes, which percent-encoded could pass a filesystem's name limit.
///
/// Each key segment is a path segment's content, [encoded](encode), so one holding a `/` stays
/// one segment, and no two paths share a folder on a store that folds case or drops a trailing
/// dot or space. A path segment's key never starts with `@`, so no stream's prefix lies inside
/// another's, whatever paths a publisher picks.
///
/// Fails when a segment encodes to more than `name_max` bytes.
fn key(root: &Path, (path, identity): &Identity, name_max: Option<usize>) -> anyhow::Result<Path> {
	let mut key = root.clone();
	for segment in path.parts() {
		let segment = moq_net::path::unescape(segment);
		let encoded = encode(&segment);
		if let Some(max) = name_max {
			anyhow::ensure!(
				encoded.len() <= max,
				"path segment `{segment}` takes {} bytes percent-encoded, past the store's limit of {max}",
				encoded.len(),
			);
		}
		key = key.join(PathPart::parse(&encoded)?);
	}
	Ok(key.join(PathPart::from(
		format!("@{}", moq_hls::export::token(identity)).as_str(),
	)))
}

/// Percent-encode [`SEGMENT`] bytes, a leading `@`, and a trailing dot or space.
fn encode(segment: &str) -> String {
	let mut encoded = String::with_capacity(segment.len());
	for (index, byte) in segment.bytes().enumerate() {
		let edge = match byte {
			b'@' => index == 0,
			b'.' | b' ' => index + 1 == segment.len(),
			_ => false,
		};
		if edge {
			encoded.push_str(percent_encode_byte(byte));
		} else {
			encoded.extend(percent_encode(&[byte], SEGMENT));
		}
	}
	encoded
}

/// Republish the recording at `args.store` as the broadcast `name`, announced under `identity`.
///
/// Every stored track is served with its original groups: each live from its newest stored
/// group, and history on request. A recording still growing is followed until its producer
/// marks it complete.
pub async fn import(
	origin: moq_net::origin::Producer,
	name: String,
	args: ImportArgs,
	identity: moq_net::Identity,
) -> anyhow::Result<()> {
	let store = open(&args.store)?;
	let url = RedactedUrl::new(&args.store);
	let mut config = moq_archive::consumer::Config::default();
	if let Some(refresh) = args.refresh {
		config = config.with_refresh(refresh.into());
	}
	// Hidden until the recording opens, then held while the replay runs.
	let route = origin
		.route(
			&name,
			moq_net::origin::RouteOptions::hidden().with_identity(identity, 0),
		)
		.context("failed to create broadcast")?;
	let consumer = moq_archive::Consumer::open(store, route.broadcast().clone(), config)
		.await
		.with_context(|| format!("no readable recording at {url}"))?;
	route.announce().context("failed to announce broadcast")?;

	tracing::info!(%name, store = %url, "replaying");
	notify_ready();
	consumer.run().await.with_context(|| format!("replaying {url} failed"))
}

/// Open the object store `url` names, taking cloud credentials from the `AWS_*`, `GOOGLE_*`,
/// and `AZURE_*` environment variables, with the prefix the URL names.
///
/// A password, query, or fragment is refused: no store reads one, and object_store echoes the
/// URL it was given in its errors, so refusing them keeps credentials out of every message.
fn open_store(url: &Url) -> anyhow::Result<(Arc<dyn ObjectStore>, Path)> {
	let redacted = RedactedUrl::new(url).to_string();
	anyhow::ensure!(
		url.password().is_none() && url.query().is_none() && url.fragment().is_none(),
		"archive store {redacted} has a password, query, or fragment, which no store reads; \
		 pass credentials through the environment instead",
	);
	// object_store quotes the URL it was given, userinfo included, so its message is redacted too.
	let unsupported = |err: anyhow::Error| {
		let reason = format!("{err:#}").replace(url.as_str(), &redacted);
		anyhow::anyhow!(reason).context(format!("unsupported archive store {redacted}"))
	};
	let (scheme, prefix) = ObjectStoreScheme::parse(url).map_err(|err| unsupported(err.into()))?;
	// Each cloud builder signs through rind, which `parse_url_opts` has no way to pass.
	let store: Arc<dyn ObjectStore> = match scheme {
		ObjectStoreScheme::Local => Arc::new(object_store::local::LocalFileSystem::new()),
		#[cfg(feature = "s3")]
		ObjectStoreScheme::AmazonS3 => Arc::new(
			object_store::aws::AmazonS3Builder::from_env()
				.with_url(url.as_str())
				.with_crypto_provider(rind_object_store::default_provider())
				.build()
				.map_err(|err| unsupported(err.into()))?,
		),
		#[cfg(feature = "gcs")]
		ObjectStoreScheme::GoogleCloudStorage => Arc::new(
			object_store::gcp::GoogleCloudStorageBuilder::from_env()
				.with_url(url.as_str())
				.with_crypto_provider(rind_object_store::default_provider())
				.build()
				.map_err(|err| unsupported(err.into()))?,
		),
		#[cfg(feature = "azure")]
		ObjectStoreScheme::MicrosoftAzure => Arc::new(
			object_store::azure::MicrosoftAzureBuilder::from_env()
				.with_url(url.as_str())
				.with_crypto_provider(rind_object_store::default_provider())
				.build()
				.map_err(|err| unsupported(err.into()))?,
		),
		_ => anyhow::bail!("unsupported archive store {redacted}"),
	};
	Ok((store, prefix))
}

/// [`open_store`] as one recorded broadcast.
fn open(url: &Url) -> anyhow::Result<moq_archive::Store<Arc<dyn ObjectStore>>> {
	let (store, prefix) = open_store(url)?;
	Ok(moq_archive::Store::new(store, prefix))
}

#[cfg(test)]
mod test;
