pub mod auth;
pub mod dto;
pub mod handlers;
pub mod hub;
pub mod rpc;

use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use futures::{SinkExt, StreamExt};
use pumpkin_config::networking::management::ManagementServerConfig;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use serde_json::Value;
use tokio::net::TcpListener;
use tracing::{debug, error, info, warn};

use crate::server::Server;

use self::{
    auth::SecurityCheckResult,
    dto::{PlayerDto, ServerState, VersionDto},
    rpc::{RpcError, RpcRequest, RpcResponse},
};

pub struct ManagementServer;

#[derive(Clone)]
struct AppState {
    server: Arc<Server>,
    secret: String,
    allowed_origins: Arc<HashSet<String>>,
}

impl ManagementServer {
    pub async fn run(config: &ManagementServerConfig, server: Arc<Server>) {
        if !config.enabled {
            return;
        }

        let address = config.address;
        let listener = match TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(e) => {
                error!("Failed to bind management server on {address}: {e}");
                return;
            }
        };

        info!("Management server is listening on {address}");

        let allowed_origins: HashSet<String> = config
            .allowed_origins
            .iter()
            .flat_map(|s| s.split(',').map(|p| p.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();

        let state = AppState {
            server: server.clone(),
            secret: config.secret.clone(),
            allowed_origins: Arc::new(allowed_origins),
        };

        // Spawn status heartbeat task
        let heartbeat_server = server.clone();
        tokio::spawn(async move {
            run_heartbeat_loop(heartbeat_server).await;
        });

        // Spawn PumpkinPocket live event runtime & player Y sampler loop
        let pocket_server = server.clone();
        tokio::spawn(async move {
            run_pocket_runtime_loop(pocket_server).await;
        });

        // Spawn dedicated 500ms cross-play Locator Bar loop (Java CWaypoint + Bedrock CLocatorBar 341 / CPlayerLocation 326)
        let locator_server = server.clone();
        tokio::spawn(async move {
            run_locator_bar_loop(locator_server).await;
        });

        let app = Router::new()
            .route("/", get(ws_handler))
            .route("/health", get(|| async { r#"{"ok":true,"service":"pumpkin-pocket-agent"}"# }))
            .route("/rpc", axum::routing::post(http_rpc_handler))
            .with_state(state);

        if let Err(e) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(server.stop_token.clone().cancelled_owned())
        .await
        {
            error!("Management server error: {e}");
        }
    }
}

async fn http_rpc_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    match auth::check_auth(&headers, &state.secret, &state.allowed_origins) {
        SecurityCheckResult::Denied(reason) => {
            let err = format!(r#"{{"error":"Unauthorized","message":"{reason}"}}"#);
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(err))
                .unwrap_or_else(|_| StatusCode::UNAUTHORIZED.into_response());
        }
        SecurityCheckResult::Allowed { .. } => {}
    }
    let req: RpcRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            let resp = RpcResponse::error(
                Value::Null,
                RpcError::parse_error(Some(e.to_string())),
            );
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_string(&resp).unwrap_or_default()))
                .unwrap_or_else(|_| StatusCode::BAD_REQUEST.into_response());
        }
    };
    let resp = handlers::dispatch(req, &state.server).await;
    let payload = resp
        .map(|r| serde_json::to_string(&r).unwrap_or_default())
        .unwrap_or_else(|| r#"{"ok":true}"#.to_string());
    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload))
        .unwrap_or_else(|_| StatusCode::OK.into_response())
}

