//! Media reports: the track `import --report` names in its catalog's `stats` section, the feedback
//! `export --echo` publishes where a catalog solicits it, and the `export report` and
//! `export echo` sinks that print them.
//!
//! Each report is one compressed snapshot track, written about once a second while someone
//! subscribes. See the hang draft's media statistics section for the wire.

use moq_mux::report::Writer;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use moq_mux::catalog::{CatalogFormat, Stream};
use moq_mux::container::ts;
use moq_tokio::connection::Monitor;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

/// How often a report is written: about once a second, as the hang draft asks of a producer.
pub(crate) const INTERVAL: Duration = Duration::from_secs(1);

/// Lines `export echo` queues for stdout before its readers wait for it to catch up.
const LINES: usize = 64;

/// The most reconstructed state a sink holds for one report. A report is a few KiB, so this
/// only stops a publisher whose patches keep adding keys.
const MAX_REPORT: usize = 1024 * 1024;

/// How long `export echo` lets a reader drain after its broadcast ends. The final snapshot can
/// still be in flight, but the track can also outlive its route.
const DRAIN: Duration = Duration::from_secs(5);

/// Which way the reported media crosses the connection, which picks its rate estimate.
#[derive(Clone, Copy)]
enum Direction<'a> {
	/// The connection publishing the media.
	Send,
	/// The receive estimate held only while the report has a reader.
	Receive(Option<&'a moq_net::bandwidth::Consumer>),
}

/// The connection's transport measurements now, or none without a dialed connection or while
/// it reconnects. A publisher also reports the bytes sent, which its readers need to
/// grade the counters; a viewer's grade never reads its own uplink, and a reconnect would reset it
/// for nothing.
fn transport(connection: Option<&Monitor>, direction: Direction<'_>) -> hang::stats::Transport {
	let mut transport = hang::stats::Transport::default();
	if let Some(stats) = connection.and_then(Monitor::stats) {
		let rate = match direction {
			Direction::Send => stats.estimated_send_rate,
			// A receive estimate costs PROBE traffic, so callers only provide it for solicited echo.
			Direction::Receive(receive) => receive.and_then(moq_net::bandwidth::Consumer::peek),
		};
		transport.rtt = stats.rtt;
		transport.rate = rate.map(moq_net::bandwidth::Rate::as_bps);
		// The session is driven on this runtime's clock, which stamped the sample.
		transport.age = Some(kio::clock::Instant::now().saturating_duration_since(stats.at));
		// Preserve diagnostic counters in both directions. The publisher's
		// echo policy ignores loss on the viewer's feedback uplink.
		transport.lost_bytes = stats.bytes_lost;
		transport.lost_packets = stats.packets_lost;
		if matches!(direction, Direction::Send) {
			transport.sent_bytes = stats.bytes_sent;
		}
	}
	transport
}

/// Sample one MoQ connection for every catalog published by its gateway.
pub async fn gateway(reports: moq_mux::report::Reports, monitor: Option<Monitor>) -> anyhow::Result<()> {
	let mut interval = kio::clock::interval(INTERVAL);
	loop {
		interval.tick().await;
		reports.update(transport(monitor.as_ref(), Direction::Send));
	}
}

/// The MPEG-TS sections a report carries beside its media counters, as the import or export
/// loop that samples them last set them. Empty for every other container.
#[derive(Clone, Default)]
pub struct Sections(Arc<Mutex<ts::stats::Report>>);

impl Sections {
	pub fn set(&self, update: impl FnOnce(&mut ts::stats::Report)) {
		update(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner));
	}

	fn get(&self) -> ts::stats::Report {
		self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
	}
}

/// An import's stats track: what each of its tracks has written, from its catalog's counters,
/// the connection's transport, and any MPEG-TS sections.
pub struct Stats {
	writer: moq_mux::report::Stats<ts::stats::Report>,
	connection: Option<Monitor>,
	sections: Sections,
}

