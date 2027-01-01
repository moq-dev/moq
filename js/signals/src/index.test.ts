import { describe, expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration, type Installed, Instant, now, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Computed, Derived, type Dispose, Effect, type GetPromise, Once, race, Signal } from "./index.ts";

const NO_SUBSCRIPTION_WARNING = "Effect did not subscribe to any signals; it will never rerun.";

// Flush pending microtasks. Signal notifications and effect/computed reruns are
// coalesced onto microtasks, so a chain of A -> B -> effect needs several flushes.
const flush = () => new Promise<void>((resolve) => queueMicrotask(resolve));
async function settle(times = 5): Promise<void> {
	for (let i = 0; i < times; i++) await flush();
}

test("a closed effect never calls new subscribers", async () => {
	const effect = new Effect();
	const signal = new Signal(1);
	let calls = 0;
	effect.close();
	effect.watch(signal, () => calls++);
	signal.set(2);
	await settle();
	expect(calls).toBe(0);
});

test("a subscriber added during flush waits for the next change", async () => {
	const signal = new Signal(0);
	const seen: string[] = [];
	const late = signal.subscribe((value) => seen.push(`late:${value}`));
	late();
	const first = signal.subscribe((value) => {
		seen.push(`first:${value}`);
		if (value === 1) signal.subscribe((next) => seen.push(`new:${next}`));
	});
	signal.set(1);
	await settle();
	expect(seen).toEqual(["first:1"]);
	signal.set(2);
	await settle();
	expect(seen).toEqual(["first:1", "first:2", "new:2"]);
	first();
});

test("a subscriber removed and re-registered during flush waits for the next change", async () => {
	const signal = new Signal(0);
	const seen: number[] = [];
	let dispose!: () => void;
	const callback = (value: number) => {
		seen.push(value);
	};
	signal.subscribe(() => {
		if (signal.peek() === 1) {
			dispose();
			dispose = signal.subscribe(callback);
		}
	});
	dispose = signal.subscribe(callback);
	signal.set(1);
	await settle();
	expect(seen).toEqual([]);
	signal.set(2);
	await settle();
	expect(seen).toEqual([2]);
	dispose();
});

