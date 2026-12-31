//! Native lightweight SMP, security PIN, and admin `/pocket` commands.

use pumpkin_util::PermissionLvl;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;

use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::core::string::StringArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::EntityBase;
use crate::pocket::POCKET;
use crate::pocket::npc_agent::{
    DEFAULT_AI_AGENTS_PATH, DEFAULT_AI_STATUS_PATH, is_verified_op_entry, load_agents_config,
    now_epoch, parse_duration_minutes, read_status_summary, update_enabled_atomic,
};
use crate::pocket::npc_hook;
use crate::pocket::security::PinCheckOutcome;
use crate::pocket::smp::SavedHome;

struct PinSetExecutor;
impl CommandExecutor for PinSetExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            context
                .source
                .send_feedback(TextComponent::text("Only players can use /pin."), false);
            return Ok(0);
        };
        let pin = StringArgumentType::get(context, "code").unwrap_or("");
        let ip = player.client.address().ip();
        let uuid = player.gameprofile.id;
        let name = player.gameprofile.name.clone();
        let cfg = POCKET.cfg();

        if POCKET.security.has_pin(&name) {
            match POCKET.security.verify_pin(
                uuid,
                &name,
                ip,
                pin,
                cfg.pin_max_failures,
                cfg.pin_temp_ban_secs,
            ) {
                Ok(()) => {
                    player.send_system_message(&TextComponent::text(
                        "§aPIN verified! This IP is now trusted.",
                    ));
                    Ok(1)
                }
                Err(PinCheckOutcome::RateLimitedBan { seconds }) => {
                    player.ban_ip_explicit(
                        context.server(),
                        Some(TextComponent::text("Too many wrong PIN attempts.")),
                        Some("PumpkinPocket PIN".into()),
                        Some(
                            time::OffsetDateTime::now_utc()
                                + time::Duration::seconds(seconds as i64),
                        ),
                        true,
                        true,
                    );
                    Ok(0)
                }
                Err(_) => {
                    player.send_system_message(&TextComponent::text("§cWrong PIN. Try again."));
                    Ok(0)
                }
            }
        } else {
            match POCKET.security.set_pin(uuid, &name, ip, pin) {
                Ok(()) => {
                    player.send_system_message(&TextComponent::text(
                        "§aPIN set! New IPs will be asked for your 4-digit PIN.",
                    ));
                    Ok(1)
                }
                Err(msg) => {
                    player.send_system_message(&TextComponent::text(format!("§c{msg}")));
                    Ok(0)
                }
            }
        }
    }
}

struct PinOffExecutor;
impl CommandExecutor for PinOffExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            return Ok(0);
        };
        let pin = StringArgumentType::get(context, "current").unwrap_or("");
        match POCKET
            .security
            .remove_pin(player.gameprofile.id, &player.gameprofile.name, pin)
        {
            Ok(()) => {
                player.send_system_message(&TextComponent::text(
                    "§aPIN removed. Your account now has no IP lock.",
                ));
                Ok(1)
            }
            Err(msg) => {
                player.send_system_message(&TextComponent::text(format!("§c{msg}")));
                Ok(0)
            }
        }
    }
}

struct SpawnExecutor;
impl CommandExecutor for SpawnExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !POCKET.cfg().smp_spawn_enabled {
            context
                .source
                .send_feedback(TextComponent::text("§c/spawn is currently disabled."), false);
            return Ok(0);
        }
        let Some(player) = context.source.as_player() else {
            return Ok(0);
        };
        let (pos, yaw) = POCKET.sky_portal.spawn_destination();
        let world = player.world();
        EntityBase::teleport(player.as_ref(), pos, Some(yaw), Some(0.0), world.clone());
        world.play_sound_raw(
            pumpkin_data::sound::Sound::BlockAmethystBlockChime as u16,
            pumpkin_data::sound::SoundCategory::Blocks,
            &pos,
            1.0,
            1.2,
        );
        player.send_system_message(&TextComponent::text("§bTeleported to Sky Spawn."));
        Ok(1)
    }
}

struct SetHomeExecutor;
impl CommandExecutor for SetHomeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !POCKET.cfg().smp_home_enabled {
            context
                .source
                .send_feedback(TextComponent::text("§c/sethome is currently disabled."), false);
            return Ok(0);
        }
        let Some(player) = context.source.as_player() else {
            return Ok(0);
        };
        let pos = player.living_entity.entity.pos.load();
        if POCKET.pvp_arena.is_in_pvp(player.gameprofile.id)
            || crate::pocket::pvp_arena::PvpArenaManager::is_pos_in_arena(pos)
        {
            player.send_system_message(&TextComponent::text(
                "§c[PvP] You cannot use /sethome inside the PvP Arena!",
            ));
            return Ok(0);
        }
        let yaw = player.living_entity.entity.yaw.load();
        let pitch = player.living_entity.entity.pitch.load();
        POCKET.smp.set_home(
            &player.gameprofile.name,
            SavedHome {
                x: pos.x,
                y: pos.y,
                z: pos.z,
                yaw,
                pitch,
            },
        );
        player.send_system_message(&TextComponent::text("§aHome saved!"));
        Ok(1)
    }
}

