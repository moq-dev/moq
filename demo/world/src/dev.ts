import "./element.ts";

const world = document.querySelector("moq-world");
if (world) {
	const params = new URLSearchParams(location.search);
	for (const [param, attribute] of [
		["broadcast", "broadcast"],
		["viewerPrefix", "viewer-prefix"],
	]) {
		const value = params.get(param);
		if (value !== null) world.setAttribute(attribute, value);
	}
	const single = params.get("singleViewer");
	world.toggleAttribute("single-viewer", single !== null && single !== "0" && single !== "false");
	world.setAttribute("url", params.get("url") ?? import.meta.env.VITE_RELAY_URL ?? "http://localhost:4443");
}
