$ErrorActionPreference = 'Stop'

if ($env:EXPECTED_REPOSITORY -cne 'Herzchens/LassoInk') { throw 'Official repository guard failed.' }
if ($env:EXPECTED_REF_TYPE -cne 'tag' -or $env:GITHUB_EVENT_NAME -cne 'push') { throw 'A pushed signed tag is required.' }
$tagName = $env:EXPECTED_REF_NAME
if ($tagName -cnotmatch '^lassoink-windows-preview-v\d+\.\d+\.\d+(-[A-Za-z0-9.-]+)?$') { throw 'Preview tag name is outside the approved narrow pattern.' }
if ($env:RUNNER_ENVIRONMENT -cne 'github-hosted' -or $env:RUNNER_OS -cne 'Windows' -or $env:RUNNER_ARCH -cne 'X64') { throw 'GitHub-hosted Windows x64 is required.' }

$headers = @{
    Authorization = "Bearer $env:GITHUB_TOKEN"
    Accept = 'application/vnd.github+json'
    'X-GitHub-Api-Version' = '2022-11-28'
}
function Get-GitHubJson([string]$Path) {
    return (Invoke-RestMethod -Method Get -Uri "https://api.github.com/$Path" -Headers $headers)
}
function Get-WorkflowJobs([string]$RunId) {
    return (Get-GitHubJson "repos/$env:EXPECTED_REPOSITORY/actions/runs/$RunId/jobs?per_page=100")
}
function Assert-SuccessfulJobs($JobsDocument, [string[]]$RequiredNames, [string]$RunLabel) {
    $jobs = @($JobsDocument.jobs)
    foreach ($requiredName in $RequiredNames) {
        $matches = @($jobs | Where-Object { $_.name -ceq $requiredName })
        if ($matches.Count -ne 1 -or $matches[0].status -cne 'completed' -or $matches[0].conclusion -cne 'success') {
            throw "$RunLabel lacks one successful exact-head job: $requiredName"
        }
    }
}

$tagRef = Get-GitHubJson "repos/$env:EXPECTED_REPOSITORY/git/ref/tags/$tagName"
if ($tagRef.object.type -cne 'tag') { throw 'A lightweight tag is not accepted; an annotated signed tag is required.' }
$tagObjectSha = [string]$tagRef.object.sha
if ($tagObjectSha -notmatch '^[0-9a-f]{40}$') { throw 'The annotated tag object SHA is invalid.' }
$tagObject = Get-GitHubJson "repos/$env:EXPECTED_REPOSITORY/git/tags/$tagObjectSha"
if ($tagObject.tag -cne $tagName -or $tagObject.object.type -cne 'commit') { throw 'The annotated tag must directly target one commit.' }
if ($tagObject.verification.verified -ne $true -or $tagObject.verification.reason -cne 'valid') { throw 'GitHub did not verify the annotated tag signature.' }
if ($tagObject.tagger.name -cne 'Itztli Herzchen' -or $tagObject.tagger.email -cne '166841132+Herzchens@users.noreply.github.com') { throw 'The tagger does not match the approved owner identity.' }
$targetSha = [string]$tagObject.object.sha
if ($targetSha -notmatch '^[0-9a-f]{40}$') { throw 'The tag target commit SHA is invalid.' }

$mainRef = Get-GitHubJson "repos/$env:EXPECTED_REPOSITORY/git/ref/heads/main"
if ($mainRef.object.sha -cne $targetSha) { throw 'The signed preview tag must target the current main commit exactly.' }
$previewPullRequests = @(Get-GitHubJson "repos/$env:EXPECTED_REPOSITORY/pulls?state=closed&head=Herzchens%3Afeat%2Fwindows-preview-package&base=main&per_page=100")
$mergedPullRequests = @($previewPullRequests | Where-Object {
    $_.state -ceq 'closed' -and
    $_.merged_at -and
    $_.base.ref -ceq 'main' -and
    $_.merge_commit_sha -and
    $_.head.repo.full_name -ceq $env:EXPECTED_REPOSITORY
})
if ($mergedPullRequests.Count -ne 1) { throw 'Exactly one merged same-repository preview-package PR is required.' }
$mergedPullRequest = $mergedPullRequests[0]
$prHeadSha = [string]$mergedPullRequest.head.sha
$prMergeSha = [string]$mergedPullRequest.merge_commit_sha
if ($prHeadSha -notmatch '^[0-9a-f]{40}$') { throw 'The merged PR head SHA is invalid.' }
if ($prMergeSha -notmatch '^[0-9a-f]{40}$') { throw 'The merged PR commit SHA is invalid.' }
if ($prHeadSha -cne $prMergeSha -or $prMergeSha -cne $targetSha) { throw 'The signed tag, preview-package PR head/merge commit, and current main must be the exact same commit.' }

