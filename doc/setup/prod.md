---
title: Production Deployment
description: Run moq-relay publicly with TLS, authentication, Linux tuning, and zero-downtime upgrades
---

# Production Deployment

A public relay needs (see [Hosting & proxies](/setup/hosting) for Docker/Kubernetes, reverse proxy pitfalls, and local dev TLS):

1. A stable hostname with **UDP** forwarded for QUIC/WebTransport and **TCP** for HTTPS and the WebSocket fallback, both on port 443.
2. A publicly trusted TLS certificate (e.g. Certbot or cert-manager); `moq-relay` reloads cert files automatically on renewal.
3. Explicit [authentication](/guide/auth) (never leave `public = ""` in production).
4. `[internal]` (`/metrics`, `/nodes`, `/sessions`) bound to loopback or a private network.
5. Tuned Linux UDP buffers and transmit queues (below).

```toml
[listen]
bind = "[::]:443"

[listen.tls]
cert = "/var/lib/moq-relay/cert.pem"
key = "/var/lib/moq-relay/key.pem"

# HTTPS and WebSocket fallback on TCP, with the same certificate
[web.https]
listen = "[::]:443"

[auth]
url = "http://127.0.0.1:4440/"

[internal]
listen = "127.0.0.1:9101"
```

Don't drop `[web.https]`: Safari, iOS, and Firefox before 153 reach the relay only through the WebSocket fallback on TCP 443.

Only root can read `/etc/letsencrypt/live`, and the packaged service runs as the `moq-relay` user, so have a [Certbot deploy hook](/setup/install#running-moq-relay-as-a-systemd-service) copy each renewal to `/var/lib/moq-relay`.

Supervise the reference auth server alongside the relay (the `moq` package's `moq-auth` service does):

```bash
moq auth serve --key /etc/moq/public.jwk
```

See [Configuration](/bin/relay/config) for every option.

## Socket buffers

`moq-relay` requests 8 MiB UDP socket buffers. Raise the Linux kernel limits:

```bash
printf 'net.core.rmem_max = 8388608\nnet.core.wmem_max = 8388608\n' | sudo tee /etc/sysctl.d/99-moq-relay.conf
sudo sysctl --system
```

## Transmit queues

On multi-queue Linux NICs (such as cloud VM `virtio-net`), XPS picks a TX queue per CPU, which can reorder packets from a shared runtime and trigger spurious QUIC loss. Clear the XPS maps (persisted via boot unit or udev rule) so the kernel hashes per flow instead:

```bash
for map in /sys/class/net/eth0/queues/tx-*/xps_cpus; do echo 0 | sudo tee "$map"; done
```

## Upgrades

On Linux, enable zero-downtime restarts ([`[handoff]`](/bin/relay/config#handoff)) so the new relay inherits the listening sockets and serves new sessions while the old process drains existing ones:

1. Leave `[runtime] workers` unset, or set a count. On Linux it defaults to `"auto"`; handoff refuses `"shared"`.
2. Install the packaged systemd drop-in (`/usr/share/moq-relay/handoff.conf`):

```bash
sudo mkdir -p /etc/systemd/system/moq-relay.service.d
sudo cp /usr/share/moq-relay/handoff.conf /etc/systemd/system/moq-relay.service.d/
sudo systemctl daemon-reload
```

The drop-in runs `moq-relay --handoff-supervise` with `RestartKillSignal=SIGUSR2` and `KillMode=process`. The first restart launches the supervisor and cuts existing sessions. After it, `systemctl restart moq-relay` hands off live sockets without cutting them, but wait for the previous relay to finish draining before restarting again: a relay whose predecessor is still draining refuses a successor. On NixOS, set `services.moq-relay.handoff = true`.

## Scaling out

[Measure idle memory and delivery cost](/benchmarks#relay-sizing) on your
hardware, then simulate a reconnect burst. The [weekly scorecard](https://git.moq.dev/bench/)
tracks in-memory rounds. Budget egress for the bitrate each viewer receives.

For multi-region fan-out and redundancy, [cluster relays](/bin/relay/cluster)
behind DNS, anycast, or a load balancer. Probe [`/ready`](/bin/relay/http#public)
to exclude draining relays. Use `/health` for liveness. For managed infrastructure,
see [moq.pro](https://moq.pro).

## Verify

- Publish from outside the network with [`moq`](/bin/cli) and a signed JWT.
- Play back with [`<moq-watch>`](/lib/js/watch) or `moq play`.
- Check [`/health`, `/ready`, and `/metrics`](/bin/relay/http) and confirm the startup log has a `listening` line for each QUIC, HTTP, and HTTPS address and no `UDP receive buffer is smaller than requested` warning.
