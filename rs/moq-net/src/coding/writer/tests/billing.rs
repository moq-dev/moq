//! Egress totals against a reference that keeps one entry per frame.

use std::{collections::VecDeque, task::Poll};

use proptest::prelude::*;

use super::{Acking, Observed, Writer};
use crate::{
	Path, Timestamp,
	stats::{self, SPAN},
	transport::poll::SendStream,
};

/// What a stream's payload counted as.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Totals {
	bytes: u64,
	frames: u64,
	groups: u64,
	transmitted: u64,
	dropped_frames: u64,
	dropped_bytes: u64,
}

struct Entry {
	start: u64,
	end: u64,
	opens: bool,
	timed: bool,
}

impl Entry {
	fn payload(&self, from: u64, through: u64) -> u64 {
		self.end.min(through).saturating_sub(self.start.max(from))
	}
}

/// The accounting with an entry per frame and an offset per frame end, which the compact one
/// has to agree with.
struct PerFrame {
	stream: Acking,
	totals: Totals,
	frames: VecDeque<Entry>,
	/// `None` once the transport acknowledges no more.
	asked: Option<VecDeque<(u64, u64)>>,
	mark: Option<(u64, u64)>,
	opens: bool,
	buffered: u64,
	written: u64,
	settled: u64,
	through: u64,
	sent: u64,
}

impl PerFrame {
	fn new(stream: Acking) -> Self {
		Self {
			stream,
			totals: Totals::default(),
			frames: VecDeque::new(),
			asked: Some(VecDeque::new()),
			mark: None,
			opens: true,
			buffered: 0,
			written: 0,
			settled: 0,
			through: 0,
			sent: 0,
		}
	}

	fn frame(&mut self, size: u64, timed: bool) {
		let start = self.written + self.buffered;
		self.frames.push_back(Entry {
			start,
			end: start + size,
			opens: std::mem::take(&mut self.opens),
			timed,
		});
	}

	fn flush(&mut self) {
		let bytes = vec![0; self.buffered as usize];
		if self.buffered > 0
			&& let Poll::Ready(Ok(taken)) = self.stream.poll_write(&kio::Waiter::noop(), &bytes)
		{
			self.buffered -= taken as u64;
			self.written += taken as u64;
			self.ask(false);
			self.mark();
		}
	}

	fn mark(&mut self) {
		let written = self.written;
		if self
			.asked
			.as_ref()
			.is_some_and(|asked| asked.back().is_some_and(|ask| ask.1 == written))
		{
			self.mark = None;
		} else if self
			.frames
			.iter()
			.rev()
			.find(|frame| frame.start < written)
			.is_some_and(|frame| frame.end > written)
			&& self.untransmitted(written)
		{
			self.mark = Some((self.stream.offset(), written));
		}
	}

	fn untransmitted(&self, written: u64) -> bool {
		self.sent < written && self.frames.back().is_some_and(|frame| frame.end > self.sent)
	}

	fn ask(&mut self, idle: bool) -> bool {
		let written = self.written;
		let ends_after = |after| {
			self.frames
				.iter()
				.rev()
				.find(|frame| frame.end <= written)
				.is_some_and(|frame| frame.end > after)
		};
		let Some(asked) = &mut self.asked else { return false };
		let ask = match asked.back() {
			Some(&(_, after)) => ends_after(after),
			None if idle => !self.frames.is_empty() && self.through < written,
			None => ends_after(self.through),
		};
		if ask {
			asked.push_back((self.stream.offset(), written));
		}
		ask && asked.len() == 1
	}

	fn transmit(&mut self, through: u64) {
		if through > self.sent {
			self.totals.transmitted += self
				.frames
				.iter()
				.map(|frame| frame.payload(self.sent, through))
				.sum::<u64>();
			self.sent = through;
		}
	}

	fn deliver(&mut self, through: u64) {
		if through <= self.through {
			return;
		}
		self.transmit(through);
		while let Some(frame) = self.frames.front() {
			self.totals.bytes += frame.payload(self.through, through);
			if frame.end > through {
				break;
			}
			self.totals.frames += 1;
			self.totals.groups += u64::from(frame.opens);
			self.frames.pop_front();
		}
		self.through = through;
	}

	fn settle(&mut self) {
		let waiter = kio::Waiter::noop();
		self.settled = self.written;
		let newest = self.asked.as_ref().and_then(|asked| asked.back());
		if let Some(&(offset, through)) = newest.into_iter().chain(&self.mark).max_by_key(|x| x.1)
			&& self.untransmitted(through)
		{
			let unsent = self.stream.unsent(&offset);
			self.transmit(through.saturating_sub(unsent));
		}
		loop {
			let Some(asked) = &mut self.asked else { return };
			let mut acknowledged = None;
			while let Some(&(offset, through)) = asked.front() {
				match self.stream.poll_acked(&waiter, &offset) {
					Poll::Pending => break,
					Poll::Ready(Ok(())) => {
						acknowledged = Some(through);
						asked.pop_front();
					}
					Poll::Ready(Err(_)) => {
						let newest = asked.pop_back();
						self.mark = newest.into_iter().chain(self.mark).max_by_key(|x| x.1);
						self.asked = None;
						break;
					}
				}
			}
			if let Some(through) = acknowledged {
				self.deliver(through);
			}
			if self.asked.is_some() && !self.ask(true) {
				return;
			}
		}
	}