struct HomeExecutor;
impl CommandExecutor for HomeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !POCKET.cfg().smp_home_enabled {
            context
                .source
                .send_feedback(TextComponent::text("§c/home is currently disabled."), false);
            return Ok(0);
        }
        let Some(player) = context.source.as_player() else {
            return Ok(0);
        };
        if POCKET.pvp_arena.is_in_pvp(player.gameprofile.id)
            || crate::pocket::pvp_arena::PvpArenaManager::is_pos_in_arena(player.position())
        {
            player.send_system_message(&TextComponent::text(
                "§c[PvP] Use /leavepvp or the North Gate to leave PvP Arena safely!",
            ));
            return Ok(0);
        }
        let Some(h) = POCKET.smp.get_home(&player.gameprofile.name) else {
            player.send_system_message(&TextComponent::text(
                "§eNo home set yet. Run /sethome first.",
            ));
            return Ok(0);
        };
        EntityBase::teleport(
            player.as_ref(),
            Vector3::new(h.x, h.y, h.z),
            Some(h.yaw),
            Some(h.pitch),
            player.world(),
        );
        player.send_system_message(&TextComponent::text("§aTeleported home!"));
        Ok(1)
    }
}

struct TpaExecutor;
impl CommandExecutor for TpaExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !POCKET.cfg().smp_tpa_enabled {
            context
                .source
                .send_feedback(TextComponent::text("§c/tpa is currently disabled."), false);
            return Ok(0);
        }
        let Some(player) = context.source.as_player() else {
            return Ok(0);
        };
        let target_name = StringArgumentType::get(context, "player").unwrap_or("");
        let Some(target) = context.server().get_player_by_name(target_name) else {
            player.send_system_message(&TextComponent::text("§cPlayer not found."));
            return Ok(0);
        };
        POCKET
            .smp
            .add_tpa(&player.gameprofile.name, &target.gameprofile.name);
        player.send_system_message(&TextComponent::text(format!(
            "§aTPA sent to {}.",
            target.gameprofile.name
        )));
        target.send_system_message(&TextComponent::text(format!(
            "§e{} wants to teleport to you. Run /tpaccept to accept.",
            player.gameprofile.name
        )));
        Ok(1)
    }
}

struct TpAcceptExecutor;
impl CommandExecutor for TpAcceptExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !POCKET.cfg().smp_tpa_enabled {
            return Ok(0);
        }
        let Some(target) = context.source.as_player() else {
            return Ok(0);
        };
        let Some(req_name) = POCKET.smp.take_tpa(&target.gameprofile.name) else {
            target.send_system_message(&TextComponent::text("§eNo pending TPA request."));
            return Ok(0);
        };
        let Some(requester) = context.server().get_player_by_name(&req_name) else {
            target.send_system_message(&TextComponent::text("§cRequester is offline."));
            return Ok(0);
        };
        let pos = target.living_entity.entity.pos.load();
        EntityBase::teleport(requester.as_ref(), pos, None, None, target.world());
        requester.send_system_message(&TextComponent::text(format!(
            "§aTeleported to {}.",
            target.gameprofile.name
        )));
        target.send_system_message(&TextComponent::text(format!(
            "§aAccepted TPA from {}.",
            requester.gameprofile.name
        )));
        Ok(1)
    }
}

struct ClaimExecutor;
impl CommandExecutor for ClaimExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let cfg = POCKET.cfg();
        if !cfg.smp_claim_enabled {
            context
                .source
                .send_feedback(TextComponent::text("§c/claim is currently disabled."), false);
            return Ok(0);
        }
        let Some(player) = context.source.as_player() else {
            return Ok(0);
        };
        let pos = player.living_entity.entity.pos.load();
        if POCKET.pvp_arena.is_in_pvp(player.gameprofile.id)
            || crate::pocket::pvp_arena::PvpArenaManager::is_pos_in_arena(pos)
        {
            player.send_system_message(&TextComponent::text(
                "§c[PvP] You cannot claim land inside the PvP Arena!",
            ));
            return Ok(0);
        }
        match POCKET.smp.claim(
            &player.gameprofile.name,
            pos.x as i32,
            pos.z as i32,
            cfg.smp_claim_radius,
        ) {
            Ok(()) => {
                player.send_system_message(&TextComponent::text(format!(
                    "§aClaimed ±{} blocks around you!",
                    cfg.smp_claim_radius
                )));
                Ok(1)
            }
            Err(e) => {
                player.send_system_message(&TextComponent::text(format!("§c{e}")));
                Ok(0)
            }
        }
    }
}

struct UnclaimExecutor;
impl CommandExecutor for UnclaimExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            return Ok(0);
        };
        if POCKET.smp.unclaim(&player.gameprofile.name) {
            player.send_system_message(&TextComponent::text("§aLand claim removed."));
            Ok(1)
        } else {
            player.send_system_message(&TextComponent::text("§eYou have no active claim."));
            Ok(0)
        }
    }
}

