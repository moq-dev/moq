import { strict as assert } from "node:assert";
import { resolve } from "node:path";
import { chromium } from "playwright";
import { createServer as createViteServer } from "vite";

async function producerUrl(stdout: ReadableStream<Uint8Array>): Promise<string> {
	const decoder = new TextDecoder();
	let output = "";
	for await (const chunk of stdout) {
		output += decoder.decode(chunk, { stream: true });
		const endpoint = output.match(/^Relay-free producer listening on (http:\/\/127\.0\.0\.1:\d+)\r?\n/);
		if (endpoint) return endpoint[1];
	}
	throw new Error("Producer exited before listening");
}

const target = process.env.CARGO_TARGET_DIR ?? resolve(import.meta.dir, "target");
const binary = process.env.PRODUCER_BIN ?? `${target}/debug/moq-demo-relay-free`;
const web = await createViteServer({ server: { host: "127.0.0.1", port: 0 } });
const producer = Bun.spawn([binary, "0"], {
	stdout: "pipe",
	stderr: "inherit",
});
try {
	const endpoint = await producerUrl(producer.stdout);
	await web.listen();
	const viewerUrl = web.resolvedUrls?.local[0];
	assert(viewerUrl, "Vite did not report a local viewer URL");
	const url = new URL(viewerUrl);
	url.searchParams.set("producer", endpoint);
	const executablePath = process.env.CHROME_PATH;
	const browser = await chromium.launch(executablePath ? { executablePath } : { channel: "chromium" });
	try {
		const page = await browser.newPage();
		page.on("pageerror", (error) => console.error(error));
		await page.goto(url.href);
		const status = page.locator("#status");
		await page
			.waitForFunction(() => document.querySelector("#status")?.textContent === "Connected")
			.catch(async (error) => {
				throw new Error(`No video frame was painted. Viewer status: ${await status.textContent()}`, {
					cause: error,
				});
			});
		const view = page.locator("#view");
		assert.equal(await page.locator("label[for=latency]").textContent(), "Input-to-canvas");
		await page.waitForFunction(() => {
			const info = document.querySelector("#video-info");
			return info?.textContent?.endsWith("fps generated") && !info.hasAttribute("hidden");
		});
		const videoInfo = (await page.locator("#video-info").textContent()) ?? "";
		const generated = videoInfo.match(/^320 × 180 · 25 fps target · (\d+\.\d) fps generated$/);
		assert(generated, videoInfo);
		assert(Number(generated[1]) > 0, "generated frame rate must be measured before input");
		console.log(videoInfo);
		await view.focus();
		const scene = () =>
			view.evaluate((canvas: HTMLCanvasElement) => {
				const context = canvas.getContext("2d");
				if (!context) throw new Error("Canvas 2D is unavailable");
				// Ignore the sequence marker. Assert that the scene itself moves.
				const pixels = context.getImageData(0, 16, canvas.width, canvas.height - 16).data;
				return Array.from(pixels).join(",");
			});
		const initial = await scene();
		await page.keyboard.down("w");
		await page.waitForFunction(() => document.querySelector("#latency")?.getAttribute("data-sequence") === "1");
		await page.keyboard.up("w");
		await page.waitForFunction(() => document.querySelector("#timings")?.getAttribute("data-sequence") === "1");
		assert.equal(await page.locator("#timing-status").isHidden(), true);
		const stages: string[] = [];
		let stageTotal = 0;
		for (const id of [
			"frame-wait",
			"scene-time",
			"encode-time",
			"buffer-time",
			"decode-time",
			"render-time",
			"rtt",
		]) {
			const value = (await page.locator(`#${id}`).textContent()) ?? "";
			assert.match(value, /^\d+(\.\d+)? ms$/, id);
			stages.push(`${id}=${value}`);
			stageTotal += Number.parseFloat(value);
		}
		const residual = (await page.locator("#residual").textContent()) ?? "";
		assert.match(residual, /^-?\d+(\.\d+)? ms$/);
		const inputToCanvas = Number.parseFloat((await page.locator("#latency").textContent()) ?? "");
		assert(Math.abs(inputToCanvas - stageTotal - Number.parseFloat(residual)) <= 0.5, "signed timing residual");
		console.log(stages.join(", "));
		const moved = await scene();
		assert.notEqual(moved, initial, "WASD must move the scene");

		// Hide the first arrow input marker from the viewer to exercise matching a later frame.
		await view.evaluate((canvas: HTMLCanvasElement) => {
			const context = canvas.getContext("2d");
			if (!context) throw new Error("Canvas 2D is unavailable");
			const read = context.getImageData.bind(context);
			context.getImageData = (x, y, width, height, settings) => {
				const image = read(x, y, width, height, settings);
				const cell = (bit: number) => (3 * width + (bit + 2) * 6 + 3) * 4;
				if (width === 102 && height === 12 && image.data[cell(0)] > 128 && image.data[cell(1)] > 128) {
					image.data[(3 * width + 3) * 4] = 0;
					context.getImageData = read;
					canvas.dataset.skippedTimingMarker = "true";
				}
				return image;
			};
		});
		await page.keyboard.down("ArrowRight");
		await page.waitForFunction(() => document.querySelector("#latency")?.getAttribute("data-sequence") === "3");
		await page.keyboard.up("ArrowRight");
		await page.waitForFunction(() => document.querySelector("#timings")?.getAttribute("data-sequence") === "3");
		assert.equal(await view.getAttribute("data-skipped-timing-marker"), "true");
		const turned = await scene();
		assert.notEqual(turned, moved, "the arrow keys must turn the camera");

		await view.hover({ position: { x: 70, y: 45 } });
		await page.mouse.down();
		const bounds = await view.boundingBox();
		assert(bounds);
		await page.mouse.move(bounds.x + 150, bounds.y + 60);
		await page.mouse.up();
		await page.waitForFunction(() => Number(document.querySelector("#latency")?.getAttribute("data-sequence")) > 3);
		await page.waitForFunction(
			() =>
				document.querySelector("#timings")?.getAttribute("data-sequence") ===
				document.querySelector("#latency")?.getAttribute("data-sequence"),
		);
		assert.notEqual(await scene(), turned, "dragging must turn the camera");
		const latency = await page.locator("#latency").textContent();
		assert.match(latency ?? "", /^\d+(\.\d+)? ms$/);
		console.log(`WASD, arrow keys, and mouse round trips passed. Latest input-to-canvas ${latency}`);
		await page.close();

		const blocked = await browser.newPage();
		const remote = new URL(viewerUrl);
		remote.searchParams.set("producer", "http://127.0.0.1.example.invalid:4444");
		await blocked.goto(remote.href);
		assert.equal(
			await blocked.locator("#status").textContent(),
			"The producer must use http://127.0.0.1 with an explicit port.",
		);
		console.log("Viewer rejects a remote producer override.");

		let bootstrap = false;
		await blocked.route("http://127.0.0.1/certificate.sha256", (route) => {
			bootstrap = true;
			return route.abort();
		});
		for (const endpoint of ["http://127.0.0.1:80", "http://127.0.0.1"]) {
			remote.searchParams.set("producer", endpoint);
			await blocked.goto(remote.href);
			assert.equal(await blocked.locator("#status").textContent(), "Producer port 80 is not supported.");
			assert.equal(bootstrap, false);
		}
		// Chromium blocks Fetch on this port even if the producer can bind it.
		remote.searchParams.set("producer", "http://127.0.0.1:10080");
		await blocked.goto(remote.href);
		await blocked.waitForFunction(() => document.querySelector("#status")?.textContent !== "Connecting…");
		const message = await blocked.locator("#status").textContent();
		assert.match(message ?? "", /10080/);
		assert.match(message ?? "", /4444/);
		console.log("Viewer suggests a usable port when Chromium blocks certificate bootstrap.");
		await blocked.close();
		console.log("Viewer rejects explicit and implicit port 80 before certificate bootstrap.");

		const unsupported = await browser.newPage();
		await unsupported.addInitScript(() => {
			VideoDecoder.isConfigSupported = async (config) => ({ supported: false, config });
		});
		await unsupported.goto(url.href);
		await unsupported.waitForFunction(
			() => document.querySelector("#status")?.textContent === "no supported video renditions",
		);
		console.log("Viewer reports unsupported video decoding.");
	} finally {
		await browser.close();
	}
} finally {
	producer.kill();
	await producer.exited;
	await web.close();
}
