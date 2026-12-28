import adapter from "@sveltejs/adapter-static";
import { sveltekit } from "@sveltejs/kit/vite";
import { vitePreprocess } from "@sveltejs/vite-plugin-svelte";
import { defineConfig } from "vite";
import bundledModules from "./scripts/bundled-modules.mjs";

// Minifying strips license comments; every chunk points to the notices file
// that `npm run build` writes next to it (scripts/third-party-notices.mjs).
const banner =
  "/*! Bundled third-party code keeps its own licenses: see Third-Party-Notices.txt at the site or app root. */";
// Emit fonts as files, never data: URIs, so the notices check can attribute them.
const keepFontFiles = (/** @type {string} */ file) =>
  /\.(?:woff2?|ttf|otf|eot)$/i.test(file) ? false : undefined;

// The targets of Vite 6, for the webviews of older systems.
const webviews = ["es2020", "edge88", "firefox78", "chrome87", "safari14"];

// @ts-expect-error process is a nodejs global
const host = process.env.TAURI_DEV_HOST;

// https://vite.dev/config/
export default defineConfig(async () => ({
  plugins: [
    // Tauri has no Node server, so every route is served from index.html.
    sveltekit({
      preprocess: vitePreprocess(),
      adapter: adapter({ fallback: "index.html" }),
    }),
    bundledModules(),
  ],
  // Rolldown adds postBanner after minifying, so the comment survives.
  build: {
    target: webviews,
    cssTarget: webviews,
    assetsInlineLimit: keepFontFiles,
    rolldownOptions: { output: { postBanner: banner } },
  },

  // Vite options tailored for Tauri development and only applied in `tauri dev` or `tauri build`
  //
  // 1. prevent Vite from obscuring rust errors
  clearScreen: false,
  // 2. tauri expects a fixed port, fail if that port is not available
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 1421,
        }
      : undefined,
    watch: {
      // 3. tell Vite to ignore watching `src-tauri`
      ignored: ["**/src-tauri/**"],
    },
  },
}));
