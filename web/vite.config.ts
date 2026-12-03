import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

const apiOrigin = process.env.AB_API_ORIGIN || "http://127.0.0.1:4242";

export default defineConfig({
  base: "/",
  plugins: [react()],
  build: {
    outDir: "dist",
    emptyOutDir: true,
  },
  server: {
    port: 5173,
    proxy: {
      "/api": {
        target: apiOrigin,
        changeOrigin: true,
        timeout: 0,
        proxyTimeout: 0,
        headers: {
          "Cache-Control": "no-cache",
        },
      },
    },
  },
});
