//! Native Floating Sky PvP Arena portal controller + bulletproof Survival
//! inventory save / clear / restore on enter and on ANY exit (return gate,
//! /leavepvp, /spawn, /sky, /hub, teleporting out, falling off, death, or disconnect).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::particle::Particle;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_inventory::screen_handler::ScreenHandler;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;
use tracing::{error, info};
use uuid::Uuid;

use crate::entity::player::{Player, TitleMode};
use crate::entity::{EntityBase, NBTStorage};
use crate::pocket::sky_portal::PortalBox;
use crate::server::Server;
use crate::world::World;

const SAVED_INV_DIR: &str = "data/pvp_saved_inv";
const COOLDOWN_SECS: u64 = 3;

// Arena bounding box for (220, 178, 0) 71x71 floating island.
const ARENA_MIN_X: f64 = 176.0;
const ARENA_MAX_X: f64 = 264.0;
const ARENA_MIN_Y: f64 = 162.0;
const ARENA_MAX_Y: f64 = 230.0;
const ARENA_MIN_Z: f64 = -44.0;
const ARENA_MAX_Z: f64 = 44.0;

// Arena arrival (on North entry rim, right next to the 6 crazy-loot Shulker Boxes)
const ARENA_ARRIVAL: Vector3<f64> = Vector3::new(220.5, 181.0, -29.0);
const ARENA_ARRIVAL_YAW: f32 = 0.0;

// Safe return spot at Ground Spawn Courtyard (in front of Chisa)
const SPAWN_RETURN: Vector3<f64> = Vector3::new(6.5, 65.0, 41.5);
const SPAWN_RETURN_YAW: f32 = 90.0;

pub struct PvpArenaManager {
    saved_dir: PathBuf,
    in_pvp: Mutex<HashSet<Uuid>>,
    cooldowns: Mutex<HashMap<Uuid, Instant>>,
    tick_counter: AtomicU64,
    ground_portal: PortalBox,
    sky_portal: PortalBox,
    return_portal: PortalBox,
}

impl PvpArenaManager {
    #[must_use]
    pub fn load() -> Self {
        let saved_dir = PathBuf::from(SAVED_INV_DIR);
        let _ = fs::create_dir_all(&saved_dir);
        let mut initial = HashSet::new();
        if let Ok(entries) = fs::read_dir(&saved_dir) {
            for entry in entries.flatten() {
                if let Some(stem) = entry.path().file_stem().and_then(|s| s.to_str())
                    && let Ok(uuid) = Uuid::parse_str(stem)
                {
                    initial.insert(uuid);
                }
            }
        }
        Self {
            saved_dir,
            in_pvp: Mutex::new(initial),
            cooldowns: Mutex::new(HashMap::new()),
            tick_counter: AtomicU64::new(0),
            ground_portal: PortalBox {
                x: 14.5,
                y: 67.0,
                z: 38.5,
                rx: 2.0,
                ry: 3.0,
                rz: 2.8,
                arrival_x: SPAWN_RETURN.x,
                arrival_y: SPAWN_RETURN.y,
                arrival_z: SPAWN_RETURN.z,
                arrival_yaw: SPAWN_RETURN_YAW,
            },
            sky_portal: PortalBox {
                x: 21.5,
                y: 179.0,
                z: 0.5,
                rx: 2.0,
                ry: 3.0,
                rz: 2.8,
                arrival_x: 15.5,
                arrival_y: 177.0,
                arrival_z: 0.5,
                arrival_yaw: 90.0,
            },
            return_portal: PortalBox {
                x: 220.5,
                y: 183.0,
                z: -33.0,
                rx: 2.8,
                ry: 3.0,
                rz: 1.8,
                arrival_x: ARENA_ARRIVAL.x,
                arrival_y: ARENA_ARRIVAL.y,
                arrival_z: ARENA_ARRIVAL.z,
                arrival_yaw: ARENA_ARRIVAL_YAW,
            },
        }
    }

    fn inv_path(&self, uuid: Uuid) -> PathBuf {
        self.saved_dir.join(format!("{uuid}.dat"))
    }

