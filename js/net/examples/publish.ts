// bun run js/net/examples/publish.ts
import * as Moq from "@moq/net";

export function publish(origin: Moq.Origin.Producer) {
	// Keep the route hidden until the broadcast can serve the track.
	const route = origin.route(Moq.Path.from("my-broadcast"), { hidden: true });
	const track = route.broadcast.createTrack("chat", { timescale: Moq.Time.Timescale.MILLI });
	if (!track) throw new Error("the chat track already exists");

	const encoder = new TextEncoder();
	const now = Moq.Time.Timestamp.fromInstant(Moq.Clock.now());
	const group = track.appendGroup({ payload: encoder.encode("Hello"), timestamp: now });
	group.writeFrame({ payload: encoder.encode("MoQ!"), timestamp: now });
	// Both frames share a timestamp. With another group, pass its start here instead.
	group.finishAt(group.start);
	track.finish();
	route.announce();
	return { route, track };
}

if (import.meta.main) {
	const origin = new Moq.Origin.Producer();
	const url = new URL("https://cdn.moq.dev/anon");
	const connection = await Moq.Connection.connect({ url, publish: origin.consume() });
	const { route, track } = publish(origin);
	console.log("Published broadcast: my-broadcast");
	try {
		// Keep the finished track available for readers until the session ends.
		await connection.closed;
	} finally {
		route.close();
		track.close();
		origin.close();
	}
}
