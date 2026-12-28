//! Safe, persistent background World Pre-Generator engine.
//! Supports Overworld/Nether/End, custom center X/Z, radius blocks, chunk-rate limiting,
//! pause/resume with persistent progress (`pocket-pregen.json`), live chunks/sec + ETA + disk MB,
//! and automatic thermal (>42C) or player-join pause/resume guards.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const PREGEN_STATE_FILE: &str = "pocket-pregen.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PregenParams {
    #[serde(default = "default_dimension")]
    pub dimension: String,
    #[serde(default)]
    pub center_x: i32,
    #[serde(default)]
    pub center_z: i32,
    #[serde(default = "default_radius")]
    pub radius_blocks: i32,
    #[serde(default = "default_rate")]
    pub rate_chunks_per_sec: u32,
    #[serde(default = "default_true")]
    pub auto_pause_temp_enabled: bool,
    #[serde(default = "default_temp_c")]
    pub auto_pause_temp_c: f32,
    #[serde(default = "default_true")]
    pub auto_pause_players: bool,
}

fn default_dimension() -> String {
    "overworld".to_string()
}
fn default_radius() -> i32 {
    1000
}
fn default_rate() -> u32 {
    8
}
fn default_true() -> bool {
    true
}
fn default_temp_c() -> f32 {
    42.0
}