describe("Signal", () => {
	test("peek returns the current value synchronously after set", () => {
		const count = new Signal(0);
		expect(count.peek()).toBe(0);
		count.set(1);
		expect(count.peek()).toBe(1); // value is synchronous; only notification is deferred
	});

	test("set stores a function as the value; update transforms", () => {
		const fn = () => 1;
		const held = new Signal<() => number>(fn);
		expect(held.peek()).toBe(fn);

		const other = () => 2;
		held.set(other); // stored as-is, never invoked as a transform
		expect(held.peek()).toBe(other);

		held.update(() => fn);
		expect(held.peek()).toBe(fn);
	});

	test("from shares a Signal, wraps a value, and refuses a read-only readable", () => {
		const shared = new Signal(1);
		expect(Signal.from(shared)).toBe(shared);
		expect(Signal.from<number | undefined>(undefined).peek()).toBeUndefined();
		// Wrapping one would freeze it into a truthy constant that never changes.
		const derived = new Derived([shared], (value) => value > 0);
		const foreign = { peek: () => 1, subscribe: () => () => {}, changed: () => () => {} };
		for (const readable of [derived, foreign]) {
			// @ts-expect-error A readable is neither a value nor a Signal.
			expect(() => Signal.from<number | boolean>(readable)).toThrow(TypeError);
		}
	});

	test("subscribers are notified asynchronously", async () => {
		const count = new Signal(0);
		const seen: number[] = [];
		const dispose = count.subscribe((n) => seen.push(n));

		count.set(1);
		expect(seen).toEqual([]); // not yet
		await settle();
		expect(seen).toEqual([1]);
		dispose();
	});

	test("coalesces multiple sets into one notification", async () => {
		const count = new Signal(0);
		const seen: number[] = [];
		const dispose = count.subscribe((n) => seen.push(n));

		count.set(1);
		count.set(2);
		count.set(3);
		await settle();
		expect(seen).toEqual([3]);
		dispose();
	});

	test("no notification when the net value is unchanged", async () => {
		const count = new Signal(0);
		const seen: number[] = [];
		const dispose = count.subscribe((n) => seen.push(n));

		count.set(1);
		count.set(0); // back to the original within the same tick
		await settle();
		expect(seen).toEqual([]);
		dispose();
	});

	test("deep equality avoids notifications for equal plain objects", async () => {
		const obj = new Signal<{ a: number }>({ a: 1 });
		const seen: { a: number }[] = [];
		const dispose = obj.subscribe((v) => seen.push(v));

		obj.set({ a: 1 }); // structurally equal
		await settle();
		expect(seen).toEqual([]);

		obj.set({ a: 2 });
		await settle();
		expect(seen).toEqual([{ a: 2 }]);
		dispose();
	});

	test("clock values compare by value, nested or not", async () => {
		const signal = new Signal({ delay: Duration.millis(5) });
		let notified = 0;
		const dispose = signal.subscribe(() => notified++);

		signal.set({ delay: Duration.micros(5000) });
		await settle();
		expect(notified).toBe(0);

		signal.set({ delay: Duration.millis(6) });
		await settle();
		expect(notified).toBe(1);
		dispose();
	});

	test("deep equality sees structure that reads as undefined", async () => {
		const signal = new Signal<unknown>(new Array(1));
		let notified = 0;
		const dispose = signal.subscribe(() => notified++);

		// Each step against the previous value: whether a renamed key, a length, or a hole notifies.
		const steps: [unknown, boolean][] = [
			[new Array(2), true],
			[[undefined, undefined], true],
			[{ left: undefined }, true],
			[{ right: undefined }, true],
			[{ right: undefined }, false],
			[Number.NaN, true],
			[Number.NaN, false],
		];
		for (const [value, notifies] of steps) {
			const before = notified;
			signal.set(value);
			await settle();
			expect(notified - before, `set(${String(value)})`).toBe(notifies ? 1 : 0);
		}
		dispose();
	});

	test("a listener added after an unobserved write is not notified", async () => {
		const signal = new Signal(0);
		const first = signal.subscribe(() => {});
		signal.set(1); // queues a flush
		first();
		signal.set(2); // nobody listens, so this drops the capture

		const seen: number[] = [];
		const dispose = signal.subscribe((v) => seen.push(v));
		await settle();
		expect(seen).toEqual([]); // it subscribed at 2, which never changed
		dispose();
	});

	test("update notifies only on a change, like set", async () => {
		const signal = new Signal({ n: 1 });
		const seen: { n: number }[] = [];
		const dispose = signal.subscribe((v) => seen.push(v));

		signal.update((v) => v);
		signal.update((v) => ({ ...v }));
		await settle();
		expect(seen).toEqual([]);

		signal.update((v) => ({ n: v.n + 1 }));
		await settle();
		expect(seen).toEqual([{ n: 2 }]);

		// An in-place change returned as the same object is no change to compare.
		signal.update((v) => {
			v.n++;
			return v;
		});
		await settle();
		expect(seen).toHaveLength(1);
		dispose();
	});

	test("mutate notifies once per call, even when nothing changed", async () => {
		const signal = new Signal<number[]>([]);
		let notified = 0;
		const dispose = signal.subscribe(() => notified++);

		expect(signal.mutate((v) => v.push(1))).toBe(1);
		await settle();
		expect(notified).toBe(1);

		signal.mutate(() => {});
		await settle();
		expect(notified).toBe(2);
		expect(signal.peek()).toEqual([1]);
		dispose();
	});

	test("proxy forwards a change made in place", async () => {
		const src = new Signal<number[]>([]);
		const dst = new Signal<number[]>([1]);
		const effect = new Effect();
		effect.proxy(dst, src);
		const seen: number[][] = [];
		const dispose = dst.subscribe((v) => seen.push([...v]));

		src.mutate((v) => v.push(2));
		await settle();
		expect(seen.at(-1)).toEqual([2]);

		const before = seen.length;
		src.mutate((v) => v.push(3));
		await settle();
		expect(seen.length).toBe(before + 1);
		expect(seen.at(-1)).toEqual([2, 3]);
		dispose();
		effect.close();
	});

	test("a forced set of an equal value notifies once", async () => {
		const signal = new Signal("jump");
		const seen: string[] = [];
		const dispose = signal.subscribe((v) => seen.push(v));

		signal.set("jump", true);
		signal.set("jump", true);
		await settle();
		expect(seen).toEqual(["jump"]);

		signal.set("jump");
		await settle();
		expect(seen).toEqual(["jump"]);
		dispose();
	});

	test("cyclic and very deep values compare without throwing", async () => {
		const cyclic = () => {
			const value: { self?: unknown; n: number } = { n: 1 };
			value.self = value;
			return value;
		};
		const deep = () => {
			let value: unknown = 0;
			for (let i = 0; i < 100_000; i++) value = { value };
			return value;
		};

		const signal = new Signal<unknown>(cyclic());
		let notified = 0;
		const dispose = signal.subscribe(() => notified++);
		const errors = spyOn(console, "error").mockImplementation(() => {});
		try {
			// Past the depth bound, equal values compare unequal: an extra notification is safe.
			signal.set(cyclic());
			await settle();
			signal.set(deep());
			await settle();
			signal.set(deep());
			await settle();
			expect(notified).toBe(3);
			expect(errors).not.toHaveBeenCalled();
		} finally {
			errors.mockRestore();
			dispose();
		}
	});

	test("watch delivers the current value once, even when a write lands first", async () => {
		const signal = new Signal(0);
		const seen: number[] = [];
		const dispose = signal.watch((v) => seen.push(v));
		signal.set(1);
		await settle();
		expect(seen).toEqual([1]);

		signal.set(2);
		await settle();
		expect(seen).toEqual([1, 2]);
		dispose();
	});

	test("watch delivers the current value once when a flush is already queued", async () => {
		const signal = new Signal(0);
		const other = signal.subscribe(() => {});
		signal.set(1);
		const seen: number[] = [];
		const dispose = signal.watch((v) => seen.push(v));
		await settle();
		expect(seen).toEqual([1]);
		dispose();
		other();
	});

	test("watch delivers the current value when a queued flush nets no change", async () => {
		const signal = new Signal(0);
		const seen: number[] = [];
		const dispose = signal.watch((v) => seen.push(v));
		signal.set(1);
		signal.set(0);
		await settle();
		expect(seen).toEqual([0]);
		dispose();
	});

	test("disposing a watch right away cancels its first delivery", async () => {
		const signal = new Signal(0);
		const seen: number[] = [];
		signal.watch((v) => seen.push(v))();
		await settle();
		expect(seen).toEqual([]);
	});

	test("a value set back reaches a listener that saw the middle value", async () => {
		const signal = new Signal(0);
		const before: number[] = [];
		const old = signal.subscribe((v) => before.push(v));
		signal.set(1);

		// Both register while 1 stands, so the return to 0 is a change for them.
		const during: number[] = [];
		const sub = signal.subscribe((v) => during.push(v));
		const waited = signal.changed();
		signal.set(0);

		await settle();
		expect(before).toEqual([]); // it saw 0, which never changed
		expect(during).toEqual([0]);
		expect(await waited).toBe(0);
		old();
		sub();
	});

	test("a listener already registered keeps the value it saw before the batch", async () => {
		const signal = new Signal(0);
		const seen: number[] = [];
		const fn = (v: number) => seen.push(v);
		const dispose = signal.subscribe(fn);
		signal.set(1);
		signal.subscribe(fn); // re-adding changes nothing: it saw 0
		signal.set(0);

		await settle();
		expect(seen).toEqual([]);
		dispose();
	});

	test("a waiter registered by a subscriber waits for the next change", async () => {
		const signal = new Signal(0);
		const seen: number[] = [];
		const dispose = signal.subscribe(() => {
			if (seen.length === 0) signal.changed((v) => seen.push(v));
		});
		signal.set(1);
		await settle();
		expect(seen).toEqual([]);

		signal.set(2);
		await settle();
		expect(seen).toEqual([2]);
		dispose();
	});

	test("a waiter cancelled during a flush stays cancelled", async () => {
		for (const back of [0, 3]) {
			const signal = new Signal(0);
			const keep = signal.subscribe(() => {});
			signal.set(1);
			let cancel = () => {};
			// Sees 1, so the flush reaches it even when the value goes back to 0.
			const sub = signal.subscribe(() => cancel());
			signal.set(back);
			const fired: number[] = [];
			cancel = signal.changed((v) => fired.push(v));
			await settle();

			signal.set(2);
			await settle();
			expect(fired).toEqual([]);
			keep();
			sub();
		}
	});

	for (const method of ["subscribe", "changed"] as const) {
		test(`${method} forgets a cancelled registration's mid-batch value`, async () => {
			for (const first of [0, 1]) {
				const signal = new Signal(0);
				const keep = signal.subscribe(() => {});
				const seen: number[] = [];
				const fn = (value: number) => seen.push(value);
				signal.set(first);
				const cancel = signal[method](fn);
				cancel();
				signal.set(1 - first);
				const dispose = signal[method](fn);
				cancel(); // Stale disposal must leave the new baseline alone.
				signal.set(0);
				await settle();
				expect(seen).toEqual(first === 0 ? [0] : []);
				dispose();
				keep();
			}
		});
	}

	test("a waiter keeps its own baseline when its callback also subscribes mid-batch", async () => {
		const signal = new Signal(0);
		const seen: number[] = [];
		const fn = (v: number) => seen.push(v);
		signal.changed(fn); // saw 0
		signal.set(1);
		const dispose = signal.subscribe(fn); // saw 1
		signal.set(0);

		await settle();
		expect(seen).toEqual([0]); // the subscriber only; the waiter saw 0 and keeps waiting

		signal.set(2);
		await settle();
		expect(seen).toEqual([0, 2, 2]);
		dispose();
	});

	test("a waiter cancelled and registered again during a flush waits for the next change", async () => {
		const signal = new Signal(0);
		const fired: number[] = [];
		const fn = (v: number) => fired.push(v);
		let cancel = signal.changed(fn);
		let renewed = false;
		const dispose = signal.subscribe(() => {
			if (renewed) return;
			renewed = true;
			cancel();
			cancel = signal.changed(fn);
		});

		signal.set(1);
		await settle();
		expect(fired).toEqual([]);

		signal.set(2);
		await settle();
		expect(fired).toEqual([2]);
		dispose();
	});

	test("a stale dispose leaves a newer waiter with the same callback", async () => {
		const signal = new Signal(0);
		const fired: number[] = [];
		const fn = (v: number) => fired.push(v);
		const stale = signal.changed(fn);
		signal.set(1);
		await settle();
		signal.changed(fn);
		stale();

		signal.set(2);
		await settle();
		expect(fired).toEqual([1, 2]);
	});

	test("any number of subscribers is legitimate", async () => {
		const signal = new Signal(0);
		let notified = 0;
		const disposes = Array.from({ length: 1000 }, () => signal.subscribe(() => notified++));

		signal.set(1);
		await settle();
		expect(notified).toBe(1000);
		for (const dispose of disposes) dispose();
	});
});

