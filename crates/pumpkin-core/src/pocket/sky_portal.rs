//! Native ultra-lightweight Sky Spawn two-way portal, fixed Survival Exit portal
//! (with 15-block anti-trap safe zone), and auto-greeting mannequin NPC (`glb_chisa`).
//!
//! Designed for low tick overhead on Galaxy A6+ (`armv7`):
//! - Portal AABB checks run every 5 ticks (250 ms) only while Overworld players are online.
//! - Ambient frame particles emit every 15 ticks (750 ms) only if a player is within 32 blocks.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use pumpkin_data::data_component_impl::{ProfileImpl, ProfileProperty};
use pumpkin_data::entity::EntityType;
use pumpkin_data::particle::Particle;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::entity::EntityBase;
use crate::entity::decoration::mannequin::MannequinEntity;
use crate::entity::player::TitleMode;
use crate::entity::r#type::from_type;
use crate::server::Server;
use crate::world::World;

pub const GUIDE_NPC_TAG: &str = "freedom_guide_npc";
const DEFAULT_MODEL_TAG: &str = "glb_chisa";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortalBox {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub rx: f64,
    pub ry: f64,
    pub rz: f64,
    pub arrival_x: f64,
    pub arrival_y: f64,
    pub arrival_z: f64,
    pub arrival_yaw: f32,
}

impl PortalBox {
    #[must_use]
    pub fn contains(&self, pos: Vector3<f64>) -> bool {
        (pos.x - self.x).abs() <= self.rx
            && (pos.y - self.y).abs() <= self.ry
            && (pos.z - self.z).abs() <= self.rz
    }

    #[must_use]
    pub fn arrival_pos(&self) -> Vector3<f64> {
        Vector3::new(self.arrival_x, self.arrival_y, self.arrival_z)
    }

    #[must_use]
    pub fn center(&self) -> Vector3<f64> {
        Vector3::new(self.x, self.y, self.z)
    }

    fn dist_sq_to(&self, pos: Vector3<f64>) -> f64 {
        let dx = pos.x - self.x;
        let dy = pos.y - self.y;
        let dz = pos.z - self.z;
        dx * dx + dy * dy + dz * dz
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NpcConfig {
    pub enabled: bool,
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw: f32,
    pub model_tag: String,
    pub first_title: String,
    pub first_subtitle: String,
    pub return_title: String,
    pub return_subtitle: String,
}

impl Default for NpcConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            name: "§6§lFreedom Guide".to_owned(),
            x: 3.5,
            y: 65.0,
            z: 43.5,
            yaw: 45.0,
            model_tag: DEFAULT_MODEL_TAG.to_owned(),
            first_title: "§6§lWELCOME TO FREEDOM SMP".to_owned(),
            first_subtitle: "§eYour survival journey begins!".to_owned(),
            return_title: "§b§lSURVIVAL WORLD".to_owned(),
            return_subtitle: "§7Welcome back, adventurer!".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SkyPortalConfig {
    pub enabled: bool,
    pub sky_portal: PortalBox,
    pub survival_exit: PortalBox,
    pub exit_safezone_radius: i32,
    pub npc: NpcConfig,
    pub cooldown_secs: u64,
}

impl Default for SkyPortalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sky_portal: PortalBox {
                x: 0.5,
                y: 178.0,
                z: -18.5,
                rx: 2.5,
                ry: 3.0,
                rz: 1.5,
                arrival_x: 0.5,
                arrival_y: 177.0,
                arrival_z: -13.5,
                arrival_yaw: 0.0,
            },
            survival_exit: PortalBox {
                x: 0.5,
                y: 66.0,
                z: 38.5,
                rx: 2.5,
                ry: 3.0,
                rz: 1.5,
                arrival_x: 0.5,
                arrival_y: 65.0,
                arrival_z: 42.5,
                arrival_yaw: 0.0,
            },
            exit_safezone_radius: 15,
            npc: NpcConfig::default(),
            cooldown_secs: 3,
        }
    }
}

