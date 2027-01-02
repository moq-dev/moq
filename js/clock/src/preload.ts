// Bun only. hostTime() permits real time, but every test must still clean up its timers and console spies.
import { afterEach, beforeEach, mock, onTestFinished, spyOn } from "bun:test";
import { reset } from "./ambient.ts";
import { guard, type TestGuard } from "./host.ts";

const {
	setTimeout: timeout,
	setInterval: interval,
	clearTimeout: stopTimeout,
	clearInterval: stopInterval,
} = globalThis;
type Handle = ReturnType<typeof timeout>;
const timers = new Map<number, { handle: Handle; stack: string }>();
const spies = new Map<PropertyKey, { spy: { mockRestore(): void }; stack: string }>();

// Capture the value before changing the live binding. Bun reuses an already installed spy.
const nativeSpyOn = spyOn;
mock.module("bun:test", () => ({
	spyOn(...args: Parameters<typeof nativeSpyOn>) {
		const [target, method] = args;
		if (!guard.test || target !== console) return nativeSpyOn(...args);
		const original = Reflect.get(console, method);
		const spy = nativeSpyOn(...args);
		if (spy !== original) {
			const error = new Error(`console.${String(method)} spy leaked`);
			spies.set(method, { spy, stack: error.stack ?? error.message });
		}
		return spy;
	},
}));

// The host backend supplies the same creation stack for every replacement of its timeout.
// Use the native timeout directly so that a single arm never counts twice.
function schedule(callback: Bun.TimerHandler, delay?: number, stack?: string, ...args: unknown[]) {
	if (!stack) return timeout(callback, delay, ...args);
	const handle = timeout(
		function (this: Handle, ...values: unknown[]) {
			timers.delete(+handle);
			return callback.apply(this, values);
		},
		delay,
		...args,
	);
	timers.set(+handle, { handle, stack });
	return handle;
}

// Bun can schedule a real task directly. A Manual drain needs a task boundary, but
// opening and closing two MessagePorts per turn dominates fine-grained simulations.
guard.drain = (ready) => {
	setImmediate(ready);
};

guard.schedule = schedule;
globalThis.setTimeout = ((callback: Bun.TimerHandler, delay?: number, ...args: unknown[]) =>
	schedule(callback, delay, guard.test && new Error("host timeout leaked").stack, ...args)) as typeof timeout;
globalThis.setInterval = ((callback: Bun.TimerHandler, delay?: number, ...args: unknown[]) => {
	const handle = interval(callback, delay, ...args);
	if (guard.test) {
		const error = new Error("host interval leaked");
		timers.set(+handle, { handle, stack: error.stack ?? error.message });
	}
	return handle;
}) as typeof interval;

// Bun accepts the native handle or its numeric ID for either clear.
globalThis.clearTimeout = (handle) => {
	if (handle !== undefined) timers.delete(+handle);
	stopTimeout(handle as Handle);
};
globalThis.clearInterval = (handle) => {
	if (handle !== undefined) timers.delete(+handle);
	stopInterval(handle as Handle);
};

function finish(owner: TestGuard): string[] {
	if (owner !== guard.test) return [];
	guard.test = undefined;
	reset();
	const errors = owner.denied ? [owner.denied] : [];
	for (const { handle, stack } of timers.values()) {
		// Bun's close() and Symbol.dispose cancel without going through either global clear.
		if ("_destroyed" in handle && handle._destroyed) continue;
		errors.push(stack);
		stopTimeout(handle);
	}
	timers.clear();
	for (const [method, { spy, stack }] of spies) {
		if (Reflect.get(console, method) !== spy) continue;
		errors.push(stack);
		spy.mockRestore();
	}
	spies.clear();
	return errors;
}

beforeEach(() => {
	// A timeout or throwing teardown can skip the previous test's finish callback.
	if (guard.test) finish(guard.test);
	reset();
	guard.test = { real: false };
});

afterEach(() => {
	const owner = guard.test;
	if (!owner) return;
	// Bun runs preload afterEach hooks FIFO. Later preloads (cache sweeps) and the test's
	// own finish callbacks still get to clean up before we inspect what remains.
	onTestFinished(() => {
		const errors = finish(owner);
		if (errors.length) throw new Error(errors.join("\n\n"));
	});
});
