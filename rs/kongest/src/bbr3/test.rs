//! BBR3 judged from outside, through [`Controller`] alone: what it delivers,
//! queues, and reports over simulated links, and its answers to scripted ACKs and losses. The
//! bounds leave margin around measured behavior; they are not targets.

use std::sync::Arc;
use std::time::Duration;

use crate::bbr3::Config;
use crate::sim::{Link, MSS, Path, Sim, Source, init, ms, secs};
use crate::{Ce, Controller, Factory, Init, Instant};

/// 10 Mbit/s in bytes per second
const RATE: u64 = 1_250_000;
/// The bytes [`RATE`] holds in flight over 40ms
const BDP: u64 = 50_000;

/// 1.45 Mbit/s of video
const MEDIA: Source = Source::Media {
    packets: 5,
    every: ms(33),
};
const MEDIA_RATE: u64 = 5 * MSS * 1000 / 33;

/// BBR3 as MoQ ships it to compare, KBR, and BBR3 braking on receive timestamps
#[derive(Debug, Clone, Copy, PartialEq)]
enum Variant {
    Bbr3,
    Kbr,
    DelayBound,
}

impl Variant {
    const ALL: [Self; 3] = [Self::Bbr3, Self::Kbr, Self::DelayBound];

    fn config(self) -> Arc<Config> {
        Arc::new(match self {
            Self::Bbr3 => Config::default(),
            Self::Kbr => Config::kbr(),
            Self::DelayBound => {
                let mut config = Config::default();
                config.delay_bound(true);
                config
            }
        })
    }

    fn build(self) -> Box<dyn Controller> {
        self.config().build(init(MSS as u16))
    }

    fn path(self) -> Path {
        Path::new(self.build())
    }

    fn sim(self, mut link: Link, source: Source) -> Sim {
        link.timestamps = self == Self::DelayBound;
        Sim::new(self.build(), link, source)
    }
}

fn link() -> Link {
    Link::new(RATE, ms(40))
}

/// A bulk sender that has settled on `link`
fn settled(variant: Variant, link: Link) -> Sim {
    let mut sim = variant.sim(link, Source::Bulk);
    sim.run(secs(4));
    sim
}

/// Runs a settled bulk flow until ProbeBW_DOWN's slower pace ends, so it cruises.
fn cruise(sim: &mut Sim) {
    let mut down = false;
    let cruised = sim.time_until(secs(10), |path| {
        let was = std::mem::replace(&mut down, draining(path));
        was && !down
    });
    assert!(cruised.is_some(), "never cruised");
}

/// Whether the flow paces below its estimate, as Drain and ProbeBW_DOWN do
fn draining(path: &Path) -> bool {
    path.pacing() * 100 < path.estimate() * 95
}

/// What a settled bulk flow keeps on one link
struct Profile {
    name: &'static str,
    link: Link,
    /// The least share of the link's rate it delivers
    share: f64,
    /// The longest p95 wait at the bottleneck
    queue: Duration,
    /// The largest share of its bytes lost
    loss: f64,
}

fn profiles() -> [Profile; 11] {
    let profile = |name, link, share, queue, loss| Profile {
        name,
        link,
        share,
        queue,
        loss,
    };
    let clean = |rate, rtt| Link::new(rate, ms(rtt));
    [
        profile("steady", link(), 0.95, ms(40), 0.0),
        profile("long", clean(RATE, 200), 0.95, ms(200), 0.0),
        profile("slow", clean(RATE / 20, 40), 0.95, ms(120), 0.0),
        profile("fast", clean(4 * RATE, 10), 0.95, ms(10), 0.0),
        // Its BDP is a fifth of a packet, so the least window, four packets, is mostly queue
        profile("trickle", clean(12_000, 20), 0.9, ms(500), 0.0),
        profile(
            "shallow",
            Link {
                buffer: ms(10),
                ..link()
            },
            0.95,
            ms(10),
            0.01,
        ),
        profile(
            "policed",
            Link {
                buffer: Duration::ZERO,
                ..link()
            },
            0.4,
            ms(0),
            0.1,
        ),
        profile(
            "noisy",
            Link {
                drop_every: Some(100),
                ..link()
            },
            0.65,
            ms(10),
            0.02,
        ),
        profile(
            "marking",
            Link {
                ce_above: Some(ms(5)),
                ..link()
            },
            0.8,
            ms(12),
            0.0,
        ),
        profile(
            "aggregated",
            Link {
                ack_gap: Some(ms(30)),
                ..link()
            },
            0.85,
            ms(45),
            0.0,
        ),
        profile(
            "reordered",
            Link {
                reorder: Some(ms(8)),
                ..link()
            },
            0.9,
            ms(60),
            0.01,
        ),
    ]
}

/// A bulk flow fills each link without a standing queue past about one BDP, or collapsing its
/// window below four packets.
fn settles(variant: Variant) {
    for profile in profiles() {
        let Profile { name, link, .. } = profile;
        let rate = link.rate;
        let mut sim = settled(variant, link);
        let report = sim.run(secs(8));
        let share = report.goodput as f64 / rate as f64;
        assert!(share >= profile.share, "{name}: delivered {share}");
        let queue = report.queue(0.95);
        assert!(queue <= profile.queue, "{name}: p95 queue {queue:?}");
        let loss = report.lost as f64 / (report.goodput * 8) as f64;
        assert!(loss <= profile.loss, "{name}: lost {loss}");
        assert!(report.window.min >= 4 * MSS, "{name}: {:?}", report.window);
        assert!(
            report.estimate.max <= rate * 102 / 100,
            "{name}: {:?}",
            report.estimate
        );
    }
}

#[test]
fn bbr3_settles() {
    settles(Variant::Bbr3);
}

#[test]
fn kbr_settles() {
    settles(Variant::Kbr);
}

#[test]
fn delay_bound_settles() {
    settles(Variant::DelayBound);
}

/// Startup finds a link within half a second and about a BDP of queue past it, and a shallow
/// buffer ends it on loss rather than on the plateau that loss hides.
#[test]
fn startup_finds_the_link() {
    for (buffer, lost) in [(secs(1), 0), (ms(10), 2 * BDP)] {
        let link = Link { buffer, ..link() };
        let mut sim = Variant::Bbr3.sim(link, Source::Bulk);
        assert!(sim.path.cc.needs_dense_acks());
        let found = sim.time_until(ms(500), |path| path.estimate() >= RATE * 95 / 100);
        assert!(found.is_some(), "estimate {}", sim.estimate());
        let ended = sim.time_until(ms(500), |path| !path.cc.needs_dense_acks());
        assert!(ended.is_some(), "Startup never ended");
        let report = sim.run(secs(1));
        assert!(report.queue(1.0) <= ms(50), "{:?}", report.queue(1.0));
        assert!(sim.path.delivery.lost() <= lost);
        assert!(report.goodput >= RATE * 9 / 10, "{}", report.goodput);
    }
}

