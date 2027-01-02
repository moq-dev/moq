use super::*;

#[kani::proof]
fn congestion_signals() {
    let now = Instant::ZERO;
    let mut bbr = Bbr3::new(
        Arc::new(Config::kbr()),
        Init::new(now, 1200, Duration::ZERO),
    );
    let startup: bool = kani::any();
    if !startup {
        bbr.enter_drain();
    }
    bbr.delivered = kani::any();
    bbr.loss_events_in_round = kani::any();
    // A mark that ends Startup is consumed by the transition to Drain.
    // A mark during Drain stays with the round. Neither counts as loss.
    let losses = if startup { 0 } else { bbr.loss_events_in_round };
    bbr.handle_ce(now, now);
    assert!(bbr.pacing_rate > 0.0);
    assert_eq!(bbr.state, BbrState::Drain);
    assert!(bbr.ce_in_recovery);
    assert_eq!(bbr.ce_in_round, !startup);
    assert_eq!(bbr.loss_events_in_round, losses);
    assert!(bbr.cwnd >= bbr.min_pipe_cwnd);
    let start = bbr.delivered;
    bbr.delivered = kani::any();
    kani::assume(bbr.delivered >= start);
    bbr.handle_ce(now, now);
    assert_eq!(bbr.ce_in_round, !startup);
    assert_eq!(bbr.loss_round_delivered, start);
    bbr.process_lost_packet(&Lost::new(now, 1200, Packet::default()), now, 1200, false);
    assert!(bbr.loss_in_round);
    assert_eq!(
        bbr.loss_round_delivered,
        if startup { bbr.delivered } else { start }
    );
    assert_eq!(bbr.loss_events_in_round, losses.saturating_add(1));
    assert!(bbr.rtt_step_down.as_ref().unwrap().round.loss);
}

// An application-limited loss can leave the model alone only on a recently sampled,
// uncongested flight. Neither a prior congestion signal nor CE can be cancelled by it.
#[kani::proof]
fn media_loss() {
    let now = Instant::ZERO;
    let mut bbr = Bbr3::new(
        Arc::new(Config::kbr()),
        Init::new(now, 1200, Duration::ZERO),
    );
    let probing: bool = kani::any();
    let marked: bool = kani::any();
    let persistent: bool = kani::any();
    // A 20-packet flight can replace four lost packets at 1.25x, but not five.
    let burst: bool = kani::any();
    let entire: bool = kani::any();
    let queued: bool = kani::any();
    let standing: bool = kani::any();
    let inflated_min: bool = kani::any();
    let sparse: bool = kani::any();
    let capped: bool = kani::any();
    let fresh: bool = kani::any();
    let limited: bool = kani::any();
    bbr.state = BbrState::ProbeBw(if probing {
        ProbeBwSubstate::Up
    } else {
        ProbeBwSubstate::Cruise
    });
    bbr.full_bw_reached = true;
    bbr.is_cwnd_limited = kani::any();
    bbr.cwnd_limited_this_round = kani::any();
    bbr.min_rtt = Duration::from_millis(120);
    bbr.max_bw = 1_000_000.0;
    bbr.bw_latest = 500_000.0;
    bbr.bw = 375_000.0;
    bbr.aged_bw_filter.update(bbr.bw);
    if capped {
        bbr.inflight_longterm = 24_000;
    }
    let packet = Packet {
        tx_in_flight: if entire { 1200 } else { 24_000 },
        is_app_limited: limited,
        ..Packet::default()
    };
    let mut rs = Sample::lost(packet, 0);
    rs.rtt = if queued {
        Duration::from_millis(161)
    } else {
        bbr.min_rtt + bbr.max_ack_delay
    };
    bbr.rs = Some(rs);
    if sparse {
        bbr.on_ack_frequency_update(u64::MAX, Duration::from_millis(125));
    }
    // The previous frame was ACKed just before transmission, or over a round ago.
    let sent = now.saturating_add(Duration::from_millis(if fresh { 13 } else { 121 }));
    let path = bbr.kbr.as_mut().unwrap();
    path.last_ack = Some(now);
    path.path_min_rtt = Some(if inflated_min {
        Duration::from_millis(80)
    } else {
        bbr.min_rtt
    });
    path.smoothed_rtt = if standing {
        Duration::from_millis(140)
    } else {
        bbr.min_rtt
    };
    let now = sent.saturating_add(rs.rtt);
    if marked {
        bbr.handle_ce(now, now);
    }
    let congested = persistent
        || entire
        || burst
        || queued
        || inflated_min
        || standing
        || sparse
        || capped
        || !fresh
        || !limited
        || bbr.is_cwnd_limited
        || bbr.cwnd_limited_this_round;
    bbr.process_lost_packet(
        &Lost::new(sent, 1200, packet),
        now,
        if entire {
            1200
        } else if burst {
            6000
        } else {
            4800
        },
        persistent,
    );
    assert_eq!(bbr.loss_in_round, congested);
    assert!(bbr.rtt_step_down.unwrap().round.loss);
    assert_eq!(bbr.probe_rtt_congested.is_some(), congested || marked);
    bbr.adapt_lower_bounds_from_congestion();
    let cut = !probing && (congested || marked);
    assert_eq!(bbr.bw_shortterm.is_finite(), cut);
    assert_eq!(bbr.inflight_shortterm != u64::MAX, cut);
    bbr.bound_bw_for_model();
    bbr.update_control_parameters(0);
    assert!(bbr.cwnd >= bbr.min_pipe_cwnd);
    assert!(bbr.pacing_rate.is_finite() && bbr.pacing_rate > 0.0);
}

