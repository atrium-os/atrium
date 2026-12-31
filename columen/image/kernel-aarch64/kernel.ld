/* Columen's arm64 kernel image: linked in the upper half, at
 * columen_hal::aarch64::tables::KERNEL plus the Image header's offset,
 * and loaded anywhere in RAM at that offset into a 2 MiB block. Each
 * part starts on a page, so that the kernel's tables give each its own
 * rights: the code, the constants, the program EL0 runs, the trap page,
 * then the stack, the tables' memory and the boot's eight pages. */
ENTRY(columen_image_start)
SECTIONS {
  . = 0xffffffffc0080000;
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
  /* The stack: 256 KiB. 64 KiB were too few once the kernel proper
   * booted (2026-12-31): it ran down into the read-only pages below. */
  __columen_writable = .;
  . += 0x40000;
  __columen_stack_top = .;
  __columen_frames = .;
  . += 0x40000;
  __columen_frames_end = .;
  __columen_boot = .;
  . += 0x8000;
  __columen_image_end = .;
  ASSERT(__columen_image_end <= 0xffffffffc0200000, "the image fits in its 2 MiB")
  /DISCARD/ : { *(.comment) *(.note*) *(.eh_frame*) }
}