/// Startup paces the initial window over the first RTT measured, whatever it is.
#[test]
fn first_rtt_sets_the_startup_pace() {
    for rtt in [Duration::from_micros(200), ms(10), ms(1000)] {
        let mut path = Variant::Bbr3.path();
        path.round(&mut Instant::ZERO.clone(), 1, rtt);
        let rate = 2.773 * 12_000.0 / rtt.as_secs_f64();
        let paced = path.pacing() as f64;
        assert!((paced / rate - 1.0).abs() < 0.001, "{rtt:?}: {paced}");
    }
}

/// The capacity falls by `factor` and comes back, at several points of the probe cycle, which
/// decides how soon the drop shows. The estimate must follow it down within `typical` for most
/// of them and `worst` for all, drain the queue to `queue`, and find the capacity again.
#[track_caller]
fn capacity_drop(
    variant: Variant,
    factor: u64,
    typical: Duration,
    worst: Duration,
    queue: Duration,
) {
    let low = RATE / factor;
    let mut took = Vec::new();
    for phase in 0..5 {
        let case = format!("{variant:?} phase {phase}");
        let deep = Link {
            buffer: secs(20),
            ..link()
        };
        let mut sim = settled(variant, deep);
        sim.run(ms(1 + 550 * phase));
        sim.link.rate = low;
        let fell = sim.time_until(worst, |path| path.estimate() <= low * 5 / 4);
        took.push(fell.unwrap_or_else(|| panic!("{case}: still {}", sim.estimate())));
        sim.run(secs(2));
        let report = sim.run(secs(2));
        let median = report.queue(0.5);
        assert!(median <= queue, "{case}: median queue {median:?}");
        let goodput = report.goodput;
        assert!(goodput >= low * 85 / 100, "{case}: goodput {goodput}");

        sim.link.rate = RATE;
        let rose = sim.time_until(secs(4), |path| path.estimate() >= RATE * 9 / 10);
        assert!(rose.is_some(), "{case}: back only to {}", sim.estimate());
        assert!(sim.run(secs(2)).goodput >= RATE * 85 / 100, "{case}");
    }
    took.sort_unstable();
    assert!(took[2] <= typical, "{variant:?}: {took:?}");
}

/// Plain BBR3 holds its estimate until its filter ages, the behavior KBR exists to fix.
#[test]
fn bbr3_outlasts_a_capacity_drop() {
    capacity_drop(Variant::Bbr3, 4, secs(12), secs(13), ms(40));
}

/// Without receive timestamps, the queue and the depressed rate still show the drop.
#[test]
fn kbr_follows_a_capacity_drop() {
    capacity_drop(Variant::Kbr, 4, ms(1500), secs(7), ms(60));
    capacity_drop(Variant::Kbr, 10, secs(4), secs(12), ms(60));
}

#[test]
fn delay_bound_follows_a_capacity_drop() {
    capacity_drop(Variant::DelayBound, 4, secs(1), secs(2), ms(5));
    capacity_drop(Variant::DelayBound, 10, ms(2500), secs(4), ms(10));
}

/// The path slows to a tenth just as a probe fills it. KBR's cut must hold ProbeBW_DOWN's slower
/// pace until the flight is near the BDP at the cut rate, though the maximum its filter still
/// holds would let it cruise at ten times that, over the queue.
#[test]
fn rtt_step_down_drains_down_to_the_cut_rate() {
    let deep = Link {
        buffer: secs(20),
        ..link()
    };
    let mut sim = settled(Variant::Kbr, deep);
    cruise(&mut sim);
    let probing = |path: &Path| path.pacing() * 10 > path.estimate() * 12;
    assert!(sim.time_until(secs(10), probing).is_some(), "never probed");
    sim.run(ms(80));
    sim.link.rate = RATE / 10;
    let (mut down, mut left) = (false, Vec::new());
    sim.time_until(secs(5), |path| {
        let was = std::mem::replace(&mut down, draining(path));
        if was && !down && path.estimate() <= RATE / 8 {
            left.push(path.in_flight);
        }
        false
    });
    // The BDP at the cut rate is about four packets, and BBR3 allows a few more for bursts.
    assert!(
        !left.is_empty() && left.iter().all(|&left| left <= 10 * MSS),
        "cruised with {left:?} bytes in flight"
    );
}

/// A longer path is not a capacity drop: a bulk flow refills it within seconds, and a shorter
/// one leaves no lasting queue.
#[test]
fn follows_an_rtt_step() {
    for variant in Variant::ALL {
        for rtt in [ms(120), ms(10)] {
            let mut sim = settled(variant, link());
            sim.link.rtt = rtt;
            sim.run(secs(11));
            let report = sim.run(secs(3));
            let case = format!("{variant:?} at {rtt:?}");
            assert!(
                report.goodput >= RATE * 9 / 10,
                "{case}: {}",
                report.goodput
            );
            assert!(report.queue(0.95) <= ms(130), "{case}");
        }
    }
}

/// A path that triples its RTT holds the queue KBR's cut should have drained, so KBR lifts the cut
/// within a few round trips instead of waiting for a probe, and does not try again.
#[test]
fn kbr_lifts_a_cut_that_drains_nothing() {
    let mut sim = settled(Variant::Kbr, link());
    cruise(&mut sim);
    sim.link.rtt = ms(120);
    let (mut last, mut cuts) = (sim.estimate(), 0);
    sim.time_until(secs(1), |path| {
        let before = std::mem::replace(&mut last, path.estimate());
        cuts += u32::from(last < before);
        false
    });
    assert_eq!((cuts, last), (1, RATE), "cuts and the final estimate");
}

/// A viewer whose media stays under the link's rate, in ProbeBW if a backlog `filled` the path
/// first, else still in Startup
fn viewer(variant: Variant, filled: bool) -> Sim {
    let deep = Link {
        buffer: secs(20),
        ..link()
    };
    let mut sim = variant.sim(deep, MEDIA);
    if filled {
        sim.source = Source::Bulk;
        sim.run(secs(2));
        sim.source = MEDIA;
    }
    sim.run(secs(9));
    sim
}

