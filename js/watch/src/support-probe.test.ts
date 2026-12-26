import { expect, onTestFinished, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Effect } from "@moq/signals";
import { SupportProbe } from "./support-probe.ts";
import { waitFor } from "./wait-for.test-util.ts";

function first(candidates: Record<string, unknown>): string | undefined {
	return Object.keys(candidates)[0];
}

test("a supported rendition named __proto__ is published as its own ID", async () => {
	onTestFinished(new Manual().install().close);
	const probe = new SupportProbe<{ codec: string }>("video", { accepted: async (c) => c.codec, key: (c) => c.codec });
	const effect = new Effect();
	// JSON.parse keeps `__proto__` as an own key, as the catalog parser does.
	const renditions = JSON.parse('{"__proto__":{"codec":"avc1"},"hd":{"codec":"avc1"}}') as Record<
		string,
		{ codec: string }
	>;
	probe.run(effect, renditions, first);
	const available = await waitFor(probe.available, (value) => Object.keys(value).length === 2);
	expect(Object.keys(available).sort()).toEqual(["__proto__", "hd"]);
	expect(Object.hasOwn(available, "__proto__")).toBe(true);
	effect.close();
});

test("bounds outstanding probes and reports unsupported only after the last verdict", async () => {
	const installed = new Manual().install();
	const last = Promise.withResolvers<string | undefined>();
	const others = Promise.withResolvers<string | undefined>();
	const calls: string[] = [];
	const probe = new SupportProbe<{ codec: string }>("video", {
		key: (c) => c.codec,
		accepted: ({ codec }) => {
			calls.push(codec);
			if (codec === "preferred") return Promise.resolve(undefined);
			return codec === "last" ? last.promise : others.promise;
		},
	});
	const effect = new Effect();
	try {
		const names = ["last", ...Array.from({ length: 12 }, (_, i) => String(i)), "preferred"];
		probe.run(effect, Object.fromEntries(names.map((codec) => [codec, { codec }])), (candidates) =>
			Object.hasOwn(candidates, "preferred") ? "preferred" : first(candidates),
		);
		await waitFor(
			() => calls.length,
			(count) => count > 2,
		);
		expect(calls[0]).toBe("preferred");
		expect(calls.length).toBeLessThan(names.length);
		others.resolve(undefined);
		await waitFor(
			() => calls.length,
			(count) => count === names.length,
		);
		expect(probe.error.peek()).toBeUndefined();
		expect(probe.pending.peek()).toBe(true);
		last.resolve(undefined);
		await waitFor(probe.error, Boolean);
		expect(probe.error.peek()?.name).toBe("NotSupportedError");
		expect(probe.pending.peek()).toBe(false);
	} finally {
		effect.close();
		installed.close();
	}
});

test("metadata updates reuse pending checks and publish the latest catalog", async () => {
	onTestFinished(new Manual().install().close);
	const verdict = Promise.withResolvers<string>();
	let calls = 0;
	const probe = new SupportProbe<{ codec: string; jitter: number }>("video", {
		key: (c) => c.codec,
		accepted: () => {
			calls++;
			return verdict.promise;
		},
	});
	const initial = new Effect();
	const next = new Effect();
	try {
		probe.run(initial, { hd: { codec: "vp8", jitter: 10 } }, first);
		await waitFor(
			() => calls,
			(count) => count === 1,
		);
		initial.close();
		await initial.closed;
		const updated = { hd: { codec: "vp8", jitter: 20 } };
		probe.run(next, updated, first);
		verdict.resolve("vp8");
		expect(await waitFor(probe.available, (value) => !!value.hd)).toEqual(updated);
		expect(calls).toBe(1);
	} finally {
		initial.close();
		next.close();
	}
});

