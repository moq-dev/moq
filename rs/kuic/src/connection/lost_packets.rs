use std::collections::VecDeque;

use crate::{Duration, Instant, frame};

/// A packet deemed lost.
#[derive(Debug)]
pub(super) struct LostPacket {
	pub(super) number: u64,
	/// The time the packet was sent.
	pub(super) time_sent: Instant,
	/// The generation of the path it was sent on
	pub(super) path_generation: u64,
	/// The bytes it counted in flight
	pub(super) size: u16,
	/// Whether it was sent marked ECT(0)
	pub(super) ecn: bool,
	/// Whether its path's controller answered its loss
	pub(super) answered: bool,
}

/// The packets lost in one space whose ACKs may still arrive late, in packet-number order.
///
/// Only packets that counted in flight are recorded, as nothing answers the loss of another. They
/// are forgotten by age ([`expire`](Self::expire)), and past the bytes a congestion window let out
/// ([`make_room`](Self::make_room)).
#[derive(Default)]
pub(super) struct LostPackets {
	/// Allocated only while there is something to remember, which most connections never have
	records: Option<Box<Records>>,
}

#[derive(Default)]
struct Records {
	/// Losses are sparse, so a sorted run rather than [`Slots`](super::slots::Slots)
	packets: VecDeque<LostPacket>,
	/// The sizes of the packets, summed
	bytes: u64,
	/// The most bytes in flight as losses were found, and when: later ACKs may find the rest of that
	/// flight lost, by when the controller has cut its window
	flight: Option<(u64, Instant)>,
	/// When the last answered loss forgotten to make room was sent, and on which path generation:
	/// until it would have expired, its answer stands whatever late ACKs of the others say
	forgotten: Option<(Instant, u64)>,
}

impl LostPackets {
	/// Record `packet`, whose number must exceed every one recorded before.
	pub(super) fn insert(&mut self, packet: LostPacket) {
		let records = self.records.get_or_insert_default();
		debug_assert!(records.packets.back().is_none_or(|last| packet.number > last.number));
		records.bytes += u64::from(packet.size);
		records.packets.push_back(packet);
	}

	/// Remove the packets `ack` covers, handing each to `late`.
	pub(super) fn take_acked(&mut self, ack: &frame::Ack, mut late: impl FnMut(&LostPacket)) {
		let Some(records) = &mut self.records else {
			return;
		};
		let mut taken = false;
		for range in ack.iter() {
			let start = records.packets.partition_point(|packet| packet.number < *range.start());
			for packet in records.packets.range_mut(start..) {
				if packet.number > *range.end() {
					break;
				}
				late(packet);
				records.bytes -= u64::from(packet.size);
				// Every one recorded counted in flight, so a size of zero marks it to go
				packet.size = 0;
				taken = true;
			}
		}
		if taken {
			records.packets.retain(|packet| packet.size != 0);
			self.release();
		}
	}

	/// Forget the packets sent more than `age` before `now`, as packets are sent, and so declared
	/// lost, in send-time order.
	pub(super) fn expire(&mut self, now: Instant, age: Duration) {
		let Some(records) = &mut self.records else {
			return;
		};
		let recent = |at: Instant| now.saturating_duration_since(at) <= age;
		while let Some(packet) = records.packets.front()
			&& !recent(packet.time_sent)
		{
			records.pop_first();
		}
		records.flight = records.flight.filter(|&(_, at)| recent(at));
		records.forgotten = records.forgotten.filter(|&(sent, _)| recent(sent));
		self.release();
	}

	/// Forget the oldest packets, handing each to `forget`, until the rest fit in `window` bytes or
	/// in the largest recent flight, given `in_flight` bytes before the losses found `now` leave it.
	pub(super) fn make_room(&mut self, now: Instant, window: u64, in_flight: u64, mut forget: impl FnMut(&LostPacket)) {
		let records = self.records.get_or_insert_default();
		let flight = match records.flight {
			Some((flight, _)) if flight > in_flight => flight,
			_ => {
				records.flight = Some((in_flight, now));
				in_flight
			}
		};
		while records.bytes > window.max(flight)
			&& let Some(packet) = records.pop_first()
		{
			forget(&packet);
			if packet.answered {
				records.forgotten = Some((packet.time_sent, packet.path_generation));
			}
		}
	}

	/// Free the records once the last packet is gone, unless one forgotten early still counts
	fn release(&mut self) {
		if self
			.records
			.as_ref()
			.is_some_and(|records| records.packets.is_empty() && records.forgotten.is_none())
		{
			self.records = None;
		}
	}

	/// Whether late ACKs have shown every loss the controller answered on `generation` spurious,
	/// given that they have one.
	pub(super) fn all_spurious(&self, generation: u64) -> bool {
		self.records.as_ref().is_none_or(|records| {
			records.forgotten.is_none_or(|(_, forgotten)| forgotten != generation)
				&& !records
					.packets
					.iter()
					.any(|packet| packet.answered && packet.path_generation == generation)
		})
	}

	/// Forget which losses were answered, as the controller that did is gone.
	pub(super) fn forget_answers(&mut self) {
		if let Some(records) = &mut self.records {
			records.forgotten = None;
			for packet in &mut records.packets {
				packet.answered = false;
			}
		}
	}

	/// The lowest packet number recorded.
	pub(super) fn first(&self) -> Option<u64> {
		let packet = self.records.as_ref()?.packets.front()?;
		Some(packet.number)
	}

	#[inline]
	pub(super) fn is_empty(&self) -> bool {
		self.records.as_ref().is_none_or(|records| records.packets.is_empty())
	}

	#[cfg(test)]
	pub(super) fn len(&self) -> usize {
		self.records.as_ref().map_or(0, |records| records.packets.len())
	}
}

impl Records {
	fn pop_first(&mut self) -> Option<LostPacket> {
		let packet = self.packets.pop_front()?;
		self.bytes -= u64::from(packet.size);
		Some(packet)
	}
}

#[cfg(test)]
mod test;
