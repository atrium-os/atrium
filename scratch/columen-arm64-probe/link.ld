ENTRY(_start)
SECTIONS {
  . = 0x40080000;
  .text : { KEEP(*(.text.head)) *(.text*) }
  . = ALIGN(4096);
  .rodata : { *(.rodata*) }
  .data : { *(.data*) }
  . = ALIGN(4096);
  .bss (NOLOAD) : { __bss_start = .; *(.bss*) *(COMMON) . = ALIGN(4096); __bss_end = .; }
  . = ALIGN(4096);
  __stack_bottom = .; . += 0x10000; __stack_top = .;
  __end = .;
  /DISCARD/ : { *(.comment) *(.note*) *(.eh_frame*) }
}
