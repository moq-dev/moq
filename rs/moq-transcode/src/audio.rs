//! One audio ladder per language and label, sharing a live decode per source track.

mod codec;
#[cfg(test)]
mod test;

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hang::catalog::{Audio, AudioCodec, AudioConfig, Reference};
use moq_audio::{Converter, Layout, decode, encode};
use moq_net::broadcast;
use tokio::sync::watch;

use crate::feed::{Feed, Source as _};
use crate::rung::{self, Retire};
use crate::{AudioRung, Config, Error, pipeline};

impl AudioRung {
	fn config(&self, layout: Layout) -> Result<encode::Config, Error> {
		let layout = self.layout.unwrap_or(if layout == Layout::Mono {
			Layout::Mono
		} else {
			Layout::Stereo
		});
		if !matches!(layout, Layout::Mono | Layout::Stereo) {
			return Err(moq_audio::Error::Unsupported("audio rungs require mono or stereo".into()).into());
		}
		// The WebRTC Opus clock and a rate every platform AAC encoder takes. Let the
		// encoder check its own bitrate table (Media Foundation's varies by host).
		let mut config = encode::Config::from_input(self.codec, &encode::Input::new(48_000, layout));
		config.bitrate = self.bitrate;
		Ok(config)
	}

	pub(crate) fn probe(&self) -> Result<(), Error> {
		encode::Encoder::new(&self.config(Layout::Stereo)?)?;
		if self.layout.is_none() {
			encode::Encoder::new(&self.config(Layout::Mono)?)?;
		}
		Ok(())
	}

	fn matches(&self, config: &AudioConfig) -> bool {
		matches!(
			(self.codec, &config.codec),
			(encode::Codec::Opus, AudioCodec::Opus)
				| (encode::Codec::Aac, AudioCodec::AAC(_))
				| (encode::Codec::Pcm, AudioCodec::Pcm)
		) && self
			.layout
			.is_none_or(|layout| layout.channels() == config.channel_count)
			&& self
				.bitrate
				.is_none_or(|cap| config.bitrate.is_some_and(|rate| rate <= cap.as_bps()))
	}
}

/// Probing reads only the catalog. In particular, a handle on the source track would
/// keep a remote publisher busy even while every target was idle.
struct Input {
	track: String,
	config: AudioConfig,
	rate: u32,
	layout: Layout,
	feed: Feed<AudioConfig>,
}

impl Input {
	fn new(source: &broadcast::Consumer, track: &str, config: &AudioConfig) -> Result<Self, Error> {
		config.wire()?;
		let decoder = decode::Decoder::new(config, &decode::Config::new())?;
		let layout = decoder.layout();
		if matches!(layout, Layout::Discrete(_)) {
			return Err(moq_audio::Error::Unsupported("audio downmix requires speaker positions".into()).into());
		}
		Ok(Self {
			track: track.into(),
			config: config.clone(),
			rate: decoder.sample_rate(),
			layout,
			feed: Feed::new(source.clone(), track.into(), config.clone(), ()),
		})
	}
}

#[derive(Clone)]
struct Target {
	input: Arc<Input>,
	config: encode::Config,
	// Owned by the catalog entry, surviving both demand and output track lifetimes.
	history: Arc<Mutex<History>>,
}

const MAX_LIVE_SPANS: usize = 64;

/// Continuous encodes can only be replayed from cache. Bound the history
/// across demand epochs by sacrificing the smallest idle gap when full.
#[derive(Default)]
struct History {
	live: Vec<Range<u64>>,
	last_fill: Option<u64>,
}

impl History {
	fn begin(&mut self, key: u64, continue_span: bool) -> bool {
		if self.last_fill.is_some_and(|last| key <= last) || self.live.last().is_some_and(|span| key < span.end) {
			return false;
		}
		let Some(end) = key.checked_add(1) else { return false };
		if continue_span || self.live.last().is_some_and(|span| span.end == key) {
			self.extend_end(end);
		} else {
			if self.live.len() == MAX_LIVE_SPANS {
				let (i, _) = self
					.live
					.windows(2)
					.enumerate()
					.min_by_key(|(_, pair)| pair[1].start - pair[0].end)
					.expect("at least two spans");
				let next = self.live.remove(i + 1);
				self.live[i].end = next.end;
			}
			self.live.push(key..end);
		}
		true
	}

	fn extend_end(&mut self, end: u64) {
		let tail = self.live.last_mut().expect("open live span");
		tail.end = tail.end.max(end);
	}

	fn sealed_span(&self, key: u64) -> Option<Range<u64>> {
		let i = self.live.partition_point(|span| span.end <= key);
		self.live.get(i).filter(|span| span.start <= key).cloned()
	}
}

struct Published {
	name: String,
	entry: AudioConfig,
	target: Target,
	delay: Duration,
	retire: watch::Sender<bool>,
}

pub(crate) struct Ladder {
	// IDs are stable across metadata-only edits. A changed track or codec still retires it.
	rungs: HashMap<(String, usize), Published>,
	revision: u64,
	ending: (watch::Sender<bool>, Retire),
}

impl Default for Ladder {
	fn default() -> Self {
		Self {
			rungs: HashMap::new(),
			revision: 0,
			ending: Retire::channel(),
		}
	}
}

