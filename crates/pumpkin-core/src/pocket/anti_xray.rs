//! Fast Rust chunk-layer Anti-Xray + Deep Underground Section Culling.
//! Works for both Java (`CChunkData`) and Bedrock (`CLevelChunk`) outbound packets.
//!
//! 1. Buried Block Masking: hidden ores/chests/spawners surrounded by 6 opaque full cubes
//!    are masked as `stone` (Y >= 0) or `deepslate` (Y < 0), lowering block entropy and packet size.
//! 2. Deep Underground Section Culling: when a player is near/above the surface (`player_y >= surface_y`),
//!    sections completely below `cull_y` are emitted as a single-value solid `stone`/`deepslate` palette.

use pumpkin_data::{Block, BlockState, BlockStateId};
use pumpkin_world::chunk::palette::BlockPalette;
use std::sync::LazyLock;

const MAX_STATE_ID: usize = 32768;

pub struct XrayLookup {
    pub stone_id: u16,
    pub deepslate_id: u16,
    pub stone_be_id: u32,
    pub deepslate_be_id: u32,
    sensitive_blocks: Vec<bool>,
}

pub static XRAY_LOOKUP: LazyLock<XrayLookup> = LazyLock::new(|| {
    let stone_id = Block::STONE.default_state.id.as_u16();
    let deepslate_id = Block::DEEPSLATE.default_state.id.as_u16();
    let stone_be_id = BlockState::to_be_network_id(Block::STONE.default_state.id);
    let deepslate_be_id = BlockState::to_be_network_id(Block::DEEPSLATE.default_state.id);

    let sensitive_block_list: &[&Block] = &[
        &Block::COAL_ORE,
        &Block::DEEPSLATE_COAL_ORE,
        &Block::IRON_ORE,
        &Block::DEEPSLATE_IRON_ORE,
        &Block::COPPER_ORE,
        &Block::DEEPSLATE_COPPER_ORE,
        &Block::GOLD_ORE,
        &Block::DEEPSLATE_GOLD_ORE,
        &Block::NETHER_GOLD_ORE,
        &Block::REDSTONE_ORE,
        &Block::DEEPSLATE_REDSTONE_ORE,
        &Block::LAPIS_ORE,
        &Block::DEEPSLATE_LAPIS_ORE,
        &Block::DIAMOND_ORE,
        &Block::DEEPSLATE_DIAMOND_ORE,
        &Block::EMERALD_ORE,
        &Block::DEEPSLATE_EMERALD_ORE,
        &Block::NETHER_QUARTZ_ORE,
        &Block::ANCIENT_DEBRIS,
        &Block::GILDED_BLACKSTONE,
        &Block::BUDDING_AMETHYST,
        &Block::CHEST,
        &Block::TRAPPED_CHEST,
        &Block::ENDER_CHEST,
        &Block::BARREL,
        &Block::SPAWNER,
        &Block::RAW_IRON_BLOCK,
        &Block::RAW_GOLD_BLOCK,
        &Block::RAW_COPPER_BLOCK,
    ];

    let mut sensitive_blocks = vec![false; MAX_STATE_ID];
    for block in sensitive_block_list {
        for state in block.states {
            let idx = state.id.as_u16() as usize;
            if idx < MAX_STATE_ID {
                sensitive_blocks[idx] = true;
            }
        }
    }

    XrayLookup {
        stone_id,
        deepslate_id,
        stone_be_id,
        deepslate_be_id,
        sensitive_blocks,
    }
});

#[inline]
pub fn is_sensitive(state_id: BlockStateId) -> bool {
    let idx = state_id.as_u16() as usize;
    idx < MAX_STATE_ID && XRAY_LOOKUP.sensitive_blocks[idx]
}

#[inline]
pub fn mask_block_for_y(world_y: i32) -> BlockStateId {
    if world_y < 0 {
        Block::DEEPSLATE.default_state.id
    } else {
        Block::STONE.default_state.id
    }
}

#[inline]
pub fn should_cull_deep_section(section_base_y: i32, cull_y: i32, player_y: Option<f64>, surface_y: i32) -> bool {
    let section_top_y = section_base_y + 15;
    if section_top_y > cull_y {
        return false;
    }
    match player_y {
        Some(py) => py >= f64::from(surface_y),
        // Initial spawn / unknown Y: cull deep sections by default until player descends.
        None => true,
    }
}

/// Returns a cloned masked `BlockPalette` ONLY if the section contains at least one
/// completely buried sensitive block (all 6 neighbors solid opaque full cubes).
/// Fast path returns `None` with zero allocations when nothing needs masking.
pub fn mask_buried_palette(palette: &BlockPalette, section_base_y: i32) -> Option<BlockPalette> {
    if matches!(palette, BlockPalette::Homogeneous(_)) {
        return None;
    }
    // Most sections have no sensitive blocks at all. Checking the section palette first
    // avoids millions of per-block lookups on the chunk encode hot path.
    if !palette.contains_matching(is_sensitive) {
        return None;
    }
    let mut cloned: Option<BlockPalette> = None;

    for y in 1..15usize {
        for z in 1..15usize {
            for x in 1..15usize {
                let id = palette.get(x, y, z);
                if !is_sensitive(id) {
                    continue;
                }
                let buried = palette.get(x - 1, y, z).is_solid_render()
                    && palette.get(x + 1, y, z).is_solid_render()
                    && palette.get(x, y - 1, z).is_solid_render()
                    && palette.get(x, y + 1, z).is_solid_render()
                    && palette.get(x, y, z - 1).is_solid_render()
                    && palette.get(x, y, z + 1).is_solid_render();
                if buried {
                    let target = cloned.get_or_insert_with(|| palette.clone());
                    let world_y = section_base_y + y as i32;
                    target.set(x, y, z, mask_block_for_y(world_y));
                }
            }
        }
    }

    cloned
}

/// Returns a single-value solid `stone` or `deepslate` palette representing a culled deep section.
#[inline]
pub fn solid_culled_palette(section_base_y: i32) -> BlockPalette {
    BlockPalette::Homogeneous(mask_block_for_y(section_base_y))
}
