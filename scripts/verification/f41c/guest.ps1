$ErrorActionPreference = 'Stop'
if ($PSScriptRoot -ne 'C:\F41cInput' -or
    [Security.Principal.WindowsIdentity]::GetCurrent().Name.Split('\')[-1] -ne 'WDAGUtilityAccount') {
    throw 'This payload requires the isolated Windows Sandbox launcher.'
}
$Root = 'C:\F41cWork'
$Evidence = 'C:\F41cResult\verification.txt'
try {
    Copy-Item -LiteralPath $PSScriptRoot -Destination $Root -Recurse
Add-Type -AssemblyName System.Windows.Forms
Add-Type -ReferencedAssemblies System.Drawing -Path @((Join-Path (Split-Path -Parent $PSCommandPath) 'lib45a9.cs'),(Join-Path $Root 'F41c.cs'))
[H]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
if (-not [F41c]::InputDesktop()) { throw 'Input desktop unavailable' }
$exe = Join-Path $Root 'lab/target/debug/manent.exe'
$fixtureA = Join-Path $Root 'fixtures/A.gif'
$fixtureB = Join-Path $Root 'fixtures/B.gif'
$seed = Join-Path $Root 'fixtures/existing.gif'
$runTag = [guid]::NewGuid().ToString('N').Substring(0,10)
$runs = Join-Path $Root "run-$runTag"
New-Item -ItemType Directory -Path $runs -Force | Out-Null
function Record([string]$Value) {
    Write-Host $Value
    Add-Content -LiteralPath $Evidence -Value $Value -Encoding ASCII
}
function Eventually([string]$Label,[scriptblock]$Check,[int]$TimeoutMs=15000) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    do {
        if (& $Check) { return }
        Start-Sleep -Milliseconds 35
    } while ($watch.ElapsedMilliseconds -lt $TimeoutMs)
    throw "Timeout: $Label"
}
function Pins($Process) {
    [H]::Wins($Process.Id,'OdileVideoPin') | Where-Object { [H]::IsWindowVisible($_) }
}
function Action([IntPtr]$Pin,[int]$Action) {
    if (-not [H]::PostMessageW($Pin,0x8500,[IntPtr]$Action,[IntPtr]::Zero)) {
        throw "Cannot post action $Action to $Pin"
    }
}
function Check-Signature([string]$Path,[string]$Expected) {
    $actual = [F41c]::PixelSignature($Path)
    if ($actual -cne $Expected) { throw "Pixel signature mismatch for $Path ($actual)" }
    Record "$(Split-Path $Path -Leaf) pixels=$actual"
}
function Find-Explorer($Shell,[string]$Folder) {
    foreach ($view in $Shell.Windows()) {
        try {
            if ($view.Document.Folder.Self.Path -eq $Folder) { return $view }
        } catch { }
    }
}
function File-Drop {
    try {
        $paths = [Windows.Forms.Clipboard]::GetFileDropList()
        if ($paths.Count -eq 1) { return $paths[0] }
    } catch { }
}
function Verify-Overlap([string]$LogPath,[int]$Action) {
    $events = @(Select-String -LiteralPath $LogPath -Pattern "^f41c action=$Action active=" | ForEach-Object Line)
    if ($events.Count -ne 2 -or $events[0] -notmatch 'active=0 ' -or $events[1] -notmatch 'active=1 ') {
        throw "Pair overlap missing: $events"
    }
    $events | ForEach-Object { Record $_ }
}
function Open-TestPin($App,[string]$Path,$Previous) {
    [H]::Second($exe,$Path) | Out-Null
    Eventually "extra GIF pin $Path" { @(Pins $App).Count -eq ($Previous.Count + 1) }
    $added = @(Pins $App | Where-Object { $_ -notin $Previous })
    if ($added.Count -ne 1) { throw "Cannot identify GIF pin $Path" }
    $added[0]
}
$store = @(Get-Process manent -ErrorAction SilentlyContinue | Where-Object Path -Like '*WindowsApps*')
$signatureA = [F41c]::PixelSignature($fixtureA)
$signatureB = [F41c]::PixelSignature($fixtureB)
if ($signatureA -eq $signatureB) { throw 'Fixtures identical' }
Set-Content -LiteralPath $Evidence -Value @(
    "time=$(Get-Date -Format o) base=5c306de63d10811423dd32c321bb7b4c081400b1",
    "exe-sha256=$((Get-FileHash -LiteralPath $exe).Hash)",
    'Harness delta: isolated product ID, skip startup registrations, targeted messages dispatch the existing GIF pin menu actions, log in-flight count.',
    "store-pid-before=$($store.Id -join ',')",
    [H]::Mons(),
    "fixture A=$signatureA",
    "fixture B=$signatureB") -Encoding ASCII

foreach ($mode in 'fixed','counter') {
    $case = Join-Path $runs $mode
    $save = Join-Path $case 'save'
    $env:APPDATA = Join-Path $case 'roaming'
    $env:LOCALAPPDATA = Join-Path $case 'local'
    $env:TEMP = Join-Path $case 'temp'
    $env:TMP = $env:TEMP
    $prefs = Join-Path $env:APPDATA 'ManentF41c'
    New-Item -ItemType Directory -Path $save,$prefs,$env:LOCALAPPDATA,$env:TEMP -Force | Out-Null
    if ($mode -eq 'fixed') {
        $template = 'Capture'
        $names = @('Capture.gif','Capture (2).gif','Capture (3).gif')
    } else {
        $template = 'Capture {nn}'
        $names = @('Capture 01.gif','Capture 02.gif','Capture 03.gif')
    }
    $products = @($names | ForEach-Object { Join-Path $save $_ })
    Copy-Item -LiteralPath $seed -Destination $products[0]
    $beforeSeedHash = (Get-FileHash -LiteralPath $seed).Hash
    @('hotkey_still = ""','hotkey_video = ""','printscreen_takeover = false','autostart = false',
      'language = "en"','explorer_menu = false','update_check = false','show_in_capture = true',
      ('save_dir = ' + "'" + $save + "'"),('save_name = "' + $template + '"')) |
        Set-Content -LiteralPath (Join-Path $prefs 'settings.toml') -Encoding ASCII
    $log = Join-Path $case 'app.log'
    $app = $null
    $view = $null
    try {
        $app = Start-Process -FilePath $exe -ArgumentList @('--open', ('"' + $fixtureA + '"')) -WindowStyle Hidden -PassThru -RedirectStandardError $log -RedirectStandardOutput (Join-Path $case 'stdout.log')
        $null = $app.Handle
        Eventually 'visible A pin' { @(Pins $app).Count -eq 1 }
        $pinA = @(Pins $app)[0]
        $pinB = Open-TestPin $app $fixtureB @($pinA)
        Record "$mode A=$pinA B=$pinB template=$template"
        Action $pinA 2
        Action $pinB 2
        Eventually 'two saves completed' { @(Select-String -LiteralPath $log -Pattern '^gifpin: saved ').Count -eq 2 }
        Verify-Overlap $log 2
        if (@(Get-ChildItem -LiteralPath $save -Filter '*.gif').Count -ne 3) { throw 'Wrong number of GIF files' }
        if ((Get-FileHash -LiteralPath $products[0]).Hash -cne $beforeSeedHash) { throw 'Existing GIF replaced' }
        Record "$($names[0]) original-sha256=$beforeSeedHash preserved"
        Check-Signature $products[1] $signatureA
        Check-Signature $products[2] $signatureB
        $reopenedA = Open-TestPin $app $products[1] @($pinA,$pinB)
        $reopenedB = Open-TestPin $app $products[2] @($pinA,$pinB,$reopenedA)
        Record "$mode outputs reopened as visible GIF pins ($reopenedA,$reopenedB)"
        Action $reopenedA 7
        Action $reopenedB 7
        Eventually 'close the reopened GIF pins' { @(Pins $app).Count -eq 2 }
        if ($mode -eq 'fixed') { continue }

        $paste = Join-Path $case "manent-f41c-paste-$runTag"
        New-Item -ItemType Directory -Path $paste | Out-Null
        $shell = New-Object -ComObject Shell.Application
        [void]$shell.Explore($paste)
        Eventually 'new Explorer test folder' { $null -ne (Find-Explorer $shell $paste) }
        $view = Find-Explorer $shell $paste
        Action $pinA 0
        Action $pinB 0
        Eventually 'two successful GIF copies' { @(Select-String -LiteralPath $log -Pattern '^gifpin: copied ').Count -eq 2 }
        Verify-Overlap $log 0
        $copyA,$copyB = @(Select-String -LiteralPath $log -Pattern '^gifpin: copied ' |
            ForEach-Object { $_.Line.Substring('gifpin: copied '.Length) })
        if ($copyA -eq $copyB) { throw 'The copies share the same path' }
        if ([IO.Path]::GetFileNameWithoutExtension($copyB) -cne ([IO.Path]::GetFileNameWithoutExtension($copyA) + ' (2)')) {
            throw 'The copy pair did not reserve filenames in the same second'
        }
        if ((File-Drop) -cne $copyB) { throw 'The final CF_HDROP path is not the second GIF' }
        Check-Signature $copyA $signatureA
        Check-Signature $copyB $signatureB
        Action $pinA 7
        Eventually 'first pin closed and its copy removed' {
            @(Pins $app).Count -eq 1 -and @(Pins $app)[0] -eq $pinB -and -not (Test-Path -LiteralPath $copyA)
        }
        if ((File-Drop) -cne $copyB -or -not (Test-Path -LiteralPath $copyB)) { throw 'Second GIF lost after closing first pin' }
        Record 'First pin closed and its file removed. Second GIF remains in CF_HDROP.'
        $pasted = Join-Path $paste ([IO.Path]::GetFileName($copyB))
        $view.Document.Folder.Self.InvokeVerb('paste')
        Eventually 'Explorer pasted the second GIF' {
            (Test-Path -LiteralPath $pasted) -and (Get-Item -LiteralPath $pasted).Length -eq (Get-Item -LiteralPath $copyB).Length
        }
        if ((Get-FileHash -LiteralPath $pasted).Hash -cne (Get-FileHash -LiteralPath $copyB).Hash) { throw 'Explorer pasted different bytes' }
        Record "Explorer Folder.Self.InvokeVerb(paste) hwnd=$($view.HWND) bytes=$((Get-Item -LiteralPath $pasted).Length) sha256=$((Get-FileHash -LiteralPath $pasted).Hash)"
        Check-Signature $pasted $signatureB
        Action $pinB 7
        Eventually 'second pin closed and its temp file removed' { -not (Test-Path -LiteralPath $copyB) }
        if (-not (Test-Path -LiteralPath $pasted)) { throw 'Pasted file lost after closing second pin' }
    } finally {
        if ($null -ne $view) { $view.Quit() }
        if ($app -and -not $app.HasExited) {
            foreach ($pin in (Pins $app)) { Action $pin 7 }
            [void][H]::PostMessageW([H]::FindWindowW('ManentF41cTray',[IntPtr]::Zero),0x10,[IntPtr]::Zero,[IntPtr]::Zero)
            if (-not $app.WaitForExit(2200)) { Stop-Process -InputObject $app -Force }
        }
        if (Test-Path -LiteralPath $log) {
            Get-Content -LiteralPath $log | Where-Object { $_ -match '^gifpin: (menu|encoded|saved|copied|write)' } |
                ForEach-Object { Record ($_.Replace($runs,'<run>')) }
        }
    }
}
$afterStore = @(Get-Process manent -ErrorAction SilentlyContinue | Where-Object Path -Like '*WindowsApps*')
Record "store-pid-after=$($afterStore.Id -join ',')"
if (($afterStore.Id -join ',') -cne ($store.Id -join ',')) { throw 'Unexpected Store process change' }
Record 'complete'
    $status = 'passed'
} catch {
    $status = 'failed: ' + $_.Exception.Message
}
$resultDir = Split-Path -Parent $Evidence
Set-Content -LiteralPath (Join-Path $resultDir 'status.tmp') -Value $status
Rename-Item -LiteralPath (Join-Path $resultDir 'status.tmp') -NewName 'status.txt'