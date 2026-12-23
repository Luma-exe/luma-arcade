<#
  What Sunshine's "Xbox" and "PlayStation" apps start:

    conhost.exe --headless powershell.exe -NoProfile -ExecutionPolicy Bypass
      -File C:\ProgramData\LumaArcade\console-play.ps1 -Console xbox -Port 4500

  Xbox:        xbox.com/play in Microsoft Edge, full screen (cloud games, and
               the player's own console through remote play).
  PlayStation: chiaki-ng, remote play from the player's own PS4 or PS5.

  Each Luma Arcade account has its own sign-in, in consoles\user-<id>\: Xbox
  is an Edge profile of its own, PlayStation is chiaki-ng's settings (they
  live in the registry, so they're put in when it opens and taken out when it
  closes). A new account has neither, so it starts signed out. A guest link's
  is emptied before and after every use. If LumaArcade can't say who is
  playing, nothing opens: never someone else's account.

  consoles\state.json says whose is open; LumaArcade (web/consoles.ts) reads
  it so that nobody else is let into that session.

    -Action start   open it, and open it again if the player closes it
    -Action close   Sunshine's undo: close it and put the sign-in away

  chiaki-ng sends PlayStation's sign-in page to the PC's own browser, which
  every player shares. It's opened in one of the player's own instead (see
  Watch-PsnSignIn), and that browser is thrown away once they're signed in.

  Testing: -Root <folder> instead of consoles\, -Player "<id>" [-Guest]
  instead of asking LumaArcade, -Once (don't open it again).
#>
param(
  [Parameter(Mandatory)] [ValidateSet('xbox', 'playstation')] [string]$Console,
  [ValidateSet('start', 'close')] [string]$Action = 'start',
  [int]$Port = 7777,
  [string]$Root = (Join-Path $env:ProgramData 'LumaArcade\consoles'),
  [string]$Player = '',
  [switch]$Guest,
  [switch]$Once
)

$XBOX_URL = 'https://www.xbox.com/play'
$XBOX_CONSOLES_URL = 'https://www.xbox.com/play/consoles'
# The Home button's "My own Xbox" (home.ps1): which page to open next.
$PAGE_FILE = Join-Path $Root 'xbox-page'
$CHIAKI_KEY = 'HKCU\Software\Chiaki'
$SUNSHINE_LOG = 'C:\Program Files\Sunshine\config\sunshine.log'
$STATE_FILE = Join-Path $Root 'state.json'
$LOG = Join-Path $Root 'consoles.log'
function Log($m) { try { if ((Test-Path $LOG) -and (Get-Item $LOG).Length -gt 2MB) { Move-Item $LOG "$LOG.1" -Force } } catch {}; try { Add-Content $LOG "$(Get-Date -Format s) [$Console] $m" } catch {} }

# The browser may only reach the internet: a guest's browser on this PC must
# not open this PC's own pages (LumaArcade, Sunshine) or the home network's.
# (Remote play finds the console over WebRTC, which these don't touch.)
$private = @('localhost', '*.localhost', '*.local', '*.lan', '*.home', '*.ts.net', '127.*', '0.*', '10.*', '192.168.*', '169.254.*', '[*', $env:COMPUTERNAME) +
  (16..31 | ForEach-Object { "172.$_.*" }) + (64..127 | ForEach-Object { "100.$_.*" })
$HOST_RULES = ($private | ForEach-Object { "MAP $_ ~NOTFOUND" }) -join ', '

function Read-State { try { Get-Content -Raw $STATE_FILE -ErrorAction Stop | ConvertFrom-Json } catch { $null } }
function Get-PlayerDir([string]$Id) { Join-Path $Root "user-$Id" }

# Everything these apps have open: Edge with a profile under $Root (never
# the PC's own Edge), and chiaki-ng.
function Get-ConsoleProcesses {
  @(Get-CimInstance Win32_Process -Filter "Name = 'msedge.exe' OR Name = 'chiaki.exe'" | Where-Object {
      $_.Name -eq 'chiaki.exe' -or ($_.CommandLine -and $_.CommandLine.IndexOf($Root, [StringComparison]::OrdinalIgnoreCase) -ge 0)
    })
}

function Close-Consoles {
  $open = @(Get-ConsoleProcesses)
  if (-not $open) { return }
  # Asked first: a browser that's killed can lose the sign-in it just got.
  foreach ($p in $open) { try { [void](Get-Process -Id $p.ProcessId -ErrorAction Stop).CloseMainWindow() } catch {} }
  $deadline = (Get-Date).AddSeconds(3)
  while (@(Get-ConsoleProcesses) -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 200 }
  foreach ($p in @(Get-ConsoleProcesses)) { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }
  for ($i = 0; $i -lt 20 -and @(Get-ConsoleProcesses); $i++) { Start-Sleep -Milliseconds 100 }
}

function Test-ChiakiKey { & reg.exe query $CHIAKI_KEY 2>&1 | Out-Null; return $LASTEXITCODE -eq 0 }

# Takes the last player's PlayStation sign-in out of the registry and puts it
# in their folder. Returns $false if it's still there: then nobody may start.
function Save-Chiaki($state) {
  if (-not (Test-ChiakiKey)) { return $true }
  $owner = if ($state -and $state.console -eq 'playstation' -and "$($state.user)" -match '^\d+$') { "$($state.user)" } else { '' }
  if ($owner -and -not $state.guest) {
    $dir = Get-PlayerDir $owner
    New-Item -ItemType Directory -Force $dir | Out-Null
    & reg.exe export $CHIAKI_KEY (Join-Path $dir 'playstation.new') /y 2>&1 | Out-Null
    if ($LASTEXITCODE) { Log "couldn't save user-$owner's PlayStation sign-in"; return $false }
    Move-Item (Join-Path $dir 'playstation.new') (Join-Path $dir 'playstation.reg') -Force
  } elseif (-not $owner) {
    # chiaki-ng was used on this PC outside Luma Arcade: kept, but not given to a player.
    & reg.exe export $CHIAKI_KEY (Join-Path $Root "playstation-from-this-pc-$(Get-Date -Format yyyyMMdd-HHmmss).reg") /y 2>&1 | Out-Null
    if ($LASTEXITCODE) { return $false }
  }
  & reg.exe delete $CHIAKI_KEY /f 2>&1 | Out-Null
  return -not (Test-ChiakiKey)
}

# One script at a time touches the sign-ins: the last player's can still be
# closing while the next one's opens.
$lock = New-Object System.Threading.Mutex($false, 'Local\LumaArcadeConsoles')
function Enter-Lock { try { return $lock.WaitOne(30000) } catch [System.Threading.AbandonedMutexException] { return $true } }

# Closes what's open, puts its sign-in away and forgets who had it. Needs the
# lock. -Mine: only if this script's session is still the one that's open.
function Clear-Session([switch]$Mine) {
  $state = Read-State
  if ($Mine -and (-not $state -or $state.pid -ne $PID)) { return $true }
  Close-Consoles
  if (-not (Save-Chiaki $state)) { return $false }
  if ($state -and $state.guest -and "$($state.user)" -match '^\d+$') {
    Remove-Item -LiteralPath (Get-PlayerDir "$($state.user)") -Recurse -Force -ErrorAction SilentlyContinue
  }
  # A sign-in browser that was cut short (Watch-PsnSignIn).
  Get-ChildItem $Root -Directory -Filter 'user-*' -ErrorAction SilentlyContinue | ForEach-Object {
    $left = Join-Path $_.FullName 'psn-sign-in'
    if (Test-Path -LiteralPath $left) { Remove-Item -LiteralPath $left -Recurse -Force -ErrorAction SilentlyContinue }
  }
  Remove-Item $STATE_FILE, $PAGE_FILE -Force -ErrorAction SilentlyContinue
  return $true
}

# Whether Sunshine asked the app to exit since $since ($null: can't tell).
function Test-SunshineClosing([datetime]$since) {
  try {
    $stream = [IO.File]::Open($SUNSHINE_LOG, 'Open', 'Read', 'ReadWrite, Delete')
    try {
      $stream.Seek([Math]::Max(0, $stream.Length - 65536), 'Begin') | Out-Null
      $tail = (New-Object IO.StreamReader($stream)).ReadToEnd()
    } finally { $stream.Dispose() }
  } catch { return $null }
  foreach ($m in [regex]::Matches($tail, '\[(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d)\.\d+\]: Info: Successfully requested the app to exit')) {
    if ([datetime]::ParseExact($m.Groups[1].Value, 'yyyy-MM-dd HH:mm:ss', $null) -ge $since.AddSeconds(-2)) { return $true }
  }
  return $false
}

if ($Action -eq 'close') {
  if ((Enter-Lock) -and (Clear-Session)) { Log 'closed' } else { Log "couldn't put the sign-in away" }
  exit 0
}

# --- the browsers
function Get-Edge {
  "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe", "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe" |
    Where-Object { Test-Path $_ } | Select-Object -First 1
}
# Full screen, no address bar, a profile of its own.
function Get-EdgeArguments([string]$Folder, [string]$Url) {
  $prefs = Join-Path $Folder 'Default\Preferences'
  if (-not (Test-Path $prefs)) {
    # The browser itself never signs in (that would reach past this profile),
    # only the page does; and it doesn't offer to keep passwords.
    New-Item -ItemType Directory -Force (Split-Path $prefs) | Out-Null
    [IO.File]::WriteAllText($prefs, '{"signin":{"allowed":false,"allowed_on_next_startup":false},"credentials_enable_service":false,"profile":{"password_manager_enabled":false},"autofill":{"credit_card_enabled":false,"profile_enabled":false}}')
  }
  "--user-data-dir=`"$Folder`"", '--no-first-run', '--no-default-browser-check', '--disable-background-mode',
  '--disable-sync', '--hide-crash-restore-bubble', '--autoplay-policy=no-user-gesture-required', '--disk-cache-size=104857600',
  "--host-resolver-rules=`"$HOST_RULES`"", '--kiosk', "`"$Url`"", '--edge-kiosk-type=fullscreen'
}

$PSN_LOGIN = 'https://auth.api.sony'
$PSN_DONE = 'https://remoteplay.dl.playstation.net/remoteplay/redirect'
$psn = @{ App = $null; Folder = ''; Until = [datetime]::MinValue }
function Close-PsnBrowser {
  if (-not $psn.App) { return }
  Stop-Process -Id $psn.App.Id -Force -ErrorAction SilentlyContinue
  [void]$psn.App.WaitForExit(3000)
  $psn.App = $null
  for ($i = 0; $i -lt 10 -and (Test-Path -LiteralPath $psn.Folder); $i++) {
    Remove-Item -LiteralPath $psn.Folder -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $psn.Folder) { Start-Sleep -Milliseconds 300 }
  }
}
# Called while chiaki-ng is open. "Connect to PSN" copies Sony's sign-in
# address and opens it in the shared browser: that one is closed and the
# player's own opened. Signed in, Sony goes to a page whose address chiaki-ng
# needs: it's copied, so "Click to Paste URL" is all that's left to press.
function Watch-PsnSignIn([string]$Folder) {
  if ($psn.App) {
    if ($psn.App.HasExited -or (Get-Date) -gt $psn.Until) { Close-PsnBrowser; return }
    try {
      $port = [int](Get-Content (Join-Path $Folder 'DevToolsActivePort') -TotalCount 1 -ErrorAction Stop)
      $pages = Invoke-RestMethod "http://127.0.0.1:$port/json" -TimeoutSec 2 -UseBasicParsing
      $done = $pages | Where-Object { $_.type -eq 'page' -and "$($_.url)".StartsWith($PSN_DONE) } | Select-Object -First 1
    } catch { return }
    if ($done) { Set-Clipboard -Value $done.url; Close-PsnBrowser; Log 'signed in to PlayStation; address copied for chiaki-ng' }
    return
  }
  $url = try { "$(Get-Clipboard -Raw -ErrorAction Stop)".Trim() } catch { '' }
  if (-not $url.StartsWith($PSN_LOGIN) -or $url -match '[\s"]') { return }
  Set-Clipboard -Value ' '
  # The shared browser, or Windows asking which one to use, is on its way
  # up: closed as it appears.
  for ($i = 0; $i -lt 12; $i++) {
    foreach ($p in @(Get-CimInstance Win32_Process -Filter "Name = 'msedge.exe'" | Where-Object { $_.CommandLine -and $_.CommandLine.Contains($PSN_LOGIN) -and $_.CommandLine.IndexOf($Root, [StringComparison]::OrdinalIgnoreCase) -lt 0 })) {
      Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
      $i = 12
    }
    foreach ($p in @(Get-Process OpenWith -ErrorAction SilentlyContinue | Where-Object SessionId -eq (Get-Process -Id $PID).SessionId)) {
      Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
      $i = 12
    }
    if ($i -lt 12) { Start-Sleep -Milliseconds 250 }
  }
  $edge = Get-Edge
  if (-not $edge) { Log 'no Microsoft Edge to sign in to PlayStation with'; return }
  Remove-Item -LiteralPath $Folder -Recurse -Force -ErrorAction SilentlyContinue
  $psn.Folder = $Folder
  $psn.Until = (Get-Date).AddMinutes(15)
  $psn.App = Start-Process $edge -ArgumentList (@('--remote-debugging-port=0') + (Get-EdgeArguments $Folder $url)) -PassThru
  Log 'opened PlayStation sign-in in a browser of its own'
}

