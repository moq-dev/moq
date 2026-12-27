// bun run js/net/examples/subscribe.ts
import * as Moq from "@moq/net";

export async function subscribe(origin: Moq.Origin.Producer, receive: (message: string) => void) {
	// Keep one publisher identity. See wait.ts to follow publisher restarts.
	const request = origin.request(Moq.Path.from("my-broadcast"));
	let track: Moq.Track.Subscriber | undefined;
	try {
		const broadcast = await request.broadcast();
		track = broadcast.track("chat").subscribe();
		const decoder = new TextDecoder();
		for (;;) {
			const group = await track.recvGroup();
			if (!group) return;
			for (;;) {
				let frame: Moq.Group.Frame | undefined;
				try {
					frame = await group.readFrame();
				} catch (err) {
					// Only this group was lost. Continue with the next one.
					console.warn("group gap", err);
					break;
				}
				if (!frame) break;
				receive(decoder.decode(frame.payload));
			}
		}
	} finally {
		track?.close();
		request.close();
	}
}

if (import.meta.main) {
	const url = new URL("https://cdn.moq.dev/anon");
	const origin = new Moq.Origin.Producer();
	const connection = await Moq.Connection.connect({ url, consume: origin });
	try {
		await subscribe(origin, (message) => console.log("Received:", message));
	} catch (err) {
		// A request or track failure ends this subscription. Consult the retry advice before resubscribing.
		const retry = Moq.Errors.retry(err);
		console.error("Subscription failed, retry advice:", retry);
		throw err;
	} finally {
		await connection.close();
		origin.close();
	}
}
