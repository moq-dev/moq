// Safari ships WebDriver Classic. Playwright's WebKit cannot exercise Safari's platform codecs.
import { $ } from "bun";

/** An iPhone or iPad plugged into this Mac, by UDID, with Remote Automation on. Omitted, this Mac's Safari. */
export type Device = { udid: string };

/** One Safari tab. Functions run in the page, so they are self-contained and trade only JSON. */
export type Page = {
	goto(url: string): Promise<void>;
	evaluate<A, R>(evaluate: (arg: A) => Promise<R>, arg: A): Promise<R>;
	/**
	 * Type a key into the element `selector` names, as a user gesture. Not a tap: iOS delivers a
	 * WebDriver touch without the user activation that audio needs.
	 */
	press(selector: string): Promise<void>;
};

const HEADERS = { "Content-Type": "application/json" };

/** Run `use` in a fresh Safari session, closed on the way out. */
export async function safari<T>(use: (page: Page) => Promise<T>, device?: Device): Promise<T> {
	// safaridriver treats port 0 as its default, so have the OS pick a free port first.
	const reservation = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: () => new Response() });
	const port = reservation.port;
	await reservation.stop();
	const origin = `http://127.0.0.1:${port}`;
	// Leave time to delete the session even if a command hangs.
	const deadline = AbortSignal.timeout(90_000);

	async function command<T>(path: string, body?: object, signal = deadline): Promise<T> {
		const response = await fetch(origin + path, {
			method: body ? "POST" : "DELETE",
			headers: HEADERS,
			body: JSON.stringify(body),
			signal: body ? signal : AbortSignal.timeout(10_000),
		});
		if (!response.ok) throw new Error(`safaridriver ${path}: ${await response.text()}`);
		return (await response.json()).value;
	}

	const driver = Bun.spawn(["safaridriver", "-p", String(port)], { stderr: "inherit" });
	try {
		// The driver has no startup banner. Wait for its socket before creating the session once.
		await $`curl -fsS --max-time 5 --retry-connrefused --retry 4 ${origin}/status`.quiet();
		const target = device ? { platformName: "iOS", "safari:deviceUDID": device.udid } : {};
		const { sessionId } = await command<{ sessionId: string }>(
			"/session",
			{ capabilities: { alwaysMatch: { browserName: "Safari", ...target } } },
			// A Safari already running on this Mac, not started for automation, never answers.
			AbortSignal.timeout(30_000),
		).catch((cause) => {
			throw new Error(
				"no Safari session: quit any running Safari, unlock the screen, and allow Remote Automation",
				{
					cause,
				},
			);
		});
		const session = `/session/${sessionId}`;
		try {
			await command(`${session}/timeouts`, { script: 60_000, pageLoad: 30_000 });
			return await use({
				goto: (url) => command(`${session}/url`, { url }),
				async evaluate<A, R>(evaluate: (arg: A) => Promise<R>, arg: A) {
					const result = await command<{ value: R } | { error: string }>(`${session}/execute/async`, {
						script: `const [arg, done] = arguments;
							(${evaluate})(arg).then(value => done({value}), error => done({error: String(error)}));`,
						args: [arg],
					});
					if ("error" in result) throw new Error(result.error);
					return result.value;
				},
				async press(selector) {
					const element = await command<Record<string, string>>(`${session}/element`, {
						using: "css selector",
						value: selector,
					});
					await command(`${session}/element/${Object.values(element)[0]}/value`, { text: "a" });
				},
			});
		} finally {
			await command(session);
		}
	} finally {
		driver.kill();
		await driver.exited;
	}
}