// Before the first RTT, initial_cwnd is the input to the same quantization,
// growth and clipping path used after bandwidth estimation. Vary it over all
// possible BDPs, including those that leave no room for the ACK aggregation bonus.
#[kani::proof]
fn congestion_window() {
    let init = Init::new(Instant::ZERO, 1200, Duration::ZERO);
    let mut bbr = Bbr3::new(Arc::new(Config::default()), init);
    bbr.state = match kani::any::<u8>() {
        0 => BbrState::Startup,
        1 => BbrState::Drain,
        2 => BbrState::ProbeRtt,
        3 => BbrState::ProbeBw(ProbeBwSubstate::Down),
        4 => BbrState::ProbeBw(ProbeBwSubstate::Cruise),
        5 => BbrState::ProbeBw(ProbeBwSubstate::Refill),
        _ => BbrState::ProbeBw(ProbeBwSubstate::Up),
    };
    bbr.full_bw_reached = kani::any();
    bbr.cwnd = kani::any();
    bbr.initial_cwnd = kani::any();
    bbr.extra_acked = kani::any();
    bbr.delivered = kani::any();
    bbr.inflight_shortterm = kani::any();
    bbr.inflight_longterm = kani::any();
    bbr.probe_rtt_cwnd = kani::any();
    bbr.set_cwnd(kani::any());
    assert!(bbr.cwnd >= bbr.min_pipe_cwnd);
    assert!(bbr.cwnd <= bbr.inflight_shortterm.max(bbr.min_pipe_cwnd));
    assert!(!bbr.full_bw_reached || bbr.cwnd <= bbr.max_inflight);
}

// All three callers of start_probe_bw_refill converge here. Fill permission
// can change later in Up, after checking the wait and sending duplicates.
#[kani::proof]
fn fresh_probe_fill() {
    let now = Instant::ZERO;
    let mut bbr = Bbr3::new(
        Arc::new(Config::kbr()),
        Init::new(now, 1200, Duration::ZERO),
    );
    bbr.bw_probe_fill = match kani::any::<u8>() {
        0 => ProbeFill::Waiting,
        1 => ProbeFill::Available,
        _ => ProbeFill::Filling,
    };
    bbr.full_bw_reached = true;
    bbr.state = BbrState::ProbeBw(ProbeBwSubstate::Down);
    bbr.round_start = true;
    if kani::any() {
        bbr.undo_state = Some(BbrState::ProbeBw(ProbeBwSubstate::Up));
        bbr.on_spurious_loss();
    } else {
        bbr.is_bw_probe_stopping = true;
        bbr.prev_probe_precautionary = kani::any();
        // With no cycle stamp the ordinary time check also enters Refill.
        bbr.update_probe_bw_cycle_phase(0, now);
    }
    assert_eq!(bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Refill));
    assert_eq!(bbr.bw_probe_fill, ProbeFill::Waiting);
    bbr.round_start = true;
    bbr.update_probe_bw_cycle_phase(0, now);
    assert_eq!(bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Up));
    assert_eq!(bbr.bw_probe_fill, ProbeFill::Waiting);
}
