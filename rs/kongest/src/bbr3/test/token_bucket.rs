use super::*;

/// [`cruising_kbr`]'s estimate, in bytes per second
const HELD: u64 = 500_000;
/// The most a sample within the noise of that raises it to
const NOISE: u64 = (HELD as f64 * SAMPLE_NOISE) as u64;
const MSS: u64 = 1200;

/// A KBR `Sim` holding [`HELD`], probing in ProbeBW_UP as a transport with a target has it
fn probing() -> Sim {
    let mut sim = cruising_kbr(Config::kbr(), 2);
    sim.bbr.aged_bw_filter.update(HELD as f64);
    sim.bbr.start_probe_bw_up();
    sim.fill_probe();
    assert_eq!(estimate(&sim), HELD);
    sim
}

fn estimate(sim: &Sim) -> u64 {
    let metrics = sim.bbr.metrics();
    metrics.bandwidth_estimate.expect("measured")
}

/// Once a second, a bucket that refilled lets a whole flight through at line rate, from a packet
/// to 27, just under 32 KiB, for 2 ms round trips. Each round reads `burst / RTT`, up to 16 MB/s,
/// and none raises the estimate past a sample's noise, however often they repeat.
#[test]
fn refilled_bursts_never_raise_the_estimate() {
    for packets in [1, 2, 14, 27] {
        let mut sim = probing();
        for second in 0..30 {
            if sim.bbr.state != BbrState::ProbeBw(ProbeBwSubstate::Up) {
                sim.bbr.start_probe_bw_up();
            }
            sim.fill_probe();
            sim.round(second * 1_000 * MS, packets, 2 * MS);
            let estimate = estimate(&sim);
            assert!(
                estimate <= NOISE,
                "burst {second} of {packets} packets raised the estimate to {estimate} B/s"
            );
        }
    }
}

/// Rounds back to back at 1 MB/s outrun any burst within the allowance soon after they deliver
/// it, and the estimate follows to the path's rate without passing it.
#[test]
fn sustained_delivery_raises_the_estimate() {
    const RATE: u64 = 1_000_000;
    let mut sim = probing();
    let round = 10 * MSS * 1_000_000_000 / RATE;
    let mut raised = None;
    for n in 0..50 {
        sim.fill_probe();
        sim.round(n * round, 10, round);
        let estimate = estimate(&sim);
        assert!(estimate <= RATE, "{estimate} B/s passes the path");
        if estimate > NOISE {
            raised.get_or_insert((n + 1) * 10 * MSS);
        }
    }
    let raised = raised.expect("never raised");
    // At twice the estimate, half of what the path delivers is surplus.
    assert!(raised > BURST_ALLOWANCE, "raised after {raised} bytes");
    assert_eq!(estimate(&sim), RATE);
}
