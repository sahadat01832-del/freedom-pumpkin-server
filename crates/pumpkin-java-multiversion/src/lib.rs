pub mod legacy;
pub mod packet;
#[cfg(test)]
mod reference;
pub mod remap;
pub mod tag;
pub mod translate;

/// Zero-WASM native API for embedding Java multi-version translation directly in `pumpkin-core`.
pub mod native_api {
    use pumpkin_data::packet::CURRENT_MC_VERSION;
    use pumpkin_util::version::JavaMinecraftVersion;

    use crate::legacy::ids;
    use crate::packet::shares_current_layouts;
    pub use crate::packet::translator::{JavaConnectionState, PacketTranslator};
    use crate::translate::{chunk, entity_data, tags};

    /// Oldest client with chunks, player info and entity data translated.
    pub const OLDEST_SUPPORTED: JavaMinecraftVersion = JavaMinecraftVersion::V_1_7_2;

    /// Returns true if this protocol number is supported by `pumpkin-java-multiversion`.
    #[must_use]
    pub fn admits_protocol(protocol: u32) -> bool {
        let ver = JavaMinecraftVersion::from_protocol(protocol);
        ver != JavaMinecraftVersion::Unknown
            && ver >= OLDEST_SUPPORTED
            && ver != CURRENT_MC_VERSION
            && crate::legacy::KNOWN_VERSIONS.contains(&ver)
    }

    /// Rewrites a serverbound play packet from an older client into the current 26.4.1 layout.
    /// Returns `Some(Some((id, payload)))` when translated, `Some(None)` to drop, `None` when unchanged.
    pub fn translate_play_incoming(
        packet_id: i32,
        payload: &[u8],
        version: JavaMinecraftVersion,
        player_rot: impl FnOnce() -> (f32, f32),
    ) -> Option<Option<(i32, Vec<u8>)>> {
        if version == CURRENT_MC_VERSION {
            return None;
        }
        Some(PacketTranslator::translate_incoming_packet(
            packet_id, payload, version, player_rot,
        ))
    }

    /// Rewrites a clientbound play packet into the client's expected version layout.
    /// Returns `None` when unchanged, `Some((None, extras))` to drop primary,
    /// or `Some((Some((id, payload)), extras))` when translated.
    pub fn translate_play_outgoing(
        viewer_id: u128,
        packet_id: i32,
        payload: &[u8],
        version: JavaMinecraftVersion,
    ) -> Option<(Option<(i32, Vec<u8>)>, Vec<(i32, Vec<u8>)>)> {
        if shares_current_layouts(version) {
            return None;
        }
        let is_join = packet_id == ids::clientbound::play::LOGIN.current();
        if is_join {
            entity_data::join_viewer(viewer_id);
        }
        let chunk_payload =
            (packet_id == ids::clientbound::play::LEVEL_CHUNK_WITH_LIGHT.current())
                .then(|| payload.to_vec());

        let primary = entity_data::for_viewer(viewer_id, || {
            PacketTranslator::translate_outgoing_packet(packet_id, payload, version)
        });

        let mut extras = Vec::new();
        if is_join
            && primary.is_some()
            && let Some(tag_payload) = tags::join_tags(version)
            && let Some(tag_id) = PacketTranslator::translate_clientbound_packet_id(
                ids::clientbound::play::UPDATE_TAGS.current(),
                version,
            )
        {
            extras.push((tag_id, tag_payload));
        }
        if primary.is_some()
            && let Some(original) = chunk_payload
            && let Some(light_payload) = chunk::light_from_current(&original, version)
            && let Some(light_id) = PacketTranslator::translate_clientbound_packet_id(
                ids::clientbound::play::LIGHT_UPDATE.current(),
                version,
            )
        {
            extras.push((light_id, light_payload));
        }
        Some((primary, extras))
    }

    /// Rewrites a serverbound pre-play (Status/Login/Config) packet to current layout.
    pub fn translate_connection_incoming(
        state: JavaConnectionState,
        packet_id: i32,
        payload: &[u8],
        version: JavaMinecraftVersion,
    ) -> Option<Option<(i32, Vec<u8>)>> {
        if shares_current_layouts(version) {
            return None;
        }
        Some(PacketTranslator::translate_connection_incoming(
            state, packet_id, payload, version,
        ))
    }

