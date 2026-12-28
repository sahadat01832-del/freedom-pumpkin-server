//! Hot-reloadable Native Event Runtime (JSON DSL in `events/*.json`).
//! Zero restart, zero WASM overhead — designed for 32-bit `armeabi-v7a` AND 64-bit `arm64-v8a`.
//! v0.3.2: Strict manual control! Events default OFF (`events_enabled = false`),
//! `auto_start = false`, and built-in `zombie_horde.json` uses `"trigger": "manual"`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventWave {
    pub entity: String,
    #[serde(default = "default_count")]
    pub count: u32,
    #[serde(default)]
    pub custom_name: Option<String>,
    #[serde(default)]
    pub health: Option<f32>,
    #[serde(default)]
    pub speed: Option<f32>,
    #[serde(default)]
    pub damage: Option<f32>,
    #[serde(default)]
    pub helmet: Option<String>,
    #[serde(default)]
    pub chestplate: Option<String>,
    #[serde(default)]
    pub leggings: Option<String>,
    #[serde(default)]
    pub boots: Option<String>,
    #[serde(default)]
    pub weapon: Option<String>,
    #[serde(default = "default_radius")]
    pub spawn_radius: f64,
}

fn default_count() -> u32 {
    5
}
fn default_radius() -> f64 {
    12.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KillReward {
    #[serde(default)]
    pub xp: u32,
    #[serde(default)]
    pub points: u32,
    #[serde(default)]
    pub items: Vec<LootItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LootItem {
    pub item: String,
    #[serde(default = "default_one")]
    pub count: u32,
    #[serde(default = "default_chance")]
    pub chance: f32,
}

fn default_one() -> u32 {
    1
}
fn default_chance() -> f32 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventDefinition {
    pub id: String,
    pub name: String,
    /// `"manual"`, `"night"`, or `"interval"`
    #[serde(default = "default_trigger")]
    pub trigger: String,
    /// Explicit per-event opt-in required for automatic triggering (default `false`).
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default)]
    pub interval_secs: u64,
    #[serde(default = "default_duration")]
    pub duration_secs: u64,
    #[serde(default)]
    pub announcement: Option<String>,
    #[serde(default)]
    pub boss_bar_title: Option<String>,
    #[serde(default)]
    pub tournament_pvp: bool,
    #[serde(default)]
    pub waves: Vec<EventWave>,
    #[serde(default)]
    pub kill_reward: Option<KillReward>,
    #[serde(default)]
    pub loot_table: Vec<LootItem>,
}

