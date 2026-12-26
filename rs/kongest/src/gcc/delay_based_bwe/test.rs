use super::*;

use crate::gcc::{
    ProbeBitrateEstimator, RobustThroughputEstimator,
    api::transport::{PacedPacketInfo, SentPacket},
};

const fn ms(ms: i64) -> TimeDelta {
    TimeDelta::from_millis(ms)
}

const fn kbps(kbps: i64) -> DataRate {
    DataRate::from_kilobits_per_sec(kbps)
}

/// The estimator with the throughput and probe estimators that feed it, and the bottleneck its
/// sender crosses. Each packet or frame is its own feedback.
struct Path {
    bwe: DelayBasedBwe,
    throughput: RobustThroughputEstimator,
    probes: ProbeBitrateEstimator,
    now: Timestamp,
    /// What the peer's clock reads ahead of the sender's
    skew: TimeDelta,
    /// When the bottleneck finishes what it holds
    busy: Timestamp,
    /// Whether any feedback updated the estimate
    updated: bool,
}

impl Path {
    fn new() -> Self {
        Self {
            bwe: DelayBasedBwe::new(&FieldTrials::default()),
            throughput: RobustThroughputEstimator::default(),
            probes: ProbeBitrateEstimator::default(),
            now: Timestamp::from_seconds(100),
            skew: TimeDelta::zero(),
            busy: Timestamp::zero(),
            updated: false,
        }
    }

    fn estimate(&self) -> i64 {
        self.bwe.last_estimate().kbps()
    }

    /// Feeds back `packets`, each when it was sent, when it arrived, and its bytes.
    fn feedback(&mut self, packets: &[(Timestamp, Timestamp, i64)], pacing_info: PacedPacketInfo) {
        let packet_feedbacks = packets
            .iter()
            .map(|&(send_time, receive_time, bytes)| PacketResult {
                sent_packet: SentPacket {
                    send_time,
                    size: DataSize::from_bytes(bytes),
                    pacing_info,
                    ..Default::default()
                },
                receive_time: receive_time + self.skew,
                ambiguous_receive_time: false,
            })
            .collect();
        let msg = TransportPacketsFeedback {
            feedback_time: self.now,
            packet_feedbacks,
            ..Default::default()
        };
        let sorted = msg.sorted_by_receive_time();
        if pacing_info.probe_cluster_id != PacedPacketInfo::NOT_APROBE {
            for packet in &sorted {
                self.probes.handle_probe_and_estimate_bitrate(packet);
            }
        }
        self.throughput.incoming_packet_feedback(&sorted);
        let result = self.bwe.incoming_packet_feedback_vector(
            &msg,
            &sorted,
            self.throughput.bitrate(),
            self.probes.fetch_and_reset_last_estimated_bitrate(),
            false,
        );
        self.updated |= result.updated;
    }

    /// Feeds back a packet that arrives now.
    fn packet(&mut self, sent: Timestamp, bytes: i64, pacing_info: PacedPacketInfo) {
        self.feedback(&[(sent, self.now, bytes)], pacing_info);
    }

    /// Sends a frame of `rate` at `fps` through a bottleneck of `capacity`.
    fn frame(&mut self, rate: DataRate, fps: i64, capacity: DataRate) {
        let interval = TimeDelta::from_seconds(1) / fps;
        let bytes = (rate * interval).bytes();
        let count = (bytes / 1200).max(1);
        let sent = self.now;
        let packets: Vec<_> = (0..count)
            .map(|_| {
                let size = DataSize::from_bytes(bytes / count);
                self.busy = self.busy.max(sent) + size / capacity;
                (sent, self.busy, size.bytes())
            })
            .collect();
        self.now = self.busy;
        self.feedback(&packets, PacedPacketInfo::default());
        self.now = sent + interval;
    }

    /// Sends 30 frames a second at the estimate for `duration`, or until it reads at most
    /// `until`, returning how long that took.
    fn follow(&mut self, capacity: DataRate, duration: TimeDelta, until: DataRate) -> TimeDelta {
        let start = self.now;
        while self.now - start < duration && self.bwe.last_estimate() > until {
            self.frame(self.bwe.last_estimate(), 30, capacity);
        }
        self.now - start
    }
}

/// A probe cluster reads at the rate it was sent, or just under the slower rate it arrived at.
#[test]
fn probes_set_the_estimate() {
    for (case, packets, sent, arrived, other, expected) in [
        ("as sent", 5, 10, 10, false, Some(800)),
        ("among others", 5, 10, 10, true, Some(800)),
        ("slower", 8, 5, 7, false, Some(1142 * 95 / 100)),
        ("fast, slower", 8, 1, 2, false, Some(4000 * 95 / 100)),
        ("implausibly fast arrival", 5, 10, 1, false, None),
    ] {
        let mut path = Path::new();
        let mut send = path.now;
        for _ in 0..packets {
            send += ms(sent);
            path.now += ms(arrived);
            path.packet(send, 1000, PacedPacketInfo::new(1, packets, 1000));
            if other {
                let between = ms(5);
                path.now += between;
                path.packet(send + between, 100, PacedPacketInfo::default());
                path.now += -between;
            }
        }
        assert_eq!(path.updated, expected.is_some(), "{case}");
        let (estimate, expected) = (path.estimate(), expected.unwrap_or(0));
        assert!((estimate - expected).abs() <= 20, "{case}: {estimate}");
    }
}

