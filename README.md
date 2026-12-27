# High-Tick Netcode Server & Time-Rewind Framework

A resource-bounded, observable **128 Hz WebSocket arena shooter** built in Rust.

- `netcode-core` — transport-agnostic simulation primitives: zero-allocation
  `RingBuffer`, `TimeRewindEngine`, sequence math, tick utilities, and the
  `TransportChannel` trait (`Reliability::Unreliable` / `Reliable`, `LinkStats`).
- `game-common` — shared `bincode` wire protocol (`ClientMessage` /
  `ServerMessage`), input/render timestamps, shot debug events, clamping helpers
  and 2D math.
- `game-server` — `axum` WebSocket server on `0.0.0.0:8128/ws`, `/healthz`,
  Prometheus metrics on `0.0.0.0:9128/metrics`, 128 Hz room loop with fixed
  timestep + clamped catch-up, isolated solo/shared rooms, deterministic server
  bots, per-session fault injection, and dual-world lag-compensated hit checks.
- `game-client` — Rust/WASM (`macroquad`) client served from
  `https://game.expergis.com`, with immediate solo play, smooth interpolation,
  prediction/reconciliation, live HUD, fault-injection controls and ghost
  hitbox debug rendering.

```
netcode-shooter/
├── Cargo.toml / Cargo.lock
├── Dockerfile                       ← multi-stage linux/arm64 server image
├── netcode-core/src/
│   ├── transport.rs                 ← TransportChannel + Reliability + LinkStats
│   ├── ring_buffer.rs               ← fixed-capacity snapshot history
│   ├── rewind.rs                    ← TimeRewindEngine
│   ├── sequence.rs                  ← u32 wrap-aware comparisons
│   └── ticker.rs                    ← TickRate helpers
├── game-common/src/
│   ├── protocol.rs                  ← ClientMessage / ServerMessage
│   └── math.rs                      ← LERP + segment/circle raycasts
├── game-server/src/
│   ├── main.rs                      ← WS + metrics listeners
│   ├── config.rs                    ← env configuration
│   ├── ws.rs                        ← upgrade, origin/IP/room limits, rate limits
│   ├── room.rs                      ← 128 Hz room simulation, bots, broadcasts
│   ├── transport.rs                 ← WsClientTransport + fault injector
│   ├── rewind.rs                    ← ShooterRewindAdapter (live vs rewound)
│   └── metrics.rs                   ← Prometheus registry
├── game-client/
│   ├── index.html / styles.css      ← metadata, OG image, links, canvas
│   ├── favicon.svg / robots.txt / sitemap.xml / og-image.png
│   ├── assets/FiraCode.ttf
│   ├── web/
│   │   ├── mq_js_bundle.js          ← vendored macroquad 0.4.16/miniquad loader
│   │   └── netcode_js_plugin.js     ← WS, clipboard, URL and link JS plugin
│   └── src/
│       ├── main.rs                  ← arena rendering, HUD, controls, touch
│       ├── net.rs                   ← WASM WebSocket + native dev transport
│       ├── prediction.rs            ← local prediction/reconciliation
│       └── interpolation.rs         ← 100 ms remote snapshot interpolation
├── scripts/build-web.sh             ← cargo WASM build + wasm-opt + dist staging
└── .github/workflows/
    ├── ci.yml                       ← workspace tests + wasm check
    ├── server-image.yml             ← build/push ARM64 GHCR image
    └── web-deploy.yml               ← build dist/ + atomic deploy
```

## Running locally

```bash
# Terminal 1 — game server (WS on :8128, healthz on :8128, metrics on :9128)
cargo run -p game-server

# Terminal 2 — native client for development (sends Origin http://localhost:8080)
cargo run -p game-client
```

Native client environment overrides:

- `NETCODE_WS_URL` (default `ws://127.0.0.1:8128/ws`)
- `NETCODE_ROOM` (optional room id; otherwise a private sandbox is created)
- `NETCODE_ORIGIN` (default `http://localhost:8080`, must match server `ALLOWED_ORIGINS`)

### WASM client

```bash
rustup target add wasm32-unknown-unknown
./scripts/build-web.sh                 # output in dist/ (wasm-opt optional locally)
python3 -m http.server 8080 --directory dist
```

The client boots through miniquad's `mq_js_bundle.js` (`load("game-client.wasm")`)
rather than wasm-bindgen/Trunk. Browser APIs (binary WebSocket, clipboard, page
URL and external links) are provided by `game-client/web/netcode_js_plugin.js`
via raw `env` imports; the bundled `mq_js_bundle.js` is vendored from macroquad
0.4.16 with the unused `quad_net` plugin's strict-mode assignment fixed.

The client derives the WebSocket URL from the page: `wss://<host>/ws` on HTTPS
and `ws://localhost:8128/ws` on local HTTP development. `?room=<id>` joins an
existing room or creates it (if valid and capacity is available). Without
`?room=`, the server creates an isolated private sandbox and returns its
generated room ID, which **Copy Room Link** puts on the clipboard as
`https://game.expergis.com/?room=<id>`.

## Server configuration

All values are read from environment variables at startup.