	/// Settle, reset the stream, and return the last offset an observer is told about.
	fn reset(&mut self) -> Option<(u64, u64)> {
		self.settle();
		let asked = self.asked.as_ref().and_then(|asked| asked.back().copied());
		asked
			.into_iter()
			.chain(self.mark)
			.max_by_key(|x| x.1)
			.filter(|&(_, through)| !self.frames.is_empty() && self.through < through)
	}

	/// What an observer hears after the reset.
	fn report(&mut self, sent: u64, acked: u64) {
		self.transmit(sent);
		self.deliver(acked.min(sent));
		while let Some(frame) = self.frames.pop_back_if(|frame| frame.start >= sent && frame.end > sent) {
			self.discard(&frame);
		}
	}

	fn discard(&mut self, frame: &Entry) {
		if frame.timed && (frame.start < self.settled || frame.end <= self.settled) {
			self.totals.dropped_frames += 1;
			self.totals.dropped_bytes += frame.payload(self.through, self.settled);
		}
	}

	fn finish(mut self) -> Totals {
		for frame in std::mem::take(&mut self.frames) {
			self.discard(&frame);
		}
		self.totals
	}
}

#[derive(Clone, Debug)]
enum Op {
	Group,
	/// Buffer a frame's header and announce it, once the last frame is wholly buffered.
	Frame {
		header: usize,
		size: u64,
		timed: bool,
	},
	/// Buffer more of the frame's payload.
	Payload(u64),
	/// Let the stream take this much.
	Flush(u64),
	/// Send a packet of up to this much.
	Send(u64),
	/// Acknowledge a packet in flight, by its place among them. One never picked is lost.
	Ack(prop::sample::Index),
	Settle,
	/// The session resets the stream, keeping nothing.
	Preempt,
}

fn op() -> impl Strategy<Value = Op> {
	let size = prop_oneof![5 => 0..6u64, 3 => 0..140u64, 1 => 0..5000u64];
	prop_oneof![
		1 => Just(Op::Group),
		12 => (1..4usize, size, prop::bool::weighted(0.9))
			.prop_map(|(header, size, timed)| Op::Frame { header, size, timed }),
		8 => prop_oneof![3 => Just(u64::MAX), 1 => 1..200u64].prop_map(Op::Payload),
		8 => prop_oneof![3 => Just(u64::MAX), 1 => 1..200u64].prop_map(Op::Flush),
		4 => (1..1200u64).prop_map(Op::Send),
		4 => any::<prop::sample::Index>().prop_map(Op::Ack),
		3 => Just(Op::Settle),
	]
}

/// The packets a stream was cut into.
#[derive(Default)]
struct Packets {
	sent: u64,
	/// The ranges yet to be acknowledged, in stream order.
	flying: Vec<(u64, u64)>,
}

impl Packets {
	fn send(&mut self, size: u64, written: u64) {
		let end = written.min(self.sent.saturating_add(size));
		if end > self.sent {
			self.flying.push((self.sent, end));
			self.sent = end;
		}
	}

	fn ack(&mut self, index: &prop::sample::Index) {
		if !self.flying.is_empty() {
			self.flying.remove(index.index(self.flying.len()));
		}
	}

	fn acked(&self) -> u64 {
		self.flying.first().map_or(self.sent, |&(start, _)| start)
	}
}

