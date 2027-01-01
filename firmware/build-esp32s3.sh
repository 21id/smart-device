#!/usr/bin/env bash
# Release build for the panel. ESP-IDF needs the partition table as an absolute path, which a committed
# sdkconfig file cannot hold: it is written here and added to the documented ESP_IDF_SDKCONFIG_DEFAULTS.
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p target
printf 'CONFIG_PARTITION_TABLE_CUSTOM_FILENAME="%s/partitions.csv"\n' "$PWD" > target/sdkconfig.partitions
ESP_IDF_SDKCONFIG_DEFAULTS="sdkconfig.defaults;target/sdkconfig.partitions" \
  cargo +esp build --locked --release --target xtensa-esp32s3-espidf -Zbuild-std=std,panic_abort

# The application image as it is flashed, against the size of "factory" in partitions.csv.
out=target/xtensa-esp32s3-espidf/release
python=$(ls -d .embuild/espressif/python_env/*/bin/python | head -1)
"$python" -m esptool --chip esp32s3 elf2image --flash_size 16MB -o "$out/smart-terminal.bin" "$out/smart-terminal"
size=$(wc -c < "$out/smart-terminal.bin")
limit=$((0x800000))
echo "application image: $size of $limit bytes ($((size * 100 / limit))%)"
[ "$size" -le "$limit" ]
