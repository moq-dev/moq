//! One bounded observation of a broadcast, using its catalog, media and publisher reports.
//!
//! [Config::check] takes a resolved broadcast. [Config::discover] includes the wait for one
//! in the same window. Both observe the answering publisher and follow its catalog changes.

use crate::Source;
use crate::catalog::{self, CatalogFormat, Stream};
use hang::catalog::{AudioConfig, VideoConfig};
use hang::{health, stats};
use kio::clock::{self, Instant};
use moq_net::{broadcast, origin};
use serde::Serialize;
use std::{collections::BTreeMap, pin::Pin, task::Poll, time::Duration};

mod media;
use media::Tracks;
pub use media::{Medium, Rendition};

#[cfg(test)]
mod test;

/// Observation window, player capabilities and diagnostic limits.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Maximum time including discovery and catalog subscription.
	pub window: Duration,
	/// Largest permitted distance between the audio and video live edges.
	pub max_skew: Duration,
	/// Largest permitted step on a continuous media timeline.
	pub max_jump: Duration,
	/// Catalog to read, detected from the broadcast suffix when absent.
	pub catalog: Option<CatalogFormat>,
	video: fn(&VideoConfig) -> Vec<&'static str>,
	audio: fn(&AudioConfig) -> Vec<&'static str>,
}

impl Config {
	/// Use the player's compiled decoder candidates. For native playback pass
	/// `moq_video::decode::Decoder::candidates` and `moq_audio::decode::Decoder::candidates`.
	pub fn new(video: fn(&VideoConfig) -> Vec<&'static str>, audio: fn(&AudioConfig) -> Vec<&'static str>) -> Self {
		Self {
			window: Duration::from_secs(10),
			max_skew: Duration::from_millis(125),
			max_jump: Duration::from_secs(1),
			catalog: None,
			video,
			audio,
		}
	}
}

/// The publisher's withdrawal of the observed identity.
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Unannounce {
	/// No end was observed during the window, normal for a live publisher.
	#[default]
	NotObserved,
	/// The origin advertised an end for this path and identity.
	Clean,
	/// The route was lost without an end.
	Offline,
	/// A different publisher took over the path.
	Replaced,
}

/// Which check failed.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Layer {
	/// The broadcast could not be resolved.
	Discovery,
	/// No usable catalog arrived.
	Catalog,
	/// The player cannot select this codec.
	Codec,
	/// A rendition could not be opened or read.
	Media,
	/// No group delivered a first frame.
	Sync,
	/// Media timestamps jumped or went backwards.
	Timestamp,
	/// Audio and video live edges disagree.
	Skew,
	/// A publisher report failed to read or graded unhealthy.
	Health,
	/// The route was lost or replaced.
	Unannounce,
}

/// A failed check with the observation that triggered it.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct Failure {
	/// The check that failed.
	pub layer: Layer,
	/// The catalog ID for a rendition failure.
	pub rendition: Option<String>,
	/// The error or measured values.
	pub evidence: String,
}

/// One run's measurements. Durations and timestamps ending in `_us` are microseconds.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Report {
	/// Path and publisher identity observed.
	pub observer: health::Observer,
	/// Actual time spent observing, including discovery.
	pub elapsed_us: u128,
	/// Whether a catalog passed the same checks as playback.
	pub catalog_valid: bool,
	/// Each enabled rendition by catalog ID.
	pub renditions: BTreeMap<String, Rendition>,
	/// Largest absolute difference between final audio and video presentation edges.
	pub skew_us: Option<u128>,
	/// Platform on which the decoder candidates were evaluated.
	pub platform: &'static str,
	/// Evidence from the publisher's advertised stats track.
	pub publisher: Publisher,
	/// How the observed route ended, if it did.
	pub unannounce: Unannounce,
	/// Each independent failure. An empty list means the checks passed.
	pub failures: Vec<Failure>,
}

/// The publisher's stats and the grade they produced.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Publisher {
	/// Publisher grade, unknown when no stats were available.
	pub verdict: health::Verdict,
	/// Publisher health inputs, deltas and verdicts.
	pub grade: Option<health::Health>,
	/// The catalog's publisher report track, if advertised.
	pub track: Option<String>,
	/// Age of the last publisher report at grading time.
	pub sample_age_us: Option<u128>,
	/// The publisher snapshots graded, older first.
	pub samples: Vec<stats::Snapshot>,
}

impl Publisher {
	fn new(track: Option<String>) -> Self {
		Self {
			track,
			verdict: health::Verdict::Unknown,
			grade: None,
			sample_age_us: None,
			samples: Vec::new(),
		}
	}
}

impl Report {
	fn fail(&mut self, layer: Layer, id: Option<&str>, evidence: impl Into<String>) {
		self.failures.push(Failure {
			layer,
			rendition: id.map(str::to_owned),
			evidence: evidence.into(),
		});
	}

