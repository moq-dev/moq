//! Congestion controllers that any transport can drive.
//!
//! A transport reports what it sends, what the peer acknowledges, and what it declares lost, and
//! asks the controller how much may be in flight and when the next packet may leave. Beside each
//! controller it keeps that path's [`Delivery`] counters, which stamp each sent packet with a
//! [`Packet`] the transport stores and hands back on ACK or loss, so neither keeps a per-packet
//! table of its own. Every controller, built in or an application's own, reads the same public
//! counters and stamps.

/// The clock [`Controller`]'s methods and events read, re-exported so an implementation needs no
/// matching `kio` dependency of its own.
pub use kio::clock::Instant;
use std::time::Duration;

use std::sync::Arc;

/// BBRv3 congestion control.
pub mod bbr3;
/// CUBIC congestion control.
pub mod cubic;
#[cfg(feature = "lab")]
pub mod gcc;
mod pacer;
mod rate;
#[cfg(feature = "lab")]
pub mod scream;
mod unlimited;

pub use pacer::payload::Pacer;
pub use rate::{Delivery, Packet};
pub use unlimited::Unlimited;

/// Common interface for different congestion controllers
pub trait Controller: Send + Sync {
    /// The algorithm's name, for statistics and logging.
    ///
    /// A built-in controller's is its `[quic] congestion_control` key, such as `kbr` or `cubic`,
    /// or its module's name for a `lab` candidate. It never changes over the controller's life.
    fn name(&self) -> &'static str {
        "custom"
    }

    /// A packet counted in flight was just sent, and [`Delivery::on_sent`] stamped it `packet`.
    ///
    /// The transport stores the stamp with the packet and hands it back in [`Acked`] or [`Lost`].
    /// A controller may write its public fields. A packet sent
    /// before the controller was built, or rebuilt, is never handed back.
    fn on_sent(&mut self, sent: Sent, packet: &mut Packet);

    /// The connection had data to send but was blocked by the congestion window
    ///
    /// Reports the spec's `C.is_cwnd_limited` signal to the controller: the sender fully utilized
    /// the congestion window at this point in the current round trip.
    fn on_cwnd_limited(&mut self) {}

    /// A transmit poll drained the source without reaching a sender limit.
    ///
    /// Reports the spec's `CheckIfApplicationLimited` event with `in_flight` bytes outstanding,
    /// including after a partial send. Congestion, pacing, and the local send window are sender
    /// limits. Receiver credit counts as application-limited: for MoQ, peer flow control is a
    /// configuration limit rather than a measure of path capacity. A controller that agrees marks
    /// `delivery` with [`Delivery::mark_app_limited`].
    #[expect(
        unused_variables,
        reason = "a no-op default that keeps the parameter names for implementors"
    )]
    fn on_app_limited(&mut self, in_flight: u64, delivery: &mut Delivery) {}

    /// A transmit poll drained the source, then filled the rest with bandwidth-probe duplicates
    /// or was held back by [`Metrics::probe_inflight`] or the probe's own pace.
    ///
    /// Reports the poll [`Controller::on_app_limited`] would have reported without the probe,
    /// with `in_flight` bytes outstanding. A controller that probes decides which of its
    /// decisions the duplicates may inform, marking `delivery` for those they may not.
    #[expect(
        unused_variables,
        reason = "a no-op default that keeps the parameter names for implementors"
    )]
    fn on_probe_filled(&mut self, in_flight: u64, delivery: &mut Delivery) {}

    /// An ACK newly acknowledged packets, which [`Delivery::on_ack`] already counted in
    /// `delivery`.
    ///
    /// Comes after [`Controller::on_loss`] for the losses the same ACK revealed, as RFC 9002's
    /// OnAckReceived orders them, so a loss response shapes this ACK's processing. A controller
    /// whose own state starts an application-limited phase, as BBR3's ProbeRTT does, marks
    /// `delivery` before the next packet is stamped.
    fn on_ack(&mut self, ack: Ack<'_>, delivery: &mut Delivery);

    /// Loss detection declared packets lost, which [`Delivery::on_loss`] already counted in
    /// `delivery`.
    ///
    /// Losses an ACK revealed come before its [`Controller::on_ack`], with the same `now`. Losses
    /// a timer declared come with no ACK after them, so the response must take effect here.
    fn on_loss(&mut self, loss: Loss<'_>, delivery: &Delivery);

    /// An ACK reported newly CE-marked packets, after its [`Controller::on_ack`].
    fn on_ce(&mut self, ce: Ce);

    /// Packets were incorrectly deemed lost
    ///
    /// This function is called when all packets that were deemed lost (for instance because
    /// of packet reordering) are acknowledged after the loss was reported.
    fn on_spurious_loss(&mut self) {}

    /// The known MTU for the current network path has been updated
    fn on_mtu_update(&mut self, new_mtu: u16);

    /// The peer's ACK-frequency parameters have changed
    ///
    /// `ack_eliciting_threshold` is the number of ack-eliciting packets the peer may receive
    /// before being required to send an immediate ACK (per the QUIC ACK frequency extension).
    /// `requested_max_ack_delay` is the maximum delay we asked the peer to wait before sending
    /// an ACK when the threshold hasn't been reached.
    ///
    /// Controllers can use this to refine estimates that depend on peer ACK behavior (e.g.
    /// BBR's offload budget).
    #[expect(
        unused_variables,
        reason = "a no-op default that keeps the parameter names for implementors"
    )]
    fn on_ack_frequency_update(
        &mut self,
        ack_eliciting_threshold: u64,
        requested_max_ack_delay: Duration,
    ) {
    }

    /// Whether the controller currently needs dense acknowledgements, for example during
    /// initial window growth.
    ///
    /// Transports use this to keep the default dense feedback before their first
    /// ACK-frequency reduction. Returning `true` again afterward does not undo that
    /// reduction. Later updates follow [`Controller::window`].
    fn needs_dense_acks(&self) -> bool {
        false
    }

    /// Number of ack-eliciting bytes that may be in flight
    fn window(&self) -> u64;

    /// When a packet of `bytes` may leave: `None` for now, or the instant to ask again.
    fn pace(&mut self, now: Instant, bytes: u64) -> Option<Instant>;

    /// The most bytes to hand the network back to back, or `None` for no limit.
    fn burst(&self) -> Option<u64> {
        None
    }

    /// Retrieve implementation-specific metrics used to populate connection statistics and `qlog`
    /// traces when they are enabled
    fn metrics(&self) -> Metrics {
        Metrics::new(self.window())
    }

    /// Whether the controller ever reports [`Metrics::probe_inflight`], so an
    /// application-limited sender can probe for bandwidth through it
    fn probes(&self) -> bool {
        false
    }

    /// The controller's own probe clusters, if it sizes and paces each probe itself, so a
    /// transport filling [`Metrics::probe_inflight`] sends at the controller's
    /// [`Controller::pace`] rather than holding its duplicates to the session's probe target
    ///
    /// A controller that probes by a gain on its estimate for as long as its cycle allows, as
    /// BBR3 does, leaves the target to bound what its probes cost. One that reads a probe at the
    /// rate it was sent, as GoogCC does, learns only that rate from a probe held below it, and
    /// bounds the cost by the cluster's size.
    #[cfg(feature = "lab")]
    fn probe_clusters(&mut self) -> Option<&mut dyn ProbeClusters> {
        None
    }

    /// Duplicate the controller's state
    fn clone_box(&self) -> Box<dyn Controller>;
}

