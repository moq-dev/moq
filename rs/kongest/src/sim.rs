//! A transport over a simulated link, driving any [`Controller`] through its public interface
//! alone, on mocked time. Tests judge a controller by what reaches the wire: goodput, queueing
//! delay, window, pace, and reported estimate.

use std::collections::VecDeque;
use std::ops::Range;
use std::time::Duration;

use rand::{RngExt, SeedableRng};
use rand_pcg::Pcg32;

use crate::{Ack, Acked, Ce, Controller, Delivery, Init, Instant, Loss, Lost, Packet, Sent};

/// The size of every simulated packet, and the path's MTU
pub(crate) const MSS: u64 = 1200;

pub(crate) const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

pub(crate) const fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

/// The transport's RTT estimate before any sample (RFC 9002 section 6.2.2)
const INITIAL_RTT: Duration = ms(333);

/// A path starting at the clock's origin, with `mtu`
pub(crate) fn init(mtu: u16) -> Init {
    Init::new(Instant::ZERO, mtu, INITIAL_RTT)
}

/// A packet in flight
#[derive(Debug, Clone, Copy)]
pub(crate) struct Flight {
    pn: u64,
    sent: Instant,
    bytes: u16,
    packet: Packet,
}

/// The bookkeeping a transport keeps beside a path's controller, for tests that choose each
/// packet's fate themselves
pub(crate) struct Path {
    pub cc: Box<dyn Controller>,
    pub delivery: Delivery,
    /// The packets in flight, in the order they were sent
    flight: VecDeque<Flight>,
    pub in_flight: u64,
    pub rtt: Duration,
    min_rtt: Duration,
    /// The next packet's number
    pub pn: u64,
}

impl Path {
    pub fn new(cc: Box<dyn Controller>) -> Self {
        Self {
            cc,
            delivery: Delivery::default(),
            flight: VecDeque::new(),
            in_flight: 0,
            rtt: Duration::ZERO,
            min_rtt: Duration::MAX,
            pn: 0,
        }
    }

    /// Sends `count` packets of `bytes`, returning their numbers.
    pub fn send(&mut self, now: Instant, count: u64, bytes: u16) -> Range<u64> {
        let first = self.pn;
        for _ in 0..count {
            self.in_flight += u64::from(bytes);
            let sent = Sent::new(now, bytes, self.in_flight);
            let mut packet = self.delivery.on_sent(sent);
            self.cc.on_sent(sent, &mut packet);
            self.flight.push_back(Flight {
                pn: self.pn,
                sent: now,
                bytes,
                packet,
            });
            self.pn += 1;
        }
        first..self.pn
    }

    /// Takes the packets `pns` names out of flight, ignoring those already gone.
    fn take(&mut self, pns: impl IntoIterator<Item = u64>) -> Vec<Flight> {
        let mut taken = Vec::new();
        for pn in pns {
            if let Ok(i) = self.flight.binary_search_by_key(&pn, |f| f.pn) {
                let flight = self.flight.remove(i).unwrap();
                self.in_flight -= u64::from(flight.bytes);
                taken.push(flight);
            }
        }
        taken
    }

    /// Delivers one ACK of `pns`, with no receive timestamps.
    pub fn ack(&mut self, now: Instant, pns: impl IntoIterator<Item = u64>, app_limited: bool) {
        self.ack_received(now, pns.into_iter().map(|pn| (pn, None)), app_limited);
    }

    /// Delivers one ACK of `packets`, each a number and when the peer received it.
    pub fn ack_received(
        &mut self,
        now: Instant,
        packets: impl IntoIterator<Item = (u64, Option<Duration>)>,
        app_limited: bool,
    ) {
        self.ack_delayed(now, packets, app_limited, Duration::ZERO);
    }

