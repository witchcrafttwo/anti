# Aave V3 Liquidation Detector Bot (Phase 1: Dry-Run Prototype)

Arbitrum One / Base 上の **Aave V3** における清算チャンスを外部 RPC（WebSocket）経由でリアルタイム検知し、ガス代・プロトコル手数料・スリッページバッファを差し引いた期待純利益の計算と `eth_call` によるオンチェーン検証を行う **Rust（`alloy` + `tokio`）製高速非同期 Bot プロトタイプ** です。

> **重要（Phase 1 の安全性について）**
> 本プロトタイプは **完全ドライラン専用** です。秘密鍵の読み込み・ウォレット署名・トランザクション送信（`send_transaction` 等）のコードは一切含まれておらず、読み取り専用 RPC と `eth_call` シミュレーションのみを実行します。

---

## 1. ディレクトリ構成とアーキテクチャ

```text
.
├── .gitattributes          # 改行コードを LF に統一（Windows開発機 ↔ Linuxコンテナ互換）
├── .gitignore              # .env, target/, data/*.json などの除外設定
├── .env.example            # 環境変数テンプレート（APIキー等の機密情報は空欄）
├── Cargo.toml              # Rust プロジェクト定義（alloy, tokio, tracing 等）
├── Dockerfile              # マルチステージビルド（軽量な debian:bookworm-slim 実行イメージ）
├── docker-compose.yml      # Windows Docker Desktop 対応（bridge network, restart: unless-stopped）
├── README.md               # 本ドキュメント（テスト・運用・デプロイ手順）
└── src/
    ├── main.rs             # エントリーポイント、自動再接続ループ、シグナル処理
    ├── config.rs           # .env 読込、Arbitrum/Base プリセット、設定バリデーション
    ├── contracts.rs        # alloy::sol! による Aave V3 / Multicall3 ABI 定義
    ├── provider.rs         # WSS / HTTP プロバイダ構築
    ├── state.rs            # リザーブ情報・Oracle価格・Tier別借り手管理・JSONキャッシュ
    ├── monitor.rs          # 起動時バックフィル、WSS新規ブロック/Poolイベント監視
    ├── scanner.rs          # Tier別 Multicall3 バッチスキャン（Hot / Warm / Cold）
    ├── simulator.rs        # 最適ペア選定、利益計算、eth_call ドライラン検証＋単体テスト
    ├── dashboard.rs        # 軽量Web管理画面サーバー（axum、ポート18080、読み取り専用）
    ├── dashboard.html      # 単一ファイルHTMLダッシュボード（5秒自動更新対応）
    └── notifier.rs         # 構造化ログ出力・定期ハートビート出力
```

### 動作フローと工夫点
1. **オンチェーン契約解決**: 起動時に `PoolAddressesProvider` から最新の `Pool`・`AaveOracle`・`PoolDataProvider` を自動取得（Arbitrum / Base / Optimism / Polygon に対応）。
2. **借り手の4層発見 & 永続化**:
   - **Subgraph 初期一括ロード（任意）**: `.env` に `SUBGRAPH_URL` を指定すると、カーソルページネーション（1,000 件ずつ最大 `SUBGRAPH_MAX_USERS` 件）で既存アクティブ借り手を一括取得。
   - **起動時バックフィル**: 直近 `BACKFILL_BLOCKS` 分の `Pool` イベント（`Borrow` / `Repay` / `Withdraw` / `Supply` / `LiquidationCall`）を取得。
   - **バックグラウンド過去探索クローラー**: 起動後も通常監視を止めずに `CRAWLER_INTERVAL_MS` 間隔（デフォルト 1.5 秒）で過去最大 `CRAWLER_MAX_DEPTH_BLOCKS` 分まで遡り続け、監視母数を自動で数千〜数万人規模へ育てます。
   - **リアルタイム購読 & 永続化**: WSS で `Pool` イベントをリアルタイム購読し、発見済みアドレスと進捗（`oldest_crawled_block`）を `./data/` へ保存して再起動時に復元。
3. **Tier 別 Multicall3 スキャン**:
   - `Hot`（`HF < 1.05`）・`Warm`（`1.05 <= HF < 1.25`）・`Cold`（`HF >= 1.25`）に分類し、`Multicall3` で 1 リクエストあたり最大 `MULTICALL_BATCH_SIZE` 人を一括照会することで外部 RPC クォータを節約しつつ高速検知。
