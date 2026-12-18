Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

function Show-Usage {
    @"
leuild-Builder project entry point (run.ps1)

Usage:
  .\run.ps1 check                 Run cargo check --all-targets with -D warnings
  .\run.ps1 build                 Build debug binaries (GUI + CLI)
  .\run.ps1 test                  Run unit and integration tests
  .\run.ps1 lint                  Run cargo clippy (requires clippy component)
  .\run.ps1 fmt                   Check formatting (requires rustfmt component)
  .\run.ps1 run [args...]         Launch the desktop GUI (leuild-builder)
  .\run.ps1 cli [args...]         Run the terminal CLI (leuild-builder-cli)
  .\run.ps1 help                  Show this help

Examples:
  .\run.ps1 check
  .\run.ps1 build --release
  .\run.ps1 test
  .\run.ps1 run
  .\run.ps1 run --workspace . --lang zh
  .\run.ps1 cli doctor
  .\run.ps1 cli serve --port 8787 --workspace .
  .\run.ps1 cli tools
  .\run.ps1 cli run --verbose "/workspace"
  .\run.ps1 cli run --verbose "/read Cargo.toml"
  .\run.ps1 cli run --verbose '--' -literal-task

Notes:
  - In Windows PowerShell 5.1, quote '--' as '--' when forwarding a literal
    double-dash separator through run.ps1, because PowerShell consumes unquoted '--'.
  - If script execution is restricted, run:
      powershell -NoProfile -ExecutionPolicy Bypass -File .\run.ps1 test
  - If cargo is not on PATH, set CARGO_HOME (and RUSTUP_HOME if using a custom
    toolchain directory) in your current shell before invoking run.ps1.
"@
}

function Resolve-CargoPath {
    $cmd = Get-Command cargo -ErrorAction SilentlyContinue
    if ($cmd) {
        return @{ Exe = $cmd.Source; AddedDir = $null }
    }

    $candidates = @()
    if ($env:CARGO_HOME) {
        $candidates += (Join-Path $env:CARGO_HOME "bin\cargo.exe")
    }
    if ($env:USERPROFILE) {
        $candidates += (Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe")
    }

    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -ErrorAction SilentlyContinue) {
            $binDir = Split-Path -Parent $candidate
            return @{ Exe = $candidate; AddedDir = $binDir }
        }
    }

    throw "cargo was not found on PATH or in CARGO_HOME / USERPROFILE\.cargo\bin. Install Rust (1.95+) or set CARGO_HOME and RUSTUP_HOME in the current shell."
}

[string[]]$rawArgs = @($args)
$action = if ($rawArgs.Length -gt 0) { $rawArgs[0] } else { "help" }
[string[]]$forwardArgs = @()
if ($rawArgs.Length -gt 1) {
    $forwardArgs = [string[]]@($rawArgs[1..($rawArgs.Length - 1)])
}

if ($action -in @("help", "-h", "--help")) {
    Show-Usage
    exit 0
}

$validActions = @("build", "check", "test", "lint", "fmt", "run", "cli")
if ($validActions -notcontains $action) {
    [Console]::Error.WriteLine("Unknown action '$action'. Valid actions: $($validActions -join ', '), help.")
    exit 2
}

$projectRoot = $PSScriptRoot
$manifestPath = Join-Path $projectRoot "Cargo.toml"
$resolved = Resolve-CargoPath
$cargoExe = $resolved.Exe

$prevPath = $env:PATH
$hadRustFlags = Test-Path Env:RUSTFLAGS
$prevRustFlags = if ($hadRustFlags) { $env:RUSTFLAGS } else { $null }

if ($resolved.AddedDir) {
    $env:PATH = "$($resolved.AddedDir);$env:PATH"
}

try {
    switch ($action) {
        "check" {
            if ($prevRustFlags) {
                $env:RUSTFLAGS = "$prevRustFlags -D warnings"
            } else {
                $env:RUSTFLAGS = "-D warnings"
            }
            & $cargoExe check --manifest-path $manifestPath --all-targets @forwardArgs
        }
        "build" {
            & $cargoExe build --manifest-path $manifestPath @forwardArgs
        }
        "test" {
            & $cargoExe test --manifest-path $manifestPath @forwardArgs
        }
        "lint" {
            & $cargoExe clippy --manifest-path $manifestPath --all-targets @forwardArgs -- -D warnings
        }
        "fmt" {
            & $cargoExe fmt --manifest-path $manifestPath --all -- --check @forwardArgs
        }
        "run" {
            if ($forwardArgs.Length -gt 0 -and $forwardArgs[0] -eq "--") {
                if ($forwardArgs.Length -gt 1) {
                    $forwardArgs = [string[]]@($forwardArgs[1..($forwardArgs.Length - 1)])
                } else {
                    $forwardArgs = [string[]]@()
                }
            }
            & $cargoExe run --manifest-path $manifestPath --bin leuild-builder -- @forwardArgs
        }
        "cli" {
            if ($forwardArgs.Length -gt 0 -and $forwardArgs[0] -eq "--") {
                if ($forwardArgs.Length -gt 1) {
                    $forwardArgs = [string[]]@($forwardArgs[1..($forwardArgs.Length - 1)])
                } else {
                    $forwardArgs = [string[]]@()
                }
            }
            & $cargoExe run --manifest-path $manifestPath --bin leuild-builder-cli -- @forwardArgs
        }
    }
    exit $LASTEXITCODE
} finally {
    $env:PATH = $prevPath
    if ($hadRustFlags) {
        $env:RUSTFLAGS = $prevRustFlags
    } else {
        Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
    }
}
