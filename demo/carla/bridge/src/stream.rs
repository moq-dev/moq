//! A stream: the video of one worker broadcast, fed by one or more cameras.
//!
//! Each stream owns a thread, because encoders are thread-confined and the
//! producer's RHI thread must never wait on a conversion or an encode. The
//! stream picks which camera renders: the smallest one covering the largest
//! demanded rendition. Every demanded rendition is scaled on the GPU from that
//! one capture, so SD and HD demand together still render once.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use moq_mux::codec::annexb;
use moq_video::encode::{Backend, Encoder};
use moq_video::frame::vulkan::{self, Device};
use moq_video::{Color, Frame, FrameRate, I420, Size, Surface};
use parking_lot::Mutex;

use crate::protocol::{self, Event, Rendition};
use crate::server::{Output, Sent};
use crate::source::Job;

/// Identifies one worker `Open`: a stream id is only meaningful on the
/// connection that chose it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SessionId {
	pub connection: u64,
	pub id: u32,
}

/// Every rendition is written and labelled BT.709 limited. `Color::infer` would
/// pick BT.601 for the 240p rendition, but its pixels are scaled from the same
/// conversion, so the label follows the conversion rather than the size.
const COLOR: Color = Color::BT709;

#[derive(Clone, Debug)]
pub(crate) struct Session {
	pub key: SessionId,
	pub renditions: Vec<Rendition>,
}

pub(crate) enum Work {
	Open(Session),
	Close(SessionId),
	Frame(Job),
	Demand,
	/// The first camera attached, so a session waiting for its device can open.
	Attached,
	/// A camera's producer failed: fail this session.
	Fail(SessionId, String),
	Shutdown,
}

pub(crate) struct Stream {
	name: String,
	state: Mutex<State>,
	work: mpsc::Sender<Work>,
	thread: Mutex<Option<JoinHandle<()>>>,
}

struct State {
	session: Option<Session>,
	/// Renditions with subscribers, as a mask of session indices.
	demand: u8,
	/// At most one wakeup queued while the encoder thread is busy.
	demand_pending: bool,
	/// Renditions whose next frame must be an IDR.
	resync: u8,
	sources: Vec<Attached>,
	/// The Vulkan device every camera renders on, learned from the first. The
	/// encoders import on it, so a stream cannot open before a camera attaches.
	device: Option<Device>,
	/// Why a camera's producer failed, until another camera attaches. Every
	/// session opened meanwhile fails with it rather than wait on video that
	/// may never come.
	failed: Option<String>,
	/// The camera currently rendering.
	target: Option<u64>,
	/// Bumped whenever the target changes, so pictures submitted before a
	/// camera switch are never encoded after it.
	generation: u64,
	/// The simulation time each rendition last encoded. Every camera captures
	/// on the same tick, so a switch can offer a rendition the same instant
	/// twice; its timestamps must strictly increase.
	latest: Vec<Option<u64>>,
}

struct Attached {
	id: u64,
	size: Size,
	wanted: Arc<AtomicBool>,
}

/// What to encode from one picture.
struct Plan {
	demand: u8,
	session: SessionId,
	renditions: Vec<Planned>,
}

struct Planned {
	index: usize,
	keyframe: bool,
}

impl Stream {
	pub fn spawn(name: String, output: Arc<Output>) -> Result<Arc<Self>> {
		let (work, receiver) = mpsc::channel();
		let stream = Arc::new(Self {
			name,
			state: Mutex::new(State {
				session: None,
				demand: 0,
				demand_pending: false,
				resync: 0,
				sources: Vec::new(),
				device: None,
				failed: None,
				target: None,
				generation: 0,
				latest: Vec::new(),
			}),
			work,
			thread: Mutex::new(None),
		});
		let thread = std::thread::Builder::new()
			.name(format!("carla-bridge:{}", stream.name))
			.spawn({
				let stream = stream.clone();
				move || run(&stream, &output, receiver)
			})
			.context("start the stream thread")?;
		*stream.thread.lock() = Some(thread);
		Ok(stream)
	}

	pub fn name(&self) -> &str {
		&self.name
	}

	pub fn send(&self, work: Work) {
		// Fails only after shutdown, when dropping the work is the right thing:
		// a job hands its slot back as it drops.
		let _ = self.work.send(work);
	}

