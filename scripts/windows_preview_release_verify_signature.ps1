$ErrorActionPreference = 'Stop'

if ($env:RUNNER_ENVIRONMENT -cne 'github-hosted' -or $env:RUNNER_OS -cne 'Windows' -or $env:RUNNER_ARCH -cne 'X64') {
    throw 'GitHub-hosted Windows x64 is required for tag signature verification.'
}
$apiHeaders = @{
    Authorization = "Bearer $env:GITHUB_TOKEN"
    Accept = 'application/vnd.github+json'
    'X-GitHub-Api-Version' = '2022-11-28'
}
$registeredKeys = @(Invoke-RestMethod -Method Get -Uri 'https://api.github.com/users/Herzchens/ssh_signing_keys' -Headers $apiHeaders)
$matchingKeys = @()
foreach ($registeredKey in $registeredKeys) {
    $keyParts = ([string]$registeredKey.key -split '\s+')
    if ($keyParts.Count -lt 2 -or $keyParts[0] -cne 'ssh-ed25519') { continue }
    try {
        $keyBlob = [Convert]::FromBase64String($keyParts[1])
        $keyDigest = [System.Security.Cryptography.SHA256]::HashData($keyBlob)
        $fingerprint = 'SHA256:' + [Convert]::ToBase64String($keyDigest).TrimEnd('=')
    } catch {
        continue
    }
    if ($fingerprint -ceq $env:EXPECTED_SIGNING_FINGERPRINT) {
        $matchingKeys += [pscustomobject]@{
            key_type = $keyParts[0]
            key_data = $keyParts[1]
            fingerprint = $fingerprint
        }
    }
}
if ($matchingKeys.Count -ne 1) {
    throw 'The owner GitHub-registered signing keys do not uniquely match the approved fingerprint.'
}

$localTagObjectSha = (git rev-parse "$($env:EXPECTED_TAG_NAME)^{tag}").Trim()
if ($LASTEXITCODE -ne 0 -or $localTagObjectSha -cne $env:EXPECTED_TAG_OBJECT_SHA) {
    throw 'The fetched annotated tag object differs from the GitHub-verified tag object.'
}
$localTagTargetSha = (git rev-parse "$($env:EXPECTED_TAG_NAME)^{commit}").Trim()
if ($LASTEXITCODE -ne 0 -or $localTagTargetSha -cne $env:EXPECTED_TAG_TARGET_SHA) {
    throw 'The fetched annotated tag target differs from the exact current-main commit.'
}

$runnerTemp = [System.IO.Path]::GetFullPath($env:RUNNER_TEMP)
$allowedSignersName = "lassoink-preview-allowed-signers-$($env:GITHUB_RUN_ID)-$($env:GITHUB_RUN_ATTEMPT)-$([guid]::NewGuid().ToString('N'))"
$allowedSignersPath = [System.IO.Path]::GetFullPath((Join-Path $runnerTemp $allowedSignersName))
if ([System.IO.Path]::GetDirectoryName($allowedSignersPath) -cne $runnerTemp) {
    throw 'Allowed-signers path escaped RUNNER_TEMP.'
}
$signerStream = $null
$signerFileCreated = $false
try {
    $signerStream = [System.IO.File]::Open($allowedSignersPath, [System.IO.FileMode]::CreateNew, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
    $signerFileCreated = $true
    $signerLine = "$($env:EXPECTED_SIGNER_EMAIL) $($matchingKeys[0].key_type) $($matchingKeys[0].key_data)" + [System.Environment]::NewLine
    $signerBytes = [System.Text.UTF8Encoding]::new($false).GetBytes($signerLine)
    $signerStream.Write($signerBytes, 0, $signerBytes.Length)
    $signerStream.Flush()
    $signerStream.Dispose()
    $signerStream = $null
    $gitAllowedSignersPath = $allowedSignersPath.Replace('\', '/')
    & git -c 'gpg.format=ssh' -c "gpg.ssh.allowedSignersFile=$gitAllowedSignersPath" verify-tag $env:EXPECTED_TAG_NAME
    if ($LASTEXITCODE -ne 0) {
        throw 'git verify-tag rejected the signed tag using the single approved fingerprint.'
    }
} finally {
    if ($signerStream) { $signerStream.Dispose() }
    if ($signerFileCreated -and (Test-Path -LiteralPath $allowedSignersPath -PathType Leaf)) {
        Remove-Item -LiteralPath $allowedSignersPath -Force
    }
}
Add-Content -Path $env:GITHUB_OUTPUT -Value "fingerprint=$($matchingKeys[0].fingerprint)"