describe("Effect", () => {
	test("runs once on creation, tracking via get", async () => {
		const name = new Signal("world");
		const seen: string[] = [];
		const effect = new Effect((e) => {
			seen.push(e.get(name));
		});

		await settle();
		expect(seen).toEqual(["world"]);
		effect.close();
	});

	test("reruns when a tracked signal changes", async () => {
		const name = new Signal("world");
		const seen: string[] = [];
		const effect = new Effect((e) => {
			seen.push(e.get(name));
		});
		await settle();

		name.set("signals");
		await settle();
		expect(seen).toEqual(["world", "signals"]);
		effect.close();
	});

	test("runs once when a signal is set before the first run", async () => {
		const signal = new Signal(0);
		const keep = signal.subscribe(() => {});
		const seen: number[] = [];
		const effect = new Effect((e) => {
			seen.push(e.get(signal));
		});
		signal.set(1); // its flush lands after the effect has read 1
		await settle();
		expect(seen).toEqual([1]);

		signal.set(2);
		await settle();
		expect(seen).toEqual([1, 2]);
		effect.close();
		keep();
	});

	test("a nested Derived skips only the flush its effect already read", async () => {
		const source = new Signal(0);
		const double = new Derived([source], (value) => value * 2);
		const view = new Derived([double], (value) => value + 1);
		const notifications: number[] = [];
		const dispose = view.subscribe((value) => notifications.push(value));
		const seen: number[] = [];
		const effect = new Effect((e) => seen.push(e.get(view)));
		try {
			source.set(1);
			await settle();
			expect(seen).toEqual([3]);
			source.set(1, true);
			await settle();
			source.set(2);
			await settle();
			expect(seen).toEqual([3, 3, 5]);
			expect(notifications).toEqual([3, 3, 5]);
		} finally {
			effect.close();
			dispose();
		}
	});

	test("reruns for an in-place change made in the batch it first read", async () => {
		const signal = new Signal([0]);
		const keep = signal.subscribe(() => {});
		let runs = 0;
		const effect = new Effect((e) => {
			e.get(signal);
			runs++;
		});
		signal.set([1]);
		await Promise.resolve();
		signal.mutate((v) => v.push(2));
		await settle();
		expect(runs).toBe(2);
		effect.close();
		keep();
	});

	test("reruns when a signal flips back after the effect read the middle value", async () => {
		const t = new Signal(0);
		const s = new Signal(0);
		const seen: [number, number][] = [];
		const effect = new Effect((e) => {
			seen.push([e.get(t), e.get(s)]);
		});
		await settle();

		// Microtasks run: t's flush, s.set(1), the effect's rerun reading s = 1, s.set(0), and
		// then s's flush, whose net change is zero though the rerun saw 1.
		t.set(1);
		queueMicrotask(() => {
			queueMicrotask(() => s.set(0));
			s.set(1);
		});
		await settle(10);

		expect(s.peek()).toBe(0);
		expect(seen.at(-1)).toEqual([1, 0]);
		effect.close();
	});

	test("does not rerun after close", async () => {
		const name = new Signal("world");
		const seen: string[] = [];
		const effect = new Effect((e) => {
			seen.push(e.get(name));
		});
		await settle();
		effect.close();

		name.set("signals");
		await settle();
		expect(seen).toEqual(["world"]);
	});

	test("cleanup runs on rerun and close", async () => {
		const toggle = new Signal(0);
		const log: string[] = [];
		const effect = new Effect((e) => {
			const v = e.get(toggle);
			log.push(`run ${v}`);
			e.cleanup(() => log.push(`cleanup ${v}`));
		});
		await settle();

		toggle.set(1);
		await settle();
		effect.close();

		expect(log).toEqual(["run 0", "cleanup 0", "run 1", "cleanup 1"]);
	});

	test("run() returns a disposer that closes the child and releases it from the parent", async () => {
		const parent = new Effect();
		const trigger = new Signal(0);
		const runs: number[] = [];
		const log: string[] = [];

		const dispose = parent.run((e) => {
			runs.push(e.get(trigger));
			e.cleanup(() => log.push("cleanup"));
		});
		await settle();
		expect(runs).toEqual([0]);

		// Disposing runs the child's cleanup and stops it from rerunning.
		dispose();
		expect(log).toEqual(["cleanup"]);
		trigger.set(1);
		await settle();
		expect(runs).toEqual([0]);

		// Idempotent, and the child was released so closing the parent doesn't re-run its cleanup.
		dispose();
		parent.close();
		expect(log).toEqual(["cleanup"]);
	});

	test("run() children left undisposed are still closed with the parent", async () => {
		const parent = new Effect();
		const log: string[] = [];

		parent.run((e) => e.cleanup(() => log.push("a")));
		parent.run((e) => e.cleanup(() => log.push("b")));
		await settle();

		parent.close();
		expect(log.sort()).toEqual(["a", "b"]);
	});

	test("event types the listener from the target's on<type> handler", async () => {
		class Pinger extends EventTarget {
			onping: ((event: Event & { count: number }) => void) | null = null;
		}
		const target = new Pinger();
		const counts: number[] = [];
		const effect = new Effect((e) => {
			e.event(target, "ping", (event) => counts.push(event.count));
			// A type without a handler falls back to the generic listener's Event.
			e.event(target, "pong", (event) => event satisfies Event);
		});
		await settle();
		target.dispatchEvent(Object.assign(new Event("ping"), { count: 7 }));
		expect(counts).toEqual([7]);
		effect.close();
	});

	test("event-only effects do not warn and remove listeners on close", async () => {
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const target = new EventTarget();
		let events = 0;
		const effect = new Effect((e) => e.event(target, "ping", () => events++));

		try {
			await settle();
			expect(warn).not.toHaveBeenCalledWith(NO_SUBSCRIPTION_WARNING, expect.anything());

			target.dispatchEvent(new Event("ping"));
			expect(events).toBe(1);

			effect.close();
			target.dispatchEvent(new Event("ping"));
			expect(events).toBe(1);
		} finally {
			effect.close();
			warn.mockRestore();
		}
	});

	test("abort-only effects do not warn and abort scoped work on close", async () => {
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const target = new EventTarget();
		let events = 0;
		const effect = new Effect((e) => {
			target.addEventListener("ping", () => events++, { signal: e.abort });
		});

		try {
			await settle();
			expect(warn).not.toHaveBeenCalledWith(NO_SUBSCRIPTION_WARNING, expect.anything());

			target.dispatchEvent(new Event("ping"));
			expect(events).toBe(1);

			effect.close();
			target.dispatchEvent(new Event("ping"));
			expect(events).toBe(1);
		} finally {
			effect.close();
			warn.mockRestore();
		}
	});

	test("spawn does not start work after close", async () => {
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const effect = new Effect();
		let started = false;

		try {
			effect.close();
			effect.spawn(async () => {
				started = true;
			});
			await settle();

			expect(started).toBe(false);
		} finally {
			effect.close();
			warn.mockRestore();
		}
	});

	test("a cleanup that spawns during close cannot start work", async () => {
		// close() used to run the cleanups while #dispose was still defined, so a cleanup calling
		// back into the effect passed every guard. The task then outlived the close that cleared
		// #async, with no rerun left to drain it.
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const effect = new Effect();
		let started = false;
		let release!: () => void;
		const gate = new Promise<void>((resolve) => {
			release = resolve;
		});

		try {
			effect.cleanup(() => {
				effect.spawn(async () => {
					started = true;
					await gate;
				});
			});

			effect.close();
			await settle();

			expect(started).toBe(false);
		} finally {
			release();
			warn.mockRestore();
		}
	});

	test("a spawn rejection after close still reports the failure", async () => {
		const error = spyOn(console, "error").mockImplementation(() => {});
		const effect = new Effect();
		const gate = Promise.withResolvers<void>();

		try {
			effect.spawn(async () => {
				await gate.promise;
				throw new Error("boom");
			});
			effect.close();
			gate.resolve();
			await settle();

			expect(error).toHaveBeenCalledWith("spawn error", expect.any(Error));
		} finally {
			error.mockRestore();
		}
	});

	test("a spawn rejection while open is a spawn error", async () => {
		const error = spyOn(console, "error").mockImplementation(() => {});
		const effect = new Effect();

		try {
			effect.spawn(async () => {
				throw new Error("boom");
			});
			await settle();

			expect(error).toHaveBeenCalledWith("spawn error", expect.any(Error));
		} finally {
			effect.close();
			error.mockRestore();
		}
	});

	test("teardown runs last-in, first-out, nested effects included", async () => {
		// Something registered later may depend on something registered earlier, such as a nested
		// effect using its parent's connection, so it has to be released first.
		const sig = new Signal(0);
		const order: string[] = [];
		const effect = new Effect((inner) => {
			inner.get(sig);
			inner.cleanup(() => order.push("first"));
			inner.run((nested) => {
				nested.cleanup(() => order.push("nested first"));
				nested.cleanup(() => order.push("nested second"));
			});
			inner.cleanup(() => order.push("third"));
		});

		try {
			await settle();
			sig.set(1);
			await settle();

			expect(order).toEqual(["third", "nested second", "nested first", "first"]);
			order.length = 0;
		} finally {
			effect.close();
		}

		expect(order).toEqual(["third", "nested second", "nested first", "first"]);
	});

	test("a cleanup registered during close still runs", async () => {
		// Teardown that cascades still completes: `cleanup` appends onto the list close() is
		// draining rather than dropping it on the floor.
		const effect = new Effect();
		const order: string[] = [];

		effect.cleanup(() => {
			order.push("outer");
			effect.cleanup(() => order.push("inner"));
		});

		effect.close();

		expect(order).toEqual(["outer", "inner"]);
	});

	test("a deep cleanup cascade during close drains without recursing", async () => {
		// close() drains its list by index, so a chain of any depth stays flat. Running each
		// cascading cleanup nested inside its parent overflows the stack around 19k and abandons
		// every cleanup after it.
		const effect = new Effect();
		let count = 0;

		const chain = (depth: number) => {
			count++;
			if (depth > 0) effect.cleanup(() => chain(depth - 1));
		};

		effect.cleanup(() => chain(100_000));
		effect.close();

		expect(count).toBe(100_001);
	});

	test("a throwing cleanup does not abandon the rest of teardown", async () => {
		// Teardown that stops half way leaks whatever the remaining callbacks owned, so the drain
		// reports a failure and keeps going.
		const error = spyOn(console, "error").mockImplementation(() => {});
		const effect = new Effect();
		const ran: string[] = [];
		let late = false;

		try {
			effect.cleanup(() => {
				throw new Error("boom");
			});
			effect.cleanup(() => ran.push("after"));
			effect.close();

			expect(ran).toEqual(["after"]);
			expect(error).toHaveBeenCalled();

			// And the effect is left properly closed, not mid-drain.
			effect.cleanup(() => {
				late = true;
			});
			expect(late).toBe(true);
		} finally {
			error.mockRestore();
		}
	});

	test("closing from a rerun cleanup runs each teardown once", async () => {
		// `#run` and `close` share one drain, so a cleanup that closes the effect keeps popping the
		// same list rather than starting a second pass over callbacks that already ran.
		const sig = new Signal(0);
		const ran: string[] = [];
		const effect = new Effect((inner) => {
			inner.get(sig);
			inner.cleanup(() => ran.push("b"));
			inner.cleanup(() => {
				ran.push("a");
				inner.close();
			});
		});

		try {
			await settle();
			sig.set(1);
			await settle();

			expect(ran).toEqual(["a", "b"]);

			// Closed, not left mid-drain: teardown registered now runs immediately.
			let late = false;
			effect.cleanup(() => {
				late = true;
			});
			expect(late).toBe(true);
		} finally {
			effect.close();
		}
	});

	test("a deep cleanup cascade during a rerun drains without recursing", async () => {
		// The rerun path shares the drain, so a chain registered during its teardown stays flat.
		const sig = new Signal(0);
		let count = 0;
		const effect = new Effect((inner) => {
			inner.get(sig);
			inner.cleanup(() => {
				const chain = (depth: number) => {
					count++;
					if (depth > 0) inner.cleanup(() => chain(depth - 1));
				};
				chain(100_000);
			});
		});

		try {
			await settle();
			sig.set(1);
			await settle();

			expect(count).toBe(100_001);
		} finally {
			effect.close();
		}
	});

	test("cancelling a nested run during teardown does not skip the next cleanup", async () => {
		// The disposer `run` hands back removes itself from the parent while that list is being
		// drained. The cleanup still pending below it must not be stepped over or leaked.
		const sig = new Signal(0);
		const ran: string[] = [];
		const effect = new Effect((inner) => {
			inner.get(sig);
			inner.cleanup(() => ran.push("first"));
			const dispose = inner.run(() => {});
			inner.cleanup(() => {
				ran.push("last");
				dispose();
			});
		});

		try {
			await settle();
			sig.set(1);
			await settle();

			expect(ran).toEqual(["last", "first"]);
		} finally {
			effect.close();
		}
	});

	test("cleanup from a spawn that outlived its run fires immediately", async () => {
		onTestFinished(new Manual().install().close);
		// A rerun drains the dispose list before it awaits in-flight spawns, so a task resuming
		// after that point used to register teardown against the NEXT run: the resource it owned
		// stayed alive until some unrelated later teardown, or forever if there wasn't one.
		const tick = new Signal(0);
		const closed: string[] = [];
		let runs = 0;

		// Held open so the task is guaranteed to resume inside the teardown window rather
		// than racing a timer, which would let a slow runner pass this for the wrong reason.
		const gate = Promise.withResolvers<void>();

		const effect = new Effect((e) => {
			e.get(tick);
			const run = ++runs;
			if (run > 1) return;

			e.spawn(async () => {
				await gate.promise;
				e.cleanup(() => closed.push(`run ${run}`));
			});
		});

		try {
			await settle();
			tick.set(1);
			await settle();

			// The rerun has torn run 1 down and is parked awaiting its task, so run 2 has
			// not started: whatever the task does now belongs to a run that is already over.
			expect(runs).toBe(1);

			gate.resolve();
			await settle();

			expect(closed).toEqual(["run 1"]);
			expect(runs).toBe(2);
		} finally {
			effect.close();
		}
	});

	test("the 5s warning does not open the next run while a spawn is in flight", async () => {
		// The 5s timer is a diagnostic, not a cutoff. It used to win a Promise.race and open the
		// next run while the task was still in flight, which reset #stale and swapped in a fresh
		// AbortController: the task's cleanup then landed on a run it never belonged to, and its
		// `abort` guard read that run's un-aborted signal and silently passed.
		const tick = new Signal(0);
		const gate = Promise.withResolvers<void>();
		const closed: string[] = [];
		let runs = 0;
		let lateAbort: boolean | undefined;
		let immediate: boolean | undefined;

		const clock = new Manual();
		const installed = clock.install();
		const warn = spyOn(console, "warn").mockImplementation(() => {});

		const effect = new Effect((e) => {
			e.get(tick);
			const run = ++runs;
			if (run > 1) return;

			e.spawn(async () => {
				await gate.promise;

				// Read off the effect, not off a signal captured during the run: the point is
				// that the effect still exposes this run's scope while the task is in flight.
				lateAbort = e.abort.aborted;

				let ran = false;
				e.cleanup(() => {
					ran = true;
					closed.push(`run ${run}`);
				});
				immediate = ran;
			});
		});

		try {
			await settle();
			tick.set(1);
			await settle();
			expect(runs).toBe(1); // parked awaiting the task

			// Five seconds pass. The warning fires, but the next run must stay shut.
			await clock.advance(Duration.secs(5));
			expect(runs).toBe(1);
			expect(warn).toHaveBeenCalled();

			gate.resolve();
			await settle();

			// The task still owned its run, so teardown was immediate rather than deferred.
			expect(immediate).toBe(true);
			expect(closed).toEqual(["run 1"]);
			expect(lateAbort).toBe(true);

			// Only once the task settled does the rerun proceed.
			expect(runs).toBe(2);
		} finally {
			effect.close();
			installed.close();
			warn.mockRestore();
		}
	});

	test("close() during the wait releases it and drops the warning", async () => {
		// A task that never settles pins the drain. close() has to cut it loose: it already ran
		// every dispose function and there is no next run to protect, so continuing to wait would
		// keep the effect's own promise pending and fire the 5s warning at an effect that is
		// already gone.
		const tick = new Signal(0);
		const never = Promise.withResolvers<void>(); // deliberately never resolved

		const clock = new Manual();
		const installed = clock.install();
		const warn = spyOn(console, "warn").mockImplementation(() => {});

		const effect = new Effect((e) => {
			e.get(tick);
			e.spawn(async () => {
				await never.promise;
			});
		});

		try {
			await settle();
			tick.set(1);
			await settle(); // parked on the task, timer armed

			effect.close();
			await settle();

			// The wait let go, so five seconds later a closed effect is not warned about.
			await clock.advance(Duration.secs(5));
			const warned = warn.mock.calls.some((call) => String(call[0]).includes("spawn is still running"));
			expect(warned).toBe(false);
		} finally {
			effect.close();
			installed.close();
			warn.mockRestore();
		}
	});

	test("a task that never settles stalls the rerun instead of leaking", async () => {
		onTestFinished(new Manual().install().close);
		// The tradeoff the unbounded wait buys: a task ignoring both abort and cancel holds the
		// next run shut rather than handing its cleanup to a run it never belonged to. Teardown
		// of the run it did belong to still happened, and close() still recovers everything.
		const tick = new Signal(0);
		const never = Promise.withResolvers<void>();
		const closed: string[] = [];
		let runs = 0;

		const effect = new Effect((e) => {
			e.get(tick);
			if (++runs > 1) return;

			e.cleanup(() => closed.push("run 1"));
			e.spawn(async () => {
				await never.promise;
			});
		});

		try {
			await settle();
			tick.set(1);
			await settle(20);

			expect(runs).toBe(1); // stalled, not advanced
			expect(closed).toEqual(["run 1"]); // teardown still ran, before the wait

			// Further signal changes cannot sneak a run open while the task is outstanding.
			tick.set(2);
			await settle(20);
			expect(runs).toBe(1);
		} finally {
			effect.close();
		}

		// close() is never blocked, and a late registration from the wedged task fires at once.
		let late = false;
		effect.cleanup(() => {
			late = true;
		});
		expect(late).toBe(true);
	});

	test("a rerun waits for a task spawned while the previous one unwinds", async () => {
		onTestFinished(new Manual().install().close);
		// A task that spawns another as it unwinds (a read loop queueing one last handler) has to
		// keep the run open too, or the nested task inherits the same broken ownership.
		const tick = new Signal(0);
		const outer = Promise.withResolvers<void>();
		const inner = Promise.withResolvers<void>();
		const closed: string[] = [];
		let runs = 0;
		let immediate: boolean | undefined;

		const effect = new Effect((e) => {
			e.get(tick);
			if (++runs > 1) return;

			e.spawn(async () => {
				await outer.promise;

				e.spawn(async () => {
					await inner.promise;

					let ran = false;
					e.cleanup(() => {
						ran = true;
						closed.push("nested");
					});
					immediate = ran;
				});
			});
		});

		try {
			await settle();
			tick.set(1);
			await settle();
			expect(runs).toBe(1);

			// The outer task settles, but the one it spawned is still in flight.
			outer.resolve();
			await settle();
			expect(runs).toBe(1);

			inner.resolve();
			await settle();

			expect(immediate).toBe(true);
			expect(closed).toEqual(["nested"]);
			expect(runs).toBe(2);
		} finally {
			effect.close();
		}
	});

	test("a spawn that outlived its run sees that run aborted", async () => {
		onTestFinished(new Manual().install().close);
		// The scope a stale task reads has to be its own, not the incoming run's: an abort
		// signal that never fires would scope its listeners to the next run, and a race that
		// never settles would park it forever.
		const tick = new Signal(0);
		const target = new EventTarget();
		let events = 0;
		let aborted: boolean | undefined;
		let cancelled = false;
		let runs = 0;

		const gate = Promise.withResolvers<void>();

		const effect = new Effect((e) => {
			e.get(tick);
			if (++runs > 1) return;

			e.spawn(async () => {
				await gate.promise;
				aborted = e.abort.aborted;
				e.event(target, "ping", () => events++);
				await e.race([]);
				cancelled = true;
			});
		});

		try {
			await settle();
			tick.set(1);
			await settle();
			expect(runs).toBe(1);

			gate.resolve();
			await settle();

			expect(aborted).toBe(true);
			expect(cancelled).toBe(true);

			// The listener belonged to a dead run, so it must not survive into the next one.
			target.dispatchEvent(new Event("ping"));
			expect(events).toBe(0);
			expect(runs).toBe(2);
		} finally {
			effect.close();
		}
	});

	test("run() from a stale spawn defers its child to the next teardown", async () => {
		onTestFinished(new Manual().install().close);
		// Deliberately unlike cleanup(): closing the child right away would cancel its first run
		// before `fn` executes, so the teardown `fn` registers would never fire at all. Landing on
		// the next teardown is late, but it still runs and still releases.
		const tick = new Signal(0);
		const gate = Promise.withResolvers<void>();
		const log: string[] = [];
		let runs = 0;

		const effect = new Effect((e) => {
			e.get(tick);
			if (++runs > 1) return;

			e.spawn(async () => {
				await gate.promise;
				e.run((child) => {
					log.push("served");
					child.cleanup(() => log.push("released"));
				});
			});
		});

		try {
			await settle();
			tick.set(1);
			await settle();
			expect(runs).toBe(1); // stale window

			gate.resolve();
			await settle();

			// The child ran rather than being cancelled before it could serve.
			expect(log).toEqual(["served"]);
		} finally {
			effect.close();
		}

		expect(log).toEqual(["served", "released"]);
	});

	test("get() from a stale spawn does not subscribe the next run", async () => {
		onTestFinished(new Manual().install().close);
		const tick = new Signal(0);
		const other = new Signal(0);
		const gate = Promise.withResolvers<void>();
		let runs = 0;

		const effect = new Effect((e) => {
			e.get(tick);
			if (++runs > 1) return;

			e.spawn(async () => {
				await gate.promise;
				expect(e.get(other)).toBe(0);
			});
		});

		try {
			await settle();
			tick.set(1);
			await settle();
			expect(runs).toBe(1); // stale window

			gate.resolve();
			await settle();
			expect(runs).toBe(2);

			// Only the dead run read `other`.
			other.set(1);
			await settle();
			expect(runs).toBe(2);
		} finally {
			effect.close();
		}
	});

	test("cleanup after close fires immediately", async () => {
		const effect = new Effect((e) => {
			e.get(new Signal(0));
		});
		await settle();

		let closed = false;
		effect.close();
		effect.cleanup(() => {
			closed = true;
		});
		expect(closed).toBe(true);
	});

	test("empty effects still warn", async () => {
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const effect = new Effect(() => {});

		try {
			await settle();
			expect(warn).toHaveBeenCalledWith(NO_SUBSCRIPTION_WARNING, expect.anything());
		} finally {
			effect.close();
			warn.mockRestore();
		}
	});

	test("timer and interval run on the installed clock until cleanup", async () => {
		const ms = (value: number) => Duration.millis(value);
		const clock = new Manual();
		const installed = clock.install();
		const fired: string[] = [];
		const effect = new Effect();
		try {
			effect.timer(() => fired.push("timer"), ms(10));
			effect.interval(() => fired.push("tick"), ms(4));

			await clock.advance(ms(3));
			expect(fired).toEqual([]);
			await clock.advance(ms(1));
			expect(fired).toEqual(["tick"]);
			await clock.advance(ms(4));
			expect(fired).toEqual(["tick", "tick"]);
			await clock.advance(ms(2));
			expect(fired).toEqual(["tick", "tick", "timer"]);

			effect.close();
			await clock.advance(ms(20));
			expect(fired).toEqual(["tick", "tick", "timer"]);
		} finally {
			effect.close();
			installed.close();
		}
	});

	describe("self-rearming frame and timer loops", () => {
		// A fake frame clock: rAF queues, `step` runs what is queued, cancel drops it.
		function fakeFrames() {
			const queue = new Map<number, (now: number) => void>();
			const cancelled: number[] = [];
			let id = 0;
			const saved = {
				requestAnimationFrame: Object.getOwnPropertyDescriptor(globalThis, "requestAnimationFrame"),
				cancelAnimationFrame: Object.getOwnPropertyDescriptor(globalThis, "cancelAnimationFrame"),
			};
			const request: typeof requestAnimationFrame = (fn) => {
				queue.set(++id, fn);
				return id;
			};
			const cancel: typeof cancelAnimationFrame = (handle) => {
				cancelled.push(handle);
				queue.delete(handle);
			};
			for (const [name, value] of [
				["requestAnimationFrame", request],
				["cancelAnimationFrame", cancel],
			] as const) {
				Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
			}
			return {
				queue,
				cancelled,
				step() {
					const due = [...queue];
					queue.clear();
					for (const [, fn] of due) fn(0);
				},
				restore() {
					// Bun has no frame API, so put back absence rather than an undefined property.
					for (const [name, descriptor] of Object.entries(saved)) {
						if (descriptor) Object.defineProperty(globalThis, name, descriptor);
						else Reflect.deleteProperty(globalThis, name);
					}
				},
			};
		}

		// The cleanup list is private, so measure what it retains: a leaked entry per frame is a
		// closure of 100+ bytes, so the leak is several MB at this many frames against ~10 KB without.
		const FRAMES = 50_000;
		const LEAK_BUDGET = 1024 * 1024;
		const heap = () => {
			Bun.gc(true);
			return process.memoryUsage().heapUsed;
		};

		test("animate retains no cleanup per fired frame", () => {
			const frames = fakeFrames();
			const effect = new Effect();
			try {
				let remaining = FRAMES;
				const tick = () => {
					if (--remaining > 0) effect.animate(tick);
				};
				effect.animate(tick);

				// Warm up so lazy allocations don't count against the budget.
				for (let i = 0; i < 1_000; i++) frames.step();
				const before = heap();
				while (remaining > 0) frames.step();
				const grown = heap() - before;

				expect(grown).toBeLessThan(LEAK_BUDGET);
			} finally {
				effect.close();
				frames.restore();
			}
		});

		test("timer retains no cleanup per fired timeout", async () => {
			const clock = new Manual();
			const installed = clock.install();
			const effect = new Effect();
			try {
				let remaining = FRAMES;
				const tick = () => {
					if (--remaining > 0) effect.timer(tick, Duration.millis(1));
				};
				effect.timer(tick, Duration.millis(1));

				for (let i = 0; i < 200; i++) await clock.advance(Duration.millis(1));
				const before = heap();
				while (remaining > 0) await clock.advance(Duration.millis(1));
				const grown = heap() - before;

				expect(grown).toBeLessThan(LEAK_BUDGET);
			} finally {
				effect.close();
				installed.close();
			}
		});

		test("closing cancels only the pending frame, never a fired one", () => {
			const frames = fakeFrames();
			const effect = new Effect();
			try {
				let ticks = 0;
				const tick = () => {
					ticks++;
					effect.animate(tick);
				};
				effect.animate(tick);
				frames.step();
				frames.step();
				expect(ticks).toBe(2);
				expect(frames.cancelled).toEqual([]);

				effect.close();
				expect(frames.cancelled).toEqual([3]);
				frames.step();
				expect(ticks).toBe(2);
			} finally {
				effect.close();
				frames.restore();
			}
		});

		test("closing cancels a pending timer", async () => {
			const clock = new Manual();
			const installed = clock.install();
			const effect = new Effect();
			try {
				let ticks = 0;
				effect.timer(() => ticks++, Duration.millis(5));
				await clock.advance(Duration.millis(5));
				expect(ticks).toBe(1);

				effect.timer(() => ticks++, Duration.millis(5));
				effect.close();
				await clock.advance(Duration.millis(10));
				expect(ticks).toBe(1);
			} finally {
				installed.close();
			}
		});
	});
});