/// An application-limited flow's estimate ages to what it sends, while its pace stays ready for a
/// burst. It never cuts its window to probe the RTT, and a backlog finds the link again at once.
#[test]
fn media_ages_the_estimate_and_keeps_its_window() {
    for filled in [false, true] {
        let mut sim = viewer(Variant::Kbr, filled);
        let report = sim.run(secs(12));
        assert_eq!(report.window.min, report.window.max, "filled {filled}");
        assert!(report.queue(1.0) < ms(5));
        let estimate = report.estimate;
        assert!(
            estimate.min >= MEDIA_RATE * 95 / 100 && estimate.max <= MEDIA_RATE * 11 / 10,
            "filled {filled}: {estimate:?}"
        );
        assert!(sim.path.pacing() >= if filled { RATE } else { 4 * MEDIA_RATE });
        sim.source = Source::Bulk;
        let report = sim.run(secs(1));
        assert!(report.goodput >= RATE * 85 / 100, "{}", report.goodput);
    }
}

/// The path under a viewer falls below its media. KBR's estimate follows from the first rounds
/// the slower path shapes, stays down while the media follows it, and drains the queue.
#[test]
fn kbr_cuts_an_app_limited_flow() {
    const LOW: u64 = 56_250;
    for filled in [true, false] {
        let mut sim = viewer(Variant::Kbr, filled);
        sim.link.rate = LOW;
        let cut = sim.time_until(secs(1), |path| path.estimate() <= LOW);
        assert!(cut.is_some(), "filled {filled}: {}", sim.estimate());
        sim.source = Source::Media {
            packets: 1,
            every: ms(43),
        };
        sim.run(secs(2));
        let report = sim.run(secs(2));
        assert!(report.estimate.max < 2 * LOW, "{:?}", report.estimate);
        assert!(report.queue(0.95) < ms(20), "{:?}", report.queue(0.95));
    }
}

/// Startup never slows for a cut, so its standing queue is no verdict on one. Media that keeps
/// outrunning the slowed path ends Startup, and the estimate stays down through that.
#[test]
fn kbr_holds_a_startup_cut() {
    const LOW: u64 = 80_000;
    let deep = Link {
        buffer: secs(20),
        ..Link::new(500_000, ms(20))
    };
    let media = Source::Media {
        packets: 4,
        every: ms(33),
    };
    let mut sim = Variant::Kbr.sim(deep, media);
    sim.run(secs(9));
    let startup = |path: &Path| path.pacing() > 2 * path.estimate();
    assert!(startup(&sim.path), "Startup already ended");
    sim.link.rate = LOW;
    let cut = sim.time_until(secs(1), |path| path.estimate() <= LOW * 11 / 10);
    assert!(cut.is_some(), "never cut: {}", sim.estimate());
    let report = sim.run(secs(5));
    assert!(!startup(&sim.path), "Startup never ended");
    assert!(
        report.estimate.max <= LOW * 11 / 10,
        "{:?}",
        report.estimate
    );
}

/// The round after Drain delivers what Drain sent slowly. With the RTT up for another reason, as
/// here on a longer path, that must not read as a capacity drop.
#[test]
fn kbr_ignores_drains_slow_round() {
    let mut sim = Variant::Kbr.sim(link(), Source::Bulk);
    sim.run(ms(60));
    sim.link.rtt = ms(120);
    let ended = sim.time_until(secs(3), |path| !path.cc.needs_dense_acks());
    assert!(ended.is_some(), "Startup never ended");
    let found = sim.estimate();
    let report = sim.run(ms(1500));
    assert!(
        report.estimate.min >= found,
        "fell from {found}: {:?}",
        report.estimate
    );
}

/// The path recovers after a cut in Startup but its RTT stays up, so the cut drains nothing. The
/// round after Drain is the one that shows it, and lifts the cut.
#[test]
fn kbr_lifts_a_startup_cut_after_drain() {
    const HIGH: u64 = 500_000;
    const LOW: u64 = 80_000;
    let deep = Link {
        buffer: secs(20),
        ..Link::new(HIGH, ms(20))
    };
    let media = Source::Media {
        packets: 4,
        every: ms(33),
    };
    let mut sim = Variant::Kbr.sim(deep, media);
    sim.run(secs(9));
    sim.link.rate = LOW;
    let cut = sim.time_until(secs(1), |path| path.estimate() <= LOW * 11 / 10);
    assert!(cut.is_some(), "never cut: {}", sim.estimate());
    sim.run(ms(400));
    sim.link.rate = HIGH;
    sim.link.rtt = ms(80);
    sim.source = Source::Bulk;
    let drained = sim.time_until(secs(3), draining);
    assert!(drained.is_some(), "never drained");
    assert!(sim.estimate() <= HIGH / 2, "cut gone: {}", sim.estimate());
    sim.run(ms(1500));
    assert!(sim.estimate() >= HIGH * 8 / 10, "held {}", sim.estimate());
}

/// A route change that triples a viewer's RTT delivers its media as fast as it is sent, so it
/// must not read as a capacity drop.
#[test]
fn kbr_ignores_a_viewers_rtt_step() {
    for filled in [true, false] {
        let mut sim = viewer(Variant::Kbr, filled);
        sim.link.rtt = ms(120);
        let report = sim.run(secs(5));
        assert!(
            report.estimate.min >= MEDIA_RATE * 9 / 10,
            "filled {filled}: {:?}",
            report.estimate
        );
    }
}

/// A busy host freezes the sender for most of every 100ms on a fast path. Each stall inflates a
/// round's RTT and dilutes its delivery rate, but the link never slowed and no queue stands, so
/// the estimate holds, whether the flow is bulk or application-limited.
#[test]
fn kbr_ignores_a_stalled_host() {
    const FAST: u64 = 12_500_000;
    // 32 Mbit/s
    let media = Source::Media {
        packets: 10,
        every: ms(3),
    };
    for (source, floor) in [(Source::Bulk, FAST * 3 / 4), (media, 10 * MSS * 1000 / 3)] {
        for stall in [30, 60, 90] {
            for phase in 0..5 {
                let mut sim = Variant::Kbr.sim(Link::new(FAST, ms(1)), source);
                sim.run(secs(1));
                sim.run(Duration::from_micros(300 * phase));
                let mut least = u64::MAX;
                for _ in 0..20 {
                    sim.stall(ms(stall));
                    least = least.min(sim.run(ms(100 - stall)).estimate.min);
                }
                assert!(
                    least >= floor,
                    "{source:?} stalled {stall}ms, phase {phase}: fell to {least}"
                );
            }
        }
    }
}

