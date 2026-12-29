//! Check the HLS playlists against the served media as ffprobe decodes it.
//!
//! ffmpeg encodes a ladder whose renditions disagree on keyframes: `video0` has a 2s GOP with
//! B-frames, `video1` a 3s one that overruns the declared 2s join interval and changes resolution
//! halfway (a reconfigure, so a new rendition identity), and AAC audio packs into the grid. Every
//! rendition numbers its segments on the one grid while cutting at its own keyframes. The
//! transport stream is imported and served across a moq-net session while every playlist is
//! polled. Each segment is fetched while listed, until a short window evicts it, and
//! refetched on later reloads, one right after a catalog estimate update; the segment cursors
//! record it too. Once the broadcast finishes, ffprobe decodes every segment against its init.
//!
//! Ignored by default since it runs ffmpeg and ffprobe; `just rs hls-conformance` runs it nightly.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use bytes::Bytes;
use moq_hls::Server;
use moq_hls::export::renditions;

use crate::server::avc;
use crate::support::*;

/// The media's length, and where `video1` changes resolution.
const SECONDS: u32 = 24;
const RECONFIGURE: u32 = 12;

/// The ladder's renditions: two video, one audio.
const RENDITIONS: usize = 3;

/// The declared join interval, which `video1`'s 3s GOPs overrun.
const DURATION: Duration = Duration::from_secs(2);

/// The playlist window, short enough to evict most of a run's segments.
const WINDOW: Duration = Duration::from_secs(6);

/// Allow for timestamp rounding at both ends of a segment when comparing the media's
/// presentation times with the playlist's `EXTINF` durations.
const TOLERANCE: f64 = 0.0025;

/// How many pieces the transport stream is imported in, polling after each.
const CHUNKS: usize = 96;

/// How long a poll waits on a held playlist request before moving on.
const HOLD: Duration = Duration::from_secs(1);

/// Every how many polls each listed segment is refetched, besides right after the catalog
/// estimate update and once the broadcast ends.
const RELOAD: usize = 8;

pub(super) fn publish(
	pair: &Pair,
) -> (
	moq_net::origin::Route,
	moq_mux::catalog::Producer,
	moq_mux::import::Demuxer,
) {
	let publication = pair
		.publisher
		.route("live", moq_net::origin::RouteOptions::default())
		.expect("publish");
	let mut broadcast = publication.broadcast().clone();
	let mut seeded = moq_mux::catalog::hang::Catalog::<()>::default();
	seeded.sync.interval = Some(DURATION);
	let catalog =
		moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default().with_catalog(seeded))
			.expect("catalog");
	let init = moq_mux::import::ContainerInit::new(moq_mux::import::ContainerFormat::Ts, Bytes::new());
	let import = moq_mux::import::Demuxer::new(broadcast, catalog.reserve(), &init).expect("import");

	(publication, catalog, import)
}

#[tokio::test(start_paused = true)]
#[ignore = "runs ffmpeg and ffprobe; `just rs hls-conformance` runs it"]
async fn segments_match_their_playlists() {
	let dir = tempfile::tempdir().expect("tempdir");
	let ts = encode(dir.path(), SECONDS, &[], &[], &[]).await;

	let pair = Pair::connect().await;
	let (_publication, mut catalog, mut import) = publish(&pair);
	let mut config = moq_hls::export::Config::default();
	config.window = WINDOW;
	let server = spawn_server(pair.subscriber.consume(), low_latency(config));
	let app = server.router();
	let mut seen = Seen::default();

	// The first chunk publishes the catalog, so the recorder follows every rendition from its
	// first segment.
	let chunk = ts.len().div_ceil(CHUNKS).next_multiple_of(188);
	let mut chunks = ts.chunks(chunk);
	import.decode(chunks.next().expect("media")).expect("decode");
	let recorder = Recorder::start(&server).await;

	for (i, chunk) in chunks.enumerate() {
		import.decode(chunk).expect("decode");
		if i == CHUNKS / 3 {
			// What a publisher's estimator writes back: the rendition keeps its identity and its URLs.
			// A published jitter only ever rises, so the edit raises it and never lowers it.
			let mut catalog = catalog.modify(None).expect("catalog open");
			for config in catalog.video.renditions.values_mut() {
				config.bitrate = Some(1_234_567);
				config.jitter = config.jitter.max(Some(Duration::from_millis(40)));
			}
		}
		settle().await;
		// Every listed segment is fetched as soon as it is seen, and refetched now and then.
		seen.reload = i % RELOAD == 0 || i == CHUNKS / 3 + 1;
		seen.poll(&app).await;
		// Imported faster than real time, the window would evict segments before the recording
		// reads them, so nothing more is imported until it has read what the playlists list.
		recorder.caught_up(&seen.newest()).await;
	}
	seen.reload = true;
	let _finished = import.finish().expect("finish import");
	catalog.finish().expect("finish catalog");

	let deadline = kio::clock::now().saturating_add(TIMEOUT);
	while seen.poll(&app).await != Polled::Ended {
		assert!(kio::clock::now() < deadline, "the playlists never ended");
		kio::clock::sleep(Duration::from_millis(50)).await;
	}
	let recorded = recorder.finish().await;

	seen.check(&recorded).await;
}

/// Let everything a chunk produced cross the session: on the paused clock, a sleep ends only once
/// every task is idle.
async fn settle() {
	kio::clock::sleep(Duration::from_millis(10)).await;
}

