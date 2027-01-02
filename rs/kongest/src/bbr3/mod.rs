#[cfg(test)]
mod bench;
mod delay;
mod max_filter;

use std::sync::Arc;

use rand::{RngExt, SeedableRng};
use rand_pcg::Pcg32;

use crate::bbr3::max_filter::MaxFilter;
use crate::pacer::{Pacer, Rate};
use crate::rate::Sample;
use crate::{
    Ack, BASE_DATAGRAM_SIZE, Ce, Controller, Delivery, Factory, Init, Loss, Lost, Metrics, Packet,
    Sent,
};
use crate::{Duration, Instant};

/// equivalent to BBR.MaxBwFilterLen <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.11>
const MAX_BW_FILTER_LEN: usize = 2;

/// equivalent to BBR.ExtraAckedFilterLen <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.12>
const EXTRA_ACKED_FILTER_LEN: usize = 10;

/// the minimum for the maximum datagram size <https://datatracker.ietf.org/doc/html/rfc9000#section-14>
const MIN_MAX_DATAGRAM_SIZE: u16 = 1200;

/// the maximum for the maximum datagram size <https://datatracker.ietf.org/doc/html/rfc9000#section-18.2>
const MAX_DATAGRAM_SIZE: u64 = 65527;

/// 64 KBytes in bytes
/// one of the default high values for `set_send_quantum`
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.3>
const HIGH_PACE_MAX_QUANTUM: u64 = 64 * 1024;

/// equivalent to BBR.StartupPacingGain: A constant specifying the minimum gain value for
/// calculating the pacing rate that will allow the sending rate to double each round (4 * ln(2) ~=
/// 2.77) BBRStartupPacingGain; used in Startup mode for BBR.pacing_gain. <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.5>
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
const STARTUP_PACING_GAIN: f64 = 2.773;

/// default pacing gain is 1, when cruising, probing for RTT or refilling <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
const DEFAULT_PACING_GAIN: f64 = 1.0;

/// pacing gain when probing bandwidth down <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
const PROBE_BW_DOWN_PACING_GAIN: f64 = 0.9;

/// pacing gain when probing bandwidth up <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
const PROBE_BW_UP_PACING_GAIN: f64 = 1.25;

/// equivalent to BBR.PacingMarginPercent: The static discount factor of 1% used to scale BBR.bw to
/// produce C.pacing_rate.
const PACING_MARGIN_PERCENT: f64 = 1.0;

/// equivalent to BBR.DefaultCwndGain: A constant specifying the minimum gain value that allows the
/// sending rate to double each round (2) BBRStartupCwndGain. Used by default in most phases for
/// BBR.cwnd_gain.
const DEFAULT_CWND_GAIN: f64 = 2.0;

/// equivalent to BBR.DrainPacingGain: A constant specifying the pacing gain value used in Drain
/// mode, to attempt to drain the estimated queue at the bottleneck link in one round-trip or less.
/// As noted in BBRDrainPacingGain, any value at or below 1 / BBRStartupCwndGain = 1 / 2 = 0.5 will
/// theoretically achieve this. BBR uses the value 0.5, which has been shown to offer good
/// performance when compared with other alternatives. <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.5>
/// <https://github.com/google/bbr/blob/master/Documentation/startup/gain/analysis/bbr_drain_gain.pdf>
const DRAIN_PACING_GAIN: f64 = 1.0 / DEFAULT_CWND_GAIN;

/// cwnd gain used when probing up <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
const PROBE_BW_UP_CWND_GAIN: f64 = 2.25;

/// cwnd gain used when probing RTT <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
const PROBE_RTT_CWND_GAIN: f64 = 0.5;

/// equivalent to BBR.ProbeRTTDuration: A constant specifying the minimum duration for which
/// ProbeRTT state holds C.inflight to at most ProbeRTTCwnd(): 200 ms.
const PROBE_RTT_DURATION_MS: u64 = 200;

/// equivalent to BBR.LossThresh: A constant specifying the maximum tolerated per-round-trip packet
/// loss rate when probing for bandwidth (the default is 2%).
const LOSS_THRESH: f64 = 0.02;

/// equivalent to BBR.Beta: A constant specifying the default multiplicative decrease to make upon
/// each round trip during which the connection detects packet loss (the value is 0.7).
const BETA: f64 = 0.7;

/// The delay bound's pacing, as a share of the delivery rate while the bottleneck queue grows:
/// GoogCC's backoff from its acknowledged rate on overuse. Below the bottleneck's rate, it drains
/// the queue at 15% of that rate.
const DELAY_BETA: f64 = 0.85;

/// Minimum ratio of a completed round's floor RTT to `min_rtt` for the RTT-based lossless
/// capacity-drop detector to treat the path as holding a standing queue.
const STEP_DOWN_RTT_RATIO: f64 = 2.0;

/// Minimum absolute standing queueing delay (`round_min_rtt - min_rtt`) required before the
/// RTT-based capacity-drop detector acts, preventing low-RTT LAN jitter from tripping it. The
/// round's longest silence between ACKs ([`StepDownRound::silence`]) does not count toward it.
const STEP_DOWN_MIN_QUEUE: Duration = Duration::from_millis(20);

/// A completed round's ceiling delivery rate must sit below this fraction of `BBR.bw` alongside
/// a standing queue to count as a lossless capacity drop (as opposed to reverse-path ACK delay,
/// where forward delivery stays near `BBR.bw`). An application-limited round, which never offers
/// `BBR.bw`, must also deliver below this fraction of the rate it was sent at.
const STEP_DOWN_BW_RATIO: f64 = 0.75;

/// A tentative RTT step-down cut is confirmed if the next completed round's floor RTT drops below
/// this share of the pre-cut round's floor RTT (or back within [`STEP_DOWN_CLEAR_RTT_RATIO`]);
/// otherwise the standing queue belongs to a competing loss-based flow or a propagation-RTT jump,
/// and the detector stands down.
const STEP_DOWN_DRAIN_RATIO: f64 = 0.90;

/// Ratio of `round_min_rtt` to `min_rtt` at or below which a standing queue is considered drained
/// (re-arming the detector after standing down, or confirming a tentative cut).
const STEP_DOWN_CLEAR_RTT_RATIO: f64 = 1.5;

/// equivalent to BBR.Headroom: A constant specifying the multiplicative factor to apply to
/// BBR.inflight_longterm when calculating a volume of free headroom to try to leave unused in the
/// path (e.g. free space in the bottleneck buffer or free time slots in the bottleneck link) that
/// can be used by cross traffic (the value is 0.15).
const HEADROOM: f64 = 0.15;

/// How far above BBR.min_rtt a congested, application-limited window's lowest RTT may sit and
/// still skip ProbeRTT: QUICHE's kSimilarMinRttThreshold.
const SIMILAR_MIN_RTT: f64 = 1.125;

/// equivalent to BBR.MinRTTFilterLen: A constant specifying the length of the BBR.min_rtt min
/// filter window, BBR.MinRTTFilterLen is 10 secs.
const MIN_RTT_FILTER_LEN: Duration = Duration::from_secs(10);

/// multiplier used to check growth when validating if the full bandwidth has been reached
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.2>
const FULL_BW_GROWTH: f64 = 1.25;

/// maximum number of rounds needed before we consider that the pipe is full <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.2>
const MAX_FULL_BW_COUNT: u64 = 3;

/// equivalent to BBRStartupFullLossCnt: the minimum number of lost packets
/// observed within a single round trip before the STARTUP high-loss
/// estimator is allowed to exit STARTUP.
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.3>
const STARTUP_FULL_LOSS_CNT: u64 = 6;

/// when setting `bw_probe_up_rounds` when raising our inflight long term slope we don't go above
/// this <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
const MAX_LONG_TERM_PROBE_UP_ROUNDS: u32 = 30;

/// equivalent to T_reno_bound: the two candidate values for the round-trip bound used when
/// deciding to coexist with Reno / CUBIC. The spec picks randomly between them
/// (`T_reno_bound = pick_randomly_either({62, 63})`) for better mixing and fairness
/// convergence <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.8.2>
const RENO_ROUNDS_BOUNDS: [u64; 2] = [62, 63];

/// minimum amount of time to wait before probing again <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.8.3>
const MIN_PROBE_WAIT_MS: u64 = 2000;

/// when waiting before probing again we add up to one second of added wait time
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.8.3>
const MAX_ADDED_PROBE_WAIT_MS: u64 = 1000;

/// How often an application-limited sample advances the reported estimate's window, which no
/// probe cycle finishes while the application holds the flow below its estimate: the longest
/// BBR.bw_probe_wait, so the window spans at least the time a bulk flow's does.
const APP_LIMITED_CYCLE: Duration =
    Duration::from_millis(MIN_PROBE_WAIT_MS + MAX_ADDED_PROBE_WAIT_MS);

/// Substates when probing bandwidth
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3>
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ProbeBwSubstate {
    /// Deceleration: sends slower than delivery rate to reduce queue
    /// equivalent to ProbeBW_DOWN <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.1>
    Down,

    /// Cruising: sends at delivery rate to maintain high utilization
    /// equivalent to ProbeBW_CRUISE <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.2>
    Cruise,

    /// Refill: sends at BBR.bw for one RTT to fill pipe before probing up
    /// equivalent to ProbeBW_REFILL <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.3>
    Refill,

    /// Acceleration: sends faster than delivery rate to probe for more bandwidth
    /// equivalent to ProbeBW_UP <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.4>
    Up,
}

/// A ProbeBW_UP can open to duplicates even when a bulk sender never needs them.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ProbeFill {
    Waiting,
    Available,
    Filling,
}

/// State Machine description from BBR3
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3>
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum BbrState {
    /// Initial state: rapidly probes for bandwidth using high pacing_gain
    /// equivalent to Startup <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1>
    Startup,

    /// Drains queue created during Startup by using low pacing_gain (< 1.0)
    /// equivalent to Drain <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.2>
    Drain,

    /// Steady-state phase that cycles through bandwidth probing tactics
    /// equivalent to ProbeBW states <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3>
    ProbeBw(ProbeBwSubstate),

    /// Temporarily reduces inflight to measure true min_rtt
    /// equivalent to ProbeRTT <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.4>
    ProbeRtt,
}

