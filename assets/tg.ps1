function global:tg {
    $tgArguments = @($args)
    $tgExecutable = '__TG_EXECUTABLE__'
    $tgCommandIndex = 0

    # Skip global options without mistaking a --project value for the command.
    while ($tgCommandIndex -lt $tgArguments.Count) {
        $tgArgument = [string]$tgArguments[$tgCommandIndex]
        if ($tgArgument -eq '--project') {
            $tgCommandIndex += 2
        } elseif ($tgArgument -match '^--project=' -or $tgArgument -in @('--yes', '-y', '--dry-run')) {
            $tgCommandIndex++
        } else {
            break
        }
    }

    $tgChangesDirectory = $tgCommandIndex -lt $tgArguments.Count -and $tgArguments[$tgCommandIndex] -in @('back', 'b')
    $tgPrintOnly = @($tgArguments | Where-Object { $_ -in @('--print', '--help', '-h', '--dry-run') }).Count -gt 0
    if ($tgChangesDirectory -and -not $tgPrintOnly) {
        $tgBackendPath = & $tgExecutable @tgArguments --print
        if ($LASTEXITCODE -eq 0 -and $tgBackendPath) {
            Set-Location -LiteralPath $tgBackendPath -ErrorAction Stop
        }
        return
    }

    & $tgExecutable @tgArguments
}
