@echo off
setlocal enabledelayedexpansion
chcp 65001 >nul
cd /d "%~dp0"

echo ==================================================
echo  DeFi Bot All-in-One Launcher
echo ==================================================

if not exist ".env" (
    echo [ERROR] .env not found.
    echo Copy .env.example to .env and configure RPC_WSS_URL first.
    pause
    exit /b 1
)

rem Auto-create Morpho env files from .example if missing (uses public RPC presets)
for %%C in (base worldchain hyperevm) do (
    if not exist ".env.morpho.%%C" (
        if exist ".env.morpho.%%C.example" (
            copy /Y ".env.morpho.%%C.example" ".env.morpho.%%C" >nul
            echo [INIT] Created .env.morpho.%%C from .env.morpho.%%C.example
        )
    )
)

set "PROFILES="

if exist ".env.base" (
    set "PROFILES=!PROFILES! --profile base"
    echo [ON] aave-liq-bot-base ^(.env.base^)
)
if exist ".env.optimism" (
    set "PROFILES=!PROFILES! --profile optimism"
    echo [ON] aave-liq-bot-optimism ^(.env.optimism^)
)
if exist ".env.polygon" (
    set "PROFILES=!PROFILES! --profile polygon"
    echo [ON] aave-liq-bot-polygon ^(.env.polygon^)
)
if exist ".env.arb.base" (
    set "PROFILES=!PROFILES! --profile arb"
    echo [ON] dex-arb-bot-base ^(.env.arb.base^)
)
if exist ".env.morpho.base" (
    set "PROFILES=!PROFILES! --profile morpho-base"
    echo [ON] morpho-liq-bot-base ^(.env.morpho.base^)
)
if exist ".env.morpho.worldchain" (
    set "PROFILES=!PROFILES! --profile morpho-worldchain"
    echo [ON] morpho-liq-bot-worldchain ^(.env.morpho.worldchain^)
)
if exist ".env.morpho.hyperevm" (
    set "PROFILES=!PROFILES! --profile morpho-hyperevm"
    echo [ON] morpho-liq-bot-hyperevm ^(.env.morpho.hyperevm^)
)

echo.
echo Running: docker compose %PROFILES% up -d --build
docker compose %PROFILES% up -d --build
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
