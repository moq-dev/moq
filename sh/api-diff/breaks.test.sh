#!/usr/bin/env bash
# Tests breaks.awk on the full-context diffs run.sh feeds it, one API report
# change at a time.
set -euo pipefail

awk_file="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/breaks.awk"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
fail=0

# check <break|additions> <lang> <name>: the baseline is $old, the current report $new.
check() {
    local want=$1 lang=$2 name=$3 full got
    printf '%s\n' "$old" >"$tmp/old"
    printf '%s\n' "$new" >"$tmp/new"
    full=$(git diff --no-index --no-color -U"$(($(wc -l <"$tmp/old") + $(wc -l <"$tmp/new")))" "$tmp/old" "$tmp/new" | tail -n +5) || [[ $? == 1 ]]
    if awk -v lang="$lang" -f "$awk_file" <<<"$full"; then got="break"; else got="additions"; fi
    if [[ $got != "$want" ]]; then
        echo "$lang $name: want $want, got $got" >&2
        fail=1
    fi
}

old='export class Connection {
	constructor();
	close(): void;
}'
new='export class Connection {
	constructor();
	close(): void;
	watch(token: string): Signals.Getter<Connection.TokenStatus>;
}'
check additions js "a method added to a class"

new='export class Connection {
	constructor();
	close(): void;
	read(options?: {
		signal?: AbortSignal;
	}): Promise<string>;
	readonly url: Signals.Getter<URL | undefined>;
	get count(): number;
}'
check additions js "a multi-line method, a property, and an accessor added to a class"

old='export namespace Connection {
	export type Status = "connected" | "disconnected";
}'
new='export namespace Connection {
	export type Status = "connected" | "disconnected";
	export interface TokenStatus {
		readonly grant: Auth.Grant | undefined;
	}
}'
check additions js "a declaration added to a namespace"

old='export interface Options {
	path: string;
}'
new='export interface Options {
	path: string;
	wait?: boolean;
}'
check additions js "an optional property added to an interface"

new='export interface Options {
	path: string;
	close(): void;
}'
check break js "a method added to an interface"

new='export interface Options {
	path: string;
	close?(): void;
	map?<T>(f: (path: string) => T): T;
}'
check additions js "an optional method added to an interface"

new='export interface Options {
	path: string;
	wait: boolean;
}'
check break js "a required property added to an interface"

new='export interface Options {
	[name: string]: string;
	path: string;
}'
check break js "an index signature added to an interface"

old='export type SyncInput = {
	delay: Signals.Getter<Delay>;
};'
new='export type SyncInput = {
	delay: Signals.Getter<Delay>;
	stretch?: Clock.Duration;
};'
check additions js "an optional property added to an object type"

new='export type SyncInput = {
	delay: Signals.Getter<Delay>;
	stretch: Clock.Duration;
};'
check break js "a required property added to an object type"

old='export const AudioConfigSchema: ZodMiniObject<{
	label: ZodMiniOptional<ZodMiniString<string>>;
	sampleRate: ZodMiniNumber<number>;
}>;'
new='export const AudioConfigSchema: ZodMiniObject<{
	label: ZodMiniOptional<ZodMiniString<string>>;
	lang: ZodMiniOptional<ZodMiniString<string>>;
	sampleRate: ZodMiniNumber<number>;
}>;'
check additions js "an optional zod field added to a schema"

old='export const Video: {
	ranked: (renditions: Record<string, VideoConfig>) => [string, VideoConfig][];
};'
new='export const Video: {
	expectedBitrate: (config: VideoConfig) => number | undefined;
	ranked: (renditions: Record<string, VideoConfig>) => [string, VideoConfig][];
};'
check additions js "a function property added to an exported const object"

new='export const Video: {
	expectedBitrate: (config: VideoConfig) => number | undefined;
};'
check break js "a property removed from an exported const object"

old='export const Subscription: {
	default(): Track.Subscription;
};'
new='export const Subscription: {
	default(): Track.Subscription;
	from(id: number): Track.Subscription;
};'
check additions js "a method added to an exported const object"

