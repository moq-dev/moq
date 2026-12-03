import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import type MoqWatch from "@moq/watch/element";
import type { Locator } from "playwright";
import { createServer } from "vite";
import { launch, open, pause, waitFor } from "./harness";

test("pause activates its button when a canvas intercepts pointer input", async () => {
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.setContent(`
			<moq-watch-ui></moq-watch-ui>
			<script>
				const root = document.querySelector("moq-watch-ui").attachShadow({ mode: "open" });
				root.innerHTML = \`<button class="control" aria-label="Pause">Pause</button>
					<canvas style="position: fixed; inset: 0; width: 100%; height: 100%"></canvas>\`;
				root.querySelector("button").addEventListener("click", () => {
					document.body.dataset.paused = "true";
				});
			</script>
		`);
		await pause(page);
		expect(await page.locator("body").getAttribute("data-paused")).toBe("true");
	} finally {
		await browser.close();
	}
}, 30_000);

for (const stall of ["audio", "video"]) {
	test(`the paused play button stays clickable during ${stall} stalling`, async () => {
		const deadline = Date.now() + 30_000;
		const server = await createServer({
			configFile: false,
			root: `${import.meta.dir}/buffering`,
			server: { host: "127.0.0.1", port: 0 },
		});
		await server.listen();
		const browser = await launch();
		try {
			const [page, errors] = await open(
				browser,
				`${server.resolvedUrls?.local[0]}?${stall === "video" ? "video" : ""}`,
				"buffering",
			);
			const visibility = (locator: Locator, visible: boolean) =>
				waitFor(page, errors, () => locator.isVisible(), {
					deadline,
					description: `${locator} to be ${visible ? "visible" : "hidden"}`,
					predicate: (shown) => shown === visible,
				});
			const spinner = page.locator(".buffering");
			await visibility(spinner, true);
			await page.getByRole("button", { name: "Pause", exact: true }).click();
			await visibility(page.locator('body[data-paused="true"]'), true);
			await visibility(spinner, false);

			// Click normally: a forced click would miss the overlay intercepting pointer input.
			await page.locator(".center-play").click({ timeout: 5000 });
			await visibility(page.locator('body[data-paused="false"]'), true);
			await visibility(spinner, true);
		} finally {
			await browser.close();
			await server.close();
		}
	}, 30_000);
}

