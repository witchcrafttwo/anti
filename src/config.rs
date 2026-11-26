use std::env;

use anyhow::{bail, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardPeer {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Pretty,
    Json,
}

impl LogFormat {
    fn from_env_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "pretty" | "text" | "" => Ok(Self::Pretty),
            "json" => Ok(Self::Json),
            other => bail!("Unsupported LOG_FORMAT '{other}'. Expected 'pretty' or 'json'"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HubConfig {
    pub dashboard_bind: String,
    pub log_format: LogFormat,
    pub morpho_peers: Vec<DashboardPeer>,
    pub lp_peers: Vec<DashboardPeer>,
    pub trade_peers: Vec<DashboardPeer>,
}

impl HubConfig {
    pub fn from_env() -> Result<Self> {
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;
        let morpho_peers = parse_dashboard_peers(&env_or_default("DASHBOARD_MORPHO_PEERS", ""));
        let lp_peers = parse_dashboard_peers(&env_or_default("DASHBOARD_LP_PEERS", ""));
        let trade_peers = parse_dashboard_peers(&env_or_default("DASHBOARD_TRADE_PEERS", ""));

        Ok(Self {
            dashboard_bind,
            log_format,
            morpho_peers,
            lp_peers,
            trade_peers,
        })
    }
}

pub fn parse_dashboard_peers(raw: &str) -> Vec<DashboardPeer> {
    raw.split(',')
        .filter_map(|entry| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (name, url) = trimmed.split_once('=')?;
            let clean_name = name.trim();
            let clean_url = url.trim().trim_end_matches('/');
            if clean_name.is_empty()
                || !(clean_url.starts_with("http://") || clean_url.starts_with("https://"))
            {
                return None;
            }
            Some(DashboardPeer {
                name: clean_name.to_string(),
                url: clean_url.to_string(),
            })
        })
        .collect()
}

fn env_or_default(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dashboard_peers_list() {
        let peers = parse_dashboard_peers(
            "morpho-base=http://morpho-liq-bot-base:18080/, lp-base=http://lp-bot-base:18080 , invalid-entry",
        );
        assert_eq!(peers.len(), 2);
        assert_eq!(
            peers[0],
            DashboardPeer {
                name: "morpho-base".to_string(),
                url: "http://morpho-liq-bot-base:18080".to_string(),
            }
        );
        assert_eq!(
            peers[1],
            DashboardPeer {
                name: "lp-base".to_string(),
                url: "http://lp-bot-base:18080".to_string(),
            }
        );
    }
}
