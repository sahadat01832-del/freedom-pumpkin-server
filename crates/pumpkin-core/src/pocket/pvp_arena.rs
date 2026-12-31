//! Native Floating Sky PvP Arena controller:
//! - Ground Spawn + Obsidian Sky Citadel PVP Portals + Arena Return Gate + /pvp & /leavepvp
//! - Bulletproof Survival inventory save / clear / restore on enter and on ANY exit
//! - Smooth, animated block-by-block arena regeneration (bottom-to-top with particles & chimes)

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pumpkin_data::BlockStateId;
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::particle::Particle;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_inventory::screen_handler::ScreenHandler;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;
use pumpkin_world::world::BlockFlags;
use tracing::{error, info};
use uuid::Uuid;

use crate::entity::player::{Player, TitleMode};
use crate::entity::{EntityBase, NBTStorage};
use crate::pocket::sky_portal::PortalBox;
use crate::server::Server;
use crate::world::World;

const SAVED_INV_DIR: &str = "data/pvp_saved_inv";
const SNAPSHOT_PATH: &str = "data/pvp_arena_snapshot.bin";
const SNAPSHOT_MAGIC: &[u8; 4] = b"FPVP";
const COOLDOWN_SECS: u64 = 3;

// Expanded bounding box for the redesigned 91x91 floating island at (220, 178, 0).
const ARENA_MIN_X: f64 = 168.0;
const ARENA_MAX_X: f64 = 272.0;
const ARENA_MIN_Y: f64 = 158.0;
const ARENA_MAX_Y: f64 = 235.0;
const ARENA_MIN_Z: f64 = -52.0;
const ARENA_MAX_Z: f64 = 52.0;

// Snapshot volume covering the entire redesigned 91x91 island + trees + archway + underside.
const SNAP_MIN_X: i32 = 173;
const SNAP_MIN_Y: i32 = 161;
const SNAP_MIN_Z: i32 = -47;
const SNAP_DX: usize = 95; // 173..=267
const SNAP_DY: usize = 46; // 161..=206
const SNAP_DZ: usize = 95; // -47..=47

// Animated block regeneration tuning (lightweight for armv7 A6+)
const SCAN_BATCH_PER_TICK: usize = 512;
const RESTORE_DELAY_SECS: u64 = 8;
const RESTORE_BLOCKS_PER_WAVE: usize = 3;

// Arena arrival (on North entry rim, right between the 2 Loot Pavilions)
const ARENA_ARRIVAL: Vector3<f64> = Vector3::new(220.5, 181.0, -38.0);
const ARENA_ARRIVAL_YAW: f32 = 0.0;

// Safe return spot at Ground Spawn Courtyard (in front of Chisa)
pub const SPAWN_RETURN: Vector3<f64> = Vector3::new(6.5, 65.0, 41.5);
pub const SPAWN_RETURN_YAW: f32 = 90.0;

// Coordinates of the 6 Crazy-Loot Shulker Boxes (never clobber if still present)
const SHULKER_POSITIONS: [(i32, i32, i32); 6] = [
    (210, 181, -40),
    (211, 181, -40),
    (212, 181, -40),
    (228, 181, -40),
    (229, 181, -40),
    (230, 181, -40),
];

struct ArenaSnapshot {
    min_x: i32,
    min_y: i32,
    min_z: i32,
    dx: usize,
    dy: usize,
    dz: usize,
    blocks: Vec<BlockStateId>,
}

impl ArenaSnapshot {
    #[inline]
    fn total(&self) -> usize {
        self.dx * self.dy * self.dz
    }

    #[inline]
    fn coords_of(&self, idx: usize) -> (i32, i32, i32) {
        let plane = self.dx * self.dz;
        let y_off = idx / plane;
        let rem = idx % plane;
        let z_off = rem / self.dx;
        let x_off = rem % self.dx;
        (
            self.min_x + x_off as i32,
            self.min_y + y_off as i32,
            self.min_z + z_off as i32,
        )
    }

