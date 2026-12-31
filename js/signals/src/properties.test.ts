import { expect, onTestFinished, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as fc from "fast-check";
import { Computed, Derived, Effect, Once, race, Signal } from "./index.ts";

const settings = { seed: Number(process.env.MOQ_SIGNALS_SEED ?? 0x7369676e), numRuns: 256 };

const flush = () => new Promise<void>((resolve) => queueMicrotask(resolve));
async function settle(times = 5): Promise<void> {
	for (let i = 0; i < times; i++) await flush();
}

// Class instances compare by identity, so two boxes holding the same value are never equal.
class Box {
	value = 0;
}
const boxes = [new Box(), new Box()];

// A small vocabulary, so independently generated values are often structurally equal
// but distinct references. Leaning on `undefined` makes a renamed key whose value reads the
// same either way (`{ a: undefined }` to `{ b: undefined }`) come up often.
const leaf = fc.oneof(
	{ arbitrary: fc.constant(undefined), weight: 3 },
	fc.constantFrom<unknown>(0, -0, Number.NaN, ...boxes),
);
const value: fc.Arbitrary<unknown> = fc.letrec<{ value: unknown }>((tie) => ({
	value: fc.oneof(
		{ maxDepth: 2, depthSize: "small" },
		leaf,
		fc.array(tie("value"), { maxLength: 2 }),
		fc.sparseArray(tie("value"), { maxLength: 3 }),
		fc.dictionary(fc.constantFrom("a", "b"), tie("value"), { maxKeys: 2 }),
	),
})).value;

// The reference equality: two values are equal when they print the same structure.
// Plain objects ignore key order; arrays keep their length and holes; anything else
// (class instances) is its identity. Numbers use SameValueZero, like a Set.
const ids = new Map<object, number>();
function shape(v: unknown): string {
	if (typeof v !== "object" || v === null) return Object.is(v, -0) ? "number:0" : `${typeof v}:${String(v)}`;
	const proto = Object.getPrototypeOf(v);
	if (proto === Array.prototype) {
		const items = Array.from({ length: (v as unknown[]).length }, (_, i) =>
			i in v ? shape((v as unknown[])[i]) : "hole",
		);
		return `[${items.join(",")}]`;
	}
	if (proto === Object.prototype) {
		const entries = Object.keys(v)
			.sort()
			.map((k) => `${JSON.stringify(k)}=${shape((v as Record<string, unknown>)[k])}`);
		return `{${entries.join(",")}}`;
	}
	if (!ids.has(v)) ids.set(v, ids.size);
	return `#${ids.get(v)}`;
}

type Kind = "subscribe" | "changed" | "effect";

// `clone` copies the value with fresh references, which must not notify. `rename` moves a
// plain object's first key to an unused one and `grow` appends a hole to an array. Both change
// the structure, so both must notify even when the moved value is `undefined` and holes read
// as `undefined`.
type Edit = "clone" | "rename" | "grow";

const isPlain = (v: unknown): v is Record<string, unknown> =>
	typeof v === "object" && v !== null && Object.getPrototypeOf(v) === Object.prototype;

function clone(v: unknown): unknown {
	if (Array.isArray(v)) {
		const copy: unknown[] = new Array(v.length);
		for (const i of Object.keys(v)) copy[Number(i)] = clone(v[Number(i)]);
		return copy;
	}
	if (isPlain(v)) return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, clone(x)]));
	return v;
}

function edit(v: unknown, kind: Edit): unknown {
	const copy = clone(v);
	if (kind === "grow" && Array.isArray(copy)) copy.length++;
	if (kind === "rename" && isPlain(copy)) {
		const [from] = Object.keys(copy);
		const to = ["a", "b", "c"].find((k) => !Object.hasOwn(copy, k));
		if (from !== undefined && to !== undefined) {
			copy[to] = copy[from];
			delete copy[from];
		}
	}
	return copy;
}

type Op =
	| { op: "set"; via: "set" | "update"; value: unknown; force: boolean }
	// Changes nothing in place, which must notify all the same.
	| { op: "mutate" }
	// Sets a near-copy of the current value, where equality bugs hide.
	| { op: "edit"; edit: Edit }
	// Sets a copy of the value from before this batch, so the flush nets no change.
	| { op: "revert" }
	| { op: "listen"; kind: Kind }
	// Picks any listener, including a gone one, since disposing twice must be harmless.
	| { op: "unlisten"; index: number };

