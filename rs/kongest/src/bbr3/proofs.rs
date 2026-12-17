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
    bbr.note_loss();
    assert!(bbr.loss_in_round);
    assert_eq!(
        bbr.loss_round_delivered,
        if startup { bbr.delivered } else { start }
    );
    assert_eq!(bbr.loss_events_in_round, losses.saturating_add(1));
    assert!(bbr.rtt_step_down.as_ref().unwrap().round.loss);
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
