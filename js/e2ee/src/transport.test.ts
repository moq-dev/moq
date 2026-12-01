// Protected tracks over real moq-lite and MoQ Transport sessions: relays forward ciphertext.
import { expect, test } from "bun:test";
import { type Broadcast, Connection, Origin, type Path, Time } from "@moq/net";
// The in-memory WebTransport pair @moq/net tests with; not part of its published surface.
import { createMockTransportPair } from "../../net/src/mock.ts";
import * as Protected from "./broadcast.ts";
import { Credential } from "./credential.ts";
import { defined } from "./defined.test-util.ts";
import * as Epoch from "./epoch.ts";

const encoder = new TextEncoder();
const decoder = new TextDecoder();
const url = new URL("https://localhost:4443/test");
const ms = (value: number) => Time.Timestamp.fromMillis(value);

function credential(): Credential {
	return new Credential({
		context: encoder.encode("example.com/meeting-123"),
		kid: 7,
		secret: encoder.encode("moq-e2ee-01-wip test secret!!!!!"),
	});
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

// Whether the wire carries the route's identity, and whether each frame carries its own time
// rather than its group's key, as moq-transport before draft-23 does. Neither is authenticated,
// so the frames open either way.
const transports = [
	["moq-lite-07", "moq-lite-07-wip", true, true],
	["moq-lite-05", "moq-lite-05", false, true],
	["moq-transport-18", "moqt-18", false, false],
	["moq-transport-23", "moqt-23", false, true],
] as const;

for (const [name, protocol, routed, perFrame] of transports) {
	test(`${name}: grouped frames roundtrip encrypted`, async () => {
		const { publisher, subscriber, close } = await session(protocol);
		const cred = credential();
		const generation = cred.produce();
		const path = await cred.path("meeting.hang");
		const broadcastRoute = publisher.route(path, {
			hidden: true,
			identity: { id: Epoch.identity(generation.epoch), epoch: 0n },
		});
		const broadcast = broadcastRoute.broadcast;
		const video = defined(
			await new Protected.Producer(broadcast, generation).createTrack("video", {
				timescale: Time.Timescale.MILLI,
			}),
		);
		broadcastRoute.announce();

		const group = await video.appendGroup({ timestamp: ms(1), plaintext: encoder.encode("keyframe") });
		await group.writeFrame(ms(2), encoder.encode("delta"));

		const remote = await active(subscriber, path);
		// The epoch rides the route where the wire carries it; elsewhere the application supplies it.
		expect(Epoch.of(remote)).toBe(routed ? generation.epoch : undefined);
		const epoch = Epoch.of(remote) ?? generation.epoch;
		const consumer = await new Protected.Consumer(remote, cred.consume(epoch)).subscribe("video", { ranges: [{}] });

		const received = await consumer.recvGroup();
		if (!received) throw new Error("expected a group");
		expect(received.start).toBe(1n);
		const first = await received.readFrame();
		expect(decoder.decode(first?.plaintext)).toBe("keyframe");
		// Lite-05 drops its timestamps on receipt, so a frame carries only its group's key.
		const lite05 = name === "moq-lite-05";
		const at = (frame: typeof first) =>
			lite05 ? frame?.timestamp?.scale : frame?.timestamp?.as(Time.Timescale.MILLI);
		expect(at(first)).toBe(lite05 ? undefined : 1);
		// A later frame keyed by its group reads at the group's start.
		const delta = await received.readFrame();
		expect(decoder.decode(delta?.plaintext)).toBe("delta");
		expect(at(delta)).toBe(lite05 ? undefined : perFrame ? 2 : 1);

		// Later frames on the open group, and a second group.
		await group.writeFrame(ms(3), encoder.encode("late"));
		group.finish();
		expect(decoder.decode((await received.readFrame())?.plaintext)).toBe("late");
		expect(await received.readFrame()).toBeUndefined();

		const next = await video.appendGroup({ timestamp: ms(4), plaintext: encoder.encode("next") });
		next.finish();
		const second = await consumer.recvGroup();
		expect(second?.start).toBe(4n);
		expect(decoder.decode((await second?.readFrame())?.plaintext)).toBe("next");

		consumer.close();
		video.finish();
		video.close();
		broadcast.close();
		close();
	});
}

for (const [name, protocol] of [
	["moq-lite-07", "moq-lite-07-wip"],
	["moq-lite-05", "moq-lite-05"],
] as const)
	test(`${name}: datagrams roundtrip encrypted`, async () => {
		const { publisher, subscriber, close } = await session(protocol);
		const cred = credential();
		const generation = cred.produce();
		const path = await cred.path("meeting.hang");
		const broadcastRoute = publisher.route(path, {
			hidden: true,
			identity: { id: Epoch.identity(generation.epoch), epoch: 0n },
		});
		const broadcast = broadcastRoute.broadcast;
		const audio = defined(
			await new Protected.Producer(broadcast, generation).createDatagrams("audio", {
				timescale: Time.Timescale.MILLI,
			}),
		);
		broadcastRoute.announce();

		const remote = await active(subscriber, path);
		const consumer = await new Protected.Consumer(
			remote,
			cred.consume(Epoch.of(remote) ?? generation.epoch),
		).datagrams("audio");
		// Once the request is answered the peer routes datagrams to it, so the first write cannot
		// arrive before the track is registered.
		await consumer.info();
		while (audio.priority.peek() === undefined) await audio.priority.changed();
		await audio.write(ms(20), encoder.encode("opus"));
		const event = await consumer.recv();
		expect(event?.kind).toBe("datagram");
		if (event?.kind !== "datagram") return;
		// Lite-05 drops its datagram timestamps on receipt, so the sequence, which carries the
		// sender's key, stands in as the timestamp.
		if (name === "moq-lite-05") {
			expect(event.datagram.timestamp?.scale).toBeUndefined();
			expect(event.datagram.timestamp?.value).toBe(20);
		} else expect(event.datagram.timestamp?.as(Time.Timescale.MILLI)).toBe(20);
		expect(decoder.decode(event.datagram.plaintext)).toBe("opus");

		consumer.close();
		audio.finish();
		broadcast.close();
		close();
	});
