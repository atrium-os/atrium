//! The program for a FAT or exFAT volume on one disk or partition, which it
//! reads and writes by the disk driver's leave: it serves the files on it on its
//! clients' time.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_fat::desk::{Desk, Draft};
    use columen_fat::volume::{Fat, Node, LETTERS, PIECE};
    use columen_files::blocks::{Blocks, Held};
    use columen_files::program::{serve, Medium, CLIENTS};
    use columen_files::service::Client;
    use columen_rt::arch::own::stop;
    use columen_rt::cell_entry;
    use columen_rt::rows::Rows;
    use columen_rt::start::Started;

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears
    /// of: it starts the next one.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    static HELD: Rows<Held, 64> = Rows::new();
    static CASE: Rows<u16, LETTERS> = Rows::new();
    static CONTENT: Rows<u8, PIECE> = Rows::new();
    static DESK: Rows<Desk, 1> = Rows::new();
    static OPEN: Rows<Client<Node, Draft>, CLIENTS> = Rows::new();

    fn main(started: Started) -> ! {
        if let Some(clients) = OPEN.take(Client::NONE) {
            let _ = serve(&started, clients, volume);
        }
        // It is not to come to an end: that is a fault of its too.
        stop()
    }

    fn volume(medium: Medium<'_>) -> Option<Fat<'static, Medium<'_>>> {
        let blocks = Blocks::new(medium, HELD.take(Held::NONE)?);
        let desk = DESK.take_each(|| Desk::NONE)?.first_mut()?;
        let volume = Fat::new(blocks, CASE.take(0)?, CONTENT.take(0)?);
        Some(volume.with_desk(desk))
    }
}
