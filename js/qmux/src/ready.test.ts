import { expect, test } from "bun:test";
import * as fc from "fast-check";
import { Ready, type Waiter } from "./ready.ts";

const waiter = (id: bigint, order: number, seq: number): Waiter => ({
	id,
	order,
	seq,
	bytes: new Uint8Array(),
	resolve: () => {},
	reject: () => {},
});

test("peeks what a scan for the highest order, then the oldest, would find", () => {
	const id = fc.bigInt(0n, 12n);
	const order = fc.oneof(fc.integer({ min: -3, max: 3 }), fc.constantFrom(-Infinity, Infinity));
	const op = fc.oneof(
		fc.record({ type: fc.constant("push" as const), id, order }),
		fc.record({ type: fc.constant("reorder" as const), id, order }),
		fc.record({ type: fc.constant("remove" as const), id }),
		fc.record({ type: fc.constant("take" as const) }),
	);
	void fc.assert(
		fc.property(fc.array(op, { maxLength: 80 }), (ops) => {
			const ready = new Ready();
			const model = new Map<bigint, { order: number; seq: number }>();
			let seq = 0;
			const next = () =>
				[...model].sort(([, a], [, b]) =>
					a.order === b.order ? a.seq - b.seq : a.order < b.order ? 1 : -1,
				)[0];
			for (const op of ops) {
				if (op.type === "push") {
					if (model.has(op.id)) continue;
					model.set(op.id, { order: op.order, seq });
					ready.push(waiter(op.id, op.order, seq++));
				} else if (op.type === "reorder") {
					const entry = model.get(op.id);
					if (entry) entry.order = op.order;
					ready.reorder(op.id, op.order);
				} else {
					const target = op.type === "take" ? next()?.[0] : op.id;
					if (target === undefined) continue;
					expect(ready.remove(target)?.seq).toBe(model.get(target)?.seq);
					model.delete(target);
				}
				expect(ready.size).toBe(model.size);
				expect(ready.peek()?.id).toBe(next()?.[0]);
				for (const [id] of model) expect(ready.has(id)).toBe(true);
			}
		}),
		{ numRuns: 500 },
	);
});

test("clear rejects every frame", () => {
	const ready = new Ready();
	const errors: Error[] = [];
	for (let i = 0; i < 3; i++) ready.push({ ...waiter(BigInt(i), i, i), reject: (err) => errors.push(err) });
	const reason = new Error("closed");
	ready.clear(reason);
	expect(errors).toEqual([reason, reason, reason]);
	expect(ready.peek()).toBeUndefined();
});
