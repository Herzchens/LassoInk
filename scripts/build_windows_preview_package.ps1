[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$ExpectedHeadSha,

    [Parameter(Mandatory = $true)]
    [string]$PythonExe,

    [string]$ReleaseEvidencePath
)

$ErrorActionPreference = 'Stop'
$repositoryRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$runnerTemp = [System.IO.Path]::GetFullPath($env:RUNNER_TEMP)
$previewRoot = [System.IO.Path]::GetFullPath((Join-Path $runnerTemp 'lassoink-windows-preview-package'))
if ([System.IO.Path]::GetDirectoryName($previewRoot) -cne $runnerTemp) {
    throw 'Preview package scratch must stay directly under RUNNER_TEMP.'
}
if (-not (Test-Path -LiteralPath $previewRoot -PathType Container)) {
    throw 'The guarded preview scratch root was not created.'
}
$toolRoots = @($env:CARGO_HOME, $env:RUSTUP_HOME, $env:CARGO_TARGET_DIR)
foreach ($toolRoot in $toolRoots) {
    $fullToolRoot = [System.IO.Path]::GetFullPath($toolRoot)
    if (-not $fullToolRoot.StartsWith($previewRoot + [System.IO.Path]::DirectorySeparatorChar, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw 'Cargo, rustup, and target data must remain under the fresh preview RUNNER_TEMP root.'
    }
}

$actualHeadSha = (git rev-parse HEAD).Trim()
if ($actualHeadSha -cne $ExpectedHeadSha) {
    throw 'Preview package checkout does not match the guarded head SHA.'
}
$treeSha = (git show -s --format=%T HEAD).Trim()
$dirtyPaths = @(git status --porcelain --untracked-files=normal)
if ($dirtyPaths.Count -ne 0) {
    throw 'Preview package checkout must be clean.'
}

$targetDirectory = [System.IO.Path]::GetFullPath((Join-Path $previewRoot 'cargo-target'))
if ([System.IO.Path]::GetDirectoryName($targetDirectory) -cne $previewRoot) {
    throw 'Preview build output must remain under RUNNER_TEMP.'
}
if (-not (Test-Path -LiteralPath $targetDirectory -PathType Container)) {
    throw 'The guarded Cargo target directory was not prepared.'
}
$env:CARGO_TARGET_DIR = $targetDirectory

$metadataPath = Join-Path $previewRoot 'locked-windows-metadata.json'
$metadata = & cargo +1.100.0 metadata --locked --format-version 1 --filter-platform x86_64-pc-windows-msvc
if ($LASTEXITCODE -ne 0) {
    throw 'Locked Windows target metadata collection failed.'
}
[System.IO.File]::WriteAllText(
    $metadataPath,
    ($metadata -join [System.Environment]::NewLine),
    [System.Text.UTF8Encoding]::new($false)
)

& cargo +1.100.0 build --locked --workspace --release --target x86_64-pc-windows-msvc
if ($LASTEXITCODE -ne 0) {
    throw 'Locked Windows x64 release-profile build failed.'
}
$executablePath = Join-Path $targetDirectory 'x86_64-pc-windows-msvc\release\lassoink-capture-probe.exe'
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw 'The expected Windows x64 executable was not produced.'
}
$binaryVersionInfo = & $executablePath --version
if ($LASTEXITCODE -ne 0 -or ($binaryVersionInfo -join ' ') -notmatch [regex]::Escape($ExpectedHeadSha)) {
    throw 'The preview executable does not report the exact checked-out source SHA.'
}
$binaryVersionPath = Join-Path $previewRoot 'binary-version.txt'
[System.IO.File]::WriteAllText(
    $binaryVersionPath,
    ($binaryVersionInfo -join [System.Environment]::NewLine),
    [System.Text.UTF8Encoding]::new($false)
)
$rustcVersion = (& rustc +1.100.0 --version).Trim()
if ($LASTEXITCODE -ne 0) {
    throw 'Pinned rustc version could not be queried.'
}
$rustcVerbose = (& rustc +1.100.0 -Vv) -join [System.Environment]::NewLine
if ($LASTEXITCODE -ne 0) {
    throw 'Pinned rustc verbose identity could not be queried.'
}
$rustcReleaseMatch = [regex]::Match($rustcVerbose, '(?m)^release: (?<release>[0-9.]+)\r?$')
$rustcCommitMatch = [regex]::Match($rustcVerbose, '(?m)^commit-hash: (?<commit>[0-9a-f]{40})\r?$')
$rustStdLicenseSourceCommit = '0ef1bc386059596dada8fb65b50425aab2ea637a'
if (-not $rustcReleaseMatch.Success -or $rustcReleaseMatch.Groups['release'].Value -cne '1.100.0') {
    throw 'The installed Rust distribution is not the pinned 1.100.0 toolchain.'
}
if (-not $rustcCommitMatch.Success -or $rustcCommitMatch.Groups['commit'].Value -cne $rustStdLicenseSourceCommit) {
    throw 'The installed Rust toolchain commit differs from the pinned Rust source notice commit.'
}
$rustcCommitHash = $rustcCommitMatch.Groups['commit'].Value
$rustSysroot = (& rustc +1.100.0 --print sysroot).Trim()
if ($LASTEXITCODE -ne 0) {
    throw 'Pinned rustc sysroot could not be queried.'
}
$rustSourceComponentRoot = Join-Path $rustSysroot 'lib\rustlib\src\rust'
if (-not (Test-Path -LiteralPath $rustSourceComponentRoot -PathType Container)) {
    throw 'The pinned Rust source component is required for standard-library notices.'
}
$rustStdLicenseRoot = Join-Path $previewRoot 'rust-std-license-source'
if (Test-Path -LiteralPath $rustStdLicenseRoot) {
    throw 'The pinned Rust standard-library license source directory must be fresh.'
}
New-Item -ItemType Directory -Path $rustStdLicenseRoot | Out-Null
$rustStdLicenseSources = @(
    @{ name = 'LICENSE-APACHE'; gitBlobSha1 = '1b5ec8b78e237b5c3b3d812a7c0a6589d0f7161d' },
    @{ name = 'LICENSE-MIT'; gitBlobSha1 = 'a2070c4be7acd5316f8d0357ca3c12419a2f3c62' },
    @{ name = 'COPYRIGHT'; gitBlobSha1 = '4dad74f234eaaaa3c311ca031216e16fc9c4e940' }
)
foreach ($licenseSource in $rustStdLicenseSources) {
    $licensePath = Join-Path $rustStdLicenseRoot $licenseSource.name
    $licenseUri = "https://raw.githubusercontent.com/rust-lang/rust/$rustStdLicenseSourceCommit/$($licenseSource.name)"
    Invoke-WebRequest -Uri $licenseUri -OutFile $licensePath -ErrorAction Stop
    if (-not (Test-Path -LiteralPath $licensePath -PathType Leaf)) {
        throw 'A pinned Rust standard-library license source file was not downloaded.'
    }
    if ((Get-Item -LiteralPath $licensePath).Length -gt 1MB) {
        throw 'A pinned Rust standard-library license source file exceeds its size limit.'
    }
    $licenseGitBlobSha1 = (& git hash-object $licensePath).Trim()
    if ($LASTEXITCODE -ne 0 -or $licenseGitBlobSha1 -cne $licenseSource.gitBlobSha1) {
        throw 'A pinned Rust standard-library license source hash does not match the upstream source commit.'
    }
}
$rustLibraryCopyrightSourcePath = Join-Path $rustSysroot 'share\doc\rust\COPYRIGHT-library.html'
if (-not (Test-Path -LiteralPath $rustLibraryCopyrightSourcePath -PathType Leaf)) {
    throw 'The pinned Rust distribution lacks its generated standard-library copyright notice.'
}
$rustLibraryCopyrightSourceBytes = [System.IO.File]::ReadAllBytes($rustLibraryCopyrightSourcePath)
if ($rustLibraryCopyrightSourceBytes.Length -eq 0 -or $rustLibraryCopyrightSourceBytes.Length -gt 16MB) {
    throw 'The generated Rust standard-library copyright notice is empty or exceeds its fixed bound.'
}
$rustLibraryCopyrightSourceSha256 = [Convert]::ToHexString(
    [System.Security.Cryptography.SHA256]::HashData($rustLibraryCopyrightSourceBytes)
).ToLowerInvariant()
$rustLibraryCopyrightStagedPath = Join-Path $rustStdLicenseRoot 'COPYRIGHT-library.html'
[System.IO.File]::WriteAllBytes($rustLibraryCopyrightStagedPath, $rustLibraryCopyrightSourceBytes)
$rustLibraryCopyrightStagedSha256 = (Get-FileHash -LiteralPath $rustLibraryCopyrightStagedPath -Algorithm SHA256).Hash.ToLowerInvariant()
if ($rustLibraryCopyrightStagedSha256 -cne $rustLibraryCopyrightSourceSha256) {
    throw 'The staged Rust standard-library copyright notice differs from the pinned installed distribution.'
}

