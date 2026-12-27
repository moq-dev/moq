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
| **Direct connection** | 1:1 local/LAN tools, edge capture on a private link | Use `moq --listen` or embed `moq-net` directly; no fan-out or NAT traversal. |

## Do not put an HTTP proxy in front of `moq-relay`

Standard HTTP reverse proxies and L7 load balancers (**nginx**, **Caddy**, **Traefik**, **AWS ALB**, **Cloudflare orange-cloud**, **Fly HTTP proxy**) terminate HTTP/1.1 or HTTP/2 and do **not** proxy WebTransport over HTTP/3 cleanly to an origin. Putting one in front of `moq-relay` either fails the connection or silently downgrades every browser to the TCP WebSocket fallback.

Instead, separate your web app from your relay hostname:

- **`app.example.com`**: your website, API, and auth backend behind your normal CDN or reverse proxy.
- **`relay.example.com`**: points directly to `moq-relay` with **UDP 443** (QUIC/WebTransport) and **TCP 443** (HTTPS endpoints + WebSocket fallback for Safari/firewalls) open directly to the relay.

If you need a load balancer in front of multiple relays, use a **Layer-4 UDP+TCP passthrough** balancer (AWS NLB, GCP Network LB, MetalLB, or GeoDNS/anycast) with an HTTP health check against [`/ready`](/bin/relay/http#public), which fails once a relay starts draining (keep `/health` for liveness), and configure `[listen.lb]` for QUIC-LB connection ID routing ([Configuration](/bin/relay/config#listen)). It must preserve client addresses (on Kubernetes, `externalTrafficPolicy: Local`): behind one that rewrites them, every client shares [one address's limit](/bin/relay/http#public) on unfinished TCP handshakes.

## Docker Compose

Point `relay.example.com` at the host, then create `relay.toml` next to `compose.yaml`:

```toml
[listen]
bind = "[::]:443"

[listen.tls]
cert = "/etc/moq/certs/tls.crt"
key = "/etc/moq/certs/tls.key"

# HTTPS and the WebSocket fallback
[web.https]
listen = "[::]:443"
cert = "/etc/moq/certs/tls.crt"
key = "/etc/moq/certs/tls.key"

[auth]
url = "unix:///run/moq/auth.sock"
```

The containers share that Unix socket because the auth server only binds beyond loopback with `--listen-secret`:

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
    healthcheck:
      test: ["CMD", "/entrypoint", "--healthcheck", "https://127.0.0.1/health"]
      timeout: 3s
    ports:
      - "443:443/udp"
      - "443:443/tcp"
    sysctls:
      net.ipv4.ip_unprivileged_port_start: 0 # Let uid 65532 bind port 443.
    volumes:
      - ./relay.toml:/etc/moq/relay.toml:ro
      - ./certs:/etc/moq/certs:ro
      - ./run:/run/moq
```

Copy your certificate chain and key to `certs/tls.crt` and `certs/tls.key`. Both images run as uid 65532, which must be able to read them and write `run` and `keys`:

```bash
mkdir -p run keys && sudo chown -R 65532 run certs keys

# Create the signing key and mint a token for paths under demo/
docker run --rm -v ./keys:/keys moqdev/moq auth generate --algorithm ES384 --out /keys/private.jwk --public /keys/public.jwk
docker run --rm -v ./keys:/keys moqdev/moq auth sign --key /keys/private.jwk --publish demo --subscribe demo > demo.jwt

docker compose up -d
```

Clients present `demo.jwt` to publish and play under `demo/` ([Verify](/setup/prod#verify)). Only `public.jwk` is mounted into the stack: move `private.jwk` to wherever your backend [mints tokens](/guide/auth).

The `sysctls` entry is `--sysctl net.ipv4.ip_unprivileged_port_start=0` on `docker run` and `podman run`. It applies inside the container: under rootless Docker or Podman, the host also has to let your user publish port 443, with `sudo sysctl net.ipv4.ip_unprivileged_port_start=443` (persisted in `/etc/sysctl.d`).

The scratch image runs the probe directly, without a shell or `curl`. Match the URL to your relay's HTTP or HTTPS listener. Omit the check for a QUIC-only relay. In a derived Dockerfile, the equivalent is

```dockerfile
HEALTHCHECK --timeout=3s CMD ["/entrypoint", "--healthcheck", "https://127.0.0.1/health"]
```

The probe requests `/health` by default and exits 0 for a 2xx response within two seconds, 1 otherwise. It bypasses proxies, refuses redirects, and skips certificate verification only on loopback so the relay can present its public certificate.

On the host, allow inbound `443/udp` and `443/tcp`, and raise the UDP buffer limits, which containers can't set for themselves ([Production](/setup/prod#socket-buffers)).

## Kubernetes

Load the same `relay.toml`, key, and certificate as above:

```bash
kubectl create configmap moq-relay --from-file=relay.toml --from-file=keys/public.jwk
sudo cat certs/tls.key | kubectl create secret tls moq-relay --cert=certs/tls.crt --key=/dev/stdin
```

Then apply a `Deployment` and a `LoadBalancer` service exposing both `UDP` and `TCP` on port 443. `externalTrafficPolicy: Local` keeps each flow on the node it reached, so the relay sees client addresses:

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: moq-relay
spec:
  selector:
    matchLabels:
      app: moq-relay
  template:
    metadata:
      labels:
        app: moq-relay
    spec:
      enableServiceLinks: false # Both binaries refuse the MOQ_RELAY_* variables it would inject.
      securityContext:
        sysctls: # Let uid 65532 bind port 443.
          - name: net.ipv4.ip_unprivileged_port_start
            value: "0"
      containers:
        - name: auth
          image: moqdev/moq:latest
          args: ["auth", "serve", "--listen", "unix:///run/moq/auth.sock", "--key", "/etc/moq/public.jwk"]
          volumeMounts:
            - { name: config, mountPath: /etc/moq }
            - { name: run, mountPath: /run/moq }
        - name: relay
          image: moqdev/moq-relay:latest
          args: ["/etc/moq/relay.toml"]
          ports:
            - { containerPort: 443, protocol: UDP }
            - { containerPort: 443, protocol: TCP }
          volumeMounts:
            - { name: config, mountPath: /etc/moq }
            - { name: certs, mountPath: /etc/moq/certs }
            - { name: run, mountPath: /run/moq }
      volumes:
        - name: config
          configMap: { name: moq-relay }
        - name: certs
          secret: { secretName: moq-relay }
        - name: run
          emptyDir: {}
---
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

If your cloud provider does not support mixed TCP+UDP on one `LoadBalancer` service, split them into two services that share one IP address, or drop the service and set `hostPort: 443` on both container ports. `hostNetwork: true` refuses the `sysctls` entry, so the relay can't bind 443 as uid 65532.

## Local development & self-signed TLS

Browsers reject ordinary self-signed certificates for WebTransport (you cannot "click through" a browser warning for a WebTransport socket). WebTransport allows self-signed certs only when:

1. The certificate is ECDSA, valid for **14 days or less**, and
2. The client pins its SHA-256 hash via `serverCertificateHashes`.

`moq-relay` handles both automatically in dev mode:

```bash
moq-relay --listen 127.0.0.1:4443 --listen-tls-generate localhost --web-http-listen 127.0.0.1:4443 --auth-public ''
```

When your local web app (for example Vite or Next.js on `http://localhost:3000`) connects to **`http://127.0.0.1:4443/anon`** (note `http://`, not `https://`), `@moq/net` automatically fetches `http://127.0.0.1:4443/certificate.sha256`, pins the fingerprint, and upgrades to WebTransport over UDP 4443. This relay grants everyone everything, so keep it on loopback.

`@moq/net` uses WebSocket instead on Safari and on Firefox before 153. The `http://` URL above gives them `ws://`, which needs no certificate. For those browsers, a page that is itself served over HTTPS needs `wss://`: add `--web-https-listen 127.0.0.1:4444` to serve the same generated certificate over HTTPS, open `https://127.0.0.1:4444` to accept the browser warning, then connect to that URL. Other browsers should keep using the `http://` URL above, which pins the generated certificate for WebTransport. Each relay restart makes a new certificate to accept.

### Testing from another device (phone / LAN)

Browsers only enable WebTransport and WebCodecs in a **secure context** (`localhost` or `https://`). Opening `http://192.168.1.50:3000` on a phone will disable WebTransport and camera capture. To test on real mobile hardware:

- Point both app and relay at a domain with real Let's Encrypt certs (or a Tailscale MagicDNS cert via `tailscale cert`), or
- Use the public test relay `https://cdn.moq.dev/anon` while serving your web app over HTTPS.