/// Encode the ladder as one transport stream in `dir`.
pub(super) async fn encode(dir: &Path, seconds: u32, low: &[&str], high: &[&str], mux: &[&str]) -> Vec<u8> {
	// video1 in two parts, each opening with its own parameter sets, so the stream reconfigures.
	// One level for both keeps the codec string, so the rendition keeps its name and the export
	// replaces its identity rather than adding a rendition.
	let mut halves = Vec::new();
	for (start, end, size) in [(0, RECONFIGURE, "320x180"), (RECONFIGURE, seconds, "480x270")] {
		let path = dir.join(format!("video1.{start}.h264"));
		ffmpeg([
			&[
				"-f",
				"lavfi",
				"-i",
				&format!("testsrc2=size={size}:rate=30"),
				"-t",
				&(end - start).to_string(),
				"-c:v",
				"libx264",
				"-preset",
				"ultrafast",
				"-x264-params",
				"keyint=90:min-keyint=90:scenecut=0:bframes=0:level=3.0",
			],
			low,
			&["-f", "h264", path.to_str().expect("utf-8")],
		])
		.await;
		halves.extend(std::fs::read(&path).expect("read half"));
	}
	let video1 = dir.join("video1.h264");
	std::fs::write(&video1, halves).expect("write video1");

	let ts = dir.join("ladder.ts");
	ffmpeg([
		&[
			"-f",
			"lavfi",
			"-i",
			"testsrc2=size=640x360:rate=30",
			"-f",
			"lavfi",
			"-i",
			"sine=frequency=440:sample_rate=48000",
			"-framerate",
			"30",
			"-i",
			video1.to_str().expect("utf-8"),
			"-t",
			&seconds.to_string(),
			"-map",
			"0:v",
			"-map",
			"2:v",
			"-map",
			"1:a",
			"-c:v:0",
			"libx264",
			"-preset:v:0",
			"veryfast",
			"-x264-params:v:0",
			"keyint=60:min-keyint=60:scenecut=0:bframes=2",
		],
		high,
		&[
			"-c:v:1",
			"copy",
			"-c:a",
			"aac",
			"-b:a",
			"96k",
			"-max_interleave_delta",
			"0",
		],
		mux,
		&["-f", "mpegts", ts.to_str().expect("utf-8")],
	])
	.await;
	std::fs::read(&ts).expect("read ladder")
}

pub(super) async fn ffmpeg<const N: usize>(args: [&[&str]; N]) {
	let output = tokio::process::Command::new("ffmpeg")
		.args(["-hide_banner", "-loglevel", "error", "-y"])
		.args(args.into_iter().flatten())
		.output()
		.await
		.expect("run ffmpeg");
	assert!(
		output.status.success(),
		"ffmpeg {args:?}: {}",
		String::from_utf8_lossy(&output.stderr)
	);
}

/// Segment cursors over every rendition identity, recording each segment's bytes by rendition
/// name and number.
struct Recorder {
	recorded: Arc<Mutex<Recorded>>,
	task: tokio::task::JoinHandle<()>,
}

impl Recorder {
	async fn start(server: &Server) -> Self {
		let broadcaster = kio::clock::timeout(TIMEOUT, server.broadcaster("live"))
			.await
			.expect("resolve timed out")
			.expect("announced");
		let recorded = Arc::new(Mutex::new(Recorded::default()));
		let task = tokio::spawn({
			let recorded = recorded.clone();
			async move {
				let mut renditions = broadcaster.renditions();
				let mut cursors = Vec::new();
				while let Some(event) = renditions.next().await.expect("renditions") {
					let renditions::Event::Added(rendition) = event else {
						continue;
					};
					let recorded = recorded.clone();
					cursors.push(tokio::spawn(async move {
						let mut cursor = rendition.segments();
						let name = &rendition.name;
						loop {
							let segment = match cursor.next().await {
								Ok(Some(segment)) => segment,
								Ok(None) => break,
								Err(err) => {
									let mut recorded = recorded.lock().unwrap();
									recorded.failures.push(format!("recording {name}: {err}"));
									recorded.failed.insert(name.clone());
									break;
								}
							};
							let mut recorded = recorded.lock().unwrap();
							// A gap is a grid slot an overrunning GOP covered, never longer than one
							// interval.
							let Some(media) = segment.media else {
								if segment.duration > DURATION {
									recorded
										.failures
										.push(format!("{name} recorded {} as a long gap", segment.segment));
								}
								continue;
							};
							let segments = recorded.segments.entry(name.clone()).or_default();
							if segments.insert(segment.segment, media).is_some() {
								recorded
									.failures
									.push(format!("{name} recorded {} twice", segment.segment));
							}
						}
					}));
				}
				for cursor in cursors {
					cursor.await.expect("cursor");
				}
			}
		});
		Self { recorded, task }
	}

	/// Wait until each rendition's cursor has recorded the `newest` segment its playlist listed,
	/// or failed.
	async fn caught_up(&self, newest: &BTreeMap<&str, u64>) {
		let deadline = kio::clock::now().saturating_add(TIMEOUT);
		loop {
			let behind = {
				let recorded = self.recorded.lock().unwrap();
				newest
					.iter()
					.find(|(name, number)| {
						let failed = recorded.failed.contains(**name);
						let read = recorded
							.segments
							.get(**name)
							.is_some_and(|read| read.contains_key(number));
						!failed && !read
					})
					.map(|(name, number)| format!("{name} {number}"))
			};
			let Some(behind) = behind else {
				return;
			};
			assert!(kio::clock::now() < deadline, "the recording never reached {behind}");
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	}

	async fn finish(self) -> Recorded {
		kio::clock::timeout(TIMEOUT, self.task)
			.await
			.expect("the recording never ended")
			.expect("recorder");
		std::mem::take(&mut *self.recorded.lock().unwrap())
	}
}

/// What the segment cursors read.
#[derive(Default)]
struct Recorded {
	/// Each rendition's segments by number, across its identities.
	segments: BTreeMap<String, BTreeMap<u64, Bytes>>,
	/// Cursors that failed or read something unexpected.
	failures: Vec<String>,
	/// The renditions whose cursor failed.
	failed: BTreeSet<String>,
}

/// One segment as a media playlist lists it.
#[derive(Clone, Debug, PartialEq)]
struct Listed {
	/// The segment's URL, under the broadcast.
	uri: String,
	/// Its init's URL, from the `EXT-X-MAP` before it.
	init: String,
	/// Its `EXTINF`, in seconds.
	duration: f64,
	/// Whether an `EXT-X-DISCONTINUITY` precedes it.
	discontinuity: bool,
	/// Whether it is an `EXT-X-GAP`: nothing to fetch.
	gap: bool,
}

/// How far one poll got, least first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Polled {
	/// A playlist was held waiting for media.
	Held,
	/// Everything rendered, and the broadcast is live.
	Live,
	/// Everything rendered, and every playlist ended.
	Ended,
}

