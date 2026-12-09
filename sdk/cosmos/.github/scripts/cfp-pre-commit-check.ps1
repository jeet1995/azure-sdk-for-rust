# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
#
# Lightweight deterministic pre-commit / hook check for Rust Cosmos CFP work.
# Enforces 0034-change-feed-processor.md and 0035-change-feed-processor-test-plan.md
# guardrails without requiring prompt-driven reminders.
#
# Usage:
#   pwsh -NoProfile -File sdk/cosmos/.github/scripts/cfp-pre-commit-check.ps1
#   pwsh -NoProfile -File sdk/cosmos/.github/scripts/cfp-pre-commit-check.ps1 -BaseRef upstream/main -RunDst
#
# Optional .git/hooks/pre-commit shim (make executable on Unix or invoke via sh):
#   #!/usr/bin/env sh
#   pwsh -NoProfile -File "$(git rev-parse --show-toplevel)/sdk/cosmos/.github/scripts/cfp-pre-commit-check.ps1" || exit 1
#
# Optional Copilot hook (.github/hooks/cfp-guard.json):
#   {
#     "hooks": {
#       "PreCommit": [{ "command": "pwsh -NoProfile -File sdk/cosmos/.github/scripts/cfp-pre-commit-check.ps1" }]
#     }
#   }

[CmdletBinding()]
param(
    [string]$BaseRef = "upstream/main",
    [switch]$RunDst,
    [switch]$SkipNativeDiffCheck
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

function Invoke-Step {
    param(
        [Parameter(Mandatory)][string]$Name,
        [Parameter(Mandatory)][scriptblock]$Action
    )
    Write-Host "==> $Name"
    & $Action
    if ($LASTEXITCODE -ne 0) {
        Write-Host "FAILED: $Name (exit code $LASTEXITCODE)" -ForegroundColor Red
        exit 1
    }
}

$repoRoot = (git rev-parse --show-toplevel).Trim()
if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($repoRoot)) {
    Write-Host "FAILED: Not inside a git repository." -ForegroundColor Red
    exit 1
}

Push-Location $repoRoot
try {
    # 0. Guard against mixing CFP spec changes (0034/0035) with Rust code changes in one commit
    Write-Host "==> Checking staged files to ensure spec deltas are not mixed with Rust code"
    $stagedFiles = git diff --cached --name-only 2>$null
    if ($LASTEXITCODE -eq 0 -and $stagedFiles) {
        $hasSpec = $stagedFiles | Where-Object { $_ -match "0034-change-feed-processor\.md$|0035-change-feed-processor-test-plan\.md$" }
        $hasRust = $stagedFiles | Where-Object { $_ -match "\.rs$" }
        if ($hasSpec -and $hasRust) {
            Write-Host "FAILED: Staged commit mixes 0034/0035 spec changes with Rust (.rs) code changes." -ForegroundColor Red
            Write-Host "Split approved spec deltas into their own commit per cosmos.cfp.instructions.md." -ForegroundColor Red
            exit 1
        }
    }

    # 1. Guard against premature CFP C ABI additions in azure_data_cosmos_driver_native
    if (-not $SkipNativeDiffCheck) {
        Write-Host "==> Checking azure_data_cosmos_driver_native for unintended CFP C ABI changes"
        $nativePath = [System.IO.Path]::Combine("sdk", "cosmos", "azure_data_cosmos_driver_native")
        $nativeDiff = git diff --name-only "$BaseRef" -- "$nativePath" 2>$null
        if ($LASTEXITCODE -eq 0 -and -not [string]::IsNullOrWhiteSpace(($nativeDiff -join ""))) {
            $cfpNative = $nativeDiff | Where-Object { $_ -match "change_feed|processor" }
            if ($cfpNative) {
                Write-Host "FAILED: Unintended CFP C ABI changes detected in azure_data_cosmos_driver_native:" -ForegroundColor Red
                $cfpNative | ForEach-Object { Write-Host "  $_" -ForegroundColor Red }
                exit 1
            }
        }
    }

    # 2. Guard against wall-clock UTC arithmetic in monotonic runtime actors & bootstrap
    Write-Host "==> Checking runtime actors and bootstrap for forbidden wall-clock UTC arithmetic"
    $cfpDir = [System.IO.Path]::Combine(
        $repoRoot, "sdk", "cosmos", "azure_data_cosmos_driver", "src", "change_feed", "processor"
    )
    $guardedFiles = @("lease_actor.rs", "supervisor.rs", "bootstrap.rs")
    $utcMathPatterns = @(
        "utc_now\(\)\s*[\+\-]",
        "last_heartbeat_at\s*\.checked_add",
        "last_heartbeat_at\s*[\+\-]",
        "processed_at\s*[\+\-]",
        "expires_at\s*[<>=]"
    )
    foreach ($fileName in $guardedFiles) {
        $fullPath = [System.IO.Path]::Combine($cfpDir, $fileName)
        if (-not (Test-Path $fullPath)) {
            continue
        }
        $lines = Get-Content -Path $fullPath
        for ($i = 0; $i -lt $lines.Count; $i++) {
            $line = $lines[$i]
            if ($line -match "^\s*//") {
                continue
            }
            foreach ($pattern in $utcMathPatterns) {
                if ($line -match $pattern) {
                    Write-Host "FAILED: Wall-clock UTC scheduling/expiry arithmetic in $fileName line $($i + 1):" -ForegroundColor Red
                    Write-Host "  $line" -ForegroundColor Red
                    Write-Host "Use monotonic Clock::now() (Instant) per 0034-change-feed-processor.md." -ForegroundColor Red
                    exit 1
                }
            }
        }
    }

    # 3. Formatting check
    Invoke-Step -Name "cargo fmt --check (azure_data_cosmos_driver & azure_data_cosmos)" -Action {
        cargo fmt -p azure_data_cosmos_driver -p azure_data_cosmos -- --check
    }

    # 4. Default-features GA build check (guarantees zero ungated GA breakage)
    Invoke-Step -Name "cargo check default features (GA blast-radius check)" -Action {
        cargo check -p azure_data_cosmos -p azure_data_cosmos_driver --all-targets
    }

    # 5. Clippy with all features & all targets
    Invoke-Step -Name "cargo clippy --all-features --all-targets" -Action {
        cargo clippy -p azure_data_cosmos_driver -p azure_data_cosmos --all-features --all-targets -- -D warnings
    }

    # 6. Fast deterministic Tier 1 CFP unit tests (+ Tier 2 DST when present)
    Invoke-Step -Name "cargo test CFP driver unit tests (Tier 1 FakeClock)" -Action {
        cargo test -p azure_data_cosmos_driver --all-features --lib change_feed::processor
    }

    if ($RunDst) {
        Invoke-Step -Name "cargo test CFP deterministic simulation suite (Tier 2 DST)" -Action {
            cargo test -p azure_data_cosmos_driver --all-features --lib change_feed::processor::dst
        }
    }

    Write-Host "All CFP pre-commit guardrails passed."
}
finally {
    Pop-Location
}
