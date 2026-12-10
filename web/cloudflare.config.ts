import { defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "nmd-web",
    compatibilityDate: "2026-09-01",
    domains: ["nmd.f32.io"],
    assets: {
      notFoundHandling: "single-page-application",
    },
  },
});
