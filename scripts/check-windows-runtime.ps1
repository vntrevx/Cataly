# A hosted runner already has the Visual C++ redistributable. A new user's PC need not.
# This is a build-time check only; Setup never requires the Visual Studio tools.
param(
    [Parameter(Mandatory)][string]$Setup,
    [Parameter(Mandatory)][string[]]$Binary
)

$ErrorActionPreference = 'Stop'
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$dumpbin = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
    -find 'VC\Tools\MSVC\**\bin\Hostx64\x64\dumpbin.exe' | Select-Object -First 1
if (-not $dumpbin) { throw 'Could not locate the x64 Visual Studio dependency inspector.' }
foreach ($image in (@($Setup) + $Binary)) {
    $path = (Get-Item -LiteralPath $image).FullName
    $imports = & $dumpbin /nologo /dependents $path
    if ($LASTEXITCODE -ne 0 -or -not ($imports -match '(?i)\bkernel32\.dll\b')) {
        throw "Could not read executable dependencies for $path."
    }
    $external = @($imports -match '(?i)^\s*(?:vcruntime|msvcp\d|msvcr\d|concrt|vcomp|libgcc|libstdc\+\+|libwinpthread|opus|libopus)[^\s]*\.dll\s*$')
    if ($external) { throw "$path requires a separate runtime: $($external -join ', ')" }
}
