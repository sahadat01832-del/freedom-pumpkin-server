//! Native Rust Java multi-version bridge backed by `pumpkin-java-multiversion`.
//! Translates Java 1.7.2 – 26.4.1 directly inside `libpumpkin.so` (zero JVM, zero WASM).
//! Outgoing chunk translation runs AFTER Anti-Xray chunk serialization so buried ores
//! stay masked and revealed blocks update cleanly with zero ghost blocks.

use bytes::Bytes;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_java_multiversion::native_api::{self, JavaConnectionState};
use pumpkin_protocol::ConnectionState;
use pumpkin_util::version::JavaMinecraftVersion;

#[inline]
pub fn is_enabled() -> bool {
    crate::pocket::POCKET.cfg().multiversion_enabled
}

#[inline]
pub fn admits_protocol(protocol: u32) -> bool {
    is_enabled() && native_api::admits_protocol(protocol)
}

#[inline]
pub const fn map_state(state: ConnectionState) -> Option<JavaConnectionState> {
    match state {
        ConnectionState::HandShake => Some(JavaConnectionState::Handshake),
        ConnectionState::Status => Some(JavaConnectionState::Status),
        ConnectionState::Login => Some(JavaConnectionState::Login),
        ConnectionState::Config => Some(JavaConnectionState::Config),
        ConnectionState::Play => Some(JavaConnectionState::Play),
        ConnectionState::Transfer => None,
    }
}

pub fn translate_connection_incoming(
    state: ConnectionState,
    packet_id: i32,
    payload: &[u8],
    version: JavaMinecraftVersion,
) -> Option<Option<(i32, Bytes)>> {
    if !is_enabled() || version == CURRENT_MC_VERSION {
        return None;
    }
    let jstate = map_state(state)?;
    native_api::translate_connection_incoming(jstate, packet_id, payload, version)
        .map(|opt| opt.map(|(id, data)| (id, Bytes::from(data))))
}

pub fn translate_connection_outgoing(
    state: ConnectionState,
    packet_id: i32,
    payload: &[u8],
    version: JavaMinecraftVersion,
) -> Option<Option<(i32, Bytes)>> {
    if !is_enabled() || version == CURRENT_MC_VERSION {
        return None;
    }
    let jstate = map_state(state)?;
    native_api::translate_connection_outgoing(jstate, packet_id, payload, version)
        .map(|opt| opt.map(|(id, data)| (id, Bytes::from(data))))
}

pub fn translate_play_incoming(
    packet_id: i32,
    payload: &[u8],
    version: JavaMinecraftVersion,
    player_rot: impl FnOnce() -> (f32, f32),
) -> Option<Option<(i32, Bytes)>> {
    if !is_enabled() || version == CURRENT_MC_VERSION {
        return None;
    }
    native_api::translate_play_incoming(packet_id, payload, version, player_rot)
        .map(|opt| opt.map(|(id, data)| (id, Bytes::from(data))))
}

pub fn translate_play_outgoing(
    viewer_id: u128,
    packet_id: i32,
    payload: &[u8],
    version: JavaMinecraftVersion,
) -> Option<(Option<(i32, Bytes)>, Vec<(i32, Bytes)>)> {
    if !is_enabled() || version == CURRENT_MC_VERSION {
        return None;
    }
    native_api::translate_play_outgoing(viewer_id, packet_id, payload, version).map(
        |(primary, extras)| {
            (
                primary.map(|(id, data)| (id, Bytes::from(data))),
                extras.into_iter().map(|(id, data)| (id, Bytes::from(data))).collect(),
            )
        },
    )
}

#[inline]
pub fn forget_viewer(viewer_id: u128) {
    native_api::forget_viewer(viewer_id);
}
