//! A backend that records the thread each codec call ran on, so a test can pin
//! where the codec lives rather than take the platform's word for it.
//!
//! Reachable only through a name a [`Scope`] made, never through `Auto` / `Hardware` /
//! `Software`, so it can't be picked by accident or shared between tests.
//!
//! It also holds each frame back by one, like the Media Foundation MFT, so a
//! drain that loses the tail shows up as a missing frame rather than passing.
//! Every bitrate it accepts is logged too, so a test can follow rate control.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::ThreadId;

use super::super::{Backend as Choice, Config, Encoded};
use super::Backend;
use crate::{Error, Frame};

pub(crate) const NAME: &str = "probe";

/// The same probe, refusing cuts: stands in for a backend whose groups fall
/// only on its own interval, so the sink's refusal can be tested without the
/// V4L2 driver that actually behaves that way.
pub(crate) const NO_CUT: &str = "probe-nocut";

/// The same probe with a driver minimum of [`MIN_WIDTH`], so a caller of the
/// selection can be tested on a picture below it without the GPU that has one.
pub(crate) const MINIMUM: &str = "probe-minimum";

/// The narrowest picture [`MINIMUM`] opens.
pub(crate) const MIN_WIDTH: u32 = 128;

/// OpenH264 held back by one access unit, like Media Foundation and MediaCodec:
/// a real bitstream a track can publish, whose last frame only a flush returns.
#[cfg(feature = "openh264")]
pub(crate) const PIPELINED: &str = "probe-pipelined";

/// What happened to the codec, and where. `open` and `drop` are the pair that
/// matters: the Windows backend opens a COM apartment in one and closes it in
/// the other, so they have to land on the same thread.
pub(crate) type Event = (&'static str, ThreadId);

/// Every live [`Scope`]'s state, by the id its backend names carry.
static SCOPES: Mutex<BTreeMap<u64, Arc<State>>> = Mutex::new(BTreeMap::new());

/// Separates a probe's name from the id of its [`Scope`]. No real backend's name has one.
const SEPARATOR: char = '@';

/// The candidate `name` asks for, without the [`Scope`] it is bound to.
pub(super) fn kind(name: &str) -> &str {
	name.split_once(SEPARATOR).map_or(name, |(kind, _)| kind)
}

/// One test's probes: what they did, and the faults they are told to inject.
///
/// `cargo test` runs a binary's tests in one process, so nothing here is shared between
/// them. A probe opens only under a name [`backend`](Self::backend) made, and answers to
/// that scope alone. Declare it before whatever opens a codec: dropping it panics if one
/// is still running.
pub(crate) struct Scope {
	id: u64,
	state: Arc<State>,
}

/// What a [`Scope`] shares with the codecs opened in it.
#[derive(Default)]
struct State {
	script: Mutex<Script>,
	/// Held by [`Scope::hold`] to stall the codec inside [`Probe::encode`].
	gate: Mutex<()>,
	/// Held by `Scope::hold_opens` to stall every codec open.
	open_gate: Mutex<()>,
}

#[derive(Default)]
struct Script {
	log: Vec<Event>,
	/// Every bitrate the probe accepted, in order.
	bitrates: Vec<u64>,
	/// A bitrate the probe refuses once, standing in for a transient codec failure.
	refuse: Option<u64>,
	/// How many of the next opens fail, standing in for a codec that is busy or gone.
	fail_opens: u32,
	/// Whether the next flush fails, standing in for a codec that loses its tail.
	lose_tail: bool,
	/// Fail one input wait after draining the preceding picture.
	#[cfg(feature = "openh264")]
	fail_input: bool,
	/// How many [`Pipelined`] encoders opened.
	#[cfg(all(feature = "openh264", capture))]
	pipelined_opens: u32,
}

impl Scope {
	pub(crate) fn new() -> Self {
		static NEXT: AtomicU64 = AtomicU64::new(0);
		let id = NEXT.fetch_add(1, Ordering::Relaxed);
		let state = Arc::<State>::default();
		SCOPES.lock().unwrap().insert(id, state.clone());
		Self { id, state }
	}

	/// The choice that opens the probe called `name` in this scope.
	pub(crate) fn backend(&self, name: &str) -> Choice {
		Choice::Named(format!("{name}{SEPARATOR}{}", self.id))
	}

	/// Empty the log and hand back what was in it.
	pub(crate) fn take(&self) -> Vec<Event> {
		std::mem::take(&mut self.state.script().log)
	}

	/// Empty the accepted bitrates and hand them back.
	pub(crate) fn bitrates(&self) -> Vec<u64> {
		std::mem::take(&mut self.state.script().bitrates)
	}

	/// Fail the first `set_bitrate` asking for `bitrate`, then accept it again.
	pub(crate) fn refuse_once(&self, bitrate: u64) {
		self.state.script().refuse = Some(bitrate);
	}

	/// Fail the next `count` opens.
	pub(crate) fn fail_opens(&self, count: u32) {
		self.state.script().fail_opens = count;
	}

	/// Fail the next flush, losing the frame held back.
	pub(crate) fn lose_tail(&self) {
		self.state.script().lose_tail = true;
	}

	/// Fail the next [`Pipelined`] encode's wait for input.
	#[cfg(feature = "openh264")]
	pub(crate) fn fail_input(&self) {
		self.state.script().fail_input = true;
	}

	/// How many [`Pipelined`] encoders opened, so a test can tell a rendition took a frame that
	/// opens one: the codec thread opens it, which no await on the test's side waits for.
	#[cfg(all(feature = "openh264", capture))]
	pub(crate) fn pipelined_opens(&self) -> u32 {
		self.state.script().pipelined_opens
	}

	/// Stall the next encode until the returned guard drops.
	///
	/// Lets a test pin the codec mid-call, so a cancellation lands while the request
	/// is genuinely in flight rather than racing the encode thread for it.
	pub(crate) fn hold(&self) -> MutexGuard<'_, ()> {
		self.state.gate.lock().unwrap()
	}

	/// Stall every open until the returned guard drops, standing in for a hardware encoder that
	/// takes longer than a frame to open, while the encoders already open keep encoding.
	#[cfg(all(feature = "openh264", capture))]
	pub(crate) fn hold_opens(&self) -> MutexGuard<'_, ()> {
		self.state.open_gate.lock().unwrap()
	}
}

