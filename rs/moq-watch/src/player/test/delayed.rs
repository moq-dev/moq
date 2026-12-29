//! Switching live between an audio rendition at the live edge and one the catalog says trails it by
//! seconds, as a translation does (#14621). Mirrors `js/watch/src/delayed-audio.test.ts`.

use super::*;

const LAG: Duration = Duration::from_secs(4);
/// What a player holds of media arriving in time: the target, a packet, and a picture's worth.
const LIVE: Duration = Duration::from_millis(150);
const STRETCH: Duration = Duration::from_millis(200);

type Audio = moq_mux::container::Producer<Wire, AudioConfig>;

/// What the player played at one instant of the mix, a millisecond apart.
#[derive(Clone, Copy, Debug)]
struct Sound {
	at: Duration,
	/// The media sounding, or `None` while silent.
	media: Option<Duration>,
}

/// A live broadcast of video and `primary` audio, whose `secondary` audio carries the same media
/// `lag` later, and a player of it.
struct Room {
	player: Player,
	pcm: audio::Pcm,
	frames: crate::video::Frames,
	catalog: catalog::Producer,
	pictures: moq_mux::container::Producer<Wire, VideoConfig>,
	primary: Audio,
	secondary: Option<Audio>,
	/// Packets the secondary's publisher never sends.
	missing: std::ops::Range<u64>,
	/// How many packets the secondary trails by.
	lag: u64,
	/// The packet due next.
	next: u64,
	start: Instant,
	/// Every millisecond heard so far.
	sounds: Vec<Sound>,
	/// When each picture was handed out.
	shown: Vec<(Duration, Duration)>,
	_route: moq_net::origin::Route,
	_origin: moq_net::origin::Producer,
}

