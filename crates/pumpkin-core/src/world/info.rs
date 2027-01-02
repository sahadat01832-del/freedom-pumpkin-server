//! World settings and metadata: generator type, name, spawn, difficulty and game rules.

use crate::entity::player::Player;
use crate::world::World;
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::game_rules::{GameRule, GameRuleRegistry, GameRuleValue};
use pumpkin_protocol::bedrock::client::gamerules_changed::{
    CGamerulesChanged, GameRule as BedrockGameRule, RuleValue as BedrockRuleValue,
};
use pumpkin_util::{Difficulty, math::position::BlockPos};
use pumpkin_world::generation::generator::WorldGenerator;
use std::sync::{Arc, atomic::Ordering};
use tracing::warn;

impl World {
    #[must_use]
    pub fn is_flat(&self) -> bool {
        // Vanilla ServerLevel.isFlat uses the Overworld generator for every dimension.
        let overworld_id = Dimension::OVERWORLD.minecraft_name;
        if let Some(server) = self.server.upgrade()
            && let Some(overworld) = server
                .worlds
                .load()
                .iter()
                .find(|world| world.dimension.minecraft_name == overworld_id)
        {
            return matches!(
                overworld.level.world_gen().as_ref(),
                WorldGenerator::Flat(_)
            );
        }
        if self.dimension.minecraft_name == overworld_id {
            return matches!(self.level.world_gen().as_ref(), WorldGenerator::Flat(_));
        }
        self.level_info
            .load()
            .world_gen_settings
            .dimensions
            .get(overworld_id)
            .is_some_and(|dimension| dimension.generator.generator_type == "minecraft:flat")
    }

    pub fn get_lighting_config(&self) -> LightingEngineConfig {
        self.server
            .upgrade()
            .map(|s| s.advanced_config.world.lighting)
            .unwrap_or_default()
    }

    /// Get the world folder name (e.g., `world`, `world_nether`, `world_the_end`).
    /// Falls back to "world" if the name cannot be determined.
    pub fn get_world_name(&self) -> &str {
        self.level
            .level_folder
            .root_folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("world")
    }

    /// Returns the configured shared world spawn block position and rotation.
    #[must_use]
    pub fn get_spawn_location(&self) -> (BlockPos, f32, f32) {
        let level_info = self.level_info.load();
        (
            BlockPos::new(level_info.spawn_x, level_info.spawn_y, level_info.spawn_z),
            level_info.spawn_yaw,
            level_info.spawn_pitch,
        )
    }

    #[must_use]
    pub fn spawn_protection_radius(&self) -> u32 {
        let Some(server) = self.server.upgrade() else {
            return 0;
        };
        if crate::pocket::POCKET.cfg().random_spawn_enabled {
            return 0;
        }
        let radius = server
            .management_hub
            .settings
            .spawn_protection_radius
            .load(Ordering::Relaxed);
        if radius == 0 {
            return server.basic_config.spawn_protection;
        }
        radius
    }

    #[must_use]
    pub fn is_pos_in_spawn_protection(&self, position: &BlockPos) -> bool {
        if self.dimension.minecraft_name == "minecraft:overworld"
            && crate::pocket::POCKET
                .sky_portal
                .is_in_exit_safezone(position.0.x, position.0.z)
        {
            return true;
        }
        let level_info = self.level_info.load();
        if level_info.spawn_dimension != self.dimension.minecraft_name {
            return false;
        }

        let radius = self.spawn_protection_radius();
        if radius == 0 {
            return false;
        }

        let radius = i32::try_from(radius).unwrap_or(i32::MAX);
        let dx = (level_info.spawn_x - position.0.x).abs();
        let dz = (level_info.spawn_z - position.0.z).abs();

        dx <= radius && dz <= radius
    }

    #[must_use]
    pub fn is_in_spawn_protection(&self, player: &Player, position: &BlockPos) -> bool {
        if player.permission_lvl.load() == pumpkin_util::permission::PermissionLvl::Four {
            return false;
        }

        self.is_pos_in_spawn_protection(position)
    }

    pub fn set_difficulty(&self, difficulty: Difficulty) {
        self.level_info.rcu(|current_info| {
            let mut new_info = (**current_info).clone();
            new_info.difficulty = difficulty;
            new_info
        });
    }

    pub fn get_game_rule(&self, rule: &GameRule) -> GameRuleValue<i64, bool> {
        let level_info = self.level_info.load();
        match level_info.game_rules.get(rule) {
            GameRuleValue::Int(v) => GameRuleValue::Int(*v),
            GameRuleValue::Bool(v) => GameRuleValue::Bool(*v),
        }
    }