/// Probe clusters a controller sizes and paces itself, from [`Controller::probe_clusters`].
#[cfg(feature = "lab")]
pub trait ProbeClusters {
    /// Aim the clusters at `bytes_per_second`, the rate the application wants to send, or `None`
    /// for none
    ///
    /// The transport reports it to each controller it builds and whenever it changes.
    fn set_target(&mut self, bytes_per_second: Option<std::num::NonZeroU64>);
}

/// A packet the transport just sent.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Sent {
    /// When it was sent.
    pub now: Instant,
    /// Its size in bytes.
    pub bytes: u16,
    /// Bytes in flight, including this packet.
    pub in_flight: u64,
}

impl Sent {
    /// A packet of `bytes` sent at `now`, with `in_flight` bytes in flight including it.
    pub fn new(now: Instant, bytes: u16, in_flight: u64) -> Self {
        Self {
            now,
            bytes,
            in_flight,
        }
    }
}

/// An ACK that newly acknowledged packets.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Ack<'a> {
    /// When the ACK arrived.
    pub now: Instant,
    /// The packets it newly acknowledged that carry controller state, in the order they were sent.
    /// Empty when it acknowledged only packets without any.
    pub packets: &'a [Acked],
    /// Bytes still in flight after this ACK.
    pub in_flight: u64,
    /// Whether the connection was blocked on outgoing application data before this ACK.
    pub app_limited: bool,
    /// The transport's smoothed RTT, including this ACK's sample.
    pub rtt: Duration,
}

