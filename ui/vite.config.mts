import tailwindcss from "@tailwindcss/vite";
import { tanstackRouter } from "@tanstack/router-plugin/vite";
import react from "@vitejs/plugin-react";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import { renderBuiltUrl } from "./lib/utils/builtUrl";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const gatewayTarget = `http://127.0.0.1:${process.env.OGR_PORT || "8080"}`;
const useDevProxy = process.env.OGR_DEV_PROXY === "1";

export default defineConfig({
	plugins: [
		tanstackRouter({
			target: "react",
			routesDirectory: "./app",
			generatedRouteTree: "./app/routeTree.gen.ts",
			// All routes live in layout.tsx files. page.tsx files are pure view
			// components imported by their sibling layout.tsx (Next-style mental
			// model preserved for content, but routing config lives in one place).
			routeToken: "layout",
			// Treat ONLY layout.tsx / __root.tsx as routes; everything else under app/
			// (page.tsx, views, components, helpers) is ignored.
			// Directory entries have no extension and are not matched, so recursion still works.
			routeFileIgnorePattern: "^(?!layout\\.tsx$|__root\\.tsx$).+\\.(tsx|ts|jsx|js)$",
			autoCodeSplitting: true,
		}),
		react(),
		tailwindcss(),
	],
	resolve: {
		alias: {
			"@": path.resolve(__dirname),
			// Bifrost's module layout, kept so upstream UI changes merge cleanly; OpenGuardrails has
			// no separate edition, these are ordinary sources.
			"@enterprise": path.resolve(__dirname, "app", "_fallbacks", "enterprise"),
			"@schemas": path.resolve(__dirname, "app", "_fallbacks", "enterprise", "lib", "schemas"),
		},
	},
	define: {
		"process.env.NODE_ENV": JSON.stringify(process.env.NODE_ENV ?? "production"),
		"process.env.OGR_DISABLE_PROFILER": JSON.stringify(process.env.OGR_DISABLE_PROFILER ?? ""),
		"process.env.OGR_PORT": JSON.stringify(process.env.OGR_PORT ?? ""),
		"process.env.OGR_DEV_PROXY": JSON.stringify(useDevProxy),
	},
	server: {
		port: 3000,
		proxy: Object.fromEntries(
			(useDevProxy ? ["/api", "/v1", "/openai", "/anthropic", "/genai", "/typesafe", "/skills", "/openapi.json", "/health"] : ["/api"]).map(
				(prefix) => [prefix, { target: gatewayTarget, changeOrigin: true, ws: true }],
			),
		),
	},
	build: {
		outDir: "dist",
		emptyOutDir: true,
	},
	experimental: {
		// Resolve chunk and asset URLs against the runtime base path; see lib/utils/builtUrl.ts.
		renderBuiltUrl,
	},
});
