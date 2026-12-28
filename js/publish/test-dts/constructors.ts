import * as Publish from "../dist/index.js";
import { Broadcast, Rendition } from "../dist/index.js";

// @ts-expect-error A broadcast owns each rendition's track and teardown.
new Rendition();
// @ts-expect-error Construction stays private even with arguments.
new Rendition(
	"video/test",
	"video",
	new Publish.Signals.Signal<Publish.Net.Track.Producer | undefined>(undefined),
	() => {},
);
// @ts-expect-error The internal factory is not a package export.
Publish.makeRendition;

// @ts-expect-error A broadcast needs somewhere to publish.
new Broadcast({});
declare const connection: Publish.Net.Connection;
new Broadcast({ connection });
// @ts-expect-error A connection supplies its own origin.
new Broadcast({ connection, origin: new Publish.Net.Origin.Producer() });
// @ts-expect-error A connection supplies its own measurements.
new Broadcast({ connection, probe: connection.probe });
const broadcast = new Broadcast({ origin: undefined });
const rendition: Rendition<Publish.Hang.Catalog.VideoConfig> = broadcast.video("test");
rendition.close();
broadcast.close();
