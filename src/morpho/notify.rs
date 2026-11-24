use std::time::Duration;

use alloy::primitives::Address;
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use tracing::warn;

#[derive(Clone)]
pub struct DiscordNotifier {
    client: Client,
    webhook_url: Option<String>,
    chain_label: String,
    explorer_url: String,
}

impl DiscordNotifier {
    pub fn new(
        webhook_url: Option<String>,
        chain_label: impl Into<String>,
        explorer_url: impl Into<String>,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .user_agent("morpho-liq-bot/0.2")
            .build()
            .context("Failed to initialize Discord Webhook HTTP client")?;
        Ok(Self {
            client,
            webhook_url,
            chain_label: chain_label.into().to_ascii_uppercase(),
            explorer_url: explorer_url.into(),
        })
    }

    pub fn notify_live_success(
        &self,
        pair: &str,
        net_profit_usd: f64,
        gas_usd: f64,
        realized_total_usd: f64,
        dispatch_ms: u64,
        cache_hit: bool,
        tx_hash: &str,
    ) {
        let tx_url = format!("{}/tx/{tx_hash}", self.explorer_url);
        self.spawn_send(
            format!("[{}] 本番清算成功！ +${:.3}", self.chain_label, net_profit_usd),
            format!("TX: [{tx_hash}]({tx_url})"),
            0x10B981,
            vec![
                ("ペア", pair.to_string(), true),
                ("純利益", format!("+${net_profit_usd:.4}"), true),
                ("ガス代", format!("${gas_usd:.4}"), true),
                ("実獲得累計", format!("${realized_total_usd:.3}"), true),
                ("反応速度", format!("{dispatch_ms}ms"), true),
                (
                    "DEX先読み",
                    if cache_hit { "命中 (0ms)" } else { "新規取得" }.to_string(),
                    true,
                ),
            ],
        );
    }

    pub fn notify_live_revert(
        &self,
        pair: &str,
        gas_usd: f64,
        consecutive_reverts: u32,
        tx_hash: &str,
    ) {
        let tx_url = format!("{}/tx/{tx_hash}", self.explorer_url);
        self.spawn_send(
            format!("[{}] 本番TX リバート（他Bot先着等）", self.chain_label),
            format!("TX: [{tx_hash}]({tx_url})"),
            0xF59E0B,
            vec![
                ("ペア", pair.to_string(), true),
                ("消費ガス", format!("${gas_usd:.4}"), true),
                ("連続リバート", format!("{consecutive_reverts}回"), true),
            ],
        );
    }

    pub fn notify_circuit_breaker(&self, reason: &str, daily_gas_usd: f64, max_daily_gas_usd: f64) {
        self.spawn_send(
            format!("[{}] サーキットブレーカー自動停止", self.chain_label),
            reason.to_string(),
            0xEF4444,
            vec![(
                "本日ガス消費 / 上限",
                format!("${daily_gas_usd:.3} / ${max_daily_gas_usd:.2}"),
                false,
            )],
        );
    }

    pub fn notify_gas_refill(&self, token: Address, tx_hash: &str) {
        let tx_url = format!("{}/tx/{tx_hash}", self.explorer_url);
        self.spawn_send(
            format!("[{}] 利益からガス代を自動補充しました", self.chain_label),
            format!("TX: [{tx_hash}]({tx_url})"),
            0x06B6D4,
            vec![("変換元トークン", format!("{token:#x}"), false)],
        );
    }

    pub fn notify_sim_passed(&self, pair: &str, sim_profit_usd: f64, router: &str, elapsed_ms: u64) {
        self.spawn_send(
            format!("[{}] eth_call 本番契約検証 合格", self.chain_label),
            "ガス消費 $0 の完全オンチェーン検証を通過しました".to_string(),
            0x3B82F6,
            vec![
                ("ペア", pair.to_string(), true),
                ("予想純利益", format!("+${sim_profit_usd:.3}"), true),
                ("ルート / 速度", format!("{router} ({elapsed_ms}ms)"), true),
            ],
        );
    }

