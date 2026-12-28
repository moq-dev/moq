import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import type MoqWatch from "@moq/watch/element";
import type { Locator } from "playwright";
import type { Report } from "./audio-blocked/main";
import { createServer } from "./fixture-server";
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

test("blocked autoplay plays video behind a sound prompt until a tap", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/audio-blocked`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		page.setDefaultTimeout(10_000);
		const errors: string[] = [];
		page.on("pageerror", (error) => errors.push(error.message));
		// The page logs its state, since reading it through Playwright grants the user activation withheld here.
		const until = async (predicate: (report: Report) => boolean): Promise<Report> => {
			let found: Report | undefined;
			await page.waitForEvent("console", (message) => {
				const text = message.text();
				if (!text.startsWith("report ")) return false;
				const report: Report = JSON.parse(text.slice("report ".length));
				if (!predicate(report)) return false;
				found = report;
				return true;
			});
			if (!found) throw new Error("no report");
			return found;
		};
		await page.goto(server.resolvedUrls?.local[0] ?? "", { waitUntil: "commit" });

		const first = await until((report) => report.video > 0 && !report.spinner && !!report.prompt);
		expect(first).toMatchObject({ context: "suspended", stalled: true });
		// Longer than a stall takes to raise the spinner.
		let spun = false;
		const later = await until((report) => {
			spun ||= report.spinner;
			return report.video > first.video + 1_000;
		});
		expect(spun).toBe(false);
		expect(later.context).toBe("suspended");
		if (!later.prompt) throw new Error("the sound prompt went away without a tap");

		await page.mouse.click(later.prompt.x, later.prompt.y);
		const unlocked = await until((report) => report.context === "running" && !report.stalled && !report.spinner);
		expect(unlocked.prompt).toBeUndefined();
		await until((report) => report.audio > unlocked.audio + 200);
		expect(errors).toEqual([]);
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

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
					watch.close();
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
				watch.close();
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
				watch.close();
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

test("page CSS and the hidden attribute win over the watch elements' own display", async () => {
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
		const styles = await page.evaluate(async () => {
			// Layered, as Tailwind's utilities are: the weakest author rule a page can write.
			const sheet = document.createElement("style");
			sheet.textContent = "@layer page { .page { display: flex; position: absolute; } }";
			document.head.append(sheet);
			const canvas = '<canvas width="64" height="36"></canvas>';
			const markup = {
				plain: `<moq-watch>${canvas}</moq-watch>`,
				hidden: `<moq-watch hidden>${canvas}</moq-watch>`,
				found: `<moq-watch hidden="until-found">${canvas}</moq-watch>`,
				page: `<moq-watch class="page">${canvas}</moq-watch>`,
				inline: `<moq-watch style="display: flex">${canvas}</moq-watch>`,
				slotted: `<moq-watch-ui><moq-watch>${canvas}</moq-watch></moq-watch-ui>`,
				slottedHidden: `<moq-watch-ui><moq-watch hidden>${canvas}</moq-watch></moq-watch-ui>`,
				ui: `<moq-watch-ui><moq-watch>${canvas}</moq-watch></moq-watch-ui>`,
				uiHidden: `<moq-watch-ui hidden><moq-watch>${canvas}</moq-watch></moq-watch-ui>`,
			};
			const entries = await Promise.all(
				Object.entries(markup).map(async ([name, html]) => {
					const holder = document.createElement("div");
					holder.innerHTML = html;
					document.body.append(holder);
					// The overlay renders its slot in an effect.
					await new Promise(requestAnimationFrame);
					const el = holder.querySelector(name.startsWith("ui") ? "moq-watch-ui" : "moq-watch");
					if (!el) throw new Error(`missing ${name}`);
					const { display, position } = getComputedStyle(el);
					const painted = !!holder.querySelector("canvas")?.checkVisibility();
					const watch = holder.querySelector<MoqWatch>("moq-watch");
					holder.remove();
					watch?.close();
					return [name, `${display} ${position} ${painted ? "shown" : "hidden"}`] as const;
				}),
			);
			return Object.fromEntries(entries);
		});
		expect(styles).toEqual({
			plain: "block relative shown",
			hidden: "none relative hidden",
			found: "block relative hidden",
			page: "flex absolute shown",
			inline: "flex relative shown",
			slotted: "block relative shown",
			slottedHidden: "none relative hidden",
			ui: "block relative shown",
			uiHidden: "none relative hidden",
		});
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("only the fullscreen player offers to exit fullscreen", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/watch-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const [page, errors] = await open(browser, server.resolvedUrls?.local[0] ?? "", "fullscreen");
		await page.waitForFunction(() => !!customElements.get("moq-watch-ui"));
		await page.evaluate(() => {
			const player =
				'<moq-watch-ui><moq-watch><canvas width="320" height="180"></canvas></moq-watch></moq-watch-ui>';
			document.body.insertAdjacentHTML("beforeend", `<main style="width: 640px">${player}${player}</main>`);
		});
		// Matches either label, so it keeps naming the same button as the label flips.
		const buttons = page.getByRole("button", { name: /^(Exit fullscreen|Fullscreen)$/ });
		const labels = () => buttons.evaluateAll((all) => all.map((button) => button.getAttribute("aria-label")));
		const settled = (first: string, second: string) =>
			waitFor(page, errors, async () => (await labels()).join(), {
				deadline: Date.now() + 10_000,
				description: `buttons to read ${first}, ${second}`,
				predicate: (read) => read === `${first},${second}`,
			});
		await settled("Fullscreen", "Fullscreen");
		await buttons.nth(1).click();
		await settled("Fullscreen", "Exit fullscreen");
		await buttons.nth(1).click();
		await settled("Fullscreen", "Fullscreen");

		// The page's own fullscreen belongs to neither player, and a player can still take over from it.
		await page.evaluate(() => document.querySelector("main")?.requestFullscreen());
		await page.waitForFunction(() => document.fullscreenElement?.localName === "main");
		await settled("Fullscreen", "Fullscreen");
		await buttons.nth(0).click();
		await settled("Exit fullscreen", "Fullscreen");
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
			// Slot assignment changes are delivered at the microtask checkpoint before paint.
			const settle = () => new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
			type Linked = HTMLElement & { sync: { in: { timeline: { peek(): unknown } } } };
			type Group = HTMLElement & { timeline: unknown };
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
			await settle();
			const late = wall.shadowRoot?.querySelector("moq-sync") as Group | null;
			const tile = (document.querySelector("x-tile") as HTMLElement).shadowRoot?.querySelector(
				"moq-watch",
			) as Linked;
			const lateGroup = tiled.shadowRoot?.querySelector("moq-sync") as Group | null;
			const lateTile = (tiled.firstElementChild as HTMLElement).shadowRoot?.querySelector("moq-watch") as Linked;
			const lateShadowed = lateGroup !== null && lateTile.sync.in.timeline.peek() === lateGroup.timeline;
			const lateLinked =
				late !== null && (wall.firstElementChild as Linked).sync.in.timeline.peek() === late.timeline;
			// The wall swaps its template for a bare slot, its children staying connected: they play alone.
			for (const host of [wall, tiled]) if (host.shadowRoot) host.shadowRoot.innerHTML = "<slot></slot>";
			await settle();
			return {
				direct: (direct.firstElementChild as Linked).sync.in.timeline.peek() === direct.timeline,
				shadowed: tile.sync.in.timeline.peek() === shadowed.timeline,
				late: lateLinked,
				lateShadowed,
				left: [wall.firstElementChild as Linked, lateTile].every(
					(watch) => watch.sync.in.timeline.peek() === undefined,
				),
				display: getComputedStyle(direct).display,
			};
		});
		expect(result).toEqual({
			direct: true,
			shadowed: true,
			late: true,
			lateShadowed: true,
			left: true,
			display: "contents",
		});
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);
