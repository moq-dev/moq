<script setup>
/**
 * The hand-drawn network behind the home page logo, a still cousin of the live
 * map on moq.dev: publishers on the left, relays between, viewers on the right.
 * Packets drift the same way as the arrow under the logo.
 */
const relays = [
	{ x: 236, y: 150 },
	{ x: 330, y: 372 },
	{ x: 1110, y: 372 },
	{ x: 1204, y: 150 },
];

const leaves = [
	{ icon: "camera", x: 92, y: 84, to: 0 },
	{ icon: "robot", x: 74, y: 226, to: 0 },
	{ icon: "mic", x: 196, y: 306, to: 1 },
	{ icon: "gamepad", x: 150, y: 418, to: 1 },
	{ icon: "tv", x: 1348, y: 84, to: 3 },
	{ icon: "browser", x: 1366, y: 226, to: 3 },
	{ icon: "android", x: 1244, y: 306, to: 2 },
	{ icon: "apple", x: 1290, y: 418, to: 2 },
];

const line = (a, b) => `M${a.x} ${a.y} L${b.x} ${b.y}`;

const links = [
	line(relays[0], relays[1]),
	line(relays[3], relays[2]),
	// Under the buttons, so nothing crosses the logo or the text.
	`M${relays[1].x} ${relays[1].y} C560 452 880 452 ${relays[2].x} ${relays[2].y}`,
];

const publish = (i) => line(leaves[i], relays[leaves[i].to]);
const watch = (i) => line(relays[leaves[i].to], leaves[i]);

// Kinds use the colors of moq.dev's legend: video, audio, data.
const packets = [
	{ kind: "video", path: publish(0), delay: 0, time: 3 },
	{ kind: "data", path: publish(1), delay: 1.6, time: 3 },
	{ kind: "audio", path: publish(2), delay: 0.8, time: 3 },
	{ kind: "video", path: links[0], delay: 2.2, time: 4 },
	{ kind: "video", path: links[2], delay: 0, time: 8 },
	{ kind: "audio", path: links[2], delay: 2.7, time: 8 },
	{ kind: "data", path: links[2], delay: 5.4, time: 8 },
	{ kind: "video", path: watch(4), delay: 1.2, time: 3 },
	{ kind: "data", path: watch(5), delay: 0.4, time: 3 },
	{ kind: "video", path: watch(6), delay: 2, time: 3 },
	{ kind: "audio", path: watch(7), delay: 1, time: 3 },
];
</script>

<template>
	<div class="moq-mesh">
		<svg aria-hidden="true" viewBox="0 0 1440 480" preserveAspectRatio="xMidYMid meet">
			<path v-for="d in links" :key="d" :d="d" class="link relay-link" />
			<path v-for="(leaf, i) in leaves" :key="leaf.icon" :d="publish(i)" class="link" />

			<rect
				v-for="(p, i) in packets"
				:key="i"
				x="-3.5"
				y="-3.5"
				width="7"
				height="7"
				:rx="p.kind === 'video' ? 1.5 : 3.5"
				class="packet"
				:class="p.kind"
				:style="{ offsetPath: `path('${p.path}')`, animationDuration: `${p.time}s`, animationDelay: `${-p.delay}s` }"
			/>

			<g v-for="(r, i) in relays" :key="i" :transform="`translate(${r.x} ${r.y})`">
				<circle r="27" class="node relay" />
				<image href="/drawn/relay.svg" x="-16" y="-16" width="32" height="32" />
			</g>
			<g v-for="leaf in leaves" :key="leaf.icon" :transform="`translate(${leaf.x} ${leaf.y})`">
				<circle r="21" class="node" />
				<image :href="`/drawn/${leaf.icon}.svg`" x="-12" y="-12" width="24" height="24" />
			</g>
		</svg>
	</div>
</template>

<style scoped>
.moq-mesh {
	position: absolute;
	inset: 0;
	overflow: hidden;
	pointer-events: none;
}

svg {
	display: block;
	width: 100%;
	height: 100%;
}

.link {
	fill: none;
	stroke: var(--moq-line-strong);
	stroke-width: 1.25;
}

.relay-link {
	stroke: rgb(34 197 94 / 32%);
	stroke-width: 1.75;
}

.node {
	fill: var(--vp-c-bg);
	stroke: var(--moq-line-strong);
	stroke-width: 1.25;
}

.node.relay {
	stroke: rgb(34 197 94 / 45%);
	filter: drop-shadow(0 0 10px rgb(34 197 94 / 30%));
}

.packet {
	animation: drift linear infinite;
	offset-rotate: 0deg;
}

.video {
	fill: #4ade80;
}

.audio {
	fill: #7dd3fc;
}

.data {
	fill: #fde047;
}

@keyframes drift {
	from {
		offset-distance: 0%;
	}
	to {
		offset-distance: 100%;
	}
}

@media (prefers-reduced-motion: reduce) {
	.packet {
		display: none;
	}
}

/* Below this the nodes would sit behind the logo. */
@media (max-width: 1099px) {
	.moq-mesh {
		display: none;
	}
}
</style>
