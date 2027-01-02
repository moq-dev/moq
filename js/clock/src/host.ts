import type { Backend } from "./backend.ts";

// The bun test preload sets `test` while each test runs; `real` is its hostTime() opt-out,
// and `denied` latches the first blocked read so swallowed errors (such as inside effects) still fail the test.
export type TestGuard = { real: boolean; denied?: string };
export const guard: {
	test?: TestGuard;
	// The test preload can drain microtasks directly through the host event loop.
	drain?: (ready: () => void) => void;
	// The test preload replaces this to track host timers across internal reschedules.
	schedule?: (check: () => void, delay: number, armed?: string) => ReturnType<typeof setTimeout>;
} = {};

function denyHostRead(owner?: TestGuard): void {
	const test = guard.test;
	// A read on an object captured during an earlier test does not belong to the test running now.
	if (!test || test.real || (owner !== undefined && owner !== test)) return;
	const error = new Error("read from the host clock: install a Manual clock or call hostTime()");
	// Capture the stack eagerly so rethrowing in afterEach preserves the offending read's call site.
	test.denied ??= error.stack ?? error.message;
	throw error;
}

/** Read the host monotonic clock, attributing any read-guard failure to `owner` when given. */
export function hostNow(owner?: TestGuard): number {
	denyHostRead(owner);
	return readNow();
}

const readNow = () => performance.now() * 1_000_000;

// DOM-only builds see numeric IDs, while Bun and Node return timer handles.
function unref(timer: number | { unref(): void }): void {
	if (typeof timer !== "number") timer.unref();
}
// The origin is the realm's performance time origin, so DOM timestamps (rAF, events, media
// callbacks) convert to an instant by unit alone.
export const host: Backend = {
	now: () => {
		denyHostRead();
		return readNow();
	},
	wall: () => {
		denyHostRead();
		return Date.now();
	},
	origin: () => {
		denyHostRead();
		return performance.timeOrigin;
	},
	arm(at, ready, ref) {
		// A timer fails only the test that armed it, and only while that test runs: one firing
		// after its test ended didn't make the test wait.
		const owner = guard.test;
		// Read at arm time, since the failure's own stack only names the host callback.
		const armed = owner ? new Error("host.arm created here").stack : undefined;
		let timer: ReturnType<typeof setTimeout> | undefined;
		let active = true;
		const check = () => {
			if (!active) return;
			const left = at - readNow();
			if (left <= 0) {
				active = false;
				ready();
				// Thrown from the host callback, so the test running now fails.
				if (armed !== undefined && owner === guard.test && !owner?.real && timer !== undefined) {
					throw new Error(
						`a timer fired on the host clock: install a Manual clock or await the event, or call hostTime()\n${armed}`,
					);
				}
			} else {
				// Hosts clamp oversized delays to 1ms and may round shorter ones down.
				const delay = Math.min(Math.ceil(left / 1_000_000), 2_147_483_647);
				timer = guard.schedule ? guard.schedule(check, delay, armed) : setTimeout(check, delay);
				if (!ref) unref(timer);
			}
		};
		check();
		return () => {
			active = false;
			if (timer !== undefined) clearTimeout(timer);
		};
	},
	task(ready) {
		// Message ports schedule a task without the nested timer's minimum delay.
		const channel = new MessageChannel();
		channel.port1.onmessage = () => {
			channel.port1.close();
			channel.port2.close();
			ready();
		};
		channel.port2.postMessage(null);
	},
};

// A host task drains every already-queued microtask, including promise chains;
// counting Promise.resolve() turns would impose an arbitrary depth limit.
export function drain(): Promise<void> {
	return new Promise(guard.drain ?? host.task);
}