impl Default for PregenParams {
    fn default() -> Self {
        Self {
            dimension: default_dimension(),
            center_x: 0,
            center_z: 0,
            radius_blocks: default_radius(),
            rate_chunks_per_sec: default_rate(),
            auto_pause_temp_enabled: true,
            auto_pause_temp_c: 42.0,
            auto_pause_players: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedPregenState {
    dimension: String,
    center_x: i32,
    center_z: i32,
    radius_blocks: i32,
    next_index: u64,
    total_chunks: u64,
    rate_chunks_per_sec: u32,
    completed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PregenStatus {
    pub running: bool,
    pub paused: bool,
    pub pause_reason: String,
    pub dimension: String,
    pub center_x: i32,
    pub center_z: i32,
    pub radius_blocks: i32,
    pub rate_chunks_per_sec: u32,
    pub done_chunks: u64,
    pub total_chunks: u64,
    pub percent: f32,
    pub chunks_per_sec: f32,
    pub eta_secs: u64,
    pub world_size_mb: u64,
    pub can_resume: bool,
    pub auto_pause_temp_enabled: bool,
    pub auto_pause_temp_c: f32,
    pub auto_pause_players: bool,
}

pub struct PregenController {
    running: AtomicBool,
    manual_paused: AtomicBool,
    thermal_paused: AtomicBool,
    players_paused: AtomicBool,
    cancel: AtomicBool,
    params: Mutex<PregenParams>,
    done_chunks: AtomicU64,
    total_chunks: AtomicU64,
    current_rate_x100: AtomicU32,
    world_size_mb: AtomicU64,
    last_temp_x10: AtomicU32,
    last_online_players: AtomicU32,
    notify: Notify,
}

impl Default for PregenController {
    fn default() -> Self {
        let mut params = PregenParams::default();
        let mut done = 0u64;
        let mut total = 0u64;
        if let Some(saved) = load_state()
            && !saved.completed
            && saved.total_chunks > 0
            && saved.next_index < saved.total_chunks
        {
            params.dimension = saved.dimension;
            params.center_x = saved.center_x;
            params.center_z = saved.center_z;
            params.radius_blocks = saved.radius_blocks;
            params.rate_chunks_per_sec = saved.rate_chunks_per_sec.clamp(1, 120);
            done = saved.next_index;
            total = saved.total_chunks;
        }
        Self {
            running: AtomicBool::new(false),
            manual_paused: AtomicBool::new(false),
            thermal_paused: AtomicBool::new(false),
            players_paused: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            params: Mutex::new(params),
            done_chunks: AtomicU64::new(done),
            total_chunks: AtomicU64::new(total),
            current_rate_x100: AtomicU32::new(0),
            world_size_mb: AtomicU64::new(compute_world_size_mb("world")),
            last_temp_x10: AtomicU32::new(0),
            last_online_players: AtomicU32::new(0),
            notify: Notify::new(),
        }
    }
}

impl PregenController {
    fn is_paused_any(&self) -> bool {
        self.manual_paused.load(Ordering::Relaxed)
            || self.thermal_paused.load(Ordering::Relaxed)
            || self.players_paused.load(Ordering::Relaxed)
    }

    fn pause_reason(&self) -> String {
        if self.manual_paused.load(Ordering::Relaxed) {
            "manual".to_string()
        } else if self.thermal_paused.load(Ordering::Relaxed) {
            "thermal".to_string()
        } else if self.players_paused.load(Ordering::Relaxed) {
            "players".to_string()
        } else {
            String::new()
        }
    }

    pub fn status(&self) -> PregenStatus {
        let done = self.done_chunks.load(Ordering::Relaxed);
        let total = self.total_chunks.load(Ordering::Relaxed);
        let percent = if total == 0 {
            0.0
        } else {
            ((done as f64 / total as f64) * 100.0).min(100.0) as f32
        };
        let cps = self.current_rate_x100.load(Ordering::Relaxed) as f32 / 100.0;
        let running = self.running.load(Ordering::Relaxed);
        let eta_secs = if running && cps > 0.05 && done < total {
            ((total - done) as f32 / cps) as u64
        } else {
            0
        };
        let params = self
            .params
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        PregenStatus {
            running,
            paused: running && self.is_paused_any(),
            pause_reason: if running {
                self.pause_reason()
            } else {
                String::new()
            },
            dimension: params.dimension,
            center_x: params.center_x,
            center_z: params.center_z,
            radius_blocks: params.radius_blocks,
            rate_chunks_per_sec: params.rate_chunks_per_sec,
            done_chunks: done,
            total_chunks: total,
            percent,
            chunks_per_sec: cps,
            eta_secs,
            world_size_mb: self.world_size_mb.load(Ordering::Relaxed),
            can_resume: !running && total > 0 && done < total,
            auto_pause_temp_enabled: params.auto_pause_temp_enabled,
            auto_pause_temp_c: params.auto_pause_temp_c,
            auto_pause_players: params.auto_pause_players,
        }
    }

    pub fn set_paused(&self, paused: bool) {
        self.manual_paused.store(paused, Ordering::SeqCst);
        if !paused {
            self.notify.notify_waiters();
        }
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.manual_paused.store(false, Ordering::SeqCst);
        self.thermal_paused.store(false, Ordering::SeqCst);
        self.players_paused.store(false, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn update_telemetry(&self, temp_c: f32, online_players: u32) {
        self.last_temp_x10
            .store((temp_c.max(0.0) * 10.0) as u32, Ordering::Relaxed);
        self.last_online_players
            .store(online_players, Ordering::Relaxed);
        let params = self
            .params
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        if params.auto_pause_temp_enabled {
            let currently = self.thermal_paused.load(Ordering::Relaxed);
            if temp_c >= params.auto_pause_temp_c {
                if !currently {
                    tracing::warn!(
                        "[Pocket] Pre-gen auto-paused (battery temp {temp_c:.1}C >= {:.1}C)",
                        params.auto_pause_temp_c
                    );
                }
                self.thermal_paused.store(true, Ordering::SeqCst);
            } else if currently && temp_c <= (params.auto_pause_temp_c - 3.0) {
                tracing::info!("[Pocket] Pre-gen thermal pause cleared ({temp_c:.1}C)");
                self.thermal_paused.store(false, Ordering::SeqCst);
                self.notify.notify_waiters();
            }
        } else {
            self.thermal_paused.store(false, Ordering::SeqCst);
        }

        if params.auto_pause_players {
            let currently = self.players_paused.load(Ordering::Relaxed);
            if online_players > 0 {
                if !currently {
                    tracing::info!(
                        "[Pocket] Pre-gen auto-paused ({online_players} player(s) online)"
                    );
                }
                self.players_paused.store(true, Ordering::SeqCst);
            } else if currently {
                tracing::info!("[Pocket] Pre-gen player pause cleared (server idle)");
                self.players_paused.store(false, Ordering::SeqCst);
                self.notify.notify_waiters();
            }
        } else {
            self.players_paused.store(false, Ordering::SeqCst);
        }
    }

    pub fn update_rate(&self, rate: u32) {
        let mut p = self
            .params
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        p.rate_chunks_per_sec = rate.clamp(1, 120);
    }

    pub fn start_world_pregen(
        self: &Arc<Self>,
        world: Arc<crate::world::World>,
        world_dir: String,
        mut params: PregenParams,
        resume: bool,
    ) -> Result<PregenStatus, String> {
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            if resume && self.manual_paused.load(Ordering::Relaxed) {
                self.set_paused(false);
                return Ok(self.status());
            }
            return Err("pre-generation is already running".to_string());
        }

        params.radius_blocks = params.radius_blocks.clamp(64, 8192);
        params.rate_chunks_per_sec = params.rate_chunks_per_sec.clamp(1, 120);
        params.dimension = normalize_dimension(&params.dimension);

        let chunk_radius = (params.radius_blocks + 15) / 16;
        let center_cx = params.center_x.div_euclid(16);
        let center_cz = params.center_z.div_euclid(16);
        let side = (chunk_radius * 2 + 1) as u64;
        let total = side * side;

        let start_index = if resume
            && let Some(saved) = load_state()
            && !saved.completed
            && saved.dimension == params.dimension
            && saved.center_x == params.center_x
            && saved.center_z == params.center_z
            && saved.radius_blocks == params.radius_blocks
            && saved.total_chunks == total
            && saved.next_index < total
        {
            saved.next_index
        } else {
            0
        };

        *self
            .params
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = params.clone();
        self.done_chunks.store(start_index, Ordering::SeqCst);
        self.total_chunks.store(total, Ordering::SeqCst);
        self.manual_paused.store(false, Ordering::SeqCst);
        self.cancel.store(false, Ordering::SeqCst);
        self.current_rate_x100.store(0, Ordering::Relaxed);
        self.world_size_mb
            .store(compute_world_size_mb(&world_dir), Ordering::Relaxed);

        let ctl = Arc::clone(self);
        tokio::spawn(async move {
            tracing::info!(
                "[Pocket] Pre-gen {} center=({}, {}) ±{} ({} chunks, start_idx={}, rate={} ch/s)",
                params.dimension,
                params.center_x,
                params.center_z,
                params.radius_blocks,
                total,
                start_index,
                params.rate_chunks_per_sec
            );
            let mut idx = start_index;
            let mut window_start = Instant::now();
            let mut window_done = 0u64;
            let mut last_save = Instant::now();
            let mut last_disk_check = Instant::now();
            let mut completed = true;

            while idx < total {
                if ctl.cancel.load(Ordering::Relaxed) {
                    completed = false;
                    tracing::info!("[Pocket] Pre-gen paused/stopped at {idx}/{total} chunks.");
                    break;
                }
                while ctl.is_paused_any() {
                    ctl.current_rate_x100.store(0, Ordering::Relaxed);
                    save_state(&PersistedPregenState {
                        dimension: params.dimension.clone(),
                        center_x: params.center_x,
                        center_z: params.center_z,
                        radius_blocks: params.radius_blocks,
                        next_index: idx,
                        total_chunks: total,
                        rate_chunks_per_sec: params.rate_chunks_per_sec,
                        completed: false,
                    });
                    if ctl.cancel.load(Ordering::Relaxed) {
                        completed = false;
                        break;
                    }
                    tokio::select! {
                        () = ctl.notify.notified() => {}
                        () = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
                if !completed {
                    break;
                }

                let rel_z = (idx / side) as i32 - chunk_radius;
                let rel_x = (idx % side) as i32 - chunk_radius;
                let pos = pumpkin_util::math::vector2::Vector2::new(
                    center_cx + rel_x,
                    center_cz + rel_z,
                );
                let step_start = Instant::now();
                world.level.get_or_fetch_chunk(pos, |_| ()).await;
                idx += 1;
                window_done += 1;
                ctl.done_chunks.store(idx, Ordering::Relaxed);

                let rate = ctl
                    .params
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .rate_chunks_per_sec
                    .clamp(1, 120);
                let target_step = Duration::from_micros(1_000_000 / u64::from(rate));
                let elapsed_step = step_start.elapsed();
                if elapsed_step < target_step {
                    tokio::time::sleep(target_step - elapsed_step).await;
                } else if idx % 4 == 0 {
                    tokio::task::yield_now().await;
                }

                let win_elapsed = window_start.elapsed().as_secs_f32();
                if win_elapsed >= 1.0 {
                    let cps = window_done as f32 / win_elapsed;
                    ctl.current_rate_x100
                        .store((cps * 100.0) as u32, Ordering::Relaxed);
                    window_start = Instant::now();
                    window_done = 0;
                }
                if last_save.elapsed() >= Duration::from_secs(5) {
                    save_state(&PersistedPregenState {
                        dimension: params.dimension.clone(),
                        center_x: params.center_x,
                        center_z: params.center_z,
                        radius_blocks: params.radius_blocks,
                        next_index: idx,
                        total_chunks: total,
                        rate_chunks_per_sec: rate,
                        completed: false,
                    });
                    last_save = Instant::now();
                }
                if last_disk_check.elapsed() >= Duration::from_secs(8) {
                    ctl.world_size_mb
                        .store(compute_world_size_mb(&world_dir), Ordering::Relaxed);
                    last_disk_check = Instant::now();
                }
            }

            let _ = world.save().await;
            save_state(&PersistedPregenState {
                dimension: params.dimension.clone(),
                center_x: params.center_x,
                center_z: params.center_z,
                radius_blocks: params.radius_blocks,
                next_index: idx,
                total_chunks: total,
                rate_chunks_per_sec: params.rate_chunks_per_sec,
                completed: completed && idx >= total,
            });
            ctl.world_size_mb
                .store(compute_world_size_mb(&world_dir), Ordering::Relaxed);
            ctl.current_rate_x100.store(0, Ordering::Relaxed);
            ctl.running.store(false, Ordering::SeqCst);
            tracing::info!(
                "[Pocket] Pre-gen ended ({idx}/{total} chunks, completed={completed})."
            );
        });

        Ok(self.status())
    }
}

pub fn normalize_dimension(dim: &str) -> String {
    match dim.trim().to_ascii_lowercase().as_str() {
        "nether" | "the_nether" | "minecraft:the_nether" => "nether".to_string(),
        "end" | "the_end" | "minecraft:the_end" => "end".to_string(),
        _ => "overworld".to_string(),
    }
}

fn load_state() -> Option<PersistedPregenState> {
    fs::read_to_string(PREGEN_STATE_FILE)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn save_state(state: &PersistedPregenState) {
    if let Ok(json) = serde_json::to_string_pretty(state) {
        let _ = fs::write(PREGEN_STATE_FILE, json);
    }
}

fn compute_world_size_mb(dir: &str) -> u64 {
    fn dir_bytes(p: &Path, depth: u32) -> u64 {
        if depth > 6 {
            return 0;
        }
        let Ok(rd) = fs::read_dir(p) else {
            return 0;
        };
        let mut total = 0u64;
        for entry in rd.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_file() {
                total += meta.len();
            } else if meta.is_dir() {
                total += dir_bytes(&entry.path(), depth + 1);
            }
        }
        total
    }
    dir_bytes(Path::new(dir), 0) / (1024 * 1024)
}