describe("Computed", () => {
	test("is undefined until the first run completes, then resolves", async () => {
		const a = new Signal(2);
		const b = new Signal(3);
		const sum = new Computed((e) => e.get(a) + e.get(b));

		// Like any signal, the value isn't available synchronously.
		expect(sum.peek()).toBeUndefined();
		await settle();
		expect(sum.peek()).toBe(5);
		sum.close();
	});

	test("recomputes asynchronously when a dependency changes", async () => {
		const a = new Signal(2);
		const tenfold = new Computed((e) => e.get(a) * 10);
		await settle();
		expect(tenfold.peek()).toBe(20);

		a.set(5);
		expect(tenfold.peek()).toBe(20); // not yet: a set never reruns readers synchronously
		await settle();
		expect(tenfold.peek()).toBe(50);
		tenfold.close();
	});

	test("a downstream effect reruns when the computed value changes", async () => {
		const a = new Signal(1);
		const doubled = new Computed((e) => e.get(a) * 2);
		const seen: (number | undefined)[] = [];
		const effect = new Effect((e) => {
			seen.push(e.get(doubled));
		});
		await settle();
		expect(seen.at(-1)).toBe(2);

		a.set(4);
		await settle();
		expect(seen.at(-1)).toBe(8);

		effect.close();
		doubled.close();
	});

	test("equality filtering: no downstream rerun when the output is unchanged", async () => {
		const a = new Signal(1);
		const positive = new Computed((e) => e.get(a) > 0);
		const seen: (boolean | undefined)[] = [];
		const effect = new Effect((e) => {
			seen.push(e.get(positive));
		});
		await settle();
		const base = seen.length;

		a.set(5); // still positive: computed output is unchanged
		await settle();
		expect(seen.length).toBe(base);

		a.set(-1); // now the output flips
		await settle();
		expect(seen.length).toBe(base + 1);
		expect(seen.at(-1)).toBe(false);

		effect.close();
		positive.close();
	});

	test("coalesces multiple dependency changes into a single recompute", async () => {
		const a = new Signal(1);
		const b = new Signal(1);
		let computes = 0;
		const sum = new Computed((e) => {
			computes++;
			return e.get(a) + e.get(b);
		});
		await settle();
		expect(sum.peek()).toBe(2);
		expect(computes).toBe(1);

		a.set(2);
		b.set(3);
		await settle();
		expect(computes).toBe(2);
		expect(sum.peek()).toBe(5);
		sum.close();
	});

	test("computeds nest", async () => {
		const a = new Signal(2);
		const plusOne = new Computed((e) => e.get(a) + 1);
		const timesTen = new Computed((e) => (e.get(plusOne) ?? 0) * 10);
		await settle();
		expect(timesTen.peek()).toBe(30);

		a.set(9);
		await settle();
		expect(timesTen.peek()).toBe(100);

		plusOne.close();
		timesTen.close();
	});

	test("close clears the value and notifies downstream readers once", async () => {
		const input = new Signal(1);
		const value = new Computed((effect) => effect.get(input) * 2);
		await settle();
		const seen: (number | undefined)[] = [];
		const unsubscribe = value.subscribe((next) => seen.push(next));
		try {
			input.set(3); // A queued recompute must not resurrect a closed value.
			value.close();
			expect(value.peek()).toBeUndefined();
			await settle();
			expect(seen).toEqual([undefined]);
			value.close();
			await settle();
			expect(value.peek()).toBeUndefined();
			expect(seen).toEqual([undefined]);
		} finally {
			unsubscribe();
			value.close();
		}
	});

	test("close stops recomputing", async () => {
		const a = new Signal(1);
		let computes = 0;
		const derived = new Computed((e) => {
			computes++;
			return e.get(a);
		});
		await settle();
		const before = computes;
		derived.close();

		a.set(2);
		await settle();
		expect(computes).toBe(before);
	});
});

