//! Zero-idle-CPU localhost-only UDP NPC control hook (`127.0.0.1:19150`).
//!
//! External local helpers (e.g. `pumpkin-voice-relay` AI NPC `Chisa`) send single
//! compact UTF-8 JSON datagrams to animate or re-tag existing mannequins/NPCs
//! without any server-side AI tick loop or pathfinding overhead.
//!
//! Environment override: `PUMPKIN_NPC_HOOK_ADDR` (must be loopback; set `"off"` to disable).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use pumpkin_data::data_component_impl::ProfileProperty;
use pumpkin_data::entity::EntityPose;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{Animation, CEntityAnimation, CHeadRot, CUpdateEntityRot};
use pumpkin_util::math::pack_degrees;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::wrap_degrees;
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tracing::{info, warn};
use uuid::Uuid;

use crate::entity::EntityBase;
use crate::entity::decoration::mannequin::MannequinEntity;
use crate::pocket::POCKET;
use crate::pocket::model3d::is_valid_model_id;
use crate::server::Server;
use crate::world::World;

pub const DEFAULT_NPC_HOOK_ADDR: &str = "127.0.0.1:19150";
const MAX_DATAGRAM_BYTES: usize = 2048;
const MAX_MOVE_STEP: f64 = 32.0;
const EYE_HEIGHT_APPROX: f64 = 1.62;

#[derive(Debug, Deserialize)]
pub struct NpcCommand {
    pub cmd: String,
    #[serde(default)]
    pub id: Option<serde_json::Value>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default)]
    pub z: Option<f64>,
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
}

/// Resolves the configured bind address. Returns `Ok(None)` when explicitly disabled.
fn resolve_bind_addr() -> Result<Option<SocketAddr>, String> {
    let raw = std::env::var("PUMPKIN_NPC_HOOK_ADDR")
        .unwrap_or_else(|_| DEFAULT_NPC_HOOK_ADDR.to_string());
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
        return Err(format!(
            "refusing non-loopback PUMPKIN_NPC_HOOK_ADDR '{addr}'"
        ));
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
        let ack = handle_command(&server, &cmd);
        if cmd.ack
            && let Ok(bytes) = serde_json::to_vec(&ack)
        {
            let _ = socket.send_to(&bytes, peer).await;
        }
    }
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

fn compute_look_angles(from: Vector3<f64>, target: Vector3<f64>) -> (f32, f32) {
    let dx = target.x - from.x;
    let dy = target.y - (from.y + EYE_HEIGHT_APPROX);
    let dz = target.z - from.z;
    let horiz = dx.hypot(dz);
    let yaw = wrap_degrees((dz.atan2(dx) as f32).to_degrees() - 90.0);
    let pitch = wrap_degrees((-dy.atan2(horiz) as f32).to_degrees()).clamp(-90.0, 90.0);
    (yaw, pitch)
}

