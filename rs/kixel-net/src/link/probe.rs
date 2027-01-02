//! PROBE: what one end's sender measures, told to the other.

use std::{task::Poll, time::Duration};

use super::{Error, Peer, Reader, ResetCode, Writer};
use crate::{
	Rate,
	clock::{Deadline, Deadlines, Instant},
	transport::{
		Metrics as _,
		poll::{BiStreams, Session},
	},
	wire,
};

/// What the peer measures of its sending half of the link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Report {
	/// How fast it estimates it could send.
	pub bitrate: Option<Rate>,
	/// The smoothed round trip.
	pub rtt: Option<Duration>,
	/// The minimum measured round trip over the last 60 seconds.
	pub min_rtt: Option<Duration>,
}

/// The PROBE this end asked for.
#[derive(Default)]
pub(super) struct State {
	pub target: Option<Rate>,
	pub report: Option<Report>,
}

/// How often a sender is sampled while the peer listens: a transport's counters wake nobody.
const SAMPLE: Duration = Duration::from_millis(100);

/// A report this old is due again whatever changed.
const MAX_AGE: Duration = Duration::from_secs(10);

/// The change that is due at once. A smaller one waits, less the older the last report is.
const MAX_DELTA: f64 = 0.25;

/// How old the last report has to be before a change from `prev` to `next` is due.
pub(super) fn wait(prev: Option<u64>, next: Option<u64>) -> Duration {
	let delta = match (prev, next) {
		(None, None) => return MAX_AGE,
		(Some(prev), Some(next)) if prev > 0 => prev.abs_diff(next) as f64 / prev as f64,
		(Some(0), Some(0)) => return MAX_AGE,
		_ => return Duration::ZERO,
	};
	MAX_AGE.mul_f64(1.0 - (delta / MAX_DELTA).min(1.0))
}

/// Each measurement can bring a report forward, including a change in the baseline alone.
pub(super) fn report_wait(sent: &wire::Probe, report: &wire::Probe) -> Duration {
	let millis = |rtt: Duration| u64::try_from(rtt.as_millis()).unwrap_or(u64::MAX);
	let bitrate = wait(sent.bitrate.map(Rate::as_bps), report.bitrate.map(Rate::as_bps));
	let rtt = wait(sent.rtt.map(millis), report.rtt.map(millis));
	let min_rtt = wait(sent.min_rtt.map(millis), report.min_rtt.map(millis));
	bitrate.min(rtt).min(min_rtt)
}

/// The PROBE stream the peer opened.
struct Serving<S: Session> {
	writer: Writer<S>,
	reader: Reader<S>,
	sent: Option<(wire::Probe, Instant)>,
	sample: Deadline,
}

/// The PROBE stream this end opened.
struct Watching<S: Session> {
	writer: Writer<S>,
	reader: Reader<S>,
	target: Rate,
}

pub(super) struct Probe<S: Session> {
	serving: Option<Serving<S>>,
	watching: Option<Watching<S>>,
	/// The peer ended the stream, so this end asks no more.
	refused: bool,
}

impl<S: Session> Probe<S> {
	pub fn new() -> Self {
		Self {
			serving: None,
			watching: None,
			refused: false,
		}
	}

	/// The peer opened a PROBE stream, which replaces any before it.
	pub fn accept(&mut self, (send, recv): BiStreams<S>, clock: &Deadlines) {
		let serving = Serving {
			writer: Writer::<S>::new(send),
			reader: Reader::<S>::new(recv),
			sent: None,
			sample: Deadline::new(clock),
		};
		if let Some(mut old) = self.serving.replace(serving) {
			old.writer.reset(ResetCode::CANCELLED);
			old.reader.stop(ResetCode::CANCELLED);
		}
	}

	pub fn poll(
		&mut self,
		session: &S,
		peer: Option<&Peer>,
		state: &kio::Shared<super::State>,
		clock: &Deadlines,
		waiter: &kio::Waiter,
	) -> Result<(), Error> {
		if let Some(serving) = &mut self.serving
			&& serving.poll(session, clock, waiter)?.is_ready()
		{
			self.serving = None;
			// The stream carried the target.
			if let Some(sender) = session.probe() {
				sender.set_target(Rate::ZERO);
			}
		}
		// The peer's SETUP says whether it answers.
		match peer {
			Some(_) => self.watch(session, state, waiter),
			None => Ok(()),
		}
	}

