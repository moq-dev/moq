//! RIFF WAVE (`.wav`): the 48 kHz PCM `import raw --audio-file` paces into the encoder and
//! `play --output-audio` writes what it plays to.

use anyhow::Context;
use std::io::{Read, Seek, Write};

/// The one rate read and written: what Opus runs at, so nothing resamples.
pub const SAMPLE_RATE: u32 = 48_000;

const FORMAT_PCM: u16 = 1;
const FORMAT_FLOAT: u16 = 3;
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// The largest `fmt ` chunk read: the extensible form is 40 bytes.
const MAX_FMT: u32 = 64;
/// A data size streaming writers put when they could not seek back to fill it in.
const UNKNOWN_SIZE: u32 = u32::MAX;

/// What a file's `fmt ` chunk declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
	pub format: moq_audio::Format,
	pub layout: moq_audio::Layout,
}

impl Header {
	/// Bytes per sample frame: one sample for each channel.
	pub fn frame_len(&self) -> usize {
		let sample = match self.format {
			moq_audio::Format::S16 => 2,
			_ => 4,
		};
		sample * self.layout.channels() as usize
	}

	/// The encoder input these samples are.
	pub fn input(&self) -> moq_audio::encode::Input {
		let mut input = moq_audio::encode::Input::new(SAMPLE_RATE, self.layout);
		input.format = self.format;
		input
	}

	fn parse(fmt: &[u8]) -> anyhow::Result<Self> {
		anyhow::ensure!(fmt.len() >= 16, "the WAV fmt chunk is too short");
		let u16_at = |at: usize| u16::from_le_bytes([fmt[at], fmt[at + 1]]);
		let u32_at = |at: usize| u32::from_le_bytes([fmt[at], fmt[at + 1], fmt[at + 2], fmt[at + 3]]);
		let mut tag = u16_at(0);
		let channels = u16_at(2);
		let rate = u32_at(4);
		let bits = u16_at(14);
		if tag == FORMAT_EXTENSIBLE {
			anyhow::ensure!(fmt.len() >= 40, "the extensible WAV fmt chunk is too short");
			// The sub-format GUID starts with the plain format tag.
			tag = u16_at(24);
		}
		anyhow::ensure!(rate == SAMPLE_RATE, "WAV audio must be {SAMPLE_RATE} Hz, not {rate} Hz");
		let format = match (tag, bits) {
			(FORMAT_PCM, 16) => moq_audio::Format::S16,
			(FORMAT_FLOAT, 32) => moq_audio::Format::F32,
			_ => anyhow::bail!("WAV audio must be 16-bit PCM or 32-bit float, not format {tag} at {bits} bits"),
		};
		let layout = match channels {
			1 => moq_audio::Layout::Mono,
			2 => moq_audio::Layout::Stereo,
			_ => anyhow::bail!("WAV audio must be mono or stereo, not {channels} channels"),
		};
		Ok(Self { format, layout })
	}
}

/// Reads sample frames from a WAV file's data chunk.
pub struct Reader<R> {
	reader: R,
	header: Header,
	/// Where the data starts, to rewind to.
	start: u64,
	/// The data chunk's length, or `None` when the writer could not say.
	len: Option<u64>,
	/// How far into the data the reader is.
	read: u64,
}

impl<R: Read + Seek> Reader<R> {
	/// Read the header up to the data chunk.
	pub fn new(mut reader: R) -> anyhow::Result<Self> {
		let mut riff = [0; 12];
		reader.read_exact(&mut riff).context("not a WAV file")?;
		anyhow::ensure!(&riff[0..4] == b"RIFF" && &riff[8..12] == b"WAVE", "not a WAV file");
		let mut header = None;
		loop {
			let mut chunk = [0; 8];
			reader
				.read_exact(&mut chunk)
				.context("the WAV file has no data chunk")?;
			let size = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
			match &chunk[0..4] {
				b"fmt " => {
					anyhow::ensure!(size <= MAX_FMT, "the WAV fmt chunk is too long");
					let mut fmt = vec![0; size as usize];
					reader.read_exact(&mut fmt).context("truncated WAV fmt chunk")?;
					header = Some(Header::parse(&fmt)?);
					if size % 2 == 1 {
						reader.seek(std::io::SeekFrom::Current(1))?;
					}
				}
				b"data" => {
					let header = header.context("the WAV data chunk comes before its fmt chunk")?;
					let start = reader.stream_position()?;
					let len = (size != UNKNOWN_SIZE).then_some(u64::from(size));
					return Ok(Self {
						reader,
						header,
						start,
						len,
						read: 0,
					});
				}
				// Padded to an even length.
				_ => {
					reader.seek(std::io::SeekFrom::Current(i64::from(size) + i64::from(size % 2)))?;
				}
			}
		}
	}

