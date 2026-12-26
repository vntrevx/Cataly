# Runtime only: pwsh -NoProfile -File scripts/windows-smoke.ps1 -Binary target/release/cataly.exe
# Signed local install and silent Setup: pwsh -NoProfile -File scripts/windows-smoke.ps1 -SignedInstall
# SignedInstall needs the 0.3.0 commit in the local Git history.
# Add -SetupWizard to click Install instead of the successful silent run.
# The pinned stock-OMP contract covers the owner-authorized restart and its Discord reply.
[CmdletBinding(DefaultParameterSetName = 'Runtime')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Runtime')]
    [string]$Binary,
    [Parameter(Mandatory, ParameterSetName = 'Install')]
    [switch]$SignedInstall,
    [Parameter(ParameterSetName = 'Install')]
    [switch]$SetupWizard,
    [Parameter(ParameterSetName = 'Runtime')]
    [string]$Version,
    [Parameter(ParameterSetName = 'Runtime')]
    [string]$Commit
)

$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') {
    throw 'Run this smoke on Windows x64, not through a cross compiler or emulator.'
}

$root = Split-Path -Parent $PSScriptRoot
if (-not $SignedInstall) {
    $Binary = (Resolve-Path -LiteralPath $Binary).ProviderPath
}
$scratch = Join-Path ([IO.Path]::GetTempPath()) ("cataly smoke " + [guid]::NewGuid().ToString('N'))
$utf8 = [Text.UTF8Encoding]::new($false)
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try { $sid = $identity.User.Value } finally { $identity.Dispose() }
$isolated = @{
    HOME = Join-Path $scratch 'home'
    USERPROFILE = Join-Path $scratch 'home'
    APPDATA = Join-Path $scratch 'roaming'
    LOCALAPPDATA = Join-Path $scratch 'local'
    XDG_CONFIG_HOME = Join-Path $scratch 'config'
    XDG_STATE_HOME = Join-Path $scratch 'state'
    XDG_DATA_HOME = Join-Path $scratch 'data'
    XDG_CACHE_HOME = Join-Path $scratch 'cache'
    XDG_RUNTIME_DIR = Join-Path $scratch 'runtime'
    PI_CODING_AGENT_DIR = Join-Path $scratch 'omp'
    TEMP = Join-Path $scratch 'temp'
    TMP = Join-Path $scratch 'temp'
}

function New-PrivateDirectory([string]$Path) {
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetSecurityDescriptorSddlForm("O:${sid}D:P(A;OICI;FA;;;$sid)")
    [void][IO.FileSystemAclExtensions]::CreateDirectory($acl, $Path)
}

function Start-SandboxProcess([string]$Program, [string[]]$Arguments, [switch]$Writable,
        [hashtable]$ExtraEnv = @{}) {
    $info = [Diagnostics.ProcessStartInfo]::new($Program)
    $info.WorkingDirectory = $scratch
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.RedirectStandardInput = $Writable
    $info.StandardOutputEncoding = $utf8
    $info.StandardErrorEncoding = $utf8
    if ($Writable) { $info.StandardInputEncoding = $utf8 }
    foreach ($arg in $Arguments) { $info.ArgumentList.Add($arg) }
    $info.Environment.Clear()
    foreach ($name in @('SystemRoot', 'WINDIR', 'SystemDrive', 'ComSpec', 'OS',
            'PROCESSOR_ARCHITECTURE', 'PROCESSOR_ARCHITEW6432', 'PATH', 'PATHEXT')) {
        $value = [Environment]::GetEnvironmentVariable($name)
        if ($null -ne $value) { $info.Environment[$name] = $value }
    }
    foreach ($name in $isolated.Keys) { $info.Environment[$name] = $isolated[$name] }
    foreach ($name in $ExtraEnv.Keys) { $info.Environment[$name] = $ExtraEnv[$name] }
    $process = [Diagnostics.Process]::Start($info)
    @{
        Process = $process
        Stdout = $process.StandardOutput.ReadToEndAsync()
        Stderr = $process.StandardError.ReadToEndAsync()
    }
}