	pub fn shutdown(&self) {
		self.send(Work::Shutdown);
		if let Some(thread) = self.thread.lock().take() {
			let _ = thread.join();
		}
	}

	pub fn generation(&self) -> u64 {
		self.state.lock().generation
	}

	pub fn attach(&self, id: u64, device: Device, size: Size, wanted: Arc<AtomicBool>) -> Result<()> {
		let mut state = self.state.lock();
		match state.device {
			Some(current) if current != device => {
				bail!(
					"camera renders on {device}, but stream {} encodes on {current}",
					self.name
				)
			}
			Some(_) => {}
			None => {
				state.device = Some(device);
				self.send(Work::Attached);
			}
		}
		state.failed = None;
		state.sources.push(Attached { id, size, wanted });
		state.retarget();
		Ok(())
	}

	fn device(&self) -> Option<Device> {
		self.state.lock().device
	}

	pub fn detach(&self, id: u64) {
		let mut state = self.state.lock();
		let Some(index) = state.sources.iter().position(|source| source.id == id) else {
			return;
		};
		state.sources.remove(index).wanted.store(false, Ordering::Release);
		state.retarget();
		if state.sources.is_empty() {
			self.wake_demand(&mut state);
		}
	}

	/// A camera's producer can no longer feed it: stop wanting its pictures and
	/// fail the open session, so the worker errors instead of waiting on video
	/// that will not come.
	pub fn fail_producer(&self, id: u64, message: &str) {
		self.detach(id);
		let message = format!("camera failed: {message}");
		let key = {
			let mut state = self.state.lock();
			state.failed = Some(message.clone());
			state.session.as_ref().map(|session| session.key)
		};
		if let Some(key) = key {
			self.send(Work::Fail(key, message));
		}
	}

	pub fn open(&self, session: Session) {
		let mut state = self.state.lock();
		state.latest = vec![None; session.renditions.len()];
		state.session = Some(session.clone());
		state.demand = 0;
		state.resync = 0;
		state.retarget();
		if let Some(message) = &state.failed {
			self.send(Work::Fail(session.key, message.clone()));
		} else {
			self.send(Work::Open(session));
		}
	}

	pub fn close(&self, key: SessionId) {
		self.end(key);
		self.send(Work::Close(key));
	}

	/// Stop wanting pictures for a session, keeping its encoders until the
	/// thread sees the matching close.
	fn end(&self, key: SessionId) {
		let mut state = self.state.lock();
		if state.session.as_ref().is_some_and(|session| session.key == key) {
			state.session = None;
			state.demand = 0;
			state.resync = 0;
			state.retarget();
		}
	}

	pub fn demand(&self, key: SessionId, renditions: u8) -> Result<()> {
		let mut state = self.state.lock();
		let count = state.renditions(key)?;
		if u32::from(renditions) >> count != 0 {
			bail!("demand mask {renditions:#b} names renditions beyond {count}");
		}
		if state.demand == renditions {
			return Ok(());
		}
		// A rendition that gains subscribers starts at an IDR; pictures it
		// skipped while idle are not references anything can use.
		state.resync |= renditions & !state.demand;
		state.demand = renditions;
		state.retarget();
		self.wake_demand(&mut state);
		Ok(())
	}

	// Parking or detaching the last camera leaves no next frame to release its encoders.
	fn wake_demand(&self, state: &mut State) {
		if !state.demand_pending {
			state.demand_pending = true;
			self.send(Work::Demand);
		}
	}

	pub fn keyframe(&self, key: SessionId, rendition: u8) -> Result<()> {
		let mut state = self.state.lock();
		let count = state.renditions(key)?;
		if usize::from(rendition) >= count {
			bail!("rendition {rendition} is beyond {count}");
		}
		state.resync |= 1 << rendition;
		Ok(())
	}

	fn resync(&self, key: SessionId, rendition: usize) {
		let mut state = self.state.lock();
		if state.session.as_ref().is_some_and(|session| session.key == key) {
			state.resync |= 1 << rendition;
		}
	}

	fn plan(&self, source: u64, generation: u64, timestamp_us: u64) -> Option<Plan> {
		self.state.lock().plan(source, generation, timestamp_us)
	}
}

