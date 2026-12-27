import { expect, onTestFinished, test } from "bun:test";
import { Duration, wall } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { base64url } from "jose";
import { Key, renew } from "./index.ts";

function manual() {
	const clock = new Manual();
	onTestFinished(clock.install().close);
	return clock;
}

function seconds() {
	return Math.floor(wall().asUnixMillis() / 1000);
}

function jwt(exp?: number, iat?: number) {
	return `e30.${base64url.encode(JSON.stringify({ exp, iat }))}.AA`;
}

test("the midpoint includes time already spent since issuance", async () => {
	const clock = manual();
	const key = await Key.generate("HS256");
	const sign = () => Key.sign(key, { subscribe: [""], issued: seconds() - 4, expires: seconds() + 16 });
	const tokens = renew(sign, { margin: Duration.secs(1) });
	const first = await tokens.next();
	expect(first.done).toBe(false);
	const next = tokens.next();
	await clock.advance(Duration.secs(5));
	expect((await next).value).not.toBe(first.value);
	await tokens.return();
});

test("no iat uses receipt, including time spent with the consumer", async () => {
	const clock = manual();
	let calls = 0;
	const tokens = renew(async () => {
		calls++;
		return jwt(seconds() + 20);
	});
	await tokens.next();
	await clock.advance(Duration.secs(6));
	const next = tokens.next();
	await clock.advance(Duration.millis(3999));
	expect(calls).toBe(1);
	await clock.advance(Duration.millis(1));
	expect(calls).toBe(2);
	expect((await next).done).toBe(false);
	await tokens.return();
});

test("suspend during a pending read renews at the next wall check", async () => {
	const clock = manual();
	const tokens = renew(async () => jwt(seconds() + 600));
	const first = await tokens.next();
	const next = tokens.next();
	await clock.advance(Duration.millis(250));
	clock.suspend(Duration.secs(700));
	await clock.advance(Duration.millis(750));
	expect((await next).value).not.toBe(first.value);
	await tokens.return();
});

test("fast clocks and large margins retain a bounded renewal interval", async () => {
	const clock = manual();
	const issued = seconds();
	const token = jwt(issued + 600, issued);
	clock.stepWall(clock.wall().add(Duration.secs(200)));
	let calls = 0;
	const tokens = renew(
		async () => {
			calls++;
			return token;
		},
		{ margin: Duration.secs(600) },
	);
	await tokens.next();
	const next = tokens.next();
	await clock.advance(Duration.secs(149));
	expect(calls).toBe(1);
	await clock.advance(Duration.secs(1));
	expect((await next).value).toBe(token);
	expect(calls).toBe(2);
	await tokens.return();
});

test("a backward wall step cannot postpone the monotonic deadline", async () => {
	const clock = manual();
	const tokens = renew(async () => jwt(seconds() + 10));
	await tokens.next();
	clock.stepWall(clock.wall().sub(Duration.secs(60)));
	await clock.advance(Duration.secs(5));
	expect((await tokens.next()).done).toBe(false);
	await tokens.return();
});

test("signing failures and expired tokens back off with bounded jitter", async () => {
	const clock = manual();
	let calls = 0;
	const tokens = renew(
		async () => {
			if (++calls === 1) throw new Error("offline");
			return jwt(seconds() + 60);
		},
		{ retry: { initial: Duration.secs(1), max: Duration.secs(2) } },
	);
	const next = tokens.next();
	const start = clock.now();
	const delay = (await clock.fire()).since(start).asMillis();
	expect(delay).toBeGreaterThan(0);
	expect((await next).value).toBe(jwt(seconds() + 60));
	expect(calls).toBe(2);
	await tokens.return();
});

test("abort interrupts pending signing, backoff and renewal", async () => {
	for (const phase of ["sign", "backoff", "renew"]) {
		const clock = new Manual();
		const installed = clock.install();
		try {
			const controller = new AbortController();
			const { promise, resolve } = Promise.withResolvers<string>();
			const tokens = renew(
				async (signal) => {
					expect(signal).toBe(controller.signal);
					if (phase === "sign") return promise;
					if (phase === "backoff") throw new Error("offline");
					return jwt(seconds() + 10);
				},
				{ signal: controller.signal },
			);
			if (phase === "renew") await tokens.next();
			const pending = tokens.next();
			await clock.advance(Duration.ZERO);
			controller.abort();
			await expect(pending).rejects.toBe(controller.signal.reason);
			resolve(jwt(seconds() + 10));
			expect((await tokens.next()).done).toBe(true);
		} finally {
			installed.close();
		}
	}
});

test("a past midpoint cannot spin and a non-expiring token needs no replacement", async () => {
	const clock = manual();
	let calls = 0;
	const tokens = renew(async () => (++calls === 1 ? jwt(seconds() + 10, seconds() - 5) : jwt()));
	await tokens.next();
	const next = tokens.next();
	await clock.advance(Duration.millis(3749));
	expect(calls).toBe(1);
	await clock.advance(Duration.millis(1));
	expect((await next).value).toBe(jwt());
	expect((await tokens.next()).done).toBe(true);
	expect(calls).toBe(2);
});

test("malformed time claims and zero retry intervals fail before yielding", async () => {
	manual();
	await expect(renew(async () => jwt(-1)).next()).rejects.toBeDefined();
	await expect(renew(async () => jwt(), { retry: { initial: Duration.ZERO } }).next()).rejects.toThrow(RangeError);
});