pub struct SkyPortalManager {
    config_path: String,
    visited_path: String,
    config: RwLock<SkyPortalConfig>,
    greeted_players: Mutex<HashSet<String>>,
    cooldowns: Mutex<HashMap<Uuid, Instant>>,
    tick_counter: AtomicU64,
}

fn write_atomic(path: &str, json: &str) -> Result<(), String> {
    let p = Path::new(path);
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
    }
    let tmp = format!("{path}.tmp");
    fs::write(&tmp, json).map_err(|e| format!("write tmp failed: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename failed: {e}")
    })
}

fn load_config(path: &str) -> SkyPortalConfig {
    if let Ok(raw) = fs::read_to_string(path)
        && let Ok(cfg) = serde_json::from_str::<SkyPortalConfig>(&raw)
    {
        return cfg;
    }
    let def = SkyPortalConfig::default();
    if let Ok(json) = serde_json::to_string_pretty(&def) {
        let _ = write_atomic(path, &json);
    }
    def
}

fn load_visited(path: &str) -> HashSet<String> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<HashSet<String>>(&raw).ok())
        .unwrap_or_default()
}

fn overworld(server: &Arc<Server>) -> Option<Arc<World>> {
    server
        .worlds
        .load()
        .iter()
        .find(|w| w.dimension.minecraft_name == "minecraft:overworld")
        .cloned()
}

fn spawn_portal_ring(world: &World, portal: &PortalBox, tick: u64) {
    let angle = ((tick / 15) as f64) * 0.85;
    let offsets = [
        (portal.rx * 0.85 * angle.cos(), -1.0 + (angle.sin() * 0.8), 0.0),
        (portal.rx * 0.85 * (angle + std::f64::consts::PI).cos(), 1.0 - (angle.sin() * 0.8), 0.0),
        (-portal.rx * 0.75, 0.2, 0.0),
        (portal.rx * 0.75, 0.2, 0.0),
    ];
    for (i, (dx, dy, dz)) in offsets.into_iter().enumerate() {
        let p = Vector3::new(portal.x + dx, portal.y + dy, portal.z + dz);
        let particle = if i % 2 == 0 {
            Particle::EndRod
        } else {
            Particle::SoulFireFlame
        };
        world.spawn_particle(p, Vector3::new(0.15, 0.2, 0.15), 0.01, 2, particle);
    }
}

fn forward_offset(yaw_deg: f32, dist: f64) -> (f64, f64) {
    let rad = f64::from(yaw_deg).to_radians();
    (-rad.sin() * dist, rad.cos() * dist)
}

