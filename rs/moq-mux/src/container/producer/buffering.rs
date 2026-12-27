use super::Frame;

/// The track's buffering policy and reusable storage. Only an open group can hold frames.
#[derive(Default)]
pub(super) struct Buffering {
	pub(super) duration: std::time::Duration,
	spare: Vec<Frame>,
}

impl Buffering {
	pub(super) fn take(&mut self) -> Vec<Frame> {
		std::mem::take(&mut self.spare)
	}

	pub(super) fn recycle(&mut self, mut buffer: Vec<Frame>) {
		buffer.clear();
		self.spare = buffer;
	}
}
