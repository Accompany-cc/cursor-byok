# Run on Windows with the same user as Cursor BYOK. No persistent SSH settings.
[CmdletBinding()]
param(
    [Parameter(Mandatory,Position=0)][ValidatePattern('^[a-zA-Z0-9_][a-zA-Z0-9_.@-]*$')][string]$Destination,
    [ValidateRange(1,65535)][int]$Port,
    [switch]$Start
)
$ErrorActionPreference = 'Stop'
$settingsPath = Join-Path $env:APPDATA 'Cursor\User\settings.json'
$certPath = Join-Path $HOME '.cursor-byok-v3\ca\ca.crt'
$helper = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'agent.py') -Raw -Encoding UTF8
$settings = Get-Content -LiteralPath $settingsPath -Raw -Encoding UTF8 | ConvertFrom-Json
if ($settings.'http.proxy' -notmatch '^http://127\.0\.0\.1:([0-9]{1,5})/?$') {
    throw 'Enable Cursor BYOK proxy takeover first.'
}
$proxyPort = [uint16]$Matches[1]
if (!$proxyPort -or $settings.'cursor.general.disableHttp2' -ne $true) {
    throw 'Cursor BYOK HTTP/1.1 takeover is not configured.'
}
$cert = (Get-Content -LiteralPath $certPath -Raw -Encoding ASCII).Trim()
if ($cert -cnotmatch '\A-----BEGIN CERTIFICATE-----\s+[a-zA-Z0-9+/=\s]+-----END CERTIFICATE-----\z') {
    throw 'Expected a single public CA certificate.'
}
$socket = '/tmp/byok-' + [guid]::NewGuid().ToString('N') + '.sock'
$options = @('-T', '-o', 'BatchMode=yes', '-o', 'StrictHostKeyChecking=yes',
    '-o', 'ExitOnForwardFailure=yes', '-o', 'ConnectTimeout=10',
    '-o', 'ServerAliveInterval=10', '-o', 'ServerAliveCountMax=3',
    '-o', 'ControlMaster=no', '-o', 'ControlPath=none',
    '-R', "$($socket):127.0.0.1:$proxyPort")
if ($Port) { $options += @('-p', "$Port") }
$mode = if ($Start) { 'start' } else { 'check' }
# Send only ASCII source and a single public certificate. Never send settings or a private key.
$source = "PUBLIC_CA = r'''$cert'''`n$helper"
Write-Host "BYOK on 127.0.0.1:$proxyPort -> $Destination ($mode)"
$source | & ssh.exe @options $Destination "python3 -I -u - $mode $socket"
if ($LASTEXITCODE -ne 0) { throw "SSH agent bridge exited with code $LASTEXITCODE." }
