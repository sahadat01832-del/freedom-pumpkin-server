//! Zero-idle-CPU localhost-only UDP NPC control hook (`127.0.0.1:19150`) and
//! lightweight server-side AI agent reflex motor (`<= 1 ms/tick` cap).
//!
//! Protocol is 100% aligned with `pumpkin-voice-relay` (`npc_ai.rs` + `npc_config.rs`):
//! - Inbound commands: `subscribe`, `unsubscribe`, `say`, `look_at`, `move_to`,
//!   `follow`, `stop`, `attack`, `status`, `swing_hand`, `set_pose`, `set_model_tag`,
//!   `teleport`, `respawn`, `eat_or_use`, `inventory_summary`, `mine_block`,
//!   `place_block`, `craft_item`, `build_blueprint`.
//! - Outbound events pushed to the subscribed loopback relay socket:
//!   `ON_HURT`, `ON_CHAT`, `ON_DEATH`.
//!
//! Environment override: `PUMPKIN_NPC_HOOK_ADDR` (must be loopback; set `"off"` to disable).

use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, UdpSocket as StdUdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use pumpkin_data::Block;
use pumpkin_data::damage::DamageType;
use pumpkin_data::data_component_impl::{EquipmentSlot, ProfileImpl, ProfileProperty};
use pumpkin_data::dimension::Dimension;
use pumpkin_data::entity::{EntityPose, EntityType};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_protocol::bedrock::client::CMoveActorAbsolute;
use pumpkin_protocol::bedrock::server::text::SText;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::codec::var_ulong::VarULong;
use pumpkin_protocol::java::client::play::{
    Animation, CEntityAnimation, CEntityPositionSync, CHeadRot, CSystemChatMessage, CUpdateEntityRot,
};
use pumpkin_util::math::pack_degrees;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::wrap_degrees;
use pumpkin_util::text::TextComponent;
use pumpkin_world::world::BlockFlags;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tracing::{info, warn};
use uuid::Uuid;

use crate::entity::decoration::mannequin::MannequinEntity;
use crate::entity::item::ItemEntity;
use crate::entity::player::Player;
use crate::entity::EntityBase;
use crate::entity::r#type::from_type;
use crate::pocket::POCKET;
use crate::pocket::model3d::is_valid_model_id;
use crate::pocket::npc_agent::{
    AgentInventory, BlueprintStep, DEFAULT_AI_AGENTS_PATH, DEFAULT_GUIDE_TAG, GridPos,
    MAX_ASTAR_NODES, PrereqStep, ToolKind, ToolTier, canonical_drop_for_block,
    craft_from_inventory, crop_seed_for_block, find_local_path, generate_blueprint_steps,
    is_crop_block, is_log_block, is_ore_block, is_station_block, item_tool_tier,
    load_agents_config, normalize_key, resolve_mining_prerequisites, smelt_from_inventory,
};
use crate::server::Server;
use crate::world::World;

pub const DEFAULT_NPC_HOOK_ADDR: &str = "127.0.0.1:19150";
const MAX_DATAGRAM_BYTES: usize = 4096;
const MAX_MOVE_STEP: f64 = 32.0;
const EYE_HEIGHT_APPROX: f64 = 1.62;
const SUBSCRIBER_TTL: Duration = Duration::from_secs(30);
const TICK_BUDGET: Duration = Duration::from_micros(900); // Hard cap <= 1 ms/tick
const REACH_DIST_SQ: f64 = 4.5 * 4.5;
const MELEE_RANGE_SQ: f64 = 3.2 * 3.2;
const ATTACK_COOLDOWN_TICKS: u64 = 12;
const MINE_COOLDOWN_TICKS: u64 = 10;
const PLACE_COOLDOWN_TICKS: u64 = 4;
const FOLLOW_REPATH_TICKS: u64 = 12;
const AUTO_RESPAWN_DELAY: Duration = Duration::from_secs(2);
/// Fix B: duplicate respawn commands for the same tag within this window are ignored.
const RESPAWN_DEBOUNCE: Duration = Duration::from_secs(2);
/// Objective 4: ground-item pickup scan radius (blocks) around the agent.
const GROUND_PICKUP_RANGE_SQ: f64 = 2.5 * 2.5;
const PICKUP_SCAN_INTERVAL_TICKS: u64 = 10;
const INVULN_HURT_EVENT_COOLDOWN: Duration = Duration::from_secs(2);
const ON_POS_MIN_INTERVAL: Duration = Duration::from_millis(250); // Max ~4 Hz
const ON_POS_MIN_DIST_SQ: f64 = 0.5 * 0.5;
const INTERACT_EVENT_COOLDOWN: Duration = Duration::from_millis(500);
const MAX_BLUEPRINT_STEPS: usize = 600;
const GESTURE_PROPERTY_NAME: &str = "freedom_gesture";

#[derive(Debug, Deserialize)]
pub struct NpcCommand {
    pub cmd: String,
    #[serde(default)]
    pub id: Option<Value>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default)]
    pub z: Option<f64>,
    #[serde(default)]
    pub dim: Option<u8>,
    #[serde(default)]
    pub yaw: Option<f32>,
    #[serde(default)]
    pub pitch: Option<f32>,
    #[serde(default)]
    pub speed: Option<f64>,
    #[serde(default)]
    pub player: Option<String>,
    #[serde(default)]
    pub player_uuid: Option<String>,
    #[serde(default)]
    pub hand: Option<String>,
    #[serde(default)]
    pub pose: Option<String>,
    #[serde(default)]
    pub model_tag: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub block: Option<String>,
    #[serde(default)]
    pub item: Option<String>,
    #[serde(default)]
    pub count: Option<u32>,
    #[serde(default)]
    pub gesture: Option<String>,
    #[serde(default)]
    pub invulnerable: Option<bool>,
    #[serde(default)]
    pub movable: Option<bool>,
    #[serde(default)]
    pub origin: Option<Value>,
    #[serde(default)]
    pub blueprint: Option<Value>,
    #[serde(default)]
    pub ack: bool,
}

#[derive(Debug, Serialize)]
struct NpcAck {
    ok: bool,
    cmd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    entity_uuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inventory: Option<Value>,
}

impl NpcAck {
    fn ok(cmd: String, entity_uuid: Option<String>) -> Self {
        Self {
            ok: true,
            cmd,
            entity_uuid,
            error: None,
            status: None,
            inventory: None,
        }
    }

    fn err(cmd: String, entity_uuid: Option<String>, msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            cmd,
            entity_uuid,
            error: Some(msg.into()),
            status: None,
            inventory: None,
        }
    }
}

#[derive(Clone, Debug)]
enum AgentTask {
    MoveTo {
        goal: Vector3<f64>,
        speed: f64,
        path: VecDeque<GridPos>,
    },
    Follow {
        player_name: String,
        player_uuid: Option<Uuid>,
        path: VecDeque<GridPos>,
        last_repath_tick: u64,
    },
    Attack {
        target_name: String,
        last_attack_tick: u64,
        strafe_dir: f64,
        /// Cached chase path, refreshed every few ticks instead of running A* every tick.
        path: VecDeque<GridPos>,
        last_repath_tick: u64,
    },
    MineBlock {
        pos: BlockPos,
        block_name: String,
        ticks_waited: u64,
        path: VecDeque<GridPos>,
    },
    GatherQueue {
        label: String,
        targets: VecDeque<(BlockPos, String)>,
        ticks_waited: u64,
        collected: u32,
        replant_crops: bool,
        path: VecDeque<GridPos>,
    },
    PlaceBlock {
        pos: BlockPos,
        block_name: String,
        path: VecDeque<GridPos>,
    },
    BuildBlueprint {
        queue: VecDeque<BlueprintStep>,
        path: VecDeque<GridPos>,
        last_place_tick: u64,
    },
}

#[derive(Clone, Debug, Serialize)]
struct HandItemState {
    item: String,
    count: u32,
}

#[derive(Clone, Debug)]
struct AgentState {
    name: String,
    inv: AgentInventory,
    task: Option<AgentTask>,
    mainhand: Option<HandItemState>,
    offhand: Option<HandItemState>,
    pose: String,
    active_gesture: String,
    last_invuln_hurt_event: Option<Instant>,
    last_interact_event: Option<Instant>,
    last_emitted_pos: Option<Vector3<f64>>,
    last_pos_emit: Option<Instant>,
    last_attacker_pos: Option<Vector3<f64>>,
    last_eat: Option<Instant>,
    /// Next server tick when idle free-will instinct may pick a new activity.
    next_instinct_tick: u64,
    /// Anchor position for safe autonomous wandering (set on first spawn/seen).
    home_pos: Option<Vector3<f64>>,
    /// Simple deterministic PRNG seed per agent for varied natural behavior.
    instinct_rng: u64,
    /// Prevents repeated social gestures at the same player.
    last_social_tick: u64,
    /// Smoothed head rotation, so the NPC turns like a player instead of snapping.
    look_yaw: f32,
    look_pitch: f32,
}

impl AgentState {
    fn new(name: String) -> Self {
        Self {
            name,
            inv: AgentInventory::with_starter_kit(),
            task: None,
            mainhand: None,
            offhand: None,
            pose: "standing".to_owned(),
            active_gesture: "none".to_owned(),
            last_invuln_hurt_event: None,
            last_interact_event: None,
            last_emitted_pos: None,
            last_pos_emit: None,
            last_attacker_pos: None,
            last_eat: None,
            next_instinct_tick: 0,
            home_pos: None,
            instinct_rng: 0x9E37_79B9_7F4A_7C15,
            last_social_tick: 0,
            look_yaw: 0.0,
            look_pitch: 0.0,
        }
    }

    fn next_rand(&mut self) -> u64 {
        let mut x = self.instinct_rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.instinct_rng = if x == 0 { 0xCAFE_BABE_1234_5678 } else { x };
        self.instinct_rng
    }

    fn hand_state_json(&self) -> Value {
        let mh = self
            .mainhand
            .as_ref()
            .map(|h| json!({"item": h.item, "count": h.count}))
            .unwrap_or_else(|| json!({"item": "", "count": 0}));
        let oh = self
            .offhand
            .as_ref()
            .map(|h| json!({"item": h.item, "count": h.count}))
            .unwrap_or_else(|| json!({"item": "", "count": 0}));
        json!({
            "mainhand": mh,
            "offhand": oh,
            "pose": self.pose,
            "active_gesture": self.active_gesture,
        })
    }

    fn mainhand_name(&self) -> &str {
        self.mainhand.as_ref().map_or("bare_hand", |h| h.item.as_str())
    }

    fn offhand_name(&self) -> &str {
        self.offhand.as_ref().map_or("empty", |h| h.item.as_str())
    }

    fn task_label(&self) -> &'static str {
        match &self.task {
            None => "idle",
            Some(AgentTask::MoveTo { .. }) => "move_to",
            Some(AgentTask::Follow { .. }) => "follow",
            Some(AgentTask::Attack { .. }) => "attack",
            Some(AgentTask::MineBlock { .. }) => "mine_block",
            Some(AgentTask::GatherQueue { .. }) => "gather",
            Some(AgentTask::PlaceBlock { .. }) => "place_block",
            Some(AgentTask::BuildBlueprint { .. }) => "build_blueprint",
        }
    }
}

#[derive(Clone, Debug)]
struct PendingRespawn {
    tag: String,
    due_at: Instant,
}

#[derive(Default)]
struct HookRuntime {
    subscriber: Option<(SocketAddr, Instant)>,
    last_no_sub_warn: Option<Instant>,
    agents: HashMap<String, AgentState>,
    pending_respawns: Vec<PendingRespawn>,
    last_respawn_at: HashMap<String, Instant>,
}

/// Fix B helpers (unit-tested): a completed respawn cancels the delayed
/// fallback for the same tag, and repeat claims inside the debounce window
/// are rejected so Chisa can never double-spawn back-to-back.
fn cancel_pending_respawn(state: &mut HookRuntime, tag: &str) {
    state.pending_respawns.retain(|r| r.tag != tag);
}

fn try_claim_respawn(state: &mut HookRuntime, tag: &str, now: Instant) -> bool {
    cancel_pending_respawn(state, tag);
    if let Some(last) = state.last_respawn_at.get(tag)
        && now.duration_since(*last) < RESPAWN_DEBOUNCE
    {
        return false;
    }
    state.last_respawn_at.insert(tag.to_owned(), now);
    true
}

fn agent_entity_alive(server: &Arc<Server>, tag: &str) -> bool {
    let Some((_, entity)) = find_entity_by_tag(server, tag) else {
        return false;
    };
    match entity.get_living_entity() {
        Some(living) => living.health.load() > 0.0,
        None => true,
    }
}

/// Items Chisa holds in her off hand (main hand stays free for tools/food).
fn is_offhand_item(item_key: &str) -> bool {
    matches!(
        item_key,
        "shield" | "totem_of_undying" | "torch" | "soul_torch"
    )
}

/// Tools/weapons are unique: giving one consumes exactly 1 from the player.
fn is_tool_like(item_key: &str) -> bool {
    item_key.ends_with("_sword")
        || item_key.ends_with("_pickaxe")
        || item_key.ends_with("_axe")
        || item_key.ends_with("_shovel")
        || item_key.ends_with("_hoe")
        || item_key == "shield"
        || item_key == "totem_of_undying"
        || item_key == "bow"
        || item_key == "crossbow"
        || item_key == "trident"
        || item_key == "fishing_rod"
}

fn gift_take_count(item_key: &str, requested: u32, held: u32) -> u32 {
    if held == 0 {
        return 0;
    }
    if is_tool_like(item_key) {
        1
    } else {
        requested.min(held)
    }
}

fn weapon_damage_for(item_key: &str) -> f32 {
    match item_key {
        "netherite_sword" => 8.0,
        "diamond_sword" => 7.0,
        "iron_sword" => 6.0,
        "stone_sword" => 5.0,
        "wooden_sword" => 4.0,
        "netherite_axe" => 10.0,
        "diamond_axe" => 9.0,
        "iron_axe" => 9.0,
        "stone_axe" => 9.0,
        "wooden_axe" => 7.0,
        _ => 0.0,
    }
}

/// Actual equipped main-hand weapon drives damage; otherwise best in bag.
fn equipped_weapon_damage(agent: &AgentState) -> (f32, String) {
    if let Some(hand) = &agent.mainhand {
        let dmg = weapon_damage_for(&hand.item);
        if dmg > 0.0 {
            return (dmg, hand.item.clone());
        }
    }
    agent.inv.best_weapon_damage()
}

fn tool_kind_for_block(block_name: &str) -> ToolKind {
    if block_name.contains("log")
        || block_name.contains("planks")
        || block_name.contains("wood")
        || block_name.contains("leaves")
    {
        ToolKind::Axe
    } else if block_name.contains("dirt")
        || block_name.contains("sand")
        || block_name.contains("gravel")
        || block_name.contains("clay")
        || block_name.contains("snow")
    {
        ToolKind::Shovel
    } else {
        ToolKind::Pickaxe
    }
}

fn mine_ticks_required(tier: ToolTier) -> u64 {
    match tier {
        ToolTier::Hand => MINE_COOLDOWN_TICKS,
        ToolTier::Wood => 6,
        ToolTier::Stone => 4,
        ToolTier::Iron => 3,
        ToolTier::Diamond => 2,
        ToolTier::Netherite => 1,
    }
}

fn mine_ticks_required_for(block_name: &str, agent: &AgentState) -> u64 {
    let kind = tool_kind_for_block(block_name);
    let tier = agent
        .mainhand
        .as_ref()
        .filter(|hand| hand.item.ends_with(kind.suffix()))
        .map_or_else(
            || agent.inv.best_tool_tier(kind),
            |hand| item_tool_tier(&hand.item),
        );
    mine_ticks_required(tier)
}

static HOOK_STATE: LazyLock<Mutex<HookRuntime>> = LazyLock::new(|| Mutex::new(HookRuntime::default()));
static EVENT_SOCK: LazyLock<Option<StdUdpSocket>> = LazyLock::new(|| {
    let sock = StdUdpSocket::bind("127.0.0.1:0").ok()?;
    let _ = sock.set_nonblocking(true);
    Some(sock)
});
static HAS_SUBSCRIBER: AtomicBool = AtomicBool::new(false);
static HAS_ACTIVE_WORK: AtomicBool = AtomicBool::new(false);
static TICK_SEQ: AtomicU64 = AtomicU64::new(0);
static GESTURE_SEQ: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Public API for commands & hooks
// ---------------------------------------------------------------------------

/// Fast atomic check used by chat/damage hooks for zero overhead when idle.
#[inline]
#[must_use]
pub fn is_event_subscribed() -> bool {
    HAS_SUBSCRIBER.load(Ordering::Relaxed)
}

/// Compact runtime status string for `/ai status`.
#[must_use]
pub fn runtime_status_summary() -> String {
    let Ok(state) = HOOK_STATE.lock() else {
        return "unavailable".to_owned();
    };
    let sub = match state.subscriber {
        Some((addr, ts)) if ts.elapsed() < SUBSCRIBER_TTL => format!("{addr} (live)"),
        _ => "none".to_owned(),
    };
    let mut active = Vec::new();
    for a in state.agents.values() {
        active.push(format!(
            "{}[{}: {}]",
            a.name,
            a.task_label(),
            a.inv.format_short()
        ));
    }
    if active.is_empty() {
        format!("relay={sub}, agents=idle")
    } else {
        format!("relay={sub}, {}", active.join(" | "))
    }
}

fn uuid_to_i32_array(uuid: Uuid) -> [i32; 4] {
    let v = uuid.as_u128();
    [
        (v >> 96) as i32,
        (v >> 64) as i32,
        (v >> 32) as i32,
        v as i32,
    ]
}

fn match_active_agent<'a>(
    agents: &'a [crate::pocket::npc_agent::AiAgentEntry],
    base: &crate::entity::Entity,
    tags: &[String],
) -> Option<&'a crate::pocket::npc_agent::AiAgentEntry> {
    let plain_name = (**base.custom_name.load())
        .as_ref()
        .map(|c| strip_mc_codes(&c.clone().get_text()).to_ascii_lowercase())
        .unwrap_or_default();
    agents.iter().find(|a| {
        let at = a.effective_tag();
        let mtag = format!("glb_{}", a.effective_model_3d());
        let name_lc = a.name.trim().to_ascii_lowercase();
        tags.iter().any(|t| t == at || t.eq_ignore_ascii_case(&mtag))
            || (!plain_name.is_empty() && !name_lc.is_empty() && plain_name.contains(&name_lc))
    })
}

/// Emits `ON_CHAT` to the subscribed relay for each active AI agent near the speaker.
pub fn on_player_chat(server: &Arc<Server>, player: &Arc<Player>, message: &str) {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return;
    }
    let cfg = load_agents_config(Path::new(DEFAULT_AI_AGENTS_PATH));
    let active = cfg.active_agents();
    if active.is_empty() {
        return;
    }
    let ppos = player.living_entity.entity.pos.load();
    let player_name = &player.gameprofile.name;

    for agent in active {
        if player_name.eq_ignore_ascii_case(&agent.name) {
            continue;
        }
        let tag = agent.effective_tag().to_owned();
        let (ax, ay, az) = find_entity_by_tag(server, &tag)
            .map(|(_, e)| {
                let p = e.get_entity().pos.load();
                (p.x, p.y, p.z)
            })
            .unwrap_or((
                f64::from(agent.position.x),
                f64::from(agent.position.y),
                f64::from(agent.position.z),
            ));
        let dx = ppos.x - ax;
        let dy = ppos.y - ay;
        let dz = ppos.z - az;
        let max_r = f64::from(agent.effective_radius()) * 2.0;
        if dx * dx + dy * dy + dz * dz > max_r * max_r {
            continue;
        }
        let ev = build_on_chat_event(
            &tag,
            &agent.effective_model_3d(),
            &agent.name,
            player_name,
            trimmed,
            ppos,
        );
        emit_event(&ev);
    }
}

