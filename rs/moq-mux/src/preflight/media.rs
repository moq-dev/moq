use super::{Config, Layer, Report};
use crate::{
	Source,
	catalog::hang::Wire,
	container::{self, Read},
};
use hang::catalog::Reference;
use kio::clock::Instant;
use serde::Serialize;
use std::{
	collections::BTreeMap,
	task::{Poll, ready},
	time::Duration,
};

/// The catalog section describing a rendition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Medium {
	/// Audio packets.
	Audio,
	/// Video pictures.
	Video,
}

/// Measurements on one track, with the counters and endpoints behind the rates.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct Rendition {
	/// Catalog section.
	pub medium: Medium,
	/// Track name after resolving the catalog ID.
	pub track: String,
	/// Codec string from the catalog.
	pub codec: String,
	/// Compiled decoders accepting this catalog entry before device probing.
	pub decoders: Vec<&'static str>,
	/// Whether the last media item was a frame, with no subsequent pause or gap.
	pub active: bool,
	/// Delivery gaps observed after joining.
	pub gaps: u64,
	/// Sum of upper bounds on missing media, in microseconds.
	pub gap_span_us: u128,
	/// Nonempty media frames received.
	pub frames: u64,
	/// Codec payload bytes, excluding container framing.
	pub bytes: u64,
	/// First presentation timestamp.
	pub first_us: Option<u128>,
	/// Furthest presentation timestamp.
	pub latest_us: Option<u128>,
	/// Time from starting the check until the first nonempty group start.
	pub first_sync_us: Option<u128>,
	/// Groups with media.
	pub sync_points: u64,
	/// Longest interval between consecutive group starts.
	pub sync_interval_us: Option<u128>,
	/// Longest forward step on the media timeline.
	pub max_step_us: Option<u128>,
	/// Average frames per second over the measured media span.
	pub fps: Option<f64>,
	/// Codec bits per second over the same span.
	pub bitrate_bps: Option<f64>,
	/// Bytes of the last frame, excluded because its successor is unknown.
	pub last_bytes: u64,
}

enum Reader {
	Opening(Box<crate::binding::Open<moq_net::track::Subscribing>>, Option<Wire>),
	Reading(Box<container::Consumer<Wire>>),
	Failed(crate::Error),
}

pub(super) struct Probe<'a> {
	pub source: &'a Source,
	pub start: Instant,
	pub config: &'a Config,
}

pub(super) struct Track {
	id: String,
	start: Instant,
	reader: Reader,
	measure: Rendition,
	group: Option<u64>,
	last_sync: Option<u128>,
	previous: Option<u128>,
	stopped: Option<u64>,
	limit: Duration,
	jump: Option<String>,
}

/// Keep subscriptions through metadata updates. A changed binding or immutable
/// decoder config starts a fresh measurement, even if the catalog ID is reused.
#[derive(Default)]
pub(super) struct Tracks {
	pub tasks: kio::Tasks<Track>,
	keys: BTreeMap<String, kio::TaskKey>,
	previous: hang::Catalog,
}

impl Tracks {
	pub fn update(&mut self, catalog: hang::Catalog, probe: Probe<'_>, report: &mut Report) {
		let mut keys = BTreeMap::new();
		let mut added = false;
		for (id, config) in catalog.video.enabled() {
			let same = self.previous.video.renditions.get(id).is_some_and(|old| {
				config.same_identity(old) && config.broadcast == old.broadcast && config.track == old.track
			});
			let key = if same { self.keys.remove(id) } else { None }.unwrap_or_else(|| {
				added = true;
				report.renditions.remove(id);
				self.tasks.insert(probe.track(
					(id, config),
					Medium::Video,
					config.codec.to_string(),
					(probe.config.video)(config),
				))
			});
			keys.insert(id.clone(), key);
		}
		for (id, config) in catalog.audio.enabled() {
			let same = self.previous.audio.renditions.get(id).is_some_and(|old| {
				config.same_identity(old)
					&& config.broadcast == old.broadcast
					&& config.track == old.track
					&& (!matches!(config.codec, hang::catalog::AudioCodec::Pcm) || config.bitrate == old.bitrate)
			});
			let key = if same { self.keys.remove(id) } else { None }.unwrap_or_else(|| {
				added = true;
				report.renditions.remove(id);
				self.tasks.insert(probe.track(
					(id, config),
					Medium::Audio,
					config.codec.to_string(),
					(probe.config.audio)(config),
				))
			});
			keys.insert(id.clone(), key);
		}
		// Finished handles may disappear one at a time before a final empty
		// catalog. Keep this shrinking set's evidence until a new subscription
		// starts, so a publisher rotating IDs cannot grow the report without bound.
		for key in std::mem::replace(&mut self.keys, keys).into_values() {
			if let Some(track) = self.tasks.remove(key)
				&& !added
			{
				track.finish(report, Ok(()));
			}
		}
		if added {
			self.retain_current(report);
		}
		self.previous = catalog;
	}

	fn retain_current(&self, report: &mut Report) {
		report.renditions.retain(|id, _| self.keys.contains_key(id));
		report
			.failures
			.retain(|f| f.rendition.as_ref().is_none_or(|id| report.renditions.contains_key(id)));
	}

	pub fn finish(&self, report: &mut Report) {
		// Only an empty catalog can be the tail of a finite publication.
		// Disabled entries still describe what a viewer can select now.
		if !self.previous.video.is_empty() || !self.previous.audio.is_empty() {
			self.retain_current(report);
		}
		for track in self.tasks.iter() {
			track.finish(report, Ok(()));
		}
	}
}