/// Everything the polls saw.
#[derive(Default)]
struct Seen {
	/// Each media playlist's segments by number, as first listed. A segment's listing never
	/// changes while it stays listed.
	playlists: BTreeMap<String, BTreeMap<u64, Listed>>,
	/// Each media playlist's `EXT-X-TARGETDURATION`, which holds for the run.
	targets: BTreeMap<String, u64>,
	part_targets: BTreeMap<String, String>,
	/// The rendition name each media playlist serves.
	names: BTreeMap<String, String>,
	/// Every segment and init URL fetched, with its bytes from the first fetch.
	bodies: BTreeMap<String, Bytes>,
	/// Whether any playlist evicted a segment.
	evicted: bool,
	/// Whether this poll refetches what earlier ones already fetched.
	reload: bool,
	/// Fetches that failed while their segment was listed.
	failures: Vec<String>,
}

impl Seen {
	/// Reload the master playlist and every media playlist, fetching every listed
	/// segment: new ones for the first time, the rest again on a [`reload`](Self::reload).
	async fn poll(&mut self, app: &axum::Router) -> Polled {
		// The master holds a request until a rendition is playable, which needs more media.
		let Some(master) = render(app, "/live/master.m3u8").await else {
			return Polled::Held;
		};
		let mut uris: Vec<String> = master
			.lines()
			.filter(|line| !line.starts_with('#') && line.ends_with(".m3u8"))
			.map(str::to_string)
			.collect();
		uris.extend(
			master
				.lines()
				.filter_map(|line| Some(attribute(line, "URI")?.to_string())),
		);

		let mut polled = Polled::Ended;
		for uri in uris {
			polled = polled.min(self.media(app, &uri).await);
		}
		polled
	}

	async fn media(&mut self, app: &axum::Router, uri: &str) -> Polled {
		let base = format!("/live/{}", uri.trim_end_matches("media.m3u8"));
		let Some(body) = render(app, &format!("/live/{uri}")).await else {
			return Polled::Held;
		};
		let name = uri.rsplit('/').nth(1).expect("a rendition");
		let name = percent_encoding::percent_decode_str(name)
			.decode_utf8()
			.expect("utf-8")
			.into_owned();
		self.names.insert(uri.to_string(), name);

		let tag = |prefix: &str| body.lines().find_map(|line| line.strip_prefix(prefix));
		let target: u64 = tag("#EXT-X-TARGETDURATION:")
			.expect("a target")
			.parse()
			.expect("integer");
		let held = *self.targets.entry(uri.to_string()).or_insert(target);
		assert_eq!(held, target, "{uri} changed its EXT-X-TARGETDURATION");
		let part_target = tag("#EXT-X-PART-INF:PART-TARGET=").expect("a part target");
		let held = self
			.part_targets
			.entry(uri.to_string())
			.or_insert_with(|| part_target.to_owned());
		assert_eq!(held, part_target, "{uri} changed its PART-TARGET");
		let mut number: u64 = tag("#EXT-X-MEDIA-SEQUENCE:")
			.expect("a sequence")
			.parse()
			.expect("integer");

		let mut init = None;
		let mut duration = None;
		let mut discontinuity = false;
		let mut gap = false;
		let mut listed = Vec::new();
		for line in body.lines() {
			if let Some(map) = line.strip_prefix("#EXT-X-MAP:") {
				init = Some(format!("{base}{}", attribute(map, "URI").expect("a map URI")));
			} else if let Some(extinf) = line.strip_prefix("#EXTINF:") {
				duration = Some(extinf.trim_end_matches(',').parse::<f64>().expect("a duration"));
			} else if line == "#EXT-X-DISCONTINUITY" {
				discontinuity = true;
			} else if line == "#EXT-X-GAP" {
				gap = true;
			} else if !line.starts_with('#') && !line.is_empty() {
				let suffix = format!(".{number}.m4s");
				assert!(line.ends_with(&suffix), "{uri}: segment {number} listed as {line}");
				let segment = Listed {
					uri: format!("{base}{line}"),
					init: init.clone().expect("an EXT-X-MAP before the segment"),
					duration: duration.take().expect("an EXTINF before the segment"),
					discontinuity: std::mem::take(&mut discontinuity),
					gap: std::mem::take(&mut gap),
				};
				// The fixture has continuous media. A covered slot keeps its number but adds no time.
				assert!(
					!segment.gap || segment.duration <= TOLERANCE,
					"{uri} lists segment {number} as missing media:\n{body}"
				);
				listed.push((number, segment));
				number += 1;
			}
		}

		// An ended playlist stops on its last segment, with no gap after it.
		assert!(
			!body.contains("#EXT-X-ENDLIST") || listed.last().is_none_or(|(_, segment)| !segment.gap),
			"{uri} ends on a gap:\n{body}"
		);

		let playlist = self.playlists.entry(uri.to_string()).or_default();
		if let (Some((first, _)), Some((&last, _))) = (listed.first(), playlist.last_key_value()) {
			assert!(
				*first <= last + 1,
				"{uri} evicted segments {} to {first} unseen",
				last + 1
			);
			if *first > *playlist.first_key_value().unwrap().0 {
				self.evicted = true;
			}
		}
		for (number, segment) in listed {
			let first = playlist.entry(number).or_insert_with(|| segment.clone());
			// The discontinuity tag moves to the first listed segment's sequence header once
			// the segment before it is evicted, so only the rest of the listing must hold.
			assert_eq!(
				(&first.uri, &first.init, first.duration, first.gap),
				(&segment.uri, &segment.init, segment.duration, segment.gap),
				"{uri} relisted segment {number} differently"
			);
			if !segment.gap {
				for resource in [&segment.init, &segment.uri] {
					if let Err(err) = fetch(app, &mut self.bodies, resource, self.reload).await {
						self.failures
							.push(format!("{uri} segment {number}: {err} while listed:\n{body}"));
					}
				}
			}
		}
		match body.contains("#EXT-X-ENDLIST") {
			true => Polled::Ended,
			false => Polled::Live,
		}
	}

