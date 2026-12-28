//! Native 3D `.glb` model assignment store (`data/models_db.json`) with automatic
//! paired 2D fallback skin mapping (`data/models_fallback.json` /
//! `data/models_fallback_skins.json`) so non-Freedom launchers always see a 2D skin.
//!
//! Runtime NPC/mannequin tag snapshot (`glb_<model_id>` scoreboard tags or custom-name
//! prefix) is published to `data/models_npcs.json` for the launcher's
//! `GET /api/features/models/list` endpoint.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::skin::SkinOverride;
use crate::server::Server;

/// Default `model_id -> paired 2D Mojang fallback username` mapping.
pub const DEFAULT_FALLBACKS: &[(&str, &str)] = &[
    ("chisa", "chisa"),
    ("zhongli", "zhongli"),
    ("2b", "2bskin"),
    ("purple_night_npc", "purplenight"),
    ("mortal_blade", "zhongli"),
    ("thermal_katana", "2bskin"),
];

static NPC_SCAN_TICK: AtomicU64 = AtomicU64::new(0);

/// Validates a model id (`1..=48` chars, ASCII alphanumeric plus `_`, `-`, `.`).
#[must_use]
pub fn is_valid_model_id(id: &str) -> bool {
    let id = id.trim();
    let len = id.len();
    (1..=48).contains(&len)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelAssignment {
    #[serde(default)]
    pub username: String,
    pub model_id: String,
    #[serde(default)]
    pub updated_at: u64,
}

pub struct ModelStore {
    path: String,
    fallback_path: String,
    fallback_skins_path: String,
    assignments: Mutex<HashMap<String, ModelAssignment>>,
    fallbacks: Mutex<HashMap<String, String>>,
    fallback_skins: Mutex<HashMap<String, SkinOverride>>,
    last_npc_json: Mutex<String>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn write_atomic(path: &str, json: &str) {
    let p = Path::new(path);
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = format!("{path}.tmp");
    if fs::write(&tmp, json).is_ok() && fs::rename(&tmp, path).is_ok() {
        return;
    }
    let _ = fs::remove_file(&tmp);
    let _ = fs::write(path, json);
}

fn load_assignments(path: &str) -> HashMap<String, ModelAssignment> {
    let Ok(raw) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return HashMap::new();
    };
    // Accept either `{ "<player>": { "username": "...", "model_id": "..." } }`
    // or the FreedomFeaturesHub shape `{ "<player>": { "model_id": "..." } }`
    // or `{ "players": { ... } }`.
    let map_val = val
        .get("players")
        .and_then(serde_json::Value::as_object)
        .or_else(|| val.as_object());
    let mut out = HashMap::new();
    if let Some(obj) = map_val {
        for (key, v) in obj {
            let model_id = v
                .get("model_id")
                .and_then(serde_json::Value::as_str)
                .or_else(|| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if !is_valid_model_id(&model_id) {
                continue;
            }
            let username = v
                .get("username")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(key)
                .trim()
                .to_string();
            let updated_at = v
                .get("updated_at")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            out.insert(
                key.trim().to_ascii_lowercase(),
                ModelAssignment {
                    username,
                    model_id,
                    updated_at,
                },
            );
        }
    }
    out
}

impl ModelStore {
    #[must_use]
    pub fn load(
        path: impl Into<String>,
        fallback_path: impl Into<String>,
        fallback_skins_path: impl Into<String>,
    ) -> Self {
        let path = path.into();
        let fallback_path = fallback_path.into();
        let fallback_skins_path = fallback_skins_path.into();
        let assignments = load_assignments(&path);
        let mut fallbacks: HashMap<String, String> = DEFAULT_FALLBACKS
            .iter()
            .map(|(m, u)| ((*m).to_string(), (*u).to_string()))
            .collect();
        if let Ok(raw) = fs::read_to_string(&fallback_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            let obj = val
                .get("models")
                .and_then(serde_json::Value::as_object)
                .or_else(|| val.as_object());
            if let Some(obj) = obj {
                for (k, v) in obj {
                    let user = v
                        .as_str()
                        .or_else(|| v.get("fallback_2d_username").and_then(serde_json::Value::as_str))
                        .or_else(|| v.get("fallback_2d_skin").and_then(serde_json::Value::as_str))
                        .unwrap_or("")
                        .trim();
                    if !user.is_empty() && is_valid_model_id(k) {
                        fallbacks.insert(k.trim().to_ascii_lowercase(), user.to_string());
                    }
                }
            }
        }
        let mut fallback_skins: HashMap<String, SkinOverride> = HashMap::new();
        if let Ok(raw) = fs::read_to_string(&fallback_skins_path)
            && let Ok(map) = serde_json::from_str::<HashMap<String, SkinOverride>>(&raw)
        {
            for (k, v) in map {
                fallback_skins.insert(k.trim().to_ascii_lowercase(), v);
            }
        }
        Self {
            path,
            fallback_path,
            fallback_skins_path,
            assignments: Mutex::new(assignments),
            fallbacks: Mutex::new(fallbacks),
            fallback_skins: Mutex::new(fallback_skins),
            last_npc_json: Mutex::new(String::new()),
        }
    }

    fn save_locked(&self, map: &HashMap<String, ModelAssignment>) {
        if let Ok(json) = serde_json::to_string_pretty(map) {
            write_atomic(&self.path, &json);
        }
    }

    #[must_use]
    pub fn get(&self, player_name: &str) -> Option<String> {
        let key = player_name.trim().to_ascii_lowercase();
        let guard = self
            .assignments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(&key).map(|a| a.model_id.clone())
    }

    /// Saves `{ player -> model_id }` into `data/models_db.json` atomically.
    pub fn set(&self, player_name: &str, model_id: &str) -> Result<(), String> {
        let username = player_name.trim();
        let model_id = model_id.trim().to_ascii_lowercase();
        if username.is_empty() || !super::skin::is_valid_mc_username(username) {
            return Err("Invalid player username.".to_string());
        }
        if !is_valid_model_id(&model_id) {
            return Err("Invalid model id (use letters, numbers, _ or -).".to_string());
        }
        let key = username.to_ascii_lowercase();
        let mut guard = self
            .assignments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(
            key,
            ModelAssignment {
                username: username.to_string(),
                model_id,
                updated_at: now_secs(),
            },
        );
        self.save_locked(&guard);
        Ok(())
    }

    pub fn clear(&self, player_name: &str) -> bool {
        let key = player_name.trim().to_ascii_lowercase();
        let mut guard = self
            .assignments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = guard.remove(&key).is_some();
        if removed {
            self.save_locked(&guard);
        }
        removed
    }

    /// All assignments as `{ lowercase_player: { username, model_id, updated_at } }`.
    #[must_use]
    pub fn snapshot(&self) -> BTreeMap<String, ModelAssignment> {
        let guard = self
            .assignments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    #[must_use]
    pub fn fallback_username(&self, model_id: &str) -> Option<String> {
        let key = model_id.trim().to_ascii_lowercase();
        self.fallbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
    }

    /// Optional pinned 2D fallback skin (signed `textures` property) for a model id.
    #[must_use]
    pub fn fallback_skin(&self, model_id: &str) -> Option<SkinOverride> {
        let key = model_id.trim().to_ascii_lowercase();
        self.fallback_skins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
    }

    /// Known model ids (starter defaults + fallback map + pinned fallback skins).
    #[must_use]
    pub fn known_models(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .fallbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        for id in self
            .fallback_skins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
        {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids.sort();
        ids
    }

    /// Applies the paired 2D fallback skin on login when a model is assigned but the
    /// player's own skin override was lost (e.g. skin fetch failed earlier).
    pub fn apply_to_player(&self, player: &crate::entity::player::Player) -> bool {
        let Some(model_id) = self.get(&player.gameprofile.name) else {
            return false;
        };
        if super::POCKET.skins.get(&player.gameprofile.name).is_some() {
            return super::POCKET.skins.apply_to_player(player);
        }
        let entry = self.fallback_skin(&model_id).or_else(|| {
            self.fallback_username(&model_id)
                .and_then(|user| super::POCKET.skins.get(&user))
        });
        let Some(entry) = entry else {
            return false;
        };
        super::POCKET
            .skins
            .set(&player.gameprofile.name, entry);
        super::POCKET.skins.apply_to_player(player)
    }

    /// Writes a compact `data/models_npcs.json` snapshot of entities carrying
    /// `glb_<model_id>` scoreboard tags (or a custom name starting with `glb_`).
    /// Throttled to once per second of server ticks.
    pub fn sync_npc_tags(&self, server: &Arc<Server>) {
        let tick = NPC_SCAN_TICK.fetch_add(1, Ordering::Relaxed);
        if tick % 20 != 0 {
            return;
        }
        let mut npcs: BTreeMap<String, String> = BTreeMap::new();
        for world in server.worlds.load().iter() {
            let entities = world.entities.load();
            for entity in entities.iter() {
                let base = entity.get_entity();
                let mut found: Option<String> = None;
                if let Ok(tags) = base.scoreboard_tags.lock() {
                    for tag in tags.iter() {
                        if let Some(id) = tag.strip_prefix("glb_")
                            && is_valid_model_id(id)
                        {
                            found = Some(id.trim().to_ascii_lowercase());
                            break;
                        }
                    }
                }
                if found.is_none()
                    && let Some(name) = &**base.custom_name.load()
                {
                    let text = name.clone().get_text();
                    let text = text.trim();
                    if let Some(id) = text.strip_prefix("glb_")
                        && is_valid_model_id(id)
                    {
                        found = Some(id.trim().to_ascii_lowercase());
                    }
                }
                if let Some(model_id) = found {
                    npcs.insert(base.entity_uuid.to_string(), model_id);
                }
            }
        }
        let Ok(json) = serde_json::to_string(&npcs) else {
            return;
        };
        let mut last = self
            .last_npc_json
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *last == json {
            return;
        }
        write_atomic("data/models_npcs.json", &json);
        *last = json;
    }

    #[must_use]
    pub fn fallback_path(&self) -> &str {
        &self.fallback_path
    }

    #[must_use]
    pub fn fallback_skins_path(&self) -> &str {
        &self.fallback_skins_path
    }
}
