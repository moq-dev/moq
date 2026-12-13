use super::*;

/// Two non-growing rounds stop an active forward-delay probe. A peer that
/// sends no timestamps keeps the draft's three rounds.
#[test]
fn flat_probe() {
    for (timestamps, rounds) in [(true, 2), (false, 3)] {
        let mut sim = cruising_kbr(Config::kbr(), 40);
        sim.timestamps = timestamps;
        sim.round(0, 10, 40 * MS);
        sim.bbr.start_probe_bw_up();
        for round in 1..=rounds {
            assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Up));
            sim.round(round * 40 * MS, 10, 40 * MS);
        }
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
    }
}

/// A drop to 300 KB/s leaves one 12 KB BDP on this 40 ms path. Drain to
/// that BDP before cruising at the measured rate, without a permanent cut.
#[test]
fn temporary_drain() {
    let mut sim = cruising_kbr(Config::kbr(), 40);
    sim.timestamps = true;
    sim.round(0, 10, 40 * MS);
    let now = sim.at(40 * MS);
    sim.bbr.bound_queue_growth(now);
    assert_eq!(sim.bbr.bw, 300_000.0);
    assert_eq!(sim.bbr.pacing_gain, DELAY_BETA);
    sim.send(40 * MS, 20);
    sim.ack(80 * MS, 10..15, false);
    assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
    sim.ack(80 * MS, 15..20, false);
    assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Cruise));
    assert_eq!(sim.bbr.pacing_gain, DEFAULT_PACING_GAIN);
    assert_eq!(sim.bbr.bw, 300_000.0);
}

/// A cruising KBR `Sim` on a 40ms path, its receive timestamps active, whose estimate the
/// probe found with `bw_delay` bounding it below 500 KB/s.
fn bounded_kbr(bw_delay: f64) -> Sim {
    let mut sim = cruising_kbr(Config::kbr(), 40);
    sim.timestamps = true;
    sim.round(0, 10, 40 * MS);
    sim.bbr.bw_delay = bw_delay;
    sim.bbr.bound_bw_for_model();
    sim
}

/// Opens a ProbeBW_UP for the application-limited sender at `at_ms`, and fills it.
fn filled_up(sim: &mut Sim, at_ms: u64) {
    sim.bbr.start_probe_bw_up();
    let at = sim.at(at_ms * MS);
    sim.bbr.maybe_fill_probe_bw_up(at);
    sim.fill_probe();
    assert_eq!(sim.bbr.bw_probe_fill, ProbeFill::Filled);
}

/// A filled probe that raised the estimate by the full-bandwidth growth lets the next
/// ProbeBW_UP fill at once; one that raised less waits out `bw_probe_wait`.
#[test]
fn productive_probe_fills_the_next_at_once() {
    for (raised, next) in [(1.25, true), (1.2, false)] {
        let mut sim = bounded_kbr(400_000.0);
        filled_up(&mut sim, 100);
        sim.bbr.bw_delay = raised * 400_000.0;
        let now = sim.at(200 * MS);
        sim.bbr.start_probe_bw_down(now);
        sim.bbr.bw_probe_fill = ProbeFill::Closed;
        sim.bbr.start_probe_bw_up();
        let now = sim.at(1100 * MS);
        sim.bbr.maybe_fill_probe_bw_up(now);
        assert_eq!(sim.bbr.probe_inflight().is_some(), next, "raised {raised}x");
    }
}

/// Queue growth with an application-limited sample stops the probe and drains, but bounds
/// nothing: the sample measured the application, as the 300 KB/s of `temporary_drain` measured
/// the path.
#[test]
fn app_limited_growth_bounds_nothing() {
    let mut sim = cruising_kbr(Config::kbr(), 40);
    sim.timestamps = true;
    sim.starve();
    sim.round(0, 10, 40 * MS);
    assert!(sim.bbr.rs.is_some_and(|rs| rs.is_app_limited));
    let now = sim.at(40 * MS);
    sim.bbr.bound_queue_growth(now);
    assert_eq!(sim.bbr.bw, 500_000.0);
    assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
    assert_eq!(sim.bbr.pacing_gain, DELAY_BETA);
}

/// An application-limited sample above `bw_delay` in ProbeBW_UP raises it, as one above BBR.max_bw
/// raises that.
#[test]
fn app_limited_sample_raises_the_bound() {
    let mut sim = bounded_kbr(200_000.0);
    sim.bbr.start_probe_bw_up();
    sim.starve();
    sim.round(40 * MS, 10, 40 * MS);
    assert!(sim.bbr.rs.is_some_and(|rs| rs.is_app_limited));
    assert_eq!(sim.bbr.bw_delay, 300_000.0);
}

/// The duplicates a filled probe sent last, acknowledged once it reached its plateau, raise
/// `bw_delay`. Those of an unfilled probe, or of one queue growth ended, do not.
#[test]
fn filled_probe_raises_the_bound_after_it_ends() {
    for (filled, plateau, raised) in [
        (true, true, true),
        (false, true, false),
        (true, false, false),
    ] {
        let mut sim = bounded_kbr(200_000.0);
        if filled {
            filled_up(&mut sim, 40);
        } else {
            sim.bbr.start_probe_bw_up();
        }
        let first = sim.pn;
        sim.send(40 * MS, 11);
        let now = sim.at(80 * MS);
        if plateau {
            sim.bbr.full_bw_now = true;
        } else {
            sim.bbr.bound_queue_growth(now);
        }
        sim.ack(80 * MS, [first], false);
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        assert_eq!(sim.bbr.bw_delay, 200_000.0);
        sim.ack(81 * MS, first + 1..sim.pn, false);
        assert_eq!(
            sim.bbr.bw_delay > 200_000.0,
            raised,
            "filled {filled}, plateau {plateau}"
        );
    }
}
