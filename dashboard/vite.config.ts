import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

const router = "http://127.0.0.1:4517";

export default defineConfig({
  plugins: [react()],
  server: {
    // `router serve` only accepts requests from its own origin.
    proxy: { "/api": { target: router, changeOrigin: true, ws: true, headers: { origin: router } } },
  },
});
