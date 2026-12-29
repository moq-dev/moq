//! Source groups and decoder output need not advance together. A recovery point can
//! start a P picture that still predicts from the preceding group.

use std::collections::VecDeque;

use kodecs_h264::{BitReader, Nalu, NaluType};
use moq_mux::codec::{annexb, h264};
use moq_net::Timestamp;
use tokio::sync::broadcast;

use super::{CAPACITY, Held, Item};

pub(super) fn field_coded(nal: &[u8]) -> bool {
	kodecs_h264::SpsMetadata::parse(nal, nal.len()).is_ok_and(|sps| !sps.frame_mbs_only)
}

/// Like moq-video's decoder, expect a picture unless a delta contains only non-VCL
/// NAL units (e.g. a separate SEI). Avoid converting the usual avc1 slice to Annex B.
pub(super) fn owes_picture(payload: &[u8], length_size: Option<usize>) -> bool {
	let slice = |header: u8| header & 0x80 != 0 || matches!(header & 0x1f, 1..=5);
	let converted;
	let data = if let Some(size) = length_size {
		if payload.get(size).is_some_and(|&header| slice(header)) {
			return true;
		}
		let Ok(annex_b) = annexb::from_length_prefixed(payload, size, None) else {
			return true;
		};
		converted = annex_b;
		converted.as_ref()
	} else {
		payload
	};
	let mut headers = data
		.windows(4)
		.filter(|n| n.starts_with(&[0, 0, 1]))
		.map(|n| n[3])
		.peekable();
	headers.peek().is_none() || headers.any(slice)
}

/// The completed input groups the decoder can still be holding pictures from.
#[derive(Default)]
pub(super) struct Tail {
	groups: VecDeque<Group>,
	/// All pictures were out by the source end. Only the references are still live.
	complete: Option<Held>,
	/// The next group to announce once the tail has come out.
	next: Option<u64>,
	baseline: u64,
	/// Timestamps still in the decoder for the group being fed.
	submitted: Vec<Timestamp>,
	/// A stream of damaged units need not yield any pictures.
	overflow: bool,
	/// Two fields can share one output picture. Only the decoder can report their loss.
	fields: bool,
	/// Pictures missing in presentation order that the backend may count at flush.
	unreported: u64,
	/// Losses already charged to a deferred group instead of the one being fed.
	pub(super) settled: u64,
}

struct Group {
	held: Held,
	first: Timestamp,
	submitted: Vec<Timestamp>,
	cached: usize,
	dropped: u64,
}

impl Tail {
	pub(super) fn new(fields: bool) -> Self {
		Self {
			fields,
			..Self::default()
		}
	}

	/// Learn field coding from inline parameter sets just as moq-video does, even when
	/// the catalog omitted it. Return whether this keyframe is a gradual refresh.
	/// Only a non-intra recovery point can continue the previous decoder session. Let the
	/// importer's splitter validate the SEI, including payload extensions and emulation prevention.
	pub(super) fn keyframe(&mut self, payload: &[u8], length_size: Option<usize>) -> bool {
		let converted;
		let data = if let Some(size) = length_size {
			let Ok(annex_b) = annexb::from_length_prefixed(payload, size, None) else {
				return false;
			};
			converted = annex_b;
			converted.as_ref()
		} else {
			payload
		};
		let mut input = data;
		let mut sei = false;
		while let Ok(Some(raw)) = kodecs_h264::split_annex_b(&mut input, data.len()) {
			let Ok(nal) = Nalu::new(raw, raw.len()) else { continue };
			match nal.header.type_ {
				NaluType::Sps => self.fields |= field_coded(raw),
				NaluType::Sei => sei = true,
				NaluType::SliceIdr => return false,
				NaluType::Slice | NaluType::SliceDpa => {
					if !sei {
						return false;
					}
					// A refresh can start with an I slice and predict only in later slices.
					// The two leading ue(v) fields take at most 63 + 7 bits (7.4.3),
					// nine bytes plus at most four emulation prevention bytes.
					let (prefix, _) = kodecs_h264::unescape_prefix(&nal.payload[..nal.payload.len().min(13)]);
					let inter = BitReader::new(&prefix).is_ok_and(|mut bits| {
						bits.read_ue().is_ok() && matches!(bits.read_ue(), Ok(0 | 1 | 3 | 5 | 6 | 8))
					});
					if !inter {
						continue;
					}
					let mut split = h264::Split::new();
					return split.decode(data, None).is_ok_and(|frames| frames.is_empty())
						&& split
							.flush(None)
							.is_ok_and(|frames| frames.len() == 1 && frames[0].keyframe);
				}
				_ => {}
			}
		}
		false
	}

	pub(super) fn waiting(&self) -> bool {
		!self.groups.is_empty()
	}

	pub(super) fn held(&self) -> Option<Held> {
		self.groups.back().map(|group| group.held).or(self.complete)
	}

