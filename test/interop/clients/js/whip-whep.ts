import { strict as assert } from "node:assert";
import { launch } from "./harness";

const [engine, origin, whip, whep] = process.argv.slice(2);
assert((engine === "chromium" || engine === "firefox") && origin && whip && whep);
const browser = await launch(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"], engine, {
	"media.navigator.streams.fake": true,
	"media.navigator.permission.disabled": true,
	// Send usable host candidates to the local gateway in the offer, without mDNS.
	"media.peerconnection.ice.obfuscate_host_addresses": false,
	"media.peerconnection.ice.loopback": true,
});
try {
	const page = await browser.newPage();
	// Navigate to a real loopback origin for camera permission and local network access.
	await page.goto(`${origin}/certificate.sha256`);
	await page.setContent("<!doctype html><video muted autoplay></video>");
	const result = await page.evaluate(
		async ({ whip, whep }) => {
			async function negotiate(pc: RTCPeerConnection, url: string) {
				await pc.setLocalDescription(await pc.createOffer());
				// Both endpoints receive a single SDP offer, with no trickle ICE.
				if (pc.iceGatheringState !== "complete") {
					await new Promise<void>((resolve) => {
						pc.onicegatheringstatechange = () => {
							if (pc.iceGatheringState === "complete") resolve();
						};
					});
					pc.onicegatheringstatechange = null;
				}
				if (!pc.localDescription) throw new Error("Missing local offer");
				const response = await fetch(url, {
					method: "POST",
					headers: { "Content-Type": "application/sdp" },
					body: pc.localDescription.sdp,
				});
				const sdp = await response.text();
				if (response.status !== 201) throw new Error(`${url}: ${response.status} ${sdp}`);
				await pc.setRemoteDescription({ type: "answer", sdp });
			}

			const capture = await navigator.mediaDevices.getUserMedia({ video: true });
			const publisher = new RTCPeerConnection();
			const viewer = new RTCPeerConnection();
			try {
				const video = document.querySelector("video");
				const [camera] = capture.getVideoTracks();
				if (!video || !camera) throw new Error("Missing video element or camera track");
				viewer.ontrack = ({ track }) => {
					video.srcObject = new MediaStream([track]);
				};
				publisher.addTransceiver(camera, { direction: "sendonly" });
				viewer.addTransceiver("video", { direction: "recvonly" });
				await negotiate(publisher, whip);
				await negotiate(viewer, whep);
				await new Promise<void>((resolve) => video.requestVideoFrameCallback(() => resolve()));
				const sent = await publisher.getStats();
				const received = await viewer.getStats();
				const outbound: RTCOutboundRtpStreamStats = [...sent.values()].find(
					(s) => s.type === "outbound-rtp" && s.kind === "video",
				);
				const inbound: RTCInboundRtpStreamStats = [...received.values()].find(
					(s) => s.type === "inbound-rtp" && s.kind === "video",
				);
				function transport(report: RTCStatsReport, id: string | undefined) {
					const stats: RTCTransportStats | undefined = id && report.get(id);
					return { dtls: stats?.dtlsState, cipher: stats?.srtpCipher };
				}
				return {
					whip: transport(sent, outbound?.transportId),
					whep: transport(received, inbound?.transportId),
					packetsSent: outbound?.packetsSent,
					packetsReceived: inbound?.packetsReceived,
					framesDecoded: inbound?.framesDecoded,
				};
			} finally {
				publisher.close();
				viewer.close();
				for (const track of capture.getTracks()) track.stop();
			}
		},
		{ whip, whep },
	);
	console.log(engine, result);
	for (const peer of [result.whip, result.whep]) {
		assert.equal(peer.dtls, "connected");
		assert.ok(peer.cipher, "SRTP cipher negotiated");
	}
	assert.ok((result.packetsSent ?? 0) > 0, "WHIP sent video");
	assert.ok((result.packetsReceived ?? 0) > 0, "WHEP received video");
	assert.ok((result.framesDecoded ?? 0) > 0, "WHEP decoded video");
} finally {
	await browser.close();
}
