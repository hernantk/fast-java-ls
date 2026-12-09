# Builds fast-java-ls (server jar + native launcher) and installs it in
# %LOCALAPPDATA%\fast-java-ls\bin. With -Native it builds the Rust server instead
# (fast-java-ls-native.exe, no JVM), installed beside the other one.
# With -RegisterOpenIDEA it also writes the OpenIDEA override
# %APPDATA%\ai.l0ng.openidea\languages\java.toml for the server it built
# (restart OpenIDEA afterwards).
#
#   powershell -ExecutionPolicy Bypass -File install.ps1 [-Native] [-RegisterOpenIDEA] [-JavaHome <JDK 21+>]
param(
    [switch]$Native,
    [switch]$RegisterOpenIDEA,
    [string]$JavaHome = $env:FJLS_JAVA_HOME
)
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$bin = Join-Path $env:LOCALAPPDATA 'fast-java-ls\bin'
# a short target folder: the MSVC linker fails on long paths
$target = Join-Path $env:TEMP 'fjls-cargo'
$env:CARGO_TARGET_DIR = $target

function Register-OpenIDEA([string]$exe) {
    $langs = Join-Path $env:APPDATA 'ai.l0ng.openidea\languages'
    New-Item -ItemType Directory -Force $langs | Out-Null
    $toml = (Get-Content -Raw -Encoding UTF8 (Join-Path $here 'openidea\java.toml')).Replace('@FJLS_EXE@', $exe)
    [IO.File]::WriteAllText((Join-Path $langs 'java.toml'), $toml, (New-Object Text.UTF8Encoding $false))
    Write-Host "registered $exe in $langs\java.toml: restart OpenIDEA"
}

if ($Native) {
    cargo build --release --manifest-path (Join-Path $here 'native\Cargo.toml')
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    New-Item -ItemType Directory -Force $bin | Out-Null
    Copy-Item (Join-Path $target 'release\fast-java-ls-native.exe') $bin -Force
    $exe = Join-Path $bin 'fast-java-ls-native.exe'
    & $exe --version
    Write-Host "installed: $exe"
    if ($RegisterOpenIDEA) { Register-OpenIDEA $exe }
    return
}

if (-not $JavaHome) {
    $runtimes = Join-Path $env:LOCALAPPDATA 'ai.l0ng.openidea\language-server-runtimes'
    $JavaHome = Get-ChildItem $runtimes -Directory -ErrorAction SilentlyContinue |
        Where-Object { Test-Path (Join-Path $_.FullName 'bin\javac.exe') } |
        Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty FullName
}
if (-not $JavaHome) { $JavaHome = $env:JAVA_HOME }
$javac = Join-Path $JavaHome 'bin\javac.exe'
$jar = Join-Path $JavaHome 'bin\jar.exe'
if (-not (Test-Path $javac)) { throw "No JDK found: pass -JavaHome <JDK 21+>" }

# 1. server jar
$srv = Join-Path $here 'server'
$classes = Join-Path $srv 'build\classes'
if (Test-Path $classes) { Remove-Item -Recurse -Force $classes }
$sources = Get-ChildItem (Join-Path $srv 'src\fjls') -Filter *.java | ForEach-Object FullName
$exports = 'api', 'code', 'util' | ForEach-Object { "--add-exports=jdk.compiler/com.sun.tools.javac.$_=ALL-UNNAMED" }
& $javac -source 21 -target 21 @exports -encoding UTF-8 -nowarn -d $classes @sources
if ($LASTEXITCODE -ne 0) { throw 'javac failed' }
$jarFile = Join-Path $srv 'build\fast-java-ls.jar'
$manifest = Join-Path $srv 'build\MANIFEST.MF'
# Add-Exports here instead of on the java command line keeps CDS's archived module graph usable.
[IO.File]::WriteAllText($manifest, "Main-Class: fjls.Main`r`nAdd-Exports: jdk.compiler/com.sun.tools.javac.api jdk.compiler/com.sun.tools.javac.code jdk.compiler/com.sun.tools.javac.util`r`n")
& $jar --create --file $jarFile --manifest $manifest -C $classes .
if ($LASTEXITCODE -ne 0) { throw 'jar failed' }

# 2. launcher
cargo build --release --manifest-path (Join-Path $here 'launcher\Cargo.toml')
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

# 3. install
New-Item -ItemType Directory -Force $bin | Out-Null
Copy-Item (Join-Path $target 'release\fast-java-ls.exe') $bin -Force
Copy-Item $jarFile $bin -Force
$exe = Join-Path $bin 'fast-java-ls.exe'
& $exe --launcher-info
Write-Host "installed: $exe"

# 4. OpenIDEA
if ($RegisterOpenIDEA) { Register-OpenIDEA $exe }
