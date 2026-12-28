//! Delivery-rate accounting and sampling.
//!
//! Follows draft-ietf-ccwg-bbr section 4.1 and Linux `tcp_rate.c`: each sent packet snapshots the
//! connection's delivery counters ([`Delivery`]), which the transport keeps beside the path's
//! controller and hands every controller, and each ACK turns its most recently sent packet's
//! snapshot into a rate sample.
//! <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1>

use kio::clock::Instant;
#[cfg(feature = "lab")]
use std::num::NonZeroU16;
use std::time::Duration;

use crate::{Ack, Loss, Sent};

/// The delivery counters stamped on one sent packet, which the transport stores and hands back.
///
/// Equivalent to the draft's per-packet `P` fields.
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1.2.1.2>
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Packet {
    /// equivalent to P.delivered: [`Delivery::delivered`] when the packet was sent.
    pub delivered: u64,
    /// equivalent to P.delivered_time: [`Delivery::delivered_time`] when the packet was sent, or
    /// its send time if nothing was delivered yet.
    pub delivered_time: Instant,
    /// equivalent to P.first_send_time: [`Delivery::first_send_time`] when the packet was sent,
    /// or its send time if none was set yet.
    pub first_send_time: Instant,
    /// equivalent to P.lost: [`Delivery::lost`] when the packet was sent.
    pub lost: u64,
    /// equivalent to P.tx_in_flight: C.inflight immediately after the packet was sent, saturating.
    /// As in s2n-quic, 32 bits keep the transport's per-packet storage small, and no path holds
    /// 4 GiB in flight.
    pub tx_in_flight: u32,
    /// equivalent to P.is_app_limited: [`Delivery::is_app_limited`] when the packet was sent.
    pub is_app_limited: bool,
    /// The GCC probe cluster it was sent in, if any, which GCC writes in
    /// [`Controller::on_sent`](crate::Controller::on_sent). Sixteen bits fit the padding after the
    /// fields above. GoogCC's clusters and the prober's restarts each wrap within half of them,
    /// far more than either starts in the two seconds a cluster is kept.
    #[cfg(feature = "lab")]
    pub(crate) probe_cluster: Option<NonZeroU16>,
}

/// An empty stamp, for a packet sent before anything was counted.
impl Default for Packet {
    fn default() -> Self {
        Self {
            delivered: 0,
            delivered_time: Instant::ZERO,
            first_send_time: Instant::ZERO,
            lost: 0,
            tx_in_flight: 0,
            is_app_limited: false,
            #[cfg(feature = "lab")]
            probe_cluster: None,
        }
    }
}

/// One path's delivery counters, equivalent to the draft's `C` rate-sampling fields.
///
/// The transport keeps one beside each path's controller, built, cloned, and dropped with it, and
/// drives it once per send, ACK, and loss before telling the controller. A controller reads it,
/// and marks application-limited phases its own state decides, through
/// [`Delivery::mark_app_limited`].
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1.2.1.1>
#[derive(Debug, Clone, Default)]
pub struct Delivery {
    /// equivalent to C.delivered.
    pub(crate) delivered: u64,
    /// equivalent to C.delivered_time.
    pub(crate) delivered_time: Option<Instant>,
    /// equivalent to C.first_send_time.
    pub(crate) first_send_time: Option<Instant>,
    /// equivalent to C.app_limited: a byte index into the delivery stream marking the
    /// application-limited phase, or 0 if not application-limited.
    pub(crate) app_limited: u64,
    /// equivalent to C.lost.
    pub(crate) lost: u64,
}

impl Delivery {
    /// equivalent to OnPacketSent: stamps a packet counted in flight with the counters.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1.2.2>
    pub fn on_sent(&mut self, sent: Sent) -> Packet {
        if sent.in_flight <= u64::from(sent.bytes) {
            self.first_send_time = Some(sent.now);
            self.delivered_time = Some(sent.now);
        }
        Packet {
            delivered: self.delivered,
            delivered_time: self.delivered_time.unwrap_or(sent.now),
            first_send_time: self.first_send_time.unwrap_or(sent.now),
            lost: self.lost,
            tx_in_flight: sent.in_flight.try_into().unwrap_or(u32::MAX),
            is_app_limited: self.app_limited != 0,
            #[cfg(feature = "lab")]
            probe_cluster: None,
        }
    }

    /// equivalent to UpdateRateSample's counting, for one ACK: counts its packets delivered and
    /// ends an application-limited phase they passed. Whether [`Ack::app_limited`] starts a new
    /// one is the controller's call, made in its [`Controller::on_ack`](crate::Controller::on_ack).
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1.2.3>
    pub fn on_ack(&mut self, ack: &Ack<'_>) {
        for acked in ack.packets {
            self.delivered = self.delivered.saturating_add(u64::from(acked.bytes));
            self.delivered_time = Some(ack.now);
        }
        if self.app_limited != 0 && self.delivered > self.app_limited {
            self.app_limited = 0;
        }
        if let Some(newest) = newest(ack) {
            self.first_send_time = Some(newest.sent);
        }
    }

    /// Counts a loss's packets lost.
    pub fn on_loss(&mut self, loss: &Loss<'_>) {
        for lost in loss.packets {
            self.lost = self.lost.saturating_add(u64::from(lost.bytes));
        }
    }