# --- start
New-Item -ItemType Directory -Force $Root | Out-Null
if ($Player) { $who = [pscustomobject]@{ id = $Player; guest = [bool]$Guest } }
else {
  # On an extra seat the main PC is the one to ask (as profiles.ps1 does).
  $url = "http://127.0.0.1:$Port"
  $hostFile = Join-Path $env:ProgramData 'LumaArcade\host.json'
  try { $h = Get-Content -Raw $hostFile -ErrorAction Stop | ConvertFrom-Json; if ($h.luma) { $url = "$($h.luma)".TrimEnd('/') } } catch {}
  try { $who = (Invoke-RestMethod -Uri "$url/api/profiles/current" -TimeoutSec 5 -UseBasicParsing).user }
  catch { Log "couldn't ask LumaArcade who is playing: $($_.Exception.Message)"; exit 1 }
}
if (-not $who -or "$($who.id)" -notmatch '^\d+$') { Log 'nobody is playing, so there is no account to open'; exit 1 }
$id = "$($who.id)"
$isGuest = [bool]$who.guest

if (-not (Enter-Lock) -or -not (Clear-Session)) { Log "the last player's sign-in is still in place; not opening for user-$id"; exit 1 }
$dir = Get-PlayerDir $id
if ($isGuest) {
  Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue
  if (Test-Path -LiteralPath $dir) { Log "couldn't empty guest $id's folder"; exit 1 }
}
New-Item -ItemType Directory -Force $dir | Out-Null