	pub(super) fn start<T: Clone>(&mut self, start: u64, dropped: u64, sender: &broadcast::Sender<Item<T>>) {
		self.next = Some(start);
		self.baseline = dropped;
		if self.groups.is_empty() {
			let _ = sender.send(Item::Group(start));
		}
	}

	pub(super) fn submit(&mut self, timestamp: Timestamp) {
		// One listener queue is eight times H.264's MaxDpbFrames (A.3.1). Beyond
		// that, stop remembering this group's inputs and flush at its boundary.
		if self.submitted.len() + self.groups.iter().map(|group| group.submitted.len()).sum::<usize>() < CAPACITY {
			self.submitted.push(timestamp);
		} else {
			self.overflow = true;
		}
	}

	pub(super) fn can_defer(&self, dropped: u64) -> bool {
		self.baseline == dropped && !self.overflow && self.groups.len() < CAPACITY
	}

	pub(super) fn reset_input(&mut self) {
		self.submitted.clear();
		self.overflow = false;
		self.next = None;
	}

	pub(super) fn defer<T: Clone>(
		&mut self,
		end: Option<u64>,
		first: Timestamp,
		cached: usize,
		sender: &broadcast::Sender<Item<T>>,
	) {
		let start = self.next.take().expect("a source group is open");
		let held = Held { start, end };
		if self.groups.is_empty() && self.submitted.is_empty() {
			// No tail to wait for. In particular this is the normal low-latency IPPP case.
			self.complete = Some(held);
			let _ = sender.send(Item::End(end));
			return;
		}
		self.groups.push_back(Group {
			held,
			first,
			submitted: std::mem::take(&mut self.submitted),
			cached,
			dropped: self.baseline,
		});
	}

	/// Advance to the group owning this picture. Decoders return presentation order, so
	/// the first picture at the following keyframe or later also settles a missing tail.
	/// Hold that picture on the caller's stack until End and Group have gone out.
	pub(super) fn picture<T: Clone>(
		&mut self,
		timestamp: Timestamp,
		first: Option<Timestamp>,
		dropped: u64,
		sender: &broadcast::Sender<Item<T>>,
	) -> Option<(bool, bool)> {
		let owner = self
			.groups
			.iter_mut()
			.position(|group| take(&mut group.submitted, timestamp));
		// A leading B picture of a later group can come out before that group's
		// keyframe. Filter it using its own group even when draining several at once.
		if let Some(index) = owner {
			let group = &mut self.groups[index];
			let cached = group.cached > 0;
			group.cached = group.cached.saturating_sub(1);
			let leading = timestamp < group.first;
			if !leading {
				for _ in 0..index {
					self.close(dropped, false, sender);
				}
			}
			return Some((leading, cached));
		}
		while !self.groups.is_empty()
			&& self
				.groups
				.get(1)
				.map(|g| g.first)
				.or(first)
				.is_some_and(|next| timestamp >= next)
		{
			self.close(dropped, false, sender);
		}
		take(&mut self.submitted, timestamp);
		None
	}

	pub(super) fn advance<T: Clone>(&mut self, dropped: u64, sender: &broadcast::Sender<Item<T>>) {
		self.complete = None;
		while self.groups.front().is_some_and(|g| g.submitted.is_empty()) {
			self.close(dropped, false, sender);
		}
	}

	fn close<T: Clone>(&mut self, dropped: u64, failed: bool, sender: &broadcast::Sender<Item<T>>) {
		let group = self.groups.pop_front().expect("pending group");
		// A decoder can report the loss only at flush. Charge it once, to the oldest
		// group still missing a picture. A skipped leading picture owes us nothing.
		let missing = group.submitted.iter().filter(|&&at| at >= group.first).count() as u64;
		let lost = dropped.saturating_sub(group.dropped + self.settled).min(missing);
		self.settled += lost;
		// A later picture proves a progressive picture was skipped, even if the
		// backend doesn't count outstanding access units until its next flush.
		let silent = if self.fields { 0 } else { missing - lost };
		self.unreported += silent;
		let _ = sender.send(if !failed && lost == 0 && silent == 0 {
			Item::End(group.held.end)
		} else {
			Item::Lost
		});
		if let Some(start) = self.groups.front().map(|g| g.held.start).or(self.next) {
			let _ = sender.send(Item::Group(start));
		}
	}

	/// Don't charge a group again for a loss already seen in presentation order.
	pub(super) fn flushed(&mut self, newly_dropped: u64) {
		self.settled += std::mem::take(&mut self.unreported).min(newly_dropped);
	}

	pub(super) fn drain<T: Clone>(&mut self, dropped: u64, failed: bool, sender: &broadcast::Sender<Item<T>>) {
		self.complete = None;
		while !self.groups.is_empty() {
			self.close(dropped, failed, sender);
		}
		self.unreported = 0;
	}
}

fn take(submitted: &mut Vec<Timestamp>, timestamp: Timestamp) -> bool {
	let Some(index) = submitted.iter().position(|&at| at == timestamp) else {
		return false;
	};
	submitted.swap_remove(index);
	true
}