	/// The newest segment each rendition's playlist listed with media, by rendition name.
	fn newest(&self) -> BTreeMap<&str, u64> {
		let mut newest = BTreeMap::new();
		for (uri, playlist) in &self.playlists {
			if let Some((number, _)) = playlist.iter().rev().find(|(_, segment)| !segment.gap) {
				let entry = newest.entry(self.names[uri].as_str()).or_insert(*number);
				*entry = (*entry).max(*number);
			}
		}
		newest
	}

	/// Probe everything fetched, and compare it with what was advertised and recorded.
	async fn check(&self, recorded: &Recorded) {
		assert!(self.evicted, "no playlist evicted a segment");
		assert_eq!(self.playlists.len(), RENDITIONS, "{:?}", self.playlists.keys());

		// Every disagreement, so one run reports them all.
		let mut failures = [self.failures.clone(), recorded.failures.clone()].concat();
		let mut fail = |failure: String| failures.push(failure);
		let mut overran = false;
		let mut reconfigured = false;
		let grid = DURATION.as_secs_f64();
		// Each segment number's decoded start, per rendition, to compare across the ladder.
		let mut starts: BTreeMap<u64, Vec<f64>> = BTreeMap::new();
		// Recorded segments no playlist listed.
		let mut left_out: Vec<(String, Vec<u64>)> = Vec::new();
		for (uri, playlist) in &self.playlists {
			let name = &self.names[uri];
			let numbers: Vec<u64> = playlist.keys().copied().collect();
			if numbers.windows(2).any(|pair| pair[1] != pair[0] + 1) {
				fail(format!("{uri} skipped a number: {numbers:?}"));
			}
			// Where the playlist timeline says the next segment starts: gaps advance it too.
			let mut timeline: Option<f64> = None;
			let segments: Vec<(&u64, &Listed)> = playlist.iter().collect();
			for (index, &(number, segment)) in segments.iter().enumerate() {
				if segment.discontinuity {
					timeline = None;
				}
				if segment.gap {
					timeline = timeline.map(|time| time + segment.duration);
					continue;
				}
				let Some(probe) = self.decode(segment, &mut fail).await else {
					timeline = None;
					continue;
				};
				let at = format!("{uri} segment {number}");
				probe.check_sync(&at, &mut fail);
				if (probe.duration() - segment.duration).abs() > TOLERANCE {
					fail(format!(
						"{at}: EXTINF {} but decodes {:.6}",
						segment.duration,
						probe.duration()
					));
				}
				// The scenario, not the playlist's EXT-X-TARGETDURATION: a GOP longer than declared.
				overran |= probe.duration() > grid + TOLERANCE;
				if let Some(expected) = timeline
					&& (probe.start - expected).abs() > TOLERANCE
				{
					fail(format!(
						"{at}: decodes from {:.6} but the playlist timeline reaches it at {expected:.6}",
						probe.start
					));
				}
				// Segment N starts at the group containing N times the interval, or, containing
				// none, one starting after that line and before the next.
				let line = *number as f64 * grid;
				if probe.start > line + grid + TOLERANCE || probe.start + probe.duration() < line - TOLERANCE {
					fail(format!(
						"{at}: decodes {:.6} to {:.6}, off grid line {line}",
						probe.start,
						probe.start + probe.duration()
					));
				}
				starts.entry(*number).or_default().push(probe.start);
				reconfigured |= index > 0
					&& segments[..index]
						.iter()
						.rev()
						.find(|(_, previous)| !previous.gap)
						.is_some_and(|(_, previous)| previous.init != segment.init);
				timeline = Some(probe.start + segment.duration);

				let recording = recorded.segments.get(name).and_then(|segments| segments.get(number));
				if recording != self.bodies.get(&segment.uri) {
					fail(format!("{at}: the recording differs from what was served"));
				}
			}
			let listed: Vec<u64> = playlist.iter().filter(|(_, s)| !s.gap).map(|(n, _)| *n).collect();
			let recording: Vec<u64> = recorded
				.segments
				.get(name)
				.into_iter()
				.flat_map(|r| r.keys().copied())
				.collect();
			// A recording also keeps the leading video the playlist leaves out: only what starts before
			// the audio does.
			let from = recording.iter().position(|number| Some(number) == listed.first());
			let (unlisted, shared) = recording.split_at(from.unwrap_or(0));
			if shared != listed {
				fail(format!("{name}: recorded {recording:?} but listed {listed:?}"));
			}
			if !unlisted.is_empty() {
				left_out.push((name.clone(), unlisted.to_vec()));
			}
		}
		let audio = self.playlists.iter().find(|(uri, _)| uri.contains("/audio/"));
		let audio = audio.and_then(|(_, playlist)| playlist.first_key_value());
		let (_, first) = audio.expect("an audio playlist");
		let audio = self.decode(first, &mut fail).await.map_or(0.0, |probe| probe.start);
		for (uri, playlist) in &self.playlists {
			let name = &self.names[uri];
			let Some((_, unlisted)) = left_out.iter().find(|(left, _)| left == name) else {
				continue;
			};
			// It would have been listed under the init of the segment after it.
			let init = &self.bodies[&playlist.values().next().unwrap().init];
			for number in unlisted {
				let segment = &recorded.segments[name][number];
				let start = match probe(&[&init[..], &segment[..]].concat()).await {
					Ok(probe) => probe.start - reorder(init, segment),
					Err(err) => {
						fail(format!("{name}: left out segment {number}: {err}"));
						continue;
					}
				};
				if !uri.contains("/video/") || start >= audio {
					fail(format!(
						"{name}: left out segment {number} at {start} with audio from {audio}"
					));
				}
			}
		}
		// The renditions share segment numbers, but each cuts at its own keyframes: some number
		// starts at different times across the unaligned ladder.
		let unaligned = starts.values().any(|starts| {
			starts
				.iter()
				.any(|start| starts.iter().any(|other| (start - other).abs() > TOLERANCE))
		});
		if !unaligned {
			fail("every rendition cut every shared segment number at the same time".to_string());
		}
		if !overran {
			fail("no segment overran the declared interval".to_string());
		}
		if !reconfigured {
			fail("no rendition was reconfigured".to_string());
		}
		assert!(
			failures.is_empty(),
			"{} failures:\n{}",
			failures.len(),
			failures.join("\n")
		);
	}
}

