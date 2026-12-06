# SACE installer for Windows: irm https://sace.sh/install.ps1 | iex
# Flags: --bin-dir <dir> (-BinDir), --dry-run (-DryRun), --version <tag>, --base-url <url>, --no-modify-path
# Env:   SACE_BIN_DIR, SACE_HOME, SACE_VERSION, SACE_RELEASE_BASE_URL, SACE_NO_MODIFY_PATH, SACE_DRY_RUN
[CmdletBinding(PositionalBinding = $false)]
param(
    [string]$BinDir = "", [switch]$DryRun, [string]$Version = "", [string]$BaseUrl = "",
    [switch]$NoModifyPath, [switch]$Help,
    [Parameter(ValueFromRemainingArguments = $true)][string[]]$ExtraArgs = @()
)
$ErrorActionPreference = "Stop"
$Repo = "sace-dev/sace"
$CoreBins = @("sace.exe", "sgp.exe", "sace-server.exe", "sace-hammer.exe")
$ReqBins = @("sace.exe", "sace-server.exe")
function Write-Info([string]$Msg) { Write-Host "sace-installer: $Msg" }
function Get-TargetTriple {
    $a = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    if ($a -eq "X64") { return "x86_64-pc-windows-msvc" }
    throw "Unsupported Windows architecture: $a (supported: X64)"
}
function Invoke-Download([string]$Url, [string]$Dest) {
    if ($Url.StartsWith("file://", [System.StringComparison]::OrdinalIgnoreCase)) {
        $p = ([System.Uri]::new($Url)).LocalPath
        if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { throw "Local release asset not found: $p" }
        Copy-Item -LiteralPath $p -Destination $Dest -Force; return
    }
    if (-not $Url.StartsWith("https://", [System.StringComparison]::OrdinalIgnoreCase) -and
        $Url -notmatch '^http://(127\.0\.0\.1|localhost|\[::1\]):[0-9]+(/|$)') { throw "Refusing insecure URL: $Url" }
    Invoke-WebRequest -Uri $Url -OutFile $Dest -UseBasicParsing
}
function Get-SweepTargets([string]$Dir) {
    if (-not (Test-Path -LiteralPath $Dir -PathType Container)) { return ,@() }
    $out = [System.Collections.Generic.List[string]]::new()
    foreach ($f in (Get-ChildItem -LiteralPath $Dir -File -Force -ErrorAction SilentlyContinue)) {
        $n = $f.Name
        if ($n -like "*.sace.db*" -or $n -like "*.db" -or $n -like "*.db.*" -or $n -like "*.sqlite" -or $n -like "*.sqlite.*" -or $n -ieq ".sace-install.json") { continue }
        if ($n -ieq "sace-mcp" -or $n -ieq "sace-mcp.exe" -or $n -like "sace*.new" -or $n -like "sace*.old" -or $n -like "sace*.bak" -or $n -like "sgp*.new" -or $n -like "sgp*.old" -or $n -like "sgp*.bak") { $out.Add($n) }
    }
    return ,($out | Sort-Object -Unique)
}
function Get-ExtractDirs([string]$Root) {
    $dirs = [System.Collections.Generic.List[string]]::new(); $dirs.Add($Root)
    foreach ($s in (Get-ChildItem -LiteralPath $Root -Directory -Force -ErrorAction SilentlyContinue)) { if ($s -and $s.FullName -and (($s.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -eq 0)) { $dirs.Add($s.FullName) } }
    return ,$dirs.ToArray()
}
function Find-ArchiveBin([string]$Root, [string]$Name) {
    foreach ($d in (Get-ExtractDirs $Root)) {
        $p = Join-Path $d $Name
        if ((Test-Path -LiteralPath $p -PathType Leaf) -and (((Get-Item -LiteralPath $p -Force).Attributes -band [System.IO.FileAttributes]::ReparsePoint) -eq 0)) { return $p }
    }
    return $null
}
function Add-ToUserPath([string]$Dir, [bool]$Skip) {
    if ($Skip) { return }
    $cur = [Environment]::GetEnvironmentVariable("Path", "User")
    $entries = if ([string]::IsNullOrWhiteSpace($cur)) { @() } else { @($cur -split ";" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }) }
    $norm = $Dir.TrimEnd("\")
    if (-not ($entries | Where-Object { $_.TrimEnd("\").Equals($norm, [System.StringComparison]::OrdinalIgnoreCase) })) {
        [Environment]::SetEnvironmentVariable("Path", (($entries + $Dir) -join ";"), "User"); Write-Info "added $Dir to User PATH"
    }
    if (-not (($env:Path -split ";") -contains $Dir)) { $env:Path = "$Dir;$env:Path" }
}
$optBinDir = $BinDir; $optDryRun = $DryRun.IsPresent -or ($env:SACE_DRY_RUN -eq "1")
$optVer = $Version; $optBase = $BaseUrl; $optNoPath = $NoModifyPath.IsPresent -or ($env:SACE_NO_MODIFY_PATH -eq "1"); $optHelp = $Help.IsPresent
for ($i = 0; $i -lt $ExtraArgs.Count; $i++) {
    $a = $ExtraArgs[$i]
    if ($a -eq "--bin-dir") { if ($i + 1 -ge $ExtraArgs.Count) { throw "--bin-dir requires a value" }; $optBinDir = $ExtraArgs[++$i] }
    elseif ($a.StartsWith("--bin-dir=")) { $optBinDir = $a.Substring(10) }
    elseif ($a -eq "--dry-run") { $optDryRun = $true }
    elseif ($a -eq "--version") { if ($i + 1 -ge $ExtraArgs.Count) { throw "--version requires a value" }; $optVer = $ExtraArgs[++$i] }
    elseif ($a.StartsWith("--version=")) { $optVer = $a.Substring(10) }
    elseif ($a -eq "--base-url") { if ($i + 1 -ge $ExtraArgs.Count) { throw "--base-url requires a value" }; $optBase = $ExtraArgs[++$i] }
    elseif ($a.StartsWith("--base-url=")) { $optBase = $a.Substring(11) }
    elseif ($a -eq "--no-modify-path") { $optNoPath = $true }
    elseif ($a -eq "-h" -or $a -eq "--help") { $optHelp = $true }
    else { throw "Unknown argument: $a" }
}
if ($optHelp) { Write-Host "Usage: sace-installer.ps1 [--bin-dir <dir>] [--dry-run] [--version <tag>] [--base-url <url>] [--no-modify-path]"; return }
if (-not ([Net.ServicePointManager]::SecurityProtocol -band [Net.SecurityProtocolType]::Tls12)) { [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12 }
$target = Get-TargetTriple
if ([string]::IsNullOrWhiteSpace($optBinDir)) {
    $optBinDir = if (-not [string]::IsNullOrWhiteSpace($env:SACE_BIN_DIR)) { $env:SACE_BIN_DIR } else { Join-Path (if (-not [string]::IsNullOrWhiteSpace($env:SACE_HOME)) { $env:SACE_HOME } else { Join-Path $HOME ".sace" }) "bin" }
}
$fullBinDir = [System.IO.Path]::GetFullPath($optBinDir); $root = [System.IO.Path]::GetPathRoot($fullBinDir); $targetBinDir = $fullBinDir.TrimEnd('\', '/')
if ([string]::IsNullOrWhiteSpace($targetBinDir) -or $targetBinDir.Equals($root.TrimEnd('\', '/'), [System.StringComparison]::OrdinalIgnoreCase)) { throw "Refusing unsafe --bin-dir: $optBinDir" }
$verTag = if (-not [string]::IsNullOrWhiteSpace($optVer)) { $optVer } else { $env:SACE_VERSION }
$baseUrl = if (-not [string]::IsNullOrWhiteSpace($optBase)) { $optBase.TrimEnd("/") }
elseif (-not [string]::IsNullOrWhiteSpace($env:SACE_RELEASE_BASE_URL)) { $env:SACE_RELEASE_BASE_URL.TrimEnd("/") }
elseif (-not [string]::IsNullOrWhiteSpace($verTag)) { "https://github.com/$Repo/releases/download/$(if ($verTag.StartsWith('v')){$verTag}else{"v$verTag"})" }
else { "https://github.com/$Repo/releases/latest/download" }
$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("sace-installer-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
$stagedList = [System.Collections.Generic.List[string]]::new()
try {
    $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"; Write-Info "fetching release manifest for $target..."; Invoke-Download "$baseUrl/SHA256SUMS.txt" $sumsPath
    $suffix = "-$target.zip"; $expectedSha = $null; $archiveName = $null
    foreach ($raw in (Get-Content -Path $sumsPath)) {
        if ($raw.Trim() -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            $candidateSha = $Matches[1].ToLowerInvariant(); $f = [System.IO.Path]::GetFileName($Matches[2].Trim())
            if ($f.StartsWith("sace-") -and $f.EndsWith($suffix)) {
                if ($f -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]*$' -or $f.Contains("..")) { throw "Unsafe archive name: $f" }
                $expectedSha = $candidateSha; $archiveName = $f; break
            }
        }
    }
    if (-not $archiveName) { throw "No release archive for '$target' in $baseUrl/SHA256SUMS.txt" }
    $archivePath = Join-Path $tmpDir $archiveName; Write-Info "downloading $archiveName..."; Invoke-Download "$baseUrl/$archiveName" $archivePath
    $actualSha = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualSha -ne $expectedSha) { throw "SHA-256 verification failed for ${archiveName}: expected $expectedSha, got $actualSha" }
    Write-Info "SHA-256 verified ($expectedSha)"
    $extractDir = Join-Path $tmpDir "extract"; New-Item -ItemType Directory -Path $extractDir -Force | Out-Null
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $destBase = [System.IO.Path]::GetFullPath($extractDir).TrimEnd('\', '/'); $destRoot = $destBase + [System.IO.Path]::DirectorySeparatorChar
    $zip = [System.IO.Compression.ZipFile]::OpenRead($archivePath)
    try {
        if ($zip.Entries.Count -eq 0) { throw "Release archive is empty: $archiveName" }
        foreach ($e in $zip.Entries) { $entryName = $e.FullName; if ([string]::IsNullOrEmpty($entryName) -or $entryName.StartsWith("/") -or $entryName.StartsWith("\") -or [System.IO.Path]::IsPathRooted($entryName)) { throw "Unsafe path in archive: $entryName" }; $res = [System.IO.Path]::GetFullPath((Join-Path $extractDir $entryName)); if (-not $res.StartsWith($destRoot, [System.StringComparison]::OrdinalIgnoreCase) -and -not $res.Equals($destBase, [System.StringComparison]::OrdinalIgnoreCase)) { throw "Unsafe path in archive: $entryName" } }
    } finally { $zip.Dispose() }
    Expand-Archive -LiteralPath $archivePath -DestinationPath $extractDir -Force
    foreach ($req in $ReqBins) { if ($null -eq (Find-ArchiveBin $extractDir $req)) { throw "Required binary '$req' missing from $archiveName" } }
    $bins = [System.Collections.Generic.List[string]]::new()
    foreach ($c in $CoreBins) { if ($null -ne (Find-ArchiveBin $extractDir $c)) { $bins.Add($c) } }
    $adapters = @(Get-ExtractDirs $extractDir | ForEach-Object { Get-ChildItem -LiteralPath $_ -Filter "sace-adapter-*.exe" -File -Force -ErrorAction SilentlyContinue } | Where-Object { $null -ne $_ -and ($_.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -eq 0 -and $_.Name -match '^[A-Za-z0-9][A-Za-z0-9._-]*$' } | Select-Object -ExpandProperty Name | Sort-Object -Unique)
    foreach ($ad in $adapters) { if (-not $bins.Contains($ad)) { $bins.Add($ad) } }
    $ver = $archiveName.Substring(5); if ($ver.EndsWith($suffix)) { $ver = $ver.Substring(0, $ver.Length - $suffix.Length) }
    if ($optDryRun) {
        Write-Info "[dry-run] target bin dir: $targetBinDir"; Write-Info "[dry-run] version: $ver ($archiveName)"
        foreach ($b in $bins) { Write-Info "[dry-run] would install: $(Join-Path $targetBinDir $b)" }
        foreach ($s in (Get-SweepTargets $targetBinDir)) { Write-Info "[dry-run] would remove retired/leftover file: $(Join-Path $targetBinDir $s)" }
        Write-Info "[dry-run] would write manifest: $(Join-Path $targetBinDir '.sace-install.json')"; Write-Info "[dry-run] no files were modified"; return
    }
    New-Item -ItemType Directory -Path $targetBinDir -Force | Out-Null
    foreach ($b in $bins) { $st = Join-Path $targetBinDir "$b.$PID.new"; Copy-Item -LiteralPath (Find-ArchiveBin $extractDir $b) -Destination $st -Force; $stagedList.Add($st) }
    foreach ($b in $bins) {
        $dst = Join-Path $targetBinDir $b; $st = Join-Path $targetBinDir "$b.$PID.new"; $bak = Join-Path $targetBinDir "$b.$PID.old"
        if (Test-Path -LiteralPath $dst) { Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue; Move-Item -LiteralPath $dst -Destination $bak -Force }
        try { Move-Item -LiteralPath $st -Destination $dst -Force } catch { if ((Test-Path -LiteralPath $bak) -and -not (Test-Path -LiteralPath $dst)) { Move-Item -LiteralPath $bak -Destination $dst -Force -ErrorAction SilentlyContinue }; throw }
        Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue
    }
    $cleaned = [System.Collections.Generic.List[string]]::new()
    foreach ($s in (Get-SweepTargets $targetBinDir)) { $sp = Join-Path $targetBinDir $s; Remove-Item -LiteralPath $sp -Force -ErrorAction SilentlyContinue; if (-not (Test-Path -LiteralPath $sp)) { $cleaned.Add($s); Write-Info "removed retired/leftover file: $s" } }
    $manifest = ([ordered]@{ schema_version = 1; version = $ver; target = $target; archive = $archiveName; sha256 = $expectedSha; bin_dir = $targetBinDir; installed_at = [DateTime]::UtcNow.ToString("yyyy-MM-ddTHH:mm:ssZ"); binaries = @($bins.ToArray()); cleaned = @($cleaned.ToArray()) } | ConvertTo-Json -Depth 4) + "`n"
    $mStaged = Join-Path $targetBinDir ".sace-install.json.$PID.new"; $stagedList.Add($mStaged)
    [System.IO.File]::WriteAllText($mStaged, $manifest, [System.Text.UTF8Encoding]::new($false))
    Move-Item -LiteralPath $mStaged -Destination (Join-Path $targetBinDir ".sace-install.json") -Force
    Add-ToUserPath $targetBinDir $optNoPath
    Write-Info "installed $($bins.Count) binaries into $targetBinDir (swept $($cleaned.Count) retired/leftover files)"; Write-Host "`nNext steps:`n  sace up`n  sace doctor"
} finally {
    foreach ($st in $stagedList) { if (Test-Path -LiteralPath $st) { Remove-Item -LiteralPath $st -Force -ErrorAction SilentlyContinue } }
    if (Test-Path -LiteralPath $tmpDir) { Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue }
}
