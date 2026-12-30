/**
 * The Kixel link for browsers: one connection to a relay that carries byte-stream tunnels and other
 * services, each dialed by path to whoever claims it.
 *
 * {@link connect} dials over WebTransport or WebSocket. A {@link Stream.Switch} given to it accepts
 * and dials tunnels. This end is always an edge: it claims and dials, but forwards for nobody.
 *
 * @module
 */

export type { Claim, ClaimEvent, ClaimOptions, Seen, Watch } from "./claims.ts";
export { Claims } from "./claims.ts";
export { type ConnectProps, connect, over, type WebTransportProps } from "./connect.ts";
export { CloseCode, LinkError, ResetCode, ResetError } from "./error.ts";
export type { Grant, Refusal, Right, Verdict } from "./grant.ts";
export type { Link, LinkOptions, Presented, Probing } from "./link.ts";
export { type Handler, type Opened, type Port, type Service, ServiceId } from "./service.ts";
export * as Stream from "./stream.ts";
export type { BidirectionalStream, CloseInfo, OpenOptions, Transport } from "./transport.ts";
export type { Goaway, PeerSetup, Probe, ProbeLevel } from "./wire.ts";
