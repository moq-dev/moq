import { Identity, Origin, Path, Time, Track } from "@moq/net";

/** Exercise both a local reader and the logical track a viewer follows across routes. */
export function playback(source: "direct" | "routed") {
	const info = { timescale: Time.Timescale.MICRO, maxAge: null };
	const options = { ranges: [{ order: "ascending" as const }] };
	if (source === "direct") {
		const track = new Track.Producer("audio", info);
		return { track, sub: track.subscribe(options), close: () => track.close() };
	}
	const origin = new Origin.Producer();
	const path = Path.from("live");
	const route = origin.route(path, {
		identity: { id: Identity.parse("01900000-0000-7000-8000-000000000001"), epoch: 0n },
	});
	const track = route.broadcast.createTrack("audio", info);
	const follow = origin.follow(path);
	const sub = follow.active.peek()?.track("audio").subscribe(options);
	if (!track || !sub) throw new Error("expected a routed track");
	return {
		track,
		sub,
		close() {
			track.close();
			follow.close();
			origin.close();
		},
	};
}
