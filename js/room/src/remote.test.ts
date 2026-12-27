import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Path } from "@moq/net";
import { Member } from "./remote.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => installed.close());

test("a member can download video without a canvas and return to viewport gating", async () => {
	const member = new Member({ kind: "camera", path: Path.from("alice/camera.hang") });
	const { player } = member;
	try {
		await clock.advance(Duration.ZERO);
		expect(member.canvas.peek()).toBeUndefined();
		expect(member.visible.peek()).toBe("20%");
		expect(player.in.video.visible.peek()).toBe("20%");
		expect(player.video.in.enabled.peek()).toBe(false);

		member.visible.set("always");
		await clock.advance(Duration.ZERO);
		expect(player.in.video.visible.peek()).toBe("always");
		expect(player.video.in.enabled.peek()).toBe(true);

		member.visible.set("20%");
		await clock.advance(Duration.ZERO);
		expect(player.video.in.enabled.peek()).toBe(false);
	} finally {
		member.close();
	}
});

test("a member wires its rendition and stereo position through to the source and emitter", () => {
	const member = new Member({ kind: "screen", path: Path.from("alice/screen.hang") });
	const { player } = member;
	try {
		expect(member.target.peek()).toBeUndefined();
		expect(member.pan.peek()).toBeUndefined();
		const target = { width: 640, height: 360 };
		member.target.set(target);
		member.pan.set(0);
		expect(player.in.video.target.peek()).toEqual(target);
		expect(player.video.source.in.target.peek()).toEqual(target);
		expect(player.in.audio.pan?.peek()).toBe(0);
		expect(player.emitter.in.pan?.peek()).toBe(0);

		member.target.set(undefined);
		member.pan.set(-0.5);
		expect(player.video.source.in.target.peek()).toBeUndefined();
		expect(player.emitter.in.pan?.peek()).toBe(-0.5);
	} finally {
		member.close();
	}
});
