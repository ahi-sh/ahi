param(
    [Parameter(Mandatory)][string]$Archive,
    [Parameter(Mandatory)][string]$Version
)

$ErrorActionPreference = 'Stop'
$Archive = (Resolve-Path -LiteralPath $Archive).Path
$Installer = Join-Path $PSScriptRoot '../scripts/install.ps1'
$Root = Join-Path $env:TEMP ('ahi-installer-test-' + [guid]::NewGuid())
$Destination = [IO.Path]::GetFullPath((Join-Path $Root 'user bin'))
$Fixture = Join-Path $Root 'release'
[void][IO.Directory]::CreateDirectory($Fixture)
$ArchiveName = Split-Path $Archive -Leaf
$SumsName = "ahi-$Version-sha256sums.txt"
Copy-Item -LiteralPath $Archive -Destination $Fixture
$Digest = (Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash.ToLowerInvariant()
$SumsPath = Join-Path $Fixture $SumsName
Set-Content -LiteralPath $SumsPath -Value "$Digest  $ArchiveName" -Encoding ascii

$Registry = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
$OriginalUserPath = $Registry.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
$OriginalUserPathKind = if ($null -ne $OriginalUserPath) { $Registry.GetValueKind('Path') }
$Registry.SetValue('Path', '%USERPROFILE%\ahi-test-path', [Microsoft.Win32.RegistryValueKind]::ExpandString)
$OriginalProcessPath = $env:Path
$OriginalInstallDir = $env:AHI_INSTALL_DIR
$OriginalInstallTag = $env:AHI_INSTALL_TAG
$OriginalPromptDisabled = $env:GH_PROMPT_DISABLED
$env:AHI_INSTALL_DIR = $Destination
$env:AHI_INSTALL_TAG = "v$Version"
$RejectAttestation = $false
$RejectAuth = $false

function gh {
    $global:LASTEXITCODE = 0
    switch ($args[0]) {
        'auth' { if ($RejectAuth) { $global:LASTEXITCODE = 1 } }
        'release' {
            $Target = $args[([array]::IndexOf($args, '--dir') + 1)]
            Copy-Item -LiteralPath (Join-Path $Fixture $ArchiveName) -Destination $Target
            Copy-Item -LiteralPath $SumsPath -Destination $Target
        }
        'api' { '1' * 40 }
        'attestation' {
            if ($RejectAttestation) { $global:LASTEXITCODE = 1 }
        }
        default { throw "Unexpected gh arguments: $args" }
    }
}

try {
    # Exercise both invocation patterns shown on the website.
    & ([scriptblock]::Create((Get-Content -Raw -LiteralPath $Installer))) -GhOnly
    if (Test-Path -LiteralPath (Join-Path $Destination 'ahi.exe')) { throw 'GitHub CLI-only mode installed ahi.' }
    $RejectAuth = $true
    $env:GH_PROMPT_DISABLED = '1'
    $Failed = $false
    try { & $Installer } catch {
        $Failed = $true
        if ($_.Exception.Message -notlike '*auth login*') { throw }
    }
    if (-not $Failed -or (Test-Path -LiteralPath (Join-Path $Destination 'ahi.exe'))) { throw 'Installer continued without GitHub authentication.' }
    $RejectAuth = $false
    $env:GH_PROMPT_DISABLED = $OriginalPromptDisabled
    Get-Content -Raw -LiteralPath $Installer | Invoke-Expression
    $Binary = Join-Path $Destination 'ahi.exe'
    if ((& $Binary --version) -cne "ahi $Version") { throw 'Installed version mismatch.' }
    $InstalledDigest = (Get-FileHash -LiteralPath $Binary).Hash
    $ProcessPath = [Environment]::GetEnvironmentVariable('Path', 'Process')
    if (($ProcessPath -split ';') -notcontains $Destination) {
        throw "Process PATH does not contain '$Destination'. First entry: '$(@($ProcessPath -split ';')[0])'."
    }
    if ((Get-Command ahi.exe -CommandType Application).Source -ne $Binary) { throw 'Installed binary is not first on PATH.' }
    & $Installer
    $UserPath = $Registry.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    if ($Registry.GetValueKind('Path') -ne [Microsoft.Win32.RegistryValueKind]::ExpandString -or
        ($UserPath -split ';') -notcontains '%USERPROFILE%\ahi-test-path') { throw 'Expandable PATH entry was not preserved.' }
    if (@($UserPath -split ';' | Where-Object { $_ -eq $Destination }).Count -ne 1) {
        throw 'User PATH should contain the install directory exactly once.'
    }
    foreach ($Failure in @('attestation', 'checksum')) {
        if ($Failure -eq 'attestation') {
            $RejectAttestation = $true
        } else {
            $RejectAttestation = $false
            Set-Content -LiteralPath $SumsPath -Value "$('0' * 64)  $ArchiveName" -Encoding ascii
        }
        $Failed = $false
        try { & $Installer } catch { $Failed = $true }
        if (-not $Failed) { throw "Installer accepted invalid $Failure." }
        if ((Get-FileHash -LiteralPath $Binary).Hash -ne $InstalledDigest) { throw 'Existing binary changed after failed verification.' }
    }
    if (Get-ChildItem -LiteralPath $Destination -Filter '.ahi-install-*') { throw 'Temporary installation directory was not removed.' }

    # Exercise the portable bootstrap with the real pinned archive, but no credentials or interactive login.
    Remove-Item Function:\gh
    $GhDirectories = @(Get-Command gh -All -CommandType Application -ErrorAction SilentlyContinue | ForEach-Object { Split-Path $_.Source -Parent })
    $ProcessPath = [Environment]::GetEnvironmentVariable('Path', 'Process')
    $FilteredPath = (@($ProcessPath -split ';' | Where-Object { $GhDirectories -notcontains $_.TrimEnd('\') }) -join ';')
    [Environment]::SetEnvironmentVariable('Path', $FilteredPath, 'Process')
    if (Get-Command gh -ErrorAction SilentlyContinue) { throw 'GitHub CLI bootstrap fixture still has gh on PATH.' }
    $Bootstrap = Join-Path $Root 'portable gh'
    $env:AHI_INSTALL_DIR = $Bootstrap
    $SavedGhEnvironment = @{}
    foreach ($Name in @('GH_CONFIG_DIR', 'GH_TOKEN', 'GITHUB_TOKEN', 'GH_ENTERPRISE_TOKEN', 'GH_PROMPT_DISABLED', 'GH_HOST')) {
        $SavedGhEnvironment[$Name] = [Environment]::GetEnvironmentVariable($Name, 'Process')
        [Environment]::SetEnvironmentVariable($Name, $null, 'Process')
    }
    $env:GH_CONFIG_DIR = Join-Path $Root 'isolated-gh-config'
    $env:GH_PROMPT_DISABLED = '1'
    try {
        $Failed = $false
        try { & $Installer -GhOnly } catch {
            $Failed = $true
            if ($_.Exception.Message -notlike '*auth login*') { throw }
        }
        if (-not $Failed) { throw 'Credential-free bootstrap unexpectedly completed login.' }
        $PortableGh = Join-Path $Bootstrap 'gh.exe'
        $PrintedGhVersion = @(& $PortableGh --version)
        if ($LASTEXITCODE -ne 0 -or $PrintedGhVersion[0] -notlike 'gh version 2.108.0*') {
            throw 'Portable GitHub CLI version mismatch.'
        }
        if (Test-Path -LiteralPath (Join-Path $Bootstrap 'ahi.exe')) { throw 'Bootstrap installed Ahi before login.' }
        if (Get-ChildItem -LiteralPath $Bootstrap -Filter '.ahi-install-*') { throw 'Bootstrap temporary directory was not removed.' }
    } finally {
        foreach ($Name in $SavedGhEnvironment.Keys) {
            [Environment]::SetEnvironmentVariable($Name, $SavedGhEnvironment[$Name], 'Process')
        }
    }
} finally {
    if ($null -eq $OriginalUserPath) { $Registry.DeleteValue('Path', $false) }
    else { $Registry.SetValue('Path', $OriginalUserPath, $OriginalUserPathKind) }
    $Registry.Dispose()
    $env:Path = $OriginalProcessPath
    $env:AHI_INSTALL_DIR = $OriginalInstallDir
    $env:AHI_INSTALL_TAG = $OriginalInstallTag
    $env:GH_PROMPT_DISABLED = $OriginalPromptDisabled
    Remove-Item -LiteralPath $Root -Recurse -Force
}
