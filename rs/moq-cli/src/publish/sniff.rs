//! Recognizes a stdin container from its opening bytes, so `import` can name the right
//! subcommand instead of waiting for media the wrong importer never finds.

use super::PublishDecoder;

/// How much of the input decides, enough for a TS feed joined mid-packet or behind an ID3 tag.
const WINDOW: usize = 64 * 1024;

const TS_PACKET: usize = 188;

/// Every packet size TS comes in: the only one read, BDAV's 192, and 204 with parity.
const TS_PACKETS: [usize; 3] = [TS_PACKET, 192, TS_PACKET_MAX];
const TS_PACKET_MAX: usize = 204;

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
		// Further in is another format carrying TS.
		if ts_packet(&opening[..opening.len().min(TS_PACKET_MAX * TS_CONFIRM)]).is_some() {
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
			Self::Ts => "the input looks like MPEG-TS; use `import ts`",
			Self::Mp4 => "the input looks like MP4; use `import fmp4`, or `import mp4` if it is not fragmented",
			Self::Flv => "the input looks like FLV; use `import flv`",
			Self::Matroska => "the input looks like Matroska or WebM, which stdin import does not support",
			Self::AnnexB => "the input looks like an Annex B elementary stream; use `import h264` if it is H.264",
		}
	}
}

/// The size of the TS packets, [`TS_CONFIRM`] in a row, that line up anywhere in `bytes`.
fn ts_packet(bytes: &[u8]) -> Option<usize> {
	let synced = |size: usize| {
		(0..bytes.len()).any(|at| (0..TS_CONFIRM).all(|packet| bytes.get(at + packet * size) == Some(&0x47)))
	};
	TS_PACKETS.into_iter().find(|&size| synced(size))
}

/// Whether the media of the MP4 `opening` starts in a fragment, once its top-level boxes show it.
fn mp4_fragmented(mut opening: &[u8]) -> Option<bool> {
	loop {
		let header = opening.first_chunk::<8>()?;
		let (size, kind) = header.split_first_chunk::<4>()?;
		match kind {
			b"moof" => return Some(true),
			b"mdat" => return Some(false),
			_ => {}
		}
		// An extended size or one reaching EOF leaves it to the importer.
		let size = usize::try_from(u32::from_be_bytes(*size)).ok()?;
		if size < header.len() {
			return None;
		}
		opening = opening.get(size..)?;
	}
}

/// Checks a stdin import's opening bytes against what its importer reads.
pub(super) struct Sniffer {
	expected: Container,
	/// Whether the importer reads MP4 only in fragments.
	fragmented: bool,
	/// The input so far, or `None` once it is settled.
	opening: Option<Vec<u8>>,
}

impl Sniffer {
	pub(super) fn new(decoder: &PublishDecoder) -> Self {
		Self {
			expected: Container::read_by(decoder),
			fragmented: matches!(decoder, PublishDecoder::Fmp4(_)),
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
		// Only a run that reaches the new bytes can be new.
		let scanned = opening.len().saturating_sub(TS_PACKET_MAX * (TS_CONFIRM - 1));
		opening.extend_from_slice(&chunk[..chunk.len().min(WINDOW - opening.len())]);
		let full = opening.len() == WINDOW;
		let mut found = Container::detect(opening);
		// A TS feed joined mid-packet can open on a start code of the media inside it.
		if ts && matches!(found, None | Some(Container::AnnexB | Container::Ts)) {
			match ts_packet(&opening[scanned..]) {
				Some(TS_PACKET) => found = Some(Container::Ts),
				Some(size) => {
					self.opening = None;
					anyhow::bail!(
						"the input is MPEG-TS in {size}-byte packets; `import ts` reads {TS_PACKET}-byte packets only"
					);
				}
				None if !full => return Ok(()),
				None => {}
			}
		}
		if self.fragmented && found == Some(Container::Mp4) {
			match mp4_fragmented(opening) {
				Some(false) => {
					self.opening = None;
					anyhow::bail!("the input is MP4 with media outside a fragment; use `import mp4`");
				}
				None if !full => return Ok(()),
				_ => {}
			}
		}
		if found.is_none() && !full {
			return Ok(());
		}
		self.opening = None;
		match found {
			Some(found) if found != self.expected => anyhow::bail!(found.hint()),
			None if ts => anyhow::bail!(
				"the input is not MPEG-TS: its first {} KiB never sync to {TS_PACKET}-byte packets",
				WINDOW / 1024
			),
			_ => Ok(()),
		}
	}

	/// Name the format of input that failed with `err` before it settled, when it looks like
	/// another one.
	pub(super) fn explain(&mut self, err: anyhow::Error) -> anyhow::Error {
		let Some(opening) = self.opening.take() else {
			return err;
		};
		// The importer can refuse TS before enough of it arrives to confirm, so settle for every
		// packet so far.
		let ts = opening.len() >= TS_PACKET && opening.iter().step_by(TS_PACKET).all(|&byte| byte == 0x47);
		match Container::detect(&opening).or(ts.then_some(Container::Ts)) {
			Some(found) if found != self.expected => err.context(found.hint()),
			_ => err,
		}
	}
}

#[cfg(test)]
mod test;
