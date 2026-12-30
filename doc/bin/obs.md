---
title: OBS Plugin
description: Stream from OBS Studio over MoQ or pull MoQ broadcasts into OBS scenes
---

# OBS Plugin

The OBS plugin adds a **MoQ** streaming dock/service and a **MoQ Source** to stock OBS Studio.

- **Publish**: open the **MoQ** dock, enter a relay URL and broadcast name (e.g. `my-stream.hang`), add a bearer token if authenticated, and click **Go Live**.
- **Subscribe**: add a **MoQ Source** to any scene with the relay URL, broadcast path, and optional bearer token. It automatically selects the best decodable audio/video rendition and follows publisher restarts.
- **Low-latency defaults**: the plugin automatically disables B-frames/lookahead and caps keyframes at 2s for supported encoders (x264, NVENC, Quick Sync, AMF, VA-API, VideoToolbox) and adapts video bitrate to the connection's bandwidth estimate. Choose **Keep encoder settings** to opt out.
- **Live token renewal**: editing the token in the dock while live renews authorization in band without dropping the stream (`moq-lite-07`).

## Install

Download prebuilt archives for macOS (Apple Silicon) and Windows (x64) from the [latest `obs-moq` release](https://github.com/moq-dev/obs/releases/latest) (older builds live under [`moq-dev/moq` releases](https://github.com/moq-dev/moq/releases?q=obs-moq)) and extract into your OBS plugins directory (archives are unsigned, so allow them past Gatekeeper/SmartScreen on first load). Source and build instructions live in [`moq-dev/obs`](https://github.com/moq-dev/obs).

## Simulcast renditions

OBS can publish multiple MoQ renditions directly by configuring OBS's `moq_service` and `WHIPSimulcastTotalLayers` over obs-websocket, or automatically from a web page using [`@moq/obs`](https://github.com/moq-dev/obs/tree/main/js) (which creates a dedicated **MoQ** OBS profile, configures simulcast/low-latency settings, and exposes live stats). Higher rungs automatically pause under uplink congestion so lower rungs stay smooth.

Alternatively, publish a single high-quality rendition (e.g. the dock's 8 Mbps Quality profile) and run [`moq transcode`](/bin/cli/transcode) to generate an on-demand ladder beside it at `{broadcast}/transcode.hang`. You can also use a managed MoQ CDN that supports on-demand transcoding.

## Advanced settings

Optional settings in the dock and source properties expose protocol version pinning, custom CA / self-signed certs, QUIC tuning (congestion control, idle timeout, qlog), WebSocket fallback toggles, and TLS keylogging (`SSLKEYLOGFILE`).