test.each([1, 4])("four hanging renditions with %i decoder keys cannot starve a fallback", async (distinct) => {
	const clock = new Manual();
	const installed = clock.install();
	const effect = new Effect();
	const calls: string[] = [];
	const hung = Promise.withResolvers<string | undefined>();
	const probe = new SupportProbe<{ codec: string; key: string }>("video", {
		key: (c) => c.key,
		accepted: ({ codec, key }) => {
			calls.push(key);
			return codec === "vp8" ? Promise.resolve(codec) : hung.promise;
		},
	});
	try {
		const renditions = Object.fromEntries(
			Array.from({ length: 4 }, (_, i) => [`hd${i}`, { codec: "av1", key: String(i % distinct) }]),
		);
		probe.run(effect, { ...renditions, fallback: { codec: "vp8", key: "fallback" } }, first);
		await clock.advance(Duration.millis(199));
		expect(calls).toHaveLength(distinct === 1 ? 2 : 4);
		expect(probe.pending.peek()).toBe(true);
		if (distinct === 4) {
			await clock.advance(Duration.millis(200));
			expect(probe.pending.peek()).toBe(true);
		}
		await clock.advance(Duration.millis(2));
		expect(Object.keys(probe.available.peek())).toEqual(["fallback"]);
		expect(probe.pending.peek()).toBe(false);
		expect(probe.error.peek()).toBeUndefined();
		expect(calls).toHaveLength(distinct + 1);
		hung.resolve("av1");
		await clock.advance(Duration.ZERO);
		expect(Object.keys(probe.available.peek())).toEqual([...Object.keys(renditions), "fallback"]);
		expect(probe.codec("hd3")).toBe("av1");
	} finally {
		effect.close();
		installed.close();
	}
});

test("a worker timeout holds startup and only a final rejection reports unsupported and allows retry", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const effect = new Effect();
	const verdict = Promise.withResolvers<string | undefined>();
	let calls = 0;
	const probe = new SupportProbe<{ codec: string }>("video", {
		key: (c) => c.codec,
		accepted: () => (++calls === 1 ? verdict.promise : Promise.resolve("vp8")),
	});
	const renditions = { a: { codec: "vp8" }, b: { codec: "vp8" } };
	try {
		probe.run(effect, renditions, first);
		await clock.advance(Duration.millis(201));
		expect(probe.pending.peek()).toBe(true);
		expect(probe.error.peek()).toBeUndefined();
		verdict.reject(new Error("decoder unavailable"));
		await clock.advance(Duration.ZERO);
		expect(probe.error.peek()?.name).toBe("NotSupportedError");
		expect(calls).toBe(1);
		probe.run(effect, renditions, first);
		await clock.advance(Duration.ZERO);
		expect(probe.available.peek()).toEqual(renditions);
		expect(probe.error.peek()).toBeUndefined();
		expect(calls).toBe(2);
	} finally {
		effect.close();
		installed.close();
	}
});

test.each([true, false])(
	"dispatch and menu work scale linearly for immediate answers (supported: %s)",
	async (supported) => {
		onTestFinished(new Manual().install().close);
		const effect = new Effect();
		const size = 1000;
		const calls: string[] = [];
		const probe = new SupportProbe<{ codec: string }>("video", {
			key: (c) => c.codec,
			accepted: async ({ codec }) => {
				calls.push(codec);
				return supported ? codec : undefined;
			},
		});
		const names = Array.from({ length: size }, (_, i) => `track${i}`);
		const renditions = Object.fromEntries(names.map((codec) => [codec, { codec }]));
		let examined = 0;
		let published = 0;
		const dispose = probe.available.subscribe((menu) => {
			published += Object.keys(menu).length;
		});
		try {
			probe.run(effect, renditions, (candidates) => {
				const ids = Object.keys(candidates);
				examined += ids.length;
				return ids[0];
			});
			if (supported) await waitFor(probe.available, (menu) => Object.keys(menu).length === size);
			else await waitFor(probe.error, Boolean);
			expect(calls).toEqual(names);
			expect(examined).toBeLessThanOrEqual(3 * size);
			expect(published).toBeLessThanOrEqual(2 * size);
		} finally {
			dispose();
			effect.close();
		}
	},
);
