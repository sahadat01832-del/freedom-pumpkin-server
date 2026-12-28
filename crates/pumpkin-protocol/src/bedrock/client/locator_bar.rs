//! Bedrock `LocatorBarPacket` (ID 341) used by the Locator Bar (1.26.20+ / 1.26.70, Protocol 975–2259).
//! Wire format verified against Mojang Bedrock Protocol Docs (`locator-bar-packet`)
//! and CloudburstMC `LocatorBarSerializer_v975` / GeyserMC `GeyserWaypoint`.

use std::io::{Error, Write};

use pumpkin_macros::packet;
use pumpkin_util::math::{vector2::Vector2, vector3::Vector3};
use uuid::Uuid;

use crate::{
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt},
    serial::PacketWrite,
};

pub const WAYPOINT_UPDATE_WORLD_POS: u32 = 1 << 0;
pub const WAYPOINT_UPDATE_IS_VISIBLE: u32 = 1 << 1;
pub const WAYPOINT_UPDATE_TEXTURE_PATH: u32 = 1 << 2;
pub const WAYPOINT_UPDATE_ICON_SIZE: u32 = 1 << 3;
pub const WAYPOINT_UPDATE_COLOR: u32 = 1 << 4;
pub const WAYPOINT_UPDATE_CLIENT_POSITION_AUTHORITY: u32 = 1 << 5;
pub const WAYPOINT_UPDATE_ALL: u32 = 0b11_1111;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LocatorBarAction {
    None = 0,
    Add = 1,
    Remove = 2,
    Update = 3,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LocatorBarWorldPosition {
    pub position: Vector3<f32>,
    pub dimension: VarInt,
}

impl PacketWrite for LocatorBarWorldPosition {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        self.position.write(writer)?;
        self.dimension.write(writer)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocatorBarWaypoint {
    pub update_flag: u32,
    pub is_visible: Option<bool>,
    pub world_position: Option<LocatorBarWorldPosition>,
    pub texture_path: Option<String>,
    pub icon_size: Option<Vector2<f32>>,
    /// Packed ARGB (`0xFFRRGGBB`), serialized as little-endian `i32`.
    pub color: Option<i32>,
    pub client_position_authority: Option<bool>,
    pub actor_unique_id: Option<VarLong>,
}

impl PacketWrite for LocatorBarWaypoint {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        self.update_flag.write(writer)?;
        self.is_visible.write(writer)?;
        self.world_position.write(writer)?;
        self.texture_path.write(writer)?;
        self.icon_size.write(writer)?;
        self.color.write(writer)?;
        self.client_position_authority.write(writer)?;
        self.actor_unique_id.write(writer)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocatorBarWaypointPayload {
    pub group_handle: Uuid,
    pub waypoint: LocatorBarWaypoint,
    pub action: LocatorBarAction,
}

fn write_bedrock_uuid<W: Write>(uuid: &Uuid, writer: &mut W) -> Result<(), Error> {
    let b = uuid.as_bytes();
    let msb = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    let lsb = u64::from_be_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]);
    msb.write(writer)?;
    lsb.write(writer)
}

impl PacketWrite for LocatorBarWaypointPayload {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        write_bedrock_uuid(&self.group_handle, writer)?;
        self.waypoint.write(writer)?;
        (self.action as u8).write(writer)
    }
}

#[packet(341)]
#[derive(Clone, Debug, PartialEq)]
pub struct CLocatorBar {
    pub waypoints: Vec<LocatorBarWaypointPayload>,
}

impl CLocatorBar {
    #[must_use]
    pub fn add(
        group_handle: Uuid,
        position: Vector3<f32>,
        dimension_id: i32,
        texture_path: String,
        icon_size: Vector2<f32>,
        color_argb: i32,
        actor_unique_id: Option<i64>,
    ) -> Self {
        Self {
            waypoints: vec![LocatorBarWaypointPayload {
                group_handle,
                waypoint: LocatorBarWaypoint {
                    update_flag: WAYPOINT_UPDATE_ALL,
                    is_visible: Some(true),
                    world_position: Some(LocatorBarWorldPosition {
                        position,
                        dimension: VarInt(dimension_id),
                    }),
                    texture_path: Some(texture_path),
                    icon_size: Some(icon_size),
                    color: Some(color_argb),
                    client_position_authority: Some(actor_unique_id.is_some()),
                    actor_unique_id: actor_unique_id.map(VarLong),
                },
                action: LocatorBarAction::Add,
            }],
        }
    }

    #[must_use]
    pub fn update(
        group_handle: Uuid,
        position: Vector3<f32>,
        dimension_id: i32,
        texture_path: String,
        icon_size: Vector2<f32>,
    ) -> Self {
        Self {
            waypoints: vec![LocatorBarWaypointPayload {
                group_handle,
                waypoint: LocatorBarWaypoint {
                    update_flag: WAYPOINT_UPDATE_WORLD_POS
                        | WAYPOINT_UPDATE_TEXTURE_PATH
                        | WAYPOINT_UPDATE_ICON_SIZE,
                    is_visible: None,
                    world_position: Some(LocatorBarWorldPosition {
                        position,
                        dimension: VarInt(dimension_id),
                    }),
                    texture_path: Some(texture_path),
                    icon_size: Some(icon_size),
                    color: None,
                    client_position_authority: None,
                    actor_unique_id: None,
                },
                action: LocatorBarAction::Update,
            }],
        }
    }

    #[must_use]
    pub fn remove(group_handle: Uuid) -> Self {
        Self {
            waypoints: vec![LocatorBarWaypointPayload {
                group_handle,
                waypoint: LocatorBarWaypoint {
                    update_flag: 0,
                    is_visible: None,
                    world_position: None,
                    texture_path: None,
                    icon_size: None,
                    color: None,
                    client_position_authority: None,
                    actor_unique_id: None,
                },
                action: LocatorBarAction::Remove,
            }],
        }
    }
}

impl PacketWrite for CLocatorBar {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        VarUInt(self.waypoints.len() as u32).write(writer)?;
        for wp in &self.waypoints {
            wp.write(writer)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_encodes_count_uuid_zero_flag_seven_nones_and_remove_action() {
        let mut buf = Vec::new();
        CLocatorBar::remove(Uuid::nil()).write(&mut buf).unwrap();
        // len=1 (1B) + uuid=0 (16B) + update_flag=0 (4B) + 7x false (7B) + action=2 (1B) = 29B
        assert_eq!(buf.len(), 29);
        assert_eq!(buf[0], 1);
        assert_eq!(&buf[1..17], &[0u8; 16]);
        assert_eq!(&buf[17..21], &[0, 0, 0, 0]);
        assert_eq!(&buf[21..28], &[0u8; 7]);
        assert_eq!(buf[28], LocatorBarAction::Remove as u8);
    }

    #[test]
    fn add_encodes_all_fields_in_v975_order() {
        let mut buf = Vec::new();
        CLocatorBar::add(
            Uuid::nil(),
            Vector3::new(1.0, 64.0, -2.0),
            0,
            "textures/ui/locator_bar_dot_0".to_string(),
            Vector2::new(1.0, 1.0),
            0xFFAA_BBCCu32 as i32,
            Some(5),
        )
        .write(&mut buf)
        .unwrap();
        assert_eq!(buf[0], 1);
        assert_eq!(&buf[17..21], &WAYPOINT_UPDATE_ALL.to_le_bytes());
        assert_eq!(buf[21], 1); // is_visible present
        assert_eq!(buf[22], 1); // is_visible = true
        assert_eq!(*buf.last().unwrap(), LocatorBarAction::Add as u8);
    }
}