struct PocketAdminExecutor;
impl CommandExecutor for PocketAdminExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let sub = StringArgumentType::get(context, "action").unwrap_or("status");
        match sub {
            "reload" => {
                POCKET.reload_config();
                context.source.send_feedback(
                    TextComponent::text("§aReloaded pumpkinpocket.json & events."),
                    true,
                );
            }
            "pregen" => {
                let cfg = POCKET.cfg();
                let radius = cfg.pregen_radius;
                let world = context.server().find_respawn_dimension();
                let world_dir = world
                    .level
                    .level_folder
                    .root_folder
                    .to_string_lossy()
                    .to_string();
                let params = crate::pocket::pregen::PregenParams {
                    dimension: cfg.pregen_dimension,
                    center_x: cfg.pregen_center_x,
                    center_z: cfg.pregen_center_z,
                    radius_blocks: radius,
                    rate_chunks_per_sec: cfg.pregen_rate_chunks_per_sec,
                    auto_pause_temp_enabled: cfg.pregen_auto_pause_temp_enabled,
                    auto_pause_temp_c: cfg.pregen_auto_pause_temp_c,
                    auto_pause_players: cfg.pregen_auto_pause_players,
                };
                match POCKET.pregen.start_world_pregen(world, world_dir, params, false) {
                    Ok(st) => context.source.send_feedback(
                        TextComponent::text(format!(
                            "§aPre-gen started (±{} blocks, {} chunks).",
                            st.radius_blocks, st.total_chunks
                        )),
                        true,
                    ),
                    Err(e) => context
                        .source
                        .send_feedback(TextComponent::text(format!("§c{e}")), false),
                }
            }
            _ => {
                let st = POCKET.pregen.status();
                let msg = format!(
                    "PumpkinPocket TPS={:.1} MSPT={:.1}ms RSS={}MB Free={}MB Events={} Pregen={:.1}%",
                    POCKET.current_tps(),
                    POCKET.current_mspt(),
                    crate::pocket::read_self_rss_mb(),
                    crate::pocket::read_system_mem_available_mb(),
                    POCKET.events.list_active().len(),
                    st.percent
                );
                context.source.send_feedback(TextComponent::text(msg), false);
            }
        }
        Ok(1)
    }
}

struct SkinSetExecutor;
impl CommandExecutor for SkinSetExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            context
                .source
                .send_feedback(TextComponent::text("Only players can use /skin."), false);
            return Ok(0);
        };
        let target = StringArgumentType::get(context, "username")
            .unwrap_or("")
            .trim()
            .to_string();
        if !crate::pocket::skin::is_valid_mc_username(&target) {
            player.send_system_message(&TextComponent::text(
                "§cUsage: /skin <username> or /skin clear",
            ));
            return Ok(0);
        }
        player.send_system_message(&TextComponent::text(format!(
            "§eFetching skin for §f{target}§e..."
        )));
        let server = context.server().clone();
        let player_arc = player.clone();
        context.server().spawn_task(async move {
            match crate::pocket::skin::fetch_mojang_skin(&target).await {
                Ok(entry) => {
                    let display = entry.source_name.clone();
                    POCKET.skins.set(&player_arc.gameprofile.name, entry.clone());
                    crate::pocket::skin::SkinStore::apply_live_properties(
                        &player_arc,
                        Some(&entry),
                    );
                    crate::pocket::skin::refresh_online_player_skin(&server, &player_arc).await;
                    player_arc.send_system_message(&TextComponent::text(format!(
                        "§aSkin updated to §f{display}§a!"
                    )));
                }
                Err(err) => {
                    player_arc.send_system_message(&TextComponent::text(format!("§c{err}")));
                }
            }
        });
        Ok(1)
    }
}

struct SkinClearExecutor;
impl CommandExecutor for SkinClearExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            context
                .source
                .send_feedback(TextComponent::text("Only players can use /skin clear."), false);
            return Ok(0);
        };
        let removed = POCKET.skins.clear(&player.gameprofile.name);
        crate::pocket::skin::SkinStore::apply_live_properties(&player, None);
        let server = context.server().clone();
        let player_arc = player.clone();
        context.server().spawn_task(async move {
            crate::pocket::skin::refresh_online_player_skin(&server, &player_arc).await;
            let msg = if removed {
                "§aCustom skin cleared. Restored default skin."
            } else {
                "§7No custom skin override was set."
            };
            player_arc.send_system_message(&TextComponent::text(msg));
        });
        Ok(1)
    }
}