impl State {
	// Keep the worker's subscription mask and configs across a detach. The
	// first frame after reattachment reconciles its encoders before encoding.
	fn encoder_demand(&self) -> u8 {
		if self.sources.is_empty() { 0 } else { self.demand }
	}

	fn take_demand(&mut self) -> Option<(SessionId, u8)> {
		self.demand_pending = false;
		Some((self.session.as_ref()?.key, self.encoder_demand()))
	}

	fn renditions(&self, key: SessionId) -> Result<usize> {
		match &self.session {
			Some(session) if session.key == key => Ok(session.renditions.len()),
			_ => bail!("stream {} is not open", key.id),
		}
	}

	/// What to encode from a picture of `source` at `timestamp_us`, taken at
	/// `generation`, or `None` when nothing should: no session, nobody watching,
	/// or a picture from a camera the stream has since switched away from.
	fn plan(&mut self, source: u64, generation: u64, timestamp_us: u64) -> Option<Plan> {
		if self.generation != generation || self.target != Some(source) {
			return None;
		}
		let session = self.session.as_ref()?;
		let mut renditions = Vec::new();
		for index in 0..session.renditions.len() {
			let bit = 1 << index;
			if self.demand & bit == 0 || self.latest[index].is_some_and(|latest| latest >= timestamp_us) {
				continue;
			}
			self.latest[index] = Some(timestamp_us);
			renditions.push(Planned {
				index,
				keyframe: self.resync & bit != 0,
			});
			// Only once planned: a skipped instant leaves the IDR to the next one.
			self.resync &= !bit;
		}
		Some(Plan {
			demand: self.demand,
			session: session.key,
			renditions,
		})
	}

	fn retarget(&mut self) {
		let largest = self.session.as_ref().and_then(|session| {
			session
				.renditions
				.iter()
				.enumerate()
				.filter(|(index, _)| self.demand & (1 << index) != 0)
				.map(|(_, rendition)| Size::new(rendition.width, rendition.height))
				.max_by_key(Size::pixels)
		});
		let target = largest.and_then(|largest| {
			self.sources
				.iter()
				.filter(|source| source.size.width >= largest.width && source.size.height >= largest.height)
				.min_by_key(|source| source.size.pixels())
				.map(|source| source.id)
		});
		if target != self.target {
			self.target = target;
			self.generation += 1;
			// Every rendition restarts from the new camera at an IDR.
			self.resync |= self.demand;
		}
		for source in &self.sources {
			source.wanted.store(Some(source.id) == target, Ordering::Release);
		}
	}
}

fn run(stream: &Arc<Stream>, output: &Output, work: mpsc::Receiver<Work>) {
	let mut encoding: Option<Encoding> = None;
	// A session opened before any camera attached, so before its device is known.
	let mut waiting: Option<Session> = None;
	while let Ok(work) = work.recv() {
		match work {
			Work::Open(session) => {
				encoding = None;
				waiting = None;
				match stream.device() {
					Some(device) => encoding = open(stream, output, session, device),
					None => waiting = Some(session),
				}
			}
			Work::Attached => {
				if let (Some(session), Some(device)) = (waiting.take(), stream.device()) {
					encoding = open(stream, output, session, device);
				}
			}
			Work::Demand => {
				let Some((key, demand)) = stream.state.lock().take_demand() else {
					continue;
				};
				let Some(open) = encoding.as_mut().filter(|open| open.session.key == key) else {
					continue;
				};
				if let Err(err) = open.set_demand(demand) {
					encoding = None;
					fail(stream, output, key, &err);
				}
			}
			Work::Close(key) => {
				if encoding.as_ref().is_some_and(|open| open.session.key == key) {
					encoding = None;
				}
				if waiting.as_ref().is_some_and(|session| session.key == key) {
					waiting = None;
				}
			}
			Work::Frame(job) => {
				if let Err((key, err)) = frame(stream, output, encoding.as_mut(), job) {
					encoding = None;
					fail(stream, output, key, &err);
				}
			}
			Work::Fail(key, message) => {
				if encoding.as_ref().is_some_and(|open| open.session.key == key) {
					encoding = None;
				}
				if waiting.as_ref().is_some_and(|session| session.key == key) {
					waiting = None;
				}
				fail(stream, output, key, &anyhow::anyhow!(message));
			}
			Work::Shutdown => break,
		}
	}
}