/// Experimental! Use at your own risk.
///
/// Aims for reduced buffer bloat and improved performance over high bandwidth-delay product
/// networks. Based on <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html>
/// equivalent to a combination of BBR and C states
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.5>
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.2>
#[derive(Debug, Clone)]
pub(crate) struct Bbr3 {
    /// equivalent to C.SMSS The Sender Maximum Send Size in bytes. <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.2>
    /// <https://www.rfc-editor.org/rfc/rfc9000#name-datagram-size>
    smss: u64,
    /// equivalent to C.InitialCwnd: The initial congestion window set by the transport protocol
    /// implementation for the connection at initialization time.
    initial_cwnd: u64,
    /// equivalent to C.delivered as of the last ACK, which alone counts deliveries, so the steps
    /// after it (losses and CE marks included) read it without the transport's [`Delivery`].
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1.1>
    delivered: u64,
    /// equivalent to C.inflight: The connection's best estimate of the number of bytes outstanding
    /// in the network. This includes the number of bytes that have been sent and have not been
    /// acknowledged or marked as lost since their last transmission (e.g. "pipe" from RFC6675
    /// or "bytes_in_flight" from RFC9002). This MUST NOT include pure ACK packets. The transport
    /// reports it with every send, ACK, and loss.
    inflight: u64,
    /// equivalent to C.is_cwnd_limited: True if the connection has fully utilized C.cwnd at any
    /// point in the last packet-timed round trip. Transport-provided (via `on_cwnd_limited`);
    /// snapshotted from `cwnd_limited_this_round` at each round boundary.
    is_cwnd_limited: bool,
    /// ORs every cwnd-blocked send in the current round; snapshotted into `is_cwnd_limited` and
    /// cleared when the round advances.
    cwnd_limited_this_round: bool,
    /// equivalent to C.cwnd: The transport sender's congestion window. When transmitting data, the
    /// sending connection ensures that C.inflight does not exceed C.cwnd.
    cwnd: u64,
    /// equivalent to C.pacing_rate: The current pacing rate for a BBR flow, which controls
    /// inter-packet spacing.
    pacing_rate: f64,
    /// Releases packets at `pacing_rate`, in bursts sized from it.
    pacer: Pacer,
    /// equivalent to C.send_quantum: The maximum size of a data aggregate scheduled and
    /// transmitted together as a unit, e.g., to amortize per-packet transmission overheads.
    send_quantum: u64,
    /// equivalent to BBR.pacing_gain: The dynamic gain factor used to scale BBR.bw to produce
    /// C.pacing_rate.
    pacing_gain: f64,
    /// default pacing gain is 1, when cruising, probing for RTT or refilling <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
    default_pacing_gain: f64,
    /// pacing gain when probing bandwidth down <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
    probe_bw_down_pacing_gain: f64,
    /// pacing gain when probing bandwidth up <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
    probe_bw_up_pacing_gain: f64,
    /// equivalent to BBR.StartupPacingGain: A constant specifying the minimum gain value for
    /// calculating the pacing rate that will allow the sending rate to double each round (4 *
    /// ln(2) ~= 2.77) BBRStartupPacingGain; used in Startup mode for BBR.pacing_gain. <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.5>
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
    startup_pacing_gain: f64,
    /// equivalent to BBR.DrainPacingGain: A constant specifying the pacing gain value used in
    /// Drain mode, to attempt to drain the estimated queue at the bottleneck link in one
    /// round-trip or less. As noted in BBRDrainPacingGain, any value at or below 1 /
    /// BBRStartupCwndGain = 1 / 2 = 0.5 will theoretically achieve this. BBR uses the value
    /// 0.5, which has been shown to offer good performance when compared with other alternatives. <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.5>
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
    drain_pacing_gain: f64,
    /// equivalent to BBR.PacingMarginPercent: The static discount factor of 1% used to scale
    /// BBR.bw to produce C.pacing_rate.
    pacing_margin_percent: f64,
    /// equivalent to BBR.cwnd_gain: The dynamic gain factor used to scale the estimated BDP to
    /// produce a congestion window (C.cwnd).
    cwnd_gain: f64,
    /// equivalent to BBR.DefaultCwndGain: A constant specifying the minimum gain value that allows
    /// the sending rate to double each round (2) BBRStartupCwndGain. Used by default in most
    /// phases for BBR.cwnd_gain.
    default_cwnd_gain: f64,
    /// used to generate random numbers when deciding how long to wait before probing again
    /// using Pcg32 as it's a fast general purpose random number generator and fits our purpose
    /// here these numbers will not be security critical as they're only used to decide when to
    /// probe the connection next.
    probe_rng: Pcg32,
    /// cwnd gain used when probing up <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
    probe_bw_up_cwnd_gain: f64,
    /// cwnd gain used when probing RTT <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.1>
    probe_rtt_cwnd_gain: f64,
    /// equivalent to BBR.state: The current state of a BBR flow in the BBR state machine. <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.7>
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-3.3>
    state: BbrState,
    /// equivalent to BBR.undo_state: the probing state a loss in the current recovery episode
    /// exited, to return to if the episode is declared spurious.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.15>
    undo_state: Option<BbrState>,
    /// equivalent to BBR.round_count: Count of packet-timed round trips elapsed so far.
    round_count: u64,
    /// equivalent to BBR.round_start: A boolean that BBR sets to true once per packet-timed round
    /// trip, on ACKs that advance BBR.round_count.
    round_start: bool,
    /// equivalent to BBR.next_round_delivered: P.delivered value denoting the end of a
    /// packet-timed round trip.
    next_round_delivered: u64,
    /// equivalent to BBR.idle_restart: A boolean that is true if and only if a connection is
    /// restarting after being idle.
    idle_restart: bool,
    /// equivalent to BBR.MinPipeCwnd: The minimal C.cwnd value BBR targets, to allow pipelining
    /// with endpoints that follow an "ACK every other packet" delayed-ACK policy: 4 * C.SMSS.
    min_pipe_cwnd: u64,
    /// equivalent to BBR.max_bw: The windowed maximum recent bandwidth sample, obtained using the
    /// BBR delivery rate sampling algorithm in <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1>,
    /// measured during the current or previous bandwidth probing cycle (or during Startup, if the
    /// flow is still in that state). (Part of the long-term model.)
    max_bw: f64,
    /// equivalent to BBR.bw_shortterm: The short-term maximum sending bandwidth that the algorithm
    /// estimates is safe for matching the current network path delivery rate, based on any
    /// loss signals in the current bandwidth probing cycle. This is generally lower than max_bw.
    /// (Part of the short-term model.)
    bw_shortterm: f64,
    /// equivalent to BBR.undo_bw_shortterm: The short-term maximum sending bandwidth that the
    /// algorithm estimates is safe for matching the current network path delivery rate,
    /// based on any loss signals in the current bandwidth probing cycle. This is generally lower
    /// than max_bw. (Part of the short-term model.) saved state in case a loss episode is
    /// later declared spurious
    undo_bw_shortterm: f64,
    /// equivalent to BBR.bw: The maximum sending bandwidth that the algorithm estimates is
    /// appropriate for matching the current network path delivery rate, given all available
    /// signals in the model, at any time scale. It is the min() of max_bw and bw_shortterm.
    bw: f64,
    /// equivalent to BBR.min_rtt: The windowed minimum round-trip time sample measured over the
    /// last BBR.MinRTTFilterLen = 10 seconds. This attempts to estimate the two-way
    /// propagation delay of the network path when all connections sharing a bottleneck are using
    /// BBR, but also allows BBR to estimate the value required for a BBR.bdp estimate that
    /// allows full throughput if there are legacy loss-based Reno or CUBIC flows sharing the
    /// bottleneck.
    min_rtt: Duration,
    /// equivalent to BBR.bdp: The estimate of the network path's BDP (Bandwidth-Delay Product),
    /// computed as: BBR.bdp = BBR.bw * BBR.min_rtt.
    bdp: u64,
    /// equivalent to BBR.extra_acked: A volume of data that is the estimate of the recent degree
    /// of aggregation in the network path.
    extra_acked: u64,
    /// equivalent to BBR.offload_budget: The estimate of the minimum volume of data necessary to
    /// achieve full throughput when using sender (TSO/GSO) and receiver (LRO, GRO) host
    /// offload mechanisms.
    offload_budget: u64,
    /// equivalent to BBR.max_inflight: The estimate of C.inflight required to fully utilize the
    /// bottleneck bandwidth available to the flow, based on the BDP estimate (BBR.bdp), the
    /// aggregation estimate (BBR.extra_acked), the offload budget (BBR.offload_budget), and
    /// BBR.MinPipeCwnd.
    max_inflight: u64,
    /// equivalent to BBR.inflight_longterm: The long-term maximum inflight that the algorithm
    /// estimates will produce acceptable queue pressure, based on signals in the current or
    /// previous bandwidth probing cycle, as measured by loss. That is, if a flow is probing for
    /// bandwidth, and observes that sending a particular inflight causes a loss rate higher
    /// than the loss rate threshold, it sets inflight_longterm to that volume of data. (Part
    /// of the long-term model.)
    inflight_longterm: u64,
    /// equivalent to BBR.inflight_longterm: The long-term maximum inflight that the algorithm
    /// estimates will produce acceptable queue pressure, based on signals in the current or
    /// previous bandwidth probing cycle, as measured by loss. That is, if a flow is probing for
    /// bandwidth, and observes that sending a particular inflight causes a loss rate higher
    /// than the loss rate threshold, it sets inflight_longterm to that volume of data. (Part
    /// of the long-term model.) saved state in case a loss episode is later declared spurious
    undo_inflight_longterm: u64,
    /// equivalent to BBR.inflight_shortterm: Analogous to BBR.bw_shortterm,
    /// the short-term maximum inflight that the algorithm estimates is safe for matching the
    /// current network path delivery process, based on any loss signals in the current
    /// bandwidth probing cycle. This is generally lower than max_inflight or inflight_longterm.
    /// (Part of the short-term model.)
    inflight_shortterm: u64,
    /// equivalent to BBR.undo_inflight_shortterm: Analogous to BBR.bw_shortterm,
    /// the short-term maximum inflight that the algorithm estimates is safe for matching the
    /// current network path delivery process, based on any loss signals in the current
    /// bandwidth probing cycle. This is generally lower than max_inflight or inflight_longterm.
    /// (Part of the short-term model.) saved state in case a loss episode is later declared
    /// spurious
    undo_inflight_shortterm: u64,
    /// equivalent to BBR.bw_latest: a 1-round-trip max of delivered bandwidth (RS.delivery_rate).
    bw_latest: f64,
    /// equivalent to BBR.inflight_latest: a 1-round-trip max of delivered volume of data
    /// (RS.delivered).
    inflight_latest: u64,
    /// equivalent to BBR.max_bw_filter, keyed on BBR.cycle_count, as Linux BBRv3's `bw_hi`
    max_bw_filter: CycleMax,
    /// The window the reported bandwidth estimate reads: BBR.max_bw_filter, also fed and aged by
    /// application-limited samples (see [`Self::update_max_bw`])
    aged_bw_filter: CycleMax,
    /// When `aged_bw_filter` last advanced, or the first sample if it never has
    aged_bw_stamp: Option<Instant>,
    /// equivalent to BBR.extra_acked_interval_start: The start of the time interval for estimating
    /// the excess amount of data acknowledged due to aggregation effects.
    extra_acked_interval_start: Option<Instant>,
    /// equivalent to BBR.extra_acked_delivered: The volume of data marked as delivered since
    /// BBR.extra_acked_interval_start.
    extra_acked_delivered: u64,
    /// equivalent to BBR.extra_acked_filter: A windowed max filter for tracking the degree of
    /// aggregation in the path.
    extra_acked_filter: MaxFilter,
    /// equivalent to BBR.full_bw_reached: A boolean that records whether BBR estimates that it has
    /// ever fully utilized its available bandwidth over the lifetime of the connection.
    full_bw_reached: bool,
    /// Whether the pacing rate has been re-derived from a measured RTT, as Linux BBR's
    /// `has_seen_rtt`. BBRInitPacingRate uses C.srtt when there is one and 1ms otherwise; the
    /// initial rate here always takes 1ms, and Startup only raises it, so an application-limited
    /// flow that never leaves Startup would keep it for its whole life.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.2-6>
    has_seen_rtt: bool,
    /// equivalent to BBR.full_bw_now: A boolean that records whether BBR estimates that it has
    /// fully utilized its available bandwidth since it most recetly started looking.
    full_bw_now: bool,
    /// equivalent to BBR.full_bw: A recent baseline BBR.max_bw to estimate if BBR has "filled the
    /// pipe" in Startup.
    full_bw: f64,
    /// equivalent to BBR.full_bw_count: The number of non-app-limited round trips without large
    /// increases in BBR.full_bw.
    full_bw_count: u64,
    /// Round trips in a row the full-bandwidth check skipped as application-limited: from
    /// `MAX_FULL_BW_COUNT` on, the sender's own data filled none of the rounds the check needs.
    app_limited_rounds: u64,
    /// equivalent to BBR.min_rtt_stamp: The wall clock time at which the current BBR.min_rtt
    /// sample was obtained.
    min_rtt_stamp: Option<Instant>,
    /// equivalent to BBR.min_rtt_expired: A boolean recording whether the BBR.min_rtt estimate
    /// has expired and is due for a refresh.
    min_rtt_expired: bool,
    /// equivalent to BBR.MinRTTFilterLen: A constant specifying the length of the BBR.min_rtt min
    /// filter window, BBR.MinRTTFilterLen is 10 secs.
    min_rtt_filter_len: Duration,
    /// The lowest RTT sample since BBR.min_rtt_stamp, after the one that set BBR.min_rtt, which a
    /// skipped ProbeRTT adopts as BBR.min_rtt.
    later_min_rtt: Duration,
    /// equivalent to BBR.ProbeRTTDuration: A constant specifying the minimum duration for which
    /// ProbeRTT state holds C.inflight to at most ProbeRTTCwnd(): 200 ms.
    probe_rtt_duration: Duration,
    /// equivalent to BBR.probe_rtt_cwnd: The target congestion window cap for ProbeRTT state
    /// (prior to applying the BBR.MinPipeCwnd floor), computed as 0.5 * estimated_BDP based on
    /// the BBR.min_rtt sample when entering ProbeRTT, before it has expired.
    probe_rtt_cwnd: u64,
    /// Whether the transport reported the flow application-limited since BBR.min_rtt_stamp last
    /// moved, which lets the due ProbeRTT be skipped. A flow that never ran out of data keeps
    /// entering ProbeRTT, where competing BBR flows converge.
    probe_rtt_skip_app_limited: bool,
    /// Set once loss or CE signalled congestion since BBR.min_rtt_stamp last moved, holding the
    /// lowest RTT sample since the latest signal. While set, it rules out duplicate probe fill.
    /// Above [`SIMILAR_MIN_RTT`] of BBR.min_rtt, it
    /// denies a skip: the flow shares a full queue whose delay only ProbeRTT re-measures, and
    /// beside a loss-based flow, skipping would hold BBR.min_rtt below the queue that flow keeps
    /// and yield to it. Persistent loss with a queue thus never postpones ProbeRTT.
    probe_rtt_congested: Option<Duration>,
    /// `probe_rtt_congested` when the current recovery episode began, restored if the episode is
    /// declared spurious: a loss that never happened was not congestion.
    undo_probe_rtt_congested: Option<Duration>,
    /// equivalent to RS: Per-ACK Rate Sample State, from the last ACK that delivered a packet
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.3>
    rs: Option<Sample>,
    /// The last ACK's own rate sample, if it delivered a packet. A CE event is reported after
    /// its ACK ends, when `rs` may still hold an earlier ACK's sample.
    ack_rs: Option<Sample>,
    /// equivalent to BBR.rounds_since_bw_probe: rounds since last bw probe state.
    rounds_since_bw_probe: u64,
    /// equivalent to BBR.bw_probe_wait: random wait time before entering probing state again
    bw_probe_wait: Duration,
    /// Whether an application-limited sender may fill the current ProbeBW_UP: the first to run
    /// `bw_probe_wait` after the last one it filled
    bw_probe_fill: ProbeFill,
    /// When `bw_probe_fill` was last set
    bw_probe_fill_stamp: Option<Instant>,
    /// equivalent to BBR.bw_probe_up_rounds: number of rounds that have been executed in probe up
    /// state
    bw_probe_up_rounds: u32,
    /// equivalent to BBR.bw_probe_up_acked: bytes acknowledged since `inflight_longterm` last grew
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.14-4>
    bw_probe_up_acked: u64,
    /// equivalent to BBR.probe_up_acked_per_inc: bytes to acknowledge per SMSS of
    /// `inflight_longterm` growth during probe up state
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.14-5>
    probe_up_acked_per_inc: u64,
    /// equivalent to BBR.cycle_stamp: timestamp when we start probing down state
    cycle_stamp: Option<Instant>,
    /// equivalent to BBR.is_bw_probe_stopping: A boolean tracking whether the flow has stopped
    /// bandwidth probing but is still receiving ACK feedback from it.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.14>
    is_bw_probe_stopping: bool,
    /// equivalent to BBR.check_probe_loss: A boolean tracking whether BBR checks packet losses
    /// as feedback from a bandwidth-probing phase.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.14>
    check_probe_loss: bool,
    /// Whether the previous probe found excessive inflight, and whether this probe stopped at
    /// that bound to wait for its feedback before probing higher.
    prev_probe_too_high: bool,
    undo_prev_probe_too_high: bool,
    prev_probe_precautionary: bool,
    undo_prev_probe_precautionary: bool,
    /// equivalent to BBR.loss_round_delivered: C.delivered during the first loss of the round
    loss_round_delivered: u64,
    /// The round marks the last losses set, until the next ACK.
    loss_marks: Option<LossMarks>,
    /// equivalent to BBR.loss_in_round: flag set to true when loss occurs during the round
    loss_in_round: bool,
    /// equivalent to Linux BBRv3's `ecn_in_round`: set when CE marks are reported during the
    /// round, so the short-term model responds to them as it does to loss
    ce_in_round: bool,
    /// equivalent to BBR.loss_events_in_round: lost packets in the current loss round trip, for
    /// the STARTUP high-loss exit's BBRStartupFullLossCnt criterion. Reset at each loss-round
    /// boundary, with the congestion signals, and by a spurious-loss undo.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.3>
    loss_events_in_round: u64,
    /// The time when loss was first detected, causing the connection to enter fast recovery. A
    /// congestion event for a packet sent after this time starts a new recovery episode, while
    /// losses of packets sent at or before it belong to the episode already underway.
    /// <https://datatracker.ietf.org/doc/html/rfc9002#section-7.3.2>
    recovery_start_time: Option<Instant>,
    /// `round_count` when the connection entered fast recovery, used for the "in fast recovery
    /// for at least one full packet-timed round trip" criterion of the STARTUP high-loss exit.
    /// An episode that follows on from the last, without leaving recovery, keeps it.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.3>
    recovery_start_round: u64,
    /// Whether the connection is currently in fast recovery, the first criterion of the STARTUP
    /// high-loss exit. Cleared once a packet sent after `recovery_start_time` is acknowledged.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.3>
    in_recovery: bool,
    /// Whether BBR has responded to CE marks in the current recovery episode. It limits that
    /// response to once per episode, and a marked episode's congestion is real, so its losses
    /// are not undone as spurious.
    ce_in_recovery: bool,
    /// equivalent to T_reno_bound: round-trip bound for the Reno-coexistence probe timer,
    /// re-picked from [`RENO_ROUNDS_BOUNDS`] each time the probe wait is randomized
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.8.2>
    reno_rounds_bound: u64,
    /// equivalent to BBR.probe_rtt_done_stamp: timestamp when probe RTT state is finished
    probe_rtt_done_stamp: Option<Instant>,
    /// equivalent to BBR.probe_rtt_round_done: set once per round when BBR.probe_rtt_done_stamp to
    /// check if we need to switch state
    probe_rtt_round_done: bool,
    /// equivalent to BBR.prior_cwnd: cwnd from last round
    prior_cwnd: u64,
    /// equivalent to BBR.loss_round_start: flag set to true at the very beginning of a round where
    /// loss occurred
    loss_round_start: bool,
    /// equivalent to BBR.drain_start_round: The value of round_count when Drain state started.
    drain_start_round: u64,
    /// Number of ack-eliciting packets the peer may receive before sending an immediate ACK,
    /// as requested via the QUIC ACK frequency extension. Used when computing `offload_budget`
    /// per <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.8.2>.
    ack_eliciting_threshold: u64,
    /// `max_ack_delay` we requested the peer to use via the QUIC ACK frequency extension.
    /// Used when computing `offload_budget` per
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.8.2>.
    max_ack_delay: Duration,
    /// Reads bottleneck queue growth from the peer's receive timestamps, when
    /// [`Config::delay_bound`] is set.
    delay: Option<delay::Detector>,
    /// The delay bound's ceiling on BBR.bw: the most the path delivered without its queue
    /// growing. Infinite until the queue first grows or the RTT-based lossless capacity-drop
    /// detector acts.
    bw_delay: f64,
    /// C.delivered when the delay bound last acted, which it does once per round trip.
    delay_round_delivered: u64,
    /// The RTT-based lossless capacity-drop detector, enabled by [`Config::kbr`], until the peer's
    /// receive timestamps hand `bw_delay` to the delay bound.
    rtt_step_down: Option<RttStepDown>,
    /// KBR keeps classifying media losses even when timestamps take over queue detection.
    kbr: Option<KbrPath>,
    #[cfg(feature = "_ablation")]
    ablation: Ablation,
}

/// The RTT-based lossless capacity-drop detector: its lifecycle and the round it is measuring.
#[derive(Debug, Clone, Copy, Default)]
struct RttStepDown {
    phase: StepDownPhase,
    round: StepDownRound,
}

#[derive(Debug, Clone, Copy, Default)]
struct KbrPath {
    /// When the latest sampled ACK arrived, in this round or an earlier one.
    last_ack: Option<Instant>,
    /// The transport smooths samples after removing the peer's reported ACK delay.
    smoothed_rtt: Duration,
    /// Startup losses discounted from the model during the current loss round.
    discounted: u8,
    /// Lowest nonzero RTT on this path, even across BBR filter restarts.
    path_min_rtt: Option<Duration>,
}

