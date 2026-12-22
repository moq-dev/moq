import { expect, onTestFinished, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { announcedView } from "../announced.test-util";
import * as Ietf from "../ietf/index.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer } from "../origin.ts";
import * as Path from "../path.ts";
import { withTimeout } from "../util/timeout.ts";
import { accept } from "./accept.ts";
import { connect } from "./connect.ts";

for (const protocol of [Lite.ALPN_07, Ietf.ALPN.DRAFT_18]) {
	test(`scoped origins discover multiple prefixes over ${protocol}`, async () => {
		onTestFinished(new Manual().install().close);
		const pair = createMockTransportPair(protocol);
		const url = new URL("https://localhost/test");
		const source = new Producer();
		const destination = new Producer();
		const publish = source.scope(Path.from("server"), Path.Prefixes.all());
		const consume = destination.scope(Path.from("client"), Path.Prefixes.parse(["room", "other"]));
		const broadcasts = ["room/live", "room/.hidden", "other/live", "outside"].map((path) => {
			const broadcastRoute = publish.route(Path.from(path));
			const broadcast = broadcastRoute.broadcast;
			return broadcast;
		});
		const [client, server] = await Promise.all([
			connect({ url, transport: pair.client, consume }),
			accept({ url, transport: pair.server, publish: publish.consume() }),
		]);
		const announced = destination.wireRoutes(undefined, { hidden: true });
		try {
			const received: string[] = [];
			for (let index = 0; index < 3; index++) {
				const update = await withTimeout(
					announced.next(),
					Duration.millis(1000),
					"scoped announcement did not arrive",
				);
				if (update?.kind !== "start") throw new Error(`expected an announcement, got ${update?.kind}`);
				received.push(update.prefix);
			}
			await new Promise<void>((resolve) => setImmediate(resolve));
			expect(received.sort()).toEqual(["client/other/live", "client/room/.hidden", "client/room/live"]);
			await new Promise<void>((resolve) => setImmediate(resolve));
			expect([...(await announcedView(consume)).peek().keys()].sort()).toEqual([
				Path.from("other/live"),
				Path.from("room/live"),
			]);
		} finally {
			announced.close();
			client.abort();
			server.abort();
			for (const broadcast of broadcasts) broadcast.close();
			source.close();
			destination.close();
			await Promise.all([client.closed, server.closed]);
		}
	});
}
