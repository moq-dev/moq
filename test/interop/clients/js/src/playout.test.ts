import { expect, test } from "bun:test";
import { hear, pitch } from "./playout";

const RATE = 48_000;
const PHASES = [
	{ hz: 440, ms: 1000 },
	{ hz: 660, ms: 500 },
];

function tone(hz: number, ms: number, level = 0.5): Float32Array {
	return Float32Array.from({ length: (RATE * ms) / 1000 }, (_, i) => level * Math.sin((2 * Math.PI * hz * i) / RATE));
}

function join(...parts: Float32Array[]): Float32Array {
	return Float32Array.from(parts.flatMap((part) => [...part]));
}

test("measures each phase's pitch, length and balance", () => {
	const silence = new Float32Array(RATE / 10);
	const left = join(silence, tone(440, 1000), tone(660, 500), silence);
	const [a, b] = hear(
		left,
		left.map((x) => x / 2),
		RATE,
		PHASES,
	);
	expect(a?.hz).toBeCloseTo(440, 1);
	expect(b?.hz).toBeCloseTo(660, 1);
	expect(a).toMatchObject({ ms: 1000, gap: 0 });
	expect(b).toMatchObject({ ms: 500, gap: 0 });
	expect(a?.balance).toBeCloseTo(0.5, 3);
});

test("counts silence inside a phase, and leaves a missing phase out", () => {
	const left = join(tone(440, 400), new Float32Array(RATE / 20), tone(440, 400));
	const [a, b] = hear(left, left, RATE, PHASES);
	expect(a).toMatchObject({ ms: 850, gap: 50 });
	expect(b).toBeUndefined();
});

test("44.1 kHz audio rendered at 48 kHz without conversion reads sharp", () => {
	expect(pitch(tone(440 * (48_000 / 44_100), 1000), RATE)).toBeCloseTo(478.9, 1);
});

test("a short transient that reads as another phase's tone moves no edge", () => {
	const left = join(tone(440, 200), tone(660, 20), tone(440, 200), tone(660, 500));
	const [a, b] = hear(left, left, RATE, PHASES);
	expect(a?.ms).toBe(420);
	expect(b?.ms).toBe(500);
});
