import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import { createServer } from "vite";
import { type Engine, launch } from "./harness";
import type { Result } from "./priming/main";

// Each codec the engine can encode, at the rates and layouts a capture produces, from the encoder's
// start and after a gap in the capture clock, and Opus at a low bitrate.
const CASES = [
	["opus", 48_000, 1, false, undefined],
	["opus", 48_000, 2, false, undefined],
	["opus", 48_000, 1, true, undefined],
	["opus", 48_000, 1, false, 8_000],
	["aac", 48_000, 2, false, undefined],
	["aac", 44_100, 1, false, undefined],
	["aac", 48_000, 1, true, undefined],
	["aac", 48_000, 1, "mute", undefined],
	["aac", 48_000, 1, "disable", undefined],
] as const;

const engines: Engine[] = ["chromium", "firefox"];
// macOS WebKit exposes the platform AAC encoder, including its longer priming.
if (process.platform === "darwin") engines.push("webkit");

for (const engine of engines) {
	test(`${engine}: published audio decodes at its capture timestamp, within one sample`, async () => {
		const server = await createServer({
			configFile: false,
			root: `${import.meta.dir}/priming`,
			plugins: [worklet()],
			server: { host: "127.0.0.1", port: 0 },
		});
		await server.listen();
		const browser = await launch([], engine);
		try {
			const page = await browser.newPage();
			const errors: string[] = [];
			page.on("pageerror", (error) => errors.push(error.message));
			await page.goto(server.resolvedUrls?.local[0] ?? "");
			for (const [codec, rate, channels, gap, bitrate] of CASES) {
				if (engine === "webkit" && codec !== "aac") continue;
				const result: Result = await page.evaluate(
					async ([codec, rate, channels, gap, bitrate]) => {
						const p = await import(`${location.origin}/main.ts`);
						return p.run(codec, rate, channels, gap, bitrate);
					},
					[codec, rate, channels, gap, bitrate] as const,
				);
				const label = `${engine} ${codec} ${rate} Hz x${channels}${gap ? ` after ${gap === true ? "a gap" : gap}` : ""}${bitrate ? ` at ${bitrate} bps` : ""}`;
				if (result.kind === "unsupported") {
					// WebKit on macOS is the dedicated AAC regression lane.
					expect(engine).not.toBe("webkit");
					console.info(`unsupported: ${label}`);
					expect(codec).toBe("aac");
					continue;
				}
				// A low bitrate smears the impulse itself by a few samples, so that case checks only that
				// the rendition publishes, which its priming probe once refused.
				if (bitrate !== undefined) continue;
				expect({ label, error: Math.abs(result.error) <= 1 ? "within a sample" : result.error }).toEqual({
					label,
					error: "within a sample",
				});
			}
			expect(errors).toEqual([]);
		} finally {
			await browser.close();
			await server.close();
		}
	}, 60_000);
}
