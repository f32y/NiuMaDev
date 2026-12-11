import { defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "nmd-updates",
    compatibilityDate: "2026-09-01",
    domains: ["nmd-updates.f32.io"],
  },
});