impl Ladder {
	pub(crate) fn follow(
		&mut self,
		source: &broadcast::Consumer,
		audio: &Audio,
		config: &Config,
	) -> Result<bool, Error> {
		if config.audio.is_empty() {
			return Ok(false);
		}
		// A finished rendition would hold the ladder on a track with nothing left to read.
		let mut current = audio.clone();
		current.retain_current();
		let mut groups = BTreeMap::new();
		for (id, entry) in current.ranked().filter(|(_, entry)| entry.broadcast.is_none()) {
			groups
				.entry((&entry.lang, &entry.label, entry.autoselect))
				.or_insert_with(Vec::new)
				.push((id, entry));
		}
		// Once every rendition finished, keep draining the one a rung reads rather than one it replaced.
		for candidates in groups.values_mut() {
			let read = |id: &String| self.rungs.keys().any(|(current, _)| current == id);
			candidates.sort_by_key(|(id, entry)| !(entry.end.is_some() && read(id)));
		}
		let ready = !groups.is_empty();
		let mut inputs = HashMap::new();
		for rung in self.rungs.values() {
			let input = &rung.target.input;
			inputs.insert(input.track.clone(), input.clone());
		}
		let mut next = HashMap::new();
		for candidates in groups.values() {
			let any_enabled = candidates.iter().any(|(_, entry)| entry.enabled);
			let mut targets = config
				.audio
				.iter()
				.enumerate()
				.filter(|(_, target)| {
					config.source.is_none()
						|| !candidates
							.iter()
							.any(|(_, entry)| (!any_enabled || entry.enabled) && target.matches(entry))
				})
				.peekable();
			if targets.peek().is_none() {
				continue;
			}
			// Prove the best candidate decodes before advertising any target. A refusal
			// only disqualifies that rendition, unless the entire language was refused.
			let mut refusal = None;
			let selected = candidates.iter().find_map(|&(id, entry)| {
				let track = entry.track(id);
				if let Some(input) = inputs.get(track).filter(|input| input.config.same_identity(entry)) {
					return Some((id, entry, input.clone()));
				}
				match Input::new(source, track, entry) {
					Ok(input) => {
						let input = Arc::new(input);
						inputs.insert(track.to_owned(), input.clone());
						Some((id, entry, input))
					}
					Err(err) => {
						refusal.get_or_insert(err);
						None
					}
				}
			});
			let (id, entry, input) = selected.ok_or_else(|| refusal.expect("nonempty language group"))?;
			for (index, target) in targets {
				let key = (id.clone(), index);
				let mut published = match self.rungs.remove(&key) {
					Some(old)
						if Arc::ptr_eq(&input, &old.target.input) && !audio.renditions.contains_key(&old.name) =>
					{
						old
					}
					_ => {
						let config = target.config(input.layout)?;
						let encoder = encode::Encoder::new(&config)?;
						let converter = Converter::new(input.rate, input.layout, config.sample_rate, config.layout)?;
						// Only AAC waits one input packet for a possible short GROUP_END.
						// A player already adds the duration of the output packet.
						let held = if matches!(entry.codec, AudioCodec::AAC(_)) {
							entry
								.description
								.as_deref()
								.and_then(moq_mux::codec::aac::frame_duration)
								.map(Duration::try_from)
								.transpose()?
								.unwrap_or_else(|| Duration::from_secs_f64(1024.0 / f64::from(input.rate)))
						} else {
							Duration::ZERO
						};
						let priming =
							Duration::from_secs_f64(encoder.unsignaled_delay() as f64 / f64::from(config.sample_rate));
						// One counter for the whole broadcast, so retiring a language leaves no
						// name table behind. Never shadow an original, even on a later edit.
						let name = loop {
							self.revision += 1;
							let name = format!("audio/{}.{}", target.codec, self.revision);
							if !audio.renditions.contains_key(&name) {
								break name;
							}
						};
						Published {
							name,
							entry: encoder.catalog(),
							delay: held + converter.delay() + priming,
							target: Target {
								input: input.clone(),
								config,
								history: Arc::default(),
							},
							retire: watch::channel(false).0,
						}
					}
				};
				published.entry.lang.clone_from(&entry.lang);
				published.entry.label.clone_from(&entry.label);
				published.entry.enabled = entry.enabled;
				published.entry.autoselect = entry.autoselect;
				published.entry.preference = entry.preference;
				published.entry.jitter = entry.jitter;
				published.entry.delay = Some(entry.delay.unwrap_or_default().saturating_add(published.delay));
				next.insert(key, published);
			}
		}
		// Dropping a retired sender wakes the live and fetch paths at the same boundary.
		self.rungs = next;
		Ok(ready)
	}

	pub(crate) fn publish(&self, audio: &mut Audio) -> Result<(), Error> {
		for published in self.rungs.values() {
			audio.insert(&published.name, published.entry.clone())?;
		}
		Ok(())
	}

	pub(crate) fn end(&self) {
		self.ending.0.send_replace(true);
	}

	pub(crate) fn serve(
		&self,
		source: &broadcast::Consumer,
		request: moq_net::track::Request,
		linger: Duration,
	) -> Option<impl Future<Output = Result<(), Error>> + Send + 'static> {
		let Some(rung) = self.rungs.values().find(|rung| rung.name == request.name()) else {
			request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
			return None;
		};
		let media = rung.target.clone();
		let mut retire = Retire::from_sender(&rung.retire);
		let broadcast = source.clone();
		let mut ending = self.ending.1.clone();
		Some(async move {
			let source = media.input.track.clone();
			// A cold remote track may take a round trip. It must never hold up the catalog
			// or a request for another language, or stay wanted after the caller leaves.
			let demand = request.demand();
			let scale = tokio::select! {
				scale = pipeline::timescale(&broadcast, &source) => scale?,
				_ = rung::until_wanted(&demand, false) => return Ok(()),
				() = retire.fired() => return Ok(()),
				() = ending.fired() => return Ok(()),
			};
			let feed = media.input.feed.clone();
			rung::serve(
				rung::Rung {
					linger,
					media,
					source,
					feed,
					broadcast,
					scale,
					retire,
					ending,
				},
				request,
			)
			.await
		})
	}
}
