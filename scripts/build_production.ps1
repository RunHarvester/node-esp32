# Production security profile build. Builds and signs; burns NOTHING, touches no device, and never
# calls espefuse (do not add it here). Run in PowerShell in the shell where the ESP toolchain environment is set
# (the Rust `esp` toolchain, ESP_IDF_TOOLS_INSTALL_DIR=custom:<idf dir> and IDF_TOOLS_PATH=<idf dir>, see docs/ESP32.md).
#
#   $env:RH_SECURE_BOOT_SIGNING_KEY = '<abs path of the key>.pem'   # RSA-3072 PEM, outside the repo
#   $env:CARGO_TARGET_DIR = '<short target dir>'                    # of its own, the path length matters on Windows
#   $env:IDF_TOOLS_PATH = '<idf dir>'                               # the directory ESP_IDF_TOOLS_INSTALL_DIR points at
#   .\build_production.ps1 -Out <output dir>               # or $env:RH_FW_OUT
#
# Output in -Out: bootloader-signed.bin (flash at 0x0), partition-table.bin (0xC000), app-signed.bin (ota_0, 0x20000);
# the unsigned app image is in -Out\intermediate. Any failing native command stops the script with a non-zero exit code.
param([string]$Out = $env:RH_FW_OUT)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true   # PowerShell 7.3+; the explicit checks in Invoke-Native cover older ones

function Invoke-Native {
    $cmd, $rest = $args
    & $cmd @rest
    if ($LASTEXITCODE) { throw "'$cmd $($rest -join ' ')' failed with exit code $LASTEXITCODE" }
}
function Get-Cfg([string]$File, [string]$Name) {
    $m = Select-String -Path $File -Pattern "^CONFIG_$Name=(.*)$" | Select-Object -First 1
    if (-not $m) { throw "CONFIG_$Name is not set in $File" }
    $m.Matches[0].Groups[1].Value.Trim('"')
}

if (-not $Out) { throw 'pass -Out <output dir> or set RH_FW_OUT' }
$app = (Resolve-Path "$PSScriptRoot\..\app").Path
$key = $env:RH_SECURE_BOOT_SIGNING_KEY
if (-not $key -or -not (Test-Path $key)) { throw 'RH_SECURE_BOOT_SIGNING_KEY must be the absolute path of the Secure Boot v2 RSA-3072 PEM key' }
if (-not $env:CARGO_TARGET_DIR) { throw 'CARGO_TARGET_DIR is not set (use a short directory of its own)' }
if (-not $env:IDF_TOOLS_PATH -or -not (Test-Path $env:IDF_TOOLS_PATH)) { throw 'IDF_TOOLS_PATH must be the ESP-IDF tools directory (the one ESP_IDF_TOOLS_INSTALL_DIR=custom:<dir> names)' }
$key = (Resolve-Path $key).Path
$idfVersion = if ($env:ESP_IDF_VERSION) { $env:ESP_IDF_VERSION } else { 'v5.5.5' }   # the version of app/.cargo/config.toml
$idf = "$env:IDF_TOOLS_PATH\esp-idf\$idfVersion"
if (-not (Test-Path $idf)) { throw "ESP-IDF $idfVersion not found under $env:IDF_TOOLS_PATH (build the firmware once first, or set ESP_IDF_VERSION)" }
$pyEnv = Get-ChildItem "$env:IDF_TOOLS_PATH\python_env\idf*_env" -Directory -ErrorAction SilentlyContinue | Sort-Object Name | Select-Object -Last 1
if (-not $pyEnv) { throw "no ESP-IDF Python environment under $env:IDF_TOOLS_PATH\python_env" }
$py = "$($pyEnv.FullName)\Scripts"
New-Item -ItemType Directory -Force $Out, "$Out\intermediate", $env:CARGO_TARGET_DIR | Out-Null
Remove-Item "$Out\bootloader-signed.bin", "$Out\partition-table.bin", "$Out\app-signed.bin", "$Out\intermediate\*" -ErrorAction SilentlyContinue

