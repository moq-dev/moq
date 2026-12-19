//! Per-session RTP payload credit. WHIP refuses excess media and WHEP waits for credit.

mod egress;
pub(crate) use egress::Egress;

use kio::clock::Instant;
use moq_net::bandwidth::{Cap, Rate};

/// Leave room for audio and encoder overshoot around keyframes.
pub(crate) fn steer(cap: Cap) -> Rate {
	cap.rate.scaled(0.9)
}

/// Every session gets its own bucket, even when several share the same live limit.
pub(crate) struct Meter(Option<(Cap, kongest::Pacer)>);

impl Meter {
	pub fn new(cap: Option<Cap>, now: Instant) -> Self {
		Self(cap.map(|cap| (cap, kongest::Pacer::new(cap.rate.as_bps(), cap.burst, now))))
	}

	pub fn cap(&self) -> Option<Cap> {
		self.0.as_ref().map(|(cap, _)| *cap)
	}

	fn pacer(&mut self) -> Option<&mut kongest::Pacer> {
		self.0.as_mut().map(|(_, pacer)| pacer)
	}

	pub fn set(&mut self, cap: Option<Cap>, now: Instant) {
		if let (Some((old, pacer)), Some(cap)) = (&mut self.0, cap) {
			pacer.set(cap.rate.as_bps(), cap.burst, now);
			*old = cap;
		} else {
			*self = Self::new(cap, now);
		}
	}

	pub fn charge(&mut self, bytes: u64, now: Instant) -> Result<(), Cap> {
		if let Some((cap, pacer)) = &mut self.0
			&& !pacer.take(bytes, now)
		{
			return Err(*cap);
		}
		Ok(())
	}
}

/// Recognize redundant RTX probes without exempting new media disguised as RTX.
/// Keep only fingerprints, indexed by original sequence number, for a full str0m
/// NACK window (100 packets, rounded up to a power of two). An evicted duplicate
/// costs credit again. Interleaved streams cannot grow the table.
#[derive(Default)]
pub(crate) struct History {
	hash: std::hash::RandomState,
	recent: Option<Box<[Option<Fingerprint>; 128]>>,
}

#[derive(Clone, Copy)]
struct Fingerprint {
	ssrc: str0m::rtp::Ssrc,
	tag: u64,
}

impl History {
	pub fn charge(
		&mut self,
		meter: &mut Meter,
		rtc: &mut str0m::Rtc,
		header: &str0m::rtp::RtpHeader,
		data: &[u8],
		now: Instant,
	) -> Result<(), Cap> {
		use std::hash::BuildHasher;

		if data.is_empty() || meter.cap().is_none() {
			return Ok(());
		}
		let pt = header.payload_type;
		let Some(params) = rtc
			.codec_config()
			.params()
			.iter()
			.find(|p| p.resend().is_some() && (p.pt() == pt || p.resend() == Some(pt)))
		else {
			return meter.charge(data.len() as u64, now);
		};
		let repair = params.resend() == Some(pt);
		let (seq, payload) = match data {
			[hi, lo, payload @ ..] if repair => (u16::from_be_bytes([*hi, *lo]), payload),
			_ => (header.sequence_number, data),
		};
		if payload.is_empty() {
			return Ok(());
		}
		let recent = self.recent.get_or_insert_with(|| Box::new([None; 128]));
		let index = usize::from(seq) % recent.len();
		let tag = self.hash.hash_one((params.pt(), seq, header.timestamp, payload));
		// Raw RTP arrives before str0m rewrites the repair SSRC. Only look up
		// the primary's current RTX mapping on a candidate duplicate.
		if repair
			&& let Some(prev) = recent[index]
			&& prev.tag == tag
			&& (prev.ssrc == header.ssrc
				|| rtc.direct_api().stream_rx(&prev.ssrc).and_then(|stream| stream.rtx()) == Some(header.ssrc))
		{
			return Ok(());
		}
		meter.charge(payload.len() as u64, now)?;
		recent[index] = Some(Fingerprint { ssrc: header.ssrc, tag });
		Ok(())
	}
}

#[cfg(test)]
mod test;
