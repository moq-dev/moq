// Safari ships WebDriver Classic. Playwright's WebKit cannot exercise Safari's platform codecs.
import { $ } from "bun";

/** Run one self-contained async function in a fresh Safari session. Arguments and results must be JSON. */
export async function safari<A, R>(url: string, evaluate: (arg: A) => Promise<R>, arg: A): Promise<R> {
	// safaridriver treats port 0 as its default, so have the OS pick a free port first.
	const reservation = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: () => new Response() });
	const port = reservation.port;
	await reservation.stop();
	const origin = `http://127.0.0.1:${port}`;
	// Leave time to delete the session even if a command hangs.
	const deadline = AbortSignal.timeout(90_000);

	async function command<T>(path: string, body?: object): Promise<T> {
		const response = await fetch(origin + path, {
			method: body ? "POST" : "DELETE",
			headers: { "Content-Type": "application/json" },
			body: JSON.stringify(body),
			signal: body ? deadline : AbortSignal.timeout(10_000),
		});
		if (!response.ok) throw new Error(`safaridriver ${path}: ${await response.text()}`);
		return (await response.json()).value;
	}

	const driver = Bun.spawn(["safaridriver", "-p", String(port)], { stderr: "inherit" });
	try {
		// The driver has no startup banner. Wait for its socket before creating the session once.
		await $`curl -fsS --max-time 5 --retry-connrefused --retry 4 ${origin}/status`.quiet();
		const { sessionId } = await command<{ sessionId: string }>("/session", {
			capabilities: { alwaysMatch: { browserName: "Safari" } },
		});
		const session = `/session/${sessionId}`;
		try {
			await command(`${session}/timeouts`, { script: 60_000, pageLoad: 30_000 });
			await command(`${session}/url`, { url });
			const result = await command<{ value: R } | { error: string }>(`${session}/execute/async`, {
				script: `const [arg, done] = arguments;
					(${evaluate})(arg).then(value => done({value}), error => done({error: String(error)}));`,
				args: [arg],
			});
			if ("error" in result) throw new Error(result.error);
			return result.value;
		} finally {
			await command(session);
		}
	} finally {
		driver.kill();
		await driver.exited;
	}
}