describe("effect.computed", () => {
	// Create the computed once on a container effect, observe it from another effect.
	// (Creating and observing it in the same rerunning body would loop: the async
	// first value reschedules the body, which rebuilds the computed, and so on.)
	test("derives a value tied to the container effect", async () => {
		const a = new Signal(1);
		const b = new Signal(2);
		const container = new Effect();
		const sum = container.computed((e) => e.get(a) + e.get(b));

		const seen: (number | undefined)[] = [];
		const observer = new Effect((e) => {
			seen.push(e.get(sum));
		});
		await settle();
		expect(seen.at(-1)).toBe(3);

		a.set(10);
		await settle();
		expect(seen.at(-1)).toBe(12);

		observer.close();
		container.close();
	});

	test("is closed with its container effect", async () => {
		const a = new Signal(1);
		let computes = 0;
		const container = new Effect();
		const derived = container.computed((e) => {
			computes++;
			return e.get(a) * 2;
		});
		const observer = new Effect((e) => {
			e.get(derived);
		});
		await settle();
		const before = computes;

		container.close(); // closes derived
		a.set(5);
		await settle();
		expect(computes).toBe(before);
		observer.close();
	});
});

describe("Once", () => {
	test("rejects undefined, its pending sentinel, as a value type", () => {
		// @ts-expect-error undefined would read as still pending
		new Once<undefined>();
		// @ts-expect-error neither can a union that includes it
		new Once<number | undefined>();
		new Once<null>().set(null);
	});

	test("awaits the settled value, immediately if already settled", async () => {
		const { Once } = await import("./index.ts");
		const once = new Once<string>();

		let awaited: string | undefined;
		void once.then((v) => {
			awaited = v;
		});
		expect(awaited).toBeUndefined();

		once.set("done");
		await once; // resolves now
		expect(await once).toBe("done"); // still resolves after the fact
		expect(awaited).toBe("done");
	});

	test("peek returns undefined while pending, the value once settled", () => {
		const once = new Once<number>();
		expect(once.peek()).toBeUndefined();
		once.set(7);
		expect(once.peek()).toBe(7);
	});

	test("set throws if called twice", () => {
		const once = new Once<boolean>();
		once.set(true);
		expect(() => once.set(true)).toThrow();
	});

	test("notifies subscribers once when it settles", async () => {
		const once = new Once<string>();
		const seen: (string | undefined)[] = [];
		once.subscribe((v) => seen.push(v));
		once.set("x");
		await flush();
		expect(seen).toEqual(["x"]);
	});
});