4. **ドライラン利益計算 + `eth_call` 検証**:
   - Aave V3 の動的 Close Factor（`HF < 0.95` または小口は 100%、それ以外は 50%）、担保上限クランプ、清算プロトコル手数料（ボナスの一定割合）、フラッシュローン手数料、スリッページバッファ、最新ブロックの `baseFee` ベースのガス代を控除。
   - 最後に `Pool.liquidationCall` を `eth_call` で実行し、Aave 側の清算可能チェックを通過して ERC20 送金段階まで到達するかを検証。

---

## 2. 開発機（ノート PC）でのテスト手順

### 2.1 `.env` の作成
リポジトリルートで `.env.example` をコピーして `.env` を作成し、外部 RPC の WebSocket URL（`RPC_WSS_URL`）を設定します。

```powershell
Copy-Item .env.example .env
```

`.env` の最低限の編集箇所（Arbitrum One の例）:
```dotenv
CHAIN=arbitrum
RPC_WSS_URL=wss://arb-mainnet.g.alchemy.com/v2/あなたのAPIキー
```

> **テストTips（動作確認用）**
> 通常の相場では `HF < 1.0` のポジションは即座に他Botに清算されるため、ログ出力までの全パイプラインを手元で確認したい場合は、テスト時のみ一時的に `.env` で `SIMULATE_HF_THRESHOLD=1.08` のように少し緩めた閾値を設定して起動してみてください。`HF <= 1.08` のアカウントに対して利益計算と `eth_call` 検証が実行され、`[DRY-RUN SIMULATION - AAVE REJECTED (NOT LIQUIDATABLE)]`（コード `45: HEALTH_FACTOR_NOT_BELOW_THRESHOLD`）が正しく出力されることを確認できます。確認後は必ず `SIMULATE_HF_THRESHOLD=1.0` に戻してください。

### 2.2 Rust（`cargo`）での単体テスト・ローカル実行

```powershell
# 1. 単体テストの実行（Close Factor・担保クランプ・利益計算・エラーコード分類）
cargo test

# 2. リリースビルド確認
cargo check --release

# 3. ローカル直接起動（Ctrl+C で停止）
cargo run --release
```

> **Windows でのビルドトラブルシュート**
> `cargo test` 等で `LINK : fatal error LNK1104: ファイル 'msvcrt.lib' を開くことができません。` が出た場合は、Visual Studio Installer で「C++ によるデスクトップ開発」ワークロードが未導入（または OneCore 用ライブラリのみ導入）の状態です。ワークロードを追加導入するか、2.3 の Docker Compose（`docker compose up --build`）から動作確認してください。

### 2.3 Docker Compose でのローカル動作確認

本番（Windows サーバー PC）と同じ Linux コンテナ環境でビルド・動作確認を行います。

```powershell
# ビルドしてフォアグラウンド起動（ログを直接確認）
docker compose up --build

# 停止する場合: Ctrl+C の後、必要に応じて
docker compose down
```

起動すると、以下のようなログが順次出力されます。
- `Resolved Aave V3 contracts on-chain`
- `Loaded Aave V3 reserve configurations and oracle prices`
- `Borrower backfill completed`
- `WebSocket subscriptions active ...`
- 30 秒ごとの `Heartbeat`（監視人数、Tier 内訳、最小 HF、最新ブロック番号など）

### 2.4 Web 管理画面（ダッシュボード）の確認
起動後、同じ PC のブラウザから **`http://localhost:18080`** にアクセスすると、稼働状況・Tier 別監視件数・危険ポジション上位 20 件・ドライラン履歴と累計予想利益をリアルタイム（5 秒自動更新）で確認できます（複数チェーンを並列起動している場合も `http://localhost:18080` に自動集約されます）。

- 統合 JSON API: `http://localhost:18080/api/overview`
- 単体 JSON API: `http://localhost:18080/api/status`
- ヘルスチェック: `http://localhost:18080/healthz`

---

## 3. Git 管理と Private リポジトリへの Push 手順（開発機）

`.gitignore` で `.env` や `data/*.json` が除外されていること、および `.gitattributes` で改行コードが LF に統一されることを確認します。