    fn ack_delayed(
        &mut self,
        now: Instant,
        packets: impl IntoIterator<Item = (u64, Option<Duration>)>,
        app_limited: bool,
        delay: Duration,
    ) {
        let mut acked = Vec::new();
        for (pn, received) in packets {
            for flight in self.take([pn]) {
                let mut packet = Acked::new(flight.sent, flight.bytes, flight.packet);
                packet.received = received;
                acked.push(packet);
            }
        }
        if let Some(newest) = acked.last() {
            let rtt = now - newest.sent;
            // Match kuic's RTT estimator. Never adjust below the raw minimum.
            self.min_rtt = self.min_rtt.min(rtt);
            let rtt = if rtt >= self.min_rtt + delay {
                rtt - delay
            } else {
                rtt
            };
            self.rtt = match self.rtt.is_zero() {
                true => rtt,
                false => (self.rtt * 7 + rtt) / 8,
            };
        }
        let mut ack = Ack::new(now, &acked, self.in_flight, self.rtt);
        ack.app_limited = app_limited;
        self.delivery.on_ack(&ack);
        self.cc.on_ack(ack, &mut self.delivery);
    }

    /// Declares `pns` lost together.
    pub fn lose(&mut self, now: Instant, pns: impl IntoIterator<Item = u64>, persistent: bool) {
        let lost: Vec<Lost> = self
            .take(pns)
            .iter()
            .map(|flight| Lost::new(flight.sent, flight.bytes, flight.packet))
            .collect();
        let mut loss = Loss::new(now, &lost, self.in_flight);
        loss.persistent = persistent;
        self.delivery.on_loss(&loss);
        self.cc.on_loss(loss, &self.delivery);
    }

    /// Reports a transmit poll that ran out of data.
    pub fn starve(&mut self) {
        self.cc.on_app_limited(self.in_flight, &mut self.delivery);
    }

    /// Sends `count` packets and acknowledges them all `rtt` later: one round.
    pub fn round(&mut self, now: &mut Instant, count: u64, rtt: Duration) {
        let sent = self.send(*now, count, MSS as u16);
        *now = now.saturating_add(rtt);
        self.ack(*now, sent, false);
    }

    pub fn estimate(&self) -> u64 {
        self.cc.metrics().bandwidth_estimate.unwrap_or(0)
    }

    pub fn pacing(&self) -> u64 {
        self.cc.metrics().pacing_rate.unwrap_or(0)
    }
}

/// A FIFO bottleneck and the path around it. A change applies to packets sent from then on.
#[derive(Debug, Clone)]
pub(crate) struct Link {
    /// The bottleneck's rate in bytes per second
    pub rate: u64,
    /// The path's round trip without a queue
    pub rtt: Duration,
    /// The longest wait at the bottleneck before it drops a packet
    pub buffer: Duration,
    /// The wait above which the bottleneck marks packets CE, as a classic AQM does
    pub ce_above: Option<Duration>,
    /// Drops one packet of this many besides what the buffer drops, as a noisy radio does
    pub drop_every: Option<u64>,
    /// The receiver releases ACKs in bursts this far apart on average, varying by half either
    /// way, as Wi-Fi and cellular links do
    pub ack_gap: Option<Duration>,
    /// ACK after this many packets are exceeded, on a gap, or when the timer fires.
    pub ack_frequency: Option<(u64, Duration)>,
    /// Holds this one of every 200 packets back this long, so later ones overtake it
    pub reorder: Option<Duration>,
    /// Whether the peer reports receive timestamps
    pub timestamps: bool,
    /// Leaves out the timestamp of one packet of this many, as losing the ACK that carried it does
    pub untimed_every: Option<u64>,
}

impl Link {
    /// A link of `rate` bytes per second over `rtt`, that buffers a second and drops nothing else
    pub fn new(rate: u64, rtt: Duration) -> Self {
        Self {
            rate,
            rtt,
            buffer: secs(1),
            ce_above: None,
            drop_every: None,
            ack_gap: None,
            ack_frequency: None,
            reorder: None,
            timestamps: false,
            untimed_every: None,
        }
    }
}

