#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    pub async fn handle_chat_command(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        command: &SChatCommand<'_>,
    ) {
        player.update_last_action_time();
        if player.check_chat_spam(server, crate::entity::player::SpamType::Command) {
            return;
        }
        // Keep a leading slash: a client typing `//wand` (WorldEdit style) sends `/wand`, and the
        // dispatcher decides itself whether that slash belongs to the command name or is a prefix.
        let command_str = command.command;
        if crate::pocket::POCKET.security.is_frozen(&player.gameprofile.id) {
            let trimmed = command_str.trim().trim_start_matches('/').to_ascii_lowercase();
            if !(trimmed == "pin" || trimmed.starts_with("pin ")) {
                player.send_system_message(&pumpkin_util::text::TextComponent::text(
                    "§eAccount locked. Run §a/pin <4-digit>§e first.",
                ));
                return;
            }
        }
        send_cancellable! {{
            server;
            PlayerCommandPreprocessEvent {
                player: player.clone(),
                command: command_str.to_string(),
                cancelled: false
            };

            'after: {
                let command = event.command;
                if crate::pocket::features::dispatch_command(server, player, &command) {
                    return;
                }
                let dispatcher = server.command_dispatcher.load();
                dispatcher.handle_command(
                    &player.get_command_source(server),
                    &command,
                );

                if server.advanced_config.commands.log_console {
                    info!(
                        "Player ({}): executed command /{}",
                        player.gameprofile.name,
                        command
                    );
                }
            }
        }}
    }
}