impl Stats {
	pub fn new<E: moq_mux::catalog::hang::CatalogExt>(
		broadcast: &mut moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer<E>,
		connection: Option<Monitor>,
	) -> anyhow::Result<Self> {
		Ok(Self {
			writer: moq_mux::report::Stats::new(broadcast, catalog)?,
			connection,
			sections: Sections::default(),
		})
	}

	pub fn sections(&self) -> Sections {
		self.sections.clone()
	}

	pub async fn run(&mut self) -> Infallible {
		let mut interval = kio::clock::interval(INTERVAL);
		loop {
			interval.tick().await;
			self.writer.update(
				transport(self.connection.as_ref(), Direction::Send),
				self.sections.get(),
			);
		}
	}

	pub fn finish(&mut self) {
		self.writer.finish(
			transport(self.connection.as_ref(), Direction::Send),
			self.sections.get(),
		);
	}
}

/// An `export --echo` name: the one path segment a feedback broadcast is published at, before
/// the `.echo` suffix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EchoName(String);

impl std::str::FromStr for EchoName {
	type Err = String;

	fn from_str(name: &str) -> Result<Self, Self::Err> {
		if name.is_empty() || name.contains('/') || matches!(name, "." | ".." | "*" | "**") {
			return Err(format!("`{name}` is not a single path segment"));
		}
		if name.starts_with('.') {
			return Err(format!(
				"`{name}` starts with `.`, which hides its feedback from discovery"
			));
		}
		Ok(Self(name.to_string()))
	}
}

/// Where an `export --echo` publishes its feedback, under what name, and over which connection.
#[derive(Clone)]
pub struct EchoTarget {
	/// The origin the feedback broadcast is published into.
	pub origin: moq_net::origin::Producer,
	/// The path segment the feedback is published at, before `.echo`.
	pub name: EchoName,
	/// The connection whose transport the feedback reports, when one was dialed.
	pub connection: Option<Monitor>,
	/// The session's grant once it settles, which warns of feedback it leaves out.
	pub grant: Option<Shared<BoxFuture<'static, Arc<moq_net::auth::Watch>>>>,
	/// A passive handle used to acquire a receive estimate while the feedback track is wanted.
	pub recv_bandwidth: Option<moq_net::bandwidth::Weak>,
}

/// The [`EchoTarget::grant`] of a dialed `connection` presenting `tokens`.
pub(crate) fn echo_grant(
	connection: &moq_tokio::Connecting,
	tokens: &[moq_net::auth::Token],
) -> Shared<BoxFuture<'static, Arc<moq_net::auth::Watch>>> {
	crate::settled_grant(connection.clone(), tokens.to_vec())
		.map(Arc::new)
		.boxed()
		.shared()
}

/// The feedback broadcast in force: where it is published and its snapshot tracks.
struct Feedback {
	path: moq_net::Path,
	// Held for the route: dropping it retracts the announcement.
	_broadcast: moq_net::origin::Route,
	tracks: Writer<hang::echo::Snapshot<ts::stats::Report>>,
	// Held while the feedback track is wanted, keeping receive PROBE sampling alive between writes.
	receive: Option<moq_net::bandwidth::Consumer>,
	demand: moq_net::track::Demand,
}

/// An export's solicited feedback: once its catalog carries an `echo` section, a
/// `<prefix>/<name>.echo` broadcast whose `feedback.json` reports what each rendition the export
/// reads has received, the connection's transport, and any MPEG-TS sections. Each catalog update
/// reconciles it: a removed section or a changed path retracts the broadcast it replaces. It
/// follows the catalog of the identity the export first reads, and ends when the export does.
pub struct Echo {
	target: EchoTarget,
	source: moq_mux::Source,
	format: CatalogFormat,
	sections: Sections,
	feedback: Option<Feedback>,
	/// The session's grant, once it has settled.
	grant: Option<Arc<moq_net::auth::Watch>>,
	/// When the export started, which each snapshot's uptime counts from.
	started: kio::clock::Instant,
}

