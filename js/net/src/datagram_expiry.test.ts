import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { useManualClock } from "./clock.test-util.ts";
import { accept, connect } from "./connection/index.ts";
import { defined } from "./defined.test-util.ts";
import { ALPN } from "./ietf/version.ts";
import { ALPN_06 } from "./lite/version.ts";
import { createMockTransportPair } from "./mock.ts";
import { Producer as Origin } from "./origin.ts";
import * as Path from "./path.ts";
import { Timestamp } from "./time.ts";
import { wireOf } from "./wire.ts";

const manual = useManualClock();

for (const alpn of [ALPN_06, ALPN.DRAFT_22]) {
	test(`${alpn}: datagrams expire while another subscription holds the shared writer`, async () => {
		using clock = manual();
		const source = new Origin();
		const path = Path.from("live");
		const publication = source.route(path, { hidden: true });
		const first = defined(publication.broadcast.createDatagrams("a"));
		const second = defined(publication.broadcast.createDatagrams("b"));
		publication.announce();
		const pair = createMockTransportPair(alpn);
		const started = Promise.withResolvers<void>();
		const stall = Promise.withResolvers<void>();
		const waiting = Promise.withResolvers<void>();
		const resumed = Promise.withResolvers<void>();
		const sent: (number | undefined)[] = [];
		const writable = new WritableStream<Uint8Array>({
			write(chunk) {
				sent.push(chunk.at(-1));
				if (sent.length === 1) {
					started.resolve();
					return stall.promise;
				}
				resumed.resolve();
				return undefined;
			},
		});
		class Writer extends WritableStreamDefaultWriter<Uint8Array> {
			override get ready() {
				if (this.desiredSize === 0) waiting.resolve();
				return super.ready;
			}
		}
		writable.getWriter = () => new Writer(writable);
		Object.defineProperty(pair.server.datagrams, "writable", { value: writable });
		const url = new URL("https://localhost/datagrams");
		const [client, server] = await Promise.all([
			connect({ url, transport: pair.client }),
			accept({ url, transport: pair.server, publish: source.consume() }),
		]);
		const remote = wireOf(client).consume(path);
		const a = remote.datagrams("a");
		const b = remote.datagrams("b");
		try {
			await Promise.all([a.info(), b.info()]);
			while (first.priority.peek() === undefined) await first.priority.changed();
			while (second.priority.peek() === undefined) await second.priority.changed();
			first.write({ timestamp: Timestamp.unscaled(1n), payload: Uint8Array.of(1) });
			await started.promise;
			second.write({ timestamp: Timestamp.unscaled(2n), payload: Uint8Array.of(2) });
			await waiting.promise;
			await clock.advance(Duration.millis(1));
			second.write({ timestamp: Timestamp.unscaled(3n), payload: Uint8Array.of(3) });
			await clock.advance(Duration.millis(20));
			stall.resolve();
			await resumed.promise;
			expect(sent).toEqual([1, 3]);
		} finally {
			stall.resolve();
			a.close();
			b.close();
			remote.close();
			client.abort();
			server.abort();
			source.close();
		}
	});
}