/// Emits `ON_HURT` when an active AI-tagged entity takes damage (or gets poked while invulnerable)
/// and triggers a lightweight instant local reflex even while waiting for the LLM.
pub fn on_entity_hurt(
    server: &Arc<Server>,
    victim: &dyn EntityBase,
    attacker: Option<&dyn EntityBase>,
    damage: f32,
    remaining_hp: f32,
    invulnerable_poke: bool,
) {
    let base = victim.get_entity();
    let tags: Vec<String> = base
        .scoreboard_tags
        .lock()
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    let has_name = (**base.custom_name.load()).is_some();
    if tags.is_empty() && !has_name {
        return;
    }
    let cfg = load_agents_config(Path::new(DEFAULT_AI_AGENTS_PATH));
    let active = cfg.active_agents();
    let Some(agent) = match_active_agent(&active, base, &tags) else {
        return;
    };
    let tag = agent.effective_tag().to_owned();

    if invulnerable_poke {
        let Ok(mut state) = HOOK_STATE.lock() else {
            return;
        };
        let entry = state
            .agents
            .entry(tag.clone())
            .or_insert_with(|| AgentState::new(agent.name.clone()));
        if entry
            .last_invuln_hurt_event
            .is_some_and(|t| t.elapsed() < INVULN_HURT_EVENT_COOLDOWN)
        {
            return;
        }
        entry.last_invuln_hurt_event = Some(Instant::now());
    }

    let (attacker_name, weapon, direction) = if let Some(atk) = attacker {
        let name = atk
            .get_player()
            .map(|p| p.gameprofile.name.clone())
            .unwrap_or_else(|| atk.get_entity().entity_type.resource_name.to_owned());
        let weapon = atk
            .get_living_entity()
            .map(|l| {
                let stack = l.held_item(atk);
                if stack.is_empty() {
                    "bare hand".to_owned()
                } else {
                    stack.item.registry_key.to_owned()
                }
            })
            .unwrap_or_else(|| "bare hand".to_owned());
        let dir = compass_direction(base.pos.load(), atk.get_entity().pos.load());

        // Instant local reflex: turn to face attacker, swing arm, and step back if free_will_actions.
        if agent.free_will_actions
            && let Some((world, _)) = find_entity_by_tag(server, &tag)
        {
            let vpos = base.pos.load();
            let apos = atk.get_entity().pos.load();
            let (yaw, pitch) = compute_look_angles(
                vpos,
                Vector3::new(apos.x, apos.y + EYE_HEIGHT_APPROX, apos.z),
            );
            broadcast_rotation(&world, base, yaw, pitch);
            swing_hand(&world, base, false);
            if !invulnerable_poke {
                let dx = vpos.x - apos.x;
                let dz = vpos.z - apos.z;
                let len = dx.hypot(dz).max(0.01);
                let step = Vector3::new(vpos.x + dx / len * 0.45, vpos.y, vpos.z + dz / len * 0.45);
                let gp = GridPos::new(step.x.floor() as i32, step.y.floor() as i32, step.z.floor() as i32);
                if is_standable_world(&world, gp) {
                    if let Some(m) = victim.cast_any().downcast_ref::<MannequinEntity>() {
                        m.set_immovable(false);
                    }
                    base.set_has_no_gravity(false);
                    let _ = try_step_safely(&world, victim, vpos, step, 0.45, yaw, pitch);
                }
            }
        }
        (name, weapon, dir)
    } else {
        ("environment".to_owned(), "unknown".to_owned(), "nearby")
    };

    let (mainhand_name, offhand_name) = {
        let Ok(mut state) = HOOK_STATE.lock() else {
            return;
        };
        let entry = state
            .agents
            .entry(tag.clone())
            .or_insert_with(|| AgentState::new(agent.name.clone()));
        if let Some(atk) = attacker {
            entry.last_attacker_pos = Some(atk.get_entity().pos.load());
        }
        (entry.mainhand_name().to_owned(), entry.offhand_name().to_owned())
    };
    let hp_for_check = if remaining_hp > 0.0 {
        remaining_hp
    } else {
        victim.get_living_entity().map_or(20.0, |l| l.health.load())
    };
    let can_fight_back = agent.free_will_actions && hp_for_check > 4.0;

    let ev = build_on_hurt_event(
        &tag,
        &tags,
        &agent.name,
        &attacker_name,
        &weapon,
        damage,
        remaining_hp,
        direction,
        &mainhand_name,
        &offhand_name,
        can_fight_back,
    );
    emit_event(&ev);
}

/// Emits `ON_PLAYER_INTERACT` when a player right-clicks an active AI mannequin (Java or Bedrock).
/// Emits `ON_PORTAL_ARRIVE` when a player steps through the Sky Spawn portal so
/// the AI NPC greets them in real Gemini Live voice + wave gesture (instead of
/// static hardcoded chat text). Returns `true` when an active AI subscriber got it.
pub fn on_portal_arrive(
    player_name: &str,
    first_visit: bool,
    x: f64,
    y: f64,
    z: f64,
) -> bool {
    if !HAS_SUBSCRIBER.load(Ordering::Relaxed) {
        return false;
    }
    let cfg = load_agents_config(Path::new(DEFAULT_AI_AGENTS_PATH));
    let active = cfg.active_agents();
    let Some(agent) = active.first() else {
        return false;
    };
    let tag = agent.effective_tag().to_owned();
    let ev = serde_json::json!({
        "event": "ON_PORTAL_ARRIVE",
        "type": "ON_PORTAL_ARRIVE",
        "tag": tag,
        "name": agent.name,
        "player": player_name,
        "first_visit": first_visit,
        "x": x,
        "y": y,
        "z": z,
    });
    emit_event(&ev);
    true
}

pub fn on_player_interact(
    _server: &Arc<Server>,
    player: &Arc<Player>,
    target: &dyn EntityBase,
    stack: &ItemStack,
) {
    if !HAS_SUBSCRIBER.load(Ordering::Relaxed) {
        return;
    }
    let base = target.get_entity();
    let tags: Vec<String> = base
        .scoreboard_tags
        .lock()
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    let has_name = (**base.custom_name.load()).is_some();
    if tags.is_empty() && !has_name {
        return;
    }
    let cfg = load_agents_config(Path::new(DEFAULT_AI_AGENTS_PATH));
    let active = cfg.active_agents();
    let Some(agent) = match_active_agent(&active, base, &tags) else {
        return;
    };
    let tag = agent.effective_tag().to_owned();
    {
        let Ok(mut state) = HOOK_STATE.lock() else {
            return;
        };
        let entry = state
            .agents
            .entry(tag.clone())
            .or_insert_with(|| AgentState::new(agent.name.clone()));
        if entry
            .last_interact_event
            .is_some_and(|t| t.elapsed() < INTERACT_EVENT_COOLDOWN)
        {
            return;
        }
        entry.last_interact_event = Some(Instant::now());
    }
    let ppos = player.living_entity.entity.pos.load();
    let distance = dist_sq(ppos, base.pos.load()).sqrt();
    let (hand_item, item_count) = if stack.is_empty() {
        ("empty".to_owned(), 0u32)
    } else {
        (stack.item.registry_key.to_owned(), u32::from(stack.item_count))
    };
    let ev = build_on_player_interact_event(
        &tag,
        &tags,
        &agent.name,
        &player.gameprofile.name,
        &hand_item,
        item_count,
        distance,
    );
    emit_event(&ev);
}

/// Emits `ON_DEATH` and schedules a clean auto-respawn fallback so Chisa never stays dead.
pub fn on_entity_death(_server: &Arc<Server>, victim: &dyn EntityBase) {
    let base = victim.get_entity();
    let tags: Vec<String> = base
        .scoreboard_tags
        .lock()
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    let has_name = (**base.custom_name.load()).is_some();
    if tags.is_empty() && !has_name {
        return;
    }
    let cfg = load_agents_config(Path::new(DEFAULT_AI_AGENTS_PATH));
    let Some(agent) = match_active_agent(&cfg.agents, base, &tags) else {
        return;
    };
    let tag = agent.effective_tag().to_owned();
    info!("[NPC_HOOK] ON_DEATH matched agent={} tag={} uuid={}", agent.name, tag, base.entity_uuid);

    let ev = build_on_death_event(&tag, &tags, &agent.name);
    emit_event(&ev);

    if let Ok(mut state) = HOOK_STATE.lock() {
        if let Some(a) = state.agents.get_mut(&tag) {
            a.task = None;
        }
        if !state.pending_respawns.iter().any(|r| r.tag == tag) {
            state.pending_respawns.push(PendingRespawn {
                tag,
                due_at: Instant::now() + AUTO_RESPAWN_DELAY,
            });
            HAS_ACTIVE_WORK.store(true, Ordering::Relaxed);
        }
    }
}

/// Respawns the requested AI agent (or default Chisa guide NPC) cleanly.
pub fn respawn_agent_by_id_or_default(server: &Arc<Server>, target: Option<&str>) -> Result<String, String> {
    let cfg = load_agents_config(Path::new(DEFAULT_AI_AGENTS_PATH));
    let chosen = target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|wanted| {
            cfg.agents.iter().find(|a| {
                a.id.eq_ignore_ascii_case(wanted)
                    || a.name.eq_ignore_ascii_case(wanted)
                    || a.effective_tag().eq_ignore_ascii_case(wanted)
            })
        })
        .or_else(|| cfg.agents.first());

    if let Some(agent) = chosen {
        let model_tag = format!("glb_{}", agent.effective_model_3d());
        respawn_agent_entity(
            server,
            agent.effective_tag(),
            &agent.name,
            &model_tag,
            Vector3::new(
                f64::from(agent.position.x),
                f64::from(agent.position.y),
                f64::from(agent.position.z),
            ),
            agent.position.dim,
            agent.invulnerable,
            agent.free_will_actions,
        )
    } else {
        POCKET.sky_portal.respawn_guide_npc(server, &POCKET.sky_portal.cfg())
    }
}

// ---------------------------------------------------------------------------
// Server-tick reflex motor (0% idle CPU, <= 1 ms/tick hard cap)
// ---------------------------------------------------------------------------

pub fn tick_npc_agents(server: &Arc<Server>) {
    if !HAS_ACTIVE_WORK.load(Ordering::Relaxed) {
        return;
    }
    let start = Instant::now();
    let tick = TICK_SEQ.fetch_add(1, Ordering::Relaxed);

    // Expire stale relay subscriber if relay stopped heartbeating.
    let (respawns_due, active_tags, known_tags) = {
        let Ok(mut state) = HOOK_STATE.lock() else {
            return;
        };
        if let Some((_, ts)) = state.subscriber
            && ts.elapsed() >= SUBSCRIBER_TTL
        {
            state.subscriber = None;
            HAS_SUBSCRIBER.store(false, Ordering::Relaxed);
        }
        let mut due = Vec::new();
        let mut keep = Vec::new();
        for item in state.pending_respawns.drain(..) {
            if Instant::now() >= item.due_at {
                due.push(item.tag);
            } else {
                keep.push(item);
            }
        }
        state.pending_respawns = keep;

        let tags: Vec<String> = state
            .agents
            .iter()
            .filter(|(_, a)| a.task.is_some())
            .map(|(k, _)| k.clone())
            .collect();
        let known: Vec<String> = state.agents.keys().cloned().collect();
        // Keep the motor awake while an agent is registered so ground pickup
        // works between tasks; `unsubscribe` (AI OFF) still stops it.
        if known.is_empty() && state.pending_respawns.is_empty() {
            HAS_ACTIVE_WORK.store(false, Ordering::Relaxed);
        }
        (due, tags, known)
    };

    for tag in respawns_due {
        // Fix B belt-and-braces: relay may have already respawned her.
        if agent_entity_alive(server, &tag) {
            continue;
        }
        let _ = respawn_agent_by_id_or_default(server, Some(&tag));
    }

    if tick % PICKUP_SCAN_INTERVAL_TICKS == 0 {
        for tag in &known_tags {
            if start.elapsed() >= TICK_BUDGET {
                break;
            }
            try_pickup_ground_item(server, tag, start);
        }
    }

    for tag in active_tags {
        if start.elapsed() >= TICK_BUDGET {
            break;
        }
        step_agent_task(server, &tag, tick);
    }

    // Idle NPCs calmly watch nearby players (10 Hz, cheap, human-like).
    if tick % 10 == 0 {
        for tag in &known_tags {
            if start.elapsed() >= TICK_BUDGET {
                break;
            }
            idle_look_at_nearest_player(server, tag);
        }
    }

    // Pure Free Will + Survival Instinct (runs every 40 ticks = 2.0s only when
    // AI relay is subscribed, 0% CPU when AI is OFF, bounded by TICK_BUDGET).
    if HAS_SUBSCRIBER.load(Ordering::Relaxed) && tick % 40 == 0 {
        for tag in &known_tags {
            if start.elapsed() >= TICK_BUDGET {
                break;
            }
            step_agent_instinct(server, tag, tick);
        }
    }
}

/// Pure helper: chooses a safe autonomous instinct action kind without world IO.
#[derive(Debug, PartialEq, Eq)]
enum InstinctChoice {
    Eat,
    CookFood,
    CraftPlanks,
    CraftSticks,
    CraftWoodenPickaxe,
    HarvestCrops,
    ChopTree,
    MineStone,
    GreetPlayer,
    Wander,
    Rest,
}

fn choose_instinct(
    hp_ratio: f32,
    has_raw_food: bool,
    has_fuel: bool,
    log_count: u32,
    plank_count: u32,
    stick_count: u32,
    cobble_count: u32,
    food_count: u32,
    pickaxe_tier: ToolTier,
    can_greet_player: bool,
    outside_spawn_safe: bool,
    roll: u64,
) -> InstinctChoice {
    if hp_ratio < 0.80 && food_count > 0 {
        return InstinctChoice::Eat;
    }
    if food_count == 0 && has_raw_food && has_fuel {
        return InstinctChoice::CookFood;
    }
    if pickaxe_tier == ToolTier::Hand {
        if plank_count >= 3 && stick_count >= 2 {
            return InstinctChoice::CraftWoodenPickaxe;
        }
        if plank_count >= 2 && stick_count < 2 {
            return InstinctChoice::CraftSticks;
        }
        if log_count >= 1 && plank_count < 5 {
            return InstinctChoice::CraftPlanks;
        }
    }
    if can_greet_player && roll % 4 == 0 {
        return InstinctChoice::GreetPlayer;
    }
    let r = roll % 10;
    if outside_spawn_safe && food_count < 4 && r < 2 {
        return InstinctChoice::HarvestCrops;
    }
    if outside_spawn_safe && log_count < 4 && r < 4 {
        return InstinctChoice::ChopTree;
    }
    if outside_spawn_safe && pickaxe_tier >= ToolTier::Wood && cobble_count < 6 && r < 5 {
        return InstinctChoice::MineStone;
    }
    if r < 8 {
        return InstinctChoice::Wander;
    }
    InstinctChoice::Rest
}

fn step_agent_instinct(server: &Arc<Server>, tag: &str, tick: u64) {
    let Some((world, entity)) = find_entity_by_tag(server, tag) else {
        return;
    };
    let base = entity.get_entity();
    let cur_pos = base.pos.load();
    let hp_ratio = entity
        .get_living_entity()
        .map(|l| l.health.load() / l.get_max_health().max(1.0))
        .unwrap_or(1.0);

    // Quick lock check: skip if busy or still on natural pause cooldown.
    let (choice, home, agent_name) = {
        let Ok(mut state) = HOOK_STATE.lock() else {
            return;
        };
        let Some(a) = state.agents.get_mut(tag) else {
            return;
        };
        if a.task.is_some() || tick < a.next_instinct_tick {
            return;
        }
        if a.home_pos.is_none() {
            a.home_pos = Some(cur_pos);
        }
        let home = a.home_pos.unwrap_or(cur_pos);
        let log_count: u32 = a
            .inv
            .items
            .iter()
            .filter(|(k, _)| is_log_block(k))
            .map(|(_, v)| *v)
            .sum();
        let plank_count: u32 = a
            .inv
            .items
            .iter()
            .filter(|(k, _)| k.ends_with("_planks"))
            .map(|(_, v)| *v)
            .sum();
        let stick_count = a.inv.count("stick");
        let cobble_count = a.inv.count("cobblestone");
        let food_count = ["golden_apple", "cooked_beef", "cooked_porkchop", "bread", "apple", "carrot", "baked_potato"]
            .into_iter()
            .map(|f| a.inv.count(f))
            .sum();
        let has_raw_food = ["beef", "porkchop", "chicken", "mutton", "cod", "salmon", "potato"]
            .into_iter()
            .any(|f| a.inv.count(f) > 0);
        let has_fuel = a.inv.count("coal") > 0 || a.inv.count("charcoal") > 0 || plank_count > 0 || log_count > 0;
        let pick_tier = a.inv.best_tool_tier(ToolKind::Pickaxe);
        let can_greet = tick.saturating_sub(a.last_social_tick) >= 400
            && server.get_all_players().into_iter().any(|p| {
                p.world().dimension.minecraft_name == world.dimension.minecraft_name
                    && horizontal_dist_sq(cur_pos, p.living_entity.entity.pos.load()) <= 8.0 * 8.0
            });
        // Protect immediate spawn plaza (6m around home anchor) from auto-digging.
        let outside_spawn_safe = horizontal_dist_sq(cur_pos, home) >= 6.0 * 6.0;
        let roll = a.next_rand();
        let ch = choose_instinct(
            hp_ratio,
            has_raw_food,
            has_fuel,
            log_count,
            plank_count,
            stick_count,
            cobble_count,
            food_count,
            pick_tier,
            can_greet,
            outside_spawn_safe,
            roll,
        );
        // Natural pacing: 5s–12s pause between free-will instincts.
        a.next_instinct_tick = tick + 100 + (roll % 140);
        (ch, home, a.name.clone())
    };

    match choice {
        InstinctChoice::Eat => {
            if let Some(living) = entity.get_living_entity() {
                try_auto_eat(tag, living);
            }
        }
        InstinctChoice::CookFood => {
            if let Ok(mut state) = HOOK_STATE.lock()
                && let Some(a) = state.agents.get_mut(tag)
            {
                for raw in ["beef", "porkchop", "chicken", "mutton", "cod", "salmon", "potato"] {
                    if a.inv.count(raw) > 0 && smelt_from_inventory(raw, 2, &mut a.inv).is_ok() {
                        break;
                    }
                }
            }
        }
        InstinctChoice::CraftPlanks => {
            if let Ok(mut state) = HOOK_STATE.lock()
                && let Some(a) = state.agents.get_mut(tag)
            {
                let _ = craft_from_inventory("oak_planks", &mut a.inv);
            }
        }
        InstinctChoice::CraftSticks => {
            if let Ok(mut state) = HOOK_STATE.lock()
                && let Some(a) = state.agents.get_mut(tag)
            {
                let _ = craft_from_inventory("stick", &mut a.inv);
            }
        }
        InstinctChoice::CraftWoodenPickaxe => {
            if let Ok(mut state) = HOOK_STATE.lock()
                && let Some(a) = state.agents.get_mut(tag)
                && craft_from_inventory("wooden_pickaxe", &mut a.inv).is_ok()
            {
                a.inv.equipped = Some("wooden_pickaxe".to_owned());
                a.mainhand = Some(HandItemState { item: "wooden_pickaxe".to_owned(), count: 1 });
                std::mem::drop(state);
                if let Some(living) = entity.get_living_entity()
                    && let Some(iref) = Item::from_registry_key("wooden_pickaxe")
                {
                    set_living_equipment_slot(living, EquipmentSlot::MAIN_HAND, ItemStack::new(1, iref));
                }
            }
        }
        InstinctChoice::HarvestCrops => {
            let targets = find_nearby_blocks(&world, cur_pos, 18, 4, 4, is_crop_block);
            if !targets.is_empty() {
                if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                    m.set_immovable(false);
                }
                base.set_has_no_gravity(false);
                let first = targets[0].0;
                let path = compute_path_to_block(&world, cur_pos, first).into();
                set_agent_task(
                    tag,
                    &agent_name,
                    Some(AgentTask::GatherQueue {
                        label: "farm".to_owned(),
                        targets: targets.into(),
                        ticks_waited: 0,
                        collected: 0,
                        replant_crops: true,
                        path,
                    }),
                );
            }
        }
        InstinctChoice::ChopTree => {
            let targets = find_nearby_blocks(&world, cur_pos, 24, 8, 3, is_log_block);
            if !targets.is_empty() {
                if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                    m.set_immovable(false);
                }
                base.set_has_no_gravity(false);
                let first = targets[0].0;
                let path = compute_path_to_block(&world, cur_pos, first).into();
                set_agent_task(
                    tag,
                    &agent_name,
                    Some(AgentTask::GatherQueue {
                        label: "chop_tree".to_owned(),
                        targets: targets.into(),
                        ticks_waited: 0,
                        collected: 0,
                        replant_crops: false,
                        path,
                    }),
                );
            }
        }
        InstinctChoice::MineStone => {
            let targets = find_nearby_blocks(&world, cur_pos, 20, 6, 2, |b| {
                b == "stone" || b == "coal_ore" || b == "iron_ore"
            });
            if !targets.is_empty() {
                if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                    m.set_immovable(false);
                }
                base.set_has_no_gravity(false);
                let first = targets[0].0;
                let path = compute_path_to_block(&world, cur_pos, first).into();
                set_agent_task(
                    tag,
                    &agent_name,
                    Some(AgentTask::GatherQueue {
                        label: "mine".to_owned(),
                        targets: targets.into(),
                        ticks_waited: 0,
                        collected: 0,
                        replant_crops: false,
                        path,
                    }),
                );
            }
        }
        InstinctChoice::GreetPlayer => {
            let near = server.get_all_players().into_iter().find(|p| {
                p.world().dimension.minecraft_name == world.dimension.minecraft_name
                    && horizontal_dist_sq(cur_pos, p.living_entity.entity.pos.load()) <= 8.0 * 8.0
            });
            if let Some(p) = near {
                let ppos = p.living_entity.entity.pos.load();
                let (yaw, pitch) = compute_look_angles(cur_pos, Vector3::new(ppos.x, ppos.y + EYE_HEIGHT_APPROX, ppos.z));
                broadcast_smooth_rotation(&world, base, tag, yaw, pitch);
                if let Some(mannequin) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                    let g = match tick % 3 {
                        0 => "wave",
                        1 => "nod",
                        _ => "think",
                    };
                    apply_gesture_property(mannequin, g);
                    if let Ok(mut state) = HOOK_STATE.lock()
                        && let Some(a) = state.agents.get_mut(tag)
                    {
                        a.active_gesture = g.to_owned();
                        a.last_social_tick = tick;
                    }
                }
            }
        }
        InstinctChoice::Wander => {
            let angle = ((tick.wrapping_mul(2654435761) >> 16) % 360) as f64 * std::f64::consts::PI / 180.0;
            let dist = 2.5 + ((tick % 4) as f64);
            let mut gx = cur_pos.x + angle.cos() * dist;
            let mut gz = cur_pos.z + angle.sin() * dist;
            // Stay gently tethered within 16m of home when wandering freely.
            let dx_h = gx - home.x;
            let dz_h = gz - home.z;
            let d_home = (dx_h * dx_h + dz_h * dz_h).sqrt();
            if d_home > 16.0 {
                gx = home.x + dx_h * (12.0 / d_home);
                gz = home.z + dz_h * (12.0 / d_home);
            }
            let goal = Vector3::new(gx, cur_pos.y, gz);
            let path: VecDeque<GridPos> = compute_path(&world, cur_pos, goal).into();
            if !path.is_empty() {
                if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                    m.set_immovable(false);
                }
                base.set_has_no_gravity(false);
                set_agent_task(
                    tag,
                    &agent_name,
                    Some(AgentTask::MoveTo {
                        goal,
                        speed: 0.16, // relaxed natural stroll
                        path,
                    }),
                );
            }
        }
        InstinctChoice::Rest => {}
    }
}

