[CmdletBinding()]
param(
    [string]$BaseUrl = 'http://127.0.0.1:18801/ui/',
    [string]$AdminToken = $env:ADMIN_TOKEN,
    [string]$OutputDirectory = (Join-Path $PSScriptRoot '..\docs\img')
)

$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($AdminToken)) {
    throw 'Задайте ADMIN_TOKEN для изолированного сервера снимков через переменную окружения.'
}
$targetUri = [Uri]$BaseUrl
if ($targetUri.Scheme -ne 'http' -or $targetUri.Host -notin @('127.0.0.1', 'localhost', '::1')) {
    throw 'Скрипт принимает только локальный HTTP-адрес, чтобы токен не ушёл в сеть.'
}

$edge = @(
    "$([Environment]::GetEnvironmentVariable('ProgramFiles(x86)'))\Microsoft\Edge\Application\msedge.exe",
    "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe"
) | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if (-not $edge) { throw 'Microsoft Edge не найден.' }

$out = [IO.Path]::GetFullPath($OutputDirectory)
New-Item -ItemType Directory -Force -Path $out | Out-Null
$profile = Join-Path $env:TEMP ('lmq-shot-edge-' + [guid]::NewGuid().ToString('N'))
$port = 19371
$proc = $null
$ws = $null
$script:cdpId = 0

function Send-Cdp([string]$Method, [hashtable]$Params = @{}) {
    $script:cdpId++
    $id = $script:cdpId
    $json = @{ id = $id; method = $Method; params = $Params } | ConvertTo-Json -Depth 20 -Compress
    $bytes = [Text.Encoding]::UTF8.GetBytes($json)
    $segment = [ArraySegment[byte]]::new($bytes)
    $ws.SendAsync($segment, [Net.WebSockets.WebSocketMessageType]::Text, $true, [Threading.CancellationToken]::None).GetAwaiter().GetResult()
    while ($true) {
        $buffer = [byte[]]::new(1048576)
        $result = $ws.ReceiveAsync([ArraySegment[byte]]::new($buffer), [Threading.CancellationToken]::None).GetAwaiter().GetResult()
        $message = [Text.Encoding]::UTF8.GetString($buffer, 0, $result.Count) | ConvertFrom-Json
        if ($message.id -eq $id) { return $message }
    }
}

function Invoke-Js([string]$Expression) {
    $r = Send-Cdp 'Runtime.evaluate' @{ expression = $Expression; awaitPromise = $true; returnByValue = $true }
    if ($r.error) { throw $r.error.message }
    if ($r.result.result.subtype -eq 'error') { throw $r.result.result.description }
    return $r.result.result.value
}

try {
    $proc = Start-Process -FilePath $edge -ArgumentList @('--headless=new', '--disable-gpu', '--hide-scrollbars', "--remote-debugging-port=$port", "--user-data-dir=$profile", 'about:blank') -WindowStyle Hidden -PassThru
    $deadline = (Get-Date).AddSeconds(20)
    do {
        Start-Sleep -Milliseconds 250
        try { $version = Invoke-RestMethod "http://127.0.0.1:$port/json/version"; break } catch {}
    } while ((Get-Date) -lt $deadline)
    if (-not $version) { throw 'Edge DevTools не запустился.' }
    $tab = Invoke-RestMethod "http://127.0.0.1:$port/json/new?about:blank" -Method Put
    $ws = [Net.WebSockets.ClientWebSocket]::new()
    $null = $ws.ConnectAsync([Uri]$tab.webSocketDebuggerUrl, [Threading.CancellationToken]::None).GetAwaiter().GetResult()
    Send-Cdp 'Page.enable' | Out-Null
    Send-Cdp 'Runtime.enable' | Out-Null
    Send-Cdp 'Emulation.setDeviceMetricsOverride' @{ width = 1440; height = 900; deviceScaleFactor = 1; mobile = $false } | Out-Null
    Send-Cdp 'Page.navigate' @{ url = $BaseUrl } | Out-Null
    Start-Sleep -Seconds 2
    $tokenJson = ConvertTo-Json -InputObject $AdminToken -Compress
    $login = "fetch('/admin/api/login',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({token:$tokenJson})}).then(r=>r.ok?'ok':Promise.reject(new Error('login '+r.status)))"
    $null = Invoke-Js $login
    Invoke-Js "localStorage.setItem('lmq.range','30d'); '30d'" | Out-Null
    Send-Cdp 'Page.navigate' @{ url = $BaseUrl } | Out-Null
    Start-Sleep -Seconds 2
    $authenticated = Invoke-Js "fetch('/admin/api/session').then(r=>r.json()).then(s=>s.authenticated)"
    if (-not $authenticated) { throw 'Панель не приняла демо-токен администратора.' }
    $routes = @(
        @{ hash = '#/overview'; file = 'overview.png'; title = 'Обзор' },
        @{ hash = '#/queue'; file = 'queue.png'; title = 'Очередь' },
        @{ hash = '#/models'; file = 'models.png'; title = 'Модели' },
        @{ hash = '#/engines'; file = 'engines.png'; title = 'Движки' },
        @{ hash = '#/sandbox'; file = 'sandbox.png'; title = 'Песочница' }
        # Настройки намеренно не снимаются: в них могут отображаться пути к данным и локальным моделям.
    )
    foreach ($route in $routes) {
        $null = Invoke-Js "location.hash='$($route.hash)'; 'ok'"
        Start-Sleep -Seconds 2
        $shot = Send-Cdp 'Page.captureScreenshot' @{ format = 'png'; captureBeyondViewport = $false }
        [IO.File]::WriteAllBytes((Join-Path $out $route.file), [Convert]::FromBase64String($shot.result.data))
        Write-Host "Снят кадр: $($route.file)"
    }
    Send-Cdp 'Emulation.setDeviceMetricsOverride' @{ width = 390; height = 844; deviceScaleFactor = 1; mobile = $true } | Out-Null
    $null = Invoke-Js "location.hash='#/overview'; 'ok'"
    Start-Sleep -Seconds 2
    $shot = Send-Cdp 'Page.captureScreenshot' @{ format = 'png'; captureBeyondViewport = $false }
    [IO.File]::WriteAllBytes((Join-Path $out 'overview-mobile.png'), [Convert]::FromBase64String($shot.result.data))
    Write-Host 'Снят кадр: overview-mobile.png'
}
finally {
    if ($ws) { $ws.Dispose() }
    if ($proc) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
    Remove-Item -LiteralPath $profile -Recurse -Force -ErrorAction SilentlyContinue
}
