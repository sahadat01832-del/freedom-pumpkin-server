//! Core data model, config persistence, prerequisite tech-tree resolver,
//! bounded local A* pathfinder, and block-by-block blueprint generator for
//! Freedom SMP AI agents (`data/ai_agents.json`).
//!
//! Designed to stay lightweight on low-RAM Android (`armv7-linux-androideabi`):
//! - Zero external crates beyond what `pumpkin-core` already uses.
//! - Uses `pumpkin-data` block tags and `RECIPES_CRAFTING` for real vanilla
//!   tool-tier & crafting prerequisite checks (never bare-hand mining diamonds!).
//! - Hard-bounded A* expansions so local navigation never stalls a server tick.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use pumpkin_data::Block;
use pumpkin_data::item::Item;
use pumpkin_data::recipes::{CraftingRecipeTypes, RECIPES_CRAFTING, RecipeIngredientTypes};
use pumpkin_data::tag::{self, Taggable};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const DEFAULT_AI_AGENTS_PATH: &str = "data/ai_agents.json";
pub const DEFAULT_AI_STATUS_PATH: &str = "data/ai_status.json";
pub const DEFAULT_GUIDE_TAG: &str = "freedom_guide_npc";
pub const DEFAULT_HOOK_ADDR: &str = "127.0.0.1:19150";
pub const DEFAULT_WS_URL: &str =
    "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
pub const DEFAULT_GEMINI_LIVE_MODEL: &str = "gemini-live-1";
pub const DEFAULT_API_KEY_ENV: &str = "GEMINI_API_KEY";
pub const DEFAULT_ROOM: &str = "freedom_smp";
pub const DEFAULT_VOICE: &str = "Zephyr";
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 18;
#[cfg(unix)]
const APP_UID: u32 = 10233;

/// Hard cap on A* node expansions per path query to keep ticks <= 1 ms on A6+.
pub const MAX_ASTAR_NODES: usize = 192;
/// Hard cap on A* horizontal search radius in blocks from the start position.
pub const MAX_ASTAR_RADIUS: i32 = 24;

// ---------------------------------------------------------------------------
// Config schema (100% aligned with pumpkin-voice-relay npc_config.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct AiPosition {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    #[serde(default)]
    pub dim: u8,
}

impl Default for AiPosition {
    fn default() -> Self {
        Self {
            x: 3.5,
            y: 65.0,
            z: 43.5,
            dim: 0,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct AiProviderConfig {
    #[serde(default = "default_priority")]
    pub priority: u32,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_vendor")]
    pub vendor: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub ws_url: String,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default)]
    pub api_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct AiAgentEntry {
    pub id: String,
    #[serde(default)]
    pub tag: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_room")]
    pub room: String,
    #[serde(default = "default_voice")]
    pub voice: String,
    #[serde(default)]
    pub language: String,
    #[serde(default = "default_system_prompt", alias = "system_prompt")]
    pub persona: String,
    #[serde(default)]
    pub model_3d: String,
    #[serde(default)]
    pub position: AiPosition,
    #[serde(default = "default_radius")]
    pub radius: f32,
    #[serde(default = "default_broadcast_range")]
    pub broadcast_range: String,
    #[serde(default = "default_vad_threshold")]
    pub vad_threshold: f32,
    #[serde(default)]
    pub barge_in_threshold: Option<f32>,
    #[serde(default = "default_true")]
    pub pumpkin_hook_enabled: bool,
    #[serde(default = "default_true")]
    pub free_will_actions: bool,
    #[serde(default)]
    pub invulnerable: bool,
}

impl AiAgentEntry {
    #[must_use]
    pub fn default_chisa() -> Self {
        Self {
            id: "chisa".to_owned(),
            tag: DEFAULT_GUIDE_TAG.to_owned(),
            name: "Chisa".to_owned(),
            enabled: true,
            room: default_room(),
            voice: default_voice(),
            language: "Bangla and English".to_owned(),
            persona: default_system_prompt(),
            model_3d: "chisa".to_owned(),
            position: AiPosition::default(),
            radius: default_radius(),
            broadcast_range: default_broadcast_range(),
            vad_threshold: default_vad_threshold(),
            barge_in_threshold: None,
            pumpkin_hook_enabled: true,
            free_will_actions: true,
            invulnerable: false,
        }
    }

    #[must_use]
    pub fn effective_tag(&self) -> &str {
        if self.tag.trim().is_empty() {
            self.id.trim()
        } else {
            self.tag.trim()
        }
    }

    #[must_use]
    pub fn effective_model_3d(&self) -> String {
        let m = self.model_3d.trim();
        if m.is_empty() {
            self.id.trim().to_owned()
        } else {
            m.strip_prefix("glb_").unwrap_or(m).to_owned()
        }
    }

    #[must_use]
    pub fn effective_radius(&self) -> f32 {
        if self.radius.is_finite() && self.radius > 0.5 {
            self.radius.min(64.0)
        } else {
            default_radius()
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AiAgentsConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub auto_off_at_epoch: i64,
    #[serde(default)]
    pub web_search_enabled: bool,
    #[serde(default = "default_api_key_env")]
    pub api_key_env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default = "default_live_model")]
    pub gemini_model: String,
    #[serde(default = "default_ws_url")]
    pub ws_url: String,
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_secs: u64,
    #[serde(default = "default_hook_addr")]
    pub pumpkin_hook_addr: String,
    #[serde(default)]
    pub providers: Vec<AiProviderConfig>,
    #[serde(default, alias = "npcs")]
    pub agents: Vec<AiAgentEntry>,
}

impl Default for AiAgentsConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            enabled: false,
            auto_off_at_epoch: 0,
            web_search_enabled: false,
            api_key_env: default_api_key_env(),
            api_key: None,
            gemini_model: default_live_model(),
            ws_url: default_ws_url(),
            idle_timeout_secs: default_idle_timeout(),
            pumpkin_hook_addr: default_hook_addr(),
            providers: Vec::new(),
            agents: vec![AiAgentEntry::default_chisa()],
        }
    }
}

impl AiAgentsConfig {
    #[must_use]
    pub fn is_effectively_enabled(&self) -> bool {
        if !self.enabled {
            return false;
        }
        if self.auto_off_at_epoch > 0 && now_epoch() >= self.auto_off_at_epoch {
            return false;
        }
        true
    }

