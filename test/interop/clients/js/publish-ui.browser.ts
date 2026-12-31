import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import type MoqPublish from "@moq/publish/element";
import type { JSHandle, Page } from "playwright";
import { createServer } from "./fixture-server";
import { launch } from "./harness";

/** The microphone and camera tracks a `<moq-publish>` holds open, in that order. */
function captured(handle: JSHandle<{ publish: MoqPublish }>) {
	return handle.evaluateHandle(({ publish }) => {
		const audio = publish.sources.audio.peek()?.out.source.peek()?.audio;
		const video = publish.sources.video.peek()?.out.source.peek()?.video;
		const track = (source: unknown) =>
			source instanceof MediaStreamTrack ? source : (source as { track?: MediaStreamTrack } | undefined)?.track;
		return [track(audio), track(video)];
	});
}

/** What `<moq-publish>` was told to capture. */
function state(page: Page) {
	return page.evaluate(() => {
		const publish = document.querySelector("moq-publish") as unknown as {
			source?: string;
			muted: boolean;
			visible: "always" | "never";
		};
		return { source: publish.source, muted: publish.muted, visible: publish.visible };
	});
}

test("the publish controls start idle and drive source, mute, and visibility", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"]);
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const mute = page.getByRole("button", { name: /mute audio/i });
		await mute.waitFor();

		// Nothing captures until something picks a source.
		expect(await state(page)).toEqual({ source: undefined, muted: false, visible: "always" });
		expect(await mute.isDisabled()).toBe(true);

		await page.getByRole("button", { name: "Settings", exact: true }).click();
		const source = (name: string) =>
			page.getByRole("tabpanel", { name: "Source" }).getByRole("button", { name, exact: true });
		await source("Camera").click();
		// Wait for real capture so the clicks below cannot race the live layout change.
		await page.waitForFunction(() => {
			const publish = document.querySelector<MoqPublish>("moq-publish");
			return !!publish?.sources.video.peek()?.out.source.peek();
		});
		expect(await page.locator("moq-publish video, moq-publish canvas").count()).toBe(0);
		const player = await page.locator("moq-publish-ui .player").boundingBox();
		expect(player?.height).toBeGreaterThan(0);
		expect(await state(page)).toEqual({ source: "camera", muted: false, visible: "always" });
		expect(await page.locator("moq-publish").getAttribute("source")).toBe("camera");

		await page.getByRole("button", { name: "Hide video", exact: true }).click();
		await page.getByRole("button", { name: "Mute audio", exact: true }).click();
		expect(await state(page)).toEqual({ source: "camera", muted: true, visible: "never" });
		expect(await page.locator("moq-publish").getAttribute("muted")).toBe("");
		await page.getByRole("button", { name: "Unmute audio", exact: true }).click();
		await page.waitForFunction(() => {
			const publish = document.querySelector("moq-publish");
			return publish !== null && !publish.hasAttribute("muted");
		});
		await page.evaluate(() => {
			const publish = document.querySelector("moq-publish");
			if (!publish) throw new Error("missing publish element");
			publish.setAttribute("muted", "");
		});
		expect((await state(page)).muted).toBe(true);

		await source("Off").click();
		expect(await state(page)).toEqual({ source: undefined, muted: true, visible: "never" });
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("a source the page picks publishes under the publish controls", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"]);
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const mute = page.getByRole("button", { name: /mute audio/i });
		await mute.waitFor();
		const start = () =>
			page.evaluate(() => {
				const publish = document.querySelector<MoqPublish>("moq-publish");
				if (!publish) throw new Error("missing publish element");
				publish.source = "camera";
			});

		await start();
		await page.getByRole("button", { name: "Mute audio", exact: true, disabled: false }).waitFor();
		expect(await state(page)).toEqual({ source: "camera", muted: false, visible: "always" });

		// Off only drops the source, so the page can start again.
		await page.getByRole("button", { name: "Settings", exact: true }).click();
		await page.getByRole("tabpanel", { name: "Source" }).getByRole("button", { name: "Off", exact: true }).click();
		expect(await state(page)).toEqual({ source: undefined, muted: false, visible: "always" });
		await start();
		expect(await state(page)).toEqual({ source: "camera", muted: false, visible: "always" });
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("the hidden attribute hides the publish controls", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.getByRole("button", { name: /mute audio/i }).waitFor();
		const styles = await page.evaluate(() => {
			const ui = document.querySelector("moq-publish-ui");
			const player = ui?.shadowRoot?.querySelector(".player");
			if (!ui || !player) throw new Error("missing publish controls");
			const read = (hidden: string | null) => {
				if (hidden === null) ui.removeAttribute("hidden");
				else ui.setAttribute("hidden", hidden);
				return `${getComputedStyle(ui).display} ${player.checkVisibility() ? "shown" : "hidden"}`;
			};
			return { hidden: read(""), found: read("until-found"), shown: read(null) };
		});
		expect(styles).toEqual({ hidden: "none hidden", found: "block hidden", shown: "block shown" });
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test.each(["video", "canvas"] as const)(
	"publish controls follow a %s preview's rendered size",
	async (tag) => {
		const server = await createServer({
			configFile: false,
			root: `${import.meta.dir}/publish-ui`,
			plugins: [worklet()],
			server: { host: "127.0.0.1", port: 0 },
		});
		await server.listen();
		const browser = await launch(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"]);
		try {
			const page = await browser.newPage({ viewport: { width: 960, height: 720 } });
			await page.goto(server.resolvedUrls?.local[0] ?? "");
			await page.getByRole("button", { name: "Settings", exact: true }).waitFor();
			await page.evaluate((tag) => {
				const publish = document.querySelector<MoqPublish>("moq-publish");
				if (!publish) throw new Error("missing publish element");
				publish.backend = "2d";
				publish.idle = "hold";
				const preview = document.createElement(tag);
				preview.style.width = "100%";
				preview.style.height = "auto";
				if (preview instanceof HTMLVideoElement) {
					preview.autoplay = true;
					preview.muted = true;
				}
				publish.append(preview);
			}, tag);
			const publication = await page.evaluateHandle(() => {
				const publish = document.querySelector<MoqPublish>("moq-publish");
				if (!publish) throw new Error("missing publish element");
				return { publish };
			});
			const player = page.locator("moq-publish-ui .player");
			const preview = page.locator(`moq-publish ${tag}`);
			const empty = (expected: boolean) =>
				page.waitForFunction((expected) => {
					const player = document.querySelector("moq-publish-ui")?.shadowRoot?.querySelector(".player");
					return !!player && player.classList.contains("player--empty") === expected;
				}, expected);
			const hidden = async () => {
				await page.waitForFunction((tag) => {
					const publish = document.querySelector("moq-publish");
					const preview = publish?.querySelector(tag);
					return preview && getComputedStyle(preview).display === "none";
				}, tag);
				await empty(true);
				expect(await preview.boundingBox()).toBeNull();
				expect((await page.locator("moq-publish").boundingBox())?.height).toBe(0);
				if (tag === "video")
					expect(await preview.evaluate((preview) => (preview as HTMLVideoElement).srcObject)).toBeNull();
			};
			// Idle preview elements must not contribute their default 300x150 size.
			await hidden();
			const idle = await player.boundingBox();
			expect(idle?.height).toBeCloseTo(((idle?.width ?? 0) * 9) / 16, 0);
			if (tag === "canvas")
				await preview.evaluate((preview) => {
					(preview as HTMLElement).style.display = "none";
				});
			await page.getByRole("button", { name: "Settings", exact: true }).click();
			await page
				.getByRole("tabpanel", { name: "Source" })
				.getByRole("button", { name: "Camera", exact: true })
				.click();
			// Both preview types must recover and size the box from real captured frames.
			const shown = async () => {
				await page.waitForFunction((tag) => {
					const publish = document.querySelector<MoqPublish>("moq-publish");
					const preview = publish?.querySelector(tag);
					const player = publish?.parentElement?.shadowRoot?.querySelector(".player");
					const display = publish?.video.in.capture.peek()?.out.display.peek();
					return (
						preview &&
						player &&
						preview.getBoundingClientRect().height > 0 &&
						!player.classList.contains("player--empty") &&
						(preview instanceof HTMLVideoElement
							? preview.videoWidth > 0
							: display && preview.width === display.width && preview.height === display.height) &&
						Math.abs(player.getBoundingClientRect().height - preview.getBoundingClientRect().height) < 0.5
					);
				}, tag);
				// These cases hide a settled preview. A layout read can precede ResizeObserver delivery,
				// so let the UI observe the displayed size before hiding it.
				await publication.evaluate(
					({ publish }) =>
						new Promise<void>((resolve) => {
							const resize = new ResizeObserver(() => {
								resize.disconnect();
								resolve();
							});
							resize.observe(publish);
						}),
				);
			};
			if (tag === "canvas") {
				await page.waitForFunction(
					({ publish }) => !!publish.video.in.capture.peek()?.out.display.peek(),
					publication,
				);
				await hidden();
				expect(await preview.evaluate((preview) => (preview as HTMLElement).style.display)).toBe("none");
				await preview.evaluate((preview) => {
					(preview as HTMLElement).style.display = "";
				});
			}
			await shown();
			await empty(false);
			const visible = await player.boundingBox();
			expect(visible?.height).toBeGreaterThan(0);
			await page.waitForFunction(
				({ publish }) => publish.video.settled.peek() && publish.audio.settled.peek(),
				publication,
			);
			const opened = await captured(publication);
			// Hiding a held camera or just its preview must not reopen either capture device.
			for (const control of ["visible", "preview"] as const) {
				await publication.evaluate(({ publish }, control) => {
					if (control === "visible") publish.visible = "never";
					else publish.preview = "none";
				}, control);
				await hidden();
				expect((await player.boundingBox())?.height).toBeCloseTo(visible?.height ?? 0, 0);
				expect(await opened.evaluate((tracks) => tracks.map((track) => track?.readyState))).toEqual([
					"live",
					"live",
				]);
				await publication.evaluate(({ publish }, control) => {
					if (control === "visible") publish.visible = "always";
					else publish.preview = "source";
				}, control);
				await shown();
				expect((await preview.boundingBox())?.height).toBeCloseTo(visible?.height ?? 0, 0);
				const resumed = await captured(publication);
				expect(
					await page.evaluate(
						([opened, resumed]) => opened.every((track, i) => track && track === resumed[i]),
						[opened, resumed] as const,
					),
				).toBe(true);
			}
			await publication.evaluate(({ publish }) => {
				publish.source = undefined;
			});
			await hidden();
			await page.waitForFunction((tracks) => tracks.every((track) => track?.readyState === "ended"), opened);
			await publication.evaluate(({ publish }) => {
				publish.source = "camera";
			});
			await empty(false);
			await page.waitForFunction(
				({ publish }) => publish.video.settled.peek() && publish.audio.settled.peek(),
				publication,
			);
			await shown();
			const reopened = await captured(publication);
			expect(await reopened.evaluate((tracks) => tracks.map((track) => track?.readyState))).toEqual([
				"live",
				"live",
			]);
			await publication.evaluate(({ publish }) => publish.remove());
			await page.waitForFunction((tracks) => tracks.every((track) => track?.readyState === "ended"), reopened);
			expect(
				await publication.evaluate(
					({ publish }, tag) => publish.querySelector<HTMLElement>(tag)?.style.display,
					tag,
				),
			).toBe(tag === "canvas" ? "" : "none");
			if (tag === "video")
				expect(
					await publication.evaluate(({ publish }) => publish.querySelector("video")?.srcObject),
				).toBeNull();
			await publication.evaluate(({ publish }) => {
				const ui = document.querySelector("moq-publish-ui");
				if (!ui) throw new Error("missing publish controls");
				ui.append(publish);
			});
			await shown();
			await preview.evaluate((preview) => {
				(preview as HTMLElement).style.display = "none";
			});
			await empty(true);
			expect((await player.boundingBox())?.height).toBeCloseTo(visible?.height ?? 0, 0);
			if (tag === "canvas") {
				// The page owns display even across control changes and while the component hides it.
				for (const control of ["visible", "preview", "source"] as const) {
					await publication.evaluate(({ publish }, control) => {
						if (control === "visible") publish.visible = "never";
						else if (control === "preview") publish.preview = "none";
						else publish.source = undefined;
					}, control);
					await hidden();
					await publication.evaluate(({ publish }, control) => {
						if (control === "visible") publish.visible = "always";
						else if (control === "preview") publish.preview = "source";
						else publish.source = "camera";
					}, control);
					await page.waitForFunction(
						({ publish }) =>
							publish.video.settled.peek() && !!publish.video.in.capture.peek()?.out.display.peek(),
						publication,
					);
					await hidden();
					expect(await preview.evaluate((preview) => (preview as HTMLElement).style.display)).toBe("none");
				}
				await publication.evaluate(({ publish }) => {
					publish.preview = "none";
				});
				await hidden();
				await preview.evaluate((preview) => {
					(preview as HTMLElement).style.display = "inline-block";
				});
				await hidden();
				await publication.evaluate(({ publish }) => {
					publish.preview = "source";
				});
				await shown();
				expect(await preview.evaluate((preview) => getComputedStyle(preview).display)).toBe("inline-block");
			}
			// Removing a visible preview must also fall back to the reserved size.
			await preview.evaluate((preview) => {
				(preview as HTMLElement).style.display = "";
			});
			await shown();
			await preview.evaluate((preview) => preview.remove());
			await empty(true);
			expect(await page.locator("moq-publish video, moq-publish canvas").count()).toBe(0);
			expect((await player.boundingBox())?.height).toBeCloseTo(visible?.height ?? 0, 0);
			await player.hover();
			await page.getByRole("button", { name: "Hide video", exact: true }).click();
			await page.getByRole("button", { name: "Mute audio", exact: true }).click();
			expect(await state(page)).toEqual({ source: "camera", muted: true, visible: "never" });
		} finally {
			await browser.close();
			await server.close();
		}
	},
	30_000,
);

// A page may stretch the slotted <moq-publish>, its preview, or both to the player, or take the preview
// out of flow. None of them may feed the reserved box back into the decision to reserve it.
test.each([
	["a natural host", ""],
	["a stretched host", "moq-publish { height: 100%; }"],
	["a stretched host and preview", "moq-publish, moq-publish canvas { height: 100%; }"],
	["an out-of-flow preview", "moq-publish canvas { position: absolute; inset: 0; height: 100%; }"],
] as const)(
	"the reserved player box settles under %s",
	async (_, css) => {
		const server = await createServer({
			configFile: false,
			root: `${import.meta.dir}/publish-ui`,
			plugins: [worklet()],
			server: { host: "127.0.0.1", port: 0 },
		});
		await server.listen();
		const browser = await launch();
		try {
			const page = await browser.newPage({ viewport: { width: 960, height: 1200 } });
			await page.goto(server.resolvedUrls?.local[0] ?? "");
			await page.getByRole("button", { name: "Settings", exact: true }).waitFor();
			await page.evaluate((css) => {
				const style = document.createElement("style");
				style.textContent = `moq-publish canvas { width: 100%; } canvas.off { display: none; } ${css}`;
				document.head.append(style);
				// A closed publisher leaves its preview alone, so only this test decides when it is shown.
				document.querySelector<MoqPublish>("moq-publish")?.close();
			}, css);

			// Sample the box over consecutive frames, once the first few let a change settle. A preview stretched
			// to the reservation resizes once more as it is shown, which Chromium may report a single time.
			const sample = () =>
				page.evaluate(async () => {
					const player = document.querySelector("moq-publish-ui")?.shadowRoot?.querySelector(".player");
					if (!player) throw new Error("missing player");
					const loops: string[] = [];
					const onError = (event: ErrorEvent) => loops.push(event.message);
					const frame = () => new Promise((resolve) => requestAnimationFrame(resolve));
					for (let i = 0; i < 5; i++) await frame();
					window.addEventListener("error", onError);
					const seen = new Set<string>();
					for (let i = 0; i < 20; i++) {
						await frame();
						const { width, height } = player.getBoundingClientRect();
						seen.add(`${player.classList.contains("player--empty")} ${(width / height).toFixed(2)}`);
					}
					window.removeEventListener("error", onError);
					return { seen: [...seen], loops };
				});
			const settled = (empty: boolean, aspect: number) => ({
				seen: [`${empty} ${aspect.toFixed(2)}`],
				loops: [],
			});
			// Out of flow, the preview gives the box no height of its own, so the reservation stays.
			const flows = !css.includes("absolute");
			const shown = (aspect: number) => (flows ? settled(false, aspect) : settled(true, 16 / 9));
			const hidden = (aspect: number) => settled(true, flows ? aspect : 16 / 9);

			// No preview at all.
			expect(await sample()).toEqual(settled(true, 16 / 9));
			// A hidden preview, then visible, then hidden again at the aspect it had.
			await page.evaluate(() => {
				const canvas = document.createElement("canvas");
				canvas.width = 400;
				canvas.height = 300;
				canvas.className = "off";
				document.querySelector("moq-publish")?.append(canvas);
			});
			expect(await sample()).toEqual(settled(true, 16 / 9));
			const show = (visible: boolean) =>
				page.evaluate((visible) => {
					document.querySelector("moq-publish canvas")?.classList.toggle("off", !visible);
				}, visible);
			await show(true);
			expect(await sample()).toEqual(shown(4 / 3));
			await show(false);
			expect(await sample()).toEqual(hidden(4 / 3));
			await show(true);
			expect(await sample()).toEqual(shown(4 / 3));

			// Losing the GPU swaps in a copy, which must be followed from then on.
			await page.evaluate(() => {
				const canvas = document.querySelector("moq-publish canvas");
				canvas?.replaceWith(canvas.cloneNode());
			});
			expect(await sample()).toEqual(shown(4 / 3));
			await page.evaluate(() => {
				const canvas = document.querySelector<HTMLCanvasElement>("moq-publish canvas");
				if (canvas) canvas.height = 200;
			});
			expect(await sample()).toEqual(shown(2));
			// A copy that arrives hidden reports no size, and must not inherit the old one's.
			await page.evaluate(() => {
				const canvas = document.querySelector("moq-publish canvas");
				const copy = canvas?.cloneNode() as HTMLElement;
				copy.classList.add("off");
				canvas?.replaceWith(copy);
			});
			expect(await sample()).toEqual(hidden(2));
			await show(true);
			expect(await sample()).toEqual(shown(2));
			await page.evaluate(() => document.querySelector("moq-publish canvas")?.remove());
			expect(await sample()).toEqual(hidden(2));
		} finally {
			await browser.close();
			await server.close();
		}
	},
	30_000,
);

test("the reserved player box follows the player's width and ignores transforms", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage({ viewport: { width: 960, height: 1200 } });
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.getByRole("button", { name: "Settings", exact: true }).waitFor();
		const player = () =>
			page.evaluate(async () => {
				for (let i = 0; i < 5; i++) await new Promise((resolve) => requestAnimationFrame(resolve));
				const player = document
					.querySelector("moq-publish-ui")
					?.shadowRoot?.querySelector<HTMLElement>(".player");
				return { empty: player?.classList.contains("player--empty"), height: player?.offsetHeight };
			});
		// The preview keeps its own size, and first appears while an animation has the controls scaled away.
		await page.evaluate(() => {
			const publish = document.querySelector<MoqPublish>("moq-publish");
			const ui = document.querySelector<HTMLElement>("moq-publish-ui");
			if (!publish || !ui) throw new Error("missing publish controls");
			publish.close();
			ui.style.transform = "scale(0)";
			const canvas = document.createElement("canvas");
			canvas.width = 400;
			canvas.height = 300;
			publish.append(canvas);
		});
		expect(await player()).toEqual({ empty: false, height: 300 });
		await page.evaluate(() => {
			const ui = document.querySelector<HTMLElement>("moq-publish-ui");
			if (ui) ui.style.transform = "";
		});
		expect(await player()).toEqual({ empty: false, height: 300 });

		await page.setViewportSize({ width: 700, height: 1200 });
		expect(await player()).toEqual({ empty: false, height: 300 });
		await page.evaluate(() => {
			const canvas = document.querySelector<HTMLElement>("moq-publish canvas");
			if (canvas) canvas.style.display = "none";
		});
		expect(await player()).toEqual({ empty: true, height: 300 });
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test.each(["hold", "release"] as const)(
	"a loading video preserves the last media aspect with idle=%s",
	async (idle) => {
		const server = await createServer({
			configFile: false,
			root: `${import.meta.dir}/publish-ui`,
			plugins: [worklet()],
			server: { host: "127.0.0.1", port: 0 },
		});
		await server.listen();
		const browser = await launch(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"]);
		try {
			const page = await browser.newPage({ viewport: { width: 960, height: 720 } });
			await page.goto(server.resolvedUrls?.local[0] ?? "");
			await page.getByRole("button", { name: "Settings", exact: true }).waitFor();
			const fixture = await page.evaluateHandle((idle) => {
				const publish = document.querySelector<MoqPublish>("moq-publish");
				const player = publish?.parentElement?.shadowRoot?.querySelector<HTMLElement>(".player");
				if (!publish || !player) throw new Error("missing publish controls");
				const preview = document.createElement("video");
				preview.autoplay = true;
				preview.muted = true;
				preview.style.width = "100%";
				preview.style.height = "auto";
				publish.append(preview);
				publish.idle = idle;
				publish.muted = true;
				publish.visible = "always";
				const fixture = { publish, preview, player, observed: -1, metadata: 0, unsized: false };
				new ResizeObserver(([entry]) => {
					fixture.observed = entry.contentRect.height;
					if (fixture.observed > 0 && preview.videoWidth === 0) fixture.unsized = true;
				}).observe(publish);
				publish.source = "camera";
				return fixture;
			}, idle);
			const shown = () =>
				page.waitForFunction(({ publish, preview, player, observed }) => {
					const height = publish.getBoundingClientRect().height;
					const mediaHeight =
						(preview.getBoundingClientRect().width * preview.videoHeight) / preview.videoWidth;
					return (
						preview.videoWidth > 0 &&
						getComputedStyle(preview).display !== "none" &&
						height > 0 &&
						observed === height &&
						Math.abs(height - mediaHeight) < 0.5 &&
						Math.abs(player.getBoundingClientRect().height - height) < 0.5
					);
				}, fixture);
			const hidden = () =>
				page.waitForFunction(
					({ preview, player, observed }) =>
						observed === 0 &&
						getComputedStyle(preview).display === "none" &&
						player.classList.contains("player--empty"),
					fixture,
				);
			await shown();
			const height = await fixture.evaluate(({ player }) => player.getBoundingClientRect().height);
			for (const control of ["visible", "preview"] as const) {
				await fixture.evaluate(({ publish }, control) => {
					if (control === "visible") publish.visible = "never";
					else publish.preview = "none";
				}, control);
				await hidden();
				await fixture.evaluate((fixture, control) => {
					const { publish, preview } = fixture;
					fixture.metadata = 0;
					// Target the transition where ResizeObserver may still hold the loading size.
					preview.addEventListener(
						"loadedmetadata",
						() => {
							fixture.metadata++;
							if (control === "visible") publish.visible = "never";
							else publish.preview = "none";
						},
						{ once: true },
					);
					if (control === "visible") publish.visible = "always";
					else publish.preview = "source";
				}, control);
				await page.waitForFunction(({ metadata }) => metadata === 1, fixture);
				await hidden();
				expect(await fixture.evaluate(({ player }) => player.getBoundingClientRect().height)).toBeCloseTo(
					height,
					0,
				);
				// A later normal restore must still display the stream after the interrupted binding.
				await fixture.evaluate(({ publish }, control) => {
					if (control === "visible") publish.visible = "always";
					else publish.preview = "source";
				}, control);
				await shown();
			}
			expect(await fixture.evaluate(({ unsized }) => unsized)).toBe(false);
		} finally {
			await browser.close();
			await server.close();
		}
	},
	30_000,
);

test.each(["hold", "release"] as const)(
	"a ready video preserves page display choices across media resizes with idle=%s",
	async (idle) => {
		const server = await createServer({
			configFile: false,
			root: `${import.meta.dir}/publish-ui`,
			plugins: [worklet()],
			server: { host: "127.0.0.1", port: 0 },
		});
		await server.listen();
		const browser = await launch(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"]);
		try {
			const page = await browser.newPage();
			await page.goto(server.resolvedUrls?.local[0] ?? "");
			await page.getByRole("button", { name: "Settings", exact: true }).waitFor();
			const fixture = await page.evaluateHandle((idle) => {
				const publish = document.querySelector<MoqPublish>("moq-publish");
				if (!publish) throw new Error("missing publisher");
				const canvas = document.createElement("canvas");
				canvas.width = 1280;
				canvas.height = 720;
				const context = canvas.getContext("2d");
				if (!context) throw new Error("missing canvas context");
				const draw = () => context.fillRect(0, 0, canvas.width, canvas.height);
				draw();
				const timer = setInterval(draw, 33);
				const original = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
				navigator.mediaDevices.getUserMedia = async (constraints) =>
					constraints?.video ? canvas.captureStream(30) : original(constraints);
				const preview = document.createElement("video");
				preview.autoplay = true;
				preview.muted = true;
				publish.append(preview);
				publish.idle = idle;
				publish.muted = true;
				publish.backend = "2d";
				publish.visible = "always";
				publish.source = "camera";
				return { publish, preview, canvas, draw, timer };
			}, idle);
			const shown = () =>
				page.waitForFunction(
					({ preview, canvas }) =>
						preview.videoWidth === canvas.width && getComputedStyle(preview).display === "block",
					fixture,
				);
			await shown();
			// Check a second binding too: readiness belongs to each binding, not the element.
			for (const display of ["none", "inline-block"]) {
				await fixture.evaluate(async ({ preview }) => preview.play());
				const result = await fixture.evaluate(async ({ preview, canvas, draw }, display) => {
					const stream = preview.srcObject as MediaStream;
					const track = stream.getVideoTracks()[0];
					preview.style.display = display;
					const width = canvas.width === 1280 ? 640 : 1280;
					const resized = new Promise<boolean>((resolve) => {
						const listener = (event: Event) => {
							if (preview.videoWidth !== width) return;
							preview.removeEventListener("resize", listener);
							resolve(event.isTrusted);
						};
						preview.addEventListener("resize", listener);
					});
					canvas.width = width;
					canvas.height = width === 640 ? 480 : 720;
					draw();
					const trusted = await resized;
					return {
						display: getComputedStyle(preview).display,
						sameStream: preview.srcObject === stream,
						sameTrack: (preview.srcObject as MediaStream).getVideoTracks()[0] === track,
						trusted,
					};
				}, display);
				expect(result).toEqual({ display, sameStream: true, sameTrack: true, trusted: true });
				await fixture.evaluate(({ publish }) => {
					publish.preview = "none";
				});
				await page.waitForFunction(({ preview }) => preview.srcObject === null, fixture);
				await fixture.evaluate(({ publish }) => {
					publish.preview = "source";
				});
				await shown();
			}
			await fixture.evaluate(({ publish, timer }) => {
				publish.remove();
				clearInterval(timer);
			});
		} finally {
			await browser.close();
			await server.close();
		}
	},
	30_000,
);

test("canvas previews wait for dimensions and paint fresh frames under a strict style policy", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [
			worklet(),
			{
				name: "standalone-publish",
				transformIndexHtml: () =>
					'<!doctype html><html><body><moq-publish><canvas></canvas></moq-publish><script type="module" src="/main.ts"></script></body></html>',
			},
		],
		server: { host: "127.0.0.1", port: 0, headers: { "Content-Security-Policy": "style-src 'self'" } },
	});
	await server.listen();
	const browser = await launch(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"]);
	try {
		const page = await browser.newPage();
		const errors: string[] = [];
		page.on("pageerror", (error) => errors.push(error.message));
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const fixture = await page.evaluateHandle(async () => {
			await customElements.whenDefined("moq-publish");
			const publish = document.querySelector<MoqPublish>("moq-publish");
			const preview = publish?.querySelector("canvas");
			if (!publish || !preview) throw new Error("missing preview");
			publish.backend = "2d";
			publish.idle = "hold";
			publish.muted = true;
			publish.style.display = "block";
			preview.style.width = "320px";
			preview.style.height = "auto";
			const fixture = {
				publish,
				preview,
				readerOpened: Promise.withResolvers<void>(),
				writer: undefined as WritableStreamDefaultWriter<VideoFrame> | undefined,
				violations: [] as string[],
			};
			document.addEventListener("securitypolicyviolation", (event) => {
				fixture.violations.push(event.effectiveDirective);
			});
			const original = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
			const { MediaStreamTrackGenerator } = globalThis as unknown as {
				MediaStreamTrackGenerator: new (init: {
					kind: "video";
				}) => MediaStreamTrack & {
					writable: WritableStream<VideoFrame>;
				};
			};
			navigator.mediaDevices.getUserMedia = async (constraints) => {
				if (!constraints?.video) return original(constraints);
				const track = new MediaStreamTrackGenerator({ kind: "video" });
				const clone = track.clone.bind(track);
				track.clone = () => {
					const input = clone();
					fixture.readerOpened.resolve();
					return input;
				};
				fixture.writer = track.writable.getWriter();
				return new MediaStream([track]);
			};
			return fixture;
		});
		const hidden = async () => {
			await page.waitForFunction(({ preview }) => getComputedStyle(preview).display === "none", fixture);
			expect(await fixture.evaluate(({ preview }) => preview.getBoundingClientRect().height)).toBe(0);
		};
		const frame = async (color: "red" | "blue", width = 64, height = 36) => {
			await fixture.evaluate(
				async (fixture, { color, width, height }) => {
					if (!fixture.writer) throw new Error("missing video writer");
					const canvas = new OffscreenCanvas(width, height);
					const context = canvas.getContext("2d");
					if (!context) throw new Error("missing frame context");
					context.fillStyle = color;
					context.fillRect(0, 0, width, height);
					// Live capture timestamps advance with real time, including time spent hidden.
					const frame = new VideoFrame(canvas, { timestamp: Math.round(performance.now() * 1000) });
					try {
						await fixture.writer.write(frame);
					} finally {
						frame.close();
					}
				},
				{ color, width, height },
			);
			await page.waitForFunction(
				({ preview, color, width, height }) => {
					const pixel = preview.getContext("2d")?.getImageData(0, 0, 1, 1).data;
					return (
						getComputedStyle(preview).display !== "none" &&
						preview.width === width &&
						preview.height === height &&
						pixel &&
						pixel[color === "red" ? 0 : 2] > 200 &&
						pixel[color === "red" ? 2 : 0] < 30
					);
				},
				{ preview: await fixture.getProperty("preview"), color, width, height },
			);
		};
		await hidden();
		await fixture.evaluate(({ publish }) => {
			publish.source = "camera";
		});
		await page.waitForFunction(({ publish }) => !!publish.video.in.capture.peek()?.in.source.peek(), fixture);
		// Acquisition alone must not expose the default 300x150 canvas before any frame arrives.
		await hidden();
		await frame("red");
		for (const control of ["visible", "preview"] as const) {
			await fixture.evaluate(({ publish }, control) => {
				if (control === "visible") publish.visible = "never";
				else publish.preview = "none";
			}, control);
			await hidden();
			// The old reader drains a pending read before capture opens its next clone.
			// Wait for that clone so the old reader cannot consume our only blue frame.
			await fixture.evaluate((fixture, control) => {
				fixture.readerOpened = Promise.withResolvers<void>();
				if (control === "visible") fixture.publish.visible = "always";
				else fixture.publish.preview = "source";
				return fixture.readerOpened.promise;
			}, control);
			// A different picture proves recovery draws new content, not merely a retained bitmap.
			await frame("blue");
			await frame("red");
		}
		await fixture.evaluate(({ publish }) => {
			publish.source = undefined;
		});
		await hidden();
		await fixture.evaluate(({ publish }) => {
			publish.source = "camera";
		});
		await page.waitForFunction(({ publish }) => !!publish.video.in.capture.peek()?.in.source.peek(), fixture);
		await hidden();
		await frame("blue", 128, 96);
		// A move to a shadow tree must attach the hiding rule to the new styling root.
		await fixture.evaluate(({ publish }) => {
			const host = document.createElement("div");
			document.body.append(host);
			host.attachShadow({ mode: "open" }).append(publish);
			publish.preview = "none";
		});
		await hidden();
		// Constructed stylesheets belong to their document, including after adoption into an iframe.
		await fixture.evaluate(({ publish }) => {
			const frame = document.createElement("iframe");
			document.body.append(frame);
			if (!frame.contentDocument) throw new Error("missing frame document");
			frame.contentDocument.body.append(publish);
		});
		await hidden();
		expect(await fixture.evaluate(({ violations }) => violations)).toEqual([]);
		expect(errors).toEqual([]);
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("a selected camera stays announced while real capture is reopening", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"]);
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.getByRole("button", { name: /mute audio/i }).waitFor();
		// Hold the browser capture promise after the element has stopped the previous track.
		const gate = await page.evaluateHandle(() => {
			const original = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
			const gate = {
				hold: false,
				calls: 0,
				pending: [] as (() => void)[],
				release() {
					this.hold = false;
					for (const resume of this.pending.splice(0)) resume();
				},
			};
			navigator.mediaDevices.getUserMedia = async (constraints) => {
				gate.calls++;
				if (gate.hold) await new Promise<void>((resolve) => gate.pending.push(resolve));
				return original(constraints);
			};
			return gate;
		});
		await page.getByRole("button", { name: "Settings", exact: true }).click();
		await page
			.getByRole("tabpanel", { name: "Source" })
			.getByRole("button", { name: "Camera", exact: true })
			.click();
		await page.waitForFunction(() => {
			const publish = document.querySelector<MoqPublish>("moq-publish");
			return publish?.broadcast.announce.peek() && publish.video.settled.peek() && publish.audio.settled.peek();
		});
		const publication = await page.evaluateHandle(() => {
			const publish = document.querySelector<MoqPublish>("moq-publish");
			if (!publish) throw new Error("missing publish element");
			return { publish };
		});

		// Hiding only flips video to `enabled: false` and muting keeps audio enabled while it sends
		// nothing: the same tracks stay live and unmuting reopens nothing.
		const opened = await captured(publication);
		await gate.evaluate((gate) => {
			gate.hold = true;
		});
		const calls = await gate.evaluate((gate) => gate.calls);
		await publication.evaluate(({ publish }) => {
			publish.muted = true;
			publish.visible = "never";
		});
		await page.waitForFunction(
			({ publish }) =>
				!!publish.audio.out.catalog.peek() &&
				publish.audio.out.catalog.peek()?.enabled === undefined &&
				publish.video.out.catalog.peek()?.enabled === false,
			publication,
		);
		expect(await opened.evaluate((tracks) => tracks.map((track) => track?.readyState))).toEqual(["live", "live"]);
		await publication.evaluate(({ publish }) => {
			publish.muted = false;
			publish.visible = "always";
		});
		await page.waitForFunction(
			({ publish }) =>
				publish.audio.out.catalog.peek()?.enabled === undefined &&
				publish.video.out.catalog.peek()?.enabled === undefined &&
				!!publish.audio.out.catalog.peek() &&
				!!publish.video.out.catalog.peek(),
			publication,
		);
		const resumed = await captured(publication);
		expect(
			await page.evaluate(([opened, resumed]) => opened.every((track, i) => track && track === resumed[i]), [
				opened,
				resumed,
			] as const),
		).toBe(true);
		expect(await publication.evaluate(({ publish }) => publish.broadcast.announce.peek())).toBe(true);
		expect(await gate.evaluate((gate) => gate.calls)).toBe(calls);
		await gate.evaluate((gate) => gate.release());

		// A camera settings/device change also tears down capture before opening its replacement.
		await gate.evaluate((gate) => {
			gate.hold = true;
		});
		await publication.evaluate(({ publish }) => {
			const camera = publish.sources.video.peek();
			if (!camera || !("constraints" in camera)) throw new Error("missing camera");
			camera.constraints.set({ width: { ideal: 640 } });
		});
		await page.waitForFunction((gate) => gate.pending.length > 0, gate);
		expect(
			await publication.evaluate(({ publish }) => ({
				sourceMissing: publish.sources.video.peek()?.out.source.peek() === undefined,
				announcing: publish.broadcast.announce.peek(),
			})),
		).toEqual({ sourceMissing: true, announcing: true });
		await gate.evaluate((gate) => gate.release());
		await page.waitForFunction(({ publish }) => !!publish.sources.video.peek()?.out.source.peek(), publication);

		await publication.evaluate(({ publish }) => {
			publish.source = undefined;
		});
		await page.waitForFunction(({ publish }) => !publish.broadcast.announce.peek(), publication);
		await publication.evaluate(({ publish }) => {
			publish.remove();
		});
		await page.waitForFunction(({ publish }) => publish.broadcast.out.active.peek() === undefined, publication);
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("a camera holds both devices until its source clears or the element detaches", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"]);
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.getByRole("button", { name: /mute audio/i }).waitFor();
		const publication = await page.evaluateHandle(() => {
			const publish = document.querySelector<MoqPublish>("moq-publish");
			if (!publish) throw new Error("missing publish element");
			return { publish };
		});
		const open = () =>
			page.waitForFunction(
				({ publish }) =>
					!!publish.sources.audio.peek()?.out.source.peek() &&
					!!publish.sources.video.peek()?.out.source.peek(),
				publication,
			);
		const states = (tracks: JSHandle<(MediaStreamTrack | undefined)[]>) =>
			tracks.evaluate((tracks) => tracks.map((track) => track?.readyState));

		// Muted and hidden from the start still opens both, since only `source` gates the devices.
		await publication.evaluate(({ publish }) => {
			publish.muted = true;
			publish.visible = "never";
			publish.source = "camera";
		});
		await open();
		const first = await captured(publication);
		expect(await states(first)).toEqual(["live", "live"]);

		await publication.evaluate(({ publish }) => {
			publish.source = undefined;
		});
		await page.waitForFunction((tracks) => tracks.every((track) => track?.readyState === "ended"), first);

		await publication.evaluate(({ publish }) => {
			publish.source = "camera";
		});
		await open();
		const second = await captured(publication);
		expect(await states(second)).toEqual(["live", "live"]);

		await publication.evaluate(({ publish }) => publish.remove());
		await page.waitForFunction((tracks) => tracks.every((track) => track?.readyState === "ended"), second);

		await publication.evaluate(({ publish }) => document.body.append(publish));
		await open();
		expect(await states(await captured(publication))).toEqual(["live", "live"]);
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test('idle="release" closes each device while it is muted or hidden', async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"]);
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.getByRole("button", { name: /mute audio/i }).waitFor();
		const publication = await page.evaluateHandle(() => {
			const publish = document.querySelector<MoqPublish>("moq-publish");
			if (!publish) throw new Error("missing publish element");
			publish.setAttribute("idle", "release");
			return { publish };
		});
		expect(await publication.evaluate(({ publish }) => publish.idle)).toBe("release");
		// Wait until the microphone and camera are each open or closed as given.
		const opened = (audio: boolean, video: boolean) =>
			page.waitForFunction(
				([{ publish }, audio, video]) =>
					!!publish.sources.audio.peek()?.out.source.peek() === audio &&
					!!publish.sources.video.peek()?.out.source.peek() === video,
				[publication, audio, video] as const,
			);

		// Muted and hidden from the start opens neither device.
		await publication.evaluate(({ publish }) => {
			publish.muted = true;
			publish.visible = "never";
			publish.source = "camera";
		});
		expect(
			await publication.evaluate(({ publish }) =>
				[publish.sources.audio.peek(), publish.sources.video.peek()].map((source) => source?.in.enabled.peek()),
			),
		).toEqual([false, false]);

		await publication.evaluate(({ publish }) => {
			publish.muted = false;
			publish.visible = "always";
		});
		await opened(true, true);
		const first = await captured(publication);

		// Muting ends only the microphone; unmuting opens a new one.
		await publication.evaluate(({ publish }) => {
			publish.muted = true;
		});
		await page.waitForFunction((tracks) => tracks[0]?.readyState === "ended", first);
		expect(await first.evaluate((tracks) => tracks[1]?.readyState)).toBe("live");
		await publication.evaluate(({ publish }) => {
			publish.muted = false;
		});
		await opened(true, true);
		const second = await captured(publication);
		expect(await second.evaluate((tracks) => tracks.map((track) => track?.readyState))).toEqual(["live", "live"]);

		// Hiding ends only the camera.
		await publication.evaluate(({ publish }) => {
			publish.visible = "never";
		});
		await page.waitForFunction((tracks) => tracks[1]?.readyState === "ended", second);
		expect(await second.evaluate((tracks) => tracks[0]?.readyState)).toBe("live");
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("watch property and UI state reflects without resetting a selected publish File", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const properties = await page.evaluate(async () => {
			await customElements.whenDefined("moq-watch-support");
			const support = document.createElement("moq-watch-support");
			support.setAttribute("details", "false");
			const parsed = support.details;
			support.details = true;
			const reflected = support.getAttribute("details");
			support.details = false;
			support.show = "never";

			const watch = document.createElement("moq-watch");
			try {
				await new Promise<void>((resolve) => queueMicrotask(resolve));
				const defaults = watch.getAttributeNames();
				await new Promise<void>((resolve) => {
					const observer = new MutationObserver(() => {
						observer.disconnect();
						resolve();
					});
					observer.observe(watch, { attributes: true, attributeFilter: ["name"] });
					watch.name = "detached";
				});
				watch.setAttribute("muted", "");
				watch.muted = false;
				const clone = watch.cloneNode() as typeof watch;
				const cloneMuted = clone.muted;
				const clonedName = clone.name.toString();
				clone.close();
				const duration = watch.stretch.mul(1e23);
				watch.delay = duration;
				watch.lookahead = duration;
				watch.stretch = duration;
				return {
					parsed,
					reflected,
					removed: !support.hasAttribute("details"),
					show: support.getAttribute("show"),
					defaults,
					clonedName,
					cloneMuted,
					preserved: [watch.delay, watch.lookahead, watch.stretch].every((value) => value === duration),
				};
			} finally {
				watch.close();
			}
		});
		expect(properties).toEqual({
			parsed: false,
			reflected: "",
			removed: true,
			show: "never",
			defaults: [],
			clonedName: "detached",
			cloneMuted: false,
			preserved: true,
		});
		await page.evaluate(async () => {
			await customElements.whenDefined("moq-watch");
			const watch = document.createElement("moq-watch");
			document.body.append(watch);
			watch.connection.enabled.set(false);
			watch.captions = "english";
			watch.controls.text.target.set("french");
			watch.follow = false;
			watch.catalogFormat = "manual";
			const publish = document.querySelector("moq-publish");
			if (!publish) throw new Error("missing publish element");
			// Keep the selected File itself, rather than echoing "file" through the source setter.
			const file = new File([], "selected.webm", { type: "video/webm" });
			publish.source = file;
			Object.assign(window, { selectedFile: file });
		});
		await page.waitForFunction(
			() => document.querySelector("moq-watch")?.getAttribute("captions") === "french",
			undefined,
			{ timeout: 5000 },
		);
		expect(
			await page.evaluate(() => {
				const watch = document.querySelector("moq-watch");
				if (!watch) throw new Error("missing watch element");
				const publish = document.querySelector("moq-publish");
				if (!publish) throw new Error("missing publish element");
				return {
					enabled: watch.connection.enabled.peek(),
					follow: watch.getAttribute("follow"),
					catalog: watch.getAttribute("catalog-format"),
					source: publish.getAttribute("source"),
					sameFile: publish.source === (window as unknown as { selectedFile: File }).selectedFile,
				};
			}),
		).toEqual({ enabled: false, follow: "false", catalog: "manual", source: "file", sameFile: true });
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("invalid markup reports its error and suspends the element until corrected", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const result = await page.evaluate(async () => {
			await customElements.whenDefined("moq-watch");
			const errors: string[] = [];
			window.addEventListener("error", (event) => {
				errors.push(event.message);
				event.preventDefault();
			});
			const watch = document.createElement("moq-watch");
			watch.setAttribute("catalog-format", "guess");
			document.body.append(watch);
			return { errors, enabled: watch.connection.enabled.peek(), raw: watch.getAttribute("catalog-format") };
		});
		expect(result.errors.some((error) => error.includes("catalog-format"))).toBe(true);
		expect(result.enabled).toBe(false);
		expect(result.raw).toBe("guess");
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("invalid attributes and properties refuse, retain bad markup, and recover", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const results = await page.evaluate(async () => {
			await customElements.whenDefined("moq-watch");
			const errors: string[] = [];
			window.addEventListener("error", (event) => {
				errors.push(event.message);
				event.preventDefault();
			});
			// The page's own Duration, since `lookahead` refuses a plain number.
			const probe = document.createElement("moq-watch");
			const lookahead = probe.lookahead;
			probe.close();
			const cases: readonly (readonly ["moq-watch" | "moq-publish", string, string, string, unknown])[] = [
				["moq-watch", "url", "http://[", "url", undefined],
				["moq-publish", "url", "http://[", "url", undefined],
				...["foo", "Infinity", "1oops", "0x10", "-0.1", ""].map(
					(value) => ["moq-watch", "volume", value, "volume", 0.25] as const,
				),
				["moq-watch", "backend", "gpu", "backend", "auto"],
				["moq-watch", "visible", "sometimes", "visible", "never"],
				["moq-watch", "delay", "30", "delay", "instant"],
				["moq-watch", "lookahead", "30", "lookahead", lookahead],
				["moq-watch", "mode", "vod", "mode", "dvr"],
				["moq-watch", "catalog-format", "guess", "catalogFormat", "manual"],
				["moq-publish", "source", "monitor", "source", undefined],
				["moq-publish", "preview", "mse", "preview", "none"],
				["moq-publish", "preview", "encoded", "preview", "source"],
				["moq-publish", "backend", "gpu", "backend", "auto"],
				["moq-publish", "announce", "never", "announce", "source"],
			];
			return cases.map(([tag, attribute, invalid, property, valid]) => {
				const element = document.createElement(tag);
				const count = errors.length;
				element.setAttribute(attribute, invalid);
				document.body.append(element);
				const refused =
					!element.connection.enabled.peek() &&
					element.getAttribute(attribute) === invalid &&
					errors.length === count + 1 &&
					(errors.at(-1)?.includes(attribute) ?? false);
				let threw = false;
				try {
					Reflect.set(element, property, invalid);
				} catch {
					threw = true;
				}
				Reflect.set(element, property, valid);
				const recovered = element.connection.enabled.peek();
				element.remove();
				element.close();
				return { attribute, invalid, refused, threw, recovered };
			});
		});
		for (const result of results)
			expect(result).toEqual({ ...result, refused: true, threw: true, recovered: true });
		const blocked = await page.evaluate(() => {
			const watch = document.createElement("moq-watch");
			watch.setAttribute("backend", "bad");
			watch.setAttribute("catalog-format", "bad");
			document.body.append(watch);
			watch.backend = "2d";
			const stillBlocked = !watch.connection.enabled.peek();
			watch.removeAttribute("catalog-format");
			const recovered = watch.connection.enabled.peek();
			watch.remove();
			watch.close();
			return { stillBlocked, recovered };
		});
		expect(blocked).toEqual({ stillBlocked: true, recovered: true });
		const disabled = await page.evaluate(async () => {
			// Effects rerun in a later task, so each step waits one out.
			const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
			const results = [];
			for (const tag of ["moq-watch", "moq-publish"] as const) {
				const element = document.createElement(tag);
				document.body.append(element);
				await settle();
				// Recovery must not override a connection the page disabled first.
				element.connection.enabled.set(false);
				element.setAttribute("backend", "bad");
				await settle();
				element.removeAttribute("backend");
				await settle();
				const kept = element.connection.enabled.peek();
				element.connection.enabled.set(true);
				element.setAttribute("backend", "bad");
				await settle();
				element.removeAttribute("backend");
				await settle();
				const resumed = element.connection.enabled.peek();
				element.remove();
				element.close();
				results.push({ tag, kept, resumed });
			}
			return results;
		});
		expect(disabled).toEqual([
			{ tag: "moq-watch", kept: false, resumed: true },
			{ tag: "moq-publish", kept: false, resumed: true },
		]);
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("version lists keep their defaults and explicit false booleans round-trip", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const result = await page.evaluate(async () => {
			await customElements.whenDefined("moq-watch");
			const watch = document.createElement("moq-watch");
			const versions = [];
			for (const value of ["moq-transport-18", " moq-lite-06 , moq-transport-22 ", "", " , ", null]) {
				if (value === null) watch.removeAttribute("versions");
				else watch.setAttribute("versions", value);
				versions.push(watch.versions);
			}
			watch.setAttribute("follow", "false");
			const follow = watch.follow;
			watch.close();
			return { versions, follow };
		});
		expect(result).toEqual({
			versions: [["moq-transport-18"], ["moq-lite-06", "moq-transport-22"], undefined, undefined, undefined],
			follow: false,
		});
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("version lists refuse unsupported, duplicate, and empty lists and snapshot valid ones", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const results = await page.evaluate(async () => {
			await customElements.whenDefined("moq-watch");
			const errors: string[] = [];
			window.addEventListener("error", (event) => {
				errors.push(event.message);
				event.preventDefault();
			});
			const results = [];
			for (const tag of ["moq-watch", "moq-publish"] as const) {
				const element = document.createElement(tag);
				const markup = ["moq-lite-99", "moq-lite-06,moq-lite-06"].map((invalid) => {
					const count = errors.length;
					element.setAttribute("versions", invalid);
					document.body.append(element);
					const refused =
						!element.connection.enabled.peek() &&
						element.getAttribute("versions") === invalid &&
						errors.length === count + 1;
					element.removeAttribute("versions");
					return refused && element.connection.enabled.peek();
				});
				const thrown = [[], ["moq-lite-99"], ["moq-lite-06", "moq-lite-06"]].map((invalid) => {
					try {
						element.versions = invalid;
						return false;
					} catch (error) {
						return error instanceof TypeError && element.versions === undefined;
					}
				});
				const list = ["moq-lite-06", "moq-transport-18"];
				element.versions = list;
				list.push("moq-lite-05");
				const snapshot = element.versions;
				// Reflection runs in an effect once the signal write settles.
				await new Promise((resolve) => setTimeout(resolve, 0));
				const reflected = element.getAttribute("versions");
				element.remove();
				element.close();
				results.push({ tag, markup, thrown, snapshot, reflected });
			}
			return results;
		});
		for (const result of results)
			expect(result).toEqual({
				tag: result.tag,
				markup: [true, true],
				thrown: [true, true, true],
				snapshot: ["moq-lite-06", "moq-transport-18"],
				reflected: "moq-lite-06,moq-transport-18",
			});
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("the watch volume slider corrects a refused volume attribute", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const refused = await page.evaluate(async () => {
			await customElements.whenDefined("moq-watch-ui");
			window.addEventListener("error", (event) => event.preventDefault());
			const ui = document.createElement("moq-watch-ui");
			const watch = document.createElement("moq-watch");
			watch.setAttribute("volume", "loud");
			ui.append(watch);
			document.body.append(ui);
			return watch.connection.enabled.peek();
		});
		expect(refused).toBe(false);
		const slider = await page.waitForFunction(() =>
			document.querySelector("moq-watch-ui")?.shadowRoot?.querySelector<HTMLInputElement>(".volume-track"),
		);
		await slider.evaluate((input) => {
			if (!input) throw new Error("missing volume slider");
			input.value = "80";
			input.dispatchEvent(new Event("input"));
		});
		await page.waitForFunction(
			() => document.querySelector("moq-watch")?.getAttribute("volume") === "0.8",
			undefined,
			{ timeout: 5000 },
		);
		expect(await page.evaluate(() => document.querySelector("moq-watch")?.connection.enabled.peek())).toBe(true);
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);

test("upgraded markup keeps every attribute and cancelled writes reflect the final value", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/publish-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const state = await page.evaluate(async () => {
			await customElements.whenDefined("moq-publish");
			await customElements.whenDefined("moq-watch");
			// innerHTML on a detached host leaves the elements undefined until `upgrade` queues one
			// attribute callback per attribute, as parsing existing markup does.
			const host = document.createElement("div");
			host.innerHTML =
				'<moq-publish url="https://relay.example" name="studio" source="camera"></moq-publish>' +
				'<moq-watch url="https://relay.example" name="show" mode="dvr" archive="show/.archive" muted></moq-watch>';
			customElements.upgrade(host);
			const publish = host.children[0] as MoqPublish;
			const watch = host.children[1] as HTMLElementTagNameMap["moq-watch"];

			const fresh = document.createElement("moq-publish");
			fresh.setAttribute("muted", "");
			fresh.controls.audio.muted.set(false);
			watch.setAttribute("paused", "");
			watch.controls.paused.set(false);
			const upgraded = [watch.mode, watch.archive?.toString(), watch.controls.mode.peek()];
			watch.controls.mode.set("live");
			watch.archive = undefined;
			await new Promise((resolve) => setTimeout(resolve, 0));

			const result = {
				publish: [publish.getAttribute("url"), publish.name.toString(), publish.source],
				watch: [watch.getAttribute("url"), watch.name.toString(), watch.muted],
				cancelled: [fresh.hasAttribute("muted"), watch.hasAttribute("paused")],
				history: [upgraded, watch.hasAttribute("mode"), watch.hasAttribute("archive")],
			};
			for (const element of [publish, watch, fresh]) element.close();
			return result;
		});
		expect(state).toEqual({
			publish: ["https://relay.example/", "studio", "camera"],
			watch: ["https://relay.example/", "show", true],
			cancelled: [false, false],
			history: [["dvr", "show/.archive", "dvr"], false, false],
		});
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);