    pub fn notify_mode_changed(&self, new_mode: &str) {
        self.spawn_send(
            format!("[{}] 実行モード切替 → {new_mode}", self.chain_label),
            "管理画面から実行モードが変更されました".to_string(),
            0x8B5CF6,
            Vec::new(),
        );
    }

    pub fn notify_dry_run_opportunity(&self, pair: &str, hf: f64, net_profit_usd: f64, repaid_usd: f64) {
        self.spawn_send(
            format!("[{}] ドライラン清算チャンス検知", self.chain_label),
            "監視中のポジションが HF < 1.0 になりました".to_string(),
            0x14B8A6,
            vec![
                ("ペア", pair.to_string(), true),
                ("HF", format!("{hf:.4}"), true),
                ("返済規模", format!("${repaid_usd:.1}"), true),
                ("予想純利益", format!("+${net_profit_usd:.3}"), true),
            ],
        );
    }

    pub async fn send_test(&self, mode: &str, balance_str: &str) -> Result<()> {
        let Some(ref url) = self.webhook_url else {
            return Err(anyhow!(
                "DISCORD_WEBHOOK_URL が未設定です。.env（または .env.morpho.<chain>）に Webhook URL を設定してください。"
            ));
        };
        let payload = build_embed_payload(
            &format!("[{}] Discord Webhook テスト通知 OK", self.chain_label),
            "DeFi Bot からの通知が正常に届いています！（本番清算で実利益が出た際に自動通知されます）",
            0x10B981,
            vec![
                ("チェーン", self.chain_label.clone(), true),
                ("現在モード", mode.to_string(), true),
                ("ガス残高", balance_str.to_string(), true),
            ],
        );

        let resp = self
            .client
            .post(url)
            .json(&payload)
            .send()
            .await
            .context("Discord Webhook HTTP 送信に失敗しました")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!("Discord API エラー ({status}): {text}"));
        }
        Ok(())
    }

    fn spawn_send(
        &self,
        title: String,
        description: String,
        color: u32,
        fields: Vec<(&'static str, String, bool)>,
    ) {
        let Some(url) = self.webhook_url.clone() else {
            return;
        };
        let client = self.client.clone();
        let payload = build_embed_payload(&title, &description, color, fields);
        tokio::spawn(async move {
            match client.post(&url).json(&payload).send().await {
                Ok(resp) if !resp.status().is_success() => {
                    warn!(status = %resp.status(), "Discord Webhook returned non-2xx status");
                }
                Err(err) => {
                    warn!(error = %err, "Failed to send Discord Webhook notification");
                }
                _ => {}
            }
        });
    }
}

pub fn build_embed_payload(
    title: &str,
    description: &str,
    color: u32,
    fields: Vec<(&str, String, bool)>,
) -> serde_json::Value {
    let field_json: Vec<serde_json::Value> = fields
        .into_iter()
        .map(|(name, value, inline)| {
            serde_json::json!({
                "name": name,
                "value": value,
                "inline": inline,
            })
        })
        .collect();

    serde_json::json!({
        "username": "Morpho Liq Bot",
        "embeds": [{
            "title": title,
            "description": description,
            "color": color,
            "fields": field_json,
        }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_discord_embed_payload() {
        let payload = build_embed_payload(
            "[ETHEREUM] 本番清算成功！ +$12.345",
            "TX: https://etherscan.io/tx/0xabc",
            0x10B981,
            vec![
                ("ペア", "WETH/USDC".to_string(), true),
                ("純利益", "+$12.3450".to_string(), true),
            ],
        );

        assert_eq!(payload["username"], "Morpho Liq Bot");
        let embed = &payload["embeds"][0];
        assert_eq!(embed["title"], "[ETHEREUM] 本番清算成功！ +$12.345");
        assert_eq!(embed["color"], 0x10B981);
        assert_eq!(embed["fields"].as_array().unwrap().len(), 2);
        assert_eq!(embed["fields"][0]["name"], "ペア");
        assert_eq!(embed["fields"][1]["value"], "+$12.3450");
    }
}
