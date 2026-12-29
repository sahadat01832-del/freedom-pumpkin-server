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

const NPC_MODELS_PATH: &str = "data/models_npcs.json";
/// Skip overwriting an existing non-empty `data/models_npcs.json` with `{}`
/// during the first N scans (~10s) while chunks and tagged mannequins finish loading.
const EMPTY_GRACE_SCANS: u64 = 10;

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
static NPC_SCAN_COUNT: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct FileSig {
    len: u64,
    modified_ns: u128,
}

fn file_sig(path: &str) -> Option<FileSig> {
    let meta = fs::metadata(path).ok()?;
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some(FileSig {
        len: meta.len(),
        modified_ns,
    })
}

fn file_has_non_empty_json_object(path: &str) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let trimmed = raw.trim();
    trimmed.starts_with('{') && trimmed.len() > 2 && trimmed != "{}"
}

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
    known_npcs: Mutex<BTreeMap<String, String>>,
    last_sigs: Mutex<(Option<FileSig>, Option<FileSig>, Option<FileSig>)>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn set_world_readable(path: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            let mut perms = meta.permissions();
            perms.set_mode(0o644);
            let _ = fs::set_permissions(path, perms);
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn preserve_app_ownership(target: &str, tmp: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        const APP_UID: u32 = 10233;
        let parent = Path::new(target)
            .parent()
            .filter(|p| !p.as_os_str().is_empty());
        let (uid, gid) = match fs::metadata(target)
            .or_else(|_| parent.map_or_else(|| fs::metadata("."), fs::metadata))
        {
            Ok(meta) => {
                let u = meta.uid();
                let g = meta.gid();
                (
                    if u != 0 { u } else { APP_UID },
                    if g != 0 { g } else { APP_UID },
                )
            }
            Err(_) => (APP_UID, APP_UID),
        };
        let _ = std::os::unix::fs::chown(tmp, Some(uid), Some(gid));
    }
    #[cfg(not(unix))]
    let _ = (target, tmp);
}

fn write_atomic(path: &str, json: &str) -> bool {
    let p = Path::new(path);
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = format!("{path}.tmp");
    if fs::write(&tmp, json).is_ok() {
        set_world_readable(&tmp);
        preserve_app_ownership(path, &tmp);
        if fs::rename(&tmp, path).is_ok() {
            return true;
        }
        let _ = fs::remove_file(&tmp);
    }
    if fs::write(path, json).is_ok() {
        set_world_readable(path);
        preserve_app_ownership(path, path);
        return true;
    }
    false
}

fn load_fallbacks(path: &str) -> HashMap<String, String> {
    let mut fallbacks: HashMap<String, String> = DEFAULT_FALLBACKS
        .iter()
        .map(|(m, u)| ((*m).to_string(), (*u).to_string()))
        .collect();
    if let Ok(raw) = fs::read_to_string(path)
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
                    .or_else(|| {
                        v.get("fallback_2d_username")
                            .and_then(serde_json::Value::as_str)
                    })
                    .or_else(|| {
                        v.get("fallback_2d_skin")
                            .and_then(serde_json::Value::as_str)
                    })
                    .unwrap_or("")
                    .trim();
                if !user.is_empty() && is_valid_model_id(k) {
                    fallbacks.insert(k.trim().to_ascii_lowercase(), user.to_string());
                }
            }
        }
    }
    fallbacks
}

fn load_fallback_skins(path: &str) -> HashMap<String, SkinOverride> {
    let mut fallback_skins: HashMap<String, SkinOverride> = HashMap::new();
    if let Ok(raw) = fs::read_to_string(path)
        && let Ok(map) = serde_json::from_str::<HashMap<String, SkinOverride>>(&raw)
    {
        for (k, v) in map {
            fallback_skins.insert(k.trim().to_ascii_lowercase(), v);
        }
    }
    fallback_skins
}