// A GetPromise over a Once that counts the listeners currently attached to it.
function counted<T extends NonNullable<unknown> | null>(
	once = new Once<T>(),
): GetPromise<T> & { listeners: number; once: Once<T> } {
	const wrapper = {
		once,
		listeners: 0,
		peek: () => once.peek(),
		changed: ((fn?: (value: T | undefined) => void) =>
			fn ? track(once.changed(fn)) : once.changed()) as GetPromise<T>["changed"],
		subscribe: (fn: (value: T | undefined) => void) => track(once.subscribe(fn)),
		watch: (fn: (value: T | undefined) => void) => track(once.watch(fn)),
		// biome-ignore lint/suspicious/noThenProperty: mirrors Once.
		then: once.then.bind(once) as GetPromise<T>["then"],
	};
	function track(dispose: Dispose): Dispose {
		wrapper.listeners++;
		let live = true;
		return () => {
			if (!live) return;
			live = false;
			wrapper.listeners--;
			dispose();
		};
	}
	return wrapper;
}

// A thenable that counts how many reactions were attached to it.
function thenable<T>(): PromiseLike<T> & { reactions: number; resolve: (value: T) => void } {
	const inner = Promise.withResolvers<T>();
	return {
		reactions: 0,
		resolve: inner.resolve,
		// biome-ignore lint/suspicious/noThenProperty: a counting thenable.
		then(onFulfilled, onRejected) {
			this.reactions++;
			return inner.promise.then(onFulfilled, onRejected);
		},
	};
}

