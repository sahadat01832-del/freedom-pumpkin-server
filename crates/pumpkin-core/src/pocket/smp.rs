//! Lightweight native SMP helpers: homes, TPA requests, chunk/radius land claims,
//! chat cooldown/mute, and random safe surface spawn coordinate picker.

use dashmap::{DashMap, DashSet};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedHome {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw: f32,
    pub pitch: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandClaim {
    pub owner: String,
    pub center_x: i32,
    pub center_z: i32,
    pub radius: i32,
}

impl LandClaim {
    pub fn contains(&self, x: i32, z: i32) -> bool {
        (x - self.center_x).abs() <= self.radius && (z - self.center_z).abs() <= self.radius
    }
}

pub struct SmpManager {
    homes_path: String,
    claims_path: String,
    homes: Mutex<HashMap<String, SavedHome>>,
    claims: Mutex<Vec<LandClaim>>,
    pending_tpa: DashMap<String, (String, u64)>, // target_lower -> (requester_name, created_secs)
    last_chat_ms: DashMap<String, u128>,
    muted: DashSet<String>,
}

impl SmpManager {
    pub fn load(homes_path: impl Into<String>, claims_path: impl Into<String>) -> Self {
        let hp = homes_path.into();
        let cp = claims_path.into();
        let homes: HashMap<String, SavedHome> = fs::read_to_string(&hp)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let claims: Vec<LandClaim> = fs::read_to_string(&cp)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            homes_path: hp,
            claims_path: cp,
            homes: Mutex::new(homes),
            claims: Mutex::new(claims),
            pending_tpa: DashMap::new(),
            last_chat_ms: DashMap::new(),
            muted: DashSet::new(),
        }
    }

    pub fn set_home(&self, username: &str, home: SavedHome) {
        let mut map = self
            .homes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert(username.to_ascii_lowercase(), home);
        write_json(&self.homes_path, &*map);
    }

    pub fn get_home(&self, username: &str) -> Option<SavedHome> {
        self.homes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&username.to_ascii_lowercase())
            .cloned()
    }

    pub fn add_tpa(&self, requester: &str, target: &str) {
        self.pending_tpa
            .insert(target.to_ascii_lowercase(), (requester.to_string(), now_secs()));
    }

    pub fn take_tpa(&self, target: &str) -> Option<String> {
        let (_, (requester, created)) = self.pending_tpa.remove(&target.to_ascii_lowercase())?;
        if now_secs().saturating_sub(created) <= 120 {
            Some(requester)
        } else {
            None
        }
    }

    pub fn claim(&self, owner: &str, x: i32, z: i32, radius: i32) -> Result<(), String> {
        let mut list = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if list.iter().any(|c| {
            !c.owner.eq_ignore_ascii_case(owner)
                && (c.center_x - x).abs() <= (c.radius + radius)
                && (c.center_z - z).abs() <= (c.radius + radius)
        }) {
            return Err("Overlaps another player's claim.".to_string());
        }
        list.retain(|c| !c.owner.eq_ignore_ascii_case(owner));
        list.push(LandClaim {
            owner: owner.to_string(),
            center_x: x,
            center_z: z,
            radius,
        });
        write_json(&self.claims_path, &*list);
        Ok(())
    }

    pub fn unclaim(&self, owner: &str) -> bool {
        let mut list = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = list.len();
        list.retain(|c| !c.owner.eq_ignore_ascii_case(owner));
        let changed = list.len() != before;
        if changed {
            write_json(&self.claims_path, &*list);
        }
        changed
    }

    pub fn claim_owner_at(&self, x: i32, z: i32) -> Option<String> {
        self.claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|c| c.contains(x, z))
            .map(|c| c.owner.clone())
    }

    pub fn set_muted(&self, username: &str, mute: bool) {
        let key = username.to_ascii_lowercase();
        if mute {
            self.muted.insert(key);
        } else {
            self.muted.remove(&key);
        }
    }

    pub fn is_muted(&self, username: &str) -> bool {
        self.muted.contains(&username.to_ascii_lowercase())
    }

    pub fn check_chat_cooldown(&self, username: &str, cooldown_ms: u64) -> Result<(), u64> {
        if self.is_muted(username) {
            return Err(u64::MAX);
        }
        if cooldown_ms == 0 {
            return Ok(());
        }
        let now = now_millis();
        let key = username.to_ascii_lowercase();
        if let Some(last) = self.last_chat_ms.get(&key) {
            let elapsed = now.saturating_sub(*last) as u64;
            if elapsed < cooldown_ms {
                return Err(cooldown_ms - elapsed);
            }
        }
        self.last_chat_ms.insert(key, now);
        Ok(())
    }

    pub fn random_xz_within(radius: i32) -> (i32, i32) {
        let r = radius.max(16);
        let x: i32 = rand::random_range(-r..=r);
        let z: i32 = rand::random_range(-r..=r);
        (x, z)
    }
}

fn write_json<T: Serialize>(path: &str, value: &T) {
    if let Some(parent) = Path::new(path).parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(value) {
        let _ = fs::write(path, json);
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}