/// Send the worker each rendition's parameter sets before it has subscribers.
fn open(stream: &Stream, output: &Output, session: Session, device: Device) -> Option<Encoding> {
	let key = session.key;
	match Encoding::open(session, device) {
		Ok((mut opened, configs)) => {
			// Demand can arrive before the first camera supplies its device.
			let state = stream.state.lock();
			state.renditions(key).ok()?;
			let demand = state.encoder_demand();
			drop(state);
			if let Err(err) = opened.set_demand(demand) {
				fail(stream, output, key, &err);
				return None;
			}
			for (rendition, init) in configs.into_iter().enumerate() {
				output.send(
					key.connection,
					Event::Config {
						id: key.id,
						rendition: rendition as u8,
						init,
					},
				);
			}
			Some(opened)
		}
		Err(err) => {
			fail(stream, output, key, &err);
			None
		}
	}
}

/// Report a stream failure to the worker, which treats it as fatal.
fn fail(stream: &Stream, output: &Output, key: SessionId, err: &anyhow::Error) {
	tracing::error!(stream = stream.name(), err = format!("{err:#}"), "stream failed");
	stream.end(key);
	output.send(
		key.connection,
		Event::Error {
			id: key.id,
			message: format!("{}: {err:#}", stream.name()),
		},
	);
}

fn frame(
	stream: &Stream,
	output: &Output,
	encoding: Option<&mut Encoding>,
	job: Job,
) -> Result<(), (SessionId, anyhow::Error)> {
	let (generation, number, timestamp_us) = (job.generation, job.frame, job.timestamp_us);
	// Publish only a picture an encoder will read: an unread frame never signals
	// completion, which loses its slot. Dropping the job instead returns the
	// slot as skipped, so the producer waits for its own `ready` and reacquires
	// the image before copying into it again.
	let Some(plan) = stream.plan(job.source().id, generation, timestamp_us) else {
		return Ok(());
	};
	let key = plan.session;
	let Some(encoding) = encoding.filter(|open| open.session.key == key) else {
		return Ok(());
	};
	if plan.renditions.is_empty() {
		return Ok(());
	}
	// A queued picture can see new demand before its wakeup reaches us.
	// Finish opening before publishing a slot that must have a GPU reader.
	encoding.set_demand(plan.demand).map_err(|err| (key, err))?;
	let image = job.publish().map_err(|err| (key, err))?;
	encoding
		.encode(stream, output, image, plan, number, timestamp_us)
		.map_err(|err| (key, err))
}

struct Encoding {
	session: Session,
	device: Device,
	encoders: Vec<Option<Encoder>>,
	gate: Gate,
}

/// Keeps each rendition's reference chain whole across packets the worker
/// had no room for. A rendition that loses a packet drops everything after it
/// until the IDR requested at the loss is queued, so the worker never receives
/// a frame whose reference is missing.
#[derive(Default)]
struct Gate {
	broken: u8,
}

impl Gate {
	fn admit(&self, rendition: usize, keyframe: bool) -> bool {
		keyframe || self.broken & (1 << rendition) == 0
	}

	/// Record what became of an admitted packet. True when the rendition just
	/// broke and needs an IDR.
	fn sent(&mut self, rendition: usize, keyframe: bool, sent: &Sent) -> bool {
		let bit = 1 << rendition;
		match sent {
			Sent::Queued => {
				if keyframe {
					self.broken &= !bit;
				}
				false
			}
			Sent::Full => {
				self.broken |= bit;
				true
			}
			Sent::Gone => false,
		}
	}
}

/// Release unwanted sessions first so switching renditions needs no spare GPU slot.
fn reconcile<E>(encoders: &mut [Option<E>], demand: u8, mut open: impl FnMut(usize) -> Result<E>) -> Result<()> {
	for (index, encoder) in encoders.iter_mut().enumerate() {
		if demand & (1 << index) == 0 {
			*encoder = None;
		}
	}
	for (index, encoder) in encoders.iter_mut().enumerate() {
		if demand & (1 << index) != 0 && encoder.is_none() {
			*encoder = Some(open(index)?);
		}
	}
	Ok(())
}

