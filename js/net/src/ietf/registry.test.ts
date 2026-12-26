import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { concat, encodeVarint, Reader, Writer } from "../stream.ts";
import { PADDING } from "./connection.ts";
import { fromRequestCode, IetfSessionCode, type RequestCondition, sharedStreamCode, toRequestCode } from "./error.ts";
import { Fetch, FetchHeader, FetchOk } from "./fetch.ts";
import { decodeFill } from "./filter.ts";
import { GoAway } from "./goaway.ts";
import { MAX_CONTROL_MESSAGE_SIZE } from "./message.ts";
import * as ObjectWire from "./object.ts";
import * as Param from "./parameters.ts";
import * as Track from "./properties.ts";
import { Publish, PublishDone, PublishDoneStatus } from "./publish.ts";
import { PublishNamespace, PublishNamespaceUpdate } from "./publish_namespace.ts";
import { RequestError, RequestOk } from "./request.ts";
import { Setup } from "./setup.ts";
import { MAX_KVP_VALUE_LEN, MAX_SETUP_OPTIONS, SetupOption } from "./setup_options.ts";
import { Subscribe, SubscribeOk, SubscribeUpdate } from "./subscribe.ts";
import {
	SUBSCRIBE_TRACKS_ID,
	SubscribeNamespace,
	SubscribeNamespaceEntry,
	SubscribeNamespaceEntryDone,
} from "./subscribe_namespace.ts";
import { TrackStatusOk, TrackStatusRequest } from "./track.ts";
import { ALPN, Version } from "./version.ts";

const ietf = await Bun.file(new URL("../../../../vectors/protocol/ietf.json", import.meta.url)).json();

test("IETF versions, setup and control messages", () => {
	expect(Version).toEqual(ietf.versions);
	expect(ALPN).toEqual(ietf.alpns);
	expect(Object.fromEntries(Object.entries(SetupOption).map(([k, v]) => [k, Number(v)]))).toEqual(ietf.setup);
	expect(ietf.messages).toMatchObject({
		SETUP: Setup.id,
		REQUEST_UPDATE: SubscribeUpdate.id,
		SUBSCRIBE: Subscribe.id,
		SUBSCRIBE_OK: SubscribeOk.id,
		REQUEST_ERROR: RequestError.id,
		PUBLISH_NAMESPACE: PublishNamespace.id,
		REQUEST_OK: RequestOk.id,
		NAMESPACE: SubscribeNamespaceEntry.id,
		PUBLISH_DONE: PublishDone.id,
		TRACK_STATUS: TrackStatusRequest.id,
		NAMESPACE_DONE: SubscribeNamespaceEntryDone.id,
		GOAWAY: GoAway.id,
		FETCH: Fetch.id,
		FETCH_OK: FetchOk.id,
		PUBLISH: Publish.id,
		SUBSCRIBE_NAMESPACE: SubscribeNamespace.id,
		SUBSCRIBE_TRACKS: SUBSCRIBE_TRACKS_ID,
	});
	expect(TrackStatusOk.id).toBe(ietf.messages.REQUEST_OK);
	expect(PublishNamespaceUpdate.id).toBe(ietf.messages.REQUEST_UPDATE);
});

test("IETF stream types", async () => {
	onTestFinished(new Manual().install().close);
	const s = ietf.streams;
	expect(Number(PADDING)).toBe(s.PADDING);
	expect(FetchHeader.type).toBe(s.FETCH);
	expect(ObjectWire.FIRST_OBJECT_BIT).toBe(s.FIRST_OBJECT_BIT);
	for (const hasPriority of [true, false]) {
		for (const high of [true, false]) {
			const flags = {
				hasPriority,
				hasExtensions: high,
				hasSubgroup: high,
				hasEnd: high,
				hasSubgroupObject: false,
				firstObject: false,
			};
			const group = new ObjectWire.Group({
				flags,
				trackAlias: 0n,
				groupId: 0n,
				subGroupId: 0n,
				publisherPriority: 1,
			});
			const version = Version.DRAFT_22;
			const bytes = await Writer.collect(version, (w) => group.encode(w, version));
			const key = hasPriority ? "SUBGROUP" : "SUBGROUP_NO_PRIORITY";
			expect(bytes[0]).toBe(s[high ? `${key}_END` : key]);
			expect((await ObjectWire.Group.decode(new Reader(undefined, bytes, version), version)).flags).toEqual(
				flags,
			);
		}
	}
});