impl Echo {
	/// Feedback at `target` for the export reading `source` through a `format` catalog.
	pub fn new(target: EchoTarget, source: moq_mux::Source, format: CatalogFormat) -> Self {
		Self {
			target,
			source,
			format,
			sections: Sections::default(),
			feedback: None,
			grant: None,
			started: kio::clock::now(),
		}
	}

	/// Where the export sets its MPEG-TS sections.
	pub fn sections(&self) -> Sections {
		self.sections.clone()
	}

	async fn demand_changed(&mut self) -> anyhow::Result<()> {
		if let Some(feedback) = &mut self.feedback {
			let wanted = feedback.demand.wanted_changed().await?;
			feedback.receive = if wanted {
				self.target
					.recv_bandwidth
					.as_ref()
					.map(moq_net::bandwidth::Weak::consume)
			} else {
				None
			};
		} else {
			std::future::pending::<()>().await;
		}
		Ok(())
	}

	/// Follow the catalog's `echo` section and write a snapshot every interval, for as long as the
	/// export runs beside it.
	pub async fn run(&mut self) -> Infallible {
		let mut catalog = match self.source.catalog::<()>(self.format).await {
			Ok(catalog) => Some(catalog),
			Err(err) => {
				tracing::warn!(%err, "no catalog to read a feedback solicitation from");
				None
			}
		};
		let mut interval = kio::clock::interval(INTERVAL);
		let mut settling = self.target.grant.clone();
		loop {
			tokio::select! {
				grant = settled(&mut settling) => {
					self.grant = Some(grant);
					self.warn_uncovered();
				},
				change = self.demand_changed() => match change {
					Ok(()) => {},
					Err(err) => {
						tracing::debug!(%err, "feedback demand ended");
						self.retire();
					}
				},
				update = next(&mut catalog) => match update {
					Ok(Some(update)) => self.reconcile(update.echo.as_ref()),
					// The export still writes what it has read once the catalog ends, so the
					// feedback in force stays up until the export finishes it.
					Ok(None) => catalog = None,
					Err(err) => {
						tracing::warn!(%err, "stopped reading the catalog's feedback solicitation");
						catalog = None;
					}
				},
				_ = interval.tick() => self.write(),
			}
		}
	}

	/// Publish at the path `echo` resolves to, retracting a broadcast at any other.
	pub(crate) fn reconcile(&mut self, echo: Option<&hang::catalog::Echo>) {
		let target = echo.and_then(|echo| {
			let prefix = self.source.resolve_reference(Some(&echo.path));
			if prefix.is_none() {
				tracing::warn!(path = %echo.path.as_str(), "the catalog solicits feedback above the connection root");
			}
			let prefix = prefix?;
			let name = format!("{}{}", self.target.name.0, hang::echo::SUFFIX);
			moq_net::Path::new(&name)
				.and_then(|name| prefix.join(&name))
				.inspect_err(|err| tracing::warn!(%err, path = %echo.path.as_str(), "the feedback path is too long"))
				.ok()
		});
		if self.feedback.as_ref().map(|feedback| &feedback.path) == target.as_ref() {
			return;
		}
		self.retire();
		let Some(path) = target else {
			return;
		};
		match self.publish(&path) {
			Ok(feedback) => {
				tracing::info!(path = %path.as_str(), "publishing feedback");
				self.feedback = Some(feedback);
				self.warn_uncovered();
				self.write();
			}
			Err(err) => tracing::warn!(%err, path = %path.as_str(), "failed to publish feedback"),
		}
	}

	/// Warn if the settled grant leaves out the feedback in force.
	fn warn_uncovered(&self) {
		if let Some(feedback) = &self.feedback
			&& let Some(grant) = self.grant.as_ref().and_then(|grant| grant.peek())
			&& !grant.publish.matches(feedback.path.as_str())
		{
			tracing::warn!(broadcast = %feedback.path, "optional viewer feedback is outside our publish grant");
		}
	}