/// What the sender has to send
#[derive(Debug, Clone, Copy)]
pub(crate) enum Source {
    /// Always more than the controller allows
    Bulk,
    /// Frames of `packets` packets, `every` so often. A frame drops what is left of the one
    /// before, as expired live media does.
    Media { packets: u64, every: Duration },
    /// Nothing
    Idle,
}

/// A packet on the link
struct Transit {
    pn: u64,
    sent: Instant,
    /// When it reaches the peer, or `None` if it was dropped
    received: Option<Instant>,
    /// When its ACK reaches the sender
    acked: Instant,
    ce: bool,
}

/// The least and most a value reached
#[derive(Debug, Clone, Copy)]
pub(crate) struct Span {
    pub min: u64,
    pub max: u64,
}

impl Span {
    fn add(&mut self, value: u64) {
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }
}

/// What happened over one [`Sim::run`]
#[derive(Debug, Clone)]
pub(crate) struct Report {
    /// Bytes per second delivered
    pub goodput: u64,
    /// Bytes declared lost
    pub lost: u64,
    /// The wait each packet met at the bottleneck, sorted
    queue: Vec<Duration>,
    /// Bytes in flight at each ACK
    pub in_flight: Span,
    /// The window at each ACK
    pub window: Span,
    /// The reported estimate at each ACK
    pub estimate: Span,
}

impl Report {
    /// The `p` quantile of the wait at the bottleneck
    pub fn queue(&self, p: f64) -> Duration {
        match self.queue.len() {
            0 => Duration::ZERO,
            len => self.queue[((len - 1) as f64 * p) as usize],
        }
    }
}

/// A sender on a [`Link`]
pub(crate) struct Sim {
    pub path: Path,
    pub link: Link,
    pub source: Source,
    /// Fills the controller's probes with duplicates, as kuic's native probing does
    pub fill_probes: bool,
    pub now: Instant,
    /// When the bottleneck finishes what it holds
    busy_until: Instant,
    /// When the receiver next releases the ACKs it holds
    release: Instant,
    /// Packets on the link in the order they were sent, whose ACKs never overtake each other
    transit: VecDeque<Transit>,
    /// Packets the link held back, which later ones overtake
    held: Vec<Transit>,
    /// Packets the source has written and not sent
    backlog: u64,
    next_frame: Instant,
    /// Whether the last transmit poll ran out of data
    starved: bool,
    /// When the pacer releases the next packet
    paced: Option<Instant>,
    /// When the sender last heard from the peer, or last probed its silence
    heard: Instant,
    /// The probe timeouts since the peer was heard
    timeouts: u32,
    /// When the ACK of each packet the current loss episode wrongly declared lost arrives
    late: Vec<Instant>,
    /// Whether the current loss episode lost a packet the link dropped
    dropped: bool,
    /// When the current loss episode began
    episode: Instant,
    rng: Pcg32,
    report: Report,
}

impl Sim {
    /// A path whose `cc` was built with [`init`]
    pub fn new(cc: Box<dyn Controller>, link: Link, source: Source) -> Self {
        let start = Instant::ZERO;
        Self {
            path: Path::new(cc),
            link,
            source,
            fill_probes: false,
            now: start,
            busy_until: start,
            release: start,
            transit: VecDeque::new(),
            held: Vec::new(),
            backlog: 0,
            next_frame: start,
            starved: false,
            paced: None,
            heard: start,
            timeouts: 0,
            late: Vec::new(),
            dropped: false,
            episode: start,
            rng: Pcg32::seed_from_u64(7),
            report: Self::report(),
        }
    }

    /// Select a repeatable sequence of link impairments.
    pub fn seed(&mut self, seed: u64) {
        self.rng = Pcg32::seed_from_u64(seed);
    }

    fn report() -> Report {
        let empty = Span {
            min: u64::MAX,
            max: 0,
        };
        Report {
            goodput: 0,
            lost: 0,
            queue: Vec::new(),
            in_flight: empty,
            window: empty,
            estimate: empty,
        }
    }