/// GET the playlist at `uri`, or `None` while the export holds the request waiting for
/// media that only later chunks bring.
async fn render(app: &axum::Router, uri: &str) -> Option<String> {
	let response = kio::clock::timeout(HOLD, get(app, uri)).await.ok()?;
	(response.status() == StatusCode::OK).then(|| String::from_utf8(response.body().to_vec()).expect("utf-8"))
}

/// GET `uri` and keep its bytes, or on a `reload`, check they match the first fetch's.
async fn fetch(
	app: &axum::Router,
	bodies: &mut BTreeMap<String, Bytes>,
	uri: &str,
	reload: bool,
) -> Result<(), String> {
	if !reload && bodies.contains_key(uri) {
		return Ok(());
	}
	let response = get(app, uri).await;
	if response.status() != StatusCode::OK {
		return Err(format!("{uri} answered {}", response.status()));
	}
	let body = response.into_body();
	if body.is_empty() {
		return Err(format!("{uri} is empty"));
	}
	let first = bodies.entry(uri.to_string()).or_insert_with(|| body.clone());
	if *first != body {
		return Err(format!("{uri} changed bytes on a reload"));
	}
	Ok(())
}

/// The value of `name="..."` in an HLS attribute list.
fn attribute<'a>(element: &'a str, name: &str) -> Option<&'a str> {
	let needle = format!("{name}=\"");
	let start = element
		.match_indices(&needle)
		.map(|(i, _)| i)
		.find(|&i| i == 0 || matches!(element.as_bytes()[i - 1], b' ' | b',' | b':'))?;
	element[start + needle.len()..].split('"').next()
}

/// What ffprobe decoded from one init and segment.
#[derive(Debug)]
struct Probe {
	/// The earliest presentation time, in seconds.
	start: f64,
	/// The latest presentation end, in seconds.
	end: f64,
	/// Whether the first packet in decode order is a sync sample.
	sync: bool,
	/// Whether the first frame presented is a keyframe.
	leads: bool,
}

impl Probe {
	fn duration(&self) -> f64 {
		self.end - self.start
	}

	/// A segment opens on a keyframe, decoded and presented first.
	fn check_sync(&self, at: &str, fail: &mut impl FnMut(String)) {
		if !self.sync {
			fail(format!("{at}: opens on a non-sync frame"));
		} else if !self.leads {
			fail(format!("{at}: opens on a keyframe that isn't presented first"));
		}
	}
}

impl Seen {
	/// Decode one listed segment against its init, unless either failed to fetch.
	async fn decode(&self, listed: &Listed, fail: &mut impl FnMut(String)) -> Option<Probe> {
		let init = self.bodies.get(&listed.init)?;
		let segment = self.bodies.get(&listed.uri)?;
		let mut input = init.to_vec();
		input.extend_from_slice(segment);
		match probe(&input).await {
			Ok(mut probe) => {
				let shift = reorder(init, segment);
				probe.start -= shift;
				probe.end -= shift;
				Some(probe)
			}
			Err(err) => {
				fail(format!(
					"{} against {}: {}",
					listed.uri,
					listed.init,
					err.lines().next().unwrap_or_default()
				));
				None
			}
		}
	}
}

/// How far ffmpeg delays a fragment's presentation: with no edit list, its mov demuxer shifts
/// every presentation time by the most negative composition offset, so none precedes its
/// decode time. A player presents at `tfdt` plus the offset (ISO/IEC 14496-12 8.8.8), so this is
/// taken back off what ffprobe reports.
fn reorder(init: &[u8], segment: &[u8]) -> f64 {
	use mp4_atom::{Any, DecodeMaybe};

	let mut timescale = None;
	let mut offset = 0;
	let mut cursor = std::io::Cursor::new([init, segment].concat());
	while let Some(atom) = Any::decode_maybe(&mut cursor).expect("an atom") {
		match atom {
			Any::Moov(moov) => timescale = Some(moov.trak[0].mdia.mdhd.timescale),
			Any::Moof(moof) => {
				let offsets = moof
					.traf
					.iter()
					.flat_map(|traf| &traf.trun)
					.flat_map(|trun| trun.samples.iter());
				offset = offsets.filter_map(|entry| entry.cts).fold(offset, i64::min);
			}
			_ => {}
		}
	}
	-(offset as f64) / f64::from(timescale.expect("an init"))
}