	fn publish(&self, path: &moq_net::Path) -> anyhow::Result<Feedback> {
		let broadcast = self
			.target
			.origin
			.route(path, moq_net::origin::RouteOptions::hidden())?;
		let tracks = Writer::create(&mut broadcast.broadcast().clone(), hang::echo::TRACK)?;
		// A fresh identity, so a reader sees a replaced feedback broadcast as a restart.
		broadcast.announce()?;
		Ok(Feedback {
			path: path.clone(),
			_broadcast: broadcast,
			demand: tracks.demand().context("feedback track closed")?,
			tracks,
			receive: None,
		})
	}

	pub(crate) fn write(&mut self) {
		let Some(feedback) = &mut self.feedback else {
			return;
		};
		if !feedback.demand.wanted() {
			return;
		}
		let mut snapshot = hang::echo::Snapshot::default();
		snapshot.transport = transport(
			self.target.connection.as_ref(),
			Direction::Receive(feedback.receive.as_ref()),
		);
		snapshot.transport.uptime = Some(self.started.elapsed());
		snapshot.renditions = self.source.stats();
		snapshot.ext = self.sections.get();
		feedback.tracks.update(&snapshot);
	}

	/// End the feedback broadcast in force, if any.
	fn retire(&mut self) {
		if let Some(mut feedback) = self.feedback.take() {
			feedback.tracks.finish();
		}
	}

	/// Write the final counts and retract the feedback broadcast.
	pub fn finish(mut self) {
		self.write();
		self.retire();
	}
}

impl Drop for Echo {
	fn drop(&mut self) {
		self.retire();
	}
}

/// The grant once it settles, then never again.
async fn settled<F: Future + Unpin>(settling: &mut Option<F>) -> F::Output {
	let Some(future) = settling else {
		return std::future::pending().await;
	};
	let grant = future.await;
	*settling = None;
	grant
}

/// The next catalog update, or never once there is no catalog to read.
async fn next<S: Stream>(catalog: &mut Option<S>) -> moq_mux::Result<Option<moq_mux::catalog::hang::Catalog<S::Ext>>> {
	match catalog {
		Some(catalog) => Ok(catalog.next().await?.map(|timed| timed.value)),
		None => std::future::pending().await,
	}
}

/// Read a report track, holding at most [`MAX_REPORT`] of it.
fn reader(track: moq_net::track::Consumer) -> moq_json::snapshot::Consumer<serde_json::Value> {
	let mut config = moq_json::snapshot::consumer::Config::default();
	config.max_size = Some(MAX_REPORT);
	moq_json::snapshot::Consumer::new(track, config)
}

/// The next snapshot of a report track, or never while there is none.
async fn snapshot(
	track: &mut Option<moq_json::snapshot::Consumer<serde_json::Value>>,
) -> moq_json::Result<Option<serde_json::Value>> {
	match track {
		Some(track) => Ok(track.latest().await?.map(|timed| timed.value)),
		None => std::future::pending().await,
	}
}

/// `export report`: write the broadcast's media reports to stdout as JSON lines, following the
/// track its catalog's `stats` section names, until the catalog and that track have both ended.
pub async fn print_report(
	origin: moq_net::origin::Consumer,
	path: String,
	stop: CancellationToken,
) -> anyhow::Result<()> {
	follow_report(origin, path, stop, |_, value| Ok(Some(value.to_string()))).await
}

/// `export health`: grade the broadcast's publisher reports as `export report` follows them and
/// write each [`hang::health::Health`] to stdout as a JSON line. A report that is not a publisher
/// snapshot is logged and skipped.
pub async fn print_health(
	origin: moq_net::origin::Consumer,
	path: String,
	stop: CancellationToken,
) -> anyhow::Result<()> {
	let mut previous = None;
	follow_report(origin, path, stop, |observer, value| {
		let snapshot = match serde_json::from_value(value) {
			Ok(snapshot) => snapshot,
			Err(err) => {
				tracing::warn!(%err, "skipping a report that is not a publisher snapshot");
				return Ok(None);
			}
		};
		let health = grade(&mut previous, hang::health::Report::new(observer, snapshot));
		Ok(Some(serde_json::to_string(&health)?))
	})
	.await
}

