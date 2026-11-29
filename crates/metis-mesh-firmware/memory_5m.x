/* ESP32-S3 memory map for MetisMesh OS (16 MB flash, 5 MB ota_0 / ota_1 slots).
 *
 * Mirrors esp-hal 0.23.1's ld/esp32s3/memory.x with irom_seg and drom_seg
 * expanded from the 4 MB default to 5M - 64K - 0x20 (4,992 KB) so the linker
 * can use our 5 MB OTA partitions (0x500000 in partitions.csv) while reserving
 * 64 KB of partition margin for the app header, IRAM (.rwtext), and DRAM (.data).
 *
 * The ESP32-S3 EXTMEM MMU provides 512 x 64 KB pages (32 MB). Even at the full
 * 5 MB window (80 pages) + 8 MB octal PSRAM (128 pages), total usage is 208
 * pages (< 512). main.rs clears leftover bootloader MMU entries above
 * `_rodata_end` before esp-hal maps PSRAM.
 */

ENTRY(ESP32Reset)

/* reserved for ICACHE */
RESERVE_ICACHE = 0x8000;

VECTORS_SIZE = 0x400;

MEMORY
{
  vectors_seg ( RX )     : ORIGIN = 0x40370000 + RESERVE_ICACHE, len = VECTORS_SIZE
  iram_seg ( RX )        : ORIGIN = 0x40370000 + RESERVE_ICACHE + VECTORS_SIZE, len = 328k - VECTORS_SIZE - RESERVE_ICACHE
  dram_seg ( RW )        : ORIGIN = 0x3FC88000 , len = 345856

  /* memory available after the 2nd stage bootloader is finished */
  dram2_seg ( RW )       : ORIGIN = ORIGIN(dram_seg) + LENGTH(dram_seg), len = 0x3fced710 - (ORIGIN(dram_seg) + LENGTH(dram_seg))

  /* External flash (OTA slot = 5 MB in partitions.csv; 64 KB margin for header/IRAM/DRAM). */
  irom_seg ( RX )        : ORIGIN = 0x42000020, len = 5M - 64K - 0x20
  drom_seg ( R )         : ORIGIN = 0x3C000020, len = 5M - 64K - 0x20

  /* RTC fast memory (executable). Persists over deep sleep. Only for core 0 (PRO_CPU) */
  rtc_fast_seg(RWX)      : ORIGIN = 0x600fe000, len = 8k

  /* RTC slow memory (data accessible). Persists over deep sleep. */
  rtc_slow_seg(RW)       : ORIGIN = 0x50000000, len = 8k
}