/// Run `ops`, reset the stream, then acknowledge `late` packets, returning the compact totals
/// with the reference's.
fn run(ops: &[Op], late: &[prop::sample::Index], observed: Observed) -> Result<(Totals, Totals), TestCaseError> {
	let registry = stats::Registry::new(Default::default());
	let session = registry
		.tier(Default::default())
		.session(stats::SessionInfo::new(Path::empty()))
		.with_peer_acks(true);
	drop(session.wire(crate::transport::Wire::new()));
	let scope = session.egress(Path::from_static("live"));
	let sub = scope.subscribe();
	let totals = || {
		let mut report = stats::Report::default();
		registry.report(&mut report, kio::clock::now());
		let traffic = report.traffic[0].publisher;
		Totals {
			bytes: traffic.bytes,
			frames: traffic.frames,
			groups: traffic.groups,
			transmitted: registry.snapshot().sessions()[0].1.transmitted_bytes.unwrap(),
			dropped_frames: traffic.dropped.frames,
			dropped_bytes: traffic.dropped.bytes,
		}
	};

	let streams = [Acking::default(), Acking::default()];
	for stream in &streams {
		stream.0.lock().unwrap().observed = observed;
	}
	let mut writer = Writer::new(streams[0].clone(), crate::lite::Version::Lite07);
	writer.bill(scope.meter().for_group(Some(&sub), 0).delegate());
	let mut reference = PerFrame::new(streams[1].clone());

	let waiter = &kio::Waiter::noop();
	let mut packets = Packets::default();
	let mut owed = 0;
	for op in ops {
		match op {
			Op::Group => {
				writer.group();
				reference.opens = true;
			}
			Op::Frame { header, size, timed } if owed == 0 => {
				writer.buffer_raw(&[0; 4][..*header]);
				reference.buffered += *header as u64;
				writer.frame(*size, timed.then_some(Timestamp::ZERO));
				reference.frame(*size, *timed);
				owed = *size;
			}
			Op::Frame { .. } => {}
			Op::Payload(size) => {
				let size = owed.min(*size);
				writer.buffer_raw(&vec![0; size as usize]);
				reference.buffered += size;
				owed -= size;
			}
			Op::Flush(room) => {
				for stream in &streams {
					stream.0.lock().unwrap().room = Some(*room);
				}
				let _ = writer.poll_flush(waiter);
				reference.flush();
				prop_assert_eq!(writer.written(), reference.written);
			}
			Op::Send(size) => packets.send(*size, reference.written),
			Op::Ack(index) => packets.ack(index),
			Op::Settle => {
				writer.poll_settle(waiter);
				reference.settle();
			}
			Op::Preempt => {
				for stream in &streams {
					stream.preempt(0);
				}
				break;
			}
		}
		for stream in &streams {
			stream.send(packets.sent);
			stream.ack(packets.acked());
		}
		// A live stream counts no more than was acknowledged, and owes under a record of it.
		let (compact, exact) = (totals(), reference.totals);
		prop_assert_eq!(compact.transmitted, exact.transmitted);
		prop_assert!(compact.bytes <= exact.bytes && exact.bytes - compact.bytes < SPAN);
		prop_assert!(compact.frames <= exact.frames && compact.groups <= exact.groups);
	}

	let last = reference.reset();
	drop(writer);
	let mut report = streams[0].0.lock().unwrap().report.take();
	if observed == Observed::Always
		&& let Some((_, through)) = last
	{
		// The first report fixes what was sent; the packets in flight may still land.
		let sent = through.min(packets.sent);
		reference.report(sent, through.min(packets.acked()));
		for index in late {
			packets.ack(index);
			let acked = through.min(packets.acked());
			reference.report(sent, acked);
			report.as_mut().unwrap()(through - sent, through - acked);
		}
	}
	drop(report);
	Ok((totals(), reference.finish()))
}

proptest! {
	/// Every total matches an entry per frame, whatever was sent, acknowledged, lost and reset.
	#[test]
	#[cfg_attr(miri, ignore = "hundreds of random cases")]
	fn totals_match_an_entry_per_frame(
		mut ops in prop::collection::vec(op(), 1..150),
		preempt in any::<bool>(),
		late in prop::collection::vec(any::<prop::sample::Index>(), 0..6),
	) {
		ops.extend(preempt.then_some(Op::Preempt));
		let (compact, exact) = run(&ops, &late, Observed::Always)?;
		prop_assert_eq!(compact, exact);
	}

	/// Without reports past the reset, the totals trail an entry per frame by under a record.
	#[test]
	#[cfg_attr(miri, ignore = "hundreds of random cases")]
	fn unobserved_totals_stay_within_a_record(ops in prop::collection::vec(op(), 1..150)) {
		let (compact, exact) = run(&ops, &[], Observed::Never)?;
		prop_assert_eq!(compact.transmitted, exact.transmitted);
		prop_assert!(compact.bytes <= exact.bytes && exact.bytes - compact.bytes < SPAN);
		prop_assert!(compact.frames <= exact.frames && compact.groups <= exact.groups);
	}
}

/// The records and offsets waiting on acknowledgment follow the stream's bytes rather than its
/// frames, and their room goes once they are acknowledged.
#[test]
fn records_follow_bytes_rather_than_frames() {
	const FRAMES: u64 = if cfg!(miri) { 1_000 } else { 100_000 };
	let waiter = &kio::Waiter::noop();
	for size in [0, 3] {
		let stream = Acking::default();
		let (mut writer, registry) = super::billing(&stream);
		for _ in 0..FRAMES {
			super::write_frame(&mut writer, size, size as usize);
		}
		let sizes = |writer: &Writer<Acking, _>| {
			let billing = writer.billing.as_ref().unwrap();
			let super::super::Ack::Asking(asked) = &billing.ack else {
				panic!("still asking")
			};
			[billing.delivery.sizes(), (asked.len(), asked.capacity())]
		};
		// Any two neighbors cover more than a span between them.
		let most = 2 * (writer.written() / SPAN + 1);
		for (held, _) in sizes(&writer) {
			assert!(held as u64 <= most, "{held} held for {} bytes", writer.written());
		}
		stream.ack(writer.written());
		writer.poll_settle(waiter);
		assert_eq!(super::billed(&registry), (FRAMES * size, FRAMES));
		for (held, room) in sizes(&writer) {
			assert!(held == 0 && room <= 32, "room for {room} kept");
		}
	}
}
