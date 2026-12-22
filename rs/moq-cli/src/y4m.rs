//! YUV4MPEG2 (`.y4m`): raw 4:2:0 video that `import capture --video-file` paces into the
//! encoder and `play --output-video` writes decoded pictures to.
//!
//! Only progressive 8-bit 4:2:0 is supported, the layout the encoders take and the decoders
//! return. Anything else fails at the header rather than encoding garbage.

use anyhow::Context;
use std::io::{BufRead, Read, Seek, Write};

const MAGIC: &str = "YUV4MPEG2";
const FRAME: &[u8] = b"FRAME";
/// The longest header or frame line read before giving up on the file as malformed.
const MAX_LINE: usize = 4096;
/// The largest side accepted, so a corrupt header cannot ask for a frame buffer it can't fill.
const MAX_SIDE: u32 = 16_384;

/// What a stream's header declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
	pub size: moq_video::Size,
	pub framerate: moq_video::FrameRate,
}

impl Header {
	/// The bytes of one 4:2:0 picture.
	pub fn frame_len(&self) -> usize {
		let (width, height) = (self.size.width as usize, self.size.height as usize);
		width * height + 2 * (width / 2) * (height / 2)
	}

	fn parse(line: &str) -> anyhow::Result<Self> {
		let mut params = line.split(' ');
		anyhow::ensure!(params.next() == Some(MAGIC), "not a YUV4MPEG2 stream");
		let (mut width, mut height, mut framerate) = (None, None, None);
		for param in params.filter(|param| !param.is_empty()) {
			let Some((tag, value)) = param.split_at_checked(1) else {
				anyhow::bail!("unknown Y4M header parameter `{param}`");
			};
			match tag {
				"W" => width = Some(value.parse::<u32>().context("invalid Y4M width")?),
				"H" => height = Some(value.parse::<u32>().context("invalid Y4M height")?),
				"F" => {
					let (num, den) = value.split_once(':').context("invalid Y4M framerate")?;
					let rate = moq_video::FrameRate::new(
						num.parse().context("invalid Y4M framerate")?,
						den.parse().context("invalid Y4M framerate")?,
					)?;
					framerate = Some(rate);
				}
				"I" => anyhow::ensure!(
					value == "p" || value == "?",
					"only progressive Y4M is supported, not I{value}"
				),
				"C" => anyhow::ensure!(
					matches!(value, "420" | "420jpeg" | "420paldv" | "420mpeg2"),
					"only 8-bit 4:2:0 Y4M is supported, not C{value}"
				),
				// Pixel aspect and extensions don't change the samples.
				"A" | "X" => {}
				_ => anyhow::bail!("unknown Y4M header parameter `{param}`"),
			}
		}
		let width = width.context("the Y4M header has no width")?;
		let height = height.context("the Y4M header has no height")?;
		anyhow::ensure!(
			(2..=MAX_SIDE).contains(&width) && (2..=MAX_SIDE).contains(&height) && width % 2 == 0 && height % 2 == 0,
			"Y4M size {width}x{height} must be even and at most {MAX_SIDE}"
		);
		Ok(Self {
			size: moq_video::Size::new(width, height),
			framerate: framerate.context("the Y4M header has no framerate")?,
		})
	}

	fn line(&self) -> String {
		format!(
			"{MAGIC} W{} H{} F{}:{} Ip A1:1 C420jpeg\n",
			self.size.width,
			self.size.height,
			self.framerate.numerator(),
			self.framerate.denominator()
		)
	}
}

/// Read one `\n`-terminated line, without it, or `None` at a clean end of the stream.
fn line<R: BufRead>(reader: &mut R) -> anyhow::Result<Option<String>> {
	let mut line = Vec::new();
	let read = (&mut *reader).take(MAX_LINE as u64).read_until(b'\n', &mut line)?;
	if read == 0 {
		return Ok(None);
	}
	anyhow::ensure!(line.pop() == Some(b'\n'), "truncated or oversized Y4M line");
	Ok(Some(String::from_utf8(line).context("Y4M lines are ASCII")?))
}

/// Reads pictures from a Y4M stream.
pub struct Reader<R> {
	reader: R,
	header: Header,
	/// Where the first frame starts, to rewind to.
	start: u64,
}

impl<R: BufRead + Seek> Reader<R> {
	/// Read and validate the header.
	pub fn new(mut reader: R) -> anyhow::Result<Self> {
		let header = line(&mut reader)?.context("empty Y4M stream")?;
		let header = Header::parse(&header)?;
		let start = reader.stream_position()?;
		Ok(Self { reader, header, start })
	}

	pub fn header(&self) -> Header {
		self.header
	}

	/// The next picture as I420, or `None` at the end of the stream.
	pub fn next(&mut self) -> anyhow::Result<Option<moq_video::I420>> {
		let Some(line) = line(&mut self.reader)? else {
			return Ok(None);
		};
		// Frame parameters only repeat the header's, so they are ignored.
		anyhow::ensure!(line.as_bytes().starts_with(FRAME), "expected a Y4M FRAME, got `{line}`");
		let mut data = vec![0; self.header.frame_len()];
		self.reader.read_exact(&mut data).context("truncated Y4M frame")?;
		Ok(Some(moq_video::I420::new(self.header.size, data)?))
	}

	/// Go back to the first picture.
	pub fn rewind(&mut self) -> anyhow::Result<()> {
		self.reader.seek(std::io::SeekFrom::Start(self.start))?;
		Ok(())
	}
}

/// Writes pictures to a Y4M stream, the first of them deciding its size.
pub struct Writer<W> {
	writer: W,
	framerate: moq_video::FrameRate,
	/// Set by the first picture: Y4M holds one size for the whole stream.
	header: Option<Header>,
	frames: u64,
}

impl<W: Write> Writer<W> {
	/// A stream at `framerate`, the rate its header declares.
	pub fn new(writer: W, framerate: moq_video::FrameRate) -> Self {
		Self {
			writer,
			framerate,
			header: None,
			frames: 0,
		}
	}

	/// Append one picture. Refuses one whose size differs from the first's.
	pub fn write(&mut self, picture: &moq_video::I420) -> anyhow::Result<()> {
		let header = match self.header {
			Some(header) => {
				anyhow::ensure!(
					header.size == picture.size(),
					"the video changed size from {} to {}, which one Y4M file cannot hold; pick one rendition with --video-name",
					header.size,
					picture.size()
				);
				header
			}
			None => {
				let header = Header {
					size: picture.size(),
					framerate: self.framerate,
				};
				self.writer.write_all(header.line().as_bytes())?;
				*self.header.insert(header)
			}
		};
		debug_assert_eq!(picture.data().len(), header.frame_len());
		self.writer.write_all(b"FRAME\n")?;
		self.writer.write_all(picture.data())?;
		self.frames += 1;
		Ok(())
	}

	/// The pictures written so far.
	pub fn frames(&self) -> u64 {
		self.frames
	}

	/// Flush everything written.
	pub fn finish(mut self) -> anyhow::Result<()> {
		self.writer.flush()?;
		Ok(())
	}
}

#[cfg(test)]
mod test;