async fn run_pocket_runtime_loop(server: Arc<Server>) {
    let mut night_triggered_day: i64 = -1;
    let mut tracked_event_bossbars: HashSet<String> = HashSet::new();
    let mut last_deep_culling: Option<bool> = None;
    loop {
        tokio::select! {
            () = server.stop_token.cancelled() => break,
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        let players = server.get_all_players();
        if let Some(min_y) = players
            .iter()
            .map(|p| p.living_entity.entity.pos.load().y as i32)
            .min()
        {
            crate::pocket::POCKET.set_lowest_player_y(min_y);
        } else {
            crate::pocket::POCKET.set_lowest_player_y(64);
        }

        let pcfg = crate::pocket::POCKET.cfg();

        // When the last surface player goes underground, deep-section culling stops.
        // Chunks already sent with culled sections would stay fake stone, so resend the
        // watched chunks once with fresh encoding.
        let deep_culling_active = players.iter().all(|p| {
            p.living_entity.entity.pos.load().y
                >= f64::from(pcfg.anti_xray_player_surface_y)
        });
        if last_deep_culling == Some(true)
            && !deep_culling_active
            && pcfg.anti_xray_enabled
        {
            for player in &players {
                let world = player.world();
                world.encoded_chunk_cache.clear();
                player.chunk_send_epoch.fetch_add(1, Ordering::Relaxed);
                let watched: Vec<_> = player
                    .watched_section
                    .load()
                    .all_chunks_within()
                    .collect();
                let mut sender = player
                    .chunk_sender
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for &pos in &watched {
                    sender.unload_chunk(&player.client, pos);
                }
                for &pos in &watched {
                    sender.enqueue_chunk(pos);
                }
            }
        }
        last_deep_culling = Some(deep_culling_active);

        // Enforce Master Custom Events toggle: OFF stops active events and clears bossbars.
        if !pcfg.events_enabled {
            let stopped = crate::pocket::POCKET.events.stop_all_events();
            for id in stopped {
                tracked_event_bossbars.insert(id);
            }
            if !tracked_event_bossbars.is_empty() {
                let ids: Vec<String> = tracked_event_bossbars.drain().collect();
                let mut bossbars = server
                    .bossbars
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for id in ids {
                    let ns = format!("pocket:{id}");
                    let _ = bossbars.remove_bossbar(&server, ns);
                }
            }
        } else {
            // Trigger `trigger == "night"` events ONLY when global auto-trigger AND per-event auto_start are true.
            if pcfg.events_auto_trigger && !players.is_empty() {
                let overworld = server.find_respawn_dimension();
                let raw_time = overworld.get_time_of_day();
                let day_num = raw_time.div_euclid(24_000);
                let tod = raw_time.rem_euclid(24_000);
                if (13_000..=13_500).contains(&tod) && day_num != night_triggered_day {
                    night_triggered_day = day_num;
                    for def in crate::pocket::POCKET.events.list_definitions() {
                        if def.trigger == "night"
                            && def.auto_start
                            && let Ok(started) = crate::pocket::POCKET.events.start_event(&def.id)
                        {
                            tracked_event_bossbars.insert(def.id.clone());
                            if let Some(msg) = started.announcement {
                                let tc = pumpkin_util::text::TextComponent::text(msg);
                                for p in &players {
                                    p.send_system_message(&tc);
                                }
                            }
                        }
                    }
                }
            }

            let expired = crate::pocket::POCKET.events.expire_finished();
            for id in expired {
                tracked_event_bossbars.remove(&id);
                let mut bossbars = server
                    .bossbars
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let _ = bossbars.remove_bossbar(&server, format!("pocket:{id}"));
                drop(bossbars);
                let msg = pumpkin_util::text::TextComponent::text(format!(
                    "§6Event ended: {id}"
                ));
                for p in &players {
                    p.send_system_message(&msg);
                }
            }

            let waves = crate::pocket::POCKET.events.drain_pending_waves();
            if !waves.is_empty() && !players.is_empty() {
                let dispatcher = server.command_dispatcher.load();
                let source = crate::command::CommandSender::Console.into_source(&server);
                for wave in waves {
                    for p in &players {
                        let world = p.world();
                        let pos = p.living_entity.entity.pos.load();
                        for _ in 0..wave.count.min(20) {
                            let Some((sx, sy, sz)) = find_safe_wave_spawn(
                                &world,
                                pos.x,
                                pos.y,
                                pos.z,
                                wave.spawn_radius,
                            ) else {
                                continue;
                            };
                            let mut nbt_parts: Vec<String> = Vec::new();
                            if let Some(ref cname) = wave.custom_name {
                                let safe = cname.replace('"', "");
                                nbt_parts.push(format!("CustomName:'\"{safe}\"',CustomNameVisible:1b"));
                            }
                            if let Some(hp) = wave.health {
                                nbt_parts.push(format!("Health:{hp:.1}f"));
                            }
                            let nbt = if nbt_parts.is_empty() {
                                String::new()
                            } else {
                                format!(" {{{}}}", nbt_parts.join(","))
                            };
                            let cmd = format!(
                                "summon {} {:.1} {:.1} {:.1}{}",
                                wave.entity, sx, sy, sz, nbt
                            );
                            dispatcher.handle_command(&source, &cmd);
                        }
                    }
                }
            }
        }

        // Agent Studio (Rhai) scheduled timers
        crate::pocket::features::dispatch_timers(&server);

        // Send online player positions to the local voice relay for 3D proximity
        crate::pocket::voice::push_positions(&server);
    }
}

fn find_safe_wave_spawn(
    world: &crate::world::World,
    base_x: f64,
    base_y: f64,
    base_z: f64,
    radius: f64,
) -> Option<(f64, f64, f64)> {
    use pumpkin_data::block_properties::blocks_movement;
    use pumpkin_util::math::position::BlockPos;
    let min_y = world.dimension.min_y;
    let max_y = world.get_top_y();
    let r = radius.clamp(2.0, 48.0);
    for _ in 0..12 {
        let ox: f64 = rand::random_range(-r..=r);
        let oz: f64 = rand::random_range(-r..=r);
        let bx = (base_x + ox).floor() as i32;
        let bz = (base_z + oz).floor() as i32;
        let by = (base_y.floor() as i32).clamp(min_y + 1, max_y - 3);
        for dy in [0, 1, -1, 2, -2, 3, -3, 4, -4, 5, -5] {
            let cy = by + dy;
            if cy <= min_y || cy + 1 >= max_y {
                continue;
            }
            let Some(ground) = world.get_block_state_id_if_loaded(&BlockPos::new(bx, cy - 1, bz)) else {
                break;
            };
            let Some(feet) = world.get_block_state_id_if_loaded(&BlockPos::new(bx, cy, bz)) else {
                break;
            };
            let Some(head) = world.get_block_state_id_if_loaded(&BlockPos::new(bx, cy + 1, bz)) else {
                break;
            };
            let gstate = pumpkin_data::BlockState::from_id(ground);
            let gblock = pumpkin_data::Block::from_state_id(ground);
            let fstate = pumpkin_data::BlockState::from_id(feet);
            let fblock = pumpkin_data::Block::from_state_id(feet);
            let hstate = pumpkin_data::BlockState::from_id(head);
            let hblock = pumpkin_data::Block::from_state_id(head);
            if gstate.is_solid_render()
                && !matches!(gblock.name, "lava" | "water" | "fire" | "magma_block" | "cactus")
                && !blocks_movement(fstate, fblock.id)
                && !blocks_movement(hstate, hblock.id)
                && !matches!(fblock.name, "lava" | "fire")
            {
                return Some((f64::from(bx) + 0.5, f64::from(cy), f64::from(bz) + 0.5));
            }
        }
    }
    None
}

#[derive(Clone, Copy, Debug)]
struct LocatorEntry {
    target_uuid: uuid::Uuid,
    last_pos: Option<[i32; 3]>,
    tracked: bool,
    entity_attached: bool,
    sent_player_location: bool,
}

fn waypoint_color_for_uuid(id: uuid::Uuid) -> i32 {
    let b = id.as_bytes();
    let r = 0x55 | b[0];
    let g = 0x55 | b[5];
    let bl = 0x55 | b[10];
    i32::from_be_bytes([0, r, g, bl])
}

fn waypoint_color_argb_for_uuid(id: uuid::Uuid) -> i32 {
    let b = id.as_bytes();
    let r = 0x55 | b[0];
    let g = 0x55 | b[5];
    let bl = 0x55 | b[10];
    i32::from_be_bytes([0xFF, r, g, bl])
}

fn bedrock_dim_id(dim_name: &str) -> i32 {
    match dim_name {
        "minecraft:the_nether" => 1,
        "minecraft:the_end" => 2,
        _ => 0,
    }
}

fn bedrock_waypoint_style(
    distance: f32,
) -> (&'static str, pumpkin_util::math::vector2::Vector2<f32>) {
    use pumpkin_util::math::vector2::Vector2;
    const NEAR: f32 = 128.0;
    const FAR: f32 = 332.0;
    const TEXTURES: [&str; 4] = [
        "textures/ui/locator_bar_dot_0",
        "textures/ui/locator_bar_dot_1",
        "textures/ui/locator_bar_dot_2",
        "textures/ui/locator_bar_dot_3",
    ];
    if distance < NEAR {
        (TEXTURES[0], Vector2::new(1.0, 1.0))
    } else if distance >= FAR {
        (TEXTURES[3], Vector2::new(0.2, 0.2))
    } else {
        let alpha = (distance - NEAR) / (FAR - NEAR);
        let idx = (1 + (alpha * 2.0).floor() as usize).clamp(1, 3);
        let size = if idx <= 1 {
            Vector2::new(1.0, 1.0)
        } else {
            Vector2::new(0.6, 0.6)
        };
        (TEXTURES[idx], size)
    }
}

async fn run_locator_bar_loop(server: Arc<Server>) {
    let mut last_state: std::collections::HashMap<(i32, i32), LocatorEntry> =
        std::collections::HashMap::new();
    loop {
        tokio::select! {
            () = server.stop_token.cancelled() => break,
            () = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
        let players = server.get_all_players();
        if players.is_empty() && last_state.is_empty() {
            continue;
        }
        update_locator_bar(&server, &players, &mut last_state).await;
    }
}

async fn update_locator_bar(
    server: &Server,
    players: &[Arc<crate::entity::player::Player>],
    last_state: &mut std::collections::HashMap<(i32, i32), LocatorEntry>,
) {
    use crate::net::ClientPlatform;
    use pumpkin_data::effect::StatusEffect;
    use pumpkin_protocol::bedrock::client::{CLocatorBar, CPlayerLocation};
    use pumpkin_protocol::java::client::play::{CWaypoint, WaypointIcon};
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_util::math::vector3::Vector3;
    use pumpkin_util::version::JavaMinecraftVersion;

    let locator_enabled = server.level_info.load().game_rules.locator_bar;
    let player_map: std::collections::HashMap<i32, &Arc<crate::entity::player::Player>> =
        players.iter().map(|p| (p.entity_id(), p)).collect();

    // Ghost-dot cleanup: send explicit remove/hide packets to still-online viewers when targets disconnect,
    // or clear state when a Bedrock viewer transitions dimensions (`bedrock_spawned == false`).
    let stale_keys: Vec<(i32, i32)> = last_state
        .keys()
        .copied()
        .filter(|(viewer_eid, target_eid)| {
            let Some(viewer) = player_map.get(viewer_eid) else {
                return true;
            };
            if matches!(viewer.client.as_ref(), ClientPlatform::Bedrock(_))
                && !viewer.bedrock_spawned.load(Ordering::Relaxed)
            {
                return true;
            }
            !player_map.contains_key(target_eid)
        })
        .collect();

    for key in stale_keys {
        if let Some(entry) = last_state.remove(&key)
            && entry.tracked
            && let Some(viewer) = player_map.get(&key.0)
        {
            match viewer.client.as_ref() {
                ClientPlatform::Java(java_client) => {
                    if java_client.version.load() >= JavaMinecraftVersion::V_1_21_6 {
                        viewer.try_send_client_packet(&CWaypoint::remove(entry.target_uuid));
                    }
                }
                ClientPlatform::Bedrock(bedrock_client) => {
                    if viewer.bedrock_spawned.load(Ordering::Relaxed) {
                        bedrock_client
                            .enqueue_client_packet(&CLocatorBar::remove(entry.target_uuid))
                            .await;
                        if entry.sent_player_location {
                            bedrock_client
                                .enqueue_client_packet(&CPlayerLocation::hide(i64::from(key.1)))
                                .await;
                        }
                    }
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }
    }

    let bedrock_sim_dist_blocks =
        f64::from(server.advanced_config.networking.bedrock.simulation_distance.get()) * 16.0;

    for viewer in players {
        let viewer_eid = viewer.entity_id();
        let viewer_dim = viewer.world().dimension.minecraft_name;
        let viewer_pos = viewer.living_entity.entity.pos.load();

        for target in players {
            let target_eid = target.entity_id();
            if target_eid == viewer_eid {
                continue;
            }
            let target_id = target.gameprofile.id;
            let same_dim = target.world().dimension.minecraft_name == viewer_dim;
            let hidden = !locator_enabled
                || !same_dim
                || target.living_entity.entity.is_sneaking()
                || target.living_entity.has_effect(&StatusEffect::INVISIBILITY)
                || {
                    let head = target.inventory().get_slot(39);
                    let name = head.item.registry_key;
                    name.ends_with("_head")
                        || name.ends_with("_skull")
                        || name == "carved_pumpkin"
                };

            match viewer.client.as_ref() {
                ClientPlatform::Bedrock(bedrock_client) => {
                    if !viewer.bedrock_spawned.load(Ordering::Relaxed) {
                        continue;
                    }
                    let entity_id = i64::from(target_eid);
                    let prev = last_state.get(&(viewer_eid, target_eid)).copied();

                    if hidden {
                        if let Some(mut entry) = prev
                            && entry.tracked
                        {
                            bedrock_client
                                .enqueue_client_packet(&CLocatorBar::remove(target_id))
                                .await;
                            if entry.sent_player_location {
                                bedrock_client
                                    .enqueue_client_packet(&CPlayerLocation::hide(entity_id))
                                    .await;
                            }
                            entry.tracked = false;
                            entry.last_pos = None;
                            entry.entity_attached = false;
                            entry.sent_player_location = false;
                            last_state.insert((viewer_eid, target_eid), entry);
                        }
                    } else {
                        let p = target.living_entity.entity.pos.load();
                        let quant = [p.x.round() as i32, p.y.round() as i32, p.z.round() as i32];
                        let dx = p.x - viewer_pos.x;
                        let dy = p.y - viewer_pos.y;
                        let dz = p.z - viewer_pos.z;
                        let horiz_dist = dx.hypot(dz);
                        let dist_3d = (dx * dx + dy * dy + dz * dz).sqrt() as f32;
                        let inside_sim = horiz_dist <= bedrock_sim_dist_blocks;
                        let pos_f32 = Vector3::new(p.x as f32, p.y as f32, p.z as f32);
                        let dim_id = bedrock_dim_id(viewer_dim);
                        let (tex_path, icon_size) = bedrock_waypoint_style(dist_3d);

                        let was_tracked = prev.is_some_and(|e| e.tracked);
                        let was_attached = prev.is_some_and(|e| e.entity_attached);
                        let mut sent_ploc = prev.is_some_and(|e| e.sent_player_location);

                        if !was_tracked || was_attached != inside_sim {
                            if was_tracked {
                                bedrock_client
                                    .enqueue_client_packet(&CLocatorBar::remove(target_id))
                                    .await;
                            }
                            bedrock_client
                                .enqueue_client_packet(&CLocatorBar::add(
                                    target_id,
                                    pos_f32,
                                    dim_id,
                                    tex_path.to_string(),
                                    icon_size,
                                    waypoint_color_argb_for_uuid(target_id),
                                    if inside_sim { Some(entity_id) } else { None },
                                ))
                                .await;

                            if !inside_sim {
                                bedrock_client
                                    .enqueue_client_packet(&CPlayerLocation::coordinates(
                                        entity_id, pos_f32,
                                    ))
                                    .await;
                                sent_ploc = true;
                            } else if sent_ploc {
                                bedrock_client
                                    .enqueue_client_packet(&CPlayerLocation::hide(entity_id))
                                    .await;
                                sent_ploc = false;
                            }

                            last_state.insert(
                                (viewer_eid, target_eid),
                                LocatorEntry {
                                    target_uuid: target_id,
                                    last_pos: Some(quant),
                                    tracked: true,
                                    entity_attached: inside_sim,
                                    sent_player_location: sent_ploc,
                                },
                            );
                        } else if prev.and_then(|e| e.last_pos) != Some(quant) {
                            bedrock_client
                                .enqueue_client_packet(&CLocatorBar::update(
                                    target_id,
                                    pos_f32,
                                    dim_id,
                                    tex_path.to_string(),
                                    icon_size,
                                ))
                                .await;
                            if !inside_sim {
                                bedrock_client
                                    .enqueue_client_packet(&CPlayerLocation::coordinates(
                                        entity_id, pos_f32,
                                    ))
                                    .await;
                                sent_ploc = true;
                            }
                            last_state.insert(
                                (viewer_eid, target_eid),
                                LocatorEntry {
                                    target_uuid: target_id,
                                    last_pos: Some(quant),
                                    tracked: true,
                                    entity_attached: inside_sim,
                                    sent_player_location: sent_ploc,
                                },
                            );
                        }
                    }
                }
                ClientPlatform::Java(java_client) => {
                    if java_client.version.load() < JavaMinecraftVersion::V_1_21_6 {
                        continue;
                    }
                    let prev = last_state.get(&(viewer_eid, target_eid)).copied();
                    if hidden {
                        if let Some(mut entry) = prev
                            && entry.tracked
                        {
                            viewer.try_send_client_packet(&CWaypoint::remove(target_id));
                            entry.tracked = false;
                            entry.last_pos = None;
                            last_state.insert((viewer_eid, target_eid), entry);
                        }
                    } else {
                        let p = target.living_entity.entity.pos.load();
                        let quant = [p.x.round() as i32, p.y.round() as i32, p.z.round() as i32];
                        let was_tracked = prev.is_some_and(|e| e.tracked);
                        if !was_tracked || prev.and_then(|e| e.last_pos) != Some(quant) {
                            let icon = Some(WaypointIcon {
                                style: Some("minecraft:default"),
                                color: waypoint_color_for_uuid(target_id),
                            });
                            let bpos = BlockPos::new(quant[0], quant[1], quant[2]);
                            let pkt = if was_tracked {
                                CWaypoint::update_position(target_id, icon, bpos)
                            } else {
                                CWaypoint::add_position(target_id, icon, bpos)
                            };
                            last_state.insert(
                                (viewer_eid, target_eid),
                                LocatorEntry {
                                    target_uuid: target_id,
                                    last_pos: Some(quant),
                                    tracked: true,
                                    entity_attached: false,
                                    sent_player_location: false,
                                },
                            );
                            viewer.try_send_client_packet(&pkt);
                        }
                    }
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }
    }
}

async fn run_heartbeat_loop(server: Arc<Server>) {
    loop {
        let interval = server
            .management_hub
            .settings
            .status_heartbeat_interval
            .load(Ordering::Relaxed);
        tokio::select! {
            () = server.stop_token.cancelled() => break,
            () = tokio::time::sleep(Duration::from_secs(interval.max(1))) => {}
        }
        if interval == 0 {
            continue;
        }

        let status = ServerState {
            started: true,
            players: server
                .get_all_players()
                .into_iter()
                .map(|p| PlayerDto::new(Some(p.gameprofile.id), Some(p.gameprofile.name.clone())))
                .collect(),
            version: VersionDto {
                name: CURRENT_MC_VERSION.to_string(),
                protocol: CURRENT_MC_VERSION.protocol_version(),
            },
        };
        server.management_hub.broadcast_status_heartbeat(&status);
    }
}

async fn ws_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    match auth::check_auth(&headers, &state.secret, &state.allowed_origins) {
        SecurityCheckResult::Denied(reason) => {
            let body = format!(r#"{{"error":"Unauthorized","message":"{reason}"}}"#);
            Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .header(axum::http::header::CONNECTION, "close")
                .body(Body::from(body))
                .unwrap_or_else(|_| StatusCode::UNAUTHORIZED.into_response())
        }
        SecurityCheckResult::Allowed { token_in_sec_ws } => {
            let server = state.server.clone();
            let mut response = ws.on_upgrade(move |socket| handle_socket(socket, server));
            if token_in_sec_ws {
                response.headers_mut().insert(
                    HeaderName::from_static("sec-websocket-protocol"),
                    HeaderValue::from_static("minecraft-v1"),
                );
            }
            response
        }
    }
}

async fn handle_socket(socket: WebSocket, server: Arc<Server>) {
    debug!("Management WebSocket connection opened");
    let (mut sender, mut receiver) = socket.split();
    let mut notif_rx = server.management_hub.subscribe();

    loop {
        tokio::select! {
            incoming = receiver.next() => {
                let Some(msg_res) = incoming else { break };
                let msg = match msg_res {
                    Ok(m) => m,
                    Err(e) => {
                        debug!("Management WebSocket error: {e}");
                        break;
                    }
                };

                match msg {
                    Message::Text(text) => {
                        let text_str = text.as_str();
                        if let Some(resp_str) = handle_json_text(text_str, &server).await
                            && sender.send(Message::from(resp_str)).await.is_err() {
                                break;
                            }
                    }
                    Message::Close(_) => break,
                    Message::Ping(p) => {
                        if sender.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            notif = notif_rx.recv() => {
                match notif {
                    Ok(notif_str) => {
                        if sender.send(Message::from(notif_str)).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!("Management client lagged behind by {skipped} messages");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    debug!("Management WebSocket connection closed");
}

async fn handle_json_text(text: &str, server: &Arc<Server>) -> Option<String> {
    let parsed: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            let err = RpcResponse::error(Value::Null, RpcError::parse_error(Some(e.to_string())));
            return serde_json::to_string(&err).ok();
        }
    };

    match parsed {
        Value::Array(items) => {
            let mut responses = Vec::new();
            for item in items {
                if let Ok(req) = serde_json::from_value::<RpcRequest>(item) {
                    if let Some(resp) = handlers::dispatch(req, server).await {
                        responses.push(resp);
                    }
                } else {
                    responses.push(RpcResponse::error(
                        Value::Null,
                        RpcError::invalid_request(None),
                    ));
                }
            }
            if responses.is_empty() {
                None
            } else {
                serde_json::to_string(&responses).ok()
            }
        }
        Value::Object(_) => {
            let req: RpcRequest = match serde_json::from_value(parsed) {
                Ok(r) => r,
                Err(e) => {
                    let err = RpcResponse::error(
                        Value::Null,
                        RpcError::invalid_request(Some(e.to_string())),
                    );
                    return serde_json::to_string(&err).ok();
                }
            };
            let resp = handlers::dispatch(req, server).await?;
            serde_json::to_string(&resp).ok()
        }
        _ => {
            let err = RpcResponse::error(Value::Null, RpcError::invalid_request(None));
            serde_json::to_string(&err).ok()
        }
    }
}
