//! Linux Vulkan Video encoding of an external RGBA/BGRA source on RADV.

mod codec;
mod convert;
mod device;
mod import;
mod resources;
mod session;

use std::collections::VecDeque;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::sync::Arc;

use ash::vk;
use moq_net::Timestamp;

use crate::encode::{Applied, Config, Encoded, Preset};
use crate::gpu::record as gpu;
use crate::{Error, Frame, Surface};

use self::codec::{Order, Rate};
use self::convert::{Bindings, Pipeline};
use self::device::Device;
#[cfg(test)]
pub(crate) use self::device::lose;
use self::import::Import;
use self::resources::{Buffer, Command, Image};
use self::session::{Picture, Session};

pub(super) const NAME: &str = "vulkan";

// `receive` waits for the job `encode` just submitted, so a caller draining
// after each frame never queues a second.
const DEPTH: usize = 1;

pub(super) struct Encoder {
	// Drop drains the jobs before the pipeline and session release GPU state.
	jobs: Vec<Job>,
	pending: VecDeque<usize>,
	ready: VecDeque<Encoded>,
	pipeline: Pipeline,
	session: Session,
	stream: Stream,
	desired: Rate,
	gpu: gpu::Session,
}

impl Encoder {
	pub(super) fn open(config: &Config) -> Result<Box<dyn super::Backend>, Error> {
		if config.codec == crate::encode::Codec::Av1 {
			return Err(super::refuse_codec(NAME, config.codec));
		}
		let input = config
			.input
			.ok_or_else(|| unsupported("set encode::Config::input to the producer's Vulkan device"))?;
		if let Some(path) = config.device.render() {
			let node = std::fs::metadata(path).map_err(|e| Error::codec(anyhow::anyhow!("{}: {e}", path.display())))?;
			if !node.file_type().is_char_device() || input.render_node != Some(node.rdev()) {
				return Err(unsupported(format!("the external image is not on {}", path.display())));
			}
		}
		let device = Device::get(input, codec::operation(config.codec))?;
		let session = Session::new(device, config)?;
		let pipeline = Pipeline::new(&session.device, config.size(), session.coded, config.resolved_color())?;
		let desired = Rate {
			bitrate: config.resolved_bitrate().as_bps(),
			fps: config.framerate,
			gop: config.keyframe_interval(),
			qp: session.qp,
		};
		let jobs = (0..DEPTH)
			.map(|_| Job::new(&session, &pipeline))
			.collect::<Result<_, _>>()?;
		let gpu = session.device.gpu.clone().session(gpu::Role::Encoder);
		Ok(Box::new(Self {
			gpu,
			jobs,
			pending: VecDeque::with_capacity(DEPTH),
			ready: VecDeque::new(),
			pipeline,
			session,
			stream: Stream::Unstarted,
			desired,
		}))
	}

	/// Wait for the oldest submitted job and read it.
	fn read(&mut self) -> Result<Option<Encoded>, Error> {
		self.stream.active()?;
		let Some(index) = self.pending.pop_front() else {
			return Ok(None);
		};
		let result = self.jobs[index].read(&self.session.headers).map(Some);
		if result.is_ok() {
			self.gpu.worked();
		} else {
			// Later P-pictures may reference this failed reconstruction.
			self.stream = Stream::Failed;
			self.ready.clear();
		}
		result
	}
}

#[derive(Clone, Copy)]
enum Stream {
	Unstarted,
	Active { last: Order, rate: Rate },
	Failed,
}

impl Stream {
	fn active(self) -> Result<Option<(Order, Rate)>, Error> {
		match self {
			Self::Unstarted => Ok(None),
			Self::Active { last, rate } => Ok(Some((last, rate))),
			Self::Failed => Err(Error::codec(anyhow::anyhow!(
				"Vulkan Video output failed; reopen the encoder"
			))),
		}
	}
}