    fn save_to_disk(&self, path: &PathBuf) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("bin.tmp");
        let mut f = File::create(&tmp).map_err(|e| format!("create tmp failed: {e}"))?;
        f.write_all(SNAPSHOT_MAGIC).map_err(|e| e.to_string())?;
        for v in [
            self.min_x,
            self.min_y,
            self.min_z,
            self.dx as i32,
            self.dy as i32,
            self.dz as i32,
        ] {
            f.write_all(&v.to_le_bytes()).map_err(|e| e.to_string())?;
        }
        let mut buf = Vec::with_capacity(self.blocks.len() * 2);
        for &b in &self.blocks {
            buf.extend_from_slice(&b.as_u16().to_le_bytes());
        }
        f.write_all(&buf).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        fs::rename(&tmp, path).map_err(|e| format!("rename failed: {e}"))?;
        Ok(())
    }

    fn load_from_disk(path: &PathBuf) -> Option<Self> {
        let mut f = File::open(path).ok()?;
        let mut hdr = [0u8; 28];
        f.read_exact(&mut hdr).ok()?;
        if &hdr[0..4] != SNAPSHOT_MAGIC {
            return None;
        }
        let read_i32 = |off: usize| -> i32 {
            i32::from_le_bytes([hdr[off], hdr[off + 1], hdr[off + 2], hdr[off + 3]])
        };
        let min_x = read_i32(4);
        let min_y = read_i32(8);
        let min_z = read_i32(12);
        let dx = read_i32(16) as usize;
        let dy = read_i32(20) as usize;
        let dz = read_i32(24) as usize;
        let total = dx.checked_mul(dy)?.checked_mul(dz)?;
        if total == 0 || total > 2_000_000 {
            return None;
        }
        let mut raw = vec![0u8; total * 2];
        f.read_exact(&mut raw).ok()?;
        let mut blocks = Vec::with_capacity(total);
        for chunk in raw.chunks_exact(2) {
            blocks.push(BlockStateId::new_or_air(u16::from_le_bytes([chunk[0], chunk[1]])));
        }
        Some(Self {
            min_x,
            min_y,
            min_z,
            dx,
            dy,
            dz,
            blocks,
        })
    }
}

struct RegenState {
    snapshot: Option<ArenaSnapshot>,
    scan_cursor: usize,
    dirty: HashMap<(i32, i32, i32), (BlockStateId, Instant)>,
    force_immediate: bool,
    sound_counter: u32,
}

