import { expect, test } from "bun:test";
import { wall } from "@moq/clock";
import { hostTime } from "@moq/clock/test";
import type { Browser, Page } from "playwright";
import { Failure, open, readPlayerState, relabel, waitForState, waitForWatch } from "./harness";
import { SAMPLE_EVENT } from "./src/contract";

// A page that logs samples on demand and refuses evaluation, since evaluating would grant
// user activation before the gesture checks.
function fakePage() {
	const listeners = new Map<string, (arg: unknown) => void>();
	const frame = {};
	const page = {
		on(event: string, listener: (arg: unknown) => void) {
			listeners.set(event, listener);
		},
		mainFrame: () => frame,
		isClosed: () => false,
		evaluate() {
			throw new Error("evaluation would grant user activation");
		},
		goto() {},
	} as unknown as Page;
	const log = (sample: object) => listeners.get("console")?.({ text: () => SAMPLE_EVENT + JSON.stringify(sample) });
	const navigate = () => listeners.get("framenavigated")?.(frame);
	const close = () => listeners.get("close")?.(undefined);
	return { page, log, navigate, close, browser: { newPage: () => page } as unknown as Browser };
}

test("player observations never evaluate in the page", async () => {
	const { page, log, browser } = fakePage();
	const [, errors] = await open(browser, "http://localhost");
	log({ seq: 1, userActivated: false, centerPlayVisible: true, controlLabel: "Play" });
	await waitForWatch(page, errors);
	expect(await readPlayerState(page)).toMatchObject({
		seq: 1,
		userActivated: false,
		centerPlayVisible: true,
		controlLabel: "Play",
	});
});

test("a navigation discards the previous document's sample", async () => {
	const { page, log, navigate, browser } = fakePage();
	await open(browser, "http://localhost");
	log({ seq: 7 });
	navigate();
	await expect(readPlayerState(page)).rejects.toThrow("has not published a sample");
	log({ seq: 0 });
	expect((await readPlayerState(page)).seq).toBe(0);
});

test("a relabeled failure no longer carries the assertion a control is aimed at", async () => {
	const failure = await relabel("stall baseline", Promise.reject(new Failure("quality stall", "stalled"))).catch(
		(err) => err,
	);
	expect(failure).toBeInstanceOf(Failure);
	expect(failure.assertion).toBe("stall baseline");
	expect(failure.message).toContain("quality stall: stalled");

	const other = new Error("page crashed");
	await expect(relabel("stall baseline", Promise.reject(other))).rejects.toBe(other);
	await relabel("stall baseline", Promise.resolve());
});

test("a wait sees a transient sample even when the next one arrives in the same turn", async () => {
	const { page, log, browser } = fakePage();
	const [, errors] = await open(browser, "http://localhost");
	hostTime();
	const seen: number[] = [];
	const waiting = waitForState(page, errors, {
		deadline: wall().asUnixMillis() + 1000,
		description: "frame 2",
		predicate: ({ seq }) => {
			seen.push(seq);
			return seq === 2;
		},
	});
	log({ seq: 1 });
	log({ seq: 2 });
	log({ seq: 3 });
	expect((await waiting).seq).toBe(2);
	log({ seq: 4 });
	expect(seen).toEqual([1, 2]);
});

test("closing a page wakes an outstanding wait without a sample", async () => {
	const { page, browser, close } = fakePage();
	const [, errors] = await open(browser, "http://localhost");
	const waiting = waitForWatch(page, errors);
	close();
	await expect(waiting).rejects.toThrow("page closed");
});
