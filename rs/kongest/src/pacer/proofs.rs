use super::*;

#[kani::proof]
fn capacity_bounds() {
    let mtu: u16 = kani::any();
    kani::assume(mtu >= 1200);
    let capacity = rate_capacity(kani::any(), mtu);
    assert!((u64::from(mtu)..=MAX_BURST_SIZE * u64::from(mtu)).contains(&capacity));
}

// Every valid bucket, including a datagram sent past the burst budget.
// Spending and earning cannot create credit or retain both debt and tokens.
#[kani::proof]
fn repayment() {
    let mut p = Pacer {
        capacity: kani::any(),
        tokens: kani::any(),
        debt: kani::any(),
        refill: Refill {
            since: Instant::ZERO,
            speed: None,
            credited: 0,
        },
        last_window_inputs: None,
    };
    kani::assume(p.capacity <= MAX_BURST_SIZE * u64::from(u16::MAX));
    kani::assume(p.tokens <= p.capacity && p.debt <= p.capacity.max(u64::from(u16::MAX)));
    kani::assume(p.tokens == 0 || p.debt == 0);
    let bytes: u16 = kani::any();
    let earned: u64 = kani::any();
    let balance = i128::from(p.tokens) - i128::from(p.debt) - i128::from(bytes);
    let charged = balance.max(-i128::from(p.capacity.max(bytes.into())));
    p.on_transmit(bytes);
    p.credit(earned);
    assert_eq!(
        i128::from(p.tokens) - i128::from(p.debt),
        (charged + i128::from(earned)).min(p.capacity.into())
    );
    assert!(p.tokens == 0 || p.debt == 0);
}