    #[must_use]
    pub fn active_agents(&self) -> Vec<AiAgentEntry> {
        if !self.is_effectively_enabled() {
            return Vec::new();
        }
        self.agents
            .iter()
            .filter(|a| a.enabled && !a.id.trim().is_empty() && !a.name.trim().is_empty())
            .cloned()
            .collect()
    }
}

fn default_true() -> bool {
    true
}
fn default_schema_version() -> u32 {
    1
}
fn default_priority() -> u32 {
    1
}
fn default_mode() -> String {
    "live_audio".to_owned()
}
fn default_vendor() -> String {
    "gemini".to_owned()
}
fn default_room() -> String {
    DEFAULT_ROOM.to_owned()
}
fn default_voice() -> String {
    DEFAULT_VOICE.to_owned()
}
fn default_system_prompt() -> String {
    "You are Chisa, a warm, free-willed AI guide at spawn on Freedom SMP. Keep replies short and natural.".to_owned()
}
fn default_radius() -> f32 {
    7.5
}
fn default_broadcast_range() -> String {
    "normal".to_owned()
}
fn default_vad_threshold() -> f32 {
    0.025
}
fn default_api_key_env() -> String {
    DEFAULT_API_KEY_ENV.to_owned()
}
fn default_live_model() -> String {
    DEFAULT_GEMINI_LIVE_MODEL.to_owned()
}
fn default_ws_url() -> String {
    DEFAULT_WS_URL.to_owned()
}
fn default_idle_timeout() -> u64 {
    DEFAULT_IDLE_TIMEOUT_SECS
}
fn default_hook_addr() -> String {
    DEFAULT_HOOK_ADDR.to_owned()
}

#[must_use]
pub fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parses a duration token like `"30m"`, `"2h"`, `"60"` (minutes) into minutes.
#[must_use]
pub fn parse_duration_minutes(raw: &str) -> Option<u32> {
    let t = raw.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    let (num_str, mult) = if let Some(s) = t.strip_suffix('m') {
        (s, 1u32)
    } else if let Some(s) = t.strip_suffix('h') {
        (s, 60u32)
    } else if let Some(s) = t.strip_suffix('d') {
        (s, 24u32 * 60u32)
    } else {
        (t.as_str(), 1u32)
    };
    let n: u32 = num_str.trim().parse().ok()?;
    if n == 0 {
        return None;
    }
    n.checked_mul(mult).map(|m| m.min(7 * 24 * 60))
}

/// Atomically writes `text` to `path` via temp file + fsync + `0600` + preserve uid/gid + rename.
pub fn write_secret_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("ai_agents.json");
    let tmp = path.with_file_name(format!("{file_name}.tmp"));
    let mut file = fs::File::create(&tmp).map_err(|e| format!("create temp failed: {e}"))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("write temp failed: {e}"))?;
    let _ = file.sync_all();
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        let (uid, gid) = match fs::metadata(path).or_else(|_| {
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map_or_else(|| fs::metadata("."), fs::metadata)
        }) {
            Ok(meta) => {
                let u = meta.uid();
                let g = meta.gid();
                (if u != 0 { u } else { APP_UID }, if g != 0 { g } else { APP_UID })
            }
            Err(_) => (APP_UID, APP_UID),
        };
        let _ = std::os::unix::fs::chown(&tmp, Some(uid), Some(gid));
    }

    fs::rename(&tmp, path).map_err(|e| format!("rename failed: {e}"))
}

/// Reads `ai_agents.json` (falling back to default if missing).
#[must_use]
pub fn load_agents_config(path: &Path) -> AiAgentsConfig {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<AiAgentsConfig>(&raw).ok())
        .unwrap_or_default()
}

/// Updates only `enabled` and `auto_off_at_epoch` inside `ai_agents.json`,
/// preserving all providers, API keys, agent definitions, and unknown fields.
pub fn update_enabled_atomic(
    path: &Path,
    enabled: bool,
    auto_off_at_epoch: i64,
) -> Result<AiAgentsConfig, String> {
    let mut val: Value = if path.exists() {
        let raw = fs::read_to_string(path).map_err(|e| format!("read config failed: {e}"))?;
        serde_json::from_str(&raw).map_err(|e| format!("invalid ai_agents.json: {e}"))?
    } else {
        serde_json::to_value(AiAgentsConfig::default())
            .map_err(|e| format!("encode default failed: {e}"))?
    };

    let obj = val
        .as_object_mut()
        .ok_or_else(|| "ai_agents.json root must be a JSON object".to_owned())?;
    obj.entry("schema_version").or_insert_with(|| json!(1));
    obj.insert("enabled".to_owned(), Value::Bool(enabled));
    obj.insert(
        "auto_off_at_epoch".to_owned(),
        Value::Number(auto_off_at_epoch.max(0).into()),
    );
    if !obj.contains_key("agents") && !obj.contains_key("npcs") {
        let default_agents = serde_json::to_value(vec![AiAgentEntry::default_chisa()])
            .map_err(|e| format!("encode default agents failed: {e}"))?;
        obj.insert("agents".to_owned(), default_agents);
    }

    let encoded =
        serde_json::to_string_pretty(&val).map_err(|e| format!("encode json failed: {e}"))?;
    write_secret_atomic(path, &encoded)?;
    serde_json::from_value::<AiAgentsConfig>(val)
        .map_err(|e| format!("re-parse updated config failed: {e}"))
}

