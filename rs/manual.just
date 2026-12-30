# Recipes of `just rs` that no diff's gate runs: device and long-running suites, proofs,
# fuzzing, coverage, benchmarks, and packaging. rs/justfile imports them, and runs them from
# the repository root like its own. A recipe `just check`, `just ci`, or `just rs features`
# runs belongs in rs/justfile, where a change to it checks the whole workspace.

# Model-check a TLA+ spec with TLC, e.g. `just rs tla kixel-net/verify/warm/WarmSettle.tla
# -config rs/kixel-net/verify/warm/Drones.cfg`. Omit `-config` for one named after the spec, and pass
# `../<path>.tla` for a spec outside `rs/`, such as a generated one in `.tmp/`.
# sh/tlc.py says how a run shares the host.
tla spec *args:
    python3 sh/tlc.py rs/{{ spec }} {{ args }}

# Stream V4L2 capture from the kernel's vivid virtual camera (`sudo modprobe vivid`
# first), and reload the module under a camera watch (passwordless sudo);
# without one the tests skip, or fail under CI_STRICT.
v4l2:
    just rs test -p moq-video --no-default-features --features capture --lib --run-ignored only -E 'test(/^capture::v4l2::tests::vivid::/) | test(/^capture::cameras_linux::vivid::/)'

# List, picture, and watch windows on a private Xvfb server with no window manager.
x11-list:
    xvfb-run -a -s "-screen 0 1920x1080x24 -nolisten tcp" just rs test -p moq-video --no-default-features --features capture --lib --run-ignored only -E 'test(/^capture::x11::tests::xvfb::/) - test(xvfb_picture_cost)'

# Measure what one display picture costs on the current X11 display.
x11-picture-cost:
    just rs test --release -p moq-video --no-default-features --features capture --lib --run-ignored only --no-capture -E 'test(xvfb_picture_cost)'

# Run the Windows.Graphics.Capture matrix on an interactive Windows desktop with a
# GPU and a Media Foundation H.264 encoder. It opens, resizes, minimizes, and
# closes its own test windows and moves the mouse, so leave the desktop alone.
wgc:
    just rs test -p moq-video --features capture,openh264 --lib --run-ignored only --test-threads 1 -E 'test(/wgc_/)'

# Compare SHM and GetImage through production capture on the current X11 display.
x11-bench:
    just rs test --release -p moq-video --no-default-features --features capture -E 'test(x11_capture_workload)' --run-ignored only --no-capture

# Compare RGB conversion allocation separately, without an X server.
x11-rgb-bench:
    just rs test --release -p moq-video --no-default-features --features capture -E 'test(x11_rgb_workload)' --run-ignored only --no-capture

# Follow the cursor of an isolated virtual X server, whose pointer the tests move.
x11-cursor:
    xvfb-run -a -s "-screen 0 1280x720x24 -nolisten tcp" just rs test -p moq-video --no-default-features --features capture --lib --run-ignored only --test-threads 1 -E 'test(/^capture::x11::cursor::test::x11_cursor_/)'

# Follow the cursor of a Mac whose terminal has the Screen Recording permission,
# over a test window. It moves the mouse, so leave the desktop alone.
macos-cursor:
    just rs test -p moq-video --no-default-features --features capture --lib --run-ignored only --test-threads 1 -E 'test(/^capture::screencapture::cursor::test::screen_cursor_/)'

# Leave this process's own windows out of a display capture, on an unlocked Mac whose
# terminal has the Screen Recording permission. It opens windows in the bottom left of
# the main display.
macos-exclude-self:
    just rs test -p moq-video --no-default-features --features capture --test exclude_self --run-ignored only

# Use an isolated virtual X server and retain paired measurements for comparison.
x11-bench-ci:
    #!/usr/bin/env bash
    set -euo pipefail
    log="${MOQ_X11_BENCH_LOG:-.tmp/x11-capture-benchmark.log}"
    mkdir -p "$(dirname "$log")"
    {
        git rev-parse HEAD
        rustc --version
        xvfb-run -a -s "-screen 0 1920x1080x24 -nolisten tcp" just rs x11-bench
        xvfb-run -a -s "-screen 0 1920x1080x24 -nolisten tcp" just rs x11-picture-cost
        just rs x11-rgb-bench
    } 2>&1 | tee "$log"