/// Applies the paired 2D fallback skin for `model_id` to `target_player` (live if online).
/// Used by `/3dskin` and `/3dskin set` after the 3D id has been saved.
async fn apply_model_fallback_skin(
    server: &std::sync::Arc<crate::server::Server>,
    target_player: Option<std::sync::Arc<crate::entity::player::Player>>,
    target_username: &str,
    model_id: &str,
    notify_online: bool,
) -> bool {
    let entry = if let Some(skin) = POCKET.models.fallback_skin(model_id) {
        Some(skin)
    } else if let Some(user) = POCKET.models.fallback_username(model_id) {
        crate::pocket::skin::fetch_mojang_skin(&user).await.ok()
    } else {
        None
    };
    let Some(entry) = entry else {
        if notify_online
            && let Some(player) = &target_player
        {
            player.send_system_message(&TextComponent::text(
                "§e3D model saved. 2D fallback skin pending (configure data/models_fallback.json or models_fallback_skins.json).",
            ));
        }
        return false;
    };
    POCKET.skins.set(target_username, entry.clone());
    if let Some(player) = &target_player {
        crate::pocket::skin::SkinStore::apply_live_properties(player, Some(&entry));
        crate::pocket::skin::refresh_online_player_skin(server, player).await;
        if notify_online {
            player.send_system_message(&TextComponent::text(
                "§a2D fallback skin synced! All launchers now see a matching skin.",
            ));
        }
    }
    true
}

struct Skin3dExecutor;
impl CommandExecutor for Skin3dExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            context
                .source
                .send_feedback(TextComponent::text("Only players can use /3dskin."), false);
            return Ok(0);
        };
        let model_id = StringArgumentType::get(context, "model_id")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !crate::pocket::model3d::is_valid_model_id(&model_id) {
            player.send_system_message(&TextComponent::text(
                "§cUsage: /3dskin <model_id> | /3dskin clear | /3dskin list",
            ));
            return Ok(0);
        }
        if let Err(err) = POCKET.models.set(&player.gameprofile.name, &model_id) {
            player.send_system_message(&TextComponent::text(format!("§c{err}")));
            return Ok(0);
        }
        player.send_system_message(&TextComponent::text(format!(
            "§a3D model set: §f{model_id}§a. Syncing paired 2D fallback skin..."
        )));
        let server = context.server().clone();
        let player_arc = player.clone();
        context.server().spawn_task(async move {
            let name = player_arc.gameprofile.name.clone();
            let _ = apply_model_fallback_skin(&server, Some(player_arc), &name, &model_id, true).await;
        });
        Ok(1)
    }
}

struct Skin3dClearExecutor;
impl CommandExecutor for Skin3dClearExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            context
                .source
                .send_feedback(TextComponent::text("Only players can use /3dskin clear."), false);
            return Ok(0);
        };
        let had_model = POCKET.models.clear(&player.gameprofile.name);
        let had_skin = POCKET.skins.clear(&player.gameprofile.name);
        crate::pocket::skin::SkinStore::apply_live_properties(&player, None);
        let server = context.server().clone();
        let player_arc = player.clone();
        context.server().spawn_task(async move {
            crate::pocket::skin::refresh_online_player_skin(&server, &player_arc).await;
            let msg = if had_model || had_skin {
                "§a3D skin cleared. 2D fallback skin restored to default."
            } else {
                "§7No 3D skin was set."
            };
            player_arc.send_system_message(&TextComponent::text(msg));
        });
        Ok(1)
    }
}

struct Skin3dListExecutor;
impl CommandExecutor for Skin3dListExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let current = context
            .source
            .as_player()
            .and_then(|p| POCKET.models.get(&p.gameprofile.name))
            .unwrap_or_else(|| "none".to_string());
        let models = POCKET.models.known_models().join(", ");
        let msg = format!(
            "§e3D models: §f{models}§e | Your 3D skin: §a{current}§e | Use /3dskin <model_id> or /3dskin clear"
        );
        context.source.send_feedback(TextComponent::text(msg), false);
        Ok(1)
    }
}

/// OP command `/3dskin set <player> <model_id|clear>` (also used by FreedomFeaturesHub RPC).
struct Skin3dSetExecutor;
impl CommandExecutor for Skin3dSetExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !context.source.has_permission("pumpkinpocket:command.3dskin.admin") {
            context
                .source
                .send_feedback(TextComponent::text("§cYou do not have permission to use /3dskin set."), false);
            return Ok(0);
        }
        let target = StringArgumentType::get(context, "target")
            .unwrap_or("")
            .trim()
            .to_string();
        let model_raw = StringArgumentType::get(context, "model_id")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if target.is_empty() || !crate::pocket::skin::is_valid_mc_username(&target) {
            context
                .source
                .send_feedback(TextComponent::text("§cUsage: /3dskin set <player> <model_id|clear>"), false);
            return Ok(0);
        }
        let server = context.server().clone();
        let online = server.get_player_by_name(&target);
        if model_raw == "clear" {
            POCKET.models.clear(&target);
            POCKET.skins.clear(&target);
            context.source.send_feedback(
                TextComponent::text(format!("§aCleared 3D + 2D fallback skin for §f{target}§a.")),
                true,
            );
            if let Some(player) = online {
                crate::pocket::skin::SkinStore::apply_live_properties(&player, None);
                context.server().spawn_task(async move {
                    crate::pocket::skin::refresh_online_player_skin(&server, &player).await;
                    player.send_system_message(&TextComponent::text("§eYour 3D skin was cleared by an admin."));
                });
            }
            return Ok(1);
        }
        if !crate::pocket::model3d::is_valid_model_id(&model_raw) {
            context
                .source
                .send_feedback(TextComponent::text("§cInvalid model id."), false);
            return Ok(0);
        }
        if let Err(err) = POCKET.models.set(&target, &model_raw) {
            context
                .source
                .send_feedback(TextComponent::text(format!("§c{err}")), false);
            return Ok(0);
        }
        context.source.send_feedback(
            TextComponent::text(format!("§aSet 3D model §f{model_raw}§a for §f{target}§a. Syncing 2D fallback...")),
            true,
        );
        context.server().spawn_task(async move {
            let name = target.clone();
            let _ = apply_model_fallback_skin(&server, online, &name, &model_raw, true).await;
        });
        Ok(1)
    }
}