pub struct PvpArenaManager {
    saved_dir: PathBuf,
    snapshot_path: PathBuf,
    in_pvp: Mutex<HashSet<Uuid>>,
    cooldowns: Mutex<HashMap<Uuid, Instant>>,
    regen: Mutex<RegenState>,
    pending_arena_respawn: Mutex<HashSet<Uuid>>,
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
        let snapshot_path = PathBuf::from(SNAPSHOT_PATH);
        let loaded_snap = ArenaSnapshot::load_from_disk(&snapshot_path);
        if let Some(ref s) = loaded_snap {
            info!(
                "[PvP] Loaded arena regen snapshot ({}x{}x{} = {} blocks)",
                s.dx,
                s.dy,
                s.dz,
                s.total()
            );
        }
        Self {
            saved_dir,
            snapshot_path,
            in_pvp: Mutex::new(initial),
            cooldowns: Mutex::new(HashMap::new()),
            regen: Mutex::new(RegenState {
                snapshot: loaded_snap,
                scan_cursor: 0,
                dirty: HashMap::new(),
                force_immediate: false,
                sound_counter: 0,
            }),
            pending_arena_respawn: Mutex::new(HashSet::new()),
            tick_counter: AtomicU64::new(0),
            ground_portal: PortalBox {
                x: 14.5,
                y: 67.0,
                z: 38.5,
                rx: 2.5,
                ry: 3.5,
                rz: 3.2,
                arrival_x: SPAWN_RETURN.x,
                arrival_y: SPAWN_RETURN.y,
                arrival_z: SPAWN_RETURN.z,
                arrival_yaw: SPAWN_RETURN_YAW,
            },
            sky_portal: PortalBox {
                x: 21.5,
                y: 179.0,
                z: 0.5,
                rx: 2.5,
                ry: 3.5,
                rz: 3.2,
                arrival_x: 15.5,
                arrival_y: 177.0,
                arrival_z: 0.5,
                arrival_yaw: 90.0,
            },
            return_portal: PortalBox {
                x: 220.5,
                y: 183.0,
                z: -42.0,
                rx: 3.5,
                ry: 4.0,
                rz: 2.5,
                arrival_x: ARENA_ARRIVAL.x,
                arrival_y: ARENA_ARRIVAL.y,
                arrival_z: ARENA_ARRIVAL.z,
                arrival_yaw: ARENA_ARRIVAL_YAW,
            },
        }
    }

    /// Captures the current live arena blocks into `data/pvp_arena_snapshot.bin`
    /// so animated block-by-block regeneration always rebuilds to this exact design.
    pub fn capture_snapshot(&self, world: &Arc<World>) -> Result<usize, String> {
        let total = SNAP_DX * SNAP_DY * SNAP_DZ;
        let mut blocks = Vec::with_capacity(total);
        let mut loaded_count = 0usize;
        for y_off in 0..SNAP_DY {
            let y = SNAP_MIN_Y + y_off as i32;
            for z_off in 0..SNAP_DZ {
                let z = SNAP_MIN_Z + z_off as i32;
                for x_off in 0..SNAP_DX {
                    let x = SNAP_MIN_X + x_off as i32;
                    let pos = BlockPos::new(x, y, z);
                    let id = match world.get_block_state_id_if_loaded(&pos) {
                        Some(st) => {
                            loaded_count += 1;
                            st
                        }
                        None => BlockStateId::AIR,
                    };
                    blocks.push(id);
                }
            }
        }
        if loaded_count < total / 2 {
            return Err(format!(
                "Arena chunks not fully loaded ({loaded_count}/{total}). Stand at the PvP Arena and run /pvp snapshot again."
            ));
        }
        let snap = ArenaSnapshot {
            min_x: SNAP_MIN_X,
            min_y: SNAP_MIN_Y,
            min_z: SNAP_MIN_Z,
            dx: SNAP_DX,
            dy: SNAP_DY,
            dz: SNAP_DZ,
            blocks,
        };
        snap.save_to_disk(&self.snapshot_path)?;
        let mut st = self
            .regen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.snapshot = Some(snap);
        st.scan_cursor = 0;
        st.dirty.clear();
        st.force_immediate = false;
        info!(
            "[PvP] Captured arena regen snapshot ({} blocks saved to {})",
            total,
            self.snapshot_path.display()
        );
        Ok(total)
    }

    /// Triggers an immediate animated wave repair of all modified arena blocks.
    pub fn trigger_regen_now(&self, world: &Arc<World>) -> usize {
        let mut st_guard = self
            .regen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let st = &mut *st_guard;
        let Some(ref snap) = st.snapshot else {
            return 0;
        };
        let now = Instant::now();
        let total = snap.total();
        let mut queued = 0usize;
        for idx in 0..total {
            let orig = snap.blocks[idx];
            let (x, y, z) = snap.coords_of(idx);
            let pos = BlockPos::new(x, y, z);
            if let Some(cur) = world.get_block_state_id_if_loaded(&pos)
                && cur != orig
            {
                if SHULKER_POSITIONS.contains(&(x, y, z)) && cur != BlockStateId::AIR {
                    continue;
                }
                st.dirty.insert((x, y, z), (orig, now));
                queued += 1;
            }
        }
        st.force_immediate = true;
        queued
    }

    fn tick_animated_regen(&self, world: &Arc<World>, arena_has_players: bool) {
        let mut st_guard = self
            .regen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Auto-capture snapshot once if missing and arena chunks are loaded
        if st_guard.snapshot.is_none() {
            drop(st_guard);
            let center_loaded = world
                .get_block_state_id_if_loaded(&BlockPos::new(220, 178, 0))
                .is_some_and(|id| id != BlockStateId::AIR);
            if center_loaded {
                let _ = self.capture_snapshot(world);
            }
            return;
        }
        let st = &mut *st_guard;

        // Skip scanning if nobody is near the arena and nothing is dirty
        if !arena_has_players && st.dirty.is_empty() {
            return;
        }

        let now = Instant::now();
        // 1. Rolling lightweight scan (2,048 blocks per tick -> <0.1ms)
        if let Some(ref snap) = st.snapshot {
            let total = snap.total();
            let mut cursor = st.scan_cursor % total;
            for _ in 0..SCAN_BATCH_PER_TICK {
                let orig = snap.blocks[cursor];
                let (x, y, z) = snap.coords_of(cursor);
                let pos = BlockPos::new(x, y, z);
                if let Some(cur) = world.get_block_state_id_if_loaded(&pos) {
                    if cur != orig {
                        // Protect the 6 loot shulkers unless completely broken to air
                        if !(SHULKER_POSITIONS.contains(&(x, y, z)) && cur != BlockStateId::AIR) {
                            st.dirty.entry((x, y, z)).or_insert((orig, now));
                        }
                    } else {
                        st.dirty.remove(&(x, y, z));
                    }
                }
                cursor += 1;
                if cursor >= total {
                    cursor = 0;
                }
            }
            st.scan_cursor = cursor;
        }

        if st.dirty.is_empty() {
            st.force_immediate = false;
            return;
        }

        // 2. Pick up to RESTORE_BLOCKS_PER_WAVE eligible blocks sorted bottom-to-top (Y asc, then spiral from center)
        let delay = if st.force_immediate {
            Duration::from_secs(0)
        } else {
            Duration::from_secs(RESTORE_DELAY_SECS)
        };

        let mut ready: Vec<((i32, i32, i32), BlockStateId)> = st
            .dirty
            .iter()
            .filter(|(_, (_, seen))| now.duration_since(*seen) >= delay)
            .map(|(&coords, &(orig, _))| (coords, orig))
            .collect();

        if ready.is_empty() {
            return;
        }

        // Bottom-to-top, inside-out order creates a gorgeous animated rebuild wave!
        ready.sort_unstable_by_key(|&((x, y, z), _)| {
            let dx = x - 220;
            let dz = z;
            (y, dx * dx + dz * dz)
        });

        let wave_count = ready.len().min(RESTORE_BLOCKS_PER_WAVE);
        let mut to_restore = Vec::with_capacity(wave_count);
        for (coords, orig) in ready.into_iter().take(wave_count) {
            st.dirty.remove(&coords);
            to_restore.push((coords, orig));
        }
        st.sound_counter = st.sound_counter.wrapping_add(1);
        let play_sound = st.sound_counter % 3 == 0;
        drop(st_guard);

        // 3. Apply block-by-block with magic particle pop + soft chime
        let flags = BlockFlags::NOTIFY_LISTENERS
            | BlockFlags::SKIP_DROPS
            | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK;
        for (i, ((x, y, z), orig)) in to_restore.into_iter().enumerate() {
            let pos = BlockPos::new(x, y, z);
            world.set_block_state(&pos, orig, flags);
            let ppos = Vector3::new(f64::from(x) + 0.5, f64::from(y) + 0.6, f64::from(z) + 0.5);
            world.spawn_particle(
                ppos,
                Vector3::new(0.25, 0.25, 0.25),
                0.02,
                if orig == BlockStateId::AIR { 3 } else { 5 },
                if orig == BlockStateId::AIR {
                    Particle::Cloud
                } else {
                    Particle::EndRod
                },
            );
            if play_sound && i == 0 {
                world.play_sound_raw(
                    Sound::BlockAmethystBlockChime as u16,
                    SoundCategory::Blocks,
                    &ppos,
                    0.35,
                    1.35,
                );
            }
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

    /// Arena chunk footprint plus a 2-chunk margin, so natural spawning never
    /// fills the floating arena island with mobs.
    #[must_use]
    pub fn is_chunk_spawn_protected(chunk_x: i32, chunk_z: i32) -> bool {
        const MIN_CX: i32 = (ARENA_MIN_X as i32 - 24) >> 4;
        const MAX_CX: i32 = (ARENA_MAX_X as i32 + 24) >> 4;
        const MIN_CZ: i32 = (ARENA_MIN_Z as i32 - 24) >> 4;
        const MAX_CZ: i32 = (ARENA_MAX_Z as i32 + 24) >> 4;
        (MIN_CX..=MAX_CX).contains(&chunk_x) && (MIN_CZ..=MAX_CZ).contains(&chunk_z)
    }

    #[must_use]
    pub fn is_protected_shulker(pos: &BlockPos) -> bool {
        SHULKER_POSITIONS.contains(&(pos.0.x, pos.0.y, pos.0.z))
    }

    fn is_on_cooldown(&self, uuid: Uuid, now: Instant) -> bool {
        self.cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&uuid)
            .is_some_and(|until| now < *until)
    }

    fn record_cooldown(&self, uuid: Uuid, now: Instant) {
        self.record_cooldown_for(uuid, now, Duration::from_secs(COOLDOWN_SECS));
    }

    fn record_cooldown_for(&self, uuid: Uuid, now: Instant, duration: Duration) {
        self.cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(uuid, now + duration);
    }

    fn has_pending_respawn(&self, uuid: Uuid) -> bool {
        self.pending_arena_respawn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&uuid)
    }

    fn clear_player_inventory(player: &Player) {
        player.on_handled_screen_closed();
        if let Ok(mut handler) = player.player_screen_handler.lock() {
            let behaviour = handler.get_behaviour_mut();
            *behaviour
                .cursor_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = ItemStack::EMPTY.clone();
        }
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
        if !path.exists() {
            let _ = fs::create_dir_all(&self.saved_dir);
            let mut nbt = NbtCompound::new();
            player.inventory.write_nbt(&mut nbt);
            let tmp = self.saved_dir.join(format!("{uuid}.dat.tmp"));
            match File::create(&tmp) {
                Ok(file) => {
                    if let Err(e) = pumpkin_nbt::nbt_compress::write_gzip_compound_tag(nbt, file) {
                        error!(
                            "[PvP] Failed writing saved inventory for {}: {e}",
                            player.gameprofile.name
                        );
                        let _ = fs::remove_file(&tmp);
                        return false;
                    }
                    if let Err(e) = fs::rename(&tmp, &path) {
                        error!(
                            "[PvP] Failed renaming saved inventory for {}: {e}",
                            player.gameprofile.name
                        );
                        let _ = fs::remove_file(&tmp);
                        return false;
                    }
                }
                Err(e) => {
                    error!(
                        "[PvP] Failed creating saved inventory for {}: {e}",
                        player.gameprofile.name
                    );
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
                error!(
                    "[PvP] Failed reading saved inventory for {} at {}",
                    player.gameprofile.name,
                    path.display()
                );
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

    pub fn enter_arena(&self, player: &Arc<Player>, world: &Arc<World>) {
        if !player.living_entity.is_alive() {
            player.send_system_message(&TextComponent::text(
                "§c[PvP] Please respawn first before entering the PvP Arena.",
            ));
            return;
        }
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

    pub fn exit_arena(
        &self,
        player: &Arc<Player>,
        world: Option<&Arc<World>>,
        teleport_to_spawn: bool,
        reason: &str,
    ) {
        if !player.living_entity.is_alive() {
            // Never revive/teleport a dead player (setting health > 0 while dead
            // permanently traps Java clients on the Respawn / Title screen).
            return;
        }
        let uuid = player.gameprofile.id;
        self.pending_arena_respawn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&uuid);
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
            if player.living_entity.is_alive() {
                player.set_health(20.0);
                player.hunger_manager.level.store(20);
            }
            player.send_system_message(&TextComponent::text(format!(
                "§6§l[PvP Arena] §aPvP items cleared & your Survival inventory has been restored! §7({reason})"
            )));
            info!(
                "[PvP] {} exited PvP Arena ({reason}) — Survival inventory restored",
                player.gameprofile.name
            );
        }
    }

    pub fn on_player_death(&self, player: &Player) -> bool {
        let uuid = player.gameprofile.id;
        if !self.is_in_pvp(uuid) {
            return false;
        }
        self.pending_arena_respawn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(uuid);
        self.record_cooldown_for(uuid, Instant::now(), Duration::from_secs(8));
        // Clear ONLY the PvP gear now so nothing drops or dupes. Keep
        // `pvp_saved_inv/<uuid>.dat` untouched on disk until the player either
        // exits the arena normally or disconnects — otherwise `respawn_player`'s
        // `!keep_inventory` wipe would destroy their restored Survival items.
        Self::clear_player_inventory(player);
        Self::sync_player_inventory(player);
        player.send_system_message(&TextComponent::text(
            "§6§l[PvP Arena] §eYou died in PvP! Click §aRespawn §eto jump back in (your Survival gear stays safe in storage).",
        ));
        info!(
            "[PvP] {} died in PvP — cleared PvP loot & queued arena respawn (Survival inventory kept safe)",
            player.gameprofile.name
        );
        true
    }

    /// Peeks the queued PvP Arena respawn spot without consuming it yet so
    /// a failed chunk check never drops the player's respawn target.
    #[must_use]
    pub fn peek_pending_arena_respawn(&self, uuid: Uuid) -> Option<(Vector3<f64>, f32)> {
        if self.has_pending_respawn(uuid) {
            Some((ARENA_ARRIVAL, ARENA_ARRIVAL_YAW))
        } else {
            None
        }
    }

    /// Finalizes PvP state right AFTER `respawn_player`'s `!keep_inventory`
    /// clear runs so restored Survival gear can never be wiped.
    pub fn finish_player_respawn(&self, player: &Player, respawned_in_arena: bool) {
        let uuid = player.gameprofile.id;
        let had_pending = self
            .pending_arena_respawn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&uuid);
        if respawned_in_arena && (had_pending || self.is_in_pvp(uuid)) {
            self.record_cooldown_for(uuid, Instant::now(), Duration::from_secs(4));
            Self::clear_player_inventory(player);
            Self::sync_player_inventory(player);
            player.send_system_message(&TextComponent::text(
                "§6§l[PvP Arena] §aRespawned! Grab loot from the 6 Shulkers, or exit North Gate / §b/leavepvp §ato get your Survival gear back.",
            ));
            info!(
                "[PvP] {} respawned cleanly in Floating Sky PvP Arena (Survival inventory still saved)",
                player.gameprofile.name
            );
        } else if self.is_in_pvp(uuid) || had_pending {
            // Fallback (e.g., arena chunk unavailable): restore Survival gear
            // AFTER `inventory.clear()` so nothing is lost.
            if self.clear_pvp_and_restore_survival(player) {
                player.send_system_message(&TextComponent::text(
                    "§6§l[PvP Arena] §aReturned to Spawn — your Survival inventory has been restored!",
                ));
                info!(
                    "[PvP] {} respawned at Spawn fallback — restored Survival inventory",
                    player.gameprofile.name
                );
            }
        }
    }

    pub fn on_player_leave(&self, player: &Arc<Player>) {
        let uuid = player.gameprofile.id;
        self.pending_arena_respawn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&uuid);
        self.cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&uuid);
        if !self.is_in_pvp(uuid) {
            return;
        }
        if self.clear_pvp_and_restore_survival(player) {
            player.living_entity.entity.pos.store(SPAWN_RETURN);
            info!(
                "[PvP] {} disconnected in PvP — restored Survival inventory before save",
                player.gameprofile.name
            );
        }
    }

    /// Removes mobs inside the arena while no player is fighting there. Natural spawning
    /// is already blocked in these chunks; this clears leftovers from earlier spawns.
    fn despawn_arena_mobs(world: &World) {
        let entities = world.entities.load();
        for entity in entities.iter() {
            if entity.get_mob().is_none() {
                continue;
            }
            if !Self::is_pos_in_arena(entity.get_entity().pos.load()) {
                continue;
            }
            world.remove_entity(entity.as_ref());
        }
    }

    /// Ticked every server tick:
    /// - Every 4 ticks (200ms): runs lightweight animated block-by-block regeneration
    /// - Every 5 ticks (250ms): runs portal AABB & arena exit checks
    pub fn tick(&self, server: &Arc<Server>) {
        let tick = self.tick_counter.fetch_add(1, Ordering::Relaxed);
        let run_regen = tick % 4 == 0;
        let run_portals = tick % 5 == 0;
        // Every 4 seconds, clear mobs left inside an empty arena so they never pile up.
        let run_cleanup = tick % 80 == 0;
        if !run_regen && !run_portals && !run_cleanup {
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

        let players = overworld.players.load();
        let arena_has_players = players
            .iter()
            .any(|p| Self::is_pos_in_arena(p.living_entity.entity.pos.load()));

        if run_regen {
            self.tick_animated_regen(&overworld, arena_has_players);
        }
        if run_cleanup && !arena_has_players {
            Self::despawn_arena_mobs(&overworld);
        }

        if !run_portals {
            return;
        }
        let now = Instant::now();

        for world in worlds.iter() {
            if world.dimension.minecraft_name == "minecraft:overworld" {
                continue;
            }
            for player in world.players.load().iter() {
                if !player.living_entity.is_alive()
                    || self.has_pending_respawn(player.gameprofile.id)
                {
                    continue;
                }
                if self.is_in_pvp(player.gameprofile.id) {
                    self.exit_arena(player, None, false, "left arena dimension");
                }
            }
        }

        if players.is_empty() {
            return;
        }

        for player in players.iter() {
            let pid = player.gameprofile.id;
            if !player.living_entity.is_alive() || self.has_pending_respawn(pid) {
                continue;
            }
            let pos = player.living_entity.entity.pos.load();
            let in_pvp = self.is_in_pvp(pid);

            if in_pvp {
                if !self.is_on_cooldown(pid, now) && self.return_portal.contains(pos) {
                    self.exit_arena(player, Some(&overworld), true, "return gate");
                    continue;
                }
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
                        if fell_near_island {
                            "fell off arena"
                        } else {
                            "left arena"
                        },
                    );
                }
            } else {
                // Auto-enroll anyone who entered the arena via /tp, /tpa, /home, or flying
                // so nobody can bring Survival gear in or smuggle PvP Shulker loot out!
                if Self::is_pos_in_arena(pos) {
                    if self.save_survival_and_clear(player) {
                        self.record_cooldown(pid, now);
                        player.set_health(20.0);
                        player.hunger_manager.level.store(20);
                        player.send_system_message(&TextComponent::text(
                            "§6§l[PvP Arena] §aEntered PvP Zone — your Survival inventory is safely saved & cleared! Leave via the North Gate or §b/leavepvp §ato get your items back.",
                        ));
                        info!(
                            "[PvP] Auto-enrolled {} into PvP Arena (entered via teleport/flight)",
                            player.gameprofile.name
                        );
                    }
                    continue;
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_manager(dir: &std::path::Path) -> PvpArenaManager {
        let _ = fs::create_dir_all(dir);
        PvpArenaManager {
            saved_dir: dir.to_path_buf(),
            snapshot_path: dir.join("snap.bin"),
            in_pvp: Mutex::new(HashSet::new()),
            cooldowns: Mutex::new(HashMap::new()),
            regen: Mutex::new(RegenState {
                snapshot: None,
                scan_cursor: 0,
                dirty: HashMap::new(),
                force_immediate: false,
                sound_counter: 0,
            }),
            pending_arena_respawn: Mutex::new(HashSet::new()),
            tick_counter: AtomicU64::new(0),
            ground_portal: PortalBox {
                x: 14.5,
                y: 67.0,
                z: 38.5,
                rx: 2.5,
                ry: 3.5,
                rz: 3.2,
                arrival_x: SPAWN_RETURN.x,
                arrival_y: SPAWN_RETURN.y,
                arrival_z: SPAWN_RETURN.z,
                arrival_yaw: SPAWN_RETURN_YAW,
            },
            sky_portal: PortalBox {
                x: 21.5,
                y: 179.0,
                z: 0.5,
                rx: 2.5,
                ry: 3.5,
                rz: 3.2,
                arrival_x: 15.5,
                arrival_y: 177.0,
                arrival_z: 0.5,
                arrival_yaw: 90.0,
            },
            return_portal: PortalBox {
                x: 220.5,
                y: 183.0,
                z: -42.0,
                rx: 3.5,
                ry: 4.0,
                rz: 2.5,
                arrival_x: ARENA_ARRIVAL.x,
                arrival_y: ARENA_ARRIVAL.y,
                arrival_z: ARENA_ARRIVAL.z,
                arrival_yaw: ARENA_ARRIVAL_YAW,
            },
        }
    }

    #[test]
    fn arena_arrival_does_not_overlap_return_portal() {
        let mgr = test_manager(&std::env::temp_dir().join("fpvp_test_portal_gap"));
        assert!(PvpArenaManager::is_pos_in_arena(ARENA_ARRIVAL));
        assert!(
            !mgr.return_portal.contains(ARENA_ARRIVAL),
            "ARENA_ARRIVAL must stay outside return_portal hitbox"
        );
        assert!(
            !mgr.ground_portal.contains(SPAWN_RETURN),
            "SPAWN_RETURN must stay outside ground_portal hitbox"
        );
    }

    #[test]
    fn peek_pending_respawn_keeps_entry_until_finalized() {
        let dir = std::env::temp_dir().join(format!("fpvp_test_pending_{}", Uuid::new_v4()));
        let mgr = test_manager(&dir);
        let pid = Uuid::new_v4();
        assert!(mgr.peek_pending_arena_respawn(pid).is_none());
        mgr.pending_arena_respawn.lock().unwrap().insert(pid);
        assert!(mgr.has_pending_respawn(pid));
        assert_eq!(
            mgr.peek_pending_arena_respawn(pid),
            Some((ARENA_ARRIVAL, ARENA_ARRIVAL_YAW))
        );
        // Peeking twice must not consume the target early
        assert!(mgr.has_pending_respawn(pid));
        mgr.pending_arena_respawn.lock().unwrap().remove(&pid);
        assert!(!mgr.has_pending_respawn(pid));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn arena_chunks_are_protected_from_natural_spawns() {
        // Arena spans roughly chunk x 10..17, z -4..3; a 24-block margin is added.
        assert!(PvpArenaManager::is_chunk_spawn_protected(13, 0));
        assert!(PvpArenaManager::is_chunk_spawn_protected(9, -5));
        assert!(PvpArenaManager::is_chunk_spawn_protected(18, 4));
        assert!(!PvpArenaManager::is_chunk_spawn_protected(0, 0));
        assert!(!PvpArenaManager::is_chunk_spawn_protected(19, 0));
        assert!(!PvpArenaManager::is_chunk_spawn_protected(13, 5));
    }

    #[test]
    fn cooldown_uses_explicit_expiry_deadline() {
        let dir = std::env::temp_dir().join(format!("fpvp_test_cd_{}", Uuid::new_v4()));
        let mgr = test_manager(&dir);
        let pid = Uuid::new_v4();
        let t0 = Instant::now();
        mgr.record_cooldown_for(pid, t0, Duration::from_secs(5));
        assert!(mgr.is_on_cooldown(pid, t0));
        assert!(mgr.is_on_cooldown(pid, t0 + Duration::from_secs(4)));
        assert!(!mgr.is_on_cooldown(pid, t0 + Duration::from_secs(6)));
        let _ = fs::remove_dir_all(&dir);
    }
}