old='export const MissedTickBehavior: {
	readonly Burst: "burst";
	readonly Delay: "delay";
	readonly Skip: "skip";
};
export type MissedTickBehavior = typeof MissedTickBehavior[keyof typeof MissedTickBehavior];'
new='export const MissedTickBehavior: {
	readonly Burst: "burst";
	readonly Delay: "delay";
	readonly Pause: "pause";
	readonly Skip: "skip";
};
export type MissedTickBehavior = typeof MissedTickBehavior[keyof typeof MissedTickBehavior];'
check break js "a literal property added to an exported const enum object"

old='export namespace Paths {
	export const KIND: {
		readonly camera: "camera";
		readonly screen: "screen";
	};
	export type Kind = typeof Paths.KIND[keyof typeof Paths.KIND];
}'
new='export namespace Paths {
	export const KIND: {
		readonly audio: "audio";
		readonly camera: "camera";
		readonly screen: "screen";
	};
	export type Kind = typeof Paths.KIND[keyof typeof Paths.KIND];
}'
check break js "a literal property added to a namespaced const enum object"

old='export const AudioConfigSchema: ZodMiniObject<{
	label: ZodMiniOptional<ZodMiniString<string>>;
	sampleRate: ZodMiniNumber<number>;
}>;'

new='export const AudioConfigSchema: ZodMiniObject<{
	label: ZodMiniOptional<ZodMiniString<string>>;
	lang: ZodMiniString<string>;
	sampleRate: ZodMiniNumber<number>;
}>;'
check break js "a required zod field added to a schema"

old='export interface Schemas {
	label: ZodMiniOptional<ZodMiniString<string>>;
}'
new='export interface Schemas {
	label: ZodMiniOptional<ZodMiniString<string>>;
	lang: ZodMiniOptional<ZodMiniString<string>>;
}'
check break js "a zod schema property added to an interface"

old='export abstract class Support {
	constructor();
	protected abstract detect(): void;
}'
new='export abstract class Support {
	constructor();
	protected abstract detect(): void;
	protected abstract render(report: string): void;
}'
check break js "an abstract member added to a class"

old='export namespace Frame {
	export function encode(frame: Frame): Uint8Array;
}

export function decode(bytes: Uint8Array): Frame;'
new='export namespace Frame {
	export function encode(frame: Frame): Uint8Array;
	export function encode(frame: Frame, out: Uint8Array): number;
}

export function decode(bytes: Uint8Array): Frame;'
check break js "an overload added to a namespace function"

new='export namespace Frame {
	export function encode(frame: Frame): Uint8Array;
}

export function decode(bytes: Uint8Array): Frame;

export function decode(bytes: Uint8Array, offset: number): Frame;'
check break js "an overload added to a top-level function"

new='export namespace Frame {
	export function encode(frame: Frame): Uint8Array;
	export function size(frame: Frame): number;
}

export function decode(bytes: Uint8Array): Frame;'
check additions js "a function added to a namespace"

old='export namespace Echo {
	export function toJSON(echo: Echo): string;
}

export namespace Report {
	export function parse(text: string): Report;
}'
new='export namespace Echo {
	export function toJSON(echo: Echo): string;
}

export namespace Report {
	export function parse(text: string): Report;
	export function toJSON(report: Report): string;
}'
check additions js "a function named like one in another namespace"

new='export namespace Echo {
	export function toJSON(echo: Echo): string;
	export function toJSON(echo: Echo, indent: number): string;
}

export namespace Report {
	export function parse(text: string): Report;
}'
check break js "an overload added beside a same-named function in another namespace"

old='export interface Options {
	path: string;
}

export type Kind = "track" | "datagrams";'
new='export interface Options {
	path: string;
}

export type Kind = "track" | "datagrams";

export class Timeline {
	constructor();
	path: string;
}'
check additions js "a new declaration"

new='export interface Options {
	path: "a" | "b";
}

export type Kind = "track" | "datagrams";'
check break js "a narrowed property type"

new='export interface Options {
	file: string;
}

export type Kind = "track" | "datagrams";'
check break js "a renamed property"

new='export interface Options {
	path: string;
}'
check break js "a removed declaration"

old='export class Connection {
	constructor();
	close(): void;
}'
new='export class Connection {
	constructor();
}'
check break js "a method removed from a class"

old='export class Producer {
	constructor();
	publish(path: string): Broadcast;
}'
new='export class Producer {
	constructor(options?: Origin.ProducerOptions);
	publish(path: string): Broadcast;
}'
check additions js "an optional parameter added to a constructor"