/// Decode a whole fMP4 with ffprobe.
async fn probe(input: &[u8]) -> Result<Probe, String> {
	use tokio::io::AsyncWriteExt;

	let mut child = tokio::process::Command::new("ffprobe")
		.args([
			"-v",
			"error",
			"-show_entries",
			"packet=flags:frame=key_frame,pts_time,duration_time",
		])
		.args(["-of", "csv", "-i", "pipe:0"])
		.stdin(std::process::Stdio::piped())
		.stdout(std::process::Stdio::piped())
		.stderr(std::process::Stdio::piped())
		.spawn()
		.expect("run ffprobe");
	let mut stdin = child.stdin.take().expect("stdin");
	let input = input.to_vec();
	let writer = tokio::spawn(async move { stdin.write_all(&input).await });
	let output = child.wait_with_output().await.expect("ffprobe");
	writer.await.expect("writer").map_err(|err| err.to_string())?;
	let stderr = String::from_utf8_lossy(&output.stderr);
	if !output.status.success() || !stderr.trim().is_empty() {
		return Err(format!("ffprobe failed: {stderr}"));
	}

	let mut sync = None;
	let mut frames = Vec::new();
	for line in String::from_utf8_lossy(&output.stdout).lines() {
		let fields: Vec<&str> = line.trim_end_matches(',').split(',').collect();
		match fields.as_slice() {
			["packet", flags] => {
				sync.get_or_insert(flags.starts_with('K'));
			}
			["frame", key, pts, duration] => {
				let pts: f64 = pts.parse().map_err(|_| format!("no pts in {line:?}"))?;
				let duration: f64 = duration.parse().map_err(|_| format!("no duration in {line:?}"))?;
				frames.push((*key == "1", pts, duration));
			}
			_ => return Err(format!("unexpected ffprobe line {line:?}")),
		}
	}
	// Frames come out in presentation order, so the first is the earliest presented.
	let (key, first, _) = *frames.first().ok_or("no frames decoded")?;
	let start = frames.iter().map(|f| f.1).fold(f64::INFINITY, f64::min);
	let end = frames.iter().map(|f| f.1 + f.2).fold(f64::NEG_INFINITY, f64::max);
	Ok(Probe {
		start,
		end,
		sync: sync.unwrap_or(false),
		leads: key && first == start,
	})
}

#[tokio::test(start_paused = true)]
async fn live_parts_and_blocking_reload() {
	let origin = moq_tokio::origin::spawn();
	let mut config = video_config();
	config.framerate = None;
	let mut publisher = Publisher::with_video(&origin, "live", Default::default(), config);
	let write = |publisher: &mut Publisher, range: std::ops::RangeInclusive<u64>| {
		for ms in range.step_by(200) {
			let mut sample = frame(if ms % 4000 == 0 { 0 } else { 1 }, 7);
			sample.timestamp = moq_net::Timestamp::from_millis(ms).unwrap();
			publisher.media.as_mut().unwrap().write(sample).unwrap();
		}
	};
	write(&mut publisher, 0..=4200);
	let mut export = moq_hls::export::Config::default();
	export.window = Duration::from_secs(40);
	let app = spawn_server(origin.consume(), low_latency(export)).router();
	let uri = media_uri(&app, "live").await;
	let response = get(&app, &uri).await;
	let body = std::str::from_utf8(response.body()).unwrap();
	assert!(body.contains("#EXT-X-PART-INF:PART-TARGET=0.53125"), "{body}");
	assert!(body.contains("CAN-BLOCK-RELOAD=YES"), "{body}");
	assert!(!body.contains("BYTERANGE"), "{body}");
	// Part zero of the open segment appears once a later frame closes its fixed window.
	let rollover_uri = format!("{uri}?_HLS_msn=1&_HLS_part=0");
	let mut rollover = std::pin::pin!(get(&app, &rollover_uri));
	assert!(futures_util::poll!(&mut rollover).is_pending());
	write(&mut publisher, 4400..=4800);
	let rolled = rollover.await;
	assert_eq!(rolled.status(), StatusCode::OK);
	assert!(
		std::str::from_utf8(rolled.body())
			.unwrap()
			.lines()
			.any(|line| line.starts_with("#EXT-X-PART:") && line.contains(".1.0.m4s"))
	);
	let segment = segment(body, 0);
	let base = uri.strip_suffix("media.m3u8").unwrap();
	let whole = get(&app, &format!("{base}{segment}")).await;
	let mut joined = Vec::new();
	for line in body.lines().filter(|line| line.starts_with("#EXT-X-PART:")) {
		let part = line.split_once("URI=\"").unwrap().1.split('"').next().unwrap();
		let part = get(&app, &format!("{base}{part}")).await;
		assert_eq!(part.status(), StatusCode::OK);
		joined.extend_from_slice(part.body());
	}
	assert_eq!(joined, whole.body().as_ref());
	let reload = async |viewer: &str| {
		let response = get(
			&app,
			&format!("{uri}?jwt={viewer}&_HLS_msn=1&_HLS_part=1&_HLS_skip=YES&x=y"),
		)
		.await;
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.headers()["cache-control"], "no-cache");
		let text = std::str::from_utf8(response.body()).unwrap();
		assert!(!text.contains("_HLS_"), "{text}");
		for line in text.lines().filter(|l| l.contains("URI=") || l.starts_with("seg/")) {
			assert!(line.contains(&format!("?jwt={viewer}&x=y")), "{line}");
		}
		assert_eq!(
			text.lines()
				.filter(|l| l.starts_with("#EXT-X-PART:") && l.contains(".1.m4s"))
				.count(),
			2,
			"{text}"
		);
	};
	let mut viewers = std::pin::pin!(futures_util::future::join(reload("alice"), reload("bob")));
	assert!(futures_util::poll!(&mut viewers).is_pending());
	write(&mut publisher, 5000..=5200);
	viewers.await;
	for query in [
		"_HLS_msn=3",
		"_HLS_part=0",
		"_HLS_msn=1&_HLS_part=99",
		"_HLS_msn=1&_HLS_part=x",
	] {
		assert_eq!(
			get(&app, &format!("{uri}?{query}")).await.status(),
			StatusCode::BAD_REQUEST,
			"{query}"
		);
	}
	let timeout = get(&app, &format!("{uri}?_HLS_msn=1")).await;
	assert_eq!(timeout.status(), StatusCode::SERVICE_UNAVAILABLE);
	// Keep complete segments in the window beyond the 3 × 8 s part horizon.
	// Only the most recent six parents and the open one may retain parts.
	write(&mut publisher, 5400..=8800);
	for msn in 2..=8 {
		let response = get(&app, &format!("{uri}?_HLS_msn={msn}&_HLS_part=0")).await;
		assert_eq!(response.status(), StatusCode::OK);
		if msn < 8 {
			write(&mut publisher, msn * 4000 + 1000..=msn * 4000 + 4800);
			continue;
		}
		let body = std::str::from_utf8(response.body()).unwrap();
		assert!(body.contains("#EXT-X-MEDIA-SEQUENCE:0"), "{body}");
		let parts: Vec<_> = body.lines().filter(|line| line.starts_with("#EXT-X-PART:")).collect();
		assert_eq!(parts.len(), 6 * 8 + 1, "{body}");
		assert!(parts[0].contains(".2."));
		assert!(parts.last().unwrap().contains(".8."));
	}
	assert_eq!(
		get(&app, &format!("{uri}?_HLS_msn=0&_HLS_part=99")).await.status(),
		StatusCode::OK
	);
	publisher.finish();
	let ended = listed(&app, &uri, "#EXT-X-ENDLIST").await;
	assert!(!ended.contains("PRELOAD-HINT"));
	assert_eq!(
		get(&app, &format!("{uri}?_HLS_part=bad")).await.status(),
		StatusCode::OK
	);
}