/// A steady stream without queueing grows the estimate past its rate, whether packets then
/// arrive out of order or the peer's times are finer than a millisecond.
#[test]
fn an_empty_queue_never_lowers_the_estimate() {
    let mut path = Path::new();
    for i in 0..250 {
        let info = match i < 5 {
            true => PacedPacketInfo::new(1, 5, 5000),
            false => PacedPacketInfo::default(),
        };
        path.packet(path.now, 1200, info);
        path.now += ms(20);
    }
    let settled = path.estimate();
    assert!((680..=780).contains(&settled), "{settled}");
    for _ in 0..10 {
        path.now += ms(40);
        path.packet(path.now, 1000, PacedPacketInfo::default());
        path.packet(path.now - ms(20), 1000, PacedPacketInfo::default());
    }
    let reordered = path.estimate();
    assert!((680..=780).contains(&reordered), "{reordered}");

    // Rounded to milliseconds, these times would read as a growing queue (webrtc:14023)
    let mut path = Path::new();
    let mut last = 0;
    for _ in 0..1000 {
        for (gap, delay) in [(500, 500), (9500, 250)] {
            path.now += TimeDelta::from_micros(gap);
            let sent = path.now - TimeDelta::from_micros(delay);
            path.packet(sent, 1000, PacedPacketInfo::default());
        }
        path.now += ms(10);
        assert!(path.estimate() >= last, "{last} to {}", path.estimate());
        last = path.estimate();
    }
    assert!(last > 0);
}

/// Following its own estimate, a sender holds a link near its rate and finds a drop within a
/// second, even as the peer's clock steps.
#[test]
fn finds_a_capacity_drop() {
    for skew in [0, 30_000, -30_000] {
        let mut path = Path::new();
        path.bwe.set_start_bitrate(kbps(300));
        path.frame(kbps(300), 30, kbps(1000));
        path.follow(kbps(1000), TimeDelta::from_seconds(30), DataRate::zero());
        let settled = path.estimate();
        assert!((800..=1100).contains(&settled), "skew {skew}: {settled}");
        path.skew = ms(skew);
        let took = path.follow(kbps(500), TimeDelta::from_seconds(5), kbps(500));
        assert!(took <= ms(1000), "skew {skew}: {took:?}");
        path.follow(kbps(500), TimeDelta::from_seconds(10), DataRate::zero());
        let settled = path.estimate();
        assert!((400..=550).contains(&settled), "skew {skew}: {settled}");
    }
}

/// A start above the link's rate is cut to just under it within a third of a second.
#[test]
fn an_initial_overuse_is_cut() {
    let mut path = Path::new();
    path.bwe.set_start_bitrate(kbps(300));
    let cut = (0..40).any(|_| {
        path.frame(kbps(300), 90, kbps(200));
        path.updated && path.estimate() <= 200
    });
    assert!(cut, "still {}", path.estimate());
    assert!(path.estimate() > 160, "{}", path.estimate());
}

/// Packets sent within a burst read as one group, and only the queue between bursts counts.
#[test]
fn bursts_show_a_growing_queue() {
    let mut path = Path::new();
    for _ in 0..300 {
        path.packet(path.now, 1000, PacedPacketInfo::default());
        path.now += ms(20);
    }
    let before = path.estimate();
    assert!(before >= 400, "{before}");
    let mut sent = path.now;
    for _ in 0..100 {
        for i in 0..15 {
            path.packet(sent + ms(i), 100, PacedPacketInfo::default());
            path.now += ms(1);
        }
        path.now += ms(10);
        sent += ms(20);
    }
    assert!(path.estimate() < 400, "{}", path.estimate());
}

/// A stream that goes silent starts its delay detection over, so a queue after it still shows.
#[test]
fn silence_starts_the_detector_over() {
    for silence in [35, 640] {
        let mut path = Path::new();
        for _ in 0..3000 {
            path.packet(path.now, 1000, PacedPacketInfo::default());
            path.now += ms(10);
        }
        let before = path.estimate();
        path.now += TimeDelta::from_seconds(silence);
        let mut sent = path.now;
        for _ in 0..24 {
            path.packet(sent, 1000, PacedPacketInfo::default());
            path.now += ms(20);
            sent += ms(10);
        }
        assert!(path.estimate() < before, "{before} to {}", path.estimate());
    }
}
