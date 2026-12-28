//! Pure-Rust hot-reloadable Custom Feature Runtime ("Agent Studio") powered by Rhai.
//! Runs natively inside `libpumpkin.so` with zero JVM and zero WASM overhead on 32-bit armv7.
//! Strict per-hook execution budget (20k ops, depth 32, call stack 16) prevents TPS freezes.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use pumpkin_util::PermissionLvl;
use rhai::{AST, Dynamic, Engine, Map, Scope};
use serde::{Deserialize, Serialize};

use crate::entity::player::Player;
use crate::server::Server;

const MAX_ERRORS_BEFORE_DISABLE: u32 = 5;
const MAX_LOGS: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureManifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub enabled: bool,
    pub code: String,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub interval_secs: u64,
    #[serde(default)]
    pub error_count: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub updated_at_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FeatureLogEntry {
    pub timestamp_secs: u64,
    pub feature_id: String,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone)]
enum FeatureAction {
    SendChat { player: String, message: String },
    Broadcast { message: String },
    SendTitle { player: String, title: String, subtitle: String },
    SendActionBar { player: String, message: String },
    RunCmd { cmd: String },
    SpawnMob { entity: String, x: f64, y: f64, z: f64, name: String, hp: f64 },
    GiveItem { player: String, item: String, count: i64 },
    GiveXp { player: String, amount: i64 },
    GiveEffect { player: String, effect: String, secs: i64, amp: i64 },
    Teleport { player: String, x: f64, y: f64, z: f64 },
    SetGamerule { rule: String, value: String },
    ClearItem { player: String, item: String, count: i64 },
    ClearEffect { player: String, effect: String },
    SetBossbar { id: String, title: String, value: i64, max: i64, color: String },
    RemoveBossbar { id: String },
}

struct CompiledFeature {
    manifest: FeatureManifest,
    ast: Option<AST>,
    last_timer_secs: u64,
}

pub struct FeatureRuntime {
    features_dir: String,
    kv_path: String,
    features: Mutex<HashMap<String, CompiledFeature>>,
    kv: Arc<Mutex<HashMap<String, String>>>,
    logs: Mutex<VecDeque<FeatureLogEntry>>,
}

