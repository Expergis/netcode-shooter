/*
 * Miniquad JS plugin for the browser surface used by game-client:
 * binary WebSocket, page URL, clipboard copy and external links.
 *
 * Load after mq_js_bundle.js (from macroquad 0.4.16 / miniquad 0.4.11) and
 * before calling load("game-client.wasm").
 */
(function () {
  "use strict";

  let socket = null;
  let socketClosed = false;

  function runtimeReady() {
    return (
      typeof wasm_exports !== "undefined" &&
      wasm_exports !== null &&
      typeof wasm_memory !== "undefined" &&
      wasm_memory !== null
    );
  }

  function callWithBytes(exportName, bytes) {
    if (!runtimeReady()) return;
    const fn = wasm_exports[exportName];
    if (typeof fn !== "function") return;
    const ptr = wasm_exports.allocate_vec_u8(bytes.length);
    if (bytes.length > 0) {
      new Uint8Array(wasm_memory.buffer, ptr, bytes.length).set(bytes);
    }
    fn(ptr, bytes.length);
  }

  function sendClose(reason) {
    if (socketClosed) return;
    socketClosed = true;
    const text = reason && reason.length > 0 ? reason : "connection closed";
    callWithBytes("net_on_ws_close", new TextEncoder().encode(text));
  }

  function handleBytes(bytes) {
    callWithBytes("net_on_ws_message", bytes);
  }

  function handleMessageData(data) {
    if (data instanceof ArrayBuffer) {
      handleBytes(new Uint8Array(data));
    } else if (ArrayBuffer.isView(data)) {
      handleBytes(new Uint8Array(data.buffer, data.byteOffset, data.byteLength));
    } else if (typeof Blob !== "undefined" && data instanceof Blob) {
      data.arrayBuffer().then(function (buffer) {
        handleBytes(new Uint8Array(buffer));
      });
    } else if (typeof data === "string") {
      handleBytes(new TextEncoder().encode(data));
    }
  }

  miniquad_add_plugin({
    name: "netcode_net",
    version: 1,
    register_plugin: function (importObject) {
      importObject.env.net_ws_connect = function (urlPtr, urlLen) {
        try {
          if (socket) {
            socket.onopen = socket.onmessage = socket.onclose = socket.onerror = null;
            try {
              socket.close();
            } catch (_) {}
            socket = null;
          }
          socketClosed = false;
          socket = new WebSocket(UTF8ToString(urlPtr, urlLen));
          socket.binaryType = "arraybuffer";
          const current = socket;
          current.onopen = function () {};
          current.onmessage = function (event) {
            if (socket !== current) return;
            handleMessageData(event.data);
          };
          current.onclose = function (event) {
            if (socket !== current) return;
            const reason =
              event.reason && event.reason.length > 0
                ? event.reason
                : "connection closed (code " + event.code + ")";
            sendClose(reason);
          };
          current.onerror = function () {
            if (socket !== current) return;
            sendClose("websocket connection error");
          };
          return 0;
        } catch (err) {
          console.error("net_ws_connect failed", err);
          return 1;
        }
      };

      importObject.env.net_ws_send = function (ptr, len) {
        if (!socket || socket.readyState !== 1) return -1;
        try {
          // Copy out of wasm memory before sending; WebSocket.send is async.
          const bytes = new Uint8Array(wasm_memory.buffer, ptr, len).slice();
          socket.send(bytes);
          return 0;
        } catch (err) {
          console.error("net_ws_send failed", err);
          return -2;
        }
      };

      importObject.env.net_ws_state = function () {
        return socket ? socket.readyState : 3;
      };

      importObject.env.net_location_href = function (ptr, cap) {
        try {
          const bytes = new TextEncoder().encode(window.location.href);
          if (bytes.length > cap) return -1;
          if (bytes.length > 0) {
            new Uint8Array(wasm_memory.buffer, ptr, bytes.length).set(bytes);
          }
          return bytes.length;
        } catch (_) {
          return -1;
        }
      };

      importObject.env.net_copy_clipboard = function (ptr, len) {
        const text = UTF8ToString(ptr, len);
        try {
          if (navigator.clipboard && navigator.clipboard.writeText) {
            navigator.clipboard.writeText(text).catch(function () {});
            return 0;
          }
        } catch (_) {}
        try {
          const area = document.createElement("textarea");
          area.value = text;
          area.style.position = "fixed";
          area.style.opacity = "0";
          document.body.appendChild(area);
          area.focus();
          area.select();
          const ok = document.execCommand("copy");
          document.body.removeChild(area);
          return ok ? 0 : 1;
        } catch (_) {
          return 1;
        }
      };

      importObject.env.net_open_url = function (ptr, len) {
        const url = UTF8ToString(ptr, len);
        try {
          window.open(url, "_blank", "noopener,noreferrer");
        } catch (_) {}
      };
    },
    on_init: function () {},
  });
})();
