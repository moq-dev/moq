import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import { Path } from "@moq/net";
import type MoqWatch from "@moq/watch/element";
import { createServer } from "vite";
import { launch, open, throwPageErrors } from "./harness";

// The example grants only camera/a. No announced path covers replay/a.
test("watch reads a known alias after discovery synced empty", async () => {
	const executable = process.env.UNLISTED_RELAY;
	if (!executable) throw new Error("run with just test unlisted");
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/watch-ui`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	const relay = Bun.spawn([executable], { stdout: "pipe", stderr: "inherit" });
	try {
		const address = await relay.stdout.getReader().read();
		if (address.done) throw new Error("relay stopped before listening");
		const url = new TextDecoder().decode(address.value).trim();
		const [page, errors] = await open(browser, server.resolvedUrls?.local[0] ?? "", "unlisted");
		const result = await page.evaluate(async (url) => {
			await customElements.whenDefined("moq-watch");
			const watch = document.createElement("moq-watch") as MoqWatch;
			watch.url = url;
			watch.name = "replay/a";
			document.body.append(watch);
			const { origin, status } = watch.connection;
			while (status.peek() !== "connected") await status.changed();
			const table = origin.peek();
			if (!table?.discovery.peek()) throw new Error("expected discovery");
			const listing = table.announced(watch.name, { hidden: true, covering: true });
			try {
				const announced = listing.next();
				while (!listing.synced.peek()) {
					if (await Promise.race([announced, listing.synced.changed().then(() => undefined)])) {
						throw new Error("alias appeared in discovery");
					}
				}
				if (listing.closed.peek() !== undefined) throw new Error("listing closed before sync");
				if (watch.broadcast.out.active.peek()) throw new Error("unexpected announced broadcast");
				watch.direct = true;
				const state = watch.broadcast.out.status;
				while (state.peek() !== "live") {
					if (state.peek() === "error") throw watch.broadcast.out.error.peek();
					await state.changed();
				}
				return watch.broadcast.out.active.peek()?.path;
			} finally {
				listing.close();
				watch.close();
			}
		}, url);
		throwPageErrors(errors);
		expect(result).toBe(Path.from("replay/a"));
	} finally {
		await browser.close();
		relay.kill();
		await relay.exited;
		await server.close();
	}
}, 30_000);