impl<'a> Ack<'a> {
    /// An ACK arriving at `now` for `packets`, leaving `in_flight` bytes in flight at a smoothed
    /// `rtt`, from a sender that was not application-limited.
    pub fn new(now: Instant, packets: &'a [Acked], in_flight: u64, rtt: Duration) -> Self {
        Self {
            now,
            packets,
            in_flight,
            app_limited: false,
            rtt,
        }
    }
}

/// One packet an ACK newly acknowledged.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Acked {
    /// When it was sent.
    pub sent: Instant,
    /// Its size in bytes.
    pub bytes: u16,
    /// Its stamp from when it was sent.
    pub packet: Packet,
    /// When the peer received it, if the peer reports receive timestamps.
    ///
    /// Counted from a basis the peer picked and never shares, on the peer's clock, so only the
    /// difference between two packets' times means anything, and the two clocks may drift.
    pub received: Option<Duration>,
}

impl Acked {
    /// A packet of `bytes` sent at `sent` carrying `packet`, with no receive timestamp.
    pub fn new(sent: Instant, bytes: u16, packet: Packet) -> Self {
        Self {
            sent,
            bytes,
            packet,
            received: None,
        }
    }
}

/// Packets loss detection declared lost together.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Loss<'a> {
    /// When they were declared lost.
    pub now: Instant,
    /// The lost packets that carry controller state, in the order they were sent. Never empty.
    pub packets: &'a [Lost],
    /// Bytes still in flight after the loss.
    pub in_flight: u64,
    /// Whether every packet sent across the persistent congestion period was lost (RFC 9002
    /// section 7.6).
    pub persistent: bool,
}

impl<'a> Loss<'a> {
    /// `packets` declared lost at `now`, leaving `in_flight` bytes in flight, without persistent
    /// congestion.
    pub fn new(now: Instant, packets: &'a [Lost], in_flight: u64) -> Self {
        Self {
            now,
            packets,
            in_flight,
            persistent: false,
        }
    }
}

/// One packet declared lost.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Lost {
    /// When it was sent.
    pub sent: Instant,
    /// Its size in bytes.
    pub bytes: u16,
    /// Its stamp from when it was sent.
    pub packet: Packet,
}

impl Lost {
    /// A packet of `bytes` sent at `sent` carrying `packet`.
    pub fn new(sent: Instant, bytes: u16, packet: Packet) -> Self {
        Self {
            sent,
            bytes,
            packet,
        }
    }
}

/// An ACK whose ECN counts reported newly CE-marked packets.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Ce {
    /// When the ACK arrived.
    pub now: Instant,
    /// When the most recently sent packet that ACK acknowledged was sent.
    pub sent: Instant,
}

impl Ce {
    /// An ACK arriving at `now` whose newest acknowledged packet was sent at `sent`.
    pub fn new(now: Instant, sent: Instant) -> Self {
        Self { now, sent }
    }
}

/// Common congestion controller metrics used for statistics and logging
#[derive(Default)]
#[non_exhaustive]
pub struct Metrics {
    /// Congestion window (bytes)
    pub congestion_window: u64,
    /// Slow start threshold (bytes)
    pub ssthresh: Option<u64>,
    /// Pacing rate (bytes/s), for a transport that paces on its own
    pub pacing_rate: Option<u64>,
    /// Estimated sustainable path bandwidth (bytes/s)
    pub bandwidth_estimate: Option<u64>,
    /// Bytes in flight an application-limited sender may fill by resending in-flight data, the
    /// last packet crossing it, while the controller probes for bandwidth (bytes)
    ///
    /// `None` when the controller is not probing, or cannot learn from a sender that fills its
    /// pacing with redundant data.
    pub probe_inflight: Option<u64>,
}

impl Metrics {
    /// A congestion window of `congestion_window` bytes, with nothing else reported.
    pub fn new(congestion_window: u64) -> Self {
        Self {
            congestion_window,
            ..Default::default()
        }
    }
}