impl Drop for Scope {
	fn drop(&mut self) {
		SCOPES.lock().unwrap().remove(&self.id);
		// Each codec holds the state until its thread has dropped it.
		let codecs = Arc::strong_count(&self.state) - 1;
		if !std::thread::panicking() {
			assert_eq!(codecs, 0, "a codec outlived its probe scope");
		}
	}
}

impl State {
	/// The scope `config` names its probe in.
	fn of(config: &Config) -> Result<Arc<Self>, Error> {
		let id = match &config.backend {
			Choice::Named(name) => name.split_once(SEPARATOR).and_then(|(_, id)| id.parse::<u64>().ok()),
			_ => None,
		};
		id.and_then(|id| SCOPES.lock().unwrap().get(&id).cloned())
			.ok_or_else(|| Error::Unsupported("a probe opens only in a live probe::Scope".into()))
	}

	/// A failing test may poison a lock its codec still needs to tear down.
	fn script(&self) -> MutexGuard<'_, Script> {
		self.script.lock().unwrap_or_else(|err| err.into_inner())
	}

	fn record(&self, what: &'static str) {
		self.script().log.push((what, std::thread::current().id()));
	}

	/// Wait out `Scope::hold_opens`.
	fn gate_open(&self) {
		drop(self.open_gate.lock().unwrap_or_else(|err| err.into_inner()));
	}

	/// Record an open, failing it while [`Scope::fail_opens`] has any left.
	fn open(&self) -> Result<(), Error> {
		self.gate_open();
		self.record("open");
		let mut script = self.script();
		if script.fail_opens == 0 {
			return Ok(());
		}
		script.fail_opens -= 1;
		Err(Error::Unsupported("probe open refused".into()))
	}

	/// Fail the flush [`Scope::lose_tail`] asked for.
	fn flush(&self) -> Result<(), Error> {
		match std::mem::take(&mut self.script().lose_tail) {
			true => Err(Error::codec(anyhow::anyhow!("the probe lost its tail"))),
			false => Ok(()),
		}
	}
}

