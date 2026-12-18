param([switch]$GhOnly)

& {
    $ErrorActionPreference = 'Stop'
    $PSNativeCommandUseErrorActionPreference = $false
    $Repo = 'ahi-sh/ahi'
    $Architecture = $env:PROCESSOR_ARCHITEW6432
    if (-not $Architecture) { $Architecture = $env:PROCESSOR_ARCHITECTURE }
    if ($Architecture -ne 'AMD64') {
        throw 'No prebuilt archive for this platform. Use cargo install ahi --locked.'
    }
    $Destination = $env:AHI_INSTALL_DIR
    if (-not $Destination) { $Destination = Join-Path $env:LOCALAPPDATA 'ahi\bin' }
    $Destination = [IO.Path]::GetFullPath($Destination)
    [void][IO.Directory]::CreateDirectory($Destination)
    $Binary = Join-Path $Destination 'ahi.exe'
    $Existing = Get-Item -LiteralPath $Binary -Force -ErrorAction SilentlyContinue
    if (-not $GhOnly -and $Existing -and ($Existing.PSIsContainer -or ($Existing.Attributes -band [IO.FileAttributes]::ReparsePoint))) {
        throw "Refusing to replace directory or reparse point: $Binary"
    }
    $Work = Join-Path $Destination ('.ahi-install-' + [guid]::NewGuid())
    [void][IO.Directory]::CreateDirectory($Work)
    try {
        $Gh = 'gh'
        if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
            $Gh = Join-Path $Destination 'gh.exe'
            if (-not [IO.File]::Exists($Gh)) {
                if (Test-Path -LiteralPath $Gh) { throw "Refusing to replace existing GitHub CLI: $Gh" }
                $GhVersion = '2.108.0'
                $GhArchiveName = "gh_${GhVersion}_windows_amd64.zip"
                $GhArchive = Join-Path $Work $GhArchiveName
                Write-Host "Downloading portable GitHub CLI $GhVersion for Windows."
                Invoke-WebRequest -UseBasicParsing -Uri "https://github.com/cli/cli/releases/download/v$GhVersion/$GhArchiveName" -OutFile $GhArchive
                $GhDigest = (Get-FileHash -LiteralPath $GhArchive -Algorithm SHA256).Hash.ToLowerInvariant()
                if ($GhDigest -cne 'fbf16c540c4c167fd0b55da15e52cd62ee47a36bdb54e3092583699eff301ef7') {
                    throw 'Portable GitHub CLI archive checksum mismatch.'
                }
                $GhStage = Join-Path $Work 'github-cli'
                Expand-Archive -LiteralPath $GhArchive -DestinationPath $GhStage
                $GhCandidate = Join-Path $GhStage 'bin\gh.exe'
                & $GhCandidate --version
                if ($LASTEXITCODE -ne 0) { throw 'Portable GitHub CLI could not run.' }
                [IO.File]::Move($GhCandidate, $Gh)
                Write-Host "Installed GitHub CLI at $Gh."
            }
        }
        # Windows PowerShell treats redirected native stderr as an error record.
        try {
            $ErrorActionPreference = 'Continue'
            & $Gh auth status --hostname github.com *> $null
            $Authenticated = $LASTEXITCODE -eq 0
        } finally {
            $ErrorActionPreference = 'Stop'
        }
        if (-not $Authenticated) {
            if ([Console]::IsInputRedirected -or $env:GH_PROMPT_DISABLED -eq '1') {
                throw "Run & '$($Gh.Replace("'", "''"))' auth login --hostname github.com, then rerun the installer."
            }
            Write-Host 'Sign in to GitHub to verify Ahi release provenance.'
            & $Gh auth login --hostname github.com --web
            if ($LASTEXITCODE -ne 0) {
                throw "Run & '$($Gh.Replace("'", "''"))' auth login --hostname github.com, then rerun the installer."
            }
        }
        if (-not $GhOnly) {
            if (-not (Get-Command tar.exe -ErrorAction SilentlyContinue)) {
                throw 'Windows tar.exe is required to extract the release archive.'
            }
            $Tag = $env:AHI_INSTALL_TAG
            if (-not $Tag) {
                $Tag = & $Gh release view --repo $Repo --json tagName --jq .tagName
                if ($LASTEXITCODE -ne 0) { throw 'Cannot resolve the latest release.' }
            }
            if ($Tag -cnotmatch '^v[0-9]+\.[0-9]+\.[0-9]+$') { throw 'Expected a stable vMAJOR.MINOR.PATCH tag.' }
            $Version = $Tag.Substring(1)
            $Archive = "ahi-$Version-windows-x86_64.tar.gz"
            $Sums = "ahi-$Version-sha256sums.txt"
            & $Gh release download $Tag --repo $Repo --pattern $Archive --pattern $Sums --dir $Work
            if ($LASTEXITCODE -ne 0) { throw 'Release download failed.' }
            $Commit = & $Gh api "repos/$Repo/commits/$Tag" --jq .sha
            if ($LASTEXITCODE -ne 0 -or $Commit -cnotmatch '^[0-9a-f]{40}$') { throw 'Cannot resolve release commit.' }
            foreach ($File in @($Sums, $Archive)) {
                & $Gh attestation verify (Join-Path $Work $File) --repo $Repo --source-ref "refs/tags/$Tag" --source-digest $Commit `
                    --signer-workflow "$Repo/.github/workflows/release_binary_assets.yml" --predicate-type 'https://slsa.dev/provenance/v1'
                if ($LASTEXITCODE -ne 0) { throw "Attestation verification failed for $File." }
            }
            $ArchivePath = Join-Path $Work $Archive
            $Actual = (Get-FileHash -LiteralPath $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
            $EscapedArchive = [regex]::Escape($Archive)
            $ChecksumLines = @(Get-Content -LiteralPath (Join-Path $Work $Sums) | Where-Object { $_ -cmatch "^[0-9a-f]{64}  $EscapedArchive$" })
            if ($ChecksumLines.Count -ne 1 -or $ChecksumLines[0] -cne "$Actual  $Archive") {
                throw 'Archive checksum or manifest contents differ.'
            }
            $Members = @(& tar.exe -tzf $ArchivePath)
            if ($LASTEXITCODE -ne 0 -or $Members.Count -ne 1 -or $Members[0] -cne 'ahi.exe') {
                throw 'Expected one archive member: ahi.exe.'
            }
            & tar.exe -xzf $ArchivePath -C $Work
            if ($LASTEXITCODE -ne 0) { throw 'Archive extraction failed.' }
            $Candidate = Join-Path $Work 'ahi.exe'
            $CandidateItem = Get-Item -LiteralPath $Candidate -Force
            if ($CandidateItem.PSIsContainer -or ($CandidateItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                throw 'Expected a regular executable.'
            }
            $PrintedVersion = & $Candidate --version
            if ($LASTEXITCODE -ne 0 -or $PrintedVersion -cne "ahi $Version") { throw 'Binary version mismatch.' }
            if ([IO.File]::Exists($Binary)) {
                [IO.File]::Replace($Candidate, $Binary, (Join-Path $Work 'previous.exe'))
            } else {
                [IO.File]::Move($Candidate, $Binary)
            }
        }
    } finally {
        Remove-Item -LiteralPath $Work -Recurse -Force
    }

    if ($GhOnly -and $Gh -eq 'gh') {
        Write-Host 'GitHub CLI is ready.'
        return
    }

    # Preserve expandable entries in the current account's PATH.
    $Registry = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    $PathChanged = $false
    try {
        $UserPath = $Registry.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $ExpandedPath = [Environment]::ExpandEnvironmentVariables($UserPath)
        if (($ExpandedPath -split ';') -notcontains $Destination) {
            $Kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
            if ($Registry.GetValueNames() -contains 'Path') { $Kind = $Registry.GetValueKind('Path') }
            $NewPath = (@($Destination, $UserPath) | Where-Object { $_ }) -join ';'
            $Registry.SetValue('Path', $NewPath, $Kind)
            $PathChanged = $true
        }
    } finally {
        $Registry.Dispose()
    }
    if ($PathChanged) {
        # Notify running Windows shells that user environment settings changed.
        try {
            if (-not ('AhiInstaller.EnvironmentNotification' -as [type])) {
                Add-Type -Namespace AhiInstaller -Name EnvironmentNotification -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
public static extern System.IntPtr SendMessageTimeout(System.IntPtr window, uint message, System.IntPtr wParam,
    string lParam, uint flags, uint timeout, out System.IntPtr result);
'@
            }
            $NotificationResult = [IntPtr]::Zero
            [void][AhiInstaller.EnvironmentNotification]::SendMessageTimeout([IntPtr]0xffff, 0x001a, [IntPtr]::Zero,
                'Environment', 2, 1000, [ref]$NotificationResult)
        } catch {
            Write-Warning 'User PATH was saved. Sign out and back in if new terminals do not inherit it.'
        }
    }
    $ProcessPath = [Environment]::GetEnvironmentVariable('Path', 'Process')
    if (($ProcessPath -split ';') -notcontains $Destination) {
        [Environment]::SetEnvironmentVariable('Path', (@($Destination, $ProcessPath) -join ';'), 'Process')
    }
    if ($GhOnly) {
        Write-Host 'GitHub CLI is ready.'
    } else {
        Write-Host "Installed ahi $Version at $Binary. Use ahi update for subsequent releases."
    }
    Write-Host 'Open a new terminal if the current shell cannot find the installed command.'
}