# Needs nightly with miri and rust-src. Weekly runs the selection in .config/nextest.toml.

# Run kio's and moq-net's hand-written in-memory unsafe under Miri.
[positional-arguments]
miri *args:
    bash sh/rs/miri.sh "$@"

# Run thread-spawning unit tests in kio and moq-net across Miri scheduler seeds (nightly with miri). A pass covers only the sampled schedules.
[positional-arguments]
miri-seeds seeds="8":
    bash sh/rs/miri-seeds.sh "$1"

# Run ThreadSanitizer on Linux x86_64 (nightly with rust-src). Select core, relay, media or all.
[positional-arguments]
tsan suite="all":
    bash sh/rs/tsan.sh "$1"

# Prove transport, congestion control, moq-auth path splitting, kixel-net's route and claim steps against the
# route algebra, and moq-net's Kani harnesses: the varint codecs, the
# `Decoder` primitives, the lite size prefix and timestamp deltas, and the `varint` fuzz
# body, each for every input up to its stated bound. Run it in `nix develop .#kani` (Linux
# only), which pins Kani for Weekly too (nix/kani.nix); a proof that stops finishing in
# minutes is narrowed, never given a longer timeout. Pass a crate to prove only it (`just ci`
# picks the ones a diff reaches, and Weekly runs one matrix job per crate); a new crate registers
# here, in sh/dispatch.d/proofs.sh, in quest.toml, and in suite-kani.yml. Harnesses run
# QUEST_WORKERS at a time, which needs Kani's terse output. It calls
# `cargo-kani` because `cargo kani` prefers a rustup install in ~/.cargo/bin over the shell's.
[positional-arguments]
kani crate="":
    #!/usr/bin/env bash
    set -euo pipefail
    crates=(kongest kuic kuic-sock moq-uring moq-auth moq-net kixel-net)
    # shellcheck source=/dev/null
    source sh/workers.sh
    args=(--target-dir "${CARGO_TARGET_DIR:-target}/kani" --jobs "$(moq_workers)" --output-format terse)
    prove() {
        case "$1" in
            kongest) cargo-kani -p kongest "${args[@]}" ;;
            kuic) cargo-kani -p kuic "${args[@]}" ;;
            kuic-sock) cargo-kani -p kuic-sock "${args[@]}" ;;
            moq-uring) cargo-kani -p moq-uring --lib --no-default-features "${args[@]}" ;;
            moq-auth) kani rs/moq-auth/verify/path.rs "${args[@]}" ;;
            moq-net) cargo-kani -p moq-net --features _fuzz "${args[@]}" ;;
            kixel-net) cargo-kani -p kixel-net "${args[@]}" ;;
            *) echo "unknown Kani crate '$1'; expected one of: ${crates[*]}" >&2; exit 2 ;;
        esac
    }
    if [ -n "${1:-}" ]; then
        prove "$1"
    else
        for crate in "${crates[@]}"; do prove "$crate"; done
    fi

# Prove kio channel, kongest pacer, moq-net frame and timestamp, and relay cache budget invariants. Needs
# Verus: run it in `nix develop .#verus` (Linux only). Each verify package builds its crate's
# sources with `vstd`, which the crate itself never depends on. Pass a crate to prove only it, as
# `just ci` does for the ones a diff reaches; a new crate registers here, in
# sh/dispatch.d/proofs.sh, and in quest.toml.
[positional-arguments]
verify crate="":
    #!/usr/bin/env bash
    set -euo pipefail
    crates=(kio kongest moq-net moq-relay)
    prove() {
        local package
        case "$1" in
            kio | kongest | moq-relay) package=verify ;;
            moq-net) package=verify-verus ;;
            *) echo "unknown Verus crate '$1'; expected one of: ${crates[*]}" >&2; exit 2 ;;
        esac
        cargo verus verify --locked --manifest-path "rs/$1/$package/Cargo.toml" --target-dir "${CARGO_TARGET_DIR:-target}/verus"
    }
    if [ -n "${1:-}" ]; then
        prove "$1"
    else
        for crate in "${crates[@]}"; do prove "$crate"; done
    fi

