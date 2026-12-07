import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import { createServer } from "vite";
import { type Engine, launch } from "./harness";
import type { Result } from "./priming/main";

// Each codec the engine can encode, at the rates and layouts a capture produces.
// Each codec the engine can encode, at the rates and layouts a capture produces, from the encoder's
// start and after a gap in the capture clock.
const CASES = [
	["opus", 48_000, 1, false],
	["opus", 48_000, 2, false],
	["opus", 48_000, 1, true],
	["aac", 48_000, 2, false],
	["aac", 44_100, 1, false],
	["aac", 48_000, 1, true],
] as const;

for (const engine of ["chromium", "firefox"] satisfies Engine[]) {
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
			for (const [codec, rate, channels, gap] of CASES) {
				const result: Result = await page.evaluate(
					async ([codec, rate, channels, gap]) => {
						const p = await import(`${location.origin}/main.ts`);
						return p.run(codec, rate, channels, gap);
					},
					[codec, rate, channels, gap] as const,
				);
				const label = `${engine} ${codec} ${rate} Hz x${channels}${gap ? " after a gap" : ""}`;
				if (result.kind === "unsupported") {
					// Every engine encodes Opus; AAC depends on the platform's encoder.
					expect(codec).toBe("aac");
					continue;
				}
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