const op: fc.Arbitrary<Op> = fc.oneof(
	fc
		.record({ op: fc.constant("set" as const), via: fc.constantFrom("set", "update"), value, force: fc.boolean() })
		.map((o) => (o.via === "update" ? { ...o, force: false } : o)),
	fc.constant({ op: "mutate" as const }),
	fc.constant({ op: "revert" as const }),
	fc.record({ op: fc.constant("edit" as const), edit: fc.constantFrom<Edit>("clone", "rename", "grow") }),
	fc.record({ op: fc.constant("listen" as const), kind: fc.constantFrom<Kind>("subscribe", "changed", "effect") }),
	fc.record({ op: fc.constant("unlisten" as const), index: fc.nat() }),
);

// A listener's expected deliveries. An effect is pending until its run subscribes it, and a
// listener is gone once disposed or, for `changed`, once it fired; gone ones must stay quiet.
// `saw` is the value it read when it registered while a flush was pending.
type Listener = { kind: Kind; seen: unknown[]; pending: boolean; gone: boolean; saw?: { value: unknown } };

// The reference model of the notification contract. A write captures the value it replaces,
// and the flush at the end of the microtask delivers the final value to every listener when
// it differs from that capture or the write was forced, and to a listener that registered
// mid-batch when it differs from the value that listener read. An effect that registered mid-batch
// compares only against what it read, since it always reads as it registers. A write while nobody listens
// drops the capture, so nothing is delivered for it. `update` is an unforced write and `mutate` a
// forced write of the current value, since no write method may notify differently.
type Model = {
	value: unknown;
	base?: { value: unknown };
	force: boolean;
	listeners: Map<number, Listener>;
	// Microtasks in queue order: the signal's flush, or an effect's run.
	queue: ("flush" | number)[];
};

type Real = {
	signal: Signal<unknown>;
	seen: Map<number, unknown[]>;
	dispose: Map<number, () => void>;
};

// The model's half of a write.
function write(m: Model, value: unknown, force: boolean): void {
	m.base ??= { value: m.value };
	m.value = value;
	if (force) m.force = true;
	if (![...m.listeners.values()].some((l) => !l.pending && !l.gone)) {
		m.base = undefined;
		m.force = false;
	} else if (!m.queue.includes("flush")) {
		m.queue.push("flush");
	}
}

function apply(m: Model, r: Real, o: Op): void {
	switch (o.op) {
		case "edit":
			apply(m, r, { op: "set", via: "set", value: edit(m.value, o.edit), force: false });
			return;
		case "revert":
			apply(m, r, { op: "set", via: "set", value: clone(m.base ? m.base.value : m.value), force: false });
			return;
		case "mutate":
			r.signal.mutate(() => {});
			write(m, m.value, true);
			return;
		case "set": {
			if (o.via === "update") r.signal.update(() => o.value);
			else if (o.force) r.signal.set(o.value, true);
			else r.signal.set(o.value);
			write(m, o.value, o.force);
			return;
		}
		case "listen": {
			const id = m.listeners.size;
			const seen: unknown[] = [];
			r.seen.set(id, seen);
			if (o.kind === "subscribe") {
				r.dispose.set(
					id,
					r.signal.subscribe((v) => seen.push(v)),
				);
			} else if (o.kind === "changed") {
				r.dispose.set(
					id,
					r.signal.changed((v) => seen.push(v)),
				);
			} else {
				const effect = new Effect((effect) => {
					seen.push(effect.get(r.signal));
				});
				r.dispose.set(id, () => effect.close());
				m.queue.push(id);
			}
			const saw = m.base && o.kind !== "effect" ? { value: m.value } : undefined;
			m.listeners.set(id, { kind: o.kind, seen: [], pending: o.kind === "effect", gone: false, saw });
			return;
		}
		case "unlisten": {
			if (m.listeners.size === 0) return;
			const id = o.index % m.listeners.size;
			r.dispose.get(id)?.();
			const l = m.listeners.get(id);
			if (l) l.gone = true;
			return;
		}
	}
}