/// Reads safe (secret-free) status summary from `ai_status.json`.
#[must_use]
pub fn read_status_summary(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Strict OP check: verifies BOTH permission level and `ops.json` entry level >= `Three`.
#[must_use]
pub fn is_verified_op_entry(
    perm_level: u8,
    op_entry_level: Option<u8>,
    required_level: u8,
) -> bool {
    perm_level >= required_level && op_entry_level.is_some_and(|lvl| lvl >= required_level)
}

// ---------------------------------------------------------------------------
// Lightweight Agent Inventory
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentInventory {
    pub items: BTreeMap<String, u32>,
    pub equipped: Option<String>,
}

impl AgentInventory {
    #[must_use]
    pub fn with_starter_kit() -> Self {
        let mut items = BTreeMap::new();
        items.insert("bread".to_owned(), 8);
        Self {
            items,
            equipped: None,
        }
    }

    #[must_use]
    pub fn count(&self, name: &str) -> u32 {
        let key = normalize_key(name);
        *self.items.get(&key).unwrap_or(&0)
    }

    pub fn add(&mut self, name: &str, amount: u32) {
        if amount == 0 {
            return;
        }
        let key = normalize_key(name);
        let entry = self.items.entry(key).or_insert(0);
        *entry = entry.saturating_add(amount);
    }

    pub fn remove(&mut self, name: &str, amount: u32) -> bool {
        let key = normalize_key(name);
        let Some(cur) = self.items.get_mut(&key) else {
            return false;
        };
        if *cur < amount {
            return false;
        }
        *cur -= amount;
        if *cur == 0 {
            self.items.remove(&key);
        }
        true
    }

    #[must_use]
    pub fn has_any_matching(&self, predicate: impl Fn(&str) -> bool) -> Option<String> {
        self.items
            .iter()
            .find(|(k, v)| **v > 0 && predicate(k))
            .map(|(k, _)| k.clone())
    }

    #[must_use]
    pub fn best_tool_tier(&self, kind: ToolKind) -> ToolTier {
        let suffix = kind.suffix();
        if suffix.is_empty() {
            return ToolTier::Hand;
        }
        let mut best = ToolTier::Hand;
        for (item, &cnt) in &self.items {
            if cnt == 0 || !item.ends_with(suffix) {
                continue;
            }
            let tier = if item.starts_with("netherite_") {
                ToolTier::Netherite
            } else if item.starts_with("diamond_") {
                ToolTier::Diamond
            } else if item.starts_with("iron_") {
                ToolTier::Iron
            } else if item.starts_with("stone_") {
                ToolTier::Stone
            } else if item.starts_with("golden_") || item.starts_with("wooden_") {
                ToolTier::Wood
            } else {
                ToolTier::Hand
            };
            if tier > best {
                best = tier;
            }
        }
        best
    }

    #[must_use]
    pub fn best_tool_item(&self, kind: ToolKind) -> Option<String> {
        let suffix = kind.suffix();
        if suffix.is_empty() {
            return None;
        }
        let mut best: Option<(ToolTier, String)> = None;
        for (item, &cnt) in &self.items {
            if cnt == 0 || !item.ends_with(suffix) {
                continue;
            }
            let tier = item_tool_tier(item);
            if best.as_ref().is_none_or(|(b, _)| tier > *b) {
                best = Some((tier, item.clone()));
            }
        }
        best.map(|(_, n)| n)
    }

    #[must_use]
    pub fn best_weapon_damage(&self) -> (f32, String) {
        let candidates: &[(&str, f32)] = &[
            ("netherite_sword", 8.0),
            ("diamond_sword", 7.0),
            ("iron_sword", 6.0),
            ("stone_sword", 5.0),
            ("wooden_sword", 4.0),
            ("netherite_axe", 10.0),
            ("diamond_axe", 9.0),
            ("iron_axe", 9.0),
            ("stone_axe", 9.0),
            ("wooden_axe", 7.0),
        ];
        for &(item, dmg) in candidates {
            if self.count(item) > 0 {
                return (dmg, item.to_owned());
            }
        }
        (2.0, "bare_hand".to_owned())
    }

    #[must_use]
    pub fn to_summary_json(&self) -> Value {
        json!({
            "equipped": self.equipped,
            "items": self.items,
            "pickaxe_tier": self.best_tool_tier(ToolKind::Pickaxe).as_str(),
            "axe_tier": self.best_tool_tier(ToolKind::Axe).as_str(),
        })
    }

    #[must_use]
    pub fn format_short(&self) -> String {
        if self.items.is_empty() {
            return "empty".to_owned();
        }
        let mut parts: Vec<String> = self
            .items
            .iter()
            .take(8)
            .map(|(k, v)| format!("{k}x{v}"))
            .collect();
        if self.items.len() > 8 {
            parts.push(format!("+{} more", self.items.len() - 8));
        }
        parts.join(", ")
    }
}

#[must_use]
pub fn normalize_key(raw: &str) -> String {
    let t = raw.trim().to_ascii_lowercase();
    t.strip_prefix("minecraft:").unwrap_or(&t).to_owned()
}

#[must_use]
pub fn is_log_block(name: &str) -> bool {
    let n = normalize_key(name);
    (n.ends_with("_log") || n.ends_with("_stem")) && !n.starts_with("stripped_")
}

#[must_use]
pub fn is_ore_block(name: &str) -> bool {
    let n = normalize_key(name);
    n.ends_with("_ore") || n == "ancient_debris"
}

#[must_use]
pub fn is_crop_block(name: &str) -> bool {
    matches!(
        normalize_key(name).as_str(),
        "wheat" | "carrots" | "potatoes" | "beetroots" | "sugar_cane" | "pumpkin" | "melon"
    )
}

#[must_use]
pub fn is_station_block(name: &str) -> bool {
    matches!(
        normalize_key(name).as_str(),
        "crafting_table" | "furnace" | "blast_furnace" | "smoker" | "chest" | "barrel"
    )
}

#[must_use]
pub fn crop_seed_for_block(name: &str) -> Option<&'static str> {
    match normalize_key(name).as_str() {
        "wheat" => Some("wheat_seeds"),
        "carrots" => Some("carrot"),
        "potatoes" => Some("potato"),
        "beetroots" => Some("beetroot_seeds"),
        _ => None,
    }
}

#[must_use]
pub fn smelt_recipe(input: &str) -> Option<(&'static str, &'static str)> {
    let n = normalize_key(input);
    match n.as_str() {
        "raw_beef" | "beef" | "cooked_beef" => Some(("beef", "cooked_beef")),
        "raw_porkchop" | "porkchop" | "cooked_porkchop" => Some(("porkchop", "cooked_porkchop")),
        "raw_chicken" | "chicken" | "cooked_chicken" => Some(("chicken", "cooked_chicken")),
        "raw_mutton" | "mutton" | "cooked_mutton" => Some(("mutton", "cooked_mutton")),
        "raw_cod" | "cod" | "cooked_cod" => Some(("cod", "cooked_cod")),
        "raw_salmon" | "salmon" | "cooked_salmon" => Some(("salmon", "cooked_salmon")),
        "potato" | "baked_potato" => Some(("potato", "baked_potato")),
        "raw_iron" | "iron_ingot" => Some(("raw_iron", "iron_ingot")),
        "raw_gold" | "gold_ingot" => Some(("raw_gold", "gold_ingot")),
        "raw_copper" | "copper_ingot" => Some(("raw_copper", "copper_ingot")),
        "cobblestone" | "stone" => Some(("cobblestone", "stone")),
        "sand" | "glass" => Some(("sand", "glass")),
        "charcoal" => Some(("oak_log", "charcoal")),
        x if is_log_block(x) => Some(("oak_log", "charcoal")),
        _ => None,
    }
}

