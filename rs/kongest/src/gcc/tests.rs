//! [`Gcc`] over the shared simulated link, through [`Controller`] alone.

use std::num::NonZeroU64;

use super::*;
use crate::sim::{Link, MSS, Path, Sim, Source, init, ms, secs};

/// 2 Mbit/s in bytes per second
const RATE: u64 = 250_000;

fn link() -> Link {
    Link {
        timestamps: true,
        buffer: ms(500),
        ..Link::new(RATE, ms(40))
    }
}

fn build(mtu: u16) -> Box<dyn Controller> {
    Arc::new(Config::default()).build(init(mtu))
}

fn sim(link: Link, source: Source) -> Sim {
    Sim::new(build(MSS as u16), link, source)
}

/// 1 Mbit/s of media on a link of 20 Mbit/s, filling the controller's probes or not
fn viewer(fill_probes: bool) -> Sim {
    let media = Source::Media {
        packets: 4,
        every: ms(38),
    };
    let fast = Link {
        rate: 10 * RATE,
        ..link()
    };
    let mut sim = sim(fast, media);
    sim.fill_probes = fill_probes;
    sim
}

/// A bulk upload fills each link while the delay-based estimate holds the queue short and stays
/// below the link's rate.
#[test]
fn settles() {
    let ack_gap = Some(ms(30));
    #[rustfmt::skip]
    let profiles = [
        ("steady", link(), 90, ms(30)),
        ("long", Link { rtt: ms(200), ..link() }, 90, ms(10)),
        ("fast", Link { rate: 10 * RATE, ..link() }, 90, ms(10)),
        ("slow", Link { rate: RATE / 5, ..link() }, 90, ms(40)),
        ("shallow", Link { buffer: ms(20), ..link() }, 90, ms(20)),
        ("noisy", Link { drop_every: Some(100), ..link() }, 90, ms(15)),
        ("aggregated", Link { ack_gap, ..link() }, 90, ms(30)),
        ("reordered", Link { reorder: Some(ms(8)), ..link() }, 90, ms(30)),
        // The ACK's arrival stands in for each packet's
        ("untimed", Link { timestamps: false, ..link() }, 90, ms(30)),
        // A packet without a time counts as received, and its ACK's arrival as no time at all
        ("partly untimed", Link { untimed_every: Some(5), ack_gap, ..link() }, 80, ms(10)),
    ];
    for (name, link, percent, queue) in profiles {
        let rate = link.rate;
        let mut sim = sim(link, Source::Bulk);
        sim.run(secs(6));
        let report = sim.run(secs(10));
        let goodput = report.goodput;
        assert!(goodput >= rate * percent / 100, "{name}: {goodput}");
        assert!(
            report.queue(0.95) <= queue,
            "{name}: {:?}",
            report.queue(0.95)
        );
        assert!(report.lost <= goodput / 5, "{name}: lost {}", report.lost);
        let estimate = report.estimate;
        assert!(estimate.min >= rate * 7 / 10, "{name}: {estimate:?}");
        assert!(estimate.max <= rate, "{name}: {estimate:?}");
    }
}

/// The queue's growth cuts the estimate to a quarter of the rate within a couple of seconds, and
/// the queue drains. The estimate then grows back once the capacity does.
#[test]
fn follows_a_capacity_drop() {
    let low = RATE / 4;
    let mut sim = sim(link(), Source::Bulk);
    sim.run(secs(10));
    sim.link.rate = low;
    let cut = sim.time_until(secs(2), |path| path.estimate() <= low * 11 / 10);
    assert!(cut.is_some(), "still {}", sim.estimate());
    sim.run(secs(4));
    let report = sim.run(secs(4));
    assert!(report.queue(0.95) <= ms(40), "{:?}", report.queue(0.95));
    assert!(report.goodput >= low * 9 / 10, "{}", report.goodput);
    sim.link.rate = RATE;
    let rose = sim.time_until(secs(15), |path| path.estimate() >= RATE * 6 / 10);
    assert!(rose.is_some(), "only {}", sim.estimate());
}