    pub fn estimate(&self) -> u64 {
        self.path.estimate()
    }

    /// Drive senders through the same FIFO. Equal propagation delays keep bottleneck
    /// arrivals in transmit order, so the end of service is the only shared state.
    pub fn compete(
        &mut self,
        others: &mut [Self],
        duration: Duration,
        mut on_ack: impl FnMut(&Path),
    ) {
        for other in others.iter() {
            assert_eq!(self.now, other.now);
            assert_eq!(self.link.rtt, other.link.rtt);
            assert_eq!(self.link.rate, other.link.rate);
            assert_eq!(self.link.buffer, other.link.buffer);
        }
        let end = self.now.saturating_add(duration);
        let mut busy = self.busy_until;
        let mut all: Vec<_> = std::iter::once(self).chain(others).collect();
        for sim in &mut all {
            sim.busy_until = busy;
            sim.write();
            sim.send();
            busy = sim.busy_until;
        }
        loop {
            let (index, next) = all
                .iter_mut()
                .enumerate()
                .min_by_key(|(_, sim)| sim.next_event())
                .unwrap();
            let at = next.next_event();
            if at >= end {
                for sim in all {
                    sim.now = end;
                    sim.busy_until = busy;
                }
                return;
            }
            next.now = at;
            next.busy_until = busy;
            if next.receive() && index == 0 {
                on_ack(&next.path);
            }
            next.write();
            next.send();
            busy = next.busy_until;
        }
    }

    /// Runs for `duration`.
    pub fn run(&mut self, duration: Duration) -> Report {
        self.run_until(duration, |_| false).1
    }

    /// Runs until `done` holds after an ACK, returning how long that took, or `None` if `limit`
    /// passed first.
    pub fn time_until(
        &mut self,
        limit: Duration,
        done: impl FnMut(&Path) -> bool,
    ) -> Option<Duration> {
        self.run_until(limit, done).0
    }

    /// Freezes the sender for `duration`, as a busy host's scheduler does. What arrived meanwhile
    /// waits, and is handled together once it runs again.
    pub fn stall(&mut self, duration: Duration) {
        self.now = self.now.saturating_add(duration);
    }

    fn run_until(
        &mut self,
        limit: Duration,
        mut done: impl FnMut(&Path) -> bool,
    ) -> (Option<Duration>, Report) {
        let start = self.now;
        let end = start.saturating_add(limit);
        let (delivered, lost) = (self.path.delivery.delivered(), self.path.delivery.lost());
        self.report = Self::report();
        let mut took = None;
        while took.is_none() {
            self.write();
            self.send();
            self.now = self.next_event().max(self.now);
            if self.now >= end {
                self.now = end;
                break;
            }
            if self.receive() && done(&self.path) {
                took = Some(self.now - start);
            }
        }
        let mut report = std::mem::replace(&mut self.report, Self::report());
        report.queue.sort_unstable();
        let bytes = self.path.delivery.delivered() - delivered;
        report.goodput = (bytes as f64 / (self.now - start).as_secs_f64()) as u64;
        report.lost = self.path.delivery.lost() - lost;
        (took, report)
    }

    fn next_event(&self) -> Instant {
        let acked = self
            .transit
            .iter()
            .find(|p| p.received.is_some())
            .into_iter()
            .chain(&self.held)
            .map(|p| p.acked);
        let late = self.late.iter().copied();
        let frame = matches!(self.source, Source::Media { .. }).then_some(self.next_frame);
        let timeout = (self.path.in_flight > 0).then(|| self.timeout());
        acked
            .chain(late)
            .chain(frame)
            .chain(timeout)
            .chain(self.paced)
            .min()
            .unwrap_or(Instant::ZERO.saturating_add(Duration::MAX))
    }

