import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Broadcast, StreamCode, Time } from "@moq/net";
import { HISTORY, info, Publisher, Subscriber, TRACK } from "./chat.ts";
import { defined } from "./defined.test-util.ts";

test("chat expires ten-second history and late readers only see retained messages", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const broadcast = new Broadcast.Producer();
	const publisher = Publisher.create(broadcast);
	const subscriber = Subscriber.subscribe(broadcast.consume());
	try {
		publisher.send("first");
		const first = await subscriber.next();
		expect(first?.value).toEqual({ push: { index: 0, value: "first" } });
		// A sent message carries its send time.
		expect(first?.at).toBeDefined();
		await clock.advance(HISTORY.sub(Duration.nanos(1)));
		publisher.expire();
		// The publisher's own timer retires the message once its history elapses.
		const popped = subscriber.next();
		await clock.advance(Duration.nanos(1));
		expect((await popped)?.value).toEqual({ pop: { start: 0, end: 1 } });
		publisher.send("second");
		const late = Subscriber.subscribe(broadcast.consume());
		expect((await late.next())?.value).toEqual({ push: { index: 1, value: "second" } });
		publisher.close();
		expect(await late.next()).toBeUndefined();
		late.close();
	} finally {
		publisher.close();
		subscriber.close();
		broadcast.close();
		installed.close();
	}
});

test("chat rejects non-string window records and propagates track failures", async () => {
	const broadcast = new Broadcast.Producer();
	const track = defined(broadcast.createTrack(TRACK, info()));
	const subscriber = Subscriber.subscribe(broadcast.consume());
	try {
		track.writeFrame({
			payload: new TextEncoder().encode('{"offset":0,"records":[42]}'),
			timestamp: Time.Timestamp.now(),
		});
		await expect(subscriber.next()).rejects.toThrow("chat record must be a string");
		track.close();
		await expect(subscriber.next()).rejects.toMatchObject({ code: StreamCode.Cancel });
	} finally {
		subscriber.close();
		broadcast.close();
	}
});
