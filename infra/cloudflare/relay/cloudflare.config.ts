import { bindings, defineConfig, exports } from "cf/config";

export default defineConfig({
  worker: {
    name: "nmd-relay",
    compatibilityDate: "2026-09-01",
    entrypoint: "src/index.ts",
    domains: ["nmd-relay.f32.io"],
    observability: {
      enabled: true,
    },
    env: {
      CORS_ORIGINS: bindings.text("https://nmd.f32.io"),
      HOST_ROOM: bindings.durableObject({
        worker: "nmd-relay",
        exportName: "HostRoom",
      }),
      OWNER_DIRECTORY: bindings.durableObject({
        worker: "nmd-relay",
        exportName: "OwnerDirectory",
      }),
      PUSH_GATEWAY: bindings.durableObject({
        worker: "nmd-relay",
        exportName: "PushGateway",
      }),
    },
    exports: {
      HostRoom: exports.durableObject({
        storage: "sqlite",
      }),
      OwnerDirectory: exports.durableObject({
        storage: "sqlite",
      }),
      PushGateway: exports.durableObject({
        storage: "sqlite",
      }),
    },
  },
});
