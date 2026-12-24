#!/usr/bin/env bash
# Sweep Miri scheduler seeds over kio's and moq-net's thread-spawning unit tests.
# Use sh/rs/miri-seeds.sh [SEEDS] with nightly Rust. A pass covers only the sampled schedules.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

seeds=${1-8}
if [[ ! $seeds =~ ^[1-9][0-9]*$ ]]; then
    echo "rs: the Miri seed count must be a positive integer" >&2
    exit 2
fi
COMPONENTS=miri,rust-src source sh/rs/nightly.sh

# Every kio library test that spawns a thread or a Tokio worker (grep `rs/kio/src/` for
# `thread::` and `new_multi_thread`). The count below catches renames.
kio_tests=(
    channel::tests::racing_publishes_and_closes_wake_every_waiter
    clock::captured::tests::a_paused_runtime_reads_the_same_everywhere
    clock::deadline::test::a_queue_keeps_its_own_wall
    clock::deadline::test::entering_nests
    clock::installed::tests::advance_wakes_a_parked_timer
    clock::installed::tests::an_entered_queue_keeps_the_installed_clock
    clock::random::tests::the_host_seed_holds_while_draws_move
    clock::runtime::tests::threads_share_one_origin
    clock::sim::tests::the_probe_fails_a_wake_from_another_thread
    clock::sim::tests::the_probe_fails_a_wake_from_another_thread_as_the_root_finishes
    task::tests::a_wake_during_thread_teardown_reaches_the_owner
    task::tests::concurrent_wakes_are_never_lost
    tests::consumer_creation_with_existing_demand_does_not_relock
    waiter::test::threads_share_a_waiter_past_its_records
    weak::test::upgrade_never_wins_a_closing_channel
)

# moq-net has both scoped and unscoped thread spawns. The publisher test uses the
# group log, which reaches crossbeam-epoch and needs the same flags as kio's log.
net_tests=(
    model::frame::tests::a_delivery_attaching_mid_write_publishes_one_payload
    model::frame::tests::growing_buffer_reads_across_threads
    model::frame::tests::simultaneous_deliveries_publish_one_segmented_payload
    stats::tests::snapshot_and_report_transfer_counters_once
    test_tracing::tests::counts_only_this_threads_warns
)

mkdir -p .tmp
out=$(mktemp .tmp/miri-seeds.XXXXXX)
trap 'rm -f "$out"' EXIT
run() {
    local package=$1 features=$2 count
    shift 2
    count=$#
    cargo miri test --locked -p "$package" --features "$features" --lib -- --exact "$@" 2>&1 | tee "$out"
    # Seeds run in parallel, so their result lines can interleave: match loosely.
    grep -Eq "ok\. $count passed" "$out" || {
        echo "rs: expected $count tests per seed in $package: $*" >&2
        exit 1
    }
}

echo "seeds 0..$seeds"
miri_seeds="-Zmiri-many-seeds=0..$seeds"
# Stacked Borrows with leak checking.
MIRIFLAGS="$miri_seeds" run kio '' "${kio_tests[@]}"
MIRIFLAGS="$miri_seeds" run moq-net async "${net_tests[@]}"

# Tree Borrows and no leak check for the global collector, as in sh/rs/miri.sh.
epoch_flags="$miri_seeds -Zmiri-tree-borrows -Zmiri-ignore-leaks"
MIRIFLAGS="$epoch_flags" run kio '' log::trace::concurrent_readers_see_every_entry
MIRIFLAGS="$epoch_flags" run moq-net async ietf::publisher::range_tests::subscribe_ok_reports_a_staged_replay
