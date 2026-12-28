//! Where a core stops running a thread: here and nowhere else.
//!
//! The words of a core's block that name its thread are cleared by
//! `clear_run`, which is private to this module, and the module holds
//! one caller of it. So every place that stops a thread goes through
//! [`Kernel::stand_down`] and gets its count (review findings C-B-6,
//! C-B-7).

use super::{Hardware, Run};
use crate::kernel::Kernel;
use crate::layout::core_block as cb;
use crate::mem::{Fault, Mem, Phys};

impl<M: Mem> Kernel<M> {
    fn clear_run(&mut self, block: Phys) -> Result<(), Fault> {
        self.set_pair(block, cb::RUN_THREAD, None)?;
        self.set_pair(block, cb::RUN_SPACE, None)?;
        self.set_pair(block, cb::RUN_ROOT, None)?;
        self.set_pair(block, cb::RUN_SCHED, None)
    }

    /// The core stops running the thread it runs. The thread goes
    /// to where it belongs (its queue, or nowhere). A core that
    /// has a record of its own open counts here and counts for
    /// nothing from then on: it would count only when its call is
    /// over, and the rest of that call is no thread's time, while the
    /// SchedContext may be another thread's on another core by then.
    pub(crate) fn stand_down<H: Hardware>(
        &mut self,
        core: u32,
        hw: &mut H,
        ran: Run,
    ) -> Result<(), Fault> {
        let block = self.block(core)?;
        self.clear_run(block)?;
        hw.load_root(&self.mem, core, None);
        // Before the thread leaves the core: if this ends its
        // budget, `left_core` finds it out of time and puts it in no
        // queue. (`charge` also takes a thread out of time out of
        // its queue, `out_of_time`: each alone would do here, and
        // neither is to go because the other is there.)
        let ended = if self.has_record(block)? {
            self.count_out(core, block)?
        } else {
            None
        };
        self.left_core(ran.thread)?;
        match ended {
            Some(on) => self.turn_ended(on),
            None => Ok(()),
        }
    }
}
