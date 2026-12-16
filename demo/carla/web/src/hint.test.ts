import { expect, test } from "bun:test";
import { type ControlHintState, controlHint, drivingLabel } from "./hint.ts";

const active: ControlHintState = {
	active: true,
	confirmed: false,
	estopped: false,
	status: "pending",
	occupied: false,
	wheel: false,
};

test("distinguishes missing status, pending control and a busy legacy truck", () => {
	expect(controlHint(active)).toBe("Requesting control…");
	expect(controlHint({ ...active, status: "unavailable" })).toContain("Control unconfirmed");
	expect(controlHint({ ...active, active: false, status: "unavailable" })).toContain("Control unavailable");
	expect(controlHint({ ...active, active: false })).toBe("Waiting for vehicle status");
	expect(controlHint({ ...active, status: "available", occupied: true })).toContain("one driver");
	expect(controlHint({ ...active, estopped: true })).toBe("Clear stop to resume");
});

test("controls reflect the active device", () => {
	const mine = { ...active, status: "available" as const, confirmed: true };
	expect(controlHint(mine)).toContain("Hold Space to brake");
	expect(controlHint({ ...mine, wheel: true })).toContain("Brake before shifting");
});

test("driving labels describe participation and count other players", () => {
	expect(drivingLabel(false, 0)).toBe("Autonomous");
	expect(drivingLabel(true, 0)).toBe("You're driving");
	expect(drivingLabel(false, 1)).toBe("Another player driving");
	expect(drivingLabel(false, 3)).toBe("Anarchy · 3 drivers");
	expect(drivingLabel(true, 1)).toBe("Anarchy · You + 1 other");
	expect(drivingLabel(true, 2)).toBe("Anarchy · You + 2 others");
});
