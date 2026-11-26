@echo off
setlocal enabledelayedexpansion
chcp 65001 >nul
cd /d "%~dp0"
set "DOCKER_BUILDKIT=1"
set "COMPOSE_DOCKER_CLI_BUILD=1"

echo ============================================================
echo  Crypto Bot All-in-One Launcher (LP + Spot Grid + Hyperliquid)
echo ============================================================

if not exist ".env" (
    if exist ".env.example" (
        copy /Y ".env.example" ".env" >nul
        echo [INIT] Created .env from .env.example
    ) else (
        echo [ERROR] .env and .env.example not found.
        pause
        exit /b 1
    )
)

for %%F in (.env.lp.base .env.trade.bitbank .env.hl) do (
    if not exist "%%F" (
        if exist "%%F.example" (
            copy /Y "%%F.example" "%%F" >nul
            echo [INIT] Created %%F from %%F.example
        )
    )
)

set "PROFILES="

if exist ".env.lp.base" (
    set "PROFILES=!PROFILES! --profile lp"
    echo [ON] lp-bot-base ^(.env.lp.base^)
)
if exist ".env.trade.bitbank" (
    set "PROFILES=!PROFILES! --profile trade"
    echo [ON] trade-bot-bitbank ^(.env.trade.bitbank^)
)
if exist ".env.hl" (
    set "PROFILES=!PROFILES! --profile hl"
    echo [ON] hl-bot ^(.env.hl^)
)

echo.
echo Stopping legacy liquidation/DEX Arb containers if present...
for %%C in (aave-liq-bot aave-liq-bot-base aave-liq-bot-optimism aave-liq-bot-polygon dex-arb-bot-base morpho-liq-bot-base morpho-liq-bot-worldchain morpho-liq-bot-hyperevm morpho-liq-bot-arbitrum morpho-liq-bot-polygon morpho-liq-bot-katana morpho-liq-bot-monad morpho-liq-bot-optimism morpho-liq-bot-ethereum) do (
    docker rm -f %%C >nul 2>&1
)

echo.
echo Running: docker compose build dashboard-hub
docker compose build dashboard-hub
if errorlevel 1 (
    echo.
    echo [ERROR] Failed to build Docker image. Check Docker Desktop status.
    pause
    exit /b 1
)

echo.
echo Running: docker compose %PROFILES% up -d --no-build --remove-orphans
docker compose %PROFILES% up -d --no-build --remove-orphans
if errorlevel 1 (
    echo.
    echo [ERROR] Failed to start containers. Check Docker Desktop status and .env files.
    pause
    exit /b 1
)

echo.
docker compose %PROFILES% ps
echo.
echo Dashboard URL: http://localhost:18080
echo.
pause