    /// Rewrites a clientbound pre-play (Status/Login/Config) packet to client layout.
    pub fn translate_connection_outgoing(
        state: JavaConnectionState,
        packet_id: i32,
        payload: &[u8],
        version: JavaMinecraftVersion,
    ) -> Option<Option<(i32, Vec<u8>)>> {
        if shares_current_layouts(version) {
            return None;
        }
        Some(PacketTranslator::translate_connection_outgoing(
            state, packet_id, payload, version,
        ))
    }

    /// Drops per-player translation state when a client disconnects.
    pub fn forget_viewer(viewer_id: u128) {
        entity_data::forget_viewer(viewer_id);
    }
}

#[cfg(feature = "wasm-plugin")]
mod wasm_plugin {
    use pumpkin_plugin_api::{
        Context, EventRef, Plugin, PluginMetadata, Server,
        events::{
            EventHandler, EventKind, EventPriority, JavaConnectionPacketReceivedEvent,
            JavaConnectionPacketSentEvent, PacketReceivedEvent, PacketSentEvent, PlayerLeaveEvent,
        },
        events_wit::RawPacket,
        player::Player,
        register_plugin,
    };

    use crate::legacy::ids;
    use crate::packet::shares_current_layouts;
    use crate::packet::translator::{
        PacketTranslator, from_wasm_java_version, to_wasm_java_version,
    };
    use crate::translate::{chunk, entity_data, tags};
    use pumpkin_data::packet::CURRENT_MC_VERSION;
    use pumpkin_util::version::JavaMinecraftVersion;

    const OLDEST_SUPPORTED: JavaMinecraftVersion = JavaMinecraftVersion::V_1_7_2;

    pub struct MultiVersionPlugin;

    impl Plugin for MultiVersionPlugin {
        fn new() -> Self {
            Self
        }

        fn metadata(&self) -> PluginMetadata {
            PluginMetadata {
                name: "pumpkin-java-multiversion".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                authors: vec!["Pumpkin Developer".into()],
                description: "Multi-version Java Edition protocol translation plugin for Pumpkin."
                    .into(),
                dependencies: vec![],
                permissions: vec![],
            }
        }

        async fn on_load(&self, context: Context) -> Result<(), String> {
            let versions: Vec<_> = crate::legacy::KNOWN_VERSIONS
                .iter()
                .filter(|&&version| version >= OLDEST_SUPPORTED && version != CURRENT_MC_VERSION)
                .map(|&version| to_wasm_java_version(version))
                .collect();
            context.register_java_versions(&versions);
            context.register_event_handler::<PacketReceivedEvent, _>(
                PacketReceivedHandler,
                EventPriority::Highest,
                true,
            );
            context.register_event_handler::<PacketSentEvent, _>(
                PacketSentHandler,
                EventPriority::Lowest,
                true,
            );
            context.register_event_handler::<JavaConnectionPacketReceivedEvent, _>(
                JavaConnectionPacketReceivedHandler,
                EventPriority::Highest,
                true,
            );
            context.register_event_handler::<JavaConnectionPacketSentEvent, _>(
                JavaConnectionPacketSentHandler,
                EventPriority::Lowest,
                true,
            );
            context.register_event_handler::<PlayerLeaveEvent, _>(
                PlayerLeaveHandler,
                EventPriority::Lowest,
                false,
            );
            Ok(())
        }

        async fn on_unload(&self, _context: Context) -> Result<(), String> {
            Ok(())
        }
    }

    struct PacketReceivedHandler;
    impl EventHandler<PacketReceivedEvent> for PacketReceivedHandler {
        async fn handle(&self, _server: Server, event: EventRef<'_, PacketReceivedEvent>) {
            translate_event(&event, translate_received);
        }
    }

    fn translate_received(event: &mut PacketReceivedEvent) -> bool {
        if let Some(java_player) = event.player.as_java() {
            let version = from_wasm_java_version(java_player.get_version());
            if version == CURRENT_MC_VERSION {
                return false;
            }
            match PacketTranslator::translate_incoming_packet(
                event.packet_id,
                &event.raw_payload,
                version,
                || (event.player.get_yaw(), event.player.get_pitch()),
            ) {
                Some((new_id, new_payload)) => {
                    event.packet_id = new_id;
                    event.raw_payload = new_payload;
                }
                None => event.cancelled = true,
            }
            return true;
        }
        false
    }

    struct PacketSentHandler;
    impl EventHandler<PacketSentEvent> for PacketSentHandler {
        async fn handle(&self, _server: Server, event: EventRef<'_, PacketSentEvent>) {
            translate_event(&event, translate_sent);
        }
    }