/// Objective 4: pick up a dropped item lying within 2.5 blocks — despawn the
/// `ItemEntity`, credit the virtual inventory, auto-equip when it beats what
/// she holds, and emit `ON_HAND_CONTACT kind="pickup_item"` so she reacts.
fn try_pickup_ground_item(server: &Arc<Server>, tag: &str, start: Instant) {
    let Some((world, entity)) = find_entity_by_tag(server, tag) else {
        return;
    };
    let npc_pos = entity.get_entity().pos.load();
    let mut found: Option<(Arc<dyn EntityBase>, String, u32)> = None;
    for cand in world.entities.load().iter() {
        if start.elapsed() >= TICK_BUDGET {
            break;
        }
        let cand_base = cand.get_entity();
        if *cand_base.entity_type != EntityType::ITEM {
            continue;
        }
        if dist_sq(npc_pos, cand_base.pos.load()) > GROUND_PICKUP_RANGE_SQ {
            continue;
        }
        let Some(item_entity) = cand.cast_any().downcast_ref::<ItemEntity>() else {
            continue;
        };
        let stack = item_entity
            .get_item_stack()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if stack.is_empty() {
            continue;
        }
        let item_key = normalize_key(&stack.item.registry_key.to_string());
        if item_key.is_empty() {
            continue;
        }
        found = Some((cand.clone(), item_key, u32::from(stack.item_count)));
        break;
    }
    let Some((item_arc, item_key, count)) = found else {
        return;
    };
    world.remove_entity(item_arc.as_ref());
    let tags = entity_tags(entity.get_entity());
    let mut equip: Option<(EquipmentSlot, String, u32)> = None;
    let agent_name = {
        let Ok(mut state) = HOOK_STATE.lock() else {
            return;
        };
        let Some(agent) = state.agents.get_mut(tag) else {
            return;
        };
        agent.inv.add(&item_key, count);
        if is_offhand_item(&item_key) {
            if agent.offhand.is_none() {
                let hand = HandItemState {
                    item: item_key.clone(),
                    count,
                };
                agent.offhand = Some(hand);
                equip = Some((EquipmentSlot::OFF_HAND, item_key.clone(), count));
            }
        } else {
            let current_dmg = agent
                .mainhand
                .as_ref()
                .map_or(0.0, |hand| weapon_damage_for(&hand.item));
            let candidate_dmg = weapon_damage_for(&item_key);
            let better_tool = is_tool_like(&item_key)
                && (candidate_dmg > current_dmg
                    || (agent.mainhand.is_none() && candidate_dmg > 0.0));
            if better_tool {
                let hand = HandItemState {
                    item: item_key.clone(),
                    count: 1,
                };
                agent.mainhand = Some(hand);
                agent.inv.equipped = Some(item_key.clone());
                equip = Some((EquipmentSlot::MAIN_HAND, item_key.clone(), 1));
            }
        }
        agent.name.clone()
    };
    if let Some((slot, item, equip_count)) = equip
        && let Some(item_ref) = Item::from_registry_key(&item)
        && let Some(living) = entity.get_living_entity()
    {
        set_living_equipment_slot(living, slot, ItemStack::new(equip_count as u8, item_ref));
    }
    emit_event(&build_on_hand_contact_event(
        tag,
        &tags,
        &agent_name,
        "pickup_item",
        "ground",
        &item_key,
        "ok",
    ));
}

