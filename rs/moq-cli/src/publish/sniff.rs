//! Recognizes a stdin container from its opening bytes, so `import` can name the right
//! subcommand instead of waiting for media the wrong importer never finds.

use super::PublishDecoder;

/// How much of the input decides, enough for a TS feed joined mid-packet or behind an ID3 tag.
const WINDOW: usize = 64 * 1024;

const TS_PACKET: usize = 188;

/// Every packet size TS comes in: the only one read, BDAV's 192, and 204 with parity.
const TS_PACKETS: [usize; 3] = [TS_PACKET, 192, 204];

/// Consecutive packets that confirm TS sync. The sync byte is common in other formats, so a
/// pair a packet apart turns up by chance in most windows.
const TS_CONFIRM: usize = 5;

/// What the opening bytes look like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Container {
	Ts,
	Mp4,
	Flv,
	Matroska,
	AnnexB,
}

impl Container {
	/// The container `opening` starts with, if it is one of these.
	fn detect(opening: &[u8]) -> Option<Self> {
		if matches!(opening.get(4..8), Some(b"ftyp" | b"styp" | b"moov" | b"moof")) {
			return Some(Self::Mp4);
		}
		if opening.starts_with(b"FLV\x01") {
			return Some(Self::Flv);
		}
		if opening.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
			return Some(Self::Matroska);
		}
		// Past the first packet's length is another format carrying TS.
		if ts_packet(&opening[..opening.len().min(TS_PACKET * (TS_CONFIRM + 1))]).is_some() {
			return Some(Self::Ts);
		}
		// A box size can read as a start code, so the type that would follow it must not be one,
		// and an MPEG program stream's codes sit above every NAL header.
		let header = match opening {
			[0, 0, 0, 1, header, ..] | [0, 0, 1, header, ..] => *header,
			_ => return None,
		};
		let kind = opening.get(4..8)?;
		(header < 0x80 && !kind.iter().all(|byte| (b' '..=b'~').contains(byte))).then_some(Self::AnnexB)
	}

	/// What `decoder` reads.
	fn read_by(decoder: &PublishDecoder) -> Self {
		match decoder {
			PublishDecoder::Ts(_) | PublishDecoder::TsPrograms(_) | PublishDecoder::TsPassthrough(_) => Self::Ts,
			PublishDecoder::Fmp4(_) | PublishDecoder::Mp4(_) => Self::Mp4,
			PublishDecoder::Flv(_) => Self::Flv,
			PublishDecoder::H264 { .. } => Self::AnnexB,
		}
	}

	fn hint(self) -> &'static str {
		match self {
			Self::Ts => "looks like MPEG-TS; use `import ts`",
			Self::Mp4 => "looks like MP4; use `import fmp4`, or `import mp4` if it is not fragmented",
			Self::Flv => "looks like FLV; use `import flv`",
			Self::Matroska => "looks like Matroska or WebM, which stdin import does not support",
			Self::AnnexB => "looks like an Annex B elementary stream; use `import h264` if it is H.264",
		}
	}
}

/// The size of the TS packets that line up anywhere in `bytes`, if any do.
fn ts_packet(bytes: &[u8]) -> Option<usize> {
	let synced = |size: usize| {
		(0..bytes.len()).any(|at| (0..TS_CONFIRM).all(|packet| bytes.get(at + packet * size) == Some(&0x47)))
	};
	TS_PACKETS.into_iter().find(|&size| synced(size))
}

/// Checks a stdin import's opening bytes against what its importer reads.
pub(super) struct Sniffer {
	expected: Container,
	/// The input so far, or `None` once it is settled.
	opening: Option<Vec<u8>>,
}

impl Sniffer {
	pub(super) fn new(decoder: &PublishDecoder) -> Self {
		Self {
			expected: Container::read_by(decoder),
			opening: Some(Vec::new()),
		}
	}

	/// Check `chunk` before it is decoded, failing once the input is recognizably another
	/// format, or once the window passes without the sync `import ts` needs.
	pub(super) fn push(&mut self, chunk: &[u8]) -> anyhow::Result<()> {
		let ts = self.expected == Container::Ts;
		let Some(opening) = &mut self.opening else {
			return Ok(());
		};
		opening.extend_from_slice(&chunk[..chunk.len().min(WINDOW - opening.len())]);
		let full = opening.len() == WINDOW;
		if ts && let Some(size) = ts_packet(opening) {
			anyhow::ensure!(
				size == TS_PACKET,
				"the input is MPEG-TS in {size}-byte packets; `import ts` reads {TS_PACKET}-byte packets only"
			);
			self.opening = None;
			return Ok(());
		}
		match Container::detect(opening) {
			Some(found) if found == self.expected => self.opening = None,
			// A TS feed joined mid-packet can open on a start code of the media inside it.
			Some(Container::AnnexB) if ts && !full => {}
			Some(found) => anyhow::bail!("the input {}", found.hint()),
			None if ts && full => anyhow::bail!("the input is not MPEG-TS: its first {} KiB never sync", WINDOW / 1024),
			None if full => self.opening = None,
			None => {}
		}
		Ok(())
	}

	/// Check input that ended inside the window.
	pub(super) fn finish(&mut self) -> anyhow::Result<()> {
		match self.opening.take().as_deref().and_then(Container::detect) {
			Some(found) if found != self.expected => anyhow::bail!("the input {}", found.hint()),
			_ => Ok(()),
		}
	}
}

#[cfg(test)]
mod test;