/// Losing a third of its packets cuts the estimate, though no queue grows, until the loss ends.
#[test]
fn heavy_loss_cuts_the_estimate() {
    let mut sim = sim(link(), Source::Bulk);
    sim.run(secs(10));
    sim.link.drop_every = Some(3);
    let cut = sim.time_until(secs(4), |path| path.estimate() <= RATE / 2);
    assert!(cut.is_some(), "still {}", sim.estimate());
    sim.link.drop_every = None;
    let rose = sim.time_until(secs(20), |path| path.estimate() >= RATE * 7 / 10);
    assert!(rose.is_some(), "only {}", sim.estimate());
}

/// An application-limited sender gets probe clusters to fill. Duplicates filling them carry the
/// estimate far past what the media alone reads from the same clusters, or to a target the probes
/// aim at, no more than twice it.
#[test]
fn filled_probes_raise_the_estimate() {
    const TARGET: u64 = 2 * RATE;
    let run = |fill, target| {
        let mut sim = viewer(fill);
        let clusters = sim.path.cc.probe_clusters().expect("GoogCC sizes its own");
        clusters.set_target(NonZeroU64::new(target));
        sim.run(secs(10));
        sim.estimate()
    };
    let (alone, filled, aimed) = (run(false, 0), run(true, 0), run(true, TARGET));
    assert!(filled >= 4 * alone, "{filled} filled, {alone} alone");
    assert!(filled > 2 * TARGET, "{filled} without a target");
    assert!((TARGET..=2 * TARGET).contains(&aimed), "{aimed} aimed");
}

/// A cluster always leaves room for whole packets, so one short of a packet's bytes still ends
/// rather than hold the sender to them.
#[test]
fn a_probe_leaves_room_for_whole_packets() {
    let mut path = Path::new(build(MSS as u16));
    let mut now = Instant::ZERO;
    path.round(&mut now, 1, ms(40));
    let mut filled = 0;
    while let Some(probe) = path.cc.metrics().probe_inflight {
        let room = probe - path.in_flight;
        assert!(room >= MSS && room.is_multiple_of(MSS), "{room}");
        while let Some(at) = path.cc.pace(now, MSS) {
            now = at;
        }
        path.send(now, 1, 700);
        filled += 1;
        assert!(filled < 200, "the clusters never end");
    }
    assert!(filled >= 10, "{filled}");
}

/// A restarted cluster's short id never matches one of GoogCC's, whatever either counter reached,
/// so a packet resolves to the cluster it was sent in
#[test]
fn restart_ids_never_alias_googcc_ids() {
    let base = BitrateProber::RESTART_ID_BASE;
    for id in [0, 1, 16_383, 16_384, 32_767, 32_768, 65_535, 1 << 20] {
        let short = |id| short_id(id).unwrap().get();
        assert!(short(id + 1) < 1 << 15, "GoogCC id {}", id + 1);
        assert!(short(base + id) >= 1 << 15, "restart {id}");
    }
    assert_eq!(short_id(0), None);
    assert_eq!(short_id(-1), None);
}

/// Receive times a peer controls, however far off, regressing, or unreported, never panic or
/// leave the estimate outside GoogCC's bounds
#[test]
fn survives_hostile_receive_times() {
    let mut path = Path::new(build(MSS as u16));
    let mut now = Instant::ZERO;
    let times = [
        Some(Duration::ZERO),
        Some(Duration::MAX),
        Some(secs(u64::MAX / 2)),
        None,
        Some(secs(1)),
        Some(Duration::ZERO),
        Some(Duration::from_nanos(1)),
    ];
    for round in 0..2000 {
        let sent = path.send(now, 1, MSS as u16);
        now = now.saturating_add(ms(1));
        path.ack_received(now, [(sent.start, times[round % times.len()])], false);
        let _ = path.cc.pace(now, MSS);
        assert!(path.estimate() >= 5_000 / 8);
        assert!(path.cc.window() >= MIN_WINDOW);
    }
}

/// The window never falls below two datagrams of the MTU, where a trickle leaves less.
#[test]
fn window_floor_tracks_mtu() {
    let window = |mtu: u16| {
        let mut path = Path::new(build(mtu));
        let mut now = Instant::ZERO;
        for _ in 0..200 {
            path.round(&mut now, 1, ms(10));
        }
        path.cc.window()
    };
    const LARGE: u16 = 65_527;
    let floor = 2 * u64::from(LARGE);
    assert!(window(1200) < floor, "{}", window(1200));
    assert_eq!(window(LARGE), floor);
}