test("IETF message parameters", () => {
	const {
		MSG_PARAM_RANGE_FILTERS: [subgroup, id, priority, property],
	} = Param;
	const ids = {
		DELIVERY_TIMEOUT: Param.MSG_PARAM_DELIVERY_TIMEOUT,
		AUTHORIZATION_TOKEN: Param.MSG_PARAM_AUTHORIZATION_TOKEN,
		RENDEZVOUS_TIMEOUT: Param.MSG_PARAM_RENDEZVOUS_TIMEOUT,
		SUBGROUP_DELIVERY_TIMEOUT: Param.MSG_PARAM_SUBGROUP_DELIVERY_TIMEOUT,
		EXPIRES: Param.MSG_PARAM_EXPIRES,
		LARGEST_OBJECT: Param.MSG_PARAM_LARGEST_OBJECT,
		FILL_TIMEOUT: Param.MSG_PARAM_FILL_TIMEOUT,
		PUBLISHER_PRIORITY: Param.MSG_PARAM_PUBLISHER_PRIORITY,
		FORWARD: Param.MSG_PARAM_FORWARD,
		PAUSED: Param.MSG_PARAM_PAUSED,
		SUBSCRIBER_PRIORITY: Param.MSG_PARAM_SUBSCRIBER_PRIORITY,
		SUBSCRIPTION_FILTER: Param.MSG_PARAM_SUBSCRIPTION_FILTER,
		GROUP_ORDER: Param.MSG_PARAM_GROUP_ORDER,
		FILL_PARAMETERS: Param.MSG_PARAM_FILL_PARAMETERS,
		SUBGROUP_FILTER: subgroup,
		OBJECT_ID_FILTER: id,
		PRIORITY_FILTER: priority,
		OBJECT_PROPERTY_FILTER: property,
		TRACK_PROPERTY_FILTER: Param.MSG_PARAM_TRACK_PROPERTY_FILTER,
		NEW_GROUP_REQUEST: Param.MSG_PARAM_NEW_GROUP_REQUEST,
		NAMESPACE_PREFIX: Param.MSG_PARAM_NAMESPACE_PREFIX,
		INCLUDE_PROPERTIES: Param.MSG_PARAM_INCLUDE_PROPERTIES,
		SUBSCRIBE_TRACKS_ID: Param.MSG_PARAM_SUBSCRIBE_TRACKS_ID,
		HOP_PATH: Param.MSG_PARAM_HOP_PATH,
		ROUTE_COST: Param.MSG_PARAM_ROUTE_COST,
		HIDDEN: Param.MSG_PARAM_HIDDEN,
		ACTIVE_COUNT: Param.MSG_PARAM_ACTIVE_COUNT,
	};
	expect(Object.fromEntries(Object.entries(ids).map(([k, v]) => [k, Number(v)]))).toEqual(ietf.parameters);
});