new='export class Producer {
	constructor();
	publish(path: string, options?: { hidden?: boolean }, signal?: AbortSignal): Broadcast;
}'
check additions js "optional parameters appended to a method"

new='export class Producer {
	constructor(options?: Origin.ProducerOptions);
	adopt(broadcast: Broadcast): void;
	publish(path: string): Broadcast;
}'
check additions js "an optional parameter added to a constructor beside a new method"

new='export class Producer {
	constructor(options: Origin.ProducerOptions);
	publish(path: string): Broadcast;
}'
check break js "a required parameter added to a constructor"

new='export class Producer {
	constructor();
	publish(path: string, hidden: boolean): Broadcast;
}'
check break js "a required parameter appended to a method"

new='export class Producer {
	constructor();
	publish(options?: Origin.PublishOptions, path: string): Broadcast;
}'
check break js "an optional parameter inserted before a required one"

new='export class Producer {
	constructor();
	publish(path: string, options?: Origin.PublishOptions): Broadcast | undefined;
}'
check break js "an optional parameter appended with a changed return type"

new='export class Producer {
	constructor();
	publish(path: "a" | "b"): Broadcast;
}'
check break js "a narrowed parameter type"

old='export class Element {
	close(): void;
	readonly connection: Connection;
}'
new='export class Element {
	close(): void;
	get connection(): Connection;
	set connection(value: Connection | undefined);
}'
check additions js "a readonly property made a getter with a setter"

new='export class Element {
	close(): void;
	get connection(): Connection | undefined;
	set connection(value: Connection | undefined);
}'
check break js "a readonly property made a getter of a wider type"

new='export class Element {
	close(): void;
	set connection(value: Connection | undefined);
}'
check break js "a readonly property made write-only"

old='export interface Element {
	connection: Connection;
}'
new='export interface Element {
	get connection(): Connection;
}'
check break js "a mutable property made a getter"

old='export class Element {
	close(): void;
	readonly connection: Connection;
}'
new='export class Element {
	close(): void;
}'
check break js "a readonly property removed"

old='export class Element {
	static readonly connection: Connection;
}'
new='export class Element {
	static get connection(): Connection;
}'
check break js "a static readonly property made a getter"

old='export function decode(bytes: Uint8Array): Frame;'
new='export function decode(bytes: Uint8Array, offset?: number): Frame;'
check additions js "an optional parameter appended to a function"

old='export class Decoder<T> {
	constructor(config?: Pick<Config<T>, "schema">);
	decode(): T;
}'
new='export class Decoder<T> {
	constructor(config?: Pick<Config<T>, "schema"> & {
		maxDepth?: number;
		maxSize?: number;
	});
	decode(): T;
}'
check additions js "optional properties intersected with a parameter's picked options"

new='export class Decoder<T> {
	constructor(config?: Pick<Config<T>, "schema"> & {
		maxDepth?: number;
		maxSize: number;
	});
	decode(): T;
}'
check break js "a required property intersected with a parameter's picked options"

new='export class Decoder<T> {
	constructor(config?: Pick<Config<T>, "schema"> & {
		schema?: Strict<T>;
	});
	decode(): T;
}'
check break js "a picked key narrowed by an intersection"

new='export class Decoder<T> {
	constructor(config?: Pick<Other<T>, "schema"> & {
		maxSize?: number;
	});
	decode(): T;
}'
check break js "a parameter's picked options swapped beside an intersection"

new='export class Decoder<T> {
	constructor(config?: Pick<Config<T>, "schema"> & {
		maxSize?: number;
	});
}'
check break js "another member removed beside an intersected parameter"

old='export class Decoder<T> {
	constructor(config?: Config<T>);
	decode(): T;
}'
new='export class Decoder<T> {
	constructor(config?: Config<T> & {
		maxSize?: number;
	});
	decode(): T;
}'
check break js "an intersection over a type whose keys the line does not show"

old='export interface Codec<T> {
	decode(config: Pick<Config<T>, "schema">): T;
}'
new='export interface Codec<T> {
	decode(config: Pick<Config<T>, "schema"> & {
		maxSize?: number;
	}): T;
}'
check break js "an intersected parameter of an interface's method"

old='export class Codec<T> {
	config(): Pick<Config<T>, "schema">;
}'
new='export class Codec<T> {
	config(): Pick<Config<T>, "schema"> & {
		maxSize?: number;
	};
}'
check break js "an intersected return type"

