#requires -Version 7.2
param([Parameter(Mandatory)][string] $Executable)
$ErrorActionPreference = 'Stop'

$dumpbin = (Get-Command dumpbin.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1).Source
if (!$dumpbin) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
    if (!(Test-Path -LiteralPath $vswhere)) { throw 'Missing MSVC dumpbin and vswhere.' }
    $dumpbin = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -find 'VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe' |
        Sort-Object -Descending | Select-Object -First 1
    if ($LASTEXITCODE -or !$dumpbin) { throw 'MSVC x64 dumpbin not found.' }
}

# /IMPORTS covers both ordinary and delay-loaded DLLs. Review any new dependency.
$report = & $dumpbin /NOLOGO /HEADERS /IMPORTS $Executable
if ($LASTEXITCODE -or !($report -match '^\s*8664\s+.*\(x64\)')) { throw "Cannot verify AMD64 image: $Executable" }
$imports = @($report -match '^\s+.+\.dll\s*$' | ForEach-Object { $_.Trim() } | Sort-Object -Unique)
if ($imports -notcontains 'kernel32.dll') { throw "Missing or unreadable DLL imports: $Executable" }
Write-Host "AMD64 imports ($Executable): $($imports -join ', ')"
$allowed = @('bcryptprimitives.dll', 'kernel32.dll', 'ntdll.dll', 'ws2_32.dll', 'api-ms-win-core-synch-l1-2-0.dll')
$blocked = $imports | Where-Object { $_ -notin $allowed }
if ($blocked) { throw "Unexpected DLL imports (static CRT required): $($blocked -join ', ')" }