/// Lifecycle of the RTT-based lossless capacity-drop detector.
#[derive(Debug, Clone, Copy, Default)]
enum StepDownPhase {
    /// One steady round suffices. Waiting for another measures the queue built by stale pacing.
    #[default]
    Watching,
    /// Applied a tentative `bw_delay` cut; waiting out the round whose packets were sent before
    /// it, which say nothing of whether it drained the queue.
    Cut {
        prev_rtt: Duration,
        /// `bw_delay` before the cut, which lifting it restores.
        prev_bw_delay: f64,
    },
    /// Measuring a round of packets sent after the cut, to verify the standing queue shrank below
    /// `prev_rtt`.
    Verifying {
        prev_rtt: Duration,
        prev_bw_delay: f64,
    },
    /// Competing loss-based traffic or a propagation-RTT increase prevented draining; `bw_delay`
    /// stays lifted until a lossless round sees the standing queue clear.
    StandingDown,
}

/// What the RTT-based detector saw over one round.
#[derive(Debug, Clone, Copy)]
struct StepDownRound {
    /// The least RTT sampled: the standing queue's floor.
    min_rtt: Option<Duration>,
    /// The longest an ACK's packet waited with no other ACK arriving. A standing queue keeps
    /// delivering, so its ACKs arrive throughout the RTT it inflates. A stalled host, at either
    /// end, hears nothing and then everything at once, so this much of an RTT is no queue.
    silence: Duration,
    /// The most delivery rate sampled: the bottleneck's ceiling.
    max_bw: f64,
    /// Whether a packet was declared lost.
    loss: bool,
    /// Whether no probe shaped the round: every ACK arrived in ProbeBW or Startup, outside a
    /// Startup or ProbeBW_UP the flow had the data to fill, and carried no trailing feedback from
    /// the preceding ProbeBW_UP.
    steady: bool,
    /// Whether the round opened as Drain ended. Its packets left at Drain's pace into the queue
    /// Drain was emptying, so its low delivery rate is no capacity drop. It can still verify a cut,
    /// since those packets left after it.
    after_drain: bool,
    /// Whether any sample was application-limited.
    app_limited: bool,
    /// When the round's first ACK arrived, and the RTT it sampled.
    first: Option<(Instant, Duration)>,
}

impl Default for StepDownRound {
    fn default() -> Self {
        Self {
            min_rtt: None,
            silence: Duration::ZERO,
            max_bw: 0.0,
            loss: false,
            steady: true,
            after_drain: false,
            app_limited: false,
            first: None,
        }
    }
}

impl StepDownRound {
    /// Whether the round, closed by an ACK at `now` sampling `rtt`, was delivered well below the
    /// rate it was sent at: its ACKs span as much more time than its sends as the RTT grew. Growth
    /// within `max_ack_delay` may be the peer's delayed ACK, as for sparse media's lone packets.
    ///
    /// This reads a slowed path under an application-limited flow, whose delivery rate is always
    /// below `BBR.bw`. A longer route or a queue another flow already built raises the RTT
    /// without spreading the round, so neither counts.
    fn outran_path(&self, now: Instant, rtt: Duration, max_ack_delay: Duration) -> bool {
        let Some((first, first_rtt)) = self.first else {
            return false;
        };
        let growth = rtt.saturating_sub(first_rtt);
        let acked = now.saturating_duration_since(first);
        let sent = acked.saturating_sub(growth);
        growth > max_ack_delay && sent.as_secs_f64() < STEP_DOWN_BW_RATIO * acked.as_secs_f64()
    }
}

impl Bbr3 {
    /// equivalent to BBROnInit <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.2.1>
    fn new(config: Arc<Config>, init: Init) -> Self {
        let probe_rng = Pcg32::seed_from_u64(init.seed);
        let smss = Ord::min(
            Ord::max(MIN_MAX_DATAGRAM_SIZE, init.mtu) as u64,
            MAX_DATAGRAM_SIZE,
        );
        let min_pipe_cwnd = 4 * smss;
        // The 1200-based default may not hold one datagram of a larger MTU, which would block
        // the first packet with nothing in flight to ever open the window.
        let initial_cwnd = config.initial_window.max(min_pipe_cwnd);
        // the calculation for initial pacing rate described here <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.2>
        let nominal_bandwidth = initial_cwnd as f64 / 0.001;
        let pacing_rate = STARTUP_PACING_GAIN * nominal_bandwidth;
        Self {
            smss,
            initial_cwnd,
            delivered: 0,
            inflight: 0,
            is_cwnd_limited: false,
            cwnd_limited_this_round: false,
            cwnd: initial_cwnd,
            pacing_rate,
            pacer: Pacer::new(init.rtt, initial_cwnd, init.mtu, init.now),
            // Keep the first flight conservative until an ACK measures the path's RTT.
            send_quantum: smss,
            pacing_gain: STARTUP_PACING_GAIN,
            startup_pacing_gain: STARTUP_PACING_GAIN,
            default_pacing_gain: DEFAULT_PACING_GAIN,
            probe_bw_down_pacing_gain: PROBE_BW_DOWN_PACING_GAIN,
            probe_bw_up_pacing_gain: PROBE_BW_UP_PACING_GAIN,
            drain_pacing_gain: DRAIN_PACING_GAIN,
            pacing_margin_percent: PACING_MARGIN_PERCENT,
            cwnd_gain: DEFAULT_CWND_GAIN,
            default_cwnd_gain: DEFAULT_CWND_GAIN,
            probe_rng,
            probe_bw_up_cwnd_gain: PROBE_BW_UP_CWND_GAIN,
            state: BbrState::Startup,
            undo_state: None,
            round_count: 0,
            round_start: true,
            next_round_delivered: 0,
            idle_restart: false,
            min_pipe_cwnd, /* 4 * C.SMSS as defined in <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.8> */
            max_bw: 0.0,
            bw_shortterm: f64::INFINITY,
            undo_bw_shortterm: f64::INFINITY,
            bw: 0.0,
            min_rtt: Duration::from_secs(u64::MAX),
            bdp: 0,
            extra_acked: 0,
            offload_budget: 0,
            max_inflight: 0,
            inflight_longterm: u64::MAX,
            undo_inflight_longterm: u64::MAX,
            inflight_shortterm: u64::MAX,
            undo_inflight_shortterm: u64::MAX,
            bw_latest: 0.0,
            inflight_latest: 0,
            max_bw_filter: CycleMax::default(),
            aged_bw_filter: CycleMax::default(),
            aged_bw_stamp: None,
            extra_acked_interval_start: None,
            extra_acked_delivered: 0,
            extra_acked_filter: MaxFilter::new(EXTRA_ACKED_FILTER_LEN as u64),
            full_bw_reached: false,
            has_seen_rtt: false,
            full_bw_now: false,
            full_bw: 0.0,
            full_bw_count: 0,
            app_limited_rounds: 0,
            min_rtt_stamp: None,
            min_rtt_expired: false,
            min_rtt_filter_len: MIN_RTT_FILTER_LEN,
            // Infinity, as for `min_rtt`: a min filter zero-initialized is never lowered.
            later_min_rtt: Duration::from_secs(u64::MAX),
            probe_rtt_cwnd_gain: PROBE_RTT_CWND_GAIN,
            probe_rtt_duration: Duration::from_millis(PROBE_RTT_DURATION_MS),
            probe_rtt_cwnd: u64::MAX,
            probe_rtt_skip_app_limited: false,
            probe_rtt_congested: None,
            undo_probe_rtt_congested: None,
            rs: None,
            ack_rs: None,
            rounds_since_bw_probe: 0,
            bw_probe_wait: Duration::ZERO,
            bw_probe_fill: ProbeFill::Waiting,
            bw_probe_fill_stamp: None,
            bw_probe_up_rounds: 0,
            bw_probe_up_acked: 0,
            probe_up_acked_per_inc: 0,
            cycle_stamp: None,
            is_bw_probe_stopping: false,
            check_probe_loss: false,
            prev_probe_too_high: false,
            undo_prev_probe_too_high: false,
            prev_probe_precautionary: false,
            undo_prev_probe_precautionary: false,
            loss_events_in_round: 0,
            recovery_start_time: None,
            recovery_start_round: 0,
            in_recovery: false,
            ce_in_recovery: false,
            reno_rounds_bound: RENO_ROUNDS_BOUNDS[0],
            loss_round_delivered: 0,
            loss_marks: None,
            loss_in_round: false,
            ce_in_round: false,
            probe_rtt_done_stamp: None,
            probe_rtt_round_done: false,
            prior_cwnd: 0,
            loss_round_start: false,
            drain_start_round: 0,
            // Conservative defaults that match RFC 9000 §13.2.2 behavior (ACK every other
            // ack-eliciting packet) and the default QUIC `max_ack_delay` of 25ms. Overridden
            // when the connection supplies peer ACK-frequency parameters.
            ack_eliciting_threshold: 1,
            max_ack_delay: Duration::from_millis(25),
            delay: config.delay_bound.then(delay::Detector::default),
            bw_delay: f64::INFINITY,
            delay_round_delivered: 0,
            rtt_step_down: config.kbr.then(RttStepDown::default),
            kbr: config.kbr.then(KbrPath::default),
            #[cfg(feature = "_ablation")]
            ablation: config.ablation.clone(),
        }
    }

    /// The application-limited aged estimate, or infinite with the `_ablation` feature's
    /// [`Config::aged_estimate`] off, so every minimum it joins falls back to BBR.max_bw.
    fn aged_bw(&self) -> f64 {
        #[cfg(feature = "_ablation")]
        if self.ablation.no_aged_estimate {
            return f64::INFINITY;
        }
        self.aged_bw_filter.max()
    }

    /// Whether an application-limited flow may skip a due ProbeRTT, which only the
    /// `_ablation` feature's [`Config::probe_rtt_skip`] turns off.
    fn skips_probe_rtt(&self) -> bool {
        #[cfg(feature = "_ablation")]
        if self.ablation.no_probe_rtt_skip {
            return false;
        }
        self.probe_rtt_skip_app_limited
    }

    /// equivalent to BBRUpdateModelAndState <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.2.3>
    ///
    /// `prior_delivered` is P.delivered of the packet the ACK's sample came from, and
    /// `app_limited` the transport's report that the application ran out of data.
    fn update_model_and_state(
        &mut self,
        prior_delivered: u64,
        newly_acked: u64,
        app_limited: bool,
        now: Instant,
        delivery: &mut Delivery,
    ) {
        self.update_latest_delivery_signals();
        self.update_congestion_signals(prior_delivered, app_limited, now);
        self.update_ack_aggregation(newly_acked, now);
        self.check_full_bw_reached();
        self.check_startup_done();
        self.check_drain_done(now);
        self.update_probe_bw_cycle_phase(newly_acked, now);
        self.update_min_rtt(now);
        self.check_probe_rtt(now, delivery);
        self.advance_latest_delivery_signals();
        self.bound_bw_for_model();
    }

    /// equivalent to BBRUpdateLatestDeliverySignals <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.3>
    fn update_latest_delivery_signals(&mut self) {
        self.loss_round_start = false;
        if let Some(rate_sample) = self.rs {
            self.bw_latest = [self.bw_latest, rate_sample.delivery_rate]
                .iter()
                .copied()
                .fold(f64::NAN, f64::max);
            self.inflight_latest = Ord::max(self.inflight_latest, rate_sample.delivered);

            if rate_sample.prior_delivered >= self.loss_round_delivered {
                self.loss_round_delivered = self.delivered;
                self.loss_round_start = true;
            }
        }
    }

    /// equivalent to BBRUpdateCongestionSignals <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.3>
    fn update_congestion_signals(&mut self, prior_delivered: u64, app_limited: bool, now: Instant) {
        self.update_max_bw(prior_delivered, app_limited, now);
        if !self.loss_round_start {
            return;
        }
        self.adapt_lower_bounds_from_congestion();
        self.loss_in_round = false;
        self.ce_in_round = false;
    }

    /// equivalent to BBRUpdateMaxBw <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.5>
    ///
    /// The draft discards an application-limited sample below BBR.max_bw and advances the window
    /// only as a probe ends, as Linux BBRv3 and QUICHE BBR2 do. A flow the application holds
    /// below its estimate never probes, so its readers would keep a maximum the path may have
    /// long since lost. So the estimate it reports reads a second window, which also admits
    /// application-limited samples while the transport reports the application ran out of data,
    /// one of which advances it once per [`APP_LIMITED_CYCLE`]. A sample below the maximum
    /// cannot lower it within the window, so the estimate falls only as the window ages, to the
    /// most the flow has delivered since. Samples the controller marks application-limited
    /// itself, as ProbeRTT does, still follow the draft, as does one that delivered a single
    /// packet: it measures the round trip rather than the path, so keep-alives across an idle
    /// period never age the window.
    ///
    /// BBR.max_bw itself follows the draft. It paces and sizes the window for whatever the
    /// application sends next, and the most a flow delivered while its application held it back
    /// says nothing of the path: aged to that, a backlog, such as a relay's after a blackout,
    /// drains at the application's old rate until a probe finds the path again.
    fn update_max_bw(&mut self, prior_delivered: u64, app_limited: bool, now: Instant) {
        self.update_round(prior_delivered);
        let Some(rate_sample) = self.rs else {
            return;
        };
        if rate_sample.delivery_rate <= 0.0 {
            return;
        }
        let rate = rate_sample.delivery_rate.round();
        if !rate_sample.is_app_limited || rate_sample.delivery_rate >= self.max_bw {
            self.max_bw_filter.update(rate);
            self.max_bw = self.max_bw_filter.max();
        }
        let starved =
            app_limited && rate_sample.is_app_limited && rate_sample.delivered > self.smss;
        let stamp = *self.aged_bw_stamp.get_or_insert(now);
        if starved && now >= stamp.checked_add(APP_LIMITED_CYCLE).unwrap_or(stamp) {
            self.aged_bw_filter.advance();
            self.aged_bw_stamp = Some(now);
        }
        if starved
            || !rate_sample.is_app_limited
            || rate_sample.delivery_rate >= self.aged_bw_filter.max()
        {
            self.aged_bw_filter.update(rate);
        }
    }

    /// equivalent to BBRUpdateRound <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.1>
    fn update_round(&mut self, prior_delivered: u64) {
        if prior_delivered >= self.next_round_delivered {
            self.start_round();
            // Snapshot the just-ended round's cwnd-limited status for this round's decisions, then
            // reset the accumulator for the new round.
            self.is_cwnd_limited = self.cwnd_limited_this_round;
            self.cwnd_limited_this_round = false;
            self.round_count += 1;
            self.rounds_since_bw_probe += 1;
            self.round_start = true;
        } else {
            self.round_start = false;
        }
    }

    /// equivalent to IsProbingBW <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
    fn is_probing_bw(&self) -> bool {
        matches!(
            self.state,
            BbrState::Startup | BbrState::ProbeBw(ProbeBwSubstate::Refill | ProbeBwSubstate::Up)
        )
    }

    /// equivalent to BBRAdaptLowerBoundsFromCongestion <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.3>
    fn adapt_lower_bounds_from_congestion(&mut self) {
        if (self.loss_in_round || self.ce_in_round) && !self.is_probing_bw() {
            self.init_lower_bounds();
            self.loss_lower_bounds();
        }
    }

    /// equivalent to BBRInitLowerBounds <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.3>
    fn init_lower_bounds(&mut self) {
        if self.bw_shortterm == f64::INFINITY {
            self.bw_shortterm = self.max_bw;
        }
        if self.inflight_shortterm == u64::MAX {
            self.inflight_shortterm = self.cwnd;
        }
    }

    /// equivalent to BBRLossLowerBounds <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.3>
    fn loss_lower_bounds(&mut self) {
        // gives max of both f64
        self.bw_shortterm = [self.bw_latest, BETA * self.bw_shortterm]
            .iter()
            .copied()
            .fold(f64::NAN, f64::max);
        self.inflight_shortterm = Ord::max(
            self.inflight_latest,
            (BETA * self.inflight_shortterm as f64) as u64,
        );
    }

