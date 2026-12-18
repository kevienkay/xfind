# Shared acceptance logic; --ui-smoke is opt-in for the future remote desktop.
$ErrorActionPreference = 'Stop'
$env:PYTHONUTF8 = '1'
& python (Join-Path $PSScriptRoot 'verify-desktop.py') @args
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
