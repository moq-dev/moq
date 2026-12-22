/**
 * Plays audio on real browsers' own output, from locked to playing on one gesture, across a codec,
 * sample rate and channel change, and grades what was rendered. See ../../README.md.
 */
import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import { chromium } from "playwright";
import { build } from "vite";
import type { Result } from "./playout/main";
import { type Page, safari } from "./safari";
import { BALANCE, STAGES } from "./src/playout";

// The converter reads 12 input samples ahead, which it still holds at the end: up to 14 at 48 kHz.
const LOOKAHEAD = 15;

// What the bundle defines on the page.
declare global {
	var playout: typeof import("./playout/main");
}

// A classic script, so every engine runs the same bytes and a page we do not serve can take it.
async function bundle(): Promise<string> {
	const built = await build({
		configFile: false,
		root: `${import.meta.dir}/playout`,
		logLevel: "warn",
		plugins: [worklet()],
		// The codec polyfill locates itself, but this page never needs it.
		define: { "import.meta": {} },
		build: {
			write: false,
			target: "esnext",
			lib: { entry: "main.ts", formats: ["iife"], name: "playout" },
			rollupOptions: { output: { codeSplitting: false } },
		},
	});
	const [output] = [built].flat();
	if (!("output" in output)) throw new Error("vite watched instead of building");
	return output.output[0].code;
}

// These run in the page.
const load = async ({ code, latency, stamped }: { code: string; latency: number; stamped: boolean }) => {
	const script = document.createElement("script");
	script.textContent = `${code};window.playout = playout;`;
	document.head.append(script);
	document.body.innerHTML = "<input>";
	return globalThis.playout.start(latency, stamped);
};
const finish = async () => globalThis.playout.finish();

async function run(page: Page, url: string, code: string, latency: number, stamped = false): Promise<Result> {
	await page.goto(url);
	// Safari says "suspended" or its own "interrupted".
	expect(await page.evaluate(load, { code, latency, stamped })).not.toBe("running");
	await page.press("input");
	return page.evaluate(finish, null);
}

async function chrome(url: string, code: string, latency: number): Promise<Result> {
	const browser = await chromium.launch({
		channel: "chrome",
		args: ["--autoplay-policy=document-user-activation-required"],
		// Playwright mutes a headless browser, which need not open the real output.
		ignoreDefaultArgs: ["--mute-audio"],
	});
	try {
		const page = await browser.newPage();
		const devtools = await page.context().newCDPSession(page);
		return await run(
			{
				goto: async (to) => void (await page.goto(to)),
				// Playwright's own evaluate counts as a user gesture, which would unlock the audio.
				async evaluate<A, R>(evaluate: (arg: A) => Promise<R>, arg: A) {
					const { result, exceptionDetails } = await devtools.send("Runtime.evaluate", {
						expression: `(${evaluate})(${JSON.stringify(arg)})`,
						awaitPromise: true,
						returnByValue: true,
						userGesture: false,
					});
					if (exceptionDetails)
						throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
					return result.value as R;
				},
				press: (selector) => page.press(selector, "a"),
			},
			url,
			code,
			latency,
			true,
		);
	} finally {
		await browser.close();
	}
}

const script = bundle();
for (const engine of (process.env.PLAYOUT_ENGINES ?? "chrome").split(",")) {
	const play = async (latency: number) => {
		const code = await script;
		await using server = Bun.serve({
			hostname: "127.0.0.1",
			port: 0,
			fetch: () =>
				new Response("<!doctype html><title>Audio playout</title><body style='height:100vh'>", {
					headers: { "Content-Type": "text/html" },
				}),
		});
		const local = server.url.href;
		let result: Result;
		if (engine === "chrome") result = await chrome(local, code, latency);
		else if (engine === "safari") result = await safari((page) => run(page, local, code, latency));
		else if (engine === "ios") {
			const udid = process.env.IOS_UDID;
			if (!udid) throw new Error("ios needs IOS_UDID, the UDID of an iPhone plugged into this Mac");
			// The phone cannot reach this machine's localhost, and only a secure page gets WebCodecs, so
			// the script goes into a blank public one. Nothing is sent to it.
			result = await safari((page) => run(page, "https://example.com/", code, latency), { udid });
		} else throw new Error(`Unknown playout engine: ${engine}`);

		if (process.env.PLAYOUT_OUT)
			await Bun.write(`${process.env.PLAYOUT_OUT}/${engine}-${latency}.json`, JSON.stringify(result));
		const { readings, ...summary } = result;
		const playing = readings.filter((r) => r.sounding > 0);
		const range = (values: number[]) =>
			[Math.min(...values), Math.max(...values)].map((v) => Math.round(v * 10) / 10);
		console.log(
			`${engine} +${latency} ms: ${JSON.stringify({
				...summary,
				outputLatency: range(playing.map((r) => r.output)),
				rendered: range(playing.map((r) => r.current - r.sounding)),
				lead: range(playing.flatMap((r) => r.lead ?? [])),
			})}`,
		);

		expect(result.errors).toEqual([]);
		// The one gesture carries through every change after it.
		expect(result.contexts).toBe(1);
		expect(result.states.slice(result.states.indexOf("running"))).toEqual(["running"]);
		for (const [i, stage] of STAGES.entries()) {
			// A browser converting on its own would leave the player's converter untested.
			const { rates, owed } = result.decoded[i];
			expect(rates, `${stage.name} decoded rate`).toEqual([stage.rate]);
			// One converter for the whole stage, which loses nothing but its lookahead.
			expect(owed.length, `${stage.name} converters`).toBe(stage.rate === result.rate ? 0 : 1);
			for (const samples of owed) {
				expect(samples, `${stage.name} samples lost in conversion`).toBeGreaterThanOrEqual(0);
				expect(samples, `${stage.name} samples lost in conversion`).toBeLessThan(LOOKAHEAD);
			}
			const heard = result.heard[i];
			if (!heard) throw new Error(`${stage.name} was never heard`);
			// 44.1 kHz audio rendered at 48 kHz unconverted is 8.8% sharp.
			expect(Math.abs(heard.hz / stage.hz - 1), `${stage.name} pitch: ${heard.hz} Hz`).toBeLessThan(0.01);
			expect(heard.gap, `${stage.name} silence`).toBe(0);
			expect(heard.balance, `${stage.name} right over left`).toBeCloseTo(stage.channels === 2 ? BALANCE : 1, 2);
			// The first stage loses what played before the gesture. The rest sound for what was published,
			// to the AAC packet and measuring block an edge can fall inside.
			if (i > 0) expect(Math.abs(heard.ms - stage.ms), `${stage.name} length: ${heard.ms} ms`).toBeLessThan(45);
		}
		// Lip sync, to one picture at 30 fps.
		expect(Math.abs(result.skew), `audio reached the listener ${result.skew} ms late`).toBeLessThan(1000 / 30);
	};
	// The real output, then one that sounds a Bluetooth headset's latency later. One browser at a time,
	// since a phone runs one session.
	test.concurrent(`${engine}: one gesture plays every codec, rate and layout, in sync at any output latency`, async () => {
		await play(0);
		await play(250);
	}, 120_000);
}
