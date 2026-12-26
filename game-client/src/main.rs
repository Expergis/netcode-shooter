//! `game-client` macroquad entry point.

mod interpolation;
mod prediction;

use std::io::ErrorKind;
use std::net::UdpSocket;
use std::time::{SystemTime, UNIX_EPOCH};

use game_common::StateSnapshot;
use interpolation::InterpolationBuffer;
use macroquad::prelude::*;
use prediction::PredictionEngine;

const SERVER_ADDR: &str = "127.0.0.1:4000";

const ARENA_HALF_SIZE: f32 = 10.0; // must match game-server/src/ticker.rs
const PLAYER_RADIUS: f32 = 0.4; // must match game-server/src/rewind.rs
const WORLD_SCALE: f32 = 30.0; // world units -> pixels

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn world_to_screen(world: Vec2) -> Vec2 {
    let center = vec2(screen_width() / 2.0, screen_height() / 2.0);
    vec2(center.x + world.x * WORLD_SCALE, center.y - world.y * WORLD_SCALE)
}

struct GameClient {
    socket: UdpSocket,
    predictor: PredictionEngine,
    interpolator: InterpolationBuffer,
    local_health: u8,
    last_snapshot_ts: Option<u64>,
}

impl GameClient {
    fn new() -> anyhow::Result<Self> {
        // Ephemeral port so multiple clients can run on the same machine.
        let bind_addr = "127.0.0.1:0";
        let socket = UdpSocket::bind(bind_addr)?;
        socket.set_nonblocking(true)?;
        socket.connect(SERVER_ADDR)?;

        Ok(Self {
            socket,
            predictor: PredictionEngine::new(),
            interpolator: InterpolationBuffer::new(),
            local_health: 100,
            last_snapshot_ts: None,
        })
    }

    fn update(&mut self) {
        // ── 1. Sample WASD movement and mouse aim ──────────────────────────
        let dt = get_frame_time().min(0.1);

        let mut movement = Vec2::ZERO;
        if is_key_down(KeyCode::W) {
            movement.y += 1.0;
        }
        if is_key_down(KeyCode::S) {
            movement.y -= 1.0;
        }
        if is_key_down(KeyCode::D) {
            movement.x += 1.0;
        }
        if is_key_down(KeyCode::A) {
            movement.x -= 1.0;
        }

        let (mouse_x, mouse_y) = mouse_position();
        let local_screen = world_to_screen(self.predictor.predicted_position);
        let dx = mouse_x - local_screen.x;
        let dy = local_screen.y - mouse_y; // world Y points up, screen Y points down
        let aim_angle = dy.atan2(dx);

        let fire = is_mouse_button_pressed(MouseButton::Left);

        // ── 2. Predict locally and send InputPacket over UDP ───────────────
        let packet = self.predictor.apply_input(movement, fire, aim_angle, dt);

        match bincode::serialize(&packet) {
            Ok(encoded) => {
                if let Err(e) = self.socket.send(&encoded) {
                    if e.kind() != ErrorKind::WouldBlock {
                        tracing::warn!("failed to send input packet: {e}");
                    }
                }
            }
            Err(e) => tracing::error!("failed to serialize input packet: {e}"),
        }

        // ── 3 & 4. Drain snapshots, reconcile, and push to interpolation ───
        let mut buf = [0u8; 4096];
        for _ in 0..256 {
            match self.socket.recv(&mut buf) {
                Ok(len) => {
                    let snapshot: StateSnapshot = match bincode::deserialize(&buf[..len]) {
                        Ok(snapshot) => snapshot,
                        Err(e) => {
                            tracing::warn!("dropping malformed snapshot: {e}");
                            continue;
                        }
                    };

                    // Ignore duplicate/out-of-order snapshots for reconciliation too.
                    if self
                        .last_snapshot_ts
                        .is_some_and(|last| snapshot.timestamp_ms <= last)
                    {
                        continue;
                    }
                    self.last_snapshot_ts = Some(snapshot.timestamp_ms);

                    self.predictor.reconcile(&snapshot);

                    if let Some(local_id) = self.predictor.local_id {
                        if let Some(entity) = snapshot.find_entity(local_id) {
                            self.local_health = entity.health;
                        }
                    }

                    self.interpolator.push_snapshot(&snapshot);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => {
                    tracing::warn!("recv failed: {e}");
                    break;
                }
            }
        }
    }

    fn draw(&self) {
        clear_background(Color::from_rgba(18, 18, 26, 255));

        // Arena boundary
        let center = vec2(screen_width() / 2.0, screen_height() / 2.0);
        let half_px = ARENA_HALF_SIZE * WORLD_SCALE;
        draw_rectangle_lines(
            center.x - half_px,
            center.y - half_px,
            half_px * 2.0,
            half_px * 2.0,
            4.0,
            Color::from_rgba(80, 80, 110, 255),
        );

        // Remote entities (RED), interpolated 100 ms in the past.
        let now_ms = unix_time_ms();
        for (id, world_pos) in self.interpolator.interpolated_positions(now_ms) {
            if Some(id) == self.predictor.local_id {
                continue;
            }
            let screen_pos = world_to_screen(world_pos);
            draw_circle(
                screen_pos.x,
                screen_pos.y,
                PLAYER_RADIUS * WORLD_SCALE,
                RED,
            );
        }

        // Local player (GREEN), drawn at predicted position.
        let local = world_to_screen(self.predictor.predicted_position);
        draw_circle(local.x, local.y, PLAYER_RADIUS * WORLD_SCALE, GREEN);

        // Aim indicator toward the mouse cursor.
        let (mouse_x, mouse_y) = mouse_position();
        draw_line(
            local.x,
            local.y,
            mouse_x,
            mouse_y,
            2.0,
            Color::from_rgba(120, 230, 120, 150),
        );

        // HUD
        draw_text(
            "WASD: move   Mouse: aim   LMB: fire   ESC: quit",
            16.0,
            24.0,
            20.0,
            WHITE,
        );
        let status = match self.predictor.local_id {
            Some(id) => format!("Player ID: {id}   HP: {}", self.local_health),
            None => "Connecting...".to_owned(),
        };
        draw_text(&status, 16.0, 48.0, 20.0, WHITE);

        if self.local_health == 0 {
            draw_text("ELIMINATED", 16.0, 72.0, 24.0, RED);
        }
    }
}

fn window_config() -> Conf {
    Conf {
        window_title: "netcode-shooter".to_owned(),
        window_width: 900,
        window_height: 700,
        ..Default::default()
    }
}

#[macroquad::main(window_config)]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_target(false)
        .compact()
        .try_init();

    let mut client = match GameClient::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Failed to initialize client: {e}");
            return;
        }
    };

    loop {
        if is_key_pressed(KeyCode::Escape) {
            break;
        }

        client.update();
        client.draw();

        next_frame().await;
    }
}