pub(crate) struct Probe {
	state: Arc<State>,
	/// The frame held back by one.
	held: Option<Encoded>,
	ready: VecDeque<Encoded>,
	cuts: bool,
}

impl Probe {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		Self::open_with(config, true)
	}

	pub(crate) fn open_no_cut(config: &Config) -> Result<Box<dyn Backend>, Error> {
		Self::open_with(config, false)
	}

	fn open_with(config: &Config, cuts: bool) -> Result<Box<dyn Backend>, Error> {
		let state = State::of(config)?;
		state.open()?;
		Ok(Box::new(Self {
			state,
			held: None,
			ready: VecDeque::new(),
			cuts,
		}))
	}
}

impl Backend for Probe {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		// Uncontended unless a test is holding the codec here on purpose.
		drop(self.state.gate.lock().unwrap_or_else(|err| err.into_inner()));
		self.state.record("encode");
		// Recorded as its own event so a test can see the cut reach the codec on
		// the frame it was meant for.
		if cut {
			self.state.record("cut");
		}
		// The payload is the frame's timestamp, so a test can tell which frame a
		// packet came from independently of what it's stamped with. It rides in an
		// H.264 filler NAL, which a publisher parses and never emits as a frame, so a
		// test can publish what the probe encodes without a real codec.
		let mut payload = vec![0, 0, 0, 1, 0x0c];
		payload.extend_from_slice(frame.timestamp.as_micros()?.to_string().as_bytes());
		let payload = bytes::Bytes::from(payload);
		let previous = self.held.replace(Encoded::new(frame.timestamp, payload, cut));
		self.ready.extend(previous);
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.state.record("flush");
		self.state.flush()?;
		self.ready.extend(self.held.take());
		Ok(())
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		self.state.record("set_bitrate");
		let mut script = self.state.script();
		if script.refuse == Some(bitrate) {
			script.refuse = None;
			return Err(Error::codec(anyhow::anyhow!("probe refused {bitrate} bps")));
		}
		script.bitrates.push(bitrate);
		Ok(())
	}

	fn can_cut(&self) -> bool {
		self.cuts
	}

	fn name(&self) -> &'static str {
		match self.cuts {
			true => NAME,
			false => NO_CUT,
		}
	}
}

#[cfg(feature = "openh264")]
pub(crate) struct Pipelined {
	state: Arc<State>,
	inner: Box<dyn Backend>,
	/// The access unit held back by one.
	held: Option<Encoded>,
	ready: VecDeque<Encoded>,
}

#[cfg(feature = "openh264")]
impl Pipelined {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		let state = State::of(config)?;
		state.gate_open();
		let inner = super::openh264::Openh264::open(config)?;
		#[cfg(capture)]
		{
			state.script().pipelined_opens += 1;
		}
		Ok(Box::new(Self {
			state,
			inner,
			held: None,
			ready: VecDeque::new(),
		}))
	}

	/// Hold back the newest access unit the codec readied, releasing the one before it.
	fn hold(&mut self) -> Result<(), Error> {
		while let Some(encoded) = self.inner.receive()? {
			self.ready.extend(self.held.replace(encoded));
		}
		Ok(())
	}
}

#[cfg(feature = "openh264")]
impl Backend for Pipelined {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		if std::mem::take(&mut self.state.script().fail_input) {
			self.ready.extend(self.held.take());
			return Err(Error::codec(anyhow::anyhow!("the probe timed out waiting for input")));
		}
		self.inner.encode(frame, cut)?;
		self.hold()
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.state.flush()?;
		self.inner.flush()?;
		self.hold()?;
		self.ready.extend(self.held.take());
		Ok(())
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		self.inner.set_bitrate(bitrate)
	}

	fn can_cut(&self) -> bool {
		self.inner.can_cut()
	}

	fn name(&self) -> &'static str {
		PIPELINED
	}

	fn applied(&self) -> super::super::Applied {
		self.inner.applied()
	}
}

impl Drop for Probe {
	fn drop(&mut self) {
		self.state.record("drop");
	}
}
