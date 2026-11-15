# Moves the Rust toolchain, Cargo home and temp dir off C: before the build.
#
# Adapted from astral-sh/uv (.github/workflows/setup-dev-drive.ps1). Their
# measurements: on standard GitHub-hosted Windows runners the existing D: drive
# performs as well as or better than a ReFS Dev Drive, so use it when present.
# The checkout already lives on D:\a\..., but CARGO_HOME, RUSTUP_HOME and TEMP
# default to C:. Runners without a D: drive (larger runners) get a Dev Drive
# with antivirus filtering disabled.
#
# Must run before dtolnay/rust-toolchain and Swatinem/rust-cache: both read
# RUSTUP_HOME / CARGO_HOME from the environment.

$ErrorActionPreference = "Stop"

if (Test-Path "D:\") {
    Write-Output "Using existing drive at D:"
    $Drive = "D:"
} else {
    $Volume = New-VHD -Path C:/sctoolbox_dev_drive.vhdx -SizeBytes 40GB |
        Mount-VHD -Passthru |
        Initialize-Disk -Passthru |
        New-Partition -AssignDriveLetter -UseMaximumSize |
        Format-Volume -DevDrive -Confirm:$false -Force

    $Drive = "$($Volume.DriveLetter):"

    # https://learn.microsoft.com/en-us/windows/dev-drive/#how-do-i-designate-a-dev-drive-as-trusted
    fsutil devdrv trust $Drive
    # https://learn.microsoft.com/en-us/windows/dev-drive/#how-do-i-configure-additional-filters-on-dev-drive
    fsutil devdrv enable /disallowAv

    # Remount so the changes take effect.
    Dismount-VHD -Path C:/sctoolbox_dev_drive.vhdx
    Mount-VHD -Path C:/sctoolbox_dev_drive.vhdx

    Write-Output $Volume
    fsutil devdrv query $Drive
    Write-Output "Using Dev Drive at $Drive"
}

$Tmp = "$Drive\tmp"
$CargoHome = "$Drive\.cargo"
$RustupHome = "$Drive\.rustup"

New-Item $Tmp -ItemType Directory -Force | Out-Null
New-Item "$CargoHome\bin" -ItemType Directory -Force | Out-Null

# The image preinstalls rustup into the default CARGO_HOME; copy it over so
# rustup stays on PATH. dtolnay/rust-toolchain then installs the toolchain into
# the new RUSTUP_HOME.
$DefaultCargoHome = Join-Path $env:USERPROFILE ".cargo"
if (Test-Path $DefaultCargoHome) {
    Copy-Item -Path "$DefaultCargoHome\*" -Destination $CargoHome -Recurse -Force
}

Write-Output `
    "DEV_DRIVE=$Drive" `
    "TMP=$Tmp" `
    "TEMP=$Tmp" `
    "CARGO_HOME=$CargoHome" `
    "RUSTUP_HOME=$RustupHome" |
    Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
"$CargoHome\bin" | Out-File -FilePath $env:GITHUB_PATH -Append -Encoding utf8
