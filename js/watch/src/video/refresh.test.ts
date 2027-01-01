import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { Duration, type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import { Renderer } from "./renderer.ts";

let clock: Manual;
let installed: Installed;
const callbacks = new Map<number, FrameRequestCallback>();
let restore: (() => void)[] = [];
let page: EventTarget & { hidden: boolean };
let time = 0;

function install(name: string, value: unknown) {
	const saved = Object.getOwnPropertyDescriptor(globalThis, name);
	Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
	restore.push(() => {
		if (saved) Object.defineProperty(globalThis, name, saved);
		else Reflect.deleteProperty(globalThis, name);
	});
}

beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
	callbacks.clear();
	time = 0;
	let id = 0;
	page = Object.assign(new EventTarget(), { hidden: false });
	install("document", page);
	install("requestAnimationFrame", (fn: FrameRequestCallback) => {
		callbacks.set(++id, fn);
		return id;
	});
	install("cancelAnimationFrame", (key: number) => void callbacks.delete(key));
});

afterEach(() => {
	for (const fn of restore.reverse()) fn();
	restore = [];
	installed.close();
});

// Run the display through `intervals`, in milliseconds between refreshes.
async function refresh(...intervals: number[]) {
	for (const interval of intervals) {
		time += interval;
		const pending = [...callbacks.values()];
		callbacks.clear();
		for (const fn of pending) fn(time);
		await yieldNow();
	}
}
const steady = (interval: number, count = 12) => refresh(...Array(count).fill(interval));

function setup() {
	const canvas = new Signal<HTMLCanvasElement | undefined>({ getContext: () => null } as never);
	const enabled = new Signal(true);
	const lead = new Signal(Duration.ZERO);
	const decoder = {
		in: { enabled },
		lead,
		out: { display: new Signal(undefined), frame: new Signal(undefined), interlaced: new Signal(false) },
		still: new Signal(false),
		source: { out: { catalog: new Signal(undefined) } },
	};
	const renderer = new Renderer({ decoder: decoder as never, canvas, visible: "always", backend: "2d" });
	return { renderer, canvas, enabled, lead: () => lead.peek().asMillis() };
}

const hide = async (hidden: boolean) => {
	page.hidden = hidden;
	page.dispatchEvent(new Event("visibilitychange"));
	await yieldNow();
};

describe("display lead", () => {
	it("measures one and a half refreshes", async () => {
		for (const hz of [60, 120, 144]) {
			const { renderer, lead } = setup();
			await yieldNow();
			await steady(1_000 / hz);
			expect(lead()).toBeCloseTo(1_500 / hz, 3);
			renderer.close();
			expect(lead()).toBe(0);
		}
	});

	it("ignores janky, repeated and throttled callbacks", async () => {
		const { renderer, lead } = setup();
		await yieldNow();
		await refresh(16, 16, 33, 0, 16, 16, 400, 16, 16, 16);
		expect(lead()).toBe(24);
		// Throttled callbacks alone measure nothing.
		await clock.advance(Duration.secs(5));
		await steady(1_000);
		expect(lead()).toBe(24);
		renderer.close();
	});

	it("measures in bursts, and follows a display that changes its rate", async () => {
		const { renderer, lead } = setup();
		await yieldNow();
		await steady(16);
		expect(lead()).toBe(24);
		expect(callbacks.size).toBe(0);
		// Rounding is no change of rate.
		await clock.advance(Duration.secs(5));
		await steady(16.1);
		expect(lead()).toBe(24);
		await clock.advance(Duration.secs(5));
		await steady(8);
		expect(lead()).toBe(12);
		renderer.close();
	});

	it("keeps its measurement while hidden, and measures again on return", async () => {
		const { renderer, lead } = setup();
		await yieldNow();
		await steady(16);
		await hide(true);
		await clock.advance(Duration.secs(60));
		expect(callbacks.size).toBe(0);
		expect(lead()).toBe(24);
		await hide(false);
		await steady(8);
		expect(lead()).toBe(12);
		renderer.close();
	});

	it("stops sampling while disabled, and leads nothing without a canvas", async () => {
		const { renderer, canvas, enabled, lead } = setup();
		await yieldNow();
		await steady(16);
		enabled.set(false);
		await yieldNow();
		await clock.advance(Duration.secs(60));
		expect(callbacks.size).toBe(0);
		canvas.set(undefined);
		await yieldNow();
		expect(lead()).toBe(0);
		renderer.close();
	});

	it("leads nothing without animation callbacks", async () => {
		Reflect.deleteProperty(globalThis, "requestAnimationFrame");
		const { renderer, lead } = setup();
		await yieldNow();
		await clock.advance(Duration.secs(60));
		expect(lead()).toBe(0);
		renderer.close();
	});
});