/// Smelts/cooks up to `count` items from `inv`, consuming 1 fuel per up to 4 items.
/// Fuel preference: `coal`, `charcoal`, any `*_planks`, any `*_log`.
pub fn smelt_from_inventory(
    raw_item: &str,
    count: u32,
    inv: &mut AgentInventory,
) -> Result<(String, u32, String), String> {
    let requested = normalize_key(raw_item);
    let wanted = if requested.is_empty() { "raw_iron" } else { requested.as_str() };
    let (default_in, output) =
        smelt_recipe(wanted).ok_or_else(|| format!("cannot cook/smelt '{wanted}'"))?;
    let actual_in = if is_log_block(wanted) && inv.count(wanted) > 0 {
        wanted.to_owned()
    } else if inv.count(default_in) > 0 {
        default_in.to_owned()
    } else if output == "charcoal" {
        inv.items
            .iter()
            .find(|(k, v)| **v > 0 && is_log_block(k))
            .map(|(k, _)| k.clone())
            .ok_or_else(|| "need logs to make charcoal".to_owned())?
    } else {
        return Err(format!("missing {default_in}"));
    };
    let max_n = count.clamp(1, 16).min(inv.count(&actual_in));
    if max_n == 0 {
        return Err(format!("missing {actual_in}"));
    }
    let fuel_needed = max_n.div_ceil(4);
    let fuel_key = ["coal", "charcoal"]
        .into_iter()
        .find(|k| inv.count(k) >= fuel_needed)
        .map(str::to_owned)
        .or_else(|| {
            inv.items
                .iter()
                .find(|(k, v)| **v >= fuel_needed && (k.ends_with("_planks") || is_log_block(k)) && *k != &actual_in)
                .map(|(k, _)| k.clone())
        })
        .ok_or_else(|| format!("need {fuel_needed} fuel (coal/charcoal/planks/log)"))?;
    if !inv.remove(&actual_in, max_n) {
        return Err(format!("missing {actual_in}"));
    }
    if !inv.remove(&fuel_key, fuel_needed) {
        inv.add(&actual_in, max_n);
        return Err(format!("missing fuel {fuel_key}"));
    }
    inv.add(output, max_n);
    Ok((output.to_owned(), max_n, fuel_key))
}

// ---------------------------------------------------------------------------
// Smart Prerequisite Tech-Tree Resolver (powered by pumpkin-data)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ToolTier {
    Hand = 0,
    Wood = 1,
    Stone = 2,
    Iron = 3,
    Diamond = 4,
    Netherite = 5,
}

impl ToolTier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hand => "hand",
            Self::Wood => "wooden",
            Self::Stone => "stone",
            Self::Iron => "iron",
            Self::Diamond => "diamond",
            Self::Netherite => "netherite",
        }
    }

    #[must_use]
    pub const fn tool_name(self, kind: ToolKind) -> Option<&'static str> {
        match (self, kind) {
            (Self::Wood, ToolKind::Pickaxe) => Some("wooden_pickaxe"),
            (Self::Stone, ToolKind::Pickaxe) => Some("stone_pickaxe"),
            (Self::Iron, ToolKind::Pickaxe) => Some("iron_pickaxe"),
            (Self::Diamond, ToolKind::Pickaxe) => Some("diamond_pickaxe"),
            (Self::Netherite, ToolKind::Pickaxe) => Some("netherite_pickaxe"),
            (Self::Wood, ToolKind::Axe) => Some("wooden_axe"),
            (Self::Stone, ToolKind::Axe) => Some("stone_axe"),
            (Self::Iron, ToolKind::Axe) => Some("iron_axe"),
            (Self::Diamond, ToolKind::Axe) => Some("diamond_axe"),
            (Self::Netherite, ToolKind::Axe) => Some("netherite_axe"),
            (Self::Wood, ToolKind::Shovel) => Some("wooden_shovel"),
            (Self::Stone, ToolKind::Shovel) => Some("stone_shovel"),
            (Self::Iron, ToolKind::Shovel) => Some("iron_shovel"),
            (Self::Diamond, ToolKind::Shovel) => Some("diamond_shovel"),
            (Self::Netherite, ToolKind::Shovel) => Some("netherite_shovel"),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    None,
    Pickaxe,
    Axe,
    Shovel,
    Hoe,
}

impl ToolKind {
    #[must_use]
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Pickaxe => "_pickaxe",
            Self::Axe => "_axe",
            Self::Shovel => "_shovel",
            Self::Hoe => "_hoe",
            Self::None => "",
        }
    }
}