impl Room {
	/// Join `history` into the broadcast, whose secondary declares `declared`.
	async fn join(declared: Option<Duration>, lag: Duration, history: Duration) -> Self {
		let origin = moq_tokio::origin::spawn();
		let (route, catalog) = publish(&origin);
		let pictures = video(&route, &catalog, "video", 360, None);
		let rendition = |name: &str, delay| {
			let info = hang::container::track_info(hang::catalog::PRIORITY.audio);
			let track = route.broadcast().create_track(name, info).unwrap();
			let mut config = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
			config.delay = delay;
			catalog.audio(track, Wire::legacy(Kind::Audio), config).unwrap()
		};
		let (primary, secondary) = (rendition("primary", None), rendition("secondary", declared));
		let mut config = config(Duration::ZERO);
		config.delay = Delay::Auto { min: None, max: None };
		config.stretch = STRETCH;
		let lag = lag.as_millis() as u64 / 20;
		let start = Instant::now();

		// The player joins a broadcast already running, whose secondary holds history too.
		let mut live = (pictures, primary, secondary);
		let mut next = 0;
		while PACKET_DURATION * next as u32 <= history {
			kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * next as u32)).await;
			live.1.write(packet(next)).unwrap();
			if next >= lag {
				live.2.write(packet(next - lag)).unwrap();
			}
			if next.is_multiple_of(2) {
				live.0.write(picture(next / 2)).unwrap();
			}
			next += 1;
		}
		let player = play(&origin, config);
		let (pictures, primary, secondary) = live;
		Self {
			pcm: player.pcm().unwrap(),
			frames: player.frames(),
			player,
			catalog,
			pictures,
			primary,
			secondary: Some(secondary),
			missing: 0..0,
			lag,
			next,
			start,
			sounds: Vec::new(),
			shown: Vec::new(),
			_route: route,
			_origin: origin,
		}
	}

	/// Publish and play for `length`, returning the span played.
	async fn play(&mut self, length: Duration) -> std::ops::Range<Duration> {
		let from = Instant::now();
		let end = from.saturating_add(length);
		loop {
			let due = self.start.saturating_add(PACKET_DURATION * self.next as u32);
			tokio::select! {
				biased;
				() = kio::clock::sleep_until(due.min(end)) => {
					if end < due {
						break;
					}
					self.write();
				}
				Some(frame) = self.frames.next() => self.shown.push((
					Instant::now().duration_since(self.start),
					Duration::try_from(frame.timestamp).unwrap(),
				)),
				Some(block) = self.pcm.read() => {
					for (offset, value) in block.data.iter().enumerate().step_by(SAMPLE_RATE as usize / 1000) {
						let position = Duration::from_micros((block.position + offset as u64) * 1_000 / 48);
						self.sounds.push(Sound {
							at: self.pcm.start().saturating_add(position).duration_since(self.start),
							media: (*value != 0.0).then(|| {
								let index = (*value * 1024.0).round() as u32 - 1;
								PACKET_DURATION * index
							}),
						});
					}
				}
			}
		}
		from.duration_since(self.start)..end.duration_since(self.start)
	}

	fn write(&mut self) {
		let index = self.next;
		self.next += 1;
		self.primary.write(packet(index)).unwrap();
		if let (Some(late), Some(secondary)) = (index.checked_sub(self.lag), &mut self.secondary)
			&& !self.missing.contains(&late)
		{
			secondary.write(packet(late)).unwrap();
		}
		if index.is_multiple_of(2) {
			self.pictures.write(picture(index / 2)).unwrap();
		}
	}

	/// Leave only `name` for the player to pick, as a publisher moving everyone to it does.
	fn switch(&mut self, name: &str) {
		let enable = |catalog: &mut moq_mux::catalog::hang::Catalog| {
			for (id, config) in &mut catalog.audio.renditions {
				config.enabled = id == name;
			}
		};
		self.catalog.mutate(enable, None).unwrap();
	}

	fn declare(&mut self, delay: Duration) {
		let raise = |catalog: &mut moq_mux::catalog::hang::Catalog| {
			catalog.audio.renditions.get_mut("secondary").unwrap().delay = Some(delay);
		};
		self.catalog.mutate(raise, None).unwrap();
	}

	fn silent(&self, span: &std::ops::Range<Duration>) -> Duration {
		let silent = |sound: &&Sound| span.contains(&sound.at) && sound.media.is_none();
		Duration::from_millis(self.sounds.iter().filter(silent).count() as u64)
	}

	/// `name` sounds throughout `span`, `lag` behind the live edge, and the picture is with it.
	fn steady(&self, span: std::ops::Range<Duration>, name: &str, lag: Duration) {
		assert_eq!(self.player.stats().audio.unwrap().rendition, name);
		assert!(self.silent(&span).is_zero(), "{:?} silent", self.silent(&span));
		let behind = |at: Duration, media: Duration| at.saturating_sub(media);
		let bounds = lag..=lag + LIVE;
		let mut heard = 0;
		for sound in self.sounds.iter().filter(|sound| span.contains(&sound.at)) {
			let trail = behind(sound.at, sound.media.unwrap());
			assert!(bounds.contains(&trail), "audio {trail:?} behind at {:?}", sound.at);
			heard += 1;
		}
		assert!(heard > 0);
		let mut pictures = 0;
		for &(at, media) in self.shown.iter().filter(|(at, _)| span.contains(at)) {
			let trail = behind(at, media);
			assert!(bounds.contains(&trail), "a picture {trail:?} behind at {at:?}");
			pictures += 1;
		}
		let expected = (span.end - span.start).as_millis() / FRAME_DURATION.as_millis();
		assert!(pictures + 2 >= expected, "{pictures} of {expected} pictures");
	}

	/// Switching to the primary, if not already on it, plays it at the live edge.
	async fn recovers(&mut self) {
		self.switch("primary");
		self.play(secs(2)).await;
		let span = self.play(secs(3)).await;
		self.steady(span, "primary", Duration::ZERO);
		assert!(self.player.clock().delay() < LIVE);
	}

	/// Nothing plays twice, past the stretch window a join may start behind the clock.
	fn forward(&self) {
		let heard: Vec<_> = self.sounds.iter().filter_map(|sound| sound.media).collect();
		let back = heard.windows(2).find(|pair| pair[1] + STRETCH < pair[0]);
		assert_eq!(back, None, "audio replayed");
		assert!(self.shown.windows(2).all(|pair| pair[0].1 < pair[1].1));
	}
}

const fn secs(secs: u64) -> Duration {
	Duration::from_secs(secs)
}

#[tokio::test(start_paused = true)]
async fn a_listed_delay_costs_the_primary_nothing() {
	let mut room = Room::join(Some(LAG), LAG, secs(5)).await;
	room.play(secs(1)).await;
	let span = room.play(secs(5)).await;
	room.steady(span, "primary", Duration::ZERO);
	assert!(room.player.clock().delay() < LIVE);
}

