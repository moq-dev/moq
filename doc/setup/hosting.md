---
title: Hosting, Proxies & Local TLS
description: Where to run moq-relay, why HTTP reverse proxies break QUIC/WebTransport, Docker/Kubernetes examples, and local dev TLS
---

# Hosting, Proxies & Local TLS

MoQ runs over QUIC (UDP) with an optional WebSocket fallback (TCP). That changes how you put a relay behind cloud infrastructure and how you connect during local development.

## Choose a topology

| Setup | Best for | Trade-offs |
| --- | --- | --- |
| **Managed MoQ CDN** ([moq.pro](https://moq.pro)) | Shipping fast, global fan-out, on-demand transcoding | No servers, certs, or kernel tuning to manage. |
| **Single `moq-relay` VM/container** | MVPs, internal tools, up to thousands of concurrent streams | Simple ops; bound to one region and host failure domain. See [Production](/setup/prod). |
| **Multi-region cluster** | Global low latency, HA failover, regional ingest | Requires peer mesh config and DNS/anycast routing. See [Clustering](/bin/relay/cluster). |
| **Direct (relay-free)** | 1:1 local/LAN tools, edge capture, robotics on a private link | Use `moq --listen` or embed `moq-net` directly; no fan-out or NAT traversal. |

## Do not put an HTTP proxy in front of `moq-relay`

Standard HTTP reverse proxies and L7 load balancers (**nginx**, **Caddy**, **Traefik**, **AWS ALB**, **Cloudflare orange-cloud**, **Fly HTTP proxy**) terminate HTTP/1.1 or HTTP/2 and do **not** proxy WebTransport over HTTP/3 cleanly to an origin. Putting one in front of `moq-relay` either fails the connection or silently downgrades every browser to the TCP WebSocket fallback.

Instead, separate your web app from your relay hostname:

- **`app.example.com`**: your website, API, and auth backend behind your normal CDN or reverse proxy.
- **`relay.example.com`**: points directly to `moq-relay` with **UDP 443** (QUIC/WebTransport) and **TCP 443** (HTTPS endpoints + WebSocket fallback for Safari/firewalls) open directly to the relay.

If you need a load balancer in front of multiple relays, use a **Layer-4 UDP+TCP passthrough** balancer (AWS NLB, GCP Network LB, MetalLB, or GeoDNS/anycast) with an HTTP health check against [`/ready`](/bin/relay/http#public), which fails once a relay starts draining (keep `/health` for liveness), and configure `[listen.lb]` for QUIC-LB connection ID routing ([Configuration](/bin/relay/config#listen)).

## Docker Compose

Expose both UDP and TCP 443, mount your TLS certs, and keep `[internal]` private. The auth server only binds beyond loopback with `--listen-secret`, so share a Unix socket instead, with `[auth] url = "unix:///run/moq/auth.sock"` in `relay.toml`:

```yaml
services:
  auth:
    image: moqdev/moq:latest
    command: ["auth", "serve", "--listen", "unix:///run/moq/auth.sock", "--key", "/etc/moq/public.jwk"]
    volumes:
      - ./keys/public.jwk:/etc/moq/public.jwk:ro
      - ./run:/run/moq

  relay:
    image: moqdev/moq-relay:latest
    command: ["/etc/moq/relay.toml"]
    ports:
      - "443:443/udp"
      - "443:443/tcp"
    volumes:
      - ./relay.toml:/etc/moq/relay.toml:ro
      - ./certs:/etc/moq/certs:ro
      - ./run:/run/moq
```

Both images run as uid 65532, which must be able to read the keys and certificates and write the socket directory:

```bash
mkdir -p run && sudo chown -R 65532 run certs keys
```

On the host, allow inbound `443/udp` and `443/tcp`, and raise the UDP buffer limits, which containers can't set for themselves ([Production](/setup/prod#socket-buffers)).

## Kubernetes

Use a `LoadBalancer` (or `hostPort`) service exposing both `UDP` and `TCP` on port 443 with `externalTrafficPolicy: Local` so client IPs and QUIC flows stick to one node:

```yaml
apiVersion: v1
kind: Service
metadata:
  name: moq-relay
spec:
  type: LoadBalancer
  externalTrafficPolicy: Local
  selector:
    app: moq-relay
  ports:
    - name: quic
      port: 443
      targetPort: 443
      protocol: UDP
    - name: https
      port: 443
      targetPort: 443
      protocol: TCP
```

If your cloud provider does not support mixed TCP+UDP on one `LoadBalancer` service, split them into two services or run `moq-relay` on dedicated nodes with `hostNetwork: true`.

## Local development & self-signed TLS

Browsers reject ordinary self-signed certificates for WebTransport (you cannot "click through" a browser warning for a WebTransport socket). WebTransport allows self-signed certs only when:

1. The certificate is ECDSA, valid for **14 days or less**, and
2. The client pins its SHA-256 hash via `serverCertificateHashes`.

`moq-relay` handles both automatically in dev mode:

```bash
moq-relay --listen 127.0.0.1:4443 --listen-tls-generate localhost --web-http-listen 127.0.0.1:4443 --auth-public ''
```

When your local web app (for example Vite or Next.js on `http://localhost:3000`) connects to **`http://127.0.0.1:4443/anon`** (note `http://`, not `https://`), `@moq/net` automatically fetches `http://127.0.0.1:4443/certificate.sha256`, pins the fingerprint, and upgrades to WebTransport over UDP 4443. This relay grants everyone everything, so keep it on loopback.

### Testing from another device (phone / LAN)

Browsers only enable WebTransport and WebCodecs in a **secure context** (`localhost` or `https://`). Opening `http://192.168.1.50:3000` on a phone will disable WebTransport and camera capture. To test on real mobile hardware:

- Point both app and relay at a domain with real Let's Encrypt certs (or a Tailscale MagicDNS cert via `tailscale cert`), or
- Use the public test relay `https://cdn.moq.dev/anon` while serving your web app over HTTPS.