describe("race", () => {
	test("settles with the first value to settle", async () => {
		const slow = Promise.withResolvers<string>();
		const fast = Promise.withResolvers<string>();
		const winner = race([slow.promise, fast.promise]);
		fast.resolve("fast");
		expect(await winner).toBe("fast");
		slow.resolve("slow");
	});

	test("rejects with the first rejection", async () => {
		const pending = new Promise(() => {});
		await expect(race([pending, Promise.reject(new Error("boom"))])).rejects.toThrow("boom");
	});

	test("an already settled Once wins at once", async () => {
		const once = new Once<string>();
		once.set("done");
		expect(await race([Promise.resolve("promise"), once])).toBe("done");
	});

	test("a loser after an already settled winner is still observed", async () => {
		const unhandled: unknown[] = [];
		const onUnhandled = (reason: unknown) => unhandled.push(reason);
		process.on("unhandledRejection", onUnhandled);
		try {
			const once = new Once<string>();
			once.set("done");
			let fail!: (err: Error) => void;
			const later = new Promise<never>((_, reject) => (fail = reject));
			expect(await race([once, later])).toBe("done");
			fail(new Error("late"));
			await yieldNow();
			expect(unhandled).toEqual([]);
		} finally {
			process.off("unhandledRejection", onUnhandled);
		}
	});

	test("resolves when a pending Once settles", async () => {
		const once = new Once<number>();
		const result = race([new Promise(() => {}), once]);
		once.set(3);
		expect(await result).toBe(3);
	});

	test("many races leave a pending Once without listeners", async () => {
		const closed = counted<Error | null>();
		for (let i = 0; i < 1000; i++) {
			expect(await race([Promise.resolve(i), closed])).toBe(i);
		}
		expect(closed.listeners).toBe(0);
	});

	test("many races attach one reaction to a long-lived promise", async () => {
		const closed = thenable<string>();
		for (let i = 0; i < 1000; i++) {
			expect(await race([Promise.resolve(i), closed])).toBe(i);
		}
		expect(closed.reactions).toBe(1);

		closed.resolve("closed");
		expect(await race([new Promise(() => {}), closed])).toBe("closed");
		expect(closed.reactions).toBe(1);
	});

	test("many races against a long-lived promise leave it no listeners", async () => {
		const closed = new Promise(() => {});
		const add = spyOn(Set.prototype, "add");
		let sets: Set<unknown>[];
		try {
			for (let i = 0; i < 1000; i++) await race([Promise.resolve(i), closed]);
			sets = [...add.mock.contexts] as Set<unknown>[];
		} finally {
			add.mockRestore();
		}

		// `closed` is the last value each race listens to, so the last set added to is its listeners.
		const listeners = sets.at(-1);
		expect(sets.filter((set) => set === listeners).length).toBe(1000);
		expect(sets.every((set) => set.size === 0)).toBe(true);
	});
});

describe("effect.race", () => {
	test("resolves with the value while the run is live", async () => {
		const effect = new Effect();
		expect(await effect.race([Promise.resolve(5)])).toBe(5);
		effect.close();
	});

	test("resolves undefined when the run is torn down", async () => {
		const trigger = new Signal(0);
		let result: Promise<unknown> | undefined;
		const effect = new Effect((effect) => {
			if (effect.get(trigger) === 0) result = effect.race([new Promise(() => {})]);
		});
		await settle();
		trigger.set(1);
		expect(await result).toBeUndefined();
		effect.close();
	});

	test("takes an array, like the free race and Promise.race", async () => {
		const effect = new Effect();
		const promise = Promise.resolve(1);
		// @ts-expect-error a bare promise would otherwise resolve to itself, never awaited
		void effect.race(promise).catch(() => {});
		// @ts-expect-error variadic values are not accepted either
		void effect.race(promise, promise).catch(() => {});
		expect(await effect.race([promise])).toBe(1);
		effect.close();
	});

	test("resolves undefined on close, and at once after it", async () => {
		const effect = new Effect();
		const result = effect.race([new Promise(() => {})]);
		effect.close();
		expect(await result).toBeUndefined();
		expect(await effect.race([Promise.resolve(1)])).toBeUndefined();
	});

	test("many races leave neither teardown nor the value with a listener", async () => {
		const added = spyOn(AbortSignal.prototype, "addEventListener");
		const removed = spyOn(AbortSignal.prototype, "removeEventListener");
		try {
			const closed = counted<Error | null>();
			const effect = new Effect();
			for (let i = 0; i < 1000; i++) {
				expect(await effect.race([Promise.resolve(i), closed])).toBe(i);
			}
			expect(closed.listeners).toBe(0);
			expect(added.mock.calls.length).toBe(removed.mock.calls.length);

			// A teardown that wins releases the value's listener too.
			const pending = effect.race([closed]);
			expect(closed.listeners).toBe(1);
			effect.close();
			expect(await pending).toBeUndefined();
			expect(closed.listeners).toBe(0);
		} finally {
			added.mockRestore();
			removed.mockRestore();
		}
	});
});

