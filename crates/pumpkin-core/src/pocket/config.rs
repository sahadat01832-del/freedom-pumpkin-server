//! Hot-reloadable PumpkinPocket v0.3.2 runtime configuration (`pumpkinpocket.json`).
//! Kept separate from `pumpkin.toml` so upstream Pumpkin config compatibility stays spotless.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PocketConfig {
    // --- Native Java Multi-Version (ViaBackwards / ViaRewind) ---
    pub multiversion_enabled: bool,

    // --- Anti-Xray & Underground Load Reduction ---
    pub anti_xray_enabled: bool,
    /// Culled underground sections whose top Y <= this value become solid stone/deepslate
    /// when the player is at/above `anti_xray_player_surface_y`.
    pub anti_xray_section_cull_y: i32,
    pub anti_xray_player_surface_y: i32,

    // --- Performance Mode: "fixed" (manual lock) or "auto" (zero-restart dynamic scaling) ---
    pub perf_mode: String,
    pub auto_min_view_distance: u32,
    pub auto_max_view_distance: u32,
    pub auto_min_simulation_distance: u32,
    pub auto_max_simulation_distance: u32,
    pub auto_min_mob_cap: usize,
    pub auto_max_mob_cap: usize,

    // --- Active Performance Controls ---
    pub ear_enabled: bool,
    pub ear_activation_range: f64,
    pub mob_cap_per_player: usize,
    pub global_entity_cap: usize,
    pub world_border_radius: i32,

    // --- In-App World Pre-Generator Defaults ---
    pub pregen_dimension: String,
    pub pregen_center_x: i32,
    pub pregen_center_z: i32,
    pub pregen_radius: i32,
    pub pregen_rate_chunks_per_sec: u32,
    pub pregen_auto_pause_temp_enabled: bool,
    pub pregen_auto_pause_temp_c: f32,
    pub pregen_auto_pause_players: bool,

    // --- Zero-Friction Account Security ---
    pub owner_usernames: Vec<String>,
    pub owner_lan_only: bool,
    pub owner_require_approval: bool,
    pub owner_block_creative: bool,
    pub pin_max_failures: u32,
    pub pin_temp_ban_secs: u64,

    // --- Spawn & Lightweight Native SMP ---
    pub random_spawn_enabled: bool,
    pub random_spawn_radius: i32,
    pub smp_spawn_enabled: bool,
    pub smp_home_enabled: bool,
    pub smp_tpa_enabled: bool,
    pub smp_claim_enabled: bool,
    pub smp_claim_radius: i32,
    pub smp_chat_cooldown_ms: u64,

    // --- Hot-Reloadable Event Runtime (STRICT MANUAL DEFAULT: OFF) ---
    pub events_dir: String,
    pub events_enabled: bool,
    pub events_auto_trigger: bool,

    // --- Pure-Rust Rhai Agent Studio ---
    pub features_dir: String,
}

impl Default for PocketConfig {
    fn default() -> Self {
        Self {
            multiversion_enabled: true,

            anti_xray_enabled: true,
            anti_xray_section_cull_y: 16,
            anti_xray_player_surface_y: 48,

            perf_mode: "fixed".to_string(),
            auto_min_view_distance: 4,
            auto_max_view_distance: 8,
            auto_min_simulation_distance: 2,
            auto_max_simulation_distance: 6,
            auto_min_mob_cap: 6,
            auto_max_mob_cap: 16,

            ear_enabled: false,
            ear_activation_range: 32.0,
            mob_cap_per_player: 70,
            global_entity_cap: 800,
            world_border_radius: 2000,

            pregen_dimension: "overworld".to_string(),
            pregen_center_x: 0,
            pregen_center_z: 0,
            pregen_radius: 1000,
            pregen_rate_chunks_per_sec: 8,
            pregen_auto_pause_temp_enabled: true,
            pregen_auto_pause_temp_c: 42.0,
            pregen_auto_pause_players: true,

            owner_usernames: vec!["DON_GAMER".to_string()],
            owner_lan_only: false,
            owner_require_approval: true,
            owner_block_creative: true,
            pin_max_failures: 3,
            pin_temp_ban_secs: 600,

            random_spawn_enabled: true,
            random_spawn_radius: 1000,
            smp_spawn_enabled: true,
            smp_home_enabled: true,
            smp_tpa_enabled: true,
            smp_claim_enabled: true,
            smp_claim_radius: 16,
            smp_chat_cooldown_ms: 800,

            events_dir: "events".to_string(),
            events_enabled: false,
            events_auto_trigger: false,

            features_dir: "features".to_string(),
        }
    }
}

impl PocketConfig {
    pub fn load_or_create(path: &Path) -> Self {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(cfg) = serde_json::from_str::<Self>(&text) {
                return cfg;
            }
        }
        let cfg = Self::default();
        let _ = cfg.save(path);
        cfg
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, json).map_err(|e| e.to_string())
    }
}