fn step_agent_task(server: &Arc<Server>, tag: &str, tick: u64) {
    let Some((world, entity)) = find_entity_by_tag(server, tag) else {
        // Entity unloaded or dead; clear task so we don't spin.
        if let Ok(mut state) = HOOK_STATE.lock()
            && let Some(a) = state.agents.get_mut(tag)
        {
            a.task = None;
        }
        return;
    };

    let mut task = {
        let Ok(mut state) = HOOK_STATE.lock() else {
            return;
        };
        let Some(a) = state.agents.get_mut(tag) else {
            return;
        };
        a.task.take()
    };

    let Some(mut cur_task) = task.take() else {
        return;
    };

    let base = entity.get_entity();
    let cur_pos = base.pos.load();
    let mut keep_task = true;
    let mut say_after: Option<(String, String)> = None;

    match &mut cur_task {
        AgentTask::MoveTo { goal, speed, path } => {
            if horizontal_dist_sq(cur_pos, *goal) <= 0.35 * 0.35
                && (cur_pos.y - goal.y).abs() <= 1.2
            {
                keep_task = false;
            } else {
                advance_along_path(&world, entity.as_ref(), cur_pos, *goal, *speed, path);
            }
        }
        AgentTask::Follow {
            player_name,
            player_uuid,
            path,
            last_repath_tick,
        } => {
            let target = player_uuid
                .and_then(|u| server.get_player_by_uuid(u))
                .or_else(|| server.get_player_by_name(player_name));
            let Some(player) = target else {
                keep_task = false;
                return_task(tag, cur_task, keep_task);
                return;
            };
            let ppos = player.living_entity.entity.pos.load();
            let dist_sq = horizontal_dist_sq(cur_pos, ppos);
            let (yaw, pitch) = compute_look_angles(
                cur_pos,
                Vector3::new(ppos.x, ppos.y + EYE_HEIGHT_APPROX, ppos.z),
            );
            broadcast_smooth_rotation(&world, base, tag, yaw, pitch);
            if dist_sq > 2.6 * 2.6 {
                if path.is_empty() || tick.saturating_sub(*last_repath_tick) >= FOLLOW_REPATH_TICKS {
                    *path = compute_path(&world, cur_pos, ppos).into();
                    *last_repath_tick = tick;
                }
                advance_along_path(&world, entity.as_ref(), cur_pos, ppos, 0.28, path);
            } else {
                path.clear();
            }
        }
        AgentTask::Attack {
            target_name,
            last_attack_tick,
            strafe_dir,
            path,
            last_repath_tick,
        } => {
            let target_lc = target_name.trim().to_ascii_lowercase();
            let mob_mode = is_mob_target_selector(&target_lc);
            let target_entity: Option<Arc<dyn EntityBase>> = if mob_mode {
                find_nearest_hostile_mob(&world, cur_pos, 18.0, &target_lc)
            } else if let Some(pl) = server.get_player_by_name(target_name) {
                Some(pl as Arc<dyn EntityBase>)
            } else {
                find_nearest_hostile_mob(&world, cur_pos, 18.0, &target_lc)
            };
            let Some(target_ent) = target_entity else {
                if mob_mode {
                    // Stay alert? Stop cleanly and report when no hostile mob is nearby.
                    keep_task = false;
                    return_task(tag, cur_task, keep_task);
                    return;
                }
                keep_task = false;
                return_task(tag, cur_task, keep_task);
                return;
            };
            let target_base = target_ent.get_entity();
            let tpos = target_base.pos.load();
            let target_is_player = target_ent.get_player().is_some();
            // Respect SkyPortal safe zones for PvP safety (never block killing hostile mobs inside/near spawn).
            if target_is_player
                && world.dimension.minecraft_name == "minecraft:overworld"
                && (POCKET.sky_portal.is_in_exit_safezone(tpos.x.floor() as i32, tpos.z.floor() as i32)
                    || POCKET.sky_portal.is_in_sky_spawn_safezone(tpos.x.floor() as i32, tpos.z.floor() as i32))
            {
                keep_task = false;
                return_task(tag, cur_task, keep_task);
                return;
            }
            let (yaw, pitch) = compute_look_angles(
                cur_pos,
                Vector3::new(tpos.x, tpos.y + EYE_HEIGHT_APPROX * 0.7, tpos.z),
            );
            broadcast_smooth_rotation(&world, base, tag, yaw, pitch);

            // Auto-retreat + eat if HP is low (< 25%)
            if let Some(living) = entity.get_living_entity() {
                let hp = living.health.load();
                let max_hp = living.get_max_health().max(1.0);
                if hp / max_hp < 0.25 {
                    let away = Vector3::new(
                        cur_pos.x - (tpos.x - cur_pos.x) * 0.4,
                        cur_pos.y,
                        cur_pos.z - (tpos.z - cur_pos.z) * 0.4,
                    );
                    let _ = try_step_safely(&world, entity.as_ref(), cur_pos, away, 0.32, yaw, pitch);
                    try_auto_eat(tag, living);
                    return_task(tag, cur_task, true);
                    return;
                }
            }

            let dsq = dist_sq(cur_pos, tpos);
            if dsq > MELEE_RANGE_SQ {
                // Cache the chase path; re-running A* every single tick caused combat lag.
                if path.is_empty() || tick.saturating_sub(*last_repath_tick) >= 8 {
                    *path = compute_path(&world, cur_pos, tpos).into();
                    *last_repath_tick = tick;
                }
                advance_along_path(&world, entity.as_ref(), cur_pos, tpos, 0.34, path);
            } else {
                // Lightweight strafe step + swing + melee hit on cooldown.
                let dx = tpos.x - cur_pos.x;
                let dz = tpos.z - cur_pos.z;
                let len = dx.hypot(dz).max(0.01);
                let sx = -dz / len * 0.14 * *strafe_dir;
                let sz = dx / len * 0.14 * *strafe_dir;
                let strafe_pos = Vector3::new(cur_pos.x + sx, cur_pos.y, cur_pos.z + sz);
                if can_occupy_world(&world, strafe_pos.x, strafe_pos.y, strafe_pos.z) {
                    broadcast_move_and_rotation(&world, entity.as_ref(), strafe_pos, yaw, pitch);
                }
                if tick.saturating_sub(*last_attack_tick) >= ATTACK_COOLDOWN_TICKS {
                    *last_attack_tick = tick;
                    *strafe_dir = -*strafe_dir;
                    swing_hand(&world, base, false);
                    let (dmg, weapon_name) = HOOK_STATE
                        .lock()
                        .ok()
                        .and_then(|s| s.agents.get(tag).map(equipped_weapon_damage))
                        .unwrap_or((3.0, "bare_hand".to_owned()));
                    let hit = if let Some(target_living) = target_ent.get_living_entity() {
                        target_living.damage_with_context(
                            target_ent.as_ref(),
                            dmg,
                            DamageType::MOB_ATTACK,
                            Some(cur_pos),
                            Some(entity.as_ref()),
                            Some(entity.as_ref()),
                        )
                    } else {
                        false
                    };
                    let target_label = target_ent
                        .get_player()
                        .map(|p| p.gameprofile.name.clone())
                        .unwrap_or_else(|| target_base.entity_type.resource_name.to_string());
                    let tags = entity_tags(base);
                    let name = HOOK_STATE
                        .lock()
                        .ok()
                        .and_then(|s| s.agents.get(tag).map(|a| a.name.clone()))
                        .unwrap_or_else(|| "Chisa".to_owned());
                    emit_event(&build_on_hand_contact_event(
                        tag,
                        &tags,
                        &name,
                        "attack",
                        &target_label,
                        &weapon_name,
                        if hit { "hit" } else { "blocked" },
                    ));
                }
            }
        }
        AgentTask::MineBlock {
            pos,
            block_name,
            ticks_waited,
            path,
        } => {
            let target_vec = Vector3::new(
                f64::from(pos.0.x) + 0.5,
                f64::from(pos.0.y) + 0.5,
                f64::from(pos.0.z) + 0.5,
            );
            let (yaw, pitch) = compute_look_angles(cur_pos, target_vec);
            broadcast_smooth_rotation(&world, base, tag, yaw, pitch);
            if dist_sq(cur_pos, target_vec) > REACH_DIST_SQ {
                advance_along_path(&world, entity.as_ref(), cur_pos, target_vec, 0.28, path);
            } else {
                *ticks_waited += 1;
                if *ticks_waited == 1 || *ticks_waited % 5 == 0 {
                    swing_hand(&world, base, false);
                }
                // Objective 4: proper tool tier (equipped pickaxe/axe/shovel
                // first, else best in bag) speeds mining up block by block.
                let required_ticks = HOOK_STATE
                    .lock()
                    .ok()
                    .and_then(|s| {
                        s.agents
                            .get(tag)
                            .map(|a| mine_ticks_required_for(block_name, a))
                    })
                    .unwrap_or(MINE_COOLDOWN_TICKS);
                if *ticks_waited >= required_ticks {
                    let cur_block = world.get_block(pos);
                    if !cur_block.default_state.is_air() {
                        let dropped_item = canonical_drop_for_block(cur_block.name);
                        world.break_block(pos, None, BlockFlags::NOTIFY_ALL);
                        let tags = entity_tags(base);
                        let mined_contact = HOOK_STATE.lock().ok().and_then(|mut state| {
                            let a = state.agents.get_mut(tag)?;
                            a.inv.add(dropped_item, 1);
                            Some((a.name.clone(), a.mainhand_name().to_owned()))
                        });
                        if let Some((name, hand)) = mined_contact {
                            emit_event(&build_on_hand_contact_event(
                                tag,
                                &tags,
                                &name,
                                "mine_block",
                                block_name,
                                &hand,
                                "ok",
                            ));
                            say_after = Some((name, format!("Mined {block_name} (+1 {dropped_item}).")));
                        }
                    }
                    keep_task = false;
                }
            }
        }
        AgentTask::GatherQueue {
            label,
            targets,
            ticks_waited,
            collected,
            replant_crops,
            path,
        } => {
            let Some((pos, block_name)) = targets.front().cloned() else {
                if *collected > 0
                    && let Ok(state) = HOOK_STATE.lock()
                    && let Some(a) = state.agents.get(tag)
                {
                    let name = a.name.clone();
                    let msg = format!("Done {label} ({collected} blocks).");
                    std::mem::drop(state);
                    broadcast_agent_chat(server, &name, &msg);
                }
                return;
            };
            let target_vec = Vector3::new(
                f64::from(pos.0.x) + 0.5,
                f64::from(pos.0.y) + 0.5,
                f64::from(pos.0.z) + 0.5,
            );
            let (yaw, pitch) = compute_look_angles(cur_pos, target_vec);
            broadcast_smooth_rotation(&world, base, tag, yaw, pitch);
            if dist_sq(cur_pos, target_vec) > REACH_DIST_SQ {
                if path.is_empty() {
                    *path = compute_path_to_block(&world, cur_pos, pos).into();
                }
                let prev_pos = cur_pos;
                advance_along_path(&world, entity.as_ref(), cur_pos, target_vec, 0.28, path);
                let after_pos = base.pos.load();
                if horizontal_dist_sq(prev_pos, after_pos) < 0.0025 {
                    *ticks_waited += 1;
                    if *ticks_waited >= 30 {
                        // Target block is unreachable (e.g. treetop or sealed cave); skip it cleanly.
                        targets.pop_front();
                        *ticks_waited = 0;
                        path.clear();
                        if targets.is_empty() {
                            keep_task = false;
                        }
                    }
                } else {
                    *ticks_waited = 0;
                }
            } else {
                *ticks_waited += 1;
                if *ticks_waited == 1 || *ticks_waited % 5 == 0 {
                    swing_hand(&world, base, false);
                }
                let required_ticks = HOOK_STATE
                    .lock()
                    .ok()
                    .and_then(|s| s.agents.get(tag).map(|a| mine_ticks_required_for(&block_name, a)))
                    .unwrap_or(MINE_COOLDOWN_TICKS);
                if *ticks_waited >= required_ticks {
                    targets.pop_front();
                    *ticks_waited = 0;
                    path.clear();
                    let cur_block = world.get_block(&pos);
                    if !cur_block.default_state.is_air() {
                        let dropped_item = canonical_drop_for_block(cur_block.name);
                        world.break_block(&pos, None, BlockFlags::NOTIFY_ALL);
                        let mut replanted = false;
                        if *replant_crops
                            && let Some(seed_item) = crop_seed_for_block(cur_block.name)
                            && let Some(crop_block) = Block::from_registry_key(cur_block.name)
                            && let Ok(mut state) = HOOK_STATE.lock()
                            && let Some(a) = state.agents.get_mut(tag)
                            && a.inv.remove(seed_item, 1)
                        {
                            drop(state);
                            world.set_block_state(&pos, crop_block.default_state.id, BlockFlags::NOTIFY_ALL);
                            replanted = true;
                        }
                        let _ = replanted;
                        *collected = collected.saturating_add(1);
                        let tags = entity_tags(base);
                        let gathered_contact = HOOK_STATE.lock().ok().and_then(|mut state| {
                            let a = state.agents.get_mut(tag)?;
                            a.inv.add(dropped_item, 1);
                            Some((a.name.clone(), a.mainhand_name().to_owned()))
                        });
                        if let Some((name, hand)) = gathered_contact {
                            emit_event(&build_on_hand_contact_event(
                                tag,
                                &tags,
                                &name,
                                label,
                                &block_name,
                                &hand,
                                "ok",
                            ));
                        }
                    }
                    if targets.is_empty() {
                        keep_task = false;
                        if *collected > 0
                            && let Ok(state) = HOOK_STATE.lock()
                            && let Some(a) = state.agents.get(tag)
                        {
                            say_after = Some((a.name.clone(), format!("Done {label} ({collected} blocks).")));
                        }
                    }
                }
            }
        }
        AgentTask::PlaceBlock {
            pos,
            block_name,
            path,
        } => {
            let target_vec = Vector3::new(
                f64::from(pos.0.x) + 0.5,
                f64::from(pos.0.y) + 0.5,
                f64::from(pos.0.z) + 0.5,
            );
            let (yaw, pitch) = compute_look_angles(cur_pos, target_vec);
            broadcast_smooth_rotation(&world, base, tag, yaw, pitch);
            if dist_sq(cur_pos, target_vec) > REACH_DIST_SQ {
                advance_along_path(&world, entity.as_ref(), cur_pos, target_vec, 0.28, path);
            } else {
                if let Some(block) = Block::from_registry_key(block_name) {
                    swing_hand(&world, base, false);
                    world.set_block_state(pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
                    let tags = entity_tags(base);
                    if let Ok(mut state) = HOOK_STATE.lock()
                        && let Some(a) = state.agents.get_mut(tag)
                    {
                        let _ = a.inv.remove(block_name, 1);
                        let name = a.name.clone();
                        let ev = build_on_hand_contact_event(tag, &tags, &name, "place_block", block_name, block_name, "ok");
                        drop(state);
                        emit_event(&ev);
                    }
                }
                keep_task = false;
            }
        }
        AgentTask::BuildBlueprint {
            queue,
            path,
            last_place_tick,
        } => {
            if queue.is_empty() {
                keep_task = false;
                if let Ok(state) = HOOK_STATE.lock()
                    && let Some(a) = state.agents.get(tag)
                {
                    say_after = Some((a.name.clone(), "Finished building!".to_owned()));
                }
            } else if tick.saturating_sub(*last_place_tick) >= PLACE_COOLDOWN_TICKS {
                let next_step = queue.front().cloned();
                if let Some(step) = next_step {
                    let bpos = BlockPos::new(step.x, step.y, step.z);
                    let target_vec = Vector3::new(
                        f64::from(step.x) + 0.5,
                        f64::from(step.y) + 0.5,
                        f64::from(step.z) + 0.5,
                    );
                    let (yaw, pitch) = compute_look_angles(cur_pos, target_vec);
                    broadcast_smooth_rotation(&world, base, tag, yaw, pitch);
                    if dist_sq(cur_pos, target_vec) > REACH_DIST_SQ {
                        if path.is_empty() {
                            *path = compute_path(&world, cur_pos, target_vec).into();
                        }
                        advance_along_path(&world, entity.as_ref(), cur_pos, target_vec, 0.30, path);
                    } else {
                        queue.pop_front();
                        *last_place_tick = tick;
                        path.clear();
                        if let Some(block) = Block::from_registry_key(&step.block) {
                            swing_hand(&world, base, false);
                            world.set_block_state(&bpos, block.default_state.id, BlockFlags::NOTIFY_ALL);
                            if let Ok(mut state) = HOOK_STATE.lock()
                                && let Some(a) = state.agents.get_mut(tag)
                            {
                                let _ = a.inv.remove(&step.block, 1);
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some((name, msg)) = say_after {
        broadcast_agent_chat(server, &name, &msg);
    }
    return_task(tag, cur_task, keep_task);
}

fn return_task(tag: &str, task: AgentTask, keep: bool) {
    if !keep {
        return;
    }
    if let Ok(mut state) = HOOK_STATE.lock()
        && let Some(a) = state.agents.get_mut(tag)
        && a.task.is_none()
    {
        a.task = Some(task);
        HAS_ACTIVE_WORK.store(true, Ordering::Relaxed);
    }
}

fn set_agent_task(tag: &str, name: &str, task: Option<AgentTask>) {
    if let Ok(mut state) = HOOK_STATE.lock() {
        let entry = state
            .agents
            .entry(tag.to_owned())
            .or_insert_with(|| AgentState::new(name.to_owned()));
        entry.task = task;
        if entry.task.is_some() {
            HAS_ACTIVE_WORK.store(true, Ordering::Relaxed);
        }
    }
}

fn try_auto_eat(tag: &str, living: &crate::entity::living::LivingEntity) {
    let foods = ["golden_apple", "cooked_beef", "cooked_porkchop", "bread", "apple", "carrot"];
    let Ok(mut state) = HOOK_STATE.lock() else {
        return;
    };
    let Some(a) = state.agents.get_mut(tag) else {
        return;
    };
    if a.last_eat.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
        return;
    }
    for food in foods {
        if a.inv.remove(food, 1) {
            let heal = match food {
                "golden_apple" => 8.0,
                "cooked_beef" | "cooked_porkchop" => 6.0,
                _ => 4.0,
            };
            living.heal(heal);
            a.last_eat = Some(Instant::now());
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Async UDP listener
// ---------------------------------------------------------------------------

fn resolve_bind_addr() -> Result<Option<SocketAddr>, String> {
    let raw = std::env::var("PUMPKIN_NPC_HOOK_ADDR")
        .unwrap_or_else(|_| DEFAULT_NPC_HOOK_ADDR.to_owned());
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return parse_loopback_addr(DEFAULT_NPC_HOOK_ADDR).map(Some);
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "off" | "0" | "false" | "disabled" | "none"
    ) {
        return Ok(None);
    }
    parse_loopback_addr(trimmed).map(Some)
}

fn parse_loopback_addr(raw: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = raw
        .parse()
        .map_err(|e| format!("invalid PUMPKIN_NPC_HOOK_ADDR '{raw}': {e}"))?;
    if !addr.ip().is_loopback() {
        return Err(format!("refusing non-loopback PUMPKIN_NPC_HOOK_ADDR '{addr}'"));
    }
    Ok(addr)
}

/// Runs the async UDP NPC control listener until `server.stop_token` is cancelled.
/// Sleeps inside `UdpSocket::recv_from().await` (0% idle CPU).
pub async fn run_npc_hook(server: Arc<Server>) {
    let addr = match resolve_bind_addr() {
        Ok(Some(addr)) => addr,
        Ok(None) => {
            info!("Local NPC UDP control hook disabled by PUMPKIN_NPC_HOOK_ADDR");
            return;
        }
        Err(err) => {
            warn!("Local NPC UDP control hook not started: {err}");
            return;
        }
    };

    let socket = match UdpSocket::bind(addr).await {
        Ok(s) => s,
        Err(err) => {
            warn!("Failed to bind local NPC UDP control hook on {addr}: {err}");
            return;
        }
    };
    info!("Local NPC UDP control hook listening on {addr}");

    let mut buf = [0u8; MAX_DATAGRAM_BYTES + 1];
    loop {
        let (len, peer) = tokio::select! {
            () = server.stop_token.cancelled() => break,
            res = socket.recv_from(&mut buf) => match res {
                Ok(v) => v,
                Err(err) => {
                    warn!("Local NPC UDP hook recv error: {err}");
                    continue;
                }
            }
        };
        if !peer.ip().is_loopback() || len == 0 || len > MAX_DATAGRAM_BYTES {
            continue;
        }
        let Ok(cmd) = serde_json::from_slice::<NpcCommand>(&buf[..len]) else {
            continue;
        };
        let ack = handle_command(&server, &cmd, peer);
        if cmd.ack
            && let Ok(bytes) = serde_json::to_vec(&ack)
        {
            let _ = socket.send_to(&bytes, peer).await;
        }
    }
}

fn handle_command(server: &Arc<Server>, cmd: &NpcCommand, peer: SocketAddr) -> NpcAck {
    let cmd_name = cmd.cmd.trim().to_ascii_lowercase();

    // Commands that don't require an already-spawned entity:
    match cmd_name.as_str() {
        "subscribe" => {
            let mut sync_positions = false;
            if let Ok(mut state) = HOOK_STATE.lock() {
                let changed = state.subscriber.map(|(a, _)| a) != Some(peer);
                state.subscriber = Some((peer, Instant::now()));
                HAS_SUBSCRIBER.store(true, Ordering::Relaxed);
                if changed {
                    info!("[NPC_HOOK] relay subscribed from {peer}");
                    sync_positions = true;
                }
            }
            if sync_positions {
                let cfg = load_agents_config(Path::new(DEFAULT_AI_AGENTS_PATH));
                for agent in cfg.active_agents() {
                    if let Some((_w, ent)) = find_entity_by_tag(server, agent.effective_tag()) {
                        maybe_emit_on_pos(ent.get_entity(), true);
                    }
                }
            }
            return NpcAck::ok(cmd_name, None);
        }
        "unsubscribe" => {
            if let Ok(mut state) = HOOK_STATE.lock() {
                state.subscriber = None;
                for a in state.agents.values_mut() {
                    a.task = None;
                }
                HAS_SUBSCRIBER.store(false, Ordering::Relaxed);
                if state.pending_respawns.is_empty() {
                    HAS_ACTIVE_WORK.store(false, Ordering::Relaxed);
                }
            }
            return NpcAck::ok(cmd_name, None);
        }
        "say" => {
            let msg = cmd.message.as_deref().unwrap_or("").trim();
            if msg.is_empty() {
                return NpcAck::err(cmd_name, None, "empty message");
            }
            let speaker = cmd.name.as_deref().unwrap_or("Chisa").trim();
            broadcast_agent_chat(server, speaker, msg);
            return NpcAck::ok(cmd_name, None);
        }
        "respawn" => {
            let tag = cmd.tag.as_deref().unwrap_or(DEFAULT_GUIDE_TAG).trim();
            let name = cmd.name.as_deref().unwrap_or("Chisa").trim();
            let model_tag = cmd.model_tag.as_deref().unwrap_or("glb_chisa").trim();
            let pos = Vector3::new(
                cmd.x.unwrap_or(3.5),
                cmd.y.unwrap_or(65.0),
                cmd.z.unwrap_or(43.5),
            );
            let dim = cmd.dim.unwrap_or(0);
            let invulnerable = cmd.invulnerable.unwrap_or(false);
            let movable = cmd.movable.unwrap_or(true);
            return match respawn_agent_entity(server, tag, name, model_tag, pos, dim, invulnerable, movable) {
                Ok(_) => NpcAck::ok(cmd_name, None),
                Err(e) => NpcAck::err(cmd_name, None, e),
            };
        }
        _ => {}
    }

    let Some((world, entity)) = find_target_entity(server, cmd) else {
        return NpcAck::err(cmd_name, None, "target entity not found");
    };
    let base = entity.get_entity();
    let uuid_str = base.entity_uuid.to_string();
    let tag_key = cmd
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid_str.clone());
    let agent_name = cmd
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "Chisa".to_owned());

    match cmd_name.as_str() {
        "look_at" => {
            let target_pos = resolve_target_pos(server, cmd);
            if let Some(target) = target_pos {
                let (yaw, pitch) = compute_look_angles(base.pos.load(), target);
                broadcast_rotation(&world, base, yaw, pitch);
                NpcAck::ok(cmd_name, Some(uuid_str))
            } else {
                NpcAck::err(cmd_name, Some(uuid_str), "missing valid player/player_uuid or finite x,y,z")
            }
        }
        "move_to" => {
            if let (Some(x), Some(y), Some(z)) = (cmd.x, cmd.y, cmd.z)
                && x.is_finite()
                && y.is_finite()
                && z.is_finite()
            {
                if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                    m.set_immovable(false);
                }
                base.set_has_no_gravity(false);
                let goal = Vector3::new(x, y, z);
                let speed = cmd.speed.filter(|s| s.is_finite() && *s > 0.0).unwrap_or(0.28).clamp(0.05, 0.8);
                let from = base.pos.load();
                let dist = dist_sq(from, goal).sqrt();
                info!(
                    "[NPC_HOOK] move_to {tag_key} ({:.2},{:.2},{:.2}) -> ({:.2},{:.2},{:.2}) dist={dist:.2}",
                    from.x, from.y, from.z, x, y, z
                );
                if dist <= 1.5 {
                    let (yaw, _) = compute_look_angles(from, Vector3::new(x, from.y + EYE_HEIGHT_APPROX, z));
                    if !try_step_safely(&world, entity.as_ref(), from, goal, speed.max(dist), yaw, 0.0) {
                        let mut path: VecDeque<GridPos> = compute_path(&world, from, goal).into();
                        if !path.is_empty() {
                            advance_along_path(&world, entity.as_ref(), from, goal, speed, &mut path);
                            set_agent_task(&tag_key, &agent_name, Some(AgentTask::MoveTo { goal, speed, path }));
                        }
                    }
                } else {
                    let mut path: VecDeque<GridPos> = compute_path(&world, from, goal).into();
                    advance_along_path(&world, entity.as_ref(), from, goal, speed, &mut path);
                    set_agent_task(&tag_key, &agent_name, Some(AgentTask::MoveTo { goal, speed, path }));
                }
                NpcAck::ok(cmd_name, Some(uuid_str))
            } else {
                NpcAck::err(cmd_name, Some(uuid_str), "missing finite x,y,z")
            }
        }
        "follow" => {
            let Some(player_name) = cmd.player.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                return NpcAck::err(cmd_name, Some(uuid_str), "missing player");
            };
            if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                m.set_immovable(false);
            }
            base.set_has_no_gravity(false);
            let player_uuid = cmd.player_uuid.as_deref().and_then(|s| Uuid::parse_str(s.trim()).ok());
            set_agent_task(
                &tag_key,
                &agent_name,
                Some(AgentTask::Follow {
                    player_name: player_name.to_owned(),
                    player_uuid,
                    path: VecDeque::new(),
                    last_repath_tick: 0,
                }),
            );
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "stop" => {
            set_agent_task(&tag_key, &agent_name, None);
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "attack" => {
            let target_name = cmd
                .player
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("mob");
            let target_lc = target_name.to_ascii_lowercase();
            let from = base.pos.load();
            let mob_mode = is_mob_target_selector(&target_lc);
            let resolved_label = if let Some(pl) = server.get_player_by_name(target_name) {
                if !mob_mode {
                    format!("player {}", pl.gameprofile.name)
                } else if let Some(mob) = find_nearest_hostile_mob(&world, from, 20.0, &target_lc) {
                    format!(
                        "{} at {:.1}m",
                        mob.get_entity().entity_type.resource_name,
                        dist_sq(from, mob.get_entity().pos.load()).sqrt()
                    )
                } else {
                    return NpcAck::err(cmd_name, Some(uuid_str), "no hostile mobs within 20 blocks");
                }
            } else if let Some(mob) = find_nearest_hostile_mob(&world, from, 20.0, &target_lc) {
                format!(
                    "{} at {:.1}m",
                    mob.get_entity().entity_type.resource_name,
                    dist_sq(from, mob.get_entity().pos.load()).sqrt()
                )
            } else {
                return NpcAck::err(
                    cmd_name,
                    Some(uuid_str),
                    format!("no target '{target_name}' found within 20 blocks"),
                );
            };
            if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                m.set_immovable(false);
            }
            base.set_has_no_gravity(false);
            set_agent_task(
                &tag_key,
                &agent_name,
                Some(AgentTask::Attack {
                    target_name: target_name.to_owned(),
                    last_attack_tick: 0,
                    strafe_dir: 1.0,
                    path: VecDeque::new(),
                    last_repath_tick: 0,
                }),
            );
            let mut ack = NpcAck::ok(cmd_name, Some(uuid_str));
            ack.status = Some(json!({"target": resolved_label}));
            ack
        }
        "status" => {
            let pos = base.pos.load();
            let hp = entity.get_living_entity().map(|l| l.health.load()).unwrap_or(20.0);
            let (task, inv_json, hand_state) = HOOK_STATE
                .lock()
                .ok()
                .and_then(|s| {
                    s.agents.get(&tag_key).map(|a| {
                        (
                            a.task_label().to_owned(),
                            a.inv.to_summary_json(),
                            a.hand_state_json(),
                        )
                    })
                })
                .unwrap_or_else(|| {
                    (
                        "idle".to_owned(),
                        json!({}),
                        json!({
                            "mainhand": {"item": "", "count": 0},
                            "offhand": {"item": "", "count": 0},
                            "pose": "standing",
                            "active_gesture": "none",
                        }),
                    )
                });
            let mut ack = NpcAck::ok(cmd_name, Some(uuid_str));
            ack.status = Some(json!({
                "tag": tag_key,
                "name": agent_name,
                "hp": hp,
                "pos": {"x": pos.x, "y": pos.y, "z": pos.z},
                "task": task,
                "hand_state": hand_state,
            }));
            ack.inventory = Some(inv_json);
            ack
        }
        "gesture" => {
            let raw = cmd.gesture.as_deref().unwrap_or("wave");
            let Some(gesture) = normalize_gesture(raw) else {
                return NpcAck::err(cmd_name, Some(uuid_str), format!("unknown gesture: {raw}"));
            };
            if let Some(mannequin) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                apply_gesture_property(mannequin, gesture);
            }
            let pose_name = match gesture {
                "guard" => {
                    base.set_pose(EntityPose::Crouching);
                    "sneaking"
                }
                "none" | "stand" => {
                    base.set_pose(EntityPose::Standing);
                    "standing"
                }
                _ => "standing",
            };
            match gesture {
                "wave" | "point" | "high_five" | "punch_r" => swing_hand(&world, base, false),
                "punch_l" => swing_hand(&world, base, true),
                "clap" | "surrender" | "cheer" => {
                    swing_hand(&world, base, false);
                    swing_hand(&world, base, true);
                }
                _ => {}
            }
            if let Ok(mut state) = HOOK_STATE.lock() {
                let entry = state
                    .agents
                    .entry(tag_key.clone())
                    .or_insert_with(|| AgentState::new(agent_name));
                entry.active_gesture = gesture.to_owned();
                if gesture == "guard" || gesture == "none" {
                    entry.pose = pose_name.to_owned();
                }
            }
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "equip_hand" => {
            let item_key = normalize_key(cmd.item.as_deref().unwrap_or(""));
            let offhand = matches!(
                cmd.hand.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref(),
                Some("off" | "offhand" | "off_hand" | "left")
            );
            let slot = if offhand {
                EquipmentSlot::OFF_HAND
            } else {
                EquipmentSlot::MAIN_HAND
            };
            let hand_item = if item_key.is_empty() || item_key == "empty" || item_key == "none" {
                None
            } else {
                let Some(item_ref) = Item::from_registry_key(&item_key) else {
                    return NpcAck::err(cmd_name, Some(uuid_str), format!("unknown item: {item_key}"));
                };
                let count = cmd.count.unwrap_or(1).clamp(1, 64);
                if let Some(living) = entity.get_living_entity() {
                    let stack = ItemStack::new(count as u8, item_ref);
                    set_living_equipment_slot(living, slot.clone(), stack);
                }
                Some(HandItemState { item: item_key, count })
            };
            if hand_item.is_none()
                && let Some(living) = entity.get_living_entity()
            {
                set_living_equipment_slot(living, slot, ItemStack::EMPTY.clone());
            }
            if let Ok(mut state) = HOOK_STATE.lock() {
                let entry = state
                    .agents
                    .entry(tag_key.clone())
                    .or_insert_with(|| AgentState::new(agent_name));
                if offhand {
                    entry.offhand = hand_item;
                } else {
                    entry.mainhand = hand_item.clone();
                    entry.inv.equipped = hand_item.map(|h| h.item);
                }
            }
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "accept_item" => {
            // Objective 4: a right-click give is a real transfer — consume
            // from the giver's main hand first (zero duplication). With no
            // named player she can only equip what she already carries.
            let item_key = normalize_key(cmd.item.as_deref().unwrap_or(""));
            let count = cmd.count.unwrap_or(1).clamp(1, 64);
            if item_key.is_empty() || Item::from_registry_key(&item_key).is_none() {
                return NpcAck::err(cmd_name, Some(uuid_str), format!("unknown item: {item_key}"));
            }
            let giver_name = cmd.player.as_deref().map(str::trim).unwrap_or("");
            let taken = if giver_name.is_empty() {
                let owned = HOOK_STATE
                    .lock()
                    .ok()
                    .and_then(|s| s.agents.get(&tag_key).map(|a| a.inv.count(&item_key)))
                    .unwrap_or(0);
                if owned < count {
                    return NpcAck::err(
                        cmd_name,
                        Some(uuid_str),
                        format!("not in inventory: {item_key} (have {owned}, need {count})"),
                    );
                }
                count
            } else {
                let Some(giver) = server.get_player_by_name(giver_name) else {
                    return NpcAck::err(
                        cmd_name,
                        Some(uuid_str),
                        format!("giver player not found: {giver_name}"),
                    );
                };
                let mut held = giver.inventory.held_item();
                let held_key = normalize_key(&held.item.registry_key.to_string());
                if held.is_empty() || held_key != item_key {
                    return NpcAck::err(
                        cmd_name,
                        Some(uuid_str),
                        format!("{giver_name} is not holding {item_key}"),
                    );
                }
                let take = gift_take_count(&item_key, count, u32::from(held.item_count));
                held.decrement(take as u8);
                giver.inventory.set_held_item(held.clone());
                // Sync the giver's own client (same pattern as drop_held_item).
                let inv: Arc<dyn pumpkin_inventory::Inventory> = giver.inventory.clone();
                let screen_handler = giver
                    .current_screen_handler
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let mut screen = screen_handler
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let selected = giver.inventory.get_selected_slot();
                if let Some(slot_index) = screen.get_slot_index(&inv, selected as usize) {
                    screen.set_received_stack(slot_index, held);
                    screen.send_content_updates();
                }
                drop(screen);
                // Other players see her new hand via equipment sync below.
                let _ = giver
                    .living_entity
                    .send_equipment_changes(&[(EquipmentSlot::MAIN_HAND, giver.inventory.held_item())]);
                take
            };
            let offhand = is_offhand_item(&item_key);
            let slot = if offhand {
                EquipmentSlot::OFF_HAND
            } else {
                EquipmentSlot::MAIN_HAND
            };
            if let Some(item_ref) = Item::from_registry_key(&item_key)
                && let Some(living) = entity.get_living_entity()
            {
                set_living_equipment_slot(living, slot.clone(), ItemStack::new(taken as u8, item_ref));
            }
            let tags = entity_tags(base);
            if let Ok(mut state) = HOOK_STATE.lock() {
                let entry = state
                    .agents
                    .entry(tag_key.clone())
                    .or_insert_with(|| AgentState::new(agent_name.clone()));
                if !giver_name.is_empty() {
                    entry.inv.add(&item_key, taken);
                }
                let hand = HandItemState {
                    item: item_key.clone(),
                    count: taken,
                };
                if offhand {
                    entry.offhand = Some(hand);
                } else {
                    entry.mainhand = Some(hand);
                    entry.inv.equipped = Some(item_key.clone());
                }
            }
            emit_event(&build_on_hand_contact_event(
                &tag_key,
                &tags,
                &agent_name,
                "accept_item",
                if giver_name.is_empty() { "player" } else { giver_name },
                &item_key,
                "ok",
            ));
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "drop_item" => {
            // Objective 4: hand the item back for real — spawn an actual
            // ground `ItemEntity` at her feet instead of vanishing it.
            let item_key = normalize_key(cmd.item.as_deref().unwrap_or(""));
            let count = cmd.count.unwrap_or(1).clamp(1, 64);
            if item_key.is_empty() {
                return NpcAck::err(cmd_name, Some(uuid_str), "missing item");
            }
            let Some(item_ref) = Item::from_registry_key(&item_key) else {
                return NpcAck::err(cmd_name, Some(uuid_str), format!("unknown item: {item_key}"));
            };
            // (removed, clear_main_hand, clear_off_hand)
            let outcome = HOOK_STATE
                .lock()
                .ok()
                .map(|mut s| {
                    let a = s
                        .agents
                        .entry(tag_key.clone())
                        .or_insert_with(|| AgentState::new(agent_name.clone()));
                    let ok = a.inv.remove(&item_key, count);
                    let empty_now = ok && a.inv.count(&item_key) == 0;
                    let clear_main = empty_now
                        && a.mainhand.as_ref().is_some_and(|h| h.item == item_key);
                    if clear_main {
                        a.mainhand = None;
                        a.inv.equipped = None;
                    }
                    let clear_off = empty_now
                        && a.offhand.as_ref().is_some_and(|h| h.item == item_key);
                    if clear_off {
                        a.offhand = None;
                    }
                    (ok, clear_main, clear_off)
                })
                .unwrap_or((false, false, false));
            if !outcome.0 {
                return NpcAck::err(cmd_name, Some(uuid_str), format!("insufficient {item_key}"));
            }
            base.spawn_at_location(ItemStack::new(count as u8, item_ref));
            if outcome.1
                && let Some(living) = entity.get_living_entity()
            {
                set_living_equipment_slot(living, EquipmentSlot::MAIN_HAND, ItemStack::EMPTY.clone());
            }
            if outcome.2
                && let Some(living) = entity.get_living_entity()
            {
                set_living_equipment_slot(living, EquipmentSlot::OFF_HAND, ItemStack::EMPTY.clone());
            }
            let tags = entity_tags(base);
            emit_event(&build_on_hand_contact_event(
                &tag_key,
                &tags,
                &agent_name,
                "drop_item",
                &item_key,
                &item_key,
                "ok",
            ));
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "touch_block" => {
            let (Some(x), Some(y), Some(z)) = (cmd.x, cmd.y, cmd.z) else {
                return NpcAck::err(cmd_name, Some(uuid_str), "missing x,y,z");
            };
            if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                return NpcAck::err(cmd_name, Some(uuid_str), "non-finite x,y,z");
            }
            let bpos = BlockPos::new(x.floor() as i32, y.floor() as i32, z.floor() as i32);
            let block = world.get_block(&bpos);
            let target_vec = Vector3::new(f64::from(bpos.0.x) + 0.5, f64::from(bpos.0.y) + 0.5, f64::from(bpos.0.z) + 0.5);
            let (yaw, pitch) = compute_look_angles(base.pos.load(), target_vec);
            broadcast_rotation(&world, base, yaw, pitch);
            swing_hand(&world, base, false);
            let tags = entity_tags(base);
            let hand_item = HOOK_STATE
                .lock()
                .ok()
                .and_then(|s| s.agents.get(&tag_key).map(|a| a.mainhand_name().to_owned()))
                .unwrap_or_else(|| "bare_hand".to_owned());
            emit_event(&build_on_hand_contact_event(
                &tag_key,
                &tags,
                &agent_name,
                "touch_block",
                block.name,
                &hand_item,
                "ok",
            ));
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "jump" => {
            if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                m.set_immovable(false);
            }
            base.set_has_no_gravity(false);
            let from = base.pos.load();
            let jump_pos = Vector3::new(from.x, from.y + 0.85, from.z);
            let yaw = base.yaw.load();
            let pitch = base.pitch.load();
            broadcast_move_and_rotation(&world, entity.as_ref(), jump_pos, yaw, pitch);
            if let Ok(mut state) = HOOK_STATE.lock() {
                let entry = state
                    .agents
                    .entry(tag_key.clone())
                    .or_insert_with(|| AgentState::new(agent_name));
                entry.pose = "jumping".to_owned();
            }
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "sneak" => {
            base.set_pose(EntityPose::Crouching);
            if let Ok(mut state) = HOOK_STATE.lock() {
                let entry = state
                    .agents
                    .entry(tag_key.clone())
                    .or_insert_with(|| AgentState::new(agent_name));
                entry.pose = "sneaking".to_owned();
            }
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "stand" => {
            base.set_pose(EntityPose::Standing);
            if let Ok(mut state) = HOOK_STATE.lock() {
                let entry = state
                    .agents
                    .entry(tag_key.clone())
                    .or_insert_with(|| AgentState::new(agent_name));
                entry.pose = "standing".to_owned();
            }
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "retreat" => {
            if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                m.set_immovable(false);
            }
            base.set_has_no_gravity(false);
            let from = base.pos.load();
            let threat = cmd
                .player
                .as_deref()
                .and_then(|n| server.get_player_by_name(n.trim()))
                .map(|p| p.living_entity.entity.pos.load())
                .or_else(|| {
                    HOOK_STATE
                        .lock()
                        .ok()
                        .and_then(|s| s.agents.get(&tag_key).and_then(|a| a.last_attacker_pos))
                })
                .unwrap_or(Vector3::new(from.x + 1.0, from.y, from.z));
            let dx = from.x - threat.x;
            let dz = from.z - threat.z;
            let len = dx.hypot(dz).max(0.01);
            let goal = Vector3::new(from.x + dx / len * 3.0, from.y, from.z + dz / len * 3.0);
            let mut path: VecDeque<GridPos> = compute_path(&world, from, goal).into();
            advance_along_path(&world, entity.as_ref(), from, goal, 0.35, &mut path);
            set_agent_task(&tag_key, &agent_name, Some(AgentTask::MoveTo { goal, speed: 0.35, path }));
            if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                apply_gesture_property(m, "surrender");
            }
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "inventory_summary" => {
            let inv_json = HOOK_STATE
                .lock()
                .ok()
                .and_then(|s| s.agents.get(&tag_key).map(|a| a.inv.to_summary_json()))
                .unwrap_or_else(|| AgentInventory::with_starter_kit().to_summary_json());
            let mut ack = NpcAck::ok(cmd_name, Some(uuid_str));
            ack.inventory = Some(inv_json);
            ack
        }
        "eat_or_use" => {
            let item = normalize_key(cmd.item.as_deref().unwrap_or("bread"));
            let Some(living) = entity.get_living_entity() else {
                return NpcAck::err(cmd_name, Some(uuid_str), "not a living entity");
            };
            let tags = entity_tags(base);
            let ok_result = {
                let Ok(mut state) = HOOK_STATE.lock() else {
                    return NpcAck::err(cmd_name, Some(uuid_str), "state locked");
                };
                let entry = state
                    .agents
                    .entry(tag_key.clone())
                    .or_insert_with(|| AgentState::new(agent_name.clone()));
                if item.ends_with("_pickaxe")
                    || item.ends_with("_sword")
                    || item.ends_with("_axe")
                    || item.ends_with("_shovel")
                {
                    if entry.inv.count(&item) > 0 {
                        entry.inv.equipped = Some(item.clone());
                        entry.mainhand = Some(HandItemState { item: item.clone(), count: 1 });
                        Ok(true)
                    } else {
                        Err(format!("not in inventory: {item}"))
                    }
                } else if entry.inv.remove(&item, 1) {
                    let heal = if item == "golden_apple" { 8.0 } else { 4.0 };
                    living.heal(heal);
                    entry.last_eat = Some(Instant::now());
                    Ok(false)
                } else {
                    Err(format!("no {item} in inventory"))
                }
            };
            match ok_result {
                Ok(equip) => {
                    if equip
                        && let Some(item_ref) = Item::from_registry_key(&item)
                    {
                        set_living_equipment_slot(living, EquipmentSlot::MAIN_HAND, ItemStack::new(1, item_ref));
                    }
                    emit_event(&build_on_hand_contact_event(
                        &tag_key,
                        &tags,
                        &agent_name,
                        "eat_or_use",
                        &item,
                        &item,
                        "ok",
                    ));
                    NpcAck::ok(cmd_name, Some(uuid_str))
                }
                Err(msg) => NpcAck::err(cmd_name, Some(uuid_str), msg),
            }
        }
        "mine_block" => {
            let (Some(x), Some(y), Some(z)) = (cmd.x, cmd.y, cmd.z) else {
                return NpcAck::err(cmd_name, Some(uuid_str), "missing x,y,z");
            };
            if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                return NpcAck::err(cmd_name, Some(uuid_str), "non-finite x,y,z");
            }
            let bpos = BlockPos::new(x.floor() as i32, y.floor() as i32, z.floor() as i32);
            let block = world.get_block(&bpos);
            if block.default_state.is_air() {
                return NpcAck::err(cmd_name, Some(uuid_str), "target block is air");
            }
            // Smart Prerequisite Resolver: refuse bare-hand mining when tool tier is missing!
            let prereqs = HOOK_STATE
                .lock()
                .ok()
                .map(|mut s| {
                    let a = s
                        .agents
                        .entry(tag_key.clone())
                        .or_insert_with(|| AgentState::new(agent_name.clone()));
                    resolve_mining_prerequisites(block, &a.inv)
                })
                .unwrap_or_default();
            if !prereqs.is_empty() {
                let summary: Vec<String> = prereqs
                    .iter()
                    .take(4)
                    .map(|p| match p {
                        PrereqStep::GatherBlock { block, count } => format!("gather {count} {block}"),
                        PrereqStep::SmeltItem { input, output, count } => format!("smelt {count} {input}->{output}"),
                        PrereqStep::CraftItem { item, count } => format!("craft {count} {item}"),
                    })
                    .collect();
                let msg = format!(
                    "Cannot mine {} yet; need first: {}",
                    block.name,
                    summary.join(", ")
                );
                broadcast_agent_chat(server, &agent_name, &msg);
                return NpcAck::err(cmd_name, Some(uuid_str), msg);
            }
            let target_vec = Vector3::new(f64::from(bpos.0.x) + 0.5, f64::from(bpos.0.y) + 0.5, f64::from(bpos.0.z) + 0.5);
            let path = compute_path(&world, base.pos.load(), target_vec).into();
            set_agent_task(
                &tag_key,
                &agent_name,
                Some(AgentTask::MineBlock {
                    pos: bpos,
                    block_name: block.name.to_owned(),
                    ticks_waited: 0,
                    path,
                }),
            );
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "place_block" => {
            let (Some(x), Some(y), Some(z)) = (cmd.x, cmd.y, cmd.z) else {
                return NpcAck::err(cmd_name, Some(uuid_str), "missing x,y,z");
            };
            let raw_block = cmd.block.as_deref().unwrap_or("");
            let block_name = normalize_key(raw_block);
            if Block::from_registry_key(&block_name).is_none() {
                return NpcAck::err(cmd_name, Some(uuid_str), format!("unknown block: {block_name}"));
            }
            let bpos = BlockPos::new(x.floor() as i32, y.floor() as i32, z.floor() as i32);
            let target_vec = Vector3::new(f64::from(bpos.0.x) + 0.5, f64::from(bpos.0.y) + 0.5, f64::from(bpos.0.z) + 0.5);
            let path = compute_path(&world, base.pos.load(), target_vec).into();
            set_agent_task(
                &tag_key,
                &agent_name,
                Some(AgentTask::PlaceBlock {
                    pos: bpos,
                    block_name,
                    path,
                }),
            );
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "craft_item" => {
            let item = normalize_key(cmd.item.as_deref().unwrap_or(""));
            if item.is_empty() {
                return NpcAck::err(cmd_name, Some(uuid_str), "missing item");
            }
            let res = HOOK_STATE.lock().ok().map(|mut s| {
                let a = s
                    .agents
                    .entry(tag_key.clone())
                    .or_insert_with(|| AgentState::new(agent_name.clone()));
                craft_from_inventory(&item, &mut a.inv)
            });
            match res {
                Some(Ok(cnt)) => {
                    broadcast_agent_chat(server, &agent_name, &format!("Crafted {cnt}x {item}."));
                    NpcAck::ok(cmd_name, Some(uuid_str))
                }
                Some(Err(e)) => {
                    broadcast_agent_chat(server, &agent_name, &format!("Need more materials: {e}."));
                    NpcAck::err(cmd_name, Some(uuid_str), e)
                }
                None => NpcAck::err(cmd_name, Some(uuid_str), "state locked"),
            }
        }
        "build_blueprint" => {
            let default_bp = json!({
                "kind": "house",
                "size": [5, 4, 5],
                "materials": { "oak_planks": 64, "oak_log": 12 }
            });
            let bp = cmd.blueprint.as_ref().unwrap_or(&default_bp);
            let pos = base.pos.load();
            let ox = cmd
                .origin
                .as_ref()
                .and_then(|o| o.get("x"))
                .and_then(Value::as_f64)
                .unwrap_or(pos.x + 2.0)
                .floor() as i32;
            let oy = cmd
                .origin
                .as_ref()
                .and_then(|o| o.get("y"))
                .and_then(Value::as_f64)
                .unwrap_or(pos.y)
                .floor() as i32;
            let oz = cmd
                .origin
                .as_ref()
                .and_then(|o| o.get("z"))
                .and_then(Value::as_f64)
                .unwrap_or(pos.z + 2.0)
                .floor() as i32;
            let mut steps = generate_blueprint_steps(GridPos::new(ox, oy, oz), bp);
            if steps.len() > MAX_BLUEPRINT_STEPS {
                steps.truncate(MAX_BLUEPRINT_STEPS);
            }
            let total = steps.len();
            set_agent_task(
                &tag_key,
                &agent_name,
                Some(AgentTask::BuildBlueprint {
                    queue: steps.into(),
                    path: VecDeque::new(),
                    last_place_tick: 0,
                }),
            );
            broadcast_agent_chat(
                server,
                &agent_name,
                &format!("Starting block-by-block build ({total} blocks)."),
            );
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "teleport" => {
            if let (Some(x), Some(y), Some(z)) = (cmd.x, cmd.y, cmd.z)
                && x.is_finite()
                && y.is_finite()
                && z.is_finite()
            {
                let yv = cmd.yaw.filter(|v| v.is_finite()).unwrap_or_else(|| base.yaw.load());
                let pv = cmd
                    .pitch
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(-90.0, 90.0))
                    .unwrap_or_else(|| base.pitch.load());
                broadcast_move_and_rotation(&world, entity.as_ref(), Vector3::new(x, y, z), yv, pv);
                maybe_emit_on_pos(base, true);
                NpcAck::ok(cmd_name, Some(uuid_str))
            } else {
                NpcAck::err(cmd_name, Some(uuid_str), "missing finite x,y,z")
            }
        }
        "swing_hand" => {
            match cmd.hand.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
                Some("both") => {
                    swing_hand(&world, base, false);
                    swing_hand(&world, base, true);
                }
                Some("off" | "offhand" | "off_hand" | "left") => swing_hand(&world, base, true),
                _ => swing_hand(&world, base, false),
            }
            NpcAck::ok(cmd_name, Some(uuid_str))
        }
        "set_pose" => {
            if let Some(pose_str) = cmd.pose.as_deref()
                && let Some(pose) = parse_pose(pose_str)
            {
                base.set_pose(pose);
                NpcAck::ok(cmd_name, Some(uuid_str))
            } else {
                NpcAck::err(cmd_name, Some(uuid_str), "invalid or missing pose")
            }
        }
        "scan_nearby" => {
            let from = base.pos.load();
            let scan = scan_nearby_world(server, &world, from, 10, 4);
            let mut ack = NpcAck::ok(cmd_name, Some(uuid_str));
            ack.status = Some(scan);
            ack
        }
        "chop_tree" => {
            let from = base.pos.load();
            let max_n = cmd.count.unwrap_or(6).clamp(1, 20) as usize;
            let targets = find_nearby_blocks(&world, from, 28, 10, max_n, is_log_block);
            if targets.is_empty() {
                return NpcAck::err(cmd_name, Some(uuid_str), "no tree logs within 28 blocks");
            }
            if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                m.set_immovable(false);
            }
            base.set_has_no_gravity(false);
            let first = targets[0].0;
            let path = compute_path_to_block(&world, from, first).into();
            let found = targets.len();
            set_agent_task(
                &tag_key,
                &agent_name,
                Some(AgentTask::GatherQueue {
                    label: "chop_tree".to_owned(),
                    targets: targets.into(),
                    ticks_waited: 0,
                    collected: 0,
                    replant_crops: false,
                    path,
                }),
            );
            let mut ack = NpcAck::ok(cmd_name, Some(uuid_str));
            ack.status = Some(json!({"queued": found, "task": "chop_tree"}));
            ack
        }
        "mine_nearest" => {
            let from = base.pos.load();
            let raw = normalize_key(cmd.block.as_deref().or(cmd.item.as_deref()).unwrap_or("stone"));
            let max_n = cmd.count.unwrap_or(4).clamp(1, 16) as usize;
            let targets = find_nearby_blocks(&world, from, 28, 10, max_n, |bname| {
                match raw.as_str() {
                    "wood" | "tree" | "log" | "logs" => is_log_block(bname),
                    "ore" | "ores" => is_ore_block(bname),
                    "crop" | "crops" => is_crop_block(bname),
                    "stone" => bname == "stone" || bname == "cobblestone" || bname == "deepslate",
                    wanted => bname == wanted || bname.ends_with(wanted),
                }
            });
            if targets.is_empty() {
                return NpcAck::err(cmd_name, Some(uuid_str), format!("no '{raw}' found within 28 blocks"));
            }
            let first_block = world.get_block(&targets[0].0);
            let mut equipped_tool: Option<String> = None;
            let prereqs = HOOK_STATE
                .lock()
                .ok()
                .map(|mut s| {
                    let a = s
                        .agents
                        .entry(tag_key.clone())
                        .or_insert_with(|| AgentState::new(agent_name.clone()));
                    // Auto-craft and auto-smelt any prerequisite tools we already have materials for!
                    for _ in 0..8 {
                        let steps = resolve_mining_prerequisites(first_block, &a.inv);
                        if steps.is_empty() {
                            break;
                        }
                        let mut progressed = false;
                        for step in steps {
                            match step {
                                PrereqStep::CraftItem { item, .. } => {
                                    if craft_from_inventory(item, &mut a.inv).is_ok() {
                                        if item.ends_with("_pickaxe") {
                                            a.inv.equipped = Some(item.to_owned());
                                            a.mainhand = Some(HandItemState {
                                                item: item.to_owned(),
                                                count: 1,
                                            });
                                            equipped_tool = Some(item.to_owned());
                                        }
                                        progressed = true;
                                        break;
                                    }
                                }
                                PrereqStep::SmeltItem { input, count, .. } => {
                                    if smelt_from_inventory(input, count, &mut a.inv).is_ok() {
                                        progressed = true;
                                        break;
                                    }
                                }
                                PrereqStep::GatherBlock { .. } => break,
                            }
                        }
                        if !progressed {
                            break;
                        }
                    }
                    resolve_mining_prerequisites(first_block, &a.inv)
                })
                .unwrap_or_default();
            if let Some(ref tool_name) = equipped_tool
                && let Some(living) = entity.get_living_entity()
                && let Some(iref) = Item::from_registry_key(tool_name)
            {
                set_living_equipment_slot(living, EquipmentSlot::MAIN_HAND, ItemStack::new(1, iref));
            }
            if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                m.set_immovable(false);
            }
            base.set_has_no_gravity(false);
            if !prereqs.is_empty() {
                // Auto-chain: if the first missing step is gathering wood/stone/ore, go gather it right now!
                if let Some(PrereqStep::GatherBlock { block: prereq_blk, count: prereq_cnt }) = prereqs.first().cloned() {
                    let pre_targets = find_nearby_blocks(&world, from, 28, 10, (prereq_cnt as usize).clamp(1, 12), |bname| {
                        match prereq_blk {
                            "oak_log" => is_log_block(bname),
                            "cobblestone" => bname == "stone" || bname == "cobblestone" || bname == "deepslate",
                            other => bname == other || bname.ends_with(other),
                        }
                    });
                    if !pre_targets.is_empty() {
                        let first_pre = pre_targets[0].0;
                        let pre_path = compute_path_to_block(&world, from, first_pre).into();
                        let found_pre = pre_targets.len();
                        set_agent_task(
                            &tag_key,
                            &agent_name,
                            Some(AgentTask::GatherQueue {
                                label: format!("prereq_{prereq_blk}"),
                                targets: pre_targets.into(),
                                ticks_waited: 0,
                                collected: 0,
                                replant_crops: false,
                                path: pre_path,
                            }),
                        );
                        let mut ack = NpcAck::ok(cmd_name, Some(uuid_str));
                        ack.status = Some(json!({
                            "queued": found_pre,
                            "auto_prereq": prereq_blk,
                            "for_block": raw
                        }));
                        return ack;
                    }
                }
                let summary: Vec<String> = prereqs
                    .iter()
                    .take(3)
                    .map(|p| match p {
                        PrereqStep::GatherBlock { block, count } => format!("gather {count} {block}"),
                        PrereqStep::SmeltItem { input, output, count } => format!("smelt {count} {input}->{output}"),
                        PrereqStep::CraftItem { item, count } => format!("craft {count} {item}"),
                    })
                    .collect();
                return NpcAck::err(
                    cmd_name,
                    Some(uuid_str),
                    format!("need first: {}", summary.join(", ")),
                );
            }
            let first = targets[0].0;
            let path = compute_path_to_block(&world, from, first).into();
            let found = targets.len();
            set_agent_task(
                &tag_key,
                &agent_name,
                Some(AgentTask::GatherQueue {
                    label: format!("mine_{raw}"),
                    targets: targets.into(),
                    ticks_waited: 0,
                    collected: 0,
                    replant_crops: false,
                    path,
                }),
            );
            let mut ack = NpcAck::ok(cmd_name, Some(uuid_str));
            ack.status = Some(json!({"queued": found, "block": raw}));
            ack
        }
        "farm" => {
            let from = base.pos.load();
            let max_n = cmd.count.unwrap_or(8).clamp(1, 20) as usize;
            let targets = find_nearby_blocks(&world, from, 24, 5, max_n, is_crop_block);
            if targets.is_empty() {
                return NpcAck::err(cmd_name, Some(uuid_str), "no crops within 24 blocks");
            }
            if let Some(m) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                m.set_immovable(false);
            }
            base.set_has_no_gravity(false);
            let first = targets[0].0;
            let path = compute_path_to_block(&world, from, first).into();
            let found = targets.len();
            set_agent_task(
                &tag_key,
                &agent_name,
                Some(AgentTask::GatherQueue {
                    label: "farm".to_owned(),
                    targets: targets.into(),
                    ticks_waited: 0,
                    collected: 0,
                    replant_crops: true,
                    path,
                }),
            );
            let mut ack = NpcAck::ok(cmd_name, Some(uuid_str));
            ack.status = Some(json!({"queued": found, "task": "farm"}));
            ack
        }
        "cook_item" | "smelt_item" => {
            let raw = cmd.item.as_deref().or(cmd.block.as_deref()).unwrap_or("raw_iron");
            let count = cmd.count.unwrap_or(1).clamp(1, 16);
            let res = HOOK_STATE.lock().ok().map(|mut s| {
                let a = s
                    .agents
                    .entry(tag_key.clone())
                    .or_insert_with(|| AgentState::new(agent_name.clone()));
                smelt_from_inventory(raw, count, &mut a.inv)
            });
            match res {
                Some(Ok((out, n, fuel))) => {
                    let tags = entity_tags(base);
                    let hand = HOOK_STATE
                        .lock()
                        .ok()
                        .and_then(|s| s.agents.get(&tag_key).map(|a| a.mainhand_name().to_owned()))
                        .unwrap_or_else(|| "bare_hand".to_owned());
                    emit_event(&build_on_hand_contact_event(
                        &tag_key,
                        &tags,
                        &agent_name,
                        "cook",
                        &out,
                        &hand,
                        "ok",
                    ));
                    broadcast_agent_chat(
                        server,
                        &agent_name,
                        &format!("Cooked {n}x {out} using {fuel}."),
                    );
                    let mut ack = NpcAck::ok(cmd_name, Some(uuid_str));
                    ack.status = Some(json!({"output": out, "count": n, "fuel": fuel}));
                    ack
                }
                Some(Err(e)) => NpcAck::err(cmd_name, Some(uuid_str), e),
                None => NpcAck::err(cmd_name, Some(uuid_str), "state locked"),
            }
        }
        "set_model_tag" => {
            let raw = cmd.model_tag.as_deref().or(cmd.model_id.as_deref()).unwrap_or("");
            if let Some(model_id) = normalize_model_tag(raw) {
                if let Ok(mut tags) = base.scoreboard_tags.lock() {
                    tags.retain(|t| !t.starts_with("glb_"));
                    tags.insert(format!("glb_{model_id}"));
                }
                if let Some(mannequin) = entity.cast_any().downcast_ref::<MannequinEntity>() {
                    apply_model_fallback_skin(mannequin, base.entity_uuid, &model_id);
                }
                POCKET
                    .models
                    .replace_npc_uuid(&[], &base.entity_uuid.to_string(), &model_id);
                POCKET.models.publish_npc_tags_now(server);
                NpcAck::ok(cmd_name, Some(uuid_str))
            } else {
                NpcAck::err(cmd_name, Some(uuid_str), "invalid model_tag")
            }
        }
        _ => NpcAck::err(cmd_name, Some(uuid_str), "unknown cmd"),
    }
}

// ---------------------------------------------------------------------------
// Bounded world scanner for survival actions (<= 0.5 ms, loaded chunks only)
// ---------------------------------------------------------------------------

fn find_nearby_blocks<F>(
    world: &World,
    from: Vector3<f64>,
    radius_xz: i32,
    radius_y: i32,
    limit: usize,
    predicate: F,
) -> Vec<(BlockPos, String)>
where
    F: Fn(&str) -> bool,
{
    let bx = from.x.floor() as i32;
    let by = from.y.floor() as i32;
    let bz = from.z.floor() as i32;
    let min_y = world.dimension.min_y;
    let max_y = world.get_top_y();
    let mut found: Vec<(i32, BlockPos, String)> = Vec::new();
    for dy in -radius_y..=radius_y {
        let y = by + dy;
        if y < min_y || y >= max_y {
            continue;
        }
        for dx in -radius_xz..=radius_xz {
            for dz in -radius_xz..=radius_xz {
                let p = BlockPos::new(bx + dx, y, bz + dz);
                let Some(state_id) = world.get_block_state_id_if_loaded(&p) else {
                    continue;
                };
                let b = pumpkin_data::Block::from_state_id(state_id);
                if b.default_state.is_air() {
                    continue;
                }
                if predicate(b.name) {
                    let dsq = dx * dx + dy * dy + dz * dz;
                    found.push((dsq, p, b.name.to_owned()));
                }
            }
        }
    }
    found.sort_by_key(|(dsq, _, _)| *dsq);
    found.truncate(limit);
    found.into_iter().map(|(_, p, n)| (p, n)).collect()
}

fn scan_nearby_world(
    server: &Arc<Server>,
    world: &World,
    from: Vector3<f64>,
    radius_xz: i32,
    radius_y: i32,
) -> Value {
    let bx = from.x.floor() as i32;
    let by = from.y.floor() as i32;
    let bz = from.z.floor() as i32;
    let min_y = world.dimension.min_y;
    let max_y = world.get_top_y();
    let mut logs = Vec::new();
    let mut ores = Vec::new();
    let mut crops = Vec::new();
    let mut stations = Vec::new();
    for dy in -radius_y..=radius_y {
        let y = by + dy;
        if y < min_y || y >= max_y {
            continue;
        }
        for dx in -radius_xz..=radius_xz {
            for dz in -radius_xz..=radius_xz {
                let p = BlockPos::new(bx + dx, y, bz + dz);
                let Some(state_id) = world.get_block_state_id_if_loaded(&p) else {
                    continue;
                };
                let b = pumpkin_data::Block::from_state_id(state_id);
                if b.default_state.is_air() {
                    continue;
                }
                if logs.len() < 8 && is_log_block(b.name) {
                    logs.push(json!({"block": b.name, "x": p.0.x, "y": p.0.y, "z": p.0.z}));
                } else if ores.len() < 8 && is_ore_block(b.name) {
                    ores.push(json!({"block": b.name, "x": p.0.x, "y": p.0.y, "z": p.0.z}));
                } else if crops.len() < 8 && is_crop_block(b.name) {
                    crops.push(json!({"block": b.name, "x": p.0.x, "y": p.0.y, "z": p.0.z}));
                } else if stations.len() < 8 && is_station_block(b.name) {
                    stations.push(json!({"block": b.name, "x": p.0.x, "y": p.0.y, "z": p.0.z}));
                }
            }
        }
    }
    let players: Vec<Value> = server
        .get_all_players()
        .into_iter()
        .filter_map(|pl| {
            let ppos = pl.living_entity.entity.pos.load();
            let d = dist_sq(from, ppos).sqrt();
            if d <= f64::from(radius_xz) * 2.0 {
                Some(json!({"name": pl.gameprofile.name, "dist": (d * 10.0).round() / 10.0}))
            } else {
                None
            }
        })
        .take(8)
        .collect();
    json!({
        "pos": {"x": from.x, "y": from.y, "z": from.z},
        "logs": logs,
        "ores": ores,
        "crops": crops,
        "stations": stations,
        "players": players,
    })
}

// ---------------------------------------------------------------------------
// Outbound UDP event builders (exact format expected by npc_ai.rs)
// ---------------------------------------------------------------------------

pub(crate) fn build_on_hurt_event(
    tag: &str,
    tags: &[String],
    name: &str,
    attacker: &str,
    weapon: &str,
    damage: f32,
    remaining_hp: f32,
    direction: &str,
    mainhand: &str,
    offhand: &str,
    can_fight_back: bool,
) -> Value {
    json!({
        "event": "ON_HURT",
        "type": "ON_HURT",
        "tag": tag,
        "tags": tags,
        "name": name,
        "attacker": attacker,
        "weapon": weapon,
        "damage": f64::from(damage),
        "remaining_hp": f64::from(remaining_hp),
        "direction": direction,
        "mainhand": mainhand,
        "offhand": offhand,
        "can_fight_back": can_fight_back,
    })
}

pub(crate) fn build_on_pos_event(
    tag: &str,
    tags: &[String],
    name: &str,
    pos: Vector3<f64>,
    yaw: f32,
    dim: u8,
) -> Value {
    json!({
        "event": "ON_POS",
        "type": "ON_POS",
        "tag": tag,
        "tags": tags,
        "name": name,
        "x": pos.x,
        "y": pos.y,
        "z": pos.z,
        "yaw": f64::from(yaw),
        "dim": dim,
    })
}

pub(crate) fn build_on_player_interact_event(
    tag: &str,
    tags: &[String],
    name: &str,
    player: &str,
    hand_item: &str,
    item_count: u32,
    distance: f64,
) -> Value {
    json!({
        "event": "ON_PLAYER_INTERACT",
        "type": "ON_PLAYER_INTERACT",
        "tag": tag,
        "tags": tags,
        "name": name,
        "player": player,
        "hand_item": hand_item,
        "item_count": item_count,
        "distance": distance,
    })
}

pub(crate) fn build_on_hand_contact_event(
    tag: &str,
    tags: &[String],
    name: &str,
    kind: &str,
    target_or_block: &str,
    hand_item: &str,
    result: &str,
) -> Value {
    json!({
        "event": "ON_HAND_CONTACT",
        "type": "ON_HAND_CONTACT",
        "tag": tag,
        "tags": tags,
        "name": name,
        "kind": kind,
        "target_or_block": target_or_block,
        "hand_item": hand_item,
        "result": result,
    })
}

pub(crate) fn build_on_chat_event(
    tag: &str,
    model_id: &str,
    name: &str,
    player: &str,
    message: &str,
    pos: Vector3<f64>,
) -> Value {
    let mut tags = vec![tag.to_owned()];
    if !model_id.is_empty() {
        tags.push(format!("glb_{model_id}"));
    }
    json!({
        "event": "ON_CHAT",
        "type": "ON_CHAT",
        "tag": tag,
        "tags": tags,
        "name": name,
        "player": player,
        "message": message,
        "x": pos.x,
        "y": pos.y,
        "z": pos.z,
    })
}

pub(crate) fn build_on_death_event(tag: &str, tags: &[String], name: &str) -> Value {
    json!({
        "event": "ON_DEATH",
        "type": "ON_DEATH",
        "tag": tag,
        "tags": tags,
        "name": name,
    })
}

fn entity_tags(base: &crate::entity::Entity) -> Vec<String> {
    base.scoreboard_tags
        .lock()
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default()
}

fn normalize_gesture(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "wave" => Some("wave"),
        "point" => Some("point"),
        "guard" | "block" | "defend" => Some("guard"),
        "surrender" | "hands_up" => Some("surrender"),
        "clap" => Some("clap"),
        "high_five" | "highfive" => Some("high_five"),
        "nod" | "yes" => Some("nod"),
        "shake_head" | "shake" | "no" => Some("shake_head"),
        "punch_l" | "left_punch" => Some("punch_l"),
        "punch_r" | "right_punch" | "punch" => Some("punch_r"),
        "bow" => Some("bow"),
        "cheer" | "celebrate" => Some("cheer"),
        "think" | "ponder" => Some("think"),
        "none" | "idle" | "reset" => Some("none"),
        _ => None,
    }
}

fn apply_gesture_property(mannequin: &MannequinEntity, gesture: &str) {
    let seq = GESTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut profile = mannequin.get_profile();
    profile.properties.retain(|p| p.name != GESTURE_PROPERTY_NAME);
    profile.properties.push(ProfileProperty {
        name: GESTURE_PROPERTY_NAME.to_owned(),
        value: format!("{gesture}:{seq}"),
        signature: None,
    });
    mannequin.set_profile(profile);
}

fn set_living_equipment_slot(
    living: &crate::entity::living::LivingEntity,
    slot: EquipmentSlot,
    stack: ItemStack,
) {
    {
        let mut eq = living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        eq.equipment.insert(slot.clone(), stack.clone());
    }
    living.send_equipment_changes(&[(slot, stack)]);
}

fn maybe_emit_on_pos(base: &crate::entity::Entity, force: bool) {
    if !HAS_SUBSCRIBER.load(Ordering::Relaxed) {
        return;
    }
    let tags = entity_tags(base);
    let pos = base.pos.load();
    let yaw = base.yaw.load();
    let dim_name = base.world.load().dimension.minecraft_name;
    let dim = match dim_name {
        "minecraft:the_nether" => 1u8,
        "minecraft:the_end" => 2u8,
        _ => 0u8,
    };
    let tag = tags
        .iter()
        .find(|t| !t.starts_with("glb_"))
        .or_else(|| tags.first())
        .cloned()
        .unwrap_or_else(|| DEFAULT_GUIDE_TAG.to_owned());
    let name = (**base.custom_name.load())
        .as_ref()
        .map(|c| strip_mc_codes(&c.clone().get_text()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Chisa".to_owned());

    let should_emit = {
        let Ok(mut state) = HOOK_STATE.lock() else {
            return;
        };
        let entry = state
            .agents
            .entry(tag.clone())
            .or_insert_with(|| AgentState::new(name.clone()));
        let time_ok = force
            || entry
                .last_pos_emit
                .is_none_or(|t| t.elapsed() >= ON_POS_MIN_INTERVAL);
        let moved_ok = force
            || entry
                .last_emitted_pos
                .is_none_or(|prev| dist_sq(prev, pos) >= ON_POS_MIN_DIST_SQ);
        if time_ok && moved_ok {
            entry.last_emitted_pos = Some(pos);
            entry.last_pos_emit = Some(Instant::now());
            true
        } else {
            false
        }
    };
    if should_emit {
        emit_event(&build_on_pos_event(&tag, &tags, &name, pos, yaw, dim));
    }
}

fn emit_event(payload: &Value) {
    let ev_type = payload.get("type").and_then(Value::as_str).unwrap_or("EVENT");
    let Some(sock) = EVENT_SOCK.as_ref() else {
        warn!("[NPC_HOOK] cannot emit {ev_type}: EVENT_SOCK failed to bind");
        return;
    };
    let dst = {
        let Ok(mut state) = HOOK_STATE.lock() else {
            return;
        };
        match state.subscriber {
            Some((addr, ts)) if ts.elapsed() < SUBSCRIBER_TTL => addr,
            _ => {
                HAS_SUBSCRIBER.store(false, Ordering::Relaxed);
                let should_warn = state
                    .last_no_sub_warn
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(15));
                if should_warn {
                    state.last_no_sub_warn = Some(Instant::now());
                    warn!("[NPC_HOOK] {ev_type} not delivered: no active relay subscriber on 127.0.0.1:19150");
                }
                return;
            }
        }
    };
    match serde_json::to_vec(payload) {
        Ok(bytes) => match sock.send_to(&bytes, dst) {
            Ok(n) => info!("[NPC_HOOK] emitted {ev_type} -> {dst} ({n}B)"),
            Err(e) => warn!("[NPC_HOOK] failed sending {ev_type} -> {dst}: {e}"),
        },
        Err(e) => warn!("[NPC_HOOK] failed encoding {ev_type}: {e}"),
    }
}

// ---------------------------------------------------------------------------
// World / entity helpers
// ---------------------------------------------------------------------------

fn respawn_agent_entity(
    server: &Arc<Server>,
    tag: &str,
    name: &str,
    model_tag: &str,
    pos: Vector3<f64>,
    dim: u8,
    invulnerable: bool,
    movable: bool,
) -> Result<String, String> {
    // Fix B: any completed respawn (relay `respawn` command or tick fallback)
    // cancels the delayed pending fallback for this tag, and duplicate
    // claims inside the debounce window are refused — no double flicker.
    {
        let Ok(mut state) = HOOK_STATE.lock() else {
            return Err("hook state locked".to_owned());
        };
        if !try_claim_respawn(&mut state, tag, Instant::now()) {
            return Err(format!("respawn debounced for {tag}"));
        }
    }
    let dimension = match dim {
        1 => Dimension::THE_NETHER,
        2 => Dimension::THE_END,
        _ => Dimension::OVERWORLD,
    };
    let Some(world) = server
        .worlds
        .load()
        .iter()
        .find(|w| w.dimension.minecraft_name == dimension.minecraft_name)
        .cloned()
        .or_else(|| server.worlds.load().first().cloned())
    else {
        return Err("target world not loaded".to_owned());
    };

    let existing: Vec<_> = world
        .entities
        .load()
        .iter()
        .filter(|e| {
            e.get_entity()
                .scoreboard_tags
                .lock()
                .is_ok_and(|t| t.contains(tag))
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
    let model_id = normalize_model_tag(model_tag).unwrap_or_else(|| "chisa".to_owned());
    let entity = from_type(&EntityType::MANNEQUIN, pos, &world, new_uuid);
    {
        let base = entity.get_entity();
        base.set_rotation(0.0, 0.0);
        base.set_custom_name(TextComponent::text(name.to_owned()));
        base.set_custom_name_visible(true);
        base.set_invulnerable(invulnerable);
        base.set_has_no_gravity(!movable);
        base.set_silent(true);
        if let Ok(mut tags) = base.scoreboard_tags.lock() {
            tags.insert(tag.to_owned());
            if !model_id.is_empty() {
                tags.insert(format!("glb_{model_id}"));
            }
        }
    }
    if let Some(mannequin) = entity.cast_any().downcast_ref::<MannequinEntity>() {
        mannequin.set_immovable(!movable);
        apply_model_fallback_skin(mannequin, new_uuid, &model_id);
    }
    if !world.spawn_entity(entity) {
        warn!(
            "[NPC_HOOK] respawn failed: world.spawn_entity returned false for {name} (glb_{model_id}) at ({:.1}, {:.1}, {:.1})",
            pos.x, pos.y, pos.z
        );
        return Err(format!(
            "chunk not loaded or spawn cancelled for {name} at ({:.1}, {:.1}, {:.1})",
            pos.x, pos.y, pos.z
        ));
    }
    POCKET
        .models
        .replace_npc_uuid(&old_uuids, &new_uuid.to_string(), &model_id);
    POCKET.models.publish_npc_tags_now(server);
    emit_event(&build_on_pos_event(
        tag,
        &[tag.to_owned(), format!("glb_{model_id}")],
        name,
        pos,
        0.0,
        dim,
    ));
    info!(
        "[NPC_HOOK] respawned {name} (glb_{model_id}) uuid={new_uuid} at ({:.1}, {:.1}, {:.1}) movable={movable} invulnerable={invulnerable}",
        pos.x, pos.y, pos.z
    );
    Ok(format!(
        "Respawned {name} (glb_{model_id}) uuid={new_uuid} at ({:.1}, {:.1}, {:.1}).",
        pos.x, pos.y, pos.z
    ))
}

fn apply_model_fallback_skin(mannequin: &MannequinEntity, entity_uuid: Uuid, model_id: &str) {
    let assigned_user = POCKET.models.assigned_username_for_model(model_id);
    let fallback_user = POCKET.models.fallback_username(model_id);
    let skin_override = POCKET.models.fallback_skin(model_id).or_else(|| {
        assigned_user
            .as_deref()
            .and_then(|u| POCKET.skins.get(u))
            .or_else(|| fallback_user.as_deref().and_then(|u| POCKET.skins.get(u)))
    });
    let mut profile = mannequin.get_profile();
    // Always bind profile.id == entity_uuid and profile.name to the models_db.json username
    // (e.g. "ChisaGuide" for "chisa") so both v3.0.7/v3.0.8 and newer clients resolve the 3D .glb.
    profile.id = Some(uuid_to_i32_array(entity_uuid));
    profile.name = Some(
        assigned_user
            .or(fallback_user)
            .unwrap_or_else(|| {
                if model_id.eq_ignore_ascii_case("chisa") {
                    "ChisaGuide".to_owned()
                } else {
                    "FreedomGuide".to_owned()
                }
            }),
    );
    if profile.model.is_none() {
        profile.model = Some("slim".to_owned());
    }
    if let Some(ov) = skin_override {
        profile.properties.retain(|p| p.name != "textures");
        profile.properties.push(ProfileProperty {
            name: "textures".to_owned(),
            value: ov.value,
            signature: ov.signature,
        });
    } else if profile.properties.is_empty() {
        let _ = ProfileImpl::default();
    }
    mannequin.set_profile(profile);
}

fn broadcast_move_and_rotation(
    world: &Arc<World>,
    entity: &dyn EntityBase,
    new_pos: Vector3<f64>,
    yaw: f32,
    pitch: f32,
) {
    let base = entity.get_entity();
    entity.teleport(new_pos, Some(yaw), Some(pitch), world.clone());
    broadcast_rotation(world, base, yaw, pitch);
    let pos = base.pos.load();
    let on_ground = base.on_ground.load(Ordering::Relaxed);
    world.send_to_tracking_players(
        base,
        &CEntityPositionSync::new(
            VarInt(base.entity_id),
            pos,
            base.velocity.load(),
            yaw,
            pitch,
            yaw,
            on_ground,
        ),
    );
    let be_move = CMoveActorAbsolute {
        actor_runtime_id: VarULong(base.entity_id as u64),
        header: if on_ground {
            CMoveActorAbsolute::FLAG_ON_GROUND
        } else {
            0
        },
        position: Vector3::new(pos.x as f32, pos.y as f32, pos.z as f32),
        rotation_x: pack_degrees(pitch),
        rotation_y: pack_degrees(yaw),
        rotation_y_head: pack_degrees(yaw),
    };
    world.send_to_tracking_players_bedrock(base, &be_move);
    maybe_emit_on_pos(base, false);
}

fn broadcast_agent_chat(server: &Arc<Server>, speaker: &str, message: &str) {
    let decorated = TextComponent::text(format!("§d[{speaker}] §f{message}"));
    let je_packet = CSystemChatMessage::new(&decorated, false);
    let be_packet = SText::chat_with_xuid(
        message.to_owned(),
        speaker.to_owned(),
        String::new(),
        None,
    );
    server.broadcast_editioned(&je_packet, &be_packet);
}

fn swing_hand(world: &World, base: &crate::entity::Entity, offhand: bool) {
    let anim = if offhand {
        Animation::SwingOffhand
    } else {
        Animation::SwingMainArm
    };
    world.send_to_tracking_players(base, &CEntityAnimation::new(VarInt(base.entity_id), anim));
}

const NPC_HALF_WIDTH: f64 = 0.28;

/// Checks all 4 horizontal AABB corners (`±0.28`) at both feet (`y`) and head (`y + 1`) are clear.
fn can_occupy_with<F>(x: f64, y: f64, z: f64, mut is_blocked: F) -> bool
where
    F: FnMut(i32, i32, i32) -> bool,
{
    let fy = y.floor() as i32;
    let hy = (y + 1.0).floor() as i32;
    for dx in [-NPC_HALF_WIDTH, NPC_HALF_WIDTH] {
        for dz in [-NPC_HALF_WIDTH, NPC_HALF_WIDTH] {
            let bx = (x + dx).floor() as i32;
            let bz = (z + dz).floor() as i32;
            if is_blocked(bx, fy, bz) || is_blocked(bx, hy, bz) {
                return false;
            }
        }
    }
    true
}

fn has_floor_support_with<G>(x: f64, y: f64, z: f64, mut is_floor_ok: G) -> bool
where
    G: FnMut(i32, i32, i32) -> bool,
{
    let floor_y = y.floor() as i32 - 1;
    for dx in [-NPC_HALF_WIDTH, NPC_HALF_WIDTH] {
        for dz in [-NPC_HALF_WIDTH, NPC_HALF_WIDTH] {
            if is_floor_ok((x + dx).floor() as i32, floor_y, (z + dz).floor() as i32) {
                return true;
            }
        }
    }
    false
}

/// Resolves a collision-safe horizontal step with 1-block step-up (raises `y` onto top of the step
/// BEFORE entering horizontally) and safe ground Y-snap up to 3 blocks down.
/// Tries direct `(nx, nz)`, then X-slide `(nx, from.z)`, then Z-slide `(from.x, nz)`.
fn resolve_safe_step_with<F, G>(
    from: Vector3<f64>,
    target: Vector3<f64>,
    speed: f64,
    mut is_blocked: F,
    mut is_floor_ok: G,
) -> Option<Vector3<f64>>
where
    F: FnMut(i32, i32, i32) -> bool,
    G: FnMut(i32, i32, i32) -> bool,
{
    let dx = target.x - from.x;
    let dz = target.z - from.z;
    let horiz = dx.hypot(dz);
    if horiz < 1e-4 {
        return None;
    }
    let step = horiz.min(speed.clamp(0.05, 1.5));
    let nx = from.x + dx * (step / horiz);
    let nz = from.z + dz * (step / horiz);
    let base_y = from.y.floor() as i32;

    for (cx, cz) in [(nx, nz), (nx, from.z), (from.x, nz)] {
        if (cx - from.x).abs() < 1e-5 && (cz - from.z).abs() < 1e-5 {
            continue;
        }
        // Try level ground, 1-block step-up (raise Y first), then safe drops down to 3 blocks.
        for dy in [0, 1, -1, -2, -3] {
            let cy = f64::from(base_y + dy);
            if dy == 1 {
                // Ensure headroom directly above current feet before lifting onto a 1-block step.
                if !can_occupy_with(from.x, cy, from.z, &mut is_blocked) {
                    continue;
                }
            }
            if can_occupy_with(cx, cy, cz, &mut is_blocked)
                && has_floor_support_with(cx, cy, cz, &mut is_floor_ok)
            {
                return Some(Vector3::new(cx, cy, cz));
            }
        }
    }
    None
}

fn is_world_cell_blocked(world: &World, x: i32, y: i32, z: i32) -> bool {
    let st = world.get_block_state(&BlockPos::new(x, y, z));
    st.is_solid() || st.is_liquid()
}

fn is_world_floor_safe(world: &World, x: i32, y: i32, z: i32) -> bool {
    let st = world.get_block_state(&BlockPos::new(x, y, z));
    if !st.is_solid() || st.is_liquid() {
        return false;
    }
    let block = world.get_block(&BlockPos::new(x, y, z));
    !matches!(block.name, "lava" | "magma_block" | "cactus" | "fire" | "soul_fire")
}

/// Checks all 4 AABB corners (`±0.28`) at feet/head are clear with solid safe floor support.
fn can_occupy_world(world: &World, x: f64, y: f64, z: f64) -> bool {
    can_occupy_with(x, y, z, |bx, by, bz| is_world_cell_blocked(world, bx, by, bz))
        && has_floor_support_with(x, y, z, |bx, by, bz| is_world_floor_safe(world, bx, by, bz))
}

fn try_step_safely(
    world: &Arc<World>,
    entity: &dyn EntityBase,
    from: Vector3<f64>,
    goal: Vector3<f64>,
    speed: f64,
    yaw: f32,
    pitch: f32,
) -> bool {
    if let Some(safe) = resolve_safe_step_with(
        from,
        goal,
        speed,
        |bx, by, bz| is_world_cell_blocked(world, bx, by, bz),
        |bx, by, bz| is_world_floor_safe(world, bx, by, bz),
    ) {
        // When stepping up 1 block, emit vertical lift BEFORE horizontal entry so feet never clip.
        if safe.y > from.y + 0.5 {
            broadcast_move_and_rotation(world, entity, Vector3::new(from.x, safe.y, from.z), yaw, pitch);
        }
        broadcast_move_and_rotation(world, entity, safe, yaw, pitch);
        true
    } else {
        broadcast_rotation(world, entity.get_entity(), yaw, pitch);
        false
    }
}

fn advance_along_path(
    world: &Arc<World>,
    entity: &dyn EntityBase,
    from: Vector3<f64>,
    fallback_goal: Vector3<f64>,
    speed: f64,
    path: &mut VecDeque<GridPos>,
) {
    let target = if let Some(&node) = path.front() {
        let np = Vector3::new(f64::from(node.x) + 0.5, f64::from(node.y), f64::from(node.z) + 0.5);
        if horizontal_dist_sq(from, np) <= 0.35 * 0.35 && (from.y - np.y).abs() <= 0.8 {
            path.pop_front();
            path.front()
                .map(|n| Vector3::new(f64::from(n.x) + 0.5, f64::from(n.y), f64::from(n.z) + 0.5))
        } else {
            Some(np)
        }
    } else {
        None
    };
    // Never blindly walk straight through walls when A* path is empty; only slide safely if clear.
    let goal = target.unwrap_or(fallback_goal);
    let (yaw, _) = compute_look_angles(from, Vector3::new(goal.x, from.y + EYE_HEIGHT_APPROX, goal.z));
    if !try_step_safely(world, entity, from, goal, speed, yaw, 0.0) {
        path.clear();
    }
}

fn compute_path(world: &World, from: Vector3<f64>, to: Vector3<f64>) -> Vec<GridPos> {
    let start = GridPos::new(from.x.floor() as i32, from.y.floor() as i32, from.z.floor() as i32);
    let goal = GridPos::new(to.x.floor() as i32, to.y.floor() as i32, to.z.floor() as i32);
    find_local_path(start, goal, MAX_ASTAR_NODES, |p| is_standable_world(world, p))
        .unwrap_or_default()
}

/// Finds a path to the nearest standable cell within reach of a solid target block
/// (logs, ores, stone, crops, blueprint placement spots) instead of pathing into the block itself.
fn compute_path_to_block(world: &World, from: Vector3<f64>, block_pos: BlockPos) -> Vec<GridPos> {
    let start = GridPos::new(from.x.floor() as i32, from.y.floor() as i32, from.z.floor() as i32);
    let bx = block_pos.0.x;
    let by = block_pos.0.y;
    let bz = block_pos.0.z;
    let target_center = Vector3::new(f64::from(bx) + 0.5, f64::from(by) + 0.5, f64::from(bz) + 0.5);
    let mut candidates: Vec<(i64, GridPos)> = Vec::new();
    for dy in -3..=2 {
        for dx in -3..=3 {
            for dz in -3..=3 {
                let cand = GridPos::new(bx + dx, by + dy, bz + dz);
                let cp = Vector3::new(f64::from(cand.x) + 0.5, f64::from(cand.y) + 0.5, f64::from(cand.z) + 0.5);
                if dist_sq(cp, target_center) > REACH_DIST_SQ - 1.0 {
                    continue;
                }
                if is_standable_world(world, cand) {
                    let d_from = (cand.x - start.x).pow(2) + (cand.y - start.y).pow(2) * 2 + (cand.z - start.z).pow(2);
                    candidates.push((i64::from(d_from), cand));
                }
            }
        }
    }
    candidates.sort_by_key(|(d, _)| *d);
    for (_, cand) in candidates.into_iter().take(4) {
        if cand == start {
            return Vec::new();
        }
        if let Some(path) = find_local_path(start, cand, MAX_ASTAR_NODES, |p| is_standable_world(world, p))
            && !path.is_empty()
        {
            return path;
        }
    }
    compute_path(world, from, target_center)
}

fn is_standable_world(world: &World, pos: GridPos) -> bool {
    let floor = world.get_block_state(&BlockPos::new(pos.x, pos.y - 1, pos.z));
    let feet = world.get_block_state(&BlockPos::new(pos.x, pos.y, pos.z));
    let head = world.get_block_state(&BlockPos::new(pos.x, pos.y + 1, pos.z));
    let floor_ok = floor.is_solid() && !floor.is_liquid();
    let body_clear = !feet.is_solid() && !feet.is_liquid() && !head.is_solid() && !head.is_liquid();
    if !(floor_ok && body_clear) {
        return false;
    }
    let floor_block = world.get_block(&BlockPos::new(pos.x, pos.y - 1, pos.z));
    !matches!(floor_block.name, "lava" | "magma_block" | "cactus" | "fire" | "soul_fire")
}

fn resolve_target_pos(server: &Arc<Server>, cmd: &NpcCommand) -> Option<Vector3<f64>> {
    if let Some(ref puuid) = cmd.player_uuid
        && let Ok(uuid) = Uuid::parse_str(puuid.trim())
        && let Some(p) = server.get_player_by_uuid(uuid)
    {
        let mut pos = p.living_entity.entity.pos.load();
        pos.y += EYE_HEIGHT_APPROX;
        return Some(pos);
    }
    if let Some(ref pname) = cmd.player
        && let Some(p) = server.get_player_by_name(pname.trim())
    {
        let mut pos = p.living_entity.entity.pos.load();
        pos.y += EYE_HEIGHT_APPROX;
        return Some(pos);
    }
    if let (Some(x), Some(y), Some(z)) = (cmd.x, cmd.y, cmd.z)
        && x.is_finite()
        && y.is_finite()
        && z.is_finite()
    {
        return Some(Vector3::new(x, y, z));
    }
    None
}

fn strip_mc_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '§' {
            let _ = chars.next();
            continue;
        }
        out.push(ch);
    }
    out
}

fn normalize_model_tag(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let id = trimmed.strip_prefix("glb_").unwrap_or(&trimmed);
    if !is_valid_model_id(id) {
        return None;
    }
    Some(id.to_owned())
}

fn parse_pose(raw: &str) -> Option<EntityPose> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "standing" | "stand" => Some(EntityPose::Standing),
        "crouching" | "crouch" | "sneaking" | "sneak" => Some(EntityPose::Crouching),
        "swimming" | "swim" => Some(EntityPose::Swimming),
        "fall_flying" | "elytra" | "gliding" => Some(EntityPose::FallFlying),
        "sleeping" | "sleep" => Some(EntityPose::Sleeping),
        "sitting" | "sit" => Some(EntityPose::Sitting),
        _ => None,
    }
}

fn compass_direction(from: Vector3<f64>, toward: Vector3<f64>) -> &'static str {
    let dx = toward.x - from.x;
    let dz = toward.z - from.z;
    if dx.abs() > dz.abs() {
        if dx > 0.0 { "east" } else { "west" }
    } else if dz > 0.0 {
        "south"
    } else {
        "north"
    }
}

fn compute_look_angles(from: Vector3<f64>, target: Vector3<f64>) -> (f32, f32) {
    let dx = target.x - from.x;
    let dy = target.y - (from.y + EYE_HEIGHT_APPROX);
    let dz = target.z - from.z;
    let horiz = dx.hypot(dz);
    let yaw = wrap_degrees((dz.atan2(dx) as f32).to_degrees() - 90.0);
    let pitch = wrap_degrees((-dy.atan2(horiz) as f32).to_degrees()).clamp(-90.0, 90.0);
    (yaw, pitch)
}

fn compute_step_position(from: Vector3<f64>, to: Vector3<f64>, speed: Option<f64>) -> Vector3<f64> {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let dz = to.z - from.z;
    let dist = (dx * dx + dy * dy + dz * dz).sqrt();
    if dist < 1e-4 {
        return from;
    }
    let max_step = match speed {
        Some(s) if s.is_finite() && s > 0.0 => s.clamp(0.05, 2.0),
        _ => MAX_MOVE_STEP,
    };
    let step = dist.min(max_step);
    let scale = step / dist;
    Vector3::new(from.x + dx * scale, from.y + dy * scale, from.z + dz * scale)
}

#[inline]
fn horizontal_dist_sq(a: Vector3<f64>, b: Vector3<f64>) -> f64 {
    let dx = a.x - b.x;
    let dz = a.z - b.z;
    dx * dx + dz * dz
}

#[inline]
fn dist_sq(a: Vector3<f64>, b: Vector3<f64>) -> f64 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    let dz = a.z - b.z;
    dx * dx + dy * dy + dz * dz
}

fn entity_matches_target(entity: &dyn EntityBase, cmd: &NpcCommand) -> bool {
    let base = entity.get_entity();
    if let Some(ref id_val) = cmd.id {
        if let Some(num) = id_val.as_i64() {
            return i64::from(base.entity_id) == num;
        }
        if let Some(s) = id_val.as_str() {
            let trimmed = s.trim();
            if let Ok(uuid) = Uuid::parse_str(trimmed) {
                return base.entity_uuid == uuid;
            }
            if let Ok(num) = trimmed.parse::<i32>() {
                return base.entity_id == num;
            }
        }
        return false;
    }
    if let Some(ref tag) = cmd.tag {
        let wanted = tag.trim();
        if !wanted.is_empty()
            && base
                .scoreboard_tags
                .lock()
                .is_ok_and(|tags| tags.contains(wanted))
        {
            return true;
        }
        return false;
    }
    if let Some(ref name) = cmd.name {
        let wanted = name.trim().to_ascii_lowercase();
        if !wanted.is_empty()
            && let Some(cname) = &**base.custom_name.load()
        {
            let plain = strip_mc_codes(&cname.clone().get_text()).to_ascii_lowercase();
            return plain.contains(&wanted);
        }
        return false;
    }
    false
}

fn is_mob_target_selector(target_lc: &str) -> bool {
    matches!(
        target_lc,
        "" | "mob"
            | "mobs"
            | "monster"
            | "monsters"
            | "hostile"
            | "hostiles"
            | "enemy"
            | "enemies"
            | "nearest"
            | "zombie"
            | "husk"
            | "drowned"
            | "skeleton"
            | "stray"
            | "bogged"
            | "creeper"
            | "spider"
            | "cave_spider"
            | "enderman"
            | "witch"
            | "slime"
            | "magma_cube"
            | "phantom"
            | "pillager"
            | "vindicator"
            | "evoker"
            | "blaze"
            | "wither_skeleton"
            | "piglin_brute"
            | "silverfish"
            | "endermite"
            | "warden"
            | "breeze"
    )
}

fn is_hostile_mob_name(res_name: &str) -> bool {
    matches!(
        res_name,
        "zombie"
            | "husk"
            | "drowned"
            | "zombie_villager"
            | "skeleton"
            | "stray"
            | "bogged"
            | "creeper"
            | "spider"
            | "cave_spider"
            | "enderman"
            | "witch"
            | "slime"
            | "magma_cube"
            | "phantom"
            | "pillager"
            | "vindicator"
            | "evoker"
            | "ravager"
            | "blaze"
            | "wither_skeleton"
            | "piglin_brute"
            | "silverfish"
            | "endermite"
            | "warden"
            | "breeze"
    )
}

fn find_nearest_hostile_mob(
    world: &World,
    from: Vector3<f64>,
    max_dist: f64,
    selector_lc: &str,
) -> Option<Arc<dyn EntityBase>> {
    let max_dsq = max_dist * max_dist;
    let generic = matches!(
        selector_lc,
        "" | "mob" | "mobs" | "monster" | "monsters" | "hostile" | "hostiles" | "enemy" | "enemies" | "nearest"
    );
    let mut best: Option<(f64, Arc<dyn EntityBase>)> = None;
    for ent in world.entities.load().iter() {
        let base = ent.get_entity();
        if base.entity_type == &EntityType::PLAYER || base.entity_type == &EntityType::MANNEQUIN {
            continue;
        }
        let Some(living) = ent.get_living_entity() else {
            continue;
        };
        if !living.is_alive() {
            continue;
        }
        let rname = base.entity_type.resource_name;
        let matches = if generic {
            is_hostile_mob_name(rname)
        } else {
            rname.eq_ignore_ascii_case(selector_lc)
                || rname.contains(selector_lc)
        };
        if !matches {
            continue;
        }
        let dsq = dist_sq(from, base.pos.load());
        if dsq <= max_dsq && best.as_ref().is_none_or(|(b, _)| dsq < *b) {
            best = Some((dsq, ent.clone()));
        }
    }
    best.map(|(_, e)| e)
}

fn find_entity_by_tag(server: &Arc<Server>, tag: &str) -> Option<(Arc<World>, Arc<dyn EntityBase>)> {
    for world in server.worlds.load().iter() {
        let entities = world.entities.load();
        for entity in entities.iter() {
            if entity
                .get_entity()
                .scoreboard_tags
                .lock()
                .is_ok_and(|t| t.contains(tag))
            {
                return Some((world.clone(), entity.clone()));
            }
        }
    }
    None
}

fn find_target_entity(
    server: &Arc<Server>,
    cmd: &NpcCommand,
) -> Option<(Arc<World>, Arc<dyn EntityBase>)> {
    if cmd.id.is_none() && cmd.tag.is_none() && cmd.name.is_none() {
        return None;
    }
    for world in server.worlds.load().iter() {
        let entities = world.entities.load();
        for entity in entities.iter() {
            if entity_matches_target(entity.as_ref(), cmd) {
                return Some((world.clone(), entity.clone()));
            }
        }
    }
    None
}

fn angle_delta_deg(target: f32, current: f32) -> f32 {
    let mut d = (target - current) % 360.0;
    if d > 180.0 {
        d -= 360.0;
    }
    if d < -180.0 {
        d += 360.0;
    }
    d
}

/// Human-like head turn: rotates toward the target at most ~14°/tick (yaw) and
/// ~8°/tick (pitch) instead of snapping instantly to the target angle.
fn broadcast_smooth_rotation(
    world: &World,
    base: &crate::entity::Entity,
    tag: &str,
    target_yaw: f32,
    target_pitch: f32,
) {
    let (yaw, pitch) = if let Ok(mut state) = HOOK_STATE.lock() {
        if let Some(a) = state.agents.get_mut(tag) {
            let dy = angle_delta_deg(target_yaw, a.look_yaw).clamp(-14.0, 14.0);
            let dp = (target_pitch - a.look_pitch).clamp(-8.0, 8.0);
            a.look_yaw = (a.look_yaw + dy).rem_euclid(360.0);
            a.look_pitch = (a.look_pitch + dp).clamp(-90.0, 90.0);
            (a.look_yaw, a.look_pitch)
        } else {
            (target_yaw, target_pitch)
        }
    } else {
        (target_yaw, target_pitch)
    };
    broadcast_rotation(world, base, yaw, pitch);
}

/// Idle NPCs calmly look at the closest nearby player (called at 10 Hz).
fn idle_look_at_nearest_player(server: &Arc<Server>, tag: &str) {
    let Some((world, entity)) = find_entity_by_tag(server, tag) else {
        return;
    };
    let base = entity.get_entity();
    let busy = HOOK_STATE
        .lock()
        .ok()
        .and_then(|s| s.agents.get(tag).map(|a| a.task.is_some()))
        .unwrap_or(true);
    if busy {
        return;
    }
    let cur = base.pos.load();
    let mut best: Option<(f64, Vector3<f64>)> = None;
    for p in server.get_all_players() {
        if p.world().dimension.minecraft_name != world.dimension.minecraft_name {
            continue;
        }
        let ppos = p.living_entity.entity.pos.load();
        let d = horizontal_dist_sq(cur, ppos);
        if d <= 7.0 * 7.0 && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, ppos));
        }
    }
    if let Some((_, ppos)) = best {
        let (yaw, pitch) = compute_look_angles(
            cur,
            Vector3::new(ppos.x, ppos.y + EYE_HEIGHT_APPROX, ppos.z),
        );
        broadcast_smooth_rotation(&world, base, tag, yaw, pitch);
    }
}