/// Grade `current` against `previous`, over the time the reporter says its counters span, then
/// keep it as the next `previous`.
fn grade(
	previous: &mut Option<hang::health::Report<hang::stats::Snapshot>>,
	current: hang::health::Report<hang::stats::Snapshot>,
) -> hang::health::Health {
	// A report is graded as it arrives, so it has no age to be stale by.
	let mut sample = hang::health::Sample::new(&current, Duration::ZERO);
	if let Some(previous) = previous.as_ref() {
		sample = sample.with_uptime(previous);
	}
	let health = hang::health::publisher(&sample, &hang::health::Thresholds::default());
	*previous = Some(current);
	health
}

/// Call `line` with each report of the broadcast at `path`, and the observer that read it, and write
/// the line it returns, if any, to stdout, following the track the catalog's `stats` section names until the
/// catalog and that track have both ended. Waits for the broadcast to be served until `stop` is
/// cancelled.
async fn follow_report(
	origin: moq_net::origin::Consumer,
	path: String,
	stop: CancellationToken,
	mut line: impl FnMut(hang::health::Observer, serde_json::Value) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<()> {
	let mut stdout = tokio::io::stdout();
	let served = moq_net::Path::new(&path)?;
	let Some(source) = crate::follow::serving(&origin, served, CatalogFormat::Hang, stop.cancelled_owned()).await?
	else {
		return Ok(());
	};
	let mut catalog = Some(source.catalog::<()>(CatalogFormat::Hang).await?);
	// The catalog's answer settled the source, so the stats track and the observer read the
	// identity that supplied it.
	let broadcast = source.broadcast();
	let observer = hang::health::Observer::new(broadcast.info().path.clone(), broadcast.info().identity.clone());

	let mut named = None;
	let mut track = None;
	loop {
		tokio::select! {
			update = next(&mut catalog) => {
				// A finished import ends its stats track just before its catalog: read it out.
				let Some(update) = update? else {
					if track.is_none() {
						return Ok(());
					}
					catalog = None;
					continue;
				};
				let stats = update.stats.map(|stats| stats.track);
				if stats != named {
					track = match &stats {
						Some(name) => Some(reader(broadcast.track(name)?)),
						None => None,
					};
					named = stats;
				}
			}
			value = snapshot(&mut track) => match value? {
				Some(value) => {
					if let Some(line) = line(observer.clone(), value)? {
						stdout.write_all(format!("{line}\n").as_bytes()).await?;
						stdout.flush().await?;
					}
				}
				None if catalog.is_none() => return Ok(()),
				None => track = None,
			},
		}
	}
}

/// One line of `export echo`: the feedback broadcast and its latest snapshot.
#[derive(serde::Serialize)]
struct EchoLine<'a> {
	broadcast: &'a str,
	feedback: serde_json::Value,
}

/// `export echo`: write the feedback of every `.echo` broadcast under `prefix` to stdout as JSON
/// lines, following them as they start and end. Each reader stops once `stop` is cancelled.
pub async fn print_echo(
	origin: moq_net::origin::Consumer,
	prefix: String,
	stop: CancellationToken,
) -> anyhow::Result<()> {
	write_echo(origin, prefix, stop, tokio::io::stdout()).await
}