/// Filling the probes with duplicates finds the link the media alone never measures, whether or
/// not Startup ended, and without a backlog's queue. Nothing asks for them otherwise.
#[test]
fn filled_probes_find_the_link() {
    assert!(Variant::Bbr3.build().probes());
    for filled in [false, true] {
        let mut sim = viewer(Variant::Kbr, filled);
        sim.fill_probes = true;
        let found = sim.time_until(secs(4), |path| path.estimate() >= RATE * 9 / 10);
        assert!(found.is_some(), "filled {filled}: {}", sim.estimate());
        assert!(sim.run(secs(1)).queue(0.95) <= ms(40));
        // Duplicates never end Startup, whose pace is well above its estimate
        let startup = sim.path.pacing() > 2 * sim.estimate();
        assert_eq!(startup, !filled, "filled {filled}: {}", sim.path.pacing());
    }
    // A bulk sender measures the path itself in Startup.
    let mut sim = Variant::Bbr3.sim(link(), Source::Bulk);
    sim.time_until(secs(1), |path| {
        assert_eq!(path.cc.metrics().probe_inflight, None);
        !path.cc.needs_dense_acks() || path.estimate() >= RATE * 95 / 100
    });
}

/// Without a lower RTT for ten seconds, a bulk flow drains its queue for one short ProbeRTT and
/// restores its window. A viewer skips it, unless congestion says it shares a full queue.
#[test]
fn probes_the_rtt() {
    let mut sim = settled(Variant::Bbr3, link());
    let dips = |sim: &mut Sim, below: u64| {
        let (mut dips, mut low) = (0, false);
        sim.time_until(secs(12), |path| {
            let was = std::mem::replace(&mut low, path.cc.window() <= below);
            dips += u32::from(low && !was);
            false
        });
        (dips, low)
    };
    let (count, low) = dips(&mut sim, BDP * 6 / 10);
    assert!((1..=3).contains(&count) && !low, "{count} dips");

    for (congested, probed) in [(false, false), (true, true)] {
        let mut sim = viewer(Variant::Bbr3, true);
        let window = sim.path.cc.window();
        if congested {
            // A rival's queue
            sim.link.rtt = ms(80);
            sim.run(ms(200));
            sim.path.cc.on_ce(Ce::new(sim.now, sim.now));
        }
        let (count, _) = dips(&mut sim, window / 2);
        assert_eq!(count > 0, probed, "congested {congested}: {count} dips");
    }
}

/// A silent link collapses the window to four packets, and the flow regains the link within two
/// seconds of being heard again.
#[test]
fn recovers_from_a_blackout() {
    for variant in Variant::ALL {
        let mut sim = settled(variant, link());
        sim.link.drop_every = Some(1);
        sim.run(secs(2));
        sim.link.drop_every = None;
        assert!(sim.time_until(secs(2), |_| true).is_some());
        assert!(sim.run(secs(1)).lost > 0);
        sim.run(secs(1));
        let report = sim.run(secs(2));
        assert!(
            report.goodput >= RATE * 8 / 10,
            "{variant:?}: {}",
            report.goodput
        );
    }
}

/// An idle spell keeps the window and the rate, and keep-alives never read as the path's rate.
#[test]
fn idling_keeps_the_rate() {
    let keepalives = Source::Media {
        packets: 1,
        every: secs(1),
    };
    for source in [Source::Idle, keepalives] {
        let mut sim = settled(Variant::Bbr3, link());
        let window = sim.path.cc.window();
        sim.source = source;
        sim.run(secs(4));
        assert!(sim.path.cc.window() >= window);
        assert!(sim.path.pacing() >= RATE * 95 / 100);
        sim.source = Source::Bulk;
        let report = sim.run(ms(500));
        assert!(report.goodput >= RATE * 85 / 100, "{}", report.goodput);
        assert!(report.queue(1.0) <= ms(60), "{:?}", report.queue(1.0));
    }
}

/// Frames sent as bursts, idle in between, are not ACK aggregation: a burst never adds an earlier
/// one's bytes to the window it allows.
#[test]
fn idle_gaps_keep_the_window_bounded() {
    const BURST: u64 = 28;
    let mut path = Variant::Bbr3.path();
    for frame in 0..600 {
        let sent = Instant::ZERO.saturating_add(ms(33) * frame);
        let burst = path.send(sent, BURST, MSS as u16);
        path.starve();
        // The bottleneck serializes the burst, so its ACKs arrive spread out.
        for (i, pn) in burst.clone().enumerate() {
            let at = sent.saturating_add(ms(20) + Duration::from_micros(960) * i as u32);
            path.ack(at, [pn], pn + 1 == burst.end);
        }
        path.starve();
    }
    let window = path.cc.window();
    assert!(window <= 4 * BURST * MSS, "window {window}");
}

/// Marks alone hold a shorter queue than an unmarked link, at nearly its goodput.
#[test]
fn marks_shorten_the_queue() {
    let mut control = settled(Variant::Bbr3, link());
    let mut marked = settled(
        Variant::Bbr3,
        Link {
            ce_above: Some(ms(5)),
            ..link()
        },
    );
    let (control, marked) = (control.run(secs(8)), marked.run(secs(8)));
    assert!(marked.queue(0.95) * 2 < control.queue(0.95));
    assert!(marked.goodput >= control.goodput * 9 / 10);
}

/// The first marked ACK ends Startup at once, and a mark is not a loss.
#[test]
fn startup_ends_on_a_mark() {
    let mut path = Variant::Bbr3.path();
    let mut now = Instant::ZERO;
    path.round(&mut now, 10, ms(10));
    let sent = now;
    path.round(&mut now, 20, ms(10));
    assert!(path.cc.needs_dense_acks());
    let paced = path.pacing();
    path.cc.on_ce(Ce::new(now, sent));
    assert!(!path.cc.needs_dense_acks());
    assert!(path.pacing() < paced / 2);
    assert_eq!(path.delivery.lost(), 0);
}

