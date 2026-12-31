//! The store's program: it reads and writes the Tessera volume on one disk,
//! by the disk driver's leave, and serves the files on it on its clients'
//! time.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_files::blocks::{Blocks, Held};
    use columen_files::program::{serve, Medium, CLIENTS};
    use columen_files::service::Client;
    use columen_rt::arch::own::stop;
    use columen_rt::cell_entry;
    use columen_rt::rows::Rows;
    use columen_rt::start::Started;
    use columen_tessera::commit::Desk;
    use columen_tessera::packs::{MOST_BLOB, MOST_MANIFEST};
    use columen_tessera::pens::{Draft, Pen};
    use columen_tessera::volume::{Node, Slot, Tessera, MANIFESTS};

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears
    /// of: it starts the next one.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// How many clients may write at once.
    const WRITERS: usize = 4;

    static HELD: Rows<Held, 64> = Rows::new();
    static CONTENT: Rows<u8, MOST_BLOB> = Rows::new();
    static LISTS: Rows<u8, { MANIFESTS * MOST_MANIFEST }> = Rows::new();
    static OPEN: Rows<Client<Node, Draft>, CLIENTS> = Rows::new();
    // Neither fits on the stack: they are made where they stay. If a
    // compiler ever did otherwise, this program would end at its first
    // step, at each boot.
    static DESK: Rows<Desk, 1> = Rows::new();
    static PENS: Rows<Pen, WRITERS> = Rows::new();

    fn main(started: Started) -> ! {
        if let Some(clients) = OPEN.take(Client::NONE) {
            let _ = serve(&started, clients, volume);
        }
        // It is not to come to an end: that is a fault of its too.
        stop()
    }

    fn volume(medium: Medium<'_>) -> Option<Tessera<'static, Medium<'_>>> {
        let mut lists = LISTS.take(0)?.chunks_exact_mut(MOST_MANIFEST);
        let mut slot = || lists.next().map(Slot::new);
        let manifests = [slot()?, slot()?, slot()?];
        let content = Slot::new(CONTENT.take(0)?);
        let blocks = Blocks::new(medium, HELD.take(Held::NONE)?);
        let desk = DESK.take_each(|| Desk::NONE)?.first_mut()?;
        let pens = PENS.take_each(|| Pen::NONE)?;
        let volume = Tessera::new(blocks, manifests, content);
        Some(volume.with_desk(desk, pens))
    }
}
