#[cfg(test)]
mod bench;
mod delay;
mod max_filter;

#[cfg(test)]
use std::collections::VecDeque;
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
/// RTT-based capacity-drop detector acts, preventing low-RTT LAN jitter from tripping it.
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

/// The deepest burst allowance a raise of the reported estimate is proof against, in bytes: half
/// the largest burst BBR itself sends, 64 KiB
/// (<https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.3>). A probe has to
/// deliver this much past the estimate before a raise, so a deeper one costs every probe more.
const BURST_ALLOWANCE: u64 = HIGH_PACE_MAX_QUANTUM / 2;

/// How far a sample must read above the reported estimate to claim more: a quarter of the gain
/// ProbeBW_UP paces past it, so a full path's own jitter claims nothing.
const CLAIM_GAIN: f64 = 1.0 + (PROBE_BW_UP_PACING_GAIN - 1.0) / 4.0;

/// How far above the last rate a run proved a bound may follow a sample without another run: a
/// packet in the 32 or so of a [`BURST_ALLOWANCE`], as finely as the run measured it. Outrunning
/// a bound that is this close takes seconds, so an estimate would stall just short of the path.
const SAMPLE_NOISE: f64 = 1.0 + 1.0 / 32.0;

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
    bw_probe_fill: bool,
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
    /// Holds the reported estimate to what the path sustained, `None` until Startup ends.
    sustained: Option<Sustained>,
    /// Whether the transport filled a probe since the last ProbeBW_DOWN: only then does a sample
    /// claim more than the estimate.
    probed: bool,
    #[cfg(feature = "_ablation")]
    ablation: Ablation,
}

/// What the path delivered beyond one bound on the reported estimate, which raising that bound
/// must show no burst allowance explains.
///
/// A token bucket of rate `r` and depth `b` delivers at most `b + r * t` over any time `t`. So
/// delivering [`BURST_ALLOWANCE`] more than `base * t` since the run began proves `r > base` for
/// every `b` up to that allowance, whatever the rate, the round trip, or how the sends were
/// spaced. One round trip's delivery rate proves nothing: it reads up to `r + b / rtt`.
#[derive(Debug, Clone, Copy)]
struct Surplus {
    /// When the run began: the last ACK by which the bound explained all it delivered.
    since: Instant,
    /// C.delivered when the run began.
    delivered: u64,
    /// The bound when the run began.
    base: f64,
    /// The ACK by which the run had proved itself, and C.delivered then. Once what followed
    /// proves itself too, the run drops what came before, so its mean stays recent.
    proved: Option<(Instant, u64)>,
    /// The bound the last time that happened, or when the run began.
    held: f64,
}

impl Surplus {
    fn new(now: Instant, delivered: u64, base: f64) -> Self {
        Self {
            since: now,
            delivered,
            base,
            proved: None,
            held: base,
        }
    }

    /// The bytes delivered from `since`, when C.delivered was `prior`, to `now` beyond what the
    /// base explains, and the mean rate they arrived at.
    fn weigh(&self, since: Instant, prior: u64, now: Instant, delivered: u64) -> (f64, f64) {
        let elapsed = now.saturating_duration_since(since).as_secs_f64();
        let run = delivered.saturating_sub(prior) as f64;
        (
            run - self.base * elapsed,
            run / elapsed.max(f64::MIN_POSITIVE),
        )
    }

    /// Weighs an ACK at `now` that brought C.delivered to `delivered` and sampled `rate`,
    /// returning what the bound, `held` now, may rise to: the rate sampled, up to the probing
    /// gain over the run's mean, or zero before the run proves one.
    fn on_ack(&mut self, now: Instant, delivered: u64, rate: f64, held: f64) -> f64 {
        const ALLOWANCE: f64 = BURST_ALLOWANCE as f64;
        let (surplus, mut mean) = self.weigh(self.since, self.delivered, now, delivered);
        // Over once the base explains everything the path delivered.
        let mut over = surplus <= 0.0;
        let proved = surplus >= ALLOWANCE;
        if proved {
            let (since, prior) = *self.proved.get_or_insert((now, delivered));
            let later = self.weigh(since, prior, now, delivered);
            if later.0 >= ALLOWANCE {
                // Over too once another proof raised the bound no further. Not as soon as the
                // bound passes the mean, which lags a climb: the last step to the path's rate
                // would then have to outrun a base just short of it.
                over = held <= self.held;
                self.held = held;
                (self.since, self.delivered) = (since, prior);
                self.proved = Some((now, delivered));
                mean = later.1;
            }
        }
        if over {
            *self = Self::new(now, delivered, held);
            return 0.0;
        }
        if proved {
            rate.min(mean * PROBE_BW_UP_PACING_GAIN)
        } else {
            0.0
        }
    }

    /// Whether the run outran its base by the ACK that brought C.delivered to `delivered`.
    fn is_open(&self, delivered: u64) -> bool {
        delivered > self.delivered
    }
}

/// Holds the reported estimate to rates the path sustained, each bound on it by its own
/// [`Surplus`]. BBR.max_bw and `bw_delay` themselves follow every sample: they pace what the
/// application sends next.
///
/// A raise is to a rate sampled, no more than the probing gain over the run's mean. The mean counts
/// the burst too: over a run that began at `base`, a bucket of depth `b` lifts it past `r` by at
/// most `b / BURST_ALLOWANCE` of what it is above `base`.
#[derive(Debug, Clone, Copy)]
struct Sustained {
    /// BBR.max_bw as far as the path sustained it.
    max_bw: f64,
    max_bw_run: Surplus,
    /// The aged estimate as far as the path sustained it.
    aged_bw: f64,
    aged_bw_run: Surplus,
    /// `bw_delay` as far as the path sustained it, infinite while that is.
    bw_delay: f64,
    bw_delay_run: Surplus,
    /// The rate the latest sample claims above the estimate, or zero. Only a probe claims.
    claimed: f64,
    /// C.delivered as of the latest claim, which stands for the round after it.
    claimed_at: u64,
}

impl Sustained {
    fn new(now: Instant, delivered: u64, max_bw: f64, aged_bw: f64, bw_delay: f64) -> Self {
        Self {
            max_bw,
            max_bw_run: Surplus::new(now, delivered, max_bw),
            aged_bw,
            aged_bw_run: Surplus::new(now, delivered, aged_bw),
            bw_delay,
            bw_delay_run: Surplus::new(now, delivered, bw_delay),
            claimed: 0.0,
            claimed_at: 0,
        }
    }
}

/// The RTT-based lossless capacity-drop detector: its lifecycle and the round it is measuring.
#[derive(Debug, Clone, Copy, Default)]
struct RttStepDown {
    phase: StepDownPhase,
    round: StepDownRound,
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
        /// [`Sustained::bw_delay`] before it, likewise.
        prev_sustained: f64,
    },
    /// Measuring a round of packets sent after the cut, to verify the standing queue shrank below
    /// `prev_rtt`.
    Verifying {
        prev_rtt: Duration,
        prev_bw_delay: f64,
        prev_sustained: f64,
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
    /// The most delivery rate sampled: the bottleneck's ceiling.
    max_bw: f64,
    /// Whether a packet was declared lost.
    loss: bool,
    /// Whether no probe shaped the round: every ACK arrived in ProbeBW or Startup, outside a
    /// Startup or ProbeBW_UP the flow had the data to fill, and carried no trailing feedback from
    /// the preceding ProbeBW_UP.
    steady: bool,
    /// Whether any sample was application-limited.
    app_limited: bool,
    /// When the round's first ACK arrived, and the RTT it sampled.
    first: Option<(Instant, Duration)>,
}

impl Default for StepDownRound {
    fn default() -> Self {
        Self {
            min_rtt: None,
            max_bw: 0.0,
            loss: false,
            steady: true,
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
            bw_probe_fill: false,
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
            rtt_step_down: config.rtt_step_down.then(RttStepDown::default),
            sustained: None,
            probed: false,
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
    ///
    /// Once Startup has measured the path, a sample raises the reported estimate only as far as
    /// [`Sustained`] shows no token bucket's burst explains it.
    fn update_max_bw(&mut self, prior_delivered: u64, app_limited: bool, now: Instant) {
        self.update_round(prior_delivered);
        let Some(rate_sample) = self.rs else {
            return;
        };
        if rate_sample.delivery_rate <= 0.0 {
            return;
        }
        let rate = rate_sample.delivery_rate.round();
        let aged_bw_proven = self.weigh_sample(now, rate_sample);
        if !rate_sample.is_app_limited || rate_sample.delivery_rate >= self.max_bw {
            self.max_bw_filter.update(rate);
            self.max_bw = self.max_bw_filter.max();
        }
        if let Some(sustained) = &mut self.sustained {
            sustained.max_bw = sustained.max_bw.min(self.max_bw);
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
            let held = self.aged_bw_filter.max();
            let limit = self.sustained.map_or(f64::INFINITY, |sustained| {
                sustained.aged_bw.min(held) * SAMPLE_NOISE
            });
            self.aged_bw_filter
                .update(rate.min(held.max(limit).max(aged_bw_proven)));
            if let Some(sustained) = &mut self.sustained
                && (aged_bw_proven > held || self.aged_bw_filter.max() < sustained.aged_bw)
            {
                sustained.aged_bw = self.aged_bw_filter.max();
            }
        }
    }

    /// Weighs a rate sample against the bounds on the reported estimate, raising
    /// [`Sustained::max_bw`] to what it proves and returning what it proves for the aged
    /// estimate: any rate until [`Sustained`] holds the estimate, and zero for no proof.
    fn weigh_sample(&mut self, now: Instant, sample: Sample) -> f64 {
        let aged_bw = self.aged_bw();
        if self.sustained.is_none() && self.full_bw_reached {
            self.sustained = Some(Sustained::new(
                now,
                self.delivered,
                self.max_bw,
                aged_bw,
                self.bw_delay,
            ));
        }
        let Some(sustained) = &mut self.sustained else {
            return f64::INFINITY;
        };
        let (delivered, rate) = (self.delivered, sample.delivery_rate);
        let max_bw = (sustained.max_bw * SAMPLE_NOISE).min(self.max_bw);
        let max_bw_proven = sustained.max_bw_run.on_ack(now, delivered, rate, max_bw);
        let aged_bw_proven = sustained.aged_bw_run.on_ack(now, delivered, rate, aged_bw);
        sustained.max_bw = sustained.max_bw.max(max_bw_proven);
        if sustained.bw_delay.is_infinite() {
            // Unset until now, so no run has weighed it.
            sustained.bw_delay_run = Surplus::new(now, delivered, self.bw_delay);
        }
        sustained.bw_delay = sustained.bw_delay.min(self.bw_delay);
        let bw_delay = (sustained.bw_delay * SAMPLE_NOISE).min(self.bw_delay);
        if bw_delay.is_finite() {
            let proven = sustained
                .bw_delay_run
                .on_ack(now, delivered, rate, bw_delay);
            sustained.bw_delay = sustained.bw_delay.max(proven);
        }

        let reported = max_bw.min(aged_bw).min(bw_delay);
        let claims = self.probed
            && rate > reported * CLAIM_GAIN
            && (max_bw >= rate || sustained.max_bw_run.is_open(delivered))
            && (aged_bw >= rate || sustained.aged_bw_run.is_open(delivered))
            && (bw_delay >= rate || sustained.bw_delay_run.is_open(delivered));
        sustained.claimed = 0.0;
        if claims {
            sustained.claimed = rate;
            // Rounds before a new claim, which an earlier attempt in this ProbeBW_UP filled, are
            // no plateau of this one.
            if sample.prior_delivered >= sustained.claimed_at
                && self.state == BbrState::ProbeBw(ProbeBwSubstate::Up)
            {
                self.full_bw = rate;
                self.full_bw_count = 0;
                self.full_bw_now = false;
            }
            sustained.claimed_at = delivered;
        }
        aged_bw_proven
    }

    /// The rate a probe claims the path carries before a run has proved it, or zero. The probe
    /// climbs on it, so a wider path is outrun, and so proved, sooner.
    fn claimed_bw(&self) -> f64 {
        match (&self.sustained, self.state) {
            (Some(sustained), BbrState::ProbeBw(ProbeBwSubstate::Up)) => sustained.claimed,
            _ => 0.0,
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
        if self.full_bw_reached {
            return;
        }

        // All three criteria of section 5.3.1.3 must hold: at least one full packet-timed round
        // trip spent in fast recovery, a round-trip loss rate above `LOSS_THRESH`
        // (`is_inflight_too_high`), and at least `STARTUP_FULL_LOSS_CNT` lost packets within
        // that round trip.
        if self.loss_round_start
            && self.in_recovery_for_a_full_round()
            && self.loss_events_in_round >= STARTUP_FULL_LOSS_CNT
            && self.is_inflight_too_high()
        {
            let mut new_inflight_hi = self.bdp.max(self.inflight_latest);
            if let Some(rate_sample) = self.rs
                && new_inflight_hi < rate_sample.delivered
            {
                new_inflight_hi = rate_sample.delivered;
            }
            self.undo_state = Some(BbrState::Startup);
            self.inflight_longterm = new_inflight_hi;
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
                prev_sustained: f64::INFINITY,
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
        if !self.bw_probe_fill && due {
            self.bw_probe_fill = true;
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
            self.bw_probe_fill = false;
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
            let claiming = self.rs.is_some_and(|rs| {
                self.sustained
                    .is_some_and(|sustained| rs.prior_delivered < sustained.claimed_at)
            });
            if !claiming {
                return true;
            }
            // The estimate stands still until the run proves the claim, so the rounds it stood
            // are no plateau.
            self.reset_full_bw();
            if let Some(rate_sample) = self.rs {
                self.full_bw = rate_sample.delivery_rate;
            }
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

    /// equivalent to BBRHandleLostPacket <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.2>
    ///
    /// `lost_total` is C.lost counting this packet and the ones before it in its loss, as the
    /// draft counts each packet before handling it.
    fn process_lost_packet(&mut self, lost: &Lost, now: Instant, lost_total: u64) {
        self.enter_recovery(now, lost.sent);
        self.note_loss();
        if !self.check_probe_loss {
            return;
        }
        // Loss has no delivery-rate observation. Only its own flight and app-limit labels
        // participate in the congestion check; the ACK sample stays untouched.
        let mut rate_sample =
            Sample::lost(lost.packet, lost_total.saturating_sub(lost.packet.lost));
        if Self::inflight_too_high(rate_sample) {
            rate_sample.tx_in_flight = Self::inflight_at_loss(rate_sample, lost.bytes.into());
            self.handle_inflight_too_high(now, Some(rate_sample));
        }
    }

    /// equivalent to BBRNoteLoss <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.2>
    ///
    /// Every lost packet is a loss event: a media sender's tail-drop losses come as one run per
    /// frame, and counting runs would never reach `STARTUP_FULL_LOSS_CNT`.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.3>
    fn note_loss(&mut self) {
        self.start_congestion_round();
        self.loss_in_round = true;
        self.loss_events_in_round = self.loss_events_in_round.saturating_add(1);
        if let Some(detector) = &mut self.rtt_step_down {
            detector.round.loss = true;
        }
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
        self.probed = false;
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
            BbrState::ProbeBw(ProbeBwSubstate::Up) => self.bw_probe_fill,
            _ => false,
        };
        // A competing flow can inflate even the minimum RTT, making a full queue
        // look like spare inflight capacity. After loss or CE, leave probing to
        // real traffic until the min RTT filter restarts or the loss is undone.
        if !probing
            || self.min_rtt == Duration::from_secs(u64::MAX)
            || self.probe_rtt_congested.is_some()
        {
            return None;
        }
        let aged_bw = self.aged_bw().max(self.claimed_bw());
        let bw = self.bw.min(aged_bw);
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
    fn update_rtt_step_down(&mut self, prior_state: BbrState, now: Instant) {
        let Some(mut detector) = self.rtt_step_down else {
            return;
        };
        let Some(rs) = self.rs else {
            return;
        };
        if self.min_rtt == Duration::from_secs(u64::MAX) {
            return;
        }
        if !rs.rtt.is_zero() {
            detector.round.min_rtt = Some(detector.round.min_rtt.map_or(rs.rtt, |m| m.min(rs.rtt)));
        }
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
            self.lift_bw_delay(detector.phase, now);
            detector.phase = StepDownPhase::StandingDown;
        }

        if self.round_start {
            let round = std::mem::take(&mut detector.round);
            detector.phase = self.step_down_round(detector.phase, round, now, rs);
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
                prev_sustained,
            } => StepDownPhase::Verifying {
                prev_rtt,
                prev_bw_delay,
                prev_sustained,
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
                    self.lift_bw_delay(phase, now);
                    StepDownPhase::StandingDown
                }
            }
            StepDownPhase::Watching => {
                let queue_grown = round_rtt > min_rtt * STEP_DOWN_RTT_RATIO
                    && round_min_rtt.saturating_sub(self.min_rtt) > STEP_DOWN_MIN_QUEUE;
                let bw_depressed =
                    round.max_bw > 0.0 && round.max_bw < STEP_DOWN_BW_RATIO * self.bw;
                // The probe itself can leave a queue until its final feedback arrives.
                let overloaded =
                    !round.app_limited || round.outran_path(now, rs.rtt, self.max_ack_delay);
                if !(round.steady && queue_grown && bw_depressed && overloaded) {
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
                let prev_sustained = self
                    .sustained
                    .map_or(prev_bw_delay, |sustained| sustained.bw_delay);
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
                    prev_sustained,
                }
            }
        }
    }

    /// Lifts the tentative `bw_delay` cut `phase` holds, if any, back to the bound it lowered:
    /// an earlier cut that was verified stays until a probe raises it.
    fn lift_bw_delay(&mut self, phase: StepDownPhase, now: Instant) {
        if let StepDownPhase::Cut {
            prev_bw_delay,
            prev_sustained,
            ..
        }
        | StepDownPhase::Verifying {
            prev_bw_delay,
            prev_sustained,
            ..
        } = phase
        {
            self.bw_delay = self.bw_delay.max(prev_bw_delay);
            // The cut was wrong, so what the path sustained before it needs no new proof.
            if let Some(sustained) = &mut self.sustained {
                sustained.bw_delay = sustained.bw_delay.max(prev_sustained);
                sustained.bw_delay_run = Surplus::new(now, self.delivered, sustained.bw_delay);
            }
            self.bound_bw_for_model();
        }
    }
}

impl Controller for Bbr3 {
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
        self.probed = true;
        if self.state == BbrState::Startup && in_flight < self.cwnd {
            delivery.mark_app_limited(in_flight);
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
                self.lift_bw_delay(detector.phase, ack.now);
            }
            if self
                .delay
                .as_mut()
                .is_some_and(delay::Detector::take_signal)
            {
                self.bound_queue_growth(ack.now);
            }
        } else {
            self.update_rtt_step_down(prior_state, ack.now);
        }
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
            self.process_lost_packet(lost, loss.now, lost_total);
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
        let (max_bw, bw_delay) = match &self.sustained {
            Some(sustained) => (
                (sustained.max_bw * SAMPLE_NOISE).min(self.max_bw),
                (sustained.bw_delay * SAMPLE_NOISE).min(self.bw_delay),
            ),
            None => (self.max_bw, self.bw_delay),
        };
        let estimate = [max_bw, self.aged_bw(), self.bw_shortterm, bw_delay]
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
    rtt_step_down: bool,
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
    /// Without receive timestamps, BBR3 holds its bandwidth estimate for up to two probe cycles
    /// after a lossless capacity drop, so the bottleneck queue grows for seconds. KBR detects the
    /// drop from round-level RTT and delivery rate and drains the queue within about 2 s, standing
    /// down under competing loss-based traffic or a propagation-RTT route change.
    pub fn kbr() -> Self {
        Self {
            rtt_step_down: true,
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
            rtt_step_down: false,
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
mod test {
    mod clock;
    mod recovery;
    mod token_bucket;

    use super::*;
    use crate::Acked;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::ops::{ControlFlow, Deref, DerefMut};

    /// Drives a [`Bbr3`] as a transport does, storing each sent packet's state by packet number,
    /// so tests name packets by number.
    #[derive(Debug, Clone)]
    struct Driver {
        bbr: Bbr3,
        /// The path's delivery counters, which the transport keeps beside the controller.
        delivery: Delivery,
        /// The packets in flight, by number.
        sent: BTreeMap<u64, Acked>,
        /// The packets the ACK being built acknowledges.
        acked: Vec<Acked>,
    }

    impl Driver {
        fn new(config: Arc<Config>, mtu: u16) -> Self {
            let init = Init {
                now: Instant::now(),
                mtu,
                rtt: Duration::from_millis(333),
                seed: 0,
            };
            Self {
                bbr: Bbr3::new(config, init),
                delivery: Delivery::default(),
                sent: BTreeMap::new(),
                acked: Vec::new(),
            }
        }

        /// Send packet `pn`, counting it in flight on top of what BBR last heard.
        fn send(&mut self, now: Instant, bytes: u16, pn: u64) {
            let sent = Sent {
                now,
                bytes,
                in_flight: self.bbr.inflight + u64::from(bytes),
            };
            let mut packet = self.delivery.on_sent(sent);
            self.bbr.on_sent(sent, &mut packet);
            let acked = Acked {
                sent: now,
                bytes,
                packet,
                received: None,
            };
            assert!(self.sent.insert(pn, acked).is_none(), "{pn} sent twice");
        }

        /// Add packet `pn` to the ACK being built; a number not in flight is ignored.
        fn ack(&mut self, now: Instant, sent: Instant, bytes: u64, pn: u64) {
            self.ack_received(now, sent, bytes, pn, None);
        }

        /// [`Self::ack`], reporting when the peer received the packet.
        fn ack_received(
            &mut self,
            now: Instant,
            sent: Instant,
            bytes: u64,
            pn: u64,
            received: Option<Duration>,
        ) {
            let _ = now;
            if let Some(acked) = self.sent.remove(&pn) {
                self.acked.push(Acked {
                    sent,
                    bytes: bytes as u16,
                    packet: acked.packet,
                    received,
                });
            }
        }

        /// Deliver the ACK built since the last one.
        fn end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool) {
            let packets = std::mem::take(&mut self.acked);
            self.on_ack(Ack {
                now,
                packets: &packets,
                in_flight,
                app_limited,
                rtt: Duration::from_millis(10),
            });
        }

        /// Count an ACK in the path's counters, then hand it to BBR, as the transport does.
        fn on_ack(&mut self, ack: Ack<'_>) {
            self.delivery.on_ack(&ack);
            self.bbr.on_ack(ack, &mut self.delivery);
        }

        /// Count a loss in the path's counters, then hand it to BBR, as the transport does.
        fn on_loss(&mut self, loss: Loss<'_>) {
            self.delivery.on_loss(&loss);
            self.bbr.on_loss(loss, &self.delivery);
        }

        /// Report an empty transmit poll with `in_flight` bytes outstanding.
        fn on_app_limited(&mut self, in_flight: u64) {
            self.bbr.on_app_limited(in_flight, &mut self.delivery);
        }

        /// Report a transmit poll the bandwidth probe filled with `in_flight` bytes outstanding.
        fn on_probe_filled(&mut self, in_flight: u64) {
            self.bbr.on_probe_filled(in_flight, &mut self.delivery);
        }

        /// Declare packet `pn` lost on its own.
        fn lose(&mut self, bytes: u16, pn: u64, now: Instant) {
            let acked = self.sent.remove(&pn).expect("lost packet in flight");
            let lost = Lost {
                sent: acked.sent,
                bytes,
                packet: acked.packet,
            };
            let in_flight = self.bbr.inflight.saturating_sub(bytes.into());
            self.on_loss(Loss {
                now,
                packets: &[lost],
                in_flight,
                persistent: false,
            });
        }
    }

    impl Deref for Driver {
        type Target = Bbr3;

        fn deref(&self) -> &Bbr3 {
            &self.bbr
        }
    }

    impl DerefMut for Driver {
        fn deref_mut(&mut self) -> &mut Bbr3 {
            &mut self.bbr
        }
    }

    /// PROBE_UP model taken before a (possibly spurious) loss:
    /// (state, bw_shortterm, inflight_shortterm, inflight_longterm).
    type UndoSnapshot = (BbrState, f64, u64, u64);
    /// A loss episode: (undo fields in `UndoSnapshot` order, post-loss state, post-loss
    /// inflight_longterm).
    type LossEpisode = ((Option<BbrState>, f64, u64, u64), BbrState, u64);

    /// A packet in flight in the link simulator: its packet number and the
    /// simulator-nanosecond timestamps at which it was sent and will be acked.
    struct SimPacket {
        pn: u64,
        send_ns: u64,
        ack_ns: u64,
        /// when the peer received it
        recv_ns: u64,
        /// whether the bottleneck marked the packet CE
        ce: bool,
    }

    /// Single-bottleneck FIFO link simulator driving the real BBR
    /// `on_sent`/`on_ack` path against a constant bandwidth
    /// `bw`, constant propagation `rtt_ns`, and an infinite buffer (no loss).
    /// Packets queue at the bottleneck and are served at `bw`, and are marked CE
    /// past `ce_above_ns` of queueing delay if set. The sender always
    /// has data, paced at BBR's chosen rate, so it is cwnd-limited (never
    /// application-limited). Shared harness for the constant-link tests
    /// (A.1/A.3/A.5/A.8/A.9/A.10); tests needing loss, app-limiting, a mid-flight
    /// bandwidth change, idle periods, or ACK aggregation use their own loops.
    struct Sim {
        bbr: Driver,
        base: Instant,
        flight: VecDeque<SimPacket>,
        now_ns: u64,
        next_send_ns: u64,
        // time at which the bottleneck finishes serving everything queued so far
        btl_free_ns: u64,
        inflight: u64,
        pn: u64,
        mss: u64,
        fwd_ns: u64,
        ret_ns: u64,
        // bottleneck serialization time for one MSS-sized packet
        btl_service_ns: u64,
        /// queueing delay above which the bottleneck marks packets CE, as a classic AQM does;
        /// `None` never marks
        ce_above_ns: Option<u64>,
        /// the longest queueing delay a packet has met at the bottleneck
        max_queue_ns: u64,
        /// whether each ACK reports when the peer received the packet, as receive timestamps do
        timestamps: bool,
        /// each packet's queueing delay at the bottleneck, by when it reached it
        queues: Vec<(u64, u64)>,
        /// ACK aggregation, as on Wi-Fi and cellular links: the receiver releases ACKs in bursts,
        /// the gaps between them drawn uniformly from the range by the seeded generator. `None`
        /// acknowledges each packet as it leaves the bottleneck.
        aggregation: Option<(std::ops::Range<u64>, Pcg32)>,
        /// when the receiver next releases its held ACKs
        release_ns: u64,
    }

    impl Sim {
        fn new(config: Config, mss: u64, bw: f64, rtt_ns: u64) -> Self {
            Self {
                bbr: Driver::new(Arc::new(config), mss as u16),
                base: Instant::now(),
                flight: VecDeque::new(),
                now_ns: 0,
                next_send_ns: 0,
                btl_free_ns: 0,
                inflight: 0,
                pn: 0,
                mss,
                fwd_ns: rtt_ns / 2,
                ret_ns: rtt_ns / 2,
                btl_service_ns: (mss as f64 / bw * 1e9).round() as u64,
                ce_above_ns: None,
                max_queue_ns: 0,
                timestamps: false,
                queues: Vec::new(),
                aggregation: None,
                release_ns: 0,
            }
        }

        /// Aggregate ACKs into bursts released every `gap_ns` on average, varying by half either
        /// way, drawn from `seed`.
        fn aggregate(&mut self, gap_ns: u64, seed: u64) {
            let range = gap_ns / 2..gap_ns * 3 / 2;
            self.aggregation = Some((range, Pcg32::seed_from_u64(seed)));
        }

        /// Change the bottleneck's bandwidth for packets sent from now on, since `run` schedules
        /// each packet's bottleneck finish when it is sent.
        fn set_bw(&mut self, bw: f64) {
            self.btl_service_ns = (self.mss as f64 / bw * 1e9).round() as u64;
        }

        /// Convert a simulator-nanosecond offset into an `Instant`.
        fn at(&self, off_ns: u64) -> Instant {
            self.base.saturating_add(Duration::from_nanos(off_ns))
        }

        /// Send `count` packets at `now_ns` outside the link model, for scripted tests that
        /// choose each ACK with [`Self::ack`].
        fn send(&mut self, now_ns: u64, count: u64) {
            for _ in 0..count {
                let now = self.at(now_ns);
                self.bbr.send(now, self.mss as u16, self.pn);
                self.inflight += self.mss;
                self.flight.push_back(SimPacket {
                    pn: self.pn,
                    send_ns: now_ns,
                    ack_ns: now_ns,
                    recv_ns: now_ns,
                    ce: false,
                });
                self.pn += 1;
            }
        }

        /// Deliver one ACK frame at `now_ns` covering `pns`, as the transport does: one `on_ack`
        /// carrying every packet and the post-ACK inflight.
        fn ack(&mut self, now_ns: u64, pns: impl IntoIterator<Item = u64>, app_limited: bool) {
            let now = self.at(now_ns);
            for pn in pns {
                let i = self.flight.iter().position(|p| p.pn == pn).unwrap();
                let p = self.flight.remove(i).unwrap();
                self.inflight -= self.mss;
                let sent = self.at(p.send_ns);
                self.bbr.ack(now, sent, self.mss, pn);
            }
            self.bbr.end_acks(now, self.inflight, app_limited);
        }

        /// Deliver one ACK frame as [`Self::ack`] does, whose ECN counts report new CE marks. The
        /// transport then reports a congestion event for the largest acknowledged packet.
        fn ack_ce(&mut self, now_ns: u64, pns: impl IntoIterator<Item = u64>) {
            let pns: Vec<u64> = pns.into_iter().collect();
            let largest = *pns.iter().max().unwrap();
            let sent_ns = self
                .flight
                .iter()
                .find(|p| p.pn == largest)
                .unwrap()
                .send_ns;
            self.ack(now_ns, pns, false);
            self.bbr.bbr.on_ce(Ce {
                now: self.at(now_ns),
                sent: self.at(sent_ns),
            });
        }

        /// Send `count` packets at `now_ns` and acknowledge them in one ACK `rtt_ns` later: one
        /// round when nothing else is in flight.
        fn round(&mut self, now_ns: u64, count: u64, rtt_ns: u64) {
            let first = self.pn;
            self.send(now_ns, count);
            self.ack(now_ns + rtt_ns, first..self.pn, false);
        }

        /// [`Self::round`], with the ACK reporting CE marks.
        fn round_ce(&mut self, now_ns: u64, count: u64, rtt_ns: u64) {
            let first = self.pn;
            self.send(now_ns, count);
            self.ack_ce(now_ns + rtt_ns, first..self.pn);
        }

        /// Report an empty transmit poll that nothing held back, as the transport does.
        fn starve(&mut self) {
            self.bbr.on_app_limited(self.inflight);
        }

        /// Report a transmit poll the bandwidth probe filled once the application ran dry, as the
        /// transport does.
        fn fill_probe(&mut self) {
            self.bbr.on_probe_filled(self.inflight);
        }

        /// Declare packet `pn` lost at `now_ns`, outside any ACK.
        fn lose(&mut self, now_ns: u64, pn: u64) {
            let i = self.flight.iter().position(|p| p.pn == pn).unwrap();
            self.flight.remove(i);
            self.inflight -= self.mss;
            self.bbr.lose(self.mss as u16, pn, self.at(now_ns));
        }

        /// Advance to the ACK that enters the requested phase.
        fn run_to(&mut self, state: BbrState) {
            self.run(
                1_000_000,
                |_| ControlFlow::Continue(()),
                |bbr, _, _, _| {
                    if bbr.state == state {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                },
            );
        }

        /// Drive the send/ack loop for up to `max_iters` steps. On each step the
        /// sender sends if the window allows and a send is due no later than the
        /// next ack, otherwise it processes the next ack. `on_send` runs after each
        /// send, `on_ack` after each ACK; either returning
        /// `ControlFlow::Break` stops the loop. Panics if the window fills with
        /// nothing in flight, or if `max_iters` elapses without a break.
        fn run(
            &mut self,
            max_iters: u64,
            mut on_send: impl FnMut(&mut Driver) -> ControlFlow<()>,
            mut on_ack: impl FnMut(&mut Driver, u64, u64, u64) -> ControlFlow<()>,
        ) {
            for _ in 0..max_iters {
                let can_send = self.inflight + self.mss <= self.bbr.window();
                // Report the cwnd-blocked signal as the connection layer does: always-backlogged,
                // so whenever the window (not pacing) is what stops the send, the flow is
                // cwnd-limited.
                if !can_send {
                    self.bbr.on_cwnd_limited();
                }
                let next_ack = self.flight.front().map(|p| p.ack_ns);
                let do_send = can_send && next_ack.is_none_or(|ack| self.next_send_ns <= ack);

                if do_send {
                    self.now_ns = self.now_ns.max(self.next_send_ns);
                    let send_ns = self.now_ns;
                    // enqueue at the FIFO bottleneck, served at bw
                    let arrival = send_ns + self.fwd_ns;
                    let service_start = arrival.max(self.btl_free_ns);
                    let finish = service_start + self.btl_service_ns;
                    self.btl_free_ns = finish;
                    let mut ack_ns = finish + self.ret_ns;
                    if let Some((range, rng)) = &mut self.aggregation {
                        while self.release_ns < finish {
                            self.release_ns += rng.random_range(range.clone());
                        }
                        ack_ns = self.release_ns + self.ret_ns;
                    }
                    let queue_ns = service_start - arrival;
                    self.max_queue_ns = self.max_queue_ns.max(queue_ns);
                    self.queues.push((arrival, queue_ns));
                    let ce = self.ce_above_ns.is_some_and(|limit| queue_ns > limit);

                    self.bbr.send(
                        self.base.saturating_add(Duration::from_nanos(send_ns)),
                        self.mss as u16,
                        self.pn,
                    );
                    self.inflight += self.mss;
                    self.flight.push_back(SimPacket {
                        pn: self.pn,
                        send_ns,
                        ack_ns,
                        recv_ns: finish,
                        ce,
                    });

                    // pace the next send at BBR's chosen pacing rate
                    let pacing = self.bbr.pacing_rate.max(1.0);
                    self.next_send_ns = send_ns + (self.mss as f64 / pacing * 1e9).round() as u64;
                    self.pn += 1;

                    if on_send(&mut self.bbr).is_break() {
                        return;
                    }
                } else if let Some(first) = self.flight.pop_front() {
                    self.now_ns = self.now_ns.max(first.ack_ns);
                    let now_at = self.base.saturating_add(Duration::from_nanos(self.now_ns));
                    // One ACK covers every packet released at this instant.
                    let mut burst = vec![first];
                    while self.flight.front().is_some_and(|p| p.ack_ns == self.now_ns) {
                        burst.extend(self.flight.pop_front());
                    }
                    for p in &burst {
                        self.inflight -= self.mss;
                        let send_at = self.base.saturating_add(Duration::from_nanos(p.send_ns));
                        let received = self.timestamps.then(|| Duration::from_nanos(p.recv_ns));
                        self.bbr
                            .ack_received(now_at, send_at, self.mss, p.pn, received);
                    }
                    self.bbr.end_acks(now_at, self.inflight, false);
                    // The ACK's ECN counts report new CE marks, so the transport reports one
                    // congestion event, sent when the newest packet the ACK acknowledged was.
                    let last = burst.last().unwrap();
                    if burst.iter().any(|p| p.ce) {
                        let sent = self.base.saturating_add(Duration::from_nanos(last.send_ns));
                        self.bbr.on_ce(Ce { now: now_at, sent });
                    }

                    if on_ack(&mut self.bbr, self.now_ns, self.inflight, last.pn).is_break() {
                        return;
                    }
                } else {
                    panic!("simulation stalled: window full but nothing in flight");
                }
            }
            panic!("simulation exceeded {max_iters} iterations without reaching the target state");
        }
    }

    #[test]
    fn default_probe_schedule_replays() {
        let mut first = Driver::new(Arc::new(Config::default()), 2500);
        let mut replay = Driver::new(Arc::new(Config::default()), 2500);
        for _ in 0..8 {
            first.pick_probe_wait();
            replay.pick_probe_wait();
            assert_eq!(first.rounds_since_bw_probe, replay.rounds_since_bw_probe);
            assert_eq!(first.bw_probe_wait, replay.bw_probe_wait);
            assert_eq!(first.reno_rounds_bound, replay.reno_rounds_bound);
        }
    }

    #[test]
    fn test_probe_rng() {
        let init = Init {
            now: Instant::now(),
            mtu: 2500,
            rtt: Duration::from_millis(333),
            seed: 17,
        };
        let mut bbr3 = Bbr3::new(Arc::new(Config::default()), init);
        bbr3.pick_probe_wait();
        assert_eq!(bbr3.rounds_since_bw_probe, 1);
        assert_eq!(bbr3.bw_probe_wait, Duration::from_millis(2910));
        // T_reno_bound is re-drawn on every pick, alongside the wall-clock bound
        assert_eq!(bbr3.reno_rounds_bound, 62);
        bbr3.pick_probe_wait();
        assert_eq!(bbr3.rounds_since_bw_probe, 0);
        assert_eq!(bbr3.bw_probe_wait, Duration::from_millis(2244));
        assert_eq!(bbr3.reno_rounds_bound, 63);
    }

    /// BBR draft A.1, A.3, A.5 and A.8 exercise the same backlogged flow.
    #[test]
    fn backlogged_flow_enters_and_cycles_probe_bw() {
        const BW: f64 = 12_500_000.0;
        use BbrState::{Drain, ProbeBw, Startup};
        use ProbeBwSubstate::{Cruise, Down, Up};

        let mut sim = Sim::new(Config::default(), 1200, BW, 100 * MS);
        assert_eq!(sim.bbr.state, Startup);
        sim.run_to(Drain);
        assert_eq!(sim.bbr.full_bw_count, MAX_FULL_BW_COUNT);
        assert!(sim.bbr.full_bw_now && sim.bbr.full_bw_reached);
        assert!(
            (sim.bbr.max_bw / BW - 1.0).abs() < 0.02,
            "max_bw: {}",
            sim.bbr.max_bw
        );
        assert_eq!(sim.bbr.pacing_gain, DRAIN_PACING_GAIN);
        let drain_start = sim.bbr.drain_start_round;

        sim.run(
            1_000_000,
            |_| ControlFlow::Continue(()),
            |bbr, _, _, _| {
                if matches!(bbr.state, ProbeBw(_)) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        );
        // The ACK that ends DRAIN can also take DOWN straight to CRUISE.
        assert!(matches!(sim.bbr.state, ProbeBw(Down | Cruise)));
        assert!(sim.inflight <= sim.bbr.bbr.get_inflight(sim.bbr.bbr.bw, 1.0));
        assert!(
            sim.bbr.round_count <= drain_start + 3,
            "DRAIN exited on time"
        );

        sim.run_to(ProbeBw(Up));
        sim.run_to(ProbeBw(Down));
        assert_eq!(sim.bbr.full_bw_count, MAX_FULL_BW_COUNT);
        assert!(sim.bbr.full_bw_now, "the bandwidth plateau ends PROBE_UP");
        assert_eq!(sim.bbr.pacing_gain, sim.bbr.probe_bw_down_pacing_gain);
        assert_eq!(sim.bbr.pacing_gain, PROBE_BW_DOWN_PACING_GAIN);
        assert!(sim.bbr.inflight > sim.bbr.bbr.get_inflight(sim.bbr.bbr.max_bw, 1.0));

        sim.run_to(ProbeBw(Cruise));
        assert_eq!(sim.bbr.pacing_gain, sim.bbr.default_pacing_gain);
        assert!(sim.bbr.inflight <= sim.bbr.bbr.get_inflight(sim.bbr.bbr.max_bw, 1.0));
    }

    /// A.2: Exiting STARTUP on loss when application-limited.
    /// equivalent to: <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.1.3>
    ///
    /// Drives a STARTUP flow whose delivery-rate samples are all app-limited (a
    /// media sender bursting one frame at a time, far below cwnd), so
    /// `check_full_bw_reached` bails every round (`rate_sample.is_app_limited`
    /// short-circuit) and the bandwidth-plateau path can never end STARTUP. The
    /// bottleneck is a tail-drop queue that cannot hold a frame: each frame loses
    /// its last packets as one run, so a round trip sees a few runs but many lost
    /// packets. Draft-07 counts every lost packet, so
    /// `check_startup_high_loss` sees at least `STARTUP_FULL_LOSS_CNT` events above
    /// `LOSS_THRESH` (2%) and ends STARTUP: `full_bw_now`/`full_bw_reached` become
    /// true and the flow transitions STARTUP -> DRAIN, purely from loss.
    #[test]
    fn startup_exits_to_drain_on_loss_when_app_limited() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated bottleneck bandwidth: 3 Mbit/s in bytes/sec, what a 50 Mbit/s
        /// link shrank to
        const BW: f64 = 375_000.0;
        /// simulated propagation round-trip time
        const RTT_NS: u64 = 60_000_000;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;
        /// a 30 fps sender
        const FRAME_NS: u64 = 33_333_333;
        /// packets per frame, sent back to back, about 4 Mbit/s offered to the link
        const FRAME_PACKETS: u64 = 14;
        /// the tail-drop queue: a packet that arrives with this many queued is dropped
        const QUEUE_PACKETS: u64 = 6;

        // bottleneck serialization time for one MSS-sized packet
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        // Drive the production default configuration.
        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
            lost: bool,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;
        let mut next_frame_ns: u64 = 0;
        // lost packets and the runs they came in
        let (mut lost_packets, mut lost_runs) = (0u64, 0u64);

        // Whether BBRCheckStartupHighLoss ever observed a too-high loss rate
        // (the A.2 signal). Sampled right after each ack is processed.
        let mut observed_high_loss = false;

        // Counts of STARTUP delivery-rate samples by app-limited flag. The
        // app-limited samples are the precondition A.2 relies on: they are what
        // check_full_bw_reached short-circuits on, blocking the bandwidth-plateau
        // exit so that loss is the only thing that can end STARTUP.
        let mut startup_app_limited_samples = 0u64;
        let mut startup_non_app_limited_samples = 0u64;

        // captured on the STARTUP -> DRAIN edge (DRAIN is only ever entered from
        // STARTUP, via check_startup_done).
        let mut transition: Option<(u64, bool, bool)> = None;

        for _ in 0..1_000_000 {
            let next_ack = flight.front().map(|p| p.ack_ns);

            if next_ack.is_none_or(|ack| next_frame_ns <= ack) {
                // The frame leaves at once, whatever the window.
                now_ns = now_ns.max(next_frame_ns);
                let mut run = false;
                for _ in 0..FRAME_PACKETS {
                    let arrival = now_ns + FWD_NS;
                    let queued = btl_free_ns.saturating_sub(arrival).div_ceil(btl_service_ns);
                    let lost = queued >= QUEUE_PACKETS;
                    let ack_ns = if lost {
                        // Loss detection waits for what the queue holds ahead of it.
                        lost_packets += 1;
                        lost_runs += u64::from(!run);
                        btl_free_ns + btl_service_ns + RET_NS
                    } else {
                        btl_free_ns = arrival.max(btl_free_ns) + btl_service_ns;
                        btl_free_ns + RET_NS
                    };
                    run = lost;

                    bbr.send(at(now_ns), MSS as u16, pn);
                    inflight += MSS;
                    flight.push_back(InFlight {
                        pn,
                        send_ns: now_ns,
                        ack_ns,
                        lost,
                    });
                    // Emulate MarkConnectionAppLimited. `on_ack` only stamps the marker
                    // when the caller reports app-limited, so drive it here as a genuinely
                    // app-limited quinn connection would.
                    bbr.delivery.mark_app_limited(bbr.bbr.inflight);
                    pn += 1;
                }
                next_frame_ns += FRAME_NS;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.ack_ns);
                inflight -= MSS;
                if p.lost {
                    bbr.lose(MSS as u16, p.pn, at(now_ns));
                } else {
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                    if bbr.state == BbrState::Startup {
                        match bbr.rs.map(|rs| rs.is_app_limited) {
                            Some(true) => {
                                startup_app_limited_samples =
                                    startup_app_limited_samples.saturating_add(1)
                            }
                            Some(false) => {
                                startup_non_app_limited_samples =
                                    startup_non_app_limited_samples.saturating_add(1)
                            }
                            None => {}
                        }
                    }
                }
                // Sample before the ACK replaces the rate sample's loss fields.
                observed_high_loss |= bbr.is_inflight_too_high();
                bbr.end_acks(at(now_ns), inflight, true);
                if bbr.state == BbrState::Drain {
                    transition = Some((bbr.full_bw_count, bbr.full_bw_now, bbr.full_bw_reached));
                    break;
                }
            }
        }

        // A frame's lost tail is one run, so the runs alone never reach the count.
        assert!(lost_runs > 0 && lost_packets >= 3 * lost_runs);

        // Landed on the STARTUP -> DRAIN edge.
        let (full_bw_count, full_bw_now, full_bw_reached) =
            transition.expect("BBR never left STARTUP on loss");

        // Loss, not the plateau path, drove the exit: the plateau path is
        // blocked by app-limited samples, so full_bw_count stayed below the
        // 3-round plateau threshold.
        assert!(
            full_bw_count < MAX_FULL_BW_COUNT,
            "expected loss-driven exit, but plateau counter reached {full_bw_count}"
        );
        assert!(
            observed_high_loss,
            "BBRCheckStartupHighLoss never observed a too-high loss rate"
        );
        // The app-limited precondition held: STARTUP delivery-rate samples were
        // app-limited, so app-limiting (not a race with loss) kept the plateau
        // path from completing. The only packets sent non-app-limited are
        // the two warmup packets (pn 0 and 1, before app_limited was first set
        // nonzero); the bound tolerates them in case they are acked in STARTUP.
        assert!(
            startup_app_limited_samples > 0,
            "no app-limited STARTUP samples observed"
        );
        assert!(
            startup_non_app_limited_samples <= 2,
            "expected app-limited samples throughout STARTUP, saw \
             {startup_non_app_limited_samples} non-app-limited"
        );
        assert!(
            full_bw_reached,
            "full_bw_reached should be set on high loss"
        );
        assert!(full_bw_now, "full_bw_now should be set on high loss");
    }

    /// BBR draft A.4: if STARTUP overestimates the link and its queue cannot drain,
    /// DRAIN still exits after three full rounds.
    #[test]
    fn drain_exits_to_probe_bw_on_time() {
        const BW: f64 = 12_500_000.0;
        let mut sim = Sim::new(Config::default(), 1200, BW, 100 * MS);
        sim.run_to(BbrState::Drain);
        let drain_start = sim.bbr.drain_start_round;

        // The cut leaves the link below the drain pacing rate. Re-time the queued
        // STARTUP backlog too, or it drains at the old rate and ends DRAIN early.
        // The link keeps sending when the congestion window allows it and reports
        // window limitation while the backlog is above BDP.
        sim.set_bw(BW * 0.8 * DRAIN_PACING_GAIN);
        let mut served = sim.now_ns;
        for packet in &mut sim.flight {
            served = (packet.send_ns + sim.fwd_ns).max(served) + sim.btl_service_ns;
            packet.recv_ns = served;
            packet.ack_ns = served + sim.ret_ns;
        }
        sim.btl_free_ns = served;

        let mut last_round = drain_start;
        assert!(sim.inflight > sim.bbr.bbr.get_inflight(sim.bbr.bbr.bw, 1.0));
        sim.run(
            1_000_000,
            |_| ControlFlow::Continue(()),
            |bbr, _, inflight, _| {
                let bdp = bbr.bbr.get_inflight(bbr.bbr.bw, 1.0);
                if bbr.state == BbrState::Drain {
                    if bbr.round_count != last_round {
                        assert!(
                            inflight > bdp,
                            "round {} drained to the BDP",
                            bbr.round_count
                        );
                        last_round = bbr.round_count;
                    }
                    return ControlFlow::Continue(());
                }
                assert!(matches!(
                    bbr.state,
                    BbrState::ProbeBw(ProbeBwSubstate::Down | ProbeBwSubstate::Cruise)
                ));
                assert!(
                    last_round >= drain_start + 2,
                    "fewer than three DRAIN rounds observed"
                );
                assert!(
                    bbr.round_count > drain_start + 3,
                    "DRAIN exited before its deadline"
                );
                assert!(inflight > bdp, "DRAIN exited on inflight");
                ControlFlow::Break(())
            },
        );
    }

    /// Loss probing does not require an ACK's delivery-rate observation.
    #[test]
    fn loss_before_first_ack_bounds_inflight() {
        let mut sim = Sim::new(Config::default(), 1200, 1_250_000.0, 100 * MS);
        sim.send(0, 10);
        assert!(sim.bbr.rs.is_none());
        sim.bbr.check_probe_loss = true;

        sim.lose(100 * MS, 0);

        assert!(
            !sim.bbr.check_probe_loss,
            "loss stops the bandwidth probe before any ACK"
        );
        assert!(sim.bbr.inflight_longterm < u64::MAX);
        assert!(sim.bbr.rs.is_none(), "loss must not create an ACK sample");
    }

    /// Loss uses its packet's labels without relabeling the preceding or following ACK.
    #[test]
    fn loss_between_acks_preserves_ack_sample() {
        let mut sim = Sim::new(Config::default(), 1200, 1_250_000.0, 100 * MS);
        sim.send(0, 10);
        sim.bbr.delivery.app_limited = 1;
        sim.send(MS, 1);
        sim.ack(100 * MS, [0], false);
        let ack = sim.bbr.rs.unwrap();
        sim.bbr.check_probe_loss = true;

        sim.lose(101 * MS, 10);

        let after_loss = sim.bbr.rs.unwrap();
        assert_eq!(after_loss.tx_in_flight, ack.tx_in_flight);
        assert_eq!(after_loss.lost, ack.lost);
        assert_eq!(after_loss.is_app_limited, ack.is_app_limited);
        assert_eq!(after_loss.rtt, ack.rtt);
        sim.ack(102 * MS, [2], false);
        let next_ack = sim.bbr.rs.unwrap();
        assert_eq!(next_ack.tx_in_flight, 3 * sim.mss);
        assert_eq!(next_ack.lost, sim.mss);
        // Packet 2, sent at 0, samples the ACK.
        assert_eq!(next_ack.rtt, Duration::from_millis(102));
    }

    /// A.6: Exiting PROBE_UP on loss when application-limited.
    /// equivalent to BBRHandleInflightTooHigh:
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.2>
    ///
    /// NOTE: the loss-driven PROBE_UP exit runs through `handle_inflight_too_high`
    /// (BBRHandleInflightTooHigh), reached per-lost-packet from
    /// `process_lost_packet`, NOT through `maybe_go_down` (BBRIsTimeToGoDown).
    /// BBRIsTimeToGoDown only inspects the cwnd-limited/plateau signals
    /// (`full_bw_now`) and never the loss rate, so high loss cannot trigger it;
    /// the plateau path (A.5) is what BBRIsTimeToGoDown covers. This test drives
    /// the code path that ends PROBE_UP on excess loss.
    ///
    /// Same simulator as A.1/A.3/A.5, in two phases:
    ///  1. Not app-limited, no loss, full-cwnd (identical to A.5) until the flow cycles STARTUP ->
    ///     DRAIN -> PROBE_BW -> PROBE_UP.
    ///  2. Once PROBE_UP is entered, the app is throttled to a small fixed window (`APP_WINDOW`,
    ///     well below cwnd) so every fresh sample is app-limited, and 1-in-`LOSS_PERIOD` packets
    ///     are dropped -> a per-round loss rate (4%) above `BBR.LossThresh` (2%).
    ///
    /// In PROBE_UP `check_probe_loss` is true, so each lost packet is fed through
    /// `process_lost_packet`; the lost packet's own sample shows the loss exceed
    /// `LOSS_THRESH * tx_in_flight` and calls `handle_inflight_too_high`. Because
    /// the deciding sample is app-limited, the `!is_app_limited` guard in
    /// `handle_inflight_too_high` skips the `inflight_longterm` reduction (an
    /// app-limited loss sample is not trusted to lower the long-term model), yet
    /// the `state == PROBE_UP` branch still runs `start_probe_bw_down`
    /// unconditionally.
    ///
    /// Asserts that, purely from loss, the flow transitions PROBE_UP ->
    /// PROBE_DOWN with the deciding sample flagged app-limited, that the plateau
    /// path did NOT drive it (`full_bw_now` stays false, blocked by the
    /// app-limited short-circuit in `check_full_bw_reached`), and that
    /// `inflight_longterm` is updated appropriately for an app-limited sample,
    /// i.e. left unchanged across the transition rather than lowered.
    #[test]
    fn probe_bw_exits_probe_up_to_probe_down_on_loss_when_app_limited() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated bottleneck bandwidth: 100 Mbit/s in bytes/sec
        const BW: f64 = 12_500_000.0;
        /// simulated propagation round-trip time (100ms), matching A.1/A.3/A.5
        const RTT_NS: u64 = 100_000_000;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;
        /// application window once PROBE_UP is reached: bytes the app keeps
        /// outstanding. Well below the PROBE_UP cwnd (~2*BDP, ~1000 packets here)
        /// so the sender is app-limited (never cwnd-limited), keeping every sample
        /// app-limited and isolating the loss path. Matches A.2's window.
        const APP_WINDOW: u64 = 200 * MSS;
        /// drop 1 in every `LOSS_PERIOD` packets -> 4% loss, above `LOSS_THRESH`
        /// (2%), spread evenly so each round trip carries loss over its full
        /// sequence range.
        const LOSS_PERIOD: u64 = 25;

        // bottleneck serialization time for one MSS-sized packet
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        // Drive the production default configuration.
        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
            lost: bool,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;

        // Phase 2 begins once PROBE_UP is reached: from then the app is limited
        // to APP_WINDOW and packets are dropped at the LOSS_PERIOD rate.
        let mut app_limited_phase = false;
        let mut reached_probe_up = false;
        // Captured on the loss-driven PROBE_UP -> PROBE_DOWN edge:
        // (inflight_longterm before/after the deciding loss, whether the deciding
        // sample was app-limited, full_bw_now at the edge).
        let mut go_down: Option<(u64, u64, bool, bool)> = None;

        for _ in 0..1_000_000 {
            let cwnd = bbr.window();
            let window_cap = if app_limited_phase {
                APP_WINDOW.min(cwnd)
            } else {
                cwnd
            };
            let can_send = inflight + MSS <= window_cap;
            let next_ack = flight.front().map(|p| p.ack_ns);

            // Send whenever the window allows and a paced send is due no later
            // than the next ack; otherwise process an ack. In the app-limited
            // phase the small window is the binding limit, not cwnd.
            let do_send = can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                now_ns = now_ns.max(next_send_ns);
                let send_ns = now_ns;
                // enqueue at the FIFO bottleneck, served at BW
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let ack_ns = finish + RET_NS;
                // Only drop packets once app-limited (phase 2); phase 1 is loss
                // free so the flow reaches PROBE_UP exactly as in A.5.
                let lost = app_limited_phase && pn % LOSS_PERIOD == LOSS_PERIOD - 1;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                    lost,
                });

                if app_limited_phase {
                    // Emulate MarkConnectionAppLimited so the next packet is stamped
                    // app-limited at send time. Same shape as A.2.
                    bbr.delivery.mark_app_limited(bbr.bbr.inflight);
                }

                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.ack_ns);
                inflight -= MSS;
                if p.lost {
                    // Capture the loss-driven PROBE_UP -> PROBE_DOWN edge. The
                    // transition happens inside on_loss (via
                    // handle_inflight_too_high), never on an ack, so any Up->Down
                    // move seen here is attributable to this loss.
                    let before_ilt = bbr.inflight_longterm;
                    let was_up = bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Up);
                    let lost = bbr.sent[&p.pn].packet;
                    bbr.lose(MSS as u16, p.pn, at(now_ns));
                    if was_up && bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Down) {
                        let app_lim = lost.is_app_limited;
                        go_down =
                            Some((before_ilt, bbr.inflight_longterm, app_lim, bbr.full_bw_now));
                        break;
                    }
                } else {
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                    bbr.end_acks(at(now_ns), inflight, app_limited_phase);

                    // Flip to the application-limited, lossy phase the moment
                    // PROBE_BW is entered, so that by the time the cycle reaches
                    // PROBE_UP the pipe has already drained to APP_WINDOW and
                    // every in-flight sample is app-limited (the plateau path
                    // cannot fire on stale non-app-limited samples).
                    if !app_limited_phase && matches!(bbr.state, BbrState::ProbeBw(_)) {
                        app_limited_phase = true;
                    }
                    if bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Up) {
                        reached_probe_up = true;
                    }
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        // Landed on the loss-driven PROBE_UP -> PROBE_DOWN edge.
        assert!(reached_probe_up, "BBR never reached the PROBE_UP phase");
        let (before_ilt, after_ilt, app_lim, full_bw_now) =
            go_down.expect("BBR never left PROBE_UP on loss");