fn broadcast_rotation(world: &World, base: &crate::entity::Entity, yaw: f32, pitch: f32) {
    base.set_rotation(yaw, pitch);
    let yaw_p = pack_degrees(yaw);
    let pitch_p = pack_degrees(pitch);
    let head_p = pack_degrees(yaw);
    base.last_sent_yaw.store(yaw_p, Ordering::Relaxed);
    base.last_sent_pitch.store(pitch_p, Ordering::Relaxed);
    base.last_sent_head_yaw.store(head_p, Ordering::Relaxed);
    let id = VarInt(base.entity_id);
    world.send_to_tracking_players(
        base,
        &CUpdateEntityRot::new(id, yaw_p, pitch_p, base.on_ground.load(Ordering::Relaxed)),
    );
    world.send_to_tracking_players(base, &CHeadRot::new(id, head_p));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_turn_takes_shortest_angle_path() {
        assert!((angle_delta_deg(350.0, 10.0) + 20.0).abs() < 1e-4);
        assert!((angle_delta_deg(10.0, 350.0) - 20.0).abs() < 1e-4);
        assert!((angle_delta_deg(180.0, 0.0) - 180.0).abs() < 1e-4);
    }

    #[test]
    fn rejects_non_loopback_bind_addr() {
        assert!(parse_loopback_addr("127.0.0.1:19150").is_ok());
        assert!(parse_loopback_addr("[::1]:19150").is_ok());
        assert!(parse_loopback_addr("0.0.0.0:19150").is_err());
        assert!(parse_loopback_addr("192.168.1.5:19150").is_err());
    }

    #[test]
    fn strips_minecraft_formatting_codes() {
        assert_eq!(
            strip_mc_codes("§d§lChisa · Freedom Guide"),
            "Chisa · Freedom Guide"
        );
    }

    #[test]
    fn normalizes_model_tags() {
        assert_eq!(normalize_model_tag("glb_Sakura").as_deref(), Some("sakura"));
        assert_eq!(normalize_model_tag("chisa").as_deref(), Some("chisa"));
        assert_eq!(normalize_model_tag("bad/id"), None);
        assert_eq!(normalize_model_tag("glb_"), None);
    }

    #[test]
    fn clamps_move_to_steps() {
        let from = Vector3::new(0.0, 65.0, 0.0);
        let to = Vector3::new(10.0, 65.0, 0.0);
        let step = compute_step_position(from, to, Some(0.5));
        assert!((step.x - 0.5).abs() < 1e-6);
        assert!((step.y - 65.0).abs() < 1e-6);
        let direct = compute_step_position(from, to, None);
        assert!((direct.x - 10.0).abs() < 1e-6);
    }

    #[test]
    fn parses_all_relay_commands() {
        let cmds = [
            r#"{"cmd":"subscribe","ack":false}"#,
            r#"{"cmd":"unsubscribe","ack":false}"#,
            r#"{"cmd":"say","tag":"freedom_guide_npc","name":"Chisa","message":"Hi!"}"#,
            r#"{"cmd":"look_at","tag":"freedom_guide_npc","player":"SAYEM","ack":true}"#,
            r#"{"cmd":"follow","tag":"freedom_guide_npc","player":"Ali"}"#,
            r#"{"cmd":"attack","tag":"freedom_guide_npc","player":"BadGuy"}"#,
            r#"{"cmd":"mine_block","tag":"freedom_guide_npc","x":1,"y":64,"z":2}"#,
            r#"{"cmd":"place_block","tag":"freedom_guide_npc","x":1,"y":64,"z":2,"block":"oak_planks"}"#,
            r#"{"cmd":"craft_item","tag":"freedom_guide_npc","item":"wooden_pickaxe"}"#,
            r#"{"cmd":"eat_or_use","tag":"freedom_guide_npc","item":"bread"}"#,
            r#"{"cmd":"build_blueprint","tag":"freedom_guide_npc","origin":{"x":3,"y":65,"z":43,"dim":0},"blueprint":{"kind":"house","size":[5,4,5],"materials":{"oak_planks":60}}}"#,
            r#"{"cmd":"respawn","tag":"freedom_guide_npc","name":"Chisa","model_tag":"glb_chisa","x":3.5,"y":65.0,"z":43.5,"dim":0,"invulnerable":false,"movable":true}"#,
        ];
        for raw in cmds {
            let parsed: NpcCommand = serde_json::from_str(raw).unwrap();
            assert!(!parsed.cmd.is_empty());
        }
    }

    #[test]
    fn outbound_udp_events_match_relay_schema() {
        let hurt = build_on_hurt_event(
            "freedom_guide_npc",
            &["freedom_guide_npc".into(), "glb_chisa".into()],
            "Chisa",
            "Ali",
            "diamond_sword",
            7.0,
            13.0,
            "north",
            "iron_sword",
            "empty",
            true,
        );
        assert_eq!(hurt["type"], "ON_HURT");
        assert_eq!(hurt["event"], "ON_HURT");
        assert_eq!(hurt["attacker"], "Ali");
        assert_eq!(hurt["weapon"], "diamond_sword");
        assert_eq!(hurt["damage"], 7.0);
        assert_eq!(hurt["remaining_hp"], 13.0);
        assert_eq!(hurt["direction"], "north");
        assert_eq!(hurt["mainhand"], "iron_sword");
        assert_eq!(hurt["can_fight_back"], true);

        let pos = build_on_pos_event(
            "freedom_guide_npc",
            &["freedom_guide_npc".into()],
            "Chisa",
            Vector3::new(3.5, 65.0, 43.5),
            90.0,
            0,
        );
        assert_eq!(pos["event"], "ON_POS");
        assert_eq!(pos["x"], 3.5);
        assert_eq!(pos["dim"], 0);

        let interact = build_on_player_interact_event(
            "freedom_guide_npc",
            &["freedom_guide_npc".into()],
            "Chisa",
            "Ali",
            "bread",
            3,
            1.8,
        );
        assert_eq!(interact["event"], "ON_PLAYER_INTERACT");
        assert_eq!(interact["hand_item"], "bread");
        assert_eq!(interact["item_count"], 3);

        let contact = build_on_hand_contact_event(
            "freedom_guide_npc",
            &["freedom_guide_npc".into()],
            "Chisa",
            "touch_block",
            "oak_log",
            "wooden_axe",
            "ok",
        );
        assert_eq!(contact["event"], "ON_HAND_CONTACT");
        assert_eq!(contact["kind"], "touch_block");
        assert_eq!(normalize_gesture("wave"), Some("wave"));
        assert_eq!(normalize_gesture("hands_up"), Some("surrender"));
        assert_eq!(normalize_gesture("bow"), Some("bow"));
        assert_eq!(normalize_gesture("cheer"), Some("cheer"));
        assert_eq!(normalize_gesture("think"), Some("think"));
        assert_eq!(normalize_gesture("bogus"), None);

        let chat = build_on_chat_event(
            "freedom_guide_npc",
            "chisa",
            "Chisa",
            "Ali",
            "hello Chisa",
            Vector3::new(1.5, 65.0, 40.5),
        );
        assert_eq!(chat["type"], "ON_CHAT");
        assert_eq!(chat["player"], "Ali");
        assert_eq!(chat["message"], "hello Chisa");
        assert_eq!(chat["x"], 1.5);

        let death = build_on_death_event(
            "freedom_guide_npc",
            &["freedom_guide_npc".into()],
            "Chisa",
        );
        assert_eq!(death["type"], "ON_DEATH");
        assert_eq!(death["tag"], "freedom_guide_npc");
    }

    #[test]
    fn udp_loopback_roundtrip_event_delivery() {
        let listener = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let sender = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        listener.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let ev = build_on_chat_event(
            "freedom_guide_npc",
            "chisa",
            "Chisa",
            "TestUser",
            "hi chisa",
            Vector3::new(3.5, 65.0, 43.5),
        );
        let bytes = serde_json::to_vec(&ev).unwrap();
        sender.send_to(&bytes, listener.local_addr().unwrap()).unwrap();
        let mut buf = [0u8; 2048];
        let (len, _) = listener.recv_from(&mut buf).unwrap();
        let decoded: Value = serde_json::from_slice(&buf[..len]).unwrap();
        assert_eq!(decoded["type"], "ON_CHAT");
        assert_eq!(decoded["tag"], "freedom_guide_npc");
        assert_eq!(decoded["player"], "TestUser");
    }

    #[test]
    fn anti_clip_rejects_solid_wall_and_slides_or_stops() {
        let from = Vector3::new(0.5, 65.0, 0.5);
        let into_wall = Vector3::new(1.5, 65.0, 0.5);
        // Solid wall at x == 1 spanning all z and y=65..67.
        let blocked = resolve_safe_step_with(
            from,
            into_wall,
            0.5,
            |bx, by, _| bx == 1 && (65..=67).contains(&by),
            |_, by, _| by == 64,
        );
        assert!(blocked.is_none(), "must refuse to clip into full solid wall");

        // Diagonal move into wall at x==1 should slide cleanly along Z.
        let diag = Vector3::new(1.5, 65.0, 1.5);
        let slid = resolve_safe_step_with(
            from,
            diag,
            0.5,
            |bx, by, _| bx == 1 && (65..=67).contains(&by),
            |_, by, _| by == 64,
        )
        .expect("should slide along open Z axis");
        assert!((slid.x - 0.5).abs() < 1e-6);
        assert!(slid.z > 0.5);
    }

    #[test]
    fn anti_clip_steps_up_one_block_before_horizontal_move() {
        let from = Vector3::new(0.5, 65.0, 0.5);
        let target = Vector3::new(1.5, 65.0, 0.5);
        // Step block at (1, 65, 0); floor at y=64 for x<=0, y=65 for x>=1.
        let stepped = resolve_safe_step_with(
            from,
            target,
            0.5,
            |bx, by, _| bx == 1 && by == 65,
            |bx, by, _| (bx <= 0 && by == 64) || (bx >= 1 && by == 65),
        )
        .expect("should step up cleanly onto 1-block ledge");
        assert!((stepped.y - 66.0).abs() < 1e-6);
        assert!(stepped.x > 0.5);
    }

    #[test]
    fn manual_respawn_cancels_pending_fallback_and_debounces() {
        // Fix B regression: relay respawn must clear the queued fallback and
        // a second claim inside 2s must be refused (no double flicker).
        let mut state = HookRuntime::default();
        state.pending_respawns.push(PendingRespawn {
            tag: "freedom_guide_npc".to_owned(),
            due_at: Instant::now(),
        });
        let now = Instant::now();
        assert!(try_claim_respawn(&mut state, "freedom_guide_npc", now));
        assert!(state.pending_respawns.is_empty());
        assert!(!try_claim_respawn(&mut state, "freedom_guide_npc", now));
        assert!(try_claim_respawn(
            &mut state,
            "freedom_guide_npc",
            now + Duration::from_secs(3)
        ));
        // Other tags are unaffected by the debounce.
        assert!(try_claim_respawn(&mut state, "other_tag", now));
    }

    #[test]
    fn gift_rules_consume_once_and_route_offhand() {
        assert!(is_offhand_item("shield"));
        assert!(is_offhand_item("totem_of_undying"));
        assert!(is_offhand_item("torch"));
        assert!(!is_offhand_item("diamond_sword"));
        // Tool give consumes exactly 1; stackable gift consumes requested.
        assert_eq!(gift_take_count("diamond_sword", 64, 1), 1);
        assert_eq!(gift_take_count("bread", 3, 16), 3);
        assert_eq!(gift_take_count("bread", 64, 16), 16);
        assert_eq!(gift_take_count("bread", 1, 0), 0);
    }

    #[test]
    fn tool_tiers_speed_mining_and_equipped_weapon_drives_damage() {
        assert_eq!(mine_ticks_required(ToolTier::Hand), 10);
        assert!(mine_ticks_required(ToolTier::Iron) < mine_ticks_required(ToolTier::Wood));
        assert_eq!(mine_ticks_required(ToolTier::Netherite), 1);
        assert_eq!(tool_kind_for_block("oak_log"), ToolKind::Axe);
        assert_eq!(tool_kind_for_block("dirt"), ToolKind::Shovel);
        assert_eq!(tool_kind_for_block("iron_ore"), ToolKind::Pickaxe);

        let mut agent = AgentState::new("Chisa".to_owned());
        agent.inv.add("diamond_sword", 1);
        agent.mainhand = Some(HandItemState {
            item: "diamond_sword".to_owned(),
            count: 1,
        });
        let (dmg, name) = equipped_weapon_damage(&agent);
        assert_eq!(dmg, 7.0);
        assert_eq!(name, "diamond_sword");
        // Bare hand falls back to the bag's best weapon.
        agent.mainhand = None;
        let (dmg, name) = equipped_weapon_damage(&agent);
        assert_eq!(dmg, 7.0);
        assert_eq!(name, "diamond_sword");
    }

    #[test]
    fn choose_instinct_prioritizes_survival_and_protects_spawn() {
        // Low HP with food -> Eat first.
        assert_eq!(
            choose_instinct(0.5, false, false, 0, 0, 0, 0, 2, ToolTier::Hand, true, false, 0),
            InstinctChoice::Eat
        );
        // No cooked food but raw meat + fuel -> Cook.
        assert_eq!(
            choose_instinct(1.0, true, true, 0, 0, 0, 0, 0, ToolTier::Hand, false, false, 0),
            InstinctChoice::CookFood
        );
        // Missing pickaxe with planks + sticks -> Craft pickaxe.
        assert_eq!(
            choose_instinct(1.0, false, false, 0, 3, 2, 0, 4, ToolTier::Hand, false, false, 0),
            InstinctChoice::CraftWoodenPickaxe
        );
        // Inside spawn plaza -> NEVER auto-chop or auto-mine.
        assert_ne!(
            choose_instinct(1.0, false, false, 0, 0, 0, 0, 0, ToolTier::Wood, false, false, 1),
            InstinctChoice::ChopTree
        );
        assert_ne!(
            choose_instinct(1.0, false, false, 0, 0, 0, 0, 0, ToolTier::Wood, false, false, 4),
            InstinctChoice::MineStone
        );
        // Outside spawn with low wood -> ChopTree.
        assert_eq!(
            choose_instinct(1.0, false, false, 1, 0, 0, 0, 5, ToolTier::Wood, false, true, 2),
            InstinctChoice::ChopTree
        );
    }
}
