# Build the isolated x86 BYONDAPI worker using Visual Studio 2022, BYOND 516
# public headers and the nlohmann/json single include directory.
param(
    [Parameter(Mandatory)][string]$OutputDir,
    [Parameter(Mandatory)][string]$JsonInclude,
    [string]$ByondInclude = "$([Environment]::GetFolderPath('ProgramFilesX86'))\BYOND\byondapi",
    [switch]$BuildTestExtension
)
$ErrorActionPreference = 'Stop'
$out = (New-Item -ItemType Directory -Force -Path $OutputDir).FullName
if (Test-Path -LiteralPath (Join-Path $out 'dreamdaemon.exe')) {
    throw 'Build the worker in a separate directory, outside the BYOND installation'
}
$json = (Resolve-Path -LiteralPath $JsonInclude).Path
$ByondInclude = (Resolve-Path -LiteralPath $ByondInclude).Path
$header = Get-Content -Raw -LiteralPath (Join-Path $ByondInclude 'byondapi.h')
if (!(Test-Path -LiteralPath "$json\nlohmann\json.hpp")) { throw 'Missing nlohmann/json.hpp' }
if ($env:VSCMD_ARG_TGT_ARCH -ne 'x86') {
    $vswhere = "$([Environment]::GetFolderPath('ProgramFilesX86'))\Microsoft Visual Studio\Installer\vswhere.exe"
    $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (!$vs) { throw 'Visual Studio with C++ x86 build tools is required' }
    & "$vs\Common7\Tools\Launch-VsDevShell.ps1" -Arch x86 -HostArch amd64 -SkipAutomaticLocation
}
if ($env:VSCMD_ARG_TGT_ARCH -ne 'x86') { throw 'Expected the x86 Developer PowerShell environment' }
$build = New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid()))
Push-Location -LiteralPath $build.FullName
try {
    # The worker implements the public API. Keep the installed SDK untouched.
    $header.Replace('__declspec(dllimport)', '__declspec(dllexport)') |
        Set-Content -LiteralPath byondapi.h -Encoding UTF8
    $flags = @('/nologo','/std:c++17','/EHsc','/MT','/O2','/utf-8','/DWIN32','/DNDEBUG','/I.',"/I$json")
    & cl.exe @flags /LD "$PSScriptRoot\api.cpp" /link "/OUT:$out\byondcore.dll" /IMPLIB:byondcore.lib
    if ($LASTEXITCODE) { throw 'Failed to build byondcore.dll' }
    & cl.exe @flags "$PSScriptRoot\main.cpp" /link "/OUT:$out\dmrun-extension-host.exe"
    if ($LASTEXITCODE) { throw 'Failed to build dmrun-extension-host.exe' }
    if ($BuildTestExtension) {
        $testDir = New-Item -ItemType Directory -Force -Path "$out\test-extensions"
        & cl.exe "/I$ByondInclude" @flags /LD "$PSScriptRoot\callback_test.cpp" byondcore.lib /link "/OUT:$($testDir.FullName)\callback_test.dll" /IMPLIB:callback_test.lib
        if ($LASTEXITCODE) { throw 'Failed to build callback_test.dll' }
    }
} finally {
    Pop-Location
    Get-ChildItem -LiteralPath $build.FullName -File | Remove-Item
    Remove-Item -LiteralPath $build.FullName
}