struct SkyPortalInfoExecutor;
impl CommandExecutor for SkyPortalInfoExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        context
            .source
            .send_feedback(TextComponent::text(POCKET.sky_portal.info_summary()), false);
        Ok(1)
    }
}

struct SkyPortalSetSkyExecutor;
impl CommandExecutor for SkyPortalSetSkyExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            context
                .source
                .send_feedback(TextComponent::text("§cOnly players can run /skyportal setsky."), false);
            return Ok(0);
        };
        let pos = player.living_entity.entity.pos.load();
        let yaw = player.living_entity.entity.yaw.load();
        match POCKET.sky_portal.set_sky_here(pos, yaw) {
            Ok(msg) => {
                player.send_system_message(&TextComponent::text(format!("§a{msg}")));
                Ok(1)
            }
            Err(e) => {
                player.send_system_message(&TextComponent::text(format!("§c{e}")));
                Ok(0)
            }
        }
    }
}

struct SkyPortalSetExitExecutor;
impl CommandExecutor for SkyPortalSetExitExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            context
                .source
                .send_feedback(TextComponent::text("§cOnly players can run /skyportal setexit."), false);
            return Ok(0);
        };
        let pos = player.living_entity.entity.pos.load();
        let yaw = player.living_entity.entity.yaw.load();
        match POCKET.sky_portal.set_exit_here(pos, yaw) {
            Ok(msg) => {
                player.send_system_message(&TextComponent::text(format!("§a{msg}")));
                Ok(1)
            }
            Err(e) => {
                player.send_system_message(&TextComponent::text(format!("§c{e}")));
                Ok(0)
            }
        }
    }
}

struct SkyPortalSetNpcExecutor;
impl CommandExecutor for SkyPortalSetNpcExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            context
                .source
                .send_feedback(TextComponent::text("§cOnly players can run /skyportal setnpc."), false);
            return Ok(0);
        };
        let pos = player.living_entity.entity.pos.load();
        let yaw = player.living_entity.entity.yaw.load();
        match POCKET.sky_portal.set_npc_here(context.server(), pos, yaw) {
            Ok(msg) => {
                player.send_system_message(&TextComponent::text(format!("§a{msg}")));
                Ok(1)
            }
            Err(e) => {
                player.send_system_message(&TextComponent::text(format!("§c{e}")));
                Ok(0)
            }
        }
    }
}

struct SkyPortalRadiusExecutor;
impl CommandExecutor for SkyPortalRadiusExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let raw = StringArgumentType::get(context, "blocks").unwrap_or("");
        let Ok(radius) = raw.parse::<i32>() else {
            context
                .source
                .send_feedback(TextComponent::text("§cUsage: /skyportal radius <5..48>"), false);
            return Ok(0);
        };
        match POCKET.sky_portal.set_radius(radius) {
            Ok(msg) => {
                context
                    .source
                    .send_feedback(TextComponent::text(format!("§a{msg}")), true);
                Ok(1)
            }
            Err(e) => {
                context
                    .source
                    .send_feedback(TextComponent::text(format!("§c{e}")), false);
                Ok(0)
            }
        }
    }
}

struct SkyPortalReloadExecutor;
impl CommandExecutor for SkyPortalReloadExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        POCKET.sky_portal.reload();
        context.source.send_feedback(
            TextComponent::text("§aReloaded data/sky_portal.json!"),
            true,
        );
        Ok(1)
    }
}