/// Startup at 100 packets a round, then a round losing six of them
fn lossy_startup(marked: bool) -> (Path, u64, u64) {
    let mut path = Variant::Bbr3.path();
    let mut now = Instant::ZERO;
    path.round(&mut now, 100, ms(10));
    let window = path.cc.window();
    let sent = now;
    let round = path.send(now, 100, MSS as u16);
    let lost = round.clone().step_by(2).take(6);
    path.lose(now.saturating_add(ms(5)), lost, false);
    now = now.saturating_add(ms(10));
    // Packets already lost are not in flight to acknowledge
    path.ack(now, round, false);
    if marked {
        path.cc.on_ce(Ce::new(now, sent));
    }
    assert!(!path.cc.needs_dense_acks(), "the loss never ended Startup");
    let cut = path.cc.window();
    (path, window, cut)
}

/// Undoing a loss declared in error resumes Startup with its window. A mark in the same episode
/// was real congestion, so nothing is undone.
#[test]
fn spurious_loss_is_undone() {
    let (mut path, window, _) = lossy_startup(false);
    path.cc.on_spurious_loss();
    assert!(path.cc.window() >= window);
    let mut now = Instant::ZERO.saturating_add(secs(1));
    for count in [200, 400] {
        path.round(&mut now, count, ms(10));
        assert!(path.cc.needs_dense_acks(), "Startup ended after {count}");
    }

    let (mut path, _, cut) = lossy_startup(true);
    path.cc.on_spurious_loss();
    assert!(!path.cc.needs_dense_acks());
    assert_eq!(path.cc.window(), cut);
}

/// Persistent congestion collapses the window at once, and leaving recovery restores what one
/// loss leaves of the earlier window, 0.7 of it, rather than of the collapsed one.
#[test]
fn persistent_congestion_cuts_the_window_once() {
    let mut sim = Variant::Bbr3.sim(link(), Source::Bulk);
    cruise(&mut sim);
    let (path, mut now) = (&mut sim.path, sim.now);
    let before = path.cc.window();
    path.lose(now, 0..path.pn, true);
    assert_eq!(path.cc.window(), 4 * MSS);
    for _ in 0..3 {
        now = now.saturating_add(ms(1));
        path.round(&mut now, 1, ms(40));
    }
    let share = path.cc.window() as f64 / before as f64;
    assert!((0.65..=0.75).contains(&share), "{share} of {before}");
}

/// Losing half of a flight cuts the window by a loss's share, never toward nothing.
#[test]
fn burst_loss_keeps_most_of_the_window() {
    let mut sim = settled(Variant::Bbr3, link());
    let (path, mut now) = (&mut sim.path, sim.now);
    for _ in 0..200 {
        let first = path.pn;
        path.round(&mut now, 40, ms(40));
        if path.pacing() as f64 > 1.2 * path.estimate() as f64 {
            break;
        }
        assert!(path.pn > first);
    }
    let round = path.send(now, 40, MSS as u16);
    now = now.saturating_add(ms(40));
    path.lose(now, round.clone().step_by(2), false);
    path.ack(now, round.skip(1).step_by(2), false);
    assert!(path.cc.window() >= 40 * MSS, "{}", path.cc.window());
}

/// KBR keeps its name once receive timestamps retire its RTT step-down for the delay bound.
#[test]
fn kbr_keeps_its_name_under_the_delay_bound() {
    let mut config = Config::kbr();
    config.delay_bound(true);
    let mut link = link();
    link.timestamps = true;
    let mut sim = Sim::new(Arc::new(config).build(init(MSS as u16)), link, Source::Bulk);
    sim.run(secs(4));
    assert_eq!(sim.path.cc.name(), "kbr");
}

/// The bound reads only receive timestamps: without them it changes nothing.
#[test]
fn delay_bound_without_timestamps_is_bbr3() {
    let run = |variant: Variant| {
        let mut sim = Sim::new(variant.build(), link(), Source::Bulk);
        let mut windows = Vec::new();
        for rate in [RATE, RATE / 4] {
            sim.link.rate = rate;
            sim.time_until(secs(3), |path| {
                windows.push(path.cc.window());
                false
            });
        }
        windows
    };
    assert_eq!(run(Variant::Bbr3), run(Variant::DelayBound));
}

/// The probe schedule is random, so flows do not probe together, yet replays from its seed.
#[test]
fn a_seed_replays() {
    let run = |seed| {
        let init = Init {
            seed,
            ..init(MSS as u16)
        };
        let cc = Variant::Bbr3.config().build(init);
        let mut sim = Sim::new(cc, link(), Source::Bulk);
        let mut windows = Vec::new();
        sim.time_until(secs(8), |path| {
            windows.push((path.cc.window(), path.pacing()));
            false
        });
        windows
    };
    assert_eq!(run(1), run(1));
    assert_ne!(run(1), run(2));
}

/// A peer that acknowledges rarely needs a window that covers the packets it holds back.
#[test]
fn a_delayed_ack_threshold_raises_the_window() {
    let window = |threshold| {
        let mut path = Variant::Bbr3.path();
        path.cc.on_ack_frequency_update(threshold, ms(25));
        let mut now = Instant::ZERO;
        for _ in 0..40 {
            let count = (path.cc.window() / MSS).min(8);
            path.round(&mut now, count, ms(1));
        }
        path.cc.window()
    };
    assert!(window(1) < 64 * MSS);
    assert!(window(64) >= 64 * MSS);
}

/// An MTU change resizes the least window, and grows nothing by the last ACK's bytes again.
#[test]
fn an_mtu_change_moves_only_the_floor() {
    let mut path = Variant::Bbr3.path();
    path.round(&mut Instant::ZERO.clone(), 10, ms(10));
    let window = path.cc.window();
    path.cc.on_mtu_update(MSS as u16);
    assert_eq!(path.cc.window(), window);
    path.cc.on_mtu_update(9000);
    assert_eq!(path.cc.window(), 4 * 9000);
}

/// A 70ms path collapses to 64 kbit/s under bursty media and heals. The step-down's cut leaves the
/// pacer spreading a frame's two packets about a round trip apart, and the probe still raises the
/// estimate past the one packet per round trip a lone packet measures.
#[test]
fn probe_up_recovers_from_a_healed_collapse() {
    const FAST: u64 = 12_500_000;
    let frames = |packets| Source::Media {
        packets,
        every: ms(250),
    };
    let deep = Link {
        buffer: secs(20),
        ..Link::new(500_000, ms(70))
    };
    let mut sim = Variant::Kbr.sim(deep, Source::Bulk);
    sim.run(secs(3));
    sim.source = frames(4);
    sim.link.rate = FAST;
    sim.run(secs(2));
    sim.link.rate = 8_000;
    sim.run(ms(2600));
    let cut = sim.estimate();
    assert!(cut < 10_000, "the collapse left the estimate at {cut}");

    sim.link.rate = FAST;
    sim.source = frames(2);
    // The queue the collapse left has drained
    sim.run(secs(2));
    // Three of the longest probe waits
    sim.run(secs(7));
    let lone = MSS as f64 / 0.07;
    let (estimate, paced) = (sim.estimate() as f64, sim.path.pacing() as f64);
    assert!(
        estimate > 1.1 * lone && paced > 1.1 * lone,
        "the estimate {estimate} or pace {paced} stayed at one packet per round trip, {lone}"
    );
}