impl SkyPortalManager {
    #[must_use]
    pub fn load(config_path: impl Into<String>, visited_path: impl Into<String>) -> Self {
        let config_path = config_path.into();
        let visited_path = visited_path.into();
        let config = load_config(&config_path);
        let greeted_players = load_visited(&visited_path);
        Self {
            config_path,
            visited_path,
            config: RwLock::new(config),
            greeted_players: Mutex::new(greeted_players),
            cooldowns: Mutex::new(HashMap::new()),
            tick_counter: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub fn cfg(&self) -> SkyPortalConfig {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn save_cfg(&self, cfg: &SkyPortalConfig) -> Result<(), String> {
        let json =
            serde_json::to_string_pretty(cfg).map_err(|e| format!("serialize failed: {e}"))?;
        write_atomic(&self.config_path, &json)
    }

    fn save_visited_locked(&self, set: &HashSet<String>) {
        if let Ok(json) = serde_json::to_string_pretty(set) {
            let _ = write_atomic(&self.visited_path, &json);
        }
    }

    pub fn reload(&self) -> SkyPortalConfig {
        let cfg = load_config(&self.config_path);
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg.clone();
        cfg
    }

    /// Returns true when `(x, z)` is inside the protected area around the Survival Exit Portal.
    #[must_use]
    pub fn is_in_exit_safezone(&self, x: i32, z: i32) -> bool {
        let guard = self
            .config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.enabled || guard.exit_safezone_radius <= 0 {
            return false;
        }
        let cx = guard.survival_exit.x.floor() as i32;
        let cz = guard.survival_exit.z.floor() as i32;
        (x - cx).abs() <= guard.exit_safezone_radius && (z - cz).abs() <= guard.exit_safezone_radius
    }

    /// Returns true when `(x, z)` is inside the Sky Island Spawn protection radius (24 blocks).
    #[must_use]
    pub fn is_in_sky_spawn_safezone(&self, x: i32, z: i32) -> bool {
        let guard = self
            .config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.enabled {
            return false;
        }
        let cx = guard.sky_portal.x.floor() as i32;
        let cz = guard.sky_portal.z.floor() as i32;
        (x - cx).abs() <= 24 && (z - cz).abs() <= 24
    }

    /// Returns the preferred `/spawn` destination on the Sky Island Spawn Plaza.
    #[must_use]
    pub fn spawn_destination(&self) -> (Vector3<f64>, f32) {
        let guard = self
            .config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.enabled {
            (guard.sky_portal.arrival_pos(), guard.sky_portal.arrival_yaw)
        } else {
            (Vector3::new(0.5, 177.0, 0.5), 0.0)
        }
    }

    /// Called from the main server tick loop; executes portal checks every 5 ticks
    /// and ambient particles every 15 ticks when a player is within 32 blocks.
    pub fn tick_portals(&self, server: &Arc<Server>) {
        let tick = self.tick_counter.fetch_add(1, Ordering::Relaxed);
        if tick % 5 != 0 {
            return;
        }
        let Some(world) = overworld(server) else {
            return;
        };
        let players = world.players.load();
        if players.is_empty() {
            return;
        }
        let cfg = self.cfg();
        if !cfg.enabled {
            return;
        }
        let now = Instant::now();
        let cooldown = Duration::from_secs(cfg.cooldown_secs.max(1));
        let emit_particles = tick % 15 == 0;
        let mut sky_near = false;
        let mut exit_near = false;

        for player in players.iter() {
            let pos = player.living_entity.entity.pos.load();
            if emit_particles {
                if !sky_near && cfg.sky_portal.dist_sq_to(pos) <= 1024.0 {
                    sky_near = true;
                }
                if !exit_near && cfg.survival_exit.dist_sq_to(pos) <= 1024.0 {
                    exit_near = true;
                }
            }
            let pid = player.gameprofile.id;
            let on_cooldown = self
                .cooldowns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&pid)
                .is_some_and(|t| now.duration_since(*t) < cooldown);
            if on_cooldown {
                continue;
            }

            if cfg.sky_portal.contains(pos) {
                self.record_cooldown(pid, now);
                let arr = cfg.survival_exit.arrival_pos();
                EntityBase::teleport(
                    player.as_ref(),
                    arr,
                    Some(cfg.survival_exit.arrival_yaw),
                    Some(0.0),
                    world.clone(),
                );
                world.play_sound_raw(
                    Sound::BlockAmethystBlockChime as u16,
                    SoundCategory::Blocks,
                    &arr,
                    1.0,
                    1.15,
                );
                world.play_sound_raw(
                    Sound::EntityEndermanTeleport as u16,
                    SoundCategory::Players,
                    &arr,
                    0.85,
                    1.0,
                );
                let burst_pos = Vector3::new(arr.x, arr.y + 1.1, arr.z);
                world.spawn_particle(
                    burst_pos,
                    Vector3::new(0.6, 0.9, 0.6),
                    0.06,
                    20,
                    Particle::EndRod,
                );
                world.spawn_particle(
                    burst_pos,
                    Vector3::new(0.7, 0.9, 0.7),
                    0.3,
                    24,
                    Particle::Enchant,
                );

                // Greeting NPC response (first visit vs returning player)
                let uname_key = player.gameprofile.name.to_ascii_lowercase();
                let is_first = {
                    let mut visited = self
                        .greeted_players
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if visited.insert(uname_key) {
                        self.save_visited_locked(&visited);
                        true
                    } else {
                        false
                    }
                };
                player.send_title_animation(10, 60, 15);
                let ai_greeted = super::npc_hook::on_portal_arrive(
                    &player.gameprofile.name,
                    is_first,
                    burst_pos.x,
                    burst_pos.y,
                    burst_pos.z,
                );
                if is_first {
                    player.show_title(&TextComponent::text(cfg.npc.first_title.clone()), &TitleMode::Title);
                    player.show_title(
                        &TextComponent::text(cfg.npc.first_subtitle.clone()),
                        &TitleMode::SubTitle,
                    );
                    if !ai_greeted {
                        player.send_system_message(&TextComponent::text(format!(
                            "{} §7» §fWelcome, §e{}§f! Your survival adventure starts here. Step past the §a{} block§f safe zone to build, mine & PvP!",
                            cfg.npc.name, player.gameprofile.name, cfg.exit_safezone_radius
                        )));
                    }
                } else {
                    player.show_title(&TextComponent::text(cfg.npc.return_title.clone()), &TitleMode::Title);
                    player.show_title(
                        &TextComponent::text(cfg.npc.return_subtitle.clone()),
                        &TitleMode::SubTitle,
                    );
                    if !ai_greeted {
                        player.send_system_message(&TextComponent::text(format!(
                            "{} §7» §fWelcome back, §b{}§f! Good luck out in Survival.",
                            cfg.npc.name, player.gameprofile.name
                        )));
                    }
                }
                player.show_title(
                    &TextComponent::text(format!(
                        "§6[Freedom Guide] §fWalk beyond {} blocks for full Survival & PvP!",
                        cfg.exit_safezone_radius
                    )),
                    &TitleMode::ActionBar,
                );
            } else if cfg.survival_exit.contains(pos) {
                self.record_cooldown(pid, now);
                let arr = cfg.sky_portal.arrival_pos();
                EntityBase::teleport(
                    player.as_ref(),
                    arr,
                    Some(cfg.sky_portal.arrival_yaw),
                    Some(0.0),
                    world.clone(),
                );
                world.play_sound_raw(
                    Sound::BlockAmethystBlockChime as u16,
                    SoundCategory::Blocks,
                    &arr,
                    1.0,
                    1.25,
                );
                world.spawn_particle(
                    Vector3::new(arr.x, arr.y + 1.1, arr.z),
                    Vector3::new(0.6, 0.9, 0.6),
                    0.05,
                    18,
                    Particle::EndRod,
                );
                player.show_title(
                    &TextComponent::text("§bReturned to Sky Spawn"),
                    &TitleMode::ActionBar,
                );
            }
        }

        if emit_particles {
            if sky_near {
                spawn_portal_ring(&world, &cfg.sky_portal, tick);
            }
            if exit_near {
                spawn_portal_ring(&world, &cfg.survival_exit, tick);
            }
        }
    }

    fn record_cooldown(&self, pid: Uuid, now: Instant) {
        let mut map = self
            .cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.len() > 64 {
            map.retain(|_, t| now.duration_since(*t) < Duration::from_secs(30));
        }
        map.insert(pid, now);
    }

    pub fn set_sky_here(&self, pos: Vector3<f64>, yaw: f32) -> Result<String, String> {
        let (dx, dz) = forward_offset(yaw, 4.0);
        let mut cfg = self.cfg();
        cfg.sky_portal.x = (pos.x * 10.0).round() / 10.0;
        cfg.sky_portal.y = (pos.y * 10.0).round() / 10.0;
        cfg.sky_portal.z = (pos.z * 10.0).round() / 10.0;
        cfg.sky_portal.arrival_x = ((pos.x + dx) * 10.0).round() / 10.0;
        cfg.sky_portal.arrival_y = pos.y.floor();
        cfg.sky_portal.arrival_z = ((pos.z + dz) * 10.0).round() / 10.0;
        cfg.sky_portal.arrival_yaw = yaw;
        self.save_cfg(&cfg)?;
        let msg = format!(
            "Sky Portal set to ({:.1}, {:.1}, {:.1}), arrival ({:.1}, {:.1}, {:.1})",
            cfg.sky_portal.x,
            cfg.sky_portal.y,
            cfg.sky_portal.z,
            cfg.sky_portal.arrival_x,
            cfg.sky_portal.arrival_y,
            cfg.sky_portal.arrival_z
        );
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg;
        Ok(msg)
    }

    pub fn set_exit_here(&self, pos: Vector3<f64>, yaw: f32) -> Result<String, String> {
        let (dx, dz) = forward_offset(yaw, 4.0);
        let mut cfg = self.cfg();
        cfg.survival_exit.x = (pos.x * 10.0).round() / 10.0;
        cfg.survival_exit.y = (pos.y * 10.0).round() / 10.0;
        cfg.survival_exit.z = (pos.z * 10.0).round() / 10.0;
        cfg.survival_exit.arrival_x = ((pos.x + dx) * 10.0).round() / 10.0;
        cfg.survival_exit.arrival_y = pos.y.floor();
        cfg.survival_exit.arrival_z = ((pos.z + dz) * 10.0).round() / 10.0;
        cfg.survival_exit.arrival_yaw = yaw;
        self.save_cfg(&cfg)?;
        let msg = format!(
            "Survival Exit set to ({:.1}, {:.1}, {:.1}), arrival ({:.1}, {:.1}, {:.1})",
            cfg.survival_exit.x,
            cfg.survival_exit.y,
            cfg.survival_exit.z,
            cfg.survival_exit.arrival_x,
            cfg.survival_exit.arrival_y,
            cfg.survival_exit.arrival_z
        );
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg;
        Ok(msg)
    }

    pub fn set_radius(&self, radius: i32) -> Result<String, String> {
        if !(5..=48).contains(&radius) {
            return Err("Radius must be between 5 and 48.".to_owned());
        }
        let mut cfg = self.cfg();
        cfg.exit_safezone_radius = radius;
        self.save_cfg(&cfg)?;
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg;
        Ok(format!("Exit Portal safe zone radius set to {radius} blocks."))
    }

    pub fn set_npc_here(
        &self,
        server: &Arc<Server>,
        pos: Vector3<f64>,
        yaw: f32,
    ) -> Result<String, String> {
        let mut cfg = self.cfg();
        cfg.npc.enabled = true;
        cfg.npc.x = (pos.x * 10.0).round() / 10.0;
        cfg.npc.y = (pos.y * 10.0).round() / 10.0;
        cfg.npc.z = (pos.z * 10.0).round() / 10.0;
        cfg.npc.yaw = yaw;
        if cfg.npc.model_tag.trim().is_empty() {
            cfg.npc.model_tag = DEFAULT_MODEL_TAG.to_owned();
        }
        self.save_cfg(&cfg)?;
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg.clone();
        self.respawn_guide_npc(server, &cfg)
    }

    /// Removes any old `freedom_guide_npc` mannequin and spawns a fresh immovable one
    /// tagged with `freedom_guide_npc` + `model_tag` (`glb_chisa` by default) and paired
    /// 2D fallback skin so Java, Bedrock, and Freedom launchers all render the guide cleanly.
    pub fn respawn_guide_npc(
        &self,
        server: &Arc<Server>,
        cfg: &SkyPortalConfig,
    ) -> Result<String, String> {
        let Some(world) = overworld(server) else {
            return Err("Overworld not loaded.".to_owned());
        };
        let existing: Vec<_> = world
            .entities
            .load()
            .iter()
            .filter(|e| {
                e.get_entity()
                    .scoreboard_tags
                    .lock()
                    .is_ok_and(|t| t.contains(GUIDE_NPC_TAG))
            })
            .cloned()
            .collect();
        let old_uuids: Vec<String> = existing
            .iter()
            .map(|e| e.get_entity().entity_uuid.to_string())
            .collect();
        for old in existing {
            world.remove_entity(old.as_ref());
        }

        let new_uuid = Uuid::new_v4();
        let pos = Vector3::new(cfg.npc.x, cfg.npc.y, cfg.npc.z);
        let entity = from_type(&EntityType::MANNEQUIN, pos, &world, new_uuid);
        {
            let base = entity.get_entity();
            base.set_rotation(cfg.npc.yaw, 0.0);
            base.set_custom_name(TextComponent::text(cfg.npc.name.clone()));
            base.set_custom_name_visible(true);
            base.set_invulnerable(true);
            base.set_has_no_gravity(true);
            base.set_silent(true);
            if let Ok(mut tags) = base.scoreboard_tags.lock() {
                tags.insert(GUIDE_NPC_TAG.to_owned());
                if !cfg.npc.model_tag.trim().is_empty() {
                    tags.insert(cfg.npc.model_tag.trim().to_owned());
                }
            }
        }
        let model_id = cfg
            .npc
            .model_tag
            .trim()
            .strip_prefix("glb_")
            .unwrap_or(cfg.npc.model_tag.trim())
            .to_owned();
        if let Some(mannequin) = entity.cast_any().downcast_ref::<MannequinEntity>() {
            mannequin.set_immovable(true);
            let assigned_user = super::POCKET.models.assigned_username_for_model(&model_id);
            let fallback_user = super::POCKET.models.fallback_username(&model_id);
            let skin_override = super::POCKET.models.fallback_skin(&model_id).or_else(|| {
                assigned_user
                    .as_deref()
                    .and_then(|u| super::POCKET.skins.get(u))
                    .or_else(|| fallback_user.as_deref().and_then(|u| super::POCKET.skins.get(u)))
            });
            let mut properties = Vec::new();
            if let Some(ov) = skin_override {
                properties.push(ProfileProperty {
                    name: "textures".to_owned(),
                    value: ov.value,
                    signature: ov.signature,
                });
            }
            let v = new_uuid.as_u128();
            let id_ints = [
                (v >> 96) as i32,
                (v >> 64) as i32,
                (v >> 32) as i32,
                v as i32,
            ];
            mannequin.set_profile(ProfileImpl {
                name: Some(
                    assigned_user
                        .or(fallback_user)
                        .unwrap_or_else(|| "ChisaGuide".to_owned()),
                ),
                id: Some(id_ints),
                properties,
                texture: None,
                cape: None,
                elytra: None,
                model: Some("slim".to_owned()),
            });
        }
        if !world.spawn_entity(entity) {
            return Err(format!(
                "Failed to spawn {} at ({:.1}, {:.1}, {:.1}) — chunk may be unloaded.",
                cfg.npc.name, cfg.npc.x, cfg.npc.y, cfg.npc.z
            ));
        }
        super::POCKET
            .models
            .replace_npc_uuid(&old_uuids, &new_uuid.to_string(), &model_id);
        super::POCKET.models.publish_npc_tags_now(server);
        Ok(format!(
            "Spawned {} ({}) uuid={new_uuid} at ({:.1}, {:.1}, {:.1}).",
            cfg.npc.name, cfg.npc.model_tag, cfg.npc.x, cfg.npc.y, cfg.npc.z
        ))
    }

    #[must_use]
    pub fn info_summary(&self) -> String {
        let cfg = self.cfg();
        let visited_n = self
            .greeted_players
            .lock()
            .map_or(0, |s| s.len());
        format!(
            "§6[SkyPortal] §fenabled={}\n§7Sky: §f({:.1}, {:.1}, {:.1}) -> arrival ({:.1}, {:.1}, {:.1})\n§7Exit: §f({:.1}, {:.1}, {:.1}) -> arrival ({:.1}, {:.1}, {:.1})\n§7SafeZone: §a{} blocks §7| NPC: §f{} ({}) at ({:.1}, {:.1}, {:.1}) §7| Greeted: §e{}",
            cfg.enabled,
            cfg.sky_portal.x,
            cfg.sky_portal.y,
            cfg.sky_portal.z,
            cfg.sky_portal.arrival_x,
            cfg.sky_portal.arrival_y,
            cfg.sky_portal.arrival_z,
            cfg.survival_exit.x,
            cfg.survival_exit.y,
            cfg.survival_exit.z,
            cfg.survival_exit.arrival_x,
            cfg.survival_exit.arrival_y,
            cfg.survival_exit.arrival_z,
            cfg.exit_safezone_radius,
            cfg.npc.name,
            cfg.npc.model_tag,
            cfg.npc.x,
            cfg.npc.y,
            cfg.npc.z,
            visited_n
        )
    }
}