$licenseSourceConfigPath = Join-Path $repositoryRoot 'scripts\windows_preview_license_sources.json'
if (-not (Test-Path -LiteralPath $licenseSourceConfigPath -PathType Leaf)) {
    throw 'The verified upstream Cargo license source map is missing.'
}
$licenseSourceConfig = Get-Content -LiteralPath $licenseSourceConfigPath -Raw | ConvertFrom-Json
if ($licenseSourceConfig.schema_version -ne 1 -or @($licenseSourceConfig.packages).Count -eq 0) {
    throw 'The verified upstream Cargo license source map has an unsupported or empty schema.'
}
$mappedCargoLicenseRoot = Join-Path $previewRoot 'mapped-cargo-license-sources'
if (Test-Path -LiteralPath $mappedCargoLicenseRoot) {
    throw 'The mapped Cargo license source root must be fresh.'
}
New-Item -ItemType Directory -Path $mappedCargoLicenseRoot | Out-Null
foreach ($packageSource in $licenseSourceConfig.packages) {
    $packageDirectoryName = "$($packageSource.name)-$($packageSource.version)"
    if ($packageDirectoryName -notmatch '^[A-Za-z0-9_.-]+$') {
        throw 'A mapped Cargo license package path contains an unsafe component.'
    }
    $mappedPackageRoot = [System.IO.Path]::GetFullPath((Join-Path $mappedCargoLicenseRoot $packageDirectoryName))
    if ([System.IO.Path]::GetDirectoryName($mappedPackageRoot) -cne $mappedCargoLicenseRoot) {
        throw 'A mapped Cargo license package escaped its owned source root.'
    }
    New-Item -ItemType Directory -Path $mappedPackageRoot | Out-Null
    $sourceManifestRelativePath = [string]$packageSource.cargo_manifest_path
    if ([System.IO.Path]::IsPathRooted($sourceManifestRelativePath) -or $sourceManifestRelativePath -match '(^|[/\\])\.\.([/\\]|$)') {
        throw 'A mapped upstream Cargo manifest path is not relative and contained.'
    }
    $manifestDestinationPath = Join-Path $mappedPackageRoot 'Cargo.toml'
    $manifestSourceUri = "https://raw.githubusercontent.com/$($packageSource.source_repository_slug)/$($packageSource.commit)/$sourceManifestRelativePath"
    Invoke-WebRequest -Uri $manifestSourceUri -OutFile $manifestDestinationPath -ErrorAction Stop
    if (-not (Test-Path -LiteralPath $manifestDestinationPath -PathType Leaf)) {
        throw 'A pinned upstream Cargo manifest was not downloaded.'
    }
    if ((Get-Item -LiteralPath $manifestDestinationPath).Length -gt 1MB) {
        throw 'A pinned upstream Cargo manifest exceeds its fixed size bound.'
    }
    $manifestBlobSha1 = (& git hash-object $manifestDestinationPath).Trim()
    if ($LASTEXITCODE -ne 0 -or $manifestBlobSha1 -cne [string]$packageSource.cargo_manifest_git_blob_sha1) {
        throw 'A pinned upstream Cargo manifest does not match its source commit blob.'
    }
    foreach ($mappedLicenseSource in $packageSource.license_files) {
        $repositoryRelativePath = [string]$mappedLicenseSource.repository_relative_path
        if ([System.IO.Path]::IsPathRooted($repositoryRelativePath) -or $repositoryRelativePath -match '(^|[/\\])\.\.([/\\]|$)') {
            throw 'A mapped upstream license source path is not relative and contained.'
        }
        $destinationPath = [System.IO.Path]::GetFullPath((Join-Path $mappedPackageRoot $repositoryRelativePath.Replace('/', '\')))
        if (-not $destinationPath.StartsWith($mappedPackageRoot + [System.IO.Path]::DirectorySeparatorChar, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw 'A mapped upstream license file escaped its package source root.'
        }
        $destinationDirectory = Split-Path -Parent $destinationPath
        New-Item -ItemType Directory -Path $destinationDirectory -Force | Out-Null
        $sourceUri = "https://raw.githubusercontent.com/$($packageSource.source_repository_slug)/$($packageSource.commit)/$repositoryRelativePath"
        Invoke-WebRequest -Uri $sourceUri -OutFile $destinationPath -ErrorAction Stop
        if (-not (Test-Path -LiteralPath $destinationPath -PathType Leaf)) {
            throw 'A pinned upstream Cargo license text was not downloaded.'
        }
        if ((Get-Item -LiteralPath $destinationPath).Length -gt 1MB) {
            throw 'A pinned upstream Cargo license text exceeds its fixed size bound.'
        }
        $observedBlobSha1 = (& git hash-object $destinationPath).Trim()
        if ($LASTEXITCODE -ne 0 -or $observedBlobSha1 -cne [string]$mappedLicenseSource.git_blob_sha1) {
            throw 'A pinned upstream Cargo license text does not match its source commit blob.'
        }
    }
}

$dumpbinCommand = Get-Command dumpbin.exe -ErrorAction SilentlyContinue
$dumpbinPath = if ($dumpbinCommand) { $dumpbinCommand.Source } else { $null }
if (-not $dumpbinPath) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path -LiteralPath $vswhere -PathType Leaf) {
        $visualStudio = (& $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath).Trim()
        if ($LASTEXITCODE -eq 0 -and $visualStudio) {
            $toolRoot = Join-Path $visualStudio 'VC\Tools\MSVC'
            if (Test-Path -LiteralPath $toolRoot -PathType Container) {
                $dumpbinCandidates = @(
                    Get-ChildItem -LiteralPath $toolRoot -Directory |
                        ForEach-Object { Join-Path $_.FullName 'bin\Hostx64\x64\dumpbin.exe' } |
                        Where-Object { Test-Path -LiteralPath $_ -PathType Leaf }
                )
                if ($dumpbinCandidates.Count -gt 0) {
                    $dumpbinPath = $dumpbinCandidates[-1]
                }
            }
        }
    }
}
if (-not $dumpbinPath) {
    throw 'The hosted Visual C++ dumpbin.exe tool was not found.'
}
$dumpbinPath = [System.IO.Path]::GetFullPath($dumpbinPath)
$toolsetPathMatch = [regex]::Match(
    $dumpbinPath,
    '[\\/]VC[\\/]Tools[\\/]MSVC[\\/](?<version>\d+\.\d+\.\d+)[\\/]bin[\\/]Hostx64[\\/]x64[\\/]dumpbin\.exe$',
    [System.Text.RegularExpressions.RegexOptions]::IgnoreCase
)
if (-not $toolsetPathMatch.Success) {
    throw 'The selected dumpbin path does not identify a versioned Visual C++ MSVC toolset.'
}
$msvcToolsetVersion = $toolsetPathMatch.Groups['version'].Value
$peImportPath = Join-Path $previewRoot 'pe-imports.txt'
$peImportOutput = & $dumpbinPath /NOLOGO /IMPORTS $executablePath
if ($LASTEXITCODE -ne 0) {
    throw 'The hosted PE import-table scan failed.'
}
[System.IO.File]::WriteAllText(
    $peImportPath,
    ($peImportOutput -join [System.Environment]::NewLine),
    [System.Text.UTF8Encoding]::new($false)
)

$auditScript = Join-Path $repositoryRoot 'scripts\audit_windows_preview_package.py'
$releaseEvidenceArguments = @()
if (-not [string]::IsNullOrWhiteSpace($ReleaseEvidencePath)) {
    $fullReleaseEvidencePath = [System.IO.Path]::GetFullPath($ReleaseEvidencePath)
    if (-not $fullReleaseEvidencePath.StartsWith($previewRoot + [System.IO.Path]::DirectorySeparatorChar, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw 'Release gate evidence must remain under the owned preview RUNNER_TEMP root.'
    }
    if (-not (Test-Path -LiteralPath $fullReleaseEvidencePath -PathType Leaf)) {
        throw 'The guarded release-gate evidence file is missing.'
    }
    $releaseEvidenceArguments = @('--release-evidence', $fullReleaseEvidencePath)
}
& $PythonExe $auditScript `
    --repo-root $repositoryRoot `
    --runner-temp $runnerTemp `
    --cargo-home $env:CARGO_HOME `
    --metadata $metadataPath `
    --executable $executablePath `
    --rust-license-root $rustStdLicenseRoot `
    --rust-source-commit $rustStdLicenseSourceCommit `
    --rustc-commit-hash $rustcCommitHash `
    --rust-generated-notice-sha256 $rustLibraryCopyrightSourceSha256 `
    --mapped-license-root $mappedCargoLicenseRoot `
    --license-source-config $licenseSourceConfigPath `
    --pe-imports $peImportPath `
    --binary-version-info $binaryVersionPath `
    --source-commit $actualHeadSha `
    --source-tree $treeSha `
    --toolchain-id '1.100.0' `
    --profile 'release' `
    --target 'x86_64-pc-windows-msvc' `
    --rustc-version $rustcVersion `
    --msvc-toolset-version $msvcToolsetVersion `
    @releaseEvidenceArguments
if ($LASTEXITCODE -ne 0) {
    throw 'Windows preview package audit did not establish complete evidence.'
}