/// [`print_echo`] to any writer.
async fn write_echo(
	origin: moq_net::origin::Consumer,
	prefix: String,
	stop: CancellationToken,
	mut stdout: impl tokio::io::AsyncWrite + Unpin,
) -> anyhow::Result<()> {
	// Announcements leave hidden routes out unless asked, and a prefix naming one asks.
	let prefix = moq_net::Path::new(&prefix)?;
	let hidden = prefix.parts().any(|segment| segment.starts_with('.'));
	let mut announced = origin.clone().with_hidden(hidden).announced();
	let (lines, mut written) = tokio::sync::mpsc::channel::<String>(LINES);
	let mut readers = Readers::default();
	loop {
		tokio::select! {
			event = announced.next() => {
				let event = event.context("announcements ended")?;
				let (announce, active) = match event {
					moq_net::announce::Event::Present(announce) => (announce, true),
					moq_net::announce::Event::Absent(announce) => (announce, false),
					_ => continue,
				};
				let path = announce.prefix;
				if !path.has_prefix(&prefix) || !hang::echo::is_echo(&path) {
					continue;
				}
				if active {
					let reader = tokio::spawn(read_echo(origin.clone(), path.clone(), lines.clone(), stop.clone()));
					readers.start(path, reader);
				} else {
					readers.end(path);
				}
			}
			Some(line) = written.recv() => {
				stdout.write_all(line.as_bytes()).await?;
				stdout.flush().await?;
			}
			() = readers.reap() => {}
		}
	}
}

/// The `export echo` reader of each feedback broadcast, live or draining after its `End`.
#[derive(Default)]
struct Readers {
	running: HashMap<moq_net::Path, tokio::task::JoinHandle<()>>,
	/// One timer per `End`, yielding the path and the reader it ended once `DRAIN` passes.
	drains: tokio::task::JoinSet<(moq_net::Path, tokio::task::Id)>,
}

impl Readers {
	/// Read `path` with `reader`, replacing any reader still on it.
	fn start(&mut self, path: moq_net::Path, reader: tokio::task::JoinHandle<()>) {
		if let Some(previous) = self.running.insert(path, reader) {
			previous.abort();
		}
	}

	/// Let the reader of `path` drain, not abort it: the final snapshot can still be in flight. It
	/// stays so a start at the path replaces it, and goes after `DRAIN` even if its track stays open.
	fn end(&mut self, path: moq_net::Path) {
		let Some(reader) = self.running.get(&path) else {
			return;
		};
		let id = reader.id();
		self.drains.spawn(async move {
			kio::clock::sleep(DRAIN).await;
			(path, id)
		});
	}

	/// Wait for the next drain to pass, then abort and forget its reader unless a start has since
	/// replaced it. Never returns while none is draining.
	async fn reap(&mut self) {
		let (path, id) = loop {
			match self.drains.join_next().await {
				Some(Ok(drained)) => break drained,
				// A timer only sleeps, so it never fails.
				Some(Err(_)) => continue,
				None => std::future::pending().await,
			}
		};
		if self.running.get(&path).is_some_and(|reader| reader.id() == id)
			&& let Some(reader) = self.running.remove(&path)
		{
			reader.abort();
		}
	}
}

/// Send a line for each feedback snapshot the broadcast at `path` publishes, until it ends or
/// `stop` is cancelled.
async fn read_echo(
	origin: moq_net::origin::Consumer,
	path: moq_net::Path,
	lines: tokio::sync::mpsc::Sender<String>,
	stop: CancellationToken,
) {
	let mut following = match crate::follow::Follower::new(&origin, path.clone(), stop.cancelled_owned()) {
		Ok(following) => following,
		Err(err) => return tracing::debug!(%err, path = %path.as_str(), "stopped reading feedback"),
	};
	// The identity being read; a restarted publisher replaces it, and going offline keeps it
	// draining its final snapshot.
	let mut reading = None;
	loop {
		tokio::select! {
			change = following.next() => match change {
				Some(broadcast) => reading = Some(Box::pin(read_feedback(broadcast, path.clone(), lines.clone()))),
				None => return,
			},
			read = async { reading.as_mut().expect("guarded").await }, if reading.is_some() => {
				reading = None;
				if let Err(err) = read {
					tracing::debug!(%err, path = %path.as_str(), "stopped reading feedback");
				}
				if lines.is_closed() {
					return;
				}
			}
		}
	}
}