    /// Builds the Bedrock gamerule list sent in `StartGame` and `GamerulesChanged`.
    /// `showcoordinates` is always true so Bedrock players always see XYZ coordinates.
    #[must_use]
    pub fn bedrock_game_rules_for(rules: &GameRuleRegistry) -> Vec<BedrockGameRule> {
        let entry = |rule_name: &str, can_modify: bool, value: BedrockRuleValue| BedrockGameRule {
            rule_name: rule_name.to_string(),
            rule_can_be_modified: can_modify,
            rule_value: value,
        };
        vec![
            entry("showcoordinates", false, BedrockRuleValue::Bool(true)),
            entry("locatorbar", false, BedrockRuleValue::Bool(rules.locator_bar)),
            entry("dodaylightcycle", true, BedrockRuleValue::Bool(rules.advance_time)),
            entry("doweathercycle", true, BedrockRuleValue::Bool(rules.advance_weather)),
            entry("keepinventory", true, BedrockRuleValue::Bool(rules.keep_inventory)),
            entry("pvp", true, BedrockRuleValue::Bool(rules.pvp)),
            entry("doimmediaterespawn", true, BedrockRuleValue::Bool(rules.immediate_respawn)),
            entry("dofiretick", true, BedrockRuleValue::Bool(rules.fire_spread_radius_around_player >= 0)),
            entry("drowningdamage", true, BedrockRuleValue::Bool(rules.drowning_damage)),
            entry("falldamage", true, BedrockRuleValue::Bool(rules.fall_damage)),
            entry("firedamage", true, BedrockRuleValue::Bool(rules.fire_damage)),
            entry("freezedamage", true, BedrockRuleValue::Bool(rules.freeze_damage)),
            entry("naturalregeneration", true, BedrockRuleValue::Bool(rules.natural_health_regeneration)),
            entry("mobgriefing", true, BedrockRuleValue::Bool(rules.mob_griefing)),
            entry("domobspawning", true, BedrockRuleValue::Bool(rules.spawn_mobs)),
            entry("doentitydrops", true, BedrockRuleValue::Bool(rules.entity_drops)),
            entry("domobloot", true, BedrockRuleValue::Bool(rules.mob_drops)),
            entry("dotiledrops", true, BedrockRuleValue::Bool(rules.block_drops)),
            entry("commandblocksenabled", true, BedrockRuleValue::Bool(rules.command_blocks_work)),
            entry("commandblockoutput", true, BedrockRuleValue::Bool(rules.command_block_output)),
            entry("sendcommandfeedback", true, BedrockRuleValue::Bool(rules.send_command_feedback)),
            entry("showdeathmessages", true, BedrockRuleValue::Bool(rules.show_death_messages)),
            entry("tntexplodes", true, BedrockRuleValue::Bool(rules.tnt_explodes)),
        ]
    }

    /// Sends the current game rules to all Bedrock players in this world.
    pub fn broadcast_bedrock_game_rules(&self) {
        let rule_data = Self::bedrock_game_rules_for(&self.level_info.load().game_rules);
        self.broadcast_bedrock_all(&CGamerulesChanged { rule_data });
    }

    /// Vanilla `GameRules.set`. Returns whether `value` was applied.
    pub fn set_game_rule(&self, rule: &GameRule, value: GameRuleValue<i64, bool>) -> bool {
        let current_info = self.level_info.load();
        if !current_info.is_game_rule_enabled(rule) {
            warn!("Tried to set invalid game rule '{rule}' to value '{value}'");
            return false;
        }
        let mut new_info = (**current_info).clone();
        match (new_info.game_rules.get_mut(rule), value) {
            (GameRuleValue::Int(target), GameRuleValue::Int(val)) => {
                if rule
                    .int_bounds()
                    .is_some_and(|(min, max)| !(i64::from(min)..=i64::from(max)).contains(&val))
                {
                    warn!("Game rule {rule} value {val} is out of range");
                    return false;
                }
                *target = val;
            }
            (GameRuleValue::Bool(target), GameRuleValue::Bool(val)) => {
                *target = val;
            }
            _ => return false,
        }
        let bedrock_rules = Self::bedrock_game_rules_for(&new_info.game_rules);
        self.level_info.store(Arc::new(new_info));
        self.broadcast_bedrock_all(&CGamerulesChanged {
            rule_data: bedrock_rules,
        });
        if *rule == GameRule::AdvanceTime {
            let level_time = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            level_time.send_time(self);
        }
        true
    }

    pub fn is_spawning_monsters(&self) -> bool {
        let level_data = self.level_info.load();
        level_data.game_rules.spawn_mobs && level_data.game_rules.spawn_monsters
    }

    /// Returns whether monsters can be spawned in the world
    pub fn should_spawn_monsters(&self) -> bool {
        let level_data = self.level_info.load();
        level_data.game_rules.spawn_mobs
            && level_data.game_rules.spawn_monsters
            && level_data.difficulty != Difficulty::Peaceful
    }
}