function Complete-Process($Run, [int]$Milliseconds, [string]$Stage) {
    $timedOut = -not $Run.Process.WaitForExit($Milliseconds)
    if ($timedOut) {
        $Run.Process.Kill($true)
        if (-not $Run.Process.WaitForExit(5000)) {
            throw "$Stage (PID $($Run.Process.Id)) did not exit within $Milliseconds ms or after termination."
        }
    }
    @{
        Code = $Run.Process.ExitCode
        Out = $Run.Stdout.WaitAsync([TimeSpan]::FromSeconds(5)).GetAwaiter().GetResult()
        Err = $Run.Stderr.WaitAsync([TimeSpan]::FromSeconds(5)).GetAwaiter().GetResult()
        TimedOut = $timedOut
    }
}

function Invoke-Cataly([string[]]$Arguments, [int[]]$Allowed = @(0), [int]$Milliseconds = 15000) {
    $run = Start-SandboxProcess $Binary $Arguments
    try {
        $reply = Complete-Process $run $Milliseconds "cataly $Arguments"
        if ($reply.TimedOut) {
            throw "cataly $Arguments timed out: $($reply.Err)`n$($reply.Out)"
        }
        if ($reply.Code -notin $Allowed) {
            throw "cataly $Arguments exited $($reply.Code): $($reply.Err)`n$($reply.Out)"
        }
        $reply
    } finally {
        $run.Process.Dispose()
    }
}

function Invoke-InstallerSmoke([string]$Stage, [string]$Program, [string[]]$Arguments,
        [int]$Milliseconds, [string]$Key, [hashtable]$ExtraEnv = @{}) {
    Write-Host "Checking $Stage..."
    $run = Start-SandboxProcess $Program $Arguments -ExtraEnv $ExtraEnv
    try {
        $reply = Complete-Process $run $Milliseconds $Stage
        # The bootstrap announces its public trust key; keep the temporary key out of CI output.
        $reply.Out = $reply.Out.Replace($Key, '[test public key]')
        $reply.Err = $reply.Err.Replace($Key, '[test public key]')
        if ($reply.TimedOut) {
            throw "$Stage did not finish within $Milliseconds ms: $($reply.Err)`n$($reply.Out)"
        }
        $reply
    } finally {
        $run.Process.Dispose()
    }
}

function Invoke-Bootstrap([string]$Stage, [string]$Script, [string]$Assets, [string]$Prefix, [string]$Key,
        [switch]$RestrictedSession) {
    $argv = @(
        '-NoProfile', '-NonInteractive', '-File', $Script, '-From', $Assets, '-Prefix', $Prefix, '-NoPath',
        '-SetupProgress'
    )
    $extra = @{}
    if ($RestrictedSession) {
        $argv += '-PrepareOmp'
        $extra.CATALY_LAUNCH = 'not-an-owner'
    }
    # Cold PowerShell and a freshly compiled verifier may also trigger first-run scanning.
    Invoke-InstallerSmoke $Stage (Join-Path $PSHOME 'pwsh.exe') $argv 120000 $Key -ExtraEnv $extra
}

function Invoke-Setup([string]$Stage, [string]$Program, [string]$Key, [switch]$Interactive) {
    $argv = if ($Interactive) { @() } else { @('/silent') }
    $milliseconds = if ($Interactive) { 180000 } else { 120000 }
    # Seed PowerShell 7's module path ahead of Windows PowerShell 5.1 so Setup proves isolation
    # when launched from pwsh (Start-SandboxProcess otherwise drops PSModulePath).
    $extraEnv = @{
        PSModulePath = (Join-Path $PSHOME 'Modules') + ';' +
            (Join-Path ([Environment]::SystemDirectory) 'WindowsPowerShell\v1.0\Modules')
    }
    Invoke-InstallerSmoke $Stage $Program $argv $milliseconds $Key -ExtraEnv $extraEnv
}

function Stop-SandboxHub([string]$Runtime, $Hub) {
    $socket = Join-Path $isolated.XDG_RUNTIME_DIR 'cataly/hub.sock'
    $relay = Start-SandboxProcess $Runtime @('--internal-bridge-pipe', $socket) -Writable
    try {
        $relay.Process.StandardInput.WriteLine('{"v":1,"id":17,"method":"hub.stop","params":{}}')
        $relay.Process.StandardInput.Flush()
        $reply = Complete-Process $relay 20000 'hub.stop bridge'
        if ($reply.TimedOut -or $reply.Code -ne 0 -or $reply.Out -cnotmatch '^\r?\n\{"v":1,"id":17,"ok":\{\}\}\r?\n$') {
            throw "Hub did not acknowledge a graceful stop: $($reply.Err) $($reply.Out)"
        }
        $end = Complete-Process $Hub 15000 'hub shutdown'
        if ($end.TimedOut -or $end.Code -ne 0) { throw "The hub did not exit cleanly: $($end.Err)" }
    } finally {
        if (-not $relay.Process.HasExited) { $relay.Process.Kill($true) }
        $relay.Process.Dispose()
    }
}

