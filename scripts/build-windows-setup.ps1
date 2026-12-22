# Build the double-clickable x64 Setup.exe with the Windows runner's MSVC SDK.
# Production: -Tag v1.2.3 -OutputDirectory out (embeds the exact checkout install.ps1).
# A disposable signed fixture is available via scripts/windows-smoke.ps1 -SignedInstall.
# To build a clickable fixture, also pass -FixtureBootstrap, -FixtureAssets and
# -FixturePrefix. Launch the result normally or use /silent for a noninteractive run.
[CmdletBinding(DefaultParameterSetName = 'Release')]
param(
    [Parameter(Mandatory)][ValidatePattern('^v[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}(?:-[0-9A-Za-z.]{1,32})?\z')]
    [string]$Tag,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [Parameter(Mandatory, ParameterSetName = 'Fixture')][string]$FixtureBootstrap,
    [Parameter(Mandatory, ParameterSetName = 'Fixture')][string]$FixtureAssets,
    [Parameter(Mandatory, ParameterSetName = 'Fixture')][string]$FixturePrefix
)

$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') {
    throw 'Building Cataly Setup requires x64 Windows.'
}
$hostLine = & rustc -vV | Select-String -SimpleMatch 'host: x86_64-pc-windows-msvc'
if ($LASTEXITCODE -ne 0 -or -not $hostLine) { throw 'An x64 MSVC host toolchain is required.' }

function Quote-Literal([string]$Value) {
    return "'" + $Value.Replace("'", "''") + "'"
}

$root = Split-Path -Parent $PSScriptRoot
$bootstrap = $null
$options = "-Tag '$Tag'"
if ($PSCmdlet.ParameterSetName -eq 'Fixture') {
    $bootstrap = (Get-Item -LiteralPath $FixtureBootstrap).FullName
    $assets = Get-Item -LiteralPath $FixtureAssets
    if (-not $assets.PSIsContainer -or -not [IO.Path]::IsPathFullyQualified($FixturePrefix)) {
        throw 'The fixture needs a local asset directory and an absolute disposable program prefix.'
    }
    $options = '-NoPath -From ' + (Quote-Literal $assets.FullName) + ' -Prefix ' + (Quote-Literal $FixturePrefix)
}

$target = Join-Path ([IO.Path]::GetTempPath()) ('cataly-setup-build-' + [guid]::NewGuid().ToString('N'))
$oldArguments = $env:CATALY_SETUP_ARGUMENTS
$oldBootstrap = $env:CATALY_SETUP_FIXTURE_BOOTSTRAP
try {
    $env:CATALY_SETUP_ARGUMENTS = $options
    $env:CATALY_SETUP_FIXTURE_BOOTSTRAP = $bootstrap
    & cargo build --locked --release --package cataly-windows-setup --manifest-path (Join-Path $root 'Cargo.toml') `
        --target x86_64-pc-windows-msvc --target-dir $target `
        --config "target.x86_64-pc-windows-msvc.rustflags=['-Ctarget-feature=+crt-static']" | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'The native x64 Setup build failed.' }
    $out = [IO.Path]::GetFullPath($OutputDirectory, $PWD.ProviderPath)
    [void][IO.Directory]::CreateDirectory($out)
    $asset = Join-Path $out 'cataly-windows-x64-setup.exe'
    Copy-Item -LiteralPath (Join-Path $target 'x86_64-pc-windows-msvc/release/cataly-windows-setup.exe') -Destination $asset
    $asset
} finally {
    $env:CATALY_SETUP_ARGUMENTS = $oldArguments
    $env:CATALY_SETUP_FIXTURE_BOOTSTRAP = $oldBootstrap
    if (Test-Path -LiteralPath $target) { Remove-Item -LiteralPath $target -Recurse -Force }
}
