//! Zero-friction account security:
//! 1. Optional Player PIN (`/pin <4-digit>`, `/pin off <pin>`, salted SHA-256 hash,
//!    trusted IPs, freeze until verified, rate limit -> temp real-IP ban).
//! 2. Strict Admin / Owner Account Protection (`DON_GAMER` / configured usernames):
//!    LAN-only allowlist OR 1-tap approval from Android app / ADB agent, and blocks Creative mode.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use dashmap::{DashMap, DashSet};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinRecord {
    pub username: String,
    pub salt_hex: String,
    pub hash_hex: String,
    pub trusted_ips: HashSet<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingOwnerJoin {
    pub username: String,
    pub ip: String,
    pub requested_at_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinCheckOutcome {
    Allowed,
    MustVerifyPin,
    RateLimitedBan { seconds: u64 },
}

pub struct SecurityManager {
    pins_path: String,
    pins: Mutex<HashMap<String, PinRecord>>,
    frozen_uuids: DashSet<Uuid>,
    hinted_players: DashSet<String>,
    fail_counts: DashMap<String, (u32, u64)>,
    pending_owners: DashMap<String, PendingOwnerJoin>,
    approved_owner_ips: DashMap<String, HashSet<String>>,
}

impl SecurityManager {
    pub fn load(pins_path: impl Into<String>) -> Self {
        let path = pins_path.into();
        let pins: HashMap<String, PinRecord> = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            pins_path: path,
            pins: Mutex::new(pins),
            frozen_uuids: DashSet::new(),
            hinted_players: DashSet::new(),
            fail_counts: DashMap::new(),
            pending_owners: DashMap::new(),
            approved_owner_ips: DashMap::new(),
        }
    }

    fn save_locked(&self, map: &HashMap<String, PinRecord>) {
        if let Some(parent) = Path::new(&self.pins_path).parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(map) {
            let _ = fs::write(&self.pins_path, json);
        }
    }

    fn hash_pin(salt_hex: &str, pin: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(salt_hex.as_bytes());
        hasher.update(b":");
        hasher.update(pin.as_bytes());
        hex::encode(hasher.finalize())
    }

    fn make_salt() -> String {
        let mut buf = [0u8; 16];
        rand::fill(&mut buf);
        hex::encode(buf)
    }

    pub fn is_valid_pin(pin: &str) -> bool {
        pin.len() == 4 && pin.bytes().all(|b| b.is_ascii_digit())
    }

    pub fn is_lan_or_loopback(ip: &IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6
                        .to_ipv4_mapped()
                        .is_some_and(|v4| v4.is_loopback() || v4.is_private() || v4.is_link_local())
            }
        }
    }

    pub fn is_frozen(&self, uuid: &Uuid) -> bool {
        self.frozen_uuids.contains(uuid)
    }

    pub fn has_pin(&self, username: &str) -> bool {
        let key = username.to_ascii_lowercase();
        self.pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&key)
    }

    /// Returns true the FIRST time a PIN-less player joins so we show one gentle hint.
    pub fn should_show_pin_hint(&self, username: &str) -> bool {
        let key = username.to_ascii_lowercase();
        if self.has_pin(username) {
            return false;
        }
        self.hinted_players.insert(key)
    }

    pub fn on_player_join(&self, uuid: Uuid, username: &str, ip: IpAddr) -> PinCheckOutcome {
        let key = username.to_ascii_lowercase();
        let ip_str = ip.to_string();
        let map = self
            .pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = map.get(&key) else {
            self.frozen_uuids.remove(&uuid);
            return PinCheckOutcome::Allowed;
        };
        if record.trusted_ips.contains(&ip_str) {
            self.frozen_uuids.remove(&uuid);
            PinCheckOutcome::Allowed
        } else {
            self.frozen_uuids.insert(uuid);
            PinCheckOutcome::MustVerifyPin
        }
    }

    pub fn on_player_leave(&self, uuid: &Uuid) {
        self.frozen_uuids.remove(uuid);
    }

    pub fn set_pin(&self, uuid: Uuid, username: &str, ip: IpAddr, pin: &str) -> Result<(), &'static str> {
        if !Self::is_valid_pin(pin) {
            return Err("PIN must be exactly 4 digits (0000-9999).");
        }
        let key = username.to_ascii_lowercase();
        let mut map = self
            .pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.contains_key(&key) {
            return Err("A PIN is already set. Use /pin <current-pin> to unlock or /pin off <current-pin> first.");
        }
        let salt = Self::make_salt();
        let hash = Self::hash_pin(&salt, pin);
        let mut trusted_ips = HashSet::new();
        trusted_ips.insert(ip.to_string());
        map.insert(
            key,
            PinRecord {
                username: username.to_string(),
                salt_hex: salt,
                hash_hex: hash,
                trusted_ips,
            },
        );
        self.frozen_uuids.remove(&uuid);
        self.save_locked(&map);
        Ok(())
    }

    pub fn verify_pin(
        &self,
        uuid: Uuid,
        username: &str,
        ip: IpAddr,
        pin: &str,
        max_failures: u32,
        temp_ban_secs: u64,
    ) -> Result<(), PinCheckOutcome> {
        let key = username.to_ascii_lowercase();
        let fail_key = format!("{key}@{ip}");
        let mut map = self
            .pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = map.get_mut(&key) else {
            self.frozen_uuids.remove(&uuid);
            return Ok(());
        };
        let candidate = Self::hash_pin(&record.salt_hex, pin);
        if constant_time_eq(candidate.as_bytes(), record.hash_hex.as_bytes()) {
            record.trusted_ips.insert(ip.to_string());
            self.frozen_uuids.remove(&uuid);
            self.fail_counts.remove(&fail_key);
            self.save_locked(&map);
            Ok(())
        } else {
            let now = now_secs();
            let mut entry = self.fail_counts.entry(fail_key).or_insert((0, now));
            if now.saturating_sub(entry.1) > 600 {
                *entry = (0, now);
            }
            entry.0 += 1;
            entry.1 = now;
            if entry.0 >= max_failures.max(1) {
                entry.0 = 0;
                Err(PinCheckOutcome::RateLimitedBan {
                    seconds: temp_ban_secs,
                })
            } else {
                Err(PinCheckOutcome::MustVerifyPin)
            }
        }
    }

    pub fn remove_pin(&self, uuid: Uuid, username: &str, current_pin: &str) -> Result<(), &'static str> {
        let key = username.to_ascii_lowercase();
        let mut map = self
            .pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = map.get(&key) else {
            return Err("You do not have a PIN set.");
        };
        let candidate = Self::hash_pin(&record.salt_hex, current_pin);
        if !constant_time_eq(candidate.as_bytes(), record.hash_hex.as_bytes()) {
            return Err("Incorrect current PIN.");
        }
        map.remove(&key);
        self.frozen_uuids.remove(&uuid);
        self.save_locked(&map);
        Ok(())
    }

    pub fn admin_reset_pin(&self, username: &str) -> bool {
        let key = username.to_ascii_lowercase();
        let mut map = self
            .pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = map.remove(&key).is_some();
        if removed {
            self.save_locked(&map);
        }
        removed
    }

    // --- Owner Account Protection ---

    pub fn is_owner(owner_list: &[String], username: &str) -> bool {
        owner_list
            .iter()
            .any(|o| o.eq_ignore_ascii_case(username))
    }

    /// Returns Ok(()) if owner login is permitted, or Err(reason) if kicked pending approval/LAN.
    pub fn check_owner_login(
        &self,
        username: &str,
        ip: IpAddr,
        owner_list: &[String],
        lan_only: bool,
        require_approval: bool,
    ) -> Result<(), String> {
        if !Self::is_owner(owner_list, username) {
            return Ok(());
        }
        if Self::is_lan_or_loopback(&ip) {
            return Ok(());
        }
        if lan_only {
            self.pending_owners.insert(
                username.to_ascii_lowercase(),
                PendingOwnerJoin {
                    username: username.to_string(),
                    ip: ip.to_string(),
                    requested_at_secs: now_secs(),
                },
            );
            return Err("Protected owner account: LAN login only.".to_string());
        }
        let key = username.to_ascii_lowercase();
        let ip_str = ip.to_string();
        if !require_approval {
            return Ok(());
        }
        if self
            .approved_owner_ips
            .get(&key)
            .is_some_and(|set| set.contains(&ip_str))
        {
            return Ok(());
        }
        self.pending_owners.insert(
            key,
            PendingOwnerJoin {
                username: username.to_string(),
                ip: ip_str.clone(),
                requested_at_secs: now_secs(),
            },
        );
        Err(format!(
            "Owner account protection: approve login from {ip_str} in PumpkinPocket app, then rejoin."
        ))
    }

    pub fn approve_owner(&self, username: &str, ip: Option<&str>) -> Option<String> {
        let key = username.to_ascii_lowercase();
        let target_ip = ip
            .map(str::to_string)
            .or_else(|| self.pending_owners.get(&key).map(|e| e.ip.clone()))?;
        self.approved_owner_ips
            .entry(key.clone())
            .or_default()
            .insert(target_ip.clone());
        self.pending_owners.remove(&key);
        Some(target_ip)
    }

    pub fn deny_owner(&self, username: &str) -> Option<PendingOwnerJoin> {
        let key = username.to_ascii_lowercase();
        self.pending_owners.remove(&key).map(|(_, v)| v)
    }

    pub fn list_pending_owners(&self) -> Vec<PendingOwnerJoin> {
        self.pending_owners.iter().map(|e| e.value().clone()).collect()
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_pin_flow_and_rate_limit() {
        let path = format!("/tmp/pocket_pins_test_{}.json", std::process::id());
        let _ = fs::remove_file(&path);
        let mgr = SecurityManager::load(&path);
        let uuid = Uuid::new_v4();
        let ip1: IpAddr = "1.2.3.4".parse().unwrap();
        let ip2: IpAddr = "5.6.7.8".parse().unwrap();

        // No PIN -> zero friction
        assert_eq!(mgr.on_player_join(uuid, "Alex", ip1), PinCheckOutcome::Allowed);
        assert!(mgr.should_show_pin_hint("Alex"));
        assert!(!mgr.should_show_pin_hint("Alex"));

        // Set PIN
        mgr.set_pin(uuid, "Alex", ip1, "1357").unwrap();
        assert_eq!(mgr.on_player_join(uuid, "Alex", ip1), PinCheckOutcome::Allowed);

        // New IP -> frozen
        assert_eq!(mgr.on_player_join(uuid, "Alex", ip2), PinCheckOutcome::MustVerifyPin);
        assert!(mgr.is_frozen(&uuid));

        // 2 wrong attempts, then 3rd triggers temp ban
        assert!(matches!(mgr.verify_pin(uuid, "Alex", ip2, "0000", 3, 600), Err(PinCheckOutcome::MustVerifyPin)));
        assert!(matches!(mgr.verify_pin(uuid, "Alex", ip2, "1111", 3, 600), Err(PinCheckOutcome::MustVerifyPin)));
        assert!(matches!(mgr.verify_pin(uuid, "Alex", ip2, "2222", 3, 600), Err(PinCheckOutcome::RateLimitedBan { seconds: 600 })));

        // Right PIN unlocks and trusts ip2
        mgr.verify_pin(uuid, "Alex", ip2, "1357", 3, 600).unwrap();
        assert!(!mgr.is_frozen(&uuid));
        assert_eq!(mgr.on_player_join(uuid, "Alex", ip2), PinCheckOutcome::Allowed);

        // Remove PIN
        mgr.remove_pin(uuid, "Alex", "1357").unwrap();
        assert!(!mgr.has_pin("Alex"));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn owner_protection_blocks_external_until_approved() {
        let mgr = SecurityManager::load("/tmp/pocket_owner_test_unused.json");
        let owners = vec!["DON_GAMER".to_string()];
        let lan: IpAddr = "192.168.1.50".parse().unwrap();
        let ext: IpAddr = "203.0.113.10".parse().unwrap();

        assert!(mgr.check_owner_login("DON_GAMER", lan, &owners, false, true).is_ok());
        assert!(mgr.check_owner_login("DON_GAMER", ext, &owners, false, true).is_err());
        assert_eq!(mgr.list_pending_owners().len(), 1);
        mgr.approve_owner("DON_GAMER", None).unwrap();
        assert!(mgr.check_owner_login("DON_GAMER", ext, &owners, false, true).is_ok());
    }
}
