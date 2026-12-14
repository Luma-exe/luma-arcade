# Shared by the installer's PowerShell steps (dot-sourced). Output goes to
# the installer's details list, so every step says what it's doing.

$ErrorActionPreference = 'Stop'
# Invoke-WebRequest is many times slower while it draws a progress bar.
$ProgressPreference = 'SilentlyContinue'
# Tls12 always; Tls13 as well where this Windows has it.
$script:Tls = [Net.SecurityProtocolType]::Tls12
if ([Enum]::GetNames([Net.SecurityProtocolType]) -contains 'Tls13') { $script:Tls = $script:Tls -bor [Net.SecurityProtocolType]'Tls13' }
[Net.ServicePointManager]::SecurityProtocol = $script:Tls

$script:UserAgent = @{ 'User-Agent' = 'LumaArcade-Setup' }
$script:DownloadDir = Join-Path $env:TEMP 'LumaArcadeSetup'
# Versions known to work, with checksums (versions.json, refreshed by
# update-versions.ps1 / the "Tested versions" GitHub workflow).
$script:VersionsFile = Join-Path $PSScriptRoot 'versions.json'

function Write-Step([string]$Text) { Write-Output "==> $Text" }
function Write-Note([string]$Text) { Write-Output "    $Text" }

# Something the person installing should see at the end: it goes to the
# details list (the install log) and to a file the installer reads when it
# finishes, to show in its summary. Write-Host, not Write-Output, so it's
# safe inside functions whose return value is a file path.
$script:WarningsFile = Join-Path $script:DownloadDir 'warnings.txt'
function Write-Warn([string]$Text) {
    Write-Host "    !! WARNING: $Text"
    try {
        New-Item -ItemType Directory -Force $script:DownloadDir | Out-Null
        Add-Content -LiteralPath $script:WarningsFile -Value $Text -Encoding ASCII
    } catch { }
}

# Headers for GitHub API lookups: with GITHUB_TOKEN set (the "Tested
# versions" workflow), a higher rate limit. Only ever sent to api.github.com
# lookups, not downloads (those redirect to other hosts).
function Get-GitHubApiHeaders {
    $headers = $script:UserAgent.Clone()
    if ($env:GITHUB_TOKEN) { $headers.Authorization = "Bearer $env:GITHUB_TOKEN" }
    $headers
}

function Get-LatestRelease([string]$Repo) {
    Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers (Get-GitHubApiHeaders) -TimeoutSec 30
}

# The newest release's download whose name matches $Pattern.
function Get-GitHubAsset([string]$Repo, [string]$Pattern) {
    $release = Get-LatestRelease $Repo
    $asset = $release.assets | Where-Object { $_.name -match $Pattern } | Select-Object -First 1
    if (-not $asset) { throw "No download matching '$Pattern' in $Repo $($release.tag_name)" }
    # Rolling releases ("latest", "continuous") replace their files under the
    # same tag and name: say when this one was built.
    $version = $release.tag_name
    $rolling = $version -notmatch '\d'
    if ($rolling) { $version = "$version $(([datetime]$asset.updated_at).ToString('yyyy-MM-dd'))" }
    # AssetUrl names this exact file (a replaced one gets a new id), which
    # is how update-versions.ps1 tells a rolling release's new build apart.
    [pscustomobject]@{ Url = $asset.browser_download_url; AssetUrl = $asset.url; Name = $asset.name; Version = $version; Rolling = $rolling }
}

# What Setup and the Updates window installed, by download key: most
# programs don't say their own version, so it's written down here.
$script:InstalledFile = Join-Path $env:ProgramData 'LumaArcade\installed-versions.json'
function Get-InstalledVersions {
    try {
        if (Test-Path $script:InstalledFile) { return Get-Content -Raw $script:InstalledFile | ConvertFrom-Json }
    } catch { }
    [pscustomobject]@{}
}
function Save-InstalledVersion([string]$Key, [string]$Version) {
    try {
        $all = Get-InstalledVersions
        $all | Add-Member -NotePropertyName $Key -NotePropertyValue ([pscustomobject]@{ version = $Version; at = (Get-Date).ToString('s') }) -Force
        New-Item -ItemType Directory -Force (Split-Path $script:InstalledFile) | Out-Null
        $all | ConvertTo-Json -Depth 4 | Set-Content -Path $script:InstalledFile -Encoding UTF8
    } catch { Write-Warn "Couldn't note the version of ${Key}: $($_.Exception.Message)" }
}