#[tokio::test(start_paused = true)]
async fn switching_into_a_delayed_rendition_and_back_keeps_sync() {
	let mut room = Room::join(Some(LAG), LAG, secs(5)).await;
	room.play(secs(1)).await;
	room.switch("secondary");
	// What already played is waited out rather than played again.
	let into = room.play(LAG + secs(1)).await;
	assert!(room.silent(&into) < LAG + LIVE, "{:?}", room.silent(&into));
	let held = room.play(secs(5)).await;
	room.steady(held, "secondary", LAG);
	room.switch("primary");
	let back = room.play(secs(1)).await;
	assert!(room.silent(&back) < LIVE * 2, "{:?}", room.silent(&back));
	room.play(secs(1)).await;
	let after = room.play(secs(4)).await;
	room.steady(after, "primary", Duration::ZERO);
	assert!(room.player.clock().delay() < LIVE);
	room.forward();
}

/// Off what it declared, or declaring nothing at all.
#[tokio::test(start_paused = true)]
async fn audio_off_its_declared_delay_stays_with_the_picture() {
	let off = Duration::from_millis(300);
	for (declared, lag) in [(Some(LAG), LAG - off), (Some(LAG), LAG + off), (None, LAG)] {
		let mut room = Room::join(declared, lag, secs(5)).await;
		room.play(secs(1)).await;
		room.switch("secondary");
		// An undeclared delay is measured once the audio arrives, and only then does the picture wait.
		room.play(LAG * 2 + secs(3)).await;
		let held = room.play(secs(3)).await;
		room.steady(held, "secondary", lag.max(declared.unwrap_or_default()));
		room.recovers().await;
	}
}

#[tokio::test(start_paused = true)]
async fn a_delay_raised_while_playing_is_taken_up() {
	let mut room = Room::join(Some(secs(3)), LAG, secs(5)).await;
	room.play(secs(1)).await;
	room.switch("secondary");
	room.play(secs(1)).await;
	room.declare(LAG);
	room.play(LAG + secs(1)).await;
	let held = room.play(secs(4)).await;
	room.steady(held, "secondary", LAG);
}

/// Declared only while the switch is still skipping what already played, it holds the picture at once.
#[tokio::test(start_paused = true)]
async fn a_delay_first_declared_mid_switch_holds_the_picture() {
	let mut room = Room::join(None, LAG, secs(5)).await;
	room.play(secs(1)).await;
	room.switch("secondary");
	room.play(secs(1)).await;
	room.declare(LAG);
	room.play(Duration::from_millis(100)).await;
	assert!(room.player.clock().delay() >= LAG, "{:?}", room.player.clock().delay());
	room.play(LAG + secs(1)).await;
	let held = room.play(secs(3)).await;
	room.steady(held, "secondary", LAG);
}

#[tokio::test(start_paused = true)]
async fn a_hole_as_the_delayed_rendition_takes_over_is_all_that_is_lost() {
	let mut room = Room::join(Some(LAG), LAG, secs(5)).await;
	// 400 ms, just after where the switch at 6 s resumes.
	room.missing = 310..330;
	room.play(secs(1)).await;
	room.switch("secondary");
	let into = room.play(LAG + secs(2)).await;
	let lost = PACKET_DURATION * 20;
	assert!(room.silent(&into) < LAG + lost + LIVE, "{:?}", room.silent(&into));
	let held = room.play(secs(3)).await;
	room.steady(held, "secondary", LAG);
}

#[tokio::test(start_paused = true)]
async fn a_delayed_rendition_ending_mid_switch_leaves_the_primary_playable() {
	for after in [Duration::from_millis(40), secs(2), LAG + secs(1)] {
		let mut room = Room::join(Some(LAG), LAG, secs(5)).await;
		room.play(secs(1)).await;
		room.switch("secondary");
		room.play(after).await;
		let _finished = room.secondary.take().unwrap().finish().unwrap();
		room.play(secs(1)).await;
		room.recovers().await;
	}
}

/// A cut-short track fails the whole broadcast while it plays, but not once the player leaves it.
#[tokio::test(start_paused = true)]
async fn a_delayed_rendition_failing_as_the_player_leaves_it_changes_nothing() {
	for after in [Duration::from_millis(40), secs(2), LAG + secs(1)] {
		let mut room = Room::join(Some(LAG), LAG, secs(5)).await;
		room.play(secs(1)).await;
		room.switch("secondary");
		room.play(after).await;
		room.switch("primary");
		room.play(Duration::from_millis(20)).await;
		drop(room.secondary.take());
		room.recovers().await;
		assert_eq!(room.player.failure(), None);
	}
}
