# The Xbox and PlayStation tiles (runs elevated, from install-host.ps1):
#   Xbox         xbox.com/play in Microsoft Edge: cloud games, and the
#                player's own Xbox through remote play. Nothing to install.
#   PlayStation  chiaki-ng, remote play from the player's own PS4 or PS5
#                (downloaded from its own releases; Sony has no cloud
#                streaming for PCs any more).
# Both open through host\console-play.ps1, which gives every Luma Arcade
# account a sign-in of its own; none has one until its owner signs in.
#  -Account        the Windows account the games run under
#  -Port           Luma Arcade's port (console-play.ps1 asks it who's playing)
#  -NoPlayStation  only the Xbox tile
#  -TestRoot       testing: ProgramData and Sunshine's apps.json under this
#                  folder, nothing downloaded, no permissions, no restart
param(
    [Parameter(Mandatory)] [string]$Account,
    [int]$Port = 7777,
    [switch]$NoPlayStation,
    [string]$TestRoot = ''
)
. (Join-Path $PSScriptRoot 'common.ps1')
. (Join-Path $PSScriptRoot 'catalog.ps1')

$dataDir = Join-Path $env:ProgramData 'LumaArcade'
$sunshineDir = Join-Path $env:ProgramFiles 'Sunshine'
$appsFile = Join-Path $sunshineDir 'config\apps.json'
$assets = Join-Path $sunshineDir 'assets'
if ($TestRoot) { $dataDir = Join-Path $TestRoot 'LumaArcade'; $appsFile = Join-Path $TestRoot 'apps.json'; $assets = Join-Path $TestRoot 'assets' }
if (-not (Test-Path $appsFile)) { Write-Note "Sunshine isn't set up, so there are no Xbox and PlayStation tiles"; return }

# The sign-ins: only the account, administrators and SYSTEM, not the PC's
# other users (the rest of this folder is readable to them).
$consoles = Join-Path $dataDir 'consoles'
New-Item -ItemType Directory -Force $consoles | Out-Null
if (-not $TestRoot) {
    & icacls.exe $consoles /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' "${Account}:(OI)(CI)M" /Q | Out-Null
    if ($LASTEXITCODE) { throw "Couldn't set the permissions of $consoles" }
}

$tiles = @([pscustomobject]@{ Name = 'Xbox'; Id = 'xbox'; Process = 'msedge' })
if (-not $NoPlayStation) {
    $chiaki = Join-Path $env:ProgramFiles 'chiaki-ng'
    $exe = Join-Path $chiaki 'chiaki.exe'
    if (-not $TestRoot -and -not (Test-Path $exe)) {
        try {
            $download = Get-CatalogDownload 'chiaki-ng'
            Write-Step "PlayStation remote play: chiaki-ng $($download.Version)"
            Expand-Download (Save-CatalogDownload 'chiaki-ng' $download) $chiaki
            Save-InstalledVersion 'chiaki-ng' $download.Version
        } catch { Write-Warn "chiaki-ng couldn't be installed, so there is no PlayStation tile: $($_.Exception.Message)" }
    }
    if ($TestRoot -or (Test-Path $exe)) { $tiles += [pscustomobject]@{ Name = 'PlayStation'; Id = 'playstation'; Process = 'chiaki' } }
}

$run = "powershell.exe -NoProfile -ExecutionPolicy Bypass"
$apps = Get-Content -Raw $appsFile | ConvertFrom-Json
$before = $apps | ConvertTo-Json -Depth 10
foreach ($tile in $tiles) {
    $art = Join-Path $PSScriptRoot "$($tile.Id).png"
    $artThere = Join-Path $assets "$($tile.Id).png"
    if ((Test-Path $art) -and (Test-Path $assets) -and -not (Test-Path $artThere)) { Copy-Item $art $artThere -Force }
    $entry = [pscustomobject][ordered]@{
        name           = $tile.Name
        cmd            = "conhost.exe --headless $run -File $dataDir\console-play.ps1 -Console $($tile.Id) -Port $Port"
        'auto-detach'  = $false
        'exit-timeout' = 8
        'image-path'   = "$($tile.Id).png"
        'prep-cmd'     = @([pscustomobject][ordered]@{
                do   = "$run -WindowStyle Hidden -File $dataDir\stream-start.ps1 -FocusProcess $($tile.Process)"
                undo = "$run -WindowStyle Hidden -File $dataDir\console-play.ps1 -Console $($tile.Id) -Action close"
            })
    }
    $existing = $apps.apps | Where-Object { $_.name -eq $tile.Name } | Select-Object -First 1
    if (-not $existing) {
        Write-Step "Adding $($tile.Name) to Sunshine's apps"
        $apps.apps = @($apps.apps) + $entry
    } elseif ($existing.cmd -match 'console-play\.ps1') {
        # Set up before: the current commands, keeping a picture someone chose.
        foreach ($field in 'cmd', 'auto-detach', 'exit-timeout', 'prep-cmd') {
            if ($existing.PSObject.Properties[$field]) { $existing.$field = $entry.$field }
            else { $existing | Add-Member -NotePropertyName $field -NotePropertyValue $entry.$field }
        }
    } else { Write-Note "Sunshine already has its own app called $($tile.Name): left as it is" }
}
if (($apps | ConvertTo-Json -Depth 10) -ne $before) {
    Copy-Item $appsFile "$appsFile.bak-luma-consoles" -Force
    $apps | ConvertTo-Json -Depth 10 | Set-Content -Path $appsFile -Encoding UTF8
    if (-not $TestRoot) { Restart-Service SunshineService -Force -ErrorAction SilentlyContinue }
}