impl Probe<'_> {
	pub(super) fn track<'a, C: Reference>(
		&self,
		(id, entry): (&str, &'a C),
		medium: Medium,
		codec: String,
		decoders: Vec<&'static str>,
	) -> Track
	where
		Wire: TryFrom<&'a C, Error = crate::Error>,
	{
		let name = entry.track(id);
		let open = || -> crate::Result<Reader> {
			let wire = Wire::try_from(entry)?;
			let binding = self.source.bind(entry.broadcast())?;
			// Join the current group, but keep groups in flight for the whole observation.
			let subscription = container::Delay::default()
				.with_max(self.config.window)
				.subscription(Default::default());
			Ok(Reader::Opening(
				Box::new(binding.subscribe(name, subscription).into_inner()),
				Some(wire),
			))
		};
		Track {
			id: id.to_owned(),
			start: self.start,
			reader: open().unwrap_or_else(Reader::Failed),
			measure: Rendition {
				medium,
				track: name.to_owned(),
				codec,
				decoders,
				active: false,
				gaps: 0,
				gap_span_us: 0,
				frames: 0,
				bytes: 0,
				last_bytes: 0,
				first_us: None,
				latest_us: None,
				first_sync_us: None,
				sync_points: 0,
				sync_interval_us: None,
				max_step_us: None,
				fps: None,
				bitrate_bps: None,
			},
			group: None,
			last_sync: None,
			previous: None,
			stopped: None,
			jump: None,
			limit: self.config.max_jump,
		}
	}
}

impl Track {
	fn observe(&mut self, item: Read) -> crate::Result<()> {
		let (group, frame) = match item {
			Read::Frame { group, frame } if self.stopped != Some(group) => (group, frame),
			Read::Frame { .. } => return Ok(()),
			Read::End { group, .. } => {
				// A declared pause breaks continuity. Packets draining that group are padding.
				self.previous = None;
				self.last_sync = None;
				self.stopped = Some(group);
				self.measure.active = false;
				return Ok(());
			}
			Read::Gap { duration, .. } => {
				self.measure.gaps += 1;
				self.measure.gap_span_us = self.measure.gap_span_us.saturating_add(duration.as_micros());
				self.measure.active = false;
				self.previous = None;
				self.last_sync = None;
				return Ok(());
			}
		};
		let m = &mut self.measure;
		let pts = frame.timestamp.as_micros()?;
		let time = frame.decode.unwrap_or(frame.timestamp).as_micros()?;
		if frame.payload.is_empty() {
			return Ok(());
		}
		m.active = true;
		let first = self.group.replace(group) != Some(group);
		// The transport group promises a decoder entry point even with intra refresh.
		if first {
			m.first_sync_us.get_or_insert_with(|| self.start.elapsed().as_micros());
			m.sync_points += 1;
			if let Some(previous) = self.last_sync.replace(pts) {
				m.sync_interval_us = m.sync_interval_us.max(pts.checked_sub(previous));
			}
		}
		// Without DTS, B pictures may follow their reference picture with a lower PTS.
		// Measure progress from the high-water mark rather than charging that reorder twice.
		if let Some(previous) = self.previous {
			let step = time.checked_sub(previous);
			m.max_step_us = m.max_step_us.max(step);
			if time.abs_diff(previous) > self.limit.as_micros()
				|| (step.is_none() && (first || frame.decode.is_some() || m.medium == Medium::Audio))
			{
				self.jump.get_or_insert_with(|| {
					format!("{previous} us to {time} us in group {group}, limit {:?}", self.limit)
				});
			}
		}
		self.previous = self.previous.max(Some(time));
		m.first_us.get_or_insert(pts);
		m.latest_us = m.latest_us.max(Some(pts));
		m.frames += 1;
		m.last_bytes = frame.payload.len() as u64;
		m.bytes = m.bytes.saturating_add(m.last_bytes);
		Ok(())
	}

	pub(super) fn finish(&self, report: &mut Report, result: crate::Result<()>) {
		let mut m = self.measure.clone();
		let id = Some(self.id.as_str());
		if m.gaps != 0 {
			report.fail(
				Layer::Media,
				id,
				format!("{} delivery gaps spanning up to {} us", m.gaps, m.gap_span_us),
			);
		}
		if m.decoders.is_empty() {
			report.fail(
				Layer::Codec,
				id,
				format!("unsupported {:?} codec {}", m.medium, m.codec),
			);
		}
		if let Err(err) = result {
			report.fail(Layer::Media, id, crate::error::message(err));
		}
		if m.first_sync_us.is_none() {
			report.fail(
				Layer::Sync,
				id,
				format!("no media group start on {} in {} frames", m.track, m.frames),
			);
		}
		if let Some(jump) = &self.jump {
			report.fail(Layer::Timestamp, id, jump);
		}
		if let (Some(first), Some(last)) = (m.first_us, m.latest_us)
			&& last > first
		{
			let seconds = (last - first) as f64 / 1e6;
			m.fps = Some((m.frames - 1) as f64 / seconds);
			m.bitrate_bps = Some((m.bytes - m.last_bytes) as f64 * 8.0 / seconds);
		}
		report.renditions.insert(self.id.clone(), m);
	}
}

impl kio::Task for Track {
	type Output = crate::Result<()>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let mut budget = kio::coop::Budget::new(64);
		loop {
			ready!(budget.poll_yield(waiter));
			match &mut self.reader {
				Reader::Failed(err) => return Poll::Ready(Err(err.clone())),
				Reader::Opening(open, wire) => {
					let (_, track) = ready!(open.poll_ok(waiter))?;
					let wire = wire.take().expect("opening wire");
					self.reader = Reader::Reading(Box::new(container::Consumer::new(track, wire)));
				}
				Reader::Reading(reader) => match ready!(reader.poll_read(waiter))? {
					Some(item) => self.observe(item)?,
					None => return Poll::Ready(Ok(())),
				},
			}
		}
	}
}
