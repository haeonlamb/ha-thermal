import { defineConfig, type Plugin, type ProxyOptions } from "vite";
import { mockApi } from "./mock/server.ts";

// `deno task dev` / `deno task preview` serve the UI against the mock API (mock/*.json).
// With THERMAL_API=http://host:port they proxy /api to a running service instead.
const api = Deno.env.get("THERMAL_API");
const proxy: Record<string, ProxyOptions> | undefined = api
  ? { "/api": { target: api, changeOrigin: true } }
  : undefined;

function mock(): Plugin {
  return {
    name: "ha-thermal-mock-api",
    configureServer(server) {
      server.middlewares.use(mockApi());
    },
    configurePreviewServer(server) {
      server.middlewares.use(mockApi());
    },
  };
}

export default defineConfig({
  // relative asset URLs: the UI lives under the HA ingress prefix
  base: "./",
  plugins: api ? [] : [mock()],
  esbuild: { jsx: "automatic", jsxImportSource: "preact" },
  build: {
    outDir: "dist",
    assetsDir: "assets",
    target: "es2020",
    cssCodeSplit: false,
    sourcemap: false,
    emptyOutDir: true,
    chunkSizeWarningLimit: 300,
  },
  server: { port: 5173, strictPort: false, proxy },
  preview: { proxy },
});
