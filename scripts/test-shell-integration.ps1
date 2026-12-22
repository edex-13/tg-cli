param(
    [string]$BinaryPath = "$PSScriptRoot/../target/release/tg.exe"
)

$ErrorActionPreference = 'Stop'
$originalDirectory = (Get-Location).Path
$originalTgFunction = Get-Item -LiteralPath 'Function:/tg' -ErrorAction SilentlyContinue
$executable = (Resolve-Path -LiteralPath $BinaryPath).Path
$targetDirectory = [System.IO.Path]::GetFullPath("$PSScriptRoot/../target")
$workspaceDirectory = Join-Path $targetDirectory "shell test [case] '$([guid]::NewGuid())"
$projectDirectory = Join-Path $workspaceDirectory 'backend'
$nestedDirectory = Join-Path $projectDirectory 'service/src'
$testExecutable = Join-Path $workspaceDirectory "tg's cli.exe"

function Assert-Location([string]$ExpectedDirectory) {
    if ((Get-Location).Path -ne $ExpectedDirectory) {
        throw "Expected directory: $ExpectedDirectory; actual: $((Get-Location).Path)"
    }
}

try {
    [System.IO.Directory]::CreateDirectory($nestedDirectory) | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $projectDirectory 'tg.toml'), "name = 'shell-test'")
    Copy-Item -LiteralPath $executable -Destination $testExecutable
    & $testExecutable shell-init | Out-String | Invoke-Expression

    Set-Location -LiteralPath $nestedDirectory
    $printedDirectory = @(tg back --print)
    if ($LASTEXITCODE -ne 0 -or $printedDirectory.Count -ne 1 -or $printedDirectory[0] -ne $projectDirectory) {
        throw 'back --print must emit only the project root'
    }
    Assert-Location $nestedDirectory
    tg back --help | Out-Null
    Assert-Location $nestedDirectory
    tg --dry-run back | Out-Null
    Assert-Location $nestedDirectory
    $ErrorActionPreference = 'Continue'
    tg back --invalid-option 2>$null | Out-Null
    $failedExitCode = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($failedExitCode -eq 0) {
        throw 'Invalid arguments must keep a failing exit code'
    }
    Assert-Location $nestedDirectory

    tg back
    Assert-Location $projectDirectory
    Set-Location -LiteralPath $originalDirectory
    tg --project $projectDirectory back
    Assert-Location $projectDirectory
    Set-Location -LiteralPath $originalDirectory
    tg back --project $projectDirectory
    Assert-Location $projectDirectory
    Set-Location -LiteralPath $originalDirectory
    tg "--project=$projectDirectory" --yes back
    Assert-Location $projectDirectory

    Set-Location -LiteralPath $nestedDirectory
    $aliasDirectory = tg b --print
    if ($aliasDirectory -ne $projectDirectory) { throw 'b --print must resolve the backend root' }
    tg --dry-run b | Out-Null
    Assert-Location $nestedDirectory
    tg b
    Assert-Location $projectDirectory
    Set-Location -LiteralPath $originalDirectory
    tg --project $projectDirectory b
    Assert-Location $projectDirectory

    $version = tg --version
    if ($LASTEXITCODE -ne 0 -or $version -notmatch '^tg ') {
        throw 'Other commands must pass through to the executable'
    }
    Write-Output 'PowerShell integration passed: back/b, project flags, print, help, dry-run, failures, forwarding and quoted paths.'
} finally {
    Set-Location -LiteralPath $originalDirectory
    Remove-Item -LiteralPath 'Function:/tg' -ErrorAction SilentlyContinue
    if ($originalTgFunction) {
        Set-Item -LiteralPath 'Function:/global:tg' -Value $originalTgFunction.ScriptBlock
    }
    $resolvedWorkspace = [System.IO.Path]::GetFullPath($workspaceDirectory)
    if (-not $resolvedWorkspace.StartsWith($targetDirectory + [System.IO.Path]::DirectorySeparatorChar)) {
        throw 'Refusing to remove a directory outside the test target'
    }
    if (Test-Path -LiteralPath $resolvedWorkspace) {
        Remove-Item -LiteralPath $resolvedWorkspace -Recurse -Force
    }
}