    /// equivalent to BBRUpdateACKAggregation <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.9>
    ///
    /// The delay bound expects delivery at BBR.bw without its own `bw_delay`: pacing below the
    /// delivery rate to drain a queue delivers faster than that bound while the queue lasts,
    /// which is not ACK aggregation, and taking it as such inflates the window.
    fn update_ack_aggregation(&mut self, newly_acked: u64, now: Instant) {
        let interval;
        if let Some(extra_acked_interval_start) = self.extra_acked_interval_start {
            interval = now - extra_acked_interval_start;
        } else {
            interval = Duration::from_secs(0);
        }
        let bw = match self.bw_delay.is_finite() {
            true => self.max_bw.min(self.bw_shortterm),
            false => self.bw,
        };
        let mut expected_delivered = (bw * interval.as_secs_f64()) as u64;
        if self.extra_acked_delivered <= expected_delivered {
            self.extra_acked_delivered = 0;
            self.extra_acked_interval_start = Some(now);
            expected_delivered = 0;
        }
        self.extra_acked_delivered = self.extra_acked_delivered.saturating_add(newly_acked);

        let mut extra = self
            .extra_acked_delivered
            .saturating_sub(expected_delivered);
        extra = Ord::min(extra, self.cwnd);
        if self.full_bw_reached {
            self.extra_acked_filter.update_max(self.round_count, extra);
            self.extra_acked = self.extra_acked_filter.get_max();
        } else if self.round_start {
            self.extra_acked = extra;
        } else {
            self.extra_acked = Ord::max(self.extra_acked, extra);
        }
    }

    /// equivalent to BBRCheckFullBWReached <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.2>
    ///
    /// The draft checks only the ACK that starts a round, so under ACK aggregation a plateau can
    /// be three low samples that happened to land on round starts while the ACKs between them
    /// still grew. As Linux BBRv3 does, any ACK whose sample grew 25% resets the baseline, and
    /// only round starts count plateau rounds. An application-limited sample neither resets nor
    /// counts, and only round starts count it toward `app_limited_rounds`.
    /// <https://github.com/google/bbr/blob/90210de4b779d40496dee0b89081780eeddf2a60/net/ipv4/tcp_bbr.c#L1924-L1948>
    fn check_full_bw_reached(&mut self) {
        if self.full_bw_now {
            return;
        }
        if let Some(rate_sample) = self.rs {
            if rate_sample.is_app_limited {
                if self.round_start {
                    self.app_limited_rounds += 1;
                }
                return;
            }
            if self.round_start {
                self.app_limited_rounds = 0;
            }
            if rate_sample.delivery_rate >= self.full_bw * FULL_BW_GROWTH {
                self.reset_full_bw();
                self.full_bw = rate_sample.delivery_rate;
                return;
            }
        }
        if !self.round_start {
            return;
        }
        self.full_bw_count += 1;
        self.full_bw_now = self.full_bw_count >= MAX_FULL_BW_COUNT;
        if self.full_bw_now {
            self.full_bw_reached = true;
        }
    }

    /// equivalent to BBRCheckStartupDone <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.1>
    fn check_startup_done(&mut self) {
        self.check_startup_high_loss();
        if self.state == BbrState::Startup && self.full_bw_reached {
            self.enter_drain();
        }
    }

    /// equivalent to BBRCheckStartupHighLoss <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.3>
    fn check_startup_high_loss(&mut self) {
        if self.full_bw_reached || !self.loss_round_start {
            return;
        }

        // Even a shallow FIFO can drop a packet from every frame at base
        // RTT. Count all losses toward leaving Startup's high pacing gain.
        let discounted = self
            .kbr
            .as_mut()
            .map_or(0, |path| u64::from(std::mem::take(&mut path.discounted)));
        let losses = self.loss_events_in_round.saturating_add(discounted);
        // All three criteria of section 5.3.1.3 must hold: at least one full packet-timed round
        // trip spent in fast recovery, a round-trip loss rate above `LOSS_THRESH`
        // (`is_inflight_too_high`), and at least `STARTUP_FULL_LOSS_CNT` lost packets within
        // that round trip.
        if self.in_recovery_for_a_full_round()
            && losses >= STARTUP_FULL_LOSS_CNT
            && self.is_inflight_too_high()
        {
            // Only congestion losses establish a capacity limit. Otherwise a
            // high-rate encoder on Wi-Fi can lose six packets in a round and
            // pin future probes to its own application-limited flight.
            if self.loss_events_in_round >= STARTUP_FULL_LOSS_CNT {
                self.inflight_longterm = self.bdp.max(self.inflight_latest);
                if let Some(rs) = self.rs {
                    self.inflight_longterm = self.inflight_longterm.max(rs.delivered);
                }
            }
            self.undo_state = Some(BbrState::Startup);
            self.full_bw_reached = true;
            self.full_bw_now = true;
        }
    }

    /// First criterion of BBRCheckStartupHighLoss: "the connection has been in fast recovery
    /// for at least one full packet-timed round trip"
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.3>
    fn in_recovery_for_a_full_round(&self) -> bool {
        self.in_recovery && self.round_count > self.recovery_start_round
    }

    /// A packet was declared lost: enter fast recovery, unless that packet was sent at or before
    /// the start of the episode already underway and so belongs to it.
    /// <https://datatracker.ietf.org/doc/html/rfc9002#section-7.3.2>
    fn enter_recovery(&mut self, now: Instant, sent: Instant) {
        if self.recovery_start_time.is_some_and(|start| sent <= start) {
            return;
        }
        // An episode that begins before the last one ends, as one does on the ACK that would
        // have ended it, its losses reported first, continues the recovery without restoring the
        // window, as Linux stays in Recovery.
        if !self.in_recovery {
            self.recovery_start_round = self.round_count;
        }
        // Not also per loss round, as draft-07's NoteLoss does: that contradicts its own prose
        // and Linux's bbr_ssthresh, and would save a model this episode already cut.
        self.save_state_upon_loss();
        self.recovery_start_time = Some(now);
        self.in_recovery = true;
        self.ce_in_recovery = false;
    }

    /// Fast recovery ends when a packet sent after it began is acknowledged.
    /// <https://datatracker.ietf.org/doc/html/rfc9002#section-7.3.2>
    fn check_recovery_done(&mut self, sent: Instant) {
        if self.in_recovery && self.recovery_start_time.is_some_and(|start| sent > start) {
            self.restore_cwnd();
            self.in_recovery = false;
        }
    }

    /// equivalent to BBREnterDrain <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.2>
    ///
    /// Clears the congestion signals as Linux does, so the loss or CE mark that ended Startup is
    /// charged once, not again by the next loss round in Drain.
    fn enter_drain(&mut self) {
        self.reset_congestion_signals();
        // Startup's window outgrew any step-down cut, so its standing queue was no verdict. From
        // here the cut bounds the window, so it is on trial like any other.
        if let Some(detector) = &mut self.rtt_step_down
            && self.bw_delay.is_finite()
            && let Some(rs) = self.rs
        {
            detector.phase = StepDownPhase::Cut {
                prev_rtt: rs.rtt,
                prev_bw_delay: f64::INFINITY,
            };
        }
        self.state = BbrState::Drain;
        self.pacing_gain = self.drain_pacing_gain;
        self.cwnd_gain = self.default_cwnd_gain;
        self.drain_start_round = self.round_count;
    }

    /// equivalent to BBRCheckDrainDone <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.2>
    ///
    /// `Inflight(1.0)` takes BBR.bw, so a loss in Drain that lowers `bw_shortterm` also lowers
    /// the level Drain must reach.
    fn check_drain_done(&mut self, now: Instant) {
        if self.state == BbrState::Drain
            && (self.inflight <= self.get_inflight(self.bw, 1.0)
                || self.round_count > self.drain_start_round + 3)
        {
            self.enter_probe_bw(now);
        }
    }

    /// equivalent to BBREnterProbeBW <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
    fn enter_probe_bw(&mut self, now: Instant) {
        self.cwnd_gain = self.default_cwnd_gain;
        self.start_probe_bw_down(now);
    }

    /// equivalent to BBRUpdateProbeBWCyclePhase <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
    fn update_probe_bw_cycle_phase(&mut self, newly_acked: u64, now: Instant) {
        if !self.full_bw_reached {
            return;
        }
        if self.adapt_long_term_model(newly_acked, now) {
            return;
        }
        let state = self.state;
        match state {
            BbrState::ProbeBw(ProbeBwSubstate::Down) => {
                if self.maybe_enter_probe_bw_refill(now) {
                    return;
                }
                if self.maybe_update_budget_and_time_to_cruise() {
                    self.start_probe_bw_cruise();
                }
            }
            BbrState::ProbeBw(ProbeBwSubstate::Cruise) if self.maybe_enter_probe_bw_refill(now) => {
            }
            BbrState::ProbeBw(ProbeBwSubstate::Refill) if self.round_start => {
                self.check_probe_loss = true;
                self.start_probe_bw_up();
            }
            BbrState::ProbeBw(ProbeBwSubstate::Up) if self.maybe_go_down(newly_acked) => {
                self.prev_probe_too_high = false;
                self.start_probe_bw_down(now);
            }
            BbrState::ProbeBw(ProbeBwSubstate::Up) => self.maybe_fill_probe_bw_up(now),
            _ => {}
        }
    }

    /// Lets an application-limited sender fill this ProbeBW_UP once `bw_probe_wait` has passed
    /// since the last one it filled
    ///
    /// Checked through the phase rather than as it starts: a ProbeBW_UP left unfilled sees only
    /// application-limited samples, so it lasts until a loss, and would otherwise hold off the
    /// next one indefinitely.
    fn maybe_fill_probe_bw_up(&mut self, now: Instant) {
        let due = self
            .bw_probe_fill_stamp
            .is_none_or(|stamp| now > stamp.checked_add(self.bw_probe_wait).unwrap_or(stamp));
        if self.bw_probe_fill == ProbeFill::Waiting && due {
            self.bw_probe_fill = ProbeFill::Available;
            self.bw_probe_fill_stamp = Some(now);
        }
    }

    /// equivalent to BBRAdaptLongTermModel <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9-9>
    ///
    /// The probe's feedback ends once, on the first round after it stops, so later losses are not
    /// taken as probe feedback and later rounds do not age the max-bw window again. Returns
    /// whether clean feedback from a precautionary probe started a new refill.
    fn adapt_long_term_model(&mut self, newly_acked: u64, now: Instant) -> bool {
        if self.is_bw_probe_stopping && self.round_start {
            if let Some(detector) = &mut self.rtt_step_down {
                detector.round.steady = false;
            }
            self.check_probe_loss = false;
            self.is_bw_probe_stopping = false;
            if let BbrState::ProbeBw(_) = self.state
                && let Some(rate_sample) = self.rs
                && !rate_sample.is_app_limited
            {
                self.advance_max_bw_filter(now);
            }
            // A precautionary stop waits for this one round of feedback, and no later.
            let precautionary = std::mem::take(&mut self.prev_probe_precautionary);
            if let BbrState::ProbeBw(_) = self.state
                && precautionary
                && !self.prev_probe_too_high
            {
                self.start_probe_bw_refill();
                return true;
            }
        }
        if !self.is_inflight_too_high() {
            if self.inflight_longterm == u64::MAX {
                return false;
            }
            if let Some(rate_sample) = self.rs
                && rate_sample.tx_in_flight > self.inflight_longterm
            {
                self.inflight_longterm = rate_sample.tx_in_flight;
            }
            if self.state == BbrState::ProbeBw(ProbeBwSubstate::Up) {
                self.probe_inflight_long_term_upward(newly_acked);
            }
        }
        false
    }

    /// equivalent to BBRAdvanceMaxBwFilter <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.6>
    ///
    /// A probe's end ages the reported estimate's window too, which restarts its own cycle.
    fn advance_max_bw_filter(&mut self, now: Instant) {
        self.max_bw_filter.advance();
        self.max_bw = self.max_bw_filter.max();
        self.aged_bw_filter.advance();
        self.aged_bw_stamp = Some(now);
    }

    /// equivalent to BBRIsTimeToProbeBW <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.8.3>
    fn maybe_enter_probe_bw_refill(&mut self, now: Instant) -> bool {
        if self.has_elapsed_in_phase(self.bw_probe_wait, now)
            || self.is_reno_coexistence_probe_time()
        {
            self.start_probe_bw_refill();
            return true;
        }
        false
    }

    /// equivalent to BBRHasElapsedInPhase <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
    fn has_elapsed_in_phase(&mut self, interval: Duration, now: Instant) -> bool {
        if let Some(cycle_stamp) = self.cycle_stamp {
            now > cycle_stamp.checked_add(interval).unwrap_or(cycle_stamp)
        } else {
            true
        }
    }

    /// equivalent to BBRIsRenoCoexistenceProbeTime <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.8.3>
    ///
    /// `reno_bdp = min(BBR.bdp, C.cwnd)` is a packet count in the spec, which quotes the BDPs it
    /// bounds against in packets ("25Mbps * 30 ms / (1514 bytes) ~= 62 packets"), so convert from
    /// bytes before comparing against a round count, rounding up as Linux does.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.8.2>
    fn is_reno_coexistence_probe_time(&self) -> bool {
        let reno_rounds = self.target_inflight().div_ceil(self.smss);
        let rounds = Ord::min(reno_rounds, self.reno_rounds_bound);
        self.rounds_since_bw_probe >= rounds
    }

    /// equivalent to BBRStartProbeBW_REFILL <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
    fn start_probe_bw_refill(&mut self) {
        // Down still judges trailing losses from the previous probe. Every
        // route into Refill starts a new one, subject to the same fill timer.
        self.bw_probe_fill = ProbeFill::Waiting;
        self.reset_short_term_model();
        self.bw_probe_up_rounds = 0;
        self.bw_probe_up_acked = 0;
        self.prev_probe_precautionary = false;
        self.is_bw_probe_stopping = false;
        self.start_round();
        self.cwnd_gain = self.default_cwnd_gain;
        self.pacing_gain = self.default_pacing_gain;
        self.state = BbrState::ProbeBw(ProbeBwSubstate::Refill);
    }

    /// equivalent to BBRIsTimeToCruise <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
    ///
    /// The one `Inflight` the draft computes from BBR.max_bw rather than BBR.bw, here capped by
    /// `bw_delay`: once the delay bound or KBR's step-down has measured the path slower than a
    /// stale max_bw, Down drains the queue to that rate's BDP instead of the old rate's.
    fn maybe_update_budget_and_time_to_cruise(&mut self) -> bool {
        if self.inflight > self.inflight_with_headroom() {
            return false;
        }
        if self.inflight > self.get_inflight(self.max_bw.min(self.bw_delay), 1.0) {
            return false;
        }
        true
    }

    /// equivalent to BBRInflight <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.2>
    ///
    /// Takes the bandwidth explicitly, since the draft's callers pass BBR.bw or BBR.max_bw.
    fn get_inflight(&mut self, bw: f64, gain: f64) -> u64 {
        let inflight_cap = self.bdp_multiple(bw, gain);
        self.quantization_budget(inflight_cap)
    }

    /// equivalent to BBRIsTimeToGoDown <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
    fn maybe_go_down(&mut self, newly_acked: u64) -> bool {
        // The ACK's bytes still count as in flight, as Linux's `prior_in_flight` does.
        let pre_ack_inflight = self.inflight.saturating_add(newly_acked);
        if self.prev_probe_too_high && pre_ack_inflight >= self.inflight_longterm {
            self.prev_probe_precautionary = true;
            return true;
        }
        if self.is_cwnd_limited && self.cwnd >= self.inflight_longterm {
            self.reset_full_bw();
            if let Some(rate_sample) = self.rs {
                self.full_bw = rate_sample.delivery_rate;
            }
        } else if self.full_bw_now {
            return true;
        }
        false
    }

    /// equivalent to BBRProbeInflightLongtermUpward <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9-9>
    ///
    /// Growing in whole packets lets the cwnd catch up between increments, so PROBE_UP sees the
    /// cwnd reach `inflight_longterm` and keeps probing while that bound is what limits it. Once
    /// `probe_up_acked_per_inc` falls to its SMSS floor, each ACK grows the bound before the cwnd
    /// follows, so late rounds no longer reset the plateau check. The draft and Linux do the same.
    fn probe_inflight_long_term_upward(&mut self, newly_acked: u64) {
        if !self.is_cwnd_limited || self.cwnd < self.inflight_longterm {
            return;
        }
        self.bw_probe_up_acked = self.bw_probe_up_acked.saturating_add(newly_acked);
        if self.bw_probe_up_acked >= self.probe_up_acked_per_inc && self.probe_up_acked_per_inc > 0
        {
            let delta = self.bw_probe_up_acked / self.probe_up_acked_per_inc;
            self.bw_probe_up_acked -= delta * self.probe_up_acked_per_inc;
            self.inflight_longterm = self
                .inflight_longterm
                .saturating_add(delta.saturating_mul(self.smss));
        }
        if self.round_start {
            self.raise_inflight_long_term_slope();
        }
    }