    #[must_use]
    pub fn is_in_pvp(&self, uuid: Uuid) -> bool {
        if self
            .in_pvp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&uuid)
        {
            return true;
        }
        self.inv_path(uuid).exists()
    }

    #[must_use]
    pub fn is_pos_in_arena(pos: Vector3<f64>) -> bool {
        pos.x >= ARENA_MIN_X
            && pos.x <= ARENA_MAX_X
            && pos.y >= ARENA_MIN_Y
            && pos.y <= ARENA_MAX_Y
            && pos.z >= ARENA_MIN_Z
            && pos.z <= ARENA_MAX_Z
    }

    fn is_on_cooldown(&self, uuid: Uuid, now: Instant) -> bool {
        self.cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&uuid)
            .is_some_and(|t| now.duration_since(*t) < Duration::from_secs(COOLDOWN_SECS))
    }

    fn record_cooldown(&self, uuid: Uuid, now: Instant) {
        self.cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(uuid, now);
    }

    fn clear_player_inventory(player: &Player) {
        {
            let mut main_inv = player
                .inventory
                .main_inventory
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            main_inv.fill_with(|| ItemStack::EMPTY.clone());
        }
        {
            let mut eq = player
                .inventory
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for slot in eq.equipment.values_mut() {
                *slot = ItemStack::EMPTY.clone();
            }
        }
    }

    fn sync_player_inventory(player: &Player) {
        player
            .living_entity
            .apply_current_equipment_attribute_modifiers();
        let eq_updates = [
            (EquipmentSlot::MAIN_HAND, player.inventory.held_item()),
            (EquipmentSlot::OFF_HAND, player.inventory.off_hand_item()),
            (EquipmentSlot::HEAD, player.inventory.get_slot(39)),
            (EquipmentSlot::CHEST, player.inventory.get_slot(38)),
            (EquipmentSlot::LEGS, player.inventory.get_slot(37)),
            (EquipmentSlot::FEET, player.inventory.get_slot(36)),
        ];
        player.living_entity.send_equipment_changes(&eq_updates);
        if let Ok(mut handler) = player.player_screen_handler.lock() {
            handler.sync_state();
        }
    }

    fn save_survival_and_clear(&self, player: &Player) -> bool {
        let uuid = player.gameprofile.id;
        let path = self.inv_path(uuid);
        // Never overwrite an already-saved survival inventory.
        if !path.exists() {
            let _ = fs::create_dir_all(&self.saved_dir);
            let mut nbt = NbtCompound::new();
            player.inventory.write_nbt(&mut nbt);
            let tmp = self.saved_dir.join(format!("{uuid}.dat.tmp"));
            match File::create(&tmp) {
                Ok(file) => {
                    if let Err(e) = pumpkin_nbt::nbt_compress::write_gzip_compound_tag(nbt, file) {
                        error!("[PvP] Failed writing saved inventory for {}: {e}", player.gameprofile.name);
                        let _ = fs::remove_file(&tmp);
                        return false;
                    }
                    if let Err(e) = fs::rename(&tmp, &path) {
                        error!("[PvP] Failed renaming saved inventory for {}: {e}", player.gameprofile.name);
                        let _ = fs::remove_file(&tmp);
                        return false;
                    }
                }
                Err(e) => {
                    error!("[PvP] Failed creating saved inventory for {}: {e}", player.gameprofile.name);
                    return false;
                }
            }
        }
        Self::clear_player_inventory(player);
        Self::sync_player_inventory(player);
        self.in_pvp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(uuid);
        true
    }

    fn clear_pvp_and_restore_survival(&self, player: &Player) -> bool {
        let uuid = player.gameprofile.id;
        let path = self.inv_path(uuid);
        if !path.exists() {
            self.in_pvp
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&uuid);
            return false;
        }
        let nbt = match File::open(&path)
            .ok()
            .and_then(|f| pumpkin_nbt::nbt_compress::read_gzip_compound_tag(f).ok())
        {
            Some(nbt) => nbt,
            None => {
                error!("[PvP] Failed reading saved inventory for {} at {}", player.gameprofile.name, path.display());
                return false;
            }
        };
        Self::clear_player_inventory(player);
        player.inventory.read_nbt_non_mut(&nbt);
        Self::sync_player_inventory(player);
        let _ = fs::remove_file(&path);
        self.in_pvp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&uuid);
        true
    }

    /// Enters the Floating Sky PvP Arena: saves Survival inventory, clears all items,
    /// restores health/hunger, and teleports next to the 6 crazy-loot Shulker Boxes.
    pub fn enter_arena(&self, player: &Arc<Player>, world: &Arc<World>) {
        let uuid = player.gameprofile.id;
        self.record_cooldown(uuid, Instant::now());
        if !self.save_survival_and_clear(player) {
            player.send_system_message(&TextComponent::text(
                "§c[PvP] Could not safely save your inventory — teleport cancelled.",
            ));
            return;
        }
        player.set_health(20.0);
        player.hunger_manager.level.store(20);
        player.hunger_manager.set_saturation(5.0);
        EntityBase::teleport(
            player.as_ref(),
            ARENA_ARRIVAL,
            Some(ARENA_ARRIVAL_YAW),
            Some(0.0),
            world.clone(),
        );
        world.play_sound_raw(
            Sound::EntityEndermanTeleport as u16,
            SoundCategory::Players,
            &ARENA_ARRIVAL,
            0.9,
            1.1,
        );
        world.spawn_particle(
            Vector3::new(ARENA_ARRIVAL.x, ARENA_ARRIVAL.y + 1.0, ARENA_ARRIVAL.z),
            Vector3::new(0.7, 0.9, 0.7),
            0.06,
            24,
            Particle::Flame,
        );
        player.send_title_animation(8, 50, 12);
        player.show_title(&TextComponent::text("§c§lSKY PVP ARENA"), &TitleMode::Title);
        player.show_title(
            &TextComponent::text("§eSurvival gear saved! Grab crazy loot from the 6 Shulkers!"),
            &TitleMode::SubTitle,
        );
        player.send_system_message(&TextComponent::text(
            "§6§l[PvP Arena] §aYour Survival inventory is safely saved & cleared. Open the §e6 Shulker Boxes §anext to you for crazy PvP loot! Exit via the North Gate or §b/leavepvp §ato get all your Survival items back.",
        ));
        info!("[PvP] {} entered Floating Sky PvP Arena", player.gameprofile.name);
    }

    /// Exits the Floating Sky PvP Arena: clears ALL PvP loot, restores exact Survival
    /// inventory, and optionally teleports back to Ground Spawn.
    pub fn exit_arena(&self, player: &Arc<Player>, world: Option<&Arc<World>>, teleport_to_spawn: bool, reason: &str) {
        let uuid = player.gameprofile.id;
        self.record_cooldown(uuid, Instant::now());
        let restored = self.clear_pvp_and_restore_survival(player);
        if teleport_to_spawn && let Some(w) = world {
            EntityBase::teleport(
                player.as_ref(),
                SPAWN_RETURN,
                Some(SPAWN_RETURN_YAW),
                Some(0.0),
                w.clone(),
            );
            w.play_sound_raw(
                Sound::BlockAmethystBlockChime as u16,
                SoundCategory::Blocks,
                &SPAWN_RETURN,
                1.0,
                1.2,
            );
        }
        if restored {
            player.set_health(20.0);
            player.hunger_manager.level.store(20);
            player.send_system_message(&TextComponent::text(format!(
                "§6§l[PvP Arena] §aPvP items cleared & your Survival inventory has been restored! §7({reason})"
            )));
            info!("[PvP] {} exited PvP Arena ({reason}) — Survival inventory restored", player.gameprofile.name);
        }
    }

    /// Called on player death BEFORE normal item drops.
    /// Returns `true` if the player was in PvP (caller must skip dropping PvP loot).
    pub fn on_player_death(&self, player: &Player) -> bool {
        if !self.is_in_pvp(player.gameprofile.id) {
            return false;
        }
        let restored = self.clear_pvp_and_restore_survival(player);
        if restored {
            player.send_system_message(&TextComponent::text(
                "§6§l[PvP Arena] §eYou died in PvP! PvP loot cleared & your Survival inventory is restored.",
            ));
            info!("[PvP] {} died in PvP — cleared PvP loot & restored Survival inventory", player.gameprofile.name);
        }
        true
    }

    /// Called on disconnect BEFORE player data is saved to disk.
    pub fn on_player_leave(&self, player: &Arc<Player>) {
        if !self.is_in_pvp(player.gameprofile.id) {
            return;
        }
        if self.clear_pvp_and_restore_survival(player) {
            // Move player back to safe spawn so on next join they aren't stuck in PvP with Survival gear.
            player.living_entity.entity.pos.store(SPAWN_RETURN);
            info!("[PvP] {} disconnected in PvP — restored Survival inventory before save", player.gameprofile.name);
        }
    }

    /// Ticked every server tick; runs lightweight AABB portal & boundary checks every 5 ticks.
    pub fn tick(&self, server: &Arc<Server>) {
        let tick = self.tick_counter.fetch_add(1, Ordering::Relaxed);
        if tick % 5 != 0 {
            return;
        }
        let worlds = server.worlds.load();
        let overworld = worlds
            .iter()
            .find(|w| w.dimension.minecraft_name == "minecraft:overworld")
            .cloned();
        let Some(overworld) = overworld else {
            return;
        };
        let now = Instant::now();

        // Check players in non-overworld dimensions (if someone warped to Nether/End while in PvP)
        for world in worlds.iter() {
            if world.dimension.minecraft_name == "minecraft:overworld" {
                continue;
            }
            for player in world.players.load().iter() {
                if self.is_in_pvp(player.gameprofile.id) {
                    self.exit_arena(player, None, false, "left arena dimension");
                }
            }
        }

        let players = overworld.players.load();
        if players.is_empty() {
            return;
        }

        for player in players.iter() {
            let pid = player.gameprofile.id;
            let pos = player.living_entity.entity.pos.load();
            let in_pvp = self.is_in_pvp(pid);

            if in_pvp {
                if !self.is_on_cooldown(pid, now) && self.return_portal.contains(pos) {
                    self.exit_arena(player, Some(&overworld), true, "return gate");
                    continue;
                }
                // Any other way out of the arena (tp, /spawn, /sky, /home, pearl, falling off island)
                if !Self::is_pos_in_arena(pos) {
                    let fell_near_island = pos.y < ARENA_MIN_Y
                        && pos.x >= ARENA_MIN_X - 24.0
                        && pos.x <= ARENA_MAX_X + 24.0
                        && pos.z >= ARENA_MIN_Z - 24.0
                        && pos.z <= ARENA_MAX_Z + 24.0;
                    self.exit_arena(
                        player,
                        Some(&overworld),
                        fell_near_island,
                        if fell_near_island { "fell off arena" } else { "left arena" },
                    );
                }
            } else {
                if self.is_on_cooldown(pid, now) {
                    continue;
                }
                if self.ground_portal.contains(pos) || self.sky_portal.contains(pos) {
                    self.enter_arena(player, &overworld);
                }
            }
        }
    }
}