$workflowPath = '.github/workflows/windows-ci.yml'
$prRunsDocument = Get-GitHubJson "repos/$env:EXPECTED_REPOSITORY/actions/runs?head_sha=$prHeadSha&per_page=100"
$prRuns = @($prRunsDocument.workflow_runs | Where-Object {
    $_.event -ceq 'pull_request' -and
    $_.head_sha -ceq $prHeadSha -and
    $_.path -like "$workflowPath*" -and
    $_.head_branch -ceq $mergedPullRequest.head.ref
})
if ($prRuns.Count -eq 0) { throw 'No exact-head Windows CI run was found for the merged PR.' }
$prRun = $prRuns | Sort-Object { [DateTimeOffset]::Parse($_.created_at) } -Descending | Select-Object -First 1
if ($prRun.status -cne 'completed' -or $prRun.conclusion -cne 'success') { throw 'The latest exact-head PR Windows CI run is not green.' }
$requiredPrJobs = @(
    'Verify M5/M6 benchmark harness and default tests on Windows x64',
    'Guarded Windows and provider subprocess tests',
    'Test stdlib Raster worker protocol helpers',
    'Guarded SenOCR CPU compatibility and M4 Raster worker E2E',
    'Production DOCX/PDF export and renderer verification',
    'Hosted synthetic project storage capacity and recovery proof',
    'Verify production HTML file URL preview in Edge',
    'Build and audit experimental Windows preview package'
)
$prJobsDocument = Get-WorkflowJobs -RunId ([string]$prRun.id)
Assert-SuccessfulJobs -JobsDocument $prJobsDocument -RequiredNames $requiredPrJobs -RunLabel 'Merged preview-package PR Windows CI'

$mainRunsDocument = Get-GitHubJson "repos/$env:EXPECTED_REPOSITORY/actions/runs?head_sha=$targetSha&per_page=100"
$mainRuns = @($mainRunsDocument.workflow_runs | Where-Object {
    $_.event -ceq 'push' -and
    $_.head_sha -ceq $targetSha -and
    $_.head_branch -ceq 'main' -and
    $_.path -like "$workflowPath*"
})
if ($mainRuns.Count -eq 0) { throw 'No exact-main Windows CI push run was found for the tag target.' }
$mainRun = $mainRuns | Sort-Object { [DateTimeOffset]::Parse($_.created_at) } -Descending | Select-Object -First 1
if ($mainRun.status -cne 'completed' -or $mainRun.conclusion -cne 'success') { throw 'The latest exact-main Windows CI push run is not green.' }
$requiredMainJobs = @(
    'Verify M5/M6 benchmark harness and default tests on Windows x64',
    'Guarded Windows and provider subprocess tests',
    'Test stdlib Raster worker protocol helpers'
)
$mainJobsDocument = Get-WorkflowJobs -RunId ([string]$mainRun.id)
Assert-SuccessfulJobs -JobsDocument $mainJobsDocument -RequiredNames $requiredMainJobs -RunLabel 'Exact-main Windows CI'

$outputLines = @(
    "tag_name=$tagName",
    "tag_object_sha=$tagObjectSha",
    "tagger_name=$($tagObject.tagger.name)",
    "tagger_email=$($tagObject.tagger.email)",
    "target_sha=$targetSha",
    "pr_number=$($mergedPullRequest.number)",
    "pr_merge_sha=$prMergeSha",
    "pr_head_sha=$prHeadSha",
    "pr_run_id=$($prRun.id)",
    "main_run_id=$($mainRun.id)"
)
[System.IO.File]::AppendAllText($env:GITHUB_OUTPUT, (($outputLines -join [System.Environment]::NewLine) + [System.Environment]::NewLine), [System.Text.UTF8Encoding]::new($false))