describe("spawn retention", () => {
	test("an effect that never reruns drops settled tasks", async () => {
		const effect = new Effect();
		const add = spyOn(Set.prototype, "add");
		let sets: Set<unknown>[];
		try {
			for (let i = 0; i < 100; i++) effect.spawn(async () => {});
			sets = [...add.mock.contexts] as Set<unknown>[];
		} finally {
			add.mockRestore();
		}

		// The effect's own task set, found by what spawn added to it.
		const tasks = sets[0];
		expect(sets.every((set) => set === tasks)).toBe(true);
		expect(tasks?.size).toBe(100);

		await settle();
		expect(tasks?.size).toBe(0);
		effect.close();
	});

	test("a rerun still waits for a pending task", async () => {
		onTestFinished(new Manual().install().close);
		const trigger = new Signal(0);
		const task = Promise.withResolvers<void>();
		let runs = 0;
		const effect = new Effect((effect) => {
			runs++;
			effect.get(trigger);
			if (runs === 1) {
				effect.spawn(async () => {});
				effect.spawn(() => task.promise);
			}
		});
		await settle();
		trigger.set(1);
		await settle();
		expect(runs).toBe(1);

		task.resolve();
		await settle();
		expect(runs).toBe(2);
		effect.close();
	});
});

describe("Signal.race", () => {
	test.each(["subscribe", "changed", "watch"] as const)(
		"skips a %s listener disposed during settlement",
		async (method) => {
			const source = new Signal(0);
			const pending = Signal.race(source);
			pending.subscribe(() => dispose());
			const seen: (number | undefined)[] = [];
			const dispose = pending[method]((value) => seen.push(value));
			await flush();
			const initial = method === "watch" ? [undefined] : [];
			expect(seen).toEqual(initial);

			source.set(1);
			expect(await pending).toBe(1);
			expect(seen).toEqual(initial);
		},
	);

	test("starts lazily, shares listeners, and restarts after the last subscriber leaves", async () => {
		const first = counted<number>();
		const second = counted<string>();
		const pending = Signal.race(first, second);
		expect(first.listeners).toBe(0);
		expect(second.listeners).toBe(0);
		const stop = pending.subscribe(() => {});
		const cancel = pending.changed(() => {});
		expect(first.listeners).toBe(1);
		expect(second.listeners).toBe(1);
		stop();
		expect(first.listeners).toBe(1);
		cancel();
		cancel();
		expect(first.listeners).toBe(0);
		expect(second.listeners).toBe(0);

		const result = race([pending]);
		expect(first.listeners).toBe(1);
		second.once.set("changed");
		expect(await result).toBe("changed");
		expect(await pending).toBe("changed");
		expect(pending.peek()).toBe("changed");
		expect(first.listeners).toBe(0);
		expect(second.listeners).toBe(0);
	});

	test("direct await releases every source", async () => {
		const first = counted<number>();
		const second = counted<string>();
		const pending = Signal.race(first, second);
		const result = (async () => await pending)();
		await flush();
		first.once.set(7);
		expect(await result).toBe(7);
		expect(first.listeners).toBe(0);
		expect(second.listeners).toBe(0);
	});

	test("a losing outer race releases every source", async () => {
		const source = counted<number>();
		for (let i = 0; i < 1000; i++) {
			expect(await race([Signal.race(source), Promise.resolve(i)])).toBe(i);
			expect(source.listeners).toBe(0);
		}
	});

	test("effect teardown releases every source", async () => {
		const effect = new Effect();
		const source = counted<number>();
		const pending = effect.race([Signal.race(source)]);
		expect(source.listeners).toBe(1);
		effect.close();
		expect(await pending).toBeUndefined();
		expect(source.listeners).toBe(0);
	});

	test("one losing subscriber leaves another subscriber's wait alive", async () => {
		const source = counted<number>();
		const pending = Signal.race(source);
		const remaining = race([pending]);
		expect(await race([pending, Promise.resolve("other")])).toBe("other");
		expect(source.listeners).toBe(1);
		source.once.set(9);
		expect(await remaining).toBe(9);
		expect(source.listeners).toBe(0);
	});

	test("an undefined change settles direct and nested waits, including later waits", async () => {
		const source = new Signal<number | undefined>(1);
		const pending = Signal.race(source);
		const nested = race([pending]);
		source.set(undefined);
		expect(await nested).toBeUndefined();
		expect(await pending).toBeUndefined();
		expect(await race([pending, "later"])).toBeUndefined();
	});

	test("promise-valued changes retain fulfillment and rejection", async () => {
		const source = new Signal<Promise<number>>(Promise.resolve(0));
		const changed: GetPromise<number> = Signal.race(source);
		const fulfilled = race([changed]);
		source.set(Promise.resolve(1));
		expect(await fulfilled).toBe(1);
		expect(changed.peek()).toBe(1);
		const rejected = race([Signal.race(source)]);
		source.set(Promise.reject(new Error("failed")));
		await expect(rejected).rejects.toThrow("failed");
	});
});

test("await Signal.race subscribes before already queued microtasks run", async () => {
	const source = new Signal(0);
	queueMicrotask(() => source.set(1));
	expect(await Signal.race(source)).toBe(1);
});

test("races from another package copy release their source listeners", async () => {
	const module = "./index.ts?signal-race-copy";
	const copy = (await import(module)) as typeof import("./index.ts");
	const source = counted<number>();
	expect(await race([copy.Signal.race(source), Promise.resolve("other")])).toBe("other");
	expect(source.listeners).toBe(0);
});

test("an effect interval arms its first period synchronously and steps subsequent periods", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const effect = new Effect();
	const at: number[] = [];
	try {
		effect.interval(() => at.push(clock.now().since(Instant.ZERO).asNanos()), Duration.nanos(10));
		clock.jump(Duration.nanos(10));
		await clock.advance(Duration.ZERO);
		expect(at).toEqual([10]);
		await clock.advance(Duration.nanos(30));
		expect(at).toEqual([10, 20, 30, 40]);
	} finally {
		effect.close();
		installed.close();
	}
});

test("an effect interval refuses a zero period synchronously", () => {
	const effect = new Effect();
	try {
		expect(() => effect.interval(() => {}, Duration.ZERO)).toThrow(RangeError);
	} finally {
		effect.close();
	}
});

test("an effect interval delays a full period after a stalled event loop", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const effect = new Effect();
	const at: number[] = [];
	try {
		effect.interval(() => at.push(clock.now().since(Instant.ZERO).asNanos()), Duration.nanos(10));
		clock.jump(Duration.nanos(35));
		await clock.advance(Duration.ZERO);
		expect(at).toEqual([35]);
		await clock.advance(Duration.nanos(9));
		expect(at).toEqual([35]);
		await clock.advance(Duration.nanos(1));
		expect(at).toEqual([35, 45]);
	} finally {
		effect.close();
		installed.close();
	}
});

test("an effect interval starts its next period on a newly installed clock's origin", async () => {
	const first = new Manual();
	first.jump(Duration.nanos(1000));
	const installedFirst = first.install();
	const second = new Manual();
	let installedSecond: Installed | undefined;
	const effect = new Effect();
	const at: number[] = [];
	try {
		effect.interval(() => {
			at.push(now().since(Instant.ZERO).asNanos());
			if (at.length === 1) installedSecond = second.install();
		}, Duration.nanos(10));
		await first.advance(Duration.nanos(10));
		expect(at).toEqual([1010]);
		await second.advance(Duration.nanos(10));
		expect(at).toEqual([1010, 10]);
	} finally {
		effect.close();
		installedSecond?.close();
		installedFirst.close();
	}
});
