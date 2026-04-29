set shell := ["zsh", "-eu", "-o", "pipefail", "-c"]

bin := "heater-control"
chip := "esp32c6"
target := "riscv32imac-unknown-none-elf"
partition_table := "build/ptable/xiao-esp32c6-ota-kvstore.csv"

#

profile := "release"
build_dir := "target/" + target + "/" + profile
elf := build_dir + "/" + bin
map := build_dir + "/" + bin + ".map"

#

artifacts_dir := "target/just"
image := artifacts_dir + "/" + bin + ".bin"
ota_image := artifacts_dir + "/" + bin + "-ota.bin"
partition_dump_bin := artifacts_dir + "/chip-partition-table.bin"
partition_dump_csv := artifacts_dir + "/chip-partition-table.csv"

default:
    @just --list

partitions:
    @mkdir -p {{ artifacts_dir }}
    @espflash read-flash --chip {{ chip }} --non-interactive 0x8000 0x1000 {{ partition_dump_bin }}
    @echo "Saved binary partition table dump to {{ partition_dump_bin }}"
    @echo
    @echo "Partition table (tabular):"
    @espflash partition-table {{ partition_dump_bin }}
    @echo
    @espflash partition-table --to-csv --output {{ partition_dump_csv }} {{ partition_dump_bin }}
    @echo "Partition table (CSV):"
    @cat {{ partition_dump_csv }}

ota-reset:
    @echo "Erasing OTA selector partition so the bootloader falls back to ota_0"
    @espflash erase-parts --chip {{ chip }} --non-interactive --partition-table {{ partition_table }} ota

app-size:
    @mkdir -p {{ artifacts_dir }}
    @cargo build --release
    @espflash save-image --chip {{ chip }} --merge --skip-padding --format esp-idf --partition-table {{ partition_table }} {{ elf }} {{ image }}
    @echo
    @echo "Saved merged image to {{ image }}"
    @stat -f '%z %N' {{ elf }} {{ image }}

ota-image:
    @mkdir -p {{ artifacts_dir }}
    @cargo build --release
    @espflash save-image --chip {{ chip }} --format esp-idf --partition-table {{ partition_table }} {{ elf }} {{ ota_image }}
    @echo
    @echo "Saved OTA app image to {{ ota_image }}"
    @stat -f '%z %N' {{ elf }} {{ ota_image }}

memory-usage:
    @mkdir -p {{ artifacts_dir }}
    @cargo rustc --release -- -C link-arg=-Map={{ map }}
    @espflash save-image --chip {{ chip }} --merge --skip-padding --format esp-idf --partition-table {{ partition_table }} {{ elf }} {{ image }}
    @LC_ALL=C LANG=C perl scripts/report-memory-usage.pl {{ map }} {{ elf }} {{ image }}