fn default_trigger() -> String {
    "manual".to_string()
}
fn default_duration() -> u64 {
    180
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveEventState {
    pub id: String,
    pub name: String,
    pub started_at_secs: u64,
    pub ends_at_secs: u64,
    pub paused: bool,
    pub boss_bar_title: Option<String>,
    pub kills: HashMap<String, u32>,
    pub points: HashMap<String, u32>,
}

pub struct EventRuntime {
    events_dir: String,
    definitions: Mutex<HashMap<String, EventDefinition>>,
    active: Mutex<HashMap<String, ActiveEventState>>,
    pending_wave_triggers: Mutex<Vec<EventWave>>,
}

impl EventRuntime {
    pub fn new(events_dir: impl Into<String>) -> Self {
        let dir = events_dir.into();
        let rt = Self {
            events_dir: dir,
            definitions: Mutex::new(HashMap::new()),
            active: Mutex::new(HashMap::new()),
            pending_wave_triggers: Mutex::new(Vec::new()),
        };
        rt.ensure_sample_event();
        rt.reload_from_disk();
        rt
    }

    pub fn ensure_sample_event(&self) {
        let dir = Path::new(&self.events_dir);
        let _ = fs::create_dir_all(dir);
        let sample = dir.join("zombie_horde.json");
        if sample.exists() {
            // Migrate legacy v0.3.0/v0.3.1 built-in night auto-trigger to manual safely.
            if let Ok(text) = fs::read_to_string(&sample)
                && let Ok(mut def) = serde_json::from_str::<EventDefinition>(&text)
                && def.id == "zombie_horde"
                && def.trigger == "night"
                && !def.auto_start
            {
                def.trigger = "manual".into();
                def.auto_start = false;
                if let Ok(json) = serde_json::to_string_pretty(&def) {
                    let _ = fs::write(&sample, json);
                }
            }
            return;
        }
        let horde = EventDefinition {
            id: "zombie_horde".into(),
            name: "Zombie Horde Night".into(),
            trigger: "manual".into(),
            auto_start: false,
            interval_secs: 0,
            duration_secs: 240,
            announcement: Some("§c§lZombie Horde has begun! Survive for rare loot!".into()),
            boss_bar_title: Some("Zombie Horde".into()),
            tournament_pvp: false,
            waves: vec![EventWave {
                entity: "zombie".into(),
                count: 6,
                custom_name: Some("Horde Walker".into()),
                health: Some(30.0),
                speed: Some(0.28),
                damage: Some(5.0),
                helmet: Some("iron_helmet".into()),
                chestplate: Some("leather_chestplate".into()),
                leggings: None,
                boots: None,
                weapon: Some("iron_sword".into()),
                spawn_radius: 14.0,
            }],
            kill_reward: Some(KillReward {
                xp: 25,
                points: 10,
                items: vec![LootItem {
                    item: "emerald".into(),
                    count: 1,
                    chance: 0.35,
                }],
            }),
            loot_table: vec![LootItem {
                item: "golden_apple".into(),
                count: 1,
                chance: 0.15,
            }],
        };
        if let Ok(json) = serde_json::to_string_pretty(&horde) {
            let _ = fs::write(sample, json);
        }
    }

    pub fn reload_from_disk(&self) -> usize {
        let dir = Path::new(&self.events_dir);
        let _ = fs::create_dir_all(dir);
        let mut defs = self
            .definitions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        defs.clear();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().is_some_and(|e| e == "json")
                    && let Ok(text) = fs::read_to_string(&p)
                    && let Ok(def) = serde_json::from_str::<EventDefinition>(&text)
                {
                    defs.insert(def.id.clone(), def);
                }
            }
        }
        defs.len()
    }

    pub fn upsert_event(&self, def: EventDefinition, start_now: bool) -> Result<(), String> {
        let dir = Path::new(&self.events_dir);
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let safe_id: String = def
            .id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if safe_id.is_empty() {
            return Err("event id must contain alphanumeric characters".into());
        }
        let path = dir.join(format!("{safe_id}.json"));
        let json = serde_json::to_string_pretty(&def).map_err(|e| e.to_string())?;
        fs::write(&path, json).map_err(|e| e.to_string())?;
        let id = def.id.clone();
        self.definitions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone(), def);
        if start_now {
            self.start_event(&id)?;
        }
        Ok(())
    }

    pub fn set_auto_start(&self, id: &str, auto_start: bool) -> Result<EventDefinition, String> {
        let mut def = self
            .definitions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
            .ok_or_else(|| format!("event '{id}' not found"))?;
        def.auto_start = auto_start;
        if auto_start && def.trigger == "manual" {
            def.trigger = "night".into();
        } else if !auto_start && def.trigger != "manual" {
            def.trigger = "manual".into();
        }
        self.upsert_event(def.clone(), false)?;
        Ok(def)
    }

    pub fn start_event(&self, id: &str) -> Result<EventDefinition, String> {
        let def = self
            .definitions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
            .ok_or_else(|| format!("event '{id}' not found"))?;
        let now = now_secs();
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                def.id.clone(),
                ActiveEventState {
                    id: def.id.clone(),
                    name: def.name.clone(),
                    started_at_secs: now,
                    ends_at_secs: now + def.duration_secs.max(10),
                    paused: false,
                    boss_bar_title: def.boss_bar_title.clone(),
                    kills: HashMap::new(),
                    points: HashMap::new(),
                },
            );
        self.pending_wave_triggers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(def.waves.clone());
        Ok(def)
    }

    pub fn stop_event(&self, id: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id)
            .is_some()
    }

    pub fn stop_all_events(&self) -> Vec<String> {
        let stopped: Vec<String> = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(k, _)| k)
            .collect();
        self.pending_wave_triggers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        stopped
    }

    pub fn set_paused(&self, id: &str, paused: bool) -> bool {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(st) = active.get_mut(id) {
            st.paused = paused;
            true
        } else {
            false
        }
    }

    pub fn enqueue_wave(&self, wave: EventWave) {
        self.pending_wave_triggers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(wave);
    }

    pub fn drain_pending_waves(&self) -> Vec<EventWave> {
        let mut q = self
            .pending_wave_triggers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *q)
    }

    pub fn record_kill(&self, killer: &str, points_bonus: u32) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for st in active.values_mut() {
            if st.paused {
                continue;
            }
            *st.kills.entry(killer.to_string()).or_insert(0) += 1;
            *st.points.entry(killer.to_string()).or_insert(0) += points_bonus.max(1);
        }
    }

    pub fn expire_finished(&self) -> Vec<String> {
        let now = now_secs();
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired: Vec<String> = active
            .iter()
            .filter(|(_, s)| !s.paused && now >= s.ends_at_secs)
            .map(|(k, _)| k.clone())
            .collect();
        for id in &expired {
            active.remove(id);
        }
        expired
    }

    pub fn list_definitions(&self) -> Vec<EventDefinition> {
        let mut defs: Vec<EventDefinition> = self
            .definitions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        defs.sort_by(|a, b| a.id.cmp(&b.id));
        defs
    }

    pub fn list_active(&self) -> Vec<ActiveEventState> {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    pub fn leaderboard(&self, id: &str) -> Vec<(String, u32, u32)> {
        let active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(st) = active.get(id) else {
            return Vec::new();
        };
        let mut rows: Vec<(String, u32, u32)> = st
            .kills
            .iter()
            .map(|(name, &k)| (name.clone(), k, *st.points.get(name).unwrap_or(&0)))
            .collect();
        rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
        rows
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