old='export class Session {
	constructor(source: URL | WebSocketLike | string, options?: SessionOptions);
	static accept(socket: WebSocketLike | WebSocketStreamLike, options?: AcceptOptions): Session;
	close(): void;
}'
new='export class Session {
	constructor(source: URL | WebSocket | WebSocketLike | string, options?: SessionOptions);
	static accept(socket: WebSocket | WebSocketLike | WebSocketStreamLike, options?: AcceptOptions): Session;
	close(): void;
}'
check additions js "a member added to a constructor and a static method parameter union"

new='export class Session {
	constructor(source: URL | WebSocketLike | string, options?: SessionOptions);
	static accept(socket: WebSocket | WebSocketLike | WebSocketStreamLike, options?: AcceptOptions, signal?: AbortSignal): Session;
	close(): void;
}'
check additions js "a parameter union widened beside an appended optional parameter"

new='export class Session {
	constructor(source: URL | WebSocketLike | string, options?: SessionOptions);
	static accept(socket: WebSocketLike, options?: AcceptOptions): Session;
	close(): void;
}'
check break js "a member removed from a parameter union"

new='export class Session {
	constructor(source: URL | WebSocketLike | string, options?: SessionOptions);
	static accept(stream: WebSocket | WebSocketLike | WebSocketStreamLike, options?: AcceptOptions): Session;
	close(): void;
}'
check break js "a parameter union widened under a new name"

new='export class Session {
	constructor(source: URL | WebSocketLike | string, options?: SessionOptions);
	static accept(socket: WebSocketLike | WebSocketStreamLike, options?: AcceptOptions): Session | undefined;
	close(): void;
}'
check break js "a member added to a return type union"

old='export function decode(bytes: Uint8Array): Frame;'
new='export function decode(bytes: ArrayBuffer | Uint8Array): Frame;'
check additions js "a member added to a function parameter union"

old='export class Track {
	subscribe(handler: (frame: Frame) => void): void;
}'
new='export class Track {
	subscribe(handler: (frame: Frame | Group) => void): void;
}'
check break js "a member added to a callback parameter union"

old='export class Effect {
	run(fn: (effect: Effect) => void): void;
}'
new='export class Effect {
	run(fn: (effect: Effect) => void | Promise<void>): void;
}'
check break js "a member added to a callback return union"

old='export class Effect {
	run(fn: ((effect: Effect) => void) | Promise<void>): void;
}'
new='export class Effect {
	run(fn: ((effect: Effect) => void) | Promise<void> | Signal<void>): void;
}'
check additions js "a member added beside a parenthesized callback"

old='export interface Sink {
	write(chunk: Uint8Array): void;
}'
new='export interface Sink {
	write(chunk: string | Uint8Array): void;
}'
check break js "a member added to an interface method parameter union"

old='export type Sink = {
	write(chunk: Uint8Array): void;
};'
new='export type Sink = {
	write(chunk: string | Uint8Array): void;
};'
check break js "a member added to an object type method parameter union"

old='export abstract class Sink {
	abstract write(chunk: Uint8Array): void;
}'
new='export abstract class Sink {
	abstract write(chunk: string | Uint8Array): void;
}'
check break js "a member added to an abstract method parameter union"

old='struct moq_origin_config {
	bool hidden;
};'
new='struct moq_origin_config {
	bool hidden;
	bool standby;
};'
check break ffi "a field added to a C struct"

new='struct moq_origin_config {
	bool hidden;
	void (*on_announce)(void *user_data);
};'
check break ffi "a function-pointer field added to a C struct"

new='struct moq_origin_config {
	bool hidden;
	void(*on_announce)(void *user_data);
};'
check break ffi "an unspaced function-pointer field added to a C struct"

old='struct CongestionControl
{
    friend uniffi::FfiConverterCongestionControl;
    CongestionControl() = delete;
    ~CongestionControl();
    static std::shared_ptr<CongestionControl> bbr();
    static std::shared_ptr<CongestionControl> cubic();
    uint64_t hash() const;
    private:
    CongestionControl(uint64_t);
    uint64_t instance = 0;
};'
new='struct CongestionControl
{
    friend uniffi::FfiConverterCongestionControl;
    CongestionControl() = delete;
    ~CongestionControl();
    static std::shared_ptr<CongestionControl> bbr();
    static std::shared_ptr<CongestionControl> cubic();
    static std::shared_ptr<CongestionControl> kbr();
    std::shared_ptr<CongestionControl> with_window(uint32_t window) const;
    uint64_t hash() const;
    private:
    CongestionControl(uint64_t);
    uint64_t instance = 0;
};'
check additions ffi "methods added to a UniFFI object"

