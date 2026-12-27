//! Small MoQ-side helpers shared across endpoints.
//!
//! The dial and accept loops live in `moq-tokio` (`Client::connect` and
//! `Server::listen`); this module carries the systemd
//! readiness notification used by every endpoint plus the MoQ side of an import.

/// The MoQ side of an import: where a gateway publishes, under what name, and how
/// (`--max-age`, `--linger`, and the uplink's allocator).
///
/// They travel together rather than as loose arguments per entry point.
#[derive(Clone)]
pub struct ImportTarget {
	/// The Origin the gateway publishes into.
	pub origin: moq_net::origin::Producer,

	/// The broadcast name to publish under.
	pub name: String,

	/// How the gateway publishes the broadcast.
	pub ingest: moq_mux::Ingest,
}

/// Set once the process takes a shutdown signal: it is draining from then on, not starting.
static STOPPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Record that the process is shutting down, so no endpoint reports ready after it.
pub fn stop() {
	STOPPING.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Notify systemd (if any) that the endpoint is up, unless the process is shutting down.
pub fn notify_ready() {
	#[cfg(unix)]
	if !STOPPING.load(std::sync::atomic::Ordering::Relaxed) {
		let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
	}
}

/// Run `work` unless `stop` fires first, returning `None` then.
pub async fn until_stopped<T>(stop: &moq_mux::Stop, work: impl std::future::Future<Output = T>) -> Option<T> {
	tokio::select! {
		biased;
		() = stop.stopped() => None,
		done = work => Some(done),
	}
}

/// Microseconds since the Unix epoch.
pub fn unix_micros(wall: kio::clock::Wall) -> u64 {
	wall.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH).as_micros() as u64
}

/// The wall-clock time of a broadcast's PTS zero, in microseconds since the Unix epoch: what
/// every `--metrics` file calls `clock`.
pub fn zero_micros(clock: &hang::catalog::Clock) -> Option<u64> {
	let micros = clock.wall().as_micros().ok()?;
	Some(unix_micros(moq_net::clock::EPOCH).saturating_add(micros as u64))
}

#[cfg(test)]
pub(crate) mod test {
	use std::time::Duration;

	/// Whether the publisher at `path` still caches its catalog and its first rendition's newest group
	/// once it settles, looked for until `wait`. With a budget of nothing, each frame written sheds
	/// what the other tracks hold.
	pub async fn cached(origin: &moq_net::origin::Consumer, path: &str, wait: Duration) -> bool {
		async fn first(broadcast: &moq_net::broadcast::Consumer, name: &str) -> Option<bytes::Bytes> {
			let mut track = broadcast.track(name).ok()?.subscribe(None).await.ok()?;
			let frame = track.recv_group().await.ok()??.read_frame().await.ok()??;
			Some(frame.payload)
		}
		let probe = async {
			let broadcast = origin.follow(path, None).ok()?.available().await.ok()??;
			kio::clock::sleep(Duration::from_millis(300)).await;
			let listed = first(&broadcast, hang::Catalog::DEFAULT_NAME).await?;
			let catalog = hang::Catalog::<()>::from_slice(&listed).unwrap();
			let mut names = catalog.video.renditions.keys().chain(catalog.audio.renditions.keys());
			first(&broadcast, names.next()?).await
		};
		matches!(kio::clock::timeout(wait, probe).await, Ok(Some(_)))
	}
}
