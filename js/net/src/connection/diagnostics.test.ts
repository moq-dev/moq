import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { useManualClock } from "../clock.test-util.ts";
import { SessionCode, SessionError, StreamCode, StreamError } from "../error.ts";
import { Attempt, History } from "./diagnostics.ts";

const manual = useManualClock();

test("the latest 64 diagnostics survive repeated wraparound and return independent plain copies", async () => {
	const clock = manual();
	const history = new History();
	const failure = new SessionError(SessionCode.Internal, { reason: "🚀".repeat(1024) });
	for (let sequence = 1; sequence <= 150; sequence++) {
		await clock.advance(Duration.millis(1));
		new Attempt(history, sequence).record("connect_failed", "setup", failure);
		const snapshot = history.snapshot();
		expect(snapshot.map((event) => event.at)).toEqual(Array.from({ length: sequence }, (_, i) => i + 1).slice(-64));
	}
	const snapshot = history.snapshot();
	expect(snapshot.map((event) => event.sequence)).toEqual(Array.from({ length: 64 }, (_, i) => i + 87));
	expect(new TextEncoder().encode(snapshot[0].reason).length).toBeLessThanOrEqual(1024);
	expect(JSON.parse(JSON.stringify(snapshot))).toStrictEqual(snapshot);
	expect(structuredClone(snapshot)).toStrictEqual(snapshot);
	snapshot[0].reason = "changed";
	snapshot.pop();
	expect(history.snapshot()).toHaveLength(64);
	expect(history.snapshot()[0].reason).not.toBe("changed");
});

test("a late close stays on the history's original clock", async () => {
	const clock = manual();
	const history = new History();
	const attempt = new Attempt(history, 1);
	await clock.advance(Duration.millis(1500));
	attempt.record("goaway", "restart");
	manual();
	attempt.record("session_closed", "clean close");
	expect(history.snapshot().map((event) => event.at)).toEqual([1500, 1500]);
});

test("uncoded request failures remain distinct from routine cancellation", () => {
	const history = new History();
	const attempt = new Attempt(history, 1);
	attempt.record("stream_reset", "request handler", new TypeError("private detail"));
	attempt.record("stream_reset", "request handler", new StreamError(StreamCode.Cancel));
	attempt.record("stream_reset", "subscription", new SessionError(SessionCode.Internal));

	expect(history.snapshot()).toMatchObject([{ kind: "request_failed", reason: "request handler: TypeError" }]);
});