/// On a path whose round trips the clock cannot see, ACKs held across long waits (a simulator
/// running time from timer to timer, or an outage) leave samples of bytes per second, which
/// end Startup and pace a packet minutes apart. The first ACK back within one clock tick, such
/// as a keep-alive's, must restore a rate that sends the queued packet at once.
#[test]
fn pacing_recovers_on_an_ack_within_one_clock_tick() {
    let mut path = Variant::Bbr3.path();
    let mut now = Instant::ZERO;
    while path.pacing() > 10 {
        assert!(path.pn < 10, "Startup never ended");
        let sent = path.send(now, 1, 30);
        now = now.saturating_add(secs(15));
        path.ack(now, sent, false);
    }
    assert_eq!(path.estimate(), 2);

    // The bucket's burst goes, and the next packet waits minutes.
    path.send(now, 1, MSS as u16);
    let held = path.cc.pace(now, MSS).expect("a 2 B/s pace holds a packet");
    assert!(held - now >= secs(60), "held until {held:?}");

    // A keep-alive answered at the instant it went, the burst still in flight.
    path.starve();
    let sent = path.send(now, 1, 30);
    path.ack(now, sent, true);
    let next = path.cc.pace(now, MSS);
    assert!(
        next.is_none_or(|at| at <= now.saturating_add(ms(1))),
        "held until {next:?} at {} B/s",
        path.pacing()
    );
}

/// Reproduce #15153's 8 Mbit/s Wi-Fi link. Random loss here specifically tests
/// non-queueing loss. Congestion tests still use a finite FIFO.
#[test]
fn wifi_loss_does_not_starve_a_rate_follower() {
    #[derive(Debug, Clone, Copy)]
    enum Start {
        Live,
        Backlog,
        LossyBacklog,
    }
    use Start::*;
    // Seed 14 clusters losses on small flights, seed 15 starved even the full grant.
    const WIFI: (u64, u64) = (375_000, 1_000_000); // 3 Mbit/s on 8 Mbit/s
    for (seed, margin, rtt, threshold, start, (max, capacity)) in [
        (7, 80, 120, None, Live, WIFI),
        (14, 80, 120, None, Live, WIFI),
        (15, 100, 120, None, Live, WIFI),
        // kuic asks for up to ten packets and a 25 ms timer. Also exercise
        // short paths with several ACKs per frame and an RTT below one frame.
        (7, 80, 120, Some(10), Live, WIFI),
        (7, 80, 120, Some(10), Backlog, WIFI),
        (7, 80, 120, Some(10), LossyBacklog, WIFI),
        (7, 80, 20, Some(4), Backlog, WIFI),
        // With kuic's adaptive threshold, ACKs can span a whole round here.
        (7, 80, 20, Some(1), Backlog, WIFI),
        (7, 80, 10, Some(2), Backlog, WIFI),
        // A 12 Mbit/s sender on a 50 Mbit/s path loses six or more packets
        // in an ordinary round. Leaving Startup must still let it grow.
        (8, 80, 120, None, Live, (1_500_000, 6_250_000)),
    ] {
        let mut link = Link::new(capacity, ms(rtt));
        link.buffer = ms(100);
        if matches!(start, LossyBacklog) {
            link.drop_every = Some(20);
        }
        let mut sim = Variant::Kbr.sim(link, MEDIA);
        sim.seed(seed);
        if !matches!(start, Live) {
            // End Startup on real data, then let its peak age out before probing.
            sim.source = Source::Bulk;
            sim.run(secs(3));
            sim.source = MEDIA;
            sim.run(secs(6));
        }
        if let Some(threshold) = threshold {
            sim.link.ack_frequency = Some((threshold, ms(25)));
            sim.path.cc.on_ack_frequency_update(threshold, ms(25));
        }
        sim.link.drop_every = Some(20);
        let mut target = max;
        let mut last = 0;
        let mut budget = 0;
        let mut encoded = 0;
        for frame in 0..1200 {
            if threshold == Some(1) {
                // After Startup kuic requests a quarter window, capped at ten,
                // with two packets of hysteresis (ack_frequency::AckFrequencyState).
                let previous = sim.link.ack_frequency.unwrap().0;
                let desired = (sim.path.cc.window() / (4 * MSS)).clamp(2, 10);
                if previous == 1 || previous.abs_diff(desired) >= 2 {
                    sim.link.ack_frequency = Some((desired, ms(25)));
                    sim.path.cc.on_ack_frequency_update(desired, ms(25));
                }
            }
            // Approximate moq-mux Control every three frames (~100ms): immediate
            // drops, 25%/s raises, 5% deadband. Also exercise 20% grant headroom.
            if frame % 3 == 0 && sim.estimate() > 0 {
                let desired = (sim.estimate() * margin / 100).clamp(8_000, max);
                let next = desired.min(target + target * (frame - last) * 33 / 4000);
                if next.abs_diff(target) >= target / 20 || next == max {
                    target = next;
                    last = frame;
                }
            }
            budget += target * 33;
            let packets = budget / (MSS * 1000);
            budget %= MSS * 1000;
            sim.source = Source::Media {
                packets,
                every: ms(33),
            };
            sim.fill_probes = sim.estimate() < max * 100 / margin;
            sim.run(ms(33));
            if frame >= 900 {
                encoded += packets * MSS;
            }
        }
        // Compare original media alone over the last quarter of the trace
        // with 80% of target, the low end of 2.4–3.3 Mbit/s at 3 Mbit/s in #15153.
        let rate = encoded * 1000 / (300 * 33);
        assert!(
            rate >= max * 80 / 100,
            "seed {seed}, {margin}% grant, RTT {rtt}, threshold {threshold:?}, start {start:?}: {rate} bytes/s"
        );
    }
}