test("IETF track and object properties and limits", () => {
	expect(ietf.trackProperties).toMatchObject({
		MAX_CACHE_DURATION: Number(Track.MAX_CACHE_DURATION),
		IMMUTABLE: Number(Track.IMMUTABLE),
		DEFAULT_PUBLISHER_PRIORITY: Number(Track.DEFAULT_PUBLISHER_PRIORITY),
		DEFAULT_PUBLISHER_GROUP_ORDER: Number(Track.DEFAULT_PUBLISHER_GROUP_ORDER),
		ID_TIMESCALE: Number(Track.TIMESCALE),
		DYNAMIC_GROUPS: Number(Track.DYNAMIC_GROUPS),
	});
	const { first, last } = ietf.mandatoryTrackProperty;
	for (const id of [first - 1, first, last, last + 1])
		expect(Track.isMandatory(BigInt(id))).toBe(id >= first && id <= last);
	expect(ietf.objectProperties).toMatchObject({
		PRIOR_GROUP_ID_GAP: Number(ObjectWire.PRIOR_GROUP_ID_GAP),
		PRIOR_OBJECT_ID_GAP: Number(ObjectWire.PRIOR_OBJECT_ID_GAP),
		INFLATED: Number(ObjectWire.INFLATED),
		TIMESTAMP_TIE: Number(ObjectWire.TIMESTAMP_TIE),
		GROUP_FIN: Number(ObjectWire.GROUP_FIN),
		IMMUTABLE: Number(ObjectWire.IMMUTABLE_PROPERTIES),
	});
	expect(ietf.limits).toEqual({
		MAX_PARAMETERS: Param.MAX_PARAMETERS,
		MAX_PROPERTIES: Track.MAX_PROPERTIES,
		MAX_CONTROL_MESSAGE_SIZE,
		MAX_KVP_VALUE_LEN,
		MAX_OBJECT_EXTENSIONS: ObjectWire.MAX_OBJECT_EXTENSIONS,
	});
	expect(MAX_SETUP_OPTIONS).toBe(ietf.limits.MAX_PARAMETERS);
});

test("IETF session and stream errors", async () => {
	const lite = await Bun.file(new URL("../../../../vectors/protocol/lite.json", import.meta.url)).json();
	const { NOT_SUPPORTED: _, ...shared } = lite.sessionErrors;
	expect(ietf.sessionErrors).toEqual({
		...shared,
		INVALID_REQUEST_ID: IetfSessionCode.InvalidRequestId,
		KEY_VALUE_FORMATTING: IetfSessionCode.KeyValueFormatting,
		INVALID_PATH: IetfSessionCode.InvalidPath,
		AUTH_TOKEN_CACHE_OVERFLOW: IetfSessionCode.AuthTokenCacheOverflow,
		UNKNOWN_AUTH_TOKEN_ALIAS: IetfSessionCode.UnknownAuthTokenAlias,
		INVALID_AUTHORITY: IetfSessionCode.InvalidAuthority,
	});
	for (const [key, value] of Object.entries<number>(lite.streamErrors)) {
		expect(sharedStreamCode(value)).toBe(ietf.streamErrors[key] === value);
	}
	expect(PublishDoneStatus).toEqual(ietf.publishDone);
});

test("IETF REQUEST_ERROR codes", () => {
	const code = (condition: RequestCondition) => toRequestCode(condition, "fetch", Version.DRAFT_22);
	expect(ietf.requestErrors).toMatchObject({
		INTERNAL_ERROR: code("internal"),
		UNAUTHORIZED: code("unauthorized"),
		TIMEOUT: code("timeout"),
		NOT_SUPPORTED: code("not_supported"),
		MALFORMED_AUTH_TOKEN: code("malformed_auth_token"),
		EXPIRED_AUTH_TOKEN: code("expired"),
		GOING_AWAY: code("going_away"),
		EXCESSIVE_LOAD: code("excessive_load"),
		DOES_NOT_EXIST: code("does_not_exist"),
		INVALID_RANGE: code("invalid_range"),
		MALFORMED_TRACK: code("malformed_track"),
		UNINTERESTED: toRequestCode("uninterested", "publish", Version.DRAFT_22),
		INVALID_JOINING_REQUEST_ID: toRequestCode("invalid_joining_request_id", "fetch", Version.DRAFT_18),
		INVALID_FILTER: code("invalid_filter"),
	});
	expect(fromRequestCode(ietf.requestErrors.UNSUPPORTED_EXTENSION, "subscribe", Version.DRAFT_23)).toBe(
		"not_supported",
	);
});

test("IETF nested fill parameter count", () => {
	const v = Version.DRAFT_23;
	const max = ietf.limits.MAX_PARAMETERS;
	// Repeat an empty Range Filter with zero deltas.
	const fill = (count: number) => {
		const entries = new Uint8Array(count * 2);
		entries[0] = ietf.parameters.SUBGROUP_FILTER;
		return decodeFill(concat([encodeVarint(count, v), entries]), v);
	};
	expect(fill(max).rangeFilters).toBe(true);
	expect(() => fill(max + 1)).toThrow();
});
