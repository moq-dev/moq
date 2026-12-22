import { expect, onTestFinished, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Effect, Signal } from "@moq/signals";
import { Distributor, type Fanout, latestFrame } from "./index.ts";

function picture(timestamp: number, closed: number[]): VideoFrame {
	return {
		timestamp,
		close() {
			closed.push(timestamp);
		},
	} as VideoFrame;
}

test("latestFrame drops backlog, replaces the held picture and clears it on close", async () => {
	const closed: number[] = [];
	const frames = new Distributor<VideoFrame>(undefined, { release: (frame) => frame.close() });
	const effect = new Effect();
	const latest = latestFrame(effect, frames);
	try {
		expect(latest.peek()).toBeUndefined();
		const first = picture(1, closed);
		frames.publish(first);
		expect(await latest.changed()).toBe(first);
		frames.publish(picture(2, closed));
		frames.publish(picture(3, closed));
		expect(closed).toEqual([2]);
		expect((await latest.changed())?.timestamp).toBe(3);
		expect(closed).toEqual([2, 1]);
		frames.close();
		expect(await latest.changed()).toBeUndefined();
		expect(closed).toEqual([2, 1, 3]);
	} finally {
		effect.close();
		frames.close();
	}
});

test("latestFrame follows capture replacement and releases the last frame on teardown", async () => {
	onTestFinished(new Manual().install().close);
	const effect = new Effect();
	const closed: number[] = [];
	const a = new Distributor<VideoFrame>();
	const b = new Distributor<VideoFrame>();
	const source = new Signal<Fanout<VideoFrame> | undefined>(undefined);
	const latest = latestFrame(effect, source);
	try {
		source.set(a);
		await yieldNow();
		a.publish(picture(1, closed));
		expect((await latest.changed())?.timestamp).toBe(1);
		source.set(b);
		expect(await latest.changed()).toBeUndefined();
		expect(closed).toEqual([1]);
		await yieldNow();
		b.publish(picture(2, closed));
		expect((await latest.changed())?.timestamp).toBe(2);
		effect.close();
		expect(latest.peek()).toBeUndefined();
		expect(closed).toEqual([1, 2]);
	} finally {
		effect.close();
		a.close();
		b.close();
	}
});

test("teardown between a resolved read and its continuation releases the in-flight frame", async () => {
	const closed: number[] = [];
	const effect = new Effect();
	let controller!: ReadableStreamDefaultController<VideoFrame>;
	const stream = new ReadableStream<VideoFrame>({
		start: (c) => {
			controller = c;
		},
	});
	const latest = latestFrame(effect, { subscribe: () => stream });
	controller.enqueue(picture(1, closed));
	effect.close();
	await yieldNow();
	expect(latest.peek()).toBeUndefined();
	expect(closed).toEqual([1]);
});
