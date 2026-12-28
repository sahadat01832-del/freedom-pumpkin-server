use std::{net::IpAddr, path::Path};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{LoadJSONConfiguration, SaveJSONConfiguration, banlist_serializer::BannedIpEntry};

#[derive(Deserialize, Serialize, Default)]
#[serde(transparent)]
pub struct BannedIpList {
    pub banned_ips: Vec<BannedIpEntry>,
}

/// Returns true for loopback addresses that must never be IP-banned
/// (especially critical behind local Playit.gg tunnels).
#[must_use]
pub fn is_protected_loopback(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

impl BannedIpList {
    #[must_use]
    pub fn get_entry(&mut self, ip: &IpAddr) -> Option<&BannedIpEntry> {
        if is_protected_loopback(ip) {
            return None;
        }
        self.remove_invalid_entries();
        self.banned_ips.iter().find(|entry| entry.ip == *ip)
    }

    fn remove_invalid_entries(&mut self) {
        let original_len = self.banned_ips.len();

        self.banned_ips.retain(|entry| {
            !is_protected_loopback(&entry.ip)
                && entry
                    .expires
                    .is_none_or(|expires| expires >= OffsetDateTime::now_utc())
        });

        if original_len != self.banned_ips.len() {
            self.save();
        }
    }
}

impl LoadJSONConfiguration for BannedIpList {
    fn get_path() -> &'static Path {
        Path::new("banned-ips.json")
    }
    fn validate(&self) {
        // TODO: Validate the list
    }
}

impl SaveJSONConfiguration for BannedIpList {}