```powershell
git init
git add .
git status   # .env が含まれていないことを必ず確認！
git commit -m "Initial Aave V3 liquidation detector bot (Phase 1 dry-run)"
git branch -M main
git remote add origin https://github.com/あなたのユーザー名/リポジトリ名.git
git push -u origin main
```

---

## 4. 本番機（Windows サーバー PC）でのデプロイ・運用手順

本番機には **Docker Desktop（WSL2 バックエンド有効）** と **Git** のみ必要です（Rust / `cargo` のインストールは不要です）。

### 4.1 初回セットアップ

```powershell
# 1. 作業フォルダへクローン
git clone https://github.com/あなたのユーザー名/リポジトリ名.git
cd リポジトリ名

# 2. 本番機用の .env を手動作成（.env は Git に含まれないため）
Copy-Item .env.example .env
notepad .env   # 本番用の RPC_WSS_URL や CHAIN 等を入力して保存

# 3. バックグラウンドでビルド＆起動
docker compose up -d --build
```

### 4.2 稼働確認・ログ確認コマンド

```powershell
# コンテナの稼働ステータス確認（Status が Up であること）
docker compose ps

# リアルタイムログ追跡（直近100行＋追従）
docker compose logs -f --tail=100

# 黒字チャンス検知ログだけを抽出して確認
docker compose logs | Select-String "PROFITABLE"
```

### 4.3 更新デプロイ手順（開発機で修正 → サーバー PC へ反映）

1. **開発機**: 修正・`cargo test` 後に `git add` / `git commit` / `git push`。
2. **本番機**:
   ```powershell
   git pull
   docker compose up -d --build
   docker compose logs -f --tail=50
   ```
   ※ `docker-compose.yml` のボリュームマウント `./data:/app/data` により、再ビルド後も発見済み借り手キャッシュ（`data/borrowers.json`）は引き継がれます。

### 4.4 Windows 再起動後の自動復帰について
- `docker-compose.yml` に `restart: unless-stopped` を設定済みです。
- Windows サーバー PC 再起動後に自動で Bot を復帰させるため、Docker Desktop の設定で以下を有効にしておいてください:
  - **Settings → General → "Start Docker Desktop when you sign in to your computer"** を ON
  - サーバー PC を無人再起動（Windows Update 等）後もサインインなしで動かしたい場合は、Windows の自動サインイン設定または Docker Desktop のサービス常駐構成を確認してください。

---

## 5. 複数チェーン並列稼働（Base / Optimism / Polygon 追加）

[docker-compose.yml](docker-compose.yml) は 1 つのビルド済みイメージを共有しつつ、プロファイル指定で他チェーンの Bot コンテナを並列稼働できます。
複数チェーンを起動した場合でも、**`http://localhost:18080` の統合ダッシュボードに全チェーンの状況（`全チェーン統合` タブ＋チェーン別切替タブ）が自動でまとまって表示されます**（個別画面 `18081`〜`18083` もそのまま利用可能です）。

| サービス名 | チェーン | 用意する設定ファイル | 管理画面 URL |
| :--- | :--- | :--- | :--- |
| `aave-liq-bot`（標準） | Arbitrum One | `.env`（`.env.example` からコピー） | `http://localhost:18080` |
| `aave-liq-bot-base` | Base | `.env.base`（`.env.base.example` からコピー） | `http://localhost:18081` |
| `aave-liq-bot-optimism` | Optimism | `.env.optimism`（`.env.optimism.example` からコピー） | `http://localhost:18082` |
| `aave-liq-bot-polygon` | Polygon | `.env.polygon`（`.env.polygon.example` からコピー） | `http://localhost:18083` |

### 起動例
```powershell
# 1. 追加したいチェーンの設定ファイルを作成し、RPC_WSS_URL を入力
Copy-Item .env.base.example .env.base
Copy-Item .env.optimism.example .env.optimism
Copy-Item .env.polygon.example .env.polygon

# 2. Arbitrum + Base の2体を並列起動する場合
docker compose --profile base up -d --build

# 3. Arbitrum + Base + Optimism + Polygon の全4体を並列起動する場合
docker compose --profile multi up -d --build

# 4. 特定コンテナのログだけを見る場合
docker compose logs -f --tail=100 aave-liq-bot-base
```

> **Subgraph で一瞬で数千人ロードしたい場合**
> The Graph（無料枠あり）の API キーを取得して各 `.env*` の `SUBGRAPH_URL` に設定すると、バックグラウンド探索を待たずに起動後数秒で数千〜1 万人のアクティブ借り手を一気に監視対象へ取り込めます。

