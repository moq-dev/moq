import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { SessionCode, StreamCode } from "../error.ts";
import { GoAway as IetfGoAway } from "../ietf/goaway.ts";
import { Version as Ietf } from "../ietf/version.ts";
import { Reader, Writer } from "../stream.ts";
import { LIMITS } from "../util/limits.ts";
import { MAX_REASON } from "./auth.ts";
import { MAX_VERSIONS } from "./compat.ts";
import { Datagram } from "./datagram.ts";
import { Goaway } from "./goaway.ts";
import { MAX_GROUP_SIZE } from "./group.ts";
import { MAX_MESSAGE_SIZE } from "./message.ts";
import * as Setup from "./setup.ts";
import { DataType, StreamId } from "./stream.ts";
import * as Lite from "./version.ts";

const lite = await Bun.file(new URL("../../../../vectors/protocol/lite.json", import.meta.url)).json();

test("Lite versions and streams", () => {
	expect(Lite.Version).toEqual(lite.versions);
	expect(lite.alpns).toEqual({
		DRAFT_01: Lite.ALPN,
		DRAFT_02: Lite.ALPN,
		DRAFT_03: Lite.ALPN_03,
		DRAFT_04: Lite.ALPN_04,
		DRAFT_05: Lite.ALPN_05,
		DRAFT_06: Lite.ALPN_06,
		DRAFT_07: Lite.ALPN_07,
	});
	expect(StreamId).toEqual({ ...lite.bidi, ...lite.legacyBidi });
	expect(DataType).toEqual(lite.uni);
});

test("Lite setup and limits", () => {
	expect(lite.setup).toEqual({
		Probe: Number(Setup.PARAM_PROBE),
		Path: Number(Setup.PARAM_PATH),
		Role: Number(Setup.PARAM_ROLE),
		Cost: Number(Setup.PARAM_COST),
		"Node ID": Number(Setup.PARAM_HOP),
		Implementation: Number(Setup.PARAM_IMPLEMENTATION),
		Token: Number(Setup.PARAM_TOKEN),
		"Track Resync": Number(Setup.PARAM_TRACK_RESYNC),
		Handover: Number(Setup.PARAM_HANDOVER),
	});
	expect(Setup.MAX_SETUP_SIZE).toBe(lite.limits.MAX_MESSAGE_SIZE);
	expect(lite.limits).toMatchObject({
		MAX_MESSAGE_SIZE,
		MAX_REASON,
		MAX_DATAGRAM_SIZE: Datagram.MAX_SIZE,
		MAX_VERSIONS,
		MAX_GROUP_SIZE,
		announces: LIMITS.announces,
		announce_bytes: LIMITS.announceBytes,
		tracks: LIMITS.tracks,
	});
});

test("Lite session and stream codes", () => {
	expect(lite.sessionErrors).toEqual({
		NO_ERROR: SessionCode.Cancel,
		INTERNAL_ERROR: SessionCode.Internal,
		UNAUTHORIZED: SessionCode.Unauthorized,
		PROTOCOL_VIOLATION: SessionCode.ProtocolViolation,
		TOO_MANY_REQUESTS: SessionCode.TooManyRequests,
		GOAWAY_TIMEOUT: SessionCode.GoawayTimeout,
		CONTROL_MESSAGE_TIMEOUT: SessionCode.Timeout,
		VERSION_NEGOTIATION_FAILED: SessionCode.Version,
		MALFORMED_AUTH_TOKEN: SessionCode.MalformedAuthToken,
		EXPIRED_AUTH_TOKEN: SessionCode.Expired,
		NOT_SUPPORTED: SessionCode.Unsupported,
	});
	expect(lite.streamErrors).toEqual({
		INTERNAL_ERROR: StreamCode.Internal,
		CANCELLED: StreamCode.Cancel,
		DELIVERY_TIMEOUT: StreamCode.DeliveryTimeout,
		SESSION_CLOSED: StreamCode.SessionClosed,
		GOING_AWAY: StreamCode.GoingAway,
		TOO_FAR_BEHIND: StreamCode.TooFarBehind,
		MALFORMED_TRACK: StreamCode.MalformedTrack,
		NOT_SUPPORTED: StreamCode.NotSupported,
		CONTROL_TIMEOUT: StreamCode.ControlTimeout,
		GROUP_TOO_LARGE: StreamCode.GroupTooLarge,
		NOT_FOUND: StreamCode.NotFound,
		OLD: StreamCode.Old,
		EVICTED: StreamCode.Evicted,
		UNROUTABLE: StreamCode.Unroutable,
		WRONG_SIZE: StreamCode.WrongSize,
		FRAME_TOO_LARGE: StreamCode.FrameTooLarge,
		TIMESTAMP_MISMATCH: StreamCode.TimestampMismatch,
		SKIP: StreamCode.Skip,
		UNAUTHORIZED: StreamCode.Unauthorized,
	});
});

test("GOAWAY URI limit on Lite and IETF", async () => {
	onTestFinished(new Manual().install().close);
	const max = lite.limits.MAX_URI;
	const liteVersion = Lite.Version.DRAFT_07;
	const ietfVersion = Ietf.DRAFT_22;
	for (const length of [max, max + 1]) {
		const uri = "a".repeat(length);
		const a = await Writer.collect(liteVersion, (w) => new Goaway(uri).encode(w, liteVersion));
		const b = await Writer.collect(ietfVersion, (w) =>
			new IetfGoAway({ newSessionUri: uri }).encode(w, ietfVersion),
		);
		const decodeLite = () => Goaway.decode(new Reader(undefined, a, liteVersion), liteVersion);
		const decodeIetf = () => IetfGoAway.decode(new Reader(undefined, b, ietfVersion), ietfVersion);
		if (length === max) {
			expect((await decodeLite()).uri).toBe(uri);
			expect((await decodeIetf()).newSessionUri).toBe(uri);
		} else {
			await expect(decodeLite()).rejects.toThrow();
			await expect(decodeIetf()).rejects.toThrow();
		}
	}
});