function Invoke-HubSmoke([string]$Runtime, [string]$ExpectedVersion) {
    $hub = Start-SandboxProcess $Runtime @('hub')
    try {
        $deadline = [Diagnostics.Stopwatch]::StartNew()
        do {
            if ($hub.Process.HasExited) { throw "Hub exited early: $($hub.Stderr.GetAwaiter().GetResult())" }
            $status = Invoke-Cataly @('status', '--json') -Allowed @(0, 1, 2, 3) -Milliseconds 5000
            if ($status.Code -eq 0) { break }
            Start-Sleep -Milliseconds 100
        } while ($deadline.Elapsed.TotalSeconds -lt 15)

        if ($status.Code -ne 0) {
            throw "Hub did not answer: $($status.Err)`n$($status.Out)"
        }
        $live = $status.Out | ConvertFrom-Json
        if ($live.pid -ne $hub.Process.Id -or $live.version -ne $ExpectedVersion -or $null -ne $live.config_error) {
            throw "Status did not come from the new, correctly configured hub: $($status.Out)"
        }
        $health = Invoke-Cataly @('health', '--json') -Allowed @(0, 1)
        $checks = $health.Out | ConvertFrom-Json
        if (-not $checks.checks.Count -or ($health.Code -eq 1 -and $checks.warn -ne $true)) {
            throw "The hub did not return a valid health report: $($health.Out) $($health.Err)"
        }
        Write-Host "Hub $($live.pid) ($ExpectedVersion) answered status and health ($($checks.checks.Count) checks)."
        Stop-SandboxHub $Runtime $hub
    } finally {
        try {
            if (-not $hub.Process.HasExited) { $hub.Process.Kill($true) }
            $result = Complete-Process $hub 5000 'hub cleanup'
            if ($result.Err) { Write-Host $result.Err }
        } finally {
            $hub.Process.Dispose()
        }
    }
}

function Find-OpenSsl {
    $command = Get-Command openssl.exe -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($command) { return $command.Source }
    $git = Get-Command git.exe -CommandType Application | Select-Object -First 1
    $gitRoot = Split-Path -Parent (Split-Path -Parent $git.Source)
    foreach ($relative in @('usr/bin/openssl.exe', 'mingw64/bin/openssl.exe')) {
        $candidate = Join-Path $gitRoot $relative
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { return $candidate }
    }
    throw 'OpenSSL 3 with Ed25519 support is required for signed-install smoke.'
}

function Assert-Version {
    $report = (Invoke-Cataly @('version', '--json')).Out | ConvertFrom-Json
    if ($report.target -ne 'windows-x64' -or $report.version -ne $Version -or
            ($Commit -and $report.commit -ne $Commit) -or 'edition' -in $report.PSObject.Properties.Name) {
        throw "Unexpected version report from $Binary`: $($report | ConvertTo-Json -Compress)"
    }
    Write-Host "$Binary reports $($report.version) ($($report.target), $($report.commit))"
}

function Build-SmokeBinary([string]$Source, [string]$Revision, [string[]]$Options = @()) {
    $oldKey = $env:CATALY_RELEASE_KEY
    $oldCommit = $env:CATALY_COMMIT
    try {
        $env:CATALY_RELEASE_KEY = $testKey
        $env:CATALY_COMMIT = $Revision
        & cargo build --locked --release --bin cataly @Options --manifest-path (Join-Path $Source 'Cargo.toml') `
            --target x86_64-pc-windows-msvc --target-dir $target `
            --config "target.x86_64-pc-windows-msvc.rustflags=['-Ctarget-feature=+crt-static']"
        if ($LASTEXITCODE -ne 0) { throw "Signed Windows release build failed for $Revision." }
    } finally {
        $env:CATALY_RELEASE_KEY = $oldKey
        $env:CATALY_COMMIT = $oldCommit
    }
}

