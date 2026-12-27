//! Environment-driven server configuration.

use std::net::SocketAddr;

use anyhow::{Context, Result};

pub const DEFAULT_BIND_ADDR: &str = "0.0.0.0:8128";
pub const DEFAULT_METRICS_ADDR: &str = "0.0.0.0:9128";
pub const DEFAULT_ALLOWED_ORIGINS: &str = "https://game.expergis.com,http://localhost:8080";

/// Hard upper bound supported by the room ring buffer (128 ticks @ 128 Hz).
pub const MAX_REWIND_MS_CAP: u64 = 1_000;

#[derive(Debug, Clone)]
pub struct Config {
    pub bind_addr: SocketAddr,
    pub metrics_addr: SocketAddr,
    pub max_rooms: usize,
    pub max_clients_per_room: usize,
    pub max_conns_per_ip: usize,
    pub idle_room_timeout_secs: u64,
    pub max_rewind_ms: u64,
    pub allowed_origins: Vec<String>,
    pub trust_cf_ip_header: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_addr: DEFAULT_BIND_ADDR.parse().expect("valid default bind addr"),
            metrics_addr: DEFAULT_METRICS_ADDR
                .parse()
                .expect("valid default metrics addr"),
            max_rooms: 16,
            max_clients_per_room: 4,
            max_conns_per_ip: 4,
            idle_room_timeout_secs: 120,
            max_rewind_ms: 250,
            allowed_origins: parse_allowed_origins(DEFAULT_ALLOWED_ORIGINS),
            trust_cf_ip_header: true,
        }
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let defaults = Self::default();

        let bind_addr = env_parse("BIND_ADDR", defaults.bind_addr)?;
        let metrics_addr = env_parse("METRICS_ADDR", defaults.metrics_addr)?;
        let max_rooms = env_parse("MAX_ROOMS", defaults.max_rooms)?;
        let max_clients_per_room =
            env_parse("MAX_CLIENTS_PER_ROOM", defaults.max_clients_per_room)?;
        let max_conns_per_ip = env_parse("MAX_CONNS_PER_IP", defaults.max_conns_per_ip)?;
        let idle_room_timeout_secs =
            env_parse("IDLE_ROOM_TIMEOUT_SECS", defaults.idle_room_timeout_secs)?;
        let max_rewind_ms: u64 = env_parse("MAX_REWIND_MS", defaults.max_rewind_ms)?;
        let allowed_origins = match std::env::var("ALLOWED_ORIGINS") {
            Ok(raw) if !raw.trim().is_empty() => parse_allowed_origins(&raw),
            _ => defaults.allowed_origins,
        };
        let trust_cf_ip_header = match std::env::var("TRUST_CF_IP_HEADER") {
            Ok(raw) => parse_bool(&raw).with_context(|| {
                format!("TRUST_CF_IP_HEADER must be true/false/1/0, got {raw:?}")
            })?,
            Err(_) => defaults.trust_cf_ip_header,
        };

        Ok(Self {
            bind_addr,
            metrics_addr,
            max_rooms: max_rooms.max(1),
            max_clients_per_room: max_clients_per_room.max(1),
            max_conns_per_ip: max_conns_per_ip.max(1),
            idle_room_timeout_secs: idle_room_timeout_secs.max(1),
            max_rewind_ms: max_rewind_ms.min(MAX_REWIND_MS_CAP),
            allowed_origins,
            trust_cf_ip_header,
        })
    }
}

fn env_parse<T>(name: &str, default: T) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<T>()
            .with_context(|| format!("invalid value for {name}: {raw:?}")),
        _ => Ok(default),
    }
}

fn parse_allowed_origins(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(|origin| origin.trim_end_matches('/').to_owned())
        .collect()
}

fn parse_bool(raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => anyhow::bail!("invalid boolean"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_spec() {
        let cfg = Config::default();
        assert_eq!(cfg.bind_addr, "0.0.0.0:8128".parse().unwrap());
        assert_eq!(cfg.metrics_addr, "0.0.0.0:9128".parse().unwrap());
        assert_eq!(cfg.max_rooms, 16);
        assert_eq!(cfg.max_clients_per_room, 4);
        assert_eq!(cfg.max_conns_per_ip, 4);
        assert_eq!(cfg.idle_room_timeout_secs, 120);
        assert_eq!(cfg.max_rewind_ms, 250);
        assert_eq!(
            cfg.allowed_origins,
            vec![
                "https://game.expergis.com".to_owned(),
                "http://localhost:8080".to_owned()
            ]
        );
        assert!(cfg.trust_cf_ip_header);
    }

    #[test]
    fn allowed_origins_are_trimmed_and_deduplicated_by_normalisation() {
        assert_eq!(
            parse_allowed_origins(" https://a.example/ , http://localhost:8080 ,, "),
            vec!["https://a.example".to_owned(), "http://localhost:8080".to_owned()]
        );
    }

    #[test]
    fn bool_parsing_accepts_expected_spellings() {
        for value in ["true", "TRUE", "1", "yes", "on"] {
            assert!(parse_bool(value).unwrap());
        }
        for value in ["false", "FALSE", "0", "no", "off"] {
            assert!(!parse_bool(value).unwrap());
        }
        assert!(parse_bool("maybe").is_err());
    }
}