# Starts a program (Start-Process parameters in $Params) and waits at most
# $TimeoutMinutes for it. Returns the finished process; on a timeout it kills
# the process (and what it started), says so with Write-Warn and returns $null.
function Start-ProcessTimed([hashtable]$Params, [int]$TimeoutMinutes, [string]$What) {
    $p = Start-Process @Params -PassThru
    # Touching the handle keeps ExitCode readable once the process is gone.
    $null = $p.Handle
    if ($p.WaitForExit($TimeoutMinutes * 60000)) { return $p }
    Write-Warn "$What didn't finish within $TimeoutMinutes minutes: stopped it"
    try { & taskkill.exe /PID $p.Id /T /F | Out-Null } catch { }
    try { if (-not $p.HasExited) { $p.Kill() } } catch { }
    return $null
}

# Host settings Setup changed (power, lock screen, Windows Update, screen
# saver) with what they were before, so uninstall-host.ps1 can put them back.
# Only the first value seen is kept: running Setup again doesn't overwrite it
# with our own change.
$script:HostBackupFile = Join-Path $env:ProgramData 'LumaArcade\host-settings-backup.json'
function Get-HostBackup {
    try {
        if (Test-Path $script:HostBackupFile) {
            $b = Get-Content -Raw $script:HostBackupFile | ConvertFrom-Json
            if ($b) {
                if (-not ($b.PSObject.Properties.Name -contains 'power')) { $b | Add-Member -NotePropertyName power -NotePropertyValue $null }
                if (-not ($b.PSObject.Properties.Name -contains 'registry')) { $b | Add-Member -NotePropertyName registry -NotePropertyValue @() }
                return $b
            }
        }
    } catch { }
    [pscustomobject]@{ power = $null; registry = @() }
}
function Save-HostBackup($Backup) {
    New-Item -ItemType Directory -Force (Split-Path $script:HostBackupFile) | Out-Null
    $Backup | ConvertTo-Json -Depth 6 | Set-Content -Path $script:HostBackupFile -Encoding UTF8
}

# Runs $Action (given the registry root as its argument) on $Target: 'HKLM',
# 'DEFAULT' (the template new accounts start from) or an account's SID (its
# NTUSER.DAT is loaded for the moment when it isn't signed in). $false when
# that hive isn't there.
function Invoke-WithRegRoot([string]$Target, [scriptblock]$Action) {
    if ($Target -eq 'HKLM') { $null = & $Action 'HKLM:'; return $true }
    if ($Target -ne 'DEFAULT' -and (Test-Path "Registry::HKEY_USERS\$Target")) { $null = & $Action "Registry::HKEY_USERS\$Target"; return $true }
    $datFile = $null
    if ($Target -eq 'DEFAULT') {
        $datFile = Join-Path $env:SystemDrive 'Users\Default\NTUSER.DAT'
    } else {
        $userProfile = Get-CimInstance Win32_UserProfile | Where-Object { $_.SID -eq $Target } | Select-Object -First 1
        if ($userProfile) { $datFile = Join-Path $userProfile.LocalPath 'NTUSER.DAT' }
    }
    if (-not $datFile -or -not (Test-Path -LiteralPath $datFile)) { return $false }
    $tmpHive = 'LumaTmp' + [guid]::NewGuid().ToString('N').Substring(0, 8)
    & reg.exe load "HKU\$tmpHive" $datFile | Out-Null
    if ($LASTEXITCODE) { return $false }
    try { $null = & $Action "Registry::HKEY_USERS\$tmpHive" }
    finally {
        [gc]::Collect(); [gc]::WaitForPendingFinalizers()
        & reg.exe unload "HKU\$tmpHive" | Out-Null
    }
    return $true
}