| Variable | Default | Purpose |
|---|---|---|
| `BIND_ADDR` | `0.0.0.0:8128` | WebSocket `/ws` + `/healthz` listener |
| `METRICS_ADDR` | `0.0.0.0:9128` | Prometheus `/metrics` listener |
| `MAX_ROOMS` | `16` | Maximum active rooms |
| `MAX_CLIENTS_PER_ROOM` | `4` | Maximum players per room |
| `MAX_CONNS_PER_IP` | `4` | Maximum concurrent WebSocket connections per IP |
| `IDLE_ROOM_TIMEOUT_SECS` | `120` | Close connections with no input after this idle time |
| `MAX_REWIND_MS` | `250` | Server-side rewind clamp (ring buffer holds 1 s) |
| `ALLOWED_ORIGINS` | `https://game.expergis.com,http://localhost:8080` | Comma-separated allowed `Origin` values (`*` allowed) |
| `TRUST_CF_IP_HEADER` | `true` | Use `CF-Connecting-IP` for IP limits; otherwise socket peer IP |
| `RUST_LOG` | `info` | Tracing filter |

Room IDs must match `[a-zA-Z0-9_-]{4,24}`. Capacity failures close the socket
with a clear close reason (e.g. `room full`, `server at room capacity`,
`too many connections from this IP`) instead of panicking. Empty rooms are
kept for a 10 s grace period and then destroyed.

### Abuse limits

- `Origin` allow-list checked before upgrade (`403`, counted as `origin`).
- Binary frames only; each message is limited to 2 KiB.
- Max 200 messages/s per connection and max 20 shots/s per player.
- NaN/Inf movement/aim rejected; movement clamped to unit length.
- Server is authoritative for positions, hit detection and health.

### Fault injection

Each connection has a server-side `WsClientTransport` wrapper implementing
`TransportChannel`. `SetLinkSimulation { rtt_ms, loss_pct, lag_comp_enabled }`
is clamped to `rtt_ms <= 250` and `loss_pct <= 10`. Simulated RTT is split evenly
between inbound Unreliable input/shots and outbound Unreliable snapshots using
ordered timestamped delay queues flushed during ticks/sends. Loss uses
`fastrand` and only drops Unreliable packets; Reliable control/`ShotDebug`
packets are never fault-dropped.

### Lag compensation & shot debug

Each room records a 128-tick snapshot ring (1 s at 128 Hz). Shots carry a
client `render_time_ms` (estimated server clock minus interpolation delay and
one-way effective RTT); the server clamps it to
`[newest - MAX_REWIND_MS, newest]` and evaluates hits against both the live
world and the rewound world. The applied result follows the client's
`lag_comp_enabled` flag, and a Reliable `ShotDebug` event reports live vs
rewound target positions, `rewind_ms`, `rewind_ticks`, `delta_px` and hit flags.
The client renders fading wireframe ghost circles at the rewound target,
dashed markers at the live target, a displacement line, and tracks
`Saved by rewind: N` (`hit_with_rewind && !hit_without_rewind`).

### Prometheus metrics

`GET http://<host>:9128/metrics` exposes low-cardinality series (no room IDs or
IPs):

- `game_active_rooms`, `game_active_clients`
- `game_tick_duration_seconds` (50 µs–10 ms buckets), `game_tick_overruns_total`
- `game_snapshots_sent_total`
- `game_packets_dropped_sim_total{direction="in|out"}`
- `game_shots_total{lag_comp="on|off"}`
- `game_hits_total{result="hit|miss|saved_by_rewind"}`
- `game_rewind_depth_ms` (0, 10, 25, 50, 100, 150, 200, 250 buckets)
- `game_ws_rejections_total{reason="origin|cap_rooms|cap_ip|rate_limit|bad_frame"}`

## Deployment

### Server (Oracle Cloud ARM64 VM)

The GitHub Actions workflow `.github/workflows/server-image.yml` builds a
multi-stage `linux/arm64` image and pushes it to:
`ghcr.io/expergis/netcode-game-server:latest` (plus the commit SHA tag). The
runtime image is distroless and runs as `nonroot:nonroot`; no release compile is
performed on the 2-vCPU VM.

```bash
docker pull ghcr.io/expergis/netcode-game-server:latest
docker run -d --name netcode-game-server \
  --restart unless-stopped \
  -p 127.0.0.1:8128:8128 \
  -p 127.0.0.1:9128:9128 \
  --env-file /etc/netcode-game-server.env \
  ghcr.io/expergis/netcode-game-server:latest
```

Put TLS (`https://game.expergis.com` → Cloudflare → reverse proxy) in front of
`127.0.0.1:8128`, route `/ws` and `/healthz` to the game server, and serve the
static WASM bundle from `/var/www/game/current`. Keep `/metrics` on the private
interface/network only. Example reverse-proxy headers for WebSocket:
`Upgrade`, `Connection: upgrade`, and `CF-Connecting-IP` forwarding when
`TRUST_CF_IP_HEADER=true`.

### Static WASM client

`.github/workflows/web-deploy.yml` runs `scripts/build-web.sh` in GitHub
Actions (plain `cargo build --target wasm32-unknown-unknown --release`, then
Binaryen `version_131` `wasm-opt`), collects `dist/` (index.html, JS bundle,
plugin, `.wasm`, assets, favicon, robots.txt, OG image, sitemap), uploads it as
an artifact, and — when the `DEPLOY_HOST`, `DEPLOY_USER`, `DEPLOY_SSH_KEY` (and
optional `DEPLOY_PORT`) secrets are configured — rsyncs it to
`/var/www/game/releases/<sha>` and swaps the `/var/www/game/current` symlink
atomically (`mv -Tf`). It retains the 10 most recent releases.

## Tests

```bash
cargo test --workspace
cargo check -p game-client --target wasm32-unknown-unknown
```

### WSLg note

Under WSLg the Mesa D3D12 GL path can deadlock on a black window. Running with
`LIBGL_ALWAYS_SOFTWARE=1` works. Native `game-client` also caps rendering to
~60 FPS to keep software GL from busy-spinning the CPU.