	fn watch(&mut self, session: &S, state: &kio::Shared<super::State>, waiter: &kio::Waiter) -> Result<(), Error> {
		let target = state.read().probe.target;
		let Some(target) = target.filter(|_| !self.refused) else {
			if let Some(mut watching) = self.watching.take() {
				watching.writer.finish();
				watching.reader.stop(ResetCode::CANCELLED);
			}
			return Ok(());
		};
		if self.watching.is_none() {
			let Poll::Ready(stream) = session.poll_open_bi(waiter, super::driver::first()) else {
				return Ok(());
			};
			let (send, recv) = stream.map_err(|err| Error::transport(&err))?;
			let mut writer = Writer::<S>::new(send);
			let mut typ = wire::Encoder::default();
			typ.varint(wire::stream::PROBE);
			writer.buffer(&typ.into_inner());
			writer.push(&target_of(target))?;
			self.watching = Some(Watching {
				writer,
				reader: Reader::<S>::new(recv),
				target,
			});
		}
		let Some(watching) = &mut self.watching else {
			return Ok(());
		};
		if watching.target != target {
			watching.target = target;
			watching.writer.push(&target_of(target))?;
		}
		// The read hears a stream that ended.
		let _ = watching.writer.poll_flush(waiter);
		let mut budget = kio::coop::Budget::new(32);
		while budget.poll_yield(waiter).is_ready() {
			let Poll::Ready(recv) = watching.reader.poll_message::<wire::Probe>(waiter) else {
				break;
			};
			let probe = recv.optional()?;
			let report = (probe.as_ref()).map_or_else(Report::default, |probe| Report {
				bitrate: probe.bitrate,
				rtt: probe.rtt,
				min_rtt: probe.min_rtt,
			});
			let mut state = state.lock();
			// One that crossed the end of asking says nothing.
			if state.probe.target.is_some() {
				state.probe.report = Some(report);
			}
			drop(state);
			if probe.is_none() {
				self.refused = true;
				self.watching = None;
				break;
			}
		}
		Ok(())
	}
}

fn target_of(target: Rate) -> wire::Probe {
	wire::Probe {
		bitrate: Some(target),
		rtt: None,
		min_rtt: None,
	}
}

impl<S: Session> Serving<S> {
	/// Ready once the peer is done with it.
	fn poll(&mut self, session: &S, clock: &Deadlines, waiter: &kio::Waiter) -> Result<Poll<()>, Error> {
		let mut budget = kio::coop::Budget::new(32);
		while budget.poll_yield(waiter).is_ready() {
			let Poll::Ready(recv) = self.reader.poll_message::<wire::Probe>(waiter) else {
				break;
			};
			let Some(probe) = recv.optional()? else {
				self.writer.finish();
				return Ok(Poll::Ready(()));
			};
			if let Some(sender) = session.probe() {
				sender.set_target(probe.bitrate.unwrap_or(Rate::ZERO));
			}
		}
		loop {
			match self.writer.poll_flush(waiter) {
				Poll::Ready(Ok(())) => {}
				Poll::Ready(Err(_)) => return Ok(Poll::Ready(())),
				Poll::Pending => return Ok(Poll::Pending),
			}
			let metrics = session.metrics();
			let report = wire::Probe {
				bitrate: metrics.estimated_send_rate().filter(|rate| *rate > Rate::ZERO),
				rtt: metrics.rtt(),
				min_rtt: metrics.min_rtt(),
			};
			let now = clock.now();
			let due = match &self.sent {
				// Nothing measured is nothing to say.
				None => (report != wire::Probe::default()).then_some(now),
				Some((sent, at)) => at.checked_add(report_wait(sent, &report)).filter(|_| *sent != report),
			};
			if due.is_some_and(|due| due <= now) {
				self.writer.push(&report)?;
				self.sent = Some((report, now));
				continue;
			}
			self.sample.set(now.checked_add(SAMPLE));
			let _ = self.sample.poll(waiter);
			return Ok(Poll::Pending);
		}
	}
}
