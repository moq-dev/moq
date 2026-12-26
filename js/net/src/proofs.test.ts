import { expect, test } from "bun:test";
import * as fc from "fast-check";
import { useManualClock } from "./clock.test-util.ts";
import { StreamCode } from "./error.ts";
import { MAX_RUNS } from "./ledger.ts";
import { MAX_PROVEN_RUNS, Proofs } from "./proofs.ts";
import { Tail } from "./tail.ts";

useManualClock();

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

// A session of tails, each leaving a gap below every group it accounts for.
function session(max: number) {
	const proofs = new Proofs(max);
	const ended: string[] = [];
	const open = (name: string) => {
		const tail = new Tail({
			grace: () => undefined,
			proven: true,
			count: proofs.open(() => ended.push(name)).count(),
		});
		let next = 0n;
		return {
			tail,
			gap: (count: number) => {
				for (let i = 0; i < count; i++, next += 2n) tail.account(next, next + 1n);
			},
		};
	};
	return { proofs, ended, open };
}

test("the costlier tail ends once two are over the session's cap, and lets go of its runs", async () => {
	const { proofs, ended, open } = session(100);
	const other = session(100);
	const [cheap, costly, elsewhere] = [open("cheap"), open("costly"), other.open("elsewhere")];
	elsewhere.gap(101);
	costly.gap(61);
	cheap.gap(41);
	await settle();
	expect(ended).toEqual([]);
	expect(proofs.runs).toBe(100);

	cheap.gap(1);
	expect(proofs.runs).toBe(41);
	await settle();
	expect(ended).toEqual(["costly"]);

	// It counts nothing while it winds down, so it never ends another.
	costly.gap(200);
	expect(proofs.runs).toBe(41);
	costly.tail.close();
	cheap.tail.close();
	expect(proofs.runs).toBe(0);
	await settle();
	expect(ended).toEqual(["costly"]);
	expect(other.ended).toEqual([]);
	expect(other.proofs.runs).toBe(100);
});

test("tails in order count nothing, however many", async () => {
	const { proofs, ended, open } = session(1);
	for (let i = 0; i < 100; i++) {
		const { tail } = open(`${i}`);
		for (let key = 0n; key < 10n; key++) tail.account(key, key + 1n);
	}
	await settle();
	expect(proofs.runs).toBe(0);
	expect(ended).toEqual([]);
});

test("a lossy feed the publisher answers for counts nothing", async () => {
	const { proofs, ended, open } = session(1);
	const { tail } = open("lossy");
	for (let key = 0n; key < 200n; key += 2n) {
		tail.account(key, key + 1n);
		tail.drop(key + 1n, key + 2n, StreamCode.Old);
	}
	await settle();
	expect(proofs.runs).toBe(0);
	expect(ended).toEqual([]);
});

test("a subscription's ledgers reach their own bounds within the session's cap", () => {
	// Its tail and its copy's arrivals, neither of which holds more than MAX_RUNS.
	expect(2 * (MAX_RUNS - 1)).toBeLessThan(MAX_PROVEN_RUNS);
});

test("a session is cut only past MAX_PROVEN_RUNS", async () => {
	const proofs = new Proofs();
	let cuts = 0;
	const count = proofs.open(() => cuts++).count();
	count(MAX_PROVEN_RUNS);
	await settle();
	expect([proofs.runs, cuts]).toEqual([MAX_PROVEN_RUNS, 0]);
	count(MAX_PROVEN_RUNS + 1);
	await settle();
	expect([proofs.runs, cuts]).toEqual([0, 1]);
});

test("one group's tail accounts for that group alone", () => {
	const tail = new Tail({ grace: () => undefined, proven: true, only: 10n });
	for (let key = 1n; key < 200n; key += 2n) tail.account(key, key + 1n);
	expect(tail.accounted(0n, 200n)).toEqual([]);
	tail.account(0n, 50n);
	expect(tail.accounted(0n, 200n)).toEqual([{ start: 10n, end: 11n }]);
});

test("the ranking matches a scan", async () => {
	const op = fc.record({ share: fc.nat(7), ledger: fc.nat(1), size: fc.nat(12) });
	await fc.assert(
		fc.property(fc.array(op, { maxLength: 60 }), (ops) => {
			const max = 20;
			const proofs = new Proofs(max);
			const ids = [...Array(8).keys()];
			const share = ids.map(() => proofs.open(() => {}));
			const count = share.map((share) => [share.count(), share.count()]);
			// The runs each still counts, by ledger, or undefined once it ended.
			const model: ([number, number] | undefined)[] = ids.map(() => [0, 0]);
			const held = (id: number) => (model[id] ? model[id][0] + model[id][1] : 0);
			const total = () => ids.reduce((sum, id) => sum + held(id), 0);
			for (const { share: id, ledger, size } of ops) {
				count[id][ledger](size);
				const runs = model[id];
				if (runs) runs[ledger] = size;
				while (total() > max) {
					const costliest = ids.reduce((best, id) => (held(id) >= held(best) ? id : best));
					model[costliest] = undefined;
				}
				expect(proofs.runs).toBe(total());
				expect(share.map((share) => share.runs)).toEqual(ids.map(held));
			}
		}),
	);
});
