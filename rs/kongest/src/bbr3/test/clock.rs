use super::*;

/// On a path whose round trips the clock cannot see, ACKs held across long waits (a simulator
/// running time from timer to timer, or an outage) leave samples of bytes per second, which
/// end Startup and pace a packet minutes apart. The first ACK back within one clock tick, such
/// as a keep-alive's, must restore a rate that sends the queued packet at once.
#[test]
fn pacing_recovers_on_an_ack_within_one_clock_tick() {
    let mut bbr = Driver::new(Arc::new(Config::default()), 1200);
    let mut now = Instant::now();
    let wait = Duration::from_secs(15);
    let mut pn = 0;
    while !bbr.full_bw_reached {
        assert!(pn < 10, "Startup never ended");
        let sent = now;
        bbr.send(sent, 30, pn);
        now = now.saturating_add(wait);
        bbr.ack(now, sent, 30, pn);
        bbr.end_acks(now, 0, false);
        pn += 1;
    }
    assert_eq!(bbr.max_bw, 2.0);

    // The bucket's burst goes, and the next packet waits minutes.
    bbr.send(now, 1200, pn);
    pn += 1;
    let held = bbr.pace(now, 1200).expect("a 2 B/s pace holds a packet");
    assert!(
        held >= now.saturating_add(Duration::from_secs(60)),
        "held until {held:?}"
    );

    // A keep-alive answered at the instant it went, the burst still in flight.
    bbr.on_app_limited(1200);
    bbr.send(now, 30, pn);
    bbr.ack(now, now, 30, pn);
    bbr.end_acks(now, 1200, true);
    let next = bbr.pace(now, 1200);
    assert!(
        next.is_none_or(|at| at <= now.saturating_add(Duration::from_millis(1))),
        "held until {next:?} at {} B/s",
        bbr.pacing_rate
    );
}
