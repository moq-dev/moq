use super::*;

/// A probe's ACK declares persistent congestion. The first data sent at that same instant
/// ends the loss round on delivery, but only a later send can end recovery.
#[test]
fn persistent_congestion_cuts_the_saved_window_once() {
    let Sim { base, mut bbr, .. } = cruising_kbr(Config::default(), 40);
    let at = |ms: u64| base.saturating_add(Duration::from_millis(ms));
    let before = bbr.window();
    bbr.send(at(0), 1200, 0);
    bbr.send(at(500), 1200, 1);
    bbr.send(at(1000), 30, 2);
    let lost = [0, 1].map(|pn| {
        let p = bbr.sent.remove(&pn).unwrap();
        Lost::new(p.sent, p.bytes, p.packet)
    });
    bbr.on_loss(Loss {
        now: at(1040),
        packets: &lost,
        in_flight: 0,
        persistent: true,
    });
    assert_eq!(bbr.window(), bbr.min_pipe_cwnd);
    bbr.ack(at(1040), at(1000), 30, 2);
    bbr.end_acks(at(1040), 0, false);
    bbr.send(at(1040), 1200, 3);
    bbr.send(at(1041), 1200, 4);
    bbr.ack(at(1080), at(1040), 1200, 3);
    bbr.end_acks(at(1080), 1200, false);
    assert!(bbr.in_recovery);
    bbr.ack(at(1081), at(1041), 1200, 4);
    bbr.end_acks(at(1081), 0, false);
    assert!(!bbr.in_recovery);
    assert_eq!(bbr.window(), (before as f64 * BETA) as u64);
}

/// The first loss ends Up and clears the probe's congestion signals. Only a later loss
/// in the same batch opens a round that can cut the short-term bound.
#[test]
fn persistent_congestion_at_probe_exit() {
    for (count, ends_on_probe) in [(1, true), (2, false)] {
        let mut sim = cruising_kbr(Config::default(), 40);
        sim.bbr.start_probe_bw_up();
        sim.bbr.check_probe_loss = true;
        let before = sim.bbr.window();
        sim.send(0, count);
        let lost: Vec<_> = sim
            .flight
            .drain(..)
            .map(|packet| {
                let p = sim.bbr.sent.remove(&packet.pn).unwrap();
                Lost::new(p.sent, p.bytes, p.packet)
            })
            .collect();
        sim.inflight = 0;
        let now = sim.at(1000 * MS);
        sim.bbr.on_loss(Loss {
            now,
            packets: &lost,
            in_flight: 0,
            persistent: true,
        });
        assert_eq!(sim.bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Down));
        assert_eq!(sim.bbr.window(), sim.bbr.min_pipe_cwnd);
        assert_eq!(sim.bbr.loss_in_round, !ends_on_probe);
        assert_eq!(
            sim.bbr.inflight_shortterm,
            if ends_on_probe { u64::MAX } else { before }
        );

        let mut t = 1000 * MS;
        for _ in 0..2 {
            step_round(&mut sim, &mut t, 40);
            let cut = (before as f64 * BETA) as u64;
            assert_eq!(
                sim.bbr.inflight_shortterm,
                if ends_on_probe { u64::MAX } else { cut }
            );
        }
    }
}
