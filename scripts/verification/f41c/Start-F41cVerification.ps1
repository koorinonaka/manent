param(
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$Evidence,
    [switch]$PrepareOnly
)
$ErrorActionPreference = 'Stop'
$sandbox = Join-Path $env:SystemRoot 'System32\WindowsSandbox.exe'
if (-not $PrepareOnly -and -not (Test-Path -LiteralPath $sandbox -PathType Leaf)) {
    throw 'Windows Sandbox unavailable. Clipboard verification was not started.'
}
$run = Join-Path ([IO.Path]::GetTempPath()) ('manent-f41c-' + [guid]::NewGuid().ToString('N'))
$inputDir = Join-Path $run 'input'
$resultDir = Join-Path $run 'result'
$null = New-Item -ItemType Directory -Path $inputDir,$resultDir
$repo = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
foreach ($name in 'guest.ps1','F41c.cs') {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot $name) -Destination $inputDir
}
Copy-Item -LiteralPath (Join-Path $repo '.agents/tasks/evidence/t261204-45a9-gif-open-off-ui-thread/lib45a9.cs') -Destination $inputDir
foreach ($file in 'lab/target/debug/manent.exe','fixtures/A.gif','fixtures/B.gif','fixtures/existing.gif') {
    $dest = Join-Path $inputDir $file
    $null = New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest)
    Copy-Item -LiteralPath (Join-Path $Root $file) -Destination $dest
}
$inputXml = [Security.SecurityElement]::Escape($inputDir)
$outputXml = [Security.SecurityElement]::Escape($resultDir)
$config = Join-Path $run 'verify.wsb'
@"
<Configuration>
  <ClipboardRedirection>Disable</ClipboardRedirection>
  <Networking>Disable</Networking>
  <MappedFolders>
    <MappedFolder><HostFolder>$inputXml</HostFolder><SandboxFolder>C:\F41cInput</SandboxFolder><ReadOnly>true</ReadOnly></MappedFolder>
    <MappedFolder><HostFolder>$outputXml</HostFolder><SandboxFolder>C:\F41cResult</SandboxFolder><ReadOnly>false</ReadOnly></MappedFolder>
  </MappedFolders>
  <LogonCommand><Command>powershell.exe -NoProfile -STA -ExecutionPolicy Bypass -File C:\F41cInput\guest.ps1</Command></LogonCommand>
</Configuration>
"@ | Set-Content -LiteralPath $config -Encoding UTF8
if ($PrepareOnly) { return $config }
Start-Process -FilePath $sandbox -ArgumentList ('"' + $config + '"') -WindowStyle Hidden
$deadline = [DateTime]::UtcNow.AddMinutes(5)
$result = Join-Path $resultDir 'status.txt'
while (-not (Test-Path -LiteralPath $result) -and [DateTime]::UtcNow -lt $deadline) {
    Start-Sleep -Milliseconds 500
}
if (-not (Test-Path -LiteralPath $result)) { throw "Sandbox verification timed out. Logs: $resultDir" }
$status = Get-Content -LiteralPath $result -Raw
if ($status.Trim() -ne 'passed') { throw "Sandbox verification failed: $status" }
Copy-Item -LiteralPath (Join-Path $resultDir 'verification.txt') -Destination $Evidence
