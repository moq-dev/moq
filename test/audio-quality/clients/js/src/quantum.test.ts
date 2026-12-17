import { describe, expect, test } from "bun:test";
import { classify, Ledger } from "./quantum.ts";

const quantum = (values: number[], channels = 2) => Array.from({ length: channels }, () => Float32Array.from(values));
const tone = (length: number) => Array.from({ length }, (_, i) => 0.5 * Math.sin(i / 3 + 0.1));

describe("classify", () => {
	test("a quantum the ring filled is full", () => {
		expect(classify(quantum(tone(128)), 128, 0).fill).toBe("full");
	});

	test("what the ring did not supply is missing, however the player faded it", () => {
		// A fade to the shortfall ends on an exact zero one sample early; the ring's count does not.
		const values = [...tone(99), ...new Array(29).fill(0)];
		expect(classify(quantum(values), 128, 28)).toMatchObject({ fill: "short", missing: 28 });
	});

	test("a quantum the player concealed still counts as missing", () => {
		expect(classify(quantum(tone(128)), 128, 128)).toMatchObject({ fill: "silent", missing: 128 });
	});

	test("declared silence the ring owed nothing for is full, though it is quiet", () => {
		expect(classify(quantum(new Array(128).fill(0)), 128, 0)).toMatchObject({ fill: "full", missing: 0, power: 0 });
		expect(classify([], 128, 128)).toMatchObject({ fill: "silent", missing: 128, power: 0 });
	});
});

describe("Ledger", () => {
	const RATE = 48000;
	const full = classify(quantum(tone(128)), 128, 0);
	const short = classify(quantum([...tone(64), ...new Array(64).fill(0)]), 128, 64);
	const silent = classify(quantum(new Array(128).fill(0)), 128, 128);

	test("the tune-in before the first audible quantum is not a gap", () => {
		const ledger = new Ledger(RATE, 0.001);
		ledger.add(0, 128, silent);
		ledger.add(128, 128, silent);
		ledger.add(256, 128, full);
		expect(ledger.counts).toEqual({ quanta: 1, quiet: 0 });
		expect(ledger.take()).toEqual([]);
	});

	test("consecutive unfilled quanta are one gap, closed by the next full one", () => {
		const ledger = new Ledger(RATE, 0.001);
		ledger.add(0, 128, full);
		ledger.add(128, 128, short);
		ledger.add(256, 128, silent);
		ledger.add(384, 128, short);
		expect(ledger.take()).toEqual([]);

		ledger.add(512, 128, full);
		const [gap, ...rest] = ledger.take();
		expect(rest).toEqual([]);
		// Starts at the first missing sample, half-way through the first short quantum.
		expect(gap?.at).toBeCloseTo((192 / RATE) * 1000);
		expect(gap?.ms).toBeCloseTo(((64 + 128 + 64) / RATE) * 1000);
		expect(gap).toMatchObject({ quanta: 3, short: 2 });
		expect(ledger.counts).toEqual({ quanta: 5, quiet: 1 });
	});

	test("a run that ends inside a gap still reports it once finished", () => {
		const ledger = new Ledger(RATE, 0.001);
		ledger.add(0, 128, full);
		ledger.add(128, 128, silent);
		ledger.add(256, 128, silent);
		expect(ledger.take()).toEqual([]);

		ledger.finish();
		const [gap, ...rest] = ledger.take();
		expect(rest).toEqual([]);
		expect(gap?.ms).toBeCloseTo((256 / RATE) * 1000);
		expect(gap).toMatchObject({ quanta: 2, short: 0 });
	});
});