/// The path a controller starts on.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Init {
    /// When the controller is built.
    pub now: Instant,
    /// The path's current MTU.
    pub mtu: u16,
    /// The transport's RTT estimate before any sample.
    pub rtt: Duration,
    /// Seeds whatever the controller randomizes, such as BBR3's probe phases, so a seeded
    /// connection replays it.
    pub seed: u64,
}

impl Init {
    /// A path starting at `now` with `mtu` and an `rtt` estimate, seeded with zero.
    pub fn new(now: Instant, mtu: u16, rtt: Duration) -> Self {
        Self {
            now,
            mtu,
            rtt,
            seed: 0,
        }
    }
}

/// Constructs controllers on demand
pub trait Factory {
    /// Construct a fresh `Controller`
    fn build(self: Arc<Self>, init: Init) -> Box<dyn Controller>;
}

const BASE_DATAGRAM_SIZE: u64 = 1200;

/// Sends a packet through a controller that keeps no use for [`Delivery`], as the tests of
/// controllers other than BBR3 do.
#[cfg(all(test, feature = "lab"))]
pub(crate) trait StampSent: Controller {
    /// [`Controller::on_sent`] with an empty stamp, returned with whatever the controller wrote.
    fn stamp_sent(&mut self, sent: Sent) -> Packet {
        let mut packet = Packet::default();
        self.on_sent(sent, &mut packet);
        packet
    }
}

#[cfg(all(test, feature = "lab"))]
impl<T: Controller + ?Sized> StampSent for T {}

#[cfg(test)]
mod tests {
    use super::*;

    /// The largest UDP payload (RFC 9000), whose two datagrams outgrow every 1200-based default
    const MTU: u16 = 65527;

    fn factories() -> Vec<(&'static str, Arc<dyn Factory>)> {
        vec![
            ("bbr", Arc::new(bbr3::Config::default())),
            ("kbr", Arc::new(bbr3::Config::kbr())),
            ("cubic", Arc::new(cubic::Config::default())),
            #[cfg(feature = "lab")]
            ("gcc", Arc::new(gcc::Config::default())),
            #[cfg(feature = "lab")]
            ("scream", Arc::new(scream::Config::default())),
            ("unlimited", Arc::new(Unlimited)),
        ]
    }

    fn init(mtu: u16) -> Init {
        Init {
            now: Instant::ZERO,
            mtu,
            rtt: Duration::from_millis(100),
            seed: 0,
        }
    }

    /// Each built-in controller reports its configuration key, and so does its clone.
    #[test]
    fn built_in_controllers_report_their_names() {
        for (name, factory) in factories() {
            let controller = factory.build(init(1200));
            assert_eq!(controller.name(), name);
            assert_eq!(controller.clone_box().name(), name);
        }
    }

    /// A controller that names nothing, as an application's own may.
    #[derive(Clone)]
    struct Unnamed;

    impl Controller for Unnamed {
        fn on_sent(&mut self, _sent: Sent, _packet: &mut Packet) {}
        fn on_ack(&mut self, _ack: Ack<'_>, _delivery: &mut Delivery) {}
        fn on_loss(&mut self, _loss: Loss<'_>, _delivery: &Delivery) {}
        fn on_ce(&mut self, _ce: Ce) {}
        fn on_mtu_update(&mut self, _new_mtu: u16) {}
        fn window(&self) -> u64 {
            u64::MAX
        }
        fn pace(&mut self, _now: Instant, _bytes: u64) -> Option<Instant> {
            None
        }
        fn clone_box(&self) -> Box<dyn Controller> {
            Box::new(self.clone())
        }
    }

    #[test]
    fn unnamed_controllers_are_custom() {
        assert_eq!(Unnamed.name(), "custom");
    }

    /// The window holds two datagrams at the path MTU (RFC 9002 section 7.2's minimum), or the
    /// transport could never send its first one.
    #[test]
    fn window_holds_two_datagrams_at_large_mtu() {
        let floor = 2 * u64::from(MTU);
        for (name, factory) in factories() {
            let window = factory.clone().build(init(MTU)).window();
            assert!(window >= floor, "{name} starts at {window}");

            let mut controller = factory.build(init(1200));
            controller.on_mtu_update(MTU);
            let window = controller.window();
            assert!(window >= floor, "{name} grows its MTU to {window}");
        }
    }
}

#[cfg(test)]
mod invariants;
#[cfg(test)]
mod sim;