# The signing key reaches the build as an overlay generated here (sdkconfig has no env expansion); forward slashes, absolute.
$keyOverlay = "$env:CARGO_TARGET_DIR\sdkconfig.signing-key"
Set-Content -Encoding ascii $keyOverlay ('CONFIG_SECURE_BOOT_SIGNING_KEY="{0}"' -f ($key -replace '\\', '/'))
$env:ESP_IDF_SDKCONFIG_DEFAULTS = "$app\sdkconfig.defaults;$app\sdkconfig.board;$app\sdkconfig.production;$keyOverlay"

Push-Location $app
try {
    Invoke-Native cargo build --profile rel
    $rel = "$env:CARGO_TARGET_DIR\xtensa-esp32s3-espidf\rel"

    # Several esp-idf-sys-* dirs may exist (other sdkconfigs share a target dir): only one built with the production
    # profile counts, the newest of those; none means this build did not use the profile.
    $sys = Get-ChildItem "$rel\build\esp-idf-sys-*\out" -Directory | Where-Object {
        (Test-Path "$($_.FullName)\sdkconfig") -and
        (Select-String -Path "$($_.FullName)\sdkconfig" -Pattern '^CONFIG_SECURE_BOOT_V2_ENABLED=y$' -Quiet) -and
        (Select-String -Path "$($_.FullName)\sdkconfig" -Pattern '^CONFIG_SECURE_FLASH_ENCRYPTION_MODE_RELEASE=y$' -Quiet)
    } | Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $sys) { throw "no esp-idf-sys-* build under $rel has Secure Boot v2 and flash encryption (release) in its sdkconfig" }
    $cfg = "$($sys.FullName)\sdkconfig"
    $boot = "$($sys.FullName)\build\bootloader\bootloader.bin"
    if (-not (Test-Path $boot)) { throw "$boot not found" }

    # Secure Boot v2: the bootloader is signed by the IDF build, the app and the partition table are not.
    Copy-Item $boot "$Out\bootloader-signed.bin"
    Invoke-Native "$py\python.exe" "$idf\components\partition_table\gen_esp32part.py" `
        --offset 0xC000 --secure v2 --flash-size 16MB partitions.production.csv "$Out\partition-table.bin"

    # The app image the way the IDF build makes it (components/esptool_py/project_include.cmake): --secure-pad-v2 pads it so
    # that, signed, it ends on a 64 KB MMU page and the signature covers the last mapped page.
    Invoke-Native "$py\esptool.exe" --chip esp32s3 elf2image `
        --flash_mode (Get-Cfg $cfg 'ESPTOOLPY_FLASHMODE') --flash_freq (Get-Cfg $cfg 'ESPTOOLPY_FLASHFREQ') `
        --flash_size (Get-Cfg $cfg 'ESPTOOLPY_FLASHSIZE') --elf-sha256-offset 0xb0 `
        --min-rev-full (Get-Cfg $cfg 'ESP_REV_MIN_FULL') --max-rev-full (Get-Cfg $cfg 'ESP_REV_MAX_FULL') `
        --secure-pad-v2 -o "$Out\intermediate\app-unsigned.bin" "$rel\rh-esp32s3"
    Invoke-Native "$py\espsecure.exe" sign_data --version 2 --keyfile $key --output "$Out\app-signed.bin" "$Out\intermediate\app-unsigned.bin"
    $size = (Get-Item "$Out\app-signed.bin").Length
    # --secure-pad-v2: the signed data ends on a 64 KB boundary and the 4 KB signature sector starts right there.
    if (($size - 0x1000) % 0x10000) { throw ('app-signed.bin is 0x{0:x} bytes: signed data is not a multiple of 0x10000 plus the 4 KB signature sector' -f $size) }

    # Offline checks against the key: nothing is sent to any device.
    Invoke-Native "$py\espsecure.exe" verify_signature --version 2 --keyfile $key "$Out\app-signed.bin"
    Invoke-Native "$py\espsecure.exe" verify_signature --version 2 --keyfile $key "$Out\bootloader-signed.bin"
} finally { Pop-Location }