	fn grade(&mut self, age: Duration) {
		let Some(snapshot) = self.publisher.samples.last() else {
			return;
		};
		self.publisher.sample_age_us = Some(age.as_micros());
		let current = health::Report::new(self.observer.clone(), snapshot.clone());
		let mut sample = health::Sample::new(&current, age);
		let previous;
		if let [first, _] = &self.publisher.samples[..] {
			previous = health::Report::new(self.observer.clone(), first.clone());
			sample = sample.with_uptime(&previous);
		}
		let grade = health::publisher(&sample, &health::Thresholds::default());
		self.publisher.verdict = grade.verdict;
		if self.publisher.verdict == health::Verdict::Unhealthy {
			self.fail(
				Layer::Health,
				None,
				"publisher unhealthy, see grade for inputs over their limits",
			);
		}
		self.publisher.grade = Some(grade);
	}

	fn skew(&mut self, limit: Duration) {
		// Comparing opposite extremes covers every audio/video pair in linear time.
		let edges = |medium| {
			self.renditions
				.iter()
				.filter_map(move |(id, r)| (r.medium == medium && r.active).then_some((r.latest_us?, id)))
		};
		let worst = [
			edges(Medium::Audio).min().zip(edges(Medium::Video).max()),
			edges(Medium::Audio).max().zip(edges(Medium::Video).min()),
		]
		.into_iter()
		.flatten()
		.max_by_key(|((a, _), (v, _))| a.abs_diff(*v));
		if let Some(((a, audio), (v, video))) = worst {
			let skew = a.abs_diff(v);
			self.skew_us = Some(skew);
			if skew > limit.as_micros() {
				self.fail(
					Layer::Skew,
					None,
					format!("{audio} at {a} us, {video} at {v} us, skew {skew} us exceeds {limit:?}"),
				);
			}
		}
	}
}

impl Config {
	/// Observe `broadcast`, using its origin for relative tracks and the unannounce.
	///
	/// Pass the consumer resolved through this origin. A producer's direct consumer has
	/// no route identity, so no announcement can prove it ended.
	pub fn check(
		self,
		origin: origin::Consumer,
		broadcast: broadcast::Consumer,
	) -> kio::Pending<impl kio::Task<Output = Report>> {
		let path = broadcast.info().path.clone();
		self.run(origin.clone(), path, Phase::Resolved(Source::pinned(origin, broadcast)))
	}

	/// Wait for the first broadcast at `path` and check it, all within [Self::window].
	pub fn discover(
		self,
		origin: origin::Consumer,
		path: moq_net::Path,
	) -> kio::Pending<impl kio::Task<Output = Report>> {
		let following = origin.follow(&path, None);
		self.run(origin, path, Phase::Waiting(Box::new(following)))
	}

	fn run(self, origin: origin::Consumer, path: moq_net::Path, phase: Phase) -> kio::Pending<Run> {
		let start = clock::now();
		let timer = clock::sleep_until(start.saturating_add(self.window));
		let report = Report {
			observer: health::Observer::new(path, None),
			elapsed_us: 0,
			catalog_valid: false,
			renditions: BTreeMap::new(),
			skew_us: None,
			platform: std::env::consts::OS,
			publisher: Publisher::new(None),
			unannounce: Unannounce::NotObserved,
			failures: Vec::new(),
		};
		kio::Pending::new(Run {
			config: self,
			origin,
			phase,
			start,
			timer,
			report: Some(report),
		})
	}
}

enum Phase {
	Waiting(Box<moq_net::Result<origin::Following>>),
	Resolved(Source),
	Opening(Source, Box<crate::binding::Open<catalog::Subscribing<()>>>),
	Reading(Box<Reading>),
}

struct Reading {
	source: Source,
	catalog: Option<catalog::Consumer>,
	routes: Option<origin::Routes>,
	stats: Option<moq_json::snapshot::Consumer<stats::Snapshot>>,
	received: Option<Instant>,
	tracks: Tracks,
}

struct Run {
	config: Config,
	start: Instant,
	timer: clock::Sleep,
	origin: origin::Consumer,
	phase: Phase,
	report: Option<Report>,
}