impl super::Backend for Encoder {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		let active = self.stream.active()?;
		let Surface::Vulkan(source) = &frame.surface else {
			return Err(unsupported("this encoder requires an external Vulkan image"));
		};
		if self.pending.len() == DEPTH
			&& let Some(oldest) = self.read()?
		{
			self.ready.push_back(oldest);
		}
		let index = self
			.jobs
			.iter()
			.position(|job| !matches!(job.phase, Phase::Encoded { .. }))
			.expect("at least one job was drained");
		let job = &mut self.jobs[index];
		job.wait()?;
		let current = match active.map(|(last, _)| last) {
			None => Order {
				number: 0,
				idr: 0,
				slot: 0,
			},
			Some(last) if cut || last.number >= self.desired.gop - 1 || last.number == 65_535 => Order {
				number: 0,
				idr: last.idr.wrapping_add(1),
				slot: last.slot ^ 1,
			},
			Some(last) => Order {
				number: last.number + 1,
				slot: last.slot ^ 1,
				..last
			},
		};
		let keyframe = current.number == 0;
		let reference = active.map(|(last, _)| last).filter(|_| !keyframe);
		let import = Import::get(&self.session.device, source)?;
		let api = &self.session.device.raw;
		let value = job
			.timeline_value
			.checked_add(1)
			.ok_or_else(|| unsupported("conversion timeline exhausted"))?;
		// SAFETY: this job's previous commands are drained. The input frame
		// keeps its import live until the last read has been queued.
		unsafe {
			job.compute.record(|command| {
				self.pipeline.record(
					command,
					&job.bindings,
					&import.image,
					&job.packed,
					&job.input,
					job.timeline_value != 0,
				);
			})?;
			job.video.record(|command| {
				current.encode(
					reference,
					Picture {
						session: &self.session,
						command,
						input: &job.input,
						output: &job.output,
						query: job.query,
						applied: active.map(|(_, rate)| rate),
						desired: self.desired,
					},
				);
			})?;
			check("reset encode fence", api.reset_fences(&[job.fence]))?;
			self.session.device.compute.submit(
				&self.session.device,
				job.compute.raw,
				None,
				Some((job.timeline, value)),
				vk::Fence::null(),
			)?;
			job.timeline_value = value;
			job.phase = Phase::Converted;
			self.session.device.video.submit(
				&self.session.device,
				job.video.raw,
				Some((job.timeline, value)),
				None,
				job.fence,
			)?;
		}
		job.phase = Phase::Encoded {
			timestamp: frame.timestamp,
			keyframe,
		};
		self.pending.push_back(index);
		self.stream = Stream::Active {
			last: current,
			rate: self.desired,
		};
		Ok(())
	}

	// Blocks on the picture `encode` just submitted, so its packet comes out
	// with it, as the confirmed low-latency preset claims.
	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		if let Some(encoded) = self.ready.pop_front() {
			return Ok(Some(encoded));
		}
		self.read()
	}

	fn flush(&mut self) -> Result<(), Error> {
		while let Some(encoded) = self.read()? {
			self.ready.push_back(encoded);
		}
		Ok(())
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		if bitrate == 0 || bitrate > self.session.max_bitrate {
			return Err(unsupported(format!(
				"this session takes nonzero bitrates up to {} bps, the lower of RADV's and its codec level's limits",
				self.session.max_bitrate
			)));
		}
		self.desired.bitrate = bitrate;
		Ok(())
	}

	fn can_cut(&self) -> bool {
		true
	}

	fn name(&self) -> &'static str {
		NAME
	}

	fn parameter_sets(&self) -> Option<bytes::Bytes> {
		Some(self.session.headers.clone())
	}

	fn applied(&self) -> Applied {
		Applied::new(Preset::LowLatency, "low-latency tuning, CBR, 3-frame VBV, no B-frames")
	}
}

enum Phase {
	Idle,
	Converted,
	Encoded { timestamp: Timestamp, keyframe: bool },
}

struct Job {
	device: Arc<Device>,
	compute: Command,
	video: Command,
	input: Image,
	output: Buffer,
	packed: Buffer,
	bindings: Bindings,
	timeline: vk::Semaphore,
	timeline_value: u64,
	fence: vk::Fence,
	query: vk::QueryPool,
	phase: Phase,
}

