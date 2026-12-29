//! The root task's program. On anything but the machine it runs on
//! it is an empty program, so that the crate's library can be tested
//! there.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_root_task::Root;
    use columen_rt::arch::x86_64::stop;
    #[cfg(not(feature = "test-kernel"))]
    use columen_rt::arch::x86_64::stop_saying;
    use columen_rt::root_entry;
    use columen_rt::start::Boot;

    root_entry!(main);

    /// A panic is a fault of the program's own thread, which stops
    /// the machine: nothing runs without the root task.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    #[cfg(not(feature = "test-kernel"))]
    fn main(boot: Boot) -> ! {
        let gate = boot.gate();
        // Which step ended, and by what error, is in the registers the
        // kernel writes down.
        // SAFETY: this is the gate of this boot information.
        let mut root = match unsafe { Root::begin(boot, &gate) } {
            Ok(root) => root,
            Err(e) => stop_saying(1, e.word()),
        };
        let memory = match root.start_memory_manager() {
            Ok(memory) => memory,
            Err(e) => stop_saying(2, e.word()),
        };
        let loader = match root.start_loader(&memory) {
            Ok(loader) => loader,
            Err(e) => stop_saying(4, e.word()),
        };
        let scheduler = match root.start_scheduler() {
            Ok(scheduler) => scheduler,
            Err(e) => stop_saying(5, e.word()),
        };
        let mut supervisor = match root.start_supervisor(&loader, &scheduler) {
            Ok(supervisor) => supervisor,
            Err(e) => stop_saying(6, e.word()),
        };
        stop_saying(3, root.serve(&mut supervisor).word())
    }

    /// What a root task that is built for something else than the
    /// checks does in their place.
    #[cfg(feature = "test-kernel")]
    fn instead<G: columen_rt::Gate>(
        root: &mut Root<'_, columen_root_task::tour::Noted<G>>,
    ) -> Option<Result<(), columen_rt::Error>> {
        if cfg!(feature = "free") {
            return Some(columen_root_task::free::run(root));
        }
        #[cfg(feature = "loads")]
        let does = columen_root_task::loads::run;
        #[cfg(not(feature = "loads"))]
        let does = columen_root_task::measure::run;
        (cfg!(feature = "loads") || cfg!(feature = "measure")).then(|| does(root))
    }

    #[cfg(feature = "test-kernel")]
    fn main(boot: Boot) -> ! {
        use columen_abi::boot::{Function, Object};
        use columen_root_task::tour::{run, Noted};
        use columen_rt::log::Line;

        let info = *boot.info();
        // The kernel gives the first cell at most 96
        // (`columen_kernel::first::MOST_OBJECTS`); one left out here
        // is missed by the second thread, which then does not start.
        let mut objects = [None; 128];
        for (place, object) in objects.iter_mut().zip(info.entries::<Object>()) {
            *place = Some(object);
        }
        let device = info.entries::<Function>().find(|f| f.group.is_some());
        let gate = Noted::over(boot.gate());
        // SAFETY: it makes each trap through the gate of this boot
        // information and only looks at the answer.
        let root = unsafe { Root::begin(boot, &gate) };
        Line::new()
            .text(if root.is_ok() {
                "root begun ok"
            } else {
                "root begun FAILED"
            })
            .say(&gate);
        if let Ok(mut root) = root {
            if let Some(went) = instead(&mut root) {
                if let Err(e) = went {
                    Line::new().text("not run").hex(e.word()).say(&gate);
                }
                root.leave();
                stop()
            }
            let failed = run(&mut root, &objects, device);
            Line::new().text("root failed").hex(failed).say(&gate);
            // The run ends when the first program's thread has left
            // the core for good.
            root.leave();
        }
        stop()
    }
}
