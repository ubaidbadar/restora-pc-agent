# Check the actual release PE, not just compiler flags or startup on a
# build machine where VC++ runtimes are already installed.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Executable)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$exe = (Resolve-Path -LiteralPath $Executable).Path
$dumpbin = Get-Command 'dumpbin.exe' -CommandType Application -ErrorAction SilentlyContinue |
    Select-Object -First 1 -ExpandProperty Source
if (-not $dumpbin) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path -LiteralPath $vswhere)) {
        throw 'Install Visual Studio C++ Build Tools to inspect Windows release imports.'
    }
    $dumpbin = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -find 'VC\Tools\MSVC\**\bin\Hostx64\x64\dumpbin.exe' |
        Select-Object -First 1
    if ($LASTEXITCODE -ne 0 -or -not $dumpbin) { throw 'Could not locate the MSVC dumpbin.exe.' }
}
$imports = & $dumpbin /nologo /imports $exe
if ($LASTEXITCODE -ne 0) { throw "Could not inspect Windows imports for $exe" }
$dlls = @($imports | ForEach-Object {
    if ($_ -match '^\s*([a-zA-Z0-9_-]+\.dll)\s*$') { $Matches[1] }
} | Sort-Object -Unique)
if ($dlls.Count -eq 0) { throw "No DLL imports reported for $exe; the release check cannot verify this executable." }
$runtime = @($dlls | Where-Object { $_ -match '^(vcruntime|msvcp1|msvcr1|concrt|vccorlib)' })
if ($runtime.Count -ne 0) { throw "Release requires a separately installed Visual C++ runtime: $($runtime -join ', ')" }
Write-Host "No separately installed Visual C++ runtime required by PE imports: $exe"
