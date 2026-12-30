import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

export default defineConfig({
  plugins: [react()],
  server: {
    host: "127.0.0.1",
    port: 5174
  },
  build: {
    outDir: "dist",
    // Pages are loaded while idle: for each of their files, a preload hint would first search the whole document.
    modulePreload: { resolveDependencies: (_file, files, { hostType }) => (hostType === "html" ? files : []) }
  }
});
