/// Writes bits most significant first, padding the last byte with zeros.
#[derive(Default)]
pub struct BitWriter {
	pub(super) bytes: Vec<u8>,
	/// Bits used in the last byte; 0 when the next write starts a new one.
	used: u8,
}

impl BitWriter {
	/// Write the low `n` bits (n <= 32) of `value`, MSB-first.
	pub(super) fn write(&mut self, n: u8, value: u32) {
		for i in (0..n).rev() {
			if self.used == 0 {
				self.bytes.push(0);
			}
			let bit = ((value >> i) & 1) as u8;
			*self.bytes.last_mut().expect("pushed above") |= bit << (7 - self.used);
			self.used = (self.used + 1) % 8;
		}
	}

	/// Pad the last byte with zeros.
	pub(super) fn align(&mut self) {
		self.used = 0;
	}

	/// Append one bit.
	pub fn push(&mut self, bit: bool) {
		self.write(1, bit.into());
	}

	/// Return the encoded bytes.
	pub fn finish(self) -> Vec<u8> {
		self.bytes
	}
}