impl Encoding {
	fn open(session: Session, device: Device) -> Result<(Self, Vec<Bytes>)> {
		let mut configs = Vec::with_capacity(session.renditions.len());
		for rendition in &session.renditions {
			let config = config(rendition, device)?;
			configs.push(probe(&config).with_context(|| format!("probe rendition {}", rendition.name))?);
		}
		Ok((
			Self {
				encoders: session.renditions.iter().map(|_| None).collect(),
				session,
				device,
				gate: Gate::default(),
			},
			configs,
		))
	}

	fn set_demand(&mut self, demand: u8) -> Result<()> {
		reconcile(&mut self.encoders, demand, |index| {
			let rendition = &self.session.renditions[index];
			Encoder::new(&config(rendition, self.device)?)
				.with_context(|| format!("open the encoder for {}", rendition.name))
		})
	}

	fn encode(
		&mut self,
		stream: &Stream,
		output: &Output,
		image: vulkan::Frame,
		plan: Plan,
		number: u64,
		timestamp_us: u64,
	) -> Result<()> {
		let key = plan.session;
		let timestamp = moq_net::Timestamp::from_micros(timestamp_us).context("capture timestamp")?;
		// The encoders share one conversion of the capture and each scales it to
		// its rendition on the GPU. The slot's completion is signalled once the
		// last of them has read it, after this frame and its clones drop.
		let frame = Frame::new(timestamp, Surface::Vulkan(image));
		for planned in plan.renditions {
			let encoder = self.encoders[planned.index]
				.as_mut()
				.context("missing demanded encoder")?;
			if planned.keyframe {
				encoder.cut().context("request an IDR")?;
			}
			encoder.encode(&frame).context("encode")?;
			while let Some(packet) = encoder.receive().context("encode")? {
				let keyframe = packet.keyframe;
				if !self.gate.admit(planned.index, keyframe) {
					continue;
				}
				let packet = protocol::Frame {
					id: key.id,
					rendition: planned.index as u8,
					frame: number,
					timestamp_us,
					keyframe,
					payload: packet.payload,
				};
				let sent = output.try_send(key.connection, packet);
				if self.gate.sent(planned.index, keyframe, &sent) {
					tracing::warn!(
						stream = stream.name(),
						frame = number,
						"worker frame queue full; requesting an IDR"
					);
					stream.resync(key, planned.index);
				}
			}
		}
		Ok(())
	}
}

fn config(rendition: &Rendition, device: Device) -> Result<moq_video::encode::Config> {
	let framerate = FrameRate::new(rendition.framerate, 1).context("framerate")?;
	let mut config = moq_video::encode::Config::new(rendition.width, rendition.height, framerate);
	config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(rendition.bitrate));
	config.backend = Backend::Named("nvenc".into());
	config.color = Some(COLOR);
	config.input = Some(device);
	Ok(config)
}

/// The parameter sets `config` produces, from a throwaway session on the same
/// device fed one synthetic mid-gray picture. A separate session so the one
/// that encodes camera pictures only ever receives the cameras' images.
fn probe(config: &moq_video::encode::Config) -> Result<Bytes> {
	let size = config.size();
	let luma = size.width as usize * size.height as usize;
	let gray = I420::new(size, vec![0x80; luma + luma / 2])?;
	let mut encoder = Encoder::new(config)?;
	encoder.encode(&Frame::new(moq_net::Timestamp::from_micros(0)?, Surface::I420(gray)))?;
	encoder.flush()?;
	let mut sets = Vec::new();
	while let Some(packet) = encoder.receive()? {
		for nal in nals(&packet.payload)? {
			if matches!(nal.first().map(|header| header & 0x1f), Some(7 | 8)) {
				sets.push(nal);
			}
		}
	}
	if sets.is_empty() {
		bail!("the encoder emitted no SPS/PPS");
	}
	Ok(annexb::build_prefix(&sets))
}

fn nals(payload: &Bytes) -> Result<Vec<Bytes>> {
	let mut buf = payload.clone();
	let mut iter = annexb::NalIterator::new(&mut buf);
	let mut nals = Vec::new();
	for nal in iter.by_ref() {
		nals.push(nal?);
	}
	nals.extend(iter.flush()?);
	Ok(nals)
}

#[cfg(test)]
mod test;
