$ErrorActionPreference = 'Stop'

$repositoryRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$scriptRoot = Join-Path $repositoryRoot 'scripts'
$releaseWorkflow = Join-Path $repositoryRoot '.github\workflows\windows-preview-release.yml'
$scriptFiles = @(Get-ChildItem -LiteralPath $scriptRoot -Filter '*.ps1' -File | Sort-Object FullName)
if ($scriptFiles.Count -eq 0) {
    throw 'No preview release PowerShell scripts were found for parse-only validation.'
}

foreach ($scriptFile in $scriptFiles) {
    $tokens = $null
    $parseErrors = $null
    [System.Management.Automation.Language.Parser]::ParseFile(
        $scriptFile.FullName,
        [ref]$tokens,
        [ref]$parseErrors
    ) | Out-Null
    if ($parseErrors.Count -gt 0) {
        $details = ($parseErrors | ForEach-Object { "line $($_.Extent.StartLineNumber): $($_.Message)" }) -join '; '
        throw "PowerShell parse failed for $($scriptFile.Name): $details"
    }
}

$workflowLines = [System.IO.File]::ReadAllLines($releaseWorkflow)
$parsedRunBlocks = 0
for ($lineIndex = 0; $lineIndex -lt $workflowLines.Length; $lineIndex++) {
    if ($workflowLines[$lineIndex] -notmatch '^(?<indent>\s*)run:\s*\|\s*$') {
        $singleLineRun = [regex]::Match($workflowLines[$lineIndex], '^(?<indent>\s*)run:\s*(?<command>.+?)\s*$')
        if ($singleLineRun.Success -and $singleLineRun.Groups['command'].Value -cne '|') {
            $commandText = $singleLineRun.Groups['command'].Value
            $tokens = $null
            $parseErrors = $null
            [System.Management.Automation.Language.Parser]::ParseInput(
                $commandText,
                "windows-preview-release.yml:$($lineIndex + 1)",
                [ref]$tokens,
                [ref]$parseErrors
            ) | Out-Null
            if ($parseErrors.Count -gt 0) {
                $details = ($parseErrors | ForEach-Object { "line $($_.Extent.StartLineNumber): $($_.Message)" }) -join '; '
                throw "PowerShell parse failed for a release workflow command at line $($lineIndex + 1): $details"
            }
            $parsedRunBlocks++
        }
        continue
    }
    $runIndent = $Matches['indent'].Length
    $contentIndent = $runIndent + 2
    $codeLines = [System.Collections.Generic.List[string]]::new()
    $blockStartLine = $lineIndex + 1
    $contentLineIndex = $lineIndex + 1
    while ($contentLineIndex -lt $workflowLines.Length) {
        $workflowLine = $workflowLines[$contentLineIndex]
        if ([string]::IsNullOrWhiteSpace($workflowLine)) {
            $codeLines.Add('')
            $contentLineIndex++
            continue
        }
        $lineIndent = $workflowLine.Length - $workflowLine.TrimStart().Length
        if ($lineIndent -le $runIndent) {
            break
        }
        if ($lineIndent -lt $contentIndent) {
            throw "Unexpected YAML indentation in the PowerShell run block beginning at line $($lineIndex + 1)."
        }
        $codeLines.Add($workflowLine.Substring($contentIndent))
        $contentLineIndex++
    }
    if ($codeLines.Count -eq 0) {
        throw "Empty PowerShell run block at line $($lineIndex + 1)."
    }
    $tokens = $null
    $parseErrors = $null
    [System.Management.Automation.Language.Parser]::ParseInput(
        ($codeLines -join [System.Environment]::NewLine),
        "windows-preview-release.yml:$blockStartLine",
        [ref]$tokens,
        [ref]$parseErrors
    ) | Out-Null
    if ($parseErrors.Count -gt 0) {
        $details = ($parseErrors | ForEach-Object { "line $($_.Extent.StartLineNumber): $($_.Message)" }) -join '; '
        throw "PowerShell parse failed for a release workflow run block at line $($lineIndex + 1): $details"
    }
    $parsedRunBlocks++
    $lineIndex = $contentLineIndex - 1
}

if ($parsedRunBlocks -eq 0) {
    throw 'No dormant release workflow PowerShell blocks were parsed.'
}
Write-Output "Parse-only validation succeeded for $($scriptFiles.Count) PowerShell files and $parsedRunBlocks release workflow blocks."