/// Strict OP-only guard for `/ai`: allows Console or players verified in BOTH
/// runtime `permission_lvl >= 3` AND `ops.json` (`operator_config`) `level >= 3`.
fn ensure_ai_op(context: &CommandContext) -> bool {
    if let Some(player) = context.source.as_player() {
        let perm_lvl = player.permission_lvl.load() as u8;
        let op_lvl = context
            .server()
            .data
            .operator_config
            .read()
            .ok()
            .and_then(|cfg| cfg.get_entry(&player.gameprofile.id).map(|e| e.level as u8));
        if !is_verified_op_entry(perm_lvl, op_lvl, PermissionLvl::Three as u8) {
            player.send_system_message(&TextComponent::text(
                "§cPermission denied: /ai is strictly OP-only (ops.json level 3+).",
            ));
            return false;
        }
        return true;
    }
    if matches!(
        context.source.output,
        crate::command::CommandSender::Console
    ) {
        return true;
    }
    context.source.send_feedback(
        TextComponent::text("§cPermission denied: /ai is strictly OP-only (console or OP level 3+)."),
        false,
    );
    false
}

struct AiStatusExecutor;
impl CommandExecutor for AiStatusExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !ensure_ai_op(context) {
            return Ok(0);
        }
        let cfg_path = std::path::Path::new(DEFAULT_AI_AGENTS_PATH);
        let status_path = std::path::Path::new(DEFAULT_AI_STATUS_PATH);
        let cfg = load_agents_config(cfg_path);
        let effective = cfg.is_effectively_enabled();
        let remaining = if cfg.enabled && cfg.auto_off_at_epoch > 0 {
            let secs = (cfg.auto_off_at_epoch - now_epoch()).max(0);
            format!("{}m{}s", secs / 60, secs % 60)
        } else {
            "no limit".to_owned()
        };
        let mut msg = format!(
            "§6[Freedom AI] §fenabled={} (timer: §e{}§f) | agents={}\n§7Hook: §f{}",
            if effective { "§aON" } else { "§cOFF" },
            remaining,
            cfg.agents.len(),
            npc_hook::runtime_status_summary(),
        );
        if let Some(st) = read_status_summary(status_path) {
            let provider = st
                .get("active_provider")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("none");
            let mode = st
                .get("active_mode")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("none");
            let online = st
                .get("agents_online")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let last_err = st
                .get("last_error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            msg.push_str(&format!(
                "\n§7Relay: §fmode={mode} provider={provider} online={online}"
            ));
            if !last_err.is_empty() {
                msg.push_str(&format!("\n§cLast error: §f{last_err}"));
            }
        }
        context.source.send_feedback(TextComponent::text(msg), false);
        Ok(1)
    }
}

struct AiOnExecutor;
impl CommandExecutor for AiOnExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !ensure_ai_op(context) {
            return Ok(0);
        }
        let duration_arg = StringArgumentType::get(context, "duration").unwrap_or("");
        let (auto_off, label) = if duration_arg.trim().is_empty() {
            (0i64, "no limit".to_owned())
        } else {
            let Some(mins) = parse_duration_minutes(duration_arg) else {
                context.source.send_feedback(
                    TextComponent::text("§cUsage: /ai on [minutes]m (e.g. /ai on 30m, /ai on 2h)"),
                    false,
                );
                return Ok(0);
            };
            let epoch = now_epoch() + i64::from(mins) * 60;
            (epoch, format!("{mins}m"))
        };
        let path = std::path::Path::new(DEFAULT_AI_AGENTS_PATH);
        match update_enabled_atomic(path, true, auto_off) {
            Ok(_) => {
                context.source.send_feedback(
                    TextComponent::text(format!(
                        "§a[Freedom AI] Enabled (§e{label}§a). Relay hot-reloads within ~3s."
                    )),
                    true,
                );
                Ok(1)
            }
            Err(e) => {
                context.source.send_feedback(
                    TextComponent::text(format!("§c[Freedom AI] Failed to save config: {e}")),
                    false,
                );
                Ok(0)
            }
        }
    }
}

struct AiOffExecutor;
impl CommandExecutor for AiOffExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !ensure_ai_op(context) {
            return Ok(0);
        }
        let path = std::path::Path::new(DEFAULT_AI_AGENTS_PATH);
        match update_enabled_atomic(path, false, 0) {
            Ok(_) => {
                context.source.send_feedback(
                    TextComponent::text("§e[Freedom AI] Disabled. Relay stops AI within ~3s."),
                    true,
                );
                Ok(1)
            }
            Err(e) => {
                context.source.send_feedback(
                    TextComponent::text(format!("§c[Freedom AI] Failed to save config: {e}")),
                    false,
                );
                Ok(0)
            }
        }
    }
}