/// A 60 kB keyframe every two seconds can take over a round to pace out.
/// The tail is no longer application-limited, but the burst itself measures
/// capacity. Keep enough of that estimate for the following 3 Mbit/s frames.
#[test]
fn wifi_keyframes_measure_the_path() {
    for every in [20, 200] {
        let mut link = Link::new(1_000_000, ms(40));
        link.buffer = ms(100);
        link.drop_every = Some(every);
        let mut sim = Variant::Kbr.sim(link, MEDIA);
        for _ in 0..20 {
            sim.fill_probes = false;
            sim.source = Source::Media {
                packets: 50,
                every: ms(160),
            };
            sim.run(ms(160));
            sim.fill_probes = true;
            sim.source = Source::Media {
                packets: 10,
                every: ms(32),
            };
            let report = sim.run(ms(32 * 57));
            assert!(report.estimate.max >= 375_000);
        }
        assert!(sim.path.delivery.lost() > 0);
    }
}

/// Loss during an application-limited Startup or ProbeBW_UP used to lock out
/// duplicate probes until the ten-second minimum RTT filter expired.
#[test]
fn wifi_loss_leaves_room_to_probe() {
    for filled in [false, true] {
        let mut sim = viewer(Variant::Kbr, filled);
        sim.link.drop_every = Some(200);
        assert!(sim.run(secs(3)).lost > 0);
        sim.fill_probes = true;
        // At least double the media estimate within kuic's 5 s probe rise budget.
        let report = sim.run(secs(5));
        assert!(
            report.estimate.max >= 2 * MEDIA_RATE,
            "filled {filled}: {:?}",
            report.estimate
        );
    }
}

/// At a queue shorter than a single packet's service time even a full FIFO
/// shows almost no extra RTT. A burst of drops must still constrain the window.
#[test]
fn shallow_losses_still_limit_media() {
    let mut sim = viewer(Variant::Kbr, true);
    sim.link.rate = 250_000;
    sim.link.rtt = ms(120);
    sim.link.buffer = ms(2);
    sim.run(secs(12));
    sim.fill_probes = true;
    let seconds = 10;
    let report = sim.run(secs(seconds));
    assert!(report.lost > 0);
    // The policed bulk profile above allows one loss per ten delivered packets.
    assert!(
        report.lost * 10 < report.goodput * seconds,
        "lost {} in 10s at {}/s",
        report.lost,
        report.goodput
    );
    assert!(sim.path.cc.window() < sim.link.rate * 120 / 1000);
}

/// A 6 Mbit/s stream fits the 6.5 Mbit/s link, but Startup's pacing
/// gain overflows a short queue on every frame until high loss ends it.
#[test]
fn startup_drains_a_shallow_queue() {
    for (packets, interval, buffer) in [(20, 32, 20), (10, 16, 12)] {
        let mut link = Link::new(812_500, ms(120));
        link.buffer = ms(buffer);
        let mut sim = Variant::Kbr.sim(
            link,
            Source::Media {
                packets,
                every: ms(interval),
            },
        );
        assert!(sim.run(secs(10)).lost > 0);
        let steady = sim.run(secs(10));
        assert_eq!(steady.lost, 0, "{buffer} ms queue");
        // Allow one partially delivered frame at the measurement boundary.
        assert!(steady.goodput * 10 + packets * MSS >= 750_000 * 10);
    }
}

/// One smaller frame in ten makes some rounds lose only five packets.
#[test]
fn startup_drains_variable_frames() {
    let mut link = Link::new(812_500, ms(80));
    link.buffer = ms(12);
    let mut sim = Variant::Kbr.sim(link, Source::Idle);
    let mut run = || {
        // Ten seconds at 16 ms per frame.
        (0..625)
            .map(|frame| {
                sim.source = Source::Media {
                    packets: if frame % 10 == 9 { 9 } else { 10 },
                    every: ms(16),
                };
                sim.run(ms(16)).lost
            })
            .sum::<u64>()
    };
    assert!(run() > 0);
    assert_eq!(run(), 0);
}

/// A 3 Mbit/s stream outgrows a shallow FIFO. Its estimate must follow
/// delivery before even the first three-second app-limited filter rotation.
#[test]
fn shallow_drop_below_the_media_rate() {
    let mut link = Link::new(1_000_000, ms(120));
    link.buffer = ms(100);
    let mut sim = Variant::Kbr.sim(link, Source::Bulk);
    sim.run(secs(3));
    sim.source = Source::Media {
        packets: 10,
        every: ms(32),
    };
    sim.run(secs(7));
    sim.link.rate = 312_500;
    sim.link.buffer = ms(10);
    assert!(sim.estimate() >= 375_000);
    let report = sim.run(secs(1));
    assert!(report.lost > 0);
    assert!(sim.estimate() <= sim.link.rate);
}

/// ACK-clocked Reno for the shared FIFO test (RFC 9002 appendix B).
#[derive(Clone)]
struct Reno {
    slow_start: bool,
    window: u64,
    recovery: Option<Instant>,
}

impl Controller for Reno {
    fn on_sent(&mut self, _: crate::Sent, _: &mut crate::Packet) {}

    fn on_ack(&mut self, ack: crate::Ack<'_>, _: &mut crate::Delivery) {
        for p in ack.packets {
            if self.recovery.is_none_or(|start| p.sent > start) {
                let bytes = u64::from(p.bytes);
                self.window += if self.slow_start {
                    bytes
                } else {
                    MSS * bytes / self.window
                };
            }
        }
    }

    fn on_loss(&mut self, loss: crate::Loss<'_>, _: &crate::Delivery) {
        if self
            .recovery
            .is_none_or(|start| loss.packets.iter().any(|p| p.sent > start))
        {
            self.slow_start = false;
            self.window = (self.window / 2).max(2 * MSS);
            self.recovery = Some(loss.now);
        }
    }

    fn on_ce(&mut self, _: Ce) {
        unreachable!()
    }

    fn on_mtu_update(&mut self, _: u16) {
        unreachable!()
    }

    fn window(&self) -> u64 {
        self.window
    }

    fn pace(&mut self, _: Instant, _: u64) -> Option<Instant> {
        None
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }
}

