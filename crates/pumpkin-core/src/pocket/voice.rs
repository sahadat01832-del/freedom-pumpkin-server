//! Local position feed for the Pumpkin Voice relay (`127.0.0.1:24454`).
//! Every pocket runtime tick this sends online player positions over UDP (`PKT_POS`, 0x50)
//! so the relay can apply real 3D proximity, stereo pan and dimension isolation.

use std::net::UdpSocket;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::server::Server;

fn socket() -> Option<&'static UdpSocket> {
    static SOCK: OnceLock<Option<UdpSocket>> = OnceLock::new();
    SOCK.get_or_init(|| UdpSocket::bind("127.0.0.1:0").ok())
        .as_ref()
}

fn dimension_id(minecraft_name: &str) -> u8 {
    if minecraft_name.contains("nether") {
        1
    } else if minecraft_name.contains("end") {
        2
    } else {
        0
    }
}

/// Sends the current online player positions to the voice relay.
/// Does nothing when no players are online or the relay address is invalid.
pub fn push_positions(server: &std::sync::Arc<Server>) {
    let Some(sock) = socket() else { return };
    let target = std::env::var("PV_LOCAL_ADDR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1:24454".to_string());

    let players = server.get_all_players();
    if players.is_empty() {
        return;
    }

    let mut buf: Vec<u8> = Vec::with_capacity(512);
    buf.extend_from_slice(b"PV01");
    buf.push(0x50); // PKT_POS
    buf.push(0u8); // count placeholder
    let mut count = 0usize;
    for p in players.iter().take(64) {
        let name = &p.gameprofile.name;
        let nb = name.as_bytes();
        if nb.is_empty() || nb.len() > 32 || buf.len() + 2 + nb.len() + 17 > 512 {
            continue;
        }
        let pos = p.living_entity.entity.pos.load();
        let yaw = p.living_entity.entity.yaw.load();
        let dim = dimension_id(p.world().dimension.minecraft_name);
        buf.push(nb.len() as u8);
        buf.extend_from_slice(nb);
        buf.extend_from_slice(&(pos.x as f32).to_le_bytes());
        buf.extend_from_slice(&(pos.y as f32).to_le_bytes());
        buf.extend_from_slice(&(pos.z as f32).to_le_bytes());
        buf.extend_from_slice(&yaw.to_le_bytes());
        buf.push(dim);
        count += 1;
    }
    if count == 0 {
        return;
    }
    buf[5] = count as u8;
    let _ = sock.send_to(&buf, target);
}

const VOICE_AUTH_CHANNEL: &str = "freedomsmp:voice_auth";
const VOICE_CODE_TTL_SECS: u64 = 300;
const AUTO_PAIR_DEDUP_SECS: u64 = 15;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[must_use]
pub fn is_official_launcher_brand(brand: &str) -> bool {
    brand.trim().to_ascii_lowercase().starts_with("freedom-smp")
}

/// Checks whether a brand-triggered auto-pair should run right now (deduplicates
/// clients that send `minecraft:brand` in both Configuration and Play phases).
fn should_auto_pair_now(lower_name: &str, now: u64) -> bool {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    static RECENT: LazyLock<Mutex<HashMap<String, u64>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let Ok(mut map) = RECENT.lock() else {
        return true;
    };
    if let Some(&prev) = map.get(lower_name)
        && now.saturating_sub(prev) < AUTO_PAIR_DEDUP_SECS
    {
        return false;
    }
    if map.len() > 128 {
        map.retain(|_, ts| now.saturating_sub(*ts) < AUTO_PAIR_DEDUP_SECS);
    }
    map.insert(lower_name.to_owned(), now);
    true
}

/// Auto-pairs an official Freedom SMP Launcher player (Java brand `freedom-smp...`).
/// Generates or reuses a fresh 4-digit code using the exact KV keys of the `/voice`
/// feature script (`features/kv.json`), then pushes the code to the launcher over
/// `freedomsmp:voice_auth` so it can connect to voice without typing `/voice`.
pub async fn auto_pair_official_launcher(
    player: &std::sync::Arc<crate::entity::player::Player>,
    _server: &std::sync::Arc<Server>,
) {
    let name = player.gameprofile.name.clone();
    if name.is_empty() {
        return;
    }
    let now = now_secs();
    let lower = name.to_ascii_lowercase();
    if !should_auto_pair_now(&lower, now) {
        return;
    }
    let features = &crate::pocket::POCKET.features;

    let existing = features.kv_get(&format!("p:{lower}:voice_code"));
    let existing_ts: u64 = features
        .kv_get(&format!("p:{lower}:voice_code_ts"))
        .parse()
        .unwrap_or(0);
    let code = if existing.len() == 4
        && existing_ts > 0
        && now.saturating_sub(existing_ts) < VOICE_CODE_TTL_SECS
    {
        existing
    } else {
        let mut code = String::new();
        for _ in 0..10 {
            let cand = format!("{:04}", rand::random_range(1000..=9999));
            let owner = features.kv_get(&format!("voice_code_owner_{cand}"));
            let owner_ts: u64 = features
                .kv_get(&format!("voice_code_ts_{cand}"))
                .parse()
                .unwrap_or(0);
            let busy = !owner.is_empty()
                && owner != name
                && owner_ts > 0
                && now.saturating_sub(owner_ts) < VOICE_CODE_TTL_SECS;
            if !busy {
                code = cand;
                break;
            }
        }
        if code.is_empty() {
            code = format!("{:04}", rand::random_range(1000..=9999));
        }
        features.kv_set(&format!("p:{lower}:voice_code"), &code);
        features.kv_set(&format!("p:{lower}:voice_code_ts"), &now.to_string());
        features.kv_set(&format!("voice_last_code_{name}"), &code);
        features.kv_set(&format!("voice_last_ts_{name}"), &now.to_string());
        features.kv_set(&format!("voice_code_owner_{code}"), &name);
        features.kv_set(&format!("voice_code_ts_{code}"), &now.to_string());
        code
    };

    if let Some(java) = player.as_java() {
        java.send_custom_payload(VOICE_AUTH_CHANNEL, code.as_bytes())
            .await;
    }
    player.send_system_message(&pumpkin_util::text::TextComponent::text(format!(
        "§b[Freedom Voice] §fYour private code: §a§l{code} §7(5m) — auto-connected from Freedom Launcher."
    )));
}
