import { next, Snapshot, Stream, Window } from "@moq/json";
import * as Moq from "@moq/net";

type Message = { message: string };

/** Run all three JSON modes against one in-process origin. */
export async function roundTrip(): Promise<void> {
	const origin = new Moq.Origin.Producer();
	const route = origin.route(Moq.Path.from("json-example"), { hidden: true });

	const snapshotTrack = route.broadcast.createTrack("snapshot", {
		timescale: Moq.Time.Timescale.MILLI,
		compression: "deflate",
	});
	if (!snapshotTrack) throw new Error("snapshot track already exists");
	const snapshot = new Snapshot.Producer<Message>({ track: snapshotTrack });
	snapshot.update({ message: "hello" }, next(snapshotTrack, Moq.Time.Timestamp.fromInstant(Moq.Clock.now())));
	// Snapshot follows the latest state directly from a Track.Consumer.
	const snapshotReader = new Snapshot.Consumer<Message>({ track: snapshotTrack });
	if ((await snapshotReader.next())?.value.message !== "hello") throw new Error("snapshot round trip failed");
	snapshot.finish();
	snapshotReader.close();

	const streamTrack = route.broadcast.createTrack("stream", { timescale: Moq.Time.Timescale.MILLI });
	if (!streamTrack) throw new Error("stream track already exists");
	const stream = new Stream.Producer<Message>({ track: streamTrack });
	// Stream and Window each subscribe to their track.
	const streamReader = new Stream.Consumer<Message>({ track: streamTrack });
	stream.append({ message: "hello" }, Moq.Time.Timestamp.fromInstant(Moq.Clock.now()));
	stream.append({ message: "world" }, Moq.Time.Timestamp.fromInstant(Moq.Clock.now()));
	if ((await streamReader.next())?.value.message !== "hello") throw new Error("stream round trip failed");
	if ((await streamReader.next())?.value.message !== "world") throw new Error("stream round trip failed");
	stream.finish();
	streamReader.close();

	const windowTrack = route.broadcast.createTrack("chat", { timescale: Moq.Time.Timescale.MILLI });
	if (!windowTrack) throw new Error("window track already exists");
	const window = new Window.Producer<Message>({ track: windowTrack });
	const windowReader = new Window.Consumer<Message>({ track: windowTrack });
	window.push({ message: "hello" }, Moq.Time.Timestamp.fromInstant(Moq.Clock.now()));
	const event = await windowReader.next();
	if (!event || !("checkpoint" in event.value) || event.value.checkpoint.records[0]?.message !== "hello")
		throw new Error("window round trip failed");
	window.finish();
	windowReader.close();
	route.close();
	origin.close();
}

if (import.meta.main) await roundTrip();
