use std::io::Write;

use crate::ser::NetworkWriteExt;
use crate::{ClientPacket, VarInt, WritingError};
use pumpkin_data::packet::clientbound::play::WAYPOINT;
use pumpkin_macros::java_packet;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::version::JavaMinecraftVersion;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum WaypointOperation {
    Track = 0,
    Untrack = 1,
    Update = 2,
}

#[derive(Clone, Debug)]
pub enum WaypointTarget {
    Position(BlockPos),
    Chunk { x: i32, z: i32 },
    Azimuth(f32),
    Empty,
}

#[derive(Clone, Debug)]
pub struct WaypointIcon<'a> {
    pub style: Option<&'a str>,
    pub color: i32,
}

#[derive(Clone, Debug)]
pub struct TrackedWaypoint<'a> {
    pub identifier: Uuid,
    pub icon: Option<WaypointIcon<'a>>,
    pub target: WaypointTarget,
}

impl TrackedWaypoint<'_> {
    #[must_use]
    pub const fn empty(identifier: Uuid) -> Self {
        Self {
            identifier,
            icon: None,
            target: WaypointTarget::Empty,
        }
    }

    #[must_use]
    pub const fn set_position(
        identifier: Uuid,
        icon: Option<WaypointIcon<'_>>,
        position: BlockPos,
    ) -> TrackedWaypoint<'_> {
        TrackedWaypoint {
            identifier,
            icon,
            target: WaypointTarget::Position(position),
        }
    }
}

/// Syncs tracked waypoints (`ClientboundTrackedWaypointPacket`) to client.
#[java_packet(WAYPOINT)]
pub struct CWaypoint<'a> {
    pub operation: WaypointOperation,
    pub waypoint: TrackedWaypoint<'a>,
}

impl<'a> CWaypoint<'a> {
    #[must_use]
    pub const fn new(operation: WaypointOperation, waypoint: TrackedWaypoint<'a>) -> Self {
        Self {
            operation,
            waypoint,
        }
    }

    #[must_use]
    pub const fn remove(identifier: Uuid) -> Self {
        Self {
            operation: WaypointOperation::Untrack,
            waypoint: TrackedWaypoint::empty(identifier),
        }
    }

    #[must_use]
    pub const fn add_position(
        identifier: Uuid,
        icon: Option<WaypointIcon<'a>>,
        position: BlockPos,
    ) -> Self {
        Self {
            operation: WaypointOperation::Track,
            waypoint: TrackedWaypoint::set_position(identifier, icon, position),
        }
    }

    #[must_use]
    pub const fn update_position(
        identifier: Uuid,
        icon: Option<WaypointIcon<'a>>,
        position: BlockPos,
    ) -> Self {
        Self {
            operation: WaypointOperation::Update,
            waypoint: TrackedWaypoint::set_position(identifier, icon, position),
        }
    }
}

impl ClientPacket for CWaypoint<'_> {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        // Wire format for Java 1.21.6–1.21.11+ (`ClientboundTrackedWaypointPacket`):
        // 1. Operation (TRACK = 0, UNTRACK = 1, UPDATE = 2)
        write.write_var_int(&VarInt(self.operation as i32))?;

        // 2. TrackedWaypoint Identifier: Either<UUID, String> (bool true = UUID)
        write.write_bool(true)?;
        write.write_uuid(&self.waypoint.identifier)?;

        // 3. Waypoint Icon: always present -> style (String ResourceLocation) + optional RGB (u8, u8, u8)
        let style_str = self
            .waypoint
            .icon
            .as_ref()
            .and_then(|i| i.style)
            .unwrap_or("minecraft:default");
        if style_str.contains(':') {
            write.write_string(style_str)?;
        } else {
            let formatted = format!("minecraft:{style_str}");
            write.write_string(&formatted)?;
        }
        if let Some(ref icon) = self.waypoint.icon {
            write.write_bool(true)?;
            let r = ((icon.color >> 16) & 0xFF) as u8;
            let g = ((icon.color >> 8) & 0xFF) as u8;
            let b = (icon.color & 0xFF) as u8;
            write.write_u8(r)?;
            write.write_u8(g)?;
            write.write_u8(b)?;
        } else {
            write.write_bool(false)?;
        }

        // 4. Waypoint Target Payload (0 = empty, 1 = vec3i, 2 = chunk, 3 = azimuth)
        match &self.waypoint.target {
            WaypointTarget::Empty => {
                write.write_var_int(&VarInt(0))?;
            }
            WaypointTarget::Position(pos) => {
                write.write_var_int(&VarInt(1))?;
                write.write_var_int(&VarInt(pos.0.x))?;
                write.write_var_int(&VarInt(pos.0.y))?;
                write.write_var_int(&VarInt(pos.0.z))?;
            }
            WaypointTarget::Chunk { x, z } => {
                write.write_var_int(&VarInt(2))?;
                write.write_var_int(&VarInt(*x))?;
                write.write_var_int(&VarInt(*z))?;
            }
            WaypointTarget::Azimuth(angle) => {
                write.write_var_int(&VarInt(3))?;
                write.write_f32_be(*angle)?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_track_position_matching_java_1_21_11_schema() {
        let uuid = Uuid::from_u128(0x01020304_0506_0708_090a_0b0c0d0e0f10);
        let pkt = CWaypoint::add_position(
            uuid,
            Some(WaypointIcon {
                style: None,
                color: 0x00FF_8040,
            }),
            BlockPos::new(5, 73, 27),
        );
        let mut out = Vec::new();
        pkt.write_packet_data(&mut out, &JavaMinecraftVersion::V_1_21_11)
            .unwrap();
        // op=0, hasUUID=true, 16-byte UUID, len=17 + "minecraft:default", hasColor=true, RGB, type=1(vec3i), 3x varint
        assert_eq!(out[0], 0);
        assert_eq!(out[1], 1);
        assert_eq!(&out[2..18], uuid.as_bytes());
        assert_eq!(out[18], 17);
        assert_eq!(&out[19..36], b"minecraft:default");
        assert_eq!(out[36], 1);
        assert_eq!(&out[37..40], &[0xFF, 0x80, 0x40]);
        assert_eq!(out[40], 1); // vec3i type id
        assert_eq!(&out[41..], &[5, 73, 27]);
    }

    #[test]
    fn encodes_untrack_empty_matching_java_1_21_11_schema() {
        let uuid = Uuid::nil();
        let pkt = CWaypoint::remove(uuid);
        let mut out = Vec::new();
        pkt.write_packet_data(&mut out, &JavaMinecraftVersion::V_1_21_11)
            .unwrap();
        assert_eq!(out[0], 1); // untrack
        assert_eq!(out[1], 1); // hasUUID
        assert_eq!(&out[2..18], &[0u8; 16]);
        assert_eq!(out[18], 17);
        assert_eq!(&out[19..36], b"minecraft:default");
        assert_eq!(out[36], 0); // no color
        assert_eq!(out[37], 0); // empty target
        assert_eq!(out.len(), 38);
    }
}