fn compute_step_position(
    from: Vector3<f64>,
    to: Vector3<f64>,
    speed: Option<f64>,
) -> Vector3<f64> {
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

fn handle_command(server: &Arc<Server>, cmd: &NpcCommand) -> NpcAck {
    let cmd_name = cmd.cmd.trim().to_ascii_lowercase();
    let Some((world, entity)) = find_target_entity(server, cmd) else {
        return NpcAck {
            ok: false,
            cmd: cmd_name,
            entity_uuid: None,
            error: Some("target entity not found".to_owned()),
        };
    };
    let base = entity.get_entity();
    let uuid_str = base.entity_uuid.to_string();

    let res = match cmd_name.as_str() {
        "look_at" => {
            let target_pos = if let Some(ref puuid) = cmd.player_uuid
                && let Ok(uuid) = Uuid::parse_str(puuid.trim())
                && let Some(p) = server.get_player_by_uuid(uuid)
            {
                let mut pos = p.living_entity.entity.pos.load();
                pos.y += EYE_HEIGHT_APPROX;
                Some(pos)
            } else if let Some(ref pname) = cmd.player
                && let Some(p) = server.get_player_by_name(pname.trim())
            {
                let mut pos = p.living_entity.entity.pos.load();
                pos.y += EYE_HEIGHT_APPROX;
                Some(pos)
            } else if let (Some(x), Some(y), Some(z)) = (cmd.x, cmd.y, cmd.z)
                && x.is_finite()
                && y.is_finite()
                && z.is_finite()
            {
                Some(Vector3::new(x, y, z))
            } else {
                None
            };
            if let Some(target) = target_pos {
                let (yaw, pitch) = compute_look_angles(base.pos.load(), target);
                broadcast_rotation(&world, base, yaw, pitch);
                Ok(())
            } else {
                Err("missing valid player/player_uuid or finite x,y,z")
            }
        }
        "move_to" => {
            if let (Some(x), Some(y), Some(z)) = (cmd.x, cmd.y, cmd.z)
                && x.is_finite()
                && y.is_finite()
                && z.is_finite()
            {
                let from = base.pos.load();
                let next = compute_step_position(from, Vector3::new(x, y, z), cmd.speed);
                let (yaw, _) = compute_look_angles(from, Vector3::new(x, from.y + EYE_HEIGHT_APPROX, z));
                entity.teleport(next, Some(yaw), Some(0.0), world.clone());
                broadcast_rotation(&world, base, yaw, 0.0);
                Ok(())
            } else {
                Err("missing finite x,y,z")
            }
        }
        "teleport" => {
            if let (Some(x), Some(y), Some(z)) = (cmd.x, cmd.y, cmd.z)
                && x.is_finite()
                && y.is_finite()
                && z.is_finite()
            {
                let yaw = cmd.yaw.filter(|v| v.is_finite());
                let pitch = cmd.pitch.filter(|v| v.is_finite()).map(|v| v.clamp(-90.0, 90.0));
                entity.teleport(Vector3::new(x, y, z), yaw, pitch, world.clone());
                if yaw.is_some() || pitch.is_some() {
                    let y = yaw.unwrap_or_else(|| base.yaw.load());
                    let p = pitch.unwrap_or_else(|| base.pitch.load());
                    broadcast_rotation(&world, base, y, p);
                }
                Ok(())
            } else {
                Err("missing finite x,y,z")
            }
        }
        "swing_hand" => {
            let anim = match cmd.hand.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
                Some("off" | "offhand" | "off_hand" | "left") => Animation::SwingOffhand,
                _ => Animation::SwingMainArm,
            };
            world.send_to_tracking_players(base, &CEntityAnimation::new(VarInt(base.entity_id), anim));
            Ok(())
        }
        "set_pose" => {
            if let Some(pose_str) = cmd.pose.as_deref()
                && let Some(pose) = parse_pose(pose_str)
            {
                base.set_pose(pose);
                Ok(())
            } else {
                Err("invalid or missing pose")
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
                    let skin_override = POCKET.models.fallback_skin(&model_id).or_else(|| {
                        POCKET
                            .models
                            .fallback_username(&model_id)
                            .and_then(|u| POCKET.skins.get(&u))
                    });
                    if let Some(ov) = skin_override {
                        let mut profile = mannequin.get_profile();
                        profile.properties.retain(|p| p.name != "textures");
                        profile.properties.push(ProfileProperty {
                            name: "textures".to_owned(),
                            value: ov.value,
                            signature: ov.signature,
                        });
                        mannequin.set_profile(profile);
                    }
                }
                POCKET.models.publish_npc_tags_now(server);
                Ok(())
            } else {
                Err("invalid model_tag")
            }
        }
        _ => Err("unknown cmd"),
    };

    match res {
        Ok(()) => NpcAck {
            ok: true,
            cmd: cmd_name,
            entity_uuid: Some(uuid_str),
            error: None,
        },
        Err(msg) => NpcAck {
            ok: false,
            cmd: cmd_name,
            entity_uuid: Some(uuid_str),
            error: Some(msg.to_owned()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn parses_npc_commands() {
        let json = r#"{"cmd":"look_at","tag":"freedom_guide_npc","player":"SAYEM","ack":true}"#;
        let cmd: NpcCommand = serde_json::from_str(json).unwrap();
        assert_eq!(cmd.cmd, "look_at");
        assert_eq!(cmd.tag.as_deref(), Some("freedom_guide_npc"));
        assert_eq!(cmd.player.as_deref(), Some("SAYEM"));
        assert!(cmd.ack);
    }
}