    /// equivalent to BBRUpdateMinRTT <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.4.3>
    ///
    /// The draft stamps BBR.min_rtt_stamp at connection init, so the first ProbeRTT falls due one
    /// BBR.MinRTTFilterLen later. Before the first ack there is no RTT sample to stamp, so an
    /// unset stamp counts as not yet expired and the first sample starts the filter. Counting it
    /// as expired instead would dip every connection into ProbeRTT on its very first ack, and so
    /// into `min_pipe_cwnd`, since `bw` is still 0.
    ///
    /// An application-limited flow without congestion since the stamp skips the due ProbeRTT,
    /// as QUICHE BBRv1's kBBR8 does, which spares media its periodic window cut. Its near-floor
    /// kBBR7 also requires an application-limited interval, so kBBR8 covers it.
    /// Congestion denies the skip only while the lowest sample since its latest signal sits
    /// above [`SIMILAR_MIN_RTT`] of BBR.min_rtt, as QUICHE's `probe_rtt_skipped_if_similar_rtt_`
    /// does: a flow beside a full queue measures that queue, while one whose samples returned to
    /// BBR.min_rtt has none to drain. A one-off overflow, such as a startup overshoot, would
    /// otherwise cut a media flow below its own rate for a round and leave it a backlog that it
    /// drains only at its application-limited estimate, seconds behind live.
    /// <https://quiche.googlesource.com/quiche.git/+/59748eb0effcf74602957379bf5a8ce0f5aec770/quic/core/congestion_control/bbr_sender.cc>
    /// A skip adopts the expired window's lowest sample after the one that set BBR.min_rtt, so a
    /// base RTT that rose is learned without ProbeRTT: an application-limited flow keeps little
    /// queue of its own in its samples. An idle restart keeps the draft's free refresh instead,
    /// sampling the drained path directly.
    fn update_min_rtt(&mut self, now: Instant) {
        self.min_rtt_expired = self
            .min_rtt_stamp
            .is_some_and(|stamp| now > stamp.checked_add(self.min_rtt_filter_len).unwrap_or(stamp));
        if self.min_rtt_expired {
            self.probe_rtt_cwnd = self.bdp_multiple(self.bw, self.probe_rtt_cwnd_gain);
        }
        let Some(rate_sample) = self.rs else {
            return;
        };
        if let Some(congested) = &mut self.probe_rtt_congested {
            *congested = Ord::min(*congested, rate_sample.rtt);
        }
        let queued = self.probe_rtt_congested.is_some_and(|congested| {
            congested.as_secs_f64() > self.min_rtt.as_secs_f64() * SIMILAR_MIN_RTT
        });
        if self.min_rtt_expired && !self.idle_restart && self.skips_probe_rtt() && !queued {
            self.min_rtt_expired = false;
            self.min_rtt = Ord::min(self.later_min_rtt, rate_sample.rtt);
            self.set_min_rtt_stamp(now);
        } else if rate_sample.rtt < self.min_rtt || self.min_rtt_expired {
            self.min_rtt = rate_sample.rtt;
            self.set_min_rtt_stamp(now);
        } else {
            self.later_min_rtt = Ord::min(self.later_min_rtt, rate_sample.rtt);
        }
    }

    /// Restarts the BBR.min_rtt filter window, which then gathers its own samples and its own
    /// evidence for a skip.
    fn set_min_rtt_stamp(&mut self, now: Instant) {
        self.min_rtt_stamp = Some(now);
        self.later_min_rtt = Duration::from_secs(u64::MAX);
        self.probe_rtt_skip_app_limited = false;
        self.probe_rtt_congested = None;
        self.undo_probe_rtt_congested = None;
    }

    /// equivalent to BBRCheckProbeRTT <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.4.3>
    fn check_probe_rtt(&mut self, now: Instant, delivery: &mut Delivery) {
        if self.state != BbrState::ProbeRtt && self.min_rtt_expired && !self.idle_restart {
            // A probe cut short here still owes its max-bw window advance, which the draft never
            // pays: the round ending its feedback finishes inside ProbeRTT, and the round after
            // exit carries ProbeRTT's app-limited samples. Without this, a flow whose every probe
            // ProbeRTT interrupts keeps a stale maximum forever.
            if let BbrState::ProbeBw(_) = self.state
                && (self.check_probe_loss || self.is_bw_probe_stopping)
                && self.rs.is_some_and(|rs| !rs.is_app_limited)
            {
                self.advance_max_bw_filter(now);
            }
            self.save_cwnd();
            self.enter_probe_rtt();
            self.probe_rtt_done_stamp = None;
            self.is_bw_probe_stopping = true;
            self.start_round();
        }
        if self.state == BbrState::ProbeRtt {
            self.handle_probe_rtt(now, delivery);
        }
        if let Some(rate_sample) = self.rs
            && rate_sample.delivered > 0
        {
            self.idle_restart = false;
        }
    }

    /// equivalent to BBRHandleProbeRTT <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.4.3>
    fn handle_probe_rtt(&mut self, now: Instant, delivery: &mut Delivery) {
        // Packets sent at the reduced ProbeRTT window do not measure the path's capacity, whether
        // or not inflight fills that window, so this skips the starvation check's cwnd guard.
        delivery.mark_app_limited(self.inflight);
        if self.probe_rtt_done_stamp.is_none() && self.inflight <= self.probe_rtt_cwnd() {
            self.probe_rtt_done_stamp =
                Some(now.checked_add(self.probe_rtt_duration).unwrap_or(now));
            self.probe_rtt_round_done = false;
            self.start_round();
        } else if self.probe_rtt_done_stamp.is_some() {
            if self.round_start {
                self.probe_rtt_round_done = true;
            }
            if self.probe_rtt_round_done {
                self.check_probe_rtt_done(now);
            }
        }
    }

