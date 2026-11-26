@echo off
chcp 65001 >nul
cd /d "%~dp0"

echo Stopping all DeFi Bot containers...
docker compose --profile all down --remove-orphans

echo.
echo Done.
pause
