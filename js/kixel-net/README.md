# @kixel/net

One connection from a browser to a Kixel relay, carrying byte-stream tunnels and other services that are
dialed by path. It speaks `kixel-00-wip` ([draft](https://doc.moq.dev/draft/kixel)), over WebTransport with a
fallback to WebSocket ([QMux](https://doc.moq.dev/lib/js/api/qmux)), and mirrors the Rust
[`kixel-net`](https://github.com/moq-dev/moq/tree/main/rs/kixel-net) crate.

This end is always an edge: it claims paths and dials them, and forwards for nobody. The package does not
depend on `@moq/net`, and does not carry MoQ yet. The relay takes links once `[kixel]` is enabled.

It is not on npm yet, and both the API and the protocol may still change.

## Usage

```ts
import { connect, Stream } from "@kixel/net";

const stream = new Stream.Switch();
const link = await connect({
	url: "https://relay.example.com/room",
	// Sent inside the connection, so no URL or log holds it.
	credential: new TextEncoder().encode(token),
	services: [stream],
});

// Dial whoever accepts "files". The first bytes leave at once, without a round trip.
const { readable, writable, accepted } = stream.dial("files/readme", { protocol: "http/1.1" });
const writer = writable.getWriter();
await writer.write(request);
await accepted;

// Accept every tunnel dialed at "me" and beneath it.
for await (const incoming of stream.accept("me")) {
	if (incoming.protocol !== "echo") {
		incoming.refuse(Stream.RefuseCode.UnsupportedProtocol);
		continue;
	}
	const tunnel = incoming.accept();
	void tunnel.readable.pipeTo(tunnel.writable);
}
```

- `connect` resolves once a transport is up. `link.authorized()` waits for the relay's verdict on the
  credential, `link.granted` follows what it allows, and `link.present()` adds another credential.
- `link.draining` tells when the relay asks to be left. Connect again with the same `Stream.Switch` once the
  old link closed, and what it accepts is claimed there too.
- `stream.claims.watch(prefix, hear)` hears who accepts what.
- By default the relay may do everything over the link, which reaches no more than its services offer. Pass
  `grant` to narrow it, and `link.grant()` to change it.
- `Service` is the seam for whatever else a link carries: `0x11` for datagram flows, `0x20` for MoQ, and
  `0x30` for pushed tracks. A stream of a type that no service here runs is refused alone.