new='struct CongestionControl
{
    friend uniffi::FfiConverterCongestionControl;
    CongestionControl() = delete;
    ~CongestionControl();
    static std::shared_ptr<CongestionControl> bbr();
    static std::shared_ptr<CongestionControl> cubic(uint32_t window);
    uint64_t hash() const;
    private:
    CongestionControl(uint64_t);
    uint64_t instance = 0;
};'
check break ffi "a changed UniFFI object method"

new='struct CongestionControl
{
    friend uniffi::FfiConverterCongestionControl;
    CongestionControl() = delete;
    ~CongestionControl();
    static std::shared_ptr<CongestionControl> bbr();
    static std::shared_ptr<CongestionControl> cubic();
    bool eq(const std::shared_ptr<CongestionControl> &other) const;
    bool ne(const std::shared_ptr<CongestionControl> &other) const;
    uint64_t hash() const;
    private:
    CongestionControl(uint64_t);
    uint64_t instance = 0;
};'
check break ffi "a trait-derived method added to a UniFFI object"

new='struct CongestionControl
{
    friend uniffi::FfiConverterCongestionControl;
    CongestionControl() = delete;
    ~CongestionControl();
    static std::shared_ptr<CongestionControl> bbr();
    static std::shared_ptr<CongestionControl> cubic();
    uint64_t hash() const;
    uint64_t generation = 0;
    private:
    CongestionControl(uint64_t);
    uint64_t instance = 0;
};'
check break ffi "a field added to a UniFFI object"

old='struct VideoFrame {
    Timestamp timestamp;
    std::vector<uint8_t> data;
};'
new='struct VideoFrame {
    Timestamp timestamp;
    std::vector<uint8_t> data;
    Dimensions size = Dimensions();
};'
check break ffi "a field with an initializer call added to a UniFFI record"

old='namespace uniffi {
    struct FfiConverterTokens;
}'
new='namespace uniffi {
    struct FfiConverterTokenWatch;
    struct FfiConverterTokens;
}'
check additions ffi "a new object before an existing UniFFI converter"

record='struct Grant {
    bool publish;
    bool subscribe;
};'
other='struct Options {
    bool a;
    bool b;
    bool c;
};'
old="namespace moq {
$other
$record
}"
new="namespace moq {
$record
$other
struct Status {
    Grant grant;
};
}"
check additions ffi "an unchanged record moved before its new use"
new=${new/subscribe/announce}
check break ffi "a moved record with a renamed field"
new="namespace moq {
namespace uniffi {
$record
}
$other
}"
check break ffi "a record moved to another namespace"
new="namespace moq {
struct Grant {
    bool subscribe;
    bool publish;
};
$other
}"
check break ffi "a moved record with reordered fields"
new="namespace moq {
$other
}"
check break ffi "a removed record"

old='namespace moq {
enum class Retry {
    Same,
    Never,
};
}'
new='namespace moq {
enum class Retry {
    Never,
    Same,
};
}'
check break ffi "reordered enum variants"

old='struct Logger {
    virtual ~Logger() {}
    virtual
    void log(std::string message) = 0;
};'
new='struct Logger {
    virtual ~Logger() {}
    virtual
    void log(std::string message) = 0;
    virtual
    void flush() = 0;
};'
check break ffi "a method added to a foreign trait"

new='struct Logger {
    virtual ~Logger() {}
    virtual
    void log(std::string message) = 0;
    virtual void flush() = 0;
};'
check break ffi "a one-line virtual method added to a foreign trait"

old='struct moq_origin_config {
	bool hidden;
};'
new='struct moq_origin_config {
	bool hidden;
	uint8_t reserved[sizeof(uint64_t)];
};'
check break ffi "a C struct field whose size has a call"

new='struct moq_origin_config {
	bool hidden;
	MOQ_DEPRECATED("use hidden") bool hide;
};'
check break ffi "a C struct field whose attribute has a call"

exit "$fail"
