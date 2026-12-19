// Protected tracks over real moq-lite and MoQ Transport sessions: relays forward ciphertext.
import { expect, test } from "bun:test";
import { type Broadcast, Connection, Identity, Origin, type Path, Time } from "@moq/net";
// The in-memory WebTransport pair @moq/net tests with; not part of its published surface.
import { createMockTransportPair, manual } from "../../net/src/mock.ts";
import * as Protected from "./broadcast.ts";
import { Credential } from "./credential.ts";
import { defined } from "./defined.test-util.ts";
import { Failure } from "./failure.ts";
import type * as Generation from "./generation.ts";

const encoder = new TextEncoder();
const decoder = new TextDecoder();
const url = new URL("https://localhost:4443/test");
const ms = (value: number) => Time.Timestamp.fromMillis(value);

function credential(): Credential {
	return new Credential({
		profile: "moq-e2ee-01",
		context: encoder.encode("example.com/meeting-123"),
		key: { kid: 7, secret: encoder.encode("moq-e2ee-01 test secret!!!!!!!!!") },
	});
}

// The subscriber binds the identity of the route it resolved where the wire carries it. Elsewhere
// a session mints one, which names no publisher, and the application hands the instance over.
function bind(cred: Credential, remote: Broadcast.Consumer, generation: Generation.Producer, routed: boolean) {
	const announced = defined(remote.identity);
	if (routed) {
		expect(announced).toBe(generation.instance);
		return cred.consume("meeting.hang", announced);
	}
	expect(Identity.isMinted(announced)).toBe(true);
	expect(() => cred.consume("meeting.hang", announced)).toThrow(new Failure("identity"));
	return cred.consume("meeting.hang", generation.instance);
}

async function session(protocol: string) {
	const pair = createMockTransportPair(protocol);
	const publisher = new Origin.Producer();
	const subscriber = new Origin.Producer();
	const [client, server] = await Promise.all([
		Connection.connect({ url, transport: pair.client, consume: subscriber }),
		Connection.accept({ url, transport: pair.server, publish: publisher.consume() }),
	]);
	return {
		publisher,
		subscriber,
		close() {
			client.abort();
			server.abort();
		},
	};
}

async function active(origin: Origin.Producer, path: Path.Valid): Promise<Broadcast.Consumer> {
	const request = origin.follow(path);
	for (;;) {
		const front = request.active.peek();
		if (front) return front;
		await request.active.changed();
	}
}

// Whether the wire carries the route's identity, which is not authenticated, so the frames open
// either way.
const transports = [
	["moq-lite-07", "moq-lite-07", true],
	["moq-lite-05", "moq-lite-05", false],
	["moq-transport-18", "moqt-18", false],
	["moq-transport-20", "moqt-20", false],
	["moq-transport-22", "moqt-22", false],
	["moq-transport-23", "moqt-23", false],
] as const;

for (const [name, protocol, routed] of transports) {
	test(`${name}: grouped frames roundtrip encrypted`, async () => {
		const { publisher, subscriber, close } = await session(protocol);
		const cred = credential();
		const generation = cred.produce("meeting.hang");
		const path = await cred.path("meeting.hang");
		const broadcastRoute = publisher.route(path, {
			hidden: true,
			identity: { id: generation.instance, epoch: 0n },
		});
		const broadcast = broadcastRoute.broadcast;
		const video = defined(
			await new Protected.Producer(broadcast, generation).createTrack("video", {
				timescale: Time.Timescale.MILLI,
			}),
		);
		broadcastRoute.announce();

		const group = await video.appendGroup({ timestamp: ms(1), payload: encoder.encode("keyframe") });
		await group.writeFrame({ timestamp: ms(2), payload: encoder.encode("delta") });

		const remote = await active(subscriber, path);
		const track = await new Protected.Consumer(remote, bind(cred, remote, generation, routed)).track("video");
		const consumer = track.subscribe({ ranges: [{}] });

		const received = await consumer.recvGroup();
		if (!received) throw new Error("expected a group");
		expect(received.start).toBe(1n);
		const first = await received.readFrame();
		expect(decoder.decode(first?.payload)).toBe("keyframe");
		// Lite-05 drops its timestamps on receipt, so a frame carries only its group's key.
		const lite05 = name === "moq-lite-05";
		const at = (frame: typeof first) =>
			lite05 ? frame?.timestamp?.scale : frame?.timestamp?.as(Time.Timescale.MILLI);
		expect(at(first)).toBe(lite05 ? undefined : 1);
		// A later frame keeps its own time.
		const delta = await received.readFrame();
		expect(decoder.decode(delta?.payload)).toBe("delta");
		expect(at(delta)).toBe(lite05 ? undefined : 2);

		// Later frames on the open group, and a second group.
		await group.writeFrame({ timestamp: ms(3), payload: encoder.encode("late") });
		group.finish();
		expect(decoder.decode((await received.readFrame())?.payload)).toBe("late");
		expect(await received.readFrame()).toBeUndefined();

		const next = await video.appendGroup({ timestamp: ms(4), payload: encoder.encode("next") });
		next.finish();
		const second = await consumer.recvGroup();
		expect(second?.start).toBe(4n);
		expect(decoder.decode((await second?.readFrame())?.payload)).toBe("next");

		consumer.close();
		video.finish();
		video.close();
		broadcast.close();
		close();
	});
}

for (const [name, protocol, routed] of [
	["moq-lite-07", "moq-lite-07", true],
	["moq-lite-05", "moq-lite-05", false],
] as const)
	test(`${name}: datagrams roundtrip encrypted`, async () => {
		// Both ends' datagram tracks age what they hold for 20 ms on the clock current when the
		// track is created, and a slow host can stall that long before `recv` reads it. A frozen
		// clock keeps the datagram live for however long the host takes.
		using _frozen = manual();
		const { publisher, subscriber, close } = await session(protocol);
		const cred = credential();
		const generation = cred.produce("meeting.hang");
		const path = await cred.path("meeting.hang");
		const broadcastRoute = publisher.route(path, {
			hidden: true,
			identity: { id: generation.instance, epoch: 0n },
		});
		const broadcast = broadcastRoute.broadcast;
		const audio = defined(
			await new Protected.Producer(broadcast, generation).createDatagrams("audio", {
				timescale: Time.Timescale.MILLI,
			}),
		);
		broadcastRoute.announce();

		const remote = await active(subscriber, path);
		const consumer = await new Protected.Consumer(remote, bind(cred, remote, generation, routed)).datagrams(
			"audio",
		);
		// Once the request is answered the peer routes datagrams to it, so the first write cannot
		// arrive before the track is registered.
		await consumer.info();
		while (audio.priority.peek() === undefined) await audio.priority.changed();
		await audio.write({ timestamp: ms(20), payload: encoder.encode("opus") });
		const datagram = defined(await consumer.recv());
		// Lite-05 drops its datagram timestamps on receipt, so the sequence, which carries the
		// sender's key, stands in as the timestamp.
		if (name === "moq-lite-05") {
			expect(datagram.timestamp?.scale).toBeUndefined();
			expect(datagram.timestamp?.value).toBe(20);
		} else expect(datagram.timestamp?.as(Time.Timescale.MILLI)).toBe(20);
		expect(decoder.decode(datagram.payload)).toBe("opus");
		expect(consumer.rejected).toBe(0);

		consumer.close();
		audio.finish();
		broadcast.close();
		close();
	});