    /// equivalent to BBREnterProbeRTT <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.4.3>
    fn enter_probe_rtt(&mut self) {
        #[cfg(feature = "_ablation")]
        if let Some(entries) = &self.ablation.probe_rtt_entries {
            entries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.state = BbrState::ProbeRtt;
        self.prev_probe_precautionary = false;
        self.pacing_gain = self.default_pacing_gain;
        self.cwnd_gain = self.probe_rtt_cwnd_gain;
    }

    /// equivalent to BBRSaveCwnd <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.4>
    fn save_cwnd(&mut self) {
        if !self.in_recovery && self.state != BbrState::ProbeRtt {
            self.prior_cwnd = self.cwnd;
        } else {
            self.prior_cwnd = Ord::max(self.prior_cwnd, self.cwnd);
        }
    }

    /// equivalent to BBRAdvanceLatestDeliverySignals <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.3>
    fn advance_latest_delivery_signals(&mut self) {
        if self.loss_round_start
            && let Some(rate_sample) = self.rs
        {
            self.bw_latest = rate_sample.delivery_rate;
            self.inflight_latest = rate_sample.delivered;
            self.loss_events_in_round = 0;
        }
    }

    /// equivalent to BBRBoundBWForModel <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.3>
    ///
    /// The delay bound's `bw_delay` bounds it too, infinite unless that is on.
    fn bound_bw_for_model(&mut self) {
        // gives min of all three f64
        self.bw = [self.max_bw, self.bw_shortterm, self.bw_delay]
            .iter()
            .copied()
            .fold(f64::NAN, f64::min);
    }

    /// equivalent to BBRStartProbeBW_UP <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
    fn start_probe_bw_up(&mut self) {
        self.start_round();
        self.reset_full_bw();
        if let Some(rate_sample) = self.rs {
            self.full_bw = rate_sample.delivery_rate;
        }
        self.state = BbrState::ProbeBw(ProbeBwSubstate::Up);
        self.pacing_gain = self.probe_bw_up_pacing_gain;
        self.cwnd_gain = self.probe_bw_up_cwnd_gain;
        self.raise_inflight_long_term_slope();
    }

    /// equivalent to BBRResetFullBW <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.2>
    fn reset_full_bw(&mut self) {
        self.full_bw = 0.0;
        self.full_bw_count = 0;
        self.full_bw_now = false;
    }

    /// equivalent to BBRRaiseInflightLongtermSlope <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9-9>
    fn raise_inflight_long_term_slope(&mut self) {
        let growth_this_round = 1u64
            .checked_shl(self.bw_probe_up_rounds)
            .unwrap_or(u64::MAX);
        self.bw_probe_up_rounds =
            Ord::min(self.bw_probe_up_rounds + 1, MAX_LONG_TERM_PROBE_UP_ROUNDS);
        self.probe_up_acked_per_inc = Ord::max(self.cwnd / growth_this_round, self.smss);
    }

    /// equivalent to BBRHandleRestartFromIdle, given C.app_limited as `app_limited`
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.4.1>
    fn handle_restart_from_idle(&mut self, now: Instant, app_limited: bool) {
        if self.inflight == 0 && app_limited {
            self.idle_restart = true;
            // A new epoch: bytes delivered before the idle gap are not aggregation of the burst
            // after it, and the window they lift would feed them back.
            self.extra_acked_delivered = 0;
            self.extra_acked_interval_start = Some(now);
            match self.state {
                // Unlike the draft, a probe under `bw_delay` keeps its gain. A sender pacing about
                // a packet per round trip restarts on nearly every send, and at a gain of 1.0 the
                // next packet leaves just after the ACK: each sample then measures one packet per
                // round trip, however fast the path, and `raise_bw_delay` never sees a higher one.
                // One sample can raise both bounds, and BBR.max_bw holds it rounded.
                BbrState::ProbeBw(ProbeBwSubstate::Up)
                    if self.bw_delay.round() <= self.bw.round() =>
                {
                    self.set_pacing_rate();
                }
                BbrState::ProbeBw(_) => {
                    self.set_pacing_rate_with_gain(1.0);
                }
                // ProbeRTT's own mark also reads as idle once a late ACK empties a backlogged
                // window, and the exit conditions the draft checks here include the round.
                BbrState::ProbeRtt if self.probe_rtt_round_done => {
                    self.check_probe_rtt_done(now);
                }
                _ => {}
            }
        }
    }

    /// equivalent to BBRCheckProbeRTTDone <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.4.3>
    fn check_probe_rtt_done(&mut self, now: Instant) {
        if let Some(probe_rtt_done_stamp) = self.probe_rtt_done_stamp
            && now > probe_rtt_done_stamp
        {
            self.set_min_rtt_stamp(now);
            self.restore_cwnd();
            self.exit_probe_rtt(now);
        }
    }

    /// equivalent to BBRRestoreCwnd <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.4>
    fn restore_cwnd(&mut self) {
        self.cwnd = Ord::max(self.cwnd, self.prior_cwnd);
    }

    /// equivalent to BBRExitProbeRTT <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.4.4>
    fn exit_probe_rtt(&mut self, now: Instant) {
        self.reset_short_term_model();
        if self.full_bw_reached {
            self.start_probe_bw_down(now);
            self.start_probe_bw_cruise();
        } else {
            self.enter_startup();
        }
    }

    /// equivalent to BBRStartProbeBW_CRUISE <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.4.4>
    fn start_probe_bw_cruise(&mut self) {
        self.state = BbrState::ProbeBw(ProbeBwSubstate::Cruise);
        self.pacing_gain = self.default_pacing_gain;
        self.cwnd_gain = self.default_cwnd_gain;
    }

    /// equivalent to BBREnterStartup <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.1>
    fn enter_startup(&mut self) {
        self.state = BbrState::Startup;
        self.pacing_gain = self.startup_pacing_gain;
        self.cwnd_gain = self.default_cwnd_gain;
    }

    /// equivalent to BBRUpdateControlParameters <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.2.3>
    fn update_control_parameters(&mut self, newly_acked: u64) {
        self.set_pacing_rate();
        self.set_send_quantum();
        self.set_cwnd(newly_acked);
    }

    fn growing_window(&self) -> bool {
        self.cwnd < self.max_inflight || self.delivered < self.initial_cwnd
    }

    /// equivalent to BBRSetCwnd <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.6>
    fn set_cwnd(&mut self, newly_acked: u64) {
        self.update_max_inflight();
        if self.full_bw_reached {
            self.cwnd = Ord::min(self.cwnd.saturating_add(newly_acked), self.max_inflight);
        } else if self.growing_window() {
            self.cwnd = self.cwnd.saturating_add(newly_acked);
        }
        self.cwnd = Ord::max(self.cwnd, self.min_pipe_cwnd);
        self.bound_cwnd_for_probe_rtt();
        self.bound_cwnd_for_model();
    }

    /// equivalent to BBRUpdateMaxInflight <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.2>
    ///
    /// Sized from BBR.bw, so the short-term bandwidth bound caps the window as well as the
    /// pacing rate. As the last BDP computed on each ACK, it also leaves BBR.bdp at
    /// BBR.bw * BBR.min_rtt for `target_inflight`.
    fn update_max_inflight(&mut self) {
        let mut inflight_cap = self.bdp_multiple(self.bw, self.cwnd_gain);
        inflight_cap = inflight_cap.saturating_add(self.extra_acked);
        self.max_inflight = self.quantization_budget(inflight_cap);
    }

    /// equivalent to BBRQuantizationBudget <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.2>
    fn quantization_budget(&mut self, inflight_cap: u64) -> u64 {
        self.update_offload_budget();
        let mut inflight_cap = Ord::max(inflight_cap, self.offload_budget);
        inflight_cap = Ord::max(inflight_cap, self.min_pipe_cwnd);
        if self.state == BbrState::ProbeBw(ProbeBwSubstate::Up) {
            inflight_cap = inflight_cap.saturating_add(2 * self.smss);
        }
        inflight_cap
    }

    /// equivalent to BBRUpdateOffloadBudget for QUIC per
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.8.2>.
    ///
    /// The delayed-ACK term accounts for the QUIC ACK frequency extension:
    /// `min(Ack-Eliciting Threshold, Requested Max Ack Delay * BBR.max_bw)`.
    fn update_offload_budget(&mut self) {
        self.offload_budget = self.offload_budget_at(self.send_quantum, self.max_bw);
    }

    /// The offload budget of a sender sending `quantum` at a time with `max_bw` as BBR.max_bw.
    fn offload_budget_at(&self, quantum: u64, max_bw: f64) -> u64 {
        // Ack-Eliciting Threshold is a packet count in the ACK_FREQUENCY frame; convert to
        // bytes using the current SMSS. A threshold of 0 requires an immediate ACK per packet,
        // so the delayed-ACK term contributes nothing in that case.
        let threshold_bytes = self.ack_eliciting_threshold.saturating_mul(self.smss);
        let delay_bytes = (self.max_ack_delay.as_secs_f64() * max_bw).round() as u64;
        let delayed_ack_term = Ord::min(threshold_bytes, delay_bytes);

        quantum.saturating_add(delayed_ack_term)
    }

    /// equivalent to BBRBoundCwndForProbeRTT <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.5>
    fn bound_cwnd_for_probe_rtt(&mut self) {
        if self.state == BbrState::ProbeRtt {
            self.cwnd = Ord::min(self.cwnd, self.probe_rtt_cwnd());
        }
    }

    /// equivalent to BBRProbeRTTCwnd <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.5>
    fn probe_rtt_cwnd(&mut self) -> u64 {
        let probe_rtt_cwnd = self.bdp_multiple(self.bw, self.probe_rtt_cwnd_gain);
        Ord::min(probe_rtt_cwnd, self.probe_rtt_cwnd).max(self.min_pipe_cwnd)
    }

    /// equivalent to BBRBDPMultiple <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.2>
    fn bdp_multiple(&mut self, bw: f64, gain: f64) -> u64 {
        if self.min_rtt == Duration::from_secs(u64::MAX) {
            return self.initial_cwnd;
        }
        self.bdp = (bw * self.min_rtt.as_secs_f64()).round() as u64;
        (gain * self.bdp as f64) as u64
    }

    /// equivalent to BBRBoundCwndForModel <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.7>
    fn bound_cwnd_for_model(&mut self) {
        let mut cap = u64::MAX;
        match self.state {
            BbrState::ProbeRtt => {
                cap = self.inflight_with_headroom();
            }
            BbrState::ProbeBw(ProbeBwSubstate::Cruise) => {
                cap = self.inflight_with_headroom();
            }
            BbrState::ProbeBw(_) => {
                cap = self.inflight_longterm;
            }
            _ => {}
        }
        cap = Ord::min(cap, self.inflight_shortterm);
        cap = Ord::max(cap, self.min_pipe_cwnd);
        self.cwnd = Ord::min(self.cwnd, cap);
    }

    /// equivalent to BBRInflightWithHeadroom <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
    fn inflight_with_headroom(&self) -> u64 {
        if self.inflight_longterm == u64::MAX {
            return u64::MAX;
        }
        let total_headroom = Ord::max(self.smss, (HEADROOM * self.inflight_longterm as f64) as u64);
        if let Some(inflight_with_headroom) = self.inflight_longterm.checked_sub(total_headroom) {
            Ord::max(inflight_with_headroom, self.min_pipe_cwnd)
        } else {
            self.min_pipe_cwnd
        }
    }

    /// equivalent to BBRSetPacingRate <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.2>
    fn set_pacing_rate(&mut self) {
        self.set_pacing_rate_with_gain(self.pacing_gain);
    }

    /// equivalent to BBRSetPacingRateWithGain <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.2>
    fn set_pacing_rate_with_gain(&mut self, gain: f64) {
        if !self.has_seen_rtt && self.min_rtt != Duration::from_secs(u64::MAX) {
            self.init_pacing_rate_from_rtt();
        }
        let rate = gain * self.bw * (100.0 - self.pacing_margin_percent) / 100.0;
        // CE on an ACK-only packet can end Startup before the first delivery sample.
        // Keep the initial rate until bandwidth can set the pace.
        if (self.full_bw_reached && self.bw > 0.0) || rate > self.pacing_rate {
            self.pacing_rate = rate;
        }
    }

    /// equivalent to BBRInitPacingRate once an RTT is measured, as Linux BBR's
    /// `bbr_init_pacing_rate_from_rtt`. <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.2-6>
    ///
    /// BBR's own first RTT sample stands in for SRTT, which before an ACK holds just the
    /// configured initial RTT. A zero RTT is floored at 1us, as Linux does.
    fn init_pacing_rate_from_rtt(&mut self) {
        self.has_seen_rtt = true;
        let rtt = Ord::max(self.min_rtt, Duration::from_micros(1));
        self.pacing_rate = self.startup_pacing_gain * self.initial_cwnd as f64 / rtt.as_secs_f64();
    }

    /// equivalent to BBRSetSendQuantum <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.3>
    fn set_send_quantum(&mut self) {
        self.send_quantum = self.send_quantum_at(self.pacing_rate);
    }

    /// The send quantum of a sender pacing at `pacing_rate` bytes per second.
    fn send_quantum_at(&self, pacing_rate: f64) -> u64 {
        // Bytes per second times 1ms is dividing by 1000.
        let quantum = Ord::min((pacing_rate / 1000.0) as u64, HIGH_PACE_MAX_QUANTUM);
        // One datagram is enough at low rates. A two-datagram floor forces packet pairs
        // even when earning that pair takes longer than the RTT.
        Ord::max(quantum, self.smss)
    }

    /// KBR: losing part of an application-limited flight at the path's base RTT is
    /// weak evidence of congestion. Cutting to its delivery rate makes a live encoder
    /// send even less, and holding duplicate probes there prevents it learning more.
    ///
    /// Loss precedes its revealing ACK. For media with a frame interval longer
    /// than the RTT, the previous frame's ACK may predate this send by up to
    /// a round trip. The raw sample includes the peer's delayed ACK timer.
    ///
    /// Even a flat RTT can hide a shallow bottleneck. Only discount losses the
    /// ProbeBW_UP gain on the surviving flight can replace. Round that allowance
    /// up to a whole packet: a fraction of a packet cannot lift a small flight.
    fn app_limited_loss(&self, lost: &Lost, lost_bytes: u64) -> bool {
        let (Some(path), Some(rs)) = (&self.kbr, self.rs) else {
            return false;
        };
        // ProbeBW_UP needs non-app-limited samples to detect a plateau.
        // The sender reports when it actually fills the probe with duplicates.
        let filling = self.check_probe_loss && self.bw_probe_fill == ProbeFill::Filling;
        if !(lost.packet.is_app_limited || filling)
            || self.is_cwnd_limited
            || self.cwnd_limited_this_round
            || self.state == BbrState::ProbeRtt
            || path
                .last_ack
                .is_none_or(|at| lost.sent.saturating_duration_since(at) > self.min_rtt)
        {
            return false;
        }

        // If both the ACK timer and packet threshold can hide a whole round,
        // feedback at the reported rate is too sparse to rule out congestion.
        let bdp = self.bw.min(self.aged_bw()) * self.min_rtt.as_secs_f64();
        if self.max_ack_delay > self.min_rtt
            && self.ack_eliciting_threshold.saturating_mul(self.smss) as f64 > bdp
        {
            return false;
        }
        // A delayed ACK can look like a queue. Only grant the timer allowance
        // when the transport's delay-adjusted RTT corroborates a clear path.
        // Several competing flows can keep the queue full across BBR's
        // ten-second minimum RTT filter reset. An increase in propagation
        // delay on this path conservatively restores normal loss handling.
        let Some(floor) = path.path_min_rtt else {
            return false;
        };
        let clear = floor.as_secs_f64() * SIMILAR_MIN_RTT;
        if rs.rtt.is_zero()
            || rs.rtt.saturating_sub(self.max_ack_delay).as_secs_f64() > clear
            || (rs.rtt.as_secs_f64() > clear
                && (path.smoothed_rtt.is_zero() || path.smoothed_rtt.as_secs_f64() > clear))
        {
            return false;
        }

        let flight = u64::from(lost.packet.tx_in_flight);
        let surviving = flight.saturating_sub(lost_bytes);
        let limit = self.inflight_with_headroom();
        if bdp * self.cwnd_gain >= limit as f64 {
            // A shallow FIFO can overflow at base RTT. When a past loss caps
            // the model window, require room in the actual flight and enough
            // headroom to replace the entire loss without packet rounding.
            return flight < limit && lost_bytes as f64 <= surviving as f64 * HEADROOM;
        }
        let prior_losses = lost_bytes.saturating_sub(u64::from(lost.bytes));
        (prior_losses as f64) < surviving as f64 * (PROBE_BW_UP_PACING_GAIN - 1.0)
    }

    /// equivalent to BBRHandleLostPacket <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.2>
    ///
    /// `lost_total` is C.lost counting this packet and the ones before it in its loss, as the
    /// draft counts each packet before handling it.
    fn process_lost_packet(
        &mut self,
        lost: &Lost,
        now: Instant,
        lost_total: u64,
        persistent: bool,
    ) {
        self.enter_recovery(now, lost.sent);
        if let Some(detector) = &mut self.rtt_step_down {
            detector.round.loss = true;
        }
        let lost_bytes = lost_total.saturating_sub(lost.packet.lost);
        if !persistent && self.app_limited_loss(lost, lost_bytes) {
            if self.state == BbrState::Startup
                && let Some(path) = &mut self.kbr
            {
                path.discounted = path.discounted.saturating_add(1);
            }
            return;
        }
        self.note_loss();
        if !self.check_probe_loss {
            return;
        }
        // The loss has no delivery-rate observation of its own. Keep the ACK sample intact.
        let mut rate_sample = Sample::lost(lost.packet, lost_bytes);
        if Self::inflight_too_high(rate_sample) {
            rate_sample.tx_in_flight = Self::inflight_at_loss(rate_sample, lost.bytes.into());
            self.handle_inflight_too_high(now, Some(rate_sample));
        }
    }

    /// equivalent to BBRNoteLoss <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.2>
    ///
    /// Every congestion loss is a loss event: a media sender's tail-drop losses come as one run per
    /// frame, and counting runs would never reach `STARTUP_FULL_LOSS_CNT`.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.3>
    fn note_loss(&mut self) {
        self.start_congestion_round();
        self.loss_in_round = true;
        self.loss_events_in_round = self.loss_events_in_round.saturating_add(1);
    }

    /// Opens the loss round on its first congestion signal, loss or CE, as draft-07's NoteLoss
    /// does for loss, and denies a skip of the next ProbeRTT.
    fn start_congestion_round(&mut self) {
        if !self.loss_in_round && !self.ce_in_round {
            self.loss_round_delivered = self.delivered;
            if let Some(marks) = &mut self.loss_marks {
                marks.loss_round = true;
            }
        }
        // Infinity, as for `min_rtt`, until a sample after this signal arrives.
        self.probe_rtt_congested = Some(Duration::from_secs(u64::MAX));
    }

    /// Responds to newly reported CE marks as classic ECN: congestion that the bottleneck
    /// signalled instead of dropping packets.
    ///
    /// Draft-07 section 3.7 requires treating CE as congestion without prescribing BBR's
    /// response. As RFC 9002 reduces its window once per recovery period, this responds once per
    /// recovery episode: Startup stops as it does on high loss, a bandwidth probe whose feedback
    /// is arriving stops as it does when loss shows inflight too high, and every other state
    /// lowers its short-term model at the end of the round, as it does for loss. A mark loses no
    /// data, so it adds no
    /// lost bytes or loss events, and the transport reports only an increased CE count, so old
    /// marks never repeat the response.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-3.7>
    fn handle_ce(&mut self, now: Instant, sent: Instant) {
        self.enter_recovery(now, sent);
        if std::mem::replace(&mut self.ce_in_recovery, true) {
            return;
        }
        self.start_congestion_round();
        self.ce_in_round = true;
        match self.state {
            BbrState::Startup => {
                // As Linux BBRv3's bbr_handle_queue_too_high_in_startup.
                self.inflight_longterm =
                    Ord::max(self.get_inflight(self.max_bw, 1.0), self.inflight_latest);
                self.full_bw_reached = true;
                self.full_bw_now = true;
                self.enter_drain();
            }
            // The marked ACK's sample bounds the probe, since the event's own packet can be an
            // untracked ACK-only one. The probe's feedback can still be arriving after the ACK
            // itself ended the probe.
            _ if self.check_probe_loss => {
                self.handle_inflight_too_high(now, self.ack_rs);
            }
            _ => {}
        }
        self.update_control_parameters(0);
    }

    /// equivalent to BBRSaveStateUponLoss <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.11.1>
    ///
    /// Runs once per recovery episode, so later losses in it cannot overwrite the pre-episode
    /// model with one they already reduced.
    fn save_state_upon_loss(&mut self) {
        // Unlike SaveCwnd, not kept at an earlier episode's larger window: undo restores only
        // this episode's model. ProbeRTT's cut is temporary, so its saved window is kept.
        self.prior_cwnd = match self.state {
            BbrState::ProbeRtt => Ord::max(self.prior_cwnd, self.cwnd),
            _ => self.cwnd,
        };
        self.undo_state = None;
        self.undo_probe_rtt_congested = self.probe_rtt_congested;
        self.undo_prev_probe_too_high = self.prev_probe_too_high;
        self.undo_prev_probe_precautionary = self.prev_probe_precautionary;
        self.undo_bw_shortterm = self.bw_shortterm;
        self.undo_inflight_shortterm = self.inflight_shortterm;
        self.undo_inflight_longterm = self.inflight_longterm;
    }

    /// equivalent to IsInflightTooHigh <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.2>
    fn is_inflight_too_high(&self) -> bool {
        self.rs.is_some_and(Self::inflight_too_high)
    }

    fn inflight_too_high(rate_sample: Sample) -> bool {
        rate_sample.lost as f64 > rate_sample.tx_in_flight as f64 * LOSS_THRESH
    }

    /// equivalent to BBRInflightAtLoss <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.2>
    ///
    /// We check at what prefix of the packet losses exceeded `loss_thresh`, clamping `lost_prefix`
    /// at zero as Linux BBRv3's `bbr_inflight_hi_from_lost_skb` does when earlier losses already
    /// crossed the threshold (otherwise a negative prefix pulls the bound below `inflight_prev`).
    fn inflight_at_loss(rate_sample: Sample, packet_size: u64) -> u64 {
        let inflight_prev = rate_sample.tx_in_flight.saturating_sub(packet_size) as f64;
        let lost_prev = rate_sample.lost.saturating_sub(packet_size) as f64;
        let lost_prefix =
            ((LOSS_THRESH * inflight_prev - lost_prev) / (1.0 - LOSS_THRESH)).max(0.0);
        (inflight_prev + lost_prefix) as u64
    }

    /// equivalent to BBRHandleInflightTooHigh <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.2>
    ///
    /// `rs` is the sample that showed it, if any.
    fn handle_inflight_too_high(&mut self, now: Instant, rs: Option<Sample>) {
        self.check_probe_loss = false;
        self.prev_probe_too_high = true;
        self.prev_probe_precautionary = false;
        if let Some(rate_sample) = rs
            && !rate_sample.is_app_limited
        {
            self.inflight_longterm = Ord::max(
                rate_sample.tx_in_flight,
                (self.target_inflight() as f64 * BETA) as u64,
            );
        }

        if self.state == BbrState::ProbeBw(ProbeBwSubstate::Up) {
            self.undo_state = Some(self.state);
            self.start_probe_bw_down(now);
        }
    }

    /// equivalent to BBRTargetInflight <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.8.3>
    ///
    /// The BDP is floored as `BBRInflight` floors it, by the offload budget and `min_pipe_cwnd`
    /// (Linux's `bbr_target_inflight` goes through `bbr_inflight`), so a small-BDP flow probes
    /// no more often than every few rounds. The cwnd then caps it, so a cut cwnd shortens the wait.
    fn target_inflight(&self) -> u64 {
        let bdp = Ord::max(self.bdp, self.offload_budget);
        Ord::min(Ord::max(bdp, self.min_pipe_cwnd), self.cwnd)
    }

    /// equivalent to BBRResetShortTermModel <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.3>
    fn reset_short_term_model(&mut self) {
        self.bw_shortterm = f64::INFINITY;
        self.inflight_shortterm = u64::MAX;
    }

    /// equivalent to BBRStartProbeBW_DOWN <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9>
    fn start_probe_bw_down(&mut self, now: Instant) {
        self.reset_congestion_signals();
        self.probe_up_acked_per_inc = u64::MAX;
        self.pick_probe_wait();
        self.cycle_stamp = Some(now);
        self.is_bw_probe_stopping = true;
        self.start_round();
        self.pacing_gain = self.probe_bw_down_pacing_gain;
        self.cwnd_gain = self.default_cwnd_gain;
        self.state = BbrState::ProbeBw(ProbeBwSubstate::Down);
        if let Some(detector) = &mut self.rtt_step_down {
            detector.round.steady = false;
        }
        // ProbeBW_UP intentionally paced at 1.25x to build a small probe queue; don't let its
        // trailing packets trip `DELAY_BETA` on the ACK that transitions into ProbeBW_DOWN.
        if self.delay.is_some() {
            self.delay_round_delivered = self.delivered;
        }
    }

    /// equivalent to BBRResetCongestionSignals <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.3>
    fn reset_congestion_signals(&mut self) {
        self.loss_in_round = false;
        self.loss_events_in_round = 0;
        self.ce_in_round = false;
        self.bw_latest = 0.0;
        self.inflight_latest = 0;
    }

    /// equivalent to BBRPickProbeWait <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.8.3>
    fn pick_probe_wait(&mut self) {
        // 0 or 1
        self.rounds_since_bw_probe = self.probe_rng.random_bool(0.5) as u64;
        self.bw_probe_wait = Duration::from_millis(
            MIN_PROBE_WAIT_MS + self.probe_rng.random_range(0..=MAX_ADDED_PROBE_WAIT_MS),
        );
        // T_reno_bound = pick_randomly_either({62, 63})
        self.reno_rounds_bound = RENO_ROUNDS_BOUNDS[self.probe_rng.random_bool(0.5) as usize];
    }

    /// equivalent to BBRStartRound <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.1>
    fn start_round(&mut self) {
        self.next_round_delivered = self.delivered;
        if let Some(marks) = &mut self.loss_marks {
            marks.round = true;
        }
    }

    /// The inflight an application-limited sender may fill with redundant data, so the probe's
    /// samples measure the path rather than the application.
    ///
    /// The probe fills to `BBRInflight(BBR.bw, ProbeBwUpPacingGain)`, the inflight ProbeBW_UP
    /// sustains over BBR.bw, or over the reported estimate once that has aged below BBR.bw: the
    /// probe looks for the path above what the flow has lately delivered, and filling over a
    /// maximum the path may have lost would only queue. Past that the probe only queues at the
    /// bottleneck, which Linux
    /// BBRv3 takes as its cue to leave PROBE_UP. Startup gets the same bound rather than its own
    /// gain: an application-limited flow never leaves Startup, so ProbeBW_UP alone would never
    /// probe, and Startup's own gain would queue nearly twice the BDP at the bottleneck.
    ///
    /// Startup is filled only once the full-bandwidth check has skipped its last
    /// `MAX_FULL_BW_COUNT` rounds as application-limited, counting the rounds the probe filled
    /// ([`Controller::on_probe_filled`]). Until then the sender's own data fills Startup's rounds,
    /// so BBR3 measures the path without the probe, and duplicates would only perturb a flow
    /// whose Startup ends on its own.
    ///
    /// At most one ProbeBW_UP per `bw_probe_wait` is filled. Reno coexistence begins one every
    /// BDP's worth of rounds, about a second on a 3 Mbit/s, 40ms path: filling each would cost a
    /// sender the path holds below its target a seventh of its media in redundant data, to keep
    /// pace with Reno, which only a bulk flow needs.
    fn probe_inflight(&self) -> Option<u64> {
        let probing = match self.state {
            BbrState::Startup => self.app_limited_rounds >= MAX_FULL_BW_COUNT,
            BbrState::ProbeBw(ProbeBwSubstate::Up) => self.bw_probe_fill != ProbeFill::Waiting,
            _ => false,
        };
        // A competing flow can inflate even the minimum RTT, making a full queue
        // look like spare inflight capacity. After congestion loss or CE, leave probing to
        // real traffic until the min RTT filter restarts or the loss is undone.
        if !probing
            || self.min_rtt == Duration::from_secs(u64::MAX)
            || self.probe_rtt_congested.is_some()
        {
            return None;
        }
        let bw = self.bw.min(self.aged_bw());
        let bdp = bw * self.min_rtt.as_secs_f64();
        let inflight = (self.probe_bw_up_pacing_gain * bdp) as u64;
        // BBRQuantizationBudget, without the side effects `get_inflight` has on BBR.bdp, nor the
        // 2 SMSS ProbeBW_UP adds: the gain already reaches past BBR.bw, and on a small BDP two
        // more packets only queue ahead of the next frame, over a round trip at 10ms.
        // The offload budget is taken at the aged rates: at BBR.max_bw's pacing rate, a fast
        // path that slowed would keep a floor of up to 64 KiB queued.
        let aged_max_bw = self.max_bw.min(self.aged_bw());
        let scale = if self.bw > 0.0 { bw / self.bw } else { 1.0 };
        let quantum = self.send_quantum_at(self.pacing_rate * scale);
        let floor = self.offload_budget_at(quantum, aged_max_bw);
        let inflight = Ord::max(inflight, floor);
        Some(Ord::max(inflight, self.min_pipe_cwnd))
    }

    /// The delay bound's response to the forward delay's trend showing the bottleneck queue
    /// growing, at most once per round trip, so the response to one queue lands before it is
    /// judged again.
    ///
    /// While the queue grows, the bottleneck's rate bounds the delivery rate, so the round's
    /// delivery rate measures it. ProbeBW_UP has found it: `bw_delay` falls to it, and the probe
    /// stops, as loss stops it, so ProbeBW_DOWN drains the probe's queue. Growth in any other
    /// ProbeBW phase means the path slowed under the estimate: `bw_delay` falls to
    /// [`DELAY_BETA`] of the delivery rate, so pacing drains the queue that slowing built.
    ///
    /// Startup, Drain, and ProbeRTT are BBR3's own: Startup ends on its plateau or on loss, and
    /// Drain and ProbeRTT already send below the estimate.
    ///
    /// A round that has measured no rate bounds nothing, as `update_max_bw` skips such a sample:
    /// a zero bound would stop pacing until a probe the path carries raised it.
    fn bound_queue_growth(&mut self, now: Instant) {
        let Some(rs) = self.rs else {
            return;
        };
        if rs.prior_delivered < self.delay_round_delivered {
            return;
        }
        let delivery_rate = self.bw_latest.max(rs.delivery_rate);
        if delivery_rate <= 0.0 {
            return;
        }
        match self.state {
            BbrState::ProbeBw(ProbeBwSubstate::Up) => {
                self.bw_delay = self.bw_delay.min(delivery_rate);
                self.start_probe_bw_down(now);
            }
            BbrState::ProbeBw(_) => {
                self.bw_delay = self.bw_delay.min(DELAY_BETA * delivery_rate);
            }
            BbrState::Startup | BbrState::Drain | BbrState::ProbeRtt => return,
        }
        self.bound_bw_for_model();
        self.delay_round_delivered = self.delivered;
    }

    /// Raises `bw_delay` to what Startup and ProbeBW_UP deliver without the queue growing: a
    /// probe the path carries lifts it a probe gain per round, as it lifts BBR.max_bw.
    fn raise_bw_delay(&mut self) {
        let Some(rs) = self.rs else {
            return;
        };
        let probing = matches!(
            self.state,
            BbrState::Startup | BbrState::ProbeBw(ProbeBwSubstate::Up)
        );
        // Like max_bw, a higher delivery sample proves the path carried the rate even
        // when sparse frames leave every new probe flight marked application-limited.
        if probing && rs.delivery_rate > self.bw_delay {
            self.bw_delay = rs.delivery_rate;
            self.bound_bw_for_model();
        }
    }

    /// Record each sampled ACK for loss classification, regardless of which
    /// detector owns the delay bound.
    fn update_kbr_path(&mut self, prior_state: BbrState, now: Instant, smoothed_rtt: Duration) {
        let (Some(path), Some(rs)) = (&mut self.kbr, self.rs) else {
            return;
        };
        if self.min_rtt == Duration::from_secs(u64::MAX) {
            return;
        }
        if !rs.rtt.is_zero() {
            path.path_min_rtt = Some(path.path_min_rtt.map_or(rs.rtt, |m| m.min(rs.rtt)));
        }
        path.smoothed_rtt = smoothed_rtt;
        let last_ack = path.last_ack.replace(now);
        if let Some(detector) = self.rtt_step_down {
            let gap = last_ack.map_or(rs.rtt, |last| {
                now.saturating_duration_since(last).min(rs.rtt)
            });
            self.update_rtt_step_down(detector, prior_state, now, rs, gap);
        }
    }

    /// Detects a lossless bottleneck capacity drop from round-level RTT and delivery rate when
    /// peer receive timestamps are unavailable.
    ///
    /// Tracks the minimum RTT (standing-queue floor) and maximum delivery rate (bottleneck
    /// ceiling) across each round so single-ACK reverse-path compression or jitter cannot spoof a
    /// capacity drop. After one steady ProbeBW round with a standing queue and
    /// depressed delivery rate, applies a tentative bound on `bw_delay`,
    /// waits out the round of packets sent before it, and checks the next whether the standing
    /// queue shrank:
    /// - if it shrank, the queue was self-inflicted and `bw_delay` stays until `ProbeBW_UP` lifts
    ///   it;
    /// - if it did not shrink (or loss occurred under a queue before then), a competing
    ///   loss-based flow or a propagation-RTT route change holds the RTT up, so `bw_delay` is
    ///   lifted and the detector stands down until a lossless round sees the queue clear;
    /// - if a probe shaped the round, the trial ends with the cut in place.
    ///
    /// An application-limited flow sits in Startup or ProbeBW_UP until its data fills the window,
    /// sending no faster than its media, so that queue is not the probe's and its rounds are
    /// judged too. Its delivery is below `BBR.bw` on any path, so
    /// [`StepDownRound::outran_path`] must also hold.
    ///
    /// `prior_state` is the BBR state before this ACK's model steps, which the round it closes
    /// ran in.
    fn update_rtt_step_down(
        &mut self,
        mut detector: RttStepDown,
        prior_state: BbrState,
        now: Instant,
        rs: Sample,
        gap: Duration,
    ) {
        if !rs.rtt.is_zero() {
            detector.round.min_rtt = Some(detector.round.min_rtt.map_or(rs.rtt, |m| m.min(rs.rtt)));
        }
        detector.round.silence = detector.round.silence.max(gap);
        detector.round.max_bw = detector.round.max_bw.max(rs.delivery_rate);
        detector.round.steady &= match prior_state {
            BbrState::Startup | BbrState::ProbeBw(ProbeBwSubstate::Up) => rs.is_app_limited,
            BbrState::ProbeBw(_) => true,
            BbrState::Drain | BbrState::ProbeRtt => false,
        };
        detector.round.app_limited |= rs.is_app_limited;
        detector.round.first.get_or_insert((now, rs.rtt));

        let min_rtt = self.min_rtt.as_secs_f64();
        let clear = min_rtt * STEP_DOWN_CLEAR_RTT_RATIO;
        if matches!(self.state, BbrState::ProbeBw(_))
            && detector.round.loss
            && rs.rtt.as_secs_f64() > clear
        {
            // A verified cut stays: only a tentative one may be the competing flow's queue.
            self.lift_bw_delay(detector.phase);
            detector.phase = StepDownPhase::StandingDown;
        }

        if self.round_start {
            let round = std::mem::take(&mut detector.round);
            detector.phase = self.step_down_round(detector.phase, round, now, rs);
            detector.round.after_drain =
                prior_state == BbrState::Drain && self.state != BbrState::Drain;
        }
        self.rtt_step_down = Some(detector);
    }

    /// Advances the RTT-based detector's `phase` over the round that just closed, on an ACK at
    /// `now` sampling `rs`.
    fn step_down_round(
        &mut self,
        phase: StepDownPhase,
        round: StepDownRound,
        now: Instant,
        rs: Sample,
    ) -> StepDownPhase {
        let min_rtt = self.min_rtt.as_secs_f64();
        let clear = min_rtt * STEP_DOWN_CLEAR_RTT_RATIO;
        // A round without an RTT sample says nothing of the queue.
        let Some(round_min_rtt) = round.min_rtt else {
            return phase;
        };
        let round_rtt = round_min_rtt.as_secs_f64();
        match phase {
            // Drain empties Startup's queue whatever built it, so the trial starts after it.
            StepDownPhase::Cut { .. } if self.state == BbrState::Drain => phase,
            StepDownPhase::Cut {
                prev_rtt,
                prev_bw_delay,
            } => StepDownPhase::Verifying {
                prev_rtt,
                prev_bw_delay,
            },
            StepDownPhase::StandingDown => {
                if !round.loss && round_rtt <= clear {
                    StepDownPhase::default()
                } else {
                    StepDownPhase::StandingDown
                }
            }
            // A probe moves the queue on its own, so the trial ends without a verdict and the cut
            // stays until a probe raises it.
            StepDownPhase::Verifying { .. } if !round.steady => StepDownPhase::default(),
            StepDownPhase::Verifying { prev_rtt, .. } => {
                if round_rtt < prev_rtt.as_secs_f64() * STEP_DOWN_DRAIN_RATIO || round_rtt <= clear
                {
                    StepDownPhase::default()
                } else {
                    self.lift_bw_delay(phase);
                    StepDownPhase::StandingDown
                }
            }
            StepDownPhase::Watching => {
                let queue_grown = round_rtt > min_rtt * STEP_DOWN_RTT_RATIO
                    && round_min_rtt
                        .saturating_sub(self.min_rtt)
                        .saturating_sub(round.silence)
                        > STEP_DOWN_MIN_QUEUE;
                let bw_depressed =
                    round.max_bw > 0.0 && round.max_bw < STEP_DOWN_BW_RATIO * self.bw;
                // The probe itself can leave a queue until its final feedback arrives.
                let overloaded =
                    !round.app_limited || round.outran_path(now, rs.rtt, self.max_ack_delay);
                if !(round.steady
                    && !round.after_drain
                    && queue_grown
                    && bw_depressed
                    && overloaded)
                {
                    return StepDownPhase::default();
                }
                // An application-limited round is cut while its queue still grows, so its last
                // sample is the one to act on: it holds the least delivery from before the path
                // slowed, and the queue the cut must drain. The bound is the rate itself, as
                // `bound_queue_growth` takes in ProbeBW_UP: the smaller window drains the queue,
                // and a flow a rival only briefly held back keeps its share.
                let (bound, prev_rtt) = match round.app_limited {
                    true => (rs.delivery_rate, rs.rtt),
                    false => (DELAY_BETA * round.max_bw, round_min_rtt),
                };
                let prev_bw_delay = self.bw_delay;
                if bound > 0.0 {
                    self.bw_delay = self.bw_delay.min(bound);
                    self.bound_bw_for_model();
                }
                // Startup's window and pacing only grow, so there the cut lowers the reported
                // estimate alone: it drains nothing to verify, and faster delivery raises it.
                // `enter_drain` puts it on trial.
                if self.state == BbrState::Startup {
                    return StepDownPhase::default();
                }
                StepDownPhase::Cut {
                    prev_rtt,
                    prev_bw_delay,
                }
            }
        }
    }

    /// Lifts the tentative `bw_delay` cut `phase` holds, if any, back to the bound it lowered:
    /// an earlier cut that was verified stays until a probe raises it.
    fn lift_bw_delay(&mut self, phase: StepDownPhase) {
        if let StepDownPhase::Cut { prev_bw_delay, .. }
        | StepDownPhase::Verifying { prev_bw_delay, .. } = phase
        {
            self.bw_delay = self.bw_delay.max(prev_bw_delay);
            self.bound_bw_for_model();
        }
    }
}

impl Controller for Bbr3 {
    fn name(&self) -> &'static str {
        if self.kbr.is_some() { "kbr" } else { "bbr" }
    }

