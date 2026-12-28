//! Native `/skin <username>` and `/skin clear` override store (`data/player_skins.json`).
//! Works without WASM on all Java Edition clients (Official, SKlauncher, Pojav, Freedom Launcher)
//! and refreshes Bedrock skin avatars when available.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use pumpkin_protocol::Property;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::entity::player::Player;
use crate::server::Server;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkinOverride {
    pub source_name: String,
    pub value: String,
    pub signature: Option<String>,
}

impl SkinOverride {
    #[must_use]
    pub fn to_property(&self) -> Property {
        Property {
            name: "textures".into(),
            value: self.value.clone().into(),
            signature: self.signature.clone().map(Into::into),
        }
    }
}

pub struct SkinStore {
    path: String,
    overrides: Mutex<HashMap<String, SkinOverride>>,
}

impl SkinStore {
    #[must_use]
    pub fn load(path: impl Into<String>) -> Self {
        let path = path.into();
        let overrides: HashMap<String, SkinOverride> = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            path,
            overrides: Mutex::new(overrides),
        }
    }

    fn save_locked(&self, map: &HashMap<String, SkinOverride>) {
        if let Some(parent) = Path::new(&self.path).parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(map) {
            let _ = fs::write(&self.path, json);
        }
    }

    #[must_use]
    pub fn get(&self, player_name: &str) -> Option<SkinOverride> {
        let key = player_name.trim().to_ascii_lowercase();
        let guard = self
            .overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(&key).cloned()
    }

    pub fn set(&self, player_name: &str, entry: SkinOverride) {
        let key = player_name.trim().to_ascii_lowercase();
        let mut guard = self
            .overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(key, entry);
        self.save_locked(&guard);
    }

    pub fn clear(&self, player_name: &str) -> bool {
        let key = player_name.trim().to_ascii_lowercase();
        let mut guard = self
            .overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = guard.remove(&key).is_some();
        if removed {
            self.save_locked(&guard);
        }
        removed
    }

    /// Applies any saved `/skin` override to `player`'s GameProfile properties before login broadcast.
    pub fn apply_to_player(&self, player: &Player) -> bool {
        let Some(entry) = self.get(&player.gameprofile.name) else {
            return false;
        };
        let mut props: Vec<Property> = player
            .gameprofile
            .properties
            .load()
            .iter()
            .filter(|p| &*p.name != "textures")
            .cloned()
            .collect();
        props.push(entry.to_property());
        player.gameprofile.properties.store(Arc::new(props));
        true
    }

    /// Replaces or clears the `textures` property on an online player.
    pub fn apply_live_properties(player: &Player, entry: Option<&SkinOverride>) {
        let mut props: Vec<Property> = player
            .gameprofile
            .properties
            .load()
            .iter()
            .filter(|p| &*p.name != "textures")
            .cloned()
            .collect();
        if let Some(skin) = entry {
            props.push(skin.to_property());
        }
        player.gameprofile.properties.store(Arc::new(props));
    }
}

/// Validates a Minecraft Java username (`1..=16`, ASCII alphanumeric or `_`).
#[must_use]
pub fn is_valid_mc_username(name: &str) -> bool {
    let len = name.len();
    (1..=16).contains(&len) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Fetches signed Mojang `textures` property (`value` + `signature`) for `username` over HTTPS.
pub async fn fetch_mojang_skin(username: &str) -> Result<SkinOverride, String> {
    if !is_valid_mc_username(username) {
        return Err("Invalid Minecraft username (use 1-16 letters, numbers, or _).".to_string());
    }
    let client = pumpkin_auth::client();
    let profile_url = format!("https://api.mojang.com/users/profiles/minecraft/{username}");
    let resp = client
        .get(&profile_url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("Failed to reach Mojang API: {e}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND
        || resp.status() == reqwest::StatusCode::NO_CONTENT
    {
        return Err(format!("No Mojang account found for '{username}'."));
    }
    if !resp.status().is_success() {
        return Err(format!("Mojang API returned HTTP {}.", resp.status()));
    }
    let profile_json: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid Mojang profile JSON: {e}"))?;
    let id = profile_json
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Mojang profile for '{username}' is missing UUID."))?;
    let canonical_name = profile_json
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(username)
        .to_string();

    let session_url =
        format!("https://sessionserver.mojang.com/session/minecraft/profile/{id}?unsigned=false");
    let sresp = client
        .get(&session_url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("Failed to reach Mojang session server: {e}"))?;
    if !sresp.status().is_success() {
        return Err(format!(
            "Mojang session server returned HTTP {}.",
            sresp.status()
        ));
    }
    let session_json: Value = sresp
        .json()
        .await
        .map_err(|e| format!("Invalid Mojang session JSON: {e}"))?;
    let props = session_json
        .get("properties")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("No skin properties found for '{canonical_name}'."))?;
    let tex = props
        .iter()
        .find(|p| p.get("name").and_then(Value::as_str) == Some("textures"))
        .ok_or_else(|| format!("'{canonical_name}' does not have a textures property."))?;
    let value = tex
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing textures value for '{canonical_name}'."))?
        .to_string();
    let signature = tex
        .get("signature")
        .and_then(Value::as_str)
        .map(str::to_string);

    Ok(SkinOverride {
        source_name: canonical_name,
        value,
        signature,
    })
}

/// Applies the updated skin properties live to all online Java & Bedrock players.
pub async fn refresh_online_player_skin(server: &Arc<Server>, player: &Arc<Player>) {
    let props = player.gameprofile.properties.load().clone();
    if let Some(mut skin) = Player::fetch_skin(&props).await {
        if skin.skin_id == "Standard_Custom" {
            let skin_id = format!("pumpkin:{}", player.gameprofile.id);
            skin.skin_id.clone_from(&skin_id);
            skin.full_id = skin_id;
        }
        player.bedrock_skin.store(Arc::new(skin));
    } else {
        let mut fallback = pumpkin_protocol::bedrock::client::Skin::steve();
        let skin_id = format!("pumpkin:{}", player.gameprofile.id);
        fallback.skin_id.clone_from(&skin_id);
        fallback.full_id = skin_id;
        player.bedrock_skin.store(Arc::new(fallback));
    }
    let _ = server;
    let world = player.world();
    world.refresh_player_skin(player);
}
