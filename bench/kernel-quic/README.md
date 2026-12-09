# Kernel QUIC vs kuic

Compares Linux's in-kernel QUIC ([lxin/quic](https://github.com/lxin/quic), the out-of-tree module whose first half was queued for Linux 7.5) against kuic, on the same impaired path inside a VM.

The kernel module only builds against the VM's kernel, so the whole matrix runs in a NixOS VM with two network namespaces joined by a veth pair.
Only the relative numbers mean anything: a veth inside a VM is not a NIC.

```bash
nix develop --command just bench-kernel-quic            # every case, 3 times
nix develop --command just bench-kernel-quic 'media-'   # a regex over case names
KQ_REPS=5 nix develop --command just bench-kernel-quic  # more repetitions
```

It needs KVM, and user namespaces for virtiofsd, so run it outside any command sandbox.
Results land in `.tmp/kernel-quic/<time>/`: `summary.md`, `summary.json`, the host's load average before and after, and each repetition's CSVs, logs, kernel QUIC SNMP counters, sender veth counters, and VM-wide CPU time under `results/<case>/<rep>/`.
The matrix repeats whole (`KQ_REPS`, default 3), so host load drifting during a run spreads across every case, and the summary reports each metric's median with its range.
The VM's four vCPUs compete with everything else on the host, and the bulk numbers move with host load.

The VM pins `clocksource=kvm-clock`, and the matrix fails if the guest runs any other clock.
Under host load the clocksource watchdog otherwise falls back to `acpi_pm`, whose every read traps to the host; that cost a quarter of both stacks' CPU and hit kernel QUIC, which stamps and paces every packet in the kernel, hardest.

## Matrix

- **Bulk**: one stream of 64 KiB writes for 10 s over a clean veth, at MTU 1500 and 9000, with each stack's controllers (kernel: Reno, Cubic; kuic: Cubic, BBR3). lxin's `perf_test` runs alongside as a reference for kernel QUIC (4 KiB writes, its maximum).
  kuic's MTU discovery probes up to the path's MTU, as kernel QUIC sends at the route's.
  The summary's bytes per packet is the sender veth's average: kuic's are UDP GSO batches, which a veth passes whole, so kuic skips segmentation on this path while kernel QUIC, which has no GSO, pays per packet.
- **Profiles**: the Cubic bulk case of each stack at each MTU once more, under `perf record -a -g` (the sampling costs throughput, so these runs stay out of the timed ones). `profile.txt` is self time by binary and symbol.
- **Media**: 4 Mbit/s at 30 fps in 1 s groups for 30 s, through 20 ms each way and a bottleneck of 6 Mbit/s, then 2 Mbit/s from 10 s, then 6 Mbit/s again from 20 s, with a 750 kB queue (bufferbloat: it queues until it drops).
  Kernel QUIC runs FIFO, with and without resetting stale groups; kuic runs equal priorities, newest-first, and newest-first with resets, under Cubic and BBR3.
  Cubic on both isolates the scheduler from the congestion controller.

Kernel QUIC is the [lxin/quic](https://github.com/lxin/quic) module pinned in [default.nix](default.nix), built against nixpkgs' newest kernel.

## Senders and receivers

Two implementations take the same flags and write the same CSV, so the runner treats them alike:

- `kquic` ([kquic.c](kquic.c)): kernel QUIC through `IPPROTO_QUIC` sockets and libquic's handshake.
- `quic-bench` ([moq-tokio example](../../rs/moq-tokio/examples/quic-bench.rs)): kuic through `moq_tokio::quic`.

The client always sends and the server always receives.
The server accepts one connection, records every frame, and exits when the client closes.

```
<bin> server --listen ADDR --cert PEM --key PEM --cc ALGO --out CSV
<bin> client --connect ADDR --ca PEM --cc ALGO --out CSV
             --duration SECS
             (--bulk --frame-size BYTES | --fps N --bitrate BPS --gop FRAMES --keyframe-ratio R)
             [--priority newest|equal] [--reset-after MS]
```

- `--cc`: `cubic`, `reno` (kernel only), `bbr3` (kuic only). An unsupported value exits nonzero.
- `--bulk`: one stream, frames of `--frame-size` written back to back for `--duration`.
- Media mode: `--fps` frames per second at an average of `--bitrate` bits per second. Each group of `--gop` frames is a new unidirectional stream. The first frame of a group is `--keyframe-ratio` times the size of the others, keeping the average bitrate.
  Frames are captured on a fixed schedule (`capture_ns`), never delayed by a blocked write; a write that blocks delays the frames behind it, which is the latency being measured.
- `--priority newest` makes each new group's stream more important than every older one; `equal` gives every stream the same priority. Kernel QUIC has no priority API, so `kquic` refuses `newest`.
- `--reset-after MS`: when a group starts, the sender resets every older group's stream whose first frame was captured more than `MS` ago and that the peer hasn't acknowledged in full. `0` never resets.
- Flow control: 16 MiB per stream, 64 MiB per connection, 1000 unidirectional streams, on both stacks.
  The sender buffers up to 10 MB unacknowledged (kuic's default send window; `SO_SNDBUF` for kernel QUIC), and kernel QUIC's `SO_RCVBUF` covers the connection window.
- After the last capture, the client waits up to 5 s for every stream to finish or be reset, then closes the connection with code 0 and exits 0. Frames still unsent by then are lost; the CSVs show which.
- The server writes its CSV once the connection closes, then exits 0.

### Wire format

Each frame on a stream is a 32-byte header followed by `size - 32` filler bytes:

| Field | Type |
| --- | --- |
| `size` | u32 LE, total frame bytes including the header |
| `reserved` | u32, zero |
| `group` | u64 LE |
| `frame` | u64 LE, index within the group |
| `capture_ns` | u64 LE, `CLOCK_MONOTONIC` on the sender |

Both ends run in one VM, so `CLOCK_MONOTONIC` is shared and `recv_ns - capture_ns` is the one-way latency.

### Output

The client writes one row per frame it captured, the server one row per frame it received in full (stamped when its last byte was read):

```
client: group,frame,size,capture_ns
server: group,frame,size,capture_ns,recv_ns
```

ALPN is `kq-bench`, and the client verifies the server as `localhost` against `--ca`.
