import { expect, test } from "bun:test";
import * as Watch from "./index.ts";

type Mode = "omitted" | boolean | undefined;

function inputs(mode: Mode): { enabled?: boolean } | undefined {
	return mode === "omitted" ? undefined : { enabled: mode };
}

function enabled(mode: Mode): boolean[] {
	const sync = new Watch.Sync();
	const audioSource = new Watch.Audio.Source();
	const videoSource = new Watch.Video.Source();
	const textSource = new Watch.Text.Source();
	const props = inputs(mode);
	const components = [
		new Watch.Broadcast({ origin: undefined, ...props }),
		new Watch.Audio.Decoder({ source: audioSource, sync, ...props }),
		new Watch.Video.Decoder({ source: videoSource, sync, ...props }),
		new Watch.Text.Renderer({ source: textSource, sync, ...props }),
	];

	try {
		return components.map((component) =>
			(component instanceof Watch.Broadcast ? component.enabled : component.in.enabled).peek(),
		);
	} finally {
		for (const component of components) component.close();
		audioSource.close();
		videoSource.close();
		textSource.close();
		sync.close();
	}
}

test("standalone components default enabled", () => {
	expect(enabled("omitted")).toEqual([true, true, true, true]);
	expect(enabled(undefined)).toEqual([true, true, true, true]);
	expect(enabled(false)).toEqual([false, false, false, false]);
});
