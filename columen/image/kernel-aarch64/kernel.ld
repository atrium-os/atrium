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
  /* What is written, each stack above a page no table maps (A64-12):
   * a stack that runs over faults there and is stopped as such. */
  __columen_writable = .;
  . += 0x1000;
  /* The boot's stack, 128 KiB: how deep the boot goes is measured by
   * columen-frames-aarch64.py on every build and must fit in three
   * quarters of it. */
  . += 0x20000;
  __columen_stack_top = .;
  . += 0x1000;
  /* The fault stack, 8 KiB: the vectors move to it for an exception at
   * EL1, so that a stack that ran over can still be told of. */
  . += 0x2000;
  __columen_fault_stack_top = .;
  /* This core's state: words kept between entries. */
  __columen_core_state = .;
  . += 0x1000;
  /* What the kernel keeps between entries (run.rs, KEPT_BYTES). */
  __columen_kernel_state = .;
  . += 0x20000;
  /* The other cores', one after another (tables.rs, AREA): a guard
   * page, a 16 KiB call stack, a guard page, an 8 KiB fault stack and
   * the core's state page, as the boot core's are. */
  __columen_cores = .;
  . += 0x9000 * 7;
  __columen_cores_end = .;
  __columen_frames = .;
  . += 0x40000;
  __columen_frames_end = .;
  __columen_boot = .;
  . += 0x8000;
  __columen_image_end = .;
  ASSERT(__columen_image_end <= 0xffffffffc0200000, "the image fits in its 2 MiB")
  /DISCARD/ : { *(.comment) *(.note*) *(.eh_frame*) }
}
