/** Controlled real QMux peers for reverse GOAWAY. */
import assert from "node:assert/strict";
import { createInterface } from "node:readline";
import * as Moq from "@moq/net";
import { exchangeSetup } from "../../../../js/net/src/connection/handshake.ts";
import { Connection } from "../../../../js/net/src/ietf/connection.ts";
import { GoAway } from "../../../../js/net/src/ietf/goaway.ts";
import * as Ietf from "../../../../js/net/src/ietf/index.ts";
import { Session as Qmux, selectSubprotocol } from "../../../../js/qmux/src/index.ts";
import { BunSocket } from "../../../qmux/bun-socket.ts";

// Append the group after the newest on a scale-less track, opened with `payload`: its start is the
// next key.
function appendNext(track: Moq.Track.Producer, payload: Uint8Array): Moq.Group.Producer {
	const timestamp = Moq.Time.Timestamp.unscaled((track.largest()?.group ?? -1n) + 1n);
	return track.appendGroup({ payload, timestamp });
}

console.debug = console.error;
console.info = console.error;
const [mode, name] = process.argv.slice(2);
assert(name && mode === "goaway", "usage: server.ts goaway VERSION");
const version = (0xff000000 + Number(name.split("-").at(-1))) as Ietf.IetfVersion;
const alpns = [`moqt-${Number(version) - 0xff000000}`];
const origin = new Moq.Origin.Producer();
const broadcastRoute = origin.route(Moq.Path.from("handover"), { hidden: true });
const broadcast = broadcastRoute.broadcast;
const video = broadcast.createTrack("video");
if (!video) throw new Error("the track already exists");
broadcastRoute.announce();
const markerRoute = origin.route(Moq.Path.from("replacement"), { hidden: true });
const marker = markerRoute.broadcast;
const ready = marker.createTrack("ready");
if (!ready) throw new Error("the track already exists");
appendNext(ready, new Uint8Array([42])).finish();
markerRoute.announce();

function listen(publish: Moq.Origin.Consumer, qmux: "qmux-01" | "qmux-02") {
	const accepted = Promise.withResolvers<Awaited<ReturnType<typeof accept>>>();
	const server = Bun.serve<BunSocket>({
		hostname: "127.0.0.1",
		port: 0,
		fetch(request, server) {
			const protocol = selectSubprotocol(request.headers.get("sec-websocket-protocol"), {
				protocols: alpns,
				versions: Object.fromEntries(alpns.map((alpn) => [alpn, qmux])),
				requireProtocol: true,
			});
			if (!protocol) return new Response("no protocol", { status: 400 });
			if (
				server.upgrade(request, {
					headers: { "Sec-WebSocket-Protocol": protocol },
					data: new BunSocket(protocol, request.url),
				})
			)
				return;
			return new Response("upgrade refused", { status: 400 });
		},
		websocket: {
			open(socket) {
				const quic = Qmux.accept(socket.data);
				socket.data.attach(socket);
				void accept(quic, new URL(socket.data.url), publish).then(accepted.resolve, accepted.reject);
			},
			message: (socket, data) => socket.data.onmessage?.({ data }),
			close: (socket, code, reason) => socket.data.finish(code, reason),
		},
	});
	return { server, url: `http://127.0.0.1:${server.port}/`, accepted: accepted.promise };
}

async function accept(quic: WebTransport, url: URL, publish: Moq.Origin.Consumer) {
	const setup = await exchangeSetup(quic, version, "interop-js-server", { client: false });
	return {
		control: setup.control,
		connection: new Connection({
			url,
			quic,
			version,
			client: false,
			publish,
			...setup,
		}),
	};
}

const scoped = origin.scope(Moq.Path.empty(), Moq.Path.Prefixes.parse(["handover"]));
// The Rust client must reach both a deployed server and a qmux-02-only replacement.
const first = listen(scoped.consume(), "qmux-01");
const second = listen(origin.consume(), "qmux-02");
process.stdout.write(`${JSON.stringify([first.url, second.url])}\n`);
const lines = createInterface({ input: process.stdin });
const commands = lines[Symbol.asyncIterator]();
let initial: Awaited<typeof first.accepted> | undefined;
let replacement: Awaited<typeof second.accepted> | undefined;
try {
	initial = await first.accepted;
	const demand = video.demand();
	while (!demand.wanted.peek()) await demand.wanted.changed();
	appendNext(video, new Uint8Array(32)).finish();
	assert.equal((await commands.next()).value, "first group");
	await initial.control.writer.u53(GoAway.id);
	await new GoAway({
		newSessionUri: second.url,
		requestId: version === Ietf.Version.DRAFT_18 ? 0n : undefined,
	}).encode(initial.control.writer, version);
	replacement = await second.accepted;
	assert.equal((await commands.next()).value, "replacement ready");
	initial.connection.abort();
	appendNext(video, new Uint8Array(32).fill(1)).finish();
	assert.equal((await commands.next()).value, "done");
	console.error("js goaway redirect restarted");
} finally {
	lines.close();
	initial?.connection.abort();
	replacement?.connection.abort();
	first.server.stop(true);
	second.server.stop(true);
	origin.close();
}