#[tokio::test(start_paused = true)]
async fn covered_gap_keeps_open_parts_numbered() {
	let origin = moq_tokio::origin::spawn();
	let mut publisher = Publisher::with_video(&origin, "live", Default::default(), video_config());
	{
		let mut catalog = publisher.catalog.modify(None).expect("catalog open");
		catalog.sync.interval = Some(Duration::from_secs(2));
	}
	let write = |publisher: &mut Publisher, second: u64, keyframe: bool| {
		let sample = frame(second, 7).with_keyframe(keyframe);
		publisher.media.as_mut().expect("open").write(sample).expect("write");
	};
	// The first GOP ends at 3 s, covering grid slot 1. The next GOP remains open past 4 s.
	for (second, keyframe) in [(0, true), (1, false), (2, false), (3, true), (4, false), (5, false)] {
		write(&mut publisher, second, keyframe);
	}
	let app = spawn_server(origin.consume(), low_latency(Default::default())).router();
	let uri = media_uri(&app, "live").await;
	let first = get(&app, &uri).await;
	assert_eq!(first.status(), StatusCode::OK);
	let first = std::str::from_utf8(first.body()).expect("playlist");
	let segment = |text: &str, number: u64| {
		let suffix = format!(".{number}.m4s");
		text.lines()
			.any(|line| line.starts_with("seg/") && line.ends_with(&suffix))
	};
	let part = |text: &str, number: u64| {
		text.lines()
			.filter(|line| line.starts_with("#EXT-X-PART:"))
			.any(|line| {
				line.split_once("URI=\"")
					.and_then(|(_, uri)| uri.split_once('"').map(|(uri, _)| uri))
					.and_then(|uri| uri.strip_suffix(".m4s"))
					.and_then(|uri| uri.rsplit('.').nth(1))
					.and_then(|segment| segment.parse::<u64>().ok())
					== Some(number)
			})
	};
	assert!(segment(first, 0), "{first}");
	assert!(!segment(first, 1), "{first}");
	assert!(!segment(first, 2), "{first}");
	assert!(!part(first, 2), "{first}");
	assert!(
		!first
			.lines()
			.any(|line| line.starts_with("#EXT-X-PRELOAD-HINT") && line.contains(".2.")),
		"{first}"
	);

	let reload_uri = format!("{uri}?_HLS_msn=1&_HLS_part=0");
	let mut reload = std::pin::pin!(get(&app, &reload_uri));
	assert!(futures_util::poll!(&mut reload).is_pending());
	// Ending the open GOP lists segment 2 while preserving the covered slot's number.
	write(&mut publisher, 6, true);
	write(&mut publisher, 7, false);
	let response = reload.await;
	assert_eq!(response.status(), StatusCode::OK);
	let body = std::str::from_utf8(response.body()).expect("playlist");
	assert!(segment(body, 0), "{body}");
	assert!(body.contains("#EXT-X-GAP"), "{body}");
	assert!(segment(body, 2), "{body}");
	let sequence: Vec<_> = body
		.lines()
		.filter(|line| !line.starts_with('#') && !line.is_empty())
		.map(|line| {
			line.strip_suffix(".m4s")
				.and_then(|line| line.rsplit_once('.'))
				.and_then(|(_, number)| number.parse::<u64>().ok())
				.expect("segment suffix")
		})
		.collect();
	assert_eq!(sequence, [0, 1, 2], "{body}");
}
/// A custom layout can advertise the same language choices as a live master.
#[test]
fn master_selects_one_automatic_rendition_per_language() {
	use moq_hls::export::master::{self, AudioVariant, Playlist, VideoVariant};

	let video = [VideoVariant::new("hd.m3u8", 2_000_000, "avc1.42c01f").with_resolution(Some(1280), Some(720))];
	let audio = [
		AudioVariant::new("English", "main.m3u8", 128_000, "mp4a.40.2").with_lang(Some("en".into())),
		AudioVariant::new("English stereo", "stereo.m3u8", 160_000, "mp4a.40.2").with_lang(Some("EN".into())),
		AudioVariant::new("French", "fr.m3u8", 128_000, "mp4a.40.2").with_lang(Some("fr".into())),
	];
	let text = master::render(Playlist::new(&video, &audio));
	let master = m3u8_rs::parse_master_playlist_res(text.as_bytes()).unwrap();
	let choices: Vec<_> = master
		.alternatives
		.iter()
		.map(|a| (a.language.as_deref(), a.default, a.autoselect))
		.collect();
	assert_eq!(
		choices,
		[
			(Some("en"), true, true),
			(Some("EN"), false, false),
			(Some("fr"), false, true)
		]
	);
	assert_eq!(master.variants.len(), 1);
	let stream = &master.variants[0];
	assert_eq!(stream.audio.as_ref(), Some(&master.alternatives[0].group_id));
	assert_eq!(stream.bandwidth, 2_160_000);
	assert_eq!(stream.resolution.as_ref().unwrap().to_string(), "1280x720");
}

