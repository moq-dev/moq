//! Publisher and viewer snapshot tracks.

pub use crate::stats::Received;
use std::sync::{Arc, Mutex, Weak};

/// Below every media track, so a report never delays the media it describes.
const PRIORITY: i8 = i8::MIN;

/// A compressed snapshot track, written only while someone subscribes.
pub struct Writer<T> {
	/// `None` once a write failed and dropped it, or it finished.
	track: Option<moq_json::snapshot::Producer<T>>,

	/// The track the snapshot producer writes, for its newest group. The track is scale-less, so a
	/// write names a key: one past the newest group, where a snapshot opens the next one. Kept
	/// past a finish for late subscribers; `None` once [`Self::close`] dropped it.
	inner: Option<moq_net::track::Producer>,
}

impl<T: serde::Serialize> Writer<T> {
	/// Create `name` on `broadcast`.
	pub fn create(broadcast: &mut moq_net::broadcast::Producer, name: &str) -> crate::Result<Self> {
		// Deltas compress against the snapshot in their group, and a joiner asks for a fresh group
		// once they outweigh eight snapshots.
		let info = moq_net::track::Info::default()
			.with_priority(PRIORITY)
			.with_compression(moq_net::track::Compression::Deflate)
			.with_refresh(moq_net::track::Refresh::default().with_ratio(8));
		let track = broadcast
			.create_track(name, info)
			.ok_or_else(|| hang::Error::Duplicate(name.to_owned()))?;
		Ok(Self {
			track: Some(moq_json::snapshot::Producer::new(track.clone(), Default::default())),
			inner: Some(track),
		})
	}

	fn wanted(&self) -> bool {
		self.track.as_ref().is_some_and(|track| track.demand().wanted())
	}

	/// Publish `value`, unless nobody subscribes.
	pub fn update(&mut self, value: &T) {
		if self.wanted() {
			self.write(value);
		}
	}

	/// Publish `value`. A track that refuses a write would refuse every later one, so it is
	/// dropped, and the cause reported once.
	///
	/// Also restates the value in a fresh group when a joiner wants one. Reports are written every
	/// interval, so checking here answers a joiner within one without a task of its own.
	fn write(&mut self, value: &T) {
		let Some(track) = &mut self.track else {
			return;
		};
		let refreshed = match track.poll_refresh(&kio::Waiter::noop()) {
			std::task::Poll::Ready(Err(err)) => Err(err),
			_ => Ok(()),
		};
		let next = self
			.inner
			.as_ref()
			.and_then(|inner| inner.largest())
			.map_or(0, |largest| largest.group.saturating_add(1));
		let at = moq_net::Timestamp::unscaled(next);
		if let Err(err) = refreshed.and_then(|()| track.update(value, at)) {
			tracing::warn!(%err, "a report track failed; dropping it");
			self.close();
		}
	}

	/// End the track cleanly, keeping the last snapshot.
	pub fn finish(&mut self) {
		// The inner producer retains the finished track for late subscribers.
		if let Some(track) = self.track.take()
			&& let Err(err) = track.finish()
		{
			tracing::warn!(%err, "failed to finish a report");
		}
	}

	/// Drop the track unfinished, both handles included, so it ends rather than staying open.
	fn close(&mut self) {
		self.track = None;
		self.inner = None;
	}
}

/// An import's stats track: what each of its tracks has written, from its catalog's counters,
/// the connection's transport, and the application's sections `X` beside them.
pub struct Stats<X = ()> {
	tracks: Writer<hang::stats::Snapshot<X>>,
	renditions: std::sync::Arc<crate::stats::Registry<crate::stats::Sent>>,
	/// The contribution connection feeding the broadcast, when one is measured.
	ingest: Option<Ingest>,
	started: kio::clock::Instant,
}

impl<X: serde::Serialize + Default> Stats<X> {
	/// Create the stats track on `broadcast` and name it in `catalog`'s `stats` section.
	///
	/// Call it while an importer still holds its reservation, so the section rides the first
	/// catalog rather than announcing a catalog with no tracks.
	pub fn new<E: crate::catalog::hang::CatalogExt>(
		broadcast: &mut moq_net::broadcast::Producer,
		catalog: &crate::catalog::Producer<E>,
	) -> crate::Result<Self> {
		let stats = Self::create(broadcast, catalog.sent.clone())?;
		let mut catalog = catalog.clone();
		let mut guard = catalog.modify(None)?;
		guard.stats = Some(hang::catalog::Stats::new(hang::stats::TRACK));
		guard.commit()?;
		Ok(stats)
	}