/// Write one publisher identity's feedback to `lines` until its track ends or `lines` closes.
async fn read_feedback(
	broadcast: moq_net::broadcast::Consumer,
	path: moq_net::Path,
	lines: tokio::sync::mpsc::Sender<String>,
) -> anyhow::Result<()> {
	let mut track = reader(broadcast.track(hang::echo::TRACK)?);
	while let Some(moq_json::Timed { value: feedback, .. }) = track.latest().await? {
		let line = EchoLine {
			broadcast: path.as_str(),
			feedback,
		};
		if lines
			.send(format!("{}\n", serde_json::to_string(&line)?))
			.await
			.is_err()
		{
			break;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::io::{AsyncBufReadExt, BufReader};

	/// A report past `MAX_REPORT` is skipped instead of growing the sink, and the read resyncs at
	/// the next in-cap snapshot.
	#[tokio::test]
	async fn a_report_past_the_cap_is_skipped() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track(hang::stats::TRACK, None)
			.unwrap();
		let mut read = reader(track.consume());
		let mut report = moq_json::snapshot::Producer::<serde_json::Value>::new(track, Default::default());
		report
			.update(
				&serde_json::json!({ "pad": "x".repeat(MAX_REPORT) }),
				moq_net::Timestamp::unscaled(0),
			)
			.unwrap();
		assert!(futures::FutureExt::now_or_never(read.next()).is_none());

		report.cut().unwrap();
		report
			.update(&serde_json::json!({ "ok": true }), moq_net::Timestamp::unscaled(1))
			.unwrap();
		let next = read.next().await.unwrap().unwrap();
		assert_eq!(next.value, serde_json::json!({ "ok": true }));
	}

	/// A grade spans the time the reporter says its counters cover, over the connection's sent
	/// bytes: a second broadcast on the connection counts against the headroom, and reports that
	/// state no uptime have nothing to diff.
	#[test]
	fn health_grades_the_connection_over_the_reporters_time() {
		let report = |sent: u64, uptime: Option<u64>| {
			let mut snapshot = hang::stats::Snapshot::default();
			snapshot.transport.rate = Some(1_000_000);
			snapshot.transport.lost_bytes = Some(0);
			snapshot.transport.sent_bytes = Some(sent);
			snapshot.transport.uptime = uptime.map(Duration::from_secs);
			let observer = hang::health::Observer::new(moq_net::Path::from_static("room/live"), None);
			hang::health::Report::new(observer, snapshot)
		};
		let mut previous = None;
		assert_eq!(grade(&mut previous, report(0, Some(10))).interval, None);

		// 1 MB over 4 s is 2 Mb/s against a 1 Mb/s rate, though no rendition sent a byte.
		let health = grade(&mut previous, report(1_000_000, Some(14)));
		assert_eq!(health.interval, Some(Duration::from_secs(4)));
		let headroom = &health.transport.evidence[2];
		assert_eq!(headroom.input, hang::health::Input::Headroom);
		assert_eq!(headroom.value, Some(0.5));
		assert_eq!(headroom.verdict, hang::health::Verdict::Unhealthy);

		// An uptime that went backwards, or none, leaves nothing to diff against.
		assert_eq!(grade(&mut previous, report(2_000_000, Some(3))).interval, None);
		assert_eq!(grade(&mut previous, report(3_000_000, None)).interval, None);
	}

	/// A feedback track can outlive its route, so a reader left to drain stops after `DRAIN`.
	#[tokio::test(start_paused = true)]
	async fn an_ended_feedback_reader_stops_after_draining() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin
			.route("viewer.echo", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast.broadcast().create_track(hang::echo::TRACK, None).unwrap();
		let mut feedback = moq_json::snapshot::Producer::<serde_json::Value>::new(track, Default::default());
		broadcast.announce().unwrap();

		let (out, read) = tokio::io::duplex(4096);
		let mut lines = BufReader::new(read).lines();
		tokio::spawn(write_echo(
			origin.consume(),
			String::new(),
			CancellationToken::new(),
			out,
		));

		feedback
			.update(&serde_json::json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
			.unwrap();
		let line = lines.next_line().await.unwrap().unwrap();
		assert!(line.contains(r#""n":1"#), "{line}");

		broadcast.withdraw();
		kio::clock::sleep(DRAIN * 2).await;
		feedback
			.update(&serde_json::json!({ "n": 2 }), moq_net::Timestamp::unscaled(2))
			.unwrap();
		let late = kio::clock::timeout(Duration::from_secs(1), lines.next_line()).await;
		assert!(late.is_err(), "a drained reader wrote {late:?}");
	}

	/// A refused path stays followed: the listing reports nothing new when a publisher takes it
	/// over, so only the follower can pick it up.
	#[tokio::test(start_paused = true)]
	async fn a_refused_feedback_path_is_read_once_a_publisher_takes_over() {
		let origin = moq_tokio::origin::spawn();
		let (out, read) = tokio::io::duplex(4096);
		let mut lines = BufReader::new(read).lines();
		tokio::spawn(write_echo(
			origin.consume(),
			String::new(),
			CancellationToken::new(),
			out,
		));

		let claim = origin
			.claim("viewer.echo", moq_net::origin::RouteOptions::default())
			.unwrap();
		kio::clock::timeout(Duration::from_secs(1), claim.requested())
			.await
			.expect("never asked")
			.expect("the claim closed")
			.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
		kio::clock::sleep(Duration::from_secs(1)).await;

		let route = origin
			.route("viewer.echo", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = route.broadcast().create_track(hang::echo::TRACK, None).unwrap();
		let mut feedback = moq_json::snapshot::Producer::<serde_json::Value>::new(track, Default::default());
		route.announce().unwrap();
		feedback
			.update(&serde_json::json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
			.unwrap();
		let line = kio::clock::timeout(Duration::from_secs(5), lines.next_line()).await;
		let line = line.expect("the takeover was never read").unwrap().unwrap();
		assert!(line.contains(r#""n":1"#), "{line}");
	}

	/// A reader is forgotten once its drain passes, unless a start at its path replaced it.
	#[tokio::test(start_paused = true)]
	async fn a_drained_reader_is_forgotten() {
		let mut readers = Readers::default();
		let path = moq_net::Path::from_static("viewer.echo");

		readers.start(path.clone(), tokio::spawn(std::future::pending()));
		readers.end(path.clone());
		readers.reap().await;
		assert!(readers.running.is_empty());

		readers.start(path.clone(), tokio::spawn(std::future::pending()));
		readers.end(path.clone());
		let replacement = tokio::spawn(std::future::pending());
		let id = replacement.id();
		readers.start(path.clone(), replacement);
		readers.reap().await;
		assert_eq!(readers.running.get(&path).map(|reader| reader.id()), Some(id));
	}

	/// Feedback under a hidden prefix is found when that prefix is the one asked for.
	#[tokio::test(start_paused = true)]
	async fn a_hidden_prefix_finds_its_feedback() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin
			.route(".viewers/alice.echo", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast.broadcast().create_track(hang::echo::TRACK, None).unwrap();
		let mut feedback = moq_json::snapshot::Producer::<serde_json::Value>::new(track, Default::default());
		broadcast.announce().unwrap();

		let (out, read) = tokio::io::duplex(4096);
		let mut lines = BufReader::new(read).lines();
		tokio::spawn(write_echo(
			origin.consume(),
			".viewers".to_string(),
			CancellationToken::new(),
			out,
		));

		feedback
			.update(&serde_json::json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
			.unwrap();
		let line = kio::clock::timeout(Duration::from_secs(5), lines.next_line()).await;
		let line = line.expect("no feedback read").unwrap().unwrap();
		assert!(line.contains(r#""n":1"#), "{line}");
	}
}

#[cfg(test)]
#[path = "report/echo_test.rs"]
mod echo_test;