# Run the kuic simulation's random workloads and multipath schedules from a fresh seed, each datagram checked against QUIC's rules, printing the settings that replay it, then the bandwidth probe's acceptance suite, the receive-timestamps comparison, and the realtime controllers' comparison.
quic-sim:
    #!/usr/bin/env bash
    set -euo pipefail
    export MOQ_QUIC_SEED=${MOQ_QUIC_SEED:-$((RANDOM << 15 | RANDOM))}
    export MOQ_QUIC_CASES=${MOQ_QUIC_CASES:-4096}
    echo "MOQ_QUIC_SEED=$MOQ_QUIC_SEED MOQ_QUIC_CASES=$MOQ_QUIC_CASES"
    # Release keeps the sweep inside nextest's hang budget; the checks stay on so it still catches what a debug run would.
    export CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true
    bash sh/rs/nextest.sh cargo nextest run --locked --release -p kuic --lib -E 'test(/^tests::sim::/)'
    # The multipath schedules, a quarter as many, as each is a whole connection over several paths: 4,096 take one test about 27 s, near nextest's slow mark. Replay a failure with the settings echoed above, or the test's own printed ones on the test alone.
    MOQ_QUIC_CASES=$(((MOQ_QUIC_CASES + 3) / 4)) bash sh/rs/nextest.sh cargo nextest run --locked --release -p kuic --lib -E 'test(/^tests::path_schedules::/)'
    # Exhaust the larger receive-credit graphs with the same assertions as the fast guard checks.
    bash sh/rs/nextest.sh cargo nextest run --locked --release -p kuic --lib --run-ignored only -E 'test(/^connection::streams::lease::model::/)'
    # The bandwidth probe's acceptance suite, over fixed seeds, and the guards logging KBR's ProbeRTT skip and simulcast probing against controls without them: the merge gate runs only its short cases.
    bash sh/rs/nextest.sh cargo nextest run --locked --release -p kuic --lib --run-ignored only --success-output immediate -E 'test(/^tests::probe::/)'
    # SCReAMv2's queue, throughput and reaction on sim replicas of the cellular presets, beside BBR3.
    bash sh/rs/nextest.sh cargo nextest run --locked --release -p kuic --lib --run-ignored only --no-capture -E 'test(/^tests::scream::/)'
    # Forward delay against RTT as a queue-growth signal, deterministic in the simulation.
    bash sh/rs/nextest.sh cargo nextest run --locked --release -p kuic --lib --run-ignored only --no-capture -E 'test(/^tests::receive_ts::/)'
    # A trunk through a 5 s outage of either or both directions, short-queued and bufferbloated, graded on the relay matrix's `moq export ts --delay`s: when the path back is heard, what missed each delay, the backlog delivered, and the smoothed RTT after.
    bash sh/rs/nextest.sh cargo nextest run --locked --release -p kuic --lib --run-ignored only --no-capture -E 'test(=tests::outage::measure)'
    # Adaptive ACK_FREQUENCY against the sender without it, over bufferbloated paths of 1 to 16 BDPs and 10 to 200 ms RTTs: ACK packets, frame delay, and bulk transfer time. The single runs are Callgrind's entry points.
    RUST_LOG=info bash sh/rs/nextest.sh cargo nextest run --locked --release -p kuic --lib --run-ignored only --no-capture -E 'test(/^tests::ack_frequency::(sweep|once_)/)'
    # A hundred bulk transfers on one relay connection, past its live-edge budget: the highest-priority ones arrive losslessly. The merge gate runs three.
    bash sh/rs/nextest.sh cargo nextest run --locked --release -p moq-relay --features _test --test integration --run-ignored only -E 'test(/^quic_sim::many_/)'
    # Each realtime congestion controller against BBR3 over sim replicas of the cellular presets: queueing delay, throughput, reaction to the drop, and share beside CUBIC.
    bash sh/rs/nextest.sh cargo nextest run --locked --release -p kuic --lib --run-ignored only --no-capture -E 'test(/^tests::realtime::/)'

# Prove the FFI simulcast publisher disables and resumes over a shaped BBR3 uplink.
rung-disable:
    just rs test -p moq-ffi --lib --run-ignored only --no-capture -E 'test(/^test::rung::/)'

