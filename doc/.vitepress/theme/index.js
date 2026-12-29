import DefaultTheme from "vitepress/theme-without-fonts";
import { h } from "vue";
import Banner from "./Banner.vue";
import Community from "./Community.vue";
import Mesh from "./Mesh.vue";
import "./fonts.css";
import "./custom.css";

export default {
	extends: DefaultTheme,
	Layout() {
		// Render the site-wide notice above every page via the layout-top slot,
		// the GitHub/Discord counts at the end of the navbar, and the drawn
		// network behind the home page logo.
		return h(DefaultTheme.Layout, null, {
			"layout-top": () => h(Banner),
			"nav-bar-content-after": () => h(Community),
			"home-hero-before": () => h(Mesh),
		});
	},
};
