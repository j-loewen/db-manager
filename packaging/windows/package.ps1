# Packs target/release/db-manager.exe into dist/:
#   db-manager-<version>-windows-x64.zip   the program, nothing to install
#   db-manager-<version>-windows-x64.msi   installs it for all users
# Needs the .NET SDK (8 or later), which gets WiX into target/wix.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Set-Location "$PSScriptRoot/../.."

# Pinned: from version 6 on, WiX asks for a fee.
$wixVersion = '5.0.2'

$exe = 'target/release/db-manager.exe'
$version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?ms)^\[workspace\.package\][^\[]*?^version = "(.*?)"').Groups[1].Value
if (-not $version) { throw 'no version in Cargo.toml' }
$name = "dist/db-manager-$version-windows-x64"
New-Item -ItemType Directory -Force dist | Out-Null

Compress-Archive $exe, LICENSE, README.md "$name.zip" -Force

$tools = 'target/wix'
$wix = "$tools/wix.exe"
if (-not (Test-Path $wix)) { dotnet tool install wix --version $wixVersion --tool-path $tools }
# The extension goes into the folder where this runs.
$wix = Resolve-Path $wix
Push-Location $tools
try { & $wix extension add "WixToolset.UI.wixext/$wixVersion" } finally { Pop-Location }
$ui = "$tools/.wix/extensions/WixToolset.UI.wixext/$wixVersion/wixext5/WixToolset.UI.wixext.dll"

# An MSI knows only numbers: 0.2.0-rc.1 is 0.2.0 there.
& $wix build packaging/windows/db-manager.wxs -arch x64 -ext $ui -pdbtype none `
    -d "Version=$($version -replace '-.*')" -d "Exe=$exe" -o "$name.msi"
# ICE61 warns of AllowSameVersionUpgrades, which is meant.
& $wix msi validate "$name.msi" -sice ICE61

Get-ChildItem dist | Format-Table Length, Name