# Prove `moq-watch` switches a two-rung ladder down and back up over a bufferbloated receiver leg.
watch-shaped:
    just rs test -p moq-watch --lib --run-ignored only --no-capture -E 'test(/^player::test::shaped::/)'

# Run moq-cli's `moq export` process tests, which feed a real relay and wait out follows in real time.
[positional-arguments]
cli-export *args:
    just rs test -p moq-cli --bin moq --run-ignored only -E 'test(/^integration::export::/)' "$@"

# Probe every segment moq-hls serves with ffprobe against its HLS playlists.
[positional-arguments]
hls-conformance *args:
    just rs test -p moq-hls --test integration --run-ignored only -E 'test(/^conformance::/)' "$@"

# Exercise small connection and stream receive windows over real QUIC sockets.
quic-stress:
    just rs test -p moq-tokio --lib --run-ignored only -E 'test(/^quic::driver::tests::stress_/)'

# Render CPU frames and export them for encoding through wgpu on Mesa's software
# Vulkan driver, so no GPU is needed.
render-sw:
    #!/usr/bin/env bash
    set -euo pipefail
    mesa=$(nix build --inputs-from . --no-link --print-out-paths nixpkgs#mesa)
    loader=$(nix build --inputs-from . --no-link --print-out-paths nixpkgs#vulkan-loader)
    icd=("$mesa"/share/vulkan/icd.d/lvp_icd.*.json)
    LD_LIBRARY_PATH="$loader/lib" VK_DRIVER_FILES="${icd[0]}" \
        just rs test -p moq-video --features render --lib --run-ignored only \
        -E 'test(/^render::renderer::tests::(the_declared_color_space_beats_the_size_guess|cpu_frames_survive_the_round_trip|config_size_overrides_the_frame_size|packed_frames_ignore_alpha|an_oversized_frame_is_refused|an_unimportable_gpu_frame_is_refused|the_output_follows_the_device)$/) | test(/^render::import::tests::/)'
    # Mesa's software driver exports no memory, so this covers the readback route.
    LD_LIBRARY_PATH="$loader/lib" VK_DRIVER_FILES="${icd[0]}" \
        just rs test -p moq-video --features render,openh264 --lib --run-ignored only -E 'test(/^render::(readback::|export::(nv12::)?)tests::/)'

# Run the ignored mDNS tests, which multicast on the host's network interfaces.
multicast:
    just rs test -p moq-tokio --lib --run-ignored only -E 'test(=mdns::tests::same_app_peers_find_each_other) | test(/^mdns::tests::daemon_/)'
    just rs test -p moq-relay --run-ignored only -E 'test(/^lan_mesh::/)'

# Run the long TS recovery arms; a failing arm keeps its export and ledgers under $HARNESS_RUNS.
ts-recovery:
    just rs test -p moq-mux --test ts --run-ignored only -E 'test(/^recovery::long_/)'

# Mutate AAC and AC-3 input into moq-audio's decoders from a fresh seed; a failing test prints the seed it drew.
audio-sweep:
    just rs test --profile=sweep -p moq-audio --lib --run-ignored only -E 'test(hostile_sweep)'

# Run moq-audio's ignored device tests: output devices against a private PulseAudio
# null sink, and system and per-application capture against a private PipeWire.
# moq-video's portal session capture runs against a private PipeWire too.
# Each runs even when another fails.
audio-devices:
    #!/usr/bin/env bash
    set -euo pipefail
    source sh/checks.sh
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    run python3 test/lib/pulse.py --dir "$dir/run" -- \
        just rs test -p moq-audio --features capture,playback,pulseaudio,filter --run-ignored only -E 'not test(/benchmark_|hostile_sweep/)'
    run python3 test/lib/pipewire.py --dir "$dir/pw" -- \
        just rs test -p moq-audio --features capture,pipewire --run-ignored only -E 'test(/^capture::pipewire::/)'
    run python3 test/lib/pipewire.py --dir "$dir/video" -- \
        just rs test -p moq-video --features pipewire --lib --run-ignored only -E 'test(/^capture::pipewire::session_test::/)'
    # Outside the audio wrappers, which clear DISPLAY.
    finish

# Compare a moq-net wire corpus with js/net after `just js install frozen`.
[positional-arguments]
fuzz-corpus target dir:
    #!/usr/bin/env bash
    set -euo pipefail
    export MOQ_CORPUS
    MOQ_CORPUS=$(mktemp)
    trap 'rm -f "$MOQ_CORPUS"' EXIT
    cargo run --locked --manifest-path rs/moq-net/Cargo.toml --features _fuzz --example fuzz-corpus -- "$1" "$2" > "$MOQ_CORPUS"
    bun test ./js/net/src/lite/corpus.test.ts

# Needs nightly and cargo-fuzz; CI replays the corpus on stable through each
# crate's own tests instead. See fuzz/Cargo.toml and the README in each rs/<crate>/fuzz/.

# Fuzz a target in fuzz/fuzz_targets/<crate>/ by name: `just rs fuzz lite -- -max_total_time=300`.
# `just rs fuzz --minimize lite` shrinks its corpus instead.
[positional-arguments]
fuzz target *args:
    sh/rs/fuzz.sh "$@"

# No threshold: the report is for finding untested paths, not gating.
# The LLVM tools come from the toolchain's `llvm-tools`.

# Report native workspace or one crate's coverage under target/coverage/<crate>.
coverage crate="workspace":
    bash sh/rs/coverage.sh '{{ crate }}'

# Build the tarballs `release` would publish: every workspace crate version crates.io lacks.
verify-packages:
    python3 sh/rs/verify-packages.py

# The publish skips building each tarball, so `verify-packages` must pass first, on the commit
# release-plz publishes: a merged release PR's last commit, else HEAD.

# Publish crates and their git tags, then propose the next release.
release:
    sh/rs/release.sh

# Create missing tags of published crates: `just rs release-tags kuic@0.1.6`, or the workspace's versions.
[positional-arguments]
release-tags *versions:
    python3 sh/rs/release-tags.py "$@"

# Build a .deb or .rpm locally: `just rs package moq-relay deb`.
package crate packager:
    sh/rs/package.sh {{ crate }} {{ packager }}

# Build and package a workspace binary as a release tarball.
[positional-arguments]
package-binary *args:
    sh/rs/package-binary.sh "$@"

# Build and package a workspace binary as a Windows .zip.
[positional-arguments]
package-windows *args:
    sh/rs/package-windows.sh "$@"

# Render an nfpm config from the environment and build a .deb or .rpm: CONFIG PACKAGER OUTPUT.
[positional-arguments]
package-nfpm *args:
    sh/rs/package-nfpm.sh "$@"

# Build and package the moq-ffi native libraries, or only its bindings.
[positional-arguments]
package-ffi *args:
    rs/moq-ffi/build.sh "$@"

# Report the raw and deflated bytes of moq-ffi's release libraries for each target (default:
# the host), which Nightly tracks per target. Run it before and after a change that may grow them.
[positional-arguments]
ffi-size *targets:
    sh/size/ffi.sh "$@"

# Build and package libmoq.
[positional-arguments]
package-libmoq *args:
    rs/libmoq/build.sh "$@"

# Build and package the moq-gst GStreamer plugin.
[positional-arguments]
package-gst *args:
    rs/moq-gst/build.sh "$@"

# Load a packaged moq-gst plugin into the host's GStreamer and find its elements.
[positional-arguments]
gst-smoke *args:
    rs/moq-gst/smoke.sh "$@"

# Count the deterministic benches' instructions under SwoleSim, swole's simulator
# (x86-64 Linux), as CI's nightly count does: `just rs instructions run --out metrics.json`,
# `just rs instructions compare <base>` for each bench's change since a commit, `just rs
# instructions inspect <benchmark> [<base>]` for where its cost is, or `just rs instructions fingerprint`. `--benchmarks <file>` counts, and builds the targets of, only the
# benchmarks it names; bench/weekly/README.md has the rest.
[positional-arguments]
instructions *args:
    sh/rs/instructions.sh "$@"

# Run the tests the arguments select in a release build, printing their output; benchmarks add `--run-ignored only`.
[positional-arguments]
bench-tests *args:
    bash sh/rs/nextest.sh cargo nextest run --locked --release --success-output immediate "$@"
