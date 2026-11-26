@echo off
setlocal enabledelayedexpansion
chcp 65001 >nul
cd /d "%~dp0"
set "DOCKER_BUILDKIT=1"
set "COMPOSE_DOCKER_CLI_BUILD=1"

echo ==================================================
echo  DeFi Bot All-in-One Launcher (All Public RPCs)
echo ==================================================

rem Auto-create Aave & DEX Arb env files from .example if missing (all use free public RPCs)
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

for %%F in (.env.base .env.optimism .env.polygon .env.arb.base .env.lp.base .env.trade.bitbank) do (
    if not exist "%%F" (
        if exist "%%F.example" (
            copy /Y "%%F.example" "%%F" >nul
            echo [INIT] Created %%F from %%F.example
        )
    )
)

set "MORPHO_CHAINS=base worldchain hyperevm arbitrum polygon katana monad optimism ethereum"

rem Auto-create all 9 Morpho env files from .example if missing (all use free public RPCs)
for %%C in (%MORPHO_CHAINS%) do (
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
if exist ".env.lp.base" (
    set "PROFILES=!PROFILES! --profile lp"
    echo [ON] lp-bot-base ^(.env.lp.base^)
)
if exist ".env.trade.bitbank" (
    set "PROFILES=!PROFILES! --profile trade"
    echo [ON] trade-bot-bitbank ^(.env.trade.bitbank^)
)

for %%C in (%MORPHO_CHAINS%) do (
    if exist ".env.morpho.%%C" (
        set "PROFILES=!PROFILES! --profile morpho-%%C"
        echo [ON] morpho-liq-bot-%%C ^(.env.morpho.%%C^)
    )
)

echo.
echo Running: docker compose build aave-liq-bot
docker compose build aave-liq-bot
if errorlevel 1 (
    echo.
    echo [ERROR] Failed to build Docker image. Check Docker Desktop status.
    pause
    exit /b 1
)

echo.
echo Running: docker compose %PROFILES% up -d --no-build
docker compose %PROFILES% up -d --no-build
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