impl Run {
	fn setup(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<()>> {
		let report = self.report.as_mut().unwrap();
		loop {
			match &mut self.phase {
				Phase::Waiting(following) => {
					let following = following.as_mut().as_mut().map_err(|err| err.clone())?;
					let Some(broadcast) = std::task::ready!(following.poll_available(waiter))? else {
						continue;
					};
					self.phase = Phase::Resolved(Source::new(self.origin.clone(), broadcast));
				}
				Phase::Resolved(source) => {
					let format = self
						.config
						.catalog
						.or_else(|| CatalogFormat::detect(report.observer.path.as_str()))
						.unwrap_or_default();
					// A cold claim may hand off to the job that actually serves the catalog.
					let opening = source
						.request_catalog()
						.open(move |broadcast| Ok(catalog::Subscribing::new(broadcast, format)));
					self.phase = Phase::Opening(source.clone(), Box::new(opening.into_inner()));
				}
				Phase::Opening(source, opening) => {
					let (broadcast, catalog) = std::task::ready!(opening.poll_ok(waiter))?;
					report.observer.identity = broadcast.info().identity.clone();
					let routes = self
						.origin
						.scope(&report.observer.path, &moq_net::Prefixes::all())?
						.routes();
					self.phase = Phase::Reading(Box::new(Reading {
						source: source.clone(),
						routes: Some(routes),
						catalog: Some(catalog),
						stats: None,
						received: None,
						tracks: Tracks::default(),
					}));
				}
				Phase::Reading(_) => return Poll::Ready(Ok(())),
			}
		}
	}
}

impl Reading {
	fn catalog(&mut self, waiter: &kio::Waiter, config: &Config, start: Instant, report: &mut Report) {
		let Some(reader) = &mut self.catalog else { return };
		let catalog = match reader.poll_next(waiter) {
			Poll::Pending => return,
			Poll::Ready(Ok(Some(snapshot))) => snapshot.value,
			Poll::Ready(result) => {
				self.catalog = None;
				if let Err(err) = result {
					report.catalog_valid = false;
					report.fail(Layer::Catalog, None, crate::error::message(err));
				}
				return;
			}
		};
		waiter.waker().wake_by_ref();
		report.catalog_valid = true;
		let track = catalog.stats.as_ref().map(|stats| stats.track.clone());
		self.tracks.update(
			catalog,
			media::Probe {
				source: &self.source,
				config,
				start,
			},
			report,
		);
		if track != report.publisher.track {
			self.stats = None;
			self.received = None;
			report.publisher = Publisher::new(track);
			report.failures.retain(|f| f.layer != Layer::Health);
			if let Some(name) = &report.publisher.track {
				let mut options = moq_json::snapshot::consumer::Config::default();
				options.max_size = Some(1024 * 1024);
				match self.source.broadcast().track(name) {
					Ok(track) => self.stats = Some(moq_json::snapshot::Consumer::new(track, options)),
					Err(err) => report.fail(Layer::Health, None, err.to_string()),
				}
			}
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter, report: &mut Report) -> Poll<()> {
		if let Some(routes) = &mut self.routes {
			let mut budget = kio::coop::Budget::new(64);
			while budget.poll_yield(waiter).is_ready()
				&& let Poll::Ready(Some(event)) = routes.poll_next(waiter)
			{
				if !event.announce.prefix.as_str().is_empty() {
					continue;
				}
				let same = Some(event.announce.route.identity()) == report.observer.identity.as_ref();
				report.unannounce = match event.kind {
					origin::RouteKind::End if same => Unannounce::Clean,
					origin::RouteKind::Offline if same => Unannounce::Offline,
					origin::RouteKind::Restart if report.observer.identity.is_some() && !same => Unannounce::Replaced,
					_ => continue,
				};
				if report.unannounce != Unannounce::Clean {
					report.fail(Layer::Unannounce, None, format!("route {:?}", event.kind));
				}
				self.routes = None;
				break;
			}
		}
		let media = self
			.tracks
			.tasks
			.poll_each(waiter, |track, result| track.finish(report, result));
		if let Some(stats) = &mut self.stats {
			match stats.poll_next(waiter) {
				Poll::Ready(Ok(Some(sample))) => {
					let samples = &mut report.publisher.samples;
					if samples.len() == 2 {
						samples.remove(0);
					}
					samples.push(sample.value);
					self.received = Some(clock::now());
					waiter.waker().wake_by_ref();
				}
				Poll::Ready(result) => {
					if let Err(err) = result {
						report.fail(Layer::Health, None, crate::error::message(err));
					}
					self.stats = None;
				}
				Poll::Pending => {}
			}
		}
		if self.routes.is_none() && media.is_ready() && self.stats.is_none() && self.catalog.is_none() {
			Poll::Ready(())
		} else {
			Poll::Pending
		}
	}
}

impl kio::Task for Run {
	type Output = Report;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Report> {
		let expired = waiter.poll_future(Pin::new(&mut self.timer)).is_ready();
		let setup = if expired { Poll::Pending } else { self.setup(waiter) };
		let report = self.report.as_mut().expect("check polled after completion");
		let waiting = matches!(self.phase, Phase::Waiting(_));
		if let Poll::Ready(Err(err)) = setup {
			report.fail(
				if waiting { Layer::Discovery } else { Layer::Catalog },
				None,
				crate::error::message(err),
			);
		} else if let Phase::Reading(reading) = &mut self.phase {
			if !expired {
				reading.catalog(waiter, &self.config, self.start, report);
				std::task::ready!(reading.poll(waiter, report));
			}
			reading.tracks.finish(report);
			report.grade(reading.received.map_or(Duration::ZERO, |at| at.elapsed()));
			report.skew(self.config.max_skew);
			if report.renditions.is_empty() && !report.failures.iter().any(|f| f.layer == Layer::Catalog) {
				report.fail(
					Layer::Catalog,
					None,
					"no enabled audio or video at the end of the check",
				);
			}
		} else if !expired {
			return Poll::Pending;
		} else if waiting {
			report.fail(Layer::Discovery, None, "no broadcast during the window");
		} else {
			report.fail(Layer::Catalog, None, "no catalog during the window");
		}
		report.elapsed_us = self.start.elapsed().as_micros();
		Poll::Ready(self.report.take().unwrap())
	}
}