    /// equivalent to marking C.app_limited: packets sent until `in_flight` more bytes are
    /// delivered are application-limited.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1.2.4>
    pub fn mark_app_limited(&mut self, in_flight: u64) {
        self.app_limited = self.delivered.saturating_add(in_flight).max(1);
    }

    /// equivalent to C.delivered: bytes delivered on this path.
    pub fn delivered(&self) -> u64 {
        self.delivered
    }

    /// equivalent to C.delivered_time: the start of the interval the next stamp measures from,
    /// which is when [`Delivery::delivered`] last grew, or the send time of the first packet
    /// after an idle period. `None` until an ACK counts a packet or a send leaves an empty
    /// flight, so a first send joining packets already in flight leaves it unset.
    pub fn delivered_time(&self) -> Option<Instant> {
        self.delivered_time
    }

    /// equivalent to C.first_send_time: the send time of the packet most recently acknowledged,
    /// or of the most recent send after an idle period. `None` until an ACK counts a packet or a
    /// send leaves an empty flight, as for [`Delivery::delivered_time`].
    pub fn first_send_time(&self) -> Option<Instant> {
        self.first_send_time
    }

    /// equivalent to C.lost: bytes declared lost on this path.
    pub fn lost(&self) -> u64 {
        self.lost
    }

    /// Whether the path is in an application-limited phase.
    pub fn is_app_limited(&self) -> bool {
        self.app_limited != 0
    }
}

/// The most recently sent packet an ACK acknowledged: the last, since they come in send order.
fn newest<'a>(ack: &Ack<'a>) -> Option<&'a crate::Acked> {
    ack.packets.last()
}

/// The shortest interval a rate sample divides by, the floor BBR3's
/// `init_pacing_rate_from_rtt` puts under a zero RTT.
const MIN_INTERVAL: Duration = Duration::from_micros(1);

/// A rate sample from one ACK, equivalent to the draft's `RS`.
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.3>
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sample {
    /// equivalent to RS.delivery_rate: bytes per second, or zero if the interval was too short to
    /// trust.
    pub delivery_rate: f64,
    /// equivalent to RS.is_app_limited: P.is_app_limited of the most recently sent packet acked.
    pub is_app_limited: bool,
    /// equivalent to RS.delivered: bytes delivered over the interval.
    pub delivered: u64,
    /// equivalent to RS.prior_delivered: P.delivered of the most recently sent packet acked.
    pub prior_delivered: u64,
    /// equivalent to RS.rtt: the RTT of the most recently sent packet acked.
    pub rtt: Duration,
    /// equivalent to RS.tx_in_flight: C.inflight when the most recently sent packet acked was
    /// sent.
    pub tx_in_flight: u64,
    /// equivalent to RS.lost: bytes declared lost between that packet's send and its ACK.
    pub lost: u64,
}

impl Sample {
    /// A sample for a lost packet: no delivery to measure, only its own flight and labels.
    pub fn lost(packet: Packet, lost: u64) -> Self {
        Self {
            delivery_rate: 0.0,
            is_app_limited: packet.is_app_limited,
            delivered: 0,
            prior_delivered: packet.delivered,
            rtt: Duration::ZERO,
            tx_in_flight: packet.tx_in_flight.into(),
            lost,
        }
    }

    /// equivalent to GenerateRateSample, for an ACK [`Delivery::on_ack`] already counted.
    ///
    /// Samples the most recently sent packet acked, if any. A sample whose interval is shorter
    /// than `min_rtt` (or this sample's own RTT, if lower) carries no rate, as the draft discards
    /// it, but still describes the ACK.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1.2.3>
    pub fn from_ack(delivery: &Delivery, ack: &Ack<'_>, min_rtt: Duration) -> Option<Self> {
        let newest = newest(ack)?;
        let p = newest.packet;
        let send_elapsed = newest.sent.saturating_duration_since(p.first_send_time);
        let ack_elapsed = ack.now.saturating_duration_since(p.delivered_time);
        let rtt = ack.now.saturating_duration_since(newest.sent);
        let interval = Ord::max(send_elapsed, ack_elapsed);
        let delivered = delivery.delivered.saturating_sub(p.delivered);
        let mut delivery_rate = 0.0;
        if interval >= Ord::min(min_rtt, rtt) {
            // Only a zero RTT admits a zero interval: the bytes arrived faster than the clock
            // resolves. Discarded, a path whose round trips the clock cannot see would sample
            // only intervals spanning an idle wait or an outage, and its estimate would fall to
            // bytes per second with nothing to lift it. A zero interval divides as 1us, the
            // floor `init_pacing_rate_from_rtt` puts under a zero RTT, so a path below the
            // clock's resolution or with no latency at all samples a rate as it paces one.
            delivery_rate = delivered as f64 / interval.max(MIN_INTERVAL).as_secs_f64();
        }
        Some(Self {
            delivery_rate,
            is_app_limited: p.is_app_limited,
            delivered,
            prior_delivered: p.delivered,
            rtt,
            tx_in_flight: p.tx_in_flight.into(),
            lost: delivery.lost.saturating_sub(p.lost),
        })
    }
}

#[cfg(kani)]
mod proofs;