impl FeatureRuntime {
    pub fn new(features_dir: impl Into<String>) -> Self {
        let dir = features_dir.into();
        let kv_path = format!("{dir}/kv.json");
        let kv_map: HashMap<String, String> = fs::read_to_string(&kv_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let rt = Self {
            features_dir: dir,
            kv_path,
            features: Mutex::new(HashMap::new()),
            kv: Arc::new(Mutex::new(kv_map)),
            logs: Mutex::new(VecDeque::with_capacity(MAX_LOGS)),
        };
        rt.ensure_sample_feature();
        rt.reload_all();
        rt
    }

    /// Reads a value from the shared feature KV store (`features/kv.json`).
    pub fn kv_get(&self, key: &str) -> String {
        self.kv
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// Writes a value to the shared feature KV store and persists it to disk.
    pub fn kv_set(&self, key: &str, value: &str) {
        let mut map = self
            .kv
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert(key.to_string(), value.to_string());
        save_kv(&self.kv_path, &map);
    }

    fn build_sandboxed_engine(
        actions: Arc<Mutex<Vec<FeatureAction>>>,
        kv: Arc<Mutex<HashMap<String, String>>>,
        kv_path: String,
        default_player: String,
    ) -> Engine {
        let mut engine = Engine::new();
        engine.set_max_operations(20_000);
        engine.set_max_call_levels(16);
        engine.set_max_expr_depths(32, 32);
        engine.set_max_string_size(4096);
        engine.set_max_array_size(256);
        engine.set_max_map_size(128);

        let a = Arc::clone(&actions);
        let dp = default_player.clone();
        engine.register_fn("send_chat", move |msg: &str| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::SendChat {
                    player: dp.clone(),
                    message: msg.to_string(),
                });
        });

        let a = Arc::clone(&actions);
        engine.register_fn("send_chat_to", move |player: &str, msg: &str| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::SendChat {
                    player: player.to_string(),
                    message: msg.to_string(),
                });
        });

        let a = Arc::clone(&actions);
        engine.register_fn("broadcast", move |msg: &str| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::Broadcast {
                    message: msg.to_string(),
                });
        });

        let a = Arc::clone(&actions);
        let dp = default_player.clone();
        engine.register_fn("send_title", move |title: &str, subtitle: &str| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::SendTitle {
                    player: dp.clone(),
                    title: title.to_string(),
                    subtitle: subtitle.to_string(),
                });
        });

        let a = Arc::clone(&actions);
        let dp = default_player.clone();
        engine.register_fn("send_actionbar", move |msg: &str| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::SendActionBar {
                    player: dp.clone(),
                    message: msg.to_string(),
                });
        });

        let a = Arc::clone(&actions);
        engine.register_fn("run_cmd", move |cmd: &str| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::RunCmd {
                    cmd: cmd.to_string(),
                });
        });

        let a = Arc::clone(&actions);
        engine.register_fn(
            "spawn_mob",
            move |entity: &str, x: f64, y: f64, z: f64, name: &str, hp: f64| {
                a.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(FeatureAction::SpawnMob {
                        entity: entity.to_string(),
                        x,
                        y,
                        z,
                        name: name.to_string(),
                        hp,
                    });
            },
        );

        let a = Arc::clone(&actions);
        engine.register_fn("give_item", move |player: &str, item: &str, count: i64| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::GiveItem {
                    player: player.to_string(),
                    item: item.to_string(),
                    count: count.clamp(1, 64),
                });
        });

        let a = Arc::clone(&actions);
        engine.register_fn("give_xp", move |player: &str, amount: i64| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::GiveXp {
                    player: player.to_string(),
                    amount: amount.clamp(-10_000, 10_000),
                });
        });

        let a = Arc::clone(&actions);
        engine.register_fn(
            "give_effect",
            move |player: &str, effect: &str, secs: i64, amp: i64| {
                a.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(FeatureAction::GiveEffect {
                        player: player.to_string(),
                        effect: effect.to_string(),
                        secs: secs.clamp(1, 3600),
                        amp: amp.clamp(0, 10),
                    });
            },
        );

        let a = Arc::clone(&actions);
        engine.register_fn("teleport", move |player: &str, x: f64, y: f64, z: f64| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::Teleport {
                    player: player.to_string(),
                    x,
                    y,
                    z,
                });
        });

        let a = Arc::clone(&actions);
        engine.register_fn("set_gamerule", move |rule: &str, value: &str| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::SetGamerule {
                    rule: rule.to_string(),
                    value: value.to_string(),
                });
        });

        let a = Arc::clone(&actions);
        engine.register_fn("clear_item", move |player: &str, item: &str, count: i64| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::ClearItem {
                    player: player.to_string(),
                    item: item.to_string(),
                    count,
                });
        });

        let a = Arc::clone(&actions);
        engine.register_fn("clear_effect", move |player: &str, effect: &str| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::ClearEffect {
                    player: player.to_string(),
                    effect: effect.to_string(),
                });
        });

        let a = Arc::clone(&actions);
        engine.register_fn(
            "set_bossbar",
            move |id: &str, title: &str, value: i64, max: i64, color: &str| {
                a.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(FeatureAction::SetBossbar {
                        id: id.to_string(),
                        title: title.to_string(),
                        value,
                        max,
                        color: color.to_string(),
                    });
            },
        );

        let a = Arc::clone(&actions);
        engine.register_fn("remove_bossbar", move |id: &str| {
            a.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(FeatureAction::RemoveBossbar { id: id.to_string() });
        });

        let k = Arc::clone(&kv);
        engine.register_fn("kv_get", move |key: &str| -> String {
            k.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(key)
                .cloned()
                .unwrap_or_default()
        });

        let k = Arc::clone(&kv);
        let kp = kv_path.clone();
        engine.register_fn("kv_set", move |key: &str, value: &str| {
            let mut map = k.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(key.to_string(), value.to_string());
            save_kv(&kp, &map);
        });

        let k = Arc::clone(&kv);
        engine.register_fn("player_kv_get", move |player: &str, key: &str| -> String {
            let full = format!("p:{}:{key}", player.to_ascii_lowercase());
            k.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&full)
                .cloned()
                .unwrap_or_default()
        });

        let k = Arc::clone(&kv);
        let kp = kv_path;
        engine.register_fn("player_kv_set", move |player: &str, key: &str, value: &str| {
            let full = format!("p:{}:{key}", player.to_ascii_lowercase());
            let mut map = k.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(full, value.to_string());
            save_kv(&kp, &map);
        });

        engine.register_fn("now_secs", || now_secs() as i64);
        engine.register_fn("rand_int", |min: i64, max: i64| -> i64 {
            if min >= max {
                min
            } else {
                rand::random_range(min..=max)
            }
        });

        engine
    }

    pub fn ensure_sample_feature(&self) {
        let dir = Path::new(&self.features_dir);
        let _ = fs::create_dir_all(dir);
        let sample = dir.join("starter_kit.json");
        if sample.exists() {
            return;
        }
        let manifest = FeatureManifest {
            id: "starter_kit".into(),
            name: "Starter Kit (/kit)".into(),
            description: "Adds /kit starter command with a 24h cooldown per player.".into(),
            enabled: false,
            commands: vec!["kit".into()],
            interval_secs: 0,
            error_count: 0,
            last_error: None,
            updated_at_secs: now_secs(),
            code: r#"fn on_command(ctx) {
    let p = ctx.player;
    let last_str = player_kv_get(p, "kit_last");
    let now = now_secs();
    if last_str != "" {
        let last = parse_int(last_str);
        if now - last < 86400 {
            let hrs = (86400 - (now - last)) / 3600;
            send_chat("§eYour /kit cooldown has " + hrs + "h remaining.");
            return true;
        }
    }
    give_item(p, "stone_sword", 1);
    give_item(p, "bread", 8);
    give_item(p, "torch", 16);
    player_kv_set(p, "kit_last", "" + now);
    send_chat("§aStarter kit claimed! Enjoy your adventure.");
    true
}
"#
            .into(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&manifest) {
            let _ = fs::write(sample, json);
        }
    }

    fn log(&self, feature_id: &str, level: &str, message: impl Into<String>) {
        let entry = FeatureLogEntry {
            timestamp_secs: now_secs(),
            feature_id: feature_id.to_string(),
            level: level.to_string(),
            message: message.into(),
        };
        if level == "ERROR" {
            tracing::warn!("[Feature:{}] {}", entry.feature_id, entry.message);
        } else {
            tracing::info!("[Feature:{}] {}", entry.feature_id, entry.message);
        }
        let mut logs = self
            .logs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if logs.len() >= MAX_LOGS {
            logs.pop_front();
        }
        logs.push_back(entry);
    }

    pub fn validate_code(code: &str) -> Result<AST, String> {
        let engine = Engine::new();
        engine.compile(code).map_err(|e| e.to_string())
    }

    pub fn reload_all(&self) -> usize {
        let dir = Path::new(&self.features_dir);
        let _ = fs::create_dir_all(dir);
        let mut map = self
            .features
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.clear();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().is_some_and(|e| e == "json")
                    && p.file_name().is_some_and(|n| n != "kv.json")
                    && let Ok(text) = fs::read_to_string(&p)
                    && let Ok(mut manifest) = serde_json::from_str::<FeatureManifest>(&text)
                {
                    let compiled = match Self::validate_code(&manifest.code) {
                        Ok(ast) => {
                            manifest.last_error = None;
                            Some(ast)
                        }
                        Err(err) => {
                            manifest.last_error = Some(err.clone());
                            manifest.enabled = false;
                            None
                        }
                    };
                    map.insert(
                        manifest.id.clone(),
                        CompiledFeature {
                            manifest,
                            ast: compiled,
                            last_timer_secs: now_secs(),
                        },
                    );
                }
            }
        }
        map.len()
    }

    pub fn reload_one(&self, id: &str) -> Result<FeatureManifest, String> {
        let path = self.manifest_path(id)?;
        let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let mut manifest: FeatureManifest =
            serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let ast = Self::validate_code(&manifest.code).map_err(|e| {
            self.log(&manifest.id, "ERROR", format!("Compile error: {e}"));
            e
        })?;
        manifest.error_count = 0;
        manifest.last_error = None;
        let out = manifest.clone();
        self.features
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                manifest.id.clone(),
                CompiledFeature {
                    manifest,
                    ast: Some(ast),
                    last_timer_secs: now_secs(),
                },
            );
        self.log(id, "INFO", "Reloaded successfully.");
        Ok(out)
    }

    fn manifest_path(&self, id: &str) -> Result<std::path::PathBuf, String> {
        let safe_id: String = id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if safe_id.is_empty() {
            return Err("feature id must contain alphanumeric characters".into());
        }
        Ok(Path::new(&self.features_dir).join(format!("{safe_id}.json")))
    }

    pub fn upsert(&self, mut manifest: FeatureManifest) -> Result<FeatureManifest, String> {
        let path = self.manifest_path(&manifest.id)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let ast = Self::validate_code(&manifest.code).map_err(|e| {
            self.log(&manifest.id, "ERROR", format!("Compile error: {e}"));
            e
        })?;
        manifest.id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&manifest.id)
            .to_string();
        manifest.error_count = 0;
        manifest.last_error = None;
        manifest.updated_at_secs = now_secs();
        let json = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        fs::write(&path, json).map_err(|e| e.to_string())?;
        let out = manifest.clone();
        self.features
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                manifest.id.clone(),
                CompiledFeature {
                    manifest,
                    ast: Some(ast),
                    last_timer_secs: now_secs(),
                },
            );
        self.log(&out.id, "INFO", "Saved and hot-reloaded.");
        Ok(out)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<FeatureManifest, String> {
        let path = self.manifest_path(id)?;
        let mut map = self
            .features
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = map
            .get_mut(id)
            .ok_or_else(|| format!("feature '{id}' not found"))?;
        if enabled && entry.ast.is_none() {
            let ast = Self::validate_code(&entry.manifest.code)?;
            entry.ast = Some(ast);
        }
        entry.manifest.enabled = enabled;
        if enabled {
            entry.manifest.error_count = 0;
            entry.manifest.last_error = None;
        }
        entry.manifest.updated_at_secs = now_secs();
        let json = serde_json::to_string_pretty(&entry.manifest).map_err(|e| e.to_string())?;
        fs::write(&path, json).map_err(|e| e.to_string())?;
        let out = entry.manifest.clone();
        drop(map);
        self.log(id, "INFO", if enabled { "Enabled" } else { "Disabled" });
        Ok(out)
    }

    pub fn delete(&self, id: &str) -> Result<bool, String> {
        let path = self.manifest_path(id)?;
        let removed_file = fs::remove_file(&path).is_ok();
        let removed_mem = self
            .features
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id)
            .is_some();
        if removed_file || removed_mem {
            self.log(id, "INFO", "Deleted.");
        }
        Ok(removed_file || removed_mem)
    }

    pub fn list(&self) -> Vec<FeatureManifest> {
        let mut out: Vec<FeatureManifest> = self
            .features
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|c| c.manifest.clone())
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub fn list_logs(&self) -> Vec<FeatureLogEntry> {
        self.logs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    fn record_runtime_error(&self, id: &str, err: String) {
        self.log(id, "ERROR", err.clone());
        let mut disabled = false;
        if let Ok(path) = self.manifest_path(id) {
            let mut map = self
                .features
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = map.get_mut(id) {
                entry.manifest.error_count += 1;
                entry.manifest.last_error = Some(err);
                if entry.manifest.error_count >= MAX_ERRORS_BEFORE_DISABLE {
                    entry.manifest.enabled = false;
                    disabled = true;
                }
                if let Ok(json) = serde_json::to_string_pretty(&entry.manifest) {
                    let _ = fs::write(&path, json);
                }
            }
        }
        if disabled {
            self.log(id, "ERROR", "Auto-disabled after 5 consecutive runtime errors.");
        }
    }

    fn run_hook(
        &self,
        server: &Arc<Server>,
        hook_name: &str,
        default_player: &str,
        ctx: Map,
        command_match: Option<&str>,
    ) -> bool {
        let targets: Vec<(String, AST)> = {
            let now = now_secs();
            let mut map = self
                .features
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut list = Vec::new();
            for entry in map.values_mut() {
                if !entry.manifest.enabled {
                    continue;
                }
                let Some(ref ast) = entry.ast else {
                    continue;
                };
                if let Some(cmd_name) = command_match {
                    let matches = entry
                        .manifest
                        .commands
                        .iter()
                        .any(|c| c.trim_start_matches('/').eq_ignore_ascii_case(cmd_name));
                    if !matches {
                        continue;
                    }
                }
                if hook_name == "on_timer" || hook_name == "on_tick" {
                    let interval = entry.manifest.interval_secs;
                    if interval == 0 || now.saturating_sub(entry.last_timer_secs) < interval {
                        continue;
                    }
                    entry.last_timer_secs = now;
                }
                list.push((entry.manifest.id.clone(), ast.clone()));
            }
            list
        };

        let mut handled = false;
        let alias = match hook_name {
            "on_player_join" => Some("on_join"),
            "on_timer" => Some("on_tick"),
            _ => None,
        };
        for (id, ast) in targets {
            let actions = Arc::new(Mutex::new(Vec::new()));
            let engine = Self::build_sandboxed_engine(
                Arc::clone(&actions),
                Arc::clone(&self.kv),
                self.kv_path.clone(),
                default_player.to_string(),
            );
            let mut scope = Scope::new();
            let mut res = engine.call_fn::<Dynamic>(&mut scope, &ast, hook_name, (ctx.clone(),));
            if let Err(ref err) = res
                && err.to_string().contains("Function not found")
                && let Some(alt) = alias
            {
                res = engine.call_fn::<Dynamic>(&mut scope, &ast, alt, (ctx.clone(),));
            }
            match res {
                Ok(val) => {
                    if val.as_bool().unwrap_or(false) {
                        handled = true;
                    }
                }
                Err(err) => {
                    let err_str = err.to_string();
                    if !err_str.contains("Function not found") {
                        self.record_runtime_error(&id, format!("{hook_name}: {err_str}"));
                    }
                }
            }
            let queued = std::mem::take(
                &mut *actions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            execute_actions(server, queued);
        }
        handled
    }
}

fn execute_actions(server: &Arc<Server>, actions: Vec<FeatureAction>) {
    if actions.is_empty() {
        return;
    }
    let dispatcher = server.command_dispatcher.load();
    let console = crate::command::CommandSender::Console.into_source(server);
    for action in actions {
        match action {
            FeatureAction::SendChat { player, message } => {
                if let Some(p) = server.get_player_by_name(&player) {
                    p.send_system_message(&pumpkin_util::text::TextComponent::text(message));
                }
            }
            FeatureAction::Broadcast { message } => {
                let tc = pumpkin_util::text::TextComponent::text(message);
                for p in server.get_all_players() {
                    p.send_system_message(&tc);
                }
            }
            FeatureAction::SendTitle { player, title, subtitle } => {
                let safe_t = title.replace('"', "");
                let safe_s = subtitle.replace('"', "");
                dispatcher.handle_command(&console, &format!("title {player} title \"{safe_t}\""));
                if !safe_s.is_empty() {
                    dispatcher.handle_command(
                        &console,
                        &format!("title {player} subtitle \"{safe_s}\""),
                    );
                }
            }
            FeatureAction::SendActionBar { player, message } => {
                let safe = message.replace('"', "");
                dispatcher.handle_command(
                    &console,
                    &format!("title {player} actionbar \"{safe}\""),
                );
            }
            FeatureAction::RunCmd { cmd } => {
                let clean = cmd.trim().trim_start_matches('/');
                if !clean.is_empty() {
                    dispatcher.handle_command(&console, clean);
                }
            }
            FeatureAction::SpawnMob { entity, x, y, z, name, hp } => {
                let safe_entity = entity.trim().trim_start_matches("minecraft:");
                let mut nbt = Vec::new();
                if !name.is_empty() {
                    let safe_n = name.replace('"', "");
                    nbt.push(format!("CustomName:'\"{safe_n}\"',CustomNameVisible:1b"));
                }
                if hp > 0.0 {
                    nbt.push(format!("Health:{hp:.1}f"));
                }
                let nbt_str = if nbt.is_empty() {
                    String::new()
                } else {
                    format!(" {{{}}}", nbt.join(","))
                };
                dispatcher.handle_command(
                    &console,
                    &format!("summon {safe_entity} {x:.1} {y:.1} {z:.1}{nbt_str}"),
                );
            }
            FeatureAction::GiveItem { player, item, count } => {
                dispatcher.handle_command(&console, &format!("give {player} {item} {count}"));
            }
            FeatureAction::GiveXp { player, amount } => {
                dispatcher.handle_command(&console, &format!("xp add {player} {amount} points"));
            }
            FeatureAction::GiveEffect { player, effect, secs, amp } => {
                dispatcher.handle_command(
                    &console,
                    &format!("effect give {player} {effect} {secs} {amp}"),
                );
            }
            FeatureAction::Teleport { player, x, y, z } => {
                dispatcher.handle_command(&console, &format!("tp {player} {x:.1} {y:.1} {z:.1}"));
            }
            FeatureAction::SetGamerule { rule, value } => {
                dispatcher.handle_command(&console, &format!("gamerule {rule} {value}"));
            }
            FeatureAction::ClearItem { player, item, count } => {
                if count > 0 {
                    dispatcher.handle_command(&console, &format!("clear {player} {item} {count}"));
                } else {
                    dispatcher.handle_command(&console, &format!("clear {player} {item}"));
                }
            }
            FeatureAction::ClearEffect { player, effect } => {
                if effect.trim().is_empty() || effect.eq_ignore_ascii_case("all") {
                    dispatcher.handle_command(&console, &format!("effect clear {player}"));
                } else {
                    dispatcher.handle_command(&console, &format!("effect clear {player} {effect}"));
                }
            }
            FeatureAction::SetBossbar { id, title, value, max, color } => {
                let ns = if id.contains(':') { id } else { format!("feature:{id}") };
                let safe_t = title.replace('"', "");
                let safe_c = match color.to_ascii_lowercase().as_str() {
                    "blue" | "green" | "pink" | "purple" | "red" | "white" | "yellow" => {
                        color.to_ascii_lowercase()
                    }
                    _ => "red".to_string(),
                };
                dispatcher.handle_command(&console, &format!("bossbar add {ns} \"{safe_t}\""));
                dispatcher.handle_command(&console, &format!("bossbar set {ns} name \"{safe_t}\""));
                dispatcher.handle_command(&console, &format!("bossbar set {ns} color {safe_c}"));
                dispatcher.handle_command(&console, &format!("bossbar set {ns} max {}", max.max(1)));
                dispatcher.handle_command(&console, &format!("bossbar set {ns} value {}", value.max(0)));
                dispatcher.handle_command(&console, &format!("bossbar set {ns} players @a"));
            }
            FeatureAction::RemoveBossbar { id } => {
                let ns = if id.contains(':') { id } else { format!("feature:{id}") };
                dispatcher.handle_command(&console, &format!("bossbar remove {ns}"));
            }
        }
    }
}

pub fn dispatch_damage(server: &Arc<Server>, victim: &str, attacker: &str, damage: f32, damage_type: &str) {
    let mut ctx = Map::new();
    ctx.insert("victim".into(), Dynamic::from(victim.to_string()));
    ctx.insert("attacker".into(), Dynamic::from(attacker.to_string()));
    ctx.insert("damage".into(), Dynamic::from(f64::from(damage)));
    ctx.insert("damage_type".into(), Dynamic::from(damage_type.to_string()));
    crate::pocket::POCKET
        .features
        .run_hook(server, "on_damage", victim, ctx, None);
}

pub fn dispatch_command(server: &Arc<Server>, player: &Player, raw_cmd: &str) -> bool {
    let trimmed = raw_cmd.trim().trim_start_matches('/');
    let mut parts = trimmed.split_whitespace();
    let Some(cmd_name) = parts.next() else {
        return false;
    };
    let args: Vec<Dynamic> = parts.map(|s| Dynamic::from(s.to_string())).collect();
    let pos = player.living_entity.entity.pos.load();
    let mut ctx = Map::new();
    ctx.insert("player".into(), Dynamic::from(player.gameprofile.name.clone()));
    ctx.insert(
        "is_op".into(),
        Dynamic::from(player.permission_lvl.load() >= PermissionLvl::Two),
    );
    ctx.insert("command".into(), Dynamic::from(cmd_name.to_string()));
    ctx.insert("args".into(), Dynamic::from(args));
    ctx.insert("x".into(), Dynamic::from(pos.x));
    ctx.insert("y".into(), Dynamic::from(pos.y));
    ctx.insert("z".into(), Dynamic::from(pos.z));
    crate::pocket::POCKET
        .features
        .run_hook(server, "on_command", &player.gameprofile.name, ctx, Some(cmd_name))
}

pub fn dispatch_player_join(server: &Arc<Server>, player: &Player) {
    let pos = player.living_entity.entity.pos.load();
    let mut ctx = Map::new();
    ctx.insert("player".into(), Dynamic::from(player.gameprofile.name.clone()));
    ctx.insert("x".into(), Dynamic::from(pos.x));
    ctx.insert("y".into(), Dynamic::from(pos.y));
    ctx.insert("z".into(), Dynamic::from(pos.z));
    crate::pocket::POCKET
        .features
        .run_hook(server, "on_player_join", &player.gameprofile.name, ctx, None);
}

pub fn dispatch_player_death(server: &Arc<Server>, player: &Player, killer: &str) {
    let pos = player.living_entity.entity.pos.load();
    let mut ctx = Map::new();
    ctx.insert("player".into(), Dynamic::from(player.gameprofile.name.clone()));
    ctx.insert("killer".into(), Dynamic::from(killer.to_string()));
    ctx.insert("x".into(), Dynamic::from(pos.x));
    ctx.insert("y".into(), Dynamic::from(pos.y));
    ctx.insert("z".into(), Dynamic::from(pos.z));
    crate::pocket::POCKET
        .features
        .run_hook(server, "on_player_death", &player.gameprofile.name, ctx, None);
}

pub fn dispatch_mob_kill(server: &Arc<Server>, player: &Player, entity_name: &str, x: f64, y: f64, z: f64) {
    let mut ctx = Map::new();
    ctx.insert("player".into(), Dynamic::from(player.gameprofile.name.clone()));
    ctx.insert("entity".into(), Dynamic::from(entity_name.to_string()));
    ctx.insert("x".into(), Dynamic::from(x));
    ctx.insert("y".into(), Dynamic::from(y));
    ctx.insert("z".into(), Dynamic::from(z));
    crate::pocket::POCKET
        .features
        .run_hook(server, "on_mob_kill", &player.gameprofile.name, ctx, None);
}

pub fn dispatch_block_break(server: &Arc<Server>, player: &Player, block_name: &str, x: i32, y: i32, z: i32) {
    let mut ctx = Map::new();
    ctx.insert("player".into(), Dynamic::from(player.gameprofile.name.clone()));
    ctx.insert("block".into(), Dynamic::from(block_name.to_string()));
    ctx.insert("x".into(), Dynamic::from(i64::from(x)));
    ctx.insert("y".into(), Dynamic::from(i64::from(y)));
    ctx.insert("z".into(), Dynamic::from(i64::from(z)));
    crate::pocket::POCKET
        .features
        .run_hook(server, "on_block_break", &player.gameprofile.name, ctx, None);
}

pub fn dispatch_block_place(server: &Arc<Server>, player: &Player, block_name: &str, x: i32, y: i32, z: i32) {
    let mut ctx = Map::new();
    ctx.insert("player".into(), Dynamic::from(player.gameprofile.name.clone()));
    ctx.insert("block".into(), Dynamic::from(block_name.to_string()));
    ctx.insert("x".into(), Dynamic::from(i64::from(x)));
    ctx.insert("y".into(), Dynamic::from(i64::from(y)));
    ctx.insert("z".into(), Dynamic::from(i64::from(z)));
    crate::pocket::POCKET
        .features
        .run_hook(server, "on_block_place", &player.gameprofile.name, ctx, None);
}

pub fn dispatch_chat(server: &Arc<Server>, player: &Player, message: &str) {
    let mut ctx = Map::new();
    ctx.insert("player".into(), Dynamic::from(player.gameprofile.name.clone()));
    ctx.insert("message".into(), Dynamic::from(message.to_string()));
    crate::pocket::POCKET
        .features
        .run_hook(server, "on_chat", &player.gameprofile.name, ctx, None);
}

pub fn dispatch_timers(server: &Arc<Server>) {
    let players: Vec<Dynamic> = server
        .get_all_players()
        .into_iter()
        .map(|p| Dynamic::from(p.gameprofile.name.clone()))
        .collect();
    let mut ctx = Map::new();
    ctx.insert("online_count".into(), Dynamic::from(players.len() as i64));
    ctx.insert("players".into(), Dynamic::from(players));
    crate::pocket::POCKET
        .features
        .run_hook(server, "on_timer", "", ctx, None);
}

fn save_kv(path: &str, map: &HashMap<String, String>) {
    if let Some(parent) = Path::new(path).parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(map) {
        let _ = fs::write(path, json);
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
