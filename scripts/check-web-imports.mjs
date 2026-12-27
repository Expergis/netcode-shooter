#!/usr/bin/env node
// Verify the built WASM module only imports functions that the staged miniquad
// JS bundle + netcode plugin actually provide, and that it can instantiate.
//
// This catches the class of failure where wasm-bindgen/web-sys output expects
// `env` imports that mq_js_bundle.js does not define (cargo check alone cannot).
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import vm from "node:vm";

const wasmPath = resolve(process.argv[2] ?? "dist/game-client.wasm");
const assetDir = dirname(wasmPath);
const bundlePath = join(assetDir, "mq_js_bundle.js");
const pluginPath = join(assetDir, "netcode_js_plugin.js");

function fail(message) {
  console.error(`web import check failed: ${message}`);
  process.exit(1);
}

for (const file of [wasmPath, bundlePath, pluginPath]) {
  if (!existsSync(file)) fail(`missing file ${file}`);
}

const canvas = {
  focus() {},
  addEventListener() {},
  style: {},
  getContext() {
    return null;
  },
};

const sandbox = {
  console,
  TextEncoder,
  TextDecoder,
  Uint8Array,
  ArrayBuffer,
  DataView,
  WebAssembly,
  URL,
  performance: { now: () => 0 },
  navigator: {},
  fetch: async () => {
    throw new Error("fetch should not be called while checking imports");
  },
  document: {
    querySelector: (selector) => (selector === "#glcanvas" ? canvas : null),
    addEventListener() {},
    createElement: () => ({}),
    hasFocus: () => true,
    visibilityState: "hidden",
    fullscreenElement: null,
  },
  window: {
    addEventListener() {},
    requestAnimationFrame: () => 0,
    cancelAnimationFrame() {},
    location: { href: "https://game.expergis.com/" },
  },
};
sandbox.globalThis = sandbox;
sandbox.window.window = sandbox.window;

vm.createContext(sandbox);
for (const scriptPath of [bundlePath, pluginPath]) {
  try {
    vm.runInContext(readFileSync(scriptPath, "utf8"), sandbox, {
      filename: scriptPath,
    });
  } catch (err) {
    fail(`${scriptPath} failed to evaluate: ${err.message}`);
  }
}

if (typeof sandbox.register_plugins !== "function") {
  fail("mq_js_bundle.js did not define register_plugins");
}

const plugins = sandbox.plugins ?? [];
const netPlugin = plugins.find((plugin) => plugin.name === "netcode_net");
if (!netPlugin) fail("netcode_js_plugin.js did not register netcode_net");

try {
  sandbox.register_plugins(plugins);
} catch (err) {
  fail(`plugin registration failed: ${err.message}`);
}

const env = sandbox.importObject?.env ?? {};
let module;
try {
  module = new WebAssembly.Module(readFileSync(wasmPath));
} catch (err) {
  fail(`${wasmPath} is not a valid WASM module: ${err.message}`);
}

const imports = WebAssembly.Module.imports(module);
const unresolved = imports.filter(
  (entry) =>
    entry.module !== "env" || typeof env[entry.name] !== "function",
);
if (unresolved.length > 0) {
  const list = unresolved
    .map((entry) => `${entry.module}.${entry.name} (${entry.kind})`)
    .join(", ");
  fail(`WASM imports not provided by JS bundle: ${list}`);
}

let instance;
try {
  instance = new WebAssembly.Instance(module, sandbox.importObject);
} catch (err) {
  fail(`WASM failed to instantiate with JS import object: ${err.message}`);
}

const requiredExports = [
  "memory",
  "main",
  "crate_version",
  "allocate_vec_u8",
  "netcode_net_crate_version",
  "net_on_ws_message",
  "net_on_ws_close",
];
const missingExports = requiredExports.filter(
  (name) => instance.exports[name] === undefined,
);
if (missingExports.length > 0) {
  fail(`WASM exports missing: ${missingExports.join(", ")}`);
}

const wasmVersion = instance.exports.netcode_net_crate_version();
if (wasmVersion !== netPlugin.version) {
  fail(
    `netcode_net version mismatch: wasm=${wasmVersion} js=${netPlugin.version}`,
  );
}

console.log(
  `web import check passed: ${imports.length} imports resolved, netcode_net v${wasmVersion}`,
);