        // The deciding loss sample was application-limited.
        assert!(
            app_lim,
            "deciding loss sample should be application-limited"
        );
        // Loss, not the plateau path, drove the exit: check_full_bw_reached bails
        // on app-limited samples, so full_bw_now (BBRIsTimeToGoDown's plateau
        // signal) never got set.
        assert!(
            !full_bw_now,
            "expected loss-driven exit, but the plateau signal full_bw_now was set"
        );
        // Updated appropriately for an app-limited sample: handle_inflight_too_high
        // skips the reduction (the !is_app_limited guard), so inflight_longterm is
        // left unchanged across the transition rather than lowered toward
        // max(tx_in_flight, target_inflight * BETA). A non-app-limited loss would
        // instead set it here.
        assert_eq!(
            before_ilt, after_ilt,
            "inflight_longterm should be unchanged on an app-limited loss exit"
        );
    }

    /// Startup leaves on high loss when one recovery episode spans the whole loss round. The ACK
    /// that ends the round acknowledges the first packet sent after the round's first loss,
    /// which also ends that recovery, so the exit must judge the round by the recovery it spent.
    #[test]
    fn startup_exits_on_loss_round_one_recovery_spans() {
        const MSS: u16 = 1200;
        let mut bbr = Driver::new(Arc::new(Config::default()), MSS);
        let base = Instant::now();
        let at = |ms: u64| base.saturating_add(Duration::from_millis(ms));
        let mut inflight = 0;
        let send = |bbr: &mut Driver, ms: u64, pn: u64, inflight: &mut u64| {
            bbr.send(at(ms), MSS, pn);
            *inflight += u64::from(MSS);
            // An application-limited sender, so only loss can end Startup
            let held = bbr.bbr.inflight;
            bbr.delivery.mark_app_limited(held);
        };

        // An application-limited warmup, a round each 10ms
        for round in 0..3u64 {
            let ms = round * 10;
            for pn in round * 10..round * 10 + 10 {
                send(&mut bbr, ms, pn, &mut inflight);
            }
            for pn in round * 10..round * 10 + 10 {
                bbr.ack(at(ms + 10), at(ms), MSS.into(), pn);
                inflight -= u64::from(MSS);
            }
            bbr.end_acks(at(ms + 10), inflight, true);
        }
        assert_eq!(bbr.state, BbrState::Startup);

        // The flight that overflows the path, sent before any loss
        for pn in 100..140 {
            send(&mut bbr, 30, pn, &mut inflight);
        }
        for pn in 100..102 {
            bbr.ack(at(40), at(30), MSS.into(), pn);
            inflight -= u64::from(MSS);
        }
        bbr.end_acks(at(40), inflight, true);

        // Every loss is of that flight, so one recovery episode covers them all
        let lose = |bbr: &mut Driver, ms: u64, pns: &[u64], inflight: &mut u64| {
            for &pn in pns {
                bbr.lose(MSS, pn, at(ms));
                *inflight -= u64::from(MSS);
            }
        };
        lose(&mut bbr, 50, &[102, 104, 106], &mut inflight);
        assert!(bbr.in_recovery);
        send(&mut bbr, 55, 200, &mut inflight);
        lose(&mut bbr, 60, &[108, 110, 112, 114], &mut inflight);
        assert_eq!(bbr.state, BbrState::Startup);

        // The first packet sent since the loss round began ends both it and the recovery
        bbr.ack(at(70), at(55), MSS.into(), 200);
        inflight -= u64::from(MSS);
        bbr.end_acks(at(70), inflight, true);
        assert!(!bbr.in_recovery);
        assert!(bbr.full_bw_reached, "Startup ignored a round of high loss");
        assert_eq!(bbr.state, BbrState::Drain);
    }

    /// A.7: Never exiting STARTUP when application-limited with no loss.
    ///
    /// The negative counterpart to A.1 (plateau exit) and A.2 (loss exit): with
    /// neither signal present, STARTUP must persist. STARTUP leaves for DRAIN only
    /// via `check_startup_done`, which requires `full_bw_reached`
    /// (`self.state == Startup && self.full_bw_reached` -> `enter_drain`), plus the
    /// high-loss escape in `check_startup_high_loss`. When every round is
    /// app-limited, `check_full_bw_reached` bails on the `is_app_limited` guard, so
    /// `full_bw_now`/`full_bw_reached` are never set; with zero loss the high-loss
    /// escape never fires either. Both STARTUP -> DRAIN triggers are closed.
    ///
    /// The scheduled min-RTT refresh does not interrupt it either: the transport
    /// reports the flow application-limited and its constant RTT sits at
    /// BBR.min_rtt, so every due ProbeRTT is skipped (see `update_min_rtt`).
    ///
    /// Same infinite-buffer simulator as A.1/A.2, but the app is limited to a
    /// small fixed window (`APP_WINDOW`, well below cwnd) from the first packet so
    /// every sample is app-limited, and no packet is ever dropped.
    ///
    /// Runs long enough (`ROUNDS_TO_OBSERVE`, past `BBR.MinRTTFilterLen`) to
    /// cover a due ProbeRTT, and asserts that: the flow only ever occupies
    /// STARTUP, every observed sample was application-limited,
    /// `full_bw_reached`/`full_bw_now` were never set, and `full_bw_count` never
    /// reached `MAX_FULL_BW_COUNT`.
    #[test]
    fn startup_never_exits_when_app_limited_without_loss() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated bottleneck bandwidth: 100 Mbit/s in bytes/sec
        const BW: f64 = 12_500_000.0;
        /// simulated propagation round-trip time (100ms), matching A.1/A.2
        const RTT_NS: u64 = 100_000_000;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;
        /// bytes the app keeps outstanding, from the first packet on. Well below
        /// cwnd (initial cwnd ~109*MSS, and the app-limited delivery rate keeps
        /// cwnd = cwnd_gain*bdp ~= 2.77*APP_WINDOW thereafter) so the sender is
        /// app-limited, never cwnd-limited. Comfortably above `min_pipe_cwnd`
        /// (4*MSS).
        const APP_WINDOW: u64 = 20 * MSS;
        /// rounds to observe before declaring "indefinitely". Each round is ~1 RTT
        /// (100ms), so this spans ~16s, past the 10s `BBR.MinRTTFilterLen`.
        const ROUNDS_TO_OBSERVE: u64 = 160;

        // bottleneck serialization time for one MSS-sized packet
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        // Drive the production default configuration.
        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        // From 1: `C.app_limited` uses 0 to mean "not app-limited", so packet number 0 could
        // never be stamped app-limited and would break the premise below.
        let mut pn: u64 = 1;

        // Signals gathered over the run; every assertion is checked after the loop.
        // Set the moment any state other than STARTUP is entered.
        let mut advanced_past_startup: Option<BbrState> = None;
        // Whether every ack we processed carried an application-limited sample.
        let mut all_samples_app_limited = true;
        let mut samples_seen: u64 = 0;
        // Highest full_bw_count / whether full_bw_now/full_bw_reached ever set.
        let mut max_full_bw_count: u64 = 0;
        let mut full_bw_now_ever = false;
        let mut full_bw_reached_ever = false;

        for _ in 0..1_000_000 {
            let cwnd = bbr.window();
            // The app never wants more than APP_WINDOW outstanding.
            let window_cap = APP_WINDOW.min(cwnd);
            let can_send = inflight + MSS <= window_cap;
            let next_ack = flight.front().map(|p| p.ack_ns);

            // Send whenever the small app window allows and a paced send is due no
            // later than the next ack; otherwise process an ack. The app window is
            // always the binding limit, not cwnd.
            let do_send = can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                now_ns = now_ns.max(next_send_ns);
                let send_ns = now_ns;
                // enqueue at the FIFO bottleneck, served at BW (infinite buffer, no
                // loss)
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let ack_ns = finish + RET_NS;

                // Emulate MarkConnectionAppLimited before the send, so this packet is
                // stamped app-limited at send time: the app is limited from the very
                // first packet on. Same shape as A.2/A.6.
                bbr.delivery.mark_app_limited(bbr.bbr.inflight);

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });

                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.ack_ns);
                inflight -= MSS;
                bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                bbr.end_acks(at(now_ns), inflight, true);

                if let Some(rs) = bbr.rs {
                    samples_seen += 1;
                    all_samples_app_limited &= rs.is_app_limited;
                }
                max_full_bw_count = max_full_bw_count.max(bbr.full_bw_count);
                full_bw_now_ever |= bbr.full_bw_now;
                full_bw_reached_ever |= bbr.full_bw_reached;

                if bbr.state != BbrState::Startup {
                    advanced_past_startup.get_or_insert(bbr.state);
                }

                if advanced_past_startup.is_some() || bbr.round_count >= ROUNDS_TO_OBSERVE {
                    break;
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        assert!(
            advanced_past_startup.is_none(),
            "BBR left STARTUP for {:?} while application-limited with no loss",
            advanced_past_startup,
        );
        // The run was long enough to actually exercise the oscillation.
        assert!(
            bbr.round_count >= ROUNDS_TO_OBSERVE,
            "simulation ended early ({} rounds) before observing enough rounds",
            bbr.round_count,
        );
        // The premise held: every sample really was application-limited.
        assert!(samples_seen > 0, "no samples were observed");
        assert!(
            all_samples_app_limited,
            "every sample should be application-limited"
        );
        // The plateau path never armed: check_full_bw_reached short-circuits on
        // app-limited samples, so full_bw_reached/full_bw_now stayed false and
        // full_bw_count never reached MAX_FULL_BW_COUNT.
        assert!(
            !full_bw_reached_ever,
            "full_bw_reached must never be set on application-limited samples"
        );
        assert!(
            !full_bw_now_ever,
            "full_bw_now must never be set on application-limited samples"
        );
        assert!(
            max_full_bw_count < MAX_FULL_BW_COUNT,
            "full_bw_count must never reach MAX_FULL_BW_COUNT on application-limited samples (was {max_full_bw_count})"
        );
    }

    /// A.9: Exiting PROBE_DOWN after max time, direct to PROBE_REFILL, bypassing
    /// PROBE_CRUISE.
    /// equivalent to BBRIsTimeToProbeBW:
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.8.3>
    ///
    /// Drives the same single-bottleneck simulator as A.8 through
    /// STARTUP -> DRAIN -> PROBE_BW and on into the PROBE_DOWN that PROBE_UP cycles
    /// back into (carrying the standing queue PROBE_UP built), breaking on that
    /// PROBE_UP -> PROBE_DOWN edge while `C.inflight` is still well above the cruise
    /// threshold `BBRInflight(1.0)` (~BDP). That standing queue is exactly the state
    /// A.9 constructs by "decreasing available bandwidth 10% on entering PROBE_DOWN so
    /// C.inflight never drops below the cruise threshold". (In this loss-free single
    /// flow `inflight_longterm` stays at its `u64::MAX` init, so
    /// `BBRInflightWithHeadroom()` is unbounded and `BBRInflight(1.0)` is the only
    /// binding cruise threshold.)
    ///
    /// From that state it isolates the elapsed-time exit: it refreshes
    /// `min_rtt_stamp` so the periodic min-RTT re-probe (PROBE_RTT, cf. A.10)
    /// cannot preempt, advances `now` just past `cycle_stamp + bw_probe_wait`, and
    /// drives `update_probe_bw_cycle_phase`. Because that function checks
    /// `BBRIsTimeToProbeBW` (the timer) *before* `BBRIsTimeToCruise`, and `C.inflight`
    /// is above the cruise threshold, the flow moves in a single cycle step DIRECTLY
    /// from PROBE_DOWN to PROBE_REFILL, bypassing PROBE_CRUISE. The Reno-coexistence
    /// disjunct is not the trigger: `rounds_since_bw_probe` was reset at down entry and
    /// stays below the `min(target_inflight() / SMSS, reno_rounds_bound)` threshold.
    ///
    /// Asserts that: the flow entered PROBE_DOWN via PROBE_UP with
    /// `pacing_gain == ProbeDownPacingGain` (0.90); at the exit `C.inflight` was above
    /// `BBRInflight(1.0)` so cruise was not an available exit; the single cycle step
    /// took PROBE_DOWN straight to PROBE_REFILL (no intervening PROBE_CRUISE); and
    /// PROBE_REFILL reset `pacing_gain` to `DefaultPacingGain`.
    #[test]
    fn probe_bw_exits_probe_down_to_probe_refill_on_max_time() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated bottleneck bandwidth: 100 Mbit/s in bytes/sec
        const BW: f64 = 12_500_000.0;
        /// simulated propagation round-trip time (100ms), matching A.1/A.3/A.5/A.8
        const RTT_NS: u64 = 100_000_000;

        let mut sim = Sim::new(Config::default(), MSS, BW, RTT_NS);
        assert_eq!(sim.bbr.state, BbrState::Startup);

        sim.run_to(BbrState::ProbeBw(ProbeBwSubstate::Up));
        sim.run_to(BbrState::ProbeBw(ProbeBwSubstate::Down));

        let fire_at = sim.at(sim.now_ns + sim.bbr.bw_probe_wait.as_nanos() as u64 + 1);
        let bbr = &mut sim.bbr;
        assert_eq!(bbr.pacing_gain, bbr.probe_bw_down_pacing_gain);
        assert_eq!(bbr.pacing_gain, PROBE_BW_DOWN_PACING_GAIN);

        // The standing PROBE_UP queue keeps C.inflight above the cruise threshold
        // BBRInflight(1.0), so BBRIsTimeToCruise is false and PROBE_CRUISE is not an
        // available exit: the state A.9 sets up by decreasing bandwidth 10% on
        // PROBE_DOWN entry so inflight never drops below the threshold.
        let cruise_threshold = bbr.bbr.get_inflight(bbr.bbr.max_bw, 1.0);
        assert!(
            bbr.inflight > cruise_threshold,
            "C.inflight ({}) should be above the cruise threshold BBRInflight(1.0) ({cruise_threshold})",
            bbr.inflight
        );
        assert_eq!(bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));

        // The Reno-coexistence disjunct is not the trigger either: this link's TargetInflight()
        // is ~1000 packets, so the round bound is T_reno_bound and rounds_since_bw_probe, reset
        // at PROBE_DOWN entry, is far below it. The elapsed-time exit is left as the only one.
        assert!(
            !bbr.is_reno_coexistence_probe_time(),
            "rounds_since_bw_probe ({}) should be below the Reno-coexistence bound ({})",
            bbr.rounds_since_bw_probe,
            bbr.reno_rounds_bound
        );

        // Isolate the elapsed-time exit. Refresh min_rtt_stamp so the periodic
        // min-RTT re-probe (PROBE_RTT, cf. A.10) cannot preempt, then advance now just
        // past cycle_stamp + bw_probe_wait (has_elapsed_in_phase is a strict `>`) and
        // drive one cycle-phase step.
        bbr.min_rtt_stamp = Some(fire_at);
        bbr.update_probe_bw_cycle_phase(0, fire_at);

        // A single cycle step took PROBE_DOWN straight to PROBE_REFILL, bypassing
        // PROBE_CRUISE, because update_probe_bw_cycle_phase checks BBRIsTimeToProbeBW
        // (the timer) before BBRIsTimeToCruise. Refill resets pacing_gain to
        // DefaultPacingGain.
        assert_eq!(
            bbr.state,
            BbrState::ProbeBw(ProbeBwSubstate::Refill),
            "PROBE_DOWN should transition directly to PROBE_REFILL"
        );
        assert_eq!(
            bbr.pacing_gain, bbr.default_pacing_gain,
            "PROBE_REFILL pacing_gain should be DefaultPacingGain"
        );
    }

    /// A.10: Entering and exiting PROBE_RTT.
    /// equivalent to BBRCheckProbeRTT / BBRHandleProbeRTT / BBRExitProbeRTT:
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.4.3>
    ///
    /// Same infinite-buffer FIFO simulator as A.1/A.8 (constant link rate,
    /// constant propagation delay), driven STARTUP -> DRAIN -> PROBE_BW and then
    /// left to run for more than `BBR.MinRTTFilterLen` (10 s). This is the
    /// periodic min-RTT re-probe: once `BBR.min_rtt` has not been lowered for a
    /// full MinRTTFilterLen, `update_min_rtt` flips `BBR.min_rtt_expired` true and
    /// `check_probe_rtt` enters PROBE_RTT.
    ///
    /// Why `min_rtt` stays put for the whole 10 s: with a constant link
    /// rate and propagation delay, the smallest achievable RTT is the fixed floor
    /// `FWD + service + RET`, hit whenever the bottleneck queue is empty (every
    /// PROBE_DOWN drains to it). `update_min_rtt` only refreshes
    /// `min_rtt_stamp` on a *strictly* lower sample (`rtt < min_rtt`),
    /// so repeated floor-equal samples never move the stamp. The first ack stamps the
    /// floor (~t=100 ms); nothing beats it afterward, so the stamp is frozen and
    /// expiry fires ~10 s later, comfortably after STARTUP/DRAIN have handed off to
    /// PROBE_BW with `full_bw_reached` true.
    ///
    /// On entry `check_probe_rtt` saves the cwnd, then calls `enter_probe_rtt`
    /// (state -> ProbeRtt, `cwnd_gain` -> `ProbeRTTCwndGain` = 0.5), clears
    /// `probe_rtt_done_stamp`, and starts a round. `bound_cwnd_for_probe_rtt` then
    /// caps `C.cwnd` at `BBRProbeRTTCwnd` (~0.5·BDP), so the sender stalls until
    /// `C.inflight` drains below that cap. When it does, `handle_probe_rtt` stamps
    /// `probe_rtt_done_stamp = now + ProbeRTTDuration` (200 ms) and starts a fresh
    /// round; PROBE_RTT then holds until *both* one packet-timed round has elapsed
    /// (`probe_rtt_round_done`) *and* `now > probe_rtt_done_stamp`. `check_probe_rtt_done`
    /// then restores the cwnd and calls `exit_probe_rtt`, which (because
    /// `full_bw_reached` is true) runs `start_probe_bw_down` then
    /// `start_probe_bw_cruise`, landing back in PROBE_BW (Cruise) and lifting the
    /// cwnd cap so the sender resumes.
    ///
    /// Asserts that: the flow reached PROBE_BW with `full_bw_reached` true before any
    /// PROBE_RTT entry; PROBE_RTT was entered only after MinRTTFilterLen (10 s) had
    /// elapsed, with `cwnd_gain == ProbeRTTCwndGain` (0.5); the exit came at least
    /// ProbeRTTDuration (200 ms) *and* one round after `probe_rtt_done_stamp` was
    /// armed; and the flow transitioned back to PROBE_BW (Cruise) with
    /// `full_bw_reached` still true and resumed sending.
    #[test]
    fn probe_bw_enters_and_exits_probe_rtt() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated bottleneck bandwidth: 100 Mbit/s in bytes/sec
        const BW: f64 = 12_500_000.0;
        /// simulated propagation round-trip time (100ms), matching A.1/A.8
        const RTT_NS: u64 = 100_000_000;

        // Held constant (no queue-shaping hacks) so the min RTT floor is deterministic.
        let mut sim = Sim::new(Config::default(), MSS, BW, RTT_NS);
        assert_eq!(sim.bbr.state, BbrState::Startup);

        // Whether the flow reached PROBE_BW with full_bw_reached before PROBE_RTT.
        let mut reached_probe_bw = false;
        // Captured on the first transition into PROBE_RTT: (now_ns, cwnd_gain, round).
        let mut probe_rtt_entry: Option<(u64, f64, u64)> = None;
        // Captured when probe_rtt_done_stamp is first armed inside PROBE_RTT (i.e.
        // once C.inflight has drained below the ProbeRTT cwnd cap): (now_ns, round).
        let mut done_armed: Option<(u64, u64)> = None;
        // Captured on the PROBE_RTT -> PROBE_BW exit edge:
        // (now_ns, state, round, full_bw_reached).
        let mut probe_rtt_exit: Option<(u64, BbrState, u64, bool)> = None;
        // Whether the exit has happened (shared with the send hook via a Cell so
        // both closures can read it without aliasing probe_rtt_exit).
        let exited = Cell::new(false);
        // Sends observed after the exit, proving the flow resumed transmitting.
        let mut sends_after_exit: u64 = 0;

        sim.run(
            2_000_000,
            |_bbr| {
                if exited.get() {
                    sends_after_exit += 1;
                }
                // Stop a few sends after the exit, enough to prove sending resumed.
                if sends_after_exit >= 3 {
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            },
            |bbr, now_ns, _inflight, _pn| {
                // Note the first time PROBE_BW is reached with the bandwidth model
                // considered full: the precondition for PROBE_RTT's full_bw exit.
                if !reached_probe_bw
                    && bbr.full_bw_reached
                    && matches!(bbr.state, BbrState::ProbeBw(_))
                {
                    reached_probe_bw = true;
                }

                // Entry edge into PROBE_RTT: the periodic min-RTT re-probe after
                // PROBE_BW.
                if reached_probe_bw && probe_rtt_entry.is_none() && bbr.state == BbrState::ProbeRtt
                {
                    probe_rtt_entry = Some((now_ns, bbr.cwnd_gain, bbr.round_count));
                }

                // The moment probe_rtt_done_stamp is armed: C.inflight has drained
                // below the ProbeRTT cwnd cap and the ProbeRTTDuration clock starts.
                if probe_rtt_entry.is_some()
                    && done_armed.is_none()
                    && bbr.state == BbrState::ProbeRtt
                    && bbr.probe_rtt_done_stamp.is_some()
                {
                    done_armed = Some((now_ns, bbr.round_count));
                }

                // Exit edge: PROBE_RTT -> PROBE_BW.
                if probe_rtt_entry.is_some()
                    && probe_rtt_exit.is_none()
                    && matches!(bbr.state, BbrState::ProbeBw(_))
                {
                    probe_rtt_exit =
                        Some((now_ns, bbr.state, bbr.round_count, bbr.full_bw_reached));
                    exited.set(true);
                }
                ControlFlow::Continue(())
            },
        );
        let bbr = &sim.bbr;

        // Reached PROBE_BW with a full bandwidth model before probing RTT.
        assert!(
            reached_probe_bw,
            "BBR never reached PROBE_BW with full_bw_reached before PROBE_RTT"
        );

        // Entered PROBE_RTT, and only after MinRTTFilterLen (10 s) elapsed with
        // min_rtt never lowered.
        let (entry_ns, entry_cwnd_gain, entry_round) =
            probe_rtt_entry.expect("BBR never entered PROBE_RTT");
        assert!(
            entry_ns >= MIN_RTT_FILTER_LEN.as_nanos() as u64,
            "PROBE_RTT entered before MinRTTFilterLen elapsed \
             (entry {entry_ns} ns vs {MIN_RTT_FILTER_LEN:?})"
        );
        // cwnd_gain was set to ProbeRTTCwndGain (0.5) on entry.
        assert_eq!(
            entry_cwnd_gain, bbr.probe_rtt_cwnd_gain,
            "PROBE_RTT cwnd_gain should be ProbeRTTCwndGain"
        );
        assert_eq!(
            entry_cwnd_gain, PROBE_RTT_CWND_GAIN,
            "ProbeRTTCwndGain should be 0.5"
        );

        // The ProbeRTTDuration clock was armed once inflight drained below the cap.
        let (done_ns, done_round) = done_armed.expect("PROBE_RTT never armed probe_rtt_done_stamp");

        // Exited PROBE_RTT back to PROBE_BW (Cruise), full_bw_reached still true.
        let (exit_ns, exit_state, exit_round, exit_full_bw) =
            probe_rtt_exit.expect("BBR never exited PROBE_RTT");
        assert_eq!(
            exit_state,
            BbrState::ProbeBw(ProbeBwSubstate::Cruise),
            "PROBE_RTT should exit to PROBE_BW (Cruise) when full_bw_reached"
        );
        assert!(
            exit_full_bw,
            "full_bw_reached should remain true across the PROBE_RTT exit"
        );

        // Held for at least ProbeRTTDuration (200 ms) after the clock was armed
        // (check_probe_rtt_done uses a strict `now > probe_rtt_done_stamp`).
        assert!(
            exit_ns - done_ns >= PROBE_RTT_DURATION_MS * 1_000_000,
            "PROBE_RTT exited before ProbeRTTDuration elapsed \
             (held {} ns vs duration {} ms)",
            exit_ns - done_ns,
            PROBE_RTT_DURATION_MS
        );
        // ...and for at least one packet-timed round after arming.
        assert!(
            exit_round > done_round,
            "PROBE_RTT should hold at least one round after arming \
             (arm round {done_round} vs exit round {exit_round})"
        );
        // Sanity: entry preceded the exit.
        assert!(exit_round >= entry_round && exit_ns > entry_ns);

        // The flow resumed sending after exiting PROBE_RTT (cwnd cap lifted).
        assert!(
            sends_after_exit > 0,
            "flow did not resume sending after exiting PROBE_RTT"
        );
    }

    /// A.11: Skipping PROBE_RTT due to application-limited (restart-from-idle) sending.
    /// equivalent to BBRHandleRestartFromIdle / BBRCheckProbeRTT:
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.4.1>
    ///
    /// Same infinite-buffer FIFO simulator as A.10 (constant link rate, constant
    /// propagation delay), driven STARTUP -> DRAIN -> PROBE_BW. Then the
    /// application stops offering data: every in-flight packet is acked with no new
    /// sends, so `C.inflight` drains to 0 and the connection goes idle. Virtual time is
    /// then advanced past `BBR.MinRTTFilterLen` (10 s) with nothing in flight, long
    /// enough that the periodic min-RTT re-probe is due (`min_rtt_expired` becomes
    /// true on the next `update_min_rtt`), exactly the condition that drove the PROBE_RTT
    /// entry in A.10.
    ///
    /// The difference here is the idle gap. When the application resumes and sends the
    /// first packet, `on_sent` calls `handle_restart_from_idle`: because
    /// `C.inflight` was 0 and the connection is application-limited (`C.app_limited != 0`),
    /// it sets `BBR.idle_restart = true`. On the resulting ack, `check_probe_rtt` sees
    /// `min_rtt_expired` true but refuses to `enter_probe_rtt` because of the
    /// `!idle_restart` guard: an idle period is itself deemed a sufficient drain of the
    /// bottleneck queue, so a formal PROBE_RTT is unnecessary. `idle_restart` is then
    /// cleared once a delivering ack arrives, and the refreshed `min_rtt_stamp`
    /// keeps expiry from re-firing on the following acks.
    ///
    /// Asserts that: the flow reached PROBE_BW with `full_bw_reached` and then drained to
    /// idle (`C.inflight == 0`) while still in PROBE_BW; more than MinRTTFilterLen (10 s)
    /// elapsed during the idle gap; the first send after idle set `BBR.idle_restart`; and
    /// although the min-RTT re-probe was due at that point (`min_rtt_expired` true), the
    /// connection never entered PROBE_RTT over the subsequent rounds.
    #[test]
    fn probe_bw_skips_probe_rtt_on_restart_from_idle() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated bottleneck bandwidth: 100 Mbit/s in bytes/sec
        const BW: f64 = 12_500_000.0;
        /// simulated propagation round-trip time (100ms), matching A.10
        const RTT_NS: u64 = 100_000_000;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;

        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;

        // Phase 1: drive STARTUP -> DRAIN -> PROBE_BW, stopping as soon as the flow is in
        // PROBE_BW with the bandwidth model considered full. The application then stops.
        let mut reached_probe_bw = false;
        for _ in 0..2_000_000 {
            let cwnd = bbr.window();
            let can_send = inflight + MSS <= cwnd;
            let next_ack = flight.front().map(|p| p.ack_ns);
            let do_send = can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                now_ns = now_ns.max(next_send_ns);
                let send_ns = now_ns;
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let ack_ns = finish + RET_NS;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });

                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.ack_ns);
                inflight -= MSS;
                bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                bbr.end_acks(at(now_ns), inflight, false);

                if bbr.full_bw_reached && matches!(bbr.state, BbrState::ProbeBw(_)) {
                    reached_probe_bw = true;
                    break;
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }
        assert!(
            reached_probe_bw,
            "BBR never reached PROBE_BW with full_bw_reached"
        );

        // Phase 2: the application pauses. Ack every remaining in-flight packet without
        // sending anything new, so the connection goes fully idle (C.inflight == 0).
        while let Some(p) = flight.pop_front() {
            now_ns = now_ns.max(p.ack_ns);
            inflight -= MSS;
            bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
            bbr.end_acks(at(now_ns), inflight, false);
        }
        assert_eq!(
            inflight, 0,
            "harness should have drained all in-flight data"
        );
        assert_eq!(
            bbr.inflight, 0,
            "C.inflight should be 0 once the app goes idle"
        );
        assert!(
            matches!(bbr.state, BbrState::ProbeBw(_)),
            "flow should still be in PROBE_BW when it goes idle, got {:?}",
            bbr.state
        );
        let idle_start_ns = now_ns;

        // Phase 3: stay idle past BBR.MinRTTFilterLen (10 s), so the periodic min-RTT
        // re-probe becomes due. Nothing is in flight, so no BBR callbacks fire; time just
        // advances. With no data to send during the gap, the connection is app-limited.
        now_ns = idle_start_ns + MIN_RTT_FILTER_LEN.as_nanos() as u64 + 2 * RTT_NS;
        bbr.delivery.mark_app_limited(bbr.bbr.inflight);
        assert!(
            now_ns - idle_start_ns >= MIN_RTT_FILTER_LEN.as_nanos() as u64,
            "idle gap must exceed MinRTTFilterLen (10 s)"
        );

        // Phase 4: the application resumes and sends one packet. handle_restart_from_idle
        // runs on this transmit and must set BBR.idle_restart because C.inflight was 0 and
        // the connection is app-limited.
        let resume_pn = pn;
        {
            let send_ns = now_ns;
            let arrival = send_ns + FWD_NS;
            let service_start = arrival.max(btl_free_ns);
            let finish = service_start + btl_service_ns;
            btl_free_ns = finish;
            let ack_ns = finish + RET_NS;

            bbr.send(at(send_ns), MSS as u16, pn);
            inflight += MSS;
            flight.push_back(InFlight {
                pn,
                send_ns,
                ack_ns,
            });
            next_send_ns = now_ns;
            pn += 1;
        }
        assert!(
            bbr.idle_restart,
            "handle_restart_from_idle should set BBR.idle_restart on the first send \
             after an idle, app-limited period"
        );

        // Phase 5: keep sending/acking. On the resume packet's ack the min-RTT re-probe is
        // due (min_rtt_expired true), yet PROBE_RTT must be skipped because idle_restart
        // is set. Run enough rounds to prove it stays skipped.
        let mut min_rtt_expired_at_resume: Option<bool> = None;
        let mut entered_probe_rtt = false;
        let mut acks_after_resume: u64 = 0;
        for _ in 0..2_000_000 {
            let cwnd = bbr.window();
            let can_send = inflight + MSS <= cwnd;
            let next_ack = flight.front().map(|p| p.ack_ns);
            let do_send = can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                now_ns = now_ns.max(next_send_ns);
                let send_ns = now_ns;
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let ack_ns = finish + RET_NS;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });

                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.ack_ns);
                inflight -= MSS;
                bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                bbr.end_acks(at(now_ns), inflight, false);

                if p.pn == resume_pn {
                    // Snapshot right after the restarting packet's ack: the re-probe was
                    // due (min_rtt_expired) so only idle_restart could suppress entry.
                    min_rtt_expired_at_resume = Some(bbr.min_rtt_expired);
                }
                acks_after_resume += 1;

                if bbr.state == BbrState::ProbeRtt {
                    entered_probe_rtt = true;
                    break;
                }
                if acks_after_resume >= 40 {
                    break;
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        // The min-RTT re-probe was due at resume (the same trigger that entered
        // PROBE_RTT in A.10), so idle_restart is the only thing that could suppress entry.
        assert_eq!(
            min_rtt_expired_at_resume,
            Some(true),
            "min_rtt_expired should be true at resume (10 s elapsed), making the \
             PROBE_RTT skip attributable to idle_restart"
        );
        // The connection skipped PROBE_RTT: idleness was a sufficient queue drain.
        assert!(
            !entered_probe_rtt,
            "connection must skip PROBE_RTT after restarting from idle (idle_restart set)"
        );
    }

    /// A.12: Achieving expected STARTUP bandwidth on a link with ACK aggregation.
    /// equivalent to BBRUpdateACKAggregation / BBRUpdateMaxInflight:
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.9>
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.2>
    ///
    /// Same constant-rate FIFO simulator as A.1, with one change: the path
    /// aggregates ACKs. Instead of each served packet being acked as soon as it clears
    /// the bottleneck (+propagation), completed packets are held and released in bursts on a
    /// fixed `AGG_NS` epoch grid, modelling the L2 batching / radio-DRX behaviour of a
    /// cellular link, where the receiver's ACKs for many packets arrive bunched at one
    /// instant. Every packet whose service finishes inside the same `AGG_NS` window shares a
    /// single delivery instant, so the sender sees one ACK "event" cover many packets. The
    /// bottleneck still drains at exactly `BW`, so the *average* delivery rate is unchanged;
    /// only its arrival timing is bursty.
    ///
    /// Each aggregation burst is fed to BBR exactly as the connection layer would: one `on_ack`
    /// carrying every packet in the burst, stamped with the ack instant `now`.
    ///
    /// This exercises two mechanisms the draft calls for on aggregating paths:
    ///  1. The delivery-rate sampler must not be fooled by the burst. A burst delivers `K*MSS` over
    ///     a near-zero ACK-arrival span, but the underlying packets were *sent* over a much longer
    ///     span; because `RS.interval = max(send_elapsed, ack_elapsed)` uses the (longer) send
    ///     span, the sampled rate is capped at the send rate and `BBR.max_bw` tracks the true
    ///     bottleneck `BW` rather than the instantaneous burst rate. Asserted via `max_bw` staying
    ///     within a few percent of `BW`.
    ///  2. `BBRUpdateACKAggregation` must estimate the excess data delivered by aggregation
    ///     (`BBR.extra_acked`) and `BBRUpdateMaxInflight` must add it to the cwnd budget, so that
    ///     inflight does not throttle throughput on the bursty path. With STARTUP's `cwnd_gain` of
    ///     2, `max_inflight = 2*BDP + extra_acked`, so a positive `extra_acked` drives `C.cwnd`
    ///     above `2 * BDP`. Asserted directly.
    ///
    /// Despite the aggregation, STARTUP must still ramp (pacing_gain 2.773 doubles the send
    /// rate each round) and discover the full bottleneck bandwidth, exiting to DRAIN on the
    /// delivery-rate plateau with `full_bw_reached` and `max_bw` ~= `BW`, exactly as A.1.
    #[test]
    fn startup_reaches_full_bw_with_ack_aggregation() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated bottleneck bandwidth: 100 Mbit/s in bytes/sec
        const BW: f64 = 12_500_000.0;
        /// simulated propagation round-trip time (100ms), matching A.1
        const RTT_NS: u64 = 100_000_000;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;
        /// ACK-aggregation epoch. All packets whose bottleneck service finishes within the
        /// same `AGG_NS` window have their ACKs released together. 1ms is ~10 MSS-times at
        /// BW (bursty, cellular-like) yet well under the 100ms RTT, so bursts stay within a
        /// round trip.
        const AGG_NS: u64 = 1_000_000;

        // bottleneck serialization time for one MSS-sized packet
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        // Drive the production default configuration.
        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;

        // Signals gathered while still in STARTUP; asserted after the loop.
        // Largest ACK burst (packets acked at one instant) actually produced; proves the
        // path aggregated rather than degenerating to one-packet acks.
        let mut max_burst: usize = 0;
        // Highest BBR.extra_acked observed in STARTUP (aggregation estimate).
        let mut max_extra_acked: u64 = 0;
        // A STARTUP burst where extra_acked>0 pushed C.cwnd strictly above 2*BDP.
        let mut cwnd_exceeded_2bdp = false;
        // Peak max_bw seen in STARTUP; must stay ~BW, proving the burst didn't inflate the
        // delivery-rate estimate above the send rate.
        let mut peak_startup_max_bw: f64 = 0.0;
        let mut last_startup_extra: Option<(u64, u64)> = None;
        // Captured on the STARTUP -> DRAIN edge, as in A.1.
        let mut transition: Option<(bool, f64)> = None;

        for _ in 0..2_000_000 {
            let cwnd = bbr.window();
            let can_send = inflight + MSS <= cwnd;
            let next_ack = flight.front().map(|p| p.ack_ns);
            let do_send = can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                now_ns = now_ns.max(next_send_ns);
                let send_ns = now_ns;
                // enqueue at the FIFO bottleneck, served at BW
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                // ACK aggregation: hold the completed packet until the next AGG_NS epoch
                // boundary at/after `finish`, so packets finishing in the same window are
                // released to the sender together (identical ack_ns == one ACK event).
                let ack_ns = finish.div_ceil(AGG_NS) * AGG_NS + RET_NS;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });

                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(first) = flight.pop_front() {
                // Gather the whole aggregation burst: every in-flight packet sharing this
                // release instant is acknowledged by the same ACK event.
                let burst_ack_ns = first.ack_ns;
                let mut burst = vec![first];
                while flight.front().is_some_and(|p| p.ack_ns == burst_ack_ns) {
                    burst.push(flight.pop_front().unwrap());
                }
                now_ns = now_ns.max(burst_ack_ns);
                max_burst = max_burst.max(burst.len());

                // Feed the burst as the connection layer does: one ACK covering every packet.
                for p in &burst {
                    inflight -= MSS;
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                }
                bbr.end_acks(at(now_ns), inflight, false);

                if bbr.state == BbrState::Startup {
                    max_extra_acked = max_extra_acked.max(bbr.extra_acked);
                    if let Some((round, previous)) = last_startup_extra
                        && bbr.round_count == round
                    {
                        assert!(
                            bbr.extra_acked >= previous,
                            "startup lost its round's ACK aggregation budget"
                        );
                    }
                    last_startup_extra = Some((bbr.round_count, bbr.extra_acked));
                    peak_startup_max_bw = peak_startup_max_bw.max(bbr.max_bw);
                    // bbr.bdp is refreshed to max_bw*min_rtt on every set_cwnd; once the
                    // aggregation estimate is positive it should lift cwnd past 2*BDP.
                    if bbr.extra_acked > 0 && bbr.bdp > 0 && bbr.cwnd > 2 * bbr.bdp {
                        cwnd_exceeded_2bdp = true;
                    }
                }
                if bbr.state == BbrState::Drain {
                    transition = Some((bbr.full_bw_reached, bbr.max_bw));
                    break;
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        // The path genuinely aggregated: at least one ACK event covered many packets.
        assert!(
            max_burst > 1,
            "harness should have produced aggregated ACK bursts, max burst was {max_burst}"
        );
        // BBRUpdateACKAggregation estimated a positive excess from the bursts.
        assert!(
            max_extra_acked > 0,
            "extra_acked should be positive on an aggregating path"
        );
        // The extra_acked budget lifted the cwnd above 2*BDP (BBRUpdateMaxInflight adds
        // extra_acked on top of cwnd_gain*BDP, cwnd_gain being 2 in STARTUP).
        assert!(
            cwnd_exceeded_2bdp,
            "C.cwnd should exceed 2*BDP while extra_acked>0 in STARTUP (max_extra_acked {max_extra_acked})"
        );
        // The delivery-rate sampler was not fooled by the bursts: interval =
        // max(send_elapsed, ack_elapsed) caps the sample at the send rate, so max_bw never
        // ran far above the true bottleneck BW during STARTUP.
        let startup_bw_err = (peak_startup_max_bw - BW).abs() / BW;
        assert!(
            peak_startup_max_bw <= BW * 1.05,
            "max_bw {peak_startup_max_bw} inflated above send rate {BW} by bursts (rel {startup_bw_err})"
        );

        // STARTUP still ramped and discovered the full bottleneck bandwidth: it exited to
        // DRAIN on the plateau with full_bw_reached and max_bw ~= BW, as in A.1.
        let (full_bw_reached, max_bw) = transition.expect("BBR never left STARTUP");
        assert!(
            full_bw_reached,
            "full_bw_reached should be set on the bandwidth plateau"
        );
        let err = (max_bw - BW).abs() / BW;
        assert!(
            err < 0.05,
            "max_bw {max_bw} not within 5% of simulated {BW} (rel err {err})"
        );
    }

    /// Startup finds a capacity that rises tenfold mid-Startup on a path whose receiver releases
    /// ACKs in bursts half an RTT apart on average, as Wi-Fi and cellular links do, and still ends
    /// on the plateau rather than chasing the bursts' noise.
    #[test]
    fn startup_finds_capacity_rise_with_ack_aggregation() {
        const MSS: u64 = 1200;
        const LOW: f64 = 1_250_000.0;
        const HIGH: f64 = 12_500_000.0;
        const RTT_NS: u64 = 40 * MS;

        for seed in 0..4 {
            let mut sim = Sim::new(Config::default(), MSS, LOW, RTT_NS);
            sim.aggregate(RTT_NS / 2, seed);
            sim.run(
                100_000,
                |_| ControlFlow::Continue(()),
                |bbr, _, _, _| match bbr.round_count {
                    3.. => ControlFlow::Break(()),
                    _ => ControlFlow::Continue(()),
                },
            );
            assert!(!sim.bbr.full_bw_reached, "seed {seed} ended Startup early");

            sim.set_bw(HIGH);
            sim.run(
                1_000_000,
                |_| ControlFlow::Continue(()),
                |bbr, _, _, _| match bbr.full_bw_reached {
                    true => ControlFlow::Break(()),
                    false => ControlFlow::Continue(()),
                },
            );
            let err = (sim.bbr.max_bw - HIGH).abs() / HIGH;
            assert!(
                err < 0.05,
                "seed {seed}: max_bw {} not near {HIGH}",
                sim.bbr.max_bw
            );
        }
    }

    /// A.13: Achieving expected cruise bandwidth on a link with ACK aggregation.
    /// equivalent to BBRUpdateACKAggregation / BBRUpdateMaxInflight:
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.9>
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.2>
    ///
    /// The aggregation-in-STARTUP counterpart is A.12; this covers the same excess-data
    /// mechanism in the steady-state PROBE_BW cruise phase, where the aggregation estimate
    /// is drawn from the windowed max filter rather than a single round.
    ///
    /// Two phases over the same constant-rate FIFO simulator as A.1:
    ///  1. Reach steady state with plain (unaggregated) delivery, one ACK per packet, as in
    ///     `backlogged_flow_enters_and_cycles_probe_bw`, driving STARTUP -> DRAIN ->
    ///     PROBE_BW and on into PROBE_CRUISE.
    ///  2. On entering PROBE_CRUISE, switch the path to aggregate ACKs: completed packets are held
    ///     and released in bursts on a fixed `AGG_NS` epoch grid (the L2 batching / radio-DRX
    ///     behaviour A.12 models), so many packets share one delivery instant and the sender sees
    ///     one ACK "event" cover a burst. The bottleneck still drains at exactly `BW`, so only ACK
    ///     arrival *timing* is bursty; the average rate is unchanged.
    ///
    /// Each burst is fed exactly as the connection layer would: one `on_ack` carrying every
    /// packet in the burst, stamped with the ack instant.
    ///
    /// Once `full_bw_reached` (true throughout PROBE_BW), `BBRUpdateACKAggregation` tracks the
    /// per-round excess in a windowed max filter over the last `BBR.ExtraAckedFilterLen`
    /// (`EXTRA_ACKED_FILTER_LEN`, 10) rounds and sets `BBR.extra_acked` to that max, unlike
    /// STARTUP, which just remembers one round (A.12). `BBRUpdateMaxInflight` then adds
    /// `extra_acked` on top of `cwnd_gain*BDP` (cruise `cwnd_gain` is `DefaultCwndGain` = 2),
    /// so `C.cwnd` is lifted above `2*BDP`.
    ///
    /// Asserts that, in PROBE_CRUISE on the aggregating path:
    ///  - the path genuinely aggregated (some ACK event covered many packets);
    ///  - `extra_acked` became positive and equalled `extra_acked_filter.get_max()` on every ack,
    ///    i.e. it is sourced from the windowed max filter, not the instantaneous round;
    ///  - the windowed max held: within `EXTRA_ACKED_FILTER_LEN` rounds of the peak, a lower-excess
    ///    round (an inter-ACK silence) never knocked `extra_acked` below that peak (the filter
    ///    retained it), so the cwnd budget did not collapse between bursts;
    ///  - `C.cwnd` exceeded `2*BDP` while `extra_acked>0` (the augmentation), and actual inflight
    ///    rose above `2*BDP` too: the sender kept the pipe full across the silences rather than
    ///    stalling at the un-augmented budget.
    #[test]
    fn probe_cruise_reaches_full_bw_with_ack_aggregation() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated bottleneck bandwidth: 100 Mbit/s in bytes/sec
        const BW: f64 = 12_500_000.0;
        /// simulated propagation round-trip time (100ms), matching A.1/A.12
        const RTT_NS: u64 = 100_000_000;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;
        /// ACK-aggregation epoch (enabled only once in PROBE_CRUISE). All packets whose
        /// bottleneck service finishes within the same `AGG_NS` window have their ACKs
        /// released together. 1ms is ~10 MSS-times at BW (bursty) yet well under the 100ms
        /// RTT, so bursts stay within a round trip. Matches A.12.
        const AGG_NS: u64 = 1_000_000;

        // bottleneck serialization time for one MSS-sized packet
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        // Drive the production default configuration.
        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;

        // Aggregation is off until the flow reaches PROBE_CRUISE; before that the path acks
        // one packet at a time (distinct ack_ns), exactly like the cruise-reaching harness in
        // backlogged_flow_enters_and_cycles_probe_bw.
        let mut agg_on = false;
        let mut cruise_start_round: Option<u64> = None;

        // Signals gathered while in PROBE_CRUISE; asserted after the loop.
        // Largest ACK burst (packets acked at one instant) actually produced.
        let mut max_burst: usize = 0;
        // Highest BBR.extra_acked observed in cruise, and the round it was first seen.
        let mut max_extra_acked: u64 = 0;
        let mut peak_round: Option<u64> = None;
        // extra_acked must be sourced from the windowed max filter on every cruise ack.
        let mut extra_acked_is_filter_max = true;
        // Largest amount by which C.cwnd sat above the un-augmented cruise budget (2*BDP),
        // i.e. the headroom BBRUpdateMaxInflight added from extra_acked.
        let mut max_cwnd_augmentation: u64 = 0;
        // The sender was never cwnd-blocked in cruise (cwnd stayed strictly above inflight on
        // every ack); a stall would show up as inflight catching the cwnd cap.
        let mut never_cwnd_blocked = true;
        // Peak inflight seen in cruise; should stay near a full BDP (pipe kept full).
        let mut max_inflight: u64 = 0;
        // Peak max_bw in cruise; must stay ~BW, proving the bursts didn't inflate the
        // delivery-rate estimate above the send rate (same sampler guard as A.12).
        let mut peak_cruise_max_bw: f64 = 0.0;
        // (round_count, extra_acked) at every cruise ack, for the windowed-retention check.
        let mut cruise_samples: Vec<(u64, u64)> = Vec::new();

        for _ in 0..3_000_000 {
            let cwnd = bbr.window();
            let can_send = inflight + MSS <= cwnd;
            let next_ack = flight.front().map(|p| p.ack_ns);
            let do_send = can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                now_ns = now_ns.max(next_send_ns);
                let send_ns = now_ns;
                // enqueue at the FIFO bottleneck, served at BW
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                // Once aggregating, hold the completed packet until the next AGG_NS epoch
                // boundary at/after `finish` so packets finishing in the same window release
                // together (identical ack_ns == one ACK event); otherwise ack as soon as it
                // clears the bottleneck (+propagation), one ack per packet.
                let ack_ns = if agg_on {
                    finish.div_ceil(AGG_NS) * AGG_NS + RET_NS
                } else {
                    finish + RET_NS
                };

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });

                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(first) = flight.pop_front() {
                // Gather the whole aggregation burst: every in-flight packet sharing this
                // release instant is acknowledged by the same ACK event. Off the aggregating
                // path each ack_ns is unique, so bursts degenerate to a single packet.
                let burst_ack_ns = first.ack_ns;
                let mut burst = vec![first];
                while flight.front().is_some_and(|p| p.ack_ns == burst_ack_ns) {
                    burst.push(flight.pop_front().unwrap());
                }
                now_ns = now_ns.max(burst_ack_ns);

                // Feed the burst as the connection layer does: one ACK covering every packet.
                for p in &burst {
                    inflight -= MSS;
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                }
                bbr.end_acks(at(now_ns), inflight, false);

                let in_cruise = bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Cruise);

                // On the first cruise ack, turn the path aggregating for all subsequent sends.
                if in_cruise && cruise_start_round.is_none() {
                    agg_on = true;
                    cruise_start_round = Some(bbr.round_count);
                }

                if in_cruise && agg_on {
                    max_burst = max_burst.max(burst.len());

                    let ea = bbr.extra_acked;
                    // extra_acked is fed from the windowed max filter (full_bw_reached arm of
                    // BBRUpdateACKAggregation), not the raw per-round excess.
                    if ea != bbr.extra_acked_filter.get_max() {
                        extra_acked_is_filter_max = false;
                    }
                    if ea > max_extra_acked {
                        max_extra_acked = ea;
                        peak_round = Some(bbr.round_count);
                    }
                    cruise_samples.push((bbr.round_count, ea));

                    peak_cruise_max_bw = peak_cruise_max_bw.max(bbr.max_bw);
                    max_inflight = max_inflight.max(inflight);
                    if bbr.cwnd <= inflight {
                        never_cwnd_blocked = false;
                    }
                    // bbr.bdp is refreshed to max_bw*min_rtt inside update_max_inflight on
                    // every set_cwnd; 2*bdp is the un-augmented cruise budget (cwnd_gain 2), so
                    // any excess of cwnd over 2*bdp is exactly the extra_acked headroom
                    // BBRUpdateMaxInflight added.
                    if bbr.bdp > 0 {
                        max_cwnd_augmentation =
                            max_cwnd_augmentation.max(bbr.cwnd.saturating_sub(2 * bbr.bdp));
                    }

                    // Gathered a couple of filter windows' worth of cruise rounds.
                    if bbr.round_count - cruise_start_round.unwrap()
                        >= 2 * EXTRA_ACKED_FILTER_LEN as u64
                    {
                        break;
                    }
                } else if cruise_start_round.is_some() && !in_cruise {
                    // Left PROBE_CRUISE (on to PROBE_REFILL/UP); stop gathering.
                    break;
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        // The flow reached PROBE_CRUISE and we gathered acks there.
        let cruise_start_round = cruise_start_round.expect("flow never reached PROBE_CRUISE");
        assert!(
            !cruise_samples.is_empty(),
            "no acks gathered in PROBE_CRUISE"
        );
        // The cruise sojourn spanned at least one full filter window, so the windowed-max
        // behaviour was actually exercised.
        let last_round = cruise_samples.last().unwrap().0;
        assert!(
            last_round - cruise_start_round >= EXTRA_ACKED_FILTER_LEN as u64,
            "cruise spanned only {} rounds, need >= {EXTRA_ACKED_FILTER_LEN} to exercise the filter",
            last_round - cruise_start_round
        );

        // The path genuinely aggregated: at least one ACK event covered many packets.
        assert!(
            max_burst > 1,
            "harness should have produced aggregated ACK bursts, max burst was {max_burst}"
        );
        // BBRUpdateACKAggregation estimated a positive excess from the bursts.
        assert!(
            max_extra_acked > 0,
            "extra_acked should be positive on an aggregating path in cruise"
        );
        // extra_acked was sourced from the windowed max filter on every cruise ack.
        assert!(
            extra_acked_is_filter_max,
            "extra_acked should equal extra_acked_filter.get_max() throughout cruise"
        );

        // Windowed max held: within EXTRA_ACKED_FILTER_LEN rounds of the peak, no lower-excess
        // round (inter-ACK silence) drove extra_acked below the peak: the max filter retained
        // it over its window, keeping the cwnd budget from collapsing between bursts.
        let peak_round = peak_round.expect("no positive extra_acked observed in cruise");
        for &(round, ea) in &cruise_samples {
            if round > peak_round && round <= peak_round + EXTRA_ACKED_FILTER_LEN as u64 {
                assert!(
                    ea >= max_extra_acked,
                    "extra_acked {ea} at round {round} fell below the peak {max_extra_acked} \
                     (peak round {peak_round}) still inside the {EXTRA_ACKED_FILTER_LEN}-round filter window"
                );
            }
        }

        // C.cwnd carried the extra_acked headroom: BBRUpdateMaxInflight adds extra_acked on top
        // of cwnd_gain*BDP (=2*BDP in cruise). Both sides are peak maxima reduced independently
        // over the sojourn (not necessarily the same round), so this asserts peak augmentation
        // >= peak extra_acked, enough to catch dropping the `+ extra_acked` term.
        assert!(
            max_cwnd_augmentation >= max_extra_acked,
            "C.cwnd should sit >= max_extra_acked ({max_extra_acked}) above 2*BDP in cruise, \
             observed augmentation {max_cwnd_augmentation}"
        );
        // That augmentation is what prevents an inter-ACK stall: cwnd stayed strictly above
        // inflight on every cruise ack, so the sender was never cwnd-blocked despite the bursty,
        // silence-punctuated acks; without the extra_acked headroom a burst could push inflight
        // into the cwnd cap and stall the flow.
        assert!(
            never_cwnd_blocked,
            "cwnd should stay above inflight throughout cruise (no cwnd-induced stall)"
        );
        // Full utilization was maintained: inflight stayed near a full BDP (the pipe never
        // drained empty between bursts).
        assert!(
            max_inflight * 10 >= bbr.bdp * 9,
            "inflight ({max_inflight}) should stay near a full BDP ({}) in cruise",
            bbr.bdp
        );
        // The delivery-rate sampler was not fooled by the bursts: max_bw tracked the true
        // bottleneck BW rather than the instantaneous burst rate (interval =
        // max(send_elapsed, ack_elapsed) caps the sample at the send rate).
        let cruise_bw_err = (peak_cruise_max_bw - BW).abs() / BW;
        assert!(
            cruise_bw_err < 0.05,
            "max_bw {peak_cruise_max_bw} not within 5% of simulated {BW} (rel err {cruise_bw_err})"
        );
    }

    /// A.14: Correctly managing sub-packet BDPs.
    /// equivalent to BBRInflight / BBRQuantizationBudget (the BBR.MinPipeCwnd floor):
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.6.4.2>
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.8>
    ///
    /// On a very slow bottleneck the model-derived congestion window collapses below the
    /// pipelining minimum. `BBR.MinPipeCwnd` (4 * SMSS) is the floor that keeps enough packets
    /// outstanding to tolerate an "ACK every other packet" delayed-ACK receiver without
    /// stalling. This test drives that regime and asserts the floor governs `C.cwnd` while the
    /// pacing rate still tracks the low link bandwidth.
    ///
    /// A single-bottleneck FIFO link at `BW` = 1 MB/s with a small propagation delay. Because
    /// the bottleneck serialization of one MSS (`MSS/BW` = 1.2ms) dominates the measured
    /// min-RTT, the model's BDP estimate (`bw*min_rtt`) sits near a single packet (the
    /// propagation BDP `bw*prop` is well under one packet). Either way the cruise inflight
    /// budget `cwnd_gain*BDP` (cwnd_gain = DefaultCwndGain = 2) falls below `MinPipeCwnd`
    /// (4 packets), so `MinPipeCwnd` is the binding floor on `C.cwnd`.
    ///
    /// Two phases over one bespoke loop (the shared `Sim` acks one packet per ack; this needs a
    /// delayed-ACK receiver, so it drives the send/ack path directly like A.12/A.13):
    ///  1. Reach steady-state PROBE_BW/PROBE_CRUISE with a plain receiver (one ACK per packet),
    ///     driving STARTUP -> DRAIN -> PROBE_BW -> PROBE_CRUISE. Capture BDP, `C.cwnd`, the pacing
    ///     rate and `MinPipeCwnd` at cruise entry.
    ///  2. Switch to an "ACK every other packet" receiver: completed packets are released in pairs
    ///     (the second packet's arrival triggers one ACK covering both), the delayed-ACK policy
    ///     `MinPipeCwnd` exists to serve. Because the 4-packet floor keeps ~4 packets outstanding,
    ///     a pair is always forming, so the bottleneck never idles waiting on a held ACK, so the
    ///     pipeline does not stall and throughput stays at `BW`. With only the sub-packet model
    ///     budget (~1 packet) the receiver would hold its lone packet's ACK forever and the flow
    ///     would deadlock; the floor is what prevents that. The measurement runs across whole
    ///     PROBE_BW cycles rather than one cruise sojourn: `TargetInflight()` is a single packet
    ///     here, so the Reno-coexistence time scale makes every round a probe round. `MinPipeCwnd`
    ///     is a lower bound on `C.cwnd` in every state, so this does not weaken the check.
    ///
    /// Asserts:
    ///  - at cruise entry the model budget was genuinely sub-floor (`cwnd_gain*BDP < MinPipeCwnd`,
    ///    BDP no more than ~2 packets) and `MinPipeCwnd == 4*MSS`;
    ///  - `C.cwnd` sat exactly at `MinPipeCwnd` (the floor, not the tiny model budget, governs);
    ///  - the pacing rate matched the low link bandwidth (within 5% of `BW`);
    ///  - under the delayed-ACK receiver the pipeline never stalled: pairs genuinely formed,
    ///    `C.cwnd` never fell below the 4-packet floor, and achieved throughput stayed at `BW`
    ///    (within 10%).
    #[test]
    fn probe_bw_floors_sub_packet_bdp_at_min_pipe_cwnd() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// bottleneck bandwidth: 8 Mbit/s (1 MB/s) in bytes/sec. Two constraints pin this:
        ///  - cruise pacing (~0.99*BW) times 1ms (~990 B) must stay under the `SMSS`
        ///    `set_send_quantum` floor, so `send_quantum` sits at that floor and `offload_budget`
        ///    (send_quantum + delayed-ACK term) stays below `MinPipeCwnd` (4*SMSS); otherwise the
        ///    floor can't bind.
        ///  - it must still be fast enough to reach PROBE_CRUISE well within the 10s min-RTT filter
        ///    window, so the clean (drained) min-RTT sample from DRAIN survives to cruise rather
        ///    than aging out and re-latching to a queued value.
        const BW: f64 = 1_000_000.0;
        /// small propagation round-trip time (0.4ms): the propagation BDP `bw*prop` = 400 bytes is
        /// under one packet ("sub-packet BDP"). The measured clean min-RTT is `prop + MSS/BW`
        /// (one packet serializes through the bottleneck), so the model BDP lands near a single
        /// packet and the cruise budget `2*BDP` stays below the 4-packet `MinPipeCwnd`.
        const PROP_NS: u64 = 400_000;
        const FWD_NS: u64 = PROP_NS / 2;
        const RET_NS: u64 = PROP_NS / 2;

        // bottleneck serialization time for one MSS-sized packet
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;

        // Delayed-ACK receiver is off until PROBE_CRUISE; before that one ACK per packet, as in
        // backlogged_flow_enters_and_cycles_probe_bw.
        let mut delayed_on = false;
        // Packet number of the first packet of a pair still waiting for its partner (the
        // "every other packet" hold). When the partner is sent, both are stamped with the
        // partner's (later) arrival so they share one ACK instant.
        let mut pending_first: Option<u64> = None;

        // Captured at the first PROBE_CRUISE ack (plain receiver).
        let mut cruise_capture: Option<(u64, u64, u64, f64, f64)> = None;

        // Delayed-phase signals, asserted after the loop.
        // Largest ACK event size (packets acked at one instant) on the delayed path.
        let mut max_burst: usize = 0;
        // Number of ACK events that covered exactly a pair (the every-other-packet policy).
        let mut pair_events: usize = 0;
        // C.cwnd never dropped below the 4-packet floor on any delayed ack.
        let mut cwnd_floor_held = true;
        // Bytes delivered, and the first/last delivery instant, while in the delayed phase, for
        // the achieved-throughput (no-stall) check.
        let mut delayed_delivered: u64 = 0;
        let mut delayed_first_ns: Option<u64> = None;
        let mut delayed_last_ns: u64 = 0;

        for _ in 0..3_000_000 {
            let cwnd = bbr.window();
            let can_send = inflight + MSS <= cwnd;
            let next_ack = flight.front().map(|p| p.ack_ns);
            let do_send = can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                now_ns = now_ns.max(next_send_ns);
                let send_ns = now_ns;
                // enqueue at the FIFO bottleneck, served at BW
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let arrival_ns = finish + RET_NS;

                // Delayed-ACK ("every other packet") pairing, assigned at send time so a pair
                // shares one ACK instant without stalling paced sends in between: the first of a
                // pair is provisionally stamped with its own arrival, then lifted to the second's
                // (later) arrival when the partner is sent; both then release together. Off the
                // delayed path each packet acks on its own arrival.
                let ack_ns = if delayed_on {
                    if let Some(first_pn) = pending_first.take() {
                        // second of the pair: lift the held first to this (later) arrival
                        for p in flight.iter_mut() {
                            if p.pn == first_pn {
                                p.ack_ns = arrival_ns;
                            }
                        }
                        arrival_ns
                    } else {
                        pending_first = Some(pn);
                        arrival_ns
                    }
                } else {
                    arrival_ns
                };

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });

                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(first) = flight.pop_front() {
                // Gather every packet sharing this release instant: a delayed-ACK pair carries
                // one ACK instant (equal ack_ns), so both release together; off the delayed path
                // each ack_ns is unique and the burst degenerates to a single packet.
                let burst_ack_ns = first.ack_ns;
                let mut burst = vec![first];
                while flight.front().is_some_and(|p| p.ack_ns == burst_ack_ns) {
                    burst.push(flight.pop_front().unwrap());
                }
                now_ns = now_ns.max(burst_ack_ns);

                for p in &burst {
                    inflight -= MSS;
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                }
                bbr.end_acks(at(now_ns), inflight, false);

                let in_cruise = bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Cruise);

                // First cruise ack (plain receiver): capture the model state, then turn the
                // receiver delayed for the rest of the run.
                if in_cruise && cruise_capture.is_none() {
                    cruise_capture = Some((
                        bbr.bdp,
                        bbr.cwnd,
                        bbr.min_pipe_cwnd,
                        bbr.pacing_rate,
                        bbr.default_cwnd_gain,
                    ));
                    delayed_on = true;
                    continue;
                }

                if delayed_on {
                    // The measured window spans whole PROBE_BW cycles rather than one cruise
                    // sojourn: `target_inflight` here is a single packet, so the Reno-coexistence
                    // timer makes every round a probe round and cruise never lasts. The floor is a
                    // lower bound on `C.cwnd` in every state, so the checks below still hold.
                    max_burst = max_burst.max(burst.len());
                    if burst.len() == 2 {
                        pair_events += 1;
                    }
                    // The floor is a lower bound; delayed (paired) ACKs read as ACK aggregation,
                    // so extra_acked may lift cwnd above it (as in A.13), but never below.
                    if bbr.cwnd < bbr.min_pipe_cwnd {
                        cwnd_floor_held = false;
                    }
                    delayed_delivered += burst.len() as u64 * MSS;
                    delayed_first_ns.get_or_insert(now_ns);
                    delayed_last_ns = now_ns;

                    // Cap well above one cruise sojourn; in practice the loop exits earlier when
                    // the flow leaves PROBE_CRUISE (the `!in_cruise` break above).
                    if pair_events >= 40 {
                        break;
                    }
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        let (bdp, cwnd, min_pipe_cwnd, pacing_rate, cwnd_gain) =
            cruise_capture.expect("flow never reached PROBE_CRUISE");

        // The model budget was genuinely sub-floor: a very low, near-single-packet BDP whose
        // cruise inflight target (cwnd_gain*BDP) sits below the 4-packet MinPipeCwnd.
        assert!(bdp > 0, "BDP should be defined once min-RTT is known");
        assert!(
            bdp <= 2 * MSS,
            "expected a sub-two-packet BDP on this slow link, got {bdp} ({} packets)",
            bdp as f64 / MSS as f64
        );
        assert!(
            (cwnd_gain * bdp as f64) < min_pipe_cwnd as f64,
            "model cruise budget cwnd_gain*BDP ({}) should be below MinPipeCwnd ({min_pipe_cwnd}) \
             for the floor to bind",
            cwnd_gain * bdp as f64
        );
        // MinPipeCwnd is 4 * SMSS.
        assert_eq!(min_pipe_cwnd, 4 * MSS, "MinPipeCwnd should be 4 packets");
        // The floor, not the tiny model budget, governs C.cwnd.
        assert_eq!(
            cwnd, min_pipe_cwnd,
            "C.cwnd should sit at the MinPipeCwnd floor on a sub-packet BDP"
        );
        // Pacing still tracks the low link bandwidth (cruise pacing_gain = 1, 1% margin).
        let pacing_err = (pacing_rate - BW).abs() / BW;
        assert!(
            pacing_err < 0.05,
            "pacing_rate {pacing_rate} should match low link BW {BW} (rel err {pacing_err})"
        );

        // The delayed-ACK receiver was genuinely exercised: ACK events covered pairs.
        assert!(
            max_burst == 2 && pair_events >= 10,
            "expected the every-other-packet receiver to produce ACK pairs \
             (max_burst {max_burst}, pair_events {pair_events})"
        );
        // C.cwnd never dropped below the 4-packet floor throughout the delayed phase.
        assert!(
            cwnd_floor_held,
            "C.cwnd should never drop below the MinPipeCwnd floor during the delayed-ACK phase"
        );
        // No stall: with 4 packets outstanding a pair is always forming, so the bottleneck never
        // idled waiting on a held ACK: achieved throughput stayed at the link rate. A stall
        // (as a sub-floor cwnd would cause) would collapse this far below BW.
        let first_ns = delayed_first_ns.expect("no delayed-phase acks gathered");
        let elapsed_s = (delayed_last_ns - first_ns) as f64 / 1e9;
        assert!(elapsed_s > 0.0, "delayed phase had no elapsed time");
        let throughput = delayed_delivered as f64 / elapsed_s;
        let throughput_err = (throughput - BW).abs() / BW;
        assert!(
            throughput_err < 0.10,
            "delayed-ACK throughput {throughput} should hold at link BW {BW} \
             (rel err {throughput_err}); a stalled pipeline would fall well below"
        );
    }

    /// A.15: Increasing bandwidth 10x and ensuring full bandwidth is reached.
    /// equivalent to BBRRaiseInflightLongtermSlope / BBRProbeInflightLongtermUpward:
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.3.9-9>
    ///
    /// After PROBE_BW is reached at a low link rate, the bottleneck bandwidth jumps 10x. In
    /// PROBE_UP BBR grows `inflight_longterm` with an exponentially increasing per-round step so
    /// it rediscovers a much larger BDP in O(log(BDP)) round trips rather than linearly.
    ///
    /// The step doubling comes from `raise_inflight_long_term_slope`, called once per round-start
    /// while probing up: `growth_this_round = 1 << bw_probe_up_rounds` packets and
    /// `bw_probe_up_rounds` increments each round, so the unit of growth doubles every round.
    /// `probe_up_acked_per_inc` (bytes to ack per SMSS of `inflight_longterm`) is set to
    /// `max(cwnd / growth_this_round, SMSS)`, so over one round (~cwnd bytes acked)
    /// `inflight_longterm` climbs by ~`growth_this_round` packets, a per-round increment that
    /// doubles each round.
    ///
    /// The growth path only engages when the flow is genuinely cwnd-limited. That signal is
    /// spec-defined as connection-provided (`C.is_cwnd_limited`), so the harness reports it exactly
    /// as the connection layer does: calling `on_cwnd_limited` whenever a send is blocked by the
    /// window rather than by pacing.
    ///
    /// A bespoke single-bottleneck FIFO loop (bandwidth changes mid-flight, which the shared `Sim`
    /// can't express; cf. A.12/A.13/A.14, which also drive the path directly) with an always-
    /// backlogged, paced sender. In PROBE_UP the pacing gain (1.25) drives sends above the delivery
    /// rate, so the flow rides at cwnd (cwnd-limited) and the 25% surplus probes for more
    /// bandwidth.
    ///  1. `BW_LO` = 10 Mbit/s. Ramp cleanly to `BW_LO` in PROBE_BW, then a brief
    ///     1-in-`LOSS_PERIOD` loss seeds a finite `inflight_longterm` (a PROBE_UP loss runs
    ///     `handle_inflight_too_high`); the loss is switched off the instant it fires. Only a
    ///     finite `inflight_longterm` gives the exponential slope a base to grow from.
    ///  2. Jump the bottleneck rate 10x (`BW_HI` = 100 Mbit/s). PROBE_BW cycles into PROBE_UP,
    ///     where `inflight_longterm` is grown back up. Record it at each PROBE_UP round-start; run
    ///     until `max_bw` reaches `BW_HI`.
    ///
    /// Asserts:
    ///  - at the bump the flow was in the low-rate regime (`max_bw` well below `BW_HI`);
    ///  - the additive step added to `inflight_longterm` doubles each round trip:
    ///    `bw_probe_up_rounds` (the `SMSS << bw_probe_up_rounds` slope) advances once per
    ///    cwnd-limited round, and the per-round `inflight_longterm` increment grows geometrically
    ///    (a sustained ~2x run);
    ///  - the full 100 Mbit/s is rediscovered (`max_bw` >= 97% of `BW_HI`) within a small,
    ///    O(log(BDP)) number of PROBE_UP round trips.
    #[test]
    fn probe_up_rediscovers_full_bw_after_10x_increase() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated propagation round-trip time (100ms), matching A.1
        const RTT_NS: u64 = 100_000_000;
        /// low link rate before the jump: 10 Mbit/s in bytes/sec
        const BW_LO: f64 = 1_250_000.0;
        /// high link rate after the jump: 100 Mbit/s in bytes/sec (10x)
        const BW_HI: f64 = 12_500_000.0;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;
        /// drop 1 in every `LOSS_PERIOD` packets during the low-rate PROBE_BW phase, until the
        /// first loss taken in PROBE_UP drives `handle_inflight_too_high`. That is what pulls
        /// `inflight_longterm` down from its `u64::MAX` init to a finite value; only once it is
        /// finite does the exponential-slope machinery (`raise_inflight_long_term_slope`) have a
        /// base to grow. The loss is switched off the instant it fires (see `loss_active`), so the
        /// post-jump probing sees a clean, loss-free 100 Mbit/s link.
        const LOSS_PERIOD: u64 = 25;

        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            // time this packet resolves: its ACK arrival, or (for a seeded drop) the instant its
            // loss is detected.
            event_ns: u64,
            lost: bool,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;

        // bottleneck serialization time for one MSS-sized packet; lowered 10x at the bump.
        let mut btl_service_ns: u64 = (MSS as f64 / BW_LO * 1e9).round() as u64;
        // The 10x jump fires once PROBE_BW has been reached AND inflight_longterm is finite (the
        // seeding loss has set it). Only then does the exponential-slope machinery have a base.
        let mut bumped = false;
        // Low-rate seeding loss: off until the flow has ramped cleanly to BW_LO in PROBE_BW, then
        // on until inflight_longterm is first set finite (so it is seeded from a healthy operating
        // point ~BDP_LO rather than a loss-depressed one).
        let mut loss_active = false;
        // max_bw captured at the bump (the low-rate operating point) and the round it happened.
        let mut bump_max_bw = 0.0f64;
        let mut bump_round: u64 = 0;
        // Round the first post-bump PROBE_UP began, for the O(log) discovery bound.
        let mut first_up_round: Option<u64> = None;
        // (inflight_longterm, bw_probe_up_rounds) at each post-bump PROBE_UP round-start.
        let mut up_rounds: Vec<(u64, u32)> = Vec::new();
        // PROBE_UP rounds from first probe to rediscovering the full BW_HI.
        let mut discover_rounds: Option<u64> = None;

        for _ in 0..5_000_000 {
            let cwnd = bbr.window();
            // Always-backlogged, paced sender: it offers data continuously and is paced at BBR's
            // chosen rate (in PROBE_UP that is 1.25x the delivery rate, the probe that drives the
            // bandwidth search). Whenever the congestion window (not pacing) is what stops the
            // next send, report the cwnd-blocked signal exactly as the connection layer does.
            let can_send = inflight + MSS <= cwnd;
            if !can_send {
                bbr.on_cwnd_limited();
            }
            let next_ack = flight.front().map(|p| p.event_ns);
            let do_send = can_send && next_ack.is_none_or(|ev| next_send_ns <= ev);

            if do_send {
                let send_ns = now_ns.max(next_send_ns);
                now_ns = send_ns;
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let event_ns = finish + RET_NS;

                // Low-rate loss to seed a finite inflight_longterm: drop 1-in-LOSS_PERIOD only
                // while in PROBE_BW and inflight_longterm is still unset. A drop taken in PROBE_UP
                // runs handle_inflight_too_high, which sets inflight_longterm and stops the loss.
                let lost = loss_active
                    && matches!(bbr.state, BbrState::ProbeBw(_))
                    && pn % LOSS_PERIOD == LOSS_PERIOD - 1;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    event_ns,
                    lost,
                });
                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.event_ns);
                inflight -= MSS;
                if p.lost {
                    bbr.lose(MSS as u16, p.pn, at(now_ns));
                } else {
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                    bbr.end_acks(at(now_ns), inflight, false);
                }

                // Turn the seeding loss on once cleanly ramped to BW_LO, off the instant
                // inflight_longterm is set finite.
                if !bumped && matches!(bbr.state, BbrState::ProbeBw(_)) && bbr.max_bw >= 0.9 * BW_LO
                {
                    loss_active = true;
                }
                if bbr.inflight_longterm != u64::MAX {
                    loss_active = false;
                }

                // Phase 1 -> 2: once settled in PROBE_BW at the low rate (max_bw near BW_LO) with a
                // finite inflight_longterm (a low-rate PROBE_UP overshoot has hit the buffer), jump
                // the link 10x. Only a finite inflight_longterm gives the exponential slope a base.
                if !bumped
                    && matches!(bbr.state, BbrState::ProbeBw(_))
                    && bbr.inflight_longterm != u64::MAX
                {
                    bumped = true;
                    bump_max_bw = bbr.max_bw;
                    bump_round = bbr.round_count;
                    up_rounds.push((bbr.inflight_longterm, bbr.bw_probe_up_rounds));
                    btl_service_ns = (MSS as f64 / BW_HI * 1e9).round() as u64;
                }

                // Record (inflight_longterm, bw_probe_up_rounds) once per PROBE_UP round-start
                // after the bump, and the round the first post-bump PROBE_UP began.
                if bumped && bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Up) && bbr.round_start
                {
                    first_up_round.get_or_insert(bbr.round_count);
                    up_rounds.push((bbr.inflight_longterm, bbr.bw_probe_up_rounds));
                }

                // Full BW_HI rediscovered.
                if bumped && bbr.max_bw >= 0.97 * BW_HI {
                    discover_rounds = Some(bbr.round_count - first_up_round.unwrap_or(bump_round));
                    break;
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        // The flow was jumped 10x while genuinely in the low-rate regime (well below BW_HI).
        assert!(
            bumped,
            "flow never reached PROBE_BW with a finite inflight_longterm to bump"
        );
        assert!(
            bump_max_bw > 0.0 && bump_max_bw < 0.3 * BW_HI,
            "at the bump the flow should be in the low-rate regime, got max_bw {bump_max_bw}"
        );

        // The full 100 Mbit/s was discovered, and within a small, O(log(BDP)) number of PROBE_UP
        // round trips (BDP_HI is ~1041 packets, log2 ~= 10; the bound leaves generous headroom for
        // constant factors and the rounds where the paced sender briefly wasn't cwnd-limited).
        let discover_rounds = discover_rounds.expect("BBR never rediscovered the full 100 Mbit/s");
        assert!(
            discover_rounds <= 25,
            "expected O(log(BDP)) PROBE_UP rounds to rediscover BW_HI, took {discover_rounds}"
        );

        // The additive step added to inflight_longterm doubles each round trip: bw_probe_up_rounds
        // is raised once per cwnd-limited round (the `SMSS << bw_probe_up_rounds` slope), and the
        // per-round inflight_longterm increment grows geometrically as a result.
        let max_probe_up_rounds = up_rounds.iter().map(|&(_, r)| r).max().unwrap_or(0);
        assert!(
            max_probe_up_rounds >= 6,
            "the slope should be raised each cwnd-limited round; bw_probe_up_rounds only reached {max_probe_up_rounds}"
        );

        // Per-round inflight_longterm increments (over the rounds where growth actually occurred).
        let steps: Vec<u64> = up_rounds
            .windows(2)
            .map(|w| w[1].0.saturating_sub(w[0].0))
            .filter(|&d| d > 0)
            .collect();
        // Find the longest run of consecutive increments that each at least ~1.6x the previous:
        // the exponential doubling (a linear ramp would hold the step constant, ratio ~1).
        let mut best_run = 1usize;
        let mut run = 1usize;
        for w in steps.windows(2) {
            if w[1] as f64 >= 1.6 * w[0] as f64 {
                run += 1;
                best_run = best_run.max(run);
            } else {
                run = 1;
            }
        }
        assert!(
            best_run >= 4,
            "expected a sustained per-round doubling of the inflight_longterm step, \
             longest ~2x run was {best_run} over steps {steps:?}"
        );
    }

    /// A.16: Decreasing bandwidth 10x and ensuring max bandwidth adapts down.
    /// Exercises the short-term loss response (`loss_lower_bounds`) and the windowed `max_bw`
    /// filter expiry (`advance_max_bw_filter`, `BBR.MaxBwFilterLen`):
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-2.11>
    ///
    /// After PROBE_BW is reached at a high link rate, the bottleneck bandwidth drops 10x. The
    /// flow is still carrying ~BDP of the *old* (high) rate, so once the link slows the standing
    /// queue overflows the bottleneck buffer and packets are lost. Two things must happen:
    ///
    ///  1. The short-term model reacts within the current probe cycle. A loss round runs
    ///     `loss_lower_bounds`, decaying `BBR.bw_shortterm` by `BETA` (0.7) toward the freshly
    ///     measured `bw_latest`. Because `bw = min(max_bw, bw_shortterm)`, this throttles
    ///     pacing/cwnd immediately, long before the long-term `max_bw` moves. (Each PROBE_BW refill
    ///     resets `bw_shortterm` and re-seeds it from the still-stale-high `max_bw`, so per cycle
    ///     it only steps down ~one `BETA`; the full collapse to the new rate is the filter's job,
    ///     below.)
    ///  2. The long-term `max_bw` is a max filter over `RS.delivery_rate` keyed on `cycle_count`
    ///     with a window of `MAX_BW_FILTER_LEN` (2). The stale high sample only expires once
    ///     `cycle_count` has advanced past the window, i.e. after ~2 PROBE_BW cycles
    ///     (`advance_max_bw_filter` ticks once per cycle at `ProbeStopping`). Then `get_max()`
    ///     returns the recent ~low-rate samples and `max_bw` drops to the new 10 Mbit/s limit.
    ///
    /// Same bespoke single-bottleneck FIFO loop as A.15 (bandwidth changes mid-flight, which the
    /// shared `Sim` can't express), inverted: start at 100 Mbit/s, then cut to 10 Mbit/s. A finite
    /// bottleneck buffer (~1 BDP of the high rate) makes the 10x cut produce real tail-drop loss:
    /// the flow runs cleanly at 100 Mbit/s but overflows the moment the link slows.
    ///  1. `BW_HI` = 100 Mbit/s. Ramp cleanly into PROBE_BW with `max_bw` ~= `BW_HI`.
    ///  2. Cut the bottleneck rate 10x (`BW_LO` = 10 Mbit/s). The overflowing queue drives loss;
    ///     track the minimum `bw_shortterm` seen afterwards and the `cycle_count` at which `max_bw`
    ///     first collapses to the new rate.
    ///
    /// Asserts:
    ///  - at the cut the flow was in the high-rate regime (`max_bw` ~= `BW_HI`);
    ///  - `bw_shortterm` adapts down rapidly after the cut: its post-cut minimum falls at least one
    ///    `BETA` step below `BW_HI`, throttling the flow within the cycle;
    ///  - `max_bw` collapses to the new `BW_LO` (within ~15%) once the filter window expires, and
    ///    does so within a small number of PROBE_BW cycles (`MAX_BW_FILTER_LEN` + headroom).
    #[test]
    fn max_bw_adapts_down_after_10x_decrease() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated propagation round-trip time (100ms), matching A.1
        const RTT_NS: u64 = 100_000_000;
        /// high link rate before the cut: 100 Mbit/s in bytes/sec
        const BW_HI: f64 = 12_500_000.0;
        /// low link rate after the cut: 10 Mbit/s in bytes/sec (1/10th)
        const BW_LO: f64 = 1_250_000.0;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;
        /// bottleneck buffer, in bytes. Sized at ~1 BDP of the high rate so the 100 Mbit/s flow
        /// runs loss-free (BBR holds ~1 BDP inflight with only a small standing queue), but the
        /// instant the rate is cut 10x the ~1 BDP still in flight drains at a tenth the rate: the
        /// queue overflows this buffer and packets are tail-dropped. That loss is the signal that
        /// drives `bw_shortterm` down and, once the max-bw filter window expires, `max_bw`.
        const BUFFER_BYTES: f64 = BW_HI * (RTT_NS as f64 / 1e9);

        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            // time this packet resolves: its ACK arrival, or (for a tail drop) the instant its
            // loss is detected.
            event_ns: u64,
            lost: bool,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;

        // bottleneck serialization time for one MSS-sized packet; raised 10x at the cut.
        let mut btl_service_ns: u64 = (MSS as f64 / BW_HI * 1e9).round() as u64;
        // The 10x cut fires once PROBE_BW has been reached at the high rate (max_bw ~= BW_HI).
        let mut cut = false;
        // max_bw / cycle_count captured at the cut (the high-rate operating point).
        let mut cut_max_bw = 0.0f64;
        let mut cut_cycle: u64 = 0;
        // Minimum finite bw_shortterm seen after the cut: the short-term model's rapid descent.
        let mut min_shortterm_after = f64::INFINITY;
        // PROBE_BW cycles (cycle_count advances) elapsed when max_bw first collapses to ~BW_LO.
        let mut adapt_cycles: Option<u64> = None;

        for _ in 0..5_000_000 {
            let cwnd = bbr.window();
            // Always-backlogged, paced sender, as in A.15. Report the cwnd-blocked signal exactly
            // as the connection layer does whenever the window (not pacing) stops the next send.
            let can_send = inflight + MSS <= cwnd;
            if !can_send {
                bbr.on_cwnd_limited();
            }
            let next_ack = flight.front().map(|p| p.event_ns);
            let do_send = can_send && next_ack.is_none_or(|ev| next_send_ns <= ev);

            if do_send {
                let send_ns = now_ns.max(next_send_ns);
                now_ns = send_ns;
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                // Bytes already queued behind the bottleneck when this packet arrives. A tail drop
                // occurs if the standing queue already exceeds the buffer.
                let queue_bytes = service_start.saturating_sub(arrival) as f64
                    / btl_service_ns as f64
                    * MSS as f64;
                let lost = queue_bytes > BUFFER_BYTES;

                let event_ns = if lost {
                    // Dropped: never served, so the bottleneck is not advanced. Its loss is
                    // detected roughly when the packets around it would have
                    // been served/acked.
                    service_start + RET_NS
                } else {
                    let finish = service_start + btl_service_ns;
                    btl_free_ns = finish;
                    finish + RET_NS
                };

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    event_ns,
                    lost,
                });
                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.event_ns);
                inflight -= MSS;
                if p.lost {
                    bbr.lose(MSS as u16, p.pn, at(now_ns));
                } else {
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                    bbr.end_acks(at(now_ns), inflight, false);
                }

                // Phase 1 -> 2: once settled in PROBE_BW at the high rate (max_bw ~= BW_HI), cut
                // the link 10x. The ~1 BDP still in flight now overflows the buffer
                // -> loss.
                if !cut && matches!(bbr.state, BbrState::ProbeBw(_)) && bbr.max_bw >= 0.9 * BW_HI {
                    cut = true;
                    cut_max_bw = bbr.max_bw;
                    cut_cycle = bbr.max_bw_filter.cycle;
                    btl_service_ns = (MSS as f64 / BW_LO * 1e9).round() as u64;
                }

                // After the cut, watch the short-term model descend and the long-term filter
                // expire.
                if cut {
                    if bbr.bw_shortterm.is_finite() {
                        min_shortterm_after = min_shortterm_after.min(bbr.bw_shortterm);
                    }
                    // max_bw collapses to the new rate once the stale high sample ages out of the
                    // MAX_BW_FILTER_LEN-wide window (keyed on cycle_count).
                    if adapt_cycles.is_none() && bbr.max_bw <= 1.15 * BW_LO {
                        adapt_cycles = Some(bbr.max_bw_filter.cycle - cut_cycle);
                        break;
                    }
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        // The link was cut 10x while genuinely in the high-rate regime (max_bw ~= BW_HI).
        assert!(cut, "flow never reached PROBE_BW at the high rate to cut");
        assert!(
            cut_max_bw >= 0.9 * BW_HI,
            "at the cut the flow should be in the high-rate regime, got max_bw {cut_max_bw}"
        );

        // The short-term model reacted to the loss immediately: bw_shortterm was pulled below the
        // high operating point by at least one BETA (0.7) decay of loss_lower_bounds. This is the
        // *rapid* response: `bw = min(max_bw, bw_shortterm)` so this throttles sending within the
        // current cycle, long before max_bw moves. It only steps down ~one BETA per cycle because
        // each PROBE_BW refill resets bw_shortterm to INFINITY and re-seeds it from the (still
        // stale-high) max_bw; the deep collapse all the way to BW_LO is delivered by the max_bw
        // filter expiry below, not by bw_shortterm alone.
        assert!(
            min_shortterm_after <= 0.75 * BW_HI,
            "bw_shortterm should adapt down (>=1 BETA step) after the cut; min seen {min_shortterm_after}"
        );

        // max_bw collapsed to the new 10 Mbit/s limit (matching the path delivery rate) once the
        // filter window expired, and within a small number of PROBE_BW cycles (MAX_BW_FILTER_LEN
        // is 2; the bound leaves headroom for the cycle in which the cut was recorded).
        let adapt_cycles = adapt_cycles.expect("max_bw never collapsed to the new BW_LO");
        assert!(
            adapt_cycles <= (MAX_BW_FILTER_LEN as u64) + 2,
            "expected max_bw to adapt within ~MAX_BW_FILTER_LEN PROBE_BW cycles, took {adapt_cycles}"
        );
        // The break fired on max_bw <= 1.15*BW_LO, so only the lower bound informs here:
        // confirm the estimate collapsed to (not below) the new rate.
        assert!(
            bbr.max_bw >= 0.85 * BW_LO,
            "max_bw should track the new path delivery rate BW_LO, got {}",
            bbr.max_bw
        );
    }

    /// A.17: Handling token bucket policers.
    /// Exercises the short-term loss response (`init_lower_bounds` + `loss_lower_bounds`, driven
    /// from `adapt_lower_bounds_from_congestion`) settling the flow to a token-bucket policer's
    /// token rate: <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.3>
    ///
    /// A token-bucket policer is not a queue. It holds a bucket of `BURST` bytes that refills at
    /// the token rate, admits a packet only if a token is available, and *drops* (never
    /// buffers) any packet that arrives with the bucket empty. This is the classic BBR failure
    /// mode: during the initial burst every packet passes at line rate, so BBR's `max_bw`
    /// filter latches onto a delivery rate well above the token rate; once the burst is spent
    /// the policer starts dropping, and (because the policer adds no delay, so RTT never grows
    /// and there is no queueing signal) only the short-term model's loss response can pull the
    /// flow back down to the token rate.
    ///
    ///  1. The short-term model reacts within the PROBE_BW cruise/down cycle. A loss round there
    ///     runs `init_lower_bounds` (seeding `bw_shortterm`/`inflight_shortterm` finite from the
    ///     current `max_bw`/`cwnd`) then `loss_lower_bounds`, decaying `bw_shortterm` by `BETA`
    ///     toward the measured `bw_latest` and `inflight_shortterm` by `BETA` toward
    ///     `inflight_latest`. Because `bw = min(max_bw, bw_shortterm)` and the window is capped at
    ///     `inflight_shortterm`, this throttles pacing and inflight even though the stale-high
    ///     `max_bw` never moves.
    ///  2. Repeated across cycles the short-term bounds settle the flow so its send rate matches
    ///     the token rate: the bucket stays near empty but drops become rare rather than
    ///     continuous.
    ///
    /// Bespoke single-bottleneck loop in the spirit of A.15/A.16, with the FIFO buffer replaced by
    /// a token bucket (refill at `TOKEN_RATE`, cap `BURST`, no queue). A packet passes iff a
    /// token is available on arrival, otherwise it is dropped with only propagation delay (no
    /// serialization, no queueing), so RTT is constant and loss is the only congestion signal.
    /// Run for a fixed simulated duration; the last `WINDOW_NS` is the stable-point measurement
    /// window.
    ///
    /// Asserts:
    ///  - the flow reaches PROBE_BW (past STARTUP) with a burst-inflated `max_bw` above the token
    ///    rate;
    ///  - once the burst is exhausted and the policer drops, the short-term model engages:
    ///    `bw_shortterm` drops below the stale-high `max_bw` and `inflight_shortterm` becomes
    ///    finite;
    ///  - the flow settles to a stable operating point conforming to the token rate: over the late
    ///    window the delivered goodput tracks `TOKEN_RATE` and the loss rate stays low (no
    ///    excessive continuous loss).
    #[test]
    fn probe_bw_settles_to_token_rate_under_policer() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated propagation round-trip time (100ms), matching A.1
        const RTT_NS: u64 = 100_000_000;
        /// policer token (fill) rate: 10 Mbit/s in bytes/sec
        const TOKEN_RATE: f64 = 1_250_000.0;
        /// initial (and maximum) bucket depth in bytes. ~2 BDP of the token rate: big enough that
        /// STARTUP's ramp passes cleanly (the flow reaches PROBE_BW with a healthy, burst-inflated
        /// bw estimate), small enough that continued over-sending in PROBE_BW spends it and exposes
        /// the policer.
        const BURST: f64 = 2.0 * TOKEN_RATE * (RTT_NS as f64 / 1e9);
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;
        /// total simulated time and the trailing stable-point measurement window.
        const TOTAL_NS: u64 = 20_000_000_000;
        const WINDOW_NS: u64 = 5_000_000_000;

        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            // time this packet resolves: its ACK arrival, or (for a policed drop) the instant its
            // loss is detected.
            event_ns: u64,
            lost: bool,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;

        // Token bucket: starts full, refills at TOKEN_RATE up to BURST, drained MSS per admitted
        // packet. Advanced by packet arrival time (send_ns + FWD_NS), which is monotonic in
        // send_ns.
        let mut tokens: f64 = BURST;
        let mut last_refill_ns: u64 = 0;

        let mut reached_probe_bw = false;
        // max_bw captured when PROBE_BW is first reached (the burst-inflated operating point).
        let mut max_bw_at_probe_bw = 0.0f64;
        // short-term model signals after the burst first drives loss in PROBE_BW.
        let mut min_shortterm_after = f64::INFINITY;
        let mut inflight_shortterm_engaged = false;

        // late-window goodput/loss accounting.
        let mut win_start_ns: Option<u64> = None;
        let mut win_last_ns: u64 = 0;
        let mut win_acked: u64 = 0;
        let mut win_lost: u64 = 0;

        for _ in 0..50_000_000 {
            if now_ns >= TOTAL_NS {
                break;
            }
            let cwnd = bbr.window();
            // Always-backlogged, paced sender, as in A.15/A.16. Report the cwnd-blocked signal
            // exactly as the connection layer does whenever the window (not pacing) stops the send.
            let can_send = inflight + MSS <= cwnd;
            if !can_send {
                bbr.on_cwnd_limited();
            }
            let next_ack = flight.front().map(|p| p.event_ns);
            let do_send = can_send && next_ack.is_none_or(|ev| next_send_ns <= ev);

            if do_send {
                let send_ns = now_ns.max(next_send_ns);
                now_ns = send_ns;
                let arrival = send_ns + FWD_NS;

                // Refill the bucket up to its arrival time, cap at BURST, then admit-or-drop.
                tokens = (tokens + TOKEN_RATE * (arrival - last_refill_ns) as f64 / 1e9).min(BURST);
                last_refill_ns = arrival;
                let lost = tokens < MSS as f64;
                if !lost {
                    tokens -= MSS as f64;
                }
                // Policer adds no queueing/serialization delay: passed packets are acked, dropped
                // packets are detected, purely after propagation.
                let event_ns = arrival + RET_NS;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    event_ns,
                    lost,
                });
                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.event_ns);
                inflight -= MSS;
                if p.lost {
                    bbr.lose(MSS as u16, p.pn, at(now_ns));
                } else {
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                    bbr.end_acks(at(now_ns), inflight, false);
                }

                if !reached_probe_bw && matches!(bbr.state, BbrState::ProbeBw(_)) {
                    reached_probe_bw = true;
                    max_bw_at_probe_bw = bbr.max_bw;
                }
                // After PROBE_BW, watch the short-term model react to the policer's drops.
                if reached_probe_bw {
                    if bbr.bw_shortterm.is_finite() {
                        min_shortterm_after = min_shortterm_after.min(bbr.bw_shortterm);
                    }
                    if bbr.inflight_shortterm != u64::MAX {
                        inflight_shortterm_engaged = true;
                    }
                }

                // Late-window goodput/loss accounting.
                if now_ns >= TOTAL_NS - WINDOW_NS {
                    win_start_ns.get_or_insert(now_ns);
                    win_last_ns = now_ns;
                    if p.lost {
                        win_lost += MSS;
                    } else {
                        win_acked += MSS;
                    }
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        let win_start = win_start_ns.expect("no packets resolved in the measurement window");
        let win_secs = (win_last_ns - win_start) as f64 / 1e9;
        let goodput = win_acked as f64 / win_secs.max(1e-9);
        let loss_rate = win_lost as f64 / (win_acked + win_lost).max(1) as f64;

        // The flow reached PROBE_BW past STARTUP, with a burst-inflated max_bw above the token
        // rate.
        assert!(reached_probe_bw, "flow never reached PROBE_BW");
        assert!(
            max_bw_at_probe_bw > TOKEN_RATE,
            "the burst should inflate max_bw above the token rate on reaching PROBE_BW, got {max_bw_at_probe_bw}"
        );

        // The short-term model engaged on the policer's drops: bw_shortterm fell below the
        // stale-high max_bw (throttling via bw = min(max_bw, bw_shortterm)), and
        // inflight_shortterm went finite (capping the window).
        assert!(
            min_shortterm_after < max_bw_at_probe_bw,
            "bw_shortterm should drop below the stale-high max_bw {max_bw_at_probe_bw}, got {min_shortterm_after}"
        );
        assert!(
            inflight_shortterm_engaged,
            "inflight_shortterm should become finite when the policer drops packets"
        );

        // goodput tracks TOKEN_RATE, loss stays low. The lower bound is load-bearing (BBR
        // keeps the pipe full); the upper bound is the policer's own cap, so it corroborates
        // rather than tests BBR.
        assert!(
            (0.75 * TOKEN_RATE..=1.25 * TOKEN_RATE).contains(&goodput),
            "late-window goodput should track the token rate, got {goodput} ({:.2}x)",
            goodput / TOKEN_RATE
        );
        assert!(
            loss_rate <= 0.10,
            "policer loss should settle to a low rate, got {loss_rate}"
        );
    }

    /// A.18: Handling spurious Fast Recovery (the loss-undo path).
    /// Exercises `save_state_upon_loss` (BBRSaveStateUponLoss) and `on_spurious_loss`
    /// (BBRHandleSpuriousLossDetection):
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.11>
    ///
    /// Packet reordering (later packets delivered while earlier ones sit apparently missing) makes
    /// the transport's loss detector declare a Fast Recovery that never really happened: the "lost"
    /// packets were only reordered, and arrive (or are DSACK'd) shortly after. BBR guards against
    /// this by snapshotting the model when a recovery episode starts (`enter_recovery` ->
    /// `save_state_upon_loss`) and restoring it if the transport later reports the episode
    /// spurious (in QUIC, the original packet's delivery is confirmed by packet number / a
    /// DSACK-equivalent, so the retransmission was spurious). The connection layer signals this
    /// via `Controller::on_spurious_loss`.
    ///
    /// The reordering is introduced while the flow is in PROBE_UP:
    ///  1. Reach PROBE_UP loss-free, so the short-term model is at its reset sentinels
    ///     (`bw_shortterm` = +inf, `inflight_shortterm` = u64::MAX) and `inflight_longterm` is
    ///     still u64::MAX (only a loss makes it finite). Snapshot those.
    ///  2. Declare the oldest still-in-flight packets lost, a reordering picture: later packets are
    ///     being delivered while these earlier ones look missing. Feed them one at a time until the
    ///     accumulated loss trips `is_inflight_too_high` (> `LOSS_THRESH` of tx_in_flight): that
    ///     runs `handle_inflight_too_high`, which clamps `inflight_longterm` to a finite value and
    ///     moves PROBE_UP -> PROBE_DOWN and sets `undo_state` = PROBE_UP. Stop declaring losses the
    ///     instant the state leaves PROBE_UP.
    ///  3. The transport detects the loss was spurious -> `on_spurious_loss`.
    ///
    /// Asserts:
    ///  - `save_state_upon_loss` captured the pre-loss PROBE_UP model into the undo fields:
    ///    `undo_bw_shortterm` = +inf, `undo_inflight_shortterm` = u64::MAX,
    ///    `undo_inflight_longterm` = u64::MAX, and the loss-induced exit set `undo_state` =
    ///    PROBE_UP.
    ///  - the spurious Fast Recovery actually moved the flow off PROBE_UP and clamped
    ///    `inflight_longterm` finite.
    ///  - `on_spurious_loss` restored the saved model:
    ///    `bw_shortterm`/`inflight_shortterm` to `max(current, undo)` (their +inf/u64::MAX
    ///    sentinels) and `inflight_longterm` back to u64::MAX, and restarted the probe through
    ///    PROBE_REFILL.
    ///
    /// Note on the short-term fields: for a spurious episode that exited PROBE_UP they are
    /// necessarily at their sentinels: `adapt_lower_bounds_from_congestion` skips PROBE_UP, so no
    /// loss taken in PROBE_UP moves them. So the meaningful restored quantities here are
    /// `inflight_longterm` and the state; the short-term fields are verified saved and restored
    /// at their reset sentinels.
    #[test]
    fn probe_up_restores_state_on_spurious_loss_detection() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated propagation round-trip time (100ms), matching A.1
        const RTT_NS: u64 = 100_000_000;
        /// bottleneck bandwidth: 10 Mbit/s in bytes/sec. Modest BDP keeps `LOSS_THRESH` (2% of
        /// tx_in_flight) small, so a short reordering burst trips `is_inflight_too_high`.
        const BW: f64 = 1_250_000.0;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;

        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        // Pre-loss PROBE_UP snapshot, taken the first time the flow is in PROBE_UP,
        // before any reordering is introduced.
        let mut pre: Option<UndoSnapshot> = None;
        // Set once the reordering-induced loss has moved the flow off PROBE_UP; carries the
        // undo snapshot + post-loss state/inflight_longterm for the assertions below.
        let mut episode: Option<LossEpisode> = None;

        for _ in 0..5_000_000 {
            if episode.is_some() {
                break;
            }
            let cwnd = bbr.window();
            // Always-backlogged, paced sender (as in A.15/A.16/A.17): report the cwnd-blocked
            // signal exactly as the connection layer does whenever the window (not
            // pacing) stops the send.
            let can_send = inflight + MSS <= cwnd;
            if !can_send {
                bbr.on_cwnd_limited();
            }
            let next_ack = flight.front().map(|p| p.ack_ns);
            // Once in PROBE_UP we stop sending and drain the reordering burst out of the queue, so
            // a send is only due while we have not yet snapshotted PROBE_UP.
            let do_send =
                pre.is_none() && can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                let send_ns = now_ns.max(next_send_ns);
                now_ns = send_ns;
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let ack_ns = finish + RET_NS;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });
                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;

                // First time in PROBE_UP: snapshot the pre-loss model, then stop sending and begin
                // introducing reordering on the packets already in flight.
                if pre.is_none() && bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Up) {
                    pre = Some((
                        bbr.state,
                        bbr.bw_shortterm,
                        bbr.inflight_shortterm,
                        bbr.inflight_longterm,
                    ));
                }
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.ack_ns);
                inflight -= MSS;

                // Before PROBE_UP: normal delivery, ramping the flow up.
                // In PROBE_UP: introduce reordering by declaring the oldest still-in-flight packets
                // lost (later packets are being delivered while these look missing). Keep declaring
                // until the accumulated loss trips is_inflight_too_high and the flow leaves
                // PROBE_UP; these declarations are spurious: the packets were only
                // reordered.
                let reordering =
                    pre.is_some() && bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Up);
                if reordering {
                    bbr.lose(MSS as u16, p.pn, at(now_ns));

                    // The moment handle_inflight_too_high moved us off PROBE_UP, record the
                    // episode: the undo snapshot save_state_upon_loss captured when it began,
                    // plus the post-loss state and inflight_longterm.
                    if bbr.state != BbrState::ProbeBw(ProbeBwSubstate::Up) {
                        episode = Some((
                            (
                                bbr.undo_state,
                                bbr.undo_bw_shortterm,
                                bbr.undo_inflight_shortterm,
                                bbr.undo_inflight_longterm,
                            ),
                            bbr.state,
                            bbr.inflight_longterm,
                        ));
                    }
                } else {
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                    bbr.end_acks(at(now_ns), inflight, false);
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        let (pre_state, pre_bw_st, pre_inflight_st, pre_inflight_lt) =
            pre.expect("flow never reached PROBE_UP");
        let ((undo_state, undo_bw_st, undo_inflight_st, undo_inflight_lt), post_state, post_lt) =
            episode.expect("reordering never triggered a Fast Recovery out of PROBE_UP");

        // The pre-loss PROBE_UP model was at its reset sentinels (loss-free ramp).
        assert_eq!(pre_state, BbrState::ProbeBw(ProbeBwSubstate::Up));
        assert_eq!(
            pre_bw_st,
            f64::INFINITY,
            "bw_shortterm should be at its reset sentinel entering PROBE_UP"
        );
        assert_eq!(
            pre_inflight_st,
            u64::MAX,
            "inflight_shortterm should be at its reset sentinel entering PROBE_UP"
        );
        assert_eq!(
            pre_inflight_lt,
            u64::MAX,
            "inflight_longterm should still be unset (u64::MAX) before any loss"
        );

        // save_state_upon_loss captured the pre-loss PROBE_UP model into the undo fields.
        assert_eq!(
            undo_state,
            Some(BbrState::ProbeBw(ProbeBwSubstate::Up)),
            "handle_inflight_too_high should have saved BBR.undo_state = PROBE_UP"
        );
        assert_eq!(
            undo_bw_st, pre_bw_st,
            "save_state_upon_loss should have saved BBR.bw_shortterm"
        );
        assert_eq!(
            undo_inflight_st, pre_inflight_st,
            "save_state_upon_loss should have saved BBR.inflight_shortterm to undo_inflight_shortterm"
        );
        assert_eq!(
            undo_inflight_lt, pre_inflight_lt,
            "save_state_upon_loss should have saved BBR.inflight_longterm to undo_inflight_longterm"
        );

        // The spurious Fast Recovery actually moved the flow off PROBE_UP (into PROBE_DOWN) and
        // clamped inflight_longterm to a finite value.
        assert_eq!(
            post_state,
            BbrState::ProbeBw(ProbeBwSubstate::Down),
            "the loss should drive PROBE_UP -> PROBE_DOWN via handle_inflight_too_high"
        );
        assert!(
            post_lt < u64::MAX,
            "handle_inflight_too_high should clamp inflight_longterm finite, got u64::MAX"
        );

        // The transport detects the loss was spurious (original packet delivered; the Fast Recovery
        // should never have happened) and reports it.
        bbr.on_spurious_loss();

        // on_spurious_loss restored the saved model and restarted the probe.
        assert_eq!(
            bbr.state,
            BbrState::ProbeBw(ProbeBwSubstate::Refill),
            "on_spurious_loss should restart the probe through PROBE_REFILL"
        );
        assert_eq!(
            bbr.inflight_longterm,
            u64::MAX,
            "inflight_longterm should be restored to max(current, undo) = u64::MAX"
        );
        assert_eq!(
            bbr.bw_shortterm,
            f64::INFINITY,
            "bw_shortterm should be restored to max(current, undo) = +inf"
        );
        assert_eq!(
            bbr.inflight_shortterm,
            u64::MAX,
            "inflight_shortterm should be restored to max(current, undo) = u64::MAX"
        );
    }

    /// A.19: Handling spurious RTO Recovery (the loss-undo path, RTO variant).
    /// Exercises `save_state_upon_loss` (BBRSaveStateUponLoss) and `on_spurious_loss`
    /// (BBRHandleSpuriousLossDetection):
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.11>
    ///
    /// Where A.18 covers a spurious *Fast* Recovery (later packets keep being delivered while a few
    /// earlier ones look missing), this covers a spurious *RTO* Recovery: acknowledgements stop
    /// arriving entirely, the transport's PTO/RTO timer fires, and the whole outstanding tail is
    /// declared lost in one burst. The tail was not really lost: the ACKs (or the packets) were
    /// only delayed by reordering on the path, so once the delayed acknowledgements arrive (in
    /// QUIC the original packet numbers confirm the delivery, a DSACK-equivalent), the episode
    /// is reported spurious and the model must be rolled back.
    ///
    /// Both recovery kinds reach BBR through the same loss path: `on_loss` runs
    /// `process_lost_packet` per timed-out packet, and `enter_recovery` ->
    /// `save_state_upon_loss` on the first. The RTO character here
    /// is the *shape* of the loss: a single tail burst with no interleaved deliveries, i.e. a
    /// timeout, not a SACK-driven Fast Recovery.
    ///
    /// The timeout is introduced while the flow is in PROBE_UP:
    ///  1. Reach PROBE_UP loss-free with a full window outstanding, so the short-term model is at
    ///     its reset sentinels (`bw_shortterm` = +inf, `inflight_shortterm` = u64::MAX) and
    ///     `inflight_longterm` is still u64::MAX (only a loss makes it finite). Snapshot those.
    ///  2. Simulate the RTO: stop delivering ACKs and time out the entire outstanding tail,
    ///     declaring the packets lost oldest-first in one burst. Feed them until the accumulated
    ///     loss trips `is_inflight_too_high` (> `LOSS_THRESH` of tx_in_flight): that runs
    ///     `handle_inflight_too_high`, which clamps `inflight_longterm` to a finite value and moves
    ///     PROBE_UP -> PROBE_DOWN, setting `undo_state` = PROBE_UP. Stop the instant the state
    ///     leaves PROBE_UP.
    ///  3. The delayed acknowledgements arrive; the transport detects the RTO was spurious ->
    ///     `on_spurious_loss`.
    ///
    /// Asserts:
    ///  - `save_state_upon_loss` captured the pre-loss PROBE_UP model into the undo fields:
    ///    `undo_bw_shortterm` = +inf, `undo_inflight_shortterm` = u64::MAX,
    ///    `undo_inflight_longterm` = u64::MAX, and the loss-induced exit set `undo_state` =
    ///    PROBE_UP.
    ///  - the spurious RTO actually moved the flow off PROBE_UP and clamped `inflight_longterm`
    ///    finite.
    ///  - `on_spurious_loss` restored the saved model:
    ///    `bw_shortterm`/`inflight_shortterm` to `max(current, undo)` (their +inf/u64::MAX
    ///    sentinels) and `inflight_longterm` back to u64::MAX, and restarted the probe through
    ///    PROBE_REFILL.
    ///
    /// Note on the short-term fields: as in A.18, for a spurious episode that exited PROBE_UP
    /// they are necessarily at their sentinels (`adapt_lower_bounds_from_congestion` skips
    /// PROBE_UP). So the meaningful restored quantities here are
    /// `inflight_longterm` and the state; the short-term fields are verified saved and restored
    /// at their reset sentinels.
    #[test]
    fn probe_up_restores_state_on_spurious_rto_detection() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated propagation round-trip time (100ms), matching A.1
        const RTT_NS: u64 = 100_000_000;
        /// bottleneck bandwidth: 10 Mbit/s in bytes/sec. Modest BDP keeps `LOSS_THRESH` (2% of
        /// tx_in_flight) small, so a short tail burst trips `is_inflight_too_high`.
        const BW: f64 = 1_250_000.0;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;

        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        // Pre-loss PROBE_UP snapshot, taken the first time the flow is in PROBE_UP,
        // before the RTO is introduced.
        let mut pre: Option<UndoSnapshot> = None;
        // Set once the RTO-induced loss burst has moved the flow off PROBE_UP; carries the
        // undo snapshot + post-loss state/inflight_longterm for the assertions below.
        let mut episode: Option<LossEpisode> = None;

        for _ in 0..5_000_000 {
            if episode.is_some() {
                break;
            }
            let cwnd = bbr.window();
            // Always-backlogged, paced sender (as in A.15/A.16/A.17/A.18): report the cwnd-blocked
            // signal exactly as the connection layer does whenever the window (not pacing) stops
            // the send.
            let can_send = inflight + MSS <= cwnd;
            if !can_send {
                bbr.on_cwnd_limited();
            }
            let next_ack = flight.front().map(|p| p.ack_ns);
            // Once in PROBE_UP we stop sending: the RTO scenario is a *silence*, no more packets go
            // out and no ACKs come back while the outstanding tail times out. A send is only due
            // while we have not yet snapshotted PROBE_UP.
            let do_send =
                pre.is_none() && can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                let send_ns = now_ns.max(next_send_ns);
                now_ns = send_ns;
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let ack_ns = finish + RET_NS;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });
                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;

                // First time in PROBE_UP: snapshot the pre-loss model, then stop sending so a full
                // window is left outstanding for the RTO to time out.
                if pre.is_none() && bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Up) {
                    pre = Some((
                        bbr.state,
                        bbr.bw_shortterm,
                        bbr.inflight_shortterm,
                        bbr.inflight_longterm,
                    ));
                }
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.ack_ns);
                inflight -= MSS;

                // Before PROBE_UP: normal delivery, ramping the flow up.
                // In PROBE_UP: the RTO has fired, no ACKs are arriving, so the whole outstanding
                // tail times out. Declare the packets lost oldest-first, in one
                // burst with no interleaved deliveries (a timeout, not a Fast
                // Recovery). Keep declaring until the accumulated loss trips
                // is_inflight_too_high and the flow leaves PROBE_UP; these declarations are
                // spurious: the tail was only delayed by reordering, not lost.
                let rto_timeout =
                    pre.is_some() && bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Up);
                if rto_timeout {
                    bbr.lose(MSS as u16, p.pn, at(now_ns));

                    // The moment handle_inflight_too_high moved us off PROBE_UP, record the
                    // episode: the undo snapshot save_state_upon_loss captured when it began,
                    // plus the post-loss state and inflight_longterm.
                    if bbr.state != BbrState::ProbeBw(ProbeBwSubstate::Up) {
                        episode = Some((
                            (
                                bbr.undo_state,
                                bbr.undo_bw_shortterm,
                                bbr.undo_inflight_shortterm,
                                bbr.undo_inflight_longterm,
                            ),
                            bbr.state,
                            bbr.inflight_longterm,
                        ));
                    }
                } else {
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                    bbr.end_acks(at(now_ns), inflight, false);
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        let (pre_state, pre_bw_st, pre_inflight_st, pre_inflight_lt) =
            pre.expect("flow never reached PROBE_UP");
        let ((undo_state, undo_bw_st, undo_inflight_st, undo_inflight_lt), post_state, post_lt) =
            episode.expect("RTO tail burst never triggered a recovery out of PROBE_UP");

        // The pre-loss PROBE_UP model was at its reset sentinels (loss-free ramp).
        assert_eq!(pre_state, BbrState::ProbeBw(ProbeBwSubstate::Up));
        assert_eq!(
            pre_bw_st,
            f64::INFINITY,
            "bw_shortterm should be at its reset sentinel entering PROBE_UP"
        );
        assert_eq!(
            pre_inflight_st,
            u64::MAX,
            "inflight_shortterm should be at its reset sentinel entering PROBE_UP"
        );
        assert_eq!(
            pre_inflight_lt,
            u64::MAX,
            "inflight_longterm should still be unset (u64::MAX) before any loss"
        );

        // save_state_upon_loss captured the pre-loss PROBE_UP model into the undo fields.
        assert_eq!(
            undo_state,
            Some(BbrState::ProbeBw(ProbeBwSubstate::Up)),
            "handle_inflight_too_high should have saved BBR.undo_state = PROBE_UP"
        );
        assert_eq!(
            undo_bw_st, pre_bw_st,
            "save_state_upon_loss should have saved BBR.bw_shortterm"
        );
        assert_eq!(
            undo_inflight_st, pre_inflight_st,
            "save_state_upon_loss should have saved BBR.inflight_shortterm to undo_inflight_shortterm"
        );
        assert_eq!(
            undo_inflight_lt, pre_inflight_lt,
            "save_state_upon_loss should have saved BBR.inflight_longterm to undo_inflight_longterm"
        );

        // The spurious RTO actually moved the flow off PROBE_UP (into PROBE_DOWN) and clamped
        // inflight_longterm to a finite value.
        assert_eq!(
            post_state,
            BbrState::ProbeBw(ProbeBwSubstate::Down),
            "the RTO loss should drive PROBE_UP -> PROBE_DOWN via handle_inflight_too_high"
        );
        assert!(
            post_lt < u64::MAX,
            "handle_inflight_too_high should clamp inflight_longterm finite, got u64::MAX"
        );

        // The delayed acknowledgements arrive: the transport detects the RTO was spurious (original
        // packets delivered; the RTO recovery should never have happened) and reports it.
        bbr.on_spurious_loss();

        // on_spurious_loss restored the saved model and restarted the probe.
        assert_eq!(
            bbr.state,
            BbrState::ProbeBw(ProbeBwSubstate::Refill),
            "on_spurious_loss should restart the probe through PROBE_REFILL"
        );
        assert_eq!(
            bbr.inflight_longterm,
            u64::MAX,
            "inflight_longterm should be restored to max(current, undo) = u64::MAX"
        );
        assert_eq!(
            bbr.bw_shortterm,
            f64::INFINITY,
            "bw_shortterm should be restored to max(current, undo) = +inf"
        );
        assert_eq!(
            bbr.inflight_shortterm,
            u64::MAX,
            "inflight_shortterm should be restored to max(current, undo) = u64::MAX"
        );
    }

    /// A.20: Entering and exiting PROBE_RTT during STARTUP.
    /// equivalent to BBRCheckProbeRTT / BBRHandleProbeRTT / BBRExitProbeRTT:
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.3.4.3>
    ///
    /// A.10 covers the PROBE_RTT interlude that fires *after* PROBE_BW, where
    /// `full_bw_reached` is true and `exit_probe_rtt` therefore routes on to
    /// PROBE_BW. This is the STARTUP-phase counterpart: the periodic min-RTT
    /// re-probe fires while the flow is *still in STARTUP* with `full_bw_reached`
    /// false, so `exit_probe_rtt` must route back to STARTUP (`enter_startup`) to
    /// keep searching for the max bandwidth, never forward to PROBE_BW. A.7 shows
    /// this same STARTUP <-> PROBE_RTT oscillation as a side effect of its "never
    /// exits STARTUP" premise; A.20 isolates and asserts the entry / duration /
    /// exit mechanics of one such interlude.
    ///
    /// Extended, slow STARTUP (same construction as A.7): the app is held to a
    /// small fixed window (`APP_WINDOW`, well below cwnd) from the first packet, so
    /// every sample is application-limited and `check_full_bw_reached` bails on its
    /// `is_app_limited` guard, `full_bw_reached` never arms and STARTUP persists.
    /// With a constant RTT the min-RTT floor never drops, so `update_min_rtt`
    /// freezes `min_rtt_stamp` at the first ack and flips `BBR.min_rtt_expired`
    /// true one `BBR.MinRTTFilterLen` (10 s) later; `check_probe_rtt` then enters
    /// PROBE_RTT, all while `full_bw_reached` is still false.
    ///
    /// On entry `check_probe_rtt` runs `enter_probe_rtt` (state -> ProbeRtt,
    /// `cwnd_gain` -> ProbeRTTCwndGain 0.5) and clears `probe_rtt_done_stamp`;
    /// `bound_cwnd_for_probe_rtt` caps cwnd at `BBRProbeRTTCwnd` (~0.5*BDP) so the
    /// sender stalls until `C.inflight` drains below the cap. When it does,
    /// `handle_probe_rtt` arms `probe_rtt_done_stamp = now + ProbeRTTDuration`
    /// (200 ms) and starts a fresh round; PROBE_RTT then holds until *both* one
    /// packet-timed round has elapsed (`probe_rtt_round_done`) *and*
    /// `now > probe_rtt_done_stamp`. `check_probe_rtt_done` then restores the cwnd
    /// and calls `exit_probe_rtt`, which (`full_bw_reached` being false) runs
    /// `enter_startup`, returning the flow to STARTUP.
    ///
    /// Asserts that: the flow only ever occupied STARTUP or PROBE_RTT (never
    /// advanced to DRAIN/PROBE_BW) and `full_bw_reached` was never set; the targeted
    /// PROBE_RTT was entered only after MinRTTFilterLen (10 s) had elapsed, with
    /// `cwnd_gain == ProbeRTTCwndGain` (0.5) and `full_bw_reached` still false;
    /// `probe_rtt_done_stamp` armed once inflight drained below the cap; the
    /// interlude held for at least ProbeRTTDuration (200 ms) *and* one round after
    /// arming; and the exit returned to STARTUP (not PROBE_BW) with
    /// `full_bw_reached` still false.
    #[test]
    fn startup_enters_and_exits_probe_rtt_back_to_startup() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated bottleneck bandwidth: 100 Mbit/s in bytes/sec
        const BW: f64 = 12_500_000.0;
        /// simulated propagation round-trip time (100ms), matching A.7/A.10
        const RTT_NS: u64 = 100_000_000;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;
        /// bytes the app keeps outstanding, from the first packet on. Fixed and
        /// well below cwnd so the sender is application-limited, never cwnd-limited,
        /// keeping `full_bw_reached` false and STARTUP alive (cf. A.7). Comfortably
        /// above `min_pipe_cwnd` (4*MSS).
        const APP_WINDOW: u64 = 20 * MSS;
        /// round cap (~1 RTT each, so ~15 s): more than one MinRTTFilterLen (10 s)
        /// plus a ProbeRTTDuration (200 ms), enough to capture the expiry
        /// interlude and its exit if the loop does not break earlier.
        const ROUNDS_CAP: u64 = 150;

        // bottleneck serialization time for one MSS-sized packet
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        // Drive the production default configuration.
        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;

        // Captured on the first PROBE_RTT entry edge, at or after MinRTTFilterLen:
        // (now_ns, cwnd_gain, full_bw_reached).
        let mut entry: Option<(u64, f64, bool)> = None;
        // Captured when probe_rtt_done_stamp is first armed inside that interlude
        // (C.inflight has drained below the ProbeRTT cwnd cap): (now_ns, round).
        let mut done_armed: Option<(u64, u64)> = None;
        // Captured on the PROBE_RTT -> STARTUP exit edge:
        // (now_ns, state, round, full_bw_reached).
        let mut exit: Option<(u64, BbrState, u64, bool)> = None;
        // Set the moment any forbidden (past-STARTUP) state is entered.
        let mut advanced_past_startup: Option<BbrState> = None;
        // Whether full_bw_reached was ever set (must stay false throughout).
        let mut full_bw_reached_ever = false;

        for _ in 0..1_000_000 {
            let cwnd = bbr.window();
            // The app never wants more than APP_WINDOW outstanding.
            let window_cap = APP_WINDOW.min(cwnd);
            let can_send = inflight + MSS <= window_cap;
            let next_ack = flight.front().map(|p| p.ack_ns);

            // Send whenever the small app window allows and a paced send is due no
            // later than the next ack; otherwise process an ack. The app window is
            // always the binding limit, not cwnd (cf. A.7).
            let do_send = can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                now_ns = now_ns.max(next_send_ns);
                let send_ns = now_ns;
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let ack_ns = finish + RET_NS;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });

                // Emulate MarkConnectionAppLimited so the next packet is stamped
                // app-limited at send time (same shape as A.7).
                bbr.delivery.mark_app_limited(bbr.bbr.inflight);

                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.ack_ns);
                inflight -= MSS;
                bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                // The transport never reports a starved poll, so the due ProbeRTT has no
                // evidence to skip on.
                bbr.end_acks(at(now_ns), inflight, false);

                full_bw_reached_ever |= bbr.full_bw_reached;

                match bbr.state {
                    BbrState::Startup => {
                        // Once the targeted interlude has been entered, the next time
                        // we are back in STARTUP is the PROBE_RTT -> STARTUP exit.
                        if entry.is_some() && exit.is_none() {
                            exit = Some((now_ns, bbr.state, bbr.round_count, bbr.full_bw_reached));
                        }
                    }
                    BbrState::ProbeRtt => {
                        // The expiry interlude, no sooner than MinRTTFilterLen.
                        if entry.is_none() && now_ns >= MIN_RTT_FILTER_LEN.as_nanos() as u64 {
                            entry = Some((now_ns, bbr.cwnd_gain, bbr.full_bw_reached));
                        }
                        // The moment probe_rtt_done_stamp is armed inside that interlude:
                        // C.inflight has drained below the ProbeRTT cwnd cap.
                        if entry.is_some()
                            && done_armed.is_none()
                            && bbr.probe_rtt_done_stamp.is_some()
                        {
                            done_armed = Some((now_ns, bbr.round_count));
                        }
                    }
                    // Any other state means STARTUP was actually left for the next
                    // phase: the failure this test guards against.
                    other => {
                        advanced_past_startup.get_or_insert(other);
                    }
                }

                if advanced_past_startup.is_some()
                    || exit.is_some()
                    || bbr.round_count >= ROUNDS_CAP
                {
                    break;
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        // Never advanced past STARTUP: only STARTUP and the scheduled PROBE_RTT
        // min-RTT refresh were ever entered.
        assert!(
            advanced_past_startup.is_none(),
            "BBR left STARTUP for {:?} during the extended slow-STARTUP PROBE_RTT interlude",
            advanced_past_startup,
        );
        // The plateau path never armed: check_full_bw_reached short-circuits on
        // app-limited samples, so full_bw_reached stayed false: the precondition
        // for PROBE_RTT routing back to STARTUP rather than on to PROBE_BW.
        assert!(
            !full_bw_reached_ever,
            "full_bw_reached must never be set on application-limited samples"
        );

        // Entered PROBE_RTT only after MinRTTFilterLen (10 s), still in STARTUP. `entry`
        // is only set inside the `>= MinRTTFilterLen` guard above, so a successful
        // `expect` already pins the expiry timing.
        let (entry_ns, entry_cwnd_gain, entry_full_bw) =
            entry.expect("BBR never entered the interval-expiry PROBE_RTT during STARTUP");
        assert!(
            !entry_full_bw,
            "full_bw_reached should be false on the STARTUP-phase PROBE_RTT entry"
        );
        // cwnd_gain was set to ProbeRTTCwndGain (0.5) on entry.
        assert_eq!(
            entry_cwnd_gain, bbr.probe_rtt_cwnd_gain,
            "PROBE_RTT cwnd_gain should be ProbeRTTCwndGain"
        );
        assert_eq!(
            entry_cwnd_gain, PROBE_RTT_CWND_GAIN,
            "ProbeRTTCwndGain should be 0.5"
        );

        // The ProbeRTTDuration clock was armed once inflight drained below the cap.
        let (done_ns, done_round) = done_armed.expect("PROBE_RTT never armed probe_rtt_done_stamp");

        // Exited PROBE_RTT back to STARTUP (not PROBE_BW), full_bw_reached still false.
        let (exit_ns, exit_state, exit_round, exit_full_bw) =
            exit.expect("BBR never exited PROBE_RTT back to STARTUP");
        assert_eq!(
            exit_state,
            BbrState::Startup,
            "PROBE_RTT should exit back to STARTUP when full_bw_reached is false"
        );
        assert!(
            !exit_full_bw,
            "full_bw_reached should remain false across the PROBE_RTT -> STARTUP exit"
        );

        // Held for at least ProbeRTTDuration (200 ms) after the clock was armed
        // (check_probe_rtt_done uses a strict `now > probe_rtt_done_stamp`)...
        assert!(
            exit_ns - done_ns >= PROBE_RTT_DURATION_MS * 1_000_000,
            "PROBE_RTT exited before ProbeRTTDuration elapsed \
             (held {} ns vs duration {} ms)",
            exit_ns - done_ns,
            PROBE_RTT_DURATION_MS
        );
        // ...and for at least one packet-timed round after arming.
        assert!(
            exit_round > done_round,
            "PROBE_RTT should hold at least one round after arming \
             (arm round {done_round} vs exit round {exit_round})"
        );
        // Sanity: entry preceded the exit.
        assert!(exit_ns > entry_ns);

        // Ends in STARTUP, still searching for max bandwidth.
        assert_eq!(
            bbr.state,
            BbrState::Startup,
            "BBR should be back in STARTUP after the PROBE_RTT interlude"
        );
    }

    /// A.21: Handling loss during PROBE_UP after `inflight_longterm` is set.
    /// equivalent to BBRHandleInflightTooHigh:
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.10.2>
    ///
    /// The counterpart to A.6 (loss in PROBE_UP while application-limited, where the
    /// `!is_app_limited` guard makes `handle_inflight_too_high` leave
    /// `inflight_longterm` untouched) and to A.18/A.19 (loss in PROBE_UP while
    /// `inflight_longterm` is still at its `u64::MAX` init, where the loss merely
    /// clamps it *from infinity* to a finite value for the first time). A.21 isolates
    /// the remaining case: a non-application-limited loss in PROBE_UP while
    /// `inflight_longterm` is **already established finite**, so the loss actively
    /// scales the standing long-term estimate *down* via the beta-scaled reduction
    /// rule `inflight_longterm = max(tx_in_flight, target_inflight * BETA)`.
    ///
    /// Loss cannot make `inflight_longterm` finite except through a loss: in PROBE_UP
    /// `adapt_long_term_model` short-circuits on `inflight_longterm == u64::MAX`, so
    /// nothing raises it until a first loss (`handle_inflight_too_high`) or the
    /// STARTUP high-loss escape seeds it. The scenario therefore runs two loss
    /// episodes over one non-app-limited, full-window flow (bottleneck bandwidth
    /// modest, as in A.18/A.19, so a short oldest-first loss burst trips
    /// `is_inflight_too_high`, `lost > LOSS_THRESH * tx_in_flight`):
    ///
    ///  1. Establish. Reach PROBE_UP loss-free, then declare the oldest in-flight packets lost
    ///     until the accumulated loss trips `is_inflight_too_high`. `handle_inflight_too_high`
    ///     clamps `inflight_longterm` from `u64::MAX` to a finite value and moves PROBE_UP ->
    ///     PROBE_DOWN. Loss injection then stops; this is the "established `inflight_longterm`"
    ///     precondition.
    ///  2. Ride loss-free back up. PROBE_DOWN -> (cruise) -> refill -> PROBE_UP again. With
    ///     `inflight_longterm` now finite, `adapt_long_term_model` /
    ///     `probe_inflight_long_term_upward` carry it forward (it only ever grows) as the standing
    ///     long-term operating point.
    ///  3. Deciding loss. In this second PROBE_UP, before any bandwidth plateau forms
    ///     (`start_probe_bw_up` resets `full_bw`, and a plateau needs `MAX_FULL_BW_COUNT` rounds,
    ///     so injecting immediately keeps `full_bw_now` false, `BBRIsTimeToGoDown`/`maybe_go_down`
    ///     never fires), declare the oldest in-flight packets lost until `is_inflight_too_high`
    ///     trips again. Because the sample is non-app-limited, `handle_inflight_too_high` runs the
    ///     reduction and resets `inflight_longterm` to `max(tx_in_flight, target_inflight * BETA)`
    ///     (below the established value) then aborts PROBE_UP straight into PROBE_DOWN.
    ///
    /// Asserts on the deciding loss that: `inflight_longterm` was established finite
    /// (and, only ever growing, was still >= that value entering the loss); the
    /// deciding sample was non-app-limited; `inflight_longterm` was reset exactly to
    /// the beta-scaled rule `max(tx_in_flight, target_inflight * BETA)` and strictly
    /// lower than before the loss (scaled down); the exit was loss-driven, not the
    /// plateau path (`full_bw_now` false); and PROBE_UP aborted immediately to
    /// PROBE_DOWN.
    #[test]
    fn probe_up_loss_scales_down_established_inflight_longterm() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated propagation round-trip time (100ms), matching A.18/A.19
        const RTT_NS: u64 = 100_000_000;
        /// bottleneck bandwidth: 10 Mbit/s in bytes/sec. Modest BDP keeps `LOSS_THRESH`
        /// (2% of tx_in_flight) small, so a short oldest-first loss burst trips
        /// `is_inflight_too_high`.
        const BW: f64 = 1_250_000.0;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;

        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        // Episode 1: the value inflight_longterm was clamped to when the first PROBE_UP loss made
        // it finite (from u64::MAX). Marks the "established" precondition and switches
        // episode 1 off.
        let mut established: Option<u64> = None;
        // Episode 2 (deciding loss): (inflight_longterm before/after the deciding loss, the
        // deciding sample's tx_in_flight, target_inflight = min(bdp, cwnd) at the loss,
        // whether the sample was app-limited, full_bw_now at the edge, and the post-loss
        // state).
        let mut ep2: Option<(u64, u64, u64, u64, bool, bool, BbrState)> = None;

        for _ in 0..5_000_000 {
            if ep2.is_some() {
                break;
            }
            let cwnd = bbr.window();
            let can_send = inflight + MSS <= cwnd;
            if !can_send {
                bbr.on_cwnd_limited();
            }
            let next_ack = flight.front().map(|p| p.ack_ns);

            let in_up = bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Up);
            // Drop (declare oldest-first lost) whenever in PROBE_UP and the relevant episode is
            // still pending: episode 1 while inflight_longterm is unset, episode 2
            // (still pending, ep2 None) on the next PROBE_UP. Between the two (any
            // non-PROBE_UP state) delivery is loss-free, so inflight_longterm carries
            // forward untouched and the flow rides back up to PROBE_UP.
            let dropping = in_up && (established.is_none() || ep2.is_none());
            let do_send = !dropping && can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                let send_ns = now_ns.max(next_send_ns);
                now_ns = send_ns;
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let ack_ns = finish + RET_NS;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.ack_ns);
                inflight -= MSS;
                if dropping {
                    // The PROBE_UP -> PROBE_DOWN transition happens inside on_loss (via
                    // handle_inflight_too_high), never on an ack, so any Up->Down move here is
                    // attributable to this loss. inflight_longterm is only touched by the tripping
                    // loss (non-tripping burst losses leave it unchanged), so `before` captured
                    // here is exactly the pre-reduction value.
                    let before = bbr.inflight_longterm;
                    let was_up = bbr.state == BbrState::ProbeBw(ProbeBwSubstate::Up);
                    let lost = bbr.sent[&p.pn].packet;
                    bbr.lose(MSS as u16, p.pn, at(now_ns));
                    if was_up && bbr.state != BbrState::ProbeBw(ProbeBwSubstate::Up) {
                        if established.is_none() {
                            // Episode 1: the first loss clamped inflight_longterm finite.
                            established = Some(bbr.inflight_longterm);
                        } else {
                            // Episode 2: the deciding loss scaled the established value down. Read
                            // the formula inputs (tx_in_flight was set
                            // to inflight_at_loss, target_inflight
                            // = min(bdp, cwnd)) live: set_cwnd does not run inside the loss path,
                            // so bdp/cwnd match what
                            // handle_inflight_too_high used.
                            let inflight_prev =
                                u64::from(lost.tx_in_flight).saturating_sub(MSS) as f64;
                            let lost_prev =
                                bbr.delivery
                                    .lost
                                    .saturating_sub(lost.lost)
                                    .saturating_sub(MSS) as f64;
                            let prefix = ((LOSS_THRESH * inflight_prev - lost_prev)
                                / (1.0 - LOSS_THRESH))
                                .max(0.0);
                            let txif = (inflight_prev + prefix) as u64;
                            let target = Ord::min(bbr.bdp, bbr.cwnd);
                            ep2 = Some((
                                before,
                                bbr.inflight_longterm,
                                txif,
                                target,
                                lost.is_app_limited,
                                bbr.full_bw_now,
                                bbr.state,
                            ));
                        }
                    }
                } else {
                    bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                    bbr.end_acks(at(now_ns), inflight, false);
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        let established =
            established.expect("episode 1 never established a finite inflight_longterm");
        let (before, after, txif, target, app_lim, full_bw_now, post_state) =
            ep2.expect("episode 2 deciding loss never fired out of PROBE_UP");

        // Precondition: inflight_longterm was established finite by episode 1, and (only ever
        // growing between the episodes, loss-free) was still >= that value entering the
        // deciding loss.
        assert!(
            established < u64::MAX,
            "episode 1 should have clamped inflight_longterm finite"
        );
        assert!(
            before >= established && before < u64::MAX,
            "the standing inflight_longterm entering the deciding loss should be the established \
             finite value carried forward (before {before} vs established {established})"
        );

        // The deciding loss sample was non-application-limited, so handle_inflight_too_high runs
        // the reduction rather than skipping it (the A.6 path).
        assert!(
            !app_lim,
            "deciding loss sample should be non-application-limited so the reduction applies"
        );

        // handle_inflight_too_high reset inflight_longterm to the beta-scaled rule
        // max(tx_in_flight, target_inflight * BETA)...
        assert_eq!(
            after,
            Ord::max(txif, (target as f64 * BETA) as u64),
            "inflight_longterm should be reset to max(tx_in_flight, target_inflight * BETA)"
        );
        // ...scaling the established estimate strictly down.
        assert!(
            after < before,
            "inflight_longterm should be scaled down from its established value \
             (after {after} vs before {before})"
        );

        // Loss, not the plateau path, drove the exit: the deciding loss was injected before any
        // bandwidth plateau formed, so full_bw_now (BBRIsTimeToGoDown's signal) never got set.
        assert!(
            !full_bw_now,
            "expected a loss-driven exit, but the plateau signal full_bw_now was set"
        );
        // PROBE_UP aborted immediately into PROBE_DOWN.
        assert_eq!(
            post_state,
            BbrState::ProbeBw(ProbeBwSubstate::Down),
            "the loss should abort PROBE_UP straight to PROBE_DOWN via handle_inflight_too_high"
        );
    }

    /// A.22: Handling application-limited sending during PROBE_REFILL.
    /// equivalent to BBRUpdateMaxBw <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.5>
    ///
    /// The `!is_app_limited` half of the `update_max_bw` guard
    /// (`delivery_rate >= BBR.max_bw || !RS.is_app_limited`) in isolation: an
    /// application-limited delivery-rate sample whose rate is *below* the standing
    /// `max_bw` must NOT be folded into the max-bandwidth filter, so a pause in the
    /// application during a probe cannot pull the bandwidth estimate down toward the
    /// artificially low app-limited rate. (The complementary half, an app-limited
    /// sample that is `>= max_bw` still trusted to raise it, is not exercised
    /// here; only the "ignore low app-limited samples" behavior is.)
    ///
    /// Same single-bottleneck simulator as A.5/A.6, run in two phases:
    ///  1. Not application-limited, no loss, full-cwnd until the flow cycles STARTUP -> DRAIN ->
    ///     PROBE_BW, which establishes `max_bw` at ~`BW` (set from the non-app-limited STARTUP
    ///     delivery-rate samples).
    ///  2. The moment PROBE_BW is entered the app is throttled to a small fixed window
    ///     (`APP_WINDOW`, far below the ~1*BDP..2*BDP cwnd) and every sent packet is stamped
    ///     app-limited, exactly as A.6. The pipe drains to `APP_WINDOW` during the PROBE_DOWN
    ///     phase, so by the time the probe timer fires the cycle into PROBE_REFILL every in-flight
    ///     sample is app-limited and its delivery rate (~`APP_WINDOW / RTT`) sits well below
    ///     `max_bw`.
    ///
    /// Across that PROBE_REFILL round trip each ack carries an app-limited sample
    /// with `RS.delivery_rate < BBR.max_bw`, so `update_max_bw`'s guard is false and
    /// `max_bw` is left untouched, asserted both per-ack (the estimate does not move
    /// across any blocked sample) and across the whole round (its value on entering
    /// PROBE_UP equals its value on entering PROBE_REFILL). Note the max-bw filter's
    /// cycle counter only advances on non-app-limited round-start samples
    /// (`adapt_long_term_model`), so the established estimate cannot even age out
    /// while the app stays limited.
    ///
    /// PROBE_REFILL then advances to PROBE_UP on its round boundary
    /// (`update_probe_bw_cycle_phase`). At that edge the app un-pauses (full sending
    /// resumes); a purely app-limited PROBE_UP would never plateau nor be
    /// cwnd-limited (`maybe_go_down` could never fire), so resuming is what lets
    /// probing proceed. Asserts the estimate survived (`max_bw` still ~`BW`, never
    /// collapsed toward the app-limited rate) and the ProbeBW cycle keeps turning:
    /// the flow leaves that PROBE_UP and re-enters a fresh one. (On this constant-RTT,
    /// infinite-buffer link PROBE_UP is exited by the periodic min-RTT probe rather
    /// than a queue plateau, so the re-probe is the "still probing" signal.)
    #[test]
    fn probe_refill_ignores_app_limited_low_bw_samples() {
        /// packet size in bytes
        const MSS: u64 = 1200;
        /// simulated bottleneck bandwidth: 100 Mbit/s in bytes/sec
        const BW: f64 = 12_500_000.0;
        /// simulated propagation round-trip time (100ms), matching A.5/A.6
        const RTT_NS: u64 = 100_000_000;
        const FWD_NS: u64 = RTT_NS / 2;
        const RET_NS: u64 = RTT_NS / 2;
        /// application window used once PROBE_BW is reached: bytes the app keeps
        /// outstanding. Fixed and far below the PROBE_BW cwnd (~1000 packets here) so
        /// the sender is application-limited (never cwnd-limited) and the resulting
        /// delivery-rate samples (~`APP_WINDOW / RTT`) sit well below `max_bw`.
        /// Matches A.6's window.
        const APP_WINDOW: u64 = 200 * MSS;

        // bottleneck serialization time for one MSS-sized packet
        let btl_service_ns: u64 = (MSS as f64 / BW * 1e9).round() as u64;

        let mut bbr = Driver::new(Arc::new(Config::default()), MSS as u16);
        assert_eq!(bbr.state, BbrState::Startup);

        let base = Instant::now();
        let at = |off_ns: u64| base.saturating_add(Duration::from_nanos(off_ns));

        struct InFlight {
            pn: u64,
            send_ns: u64,
            ack_ns: u64,
        }
        let mut flight: VecDeque<InFlight> = VecDeque::new();

        let mut now_ns: u64 = 0;
        let mut next_send_ns: u64 = 0;
        // time at which the bottleneck finishes serving everything queued so far
        let mut btl_free_ns: u64 = 0;
        let mut inflight: u64 = 0;
        let mut pn: u64 = 0;

        // Phase 2 begins once PROBE_BW is entered: from then the app is limited to
        // APP_WINDOW and every sent packet is stamped app-limited. Flipped back off at
        // the PROBE_REFILL -> PROBE_UP edge so subsequent probing runs full-cwnd.
        let mut app_limited_phase = false;
        // One-shot latch: arm app-limiting exactly once, on first PROBE_BW entry.
        // Otherwise the check below re-fires next ack (still PROBE_BW) and undoes the
        // reset at the REFILL -> UP edge, trapping the flow app-limited forever.
        let mut app_limited_armed = false;

        // max_bw sampled right as PROBE_REFILL is entered and right as it advances to
        // PROBE_UP; equal iff the app-limited round left the estimate untouched.
        let mut max_bw_at_refill_entry: Option<f64> = None;
        let mut max_bw_at_up: Option<f64> = None;
        // app-limited PROBE_REFILL samples whose delivery_rate < max_bw (the guard's
        // target case), and the largest such rate seen (to show it really was below
        // max_bw). Each of these acks is asserted inline to not move max_bw.
        let mut blocked_samples: u64 = 0;
        let mut max_app_limited_dr: f64 = 0.0;
        // Whether the flow advanced PROBE_REFILL -> PROBE_UP, then (after full sending
        // resumed) reached the plateau-driven PROBE_UP -> PROBE_DOWN exit.
        let mut refill_to_up = false;
        // Set once the flow leaves that first post-refill PROBE_UP, then again when it
        // re-enters a fresh PROBE_UP, i.e. the ProbeBW cycle kept turning.
        let mut left_post_refill_up = false;
        let mut post_refill_reprobed = false;
        let mut max_bw_final: f64 = 0.0;

        for _ in 0..3_000_000 {
            if post_refill_reprobed {
                break;
            }
            let cwnd = bbr.window();
            let window_cap = if app_limited_phase {
                APP_WINDOW.min(cwnd)
            } else {
                cwnd
            };
            let can_send = inflight + MSS <= window_cap;
            // In the full-cwnd phases a blocked send is a genuine cwnd limit; in the
            // app-limited phase the small window is the binding limit, not cwnd, so it
            // must not be reported as cwnd-limited.
            if !app_limited_phase && !can_send {
                bbr.on_cwnd_limited();
            }
            let next_ack = flight.front().map(|p| p.ack_ns);

            let do_send = can_send && next_ack.is_none_or(|ack| next_send_ns <= ack);

            if do_send {
                now_ns = now_ns.max(next_send_ns);
                let send_ns = now_ns;
                // enqueue at the FIFO bottleneck, served at BW
                let arrival = send_ns + FWD_NS;
                let service_start = arrival.max(btl_free_ns);
                let finish = service_start + btl_service_ns;
                btl_free_ns = finish;
                let ack_ns = finish + RET_NS;

                bbr.send(at(send_ns), MSS as u16, pn);
                inflight += MSS;
                flight.push_back(InFlight {
                    pn,
                    send_ns,
                    ack_ns,
                });

                if app_limited_phase {
                    // Emulate MarkConnectionAppLimited so the next packet is stamped
                    // app-limited at send time. Same shape as A.2/A.6.
                    bbr.delivery.mark_app_limited(bbr.bbr.inflight);
                }

                // pace the next send at BBR's chosen pacing rate
                let pacing = bbr.pacing_rate.max(1.0);
                next_send_ns = send_ns + (MSS as f64 / pacing * 1e9).round() as u64;
                pn += 1;
            } else if let Some(p) = flight.pop_front() {
                now_ns = now_ns.max(p.ack_ns);
                inflight -= MSS;

                // update_max_bw runs inside on_ack, on the sample this ACK completed.
                // Snapshot max_bw and state around the ACK and read that sample (bbr.rs)
                // after it: that is exactly what update_max_bw's guard consumed.
                let state_before = bbr.state;
                let max_bw_before = bbr.max_bw;
                bbr.ack(at(now_ns), at(p.send_ns), MSS, p.pn);
                bbr.end_acks(at(now_ns), inflight, app_limited_phase);
                let max_bw_after = bbr.max_bw;
                let state_after = bbr.state;
                let sample = bbr.rs;

                // Flip to the application-limited phase the moment PROBE_BW is entered,
                // so the pipe drains to APP_WINDOW during PROBE_DOWN and the first
                // PROBE_REFILL round is entirely app-limited. Same timing as A.6.
                if !app_limited_armed && matches!(bbr.state, BbrState::ProbeBw(_)) {
                    app_limited_armed = true;
                    app_limited_phase = true;
                }

                // Capture max_bw as the first PROBE_REFILL is entered.
                if state_after == BbrState::ProbeBw(ProbeBwSubstate::Refill)
                    && max_bw_at_refill_entry.is_none()
                {
                    max_bw_at_refill_entry = Some(bbr.max_bw);
                }

                // Acks processed while already in PROBE_REFILL carry this round's
                // samples. Every one is app-limited and low, so the guard must leave
                // max_bw untouched.
                if state_before == BbrState::ProbeBw(ProbeBwSubstate::Refill) {
                    if let Some(rs) = sample
                        .filter(|rs| rs.is_app_limited)
                        .filter(|rs| rs.delivery_rate > 0.0)
                        .filter(|rs| rs.delivery_rate < max_bw_before)
                    {
                        blocked_samples += 1;
                        max_app_limited_dr = max_app_limited_dr.max(rs.delivery_rate);
                        assert_eq!(
                            max_bw_after, max_bw_before,
                            "a low app-limited PROBE_REFILL sample \
                             (delivery_rate {} < max_bw {max_bw_before}) must not update max_bw",
                            rs.delivery_rate
                        );
                    }
                    // PROBE_REFILL -> PROBE_UP fires on this round's boundary ack. Snapshot
                    // max_bw and un-pause the app so subsequent probing runs full-cwnd.
                    if state_after == BbrState::ProbeBw(ProbeBwSubstate::Up) && !refill_to_up {
                        refill_to_up = true;
                        max_bw_at_up = Some(bbr.max_bw);
                        app_limited_phase = false;
                    }
                }

                // Subsequent probing: with full sending resumed, the ProbeBW cycle must
                // keep turning. Once the flow leaves the first post-refill PROBE_UP and
                // then re-enters a fresh PROBE_UP, it is probing normally again. (This
                // constant-RTT, infinite-buffer link exits PROBE_UP via the periodic
                // min-RTT probe rather than a queue plateau, so the re-probe (not a
                // PROBE_UP -> PROBE_DOWN edge) is the signal to check.)
                if refill_to_up && state_after != BbrState::ProbeBw(ProbeBwSubstate::Up) {
                    left_post_refill_up = true;
                }
                if left_post_refill_up && state_after == BbrState::ProbeBw(ProbeBwSubstate::Up) {
                    post_refill_reprobed = true;
                    max_bw_final = bbr.max_bw;
                }
            } else {
                panic!("simulation stalled: window full but nothing in flight");
            }
        }

        let max_bw_at_refill_entry =
            max_bw_at_refill_entry.expect("flow never entered PROBE_REFILL");
        let max_bw_at_up = max_bw_at_up.expect("PROBE_REFILL never advanced to PROBE_UP");

        // Precondition: PROBE_REFILL was reached with max_bw established at ~BW by the
        // non-app-limited STARTUP samples.
        let entry_err = (max_bw_at_refill_entry - BW).abs() / BW;
        assert!(
            entry_err < 0.05,
            "max_bw entering PROBE_REFILL ({max_bw_at_refill_entry}) should be within 5% of the \
             simulated {BW} (rel err {entry_err})"
        );

        // The app-limited round produced the guard's target case: samples flagged
        // app-limited with delivery_rate strictly below max_bw.
        assert!(
            blocked_samples > 0,
            "expected app-limited PROBE_REFILL samples with delivery_rate < max_bw"
        );
        assert!(
            max_app_limited_dr < max_bw_at_refill_entry,
            "the app-limited PROBE_REFILL rate ({max_app_limited_dr}) should sit below max_bw \
             ({max_bw_at_refill_entry})"
        );

        // Across the whole PROBE_REFILL round the artificially low app-limited samples
        // left max_bw exactly unchanged (the guard rejected every one; the max-bw
        // filter's cycle counter also never advanced on app-limited samples, so the
        // estimate could not age out either).
        assert_eq!(
            max_bw_at_up, max_bw_at_refill_entry,
            "max_bw must be unchanged across the app-limited PROBE_REFILL round \
             (entry {max_bw_at_refill_entry}, PROBE_UP {max_bw_at_up})"
        );

        // Subsequent probing was handled correctly: PROBE_REFILL advanced to PROBE_UP
        // and, once full sending resumed, the ProbeBW cycle kept turning: the flow
        // left that PROBE_UP and re-entered a fresh one, with the bandwidth estimate
        // intact (~BW, never collapsed to the app-limited rate).
        assert!(
            refill_to_up,
            "PROBE_REFILL should advance to PROBE_UP after its round trip"
        );
        assert!(
            post_refill_reprobed,
            "flow should keep probing: re-enter PROBE_UP after the PROBE_REFILL round"
        );
        // "Estimate intact" bar: genuine PROBE_BW cycling leaves max_bw a few % below the
        // bottleneck (samples taken while pacing_gain < 1), so this guards against collapse
        // to the app-limited rate (~0.19*BW), not tight tracking. 10% keeps ~4.7x margin;
        // exact preservation across the app-limited round is asserted strictly above.
        let final_err = (max_bw_final - BW).abs() / BW;
        assert!(
            final_err < 0.10,
            "max_bw after subsequent probing ({max_bw_final}) should still be within 10% of the \
             simulated {BW} (rel err {final_err})"
        );
    }

    /// One millisecond in simulator nanoseconds, for the scripted ACK sampling tests.
    const MS: u64 = 1_000_000;

    /// A scripted `Sim` with 1200-byte packets; the link parameters are unused.
    fn scripted() -> Sim {
        Sim::new(Config::default(), 1200, 1e6, 10 * MS)
    }

    /// An application-limited sample keeps its label when the next ACK carries a non-limited
    /// burst, so it cannot replace an aged maximum; the burst's own rate does.
    #[test]
    fn app_limited_sample_keeps_its_label() {
        let mut sim = scripted();
        // A 10 MB/s maximum whose filter window has passed.
        sim.bbr.max_bw = 10_000_000.0;
        // The application ran dry before packet 0.
        sim.bbr.delivery.app_limited = 1;

        sim.send(0, 1);
        sim.ack(10 * MS, [0], false);
        let rs = sim.bbr.rs.unwrap();
        assert!(rs.is_app_limited);
        assert_eq!(rs.delivery_rate.round(), 120_000.0);
        assert_eq!(sim.bbr.max_bw, 10_000_000.0);

        sim.send(10 * MS, 10);
        sim.ack(20 * MS, 1..=10, false);
        assert!(!sim.bbr.rs.unwrap().is_app_limited);
        assert_eq!(sim.bbr.max_bw, 1_200_000.0);
    }

    /// A batched ACK updates the model once, after inflight drops: DRAIN ends on the ACK that
    /// empties the pipe.
    #[test]
    fn batched_ack_sees_post_ack_inflight() {
        let mut sim = scripted();
        sim.send(0, 1);
        sim.ack(10 * MS, [0], false);
        sim.bbr.enter_drain();

        // 60 KB in flight, far above one BDP plus the quantization budget.
        sim.send(10 * MS, 50);
        sim.ack(20 * MS, 1..=50, false);
        assert_eq!(sim.bbr.inflight, 0);
        assert!(matches!(sim.bbr.state, BbrState::ProbeBw(_)));
    }

    /// A late ACK for an older packet samples that packet, not the previous ACK's.
    #[test]
    fn reordered_ack_samples_its_own_packet() {
        let mut sim = scripted();
        sim.send(0, 1);
        sim.send(MS, 1);
        sim.ack(10 * MS, [1], false);
        assert_eq!(sim.bbr.max_bw, 120_000.0);

        // Packet 0 delivered 2400 bytes since it was sent, 12ms ago.
        sim.ack(12 * MS, [0], false);
        // Packet 0 was sent before anything was delivered.
        assert_eq!(sim.bbr.rs.unwrap().prior_delivered, 0);
        assert_eq!(sim.bbr.max_bw, 200_000.0);
    }

    /// An interval shorter than the previous min RTT counts when this ACK lowers the RTT, and a
    /// zero interval, which only a zero RTT admits, counts as one microsecond rather than
    /// carrying no bandwidth or the previous sample's.
    #[test]
    fn short_intervals() {
        let mut sim = scripted();
        sim.send(0, 1);
        sim.ack(10 * MS, [0], false);
        assert_eq!(sim.bbr.min_rtt, Duration::from_millis(10));
        assert_eq!(sim.bbr.max_bw, 120_000.0);

        sim.send(10 * MS, 1);
        sim.ack(15 * MS, [1], false);
        assert_eq!(sim.bbr.max_bw, 240_000.0);

        sim.send(15 * MS, 1);
        sim.ack(15 * MS, [2], false);
        let rs = sim.bbr.rs.unwrap();
        // Packet 2 was sent after two packets were delivered.
        assert_eq!(rs.prior_delivered, 2 * 1200);
        assert_eq!(rs.delivery_rate, 1_200_000_000.0);
        assert_eq!(sim.bbr.max_bw, 1_200_000_000.0);
    }

    /// Neither a loss nor an ACK that delivers no tracked packet folds the last sample again.
    #[test]
    fn loss_only_event_reuses_no_sample() {
        let mut sim = scripted();
        sim.send(0, 3);
        sim.ack(10 * MS, [0], false);
        let round_count = sim.bbr.round_count;

        sim.lose(12 * MS, 1);
        // An ACK of only packets without controller state delivers no sample. A re-fold would
        // pair packet 2's bytes with packet 0's interval and double the rate.
        sim.bbr.sent.remove(&2);
        sim.ack(15 * MS, [2], false);
        assert_eq!(sim.bbr.round_count, round_count);
        assert_eq!(sim.bbr.max_bw, 120_000.0);
    }

    /// An MTU change between ACKs does not grow cwnd by the last ACK's bytes again.
    #[test]
    fn mtu_update_reuses_no_acked_bytes() {
        let mut sim = scripted();
        sim.send(0, 10);
        sim.ack(10 * MS, 0..10, false);
        let cwnd = sim.bbr.cwnd;

        sim.bbr.on_mtu_update(1200);
        assert_eq!(sim.bbr.cwnd, cwnd);
    }

    /// After an idle period, the first ACK measures the resumed burst, not the pre-idle sample.
    #[test]
    fn idle_restart_samples_the_resumed_burst() {
        let mut sim = scripted();
        sim.send(0, 1);
        sim.ack(10 * MS, [0], true);
        assert_eq!(sim.bbr.max_bw, 120_000.0);

        sim.send(1000 * MS, 10);
        assert!(sim.bbr.idle_restart);
        sim.ack(1010 * MS, 1..=10, false);
        let rs = sim.bbr.rs.unwrap();
        assert!(rs.is_app_limited);
        assert_eq!(sim.bbr.max_bw, 1_200_000.0);
    }

    /// Media sends a frame as a burst every frame interval, idle in between and acknowledged
    /// whole. Each burst is all the aggregation there is: bytes of earlier bursts never count
    /// toward `extra_acked`, or the window it lifts feeds back into it.
    #[test]
    fn idle_gaps_keep_extra_acked_bounded() {
        let mut sim = Sim::new(Config::default(), 1200, 1.25e6, 20 * MS);
        let burst = 28u64;
        let burst_bytes = burst * 1200;
        for frame in 0..600u64 {
            let sent_ns = frame * 33 * MS;
            let first = sim.pn;
            sim.send(sent_ns, burst);
            sim.starve();
            // The bottleneck serializes the burst, so its ACKs arrive spread out.
            for i in 0..burst {
                let ack_ns = sent_ns + 20 * MS + i * 960_000;
                sim.ack(ack_ns, [first + i], i + 1 == burst);
            }
            sim.starve();
            assert!(
                sim.bbr.extra_acked <= burst_bytes,
                "frame {frame}: extra_acked {} exceeds one burst {burst_bytes}",
                sim.bbr.extra_acked
            );
        }
        assert!(sim.bbr.cwnd <= 4 * burst_bytes, "cwnd {}", sim.bbr.cwnd);
    }

    /// An application sending one packet per burst, idle in between. The transport polls after
    /// every send and every ACK, both polls come up empty, and each ACK carries that verdict. The
    /// ACK that ends a limited phase clears the marker instead of renewing it, and with nothing
    /// in flight no ACK follows before the next burst, so only the post-ACK poll can mark it.
    #[test]
    fn every_resumed_burst_is_app_limited() {
        let mut sim = scripted();
        for pn in 0..6 {
            let sent_ns = pn * 30 * MS;
            sim.send(sent_ns, 1);
            // Only the first packet precedes any starvation.
            assert_eq!(sim.bbr.idle_restart, pn > 0, "packet {pn}");
            sim.starve();
            sim.ack(sent_ns + 10 * MS, [pn], true);
            assert_eq!(sim.bbr.rs.unwrap().is_app_limited, pn > 0, "packet {pn}");
            sim.starve();
        }
    }

    /// Losing the last packet in flight leaves the path idle, so the next burst restarts from
    /// idle before any ACK arrives.
    #[test]
    fn losing_the_last_packet_restarts_from_idle() {
        let mut sim = scripted();
        sim.send(0, 2);
        sim.starve();
        sim.ack(10 * MS, [0], true);
        sim.lose(20 * MS, 1);
        sim.starve();

        sim.send(30 * MS, 1);
        assert!(sim.bbr.idle_restart);
    }

    /// An empty poll with the window full is window-limited, not starved.
    #[test]
    fn full_window_is_not_starvation() {
        let mut sim = scripted();
        sim.send(0, sim.bbr.cwnd.div_ceil(1200));
        sim.starve();
        assert_eq!(sim.bbr.delivery.app_limited, 0);
    }

    /// Starvation with data in flight marks only packets sent after it, and the limited phase
    /// ends once they deliver, even when a batched ACK covers both.
    #[test]
    fn starvation_boundary_follows_inflight() {
        let mut sim = scripted();
        sim.send(0, 3);
        sim.starve();
        assert_eq!(sim.bbr.delivery.app_limited, 3600);

        // A backlog then holds the sender back, so the ACKs are not app-limited.
        sim.send(2 * MS, 2);
        sim.ack(10 * MS, [0, 1], false);
        assert!(!sim.bbr.rs.unwrap().is_app_limited);
        assert_eq!(sim.bbr.delivery.app_limited, 3600);

        // Packet 4 is the batch's newest, so its label is the sample's.
        sim.ack(12 * MS, [2, 3, 4], false);
        assert!(sim.bbr.rs.unwrap().is_app_limited);
        assert_eq!(sim.bbr.delivery.app_limited, 0);
    }

    /// The Startup pacing rate a 12 KB initial window takes from its first measured RTT.
    fn startup_rate(rtt_ns: u64) -> f64 {
        STARTUP_PACING_GAIN * 12_000.0 / Duration::from_nanos(rtt_ns).as_secs_f64()
    }

    /// The first measured RTT, above or below 1ms, replaces the 1ms estimate of the initial
    /// pacing rate, and the send quantum follows. `Sim::ack` leaves the RTT estimator untouched,
    /// as the transport does until after the ACK callbacks.
    #[test]
    fn first_rtt_recalibrates_startup_pacing() {
        for rtt_ns in [MS / 5, 10 * MS, 100 * MS, 1000 * MS] {
            let mut sim = scripted();
            assert_eq!(sim.bbr.burst(), Some(sim.bbr.smss));
            sim.round(0, 1, rtt_ns);
            assert_eq!(sim.bbr.pacing_rate, startup_rate(rtt_ns));
            let quantum = (sim.bbr.pacing_rate / 1000.0) as u64;
            assert_eq!(
                sim.bbr.send_quantum,
                quantum.clamp(1200, HIGH_PACE_MAX_QUANTUM)
            );
        }
    }

    /// A source that stays application-limited never leaves Startup, yet paces from its
    /// measured RTT rather than the 1ms estimate.
    #[test]
    fn app_limited_startup_paces_from_measured_rtt() {
        let mut sim = scripted();
        for i in 0..100 {
            sim.starve();
            sim.round(i * 10 * MS, 2, 10 * MS);
        }
        assert_eq!(sim.bbr.state, BbrState::Startup);
        assert_eq!(sim.bbr.pacing_rate, startup_rate(10 * MS));
    }

    /// Measured bandwidth still raises the recalibrated rate during Startup.
    #[test]
    fn startup_pacing_grows_past_measured_rtt() {
        let mut sim = scripted();
        for (i, count) in [1, 2, 4, 8, 16, 32].into_iter().enumerate() {
            sim.round(i as u64 * 10 * MS, count, 10 * MS);
        }
        assert_eq!(sim.bbr.state, BbrState::Startup);
        let rate = STARTUP_PACING_GAIN * sim.bbr.bw * (100.0 - PACING_MARGIN_PERCENT) / 100.0;
        assert!(rate > startup_rate(10 * MS));
        assert_eq!(sim.bbr.pacing_rate, rate);
    }

    /// A scripted `Sim` in PROBE_DOWN after a loss-free probe measured 12 MB/s over a 10ms RTT,
    /// a 100-packet BDP, with the probe's feedback still arriving.
    fn probed() -> Sim {
        let mut sim = scripted();
        sim.round(0, 100, 10 * MS);
        sim.bbr.full_bw_reached = true;
        sim.bbr.check_probe_loss = true;
        sim.bbr.bbr.enter_probe_bw(sim.at(10 * MS));
        sim
    }

    /// An application-limited sender may fill Startup once its own data has left Startup's last
    /// `MAX_FULL_BW_COUNT` rounds application-limited, and the first ProbeBW_UP each
    /// `bw_probe_wait`, up to the inflight ProbeBW_UP sustains; a ProbeBW_UP begun sooner waits
    /// for the rest of the wait.
    #[test]
    fn probe_inflight_fills_one_up_per_probe_wait() {
        let mut sim = scripted();
        assert_eq!(sim.bbr.probe_inflight(), None, "no RTT sample yet");
        sim.round(0, 100, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::Startup);
        assert_eq!(
            sim.bbr.probe_inflight(),
            None,
            "the sender filled the last round"
        );
        let limited = |sim: &mut Sim, round: u64| {
            let pn = sim.pn;
            sim.starve();
            sim.send(round * 20 * MS, 1);
            sim.ack(round * 20 * MS + 10 * MS, [pn], true);
        };
        for round in 1..MAX_FULL_BW_COUNT {
            limited(&mut sim, round);
            assert_eq!(sim.bbr.probe_inflight(), None, "round {round}");
        }
        limited(&mut sim, MAX_FULL_BW_COUNT);
        assert!(sim.bbr.probe_inflight().is_some());
        // The idle ACK renewed the application-limited marker, so the round sent right after it
        // still counts as application-limited; the sender's next round is its own.
        sim.round((MAX_FULL_BW_COUNT + 1) * 20 * MS, 100, 10 * MS);
        assert!(sim.bbr.probe_inflight().is_some(), "sent under the marker");
        sim.round((MAX_FULL_BW_COUNT + 2) * 20 * MS, 100, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::Startup);
        assert_eq!(
            sim.bbr.probe_inflight(),
            None,
            "the sender filled a round again"
        );

        let mut sim = probed();
        assert_eq!(sim.bbr.probe_inflight(), None, "ProbeBW_DOWN");
        let wait = Duration::from_secs(2);
        let up = |sim: &mut Sim, at_ms: u64| {
            sim.bbr.bw_probe_fill = false;
            sim.bbr.start_probe_bw_up();
            sim.bbr.bw_probe_wait = wait;
            let at = sim.at(at_ms * MS);
            sim.bbr.maybe_fill_probe_bw_up(at);
            sim.bbr.probe_inflight()
        };
        let bdp = (sim.bbr.bw * sim.bbr.min_rtt.as_secs_f64() * 1.25) as u64;
        let inflight = Ord::max(bdp, sim.bbr.min_pipe_cwnd);
        assert_eq!(up(&mut sim, 100), Some(inflight));
        assert_eq!(up(&mut sim, 1100), None, "within the wait");
        let at = sim.at(2200 * MS);
        sim.bbr.maybe_fill_probe_bw_up(at);
        assert_eq!(
            sim.bbr.probe_inflight(),
            Some(inflight),
            "once the wait passes"
        );
    }

    /// Rounds the probe fills raise the estimate but never end Startup, as the same flat rounds of
    /// the sender's own data do; in ProbeBW_UP they stay the samples its exit reads.
    #[test]
    fn probe_filled_rounds_never_end_startup() {
        for probe in [false, true] {
            let mut sim = scripted();
            for round in 0..6 {
                let first = sim.pn;
                if probe {
                    sim.fill_probe();
                }
                sim.send(round * 20 * MS, 10);
                sim.ack(round * 20 * MS + 10 * MS, first..sim.pn, false);
            }
            assert_eq!(sim.bbr.state == BbrState::Startup, probe, "probe {probe}");
            if probe {
                let max_bw = sim.bbr.max_bw;
                let first = sim.pn;
                sim.fill_probe();
                sim.send(120 * MS, 20);
                sim.ack(130 * MS, first..sim.pn, false);
                assert!(sim.bbr.max_bw > max_bw, "the probe raised nothing");
            }
        }

        let mut sim = probed();
        sim.bbr.start_probe_bw_up();
        sim.fill_probe();
        assert!(!sim.bbr.delivery.is_app_limited());
    }

    /// Run a round each 20ms that sends `count` packets, doubling each round, whose ACKs arrive
    /// aggregated: the first packet's alone 10ms later, starting the round with a one-packet
    /// sample, and the rest 1ms after, carrying the round's growth. Packets after the first are
    /// sent once the application ran dry when `app_limited`. Returns the round the plateau check
    /// finished on, if any.
    fn aggregated_rounds(sim: &mut Sim, mut count: u64, app_limited: bool) -> Option<u64> {
        for round in 0..6 {
            let start = sim.now_ns + round * 20 * MS;
            let first = sim.pn;
            sim.send(start, 1);
            if app_limited {
                sim.starve();
            }
            sim.send(start, count - 1);
            sim.ack(start + 10 * MS, [first], false);
            sim.ack(start + 11 * MS, first + 1..sim.pn, false);
            if sim.bbr.full_bw_now {
                return Some(round);
            }
            count *= 2;
        }
        None
    }

    /// Growth on any ACK keeps Startup going, though every round starts on the same one-packet
    /// sample. An application-limited ACK's growth does not, as it measures the application.
    #[test]
    fn startup_grows_between_round_starts() {
        let mut sim = scripted();
        assert_eq!(aggregated_rounds(&mut sim, 4, false), None);
        assert_eq!(sim.bbr.state, BbrState::Startup);

        let mut sim = scripted();
        assert_eq!(aggregated_rounds(&mut sim, 4, true), Some(3));
        assert_ne!(sim.bbr.state, BbrState::Startup);
    }

    /// ProbeBW_UP keeps probing while ACKs between its round starts grow.
    #[test]
    fn probe_up_grows_between_round_starts() {
        let mut sim = probed();
        sim.now_ns = 10 * MS;
        sim.bbr.start_probe_bw_up();
        assert_eq!(aggregated_rounds(&mut sim, 100, false), None);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Up));
    }

    /// Finishing a probe ages the max-bw window once, so cruise rounds keep the probe's maximum,
    /// and a later cruise loss cuts only the short-term model.
    #[test]
    fn probe_feedback_finishes_once() {
        let mut sim = probed();
        let cycle = sim.bbr.max_bw_filter.cycle;
        // Cruise at half the probed rate for longer than the filter window.
        for i in 0..5 {
            sim.round(10 * MS + i * 20 * MS, 100, 20 * MS);
        }
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
        assert_eq!(sim.bbr.max_bw_filter.cycle, cycle + 1);
        assert_eq!(sim.bbr.max_bw, 12_000_000.0);
        assert!(!sim.bbr.check_probe_loss);

        // Lose 10% of the next round.
        let first = sim.pn;
        sim.send(110 * MS, 100);
        for pn in first..first + 10 {
            sim.lose(130 * MS, pn);
        }
        sim.ack(130 * MS, first + 10..sim.pn, false);
        assert_eq!(sim.bbr.inflight_longterm, u64::MAX);
        assert!(sim.bbr.bw_shortterm < f64::INFINITY);
    }

    /// Probe feedback that ends on an application-limited round finishes without aging the
    /// window, and later rounds do not finish it again.
    #[test]
    fn app_limited_probe_feedback_finishes_once() {
        let mut sim = probed();
        let cycle = sim.bbr.max_bw_filter.cycle;
        sim.starve();
        sim.round(10 * MS, 100, 20 * MS);
        assert!(sim.bbr.rs.unwrap().is_app_limited);
        assert!(!sim.bbr.check_probe_loss);

        for i in 1..5 {
            sim.round(10 * MS + i * 20 * MS, 100, 20 * MS);
        }
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
        assert_eq!(sim.bbr.max_bw_filter.cycle, cycle);
        assert_eq!(sim.bbr.max_bw, 12_000_000.0);
    }

    /// A flow the application holds below its maximum ages the reported estimate's window once
    /// per `APP_LIMITED_CYCLE`, so the estimate and the probe's fill fall to the rate it delivers
    /// after two of them, while BBR.max_bw keeps pacing a backlog at the probed rate.
    #[test]
    fn app_limited_flow_ages_the_estimate() {
        let mut sim = probed();
        let cycle = APP_LIMITED_CYCLE.as_nanos() as u64;
        // Rounds of 10 packets every 10ms deliver 1.2 MB/s, each after the application ran dry.
        let mut now = 20 * MS;
        while now <= 2 * cycle + 20 * MS {
            sim.starve();
            let first = sim.pn;
            sim.send(now, 10);
            sim.ack(now + 10 * MS, first..sim.pn, true);
            assert!(sim.bbr.rs.unwrap().is_app_limited);
            let expected = if now + 10 * MS < 2 * cycle + 10 * MS {
                12_000_000.0
            } else {
                1_200_000.0
            };
            let estimate = sim.bbr.metrics().bandwidth_estimate;
            assert_eq!(
                estimate,
                Some(expected as u64),
                "at {}ms",
                (now + 10 * MS) / MS
            );
            assert_eq!(sim.bbr.max_bw, 12_000_000.0);
            now += 10 * MS;
        }

        // The bandwidth probe fills over the aged estimate, not over the stale maximum, and so
        // does its offload floor: at the maximum's pacing rate, a 12 KB quantum would fill past both.
        sim.bbr.state = BbrState::ProbeBw(ProbeBwSubstate::Up);
        sim.bbr.bw_probe_fill = true;
        let floor = sim.bbr.offload_budget_at(sim.bbr.smss, 1_200_000.0);
        for rtt_ms in [10, 1] {
            sim.bbr.min_rtt = Duration::from_millis(rtt_ms);
            let bdp = 1_200_000.0 * sim.bbr.min_rtt.as_secs_f64();
            let fill = (sim.bbr.probe_bw_up_pacing_gain * bdp) as u64;
            let fill = fill.max(floor).max(sim.bbr.min_pipe_cwnd);
            assert!(sim.bbr.offload_budget > fill, "the stale floor would bind");
            assert_eq!(sim.bbr.probe_inflight(), Some(fill), "at {rtt_ms}ms");
        }

        // A loss bound under the aged estimate leaves the fill's rate unscaled, and the floor's
        // delayed-ACK term still reads the aged maximum, not BBR.max_bw.
        bound_bw(&mut sim, 600_000.0);
        sim.bbr.min_rtt = Duration::from_millis(10);
        // A peer acking every 64 packets, so the delayed-ACK term follows the rate.
        sim.bbr.ack_eliciting_threshold = 64;
        let quantum = sim.bbr.send_quantum_at(sim.bbr.pacing_rate);
        let floor = sim.bbr.offload_budget_at(quantum, 1_200_000.0);
        let stale = sim.bbr.offload_budget_at(quantum, sim.bbr.max_bw);
        assert!(stale > floor, "the stale delayed-ACK term would bind");
        let fill = (sim.bbr.probe_bw_up_pacing_gain * 600_000.0 * 0.01) as u64;
        let fill = fill.max(floor).max(sim.bbr.min_pipe_cwnd);
        assert!(stale > fill, "the stale floor would bind");
        assert_eq!(sim.bbr.probe_inflight(), Some(fill));
    }

    /// ProbeRTT entered mid-probe ends the probe's feedback: the window ages once, on entry, and
    /// neither ProbeRTT's protected rounds nor later cruise rounds age it again.
    #[test]
    fn probe_rtt_finishes_probe_feedback_once() {
        let mut sim = probed();
        sim.bbr.start_probe_bw_refill();
        sim.bbr.start_probe_bw_up();
        sim.round(10 * MS, 100, 10 * MS);
        assert!(sim.bbr.check_probe_loss && !sim.bbr.is_bw_probe_stopping);
        let cycle = sim.bbr.max_bw_filter.cycle;

        // The min RTT expires on the next round.
        sim.bbr.min_rtt_filter_len = Duration::ZERO;
        sim.round(20 * MS, 100, 10 * MS);
        sim.bbr.min_rtt_filter_len = MIN_RTT_FILTER_LEN;
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);
        assert_eq!(sim.bbr.max_bw_filter.cycle, cycle + 1);

        let mut now = 30 * MS;
        while sim.bbr.state == BbrState::ProbeRtt {
            sim.round(now, 100, 10 * MS);
            now += 10 * MS;
            assert!(now < 1000 * MS, "ProbeRTT never ended");
        }
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
        assert_eq!(sim.bbr.max_bw_filter.cycle, cycle + 1);
        assert!(!sim.bbr.check_probe_loss);

        for i in 0..5 {
            sim.round(now + i * 10 * MS, 100, 10 * MS);
        }
        assert_eq!(sim.bbr.max_bw_filter.cycle, cycle + 1);
    }

    /// A scripted `Sim` that has just entered ProbeRTT after measuring 12 MB/s over a 10ms RTT,
    /// with a max-bw window that has since aged, so any unprotected sample replaces the maximum.
    fn probing_rtt() -> Sim {
        let mut sim = probed();
        sim.bbr.min_rtt_filter_len = Duration::ZERO;
        sim.round(10 * MS, 100, 10 * MS);
        sim.bbr.min_rtt_filter_len = MIN_RTT_FILTER_LEN;
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);
        sim.bbr.max_bw_filter.slots = [0.0; MAX_BW_FILTER_LEN];
        sim
    }

    /// Holds BBR.bw at `bw_shortterm`, below BBR.max_bw, as a loss round outside probing does.
    fn bound_bw(sim: &mut Sim, bw_shortterm: f64) {
        sim.bbr.bw_shortterm = bw_shortterm;
        sim.bbr.bound_bw_for_model();
    }

    /// A lossy round in PROBE_DOWN lowers BBR.bw, and the window target and BBR.bdp follow it
    /// rather than BBR.max_bw, so `target_inflight` reads the loss-bounded BDP.
    #[test]
    fn loss_bounded_bw_sizes_max_inflight_and_bdp() {
        let mut sim = probed();
        // Lose 10 of the next 100 packets.
        sim.send(10 * MS, 100);
        for pn in 100..110 {
            sim.lose(20 * MS, pn);
        }
        sim.ack(20 * MS, 110..200, false);

        let bbr = &mut sim.bbr;
        assert_eq!(bbr.max_bw, 12_000_000.0);
        assert!(bbr.bw < bbr.max_bw);
        let bdp = (bbr.bw * bbr.min_rtt.as_secs_f64()).round() as u64;
        assert_eq!(bbr.bdp, bdp);
        let expected = bbr.bbr.quantization_budget(2 * bdp + bbr.bbr.extra_acked);
        assert_eq!(bbr.max_inflight, expected);
        assert_eq!(
            bbr.target_inflight(),
            Ord::min(
                Ord::max(bdp, bbr.offload_budget.max(bbr.min_pipe_cwnd)),
                bbr.cwnd
            )
        );
    }

    /// DRAIN waits for inflight to reach the BDP at BBR.bw, which a loss in DRAIN lowers below
    /// the BDP at BBR.max_bw.
    #[test]
    fn drain_exit_waits_for_loss_bounded_bdp() {
        let mut sim = scripted();
        // 12 MB/s over a 10ms RTT: a 120 KB BDP at max_bw.
        sim.round(0, 100, 10 * MS);
        sim.bbr.full_bw_reached = true;
        sim.bbr.enter_drain();
        // A 60 KB BDP at bw.
        bound_bw(&mut sim, 6_000_000.0);

        sim.send(10 * MS, 100);
        // 108 KB in flight: below the BDP at max_bw, above the one at bw.
        sim.ack(20 * MS, 100..110, false);
        assert_eq!(sim.bbr.state, BbrState::Drain);
        // 48 KB in flight.
        sim.ack(21 * MS, 110..160, false);
        assert!(matches!(sim.bbr.state, BbrState::ProbeBw(_)));
    }

    /// PROBE_DOWN hands over to CRUISE at the BDP at BBR.max_bw, the one `Inflight` the draft
    /// takes from it, so a lower BBR.bw does not hold DOWN longer.
    #[test]
    fn probe_down_cruises_at_max_bw_bdp() {
        let mut sim = probed();
        bound_bw(&mut sim, 6_000_000.0);

        sim.send(10 * MS, 100);
        // 108 KB in flight: below the 120 KB BDP at max_bw, above the 60 KB one at bw.
        sim.ack(20 * MS, 100..110, false);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
    }

    /// ProbeRTT caps the window at half the BDP at BBR.bw.
    #[test]
    fn probe_rtt_cwnd_follows_loss_bounded_bw() {
        let mut sim = probing_rtt();
        bound_bw(&mut sim, 6_000_000.0);
        sim.bbr.set_cwnd(0);
        // Half of the 60 KB BDP at bw, not of the 120 KB one at max_bw.
        assert_eq!(sim.bbr.cwnd, 30_000);
    }

    /// Every packet sent during ProbeRTT, from the ACK that enters it, is application-limited, so
    /// its reduced rate cannot replace the maximum, even when acknowledged after ProbeRTT ends.
    /// Normal sampling resumes once those packets deliver, and the same rate then counts.
    #[test]
    fn probe_rtt_protects_its_samples() {
        let mut sim = probing_rtt();
        let newest_limited =
            |sim: &Sim| sim.bbr.sent.values().last().unwrap().packet.is_app_limited;

        // Each 10ms, send 4 packets and acknowledge the previous 4.
        let mut now = 20 * MS;
        sim.send(now, 4);
        assert!(newest_limited(&sim));
        while sim.bbr.state == BbrState::ProbeRtt {
            let first = sim.pn - 4;
            now += 10 * MS;
            sim.send(now, 4);
            assert!(newest_limited(&sim));
            sim.ack(now, first..first + 4, false);
            assert_eq!(sim.bbr.max_bw, 12_000_000.0);
            assert!(now < 1000 * MS, "ProbeRTT never ended");
        }
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));

        // The last batch sent during ProbeRTT delivers after it ends.
        now += 10 * MS;
        sim.ack(now, sim.pn - 4..sim.pn, false);
        assert!(sim.bbr.rs.unwrap().is_app_limited);
        assert_eq!(sim.bbr.max_bw, 12_000_000.0);

        // One more round delivers past the protected interval, then 480 KB/s is a real sample.
        sim.round(now, 4, 10 * MS);
        assert_eq!(sim.bbr.delivery.app_limited, 0);
        sim.round(now + 10 * MS, 4, 10 * MS);
        assert!(!sim.bbr.rs.unwrap().is_app_limited);
        assert_eq!(sim.bbr.max_bw, 480_000.0);
    }

    /// ProbeRTT protects its samples even while inflight fills its window, as when a
    /// window-exempt PTO probe goes out on top of a full window.
    #[test]
    fn probe_rtt_protects_samples_beyond_its_window() {
        let mut sim = probing_rtt();
        let first = sim.pn;
        sim.send(20 * MS, sim.bbr.cwnd / sim.mss + 1);

        // Delivering one packet leaves a full window in flight.
        sim.ack(30 * MS, first..first + 1, false);
        assert_eq!(sim.inflight, sim.bbr.cwnd);
        let probe = sim.pn;
        sim.send(30 * MS, 1);

        sim.ack(40 * MS, probe..probe + 1, false);
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);
        assert_eq!(sim.bbr.max_bw, 12_000_000.0);
    }

    /// A backlogged sender whose window a late ACK empties has not gone idle, so ProbeRTT still
    /// waits out the round after its window was reached before it exits.
    #[test]
    fn probe_rtt_waits_its_round_through_an_emptied_window() {
        let mut sim = probed();
        let first = sim.pn;
        sim.send(10 * MS, 100);
        sim.bbr.min_rtt_filter_len = Duration::ZERO;
        sim.ack(20 * MS, first..first + 40, false);
        sim.bbr.min_rtt_filter_len = MIN_RTT_FILTER_LEN;
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);

        // Inflight reaches the ProbeRTT window, which the sender then fills.
        sim.ack(22 * MS, first + 40..first + 50, false);
        assert!(sim.bbr.probe_rtt_done_stamp.is_some());
        assert_eq!(sim.inflight, sim.bbr.cwnd);

        // One ACK after the ProbeRTT duration delivers the whole window.
        sim.ack(230 * MS, first + 50..first + 100, false);
        assert_eq!(sim.inflight, 0);
        assert!(!sim.bbr.probe_rtt_round_done);

        sim.send(230 * MS, 1);
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);
        sim.ack(240 * MS, sim.pn - 1..sim.pn, false);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
    }

    /// A flow that finishes ProbeRTT's round and then goes idle past its duration exits ProbeRTT
    /// before its next send, restoring the window for the new flight.
    #[test]
    fn probe_rtt_exits_on_restart_after_its_round() {
        let mut sim = probing_rtt();
        sim.round(20 * MS, 1, 10 * MS);
        assert!(sim.bbr.probe_rtt_round_done);
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);

        sim.starve();
        sim.send(300 * MS, 1);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
    }

    /// A sample above the maximum still raises it during ProbeRTT.
    #[test]
    fn probe_rtt_admits_a_higher_sample() {
        let mut sim = probing_rtt();
        sim.round(20 * MS, 200, 10 * MS);
        assert!(sim.bbr.rs.unwrap().is_app_limited);
        assert_eq!(sim.bbr.max_bw, 24_000_000.0);
    }

    /// Sends a packet every millisecond from `from_ns` to `to_ns`, each acknowledged after the
    /// RTT `rtt_ns(send_ns)`, so the flight never empties. A `starved` flow reports an empty poll
    /// after each send. Returns how many ACKs entered ProbeRTT.
    fn pipeline(
        sim: &mut Sim,
        from_ns: u64,
        to_ns: u64,
        rtt_ns: impl Fn(u64) -> u64,
        starved: bool,
    ) -> u64 {
        let mut acks = VecDeque::new();
        let mut entries = 0;
        for now in (from_ns..to_ns).step_by(MS as usize) {
            while acks.front().is_some_and(|&(_, ack_ns)| ack_ns <= now) {
                let (pn, ack_ns) = acks.pop_front().unwrap();
                let before = sim.bbr.state;
                sim.ack(ack_ns, [pn], false);
                entries +=
                    (before != BbrState::ProbeRtt && sim.bbr.state == BbrState::ProbeRtt) as u64;
            }
            acks.push_back((sim.pn, now + rtt_ns(now)));
            sim.send(now, 1);
            if starved {
                sim.starve();
            }
        }
        entries
    }

    /// An application-limited flow skips every due ProbeRTT, and each skip adopts the lowest RTT
    /// of the window that expired, so BBR.min_rtt follows a base RTT that rose within two windows.
    #[test]
    fn app_limited_skips_probe_rtt() {
        let mut sim = probed();
        assert_eq!(sim.bbr.min_rtt, Duration::from_millis(10));
        let rtt = |send_ns| {
            if send_ns < 1000 * MS {
                10 * MS
            } else {
                20 * MS
            }
        };
        // The first window still holds the samples sent before the rise.
        assert_eq!(pipeline(&mut sim, 10 * MS, 15_000 * MS, rtt, true), 0);
        assert_eq!(sim.bbr.min_rtt, Duration::from_millis(10));
        assert!(sim.bbr.min_rtt_stamp.unwrap() > sim.at(10_000 * MS));
        // The second holds only the risen RTT.
        assert_eq!(pipeline(&mut sim, 15_000 * MS, 21_000 * MS, rtt, true), 0);
        assert_eq!(sim.bbr.min_rtt, Duration::from_millis(20));
        assert!(sim.bbr.min_rtt_stamp.unwrap() > sim.at(20_000 * MS));
    }

    /// Loss or CE in the interval, with every later sample above [`SIMILAR_MIN_RTT`] of
    /// BBR.min_rtt, means the flow shares a full queue, so an application-limited flow enters
    /// ProbeRTT, and BBR.min_rtt expires into the higher RTT it measured. Samples within it
    /// show no queue to drain, so the flow skips and adopts the window's lowest sample.
    #[test]
    fn congested_interval_enters_probe_rtt() {
        for ce in [false, true] {
            for (rtt_us, entries) in [(20_000, 1), (11_300, 1), (11_200, 0), (10_000, 0)] {
                let mut sim = probed();
                sim.send(10 * MS, 1);
                match ce {
                    true => sim.ack_ce(20 * MS, [sim.pn - 1]),
                    false => sim.lose(20 * MS, sim.pn - 1),
                }
                let got = pipeline(&mut sim, 20 * MS, 12_000 * MS, |_| rtt_us * 1000, true);
                assert_eq!(got, entries, "ce={ce} rtt={rtt_us}us");
                // A skip adopts the window's lowest sample, which the CE-marked packet's is.
                let min_us = if ce && entries == 0 { 10_000 } else { rtt_us };
                assert_eq!(
                    sim.bbr.min_rtt,
                    Duration::from_micros(min_us),
                    "ce={ce} rtt={rtt_us}us"
                );
            }
        }
    }

    /// A loss declared spurious was not congestion, so the interval still skips ProbeRTT; a real
    /// loss earlier in the interval still denies the skip, unless the interval restarted since.
    #[test]
    fn spurious_loss_keeps_the_probe_rtt_skip() {
        for (earlier, restart, entries) in [(false, false, 0), (true, false, 1), (true, true, 0)] {
            let mut sim = probed();
            if earlier {
                sim.send(10 * MS, 1);
                sim.lose(20 * MS, sim.pn - 1);
            }
            // A packet sent after any earlier episode began opens a new one.
            sim.send(25 * MS, 1);
            sim.lose(30 * MS, sim.pn - 1);
            assert!(sim.bbr.probe_rtt_congested.is_some());
            if restart {
                // A lower RTT sample restarts the min_rtt filter, and the interval with it.
                sim.send(40 * MS, 1);
                sim.ack(45 * MS, [sim.pn - 1], false);
                assert_eq!(sim.bbr.min_rtt, Duration::from_millis(5));
            }
            sim.bbr.on_spurious_loss();
            // Queued samples, so only the skip's congestion evidence decides.
            let got = pipeline(&mut sim, 50 * MS, 12_000 * MS, |_| 20 * MS, true);
            assert_eq!(got, entries, "earlier={earlier} restart={restart}");
        }
    }

    /// A flow never application-limited enters ProbeRTT once BBR.MinRTTFilterLen passes without
    /// a lower RTT sample, even with every sample at BBR.min_rtt, as competing bulk flows rely on.
    #[test]
    fn bulk_flow_at_min_rtt_enters_probe_rtt() {
        let mut sim = probed();
        let expiry_ns = 10 * MS + MIN_RTT_FILTER_LEN.as_nanos() as u64;
        assert_eq!(
            pipeline(&mut sim, 10 * MS, expiry_ns - 20 * MS, |_| 10 * MS, false),
            0
        );
        assert_eq!(
            pipeline(
                &mut sim,
                expiry_ns - 20 * MS,
                expiry_ns + 1000 * MS,
                |_| 10 * MS,
                false
            ),
            1
        );
    }

    /// Entering ProbeRTT outside recovery saves the window it cuts, as SaveCwnd runs before
    /// EnterProbeRTT, rather than keeping a larger window saved before.
    #[test]
    fn probe_rtt_saves_the_window_it_cuts() {
        let mut sim = probed();
        let cwnd = sim.bbr.cwnd;
        sim.bbr.prior_cwnd = 10 * cwnd;
        sim.bbr.min_rtt_filter_len = Duration::ZERO;
        sim.round(10 * MS, 1, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);
        assert_eq!(sim.bbr.prior_cwnd, cwnd);
    }

    /// ProbeRTT caps the window at half the BDP of the BBR.min_rtt that expired, not of the
    /// queued RTT that replaced it.
    #[test]
    fn probe_rtt_cwnd_keeps_the_expired_min_rtt() {
        let mut sim = probed();
        sim.send(10 * MS, 100);
        sim.bbr.min_rtt_filter_len = Duration::ZERO;
        sim.ack(50 * MS, sim.pn - 100..sim.pn, false);
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);
        assert_eq!(sim.bbr.min_rtt, Duration::from_millis(40));
        // Half of the 120 KB BDP at 12 MB/s over 10ms.
        assert_eq!(sim.bbr.probe_rtt_cwnd(), 60_000);
        assert!(sim.bbr.cwnd <= 60_000);
    }

    /// A scripted `Sim` in PROBE_UP with a 100,000-byte long-term bound, a 10,000-byte BDP, a
    /// 20,000-byte cwnd, and ten packets in flight, so one lost packet is too much loss.
    fn probing_up() -> Sim {
        let mut sim = scripted();
        sim.round(0, 10, 10 * MS);
        sim.bbr.full_bw_reached = true;
        sim.bbr.start_probe_bw_up();
        sim.bbr.check_probe_loss = true;
        sim.bbr.inflight_longterm = 100_000;
        sim.bbr.bdp = 10_000;
        sim.bbr.cwnd = 20_000;
        sim.send(10 * MS, 10);
        sim
    }

    /// Every loss of one recovery episode, even across ACKs, keeps the snapshot taken when the
    /// episode began, so declaring it spurious restores the model, window, and probe.
    #[test]
    fn spurious_episode_restores_its_first_snapshot() {
        let mut sim = probing_up();
        sim.lose(15 * MS, 10);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        let bound = sim.bbr.inflight_longterm;
        assert!(bound < 100_000);
        sim.ack(16 * MS, [11], false);
        sim.lose(17 * MS, 12);
        assert_eq!(sim.bbr.inflight_longterm, bound);
        assert!(sim.bbr.cwnd < 20_000);

        sim.bbr.on_spurious_loss();
        assert_eq!(sim.bbr.inflight_longterm, 100_000);
        assert_eq!(sim.bbr.cwnd, 20_000);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Refill));
    }

    /// A probe restarted by undoing its loss exit reacts to loss again.
    #[test]
    fn restarted_probe_reacts_to_loss() {
        let mut sim = probing_up();
        sim.lose(15 * MS, 10);
        sim.bbr.on_spurious_loss();
        sim.ack(20 * MS, 11..20, false);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Up));

        // Lose half of the next round.
        let first = sim.pn;
        sim.send(20 * MS, 10);
        for pn in (first..sim.pn).step_by(2) {
            sim.lose(25 * MS, pn);
        }
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        assert!(sim.bbr.inflight_longterm < 100_000);
    }

    /// A loss timer that ends ProbeBW_UP, with no ACK after it, leaves UP's pacing gain and bounds
    /// the window at once.
    #[test]
    fn loss_ending_probe_up_takes_effect_at_once() {
        let mut sim = probing_up();
        sim.lose(15 * MS, 10);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        let down = PROBE_BW_DOWN_PACING_GAIN * sim.bbr.bw * (100.0 - PACING_MARGIN_PERCENT) / 100.0;
        assert_eq!(sim.bbr.pacing_rate, down);
        assert!(sim.bbr.cwnd <= sim.bbr.inflight_longterm);
    }

    /// Losses that end ProbeBW_UP on the ACK revealing them start DOWN's round after that ACK's
    /// deliveries, as Linux marks losses after counting them, so the same ACK neither ends the
    /// round nor the probe's feedback.
    #[test]
    fn probe_up_ended_by_an_ack_starts_its_round_after_it() {
        let mut sim = probing_up();
        let round = sim.bbr.round_count;
        // Packets 10..20 left after the last ACK, so packet 11 was sent with everything before
        // this ACK already delivered.
        sim.lose(20 * MS, 10);
        sim.ack(20 * MS, [11], false);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        assert_eq!(sim.bbr.round_count, round);
        assert!(sim.bbr.is_bw_probe_stopping);
    }

    /// The ACK that reveals a round's first loss opens the loss round without ending it, so the
    /// short-term model is cut a round later. Losses the closing ACK reveals belong to the round
    /// it closes, so the model is cut only once.
    #[test]
    fn loss_round_found_by_an_ack_ends_after_it() {
        let mut sim = cruising();
        // Both leave after the last ACK, so the second was sent with everything before this ACK
        // already delivered.
        let first = sim.pn;
        sim.send(110 * MS, 2);
        sim.lose(130 * MS, first);
        sim.ack(130 * MS, [first + 1], false);
        assert!(sim.bbr.loss_in_round);
        assert_eq!(sim.bbr.inflight_shortterm, u64::MAX);

        let first = sim.pn;
        sim.send(130 * MS, 100);
        sim.lose(150 * MS, first);
        sim.ack(150 * MS, first + 1..sim.pn, false);
        assert!(!sim.bbr.loss_in_round);
        let cut = sim.bbr.inflight_shortterm;
        assert!(cut < u64::MAX);
        sim.round(150 * MS, 100, 20 * MS);
        sim.round(170 * MS, 100, 20 * MS);
        assert_eq!(sim.bbr.inflight_shortterm, cut);
    }

    /// An episode that begins on the ACK that would end the last, its losses reported first,
    /// continues the recovery, so Startup's high-loss exit counts the rounds spent in it.
    #[test]
    fn back_to_back_episodes_continue_the_recovery() {
        let mut sim = scripted();
        sim.round(0, 10, 10 * MS);
        sim.send(10 * MS, 10);
        sim.lose(15 * MS, 10);
        let start = sim.bbr.recovery_start_round;
        sim.ack(20 * MS, 11..20, false);
        assert!(sim.bbr.in_recovery_for_a_full_round());
        // Packet 20 was sent after the episode began, so its loss starts another.
        sim.send(20 * MS, 10);
        sim.lose(30 * MS, 20);
        sim.ack(30 * MS, 21..30, false);
        assert!(sim.bbr.in_recovery);
        assert_eq!(sim.bbr.recovery_start_round, start);
        assert!(sim.bbr.in_recovery_for_a_full_round());
    }

    /// A loss of a packet sent after the episode began starts a new episode with a new snapshot,
    /// so undoing it keeps the earlier episode's real reduction. Snapshotting on every loss also
    /// passes this; it guards against keeping one snapshot for too long.
    #[test]
    fn new_episode_takes_a_new_snapshot() {
        let mut sim = probing_up();
        sim.lose(15 * MS, 10);
        let bound = sim.bbr.inflight_longterm;
        sim.send(16 * MS, 1);
        sim.lose(30 * MS, sim.pn - 1);

        sim.bbr.on_spurious_loss();
        assert_eq!(sim.bbr.inflight_longterm, bound);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
    }

    /// A new episode inside an earlier one saves the window the earlier one already cut, so
    /// undoing the new episode keeps that cut along with the earlier episode's bound.
    #[test]
    fn new_episode_saves_the_cut_window() {
        let mut sim = probing_up();
        sim.ack(14 * MS, [11], false);
        sim.bbr.bbr.start_probe_bw_down(sim.at(14 * MS));
        // The probe's feedback is still arriving, so a loss cuts the bound without a state change.
        sim.bbr.check_probe_loss = true;
        sim.lose(15 * MS, 10);
        // An ACK from the lost packet's flight cuts the window without ending the loss round.
        sim.ack(16 * MS, [12], false);
        assert!(sim.bbr.loss_in_round);
        let cwnd = sim.bbr.cwnd;
        assert!(cwnd < 20_000);
        sim.send(16 * MS, 1);
        sim.lose(17 * MS, sim.pn - 1);

        sim.bbr.on_spurious_loss();
        assert_eq!(sim.bbr.cwnd, cwnd);
    }

    /// ProbeRTT entered during a recovery episode keeps the episode's saved window: undoing the
    /// episode keeps ProbeRTT's bound, and ProbeRTT's exit restores the window.
    #[test]
    fn probe_rtt_keeps_the_episode_window() {
        let mut sim = probing_up();
        sim.lose(15 * MS, 10);
        // The next ACK cuts the window to the reduced model.
        sim.ack(20 * MS, [11], false);
        assert!(sim.bbr.cwnd < 20_000);
        // The min RTT expires on the following ACK.
        sim.bbr.min_rtt_filter_len = Duration::ZERO;
        sim.ack(21 * MS, 12..20, false);
        sim.bbr.min_rtt_filter_len = MIN_RTT_FILTER_LEN;
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);
        assert!(sim.bbr.in_recovery);
        let bound = sim.bbr.probe_rtt_cwnd();

        sim.bbr.on_spurious_loss();
        assert_eq!(sim.bbr.cwnd, bound);
        let mut now = 30 * MS;
        while sim.bbr.state == BbrState::ProbeRtt {
            sim.round(now, 1, 10 * MS);
            now += 10 * MS;
            assert!(now < 1000 * MS, "ProbeRTT never ended");
        }
        assert!(sim.bbr.cwnd >= 20_000);
    }

    /// An episode that starts in ProbeRTT keeps the window saved on entering ProbeRTT, which
    /// ProbeRTT's exit restores.
    #[test]
    fn probe_rtt_episode_keeps_the_saved_window() {
        let mut sim = probing_up();
        sim.bbr.min_rtt_filter_len = Duration::ZERO;
        sim.ack(20 * MS, 10..20, false);
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);
        let saved = sim.bbr.prior_cwnd;
        assert!(sim.bbr.cwnd < saved);

        sim.send(20 * MS, 1);
        sim.lose(25 * MS, sim.pn - 1);
        assert_eq!(sim.bbr.prior_cwnd, saved);
    }

    /// Every lost packet is a loss event, even in one run. The count ends with its loss round and
    /// with an undone recovery, so losses of different rounds never add up to a Startup exit.
    #[test]
    fn loss_events_count_packets_and_reset_per_round_and_undo() {
        let mut sim = scripted();
        sim.round(0, 10, 10 * MS);
        let first = sim.pn;
        sim.send(10 * MS, 10);
        for i in 0..3 {
            sim.lose(15 * MS, first + i);
        }
        assert_eq!(sim.bbr.loss_events_in_round, 3);

        // The round ends with an ACK of a packet sent after the last delivery before its first loss.
        sim.ack(20 * MS, first + 3..sim.pn, false);
        assert_eq!(sim.bbr.loss_events_in_round, 0);
        assert_eq!(sim.bbr.state, BbrState::Startup);

        let first = sim.pn;
        sim.send(20 * MS, 3);
        for i in 0..3 {
            sim.lose(25 * MS, first + i);
        }
        assert_eq!(sim.bbr.loss_events_in_round, 3);
        sim.bbr.on_spurious_loss();
        assert_eq!(sim.bbr.loss_events_in_round, 0);
    }

    /// Undoing a Startup high-loss exit from within ProbeRTT stays in ProbeRTT, which then
    /// returns to Startup instead of cruising.
    #[test]
    fn spurious_startup_exit_resumes_startup_after_probe_rtt() {
        let mut sim = scripted();
        sim.round(0, 100, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::Startup);
        // Lose six discontiguous packets of the next round.
        let first = sim.pn;
        sim.send(10 * MS, 100);
        for i in 0..6 {
            sim.lose(15 * MS, first + 2 * i);
        }
        let delivered = (first..sim.pn).filter(|pn| *pn >= first + 12 || (pn - first) % 2 == 1);
        sim.ack(20 * MS, delivered, false);
        assert!(sim.bbr.full_bw_reached);
        assert_ne!(sim.bbr.state, BbrState::Startup);

        // The min RTT expires on the next round.
        sim.bbr.min_rtt_filter_len = Duration::ZERO;
        sim.round(20 * MS, 100, 10 * MS);
        sim.bbr.min_rtt_filter_len = MIN_RTT_FILTER_LEN;
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);

        sim.bbr.on_spurious_loss();
        assert_eq!(sim.bbr.state, BbrState::ProbeRtt);
        let mut now = 30 * MS;
        while sim.bbr.state == BbrState::ProbeRtt {
            sim.round(now, 100, 10 * MS);
            now += 10 * MS;
            assert!(now < 1000 * MS, "ProbeRTT never ended");
        }
        assert_eq!(sim.bbr.state, BbrState::Startup);
    }

    /// Packet size for the packet identity tests.
    const PACKET: u16 = 1200;

    /// Rounds of 1, 2, 4, ..., 128 packets, 20ms apart, each acknowledged 10ms after it is sent,
    /// with every ACK reporting CE marks or none.
    fn doubling(ce: bool) -> Sim {
        let mut sim = scripted();
        for i in 0..8 {
            let (now, count) = (i * 20 * MS, 1 << i);
            match ce {
                true => sim.round_ce(now, count, 10 * MS),
                false => sim.round(now, count, 10 * MS),
            }
        }
        sim
    }

    /// CE marks stop Startup and cut the sending load while the unmarked control keeps
    /// doubling. Before, both stayed in Startup with the same window and pacing rate.
    #[test]
    fn startup_stops_on_ce() {
        let control = doubling(false);
        assert_eq!(control.bbr.state, BbrState::Startup);
        assert_eq!(control.bbr.window(), 318_000);
        assert!(control.bbr.recovery_start_time.is_none());

        // The scripted sender ignores the window, so the model still sees the doubled flight.
        let marked = doubling(true);
        assert!(marked.bbr.full_bw_reached);
        assert_eq!(marked.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
        assert!(marked.bbr.window() * 2 < control.bbr.window());
        assert!(marked.bbr.pacing_rate * 2.0 < control.bbr.pacing_rate);
        // A mark is not a loss.
        assert_eq!(marked.bbr.delivery.lost, 0);
        assert_eq!(marked.bbr.loss_events_in_round, 0);
    }

    /// The first CE-bearing ACK in Startup drains at once, without waiting for the next ACK.
    #[test]
    fn startup_drains_on_first_ce() {
        let mut sim = scripted();
        sim.round(0, 10, 10 * MS);
        let pacing = sim.bbr.pacing_rate;
        sim.round_ce(10 * MS, 20, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::Drain);
        assert!(sim.bbr.pacing_rate < pacing);
        let bdp = sim.bbr.bbr.get_inflight(sim.bbr.bbr.max_bw, 1.0);
        assert_eq!(sim.bbr.inflight_longterm, bdp);
    }

    /// The CE that ends Startup is charged once: the next loss round in Drain does not cut the
    /// short-term bounds again.
    #[test]
    fn drain_entry_clears_the_congestion_signals() {
        let mut sim = scripted();
        sim.round(0, 10, 10 * MS);
        sim.round_ce(10 * MS, 20, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::Drain);
        assert!(!sim.bbr.ce_in_round);

        // A flight above the BDP keeps DRAIN going while a new loss round ends.
        let first = sim.pn;
        sim.send(20 * MS, 100);
        sim.ack(30 * MS, first..first + 1, false);
        sim.ack(31 * MS, first + 1..first + 2, false);
        assert_eq!(sim.bbr.state, BbrState::Drain);
        assert_eq!(sim.bbr.bw_shortterm, f64::INFINITY);
        assert_eq!(sim.bbr.inflight_shortterm, u64::MAX);
    }

    /// A flow whose BDP is under a packet still waits `min_pipe_cwnd` worth of rounds before
    /// probing for Reno coexistence, and a cwnd cut below its BDP shortens the wait.
    #[test]
    fn reno_probe_time_floors_a_small_bdp() {
        let mut sim = probed();
        let bbr = &mut sim.bbr;
        bbr.bdp = 100;
        bbr.offload_budget = 0;
        bbr.cwnd = 100_000;
        assert_eq!(bbr.target_inflight(), bbr.min_pipe_cwnd);
        bbr.reno_rounds_bound = 62;
        bbr.rounds_since_bw_probe = 3;
        assert!(!bbr.is_reno_coexistence_probe_time());
        bbr.rounds_since_bw_probe = 4;
        assert!(bbr.is_reno_coexistence_probe_time());

        // The floor holds a BDP the offload budget exceeds above `min_pipe_cwnd`.
        bbr.offload_budget = 10 * 1200;
        bbr.rounds_since_bw_probe = 9;
        assert!(!bbr.is_reno_coexistence_probe_time());
        bbr.rounds_since_bw_probe = 10;
        assert!(bbr.is_reno_coexistence_probe_time());

        // A cut cwnd caps the target, and a partial packet rounds up.
        bbr.bdp = 100 * 1200;
        bbr.cwnd = 7 * 1200 - 1;
        assert_eq!(bbr.target_inflight(), bbr.cwnd);
        bbr.rounds_since_bw_probe = 6;
        assert!(!bbr.is_reno_coexistence_probe_time());
        bbr.rounds_since_bw_probe = 7;
        assert!(bbr.is_reno_coexistence_probe_time());
    }

    /// CE ends a bandwidth probe as too much loss does, bounding inflight by the flight that drew
    /// the marks; the unmarked control keeps probing.
    #[test]
    fn probe_up_stops_on_ce() {
        let mut control = probing_up();
        control.ack(20 * MS, 10..20, false);
        assert_eq!(control.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Up));

        let mut marked = probing_up();
        marked.ack_ce(20 * MS, 10..20);
        assert_eq!(marked.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        // Packet 19 was sent with ten packets in flight.
        assert_eq!(marked.bbr.inflight_longterm, 12_000);
        assert!(marked.bbr.window() <= 12_000);
        assert!(marked.bbr.window() < control.bbr.window());
        assert!(marked.bbr.pacing_rate < control.bbr.pacing_rate);
    }

    /// The transport names the ACK's largest packet, which can be an ACK-only packet BBR never
    /// tracked; the probe is still bounded, by the ACK's rate sample.
    #[test]
    fn probe_up_ce_on_an_untracked_packet_bounds_inflight() {
        let mut sim = probing_up();
        sim.ack(20 * MS, 10..20, false);
        let now = sim.at(20 * MS);
        sim.bbr.on_ce(Ce { now, sent: now });
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        assert_eq!(sim.bbr.inflight_longterm, 12_000);
    }

    /// CE on the ACK that itself ends the probe still bounds it, as the probe's feedback is
    /// still arriving.
    #[test]
    fn ce_on_the_probe_ending_ack_bounds_inflight() {
        let mut sim = probing_up();
        // This ACK finds the bandwidth plateau and leaves ProbeUp before its CE is reported.
        sim.bbr.full_bw_now = true;
        sim.ack_ce(20 * MS, 10..20);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        assert_eq!(sim.bbr.inflight_longterm, 12_000);
    }

    /// CE on an ACK of only untracked packets stops the probe without bounding it by an older
    /// ACK's sample.
    #[test]
    fn ce_without_a_sample_keeps_the_bound() {
        let mut sim = probing_up();
        let now = sim.at(20 * MS);
        sim.bbr.end_acks(now, sim.inflight, false);
        sim.bbr.on_ce(Ce { now, sent: now });
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        assert_eq!(sim.bbr.inflight_longterm, 100_000);
    }

    /// The transport reports an ACK's losses before the ACK and its CE marks after it. A loss
    /// too small to show inflight too high leaves the probe running, and CE bounds it by the
    /// marked ACK's own sample rather than the lost packet's flight.
    #[test]
    fn ce_after_loss_detection_bounds_by_the_ack_sample() {
        let mut sim = probing_up();
        // Packet 109 is sent with 100 packets in flight, so losing it alone stays under
        // LOSS_THRESH.
        sim.send(10 * MS, 90);
        sim.lose(20 * MS, 109);
        sim.ack(20 * MS, 10..20, false);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Up));
        let now = sim.at(20 * MS);
        sim.bbr.bbr.on_ce(Ce {
            now,
            sent: sim.at(10 * MS),
        });
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        // Packet 19 was sent with ten packets in flight.
        assert_eq!(sim.bbr.inflight_longterm, 12_000);
    }

    /// A scripted `Sim` cruising after a loss-free probe of 12 MB/s over a 10ms RTT.
    fn cruising() -> Sim {
        let mut sim = probed();
        for i in 0..5 {
            sim.round(10 * MS + i * 20 * MS, 100, 20 * MS);
        }
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
        sim
    }

    /// CE while cruising lowers the short-term model when the round ends, as loss does.
    #[test]
    fn cruise_lowers_short_term_model_on_ce() {
        let mut control = cruising();
        control.round(110 * MS, 100, 20 * MS);
        control.round(130 * MS, 100, 20 * MS);
        assert_eq!(control.bbr.inflight_shortterm, u64::MAX);

        let mut marked = cruising();
        marked.round_ce(110 * MS, 100, 20 * MS);
        marked.round(130 * MS, 100, 20 * MS);
        assert_eq!(marked.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
        assert!(marked.bbr.inflight_shortterm < u64::MAX);
        assert!(marked.bbr.window() < control.bbr.window());
    }

    /// Several ACKs reporting CE in one recovery episode respond as one does, even once the
    /// first has ended the probe; a mark on a packet sent after the episode began responds
    /// again.
    #[test]
    fn ce_responds_once_per_recovery_episode() {
        let mut once = probing_up();
        let mut several = probing_up();
        once.ack_ce(20 * MS, 10..15);
        several.ack_ce(20 * MS, 10..15);
        once.ack(21 * MS, 15..20, false);
        several.ack_ce(21 * MS, 15..20);
        for sim in [&mut once, &mut several] {
            sim.round(21 * MS, 10, 10 * MS);
            sim.round(31 * MS, 10, 10 * MS);
        }
        assert_eq!(several.bbr.inflight_shortterm, once.bbr.inflight_shortterm);
        assert_eq!(several.bbr.window(), once.bbr.window());

        // The next marked round is a new episode.
        let cut = several.bbr.inflight_shortterm;
        several.round_ce(41 * MS, 10, 10 * MS);
        several.round(51 * MS, 10, 10 * MS);
        assert!(several.bbr.inflight_shortterm < cut);
    }

    /// CE during ProbeRTT neither raises its window nor delays its exit.
    #[test]
    fn probe_rtt_holds_on_ce() {
        let run = |ce: bool| {
            let mut sim = probing_rtt();
            let window = sim.bbr.window();
            match ce {
                true => sim.round_ce(20 * MS, 4, 10 * MS),
                false => sim.round(20 * MS, 4, 10 * MS),
            }
            assert!(sim.bbr.window() <= window);
            let mut now = 30 * MS;
            while sim.bbr.state == BbrState::ProbeRtt {
                sim.round(now, 4, 10 * MS);
                now += 10 * MS;
                assert!(now < 1000 * MS, "ProbeRTT never ended");
            }
            assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
            now
        };
        assert_eq!(run(true), run(false));
    }

    /// CE on the ACK that ends a loss's round still stops Startup, though the loss began the
    /// recovery episode, and declaring that loss spurious undoes neither. The mark adds no lost
    /// bytes.
    #[test]
    fn ce_with_loss_survives_spurious_undo() {
        let mut sim = scripted();
        sim.round(0, 10, 10 * MS);
        let first = sim.pn;
        sim.send(10 * MS, 20);
        sim.lose(15 * MS, first);
        sim.ack_ce(20 * MS, first + 1..sim.pn);
        assert_ne!(sim.bbr.state, BbrState::Startup);
        assert_eq!(sim.bbr.delivery.lost, PACKET as u64);
        let (window, bound) = (sim.bbr.window(), sim.bbr.inflight_longterm);

        sim.bbr.on_spurious_loss();
        assert_ne!(sim.bbr.state, BbrState::Startup);
        assert!(sim.bbr.full_bw_reached);
        assert_eq!(sim.bbr.window(), window);
        assert_eq!(sim.bbr.inflight_longterm, bound);
    }

    /// A 10 Mbit/s link with a 20ms RTT, a 25,000-byte BDP.
    const LINK_BW: f64 = 1_250_000.0;
    const LINK_RTT: u64 = 20 * MS;

    /// Runs `sim` until `until_ns`, returning the bytes delivered meanwhile.
    fn run_until(sim: &mut Sim, until_ns: u64) -> u64 {
        let start = sim.bbr.delivery.delivered;
        sim.run(
            10_000_000,
            |_| ControlFlow::Continue(()),
            |_, now_ns, _, _| match now_ns >= until_ns {
                true => ControlFlow::Break(()),
                false => ControlFlow::Continue(()),
            },
        );
        sim.bbr.delivery.delivered - start
    }

    /// A bottleneck that marks CE above 5ms of queue, a quarter of the RTT, holds a shorter
    /// queue than the unmarked control at nearly the same goodput. Once marking stops, the flow
    /// regains the control's rate.
    #[test]
    fn sustained_ce_bounds_the_queue_and_recovers() {
        const SEC: u64 = 1_000_000_000;
        let mut control = Sim::new(Config::default(), 1200, LINK_BW, LINK_RTT);
        let mut marked = Sim::new(Config::default(), 1200, LINK_BW, LINK_RTT);
        marked.ce_above_ns = Some(5 * MS);

        // Startup and its drain.
        run_until(&mut control, SEC);
        run_until(&mut marked, SEC);
        control.max_queue_ns = 0;
        marked.max_queue_ns = 0;

        let control_bytes = run_until(&mut control, 11 * SEC);
        let marked_bytes = run_until(&mut marked, 11 * SEC);
        // Measured at 19ms for the control and 11ms marked.
        assert!(control.bbr.recovery_start_time.is_none());
        assert!(marked.bbr.recovery_start_time.is_some());
        assert!(marked.max_queue_ns * 4 < control.max_queue_ns * 3);
        assert!(marked_bytes as f64 > 0.9 * control_bytes as f64);

        marked.ce_above_ns = None;
        run_until(&mut control, 21 * SEC);
        run_until(&mut marked, 21 * SEC);
        assert!(marked.bbr.max_bw > 0.9 * control.bbr.max_bw);
        assert_eq!(marked.bbr.inflight_shortterm, u64::MAX);
    }

    /// A [`Sim`] whose peer reports receive timestamps, with the delay bound on or off
    fn timestamped(delay_bound: bool) -> Sim {
        let mut config = Config::default();
        config.delay_bound(delay_bound);
        let mut sim = Sim::new(config, 1200, LINK_BW, LINK_RTT);
        sim.timestamps = true;
        sim
    }

    /// The `p`th percentile of the queueing delay packets met reaching the bottleneck in
    /// `from..until`, in nanoseconds
    fn queue_percentile(sim: &Sim, from: u64, until: u64, p: f64) -> u64 {
        let mut queues: Vec<u64> = sim
            .queues
            .iter()
            .filter(|(at, _)| (from..until).contains(at))
            .map(|&(_, queue)| queue)
            .collect();
        queues.sort_unstable();
        queues[((queues.len() - 1) as f64 * p) as usize]
    }

    /// The capacity drops to a quarter for 5s, then comes back. BBR3 keeps sending into the
    /// queue its stale estimate builds until its window binds, while the delay bound reads the
    /// queue growing and paces below the delivery rate until it drains. Its ProbeBW_UP then
    /// finds the capacity again, at nearly BBR3's goodput throughout.
    #[test]
    fn delay_bound_drains_queue_after_capacity_drop() {
        const SEC: u64 = 1_000_000_000;
        let mut control = timestamped(false);
        let mut bound = timestamped(true);
        let mut delivered = [[0; 3]; 2];
        for (sim, delivered) in [&mut control, &mut bound].into_iter().zip(&mut delivered) {
            delivered[0] = run_until(sim, 5 * SEC);
            sim.btl_service_ns *= 4;
            delivered[1] = run_until(sim, 10 * SEC);
            sim.btl_service_ns /= 4;
            delivered[2] = run_until(sim, 15 * SEC);
        }
        let median = |sim: &Sim| queue_percentile(sim, 5 * SEC, 10 * SEC, 0.5);
        let (control_queue, bound_queue) = (median(&control), median(&bound));
        assert!(
            bound_queue * 4 < control_queue,
            "median queue {}ms with the bound, {}ms without",
            bound_queue / MS,
            control_queue / MS
        );
        let [control_bytes, bound_bytes] = delivered;
        for phase in 0..3 {
            assert!(
                bound_bytes[phase] as f64 > 0.9 * control_bytes[phase] as f64,
                "phase {phase}: {bound_bytes:?} bytes delivered with the bound, {control_bytes:?} without"
            );
        }
    }

    /// Without receive timestamps, KBR's lossless 4x capacity-drop detector drains the bottleneck
    /// queue well before `max_bw_filter` expires, then `ProbeBW_UP` recovers when capacity
    /// returns. Vanilla `Config::default()` stays on draft-07 behavior.
    #[test]
    fn rtt_step_down_drains_queue_after_capacity_drop() {
        const SEC: u64 = 1_000_000_000;
        let mut kbr = Sim::new(Config::kbr(), 1200, LINK_BW, LINK_RTT);
        let before = run_until(&mut kbr, 5 * SEC);
        kbr.btl_service_ns *= 4;
        let during = run_until(&mut kbr, 10 * SEC);
        kbr.btl_service_ns /= 4;
        let after = run_until(&mut kbr, 15 * SEC);

        // Second half of the drop (7.5s..10s) is drained back near propagation delay.
        let late_drop_p50 = queue_percentile(&kbr, 7500 * MS, 10 * SEC, 0.5);
        assert!(
            late_drop_p50 < 25 * MS,
            "late-drop median queue {}ms",
            late_drop_p50 / MS
        );
        // Recovery reaches at least 85% of pre-drop goodput over the 5s return window.
        assert!(
            after as f64 > 0.85 * before as f64,
            "before={before}, during={during}, after={after}"
        );
    }

    /// Only [`Config::kbr`] runs the RTT step-down; `Config::default()` is MoQ's BBR3 as before.
    #[test]
    fn default_bbr3_runs_no_rtt_step_down() {
        assert!(scripted().bbr.rtt_step_down.is_none());
        assert!(cruising_kbr(Config::kbr(), 40).bbr.rtt_step_down.is_some());
    }

    /// A KBR `Sim` cruising in ProbeBW at 500 KB/s over a `min_rtt_ms` path, which the step-down
    /// tests drive one packet a round, so each ACK's RTT is the round's floor.
    fn cruising_kbr(config: Config, min_rtt_ms: u64) -> Sim {
        let mut sim = Sim::new(config, 1200, 1e6, 10 * MS);
        let t0 = sim.at(0);
        sim.bbr.min_rtt = Duration::from_millis(min_rtt_ms);
        sim.bbr.min_rtt_stamp = Some(t0);
        sim.bbr.cycle_stamp = Some(t0);
        sim.bbr.bw_probe_wait = Duration::from_secs(3);
        sim.bbr.bw_probe_up_rounds = 100;
        sim.bbr.max_bw_filter.update(500_000.0);
        sim.bbr.max_bw = 500_000.0;
        sim.bbr.bw = 500_000.0;
        sim.bbr.full_bw_reached = true;
        sim.bbr.state = BbrState::ProbeBw(ProbeBwSubstate::Cruise);
        sim
    }

    /// Sends one packet at `*t` and acknowledges it `rtt_ms` later: one round of 1200 bytes,
    /// well under 0.75x the 500 KB/s estimate.
    fn step_round(sim: &mut Sim, t: &mut u64, rtt_ms: u64) {
        sim.send(*t, 1);
        *t += rtt_ms * MS;
        sim.ack(*t, [sim.pn - 1], false);
    }

    fn step_down_phase(sim: &Sim) -> StepDownPhase {
        sim.bbr
            .rtt_step_down
            .expect("KBR runs the RTT step-down")
            .phase
    }

    /// One 120ms round at a depressed rate on a 40ms path triggers a tentative cut.
    fn cut_kbr(config: Config) -> (Sim, u64) {
        let mut sim = cruising_kbr(config, 40);
        let mut t = 0;
        step_round(&mut sim, &mut t, 40);
        step_round(&mut sim, &mut t, 120);
        assert!(sim.bbr.bw_delay.is_finite(), "{:?}", sim.bbr.rtt_step_down);
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Cut { .. }));
        (sim, t)
    }

    /// If a tentative cut fails to shrink the standing RTT (as under a competing loss-based flow
    /// or a propagation-RTT route increase), `bw_delay` is lifted and the detector stands down
    /// until a lossless round sees the queue clear. The round of packets sent before the cut is
    /// waited out, not measured.
    #[test]
    fn rtt_step_down_stands_down_when_queue_does_not_drain() {
        let (mut sim, mut t) = cut_kbr(Config::kbr());

        step_round(&mut sim, &mut t, 120);
        assert!(sim.bbr.bw_delay.is_finite());
        assert!(matches!(
            step_down_phase(&sim),
            StepDownPhase::Verifying { .. }
        ));

        step_round(&mut sim, &mut t, 120);
        assert!(sim.bbr.bw_delay.is_infinite(), "bw_delay must be lifted");
        assert!(matches!(step_down_phase(&sim), StepDownPhase::StandingDown));

        // Once RTT returns within 1.5 * min_rtt without loss, the detector re-arms.
        step_round(&mut sim, &mut t, 45);
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Watching));
    }

    /// Lifting a cut that did not drain the queue restores the verified cut under it, rather than
    /// the stale estimate from before both.
    #[test]
    fn rtt_step_down_lifts_to_the_verified_cut() {
        let mut sim = cruising_kbr(Config::kbr(), 40);
        let verified = 100_000.0;
        sim.bbr.bw_delay = verified;
        sim.bbr.bound_bw_for_model();
        let mut t = 0;
        step_round(&mut sim, &mut t, 40);
        step_round(&mut sim, &mut t, 120);
        assert!(sim.bbr.bw_delay < verified, "a second cut");
        step_round(&mut sim, &mut t, 120);
        step_round(&mut sim, &mut t, 120);
        assert!(matches!(step_down_phase(&sim), StepDownPhase::StandingDown));
        assert_eq!(sim.bbr.bw_delay, verified);
    }

    /// Lifting a cut restores what the path sustained before it, not the burst its own bound may
    /// hold, and nothing delivered during the cut counts toward raising that.
    #[test]
    fn rtt_step_down_lifts_to_what_was_sustained() {
        let mut sim = cruising_kbr(Config::kbr(), 40);
        sim.bbr.bw_delay = 100_000.0;
        sim.bbr.bound_bw_for_model();
        let mut t = 0;
        step_round(&mut sim, &mut t, 40);
        let sustained = 80_000.0;
        sim.bbr.sustained.as_mut().expect("armed").bw_delay = sustained;
        for _ in 0..3 {
            step_round(&mut sim, &mut t, 120);
        }
        assert!(matches!(step_down_phase(&sim), StepDownPhase::StandingDown));
        let lifted = sim.bbr.sustained.expect("armed");
        assert_eq!(lifted.bw_delay, sustained);
        assert!(
            lifted.bw_delay_run.base >= sustained,
            "still weighed against the cut: {} B/s",
            lifted.bw_delay_run.base
        );
    }

    /// A cut whose next full round drains below 0.9x the pre-cut floor stays in place.
    #[test]
    fn rtt_step_down_keeps_a_cut_that_drains() {
        let (mut sim, mut t) = cut_kbr(Config::kbr());
        step_round(&mut sim, &mut t, 120);
        step_round(&mut sim, &mut t, 100);
        assert!(sim.bbr.bw_delay.is_finite());
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Watching));
    }

    /// A cleared queue can deliver slightly more than the trigger round without recovering
    /// the old path capacity. Only probing should raise the confirmed bound.
    #[test]
    fn rtt_step_down_keeps_a_cut_when_the_queue_clears() {
        let (mut sim, mut t) = cut_kbr(Config::kbr());
        let bound = sim.bbr.bw_delay;
        step_round(&mut sim, &mut t, 120);
        let round = StepDownRound {
            min_rtt: Some(Duration::from_millis(40)),
            max_bw: (bound / DELAY_BETA).next_up(),
            ..Default::default()
        };
        let phase = step_down_phase(&sim);
        let (now, rs) = (sim.at(t), sim.bbr.rs.unwrap());
        let phase = sim.bbr.step_down_round(phase, round, now, rs);
        assert!(matches!(phase, StepDownPhase::Watching));
        assert_eq!(sim.bbr.bw_delay, bound);
    }

    /// An ACK for a packet sent before the cut, here one whose RTT dipped, never verifies it: the
    /// detector waits out that round and judges the next, all sent after the cut.
    #[test]
    fn rtt_step_down_ignores_pre_cut_samples() {
        let mut sim = cruising_kbr(Config::kbr(), 40);
        let mut t = 0;
        step_round(&mut sim, &mut t, 40);
        sim.send(t, 1);
        sim.send(t + 40 * MS, 1);
        t += 120 * MS;
        sim.ack(t, [sim.pn - 2], false);
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Cut { .. }));
        // Sent before the cut, it saw only 80ms.
        sim.ack(t, [sim.pn - 1], false);
        step_round(&mut sim, &mut t, 120);
        assert!(matches!(
            step_down_phase(&sim),
            StepDownPhase::Verifying { .. }
        ));
        step_round(&mut sim, &mut t, 120);
        assert!(sim.bbr.bw_delay.is_infinite(), "bw_delay must be lifted");
        assert!(matches!(step_down_phase(&sim), StepDownPhase::StandingDown));
    }

    /// After a cut, ProbeBW_DOWN drains to the BDP at the cut rate, not the stale max_bw's: a
    /// queue of half the old BDP is still far more than the path now carries in a round trip.
    #[test]
    fn rtt_step_down_drains_down_to_the_cut_rate() {
        let (mut sim, _) = cut_kbr(Config::kbr());
        assert_eq!(
            sim.bbr.max_bw, 500_000.0,
            "max_bw stays stale until its filter ages"
        );
        sim.bbr.state = BbrState::ProbeBw(ProbeBwSubstate::Down);
        let (max_bw, bw_delay) = (sim.bbr.max_bw, sim.bbr.bw_delay);
        let stale_bdp = sim.bbr.get_inflight(max_bw, 1.0);
        let cut_bdp = sim.bbr.get_inflight(bw_delay, 1.0);
        assert!(cut_bdp < stale_bdp / 2, "cut {cut_bdp}, stale {stale_bdp}");

        sim.bbr.inflight = stale_bdp / 2;
        assert!(!sim.bbr.maybe_update_budget_and_time_to_cruise());
        sim.bbr.inflight = cut_bdp;
        assert!(sim.bbr.maybe_update_budget_and_time_to_cruise());
    }

    /// A loss under a standing queue stands the detector down and lifts the cut, even when the
    /// ACK that reveals it also ends BBR's loss round and with it `loss_in_round`.
    #[test]
    fn rtt_step_down_stands_down_on_a_loss_that_ends_its_round() {
        let (mut sim, mut t) = cut_kbr(Config::kbr());
        sim.send(t, 2);
        // Declared lost before the ACK, so the ACK's sample ends the loss round it opened.
        sim.lose(t + 50 * MS, sim.pn - 2);
        t += 100 * MS;
        sim.ack(t, [sim.pn - 1], false);
        assert!(sim.bbr.bw_delay.is_infinite(), "bw_delay must be lifted");
        assert!(matches!(step_down_phase(&sim), StepDownPhase::StandingDown));
    }

    /// A loss under the queue after a cut was verified stands the detector down but keeps the
    /// cut, which only a probe raises.
    #[test]
    fn rtt_step_down_keeps_a_verified_cut_on_loss() {
        let (mut sim, mut t) = cut_kbr(Config::kbr());
        step_round(&mut sim, &mut t, 120);
        step_round(&mut sim, &mut t, 100);
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Watching));
        sim.send(t, 2);
        sim.lose(t + 50 * MS, sim.pn - 2);
        t += 100 * MS;
        sim.ack(t, [sim.pn - 1], false);
        assert!(matches!(step_down_phase(&sim), StepDownPhase::StandingDown));
        assert!(sim.bbr.bw_delay.is_finite(), "a verified cut must stay");
    }

    /// A probe during the verification round ends the trial without a verdict, keeping the cut.
    #[test]
    fn rtt_step_down_keeps_a_cut_a_probe_interrupts() {
        let (mut sim, mut t) = cut_kbr(Config::kbr());
        step_round(&mut sim, &mut t, 120);
        assert!(matches!(
            step_down_phase(&sim),
            StepDownPhase::Verifying { .. }
        ));
        sim.bbr.state = BbrState::ProbeBw(ProbeBwSubstate::Up);
        step_round(&mut sim, &mut t, 120);
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Watching));
        assert!(
            sim.bbr.bw_delay.is_finite(),
            "an interrupted trial keeps its cut"
        );
    }

    /// A round that ran in ProbeBW_UP never counts toward a cut, even when its last ACK ends the
    /// probe.
    #[test]
    fn rtt_step_down_skips_a_probing_round() {
        let mut sim = cruising_kbr(Config::kbr(), 40);
        let mut t = 0;
        sim.bbr.state = BbrState::ProbeBw(ProbeBwSubstate::Up);
        step_round(&mut sim, &mut t, 120);
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Watching));
        // The probe ran too high, so the round's last ACK ends it.
        sim.bbr.prev_probe_too_high = true;
        sim.bbr.inflight_longterm = 0;
        step_round(&mut sim, &mut t, 120);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        assert!(sim.bbr.bw_delay.is_infinite());
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Watching));

        // The first ProbeBW_DOWN round still carries the tail of the 1.25x UP probe. Its
        // standing queue is probe-created feedback and must not count as a capacity drop.
        step_round(&mut sim, &mut t, 120);
        assert!(sim.bbr.bw_delay.is_infinite());
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Watching));
    }

    /// Receive timestamps arriving while a cut awaits verification hand `bw_delay` to the delay
    /// bound: the RTT detector retires and lifts the cut it can no longer verify.
    #[test]
    fn rtt_step_down_hands_off_to_receive_timestamps() {
        let mut config = Config::kbr();
        config.delay_bound(true);
        let (mut sim, t) = cut_kbr(config);
        sim.send(t, 1);
        let now = sim.at(t + 120 * MS);
        let pn = sim.pn - 1;
        sim.flight.pop_front();
        sim.inflight -= sim.mss;
        let received = Some(Duration::from_nanos(t + 60 * MS));
        sim.bbr.ack_received(now, sim.at(t), sim.mss, pn, received);
        sim.bbr.end_acks(now, sim.inflight, false);
        assert!(sim.bbr.rtt_step_down.is_none());
        assert!(
            sim.bbr.bw_delay.is_infinite(),
            "an unverified cut must be lifted"
        );
    }

    /// Plays 30fps media at `rate` bytes per second from `sim.now_ns` until `until_ns`, paced and
    /// windowed as the transport sends it, over a path of `sim`'s bottleneck and propagation. The
    /// receiver acknowledges every other packet, or a lone one after 25ms, as Chrome does without
    /// receive timestamps. Between frames the transport reports the application ran dry. Returns
    /// when `done` first held.
    fn play(
        sim: &mut Sim,
        rate: u64,
        until_ns: u64,
        mut done: impl FnMut(&Bbr3) -> bool,
    ) -> Option<u64> {
        const FRAME: u64 = 33 * MS;
        let mut next_frame = sim.now_ns;
        let mut backlog = 0;
        while sim.now_ns < until_ns {
            let sendable = backlog >= sim.mss && sim.inflight + sim.mss <= sim.bbr.window();
            // An ACK leaves once two packets arrived, or 25ms after a lone one.
            let ack = sim.flight.front().map(|first| match sim.flight.get(1) {
                Some(second) if second.recv_ns < first.recv_ns + 25 * MS => (second.ack_ns, 2),
                _ => (first.ack_ns + 25 * MS, 1),
            });
            let send = sendable.then(|| sim.next_send_ns.max(sim.now_ns));
            let now_ns = [Some(next_frame), send, ack.map(|(at, _)| at)]
                .into_iter()
                .flatten()
                .min()
                .unwrap()
                .max(sim.now_ns);
            sim.now_ns = now_ns;
            if next_frame <= now_ns {
                backlog += rate * FRAME / 1_000_000_000;
                next_frame += FRAME;
            } else if let Some((at, count)) = ack
                && at <= now_ns
            {
                let first = sim.flight.front().unwrap().pn;
                let idle = backlog < sim.mss;
                sim.ack(now_ns, first..first + count, idle);
                if done(&sim.bbr) {
                    return Some(now_ns);
                }
            } else {
                let arrival = now_ns + sim.fwd_ns;
                sim.btl_free_ns = sim.btl_free_ns.max(arrival) + sim.btl_service_ns;
                sim.send(now_ns, 1);
                let (recv, ret) = (sim.btl_free_ns, sim.ret_ns);
                let packet = sim.flight.back_mut().unwrap();
                packet.recv_ns = recv;
                packet.ack_ns = recv + ret;
                backlog -= sim.mss;
                sim.next_send_ns =
                    now_ns + (sim.mss as f64 / sim.bbr.pacing_rate.max(1.0) * 1e9) as u64;
            }
            if backlog < sim.mss {
                sim.starve();
            } else if sim.inflight + sim.mss > sim.bbr.window() {
                sim.bbr.on_cwnd_limited();
            }
        }
        None
    }

    /// A KBR viewer whose 1.3 Mbit/s of media sits application-limited on a 4 Mbit/s, 20ms path,
    /// as a Chrome WebTransport session does: in ProbeBW_UP if a backlog `filled` the path first,
    /// else still in Startup.
    fn watching_viewer(filled: bool) -> Sim {
        const SEC: u64 = 1_000_000_000;
        let mut sim = Sim::new(Config::kbr(), 1200, 500_000.0, 20 * MS);
        if filled {
            run_until(&mut sim, 2 * SEC);
        }
        play(&mut sim, MEDIA, 20 * SEC, |_| false);
        let state = match filled {
            true => BbrState::ProbeBw(ProbeBwSubstate::Up),
            false => BbrState::Startup,
        };
        assert_eq!(sim.bbr.state, state);
        assert!(sim.bbr.metrics().bandwidth_estimate.unwrap() > MEDIA);
        sim
    }

    /// 1.3 Mbit/s of audio and 480p video
    const MEDIA: u64 = 162_500;

    /// The path under a viewer drops from 4 Mbit/s to 450 kbit/s. The estimate must follow from
    /// the first round the slower path shapes, not wait out the application-limited Startup or
    /// ProbeBW_UP the viewer sits in, the rounds that end it, and the estimate's window.
    #[test]
    fn rtt_step_down_cuts_an_app_limited_flow() {
        const LOW: u64 = 56_250;
        for filled in [true, false] {
            let mut sim = watching_viewer(filled);
            let start = sim.now_ns;
            sim.set_bw(LOW as f64);
            let cut = play(&mut sim, MEDIA, start + 6000 * MS, |bbr| {
                bbr.metrics().bandwidth_estimate.unwrap() <= LOW
            });
            let took = cut.expect("the estimate never fell") - start;
            assert!(
                took < 1000 * MS,
                "filled {filled}: the estimate fell after {}ms",
                took / MS
            );

            // The media steps down with it, and the queue drains, so the cut stands.
            play(&mut sim, LOW / 2, start + 3000 * MS, |_| false);
            let phase = step_down_phase(&sim);
            assert!(!matches!(phase, StepDownPhase::StandingDown), "{filled}");
            assert!(sim.bbr.metrics().bandwidth_estimate.unwrap() < 2 * LOW);
        }
    }

    /// Startup never slows for a cut, so its standing queue is no verdict on one. Media that keeps
    /// outrunning the slowed path ends Startup, and the estimate must stay down through that.
    #[test]
    fn rtt_step_down_holds_a_startup_cut() {
        const LOW: u64 = 56_250;
        let mut sim = watching_viewer(false);
        sim.set_bw(LOW as f64);
        let start = sim.now_ns;
        play(&mut sim, MEDIA, start + 6000 * MS, |bbr| {
            bbr.bw_delay.is_finite()
        })
        .expect("no cut");
        assert_eq!(sim.bbr.state, BbrState::Startup);
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Watching));

        let rose = play(&mut sim, MEDIA, start + 6000 * MS, |bbr| {
            bbr.metrics().bandwidth_estimate.unwrap() > 2 * LOW
        });
        assert_eq!(rose, None, "{:?}", sim.bbr.state);
        assert!(matches!(sim.bbr.state, BbrState::ProbeBw(_)));
    }

    /// A queue that outlasts Drain is not the flow's own, so a cut Startup left lifts.
    #[test]
    fn rtt_step_down_lifts_a_startup_cut_that_drains_nothing() {
        let mut sim = watching_viewer(false);
        sim.set_bw(56_250.0);
        let until = sim.now_ns + 6000 * MS;
        play(&mut sim, MEDIA, until, |bbr| bbr.state == BbrState::Drain).expect("no Drain");
        assert!(sim.bbr.bw_delay.is_finite());

        // As a rival filling the queue would hold it
        sim.ret_ns += 600 * MS;
        let lifted = play(&mut sim, MEDIA, until + 6000 * MS, |bbr| {
            bbr.bw_delay.is_infinite()
        });
        assert!(lifted.is_some(), "{:?}", sim.bbr.rtt_step_down);
        assert!(matches!(step_down_phase(&sim), StepDownPhase::StandingDown));
    }

    /// A route change that triples a viewer's RTT delivers its media as fast as it is sent, so it
    /// must not read as a capacity drop, though the media's own rate is far below the estimate.
    #[test]
    fn rtt_step_down_ignores_an_app_limited_rtt_step() {
        for filled in [true, false] {
            let mut sim = watching_viewer(filled);
            let start = sim.now_ns;
            sim.ret_ns += 40 * MS;
            let cut = play(&mut sim, MEDIA, start + 5000 * MS, |bbr| {
                bbr.bw_delay.is_finite()
            });
            assert_eq!(cut, None, "filled {filled}: {:?}", sim.bbr.rtt_step_down);
        }
    }

    /// Low-RTT paths where the round floor exceeds 2x `min_rtt` but stays below
    /// `STEP_DOWN_MIN_QUEUE` (e.g. 5ms LAN with 10ms jitter) never trip the detector.
    #[test]
    fn rtt_step_down_ignores_low_rtt_jitter() {
        let mut sim = cruising_kbr(Config::kbr(), 5);
        let mut t = 0;
        for _ in 0..4 {
            // 15ms = 3x min_rtt, but the queue is only 10ms, under the 20ms floor.
            step_round(&mut sim, &mut t, 15);
        }
        assert!(sim.bbr.bw_delay.is_infinite());
        assert!(matches!(step_down_phase(&sim), StepDownPhase::Watching));
    }

    /// Queue growth read on a round that measured no rate leaves the delay bound alone, rather
    /// than bounding BBR.bw, and with it pacing, at zero.
    #[test]
    fn delay_bound_ignores_a_zero_rate() {
        let mut sim = scripted();
        sim.send(0, 1);
        sim.ack(10 * MS, [0], false);
        // A sample that measured no rate
        sim.bbr.rs.as_mut().unwrap().delivery_rate = 0.0;

        sim.bbr.state = BbrState::ProbeBw(ProbeBwSubstate::Down);
        sim.bbr.bw_latest = 0.0;
        let now = sim.at(10 * MS);
        sim.bbr.bound_queue_growth(now);
        assert_eq!(sim.bbr.bw_delay, f64::INFINITY);
        assert_eq!(sim.bbr.delay_round_delivered, 0);
    }

    /// The bandwidth estimate reports the loss and delay bounds when they are below `max_bw`, so
    /// a bandwidth follower slows with them, and returns to `max_bw` once a probe lifts them
    #[test]
    fn bounds_cap_the_bandwidth_estimate() {
        let mut sim = scripted();
        sim.bbr.max_bw = 1_000_000.0;
        sim.bbr.aged_bw_filter.update(1_000_000.0);
        assert_eq!(sim.bbr.metrics().bandwidth_estimate, Some(1_000_000));
        sim.bbr.bw_delay = 400_000.0;
        assert_eq!(sim.bbr.metrics().bandwidth_estimate, Some(400_000));
        sim.bbr.bw_delay = 2_000_000.0;
        assert_eq!(sim.bbr.metrics().bandwidth_estimate, Some(1_000_000));
        sim.bbr.bw_shortterm = 700_000.0;
        assert_eq!(sim.bbr.metrics().bandwidth_estimate, Some(700_000));
        // Read between ACKs, before `bound_bw_for_model` folds the reset into BBR.bw
        sim.bbr.reset_short_term_model();
        assert_eq!(sim.bbr.metrics().bandwidth_estimate, Some(1_000_000));
    }

    /// The delay bound reads only receive timestamps: without them it changes nothing
    #[test]
    fn delay_bound_without_timestamps_is_bbr3() {
        const SEC: u64 = 1_000_000_000;
        let mut control = timestamped(false);
        let mut bound = timestamped(true);
        bound.timestamps = false;
        for sim in [&mut control, &mut bound] {
            run_until(sim, 3 * SEC);
            sim.btl_service_ns *= 4;
            run_until(sim, 6 * SEC);
        }
        assert_eq!(control.queues, bound.queues);
        assert_eq!(control.bbr.window(), bound.bbr.window());
    }

    /// Each idle ACK can pass the old application-limited marker while reporting that the
    /// sender is still idle. The next keepalive must keep its application-limited label.
    #[test]
    fn idle_keepalives_remain_application_limited() {
        let mut sim = scripted();
        sim.bbr.on_app_limited(0);
        for i in 0..10 {
            let now = i * 1000 * MS;
            let pn = sim.pn;
            sim.send(now, 1);
            sim.ack(now + 10 * MS, [pn], true);
            assert!(
                sim.bbr.rs.unwrap().is_app_limited,
                "keepalive {i} lost its label"
            );
        }
    }

    #[test]
    fn recovery_exit_restores_the_saved_window() {
        let mut sim = probing_up();
        sim.lose(15 * MS, 10);
        assert_eq!(sim.bbr.prior_cwnd, 20_000);
        let now = sim.at(16 * MS);
        sim.bbr.on_loss(Loss {
            now,
            packets: &[],
            in_flight: sim.inflight,
            persistent: true,
        });
        assert_eq!(sim.bbr.cwnd, sim.bbr.min_pipe_cwnd);
        sim.bbr.inflight_longterm = 100_000;
        sim.bbr.inflight_shortterm = 100_000;
        sim.send(16 * MS, 1);
        sim.ack(26 * MS, [sim.pn - 1], false);
        assert!(!sim.bbr.in_recovery);
        assert!(
            sim.bbr.cwnd >= 20_000,
            "recovery lost its saved window: {}",
            sim.bbr.cwnd
        );
    }

    #[test]
    fn precautionary_probe_restarts_on_clean_feedback() {
        let mut sim = probing_up();
        sim.lose(15 * MS, 10);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        let risky_inflight = sim.bbr.inflight_longterm;
        sim.ack(20 * MS, 11..20, false);
        let wait_ns = sim.bbr.bw_probe_wait.as_nanos() as u64 + 30 * MS;
        sim.bbr.min_rtt_stamp = Some(sim.at(wait_ns));
        sim.round(wait_ns, 5, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Refill));
        sim.round(wait_ns + 10 * MS, 5, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Up));
        let t_probe = wait_ns + 20 * MS;
        let first = sim.pn;
        sim.send(t_probe, risky_inflight.div_ceil(sim.mss));
        sim.ack(t_probe + 10 * MS, first..first + 1, false);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        assert_eq!(sim.bbr.inflight_longterm, risky_inflight);
        sim.ack(t_probe + 12 * MS, first + 1..sim.pn, false);
        sim.round(t_probe + 15 * MS, 5, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Refill));
        sim.round(t_probe + 25 * MS, 5, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Up));
    }

    /// A loss in a precautionary stop's feedback round, later declared spurious, still lets the
    /// clean feedback start the next refill early.
    #[test]
    fn spurious_loss_keeps_the_precautionary_refill() {
        let mut sim = probing_up();
        sim.lose(15 * MS, 10);
        let risky_inflight = sim.bbr.inflight_longterm;
        sim.ack(20 * MS, 11..20, false);
        let wait_ns = sim.bbr.bw_probe_wait.as_nanos() as u64 + 30 * MS;
        sim.bbr.min_rtt_stamp = Some(sim.at(wait_ns));
        sim.round(wait_ns, 5, 10 * MS);
        sim.round(wait_ns + 10 * MS, 5, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Up));
        let t_probe = wait_ns + 20 * MS;
        let first = sim.pn;
        sim.send(t_probe, risky_inflight.div_ceil(sim.mss));
        sim.ack(t_probe + 10 * MS, first..first + 1, false);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        assert!(sim.bbr.prev_probe_precautionary);

        sim.lose(t_probe + 11 * MS, first + 1);
        assert!(
            !sim.bbr.prev_probe_precautionary,
            "the loss reads as too high"
        );
        sim.bbr.on_spurious_loss();
        assert!(sim.bbr.prev_probe_precautionary);
        assert!(!sim.bbr.prev_probe_too_high);

        sim.ack(t_probe + 12 * MS, first + 2..sim.pn, false);
        sim.round(t_probe + 15 * MS, 5, 10 * MS);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Refill));
    }

    /// When earlier losses in the flight already exceeded `LOSS_THRESH`, `inflight_at_loss` clamps
    /// `lost_prefix` at zero as Linux's `bbr_inflight_hi_from_lost_skb` does, returning
    /// `inflight_prev` rather than pulling `inflight_longterm` below it (or to zero).
    #[test]
    fn inflight_at_loss_clamps_negative_prefix_at_zero() {
        let mss = 1200u64;
        // 4 prior lost packets (4800 B) out of 24000 B prior inflight (20% >> 2% threshold).
        // Without the zero clamp, lost_prefix = (0.02*24000 - 4800)/0.98 = -4408, yielding 19591.
        let sample = Sample {
            delivery_rate: 0.0,
            is_app_limited: false,
            delivered: 0,
            prior_delivered: 0,
            rtt: Duration::ZERO,
            tx_in_flight: 25_200,
            lost: 6_000,
        };
        assert_eq!(Bbr3::inflight_at_loss(sample, mss), 24_000);

        // Extreme burst where lost_prev == inflight_prev must still return inflight_prev, not 0.
        let extreme = Sample {
            tx_in_flight: 25_200,
            lost: 25_200,
            ..sample
        };
        assert_eq!(Bbr3::inflight_at_loss(extreme, mss), 24_000);

        // When prior losses are below the threshold, the positive prefix still interpolates.
        let below = Sample {
            tx_in_flight: 101_200,
            lost: 2_400, // lost_prev = 1200 < 0.02 * 100_000 = 2000
            ..sample
        };
        let expected_prefix = (LOSS_THRESH * 100_000.0 - 1_200.0) / (1.0 - LOSS_THRESH);
        assert_eq!(
            Bbr3::inflight_at_loss(below, mss),
            (100_000.0 + expected_prefix) as u64
        );
    }
}

#[cfg(kani)]
mod proofs;