    /// When silence draws a probe: thrice the RTT, doubling each time
    fn timeout(&self) -> Instant {
        let rtt = match self.path.rtt.is_zero() {
            true => INITIAL_RTT,
            false => self.path.rtt,
        };
        let backoff = 1 << self.timeouts.min(6);
        self.heard.saturating_add((rtt * 3).max(ms(10)) * backoff)
    }

    fn write(&mut self) {
        if let Source::Media { packets, every } = self.source {
            while self.next_frame <= self.now {
                self.backlog = packets;
                self.next_frame = self.next_frame.saturating_add(every);
            }
        }
    }

    /// Sends what the source, window, and pacer allow, then reports what stopped it.
    fn send(&mut self) {
        self.paced = None;
        if self.path.in_flight > 0 && self.now >= self.timeout() {
            self.heard = self.now;
            self.timeouts += 1;
            self.transmit();
        }
        loop {
            let data = match self.source {
                Source::Bulk => true,
                Source::Media { .. } => self.backlog > 0,
                Source::Idle => false,
            };
            let probe = match self.fill_probes && !data {
                true => self.path.cc.metrics().probe_inflight,
                false => None,
            };
            self.starved = !data && probe.is_none();
            if self.starved {
                self.path.starve();
                return;
            }
            // Duplicates go out after this report, and a probe they fill or its pace holds back
            // sends nothing more.
            if probe.is_some() {
                let in_flight = self.path.in_flight;
                self.path
                    .cc
                    .on_probe_filled(in_flight, &mut self.path.delivery);
            }
            if probe.is_some_and(|probe| self.path.in_flight + MSS > probe) {
                return;
            }
            if self.path.in_flight + MSS > self.path.cc.window() {
                self.path.cc.on_cwnd_limited();
                return;
            }
            self.paced = self.path.cc.pace(self.now, MSS);
            if let Some(at) = self.paced {
                assert!(at > self.now, "the pacer asks again at once");
                return;
            }
            if data {
                self.backlog = self.backlog.saturating_sub(1);
            }
            self.transmit();
        }
    }

    fn transmit(&mut self) {
        if self.path.in_flight == 0 {
            self.heard = self.now;
        }
        let pn = self.path.send(self.now, 1, MSS as u16).start;
        let half = self.link.rtt / 2;
        let arrival = self.now.saturating_add(half);
        let start = self.busy_until.max(arrival);
        let wait = start - arrival;
        let (mut received, mut held) = (None, false);
        let dropped = self
            .link
            .drop_every
            .is_some_and(|every| self.rng.random_range(0..every) == 0);
        if wait <= self.link.buffer && !dropped {
            self.report.queue.push(wait);
            let service = Duration::from_secs_f64(MSS as f64 / self.link.rate as f64);
            self.busy_until = start.saturating_add(service);
            let hold = self.link.reorder.filter(|_| pn % 200 == 199);
            held = hold.is_some();
            received = Some(self.busy_until.saturating_add(hold.unwrap_or_default()));
        }
        let mut released = received.unwrap_or(arrival);
        if let Some(gap) = self.link.ack_gap {
            while self.release < released {
                let gap = self.rng.random_range(0.5..1.5) * gap.as_secs_f64();
                self.release = self.release.saturating_add(Duration::from_secs_f64(gap));
            }
            released = self.release;
        }
        if let (Some((threshold, delay)), Some(at)) = (self.link.ack_frequency, received) {
            // A gap or a full batch releases all packets waiting on the first one's timer.
            let mut pending = 0;
            released = at.saturating_add(delay);
            let gap = self.transit.back().is_some_and(|p| p.received.is_none());
            for packet in self.transit.iter().rev().filter(|p| p.received.is_some()) {
                if packet.acked <= at.saturating_add(half) {
                    break;
                }
                pending += 1;
                released = packet.acked.saturating_sub(half);
            }
            // kuic requests immediate feedback while sampling a probe.
            if gap
                || pending as u64 >= threshold
                || (self.fill_probes && self.path.cc.metrics().probe_inflight.is_some())
            {
                released = at;
            }
            for packet in self
                .transit
                .iter_mut()
                .rev()
                .filter(|p| p.received.is_some())
                .take(pending)
            {
                packet.acked = released.saturating_add(half);
            }
        }
        let transit = Transit {
            pn,
            sent: self.now,
            received,
            acked: released.saturating_add(half),
            ce: self.link.ce_above.is_some_and(|above| wait > above),
        };
        match held {
            true => self.held.push(transit),
            false => self.transit.push_back(transit),
        }
    }

