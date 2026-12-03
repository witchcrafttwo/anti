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
    pub lp_peers: Vec<DashboardPeer>,
    pub trade_peers: Vec<DashboardPeer>,
    pub hl_peers: Vec<DashboardPeer>,
    pub discord_webhook_url: Option<String>,
}

impl HubConfig {
    pub fn from_env() -> Result<Self> {
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;
        let lp_peers = parse_dashboard_peers(&env_or_default("DASHBOARD_LP_PEERS", ""));
        let trade_peers = parse_dashboard_peers(&env_or_default("DASHBOARD_TRADE_PEERS", ""));
        let hl_peers = parse_dashboard_peers(&env_or_default("DASHBOARD_HL_PEERS", ""));
        let discord_raw = env_or_default("DISCORD_WEBHOOK_URL", "");
        let discord_webhook_url = if discord_raw.is_empty() {
            None
        } else {
            Some(discord_raw)
        };

        Ok(Self {
            dashboard_bind,
            log_format,
            lp_peers,
            trade_peers,
            hl_peers,
            discord_webhook_url,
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
            "lp-base=http://lp-bot-base:18080/, trade-bitbank=http://trade-bot-bitbank:18080 , invalid-entry",
        );
        assert_eq!(peers.len(), 2);
        assert_eq!(
            peers[0],
            DashboardPeer {
                name: "lp-base".to_string(),
                url: "http://lp-bot-base:18080".to_string(),
            }
        );
        assert_eq!(
            peers[1],
            DashboardPeer {
                name: "trade-bitbank".to_string(),
                url: "http://trade-bot-bitbank:18080".to_string(),
            }
        );
    }
}