#[must_use]
pub fn item_tool_tier(item: &str) -> ToolTier {
    if item.starts_with("netherite_") {
        ToolTier::Netherite
    } else if item.starts_with("diamond_") {
        ToolTier::Diamond
    } else if item.starts_with("iron_") {
        ToolTier::Iron
    } else if item.starts_with("stone_") {
        ToolTier::Stone
    } else if item.starts_with("golden_") || item.starts_with("wooden_") {
        ToolTier::Wood
    } else {
        ToolTier::Hand
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRequirement {
    pub kind: ToolKind,
    pub min_tier: ToolTier,
}

/// Inspects real `pumpkin-data` block tags to determine required tool kind and tier.
#[must_use]
pub fn required_tool_for_block(block: &'static Block) -> ToolRequirement {
    let min_tier = if block.has_tag(&tag::Block::MINECRAFT_NEEDS_DIAMOND_TOOL) {
        ToolTier::Diamond
    } else if block.has_tag(&tag::Block::MINECRAFT_NEEDS_IRON_TOOL) {
        ToolTier::Iron
    } else if block.has_tag(&tag::Block::MINECRAFT_NEEDS_STONE_TOOL) {
        ToolTier::Stone
    } else if block.has_tag(&tag::Block::MINECRAFT_MINEABLE_PICKAXE) {
        ToolTier::Wood
    } else {
        ToolTier::Hand
    };

    let kind = if block.has_tag(&tag::Block::MINECRAFT_MINEABLE_PICKAXE) {
        ToolKind::Pickaxe
    } else if block.has_tag(&tag::Block::MINECRAFT_MINEABLE_AXE) {
        ToolKind::Axe
    } else if block.has_tag(&tag::Block::MINECRAFT_MINEABLE_SHOVEL) {
        ToolKind::Shovel
    } else if block.has_tag(&tag::Block::MINECRAFT_MINEABLE_HOE) {
        ToolKind::Hoe
    } else {
        ToolKind::None
    };

    ToolRequirement { kind, min_tier }
}

/// Canonical drop item key when mining a block cleanly.
#[must_use]
pub fn canonical_drop_for_block(block_name: &str) -> &'static str {
    match normalize_key(block_name).as_str() {
        "stone" => "cobblestone",
        "deepslate" => "cobbled_deepslate",
        "coal_ore" | "deepslate_coal_ore" => "coal",
        "iron_ore" | "deepslate_iron_ore" => "raw_iron",
        "copper_ore" | "deepslate_copper_ore" => "raw_copper",
        "gold_ore" | "deepslate_gold_ore" => "raw_gold",
        "diamond_ore" | "deepslate_diamond_ore" => "diamond",
        "emerald_ore" | "deepslate_emerald_ore" => "emerald",
        "redstone_ore" | "deepslate_redstone_ore" => "redstone",
        "lapis_ore" | "deepslate_lapis_ore" => "lapis_lazuli",
        "grass_block" => "dirt",
        other => {
            if let Some(b) = Block::from_registry_key(other) {
                b.name
            } else {
                "cobblestone"
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrereqStep {
    GatherBlock { block: &'static str, count: u32 },
    SmeltItem { input: &'static str, output: &'static str, count: u32 },
    CraftItem { item: &'static str, count: u32 },
}

/// Resolves the ordered list of prerequisite steps needed BEFORE mining `block`.
/// Returns an empty `Vec` if the agent already owns an adequate tool.
#[must_use]
pub fn resolve_mining_prerequisites(
    block: &'static Block,
    inv: &AgentInventory,
) -> Vec<PrereqStep> {
    let req = required_tool_for_block(block);
    if req.min_tier == ToolTier::Hand || req.kind == ToolKind::None {
        return Vec::new();
    }
    let current = inv.best_tool_tier(req.kind);
    if current >= req.min_tier {
        return Vec::new();
    }
    if req.kind != ToolKind::Pickaxe {
        // Non-pickaxe blocks are still breakable, only pickaxe tier gates drops.
        return Vec::new();
    }
    let mut steps = Vec::new();
    let needs_wood_pick = current < ToolTier::Wood;
    let needs_stone_pick = current < ToolTier::Stone && req.min_tier >= ToolTier::Stone;
    let needs_iron_pick = current < ToolTier::Iron && req.min_tier >= ToolTier::Iron;
    let needs_diamond_pick = current < ToolTier::Diamond && req.min_tier >= ToolTier::Diamond;

    if needs_wood_pick {
        if count_logs(inv) < 3 && count_planks(inv) < 6 {
            steps.push(PrereqStep::GatherBlock {
                block: "oak_log",
                count: 3,
            });
        }
        if count_planks(inv) < 7 {
            steps.push(PrereqStep::CraftItem {
                item: "oak_planks",
                count: 12,
            });
        }
        if inv.count("crafting_table") == 0 {
            steps.push(PrereqStep::CraftItem {
                item: "crafting_table",
                count: 1,
            });
        }
        if inv.count("stick") < 2 {
            steps.push(PrereqStep::CraftItem {
                item: "stick",
                count: 4,
            });
        }
        steps.push(PrereqStep::CraftItem {
            item: "wooden_pickaxe",
            count: 1,
        });
    }
    if needs_stone_pick {
        if inv.count("cobblestone") < 3 {
            steps.push(PrereqStep::GatherBlock {
                block: "cobblestone",
                count: 3,
            });
        }
        if !needs_wood_pick && inv.count("stick") < 2 {
            steps.push(PrereqStep::CraftItem {
                item: "stick",
                count: 4,
            });
        }
        steps.push(PrereqStep::CraftItem {
            item: "stone_pickaxe",
            count: 1,
        });
    }
    if needs_iron_pick {
        if inv.count("iron_ingot") < 3 {
            if inv.count("raw_iron") < 3 {
                steps.push(PrereqStep::GatherBlock {
                    block: "iron_ore",
                    count: 3,
                });
            }
            steps.push(PrereqStep::SmeltItem {
                input: "raw_iron",
                output: "iron_ingot",
                count: 3,
            });
        }
        if !needs_wood_pick && !needs_stone_pick && inv.count("stick") < 2 {
            steps.push(PrereqStep::CraftItem {
                item: "stick",
                count: 4,
            });
        }
        steps.push(PrereqStep::CraftItem {
            item: "iron_pickaxe",
            count: 1,
        });
    }
    if needs_diamond_pick {
        if inv.count("diamond") < 3 {
            steps.push(PrereqStep::GatherBlock {
                block: "diamond_ore",
                count: 3,
            });
        }
        if !needs_wood_pick && !needs_stone_pick && !needs_iron_pick && inv.count("stick") < 2 {
            steps.push(PrereqStep::CraftItem {
                item: "stick",
                count: 4,
            });
        }
        steps.push(PrereqStep::CraftItem {
            item: "diamond_pickaxe",
            count: 1,
        });
    }
    steps
}

fn count_logs(inv: &AgentInventory) -> u32 {
    inv.items
        .iter()
        .filter(|(k, _)| k.ends_with("_log") || k.ends_with("_stem"))
        .map(|(_, &v)| v)
        .sum()
}

fn count_planks(inv: &AgentInventory) -> u32 {
    inv.items
        .iter()
        .filter(|(k, _)| k.ends_with("_planks"))
        .map(|(_, &v)| v)
        .sum()
}

/// Attempts to craft `target_item` using real `pumpkin_data::recipes::RECIPES_CRAFTING`.
pub fn craft_from_inventory(target_item: &str, inv: &mut AgentInventory) -> Result<u32, String> {
    let target = normalize_key(target_item);
    let wanted_id = format!("minecraft:{target}");

    let mut last_missing: Option<String> = None;
    for recipe in RECIPES_CRAFTING {
        let (result, ingredients) = match recipe {
            CraftingRecipeTypes::CraftingShaped {
                key,
                pattern,
                result,
                ..
            } => {
                if result.id != wanted_id {
                    continue;
                }
                let mut ing = Vec::new();
                for row in *pattern {
                    for ch in row.chars() {
                        if ch == ' ' {
                            continue;
                        }
                        if let Some((_, t)) = key.iter().find(|(k, _)| *k == ch) {
                            ing.push(t.clone());
                        }
                    }
                }
                (result, ing)
            }
            CraftingRecipeTypes::CraftingShapeless {
                ingredients,
                result,
                ..
            } => {
                if result.id != wanted_id {
                    continue;
                }
                (result, ingredients.to_vec())
            }
            _ => continue,
        };

        // Match each ingredient against inventory items (without double-spending).
        let mut simulated = inv.clone();
        let mut ok = true;
        let mut missing_desc = String::new();
        for ing in &ingredients {
            if let Some(found) = find_matching_inv_item(ing, &simulated) {
                simulated.remove(&found, 1);
            } else {
                ok = false;
                missing_desc = describe_ingredient(ing);
                break;
            }
        }
        if ok {
            *inv = simulated;
            let count = u32::from(result.count.max(1));
            inv.add(&target, count);
            return Ok(count);
        }
        last_missing = Some(missing_desc);
    }

    match last_missing {
        Some(m) => Err(format!("missing ingredient {m} for {target}")),
        None => Err(format!("no crafting recipe found for {target}")),
    }
}

fn find_matching_inv_item(ing: &RecipeIngredientTypes, inv: &AgentInventory) -> Option<String> {
    for (name, &cnt) in &inv.items {
        if cnt == 0 {
            continue;
        }
        let Some(item) = Item::from_registry_key(name) else {
            continue;
        };
        let matched = match ing {
            RecipeIngredientTypes::Simple(s) => s.strip_prefix("minecraft:") == Some(item.registry_key),
            RecipeIngredientTypes::Tagged(tag_name) => item.is_tagged_with(tag_name).unwrap_or(false),
            RecipeIngredientTypes::OneOf(list) => list
                .iter()
                .any(|s| s.strip_prefix("minecraft:") == Some(item.registry_key)),
        };
        if matched {
            return Some(name.clone());
        }
    }
    None
}

fn describe_ingredient(ing: &RecipeIngredientTypes) -> String {
    match ing {
        RecipeIngredientTypes::Simple(s) => normalize_key(s),
        RecipeIngredientTypes::Tagged(t) => format!("#{t}"),
        RecipeIngredientTypes::OneOf(list) => list
            .first()
            .map(|s| normalize_key(s))
            .unwrap_or_else(|| "item".to_owned()),
    }
}

// ---------------------------------------------------------------------------
// Bounded Local A* Pathfinder
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GridPos {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

impl GridPos {
    #[must_use]
    pub const fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }

    #[must_use]
    pub fn manhattan(self, other: Self) -> i32 {
        (self.x - other.x).abs() + (self.y - other.y).abs() + (self.z - other.z).abs()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeapEntry {
    pos: GridPos,
    f_score: i32,
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other.f_score.cmp(&self.f_score)
    }
}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Computes a bounded local path using A* with:
/// - 1-block step-up (jump), up to 2-block safe drop,
/// - hard cap of `max_nodes` expansions and `MAX_ASTAR_RADIUS` horizontal range,
/// - `is_standable(pos)` returns true if feet & head are clear and floor is solid & safe (no lava/void).
pub fn find_local_path<F>(
    start: GridPos,
    goal: GridPos,
    max_nodes: usize,
    mut is_standable: F,
) -> Option<Vec<GridPos>>
where
    F: FnMut(GridPos) -> bool,
{
    if start == goal {
        return Some(vec![]);
    }
    let cap = max_nodes.clamp(16, MAX_ASTAR_NODES);
    let mut open = BinaryHeap::new();
    let mut came_from: HashMap<GridPos, GridPos> = HashMap::new();
    let mut g_score: HashMap<GridPos, i32> = HashMap::new();
    let mut closed: HashSet<GridPos> = HashSet::new();

    g_score.insert(start, 0);
    open.push(HeapEntry {
        pos: start,
        f_score: start.manhattan(goal),
    });

    let mut best_closest = start;
    let mut best_dist = start.manhattan(goal);
    let mut expanded = 0usize;

    while let Some(cur) = open.pop() {
        if !closed.insert(cur.pos) {
            continue;
        }
        let d_goal = cur.pos.manhattan(goal);
        if d_goal <= 1 {
            return Some(reconstruct_path(cur.pos, start, &came_from));
        }
        if d_goal < best_dist {
            best_dist = d_goal;
            best_closest = cur.pos;
        }
        expanded += 1;
        if expanded >= cap {
            break;
        }
        let cur_g = g_score.get(&cur.pos).copied().unwrap_or(i32::MAX / 2);

        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let nx = cur.pos.x + dx;
            let nz = cur.pos.z + dz;
            if (nx - start.x).abs() > MAX_ASTAR_RADIUS || (nz - start.z).abs() > MAX_ASTAR_RADIUS {
                continue;
            }
            for dy in [0, 1, -1, -2] {
                let next = GridPos::new(nx, cur.pos.y + dy, nz);
                if closed.contains(&next) || !is_standable(next) {
                    continue;
                }
                let move_cost = if dy == 1 { 2 } else if dy < 0 { 1 + (-dy) } else { 1 };
                let tentative = cur_g + move_cost;
                if tentative < *g_score.get(&next).unwrap_or(&(i32::MAX / 2)) {
                    came_from.insert(next, cur.pos);
                    g_score.insert(next, tentative);
                    open.push(HeapEntry {
                        pos: next,
                        f_score: tentative + next.manhattan(goal),
                    });
                }
                break;
            }
        }
    }

    if best_closest != start {
        Some(reconstruct_path(best_closest, start, &came_from))
    } else {
        None
    }
}

fn reconstruct_path(mut cur: GridPos, start: GridPos, came_from: &HashMap<GridPos, GridPos>) -> Vec<GridPos> {
    let mut rev = Vec::new();
    while cur != start {
        rev.push(cur);
        match came_from.get(&cur) {
            Some(&prev) => cur = prev,
            None => break,
        }
    }
    rev.reverse();
    rev
}

// ---------------------------------------------------------------------------
// Block-by-block Blueprint Generator (NO /fill!)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlueprintStep {
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub block: String,
}

/// Generates an ordered bottom-up sequence of individual blocks to place.
/// Clamps width/depth to `3..=12` and height to `3..=8` (matching `npc_text.rs`).
#[must_use]
pub fn generate_blueprint_steps(origin: GridPos, blueprint: &Value) -> Vec<BlueprintStep> {
    let size = blueprint.get("size").and_then(Value::as_array);
    let w = size
        .and_then(|a| a.first())
        .and_then(Value::as_i64)
        .unwrap_or(5)
        .clamp(3, 12) as i32;
    let h = size
        .and_then(|a| a.get(1))
        .and_then(Value::as_i64)
        .unwrap_or(4)
        .clamp(3, 8) as i32;
    let d = size
        .and_then(|a| a.get(2))
        .and_then(Value::as_i64)
        .unwrap_or(5)
        .clamp(3, 12) as i32;

    let wall_block = pick_blueprint_block(blueprint, &["oak_planks", "cobblestone", "stone"], "oak_planks");
    let pillar_block = pick_blueprint_block(blueprint, &["oak_log", "cobblestone", "stone"], &wall_block);
    let door_x = w / 2;

    let mut steps = Vec::with_capacity((w * d * 2 + (w + d) * 2 * h) as usize);

    // 1. Floor (y = 0)
    for x in 0..w {
        for z in 0..d {
            steps.push(BlueprintStep {
                x: origin.x + x,
                y: origin.y,
                z: origin.z + z,
                block: "cobblestone".to_owned(),
            });
        }
    }

    // 2. Walls bottom-up (y = 1..h)
    for y in 1..h {
        for x in 0..w {
            for z in 0..d {
                let on_edge = x == 0 || x == w - 1 || z == 0 || z == d - 1;
                if !on_edge {
                    continue;
                }
                // Doorway opening on front wall (z == 0)
                if z == 0 && x == door_x && (y == 1 || y == 2) {
                    if y == 1 {
                        steps.push(BlueprintStep {
                            x: origin.x + x,
                            y: origin.y + y,
                            z: origin.z + z,
                            block: "oak_door".to_owned(),
                        });
                    }
                    continue;
                }
                let is_corner = (x == 0 || x == w - 1) && (z == 0 || z == d - 1);
                let is_window = y == 2
                    && !is_corner
                    && ((z == d - 1 && x % 2 == 1) || ((x == 0 || x == w - 1) && z % 2 == 1));
                let block = if is_corner {
                    pillar_block.clone()
                } else if is_window {
                    "glass".to_owned()
                } else {
                    wall_block.clone()
                };
                steps.push(BlueprintStep {
                    x: origin.x + x,
                    y: origin.y + y,
                    z: origin.z + z,
                    block,
                });
            }
        }
    }

    // 3. Roof (y = h)
    for x in 0..w {
        for z in 0..d {
            steps.push(BlueprintStep {
                x: origin.x + x,
                y: origin.y + h,
                z: origin.z + z,
                block: wall_block.clone(),
            });
        }
    }

    // 4. Interior torch near back wall so mobs don't spawn inside
    if w >= 3 && d >= 3 && h >= 3 {
        steps.push(BlueprintStep {
            x: origin.x + 1,
            y: origin.y + 2,
            z: origin.z + d - 2,
            block: "torch".to_owned(),
        });
    }

    steps
}

fn pick_blueprint_block(blueprint: &Value, preferred: &[&str], fallback: &str) -> String {
    if let Some(mats) = blueprint.get("materials").and_then(Value::as_object) {
        for &p in preferred {
            if mats.contains_key(p) && Block::from_registry_key(p).is_some() {
                return p.to_owned();
            }
        }
        for k in mats.keys() {
            let norm = normalize_key(k);
            if Block::from_registry_key(&norm).is_some() {
                return norm;
            }
        }
    }
    fallback.to_owned()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_round_trip_matches_relay_config() {
        let raw = r#"{
            "schema_version": 1,
            "enabled": true,
            "auto_off_at_epoch": 0,
            "web_search_enabled": true,
            "providers": [
                {"priority": 1, "mode": "live_audio", "vendor": "gemini", "model": "gemini-live-1", "api_keys": ["k1"]},
                {"priority": 2, "mode": "text_only", "vendor": "openai_compatible", "model": "llama", "base_url": "https://x/v1", "api_keys": ["k2"]}
            ],
            "agents": [
                {"id": "chisa", "tag": "freedom_guide_npc", "name": "Chisa", "model_3d": "glb_chisa", "persona": "Free will.", "free_will_actions": true, "invulnerable": false}
            ]
        }"#;
        let cfg: AiAgentsConfig = serde_json::from_str(raw).unwrap();
        assert!(cfg.is_effectively_enabled());
        assert_eq!(cfg.active_agents().len(), 1);
        assert_eq!(cfg.active_agents()[0].effective_tag(), "freedom_guide_npc");
        assert_eq!(cfg.active_agents()[0].effective_model_3d(), "chisa");
        assert_eq!(cfg.providers.len(), 2);
        let re = serde_json::to_string(&cfg).unwrap();
        let cfg2: AiAgentsConfig = serde_json::from_str(&re).unwrap();
        assert_eq!(cfg2.agents.len(), 1);
        assert_eq!(cfg2.providers[1].vendor, "openai_compatible");
    }

    #[test]
    fn atomic_update_preserves_providers_and_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ai_agents.json");
        fs::write(
            &path,
            r#"{"schema_version":1,"enabled":false,"custom_flag":"keep","providers":[{"priority":1,"vendor":"gemini","api_keys":["dummy-test-key"]}],"agents":[{"id":"chisa","name":"Chisa","tag":"freedom_guide_npc"}]}"#,
        )
        .unwrap();

        let updated = update_enabled_atomic(&path, true, 123_456).unwrap();
        assert!(updated.enabled);
        assert_eq!(updated.auto_off_at_epoch, 123_456);
        let raw = fs::read_to_string(&path).unwrap();
        let val: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(val["custom_flag"], "keep");
        assert_eq!(val["providers"][0]["api_keys"][0], "dummy-test-key");
        assert_eq!(val["enabled"], true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn duration_parser_handles_minutes_hours_and_rejects_bad() {
        assert_eq!(parse_duration_minutes("30m"), Some(30));
        assert_eq!(parse_duration_minutes("2h"), Some(120));
        assert_eq!(parse_duration_minutes("15"), Some(15));
        assert_eq!(parse_duration_minutes("0m"), None);
        assert_eq!(parse_duration_minutes("abc"), None);
    }

    #[test]
    fn strict_op_verification_requires_both_perm_and_ops_json() {
        assert!(is_verified_op_entry(3, Some(3), 3));
        assert!(is_verified_op_entry(4, Some(4), 3));
        assert!(!is_verified_op_entry(3, None, 3));
        assert!(!is_verified_op_entry(3, Some(2), 3));
        assert!(!is_verified_op_entry(0, Some(4), 3));
    }

    #[test]
    fn prerequisite_resolver_blocks_bare_hand_diamond_mining() {
        let inv = AgentInventory::default();
        let steps = resolve_mining_prerequisites(&Block::DIAMOND_ORE, &inv);
        assert!(!steps.is_empty());
        assert!(steps.iter().any(|s| matches!(s, PrereqStep::GatherBlock { block: "oak_log", .. })));
        assert!(steps.iter().any(|s| matches!(s, PrereqStep::CraftItem { item: "wooden_pickaxe", .. })));
        assert!(steps.iter().any(|s| matches!(s, PrereqStep::CraftItem { item: "stone_pickaxe", .. })));
        assert!(steps.iter().any(|s| matches!(s, PrereqStep::CraftItem { item: "iron_pickaxe", .. })));

        let mut inv_iron = AgentInventory::default();
        inv_iron.add("iron_pickaxe", 1);
        assert!(resolve_mining_prerequisites(&Block::DIAMOND_ORE, &inv_iron).is_empty());
        assert!(!resolve_mining_prerequisites(&Block::OBSIDIAN, &inv_iron).is_empty());
    }

    #[test]
    fn prerequisite_resolver_allows_hand_mining_logs_and_dirt() {
        let inv = AgentInventory::default();
        assert!(resolve_mining_prerequisites(&Block::OAK_LOG, &inv).is_empty());
        assert!(resolve_mining_prerequisites(&Block::DIRT, &inv).is_empty());
    }

    #[test]
    fn craft_from_inventory_uses_pumpkin_data_recipes() {
        let mut inv = AgentInventory::default();
        inv.add("oak_log", 2);
        let crafted = craft_from_inventory("oak_planks", &mut inv).unwrap();
        assert_eq!(crafted, 4);
        assert_eq!(inv.count("oak_planks"), 4);
        assert_eq!(inv.count("oak_log"), 1);

        let crafted_sticks = craft_from_inventory("stick", &mut inv).unwrap();
        assert_eq!(crafted_sticks, 4);
        assert_eq!(inv.count("stick"), 4);
        assert!(craft_from_inventory("wooden_pickaxe", &mut inv).is_err());
    }

    #[test]
    fn astar_routes_around_wall_and_steps_up_one_block() {
        let start = GridPos::new(0, 64, 0);
        let goal = GridPos::new(4, 65, 0);
        // Wall blocking (2, 64, 0), forcing a detour via z=1, stepping up to y=65 at x=4.
        let path = find_local_path(start, goal, 128, |p| {
            if p.x == 2 && p.z == 0 {
                return false;
            }
            if p.x == 4 && p.z == 0 {
                return p.y == 65;
            }
            p.y == 64 && p.x >= -1 && p.x <= 5 && p.z >= -2 && p.z <= 2
        })
        .unwrap();
        assert!(!path.is_empty());
        assert!(!path.iter().any(|p| p.x == 2 && p.z == 0));
        let last = *path.last().unwrap();
        assert!(last.manhattan(goal) <= 1);
    }

    #[test]
    fn blueprint_clamps_dimensions_and_orders_bottom_up() {
        let bp = json!({"kind": "house", "size": [99, 20, 2], "materials": {"oak_planks": 80, "oak_log": 12}});
        let steps = generate_blueprint_steps(GridPos::new(10, 65, 20), &bp);
        assert!(!steps.is_empty());
        // Clamped to 12x8x3
        assert!(steps.iter().all(|s| s.x >= 10 && s.x < 22));
        assert!(steps.iter().all(|s| s.z >= 20 && s.z < 23));
        assert!(steps.iter().all(|s| s.y >= 65 && s.y <= 73));
        // Floor placed before roof
        assert_eq!(steps.first().unwrap().y, 65);
        assert!(steps.iter().any(|s| s.block == "oak_door"));
        assert!(steps.iter().any(|s| s.block == "torch"));
    }

    #[test]
    fn survival_helpers_classify_and_smelt_with_fuel() {
        assert!(is_log_block("oak_log"));
        assert!(is_log_block("minecraft:birch_log"));
        assert!(!is_log_block("stripped_oak_log"));
        assert!(is_ore_block("iron_ore"));
        assert!(is_ore_block("deepslate_diamond_ore"));
        assert!(is_crop_block("wheat"));
        assert!(is_station_block("furnace"));
        assert_eq!(crop_seed_for_block("wheat"), Some("wheat_seeds"));

        let mut inv = AgentInventory::default();
        inv.add("raw_iron", 3);
        inv.add("coal", 1);
        let (out, n, fuel) = smelt_from_inventory("raw_iron", 3, &mut inv).unwrap();
        assert_eq!(out, "iron_ingot");
        assert_eq!(n, 3);
        assert_eq!(fuel, "coal");
        assert_eq!(inv.count("iron_ingot"), 3);
        assert_eq!(inv.count("raw_iron"), 0);
        assert_eq!(inv.count("coal"), 0);

        // Missing fuel fails cleanly without consuming input.
        inv.add("beef", 2);
        assert!(smelt_from_inventory("beef", 2, &mut inv).is_err());
        assert_eq!(inv.count("beef"), 2);
    }
}