fn load_npc_map(path: &str) -> BTreeMap<String, String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    serde_json::from_str::<BTreeMap<String, String>>(&raw).unwrap_or_default()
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
        let fallbacks = load_fallbacks(&fallback_path);
        let fallback_skins = load_fallback_skins(&fallback_skins_path);
        let sigs = (
            file_sig(&path),
            file_sig(&fallback_path),
            file_sig(&fallback_skins_path),
        );
        Self {
            path,
            fallback_path,
            fallback_skins_path,
            assignments: Mutex::new(assignments),
            fallbacks: Mutex::new(fallbacks),
            fallback_skins: Mutex::new(fallback_skins),
            last_npc_json: Mutex::new(String::new()),
            known_npcs: Mutex::new(load_npc_map(NPC_MODELS_PATH)),
            last_sigs: Mutex::new(sigs),
        }
    }

    /// Force-reloads `models_db.json`, `models_fallback.json`, and
    /// `models_fallback_skins.json` from disk for zero-recompile live model swaps.
    pub fn reload(&self) {
        let assignments = load_assignments(&self.path);
        let fallbacks = load_fallbacks(&self.fallback_path);
        let fallback_skins = load_fallback_skins(&self.fallback_skins_path);
        let sigs = (
            file_sig(&self.path),
            file_sig(&self.fallback_path),
            file_sig(&self.fallback_skins_path),
        );
        *self
            .assignments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = assignments;
        *self
            .fallbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fallbacks;
        *self
            .fallback_skins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fallback_skins;
        *self
            .last_sigs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = sigs;
    }

    /// Cheap metadata-only check that reloads model JSON files if any changed on disk.
    pub fn reload_if_changed(&self) {
        let cur = (
            file_sig(&self.path),
            file_sig(&self.fallback_path),
            file_sig(&self.fallback_skins_path),
        );
        let changed = {
            let prev = self
                .last_sigs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *prev != cur
        };
        if changed {
            self.reload();
        }
    }

    fn save_locked(&self, map: &HashMap<String, ModelAssignment>) {
        if let Ok(json) = serde_json::to_string_pretty(map)
            && write_atomic(&self.path, &json)
        {
            let mut sigs = self
                .last_sigs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sigs.0 = file_sig(&self.path);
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
    pub fn assigned_username_for_model(&self, model_id: &str) -> Option<String> {
        let wanted = model_id.trim().to_ascii_lowercase();
        let wanted = wanted.strip_prefix("glb_").unwrap_or(&wanted);
        if wanted.is_empty() {
            return None;
        }
        let guard = self
            .assignments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .values()
            .find(|a| a.model_id.eq_ignore_ascii_case(wanted) && !a.username.trim().is_empty())
            .map(|a| a.username.clone())
    }

    pub fn replace_npc_uuid(&self, old_uuids: &[String], new_uuid: &str, model_id: &str) {
        let id = model_id.trim().to_ascii_lowercase();
        let id = id.strip_prefix("glb_").unwrap_or(&id);
        let mut known = self
            .known_npcs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for old in old_uuids {
            known.remove(old);
        }
        if !new_uuid.trim().is_empty() && is_valid_model_id(id) {
            known.insert(new_uuid.trim().to_owned(), id.to_owned());
        }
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
        self.reload_if_changed();
        let scan = NPC_SCAN_COUNT.fetch_add(1, Ordering::Relaxed);
        self.publish_npc_tags_inner(server, scan < EMPTY_GRACE_SCANS);
    }

    /// Immediately publishes tagged NPCs to `data/models_npcs.json` without waiting for
    /// the 20-tick interval (used after spawning or re-tagging an NPC).
    pub fn publish_npc_tags_now(&self, server: &Arc<Server>) {
        self.publish_npc_tags_inner(server, false);
    }

    fn publish_npc_tags_inner(&self, server: &Arc<Server>, _protect_existing_on_empty: bool) {
        let mut seen_loaded: BTreeMap<String, Option<String>> = BTreeMap::new();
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
                seen_loaded.insert(base.entity_uuid.to_string(), found);
            }
        }
        // Merge with known disk/runtime entries so unloading chunks (0 players online)
        // NEVER wipes `data/models_npcs.json` back to `{}`.
        let json = {
            let mut known = self
                .known_npcs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if known.is_empty() && file_has_non_empty_json_object(NPC_MODELS_PATH) {
                *known = load_npc_map(NPC_MODELS_PATH);
            }
            for (uuid, maybe_model) in seen_loaded {
                match maybe_model {
                    Some(model_id) => {
                        known.insert(uuid, model_id);
                    }
                    None => {
                        // Only drop an entry if that exact entity IS loaded without any glb_ tag.
                        known.remove(&uuid);
                    }
                }
            }
            let Ok(encoded) = serde_json::to_string(&*known) else {
                return;
            };
            encoded
        };
        let mut last = self
            .last_npc_json
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let file_missing = !Path::new(NPC_MODELS_PATH).exists();
        if !file_missing && *last == json {
            return;
        }
        if write_atomic(NPC_MODELS_PATH, &json) {
            *last = json;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pumpkin_model3d_test_{}_{}_{}",
            name,
            std::process::id(),
            now_secs()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn reload_if_changed_picks_up_live_model_swaps() {
        let dir = temp_dir("reload");
        let db = dir.join("models_db.json");
        let fb = dir.join("models_fallback.json");
        let fbs = dir.join("models_fallback_skins.json");
        fs::write(&db, r#"{"chisaguide":{"username":"ChisaGuide","model_id":"chisa"}}"#).unwrap();
        fs::write(&fb, r#"{"chisa":"chisa"}"#).unwrap();

        let store = ModelStore::load(
            db.to_string_lossy().to_string(),
            fb.to_string_lossy().to_string(),
            fbs.to_string_lossy().to_string(),
        );
        assert_eq!(store.get("ChisaGuide").as_deref(), Some("chisa"));

        // Ensure mtime/len differs for reliable stat detection.
        std::thread::sleep(std::time::Duration::from_millis(15));
        fs::write(
            &db,
            r#"{"chisaguide":{"username":"ChisaGuide","model_id":"sakura","updated_at":2}}"#,
        )
        .unwrap();
        fs::write(&fb, r#"{"sakura":"sakuraskin"}"#).unwrap();

        store.reload_if_changed();
        assert_eq!(store.get("ChisaGuide").as_deref(), Some("sakura"));
        assert_eq!(store.fallback_username("sakura").as_deref(), Some("sakuraskin"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_empty_json_object_detection() {
        let dir = temp_dir("empty_check");
        let f = dir.join("models_npcs.json");
        fs::write(&f, "{}").unwrap();
        assert!(!file_has_non_empty_json_object(&f.to_string_lossy()));
        fs::write(&f, r#"{"uuid-1":"chisa"}"#).unwrap();
        assert!(file_has_non_empty_json_object(&f.to_string_lossy()));
        let _ = fs::remove_dir_all(&dir);
    }
}