    /// equivalent to BBROnTransmit: checks for a restart from idle. The packet's stamp carries
    /// C.app_limited as it stood, since stamping never changes it.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.2.2>
    fn on_sent(&mut self, sent: Sent, packet: &mut Packet) {
        // The restart check reads C.inflight from before this packet.
        self.inflight = sent.in_flight.saturating_sub(sent.bytes.into());
        self.handle_restart_from_idle(sent.now, packet.is_app_limited);
        self.inflight = sent.in_flight;
        self.pacer.on_transmit(sent.bytes);
    }

    /// Feeds C.is_cwnd_limited, which the transport provides.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.2-7>
    fn on_cwnd_limited(&mut self) {
        self.cwnd_limited_this_round = true;
    }

    /// equivalent to CheckIfApplicationLimited <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1.2.4>
    ///
    /// A full window means the connection is window-limited, not starved, so it marks nothing.
    fn on_app_limited(&mut self, in_flight: u64, delivery: &mut Delivery) {
        if in_flight >= self.cwnd {
            return;
        }
        delivery.mark_app_limited(in_flight);
        self.probe_rtt_skip_app_limited = true;
    }

    /// Marks C.app_limited in Startup, so the probe's duplicates never end it.
    ///
    /// An application-limited sample above BBR.max_bw still raises it, so duplicates raise the
    /// estimate as before, but the full-bandwidth check skips their rounds. Their growth is held
    /// to ProbeBW_UP's gain, no more than the check's growth threshold, so their rounds read as a
    /// plateau. Startup instead ends where it would without the probe, on rounds the sender's own
    /// data filled. ProbeBW_UP leaves duplicates non-application-limited: its exit needs their
    /// plateau. As in [`Controller::on_app_limited`], a full window marks nothing; ProbeRTT's
    /// skip is left to the transport's own report.
    fn on_probe_filled(&mut self, in_flight: u64, delivery: &mut Delivery) {
        if in_flight >= self.cwnd {
            return;
        }
        match self.state {
            BbrState::Startup => delivery.mark_app_limited(in_flight),
            BbrState::ProbeBw(ProbeBwSubstate::Up) => self.bw_probe_fill = ProbeFill::Filling,
            _ => {}
        }
    }

