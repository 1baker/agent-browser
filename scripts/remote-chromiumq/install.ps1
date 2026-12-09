param([Parameter(Mandatory=$true)][string]$ViewUrl, [switch]$WhatIf); & (Join-Path $PSScriptRoot 'chromiumQ.ps1') -Install -ViewUrl $ViewUrl -WhatIf:$WhatIf
