/* Columen's arm64 kernel image, first steps: one piece in RAM where
 * the Image header's offset puts it (Vaahana's RAM begins at
 * 0x40000000). Each part starts on a page, so that the boot's tables
 * give each its own rights: the code, the constants, the program EL0
 * runs, the trap page, then the stack and the tables' memory. */
ENTRY(columen_image_start)
SECTIONS {
  . = 0x40080000;
  __columen_code = .;
  .text : { KEEP(*(.text.columen_head)) *(.text*) }
  . = ALIGN(4096);
  __columen_constants = .;
  .rodata : { *(.rodata*) }
  . = ALIGN(4096);
  __columen_user = .;
  .columen_user : { KEEP(*(.columen_user)) }
  . = ALIGN(4096);
  __columen_user_end = .;
  __columen_trap = .;
  .columen_trap : { KEEP(*(.columen_trap)) }
  . = ALIGN(4096);
  __columen_trap_end = .;
  .data : { *(.data*) }
  .bss (NOLOAD) : { *(.bss*) *(COMMON) }
  /* No writable static: the entry zeroes nothing. */
  ASSERT(SIZEOF(.data) == 0 && SIZEOF(.bss) == 0, "the kernel has no writable statics")
  ASSERT(__columen_user_end - __columen_user == 4096, "the program EL0 runs is one page")
  ASSERT(__columen_trap_end - __columen_trap == 4096, "the trap page is one page")
  . = ALIGN(4096);
  __columen_writable = .;
  . += 0x10000;
  __columen_stack_top = .;
  __columen_frames = .;
  . += 0x8000;
  __columen_frames_end = .;
  __columen_image_end = .;
  ASSERT(__columen_image_end <= 0x40200000, "the image fits in the first 2 MiB of RAM")
  /DISCARD/ : { *(.comment) *(.note*) *(.eh_frame*) }
}