struct AiRespawnExecutor;
impl CommandExecutor for AiRespawnExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !ensure_ai_op(context) {
            return Ok(0);
        }
        let target = StringArgumentType::get(context, "agent")
            .ok()
            .filter(|s| !s.trim().is_empty());
        match npc_hook::respawn_agent_by_id_or_default(context.server(), target) {
            Ok(msg) => {
                context
                    .source
                    .send_feedback(TextComponent::text(format!("§a[Freedom AI] {msg}")), true);
                Ok(1)
            }
            Err(e) => {
                context
                    .source
                    .send_feedback(TextComponent::text(format!("§c[Freedom AI] {e}")), false);
                Ok(0)
            }
        }
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    for (perm, desc, def) in [
        (
            "pumpkinpocket:command.pin",
            "Optional account PIN protection",
            PermissionDefault::Allow,
        ),
        (
            "pumpkinpocket:command.smp",
            "Lightweight SMP commands",
            PermissionDefault::Allow,
        ),
        (
            "pumpkinpocket:command.skin",
            "Change player skin from Mojang username",
            PermissionDefault::Allow,
        ),
        (
            "pumpkinpocket:command.3dskin",
            "Select a 3D .glb avatar model with automatic 2D fallback skin",
            PermissionDefault::Allow,
        ),
        (
            "pumpkinpocket:command.3dskin.admin",
            "Set another player's 3D avatar model",
            PermissionDefault::Op(PermissionLvl::Three),
        ),
        (
            "pumpkinpocket:command.admin",
            "PumpkinPocket admin controls",
            PermissionDefault::Op(PermissionLvl::Three),
        ),
        (
            "pumpkinpocket:command.skyportal",
            "Manage Sky Spawn two-way portal, exit safe zone, and guide NPC",
            PermissionDefault::Op(PermissionLvl::Three),
        ),
        (
            "pumpkinpocket:command.ai",
            "Control Freedom SMP AI agents (/ai on|off|status|respawn)",
            PermissionDefault::Op(PermissionLvl::Three),
        ),
    ] {
        registry.register_permission_or_panic(Permission::new(perm, desc, def));
    }

    dispatcher.register(
        command("pin", "Set or verify an optional 4-digit account PIN.")
            .requires("pumpkinpocket:command.pin")
            .then(
                literal("off")
                    .then(argument("current", StringArgumentType::SingleWord).executes(PinOffExecutor)),
            )
            .then(argument("code", StringArgumentType::SingleWord).executes(PinSetExecutor)),
    );

    dispatcher.register(
        command("spawn", "Teleport to world spawn.")
            .requires("pumpkinpocket:command.smp")
            .executes(SpawnExecutor),
    );
    dispatcher.register(
        command("sethome", "Save your home position.")
            .requires("pumpkinpocket:command.smp")
            .executes(SetHomeExecutor),
    );
    dispatcher.register(
        command("home", "Teleport to your saved home.")
            .requires("pumpkinpocket:command.smp")
            .executes(HomeExecutor),
    );
    dispatcher.register(
        command("tpa", "Request to teleport to a player.")
            .requires("pumpkinpocket:command.smp")
            .then(argument("player", StringArgumentType::SingleWord).executes(TpaExecutor)),
    );
    dispatcher.register(
        command("tpaccept", "Accept a pending TPA request.")
            .requires("pumpkinpocket:command.smp")
            .executes(TpAcceptExecutor),
    );
    dispatcher.register(
        command("claim", "Claim land around your position.")
            .requires("pumpkinpocket:command.smp")
            .executes(ClaimExecutor),
    );
    dispatcher.register(
        command("unclaim", "Remove your land claim.")
            .requires("pumpkinpocket:command.smp")
            .executes(UnclaimExecutor),
    );
    dispatcher.register(
        command("pocket", "PumpkinPocket admin controls.")
            .requires("pumpkinpocket:command.admin")
            .executes(PocketAdminExecutor)
            .then(argument("action", StringArgumentType::SingleWord).executes(PocketAdminExecutor)),
    );
    dispatcher.register(
        command("skin", "Change your skin using a Mojang username.")
            .requires("pumpkinpocket:command.skin")
            .then(literal("clear").executes(SkinClearExecutor))
            .then(argument("username", StringArgumentType::SingleWord).executes(SkinSetExecutor)),
    );
    dispatcher.register(
        command("3dskin", "Choose a 3D .glb avatar model with automatic 2D fallback skin.")
            .requires("pumpkinpocket:command.3dskin")
            .then(literal("clear").executes(Skin3dClearExecutor))
            .then(literal("list").executes(Skin3dListExecutor))
            .then(
                literal("set").then(
                    argument("target", StringArgumentType::SingleWord).then(
                        argument("model_id", StringArgumentType::SingleWord)
                            .executes(Skin3dSetExecutor),
                    ),
                ),
            )
            .then(
                argument("model_id", StringArgumentType::SingleWord).executes(Skin3dExecutor),
            ),
    );
    dispatcher.register(
        command("skyportal", "Manage Sky Spawn portal, Survival Exit, safe zone & guide NPC.")
            .requires("pumpkinpocket:command.skyportal")
            .executes(SkyPortalInfoExecutor)
            .then(literal("info").executes(SkyPortalInfoExecutor))
            .then(literal("setsky").executes(SkyPortalSetSkyExecutor))
            .then(literal("setexit").executes(SkyPortalSetExitExecutor))
            .then(literal("setnpc").executes(SkyPortalSetNpcExecutor))
            .then(literal("reload").executes(SkyPortalReloadExecutor))
            .then(
                literal("radius").then(
                    argument("blocks", StringArgumentType::SingleWord)
                        .executes(SkyPortalRadiusExecutor),
                ),
            ),
    );