	pub(crate) fn create(
		broadcast: &mut moq_net::broadcast::Producer,
		renditions: Arc<crate::stats::Registry<crate::stats::Sent>>,
	) -> crate::Result<Self> {
		Ok(Self {
			tracks: Writer::create(broadcast, hang::stats::TRACK)?,
			renditions,
			ingest: None,
			started: kio::clock::now(),
		})
	}

	fn snapshot(&self, mut transport: hang::stats::Transport, ext: X) -> hang::stats::Snapshot<X> {
		let mut snapshot = hang::stats::Snapshot::default();
		transport.uptime = Some(self.started.elapsed());
		snapshot.transport = transport;
		snapshot.ingest = self.ingest.as_ref().map(Ingest::get).unwrap_or_default();
		snapshot.renditions = self.renditions.sent();
		snapshot.ext = ext;
		snapshot
	}

	/// Publish the current counters, transport sample, and sections when subscribed.
	pub fn update(&mut self, transport: hang::stats::Transport, ext: X) {
		if self.tracks.wanted() {
			self.tracks.write(&self.snapshot(transport, ext));
		}
	}

	/// Publish the final sample and finish the track for late subscribers.
	pub fn finish(&mut self, transport: hang::stats::Transport, ext: X) {
		self.tracks.write(&self.snapshot(transport, ext));
		self.tracks.finish();
	}
	/// Drop the track unfinished, as dropping this does, for the catalog that shares it.
	pub(crate) fn close(&mut self) {
		self.tracks.close();
	}
}

/// The latest link measurements of one contribution connection, such as an SRT publisher's.
/// Clones share them; [`Reports::with_ingest`] attaches them to the broadcasts it feeds.
#[derive(Clone, Default)]
pub struct Ingest(Arc<Mutex<hang::stats::Ingest>>);

impl std::fmt::Debug for Ingest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Ingest").field(&self.get()).finish()
	}
}

impl Ingest {
	/// Replace the measurements, which the next report of each broadcast carries.
	pub fn set(&self, ingest: hang::stats::Ingest) {
		*self.0.lock().unwrap() = ingest;
	}

	pub(crate) fn get(&self) -> hang::stats::Ingest {
		self.0.lock().unwrap().clone()
	}
}

/// Publisher reports for the sessions of a gateway sharing one MoQ connection.
/// Pass a clone to the ingest and call [`update`](Self::update) with a transport sample about once a second.
#[derive(Clone, Default)]
pub struct Reports(Scope);

/// The sessions every handle shares, and the connection this one attaches to what it registers.
#[derive(Clone, Default)]
struct Scope {
	/// Locked before a session's writer, which is locked before its [`Ingest`].
	sessions: Arc<Mutex<Sessions>>,
	ingest: Option<Ingest>,
}

#[derive(Default)]
struct Sessions {
	transport: hang::stats::Transport,
	active: Vec<Weak<Mutex<Stats>>>,
}

impl std::fmt::Debug for Reports {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Reports").finish_non_exhaustive()
	}
}

impl Reports {
	/// A handle on the same reports whose catalogs also carry `ingest`, the contribution
	/// connection feeding them. Catalogs of other handles are unaffected.
	pub fn with_ingest(mut self, ingest: Ingest) -> Self {
		self.0.ingest = Some(ingest);
		self
	}

	/// Write each active catalog's own counters with this connection's transport measurements.
	pub fn update(&self, transport: hang::stats::Transport) {
		let _hold = kio::hold();
		let mut sessions = self.0.sessions.lock().unwrap();
		sessions.transport = transport.clone();
		sessions.active.retain(|weak| {
			let Some(stats) = weak.upgrade() else { return false };
			let mut stats = stats.lock().unwrap();
			if stats.tracks.track.is_none() {
				return false;
			}
			stats.update(transport.clone(), ());
			true
		});
	}

	pub(crate) fn register(&self, mut stats: Stats) -> Session {
		stats.ingest = self.0.ingest.clone();
		let mut sessions = self.0.sessions.lock().unwrap();
		let writer = Arc::new(Mutex::new(stats));
		if sessions.active.len() == sessions.active.capacity() {
			sessions.active.retain(|weak| weak.strong_count() > 0);
		}
		sessions.active.push(Arc::downgrade(&writer));
		Session {
			reports: self.clone(),
			writer,
		}
	}
}

/// The catalog retains the final stats track for as long as it serves its media.
#[derive(Clone)]
pub(crate) struct Session {
	reports: Reports,
	writer: Arc<Mutex<Stats>>,
}

impl Session {
	pub(crate) fn finish(&self) {
		let transport = self.reports.0.sessions.lock().unwrap().transport.clone();
		self.writer.lock().unwrap().finish(transport, ());
	}

