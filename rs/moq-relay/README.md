# moq-relay

[![Crates.io](https://img.shields.io/crates/v/moq-relay.svg)](https://crates.io/crates/moq-relay)
[![Guide](https://img.shields.io/badge/guide-doc.moq.dev-blue)](https://doc.moq.dev/bin/relay/)
[![API](https://docs.rs/moq-relay/badge.svg)](https://docs.rs/moq-relay/)

**moq-relay** is a server that forwards subscriptions from publishers to subscribers, caching and deduplicating along the way.
It's designed to be run in a datacenter, relaying media across multiple hops to deduplicate and improve QoS.

Configure it with flags, environment variables, or a TOML file passed as the argument (`moq-relay relay.toml`).
Run `moq-relay --help` for every setting, or see the [configuration guide](https://doc.moq.dev/bin/relay/config) and an example [localhost.toml](https://github.com/moq-dev/moq/blob/main/demo/relay/localhost.toml).
When embedding as a library, `default-features = false` drops the standalone server features (`metrics`, `toml`, `uring`, `web`); optional `jemalloc` is also available.

## Install

### Debian / Ubuntu

```bash
curl -fsSL https://apt.moq.dev/moq-keyring.gpg \
  | sudo tee /usr/share/keyrings/moq-keyring.gpg > /dev/null
echo "deb [signed-by=/usr/share/keyrings/moq-keyring.gpg] https://apt.moq.dev stable main" \
  | sudo tee /etc/apt/sources.list.d/moq.list
sudo apt update && sudo apt install moq-relay
```

The package drops a `moq-relay.service` systemd unit and an
`/etc/moq-relay/relay.toml` config file. See
[Linux Installation](https://doc.moq.dev/setup/install) for the full
walkthrough.

### Fedora / RHEL / Rocky / AlmaLinux

```bash
sudo curl -fsSL https://rpm.moq.dev/moq.repo -o /etc/yum.repos.d/moq.repo
sudo dnf install moq-relay
```

### From crates.io

```bash
cargo install moq-relay
```

### Docker

```bash
docker pull moqdev/moq-relay
```

Multi-arch images (`linux/amd64` and `linux/arm64`) are published to [Docker Hub](https://hub.docker.com/r/moqdev/moq-relay).
The image is the package's nix closure on `scratch`, so it has no shell.

## HTTP

The relay can also serve HTTP and HTTPS, both off by default, for health checks, listing broadcasts, and fetching groups.
See [HTTP Endpoints](https://doc.moq.dev/bin/relay/http) for the routes and the [configuration guide](https://doc.moq.dev/bin/relay/config) for the `[web]` listeners.

## Clustering

Relays can be joined together to proxy announcements and subscriptions. A viewer talks to whichever relay is closest; if their broadcast lives elsewhere in the cluster, the local relay fetches it from a neighbor and caches it. Hop tracking on every broadcast keeps loops out and picks the shortest path when there's more than one.

- `--cluster-connect <peer-url>` lists the peers this relay dials. Repeatable; defines the topology by hand. A simple chain like `eu-west <- us-east <- us-west` lets `us-east` cache and dedup the transatlantic fetches that fan out to many `us-west` viewers.
- `--cluster-api-url <url-or-path>` fetches that list from an endpoint or file instead, reloading it without a restart.
- `--cluster-lan` finds peers on the local network over mDNS.

A relay only dials peers listed this way or found on the LAN.

See [doc/bin/relay/cluster.md](https://github.com/moq-dev/moq/blob/main/doc/bin/relay/cluster.md) for the full walkthrough, including topology trade-offs and authentication.

## Authentication

The relay admits a session through an auth server (`--auth-url`, one JSON
request per session event; `moq auth serve` is the reference server) or a
static anonymous grant (`--auth-public`); an application embedding the relay
can decide in process instead. A verified client certificate is reported to
the server as a fact, never a grant on its own.

For the contract, the server's flags, and token generation, see:
**[Authentication Documentation](https://github.com/moq-dev/moq/blob/main/doc/bin/relay/auth.md)**

Quick example configuration in your `.toml` file:

```toml
[auth]
url = "http://127.0.0.1:4440/"    # moq auth serve --key root.jwk --public-subscribe anon
# public = "anon"                 # or a static anonymous grant with no server
```
