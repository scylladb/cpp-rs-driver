<#
.SYNOPSIS
Build configured Windows targets with the OpenSSL installation selected by CMake.
.DESCRIPTION
Run with pwsh -NoProfile -File cmake/Build-Windows.ps1 -BuildDirectory build
-Configuration Release [-Targets 'target-one;target-two']. Targets is a semicolon
separated list so -File transports it as one argument, including paths with spaces.
The caller's execution policy must permit this repository script; no policy
changes or bypass are performed. OpenSSL variables are restored after the build.
-ListIntegrationTests lists tests only after a successful build. The validated
OpenSSL pair is exported under openssl-pkgconfig/<configuration>/ for consumers.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $BuildDirectory,
    [Parameter(Mandatory)][string] $Configuration,
    [string] $Targets = '',
    [switch] $ListIntegrationTests
)
$ErrorActionPreference = 'Stop'
$cache = @{}
Get-Content -LiteralPath (Join-Path $BuildDirectory 'CMakeCache.txt') | ForEach-Object {
    if ($_ -match '^([^#/:][^:]*):[^=]+=(.*)$') { $cache[$Matches[1]] = $Matches[2] }
}
if (-not $cache.ContainsKey('SCYLLA_OPENSSL_ENABLED')) {
    throw 'Missing effective OpenSSL setting; configure the build again'
}
function Test-Enabled([string] $Value) {
    return $Value -match '^(1|ON|YES|TRUE|Y)$'
}
function Invoke-Build([string[]] $BuildTargets) {
    $buildArguments = @('--build', $BuildDirectory, '--config', $Configuration)
    if ($BuildTargets.Count) { $buildArguments += @('--target') + $BuildTargets }
    & cmake @buildArguments
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
function Find-Library([string] $Key, [string] $Pattern) {
    $suffixes = if ($Configuration -eq 'Debug') { @('_DEBUG', '_RELEASE') } else { @('_RELEASE', '_DEBUG') }
    $finderKey = if ($Key -eq 'OPENSSL_SSL_LIBRARY') { 'SSL_EAY' } else { 'LIB_EAY' }
    if (-not (Test-Enabled $cache['SCYLLA_OPENSSL_EXTERNAL_PROJECT'])) {
        # SelectLibraryConfigurations uses the other variant if only one exists.
        # A configured path that exists in the cache but not on disk remains an error.
        foreach ($suffix in $suffixes) {
            foreach ($candidate in @("$Key$suffix", "$finderKey$suffix")) {
                if ($cache[$candidate] -and $cache[$candidate] -notmatch '-NOTFOUND$') {
                    return $cache[$candidate]
                }
            }
        }
        foreach ($candidate in @($Key, $finderKey)) {
            if ($cache[$candidate] -and $cache[$candidate] -notmatch '-NOTFOUND$') {
                return $cache[$candidate]
            }
        }
    }
    # CMake or the external producer can publish a selected aggregate pair.
    $libraries = @($cache['OPENSSL_LIBRARIES'] -split ';' | Where-Object {
        [IO.Path]::GetFileName($_) -match $Pattern
    })
    if (-not $libraries.Count -and (Test-Enabled $cache['SCYLLA_OPENSSL_EXTERNAL_PROJECT'])) {
        $libraries = @(Get-ChildItem -LiteralPath $root -Recurse -File | Where-Object {
            $_.Name -match $Pattern
        } | ForEach-Object { $_.FullName })
    }
    if ($libraries.Count -ne 1) { throw "Expected one library for $Key, found $($libraries.Count)" }
    return $libraries[0]
}
$environmentNames = @('OPENSSL_DIR', 'OPENSSL_INCLUDE_DIR', 'OPENSSL_LIB_DIR', 'OPENSSL_LIBS')
$savedEnvironment = @{}
foreach ($name in $environmentNames) {
    $savedEnvironment[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}
try {
    # Clear inherited handoff values so disabled SSL and another build directory
    # cannot accidentally reuse a previous build's dependency selection.
    foreach ($name in $environmentNames) { Remove-Item "Env:$name" -ErrorAction SilentlyContinue }
    if (Test-Enabled $cache['SCYLLA_OPENSSL_ENABLED']) {
        if (Test-Enabled $cache['SCYLLA_OPENSSL_EXTERNAL_PROJECT']) {
            if (-not $cache['SCYLLA_OPENSSL_EXTERNAL_TARGET']) { throw 'Missing external OpenSSL target' }
            Invoke-Build @($cache['SCYLLA_OPENSSL_EXTERNAL_TARGET'])
        }
        $include = $cache['OPENSSL_INCLUDE_DIR']
        if (-not $include -or $include -match '-NOTFOUND$' -or
            -not (Test-Path -LiteralPath (Join-Path $include 'openssl/ssl.h') -PathType Leaf)) {
            throw 'CMake did not select a valid OpenSSL include directory'
        }
        $root = Split-Path $include -Parent
        $ssl = Find-Library 'OPENSSL_SSL_LIBRARY' '^(libssl|ssleay32).*\.lib$'
        $crypto = Find-Library 'OPENSSL_CRYPTO_LIBRARY' '^(libcrypto|libeay32).*\.lib$'
        foreach ($library in @($ssl, $crypto)) {
            if (-not (Test-Path -LiteralPath $library -PathType Leaf)) { throw "Missing OpenSSL library: $library" }
        }
        $libDirectory = Split-Path $ssl -Parent
        if ($libDirectory -ne (Split-Path $crypto -Parent)) { throw 'OpenSSL libraries must share a directory' }
        $env:OPENSSL_DIR = $root
        $env:OPENSSL_INCLUDE_DIR = $include
        $env:OPENSSL_LIB_DIR = $libDirectory
        $env:OPENSSL_LIBS = [string]::Join(':', @(
            [IO.Path]::GetFileNameWithoutExtension($ssl),
            [IO.Path]::GetFileNameWithoutExtension($crypto)))
        # Windows OpenSSL installers can omit .pc files. Export the exact
        # validated dependency pair for installed-package consumer checks.
        $metadataDirectory = Join-Path $BuildDirectory "openssl-pkgconfig/$Configuration"
        New-Item -ItemType Directory -Path $metadataDirectory -Force | Out-Null
        $version = if ($cache['SCYLLA_OPENSSL_VERSION']) { $cache['SCYLLA_OPENSSL_VERSION'] } else { '0' }
        $metadataLibDirectory = $libDirectory.Replace('\', '/')
        $metadataInclude = $include.Replace('\', '/')
        @"
Name: OpenSSL
Description: OpenSSL selected by the driver build
Version: $version
Libs: -L"$metadataLibDirectory" -l$([IO.Path]::GetFileNameWithoutExtension($ssl)) -l$([IO.Path]::GetFileNameWithoutExtension($crypto)) -lcrypt32 -lws2_32 -ladvapi32 -luser32
Cflags: -I"$metadataInclude"
"@ | Set-Content -LiteralPath (Join-Path $metadataDirectory 'openssl.pc')
    }
    $targetList = @()
    if ($Targets) {
        $targetList = @($Targets -split ';')
        if ($targetList -contains '') { throw 'Targets must contain nonempty semicolon-separated names' }
    }
    Invoke-Build $targetList
    if ($ListIntegrationTests) {
        $testExecutable = Join-Path $BuildDirectory "$Configuration/cassandra-integration-tests.exe"
        & $testExecutable --gtest_list_tests | Out-Null
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
} finally {
    foreach ($name in $environmentNames) {
        if ($null -eq $savedEnvironment[$name]) {
            Remove-Item "Env:$name" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($name, $savedEnvironment[$name], 'Process')
        }
    }
}
