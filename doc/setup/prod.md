---
title: Production Deployment
description: Run moq-relay publicly with TLS, authentication, and host tuning
---

# Production Deployment

A public relay needs a reachable UDP port, a trusted certificate, and an
explicit access policy. Start from the local config and change these:

1. Give the relay a stable hostname and forward its UDP port (QUIC and WebTransport). Forward TCP too if you enable HTTPS or the WebSocket fallback.
2. Get a publicly trusted certificate from an external client or certificate manager, such as certbot or cert-manager. Generated certificates and disabled verification are for development.
3. Configure [authentication](/bin/relay/auth). Leave nothing anonymous unless you mean to.
4. Keep the operational endpoints (`/metrics`, `/nodes`) on the `[internal]` listener, bound to loopback or a private network.
5. Raise Linux UDP socket buffers (below).

```toml
[listen]
bind = "[::]:443"

[listen.tls]
cert = "/etc/letsencrypt/live/relay.example.com/fullchain.pem"
key = "/etc/letsencrypt/live/relay.example.com/privkey.pem"

# HTTPS and WebSocket fallback on TCP, using the same certificate as QUIC.
[web.https]
listen = "[::]:443"
cert = "/etc/letsencrypt/live/relay.example.com/fullchain.pem"
key = "/etc/letsencrypt/live/relay.example.com/privkey.pem"

[auth]
url = "http://127.0.0.1:4440/"

[internal]
listen = "127.0.0.1:9101"
```

Run the auth server on the same host and supervise it alongside the relay:

```bash
moq auth serve --key /etc/moq/public.jwk
```

It verifies each session's JWT; a session without one is refused. See
[Authentication](/bin/relay/auth) to define another access policy.

The certificate manager owns issuance and renewal. Give the relay read access
to the certificate chain and private key files.
Certificate files are watched and reloaded for new connections. See the
[configuration reference](/bin/relay/config) for every section.

## Socket buffers

The relay asks for 8 MiB UDP buffers and logs a warning when the kernel clamps
them. On Linux, raise the limits and persist them:

```bash
printf 'net.core.rmem_max = 8388608\nnet.core.wmem_max = 8388608\n' | sudo tee /etc/sysctl.d/60-moq.conf
sudo sysctl --system
```

macOS uses `kern.ipc.maxsockbuf`; Windows sizes each socket directly.

## Transmit queues

On a NIC with more than one transmit queue, such as a cloud VM's virtio-net,
Linux picks each packet's queue by the CPU that sends it (XPS). The shared
runtime sends a connection's packets from whichever worker polls it, so they
leave on different queues and arrive out of order, often farther than QUIC
tolerates, so it declares them lost: retransmits, a lower sending rate, and
late groups. Clear the maps so the kernel picks a queue per flow instead:

```bash
for map in /sys/class/net/eth0/queues/tx-*/xps_cpus; do echo 0 | sudo tee "$map"; done
```

The driver restores its maps when it adds the NIC, so persist this with a boot
unit or udev rule. A single-queue NIC has nothing to clear and refuses the
write.

## Upgrades

On Linux a relay upgrades without cutting its sessions: the new process takes
over the old one's sockets and serves every new session while the old one
drains (see [`[handoff]`](/bin/relay/config#handoff)). Set `[runtime] workers`,
then make `systemctl restart moq-relay` the upgrade with the drop-in the package
installs as `/usr/share/moq-relay/handoff.conf`:

```bash
sudo mkdir -p /etc/systemd/system/moq-relay.service.d
sudo cp /usr/share/moq-relay/handoff.conf /etc/systemd/system/moq-relay.service.d/
sudo systemctl daemon-reload
```

The relay running when you install it started without a stand-in, so the first
restart after that cuts its sessions as before; every restart after it hands
off.

```ini
[Service]
ExecStart=
ExecStart=/usr/bin/moq-relay --handoff-supervise /etc/moq-relay/relay.toml
Environment=MOQ_HANDOFF_SOCKET=/run/moq-relay/handoff.sock
KillMode=process
RestartKillSignal=SIGUSR2
RuntimeDirectoryPreserve=restart
```

`--handoff-supervise` keeps a stand-in as the unit's main process. A restart
sends it SIGUSR2, and it passes that on and exits at once, leaving its relay to
drain while the next relay takes over and reports ready. A stop sends SIGTERM,
which the stand-in passes to its relay, as it does SIGINT and SIGUSR1 (a heap
profile's). A relay left draining is not signaled again and exits at the end of
its own drain, and a restart before then fails until it has, which
`Restart=on-failure` retries. systemd logs that the old relay "remains running
after unit stopped": that is the drain.

If the next relay never takes over, such as on a bad config or a crash at
startup, the old relay keeps serving outside the unit until `drain_timeout`
passes, then drains and exits like any other. Until then `systemctl stop`
cannot reach it and a fresh start cannot bind its port. `systemctl status
moq-relay` lists it among the unit's processes, and the journal shows the next
relay's error; fix that and restart to hand off to it, or stop the old relay
sooner with `kill -TERM <pid>`.

Both relays must run as the same user. `DynamicUser=` adopts an existing system
user named after the unit, so create one to keep the UID across restarts:
`sudo useradd --system --no-create-home moq-relay`. On NixOS, set
`services.moq-relay.handoff = true`.

## Scaling out

Connect relays into a [cluster](/bin/relay/cluster) to serve multiple regions
or add redundancy. Clustering routes broadcasts between relays; how clients
pick an entry relay (DNS, anycast, a load balancer) is up to you. `/health`
is the liveness probe.

If you would rather not run infrastructure, [moq.pro](https://moq.pro) hosts
relays behind an API.

## Verify

- Connect with [moq-cli](/bin/cli) from outside the network and publish with a test token.
- Watch it with the [web player](/lib/js/watch) or `moq play`.
- Check [`/health` and `/metrics`](/bin/relay/http), and confirm the startup log shows the expected listeners, certificate, and buffer sizes.
