# [S] Verify Docker Compose and Kubernetes hosting examples end to end

## Goal

Both hosting stacks in `doc/setup/hosting.md` (Docker Compose and Kubernetes)
have been run end to end as whole stacks, confirming that a signed client
publishes and plays over both WebTransport and WebSocket, and
`doc/setup/hosting.md` is updated with every correction and step needed to run
them cleanly as written (including a Kubernetes `Deployment` alongside the
`Service`).

Non-goals: changing `moq-relay` or `moq auth` behavior unless a real bug blocks
the documented setup; adding cloud-specific IaC modules.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`,
[moq-dev/moq#12979](https://github.com/moq-dev/moq/issues/12979)): ✅ run both
the Docker Compose and Kubernetes examples from `doc/setup/hosting.md` end to
end as whole stacks, verifying signed publish and play over WebTransport and
WebSocket, and update the guide with every step it needs, including a
Kubernetes `Deployment` alongside the `Service`, tested on a local cluster with
a load balancer that accepts UDP and TCP on one service.

- **Docker Compose**: start `moqdev/moq` (`auth serve --listen
  unix:///run/moq/auth.sock --key /etc/moq/public.jwk`) and `moqdev/moq-relay`
  (`/etc/moq/relay.toml`) as written in `doc/setup/hosting.md` (building local
  images from this checkout if `:latest` does not match). Verify both
  containers read their keys and certificates and share `/run/moq/auth.sock` as
  uid `65532`, the relay binds `443/udp` and `443/tcp`, and a signed client
  publishes and plays over both WebTransport and the WebSocket fallback. Add a
  minimal working `relay.toml` snippet or exact required settings if the guide
  omits anything needed to start cleanly.
- **Kubernetes**: add a matching `Deployment` alongside the mixed UDP and TCP
  `LoadBalancer` `Service` (`externalTrafficPolicy: Local`) in
  `doc/setup/hosting.md`, and apply both to a local cluster whose load balancer
  supports mixed UDP and TCP on one service (for example, `kind` or `k3s` with
  MetalLB, or `k3s` ServiceLB). Verify QUIC (`443/udp`) and HTTPS/WebSocket
  (`443/tcp`) both reach the relay pod, `externalTrafficPolicy: Local`
  preserves client source addresses, and a signed client publishes and plays
  over both WebTransport and WebSocket.
- **Guide updates**: fix anything `doc/setup/hosting.md` gets wrong and state
  any omitted setup steps (key/cert permissions, `relay.toml`, `Deployment`
  manifest, local-cluster notes) while keeping the guide concise and runnable.

Public API: none. Wire: none.

## Hosts

- linux - needs a container runtime (Docker/Podman) and a local Kubernetes cluster with a load balancer that accepts UDP and TCP on one service

## Closes

- [#12979](https://github.com/moq-dev/moq/issues/12979)
