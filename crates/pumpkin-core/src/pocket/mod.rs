//! PumpkinPocket v0.3.0 native runtime integrated inside `pumpkin-core`.
//! Provides manual performance config, Anti-Xray, zero-friction PIN & owner protection,
//! lightweight SMP helpers, hot-reloadable JSON event runtime, and ±1000 chunk pre-gen.

pub mod anti_xray;
pub mod commands;
pub mod config;
pub mod events;
pub mod features;
pub mod model3d;
pub mod multiversion;
pub mod npc_agent;
pub mod npc_hook;
pub mod pregen;
pub mod pvp_arena;
pub mod security;
pub mod skin;
pub mod sky_portal;
pub mod smp;
pub mod voice;

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, RwLock};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use self::config::PocketConfig;
use self::events::EventRuntime;
use self::features::FeatureRuntime;
use self::model3d::ModelStore;
use self::pregen::PregenController;
use self::pvp_arena::PvpArenaManager;
use self::security::SecurityManager;
use self::skin::SkinStore;
use self::sky_portal::SkyPortalManager;
use self::smp::SmpManager;

const CONFIG_PATH: &str = "pumpkinpocket.json";

pub struct PocketRuntime {
    pub config: RwLock<PocketConfig>,
    pub security: SecurityManager,
    pub skins: SkinStore,
    pub models: ModelStore,
    pub sky_portal: SkyPortalManager,
    pub pvp_arena: PvpArenaManager,
    pub smp: SmpManager,
    pub events: EventRuntime,
    pub features: FeatureRuntime,
    pub pregen: Arc<PregenController>,
    /// Tracks smoothed tick duration in microseconds for real MSPT/TPS reporting.
    last_tick_us: AtomicU64,
    /// Tracks lowest online player Y so deep sections cull when players are on the surface.
    lowest_player_y: AtomicI32,
}

pub static POCKET: LazyLock<PocketRuntime> = LazyLock::new(PocketRuntime::init);

impl PocketRuntime {
    fn init() -> Self {
        let cfg = PocketConfig::load_or_create(&PathBuf::from(CONFIG_PATH));
        let events_dir = cfg.events_dir.clone();
        let features_dir = cfg.features_dir.clone();
        Self {
            config: RwLock::new(cfg),
            security: SecurityManager::load("pocket-pins.json"),
            skins: SkinStore::load("data/player_skins.json"),
            models: ModelStore::load(
                "data/models_db.json",
                "data/models_fallback.json",
                "data/models_fallback_skins.json",
            ),
            sky_portal: SkyPortalManager::load(
                "data/sky_portal.json",
                "data/sky_portal_visited.json",
            ),
            pvp_arena: PvpArenaManager::load(),
            smp: SmpManager::load("pocket-homes.json", "pocket-claims.json"),
            events: EventRuntime::new(events_dir),
            features: FeatureRuntime::new(features_dir),
            pregen: Arc::new(PregenController::default()),
            last_tick_us: AtomicU64::new(5_000),
            lowest_player_y: AtomicI32::new(64),
        }
    }

    pub fn set_lowest_player_y(&self, y: i32) {
        self.lowest_player_y.store(y, Ordering::Relaxed);
    }

    pub fn lowest_player_y(&self) -> f64 {
        f64::from(self.lowest_player_y.load(Ordering::Relaxed))
    }

    pub fn cfg(&self) -> PocketConfig {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn reload_config(&self) -> PocketConfig {
        let cfg = PocketConfig::load_or_create(&PathBuf::from(CONFIG_PATH));
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg.clone();
        self.events.reload_from_disk();
        self.features.reload_all();
        self.sky_portal.reload();
        self.models.reload();
        cfg
    }

    pub fn update_config(&self, cfg: PocketConfig) -> Result<(), String> {
        cfg.save(&PathBuf::from(CONFIG_PATH))?;
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg;
        Ok(())
    }

    pub fn record_tick_duration_us(&self, us: u64) {
        let prev = self.last_tick_us.load(Ordering::Relaxed);
        let ema = (prev * 7 + us) / 8;
        self.last_tick_us.store(ema, Ordering::Relaxed);
    }

    pub fn current_mspt(&self) -> f32 {
        self.last_tick_us.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn current_tps(&self) -> f32 {
        let mspt = self.current_mspt();
        if mspt <= 50.0 {
            20.0
        } else {
            (1000.0 / mspt).clamp(0.1, 20.0)
        }
    }
}

/// Reads current process RSS in MB from `/proc/self/statm` on Linux/Android.
pub fn read_self_rss_mb() -> u64 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            let pages: u64 = statm
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            return (pages * 4096) / (1024 * 1024);
        }
    }
    0
}

/// Reads system `MemAvailable` in MB from `/proc/meminfo` on Linux/Android.
pub fn read_system_mem_available_mb() -> u64 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
            for line in meminfo.lines() {
                if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    let kb: u64 = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    return kb / 1024;
                }
            }
        }
    }
    0
}
