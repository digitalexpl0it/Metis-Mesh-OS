INCLUDE "memory_5m.x"
INCLUDE "alias.x"

ENTRY(ESP32Reset)

PROVIDE(__pre_init = DefaultPreInit);
PROVIDE(__zero_bss = default_mem_hook);
PROVIDE(__init_data = default_mem_hook);
PROVIDE(__post_init = default_post_init);

PROVIDE(__level_1_interrupt = handle_interrupts);
PROVIDE(__level_2_interrupt = handle_interrupts);
PROVIDE(__level_3_interrupt = handle_interrupts);

INCLUDE exception.x

SECTIONS {
  .rwdata_dummy (NOLOAD) :
  {
    . = ALIGN(ALIGNOF(.rwtext));
    . = . + MAX(SIZEOF(.rwtext) + SIZEOF(.rwtext.wifi) + RESERVE_ICACHE + VECTORS_SIZE, 32k) - 32k;
    . = ALIGN(4);
    _rwdata_reserved_start = .;
  } > RWDATA
}
INSERT BEFORE .data;

SECTIONS {
  .rodata_dummy (NOLOAD) :
  {
    . = ALIGN(ALIGNOF(.text));
    . = . + SIZEOF(.text);
    . = ALIGN(0x10000) + 0x20;
    _rodata_reserved_start = .;
  } > RODATA
}
INSERT BEFORE .rodata_desc;

INCLUDE "rwtext.x"
INCLUDE "text.x"
INCLUDE "rwdata.x"

SECTIONS {
  .rodata_desc : ALIGN(4)
  {
    _rodata_start = ABSOLUTE(.);
    KEEP(*(.rodata_desc .rodata_desc.*));
  } > RODATA

  .rodata : ALIGN(4)
  {
    . = ALIGN (4);
    *(.rodata .rodata.*)
    *(.srodata .srodata.*)
    . = ALIGN(4);
    _rodata_end = ABSOLUTE(.);
  } > RODATA

  .rodata.wifi : ALIGN(4)
  {
    . = ALIGN(4);
    *( .rodata_wlog_*.* )
    . = ALIGN(4);
  } > RODATA
}

INCLUDE "rtc_fast.x"
INCLUDE "rtc_slow.x"
INCLUDE "stack.x"
INCLUDE "dram2.x"

EXTERN(DefaultHandler);

INCLUDE "device.x"
INCLUDE "hal-defaults.x"
INCLUDE "rom-functions.x"
