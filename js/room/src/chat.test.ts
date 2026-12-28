import { expect, onTestFinished, test } from "bun:test";
import { Duration, now, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Broadcast, Errors as NetError, Time } from "@moq/net";
import { Consumer, HISTORY, info, Producer, TRACK } from "./chat.ts";
import { defined } from "./defined.test-util.ts";

test("chat expires ten-second history and late readers only see retained messages", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const broadcast = new Broadcast.Producer();
	const producer = Producer.create(broadcast);
	const consumer = Consumer.subscribe(broadcast.consume());
	try {
		producer.send("first");
		const first = await consumer.next();
		expect(first?.value).toEqual({ checkpoint: { index: 0, records: ["first"] } });
		// The manual clock starts at monotonic zero with a nonzero wall time.
		expect(first?.at).toEqual(Time.Timestamp.fromMillis(0));
		await clock.advance(HISTORY.sub(Duration.nanos(1)));
		producer.expire();
		// The producer's own timer retires the message once its history elapses.
		const popped = consumer.next();
		await clock.advance(Duration.nanos(1));
		const expired = await popped;
		expect(expired?.value).toEqual({ pop: { start: 0, end: 1 } });
		expect(expired?.at).toEqual(Time.Timestamp.fromMillis(HISTORY.asMillis()));
		producer.send("second");
		expect((await consumer.next())?.value).toEqual({ push: { index: 1, value: "second" } });
		producer.send("third");
		expect((await consumer.next())?.value).toEqual({ push: { index: 2, value: "third" } });
		const late = Consumer.subscribe(broadcast.consume());
		expect((await late.next())?.value).toEqual({ checkpoint: { index: 1, records: ["second", "third"] } });
		producer.close();
		expect(await late.next()).toBeUndefined();
		late.close();
	} finally {
		producer.close();
		consumer.close();
		broadcast.close();
		installed.close();
	}
});

test("closing chat ends the subscription it joined again", async () => {
	onTestFinished(new Manual().install().close);
	const broadcast = new Broadcast.Producer();
	const track = defined(broadcast.createTrack(TRACK, info()));
	const consumer = Consumer.subscribe(broadcast.consume());
	try {
		const group = track.appendGroup({
			payload: new TextEncoder().encode('{"offset":0,"records":["hi"]}'),
			timestamp: Time.Timestamp.fromInstant(now()),
		});
		expect((await consumer.next())?.value).toEqual({ checkpoint: { index: 0, records: ["hi"] } });
		const next = consumer.next();
		group.abort();
		for (let i = 0; i < 10; i++) await yieldNow();
		consumer.close();
		expect(await next).toBeUndefined();
		expect(track.demand().wanted.peek()).toBe(false);
	} finally {
		consumer.close();
		broadcast.close();
	}
});

test("chat rejects non-string window records and propagates track failures", async () => {
	onTestFinished(new Manual().install().close);
	const broadcast = new Broadcast.Producer();
	const track = defined(broadcast.createTrack(TRACK, info()));
	const consumer = Consumer.subscribe(broadcast.consume());
	try {
		const timestamp = Time.Timestamp.fromInstant(now());
		const group = track.appendGroup({
			payload: new TextEncoder().encode('{"offset":0,"records":["valid",42]}'),
			timestamp,
		});
		group.writeFrame({ payload: new TextEncoder().encode('{"push":false}'), timestamp });
		group.finish();
		await expect(consumer.next()).rejects.toThrow("chat record must be a string");
		await expect(consumer.next()).rejects.toThrow("chat record must be a string");
		track.close();
		await expect(consumer.next()).rejects.toBeInstanceOf(NetError.Dropped);
	} finally {
		consumer.close();
		broadcast.close();
	}
});