/// #12179: a rival keeps the queue full even when the media runs out of data.
/// Turning on duplicate fill after a drop must cost neither flow a packet
/// until the first ten-second minimum RTT window ends.
#[test]
fn sharing_with_loss_based_uploads() {
    for (cubic, buffer, late) in [
        (true, 200, false),
        // Queues short enough to hide within the 25 ms delayed-ACK timer.
        (true, 20, false),
        (false, 25, false),
        (false, 200, false),
        (true, 200, true),
        (true, 2, true),
        (true, 2, false),
        (false, 2, false),
        (false, 2, true),
    ] {
        let run = |probe| {
            let other: Box<dyn Controller> = if cubic {
                Arc::new(crate::cubic::Config::default()).build(init(MSS as u16))
            } else {
                Box::new(Reno {
                    slow_start: true,
                    window: 10 * MSS,
                    recovery: None,
                })
            };
            let mut link = Link::new(750_000, ms(40));
            link.buffer = ms(buffer);
            let mut upload = [Sim::new(other, link.clone(), Source::Bulk)];
            let mut sim = Variant::Kbr.sim(link, MEDIA);
            if late {
                sim.source = Source::Idle;
                sim.compete(&mut upload, secs(5), |_| {});
                sim.source = MEDIA;
            }
            sim.compete(&mut upload, secs(5), |_| {});
            assert!(sim.path.delivery.lost() > 0 && sim.path.rtt > sim.link.rtt);
            sim.fill_probes = probe;
            sim.compete(&mut upload, secs(5), |path| {
                assert_eq!(path.cc.metrics().probe_inflight, None);
            });
            let delivered = (
                sim.path.delivery.delivered(),
                upload[0].path.delivery.delivered(),
            );
            if buffer == 2 {
                // Keep sharing through five more minimum RTT filter resets.
                // Use the same loss budget as the shallow media test.
                sim.compete(&mut upload, secs(50), |_| {});
                assert!(sim.path.delivery.lost() * 10 < sim.path.delivery.delivered());
            }
            delivered
        };
        assert_eq!(
            run(true),
            run(false),
            "cubic {cubic}, buffer {buffer}, late {late}"
        );
    }
}

/// Eight staggered CUBIC uploads can hold a queue across several ProbeRTTs.
/// A late joiner has never seen the empty link.
#[test]
fn sharing_across_min_rtt_resets() {
    let mut link = Link::new(750_000, ms(40));
    link.buffer = ms(200);
    let mut uploads = std::array::from_fn::<_, 8, _>(|_| {
        let cc = Arc::new(crate::cubic::Config::default()).build(init(MSS as u16));
        Sim::new(cc, link.clone(), Source::Idle)
    });
    let mut sim = Variant::Kbr.sim(link, Source::Idle);
    for i in 0..uploads.len() {
        uploads[i].source = Source::Bulk;
        sim.compete(&mut uploads, ms(310), |_| {});
    }
    sim.compete(&mut uploads, secs(5), |_| {});
    sim.source = MEDIA;
    sim.compete(&mut uploads, secs(5), |_| {});
    assert!(sim.path.delivery.lost() > 0);
    sim.fill_probes = true;
    let mut opportunities = 0;
    for _ in 0..5 {
        sim.compete(&mut uploads, secs(10), |path| {
            opportunities += usize::from(path.cc.metrics().probe_inflight.is_some());
        });
    }
    // #12179 on main allowed 30 ACKs with room to probe over these five
    // windows. Forgetting the path minimum at each reset allowed 114.
    assert!(opportunities <= 30, "{opportunities}");
}

/// The first round in Down still takes feedback from a filled Up. Neither
/// shortcut into Refill may carry that permission into the next probe.
fn early_refill(spurious: bool) {
    use super::{Bbr3, BbrState, ProbeBwSubstate, ProbeFill};

    let now = Instant::ZERO;
    let mut bbr = Bbr3::new(Variant::Kbr.config(), init(MSS as u16));
    bbr.full_bw_reached = true;
    bbr.start_probe_bw_up();
    bbr.check_probe_loss = true;
    bbr.maybe_fill_probe_bw_up(now);
    bbr.on_probe_filled(0, &mut crate::Delivery::default());
    bbr.start_probe_bw_down(now);
    assert_eq!(bbr.bw_probe_fill, ProbeFill::Filling);
    if spurious {
        bbr.undo_state = Some(BbrState::ProbeBw(ProbeBwSubstate::Up));
        bbr.on_spurious_loss();
    } else {
        bbr.prev_probe_precautionary = true;
        bbr.round_start = true;
        bbr.update_probe_bw_cycle_phase(0, now);
    }
    assert_eq!(bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Refill));
    bbr.round_start = true;
    bbr.update_probe_bw_cycle_phase(0, now);
    assert_eq!(bbr.state, BbrState::ProbeBw(ProbeBwSubstate::Up));
    bbr.maybe_fill_probe_bw_up(now);
    assert_eq!(bbr.bw_probe_fill, ProbeFill::Waiting);
    bbr.maybe_fill_probe_bw_up(now.saturating_add(bbr.bw_probe_wait + ms(1)));
    assert_eq!(bbr.bw_probe_fill, ProbeFill::Available);
}

#[test]
fn precautionary_refill_waits_for_duplicates() {
    early_refill(false);
}

#[test]
fn spurious_refill_waits_for_duplicates() {
    early_refill(true);
}

/// Receive timestamps take over queue detection, but a low-delay media loss
/// must still enter recovery without locking out duplicate probes.
#[test]
fn delay_bound_keeps_media_loss_discount() {
    use crate::{Ack, Acked, Delivery, Lost, Packet, Sent};

    let mut config = Config::kbr();
    config.delay_bound(true);
    let mut bbr = super::Bbr3::new(Arc::new(config), init(1200));
    let mut delivery = Delivery::default();
    let mut now = Instant::ZERO;
    for i in 1..=3 {
        let sent = Sent::new(now, 1200, 1200);
        let mut packet = delivery.on_sent(sent);
        bbr.on_sent(sent, &mut packet);
        let mut acked = Acked::new(now, 1200, packet);
        acked.received = Some(ms(i * 40));
        now = now.saturating_add(ms(40));
        let packets = [acked];
        let ack = Ack::new(now, &packets, 0, ms(40));
        delivery.on_ack(&ack);
        bbr.on_ack(ack, &mut delivery);
    }
    assert!(bbr.delay.as_ref().unwrap().active());
    let packet = Packet {
        tx_in_flight: 6000,
        is_app_limited: true,
        ..Packet::default()
    };
    bbr.process_lost_packet(
        &Lost::new(now, 1200, packet),
        now.saturating_add(ms(40)),
        1200,
        false,
    );
    assert!(bbr.in_recovery);
    assert!(!bbr.loss_in_round);
    assert!(bbr.probe_rtt_congested.is_none());
}
