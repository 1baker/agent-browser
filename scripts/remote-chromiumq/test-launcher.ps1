$ErrorActionPreference = 'Stop'
if (-not $env:HOME) { throw 'Run with a throwaway HOME.' }
$fixture = Join-Path $env:HOME ([Guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path $fixture | Out-Null

try {
    $PROFILE = Join-Path $fixture 'profile.ps1'
    $env:USERPROFILE = $fixture
    $env:LOCALAPPDATA = Join-Path $fixture 'local'
    $env:ProgramFiles = Join-Path $fixture 'programs'
    ${env:ProgramFiles(x86)} = Join-Path $fixture 'programs-x86'
    $env:Path = Join-Path $fixture 'bin'
    New-Item -ItemType Directory -Path $env:Path | Out-Null

    $launcher = Join-Path $PSScriptRoot 'chromiumQ.ps1'
    $installer = Join-Path $PSScriptRoot 'install.ps1'
    $fixtureUrl = 'https://remote-view.example.invalid/i?mode=fixture&case=app'
    $configUrl = 'https://remote-view.example.invalid/i?mode=default'

    function Assert-Equal($actual, $expected, $case) {
        if ($actual -cne $expected) {
            throw "${case}: expected '$expected', received '$actual'"
        }
    }

    function Assert-Rejected($value, $message) {
        $env:CHROMIUMQ_VIEW_URL = $value
        try {
            & $launcher -WhatIf | Out-Null
        } catch {
            if ($_.Exception.Message -like "*$message*") { return }
            throw
        }
        throw 'Expected URL rejection'
    }

    # An accidental launch should fail even if a stub browser is discovered.
    function Start-Process { throw 'A dry-run fixture attempted to launch a process' }

    $plan = & $installer -ViewUrl $configUrl -WhatIf
    Assert-Equal $plan.Url $configUrl 'Installer validates the supplied URL'
    Assert-Equal $plan.PathScope 'User' 'Installer uses user PATH'
    Assert-Equal $plan.Config (Join-Path $env:LOCALAPPDATA 'chromiumQ\view-url') 'Config location'
    Assert-Equal (Test-Path -LiteralPath $plan.Directory) $false 'Installer dry run leaves config absent'
    Assert-Equal (Test-Path -LiteralPath $PROFILE) $false 'Installer dry run leaves profile absent'
    Assert-Equal $env:Path (Join-Path $fixture 'bin') 'Installer dry run leaves process PATH intact'

    Assert-Rejected '' 'Set CHROMIUMQ_VIEW_URL'
    Assert-Rejected 'http://remote-view.example.invalid/i' 'Use an HTTPS'
    Assert-Rejected 'https://user:pass@remote-view.example.invalid/i' 'without embedded credentials'

    New-Item -ItemType Directory -Path $plan.Directory | Out-Null
    Set-Content -LiteralPath $plan.Config -Value $configUrl -Encoding UTF8
    $env:CHROMIUMQ_VIEW_URL = ''
    $selection = & $launcher -WhatIf
    Assert-Equal $selection.FilePath $configUrl 'Default browser receives configured URL'
    Assert-Equal $selection.Argument $null 'Default browser needs no app argument'

    $chromeDir = Join-Path $env:ProgramFiles 'Google\Chrome\Application'
    New-Item -ItemType Directory -Path $chromeDir -Force | Out-Null
    $chrome = Join-Path $chromeDir 'chrome.exe'
    New-Item -ItemType File -Path $chrome | Out-Null
    $env:CHROMIUMQ_VIEW_URL = $fixtureUrl
    $selection = & $launcher -WhatIf
    Assert-Equal $selection.FilePath $chrome 'Chrome fallback'
    Assert-Equal $selection.Argument "--app=$fixtureUrl" 'Environment URL overrides config'

    $edge = Join-Path $env:Path 'msedge.exe'
    New-Item -ItemType File -Path $edge | Out-Null
    $selection = & $launcher -WhatIf
    Assert-Equal $selection.FilePath $edge 'Edge takes precedence'
    Assert-Equal $selection.Argument "--app=$fixtureUrl" 'Edge receives one app argument'
    Write-Output "PASS: PowerShell $($PSVersionTable.PSVersion) launcher and installer dry runs"
} finally {
    Remove-Item -LiteralPath $fixture -Recurse -Force
}
