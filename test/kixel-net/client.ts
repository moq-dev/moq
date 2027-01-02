/**
 * `@kixel/net` on a link to a real relay, with a Rust end beyond it. Lines on stdout tell the Rust test
 * when to change the grant and when to drain, and stderr has the logs.
 *
 * It is run by rs/moq-relay/tests/integration/js_links.rs.
 *
 * @module
 */
import assert from "node:assert/strict";
import { X509Certificate } from "node:crypto";
import * as Kixel from "../../js/kixel-net/src/index.ts";
import { Session } from "../../js/qmux/src/index.ts";

const [mode, address, certificate] = process.argv.slice(2);
assert(address && certificate, "client.ts webtransport|qmux-02|qmux-01 URL CERTIFICATE");
const url = new URL(address);
const credential = new TextEncoder().encode("a token");
const { RefuseCode } = Kixel.Stream;

/** A switch that also opens streams of any type. */
class Raw extends Kixel.Stream.Switch {
	port?: Kixel.Port;

	override attach(port: Kixel.Port): Kixel.Handler {
		this.port = port;
		return super.attach(port);
	}
}

async function connect(to: URL, services: Kixel.Service[]): Promise<Kixel.Link> {
	const options = { credential, services, implementation: "app/1 lib/2" };
	switch (mode) {
		case "webtransport": {
			// It loads a native addon, which the WebSocket runs do without.
			const { install } = await import("@moq/web-transport");
			install();
			const { fingerprint256 } = new X509Certificate(await Bun.file(certificate).bytes());
			return Kixel.connect({
				...options,
				url: to,
				websocket: false,
				webtransport: { serverCertificateHashes: [fingerprint256.replaceAll(":", "")] },
			});
		}
		case "qmux-02":
			return Kixel.connect({ ...options, url: to });
		case "qmux-01": {
			// As a relay before RESET_STREAM_AT negotiates it.
			const session = new Session(to, {
				protocols: ["kixel-00-wip"],
				versions: { "kixel-00-wip": "qmux-01" },
				requireProtocol: true,
			});
			return Kixel.over(session, options);
		}
		default:
			throw new Error(`unknown mode: ${mode}`);
	}
}

async function hear(readable: ReadableStream<Uint8Array>): Promise<string> {
	const text = new TextDecoder();
	let heard = "";
	for await (const chunk of readable) heard += text.decode(chunk, { stream: true });
	return heard;
}

async function say(writable: WritableStream<Uint8Array>, words: string): Promise<void> {
	const writer = writable.getWriter();
	await writer.write(new TextEncoder().encode(words));
	await writer.close();
}

const refused = (code: number) => ({ name: "Refused", code });
const reset = (code: number) => ({ name: "ResetError", code });

async function run(): Promise<void> {
	const stream = new Raw();

	// The Rust end claims "rust", which the relay tells of once asked.
	const claimed = Promise.withResolvers<Kixel.Seen>();
	stream.claims.watch("rust", (event) => {
		if (event.type === "live") claimed.resolve(event.claim);
	});

	const accepts = stream.accept("js");
	const held = Promise.withResolvers<Kixel.Stream.Tunnel>();
	const served = (async () => {
		for await (const incoming of accepts) {
			assert.equal(incoming.prefix, "js");
			assert.equal(incoming.metadata?.get("path"), "/rust");
			switch (incoming.path) {
				case "js/echo": {
					assert.equal(incoming.protocol, "echo");
					const { readable, writable } = incoming.accept();
					void readable.pipeTo(writable);
					break;
				}
				case "js/held":
					held.resolve(incoming.accept());
					break;
				default:
					incoming.refuse(0x43);
			}
		}
	})();

	const link = await connect(url, [stream]);
	const granted = await link.authorized();
	assert.deepEqual([granted.dial, granted.accept], [[""], [""]]);
	assert.equal((await claimed.promise).prefix, "rust");

	// The relay answers the opener's three-field target with its own measured baseline.
	const probing = await link.probe();
	// PROBE waits for SETUP. Authorization can arrive on another stream first.
	assert.equal(link.peer.peek()?.implementation, "edge/1");
	const report = probing.report.peek() ?? (await probing.report.changed());
	assert(report?.rtt && report.minRtt);
	probing.close();

	// More than a window of it, written before any answer.
	const bulk = "from js ".repeat(100_000);
	const echo = stream.dial("rust/echo", { protocol: "echo" });
	const [heard] = await Promise.all([hear(echo.readable), say(echo.writable, bulk), echo.accepted]);
	assert.equal(heard, bulk);

	await assert.rejects(stream.dial("rust/refuse").accepted, refused(0x42));
	await assert.rejects(stream.dial("nobody").accepted, refused(RefuseCode.Unroutable));
	await assert.rejects(stream.dial("rust", { identity: "another" }).accepted, refused(RefuseCode.Unroutable));

	// Nothing but 0x10 is a tunnel to the relay, though each of these goes on as one would.
	const dial = [13, 9, ...new TextEncoder().encode("rust/echo"), 0, 0, 0, 0, 0].with(0, 15);
	const { port } = stream;
	assert(port);
	for (const type of [0x12, 0x1f]) {
		const { readable, writable } = await port.openBi();
		const writer = writable.getWriter();
		writer.closed.catch(() => {});
		await writer.write(Uint8Array.from([type, ...dial]));
		await assert.rejects(readable.getReader().read(), { streamErrorCode: Kixel.ResetCode.NotSupported });
	}

	// The Rust end dials "js/echo", "js/refuse", and "js/held", which stays open.
	console.log("ready");
	const { readable } = await held.promise;
	const reading = hear(readable);

	console.log("narrow");
	await assert.rejects(reading, reset(Kixel.ResetCode.Unauthorized));
	while (link.granted.peek().accept.length > 0) await link.granted.changed();
	assert.deepEqual(link.granted.peek().dial, ["rust"]);
	await assert.rejects(stream.dial("elsewhere").accepted, refused(RefuseCode.Unauthorized));
	const still = stream.dial("rust/echo", { protocol: "echo" });
	const [again] = await Promise.all([hear(still.readable), say(still.writable, "still")]);
	assert.equal(again, "still");

	const denied = new URL("/denied", url);
	const failure = await connect(denied, [new Kixel.Stream.Switch()]).then(
		(link) =>
			link.authorized().then(
				() => undefined,
				(err) => err,
			),
		(err) => err,
	);
	assert.equal(failure?.code, Kixel.CloseCode.Unauthorized, String(failure));

	console.log("drain");
	const goaway = link.draining.peek() ?? (await link.draining.changed());
	assert(goaway && goaway.uri === undefined);
	// It works until it closes.
	await say(stream.dial("rust/echo", { protocol: "echo" }).writable, "last");
	link.close();
	assert.equal((await link.closed).code, Kixel.CloseCode.NoError);
	accepts.close();
	await served;
	console.log("done");
}

await run();
process.exit(0);