if ($Console -eq 'xbox') {
  $exe = Get-Edge
} else {
  $exe = "$env:ProgramFiles\chiaki-ng\chiaki.exe" | Where-Object { Test-Path $_ }
  # Its usual renderer (Vulkan) shows a blank window on some PCs, this one too.
  $arguments = @('--opengl')
  $saved = Join-Path $dir 'playstation.reg'
  if (Test-Path $saved) {
    & reg.exe import $saved 2>&1 | Out-Null
    if ($LASTEXITCODE) { Log "couldn't load user-$id's PlayStation sign-in"; exit 1 }
  }
  # No offer to add itself to the PC's Steam.
  & reg.exe add "$CHIAKI_KEY\Chiaki\settings" /v add_steam_shortcut_ask /d false /f 2>&1 | Out-Null
}
if (-not $exe) { Log 'the app for it is not installed'; exit 1 }

[pscustomobject]@{ console = $Console; user = $id; guest = $isGuest; pid = $PID; at = (Get-Date).ToString('o') } |
  ConvertTo-Json -Compress | Set-Content -Encoding UTF8 $STATE_FILE
$lock.ReleaseMutex()
Log "opening for user-$id$(if ($isGuest) { ' (guest: emptied afterwards)' })"

$quick = 0
$code = 0
$locked = $false
while ($true) {
  if ($Console -eq 'xbox') {
    $page = if (Test-Path $PAGE_FILE) { $XBOX_CONSOLES_URL } else { $XBOX_URL }
    Remove-Item $PAGE_FILE -Force -ErrorAction SilentlyContinue
    $arguments = Get-EdgeArguments (Join-Path $dir 'xbox') $page
  }
  $start = @{ FilePath = $exe; PassThru = $true; ErrorAction = 'Stop'; WorkingDirectory = (Split-Path $exe) }
  if ($arguments) { $start.ArgumentList = $arguments }
  try { $app = Start-Process @start } catch { Log "couldn't start ${exe}: $($_.Exception.Message)"; $code = 1; break }
  finally { if ($locked) { $locked = $false; $lock.ReleaseMutex() } }
  $started = Get-Date
  if ($Console -eq 'playstation') {
    while (-not $app.WaitForExit(700)) { Watch-PsnSignIn (Join-Path $dir 'psn-sign-in') }
    Close-PsnBrowser
  } else { $app.WaitForExit() }
  if ($Once) { break }
  # As esde-keepalive.ps1: Sunshine closing it, or nobody streaming, ends it;
  # a player closing it gets it back instead of the bare desktop.
  $ran = ((Get-Date) - $started).TotalSeconds
  Start-Sleep -Seconds 1
  $closing = Test-SunshineClosing $started.AddSeconds($ran)
  if ($null -eq $closing) { Start-Sleep -Seconds 6 }
  if ($closing -or -not (Get-Process streamer -ErrorAction SilentlyContinue)) { break }
  if ($ran -lt 15) { $quick++ } else { $quick = 0 }
  if ($quick -ge 3) { Log 'it closed 3 times in a row right after opening; giving up'; $code = 1; break }
  # Closed for another player, or by Sunshine's undo: not ours to open again.
  # (With the lock, so not while one of those is still at it.)
  if (-not (Enter-Lock)) { break }
  $now = Read-State
  if (-not $now -or $now.pid -ne $PID) { break }
  $locked = $true
  Log "closed by the player after $([int]$ran) s; opening it again"
}
if (Enter-Lock) { [void](Clear-Session -Mine) }
Log 'ended'
exit $code