    /// Delivers the ACK due now, if any, first declaring lost what three later packets overtook.
    /// Returns whether one was due.
    fn receive(&mut self) -> bool {
        let now = self.now;
        if !self.late.is_empty() {
            self.late.retain(|&at| at > now);
            if self.late.is_empty() && !self.dropped {
                self.path.cc.on_spurious_loss();
            }
        }
        let due = |p: &Transit| p.received.is_some() && p.acked <= now;
        let pending = |p: &Transit| p.received.is_some() && p.acked > now;
        let end = self.transit.iter().position(pending);
        let mut packets: Vec<Transit> = self
            .transit
            .drain(..end.unwrap_or(self.transit.len()))
            .chain(self.held.drain(..))
            .collect();
        packets.sort_unstable_by_key(|p| p.pn);
        let newest = packets.iter().rev().find(|p| due(p)).map(|p| p.pn);
        let (mut acked, mut lost) = (Vec::new(), Vec::new());
        for packet in packets.into_iter().rev() {
            if due(&packet) {
                acked.push(packet);
            } else if newest.is_some_and(|newest| packet.pn + 3 <= newest) {
                lost.push(packet);
            } else if packet.received.is_some() {
                self.held.push(packet);
            } else {
                self.transit.push_front(packet);
            }
        }
        if acked.is_empty() {
            return false;
        }
        acked.reverse();
        lost.reverse();
        self.heard = now;
        self.timeouts = 0;
        self.lose(&lost);
        let (timestamps, untimed) = (self.link.timestamps, self.link.untimed_every);
        let received = |p: &Transit| {
            p.received
                .filter(|_| timestamps && untimed.is_none_or(|every| !p.pn.is_multiple_of(every)))
                .map(|at| at - Instant::ZERO)
        };
        let packets = acked.iter().map(|p| (p.pn, received(p)));
        let delay = if self.link.ack_frequency.is_some() {
            let last = acked.last().unwrap();
            last.acked
                .saturating_duration_since(last.received.unwrap().saturating_add(self.link.rtt / 2))
        } else {
            Duration::ZERO
        };
        self.path.ack_delayed(now, packets, self.starved, delay);
        if acked.iter().any(|p| p.ce) {
            let sent = acked.last().unwrap().sent;
            self.path.cc.on_ce(Ce::new(now, sent));
        }
        let metrics = self.path.cc.metrics();
        assert_eq!(metrics.congestion_window, self.path.cc.window());
        self.report.in_flight.add(self.path.in_flight);
        self.report.window.add(metrics.congestion_window);
        self.report
            .estimate
            .add(metrics.bandwidth_estimate.unwrap_or(0));
        true
    }

    /// Declares `lost`, starting a new episode once it holds a packet sent after the last began.
    fn lose(&mut self, lost: &[Transit]) {
        let (Some(first), Some(last)) = (lost.first(), lost.last()) else {
            return;
        };
        if last.sent > self.episode {
            self.episode = self.now;
            self.late.clear();
            self.dropped = false;
        }
        self.dropped |= lost.iter().any(|p| p.received.is_none());
        let late = lost.iter().filter(|p| p.received.is_some());
        self.late.extend(late.map(|p| p.acked));
        // Three probe timeouts of three RTTs (RFC 9002 section 7.6.1)
        let persistent = last.sent - first.sent > self.path.rtt * 9;
        let pns = lost.iter().map(|p| p.pn);
        self.path.lose(self.now, pns, persistent);
    }
}
