# crypto-trading-suite

Hyperliquid Perpetuals / bitbank Spot / Uniswap v3 Base LP を統合管理する、Rust 製マルチストラテジー自動売買＆シミュレータースイートです。

## 構成バイナリ一覧 (`Cargo.toml`)

| バイナリ | エントリポイント | コンテナ名 | 役割 |
|---|---|---|---|
| `dashboard-hub` | [`src/main.rs`](src/main.rs) / [`src/dashboard/mod.rs`](src/dashboard/mod.rs) | `defi-dashboard-hub` | 各ボットのテレメトリ集約・操作プロキシ・CSV/XLSX エクスポート（`http://localhost:18080`） |
| `hl-bot` | [`src/hl/main.rs`](src/hl/main.rs) | `hl-bot` | Hyperliquid Perp 自動売買 & 並列リアルタイムペーパートレードシミュレーター |
| `lp-bot` | [`src/lp/main.rs`](src/lp/main.rs) | `lp-bot-base` | Base Mainnet Uniswap v3 集中流動性 LP 管理 & リバランス監視 |
| `trade-bot` | [`src/trade/main.rs`](src/trade/main.rs) | `trade-bot-bitbank` | bitbank 現物グリッド自動売買（Post-Only Maker 優先 + スリッページガード付成行補完） |

## ディレクトリ構成

```text
src/
├── dashboard/
│   ├── mod.rs          # 統合ダッシュボード UI 配信 & /healthz & /api/overview
│   ├── proxy.rs        # 各サブボットへの制御プロキシ・Hyperliquid パブリック市場プロキシ
│   └── export.rs       # 取引履歴 CSV / Excel (.xlsx) エクスポート生成
├── dashboard.html      # 統合 Web UI
├── hl/
│   ├── main.rs         # Hyperliquid ボットメインループ・API サーバー
│   ├── config.rs       # 戦略モード・レジーム・ポートフォリオ・環境変数設定
│   ├── client.rs       # Hyperliquid Info / Exchange (EIP-712) クライアント
│   ├── ws.rs           # allMids WebSocket リアルタイム価格購読
│   ├── simulator.rs    # 並列ペーパートレードシミュレーター（戦略比較・ランキング）
│   ├── strategies.rs   # 各種戦略シグナル判定・Vol Brake・Auto-Best / Auto-Predict 判定
│   ├── dashboard.rs    # HL 個別ダッシュボード API & /healthz
│   └── live/
│       ├── mod.rs              # HlLiveManager 状態・コントロールハンドラ・メインティック
│       ├── risk.rs             # クラッシュ/スクイーズ防御・エラー連続検知・安全停止連携
│       ├── orders.rs           # 戦略起動・注文配置/取消・全決済・ペアトレード片足ロールバック
│       ├── exec_mm_mn.rs       # Grid / Dynamic MM / Market Neutral 実行ロジック
│       ├── exec_directional.rs # Trend / MacroTrend / AutoPredict / Reverters / PairTrade / Funding
│       └── persistence.rs      # 状態永続化・日次ロールオーバー・PURE 判定関数・ユニットテスト
├── lp/                 # Base Uniswap v3 LP ボット (config, contracts, live, simulator, dashboard)
└── trade/              # bitbank 現物グリッドボット (config, bitbank_private, engine, live, market, dashboard)
```

## 主な機能と安全機構

- **Hyperliquid (`hl-bot`)**:
  - 11 本番戦略（固定グリッド / 動的 MM / マーケットニュートラル / 短期トレンド / 長期マクロ順張り / 7銘柄予測自動切替 / ヒゲ拾い / 押し目買い / ボリンジャー逆張り / ALT・BTC ペアトレード / FR 金利獲得）と並列ペーパートレードシミュレーターを内蔵。
  - **片足約定ロールバック保護**: ペアトレード両建て突入時に片足のみ約定（または BTC 注文エラー）した場合、成立した片足を即座に reduce-only IOC でロールバックし、補償失敗時はサーキットブレーカーを発動して緊急全決済します。
  - **エラー検知とサーキットブレーカー**: 注文キャンセル・一括決済・ディスク永続化・口座同期のエラーを握り潰さず `tracing::error!` で記録し、連続失敗時は自動で全注文取消＆全ポジション決済して `DRY_RUN` へ停止します。
- **bitbank (`trade-bot`)**:
  - 初期コイン調達 (`acquire_initial_coin_maker_first`) は Post-Only 指値で最大 6 秒待機し、未約定分の成行フォールバック前に最新板のスプレッド幅（上限 `0.50%`）および基準価格からの上振れ（上限 `+0.80%`）を検証して悪約定を防止します。
- **ヘルスチェック & CI**:
  - 全バイナリが `GET /healthz`（ポート `18080`）を提供し、[`Dockerfile`](Dockerfile) および [`docker-compose.yml`](docker-compose.yml) に `HEALTHCHECK` を組み込んでいます。
  - [`.github/workflows/ci.yml`](.github/workflows/ci.yml) で `cargo clippy --locked --all-targets -- -D warnings`、`cargo test --locked`、`src/dashboard.html` 内 JavaScript 構文チェックを自動実行します。

## クイックスタート (Docker Compose)

1. 環境変数テンプレートをコピーして必要なキー・設定を記入します（`.env*` は Git 管理外）。
   - 共通ハブ: `.env.example` → `.env`
   - Hyperliquid: `.env.hl.example` → `.env.hl`
   - Base LP: `.env.lp.base.example` → `.env.lp.base`
   - bitbank: `.env.trade.bitbank.example` → `.env.trade.bitbank`
2. プロファイルを指定してビルド・起動します:

```bash
# Hyperliquid ボット + 統合ダッシュボードのみ起動
docker compose --profile hl up -d --build

# 特定サービスのみ再ビルド・起動（例: hl-bot と dashboard-hub）
docker compose --profile hl up -d --build hl-bot dashboard-hub

# 全ボットを起動
docker compose --profile all up -d --build
```

3. ブラウザで統合ダッシュボード `http://localhost:18080` を開きます。

## ローカルテスト / Linter

```bash
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