	pub(crate) fn close(&self) {
		self.writer.lock().unwrap().close();
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	/// A gateway keeps the live report and the final sample separate for each catalog.
	#[tokio::test(start_paused = true)]
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	async fn gateway_catalogs_report_only_their_own_renditions() {
		let reports = Reports::default();
		let ingest = crate::Ingest {
			report: Some(reports.clone()),
			echo: Some(hang::catalog::Echo::new(
				moq_net::path::Relative::new("viewers").unwrap(),
			)),
			..Default::default()
		};
		let open = |name, frames| {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = crate::catalog::Producer::new(&mut broadcast, ingest.catalog()).unwrap();
			assert_eq!(catalog.snapshot().echo, ingest.echo);
			let track = broadcast
				.consume()
				.track(&catalog.snapshot().stats.unwrap().track)
				.unwrap();
			let reader = moq_json::snapshot::Consumer::<hang::stats::Snapshot>::new(track, Default::default());
			catalog.sent.track(name).add(frames, 100, 1);
			(catalog, reader)
		};
		let (mut a, mut first) = open("a", 3);
		let (_b, mut second) = open("b", 7);
		let sample = hang::stats::Transport::default();
		reports.update(sample.clone());
		assert_eq!(first.next().await.unwrap().unwrap().value.renditions["a"].frames, 3);
		assert_eq!(second.next().await.unwrap().unwrap().value.renditions["b"].frames, 7);
		a.sent.track("a").add(2, 50, 0);
		a.finish().unwrap();
		reports.update(sample);
		let last = first.next().await.unwrap().unwrap().value;
		assert_eq!(last.renditions.len(), 1);
		assert_eq!(last.renditions["a"].frames, 5);
		assert!(first.next().await.unwrap().is_none());
	}

	/// Connections sharing a gateway's reports each carry their own link, on every report and the
	/// final one, and a catalog no connection is attached to carries none.
	#[tokio::test(start_paused = true)]
	async fn each_connection_reports_its_own_ingest() {
		let reports = Reports::default();
		let open = |reports: Reports| {
			let ingest = crate::Ingest {
				report: Some(reports),
				..Default::default()
			};
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = crate::catalog::Producer::new(&mut broadcast, ingest.catalog()).unwrap();
			let track = broadcast.consume().track(hang::stats::TRACK).unwrap();
			let reader = moq_json::snapshot::Consumer::<hang::stats::Snapshot>::new(track, Default::default());
			(catalog, reader)
		};
		let lost = |packets| {
			let mut ingest = hang::stats::Ingest::default();
			ingest.lost_packets = Some(packets);
			ingest
		};
		let (a, b) = (Ingest::default(), Ingest::default());
		let (mut first, mut first_reader) = open(reports.clone().with_ingest(a.clone()));
		let (mut second, mut second_reader) = open(reports.clone().with_ingest(b.clone()));
		let (mut plain, mut plain_reader) = open(reports.clone());

		a.set(lost(3));
		reports.update(Default::default());
		assert_eq!(first_reader.next().await.unwrap().unwrap().value.ingest, lost(3));
		assert_eq!(
			second_reader.next().await.unwrap().unwrap().value.ingest,
			Default::default(),
			"unmeasured"
		);
		assert_eq!(
			plain_reader.next().await.unwrap().unwrap().value.ingest,
			Default::default()
		);

		// Set after the last update, so only the final report can carry these.
		a.set(lost(5));
		b.set(lost(0));
		// An unchanged report is not written again, so give the unmeasured one something new.
		plain.sent.track("a").add(1, 100, 1);
		for catalog in [&mut first, &mut second, &mut plain] {
			catalog.finish().unwrap();
		}
		assert_eq!(first_reader.next().await.unwrap().unwrap().value.ingest, lost(5));
		assert_eq!(second_reader.next().await.unwrap().unwrap().value.ingest, lost(0));
		assert_eq!(
			plain_reader.next().await.unwrap().unwrap().value.ingest,
			Default::default()
		);
	}

	/// A joiner once the track's deltas outweigh its refresh ratio gets the report restated in a
	/// fresh group on the next write.
	#[tokio::test]
	async fn a_late_joiner_gets_a_fresh_report_group() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut report = Writer::<serde_json::Value>::create(&mut broadcast, hang::stats::TRACK).unwrap();
		let track = report.track.clone().unwrap();
		let _early = track.consume();
		for n in 0..100 {
			report.write(&serde_json::json!({ "n": n }));
		}

		let mut late = track.consume();
		assert!(
			track.demand().poll_refresh(&kio::Waiter::noop()).is_ready(),
			"the join asks for a fresh group"
		);
		report.write(&serde_json::json!({ "n": 100 }));
		assert_eq!(late.largest().await.map(|position| position.group), Some(1));
	}
}