function Write-Bridge([string]$Path) {
    $extension = (Invoke-Cataly @('extension')).Out
    if ([string]::IsNullOrWhiteSpace($extension)) { throw 'Cataly produced no extension.' }
    [IO.File]::WriteAllText($Path, $extension, $utf8)
}

function New-ManifestSignature([string]$Directory, [string[]]$Names) {
    $lines = foreach ($name in $Names) {
        $hash = (Get-FileHash -LiteralPath (Join-Path $Directory $name) -Algorithm SHA256).Hash
        "$($hash.ToLowerInvariant())  $name`n"
    }
    $sums = Join-Path $Directory 'SHA256SUMS'
    $rawSignature = Join-Path $scratch 'sig.bin'
    [IO.File]::WriteAllText($sums, ($lines -join ''), $utf8)
    & $openssl pkeyutl -sign -rawin -inkey $pem -in $sums -out $rawSignature
    if ($LASTEXITCODE -ne 0) { throw 'Could not sign SHA256SUMS.' }
    $sig = [IO.File]::ReadAllBytes($rawSignature)
    if ($sig.Length -ne 64) { throw 'Expected a 64-byte signature.' }
    return ,$sig
}

function Invoke-CoreUpgrade([string]$Prefix) {
    $revision = '8004a1292fe272c5529041147cd19cfb2c83cc3e'
    $source = Join-Path $scratch 'v0.3.0'
    $archive = "$source.zip"
    & git archive --format=zip --output $archive $revision
    if ($LASTEXITCODE -ne 0) { throw "Could not archive frozen 0.3.0 source at $revision." }
    [IO.Compression.ZipFile]::ExtractToDirectory($archive, $source)

    # Reuse the candidate's compiled dependencies. Only the pinned historical source has editions.
    Build-SmokeBinary $source $revision -Options @('--no-default-features')
    $Binary = $buildOutput
    $coreHash = (Get-FileHash -LiteralPath $Binary).Hash
    $oldAssets = Join-Path $scratch '0.3.0 assets'
    New-PrivateDirectory $oldAssets
    $name = 'cataly-0.3.0-windows-x64-core'
    Copy-Item -LiteralPath $Binary -Destination (Join-Path $oldAssets $name)
    Write-Bridge (Join-Path $oldAssets 'cataly-0.3.0.ts')
    $sig = New-ManifestSignature $oldAssets @($name, 'cataly-0.3.0.ts')
    [IO.File]::WriteAllText((Join-Path $oldAssets 'SHA256SUMS.sig'), [Convert]::ToHexString($sig).ToLowerInvariant(), $utf8)

    # Setup embeds a fixed disposable prefix. Set aside the fresh-install fixture and its bridge.
    Move-Item -LiteralPath $Prefix -Destination (Join-Path $scratch 'fresh setup program')
    $isolated.PI_CODING_AGENT_DIR = Join-Path $scratch '0.3.0 omp'
    New-PrivateDirectory $isolated.PI_CODING_AGENT_DIR
    (Invoke-Cataly @('install', '--from', $oldAssets, '--prefix', $Prefix, '--no-path')).Out | Write-Host
    $Binary = Join-Path $Prefix 'bin/cataly.exe'
    $core = Join-Path $Prefix 'versions/0.3.0/cataly.exe'
    $candidate = Join-Path $Prefix "versions/$Version/cataly.exe"
    function Assert-Core {
        $report = (Invoke-Cataly @('version', '--json')).Out | ConvertFrom-Json
        if ($report.version -cne '0.3.0' -or $report.edition -cne 'core' -or $report.commit -cne $revision -or
                $report.target -cne 'windows-x64' -or (Get-FileHash -LiteralPath $core).Hash -cne $coreHash) {
            throw "Expected the original 0.3.0 Core executable: $($report | ConvertTo-Json -Compress)"
        }
    }
    Assert-Core
    Invoke-HubSmoke $core '0.3.0'
    $upgrade = Invoke-Setup 'Setup upgrades the frozen 0.3.0 Core installation' $setup $testKey
    if ($upgrade.Code -ne 0) { throw "Setup upgrade failed: $($upgrade.Err)`n$($upgrade.Out)" }
    Assert-Version
    Invoke-HubSmoke $candidate $Version

    # With no delete sharing, the old updater cannot replace this file. It must recognize
    # the image retained by Setup and reuse it through the real installed command.
    $held = [IO.File]::Open($candidate, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
    try {
        (Invoke-Cataly @('rollback', '--expect', '0.3.0', '--prefix', $Prefix)).Out | Write-Host
        Assert-Core
        Invoke-HubSmoke $core '0.3.0'
        (Invoke-Cataly @('update', '--from', $assets, '--prefix', $Prefix)).Out | Write-Host
        Assert-Version
        (Invoke-Cataly @('status', '--install', '--prefix', $Prefix)).Out | Write-Host
    } finally {
        $held.Dispose()
    }
    Invoke-HubSmoke $candidate $Version
}

$runtime = $Binary
$target = $null
try {
    New-PrivateDirectory $scratch
    foreach ($dir in ($isolated.Values | Sort-Object -Unique)) { New-PrivateDirectory $dir }
    $config = Join-Path $isolated.XDG_CONFIG_HOME 'cataly/config.toml'
    $configDir = Split-Path -Parent $config
    New-PrivateDirectory $configDir
    [IO.File]::WriteAllText($config, "[update]`ncheck = false`n", $utf8)
    # Match the runtime's owner check even when elevated Windows tokens default to group ownership.
    $fileAcl = [Security.AccessControl.FileSecurity]::new()
    $fileAcl.SetSecurityDescriptorSddlForm("O:${sid}D:P(A;;FA;;;$sid)")
    Set-Acl -LiteralPath $config -AclObject $fileAcl
    Push-Location $root
    try {
        if (-not $Version) {
            $Version = Select-String -Path Cargo.toml -Pattern '^version = "([^"]+)"$' |
                Select-Object -First 1 -ExpandProperty Matches |
                ForEach-Object { $_.Groups[1].Value }
            if (-not $Version) { throw 'Cargo.toml has no package version.' }
        }
        if ($SignedInstall) {
            $hostLine = & rustc -vV | Select-String -SimpleMatch 'host: x86_64-pc-windows-msvc'
            if ($LASTEXITCODE -ne 0 -or -not $hostLine) { throw 'An x64 MSVC host toolchain is required.' }
            $Commit = (& git rev-parse HEAD)
            if ($LASTEXITCODE -ne 0) { throw 'Could not read the build commit.' }
            $openssl = Find-OpenSsl
            $pem = Join-Path $scratch 'key.pem'
            $der = Join-Path $scratch 'key.der'
            & $openssl genpkey -algorithm ed25519 -out $pem
            if ($LASTEXITCODE -ne 0) { throw 'Could not generate an Ed25519 signing key.' }
            & $openssl pkey -in $pem -pubout -outform DER -out $der
            if ($LASTEXITCODE -ne 0) { throw 'Could not read the Ed25519 public key.' }
            $key = [IO.File]::ReadAllBytes($der)
            if ($key.Length -ne 44) { throw 'Unexpected Ed25519 public key length.' }
            $testKey = [Convert]::ToHexString($key, 12, 32).ToLowerInvariant()
            $source = $root
            if ($Version -eq '0.3.0') {
                # Before the release bump, build the working sources with a strictly newer
                # package version. Keep both the checkout and its lockfile untouched.
                $Version = '0.3.1'
                $source = Join-Path $scratch 'candidate'
                New-PrivateDirectory $source
                Copy-Item -LiteralPath 'Cargo.toml', 'Cargo.lock', 'build.rs', 'src', 'crates', 'assets' `
                    -Destination $source -Recurse
                $bridgeSource = Join-Path $source 'extension'
                New-PrivateDirectory $bridgeSource
                Copy-Item -LiteralPath 'extension/cataly.ts', 'extension/worker-memory.ts' -Destination $bridgeSource
                $package = '(?m)^(name = "cataly"\r?\nversion = ")0\.3\.0"(?=\r?$)'
                foreach ($file in @('Cargo.toml', 'Cargo.lock')) {
                    $path = Join-Path $source $file
                    $text = [IO.File]::ReadAllText($path) -creplace $package, ('${1}' + $Version + '"')
                    [IO.File]::WriteAllText($path, $text, $utf8)
                }
            }
            $assets = Join-Path $scratch 'assets'
            [void][IO.Directory]::CreateDirectory($assets)
            $assetName = "cataly-$Version-windows-x64"
            # Opus's MSBuild tracker appends deep paths. Keep its build root short, while
            # the separate runtime fixture below still tests directories with spaces.
            $target = Join-Path $root ('target/ws-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
            $buildOutput = Join-Path $target 'x86_64-pc-windows-msvc/release/cataly.exe'
            Build-SmokeBinary $source $Commit
            $Binary = $buildOutput
            Assert-Version
            Copy-Item -LiteralPath $Binary -Destination (Join-Path $assets $assetName)
            # Match release.sh: one image, both signed download names.
            [void](New-Item -ItemType HardLink -Path (Join-Path $assets "$assetName-core") -Target (Join-Path $assets $assetName))
            $extensionName = "cataly-$Version.ts"
            Write-Bridge (Join-Path $assets $extensionName)
            $bootstrap = Join-Path $scratch 'install.ps1'
            $bootstrapText = [IO.File]::ReadAllText((Join-Path $root 'install.ps1'))
            $trustLine = [regex]::Matches($bootstrapText, '(?m)^\$ReleaseKey = ''[0-9a-f]{64}''(?=\r?$)')
            if ($trustLine.Count -ne 1) { throw 'Expected one pinned key in install.ps1.' }
            [IO.File]::WriteAllText(
                $bootstrap, $bootstrapText.Replace($trustLine[0].Value, "`$ReleaseKey = '$testKey'"), $utf8
            )
            $program = Join-Path $isolated.LOCALAPPDATA 'Cataly'
            $installed = Join-Path $program 'bin/cataly.exe'
            $setupPrefix = Join-Path $scratch 'setup program'
            $setup = & (Join-Path $PSScriptRoot 'build-windows-setup.ps1') -Tag "v$Version" `
                -OutputDirectory $scratch -FixtureBootstrap $bootstrap -FixtureAssets $assets -FixturePrefix $setupPrefix
            & (Join-Path $PSScriptRoot 'check-windows-runtime.ps1') $setup (Join-Path $assets $assetName)
            $setupName = 'cataly-windows-x64-setup.exe'
            $manager = Join-Path $assets $setupName
            Copy-Item -LiteralPath $setup -Destination $manager
            $signature = Join-Path $assets 'SHA256SUMS.sig'
            $sig = New-ManifestSignature $assets @($assetName, "$assetName-core", $extensionName, $setupName)
            $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
            $missing = Invoke-Bootstrap 'bootstrap rejects a missing signature' $bootstrap $assets $program $testKey
            if ($missing.Code -eq 0 -or ($missing.Out + $missing.Err) -notmatch 'SHA256SUMS\.sig' -or
                    (Test-Path -LiteralPath $program)) {
                throw "Missing signature was not refused before install: $($missing.Err)`n$($missing.Out)"
            }
            $sig[0] = $sig[0] -bxor 1
            [IO.File]::WriteAllText($signature, [Convert]::ToHexString($sig).ToLowerInvariant(), $utf8)
            $tampered = Invoke-Bootstrap 'bootstrap rejects a tampered signature' $bootstrap $assets $program $testKey
            if ($tampered.Code -eq 0 -or ($tampered.Out + $tampered.Err) -notmatch 'SHA256SUMS\.sig does not match' -or
                    (Test-Path -LiteralPath $program)) {
                throw "Tampered bootstrap signature was not refused before install: $($tampered.Err)`n$($tampered.Out)"
            }
            $badSetup = Invoke-Setup 'Setup rejects a tampered signature' $setup $testKey
            if ($badSetup.Code -eq 0 -or $badSetup.Err -notmatch 'SHA256SUMS\.sig does not match' -or
                    (Test-Path -LiteralPath $setupPrefix)) {
                throw "Setup did not relay or refuse the bad signed release: $($badSetup.Err)`n$($badSetup.Out)"
            }
            $bad = Invoke-Cataly @('install', '--from', $assets, '--prefix', $program, '--no-path') -Allowed @(6)
            $bridge = Join-Path $isolated.PI_CODING_AGENT_DIR 'extensions/cataly.ts'
            if (($bad.Out + $bad.Err) -notmatch 'SHA256SUMS\.sig does not match' -or
                    (Test-Path -LiteralPath (Join-Path $program 'current')) -or
                    (Test-Path -LiteralPath $installed) -or (Test-Path -LiteralPath $bridge)) {
                throw "Tampered signature was not refused before install: $($bad.Err)`n$($bad.Out)"
            }
            $sig[0] = $sig[0] -bxor 1
            [IO.File]::WriteAllText($signature, [Convert]::ToHexString($sig).ToLowerInvariant(), $utf8)
            # A registered launcher is executable code, not an optional decoration. Reject
            # incomplete and modified copies before any PATH or desktop registration.
            Remove-Item -LiteralPath $manager
            foreach ($fault in @('missing', 'modified')) {
                if ($fault -eq 'modified') { [IO.File]::WriteAllBytes($manager, [byte[]](1,2,3)) }
                $argv = @('-NoProfile', '-NonInteractive', '-File', $bootstrap,
                    '-From', $assets, '-NoPath', '-RegisterSetup')
                $failure = Invoke-InstallerSmoke "$fault desktop installer" (Join-Path $PSHOME 'pwsh.exe') $argv 120000 $testKey
                if ($failure.Code -eq 0 -or ($failure.Err + $failure.Out) -notmatch [regex]::Escape($setupName) -or
                        (Test-Path -LiteralPath $installed)) {
                    throw "Did not reject $fault desktop installer before activation: $($failure.Err)"
                }
            }
            Copy-Item -LiteralPath $setup -Destination $manager -Force
            $refused = Invoke-Bootstrap 'OMP preparation refuses a session before activation' `
                $bootstrap $assets $program $testKey -RestrictedSession
            if ($refused.Code -eq 0 -or $refused.Err -notmatch 'OMP preparation failed' -or
                    $refused.Out.Contains("$([char]30)G activate") -or (Test-Path -LiteralPath $installed)) {
                throw "Failed OMP preparation did not stop activation: $($refused.Err)"
            }
            $good = Invoke-Bootstrap 'bootstrap installs a signed release' $bootstrap $assets $program $testKey
            if ($good.Code -ne 0 -or -not (Test-Path -LiteralPath $installed -PathType Leaf)) {
                throw "Signed bootstrap failed: $($good.Err)`n$($good.Out)"
            }
            $steps = [regex]::Matches($good.Out, '\x1eG ([a-z-]+)\r?\n') | ForEach-Object { $_.Groups[1].Value }
            if (($steps -join ',') -cne 'manifest,signature,binary,bridge,activate,finishing') {
                throw "Unexpected bootstrap milestones: $steps"
            }
            ($good.Out -replace '\x1eG [^\n]+\n', '') | Write-Host
            $oldOmp = $isolated.PI_CODING_AGENT_DIR
            try {
                $isolated.PI_CODING_AGENT_DIR = Join-Path $scratch 'setup omp'
                New-PrivateDirectory $isolated.PI_CODING_AGENT_DIR
                if ($SetupWizard) { Write-Host 'Click Install in the disposable Cataly Setup window.' }
                $goodSetup = Invoke-Setup 'Setup installs a signed release' $setup $testKey -Interactive:$SetupWizard
                $Binary = Join-Path $setupPrefix 'bin/cataly.exe'
                if ($goodSetup.Code -ne 0 -or -not (Test-Path -LiteralPath $Binary -PathType Leaf)) {
                    throw "Signed Setup failed: $($goodSetup.Err)`n$($goodSetup.Out)"
                }
                Assert-Version
                $again = Invoke-Setup 'Setup updates an existing installation' $setup $testKey
                if ($again.Code -ne 0) { throw "Setup update failed: $($again.Err)`n$($again.Out)" }
                Assert-Version
                (Invoke-Cataly @('update', '--from', $assets, '--prefix', $setupPrefix)).Out | Write-Host
                Assert-Version
                Invoke-CoreUpgrade $setupPrefix
            } finally {
                $isolated.PI_CODING_AGENT_DIR = $oldOmp
                if ([Environment]::GetEnvironmentVariable('Path', 'User') -cne $userPath) {
                    throw 'Signed smoke must not edit the actual Windows user PATH.'
                }
            }
            $Binary = $installed
            # The installed command forwards to the versioned executable; observe the actual hub
            # PID rather than the forwarding process.
            $runtime = Join-Path $program "versions/$Version/cataly.exe"
            (Invoke-Cataly @('status', '--install')).Out | Write-Host
        }
    } finally {
        Pop-Location
    }

    Assert-Version
    Invoke-HubSmoke $runtime $Version
} finally {
    if ($target -and (Test-Path -LiteralPath $target)) {
        Remove-Item -LiteralPath $target -Recurse -Force
    }
    if (Test-Path -LiteralPath $scratch) { Remove-Item -LiteralPath $scratch -Recurse -Force }
}
