& {
    $ErrorActionPreference = 'Stop'
    $Repo = 'ahi-sh/ahi'
    $Architecture = $env:PROCESSOR_ARCHITEW6432
    if (-not $Architecture) { $Architecture = $env:PROCESSOR_ARCHITECTURE }
    if ($Architecture -ne 'AMD64') {
        throw 'No prebuilt archive for this platform. Use cargo install ahi --locked.'
    }
    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
        throw 'GitHub CLI (gh) is required to verify release provenance. Extract its portable ZIP from https://github.com/cli/cli/releases into a user-writable directory, add it to PATH, and run gh auth login.'
    }
    if (-not (Get-Command tar.exe -ErrorAction SilentlyContinue)) {
        throw 'Windows tar.exe is required to extract the release archive.'
    }

    $Tag = $env:AHI_INSTALL_TAG
    if (-not $Tag) {
        $Tag = & gh release view --repo $Repo --json tagName --jq .tagName
        if ($LASTEXITCODE -ne 0) { throw 'Cannot resolve the latest release.' }
    }
    if ($Tag -cnotmatch '^v[0-9]+\.[0-9]+\.[0-9]+$') { throw 'Expected a stable vMAJOR.MINOR.PATCH tag.' }
    $Version = $Tag.Substring(1)
    $Archive = "ahi-$Version-windows-x86_64.tar.gz"
    $Sums = "ahi-$Version-sha256sums.txt"
    $Destination = $env:AHI_INSTALL_DIR
    if (-not $Destination) { $Destination = Join-Path $env:LOCALAPPDATA 'ahi\bin' }
    $Destination = [IO.Path]::GetFullPath($Destination)
    [void][IO.Directory]::CreateDirectory($Destination)
    $Binary = Join-Path $Destination 'ahi.exe'
    $Existing = Get-Item -LiteralPath $Binary -Force -ErrorAction SilentlyContinue
    if ($Existing -and ($Existing.PSIsContainer -or ($Existing.Attributes -band [IO.FileAttributes]::ReparsePoint))) {
        throw "Refusing to replace directory or reparse point: $Binary"
    }
    $Work = Join-Path $Destination ('.ahi-install-' + [guid]::NewGuid())
    [void][IO.Directory]::CreateDirectory($Work)
    try {
        & gh release download $Tag --repo $Repo --pattern $Archive --pattern $Sums --dir $Work
        if ($LASTEXITCODE -ne 0) { throw 'Release download failed.' }
        $Commit = & gh api "repos/$Repo/commits/$Tag" --jq .sha
        if ($LASTEXITCODE -ne 0 -or $Commit -cnotmatch '^[0-9a-f]{40}$') { throw 'Cannot resolve release commit.' }
        foreach ($File in @($Sums, $Archive)) {
            & gh attestation verify (Join-Path $Work $File) --repo $Repo --source-ref "refs/tags/$Tag" --source-digest $Commit `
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
    } finally {
        Remove-Item -LiteralPath $Work -Recurse -Force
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
    Write-Host "Installed ahi $Version at $Binary. Use ahi update for subsequent releases."
    Write-Host 'Open a new terminal if the current shell cannot find ahi.'
}
