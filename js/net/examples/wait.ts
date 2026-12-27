import * as Moq from "@moq/net";

// @moq/net re-exports the reactive primitives, so an app only needs the one dependency.
const { Effect } = Moq.Signals;

async function main() {
	const url = new URL("https://cdn.moq.dev/anon");
	const origin = new Moq.Origin.Producer();
	const connection = new Moq.Connection({ url, consume: origin });

	// Wait for a broadcast that may not exist yet. a plain `request` would subscribe blind and get reset
	// if nobody is publishing the path; this waits for the announcement instead.
	const broadcast = origin.follow(Moq.Path.from("my-broadcast"));

	const effect = new Effect();
	effect.run((effect) => {
		// Re-runs every time the broadcast comes online or goes away, including across reconnects
		// and same-name republishes.
		const active = effect.get(broadcast.active);
		if (!active) {
			console.log("broadcast is offline");
			return;
		}

		console.log("broadcast is live");
		const track = active.track("chat").subscribe();
		effect.cleanup(() => track.close());

		effect.spawn(async () => {
			for (;;) {
				const group = await effect.race([track.recvGroup()]);
				if (!group) break;
				try {
					const frame = await group.readFrame();
					if (frame) console.log("received:", new TextDecoder().decode(frame.payload));
				} catch (err) {
					console.warn("group gap", err);
				}
			}
		});
	});

	// Attempt failures land on `error` instead of settling `closed`, so a JWT refresh
	// can recover the same handle by updating the `tokens` Signal. This example has
	// no refresh service, so it logs the failure and closes the connection.
	effect.run((effect) => {
		const err = effect.get(connection.error);
		if (!err) return;
		console.error("connection failed:", err);
		connection.close(err);
	});

	try {
		await connection.closed;
	} finally {
		effect.close();
		broadcast.close();
		connection.close();
		origin.close();
	}
}

main().catch(console.error);