# Sets a registry value, first noting what it was (once) in the backup.
# $Type: DWord or String.
function Set-TrackedRegistryValue([string]$Target, [string]$SubKey, [string]$Name, $Value, [string]$Type) {
    $b = Get-HostBackup
    $done = Invoke-WithRegRoot $Target {
        param($root)
        $key = "$root\$SubKey"
        $had = $false; $old = $null; $kind = $null
        if (Test-Path $key) {
            $item = Get-Item $key
            if ($item.GetValueNames() -contains $Name) {
                $had = $true
                $old = $item.GetValue($Name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                $kind = [string]$item.GetValueKind($Name)
            }
        }
        $known = @($b.registry | Where-Object { $_ -and $_.target -eq $Target -and $_.subKey -eq $SubKey -and $_.name -eq $Name })
        if (-not $known) {
            $b.registry = @($b.registry | Where-Object { $_ }) + [pscustomobject]@{ target = $Target; subKey = $SubKey; name = $Name; existed = $had; value = $old; kind = $kind }
        }
        if (-not (Test-Path $key)) { New-Item -Path $key -Force | Out-Null }
        Set-ItemProperty -Path $key -Name $Name -Value $Value -Type $Type
    }
    if ($done) { Save-HostBackup $b }
    return $done
}

function Get-PinnedVersions {
    if (-not $script:Pinned) {
        $script:Pinned = if (Test-Path $script:VersionsFile) {
            (Get-Content -Raw $script:VersionsFile | ConvertFrom-Json).downloads
        } else { [pscustomobject]@{} }
    }
    $script:Pinned
}

# The newest release of a download: $Entry has a Source script block, or
# a GitHub Repo and a Pattern for the asset's name.
function Resolve-Latest($Entry) {
    if ($Entry.Source) { return [pscustomobject](& $Entry.Source) }
    Get-GitHubAsset $Entry.Repo $Entry.Pattern
}

# What to download for $Key: the tested version from versions.json, or with
# -Latest (or when nothing is pinned) the newest release. The pinned one
# carries a checksum that Save-Download checks.
function Get-Download([string]$Key, $Entry, [switch]$Latest) {
    $pin = (Get-PinnedVersions).$Key
    if ($pin -and -not $Latest) {
        return [pscustomobject]@{ Url = $pin.url; Name = $pin.name; Version = $pin.version; Sha256 = $pin.sha256; Rolling = ($pin.rolling -eq 'true'); Pinned = $true }
    }
    $src = Resolve-Latest $Entry
    $src | Add-Member -NotePropertyName Pinned -NotePropertyValue $false -Force
    $src
}

# Downloads $Source (from Get-Download, or anything with Url and Name). A
# pinned download must match its checksum; if its release was taken down,
# the newest one ($Entry's) is used instead, with a note. Plain download
# addresses only: GitHub's API allows 60 requests an hour, which a couple of
# installs would use up.
function Save-Download($Source, $Entry) {
    New-Item -ItemType Directory -Force $script:DownloadDir | Out-Null
    $file = Join-Path $script:DownloadDir $Source.Name
    try {
        $part = "$file.part"
        for ($attempt = 1; ; $attempt++) {
            try {
                if (Test-Path -LiteralPath $part) { Remove-Item -Force -LiteralPath $part }
                Invoke-WebRequest -Uri $Source.Url -OutFile $part -UseBasicParsing -Headers $script:UserAgent -TimeoutSec 600
                Move-Item -Force -LiteralPath $part -Destination $file
                break
            } catch {
                if (Test-Path -LiteralPath $part) { Remove-Item -Force -LiteralPath $part -ErrorAction SilentlyContinue }
                if ($attempt -ge 3) { throw }
                Write-Host "    Download of $($Source.Name) failed ($($_.Exception.Message)); trying again"
                Start-Sleep -Seconds (2 * $attempt)
            }
        }
    } catch {
        if (-not ($Source.Pinned -and $Entry)) { throw }
        Write-Host "    The tested version ($($Source.Version)) can't be downloaded any more ($($_.Exception.Message)); using the newest one"
        Write-Warn "$($Source.Name): the tested version is gone, so the newest one was downloaded instead. It has no checksum to check against."
        $fallback = Save-Download (Resolve-Latest $Entry) $Entry
        # Same rule as a replaced rolling build: a program must vouch for itself.
        if ($fallback -match '\.(exe|msi)$') {
            $sig = Get-AuthenticodeSignature -LiteralPath $fallback
            if ($sig.Status -ne 'Valid') {
                Remove-Item -Force -LiteralPath $fallback
                throw "$([IO.Path]::GetFileName($fallback)) (the newest version, used because the tested one is gone) has no valid signature ($($sig.Status)) - not installing it"
            }
        }
        return $fallback
    }
    if ($Source.Sha256) {
        $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash
        if ($hash -ne $Source.Sha256 -and $Source.Rolling) {
            # A rolling release replaced the tested build with a newer one
            # under the same address: that's the only one there is now. But
            # nothing says the new file is the project's own, so it has to
            # vouch for itself: a program must carry a valid signature;
            # an archive can't be checked, so it installs with a warning.
            if ($file -match '\.(exe|msi)$') {
                $sig = Get-AuthenticodeSignature -LiteralPath $file
                if ($sig.Status -ne 'Valid') {
                    Remove-Item -Force -LiteralPath $file
                    throw "$($Source.Name) changed since it was tested and has no valid signature ($($sig.Status)) - not installing it"
                }
                Write-Host "    The tested build ($($Source.Version)) was replaced by a newer one; using that (signed by $($sig.SignerCertificate.Subject))"
            } else {
                Write-Host "    The tested build ($($Source.Version)) was replaced by a newer one; using that"
                Write-Warn "$($Source.Name) changed since it was tested ($hash, not $($Source.Sha256)) and can't be verified. It's a rolling download, so a newer build is the likely reason, but it was installed unchecked."
            }
        } elseif ($hash -ne $Source.Sha256) {
            Remove-Item -Force -LiteralPath $file
            throw "$($Source.Name) doesn't match the checksum of the tested version (got $hash) - not installing it"
        }
    }
    $file
}

# 7-Zip's standalone .7z extractor (many emulators ship as .7z).
function Get-SevenZip {
    $exe = Join-Path $script:DownloadDir '7zr.exe'
    if (-not (Test-Path $exe)) {
        $entry = @{ Source = { @{ Url = 'https://www.7-zip.org/a/7zr.exe'; Name = '7zr.exe'; Version = 'latest' } } }
        Save-Download (Get-Download '7zr' $entry) $entry | Out-Null
    }
    $exe
}

# Unpacks a .zip or .7z into $Destination. Most archives hold one top
# folder; its contents go straight into $Destination.
function Expand-Download([string]$File, [string]$Destination) {
    $tmp = Join-Path $script:DownloadDir ([IO.Path]::GetFileNameWithoutExtension($File) + '-unpacked')
    if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp }
    if ($File -match '\.7z$') {
        & (Get-SevenZip) x $File "-o$tmp" -y | Out-Null
        if ($LASTEXITCODE) { throw "7-Zip couldn't unpack $File" }
    } else {
        # .NET's unzip: Expand-Archive (PowerShell 5) takes minutes on an
        # archive of thousands of files, like the Iconic theme.
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [IO.Compression.ZipFile]::ExtractToDirectory($File, $tmp)
    }
    $root = $tmp
    $items = @(Get-ChildItem -LiteralPath $tmp -Force)
    if ($items.Count -eq 1 -and $items[0].PSIsContainer) { $root = $items[0].FullName }
    New-Item -ItemType Directory -Force $Destination | Out-Null
    Copy-Item -Path (Join-Path $root '*') -Destination $Destination -Recurse -Force
    Remove-Item -Recurse -Force $tmp
    Remove-Item -Force $File
}