    fn translate_sent(event: &mut PacketSentEvent) -> bool {
        if let Some(java_player) = event.player.as_java() {
            let version = from_wasm_java_version(java_player.get_version());
            if shares_current_layouts(version) {
                return false;
            }
            let is_join = event.packet_id == ids::clientbound::play::LOGIN.current();
            if is_join {
                entity_data::join_viewer(viewer(&event.player));
            }
            let chunk_payload = (event.packet_id
                == ids::clientbound::play::LEVEL_CHUNK_WITH_LIGHT.current())
            .then(|| event.raw_payload.clone());
            match entity_data::for_viewer(viewer(&event.player), || {
                PacketTranslator::translate_outgoing_packet(
                    event.packet_id,
                    &event.raw_payload,
                    version,
                )
            }) {
                Some((new_id, new_payload)) => {
                    event.packet_id = new_id;
                    event.raw_payload = new_payload;
                }
                None => event.cancelled = true,
            }
            if is_join
                && !event.cancelled
                && let Some(payload) = tags::join_tags(version)
                && let Some(packet_id) = PacketTranslator::translate_clientbound_packet_id(
                    ids::clientbound::play::UPDATE_TAGS.current(),
                    version,
                )
            {
                event.extra_packets.push(RawPacket { packet_id, payload });
            }
            if !event.cancelled
                && let Some(original) = chunk_payload
                && let Some(light_payload) = chunk::light_from_current(&original, version)
                && let Some(packet_id) = PacketTranslator::translate_clientbound_packet_id(
                    ids::clientbound::play::LIGHT_UPDATE.current(),
                    version,
                )
            {
                event.extra_packets.push(RawPacket {
                    packet_id,
                    payload: light_payload,
                });
            }
            return true;
        }
        false
    }

    fn translate_event<E: EventKind>(event: &EventRef<'_, E>, translate: fn(&mut E) -> bool) {
        let Ok(mut data) = event.get() else {
            return;
        };
        if translate(&mut data) && event.set(data).is_err() {
            tracing::warn!("Translated packet could not be written back to the event");
        }
    }

    fn viewer(player: &Player) -> u128 {
        let id = player.get_id();
        (u128::from(id.high) << 64) | u128::from(id.low)
    }

    struct PlayerLeaveHandler;
    impl EventHandler<PlayerLeaveEvent> for PlayerLeaveHandler {
        async fn handle(&self, _server: Server, event: EventRef<'_, PlayerLeaveEvent>) {
            if let Ok(event) = event.get() {
                entity_data::forget_viewer(viewer(&event.player));
            }
        }
    }

    struct JavaConnectionPacketReceivedHandler;
    impl EventHandler<JavaConnectionPacketReceivedEvent> for JavaConnectionPacketReceivedHandler {
        async fn handle(
            &self,
            _server: Server,
            event: EventRef<'_, JavaConnectionPacketReceivedEvent>,
        ) {
            translate_event(&event, translate_connection_received);
        }
    }

    fn translate_connection_received(event: &mut JavaConnectionPacketReceivedEvent) -> bool {
        let version = from_wasm_java_version(event.version);
        if shares_current_layouts(version) {
            return false;
        }
        match PacketTranslator::translate_connection_incoming(
            event.state,
            event.packet_id,
            &event.raw_payload,
            version,
        ) {
            Some((new_id, new_payload)) => {
                event.packet_id = new_id;
                event.raw_payload = new_payload;
            }
            None => event.cancelled = true,
        }
        true
    }

    struct JavaConnectionPacketSentHandler;
    impl EventHandler<JavaConnectionPacketSentEvent> for JavaConnectionPacketSentHandler {
        async fn handle(
            &self,
            _server: Server,
            event: EventRef<'_, JavaConnectionPacketSentEvent>,
        ) {
            translate_event(&event, translate_connection_sent);
        }
    }

    fn translate_connection_sent(event: &mut JavaConnectionPacketSentEvent) -> bool {
        let version = from_wasm_java_version(event.version);
        if shares_current_layouts(version) {
            return false;
        }
        match PacketTranslator::translate_connection_outgoing(
            event.state,
            event.packet_id,
            &event.raw_payload,
            version,
        ) {
            Some((client_id, payload)) => {
                event.packet_id = client_id;
                event.raw_payload = payload;
            }
            None => event.cancelled = true,
        }
        true
    }

    register_plugin!(MultiVersionPlugin);
}
