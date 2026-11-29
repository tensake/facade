param([string]$Prefix = (Join-Path $env:LOCALAPPDATA 'Facade'))

$ErrorActionPreference = 'Stop'
$Prefix = [IO.Path]::GetFullPath($Prefix)
$bin = Join-Path $Prefix 'bin'
$data = Join-Path $Prefix 'share/facade'
New-Item -ItemType Directory -Force -Path $bin, $data | Out-Null
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'config.example.toml') -Destination $data
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'facade.exe') -Destination $bin
Set-Content -LiteralPath (Join-Path $data 'install-kind') -Value 'archive-v1' -Encoding ascii

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$entries = @($userPath -split ';' | Where-Object { $_ })
if ($entries -notcontains $bin) {
    [Environment]::SetEnvironmentVariable('Path', (($entries + $bin) -join ';'), 'User')
}
if (($env:Path -split ';') -notcontains $bin) {
    $env:Path = "$env:Path;$bin"
}
Write-Output "Installed $(Join-Path $bin 'facade.exe')"
