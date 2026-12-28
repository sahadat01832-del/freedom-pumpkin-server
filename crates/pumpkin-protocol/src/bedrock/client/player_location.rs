//! Bedrock `PlayerLocationPacket` (ID 326) used by the Locator Bar (1.26.60+ / 1.26.70, Protocol 2225/2259).
//! Official Mojang Bedrock wire format:
//!   - `target_actor_id`: `VarLong` (zigzag64 `ActorUniqueID`)
//!   - `location`: `oneOf` (`VarUInt` variant index + variant struct):
//!     - variant `0` (`CoordinatesLocation`):
//!       - `packet_type`: `VarInt(0)` (`PLAYER_LOCATION_COORDINATES`)
//!       - `position`: `Vec3<f32>` (LE floats)
//!     - variant `1` (`HiddenLocation`):
//!       - `packet_type`: `VarInt(1)` (`PLAYER_LOCATION_HIDE`)

use std::io::{Error, Write};

use pumpkin_macros::packet;
use pumpkin_util::math::vector3::Vector3;

use crate::{
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt},
    serial::PacketWrite,
};

pub const PLAYER_LOCATION_COORDINATES: i32 = 0;
pub const PLAYER_LOCATION_HIDE: i32 = 1;

#[packet(326)]
pub struct CPlayerLocation {
    pub target_actor_id: VarLong,
    pub position: Option<Vector3<f32>>,
}

impl CPlayerLocation {
    #[must_use]
    pub const fn coordinates(actor_unique_id: i64, position: Vector3<f32>) -> Self {
        Self {
            target_actor_id: VarLong(actor_unique_id),
            position: Some(position),
        }
    }

    #[must_use]
    pub const fn hide(actor_unique_id: i64) -> Self {
        Self {
            target_actor_id: VarLong(actor_unique_id),
            position: None,
        }
    }
}

impl PacketWrite for CPlayerLocation {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        self.target_actor_id.write(writer)?;
        match self.position {
            Some(pos) => {
                VarUInt(0).write(writer)?;
                VarInt(PLAYER_LOCATION_COORDINATES).write(writer)?;
                pos.write(writer)?;
            }
            None => {
                VarUInt(1).write(writer)?;
                VarInt(PLAYER_LOCATION_HIDE).write(writer)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hide_writes_actor_id_then_variant_1_and_hide_type() {
        let mut buf = Vec::new();
        CPlayerLocation::hide(1).write(&mut buf).unwrap();
        // actor_id=1 (zigzag64: 0x02), oneOf variant=1 (VarUInt: 0x01), type=1 (zigzag32: 0x02)
        assert_eq!(buf, vec![0x02, 0x01, 0x02]);
    }

    #[test]
    fn coordinates_writes_actor_id_variant_0_type_0_and_vec3() {
        let mut buf = Vec::new();
        CPlayerLocation::coordinates(1, Vector3::new(1.0, 2.0, 3.0))
            .write(&mut buf)
            .unwrap();
        let mut expected = vec![0x02, 0x00, 0x00];
        expected.extend_from_slice(&1.0f32.to_le_bytes());
        expected.extend_from_slice(&2.0f32.to_le_bytes());
        expected.extend_from_slice(&3.0f32.to_le_bytes());
        assert_eq!(buf, expected);
    }
}
