import { build } from "esbuild";
import { SpinEsbuildPlugin } from "@spinframework/build-tools/plugins/esbuild";

await build({
  entryPoints: ["./src/spin.ts"],
  outfile: "./dist/bundle.js",
  bundle: true,
  format: "esm",
  platform: "browser",
  plugins: [await SpinEsbuildPlugin({
    componentize: { output: "./dist/researcher.wasm", initLocation: "http://test-deps.localhost" },
  })],
});
