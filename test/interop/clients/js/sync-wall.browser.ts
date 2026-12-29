/** Two real players linked into one group present the same capture instant, through real decoders. @module */
import { expect, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { worklet } from "@moq/common/vite-plugin-worklet";
import { build } from "vite";
import { launch, open, throwPageErrors, waitFor } from "./harness";
import type { Packet, Result } from "./sync-wall/main";

declare global {
	interface Window {
		wallPackets?: Packet[];
		wallResult?: Result | { error: string };
	}
}

// One frame at 30 fps is 33 ms, and the two tiles' frames are due at the same instant but shown by
// separate timers, so a sample can land between them: a skew of one frame is in step, two is not.
const TOLERANCE = 50;
// B's path is 300 ms slower, so tiles playing alone show about that much apart.
const APART = 200;
// Sampling spans about 1.9 s of playback; a tile that froze would advance by no more than a frame.
const PLAYED = 1000;

test("a group of two players presents the same capture instant despite a slower path", async () => {
	const deadline = Date.now() + 60_000;
	const run = mkdtempSync(join(tmpdir(), "moq-sync-wall-"));
	const file = join(run, "fixture.ts");
	const command = (cmd: string[]) => {
		const result = Bun.spawnSync(cmd, { stderr: "pipe", stdout: "pipe" });
		if (result.exitCode !== 0) throw new Error(new TextDecoder().decode(result.stderr));
		return new TextDecoder().decode(result.stdout);
	};
	const browser = await launch();
	let server: ReturnType<typeof Bun.serve> | undefined;
	try {
		// Ten seconds at 30 fps with a keyframe every second: enough to settle and then sample, and no
		// B-frames, so each frame is written in its presentation order.
		command([
			"ffmpeg",
			"-hide_banner",
			"-loglevel",
			"error",
			"-f",
			"lavfi",
			"-i",
			"testsrc2=size=160x96:rate=30",
			"-frames:v",
			"300",
			"-c:v",
			"libx264",
			"-threads",
			"2",
			"-profile:v",
			"high",
			"-level:v",
			"3.1",
			"-pix_fmt",
			"yuv420p",
			"-x264-params",
			"keyint=30:min-keyint=30:scenecut=0:bframes=0:repeat-headers=1",
			"-f",
			"mpegts",
			file,
		]);
		const probe = JSON.parse(
			command([
				"ffprobe",
				"-v",
				"error",
				"-select_streams",
				"v",
				"-show_packets",
				"-show_data",
				"-of",
				"json",
				file,
			]),
		) as { packets: Array<{ pts_time: string; flags: string; data: string }> };
		const first = Number(probe.packets[0].pts_time);
		const packets: Packet[] = probe.packets.map((packet) => {
			const hex = packet.data
				.split("\n")
				.filter((line) => line.includes(":"))
				.map((line) =>
					line
						.slice(line.indexOf(":") + 1)
						.trimStart()
						.split("  ")[0]
						.replaceAll(" ", ""),
				)
				.join("");
			return {
				timestamp: Math.round((Number(packet.pts_time) - first) * 1_000_000),
				key: packet.flags.includes("K"),
				data: Buffer.from(hex, "hex").toString("base64"),
			};
		});
		expect(packets[0].key).toBe(true);
		const dist = join(run, "dist");
		await build({
			configFile: false,
			root: join(import.meta.dir, "sync-wall"),
			logLevel: "warn",
			plugins: [worklet()],
			build: { target: "esnext", outDir: dist, emptyOutDir: true },
		});
		server = Bun.serve({
			port: 0,
			hostname: "127.0.0.1",
			async fetch(req) {
				const path = new URL(req.url).pathname;
				const file = Bun.file(join(dist, path === "/" ? "index.html" : path));
				return (await file.exists()) ? new Response(file) : new Response("not found", { status: 404 });
			},
		});
		const [page, errors] = await open(browser, `http://127.0.0.1:${server.port}`, "sync-wall");
		await waitFor(page, errors, (page) => page.evaluate(() => typeof window.runWall === "function"), {
			deadline,
			description: "the sync wall fixture to load",
			predicate: (ready) => ready,
		});
		const measure = async (grouped: boolean): Promise<Result> => {
			await page.evaluate((grouped) => {
				window.wallResult = undefined;
				// Keep page reads responsive while the run plays, so an effect error can end the wait.
				void window.runWall(window.wallPackets ?? [], grouped).then(
					(result) => {
						window.wallResult = result;
					},
					(error: unknown) => {
						window.wallResult = { error: String(error) };
					},
				);
			}, grouped);
			const result = await waitFor(page, errors, (page) => page.evaluate(() => window.wallResult), {
				deadline,
				description: grouped ? "the grouped run" : "the control run",
				predicate: (result) => result !== undefined,
			});
			throwPageErrors(errors);
			if (!result || "error" in result) throw new Error(result?.error ?? "no result");
			return result;
		};
		await page.evaluate((packets) => {
			window.wallPackets = packets;
		}, packets);

		const grouped = await measure(true);
		expect(grouped.outOfSync).toEqual([false, false]);
		for (const skew of grouped.skews) expect(Math.abs(skew)).toBeLessThan(TOLERANCE);
		// Both tiles kept playing while sampled, so the skews compare moving pictures, not frozen ones.
		for (const advanced of grouped.advanced) expect(advanced).toBeGreaterThan(PLAYED);

		// The control: the same tiles playing alone show B's slower path, so the check above can fail.
		const alone = await measure(false);
		for (const skew of alone.skews) expect(skew).toBeGreaterThan(APART);
	} finally {
		await browser.close();
		server?.stop();
		rmSync(run, { recursive: true, force: true });
	}
}, 60_000);
