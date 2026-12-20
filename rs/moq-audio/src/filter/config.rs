use super::{Key, check_db, check_time};
use crate::Error;
use std::time::Duration;

/// Silences a source while it is below a level, such as a microphone between sentences.
///
/// Opens once the level rises past [`open_db`](Self::open_db), and closes
/// [`hold`](Self::hold) after it last fell below [`close_db`](Self::close_db).
/// The gap between the two keeps a level hovering at the threshold from
/// chattering.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Gate {
	/// The level that opens the gate, in dBFS.
	pub open_db: f32,
	/// The level the gate closes below, in dBFS. At most [`open_db`](Self::open_db).
	pub close_db: f32,
	/// How long opening fades in.
	pub attack: Duration,
	/// How long the level must stay below [`close_db`](Self::close_db) before the gate closes.
	pub hold: Duration,
	/// How long closing fades out.
	pub release: Duration,
}

/// Tuned for speech into a desk microphone.
impl Default for Gate {
	fn default() -> Self {
		Self {
			open_db: -26.0,
			close_db: -32.0,
			attack: Duration::from_millis(25),
			hold: Duration::from_millis(200),
			release: Duration::from_millis(150),
		}
	}
}

impl Gate {
	pub(super) fn validate(&self) -> Result<(), Error> {
		check_db("gate open level", self.open_db, -120.0..=0.0)?;
		check_db(
			"gate close level",
			self.close_db,
			-120.0..=self.open_db.clamp(-120.0, 0.0),
		)?;
		check_time("gate attack", self.attack)?;
		check_time("gate hold", self.hold)?;
		check_time("gate release", self.release)
	}
}

/// Evens out a source by turning down what goes over a threshold.
///
/// Above [`threshold_db`](Self::threshold_db), every [`ratio`](Self::ratio) dB
/// in comes out as 1 dB. [`makeup_db`](Self::makeup_db) then raises the whole
/// source, which is how the chain fixes a quiet source's level.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Compressor {
	/// The level compression starts at, in dBFS.
	pub threshold_db: f32,
	/// dB in per dB out above the threshold, at least `1.0`.
	pub ratio: f32,
	/// How fast it turns down a level that crosses the threshold.
	pub attack: Duration,
	/// How fast it lets go once the level falls back.
	pub release: Duration,
	/// Gain added after compression, in dB.
	pub makeup_db: f32,
}

/// A gentle voice compressor.
impl Default for Compressor {
	fn default() -> Self {
		Self {
			threshold_db: -18.0,
			ratio: 4.0,
			attack: Duration::from_millis(6),
			release: Duration::from_millis(60),
			makeup_db: 0.0,
		}
	}
}

/// The most a compressor's makeup gain or a duck's depth may be.
const MAX_GAIN_DB: f32 = 60.0;

/// The steepest ratio, which already compresses like a limiter.
const MAX_RATIO: f32 = 100.0;

impl Compressor {
	pub(super) fn validate(&self) -> Result<(), Error> {
		check_db("compressor threshold", self.threshold_db, -120.0..=0.0)?;
		check_db("compressor makeup", self.makeup_db, -MAX_GAIN_DB..=MAX_GAIN_DB)?;
		if !(1.0..=MAX_RATIO).contains(&self.ratio) {
			return Err(Error::Unsupported(format!(
				"compressor ratio {} is outside 1..={MAX_RATIO}",
				self.ratio
			)));
		}
		check_time("compressor attack", self.attack)?;
		check_time("compressor release", self.release)
	}
}

/// Never lets a source past a ceiling.
///
/// Looks 5 ms ahead, so it turns down before a peak rather than clipping it:
/// no sample leaves above [`threshold_db`](Self::threshold_db), at the cost of
/// delaying the source by that much.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Limiter {
	/// The ceiling, in dBFS.
	pub threshold_db: f32,
	/// How fast the gain recovers after a peak.
	pub release: Duration,
}

/// Just under full scale, leaving room for an encoder's overshoot.
impl Default for Limiter {
	fn default() -> Self {
		Self {
			threshold_db: -1.0,
			release: Duration::from_millis(60),
		}
	}
}

impl Limiter {
	pub(super) fn validate(&self) -> Result<(), Error> {
		check_db("limiter threshold", self.threshold_db, -60.0..=0.0)?;
		check_time("limiter release", self.release)
	}
}

/// Turns a source down while another one is active, such as music under a microphone.
///
/// Listens to the other chain's [`Key`]: while its level is above
/// [`threshold_db`](Self::threshold_db), this source fades down by
/// [`depth_db`](Self::depth_db), and it fades back once the key falls quiet.
/// The key is the other chain's output, so put a [`Gate`] there to keep room
/// noise from ducking. A muted bus strip does not quiet a key: the chain runs
/// before the bus.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Duck {
	/// The chain to listen to.
	pub key: Key,
	/// The key level that counts as active, in dBFS.
	pub threshold_db: f32,
	/// How far this source goes down while the key is active, in dB.
	pub depth_db: f32,
	/// How fast it goes down.
	pub attack: Duration,
	/// How fast it comes back up.
	pub release: Duration,
}

impl Duck {
	/// Duck under `key` with settings for music under speech.
	pub fn new(key: Key) -> Self {
		Self {
			key,
			threshold_db: -40.0,
			depth_db: 15.0,
			attack: Duration::from_millis(50),
			release: Duration::from_millis(500),
		}
	}

	pub(super) fn validate(&self) -> Result<(), Error> {
		check_db("duck threshold", self.threshold_db, -120.0..=0.0)?;
		check_db("duck depth", self.depth_db, 0.0..=MAX_GAIN_DB)?;
		check_time("duck attack", self.attack)?;
		check_time("duck release", self.release)
	}
}

/// Ducks compare by settings and by which chain they listen to.
impl PartialEq for Duck {
	fn eq(&self, other: &Self) -> bool {
		self.key.is(&other.key)
			&& self.threshold_db == other.threshold_db
			&& self.depth_db == other.depth_db
			&& self.attack == other.attack
			&& self.release == other.release
	}
}

/// Removes background noise, such as fans, hum, hiss, and traffic.
///
/// Runs WebRTC's statistical suppressor, which takes steady noise like a
/// preamp's hiss down by about 21 dB, then RNNoise's neural network, which
/// takes the rumble of a fan or a road down by 40 and cleans what is left from
/// under speech. Both run at 48 kHz: a source at another rate is resampled on
/// the way in and back on the way out. Delays the source by 20 ms; a source
/// whose blocks are not 10 ms at 48 kHz waits up to another block and 20 ms
/// more while its first blocks arrive. Clips at full scale.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Suppress {}
