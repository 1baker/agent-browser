[CmdletBinding()]
param(
    [switch]$WhatIf,
    [switch]$Install,
    [string]$ViewUrl
)

$ErrorActionPreference = 'Stop'
$installDir = Join-Path $env:LOCALAPPDATA 'chromiumQ'
$config = Join-Path $installDir 'view-url'

# The installer stores only the HTTPS viewer URL. Authelia handles sign-in.
$url = $env:CHROMIUMQ_VIEW_URL
if ($Install) {
    $url = $ViewUrl
} elseif (-not $url -and (Test-Path -LiteralPath $config -PathType Leaf)) {
    $url = Get-Content -LiteralPath $config -TotalCount 1
}
if (-not $url) {
    if ($Install) { throw 'chromiumQ: Supply -ViewUrl with the HTTPS Remote View URL.' }
    throw "chromiumQ: Set CHROMIUMQ_VIEW_URL or put the HTTPS Remote View URL in $config."
}

$parsed = $null
if ($url -cnotmatch '^https://[^/?#@]+([/?#].*)?$' -or
    $url -match '[\s\p{Cc}"\\]' -or
    -not [Uri]::TryCreate($url, [UriKind]::Absolute, [ref]$parsed) -or
    -not $parsed.Host -or $parsed.UserInfo) {
    throw 'chromiumQ: Use an HTTPS Remote View URL without embedded credentials.'
}

if ($Install) {
    if ($WhatIf) {
        [pscustomobject]@{ Directory = $installDir; Config = $config; Url = $url; PathScope = 'User' }
        return
    }

    New-Item -ItemType Directory -Path $installDir -Force | Out-Null
    $target = Join-Path $installDir 'chromiumQ.ps1'
    if ($PSCommandPath -ne $target) {
        Copy-Item -LiteralPath $PSCommandPath -Destination $target -Force
    }
    Set-Content -LiteralPath $config -Value $url -Encoding UTF8
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($userPath -split ';') -notcontains $installDir) {
        $userPath = (@($userPath, $installDir) | Where-Object { $_ }) -join ';'
        [Environment]::SetEnvironmentVariable('Path', $userPath, 'User')
    }
    if (($env:Path -split ';') -notcontains $installDir) {
        $env:Path = (@($env:Path, $installDir) | Where-Object { $_ }) -join ';'
    }
    return
}

$browsers = @(
    @{ Executable = 'msedge.exe'; RelativePath = 'Microsoft\Edge\Application\msedge.exe' }
    @{ Executable = 'chrome.exe'; RelativePath = 'Google\Chrome\Application\chrome.exe' }
)
$roots = @($env:ProgramFiles, ${env:ProgramFiles(x86)}, $env:LOCALAPPDATA)
foreach ($browser in $browsers) {
    $command = Get-Command $browser.Executable -CommandType Application -ErrorAction SilentlyContinue
    $path = $null
    if ($command) {
        $path = $command.Source
    } else {
        foreach ($root in $roots) {
            if (-not $root) { continue }
            $candidate = Join-Path $root $browser.RelativePath
            if (Test-Path -LiteralPath $candidate -PathType Leaf) {
                $path = $candidate
                break
            }
        }
    }
    if (-not $path) { continue }

    $argument = "--app=$url"
    if ($WhatIf) {
        [pscustomobject]@{ FilePath = $path; Argument = $argument }
        return
    }
    try {
        Start-Process -FilePath $path -ArgumentList $argument
        return
    } catch {
        # A browser found on disk can still fail to start. Try the next one.
    }
}

if ($WhatIf) {
    [pscustomobject]@{ FilePath = $url; Argument = $null }
    return
}
try {
    Start-Process -FilePath $url
} catch {
    throw 'chromiumQ: No browser could open Remote View.'
}