struct PvpEnterExecutor;
impl CommandExecutor for PvpEnterExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            context
                .source
                .send_feedback(TextComponent::text("Only players can use /pvp."), false);
            return Ok(0);
        };
        let worlds = context.server().worlds.load();
        let Some(overworld) = worlds
            .iter()
            .find(|w| w.dimension.minecraft_name == "minecraft:overworld")
            .cloned()
        else {
            return Ok(0);
        };
        if POCKET.pvp_arena.is_in_pvp(player.gameprofile.id) {
            player.send_system_message(&TextComponent::text(
                "§eYou are already in the PvP Arena! Use §b/leavepvp §eor walk through the North Gate to exit.",
            ));
            return Ok(1);
        }
        POCKET.pvp_arena.enter_arena(&player, &overworld);
        Ok(1)
    }
}

struct PvpLeaveExecutor;
impl CommandExecutor for PvpLeaveExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.source.as_player() else {
            context
                .source
                .send_feedback(TextComponent::text("Only players can use /leavepvp."), false);
            return Ok(0);
        };
        let worlds = context.server().worlds.load();
        let overworld = worlds
            .iter()
            .find(|w| w.dimension.minecraft_name == "minecraft:overworld")
            .cloned();
        if !POCKET.pvp_arena.is_in_pvp(player.gameprofile.id) {
            player.send_system_message(&TextComponent::text(
                "§eYou are not currently in the PvP Arena.",
            ));
            return Ok(1);
        }
        POCKET
            .pvp_arena
            .exit_arena(&player, overworld.as_ref(), true, "/leavepvp");
        Ok(1)
    }
}

struct PvpSnapshotExecutor;
impl CommandExecutor for PvpSnapshotExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !context.source.has_permission("pumpkinpocket:command.admin") {
            context.source.send_feedback(
                TextComponent::text("§cOnly server operators can run /pvp snapshot."),
                false,
            );
            return Ok(0);
        }
        let worlds = context.server().worlds.load();
        let Some(overworld) = worlds
            .iter()
            .find(|w| w.dimension.minecraft_name == "minecraft:overworld")
            .cloned()
        else {
            return Ok(0);
        };
        match POCKET.pvp_arena.capture_snapshot(&overworld) {
            Ok(n) => {
                context.source.send_feedback(
                    TextComponent::text(format!(
                        "§6§l[PvP Arena] §aCaptured arena snapshot ({n} blocks) for animated auto-regeneration!"
                    )),
                    true,
                );
                Ok(1)
            }
            Err(e) => {
                context
                    .source
                    .send_feedback(TextComponent::text(format!("§c[PvP] {e}")), false);
                Ok(0)
            }
        }
    }
}

struct PvpRegenExecutor;
impl CommandExecutor for PvpRegenExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        if !context.source.has_permission("pumpkinpocket:command.admin") {
            context.source.send_feedback(
                TextComponent::text("§cOnly server operators can run /pvp regen."),
                false,
            );
            return Ok(0);
        }
        let worlds = context.server().worlds.load();
        let Some(overworld) = worlds
            .iter()
            .find(|w| w.dimension.minecraft_name == "minecraft:overworld")
            .cloned()
        else {
            return Ok(0);
        };
        let queued = POCKET.pvp_arena.trigger_regen_now(&overworld);
        context.source.send_feedback(
            TextComponent::text(format!(
                "§6§l[PvP Arena] §aQueued §e{queued} §amodified blocks for animated block-by-block regeneration!"
            )),
            true,
        );
        Ok(1)
    }
}

    dispatcher.register(
        command("pvp", "Enter or leave the Floating Sky PvP Arena (saves & restores Survival inventory).")
            .requires("pumpkinpocket:command.smp")
            .executes(PvpEnterExecutor)
            .then(literal("leave").executes(PvpLeaveExecutor))
            .then(literal("exit").executes(PvpLeaveExecutor))
            .then(literal("snapshot").executes(PvpSnapshotExecutor))
            .then(literal("regen").executes(PvpRegenExecutor)),
    );
    dispatcher.register(
        command("leavepvp", "Leave the Floating Sky PvP Arena and restore your Survival inventory.")
            .requires("pumpkinpocket:command.smp")
            .executes(PvpLeaveExecutor),
    );
    dispatcher.register(
        command("ai", "OP-only Freedom SMP AI agent controls.")
            .requires("pumpkinpocket:command.ai")
            .executes(AiStatusExecutor)
            .then(literal("status").executes(AiStatusExecutor))
            .then(
                literal("on")
                    .executes(AiOnExecutor)
                    .then(argument("duration", StringArgumentType::SingleWord).executes(AiOnExecutor)),
            )
            .then(literal("off").executes(AiOffExecutor))
            .then(
                literal("respawn")
                    .executes(AiRespawnExecutor)
                    .then(argument("agent", StringArgumentType::SingleWord).executes(AiRespawnExecutor)),
            ),
    );
}
