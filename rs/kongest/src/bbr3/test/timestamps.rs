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