test("watch mute and volume are independent in either attribute or property order", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/watch-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.waitForFunction(() => !!customElements.get("moq-watch"));
		const results = await page.evaluate(async () => {
			const settle = async () => {
				for (let i = 0; i < 5; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
			};
			const results = [];
			for (const mode of ["attribute", "property", "live-property"] as const)
				for (const volumeFirst of [true, false]) {
					let watch: MoqWatch;
					if (mode === "attribute") {
						document.body.insertAdjacentHTML(
							"beforeend",
							`<moq-watch ${volumeFirst ? 'volume="0.8" muted' : 'muted volume="0.8"'}></moq-watch>`,
						);
						watch = document.body.lastElementChild as MoqWatch;
					} else {
						watch = document.createElement("moq-watch") as MoqWatch;
						if (mode === "live-property") {
							document.body.append(watch);
							await settle();
						}
						if (volumeFirst) {
							watch.volume = 0.8;
							watch.muted = true;
						} else {
							watch.muted = true;
							watch.volume = 0.8;
						}
						if (!watch.isConnected) document.body.append(watch);
					}
					await settle();
					const muted = {
						volume: watch.volume,
						muted: watch.muted,
						attribute: watch.getAttribute("volume"),
						emitterVolume: watch.emitter.in.volume.peek(),
						emitterMuted: watch.emitter.in.muted.peek(),
					};
					watch.muted = false;
					await settle();
					const unmuted = { volume: watch.volume, muted: watch.muted };
					watch.volume = 0;
					await settle();
					const zero = {
						volume: watch.volume,
						muted: watch.muted,
						enabled: watch.emitter.out.enabled.peek(),
					};
					watch.muted = true;
					await settle();
					watch.muted = false;
					await settle();
					results.push({
						mode,
						volumeFirst,
						muted,
						unmuted,
						zero,
						zeroAfterUnmute: watch.volume,
						zeroEnabledAfterUnmute: watch.emitter.out.enabled.peek(),
					});
					watch.remove();
					watch.signals.close();
				}
			return results;
		});
		for (const result of results) {
			expect(result.muted).toEqual({
				volume: 0.8,
				muted: true,
				attribute: "0.8",
				emitterVolume: 0.8,
				emitterMuted: true,
			});
			expect(result.unmuted).toEqual({ volume: 0.8, muted: false });
			expect(result.zero).toEqual({ volume: 0, muted: false, enabled: false });
			expect(result.zeroAfterUnmute).toBe(0);
			expect(result.zeroEnabledAfterUnmute).toBe(false);
		}
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("watch video and audio priority follow their attribute and property, and refuse a value off the wire range", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/watch-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.waitForFunction(() => !!customElements.get("moq-watch"));
		const results = await page.evaluate(async () => {
			const settle = async () => {
				for (let i = 0; i < 5; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
			};
			const results = [];
			for (const kind of ["video", "audio"] as const) {
				document.body.insertAdjacentHTML("beforeend", `<moq-watch ${kind}-priority="-128"></moq-watch>`);
				const watch = document.body.lastElementChild as MoqWatch;
				const read = () => ({
					property: watch[`${kind}Priority`],
					attribute: watch.getAttribute(`${kind}-priority`),
					decoder: watch[kind].in.priority.peek(),
				});
				await settle();
				const attribute = read();
				watch[`${kind}Priority`] = 127;
				await settle();
				const property = read();
				const refused = [128, -129, 1.5, Number.NaN].map((value) => {
					try {
						watch[`${kind}Priority`] = value;
						return false;
					} catch {
						return true;
					}
				});
				await settle();
				const kept = read();
				watch.removeAttribute(`${kind}-priority`);
				await settle();
				results.push({ kind, attribute, property, refused, kept, absent: read() });
				watch.remove();
				watch.signals.close();
			}
			return results;
		});
		expect(results.map((result) => result.kind)).toEqual(["video", "audio"]);
		for (const result of results) {
			expect(result.attribute).toEqual({ property: -128, attribute: "-128", decoder: -128 });
			expect(result.property).toEqual({ property: 127, attribute: "127", decoder: 127 });
			expect(result.refused).toEqual([true, true, true, true]);
			expect(result.kept).toEqual(result.property);
			// Without the attribute, the track takes hang's default for its kind and reflects it.
			const fallback = result.kind === "video" ? 60 : 80;
			expect(result.absent).toEqual({ property: fallback, attribute: `${fallback}`, decoder: fallback });
		}
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("the real gain node uses mute without changing the selected volume", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/watch-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.waitForFunction(() => !!customElements.get("moq-watch"));
		const results = await page.evaluate(async () => {
			// Vite serves the fixture as a browser module, including the shipped emitter.
			const { gain } = await import(`${location.origin}/main.ts`);
			const watch = document.createElement("moq-watch") as MoqWatch;
			document.body.append(watch);
			try {
				const results = [];
				for (const [volume, muted] of [
					[0.8, true],
					[0.8, false],
					[0, false],
				] as const) {
					watch.volume = volume;
					watch.muted = muted;
					for (let i = 0; i < 5; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
					results.push(await gain(watch));
				}
				return results;
			} finally {
				watch.remove();
				watch.signals.close();
			}
		});
		expect(results[0]).toEqual({ level: 0, sample: 0, enabled: false });
		expect(results[1].level).toBeCloseTo(0.8);
		expect(results[1].sample).toBeCloseTo(0.8);
		expect(results[1].enabled).toBe(true);
		expect(results[2]).toEqual({ level: 0, sample: 0, enabled: false });
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("watch volume controls retain the level through mute and keep zero independent", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/watch-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.waitForFunction(() => !!customElements.get("moq-watch-ui"));
		await page.evaluate(() =>
			document.body.insertAdjacentHTML(
				"beforeend",
				'<moq-watch-ui><moq-watch volume="0.8" muted><canvas width="640" height="360"></canvas></moq-watch></moq-watch-ui>',
			),
		);
		const state = () =>
			page.evaluate(() => {
				const watch = document.querySelector<MoqWatch>("moq-watch");
				if (!watch) throw new Error("missing watch element");
				return { volume: watch.volume, muted: watch.muted };
			});
		const slider = page.getByRole("slider", { name: "Volume", exact: true });
		await page.getByRole("button", { name: "Unmute", exact: true }).click();
		expect(await state()).toEqual({ volume: 0.8, muted: false });
		expect(await slider.inputValue()).toBe("80");
		await page.getByRole("button", { name: "Mute", exact: true }).click();
		expect(await state()).toEqual({ volume: 0.8, muted: true });
		await slider.evaluate((slider) => {
			(slider as HTMLInputElement).value = "30";
			slider.dispatchEvent(new Event("input", { bubbles: true }));
		});
		expect(await state()).toEqual({ volume: 0.3, muted: false });
		await slider.evaluate((slider) => {
			(slider as HTMLInputElement).value = "0";
			slider.dispatchEvent(new Event("input", { bubbles: true }));
		});
		expect(await state()).toEqual({ volume: 0, muted: false });
		await page.getByRole("button", { name: "Mute", exact: true }).click();
		await page.getByRole("button", { name: "Unmute", exact: true }).click();
		expect(await state()).toEqual({ volume: 0, muted: false });
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("a <moq-sync> links its <moq-watch> in a real DOM, through a component's shadow root and a late slot, and lets go", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/watch-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	// The `finally` below closes the server only once the browser launched.
	const browser = await launch().catch(async (error: unknown) => {
		await server.close();
		throw error;
	});
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.waitForFunction(() => !!customElements.get("moq-sync"));
		const result = await page.evaluate(async () => {
			const settle = async () => {
				for (let i = 0; i < 5; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
			};
			type Linked = HTMLElement & { sync: { in: { sync: { peek(): unknown } } } };
			type Group = HTMLElement & { sync: unknown };
			// Direct children.
			document.body.insertAdjacentHTML("beforeend", "<moq-sync id='direct'><moq-watch></moq-watch></moq-sync>");
			const direct = document.getElementById("direct") as Group;
			// A component rendering its <moq-watch> in its own shadow root, inside the group.
			customElements.define(
				"x-tile",
				class extends HTMLElement {
					connectedCallback() {
						this.attachShadow({ mode: "open" }).innerHTML = "<moq-watch></moq-watch>";
					}
				},
			);
			document.body.insertAdjacentHTML("beforeend", "<moq-sync id='shadowed'><x-tile></x-tile></moq-sync>");
			const shadowed = document.getElementById("shadowed") as Group;
			// A component rendering <moq-sync><slot> a microtask after its light-DOM children connected.
			customElements.define(
				"x-wall",
				class extends HTMLElement {
					connectedCallback() {
						queueMicrotask(() => {
							this.attachShadow({ mode: "open" }).innerHTML = "<moq-sync><slot></slot></moq-sync>";
						});
					}
				},
			);
			document.body.insertAdjacentHTML("beforeend", "<x-wall><moq-watch></moq-watch></x-wall>");
			const wall = document.body.lastElementChild as HTMLElement;
			// Both at once: the late slot holds a component whose <moq-watch> sits in its shadow root.
			document.body.insertAdjacentHTML("beforeend", "<x-wall><x-tile></x-tile></x-wall>");
			const tiled = document.body.lastElementChild as HTMLElement;
			// Named for a slot nothing renders, directly in a group or in a component inside one: not rendered,
			// so in no group.
			customElements.define(
				"x-panel",
				class extends HTMLElement {
					connectedCallback() {
						this.attachShadow({ mode: "open" }).innerHTML = "<slot></slot>";
					}
				},
			);
			document.body.insertAdjacentHTML(
				"beforeend",
				"<moq-sync><moq-watch slot='unused'></moq-watch><x-panel><moq-watch slot='unused'></moq-watch></x-panel></moq-sync>",
			);
			const unrendered = [...(document.body.lastElementChild as HTMLElement).querySelectorAll("moq-watch")];
			// A component inside a group whose shadow root renders a slot for its <moq-watch> only later.
			document.body.insertAdjacentHTML(
				"beforeend",
				"<moq-sync><x-panel><moq-watch slot='later'></moq-watch></x-panel></moq-sync>",
			);
			const laterGroup = document.body.lastElementChild as Group;
			const laterWatch = laterGroup.querySelector("moq-watch") as Linked;
			await settle();
			await new Promise((resolve) => setTimeout(resolve, 50));
			const late = wall.shadowRoot?.querySelector("moq-sync") as Group | null;
			const tile = (document.querySelector("x-tile") as HTMLElement).shadowRoot?.querySelector(
				"moq-watch",
			) as Linked;
			const lateGroup = tiled.shadowRoot?.querySelector("moq-sync") as Group | null;
			const lateTile = (tiled.firstElementChild as HTMLElement).shadowRoot?.querySelector("moq-watch") as Linked;
			const laterBefore = laterWatch.sync.in.sync.peek() === undefined;
			(laterGroup.querySelector("x-panel") as HTMLElement).shadowRoot?.append(
				Object.assign(document.createElement("slot"), { name: "later" }),
			);
			await settle();
			await new Promise((resolve) => setTimeout(resolve, 50));
			const laterSlot = laterBefore && laterWatch.sync.in.sync.peek() === laterGroup.sync;
			const lateShadowed = lateGroup !== null && lateTile.sync.in.sync.peek() === lateGroup.sync;
			const lateLinked = late !== null && (wall.firstElementChild as Linked).sync.in.sync.peek() === late.sync;
			// The wall swaps its template for a bare slot, its children staying connected: they play alone.
			for (const host of [wall, tiled]) if (host.shadowRoot) host.shadowRoot.innerHTML = "<slot></slot>";
			await settle();
			return {
				direct: (direct.firstElementChild as Linked).sync.in.sync.peek() === direct.sync,
				shadowed: tile.sync.in.sync.peek() === shadowed.sync,
				late: lateLinked,
				lateShadowed,
				left: [wall.firstElementChild as Linked, lateTile].every(
					(watch) => watch.sync.in.sync.peek() === undefined,
				),
				unrendered:
					unrendered.length === 2 &&
					unrendered.every((watch) => (watch as Linked).sync.in.sync.peek() === undefined),
				laterSlot,
				display: getComputedStyle(direct).display,
			};
		});
		expect(result).toEqual({
			direct: true,
			shadowed: true,
			late: true,
			lateShadowed: true,
			left: true,
			unrendered: true,
			laterSlot: true,
			display: "contents",
		});
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);
