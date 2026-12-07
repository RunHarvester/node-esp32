# ESP32-C3 build: 4 MB flash, no PSRAM. Listed last, after sdkconfig.defaults and sdkconfig.board:
#   $env:ESP_IDF_SDKCONFIG_DEFAULTS = "$PWD\sdkconfig.defaults;$PWD\sdkconfig.board;$PWD\sdkconfig.c3"
# Everything the defaults say about PSRAM and the 240 MHz of the S3 names symbols the C3 does not have and is ignored.
# The image is 2.26 MiB and two OTA slots would need 4.6 MiB: with 4 MB flash there is one app slot (partitions.c3.csv),
# so there is no rollback to wait for. A C3 module with 8 MB or more can use two slots and the defaults as they are.
CONFIG_ESPTOOLPY_FLASHSIZE_4MB=y
# CONFIG_ESPTOOLPY_FLASHSIZE_16MB is not set
# CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE is not set
