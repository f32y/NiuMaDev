import { defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "nmd-downloads",
    compatibilityDate: "2026-09-01",
    entrypoint: "src/index.ts",
    domains: ["nmd-downloads.f32.io"],
  },
});
