//! Causal device fades. A transition can interrupt another one mid-callback.

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Source {
	Media,
	Quiet,
	Comfort,
}

#[derive(Clone, Copy, Default)]
struct Edge {
	value: f32,
	slope: f32,
}

impl Edge {
	fn at(self, elapsed: usize, length: usize) -> f32 {
		// Holding just the last sample clicks even at a tone's zero crossing.
		// Continue its slope briefly, damping it faster for steep waveforms
		// so extrapolation cannot grow with the rate or the ramp length.
		let t = elapsed as f32;
		let decay = 1. + (t - 1.) * (6. / length as f32 + self.slope.abs());
		self.value + self.slope * t / (decay * decay)
	}
}

pub(crate) struct Fade {
	source: Source,
	last: Vec<Edge>,
	from: Vec<Edge>,
	length: usize,
	left: usize,
}

impl Fade {
	pub(crate) fn new(rate: u32, channels: usize) -> Self {
		Self {
			source: Source::Quiet,
			last: vec![Edge::default(); channels],
			from: vec![Edge::default(); channels],
			length: length(rate),
			left: 0,
		}
	}

	pub(super) fn cut(&mut self) {
		self.from.copy_from_slice(&self.last);
		self.left = self.length;
	}

	pub(super) fn reset(&mut self) {
		self.source = Source::Quiet;
		self.last.fill(Edge::default());
		self.left = 0;
	}

	pub(super) fn render(&mut self, source: Source, samples: &mut [f32]) {
		if samples.is_empty() {
			return;
		}
		if self.source != source {
			self.cut();
			self.source = source;
		}
		let channels = self.last.len();
		for frame in samples.chunks_exact_mut(channels).take(self.left) {
			self.left -= 1;
			let weight = weight(self.left, self.length);
			for (sample, old) in frame.iter_mut().zip(&self.from) {
				*sample += (old.at(self.length - self.left, self.length) - *sample) * weight;
			}
		}
		let mut frames = samples.rchunks_exact(channels);
		let last = frames.next().expect("whole frames");
		let previous = frames.next();
		for (i, edge) in self.last.iter_mut().enumerate() {
			edge.slope = last[i] - previous.map_or(edge.value, |p| p[i]);
			edge.value = last[i];
		}
	}

	pub(crate) fn remove(&self, tail: &mut [f32], gain: f32) {
		for (i, frame) in tail.chunks_exact_mut(self.last.len()).enumerate() {
			let scale = gain * weight(self.length - i - 1, self.length);
			for (sample, last) in frame.iter_mut().zip(&self.last) {
				*sample += last.at(i + 1, self.length) * scale;
			}
		}
	}
}

// Match the mixer's 3 ms gain ramp, with zero slope at both ends.
pub(crate) fn length(rate: u32) -> usize {
	(rate as usize * 3).div_ceil(1000)
}

fn weight(left: usize, length: usize) -> f32 {
	let x = left as f32 / length as f32;
	x * x * (3. - 2. * x)
}