// Drains the model's microtask queue, as the real one drains during a flush.
function settleModel(m: Model): void {
	for (let task = m.queue.shift(); task !== undefined; task = m.queue.shift()) {
		if (task !== "flush") {
			const effect = m.listeners.get(task);
			if (!effect || effect.gone) continue;
			effect.pending = false;
			effect.seen.push(m.value);
			effect.saw = m.base ? { value: m.value } : undefined;
			continue;
		}

		const base = m.base;
		const force = m.force;
		m.base = undefined;
		m.force = false;
		if (!base) continue;
		const changed = force || shape(base.value) !== shape(m.value);

		for (const [id, l] of m.listeners) {
			const saw = l.saw;
			l.saw = undefined;
			if (l.pending || l.gone) continue;
			const differs = saw !== undefined && shape(saw.value) !== shape(m.value);
			if (l.kind === "effect" && saw ? !force && !differs : !changed && !differs) continue;
			if (l.kind === "effect") {
				// An effect reruns on a later microtask, reading the value then.
				l.pending = true;
				m.queue.push(id);
			} else {
				l.seen.push(m.value);
				if (l.kind === "changed") l.gone = true;
			}
		}
	}
}

// One microtask's worth of synchronous operations, then a flush.
class Tick implements fc.AsyncCommand<Model, Real> {
	readonly ops: Op[];
	constructor(ops: Op[]) {
		this.ops = ops;
	}
	check = () => true;
	async run(m: Model, r: Real) {
		for (const o of this.ops) apply(m, r, o);

		for (let i = 0; i < 8; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
		settleModel(m);

		for (const [id, l] of m.listeners) {
			const seen = r.seen.get(id) ?? [];
			expect(seen.length, `listener ${id} (${l.kind}) deliveries`).toBe(l.seen.length);
			for (let i = 0; i < seen.length; i++) expect(seen[i]).toBe(l.seen[i]);
		}
	}
	toString() {
		return `tick(${fc.stringify(this.ops)})`;
	}
}

test("signal notifies listeners exactly when the value changes", async () => {
	const ticks = [fc.array(op, { minLength: 1, maxLength: 6 }).map((ops) => new Tick(ops))];

	await fc.assert(
		fc.asyncProperty(value, fc.commands(ticks, { maxCommands: 12 }), async (initial, cmds) => {
			const real: Real = { signal: new Signal(initial), seen: new Map(), dispose: new Map() };
			const model: Model = { value: initial, force: false, listeners: new Map(), queue: [] };
			try {
				await fc.asyncModelRun(() => ({ model, real }), cmds);
			} finally {
				for (const dispose of real.dispose.values()) dispose();
			}
		}),
		settings,
	);
});

// Signals batch on the microtask queue. A write made inside a subscriber
// schedules another batch before the downstream effect runs.
test("diamond joins see one consistent pair per nested batch", async () => {
	await fc.assert(
		fc.asyncProperty(
			fc.boolean(),
			fc.array(fc.array(fc.integer({ min: -8, max: 8 }), { minLength: 1 }), { minLength: 1 }),
			async (computed, batches) => {
				const input = new Signal(0);
				const root = new Signal(0);
				const stop = input.subscribe((n) => {
					root.set(n + 1);
					root.set(n);
				});
				const branch = (scale: number) =>
					computed ? new Computed((e) => e.get(root) * scale) : new Derived([root], (n) => n * scale);
				const left = branch(2),
					right = branch(3);
				const seen: unknown[] = [];
				const join = new Effect((e) => {
					seen.push([e.get(left), e.get(right)]);
				});
				const expected = [[0, 0]];
				try {
					await Promise.resolve();
					for (const batch of batches) {
						const before = input.peek();
						for (const n of batch) input.set(n);
						const n = input.peek();
						if (n !== before) expected.push([2 * n, 3 * n]);
						// input flush, root flush, branch runs and flushes, join
						for (let i = 0; i < 5; i++) await Promise.resolve();
						expect(seen).toEqual(expected);
					}
				} finally {
					stop();
					join.close();
					if (left instanceof Computed) left.close();
					if (right instanceof Computed) right.close();
				}
			},
		),
		settings,
	);
});

test("Once settles exactly once and losing races stay settled", async () => {
	await fc.assert(
		fc.asyncProperty(fc.integer(), fc.integer(), fc.boolean(), fc.boolean(), async (a, b, reverse, early) => {
			const first = new Once<number>(),
				second = new Once<number>();
			const seen: number[] = [];
			const stop = first.subscribe((n) => {
				if (n !== undefined) seen.push(n);
			});
			if (early) first.set(a);
			const winner = race(reverse ? [second, first] : [first, second]);
			if (!early) second.set(b);
			expect(await winner).toBe(early ? a : b);
			if (early) second.set(b);
			else first.set(a);
			expect(await first).toBe(a);
			expect(await second).toBe(b);
			expect(() => first.set(b)).toThrow();
			expect(await race(reverse ? [second, first] : [first, second])).toBe(reverse ? b : a);
			expect(seen).toEqual([a]);
			stop();
		}),
		settings,
	);
});

test("stale async cleanup, reentrant close and queued reruns", async () => {
	onTestFinished(new Manual().install().close);
	await fc.assert(
		fc.asyncProperty(
			fc.constantFrom("cleanup", "pending", "resumed", "rerun"),
			fc.array(fc.integer(), { minLength: 1 }),
			async (when, writes) => {
				const trigger = new Signal(0);
				const release = Promise.withResolvers<void>();
				const drained = Promise.withResolvers<void>();
				const resumed = Promise.withResolvers<void>();
				const reran = Promise.withResolvers<void>();
				const log: string[] = [];
				const effect = new Effect((e) => {
					const n = e.get(trigger);
					log.push(`run ${n}`);
					if (n !== 0) {
						reran.resolve();
						return;
					}
					e.cleanup(() => log.push("dispose"));
					e.cleanup(() => {
						e.cleanup(() => log.push("nested"));
						if (when === "cleanup") e.close();
						drained.resolve();
					});
					e.spawn(async () => {
						await release.promise;
						e.cleanup(() => log.push("late"));
						if (when === "resumed") e.close();
						resumed.resolve();
					});
				});
				try {
					await Promise.resolve();
					trigger.set(1);
					await drained.promise;
					if (when === "pending") effect.close();
					for (const n of writes) trigger.set(n);
					trigger.set(2);
					expect(log).toEqual(["run 0", "nested", "dispose"]);
					release.resolve();
					await resumed.promise;
					if (when === "rerun") await reran.promise;
					effect.close();
					expect(log).toEqual(["run 0", "nested", "dispose", "late", ...(when === "rerun" ? ["run 2"] : [])]);
				} finally {
					release.resolve();
					effect.close();
				}
			},
		),
		settings,
	);
});

// This is intentionally a graph rather than a collection of isolated signal cases. It exercises
// the coalescing boundary where a source fans out through two computed nodes and rejoins in one
// effect, including equal writes that must not create a glitch.
test("randomized signal/computed/effect DAG stays glitch-free and disposes cleanly", async () => {
	await fc.assert(
		fc.asyncProperty(
			fc.array(fc.integer({ min: -20, max: 20 }), { minLength: 1, maxLength: 24 }),
			async (writes) => {
				const source = new Signal(0);
				const left = new Computed((effect) => effect.get(source) * 2);
				const right = new Computed((effect) => effect.get(source) + 7);
				const seen: [number, number][] = [];
				const effect = new Effect((run) => {
					const a = run.get(left);
					const b = run.get(right);
					if (a !== undefined && b !== undefined) seen.push([a, b]);
				});
				try {
					await settle();
					for (const value of writes) {
						source.set(value);
						await settle();
						const last = seen.at(-1);
						expect(last).toBeDefined();
						if (last === undefined) return;
						expect(last).toEqual([value * 2, value + 7]);
					}
				} finally {
					effect.close();
					left.close();
					right.close();
				}
				const before = seen.length;
				source.set(99);
				await settle();
				expect(seen.length).toBe(before);
			},
		),
		settings,
	);
});

// A short deterministic cleanup probe protects the self-rearming timer path without relying on
// host-clock sleeps or a large heap threshold.
test("self-rearming timer cleanup leaves no pending callback", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const effect = new Effect();
	let fired = 0;
	try {
		const tick = () => {
			fired++;
			if (fired < 32) effect.timer(tick, Duration.millis(1));
		};
		effect.timer(tick, Duration.millis(1));
		for (let i = 0; i < 8; i++) await clock.advance(Duration.millis(1));
		const before = fired;
		effect.close();
		await clock.advance(Duration.millis(100));
		expect(fired).toBe(before);
	} finally {
		effect.close();
		installed.close();
	}
});