---

## 6. DEX アービトラージ監視 Bot（Phase 1 Dry-Run / Base Mainnet）

同じリポジトリ・同一 Docker イメージ内に、**Base Mainnet 上の複数 DEX（Uniswap V3 / Aerodrome Slipstream CL / Aerodrome V2 / PancakeSwap V3 / SushiSwap V3）** の価格差を毎ブロック監視する第 2 バイナリ `dex-arb-bot` を同梱しています。こちらも **秘密鍵なし・実取引ゼロの完全ドライラン専用** です。

- **監視内容**: 1 回の `Multicall3` で全プール状態を取得し、手数料控除後スプレッドが閾値を超えたペアに対し `QuoterV2` / `AeroV2.getAmountOut` で 2 レッグ実スリッページ試算を実行。
- **実運用可否の判断指標**: 黒字チャンスが **「何ブロック・何ミリ秒残存したか（特に 2 ブロック以上残存した回数）」** を計測・永続化（`data/arb/base_history.json`）します。
- **管理画面**: 起動すると自動で統合管理画面 **`http://localhost:18080`** の「統合ホーム」および「DEX アービトラージ」タブに表示されます（単体起動時は `http://localhost:18084` からも直接閲覧可能）。

### 起動手順
```powershell
# 1. 設定ファイルを作成し、Base 用 RPC_WSS_URL / RPC_HTTP_URL を入力
#    （既に .env.base がある場合は同じ Chainstack 等の Base URL をそのまま流用できます）
Copy-Item .env.arb.base.example .env.arb.base

# 2. DEX アービトラージ監視のみ起動する場合
docker compose --profile arb up -d --build dex-arb-bot-base

# 3. Aave 清算監視（Arbitrum + Base）と DEX アービトラージ監視をまとめて並列起動する場合
docker compose --profile base --profile arb up -d --build

# 4. ログ確認
docker compose logs -f --tail=100 dex-arb-bot-base
```

---

## 7. Morpho Blue 清算監視 Bot（Phase 1 Dry-Run / マルチチェーン対応）

第 3 バイナリ `morpho-liq-bot` は、Base・World Chain・HyperEVM などをはじめとする **Morpho Blue** の清算チャンスを毎ブロック監視し、「1 回の機会が何ブロック・何ミリ秒残存するか」「ゼロ原資コールバック清算＋スリッページ＋L2 ガス代差し引き後の予想純利益」を自動計測します（秘密鍵不要の完全ドライラン専用）。

- **監視方式**: Morpho 公式 GraphQL API（`https://blue-api.morpho.org/graphql`）からダスト除外済み危険ポジションを定期シードし、`Multicall3` でオンチェーン実測 `HF` と清算ボーナス（LIF）を計算。オラクル乖離のある不良債権は自動除外します。
- **対応チェーン**: `base`, `worldchain`, `hyperevm`, `arbitrum`, `polygon`, `katana`, `monad`, `optimism`, `ethereum`
- **管理画面**: 起動すると自動で統合管理画面 **`http://localhost:18080`** の「統合ホーム」および「Morpho Blue 清算」タブへ集約表示されます（個別画面: Base `18085` / World Chain `18086` / HyperEVM `18087`）。

### 起動手順
```powershell
# 1. 設定ファイルを作成（World Chain / HyperEVM は公開 RPC プリセット入りで API キー不要のまま起動可）
#    Base 用も公開 RPC で動きますが、既存の .env.base がある場合は Chainstack URL を流用可能です
Copy-Item .env.morpho.base.example .env.morpho.base
Copy-Item .env.morpho.worldchain.example .env.morpho.worldchain
Copy-Item .env.morpho.hyperevm.example .env.morpho.hyperevm

# 2. Morpho 3チェーン（Base + World Chain + HyperEVM）をまとめて起動する場合
docker compose --profile base --profile morpho up -d --build

# 3. Morpho だけ、または特定チェーンだけ起動する場合
# docker compose --profile morpho up -d --build
# docker compose --profile morpho-worldchain up -d --build morpho-liq-bot-worldchain

# 4. ログ確認
docker compose logs -f --tail=100 morpho-liq-bot-base morpho-liq-bot-worldchain morpho-liq-bot-hyperevm
```
