//! Convert the release clock's runs to MoQ frames and delivery metadata.
#![expect(
	clippy::disallowed_types,
	reason = "kodecs-mpegts accepts std::time::Instant at this adapter boundary"
)]

use super::{error::engine, instant::Bridge};
use crate::{container::Frame, jitter::Delivered};
use kio::clock::Instant;
use kodecs_mpegts::{
	Pid,
	release_clock::{self, Input},
};

#[derive(Default)]
pub(super) struct Clock {
	pub(super) inner: release_clock::Clock<Delivered>,
	bridge: Bridge,
}
pub(super) struct Timed {
	pub frame: Frame,
	pub arrived: Instant,
	pub read: Instant,
	pub restart: u64,
	pub after_loss: bool,
	/// What the upstream delivery said of the object this run opens, if it opens one.
	pub delivered: crate::jitter::Delivered,
	pub provisional: bool,
	/// The PID of the PCR that opens the run, or before any, the one the tables name.
	pub pcr_pid: Option<u16>,
}

impl Clock {
	/// A fresh clock for the next source. It keeps the bridge, since what the source already
	/// delivered arrived before the switch and must not read as arriving at it.
	pub(super) fn renewed(&self) -> Self {
		Self {
			inner: Default::default(),
			bridge: self.bridge,
		}
	}
	pub(super) fn held(&self) -> impl Iterator<Item = (Option<moq_net::Timestamp>, &[u8])> {
		self.inner.held().map(|(time, bytes)| {
			(
				time.and_then(|d| moq_net::Timestamp::from_micros(d.as_micros() as u64).ok()),
				bytes,
			)
		})
	}
	pub(super) fn declare(&mut self, pid: Option<u16>, program: Option<u16>) -> crate::Result<()> {
		self.inner
			.declare(pid.map(Pid::new).transpose().map_err(engine)?, program)
			.map_err(engine)?;
		Ok(())
	}
	pub(super) fn push(
		&mut self,
		frame: Frame,
		arrived: Instant,
		after_loss: bool,
		delivered: crate::jitter::Delivered,
	) -> crate::Result<()> {
		let mut input = Input::new(frame.payload, self.bridge.to_std(arrived), delivered);
		input.read = self.bridge.to_std(kio::clock::now());
		input.keyframe = frame.keyframe;
		input.after_loss = after_loss;
		self.inner.push(input).map_err(engine)?;
		Ok(())
	}
	pub(super) fn to_kio(&self, at: std::time::Instant) -> Instant {
		self.bridge.to_kio(at)
	}
	pub(super) fn next(&mut self, immediate: bool) -> crate::Result<Option<Timed>> {
		let Some(item) = self.inner.next(immediate).map_err(engine)? else {
			return Ok(None);
		};
		let timestamp = moq_net::Timestamp::from_micros(item.timestamp.as_micros() as u64)?;
		Ok(Some(Timed {
			frame: Frame::new(timestamp, item.payload).with_keyframe(item.keyframe),
			arrived: self.bridge.to_kio(item.arrived),
			read: self.bridge.to_kio(item.read),
			restart: item.restart,
			after_loss: item.after_loss,
			delivered: item.attached.unwrap_or_default(),
			provisional: item.provisional,
			pcr_pid: item.pcr_pid.map(Pid::as_u16),
		}))
	}
}

#[cfg(test)]
mod test;