    /// equivalent to UpdateRateSample, GenerateRateSample, BBRUpdateModelAndState, and
    /// BBRUpdateControlParameters
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.2.3>
    fn on_ack(&mut self, ack: Ack<'_>, delivery: &mut Delivery) {
        // equivalent to RS.newly_acked. It is passed to the ACK's model steps rather than kept in
        // `rs`, so no later `set_cwnd` counts it again.
        let newly_acked = ack.packets.iter().map(|acked| u64::from(acked.bytes)).sum();
        let latest_sent = ack.packets.iter().map(|acked| acked.sent).max();
        if let Some(delay) = &mut self.delay {
            delay.on_ack(ack.packets, ack.now);
        }
        self.inflight = ack.in_flight;
        // An ACK that delivered no packet has no sample, and a finished one is never folded
        // twice.
        // The transport's report starts an application-limited phase, which a skip needs.
        if ack.app_limited {
            delivery.mark_app_limited(ack.in_flight);
            self.probe_rtt_skip_app_limited = true;
        }
        self.ack_rs = Sample::from_ack(delivery, &ack, self.min_rtt);
        self.delivered = delivery.delivered();
        // Linux marks an ACK's losses after counting its deliveries, so the rounds they start
        // count those too: the ACK that revealed them never also ends them.
        if let Some(marks) = self.loss_marks.take()
            && marks.at == ack.now
        {
            let delivered = self.delivered;
            if marks.round {
                self.next_round_delivered = delivered;
            }
            if marks.loss_round {
                self.loss_round_delivered = delivered;
            }
        }
        // The model steps may end a ProbeBW phase on this ACK, which still belongs to the round
        // that phase ran.
        let prior_state = self.state;
        if let Some(rs) = self.ack_rs {
            self.rs = Some(rs);
            self.update_model_and_state(
                rs.prior_delivered,
                newly_acked,
                ack.app_limited,
                ack.now,
                delivery,
            );
        }
        // A packet sent at recovery entry can end the loss round. Only a later send can
        // also end recovery. When one ACK ends both, Startup's high-loss check must still
        // see that the sender spent the whole round in recovery.
        if let Some(sent) = latest_sent {
            self.check_recovery_done(sent);
        }
        if self.ack_rs.is_none() {
            return;
        }
        self.raise_bw_delay();
        if self.delay.as_ref().is_some_and(delay::Detector::active) {
            // Receive timestamps own `bw_delay` from here, and an unverified RTT cut goes with
            // the detector that would have verified it.
            if let Some(detector) = self.rtt_step_down.take() {
                self.lift_bw_delay(detector.phase);
            }
            if self
                .delay
                .as_mut()
                .is_some_and(delay::Detector::take_signal)
            {
                self.bound_queue_growth(ack.now);
            }
        }
        self.update_kbr_path(prior_state, ack.now, ack.rtt);
        self.update_control_parameters(newly_acked);
    }

    /// equivalent to the per-loss steps, which call BBRHandleLostPacket. Persistent congestion
    /// collapses the window to the minimum, here BBR.MinPipeCwnd.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.2.4>
    /// <https://datatracker.ietf.org/doc/html/rfc9002#section-7.6.2>
    fn on_loss(&mut self, loss: Loss<'_>, delivery: &Delivery) {
        // C.inflight excludes lost bytes, and the next ACK may come after the next send.
        self.inflight = loss.in_flight;
        self.loss_marks = Some(LossMarks {
            at: loss.now,
            round: false,
            loss_round: false,
        });
        // The accounting counted the whole loss; each packet sees C.lost as of its own turn.
        let batch: u64 = loss.packets.iter().map(|lost| u64::from(lost.bytes)).sum();
        let mut lost_total = delivery.lost().saturating_sub(batch);
        for lost in loss.packets {
            lost_total += u64::from(lost.bytes);
            self.process_lost_packet(lost, loss.now, lost_total, loss.persistent);
        }
        // No ACK may follow a loss timer, and a loss that ends ProbeBW_UP drops its gains.
        self.update_control_parameters(0);
        if loss.persistent {
            // The loss round can end before recovery restores cwnd. Seed its first cut from
            // the window before the collapse, as Linux BBRv3 does on entry to TCP_CA_Loss.
            // https://github.com/google/bbr/blob/90210de4b779d40496dee0b89081780eeddf2a60/net/ipv4/tcp_bbr.c#L2329-L2335
            // Ending ProbeBW_UP clears the round unless another loss follows in this batch.
            if !self.is_probing_bw() && self.loss_in_round && self.inflight_shortterm == u64::MAX {
                self.inflight_shortterm = self.cwnd.max(self.prior_cwnd);
            }
            self.cwnd = self.min_pipe_cwnd;
        }
    }

    /// The draft specifies no ECN response of its own, but CE marks MUST be treated as
    /// congestion; `handle_ce` responds to them.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-3.7>
    fn on_ce(&mut self, ce: Ce) {
        self.handle_ce(ce.now, ce.sent);
    }

    /// equivalent to BBRHandleSpuriousLossDetection: <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.11.2>
    ///
    /// CE marks in the episode confirm its congestion, so nothing is undone.
    fn on_spurious_loss(&mut self) {
        if self.ce_in_recovery {
            return;
        }
        self.restore_cwnd();
        // No ACK processing may follow to re-bound the window, as when the ACK covers only
        // packets declared lost. ProbeRTT's exit restores the rest.
        self.bound_cwnd_for_probe_rtt();
        self.loss_in_round = false;
        self.loss_events_in_round = 0;
        if let Some(detector) = &mut self.rtt_step_down {
            detector.round.loss = false;
        }
        if let Some(path) = &mut self.kbr {
            path.discounted = 0;
        }
        // An earlier signal still stands, and the samples since this episode began followed it.
        self.probe_rtt_congested = self
            .undo_probe_rtt_congested
            .map(|undo| Ord::min(undo, self.probe_rtt_congested.unwrap_or(undo)));
        self.reset_full_bw();
        self.prev_probe_too_high = self.undo_prev_probe_too_high;
        // A precautionary stop still waiting for its feedback round waits again; once that
        // round has passed, the spurious loss cost the early refill for good.
        self.prev_probe_precautionary = self.undo_prev_probe_precautionary
            && self.state == BbrState::ProbeBw(ProbeBwSubstate::Down)
            && self.is_bw_probe_stopping;
        self.bw_shortterm = [self.bw_shortterm, self.undo_bw_shortterm]
            .iter()
            .copied()
            .fold(f64::NAN, f64::max);
        self.inflight_shortterm = Ord::max(self.inflight_shortterm, self.undo_inflight_shortterm);
        self.inflight_longterm = Ord::max(self.inflight_longterm, self.undo_inflight_longterm);
        match self.undo_state.take() {
            Some(BbrState::Startup) if self.state != BbrState::Startup => {
                // ProbeRTT returns to Startup on exit once full bandwidth is no longer reached.
                self.full_bw_reached = false;
                if self.state != BbrState::ProbeRtt {
                    self.enter_startup();
                }
            }
            Some(up @ BbrState::ProbeBw(ProbeBwSubstate::Up))
                if self.state != up && self.state != BbrState::ProbeRtt =>
            {
                // The loss exit stopped the probe reacting to loss; REFILL's round re-arms that
                // before probing again.
                self.start_probe_bw_refill();
            }
            _ => {}
        }
    }

    /// Re-derives C.SMSS and BBR.MinPipeCwnd (4 * C.SMSS) from the new MTU.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.2-1>
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.8-4>
    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.smss = Ord::min(
            Ord::max(MIN_MAX_DATAGRAM_SIZE, new_mtu) as u64,
            MAX_DATAGRAM_SIZE,
        );
        self.min_pipe_cwnd = 4 * self.smss;
        self.set_send_quantum();
        self.set_cwnd(0);
    }

    /// Records the ACK frequency parameters BBRUpdateOffloadBudget uses for QUIC.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.8.2>
    fn on_ack_frequency_update(
        &mut self,
        ack_eliciting_threshold: u64,
        requested_max_ack_delay: Duration,
    ) {
        self.ack_eliciting_threshold = ack_eliciting_threshold;
        self.max_ack_delay = requested_max_ack_delay;
    }

    fn needs_dense_acks(&self) -> bool {
        // A round can start on an application-limited sample even while a keyframe
        // fills the window. Wait for a whole round without blocking on it.
        self.state == BbrState::Startup
            && (self.app_limited_rounds < MAX_FULL_BW_COUNT
                || self.is_cwnd_limited
                || self.cwnd_limited_this_round
                || self.growing_window())
    }

    fn window(&self) -> u64 {
        self.cwnd
    }

    /// Paces at C.pacing_rate. <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.2>
    fn pace(&mut self, now: Instant, bytes: u64) -> Option<Instant> {
        let rate = Rate {
            window: self.cwnd,
            pacing_rate: Some(self.pacing_rate.round() as u64),
        };
        // A pacing rate makes the RTT irrelevant; the MTU only sizes the bursts.
        self.pacer
            .delay(Duration::ZERO, bytes, self.smss as u16, now, rate)
    }

    /// equivalent to C.send_quantum <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.3>
    fn burst(&self) -> Option<u64> {
        Some(self.send_quantum)
    }

    fn metrics(&self) -> Metrics {
        // BBR.bw, recomputed since a short-term model reset or a spurious-loss undo lands
        // between ACKs, and aged while the application holds the flow back: a loss-driven
        // `bw_shortterm` and the delay bound's `bw_delay` both mark the path slower than
        // `max_bw`, so a bandwidth follower, such as an encoder, should follow them. Both are
        // infinite while unset.
        let estimate = [
            self.max_bw,
            self.aged_bw(),
            self.bw_shortterm,
            self.bw_delay,
        ]
        .into_iter()
        .fold(f64::INFINITY, f64::min);
        Metrics {
            congestion_window: self.window(),
            ssthresh: None,
            pacing_rate: Some(self.pacing_rate.round() as u64),
            bandwidth_estimate: (estimate > 0.0).then_some(estimate.round() as u64),
            probe_inflight: self.probe_inflight(),
        }
    }

    fn probes(&self) -> bool {
        true
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }
}

/// The maximum delivery rate of each of the last BBR.MaxBwFilterLen cycles
#[derive(Debug, Clone, Default)]
struct CycleMax {
    /// Each cycle's maximum, the current one at `cycle` modulo the length
    slots: [f64; MAX_BW_FILTER_LEN],
    /// equivalent to BBR.cycle_count: the current cycle, whose slot takes new samples
    cycle: u64,
}

impl CycleMax {
    /// Takes `rate` into the current cycle
    fn update(&mut self, rate: f64) {
        let slot = &mut self.slots[self.cycle as usize % MAX_BW_FILTER_LEN];
        *slot = slot.max(rate);
    }

    /// Starts a new cycle, dropping the oldest one's samples
    ///
    /// A cycle without samples is not a cycle, so it keeps the window, as Linux BBRv3's
    /// `bbr_advance_max_bw_filter` does; otherwise two advances in a row would empty it.
    fn advance(&mut self) {
        if self.slots[self.cycle as usize % MAX_BW_FILTER_LEN] == 0.0 {
            return;
        }
        self.cycle = self.cycle.saturating_add(1);
        self.slots[self.cycle as usize % MAX_BW_FILTER_LEN] = 0.0;
    }

    /// The maximum over the window, zero before any sample
    fn max(&self) -> f64 {
        self.slots.iter().copied().fold(0.0, f64::max)
    }
}

/// Which rounds losses started, so the ACK that revealed them, reported next with the same `now`,
/// restarts them from its own deliveries.
#[derive(Debug, Clone, Copy)]
struct LossMarks {
    /// When the losses were declared.
    at: Instant,
    /// Whether they started a packet-timed round, as ending ProbeBW_UP does.
    round: bool,
    /// Whether they opened a loss round.
    loss_round: bool,
}

/// Configuration for the BBRv3 congestion controller: plain BBRv3 by default, or KBR via
/// [`Config::kbr`]
#[derive(Debug, Clone)]
pub struct Config {
    initial_window: u64,
    delay_bound: bool,
    kbr: bool,
    #[cfg(feature = "_ablation")]
    ablation: Ablation,
}

/// What the `_ablation` feature turns off or observes in BBR3, for bench/cc-sim
#[cfg(feature = "_ablation")]
#[derive(Debug, Clone, Default)]
struct Ablation {
    /// Never skip a due ProbeRTT for an application-limited flow, as the draft does
    no_probe_rtt_skip: bool,
    /// Report and probe from BBR.max_bw alone, without the application-limited aged filter
    no_aged_estimate: bool,
    /// Counts each ProbeRTT entry
    probe_rtt_entries: Option<Arc<std::sync::atomic::AtomicU64>>,
}

#[cfg(feature = "_ablation")]
impl Config {
    /// Whether an application-limited flow may skip a due ProbeRTT; on by default.
    pub fn probe_rtt_skip(&mut self, value: bool) -> &mut Self {
        self.ablation.no_probe_rtt_skip = !value;
        self
    }

    /// Whether the reported estimate ages with application-limited samples; on by default.
    pub fn aged_estimate(&mut self, value: bool) -> &mut Self {
        self.ablation.no_aged_estimate = !value;
        self
    }

    /// Adds one to `counter` on each ProbeRTT entry.
    pub fn probe_rtt_entries(&mut self, counter: Arc<std::sync::atomic::AtomicU64>) -> &mut Self {
        self.ablation.probe_rtt_entries = Some(counter);
        self
    }
}

impl Config {
    /// KBR: MoQ's BBR3 ([`Config::default`]) plus an RTT-based step-down for live media.
    ///
    /// On a path with spare window and RTT near its minimum, modest losses on
    /// application-limited flights leave the estimate and duplicate probes intact.
    ///
    /// Without receive timestamps, BBR3 holds its bandwidth estimate for up to two probe cycles
    /// after a lossless capacity drop, so the bottleneck queue grows for seconds. KBR detects the
    /// drop from round-level RTT and delivery rate and drains the queue, standing down under
    /// competing loss-based traffic or a propagation-RTT route change.
    ///
    /// How soon depends on the size of the drop and where in the probe cycle it lands. In
    /// simulated bulk flows at 40 ms RTT, the estimate follows a drop to half the rate in
    /// about 1 s at worst. A drop to a quarter typically takes under 1 s but up to 6.5 s, and one
    /// to a tenth typically about 3 s but up to about 11 s, while the queue grows:
    /// <https://github.com/moq-dev/moq/issues/13929>.
    pub fn kbr() -> Self {
        Self {
            kbr: true,
            ..Self::default()
        }
    }

    /// Brake when the peer's receive timestamps show the bottleneck queue growing.
    ///
    /// A trend line over the forward delay, as GoogCC fits one, detects the queue growing. BBR3
    /// then bounds its bandwidth estimate, and with it the pacing rate and the window, at the
    /// delivery rate the queue's growth measured: a bandwidth probe stops there, as it stops on
    /// loss, and growth outside a probe sets the bound below that rate, so the queue drains.
    /// Startup and ProbeBW_UP raise the bound to whatever they deliver, so the probes, native
    /// probing included, still find capacity that comes back. Startup and the model are BBR3's
    /// own.
    ///
    /// Without receive timestamps, which the transport requests separately, it does nothing.
    /// Off by default.
    ///
    /// Test support, enabled by the `lab` feature, until the realtime bake-off decides whether it
    /// ships.
    #[cfg(any(test, feature = "lab"))]
    pub fn delay_bound(&mut self, value: bool) -> &mut Self {
        self.delay_bound = value;
        self
    }

    /// Default limit on the amount of outstanding data in bytes.
    ///
    /// Recommended value: `min(10 * max_datagram_size, max(2 * max_datagram_size, 14720))`.
    /// Raised to at least four datagrams of the path MTU, BBR's `MinPipeCwnd`.
    pub fn initial_window(&mut self, value: u64) -> &mut Self {
        self.initial_window = value;
        self
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // Bounded by the datagram size a path starts at, not [`MAX_DATAGRAM_SIZE`] (the
            // RFC 9000 ceiling), which would clamp 14720 up to 9x the intended window.
            initial_window: 14720.clamp(2 * BASE_DATAGRAM_SIZE, 10 * BASE_DATAGRAM_SIZE),
            delay_bound: false,
            kbr: false,
            #[cfg(feature = "_ablation")]
            ablation: Ablation::default(),
        }
    }
}

impl Factory for Config {
    fn build(self: Arc<Self>, init: Init) -> Box<dyn Controller> {
        Box::new(Bbr3::new(self, init))
    }
}

#[cfg(test)]
mod test;

#[cfg(kani)]
mod proofs;