/// The first sample entry's fourcc in an init segment.
fn sample_entry(init: &[u8]) -> String {
	// An `stsd` holds its version, flags and entry count, then each entry's size and fourcc.
	let stsd = init.windows(4).position(|name| name == b"stsd").expect("an stsd");
	String::from_utf8(init[stsd + 16..stsd + 20].to_vec()).unwrap()
}

/// The master's `CODECS` names the sample entry of the init its variant maps, which Apple's
/// `mediastreamvalidator` requires, and keeps the catalog's profile and level.
#[tokio::test(start_paused = true)]
async fn master_codecs_match_the_served_init() {
	use moq_mux::codec::{h264::Avc1, h265::Hvc1};

	const HEVC: [&[u8]; 3] = [
		&[
			0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
			0x03, 0x00, 0x5d, 0x95, 0x98, 0x09,
		],
		&[
			0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x5d,
			0xa0, 0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0xc0, 0x5a, 0x02, 0x00, 0x00, 0x03, 0x00,
			0x02, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x10,
		],
		&[0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40],
	];
	let avc = avc::avc1().description.unwrap();
	let avc: [&[u8]; 2] = [&avc[8..36], &avc[39..]];

	let annexb = |nals: &[&[u8]]| -> Bytes {
		let nals = nals.iter().flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat());
		nals.collect::<Vec<_>>().into()
	};
	let length_prefixed = |nals: &[&[u8]]| -> Bytes {
		let nals = (nals.iter()).flat_map(|nal| [&(nal.len() as u32).to_be_bytes()[..], nal].concat());
		nals.collect::<Vec<_>>().into()
	};
	let mut avcc = Avc1::new();
	avcc.transform(annexb(&avc)).unwrap();
	let mut hvcc = Hvc1::new();
	hvcc.transform(annexb(&HEVC)).unwrap();
	let (avcc, hvcc) = (avcc.avcc().unwrap(), hvcc.hvcc().unwrap());

	// A keyframe's slice, then a delta's.
	let avc_slices: [&[u8]; 2] = [&[0x65, 0x88, 0x84, 0x21], &[0x41, 0x9a, 0x21, 0x6c]];
	let hevc_slices: [&[u8]; 2] = [&[0x26, 0x01, 0xaf, 0x08], &[0x02, 0x01, 0xd0, 0x11]];
	for (catalog, description, served) in [
		("avc3.64000a", None, "avc1.64000a"),
		("avc3.64000a", Some(avcc), "avc3.64000a"),
		("avc1.64000a", Some(avcc), "avc1.64000a"),
		("hev1.1.6.L93.90", None, "hvc1.1.6.L93.90"),
		("hev1.1.6.L93.90", Some(hvcc), "hev1.1.6.L93.90"),
		("hvc1.1.6.L93.90", Some(hvcc), "hvc1.1.6.L93.90"),
	] {
		let hevc = catalog.starts_with('h');
		let in_band = !catalog.starts_with("avc1") && !catalog.starts_with("hvc1");
		let context = format!("{catalog}, described: {}", description.is_some());
		let mut config = hang::catalog::VideoConfig::new(catalog.parse::<hang::catalog::VideoCodec>().unwrap());
		(config.coded_width, config.coded_height) = if hevc {
			(Some(1280), Some(720))
		} else {
			(Some(64), Some(48))
		};
		config.framerate = Some(30.0);
		config.description = description.cloned();

		let pair = Pair::connect().await;
		let mut publisher = Publisher::with_video(&pair.publisher, "live", Default::default(), config);
		for second in 0..13 {
			let keyframe = second % 2 == 0;
			let slice = if hevc { hevc_slices } else { avc_slices }[usize::from(!keyframe)];
			let mut nals: Vec<&[u8]> = Vec::new();
			if keyframe && in_band {
				nals.extend(if hevc { &HEVC[..] } else { &avc[..] });
			}
			nals.push(slice);
			let payload = match description {
				Some(_) => length_prefixed(&nals),
				None => annexb(&nals),
			};
			let timestamp = moq_net::Timestamp::from_secs(second).unwrap();
			let frame = moq_mux::container::Frame::new(timestamp, payload).with_keyframe(keyframe);
			publisher.media.as_mut().unwrap().write(frame).unwrap();
		}

		let app = pair.server().router();
		let uri = media_uri(&app, "live").await;
		let master = listed(&app, "/live/master.m3u8", TRACK).await;
		let master = m3u8_rs::parse_master_playlist_res(master.as_bytes()).unwrap();
		let codecs = master.variants[0].codecs.as_deref().expect("a CODECS attribute");
		assert_eq!(codecs, served, "{context}");

		let playlist = listed(&app, &uri, "#EXT-X-MAP").await;
		let map = playlist
			.lines()
			.find_map(|line| line.strip_prefix("#EXT-X-MAP:"))
			.unwrap();
		let map = attribute(map, "URI").expect("an init URI").trim_matches('"');
		let init = get(&app, &uri.replace("media.m3u8", map)).await;
		assert_eq!(init.status(), StatusCode::OK, "{context}: {map}");
		assert_eq!(codecs.split('.').next(), Some(&*sample_entry(init.body())), "{context}");
	}
}