impl Job {
	fn new(session: &Session, pipeline: &Pipeline) -> Result<Self, Error> {
		let device = &session.device;
		let pixels = u64::from(session.coded.width) * u64::from(session.coded.height);
		let packed = Buffer::new(
			device,
			&vk::BufferCreateInfo::default()
				.size(pixels * 3 / 2)
				.usage(vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC),
			vk::MemoryPropertyFlags::DEVICE_LOCAL,
		)?;
		let mut job = Self {
			device: device.clone(),
			compute: Command::new(device, device.compute.family)?,
			video: Command::new(device, device.video.family)?,
			input: session.input()?,
			output: session.bitstream()?,
			packed,
			bindings: pipeline.bindings()?,
			query: vk::QueryPool::null(),
			timeline: vk::Semaphore::null(),
			fence: vk::Fence::null(),
			timeline_value: 0,
			phase: Phase::Idle,
		};
		let mut timeline = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
		// SAFETY: the device enabled timeline semaphores, and the job owns these objects.
		unsafe {
			job.timeline = check(
				"create conversion semaphore",
				device
					.raw
					.create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut timeline), None),
			)?;
			job.fence = check(
				"create encode fence",
				device.raw.create_fence(&vk::FenceCreateInfo::default(), None),
			)?;
		}
		job.query = session.query()?;
		Ok(job)
	}

	fn wait(&mut self) -> Result<(), Error> {
		let api = &self.device.raw;
		// SAFETY: the phase is updated only after the relevant submit succeeds.
		unsafe {
			match self.phase {
				Phase::Idle => {}
				Phase::Converted => {
					let info = vk::SemaphoreWaitInfo::default()
						.semaphores(std::slice::from_ref(&self.timeline))
						.values(std::slice::from_ref(&self.timeline_value));
					self.device
						.check("wait for conversion", api.wait_semaphores(&info, u64::MAX))?;
				}
				Phase::Encoded { .. } => {
					self.device
						.check("wait for encode", api.wait_for_fences(&[self.fence], true, u64::MAX))?;
				}
			}
		}
		self.phase = Phase::Idle;
		Ok(())
	}

	fn read(&mut self, headers: &[u8]) -> Result<Encoded, Error> {
		let Phase::Encoded { timestamp, keyframe } = self.phase else {
			unreachable!("read only submitted jobs");
		};
		self.wait()?;
		let mut results = [[0u32; 3]];
		// SAFETY: the fence finished the query and made the bitstream visible to
		// the host. The query writes offset, length and status in that order.
		unsafe {
			self.device.check(
				"read encode feedback",
				self.device.raw.get_query_pool_results(
					self.query,
					0,
					&mut results,
					vk::QueryResultFlags::WITH_STATUS_KHR,
				),
			)?;
			let [[offset, size, status]] = results;
			if status as i32 != vk::QueryResultStatusKHR::COMPLETE.as_raw() {
				return Err(Error::codec(anyhow::anyhow!(
					"Vulkan encode query status {}",
					status as i32
				)));
			}
			let mut payload = Vec::with_capacity(headers.len() + size as usize);
			if keyframe {
				payload.extend_from_slice(headers);
			}
			self.output.append(&mut payload, u64::from(offset), u64::from(size))?;
			Ok(Encoded::new(timestamp, payload.into(), keyframe))
		}
	}
}

impl Drop for Job {
	fn drop(&mut self) {
		if let Err(error) = self.wait() {
			tracing::warn!(%error, "Vulkan encode did not drain");
			self.device.compute.wait_idle(&self.device);
			self.device.video.wait_idle(&self.device);
		}
		// SAFETY: this slot's GPU work has finished.
		unsafe {
			let api = &self.device.raw;
			api.destroy_query_pool(self.query, None);
			api.destroy_fence(self.fence, None);
			api.destroy_semaphore(self.timeline, None);
		}
	}
}

fn unsupported(message: impl std::fmt::Display) -> Error {
	Error::Unsupported(format!("Vulkan Video: {message}"))
}

fn vk_error(operation: &str, error: vk::Result) -> Error {
	Error::codec(anyhow::anyhow!("Vulkan Video {operation}: {error}"))
}

fn check<T>(operation: &str, result: Result<T, vk::Result>) -> Result<T, Error> {
	result.map_err(|error| vk_error(operation, error))
}
