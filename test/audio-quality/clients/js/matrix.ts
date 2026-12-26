/**
 * Prints what `run.sh` should play, one `duration <seconds>`, `row <tag>`, or `trace <name>` a line,
 * and exits 2 on a selection no row can play.
 *
 *     bun matrix.ts --profiles mild,relay-bbb --codecs opus --duration 20
 *
 * @module
 */
import { parseArgs } from "node:util";
import { matrix } from "./src/matrix.ts";

try {
	const { values } = parseArgs({
		options: {
			profiles: { type: "string" },
			av: { type: "boolean" },
			replays: { type: "boolean" },
			runtimes: { type: "string" },
			codecs: { type: "string" },
			clips: { type: "string" },
			duration: { type: "string" },
			listen: { type: "boolean" },
		},
	});
	const { duration, rows, traces } = matrix({
		profiles: values.av ? "av" : values.replays ? "replays" : values.profiles?.split(","),
		runtimes: values.runtimes?.split(","),
		codecs: values.codecs?.split(","),
		clips: values.clips?.split(","),
		duration: values.duration,
		listen: values.listen,
	});
	console.log(`duration ${duration}`);
	for (const row of rows) console.log(`row ${row}`);
	for (const trace of traces) console.log(`trace ${trace}`);
} catch (error) {
	console.error(`error: ${error instanceof Error ? error.message : error}`);
	process.exit(2);
}
