# 14/11/2026
Finally had the time to pick up this project again (my uni is stealing my soul), I also worked a little bit on this project the other day but I forgot to add it to the devlog. 

The other day I worked on the sequence.rs file, most of the time was spent trying to understand what the wrapping_sub function does. Also learned that variables that start with '_' supress unused variable compiler warning

Today I'm working on ring_buffer.rs, this struct is supposed to be a fixed size circular buffer that does not use heap memory. **Why avoid heap memory?** When allocating heap memory the kernel needs to look for free memory blocks and manage internal fragmentation, this introduces unpredicatble latency also known as **jitter**. 

Challenge of the day: understanding *MaybeUninit* and *unsafe* keyword

# 22/11/2026

Slow and steady wins the race. Only worked on the state rewind logic today, understanding **rewind_and_query** function declaration was harder than the logic. 

Learned about **traits** and **generic parameter bounds**.

# 29/11/2026
Not much time today, worked on math.rs. Understanding the math of the circle intersection was the hard path.

# 21/12/2026
Uni projects done, finally can work on this again.

Finished *protocol.rs* today. Most of it was small, just calling functions I made earlier.

Still need to think about: the shooter's own entity is in the snapshot, so the ray can hit the shooter at t = 0, and the ray length coming from the ticker needs to be the actual max range instead of a unit vector.

# 22/12/2026
Worked on `game-server/src/ticker.rs` today, the big one. Implemented the `ClientEntry` helpers, the 128 Hz loop with `tokio::time::interval`, `handle_datagram`, and all five steps of `tick_once`.

`run` was simple enough once I understood `interval.tick().await`. I set `MissedTickBehavior::Skip` so a slow tick doesn't cause a burst of catch-up ticks. In `handle_datagram` most of the work is defensive: deserialize with bincode, drop malformed packets, ignore NaN/inf, register unknown clients lazily, and check the sequence with `is_sequence_newer` before updating movement and fire intent. Learned that movement should be stored on the client entry and simulated at fixed `dt` instead of moving once per packet, otherwise speed depends on the client's packet rate.

`tick_once` was the tricky part: drain UDP, physics, hit registration, snapshot, broadcast. I had to use the **two-phase borrow pattern** for hit registration — collect fire events into a `Vec`, run rewind queries, then apply damage in a separate loop. Also had to sort entities by id before storing the snapshot because `find_entity` does a binary search, and HashMap order is random. Each client gets the snapshot with its own `last_processed_seq` so reconciliation works for multiple clients.

Challenge of the day: fighting the borrow checker in `tick_once` and understanding why we can't mutate health while iterating over clients and reading the ring buffer at the same time.

Still need to think about: snapshot is recorded after hit registration, so on loopback the shot timestamp might be newer than the newest snapshot and rewind returns `None` (shots miss). Also the arena size and spawn position need to match the client later.

# 26/12/2026

Need to pickup the pace, lets get this working before the end of the year.

Finished the client side today. Started with `prediction.rs`: increment the sequence, build the `InputPacket` with a Unix millisecond timestamp, integrate movement locally right away, and keep an `InputRecord` history. `reconcile` purges acknowledged inputs with `sequence_less_than_or_equal`, resets to the server's authoritative position, then replays the remaining unacknowledged inputs.

Hit a protocol gap while doing reconciliation: the snapshot didn't tell the client which entity it controlled, so `local_id` would stay `None` forever. Added `assigned_id: u32` to `StateSnapshot`, fill it per-client when broadcasting from the server (`0` for ring-buffer copies), and the client learns its ID from the first snapshot. Also a good reminder that changing a bincode struct changes the wire format.

Then implemented `interpolation.rs` and `main.rs`. The interpolation buffer keeps the last 32 snapshots, drops duplicate/out-of-order packets, renders 100 ms in the past, finds the bracketing snapshots and LERPs positions. `main.rs` now samples WASD + mouse aim, sends inputs, drains snapshots non-blocking, reconciles and draws local player green / remote players red. Also switched the client to an ephemeral port so two clients can run on one machine.

Challenge of the day: keeping client/server constants and coordinate systems in sync (screen Y goes down, world Y goes up) and fixing the local entity ID protocol gap.

Next: actually run server + clients together and test shooting/interpolation, and deal with the loopback shot timestamp/rewind issue from the ticker.

# 27/12/2026

Big phase: turned the loopback UDP demo into a deployable WebSocket game with a WASM client.

**Note on tooling:** I used AI coding tools (OpenCode with an AI assistant) for most of today's code — architecture scaffolding, protocol updates, server modules, client UI/networking code, tests, CI workflows and docs. I reviewed the changes, ran the test suite and smoke-tested the native client against the server myself.

Added `TransportChannel` in `netcode-core` (`try_send`/`poll_recv`/`link_stats` with `Reliability`) so the simulation never mentions WebSockets. `game-common` now carries `ClientMessage`/`ServerMessage` (welcome, snapshot, shot debug, telemetry, pong, link simulation) and `render_time_ms` in `InputPacket`.

Server split into `config`, `metrics`, `transport`, `room`, `rewind`, `ws`, `main`. Rooms tick at fixed 128 Hz with clamped accumulator catch-up, spawn 5 deterministic bots (linear/orbit/figure-8/dasher), and keep a 128-tick snapshot ring. `WsClientTransport` isolates per-session RTT split and Unreliable-only loss injection, with per-session and Prometheus counters. Shots are evaluated in both live and rewound worlds; `ShotDebug` reports both target positions and the HUD/ghost rendering shows which shots needed rewind. Added Origin checks, per-IP/room caps, 2 KiB frame limit, 200 msg/s and 20 shots/s limits, and idle disconnects with a client Reconnect button.

Client is now WASM-first: threaded `tungstenite` for native dev (with Origin header), smooth interpolation, prediction/reconciliation snap indicator, collapsible controls panel, touch controls, Fira Code HUD, and static metadata/favicon/OG assets. Added Dockerfile + GHCR ARM64 workflow and atomic symlink deploy workflow.

WASM boot fix: the first build mixed wasm-bindgen/web-sys with macroquad/miniquad, but miniquad needs raw `env` imports from `mq_js_bundle.js`. Removed wasm-bindgen/js-sys/web-sys/console_error_panic_hook from the client, vendored the macroquad 0.4.16/miniquad `mq_js_bundle.js` (patching a strict-mode bug in its unused `quad_net` plugin), added `web/netcode_js_plugin.js` for binary WebSocket, clipboard, page URL and external links, and replaced Trunk with `scripts/build-web.sh` (plain cargo wasm32 build + Binaryen `version_131` wasm-opt) plus a `load("game-client.wasm")` boot. Verified in headless Chromium: the client loads, joins a room over `ws://localhost:8128/ws`, and renders with no console errors.

Challenge of the day: keeping the client render timestamp, interpolation delay, simulated half-RTT and server input delay consistent so rewind depth matches what the player actually saw. Also had to drop an unused Tokio dependency from `netcode-core` because it doesn't build for `wasm32-unknown-unknown`.
