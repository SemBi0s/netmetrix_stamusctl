// Boots the layout Web Worker (used instead of Trunk's loader shim).
// Any load failure is reported to the page as a protocol `Error` message
// ({"t":"error","message":…}, see src/canvas/protocol.rs), so the page
// never waits forever for "ready".
"use strict";
function fail(what, err) {
  var detail = err && err.message ? err.message : String(err);
  self.postMessage(JSON.stringify({ t: "error", message: what + " : " + detail }));
}
try {
  importScripts("./layout_worker.js");
  wasm_bindgen({ module_or_path: "./layout_worker_bg.wasm" }).catch(function (err) {
    fail("chargement du module WebAssembly du worker impossible", err);
  });
} catch (err) {
  fail("chargement du script du worker impossible", err);
}