	pub fn header(&self) -> Header {
		self.header
	}

	/// Up to `frames` sample frames, fewer only at the end of the data, or `None` past it.
	pub fn next(&mut self, frames: usize) -> anyhow::Result<Option<bytes::Bytes>> {
		let frame = self.header.frame_len();
		let mut want = frames * frame;
		if let Some(len) = self.len {
			want = want.min(usize::try_from(len - self.read).unwrap_or(usize::MAX));
		}
		let mut data = vec![0; want];
		let mut filled = 0;
		while filled < want {
			let read = self.reader.read(&mut data[filled..])?;
			if read == 0 {
				break;
			}
			filled += read;
		}
		// A known length that the file falls short of is a truncated file, not its end.
		anyhow::ensure!(filled == want || self.len.is_none(), "truncated WAV data");
		data.truncate(filled - filled % frame);
		self.read += data.len() as u64;
		if data.is_empty() {
			return Ok(None);
		}
		Ok(Some(data.into()))
	}

	/// Go back to the first sample frame.
	pub fn rewind(&mut self) -> anyhow::Result<()> {
		self.reader.seek(std::io::SeekFrom::Start(self.start))?;
		self.read = 0;
		Ok(())
	}
}

/// Writes 16-bit PCM to a WAV file, filling in its sizes once it finishes.
pub struct Writer<W> {
	writer: W,
	channels: u16,
	/// Sample frames written.
	frames: u64,
}

impl<W: Write + Seek> Writer<W> {
	/// Start a file of `channels` channels at [`SAMPLE_RATE`].
	pub fn new(mut writer: W, channels: u16) -> anyhow::Result<Self> {
		writer.write_all(&header(channels, 0))?;
		Ok(Self {
			writer,
			channels,
			frames: 0,
		})
	}

	/// Append interleaved float samples, clamped to full scale.
	pub fn write(&mut self, samples: &[f32]) -> anyhow::Result<()> {
		let channels = usize::from(self.channels);
		anyhow::ensure!(samples.len().is_multiple_of(channels), "a partial sample frame");
		let mut pcm = Vec::with_capacity(samples.len() * 2);
		for sample in samples {
			let sample = (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
			pcm.extend_from_slice(&sample.to_le_bytes());
		}
		self.writer.write_all(&pcm)?;
		self.frames += (samples.len() / channels) as u64;
		Ok(())
	}

	/// Append `frames` sample frames of silence.
	pub fn silence(&mut self, frames: u64) -> anyhow::Result<()> {
		const CHUNK: u64 = 4800;
		let mut left = frames;
		while left > 0 {
			let now = left.min(CHUNK);
			self.write(&vec![0.0; now as usize * usize::from(self.channels)])?;
			left -= now;
		}
		Ok(())
	}

	/// The sample frames written so far.
	pub fn frames(&self) -> u64 {
		self.frames
	}

	/// Fill in the sizes and flush.
	pub fn finish(mut self) -> anyhow::Result<()> {
		let bytes = self.frames * u64::from(self.channels) * 2;
		// The RIFF size counts the 36 header bytes after it too.
		let bytes = u32::try_from(bytes)
			.ok()
			.filter(|bytes| bytes.checked_add(36).is_some())
			.context("the WAV file outgrew its 4 GiB limit")?;
		self.writer.seek(std::io::SeekFrom::Start(0))?;
		self.writer.write_all(&header(self.channels, bytes))?;
		self.writer.flush()?;
		Ok(())
	}
}

/// A 16-bit PCM header at [`SAMPLE_RATE`] for `bytes` of data.
fn header(channels: u16, bytes: u32) -> [u8; 44] {
	let block = channels * 2;
	let mut header = [0; 44];
	let mut at = 0;
	let mut put = |field: &[u8]| {
		header[at..at + field.len()].copy_from_slice(field);
		at += field.len();
	};
	put(b"RIFF");
	put(&(36 + bytes).to_le_bytes());
	put(b"WAVEfmt ");
	put(&16u32.to_le_bytes());
	put(&FORMAT_PCM.to_le_bytes());
	put(&channels.to_le_bytes());
	put(&SAMPLE_RATE.to_le_bytes());
	put(&(SAMPLE_RATE * u32::from(block)).to_le_bytes());
	put(&block.to_le_bytes());
	put(&16u16.to_le_bytes());
	put(b"data");
	put(&bytes.to_le_bytes());
	header
}

#[cfg(test)]
pub(crate) mod test;