# Lets every account on the PC change $Path (saves, settings), so a
# separate games account can use what an admin installed.
function Grant-UsersModify([string]$Path) {
    # S-1-5-32-545 = the built-in Users group, whatever the Windows language.
    & icacls.exe $Path /grant '*S-1-5-32-545:(OI)(CI)M' /T /C /Q | Out-Null
}

# Reads a secret the installer handed over in a file (never on a command
# line other programs can see), then deletes the file unless -Keep (a file
# someone passed to a silent install is theirs).
function Read-SecretFile([string]$Path, [switch]$Keep) {
    if (-not $Path -or -not (Test-Path -LiteralPath $Path)) { return $null }
    $value = (Get-Content -Raw -LiteralPath $Path).TrimEnd("`r", "`n")
    if (-not $Keep) { Remove-Item -Force -LiteralPath $Path }
    $value
}

# One argument for a program's command line, quoted the way Windows programs
# split them (a password can hold quotes and backslashes).
function ConvertTo-Argument([string]$Value) {
    $escaped = [regex]::Replace($Value, '(\\*)"', { param($m) ($m.Groups[1].Value * 2) + '\"' })
    $escaped = [regex]::Replace($escaped, '(\\+)$', { param($m) $m.Groups[1].Value * 2 })
    '"' + $escaped + '"'
}
