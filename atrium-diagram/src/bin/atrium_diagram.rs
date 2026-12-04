//! `atrium-diagram` desktop binary (`docs/spec/officina-diagram.md` §3, §7).
//!
//! Uses `atrium-sheets`'s modern Scrinium Save As flow (`Filter::save` +
//! `ToParent::Published` + `ToChild::Commit` + `atrium-open::Channel`),
//! Prelum printing (`pergola::print::Printing` with live `Step::Relayout`),
//! jailed `officina-convert pictures` decoding, and persona-overlay autosave
//! & crash recovery (never `/var/db` or `/tmp`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use atrium_diagram::app::{Cmd, DiagramApp, Ui, PICKER_SLOT};
use atrium_diagram::doc::{self, Doc};
use atrium_diagram::files::{self, format_of, is_import_only, is_template, stem_of, Format, Loading};
use atrium_diagram::print::{self, PrintConfig};
use limen::picker::{Filter, Kind, ToChild, ToParent};
use limen::proto::ParentEvent;
use officina_convert::launch::ConvertError;
use pergola::embed::Embeds;
use pergola::print::{Outcome, Paper, Printing, Step};
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const MAX_FILE: u64 = 512 << 20;
const MAX_PICTURE: u64 = 16 << 20;
const SYNC_EVERY: Duration = Duration::from_secs(2);

enum Target {
    /// Modern Scrinium commit grant obtained via `atrium-open` or `ToParent::Published`.
    Picked { commit: [u8; 16], format: Format },
    /// Development CLI file path.
    Path { path: PathBuf, format: Format },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Asking {
    Open,
    SaveAs(Format),
    SaveDiffMarkdown,
    Commit,
    LoadStencil,
    InsertPicture,
    ImportShapeDataCsv,
    CompareDiagram,
}

/// Persona-local autosave root (never `/var/db` or `/tmp`).
fn state_root() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/state")))?;
    Some(base.join("atrium-diagram/autosave"))
}

fn new_autosave_dir(root: &Path) -> PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    root.join(format!("{}-{n}", std::process::id()))
}

fn read_all(f: &mut File, max: u64) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    f.seek(SeekFrom::Start(0))?;
    f.take(max + 1).read_to_end(&mut data)?;
    if data.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {} MiB limit", max >> 20),
        ));
    }
    Ok(data)
}

fn save_name(name: &str, format: Format) -> String {
    let ext = match format {
        Format::Native | Format::Vsd | Format::Vdx | Format::Other => "odiagram",
        Format::Stencil => "ostencil",
        Format::Vsdx => "vsdx",
        Format::Vssx => "vssx",
        Format::Vstx => "vstx",
        Format::Vsdm => "vsdm",
        Format::Vssm => "vssm",
        Format::Vstm => "vstm",
        Format::Odg => "odg",
        Format::Drawio => "drawio",
        Format::Excalidraw => "excalidraw",
        Format::Mermaid => "mmd",
        Format::Dot => "dot",
        Format::PlantUml => "puml",
        Format::D2 => "d2",
        Format::Svg => "svg",
        Format::Pdf => "pdf",
        Format::Png | Format::PngHighDpi => "png",
        Format::Csv => "csv",
        Format::Json => "json",
    };
    format!("{}.{ext}", stem_of(name))
}

fn stage_save(
    doc: &Doc,
    format: Format,
    fonts: &dyn officina_text::layout::Fonts,
) -> io::Result<(std::os::fd::OwnedFd, u64)> {
    let bytes = files::encode(doc, format, fonts)?;
    let filename = save_name(&doc.name, format);
    let snapshot = limen::fdpass::sealed_file(&filename, &bytes)?;
    let file = File::from(snapshot);
    let size = file.metadata()?.len();
    Ok((file.into(), size))
}

enum Locked {
    File {
        name: String,
        data: Vec<u8>,
        target: Option<Target>,
        read_only: bool,
    },
    Recovery {
        dir: PathBuf,
        name: String,
    },
}

struct Run {
    diagram: DiagramApp,
    target: Option<Target>,
    locked: Option<Locked>,
    loading: Option<(Loading, String, Option<Target>, bool)>,
    root: Option<PathBuf>,
}

impl Run {
    fn set_status(&self, s: impl Into<String>) {
        self.diagram.doc.borrow_mut().status = s.into();
        self.diagram.changed();
    }

    fn show(&mut self, mut d: Doc, mut target: Option<Target>) {
        if is_template(&d.name) || is_import_only(&d.name) {
            target = None;
        }
        if d.autosave().is_none() {
            if let Some(ref root) = self.root {
                if let Err(e) = d.autosave_to(&new_autosave_dir(root)) {
                    d.status = format!("{} Autosave unavailable: {e}.", d.status)
                        .trim()
                        .to_string();
                }
            }
        }
        let mut old = self.diagram.replace(d);
        self.target = target;
        if old.dirty {
            if let Some(a) = old.autosave() {
                let _ = a.sync();
            }
        } else {
            let _ = old.close();
        }
    }

    fn open_bytes(
        &mut self,
        name: String,
        data: Vec<u8>,
        target: Option<Target>,
        read_only: bool,
        password: Option<&str>,
    ) {
        match Loading::start(&name, data, password) {
            Ok(l) => {
                self.set_status(format!("Opening “{name}”…"));
                self.loading = Some((l, name, target, read_only));
            }
            Err(e) => self.set_status(format!("Couldn't start opening “{name}”: {e}")),
        }
    }

    fn finish_load(
        &mut self,
        res: Result<Doc, ConvertError>,
        data: Vec<u8>,
        name: String,
        target: Option<Target>,
        read_only: bool,
    ) {
        match res {
            Ok(mut d) => {
                let is_tmpl = is_template(&name);
                let import_only = is_import_only(&name);
                if read_only && !is_tmpl {
                    d.status = format!(
                        "{} Opened read-only: Save chooses a new file.",
                        d.status
                    )
                    .trim()
                    .to_string();
                } else if import_only && !is_tmpl {
                    d.status = format!(
                        "{} Import-only format: Save chooses a new file.",
                        d.status
                    )
                    .trim()
                    .to_string();
                }
                self.show(
                    d,
                    if read_only || is_tmpl || import_only {
                        None
                    } else {
                        target
                    },
                );
            }
            Err(e @ (ConvertError::NeedsPassword | ConvertError::WrongPassword)) => {
                let again = e == ConvertError::WrongPassword;
                let prompt = if again {
                    format!("Wrong password for “{name}”. Try again:")
                } else {
                    format!("“{name}” is protected. Password:")
                };
                self.diagram.ask_password(&prompt, false);
                self.locked = Some(Locked::File {
                    name,
                    data,
                    target,
                    read_only,
                });
            }
            Err(ConvertError::Failed(msg)) => self.set_status(msg),
        }
    }

    fn save_to_path(&mut self, path: &Path, format: Format) -> bool {
        let bytes = {
            let d = self.diagram.doc.borrow();
            files::encode(&d, format, self.diagram.fonts())
        };
        match bytes.and_then(|b| {
            let mut f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)?;
            f.write_all(&b)?;
            f.sync_all()
        }) {
            Ok(()) => {
                let mut d = self.diagram.doc.borrow_mut();
                let _ = d.saved();
                d.status = format!("Saved “{}”.", d.name);
                drop(d);
                self.diagram.changed();
                true
            }
            Err(e) => {
                self.set_status(format!("Couldn't save: {e}."));
                false
            }
        }
    }

    fn published(&mut self, name: String, commit: [u8; 16], format: Format, edits: u64) {
        let mut d = self.diagram.doc.borrow_mut();
        if matches!(
            format,
            Format::Native | Format::Vsdx | Format::Odg | Format::Drawio | Format::Excalidraw
        ) {
            d.name = name.clone();
            if d.edits == edits {
                let _ = d.saved();
            }
            d.status = format!("Saved as “{name}”.");
            self.target = Some(Target::Picked { commit, format });
        } else {
            d.status = format!("Exported “{name}”.");
        }
        drop(d);
        self.diagram.changed();
    }

    fn recover_locked(&mut self, dir: PathBuf, name: String, password: Option<&str>) {
        match password.map(|pw| doc::recover_with(&dir, Some(pw))) {
            Some(Ok((mut d, rec))) => {
                d.status = format!(
                    "Restored “{name}” ({} changes since last save).",
                    rec.actions
                );
                self.show(d, None);
            }
            Some(Err(e)) if e.kind() != io::ErrorKind::PermissionDenied => {
                self.set_status(format!("Couldn't restore “{name}”: {e}"));
            }
            attempt => {
                let again = attempt.is_some();
                let prompt = if again {
                    format!("Wrong password for “{name}”. Try again:")
                } else {
                    format!("Restore “{name}”: password:")
                };
                self.diagram.ask_password(&prompt, false);
                self.locked = Some(Locked::Recovery { dir, name });
            }
        }
    }

    fn password_done(&mut self) {
        let (bar, text) = self.diagram.take_password();
        if bar.setting {
            let pw = (!text.is_empty()).then_some(text.as_str());
            let r = self.diagram.doc.borrow_mut().set_password(pw);
            let msg = match (r, pw) {
                (Err(e), _) => format!("Password set, autosave warning: {e}."),
                (Ok(()), Some(_)) => "Password protection enabled for next save.".into(),
                (Ok(()), None) => "Password protection removed.".into(),
            };
            self.set_status(msg);
            return;
        }
        match self.locked.take() {
            Some(Locked::File {
                name,
                data,
                target,
                read_only,
            }) => self.open_bytes(name, data, target, read_only, Some(&text)),
            Some(Locked::Recovery { dir, name }) => self.recover_locked(dir, name, Some(&text)),
            None => {}
        }
    }

    fn password_cancelled(&mut self) {
        match self.locked.take() {
            Some(Locked::File { name, .. }) => self.set_status(format!("“{name}” stayed closed.")),
            Some(Locked::Recovery { name, .. }) => {
                self.set_status(format!("“{name}” kept for next recovery."))
            }
            None => {}
        }
    }
}

fn receive_document() -> io::Result<Option<atrium_open::Opened>> {
    let fd = std::io::stdin().as_fd().try_clone_to_owned()?;
    atrium_open::Channel::from_stream(UnixStream::from(fd)).recv(Some(Duration::from_secs(5)))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let launch_doc = if args.get(1).is_some_and(|a| a == "--document") {
        match receive_document() {
            Ok(Some(opened)) => Some(opened),
            other => {
                eprintln!("atrium-diagram: missing launch descriptor: {:?}", other.err());
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    let recover_flag = args.get(1).is_some_and(|a| a == "--recover-document");
    let dedicated =
        recover_flag || launch_doc.is_some() || args.get(1).is_some_and(|a| a == "--blank-document");

    // Pictures decode exclusively in the sandboxed `officina-convert pictures` worker jail.
    officina_convert::pictures::install();

    let private = Path::new("/atrium/recovery");
    let root = if dedicated && private.is_dir() {
        Some(private.to_path_buf())
    } else {
        state_root()
    };
    if let Some(ref r) = root {
        let _ = fs::create_dir_all(r);
    }

    let mut win = match Window::open(&WindowDesc::new("Diagram", SizeSpec::Fixed(1280, 720))) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("atrium-diagram: frescod: {e}");
            std::process::exit(1);
        }
    };

    let embeds = match Embeds::connect() {
        Ok(e) => Some(e),
        Err(e) => {
            eprintln!("atrium-diagram: no limend ({e:?}); picker and print sheet unavailable");
            None
        }
    };
    if let Some(e) = &embeds {
        win.set_slot_binder(Embeds::binder(e));
    }

    let dirty = Arc::new(AtomicBool::new(true));
    let diagram_view = DiagramApp::new(Doc::new("Untitled Diagram"), dirty.clone(), (win.width, win.height));
    diagram_view.scale.set(win.scale() as f64);

    let mut run = Run {
        diagram: diagram_view,
        target: None,
        locked: None,
        loading: None,
        root: root.clone(),
    };

    // Crash recovery or startup file open.
    let mut restored_or_opened = false;
    if let Some(opened) = launch_doc {
        let mut f = opened.file;
        let fmt = format_of(&opened.name);
        let target = opened.commit.map(|commit| Target::Picked { commit, format: fmt });
        match read_all(&mut f, MAX_FILE) {
            Ok(data) => {
                run.open_bytes(opened.name, data, target, !opened.write, None);
                restored_or_opened = true;
            }
            Err(e) => run.set_status(format!("Couldn't read launched diagram: {e}")),
        }
    } else if let Some(ref r) = root {
        if let Some((dir, name)) = (!dedicated || recover_flag).then(|| doc::pending(r).pop()).flatten() {
            if doc::recovery_locked(&dir) {
                run.recover_locked(dir, name, None);
                restored_or_opened = true;
            } else if let Ok(l) = Loading::restore(dir, &name) {
                run.loading = Some((l, name, None, false));
                restored_or_opened = true;
            }
        }
    }

    if !restored_or_opened && !dedicated {
        if let Some(path_arg) = args.get(1) {
            let p = PathBuf::from(path_arg);
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path_arg.clone());
            let fmt = format_of(&name);
            match File::open(&p).and_then(|mut f| read_all(&mut f, MAX_FILE)) {
                Ok(data) => run.open_bytes(name, data, Some(Target::Path { path: p, format: fmt }), false, None),
                Err(e) => run.set_status(format!("Couldn't open “{name}”: {e}")),
            }
        } else {
            run.show(Doc::new("Untitled Diagram"), None);
        }
    }

    let size = run.diagram.size.clone();
    let mut app = App::new_with_flag(run.diagram.clone(), dirty);
    let _ = win.paint(&mut app);

    let mut asking: Option<Asking> = None;
    let mut embed = None;
    let mut want_picker: Option<Asking> = None;
    let mut staged_save: Option<(u64, u64, Format)> = None;
    let mut close_after_save = false;
    let mut discard = false;
    let mut last_sync = Instant::now();

    let mut print_cfg = PrintConfig::default();
    let mut print_doc: Option<(officina_diagram::model::Diagram, String)> = None;
    let mut print_pdf: Option<(std::sync::mpsc::Receiver<Result<Vec<u8>, String>>, bool)> = None;
    let mut printing: Option<Printing> = None;
    let mut want_print = false;

    let mut channel = match atrium_open::Channel::connect() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("atrium-diagram: document channel: {e}");
            None
        }
    };

    'main: loop {
        let busy = run.loading.is_some() || printing.is_some() || print_pdf.is_some();
        let stepped = win.step_with(
            &mut app,
            Some(Duration::from_millis(if asking.is_some() || busy { 20 } else { 250 })),
            |ev| {
                let fresco_client::Event::Key { pressed: true, repeat, .. } = ev else {
                    return false;
                };
                let Some(pev) = pergola::input::translate(ev) else {
                    return false;
                };
                // 1. Universal Command Palette (`Ctrl+Shift+P`) BEFORE `Ctrl+P` Print.
                if !repeat && officina_chrome::CommandPaletteState::is_trigger_shortcut(&pev) {
                    run.diagram.run_cmd(Cmd::TogglePalette);
                    return true;
                }
                // 2. Fold Ribbon (`Ctrl+F1`) and Toggle Inspector (`Ctrl+Alt+I`).
                if !repeat && run.diagram.ribbon_state.ribbon.handle_shortcut(&pev) {
                    run.diagram.changed();
                    return true;
                }
                if !repeat {
                    if let pergola::event::Event::Key {
                        key: pergola::event::Key::Char,
                        modifiers,
                        chars,
                        ..
                    } = &pev
                    {
                        let cmd_mod = modifiers.ctrl || modifiers.meta;
                        if cmd_mod && modifiers.alt && !modifiers.shift && chars.eq_ignore_ascii_case("i") {
                            run.diagram.run_cmd(Cmd::ToggleInspector);
                            return true;
                        }
                        if cmd_mod && !modifiers.shift && !modifiers.alt && chars.eq_ignore_ascii_case("p") {
                            want_print = true;
                            return true;
                        }
                    }
                }
                // 3. When Command Palette is open, intercept Up/Down/Enter/Escape before TextField.
                if run.diagram.palette.borrow().open {
                    if let Some(choice) = run.diagram.palette.borrow_mut().handle_key(&pev) {
                        if let Some(c) = choice {
                            run.diagram.run_cmd(c);
                        } else {
                            run.diagram.changed();
                        }
                        return true;
                    }
                }
                false
            },
        );
        match stepped {
            Ok(StepResult::Closed)
                if run.diagram.doc.borrow().dirty
                    && !run.diagram.closing.get()
                    && asking.is_none() =>
            {
                run.diagram.closing.set(true);
                run.diagram.changed();
            }
            Ok(StepResult::Closed) | Err(_) => break,
            _ => {}
        }

        if size.get() != (win.width, win.height) || run.diagram.scale.get() != win.scale() as f64 {
            size.set((win.width, win.height));
            run.diagram.scale.set(win.scale() as f64);
            app.invalidate();
        }

        // Poll background open / recovery.
        if let Some((ref l, ..)) = run.loading {
            if let Some((res, data)) = l.poll() {
                if let Some((_, name, target, ro)) = run.loading.take() {
                    run.finish_load(res, data, name, target, ro);
                }
            }
        }

        // Finalize any in-app document replacement (e.g. New-from-Template Gallery) BEFORE
        // handling Save/I/O commands so Save never overwrites the previously open file target.
        if let Some(mut old) = run.diagram.take_replaced_doc() {
            run.target = None;
            if old.dirty {
                if let Some(a) = old.autosave() {
                    let _ = a.sync();
                }
            } else {
                let _ = old.close();
            }
            if let Some(ref root) = run.root {
                let mut cur = run.diagram.doc.borrow_mut();
                if cur.autosave().is_none() {
                    if let Err(e) = cur.autosave_to(&new_autosave_dir(root)) {
                        cur.status = format!("{} Autosave unavailable: {e}.", cur.status)
                            .trim()
                            .to_string();
                    }
                }
            }
        }

        // Handle UI I/O commands.
        for c in run.diagram.take_cmds() {
            match c {
                Cmd::Open => want_picker = Some(Asking::Open),
                Cmd::Save => match &run.target {
                    Some(Target::Path { path, format }) => {
                        let p = path.clone();
                        let f = *format;
                        run.save_to_path(&p, f);
                    }
                    Some(Target::Picked { .. }) => want_picker = Some(Asking::Commit),
                    None => want_picker = Some(Asking::SaveAs(Format::Native)),
                },
                Cmd::SaveAs => want_picker = Some(Asking::SaveAs(Format::Native)),
                Cmd::ExportSvg => want_picker = Some(Asking::SaveAs(Format::Svg)),
                Cmd::ExportPng => want_picker = Some(Asking::SaveAs(Format::Png)),
                Cmd::ExportPngHighDpi => want_picker = Some(Asking::SaveAs(Format::PngHighDpi)),
                Cmd::ExportOdg => want_picker = Some(Asking::SaveAs(Format::Odg)),
                Cmd::ExportPdf => want_picker = Some(Asking::SaveAs(Format::Pdf)),
                Cmd::ExportMermaid => want_picker = Some(Asking::SaveAs(Format::Mermaid)),
                Cmd::ExportDot => want_picker = Some(Asking::SaveAs(Format::Dot)),
                Cmd::ExportPlantUml => want_picker = Some(Asking::SaveAs(Format::PlantUml)),
                Cmd::ExportD2 => want_picker = Some(Asking::SaveAs(Format::D2)),
                Cmd::ExportStencil => want_picker = Some(Asking::SaveAs(Format::Stencil)),
                Cmd::ExportVssx => want_picker = Some(Asking::SaveAs(Format::Vssx)),
                Cmd::ExportDrawio => want_picker = Some(Asking::SaveAs(Format::Drawio)),
                Cmd::ExportExcalidraw => want_picker = Some(Asking::SaveAs(Format::Excalidraw)),
                Cmd::CompareWithFile => want_picker = Some(Asking::CompareDiagram),
                Cmd::ExportDiffMarkdown => want_picker = Some(Asking::SaveDiffMarkdown),
                Cmd::ImportShapeDataCsv => want_picker = Some(Asking::ImportShapeDataCsv),
                Cmd::ExportShapeDataCsv => want_picker = Some(Asking::SaveAs(Format::Csv)),
                Cmd::ExportShapeDataJson => want_picker = Some(Asking::SaveAs(Format::Json)),
                Cmd::LoadStencil => want_picker = Some(Asking::LoadStencil),
                Cmd::InsertPicture => want_picker = Some(Asking::InsertPicture),
                Cmd::Print => want_print = true,
                Cmd::PasswordDone => run.password_done(),
                Cmd::PasswordClose => run.password_cancelled(),
                Cmd::CloseSave => match &run.target {
                    Some(Target::Path { path, format }) => {
                        let p = path.clone();
                        let f = *format;
                        if run.save_to_path(&p, f) {
                            break 'main;
                        }
                    }
                    Some(Target::Picked { .. }) => {
                        want_picker = Some(Asking::Commit);
                        close_after_save = true;
                    }
                    None => {
                        want_picker = Some(Asking::SaveAs(Format::Native));
                        close_after_save = true;
                    }
                },
                Cmd::CloseDiscard => {
                    discard = true;
                    break 'main;
                }
                _ => {}
            }
        }

        // Start Prelum printing on a background thread.
        if want_print {
            want_print = false;
            if asking.is_some() || printing.is_some() || print_pdf.is_some() {
                run.set_status("Finish the open sheet first, then print.");
            } else if embeds.is_none() || win.embed_token().is_none() {
                run.set_status("Printing isn't available here.");
            } else {
                let (diag, title) = {
                    let d = run.diagram.doc.borrow();
                    (d.diagram.clone(), stem_of(&d.name).to_string())
                };
                print_cfg = PrintConfig::default();
                run.set_status("Preparing diagram for print…");
                print_pdf = Some((print::diagram_pdf(diag.clone(), print_cfg), false));
                print_doc = Some((diag, title));
            }
        }

        // Poll background PDF render for Prelum print sheet / Relayout.
        if let Some((rx, again)) = &print_pdf {
            let again = *again;
            if let Ok(res) = rx.try_recv() {
                print_pdf = None;
                let title = print_doc.as_ref().map(|d| d.1.clone()).unwrap_or_default();
                let res = match (res, &embeds, win.embed_token(), again) {
                    (Ok(pdf), Some(e), _, true) => printing
                        .as_mut()
                        .map(|p| p.document_bytes(e, &pdf).map_err(|err| format!("{err:?}")))
                        .unwrap_or(Ok(())),
                    (Ok(pdf), Some(e), Some(token), false) => {
                        Printing::start_bytes(e, token, PICKER_SLOT, &pdf, &title, true, Some(Paper::A4))
                            .map(|p| {
                                printing = Some(p);
                                run.set_status("");
                                run.diagram.ui.set(Ui { asking: true });
                            })
                            .map_err(|err| format!("print sheet failed ({err:?})"))
                    }
                    (Ok(_), ..) => Err("Limen isn't running".into()),
                    (Err(msg), ..) => Err(msg),
                };
                if let Err(why) = res {
                    run.set_status(format!("Couldn't print: {why}."));
                    if let (Some(p), Some(e)) = (printing.take(), &embeds) {
                        p.cancel(e);
                    }
                    print_doc = None;
                    run.diagram.ui.set(Ui { asking: false });
                }
            }
        }

        // Open modern Scrinium picker (`Filter::save` + `ToParent::Published` + `Commit`).
        if let (Some(what), None, None) = (want_picker.take(), asking, &printing) {
            match (&embeds, win.embed_token()) {
                (Some(e), Some(token)) => {
                    let doc_name = run.diagram.doc.borrow().name.clone();
                    let filter = match what {
                        Asking::Open => Filter {
                            kind: Kind::File,
                            extensions: [
                                "odiagram", "ostencil", "vsdx", "vssx", "vstx", "vsdm", "vssm",
                                "vstm", "vsd", "vdx", "odg", "drawio", "excalidraw", "mmd", "dot",
                                "puml", "plantuml", "d2", "svg",
                            ]
                            .map(String::from)
                            .to_vec(),
                            multiple: false,
                            write: true,
                            title: "Open a diagram".into(),
                            name: String::new(),
                            origin: String::new(),
                        },
                        Asking::SaveAs(fmt) => Filter::save(&save_name(&doc_name, fmt), ""),
                        Asking::SaveDiffMarkdown => {
                            let md_name = format!("{}-diff.md", stem_of(&doc_name));
                            Filter::save(&md_name, "")
                        }
                        Asking::Commit => Filter::save(&doc_name, ""),
                        Asking::CompareDiagram => Filter {
                            kind: Kind::File,
                            extensions: [
                                "odiagram", "vsdx", "vsdm", "vsd", "vdx", "odg", "drawio",
                                "excalidraw", "mmd", "dot", "puml", "plantuml", "d2", "svg",
                            ]
                            .map(String::from)
                            .to_vec(),
                            multiple: false,
                            write: false,
                            title: "Compare with baseline diagram".into(),
                            name: String::new(),
                            origin: String::new(),
                        },
                        Asking::LoadStencil => Filter {
                            kind: Kind::File,
                            extensions: ["ostencil", "vssx", "vssm"].map(String::from).to_vec(),
                            multiple: false,
                            write: false,
                            title: "Load a stencil library".into(),
                            name: String::new(),
                            origin: String::new(),
                        },
                        Asking::InsertPicture => Filter {
                            kind: Kind::File,
                            extensions: ["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "tif", "tiff"]
                                .map(String::from)
                                .to_vec(),
                            multiple: false,
                            write: false,
                            title: "Insert a picture".into(),
                            name: String::new(),
                            origin: String::new(),
                        },
                        Asking::ImportShapeDataCsv => Filter {
                            kind: Kind::File,
                            extensions: ["csv"].map(String::from).to_vec(),
                            multiple: false,
                            write: false,
                            title: "Import Shape Data (CSV)".into(),
                            name: String::new(),
                            origin: String::new(),
                        },
                    };

                    let commit_target = match (&run.target, what) {
                        (Some(Target::Picked { commit, format }), Asking::Commit) => Some((*commit, *format)),
                        _ => None,
                    };

                    let source = match what {
                        Asking::SaveAs(fmt) => {
                            let d = run.diagram.doc.borrow();
                            match stage_save(&d, fmt, run.diagram.fonts()) {
                                Ok((fd, sz)) => {
                                    staged_save = Some((d.edits, sz, fmt));
                                    Some(fd)
                                }
                                Err(err) => {
                                    drop(d);
                                    close_after_save = false;
                                    run.set_status(format!("Couldn't stage diagram: {err}"));
                                    continue;
                                }
                            }
                        }
                        Asking::SaveDiffMarkdown => {
                            let md = run.diagram.diff_markdown();
                            let md_name = format!("{}-diff.md", stem_of(&doc_name));
                            match limen::fdpass::sealed_file(&md_name, md.as_bytes())
                                .and_then(|snap| {
                                    let file = File::from(snap);
                                    let sz = file.metadata()?.len();
                                    Ok((std::os::fd::OwnedFd::from(file), sz))
                                }) {
                                Ok((fd, sz)) => {
                                    let edits = run.diagram.doc.borrow().edits;
                                    staged_save = Some((edits, sz, Format::Other));
                                    Some(fd)
                                }
                                Err(err) => {
                                    run.set_status(format!("Couldn't stage diff Markdown: {err}"));
                                    continue;
                                }
                            }
                        }
                        Asking::Commit => {
                            let fmt = commit_target.map_or(Format::Native, |(_, f)| f);
                            let d = run.diagram.doc.borrow();
                            match stage_save(&d, fmt, run.diagram.fonts()) {
                                Ok((fd, sz)) => {
                                    staged_save = Some((d.edits, sz, fmt));
                                    Some(fd)
                                }
                                Err(err) => {
                                    drop(d);
                                    close_after_save = false;
                                    run.set_status(format!("Couldn't stage save: {err}"));
                                    continue;
                                }
                            }
                        }
                        _ => None,
                    };

                    let asked = e.borrow_mut().request("picker", token, PICKER_SLOT);
                    let sent = asked.and_then(|id| {
                        let msg = match commit_target {
                            Some((ctok, _)) => ToChild::Commit(ctok).encode(),
                            None => ToChild::Open(filter).encode(),
                        };
                        let r = match source {
                            Some(fd) => e.borrow_mut().send_fd(id, msg, fd.as_fd()),
                            None => e.borrow_mut().send(id, msg),
                        };
                        if r.is_err() {
                            let _ = e.borrow_mut().detach_embed(id);
                        }
                        r.map(|_| id)
                    });
                    match sent {
                        Ok(id) => {
                            embed = Some(id);
                            asking = Some(what);
                            run.diagram.ui.set(Ui {
                                asking: what != Asking::Commit,
                            });
                        }
                        Err(err) => {
                            close_after_save = false;
                            staged_save = None;
                            run.set_status(format!("The picker didn't open: {err:?}"));
                        }
                    }
                }
                _ => {
                    close_after_save = false;
                    run.set_status("The system picker isn't available here.");
                }
            }
        }

        // Poll Limen events for Prelum Print and Scrinium Picker.
        if let Some(e) = &embeds {
            let ev = e.borrow_mut().poll(Duration::ZERO);
            let mut finish = false;
            let step = match (&mut printing, &ev) {
                (Some(p), Ok(Some(pev))) => p.handle(e, pev),
                _ => None,
            };
            let ours = step.is_some();
            match step {
                Some(Step::Relayout {
                    paper,
                    orientation,
                    margins_pt,
                }) => {
                    print_cfg.paper = paper;
                    print_cfg.orientation = orientation;
                    print_cfg.margins_pt = margins_pt as f64;
                    if let Some((diag, _)) = &print_doc {
                        print_pdf = Some((print::diagram_pdf(diag.clone(), print_cfg), true));
                    }
                }
                Some(Step::Done(outcome)) => {
                    printing = None;
                    print_doc = None;
                    print_pdf = None;
                    run.diagram.ui.set(Ui { asking: false });
                    run.set_status(match outcome {
                        Outcome::Queued => "Sent to the printer.".into(),
                        Outcome::Saved(name) => format!("Saved “{name}”."),
                        Outcome::Cancelled => String::new(),
                        Outcome::Failed(why) => format!("{why}."),
                    });
                }
                Some(Step::Pending) | None => {}
            }

            if !ours {
                match ev {
                    Ok(Some(ParentEvent::MessageFd { bytes, .. })) => {
                        let fd = e.borrow_mut().take_fd();
                        match (ToParent::decode(&bytes), fd) {
                            (Some(ToParent::Published { name, size, commit }), Some(_fd))
                                if matches!(
                                    asking,
                                    Some(Asking::SaveAs(_) | Asking::SaveDiffMarkdown)
                                ) =>
                            {
                                if let Some((edits, expected, fmt)) = staged_save.take() {
                                    if size == expected {
                                        if asking == Some(Asking::SaveDiffMarkdown) {
                                            run.set_status(format!("Exported diff summary “{name}”."));
                                        } else {
                                            run.published(name, commit, fmt, edits);
                                        }
                                    } else {
                                        run.set_status("Picker returned an incomplete file.");
                                    }
                                }
                                finish = true;
                            }
                            (Some(ToParent::File { name, write, .. }), Some(fd))
                                if asking == Some(Asking::Open) =>
                            {
                                let mut f = File::from(fd);
                                match read_all(&mut f, MAX_FILE) {
                                    Ok(data) => run.open_bytes(name, data, None, !write, None),
                                    Err(err) => run.set_status(format!("Couldn't read file: {err}")),
                                }
                                finish = true;
                            }
                            (Some(ToParent::File { name, .. }), Some(fd))
                                if asking == Some(Asking::LoadStencil) =>
                            {
                                let mut f = File::from(fd);
                                match read_all(&mut f, MAX_FILE)
                                    .map_err(|e| ConvertError::Failed(e.to_string()))
                                    .and_then(|data| files::load_stencil_bytes(&name, &data, None))
                                {
                                    Ok(stencil) => run.diagram.add_custom_stencil(stencil),
                                    Err(err) => run.set_status(format!("Couldn't load stencil: {err}")),
                                }
                                finish = true;
                            }
                            (Some(ToParent::File { name, .. }), Some(fd))
                                if asking == Some(Asking::InsertPicture) =>
                            {
                                let mut f = File::from(fd);
                                match read_all(&mut f, MAX_PICTURE) {
                                    Ok(bytes) => {
                                        if let Some(mime) = atrium_diagram::decode::sniff_picture_mime(&bytes) {
                                            let (nw, nh) = atrium_diagram::decode::natural_size(&bytes).unwrap_or((320, 240));
                                            let mut d = run.diagram.doc.borrow_mut();
                                            match d.diagram.add_media(mime, bytes, nw, nh) {
                                                Ok(mid) => {
                                                    if let Some(pid) = d.current_page_id() {
                                                        let sid = d.diagram.next_id.max(1);
                                                        let mut sh = officina_diagram::model::Shape::new_rect(sid, 2.0, 2.0, 2.5, 2.0);
                                                        sh.name = name.clone();
                                                        sh.kind = officina_diagram::model::ShapeKind::Foreign { media: Some(mid) };
                                                        let z = d.current_page().map_or(0, |p| p.top_level.len());
                                                        d.run("Insert Picture", vec![
                                                            officina_diagram::ops::DiagramOp::SetNextId { next_id: sid.saturating_add(1) },
                                                            officina_diagram::ops::DiagramOp::InsertShape { page_id: pid, shape: Box::new(sh), parent: None, z_index: z },
                                                        ]);
                                                    }
                                                }
                                                Err(err) => d.status = format!("Couldn't insert image: {err}"),
                                            }
                                            drop(d);
                                            run.diagram.changed();
                                        } else {
                                            run.set_status(format!("“{name}” is not a supported image."));
                                        }
                                    }
                                    Err(err) => run.set_status(format!("Couldn't read image: {err}")),
                                }
                                finish = true;
                            }
                            (Some(ToParent::File { .. }), Some(fd))
                                if asking == Some(Asking::ImportShapeDataCsv) =>
                            {
                                let mut f = File::from(fd);
                                match read_all(&mut f, officina_convert::shape_data::MAX_CSV_BYTES as u64) {
                                    Ok(bytes) => {
                                        let res = run.diagram.doc.borrow_mut().import_shape_data_csv(&bytes);
                                        if let Err(err) = res {
                                            run.diagram.doc.borrow_mut().status =
                                                format!("CSV import failed: {err}");
                                        }
                                        run.diagram.changed();
                                    }
                                    Err(err) => run.set_status(format!("Couldn't read CSV: {err}")),
                                }
                                finish = true;
                            }
                            (Some(ToParent::File { name, .. }), Some(fd))
                                if asking == Some(Asking::CompareDiagram) =>
                            {
                                let mut f = File::from(fd);
                                match read_all(&mut f, MAX_FILE)
                                    .map_err(|e| ConvertError::Failed(e.to_string()))
                                    .and_then(|data| files::load_with(&name, &data, None))
                                {
                                    Ok(other) => {
                                        run.diagram.compare_with_diagram(&name, &other.diagram);
                                    }
                                    Err(err) => {
                                        run.set_status(format!(
                                            "Couldn't load “{name}” for diff: {err}"
                                        ));
                                    }
                                }
                                finish = true;
                            }
                            _ => {}
                        }
                    }
                    Ok(Some(ParentEvent::Message { bytes, .. })) => match ToParent::decode(&bytes) {
                        Some(ToParent::Committed) if asking == Some(Asking::Commit) => {
                            if let Some((edits, ..)) = staged_save.take() {
                                let mut d = run.diagram.doc.borrow_mut();
                                if d.edits == edits {
                                    let _ = d.saved();
                                    d.status = format!("Saved “{}”.", d.name);
                                } else {
                                    d.status = "Saved. Newer edits are still pending.".into();
                                }
                                drop(d);
                                run.diagram.changed();
                            }
                            finish = true;
                        }
                        Some(ToParent::Cancelled) | Some(ToParent::Done { .. }) => finish = true,
                        Some(ToParent::Failed { why }) => {
                            run.set_status(format!("Picker failed: {why}"));
                            finish = true;
                        }
                        _ => {}
                    },
                    Ok(Some(ParentEvent::ChildLost { .. })) => finish = true,
                    Ok(_) => {}
                    Err(err) => {
                        eprintln!("atrium-diagram: limend: {err:?}");
                        finish = asking.is_some();
                    }
                }
            }

            if finish {
                if let Some(id) = embed.take() {
                    let _ = e.borrow_mut().detach_embed(id);
                }
                asking = None;
                run.diagram.ui.set(Ui { asking: false });
                if std::mem::take(&mut close_after_save) && !run.diagram.doc.borrow().dirty {
                    break 'main;
                }
            }
        }

        // Poll `atrium-open` channel for documents launched from Scrinium.
        if let Some(ch) = channel.as_mut() {
            match ch.recv(Some(Duration::ZERO)) {
                Ok(Some(o)) => {
                    let mut f = o.file;
                    let fmt = format_of(&o.name);
                    let target = o.commit.map(|commit| Target::Picked { commit, format: fmt });
                    match read_all(&mut f, MAX_FILE) {
                        Ok(data) => run.open_bytes(o.name, data, target, !o.write, None),
                        Err(err) => run.set_status(format!("Couldn't read opened file: {err}")),
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!("atrium-diagram: open channel: {e}");
                    channel = None;
                }
            }
        }

        if last_sync.elapsed() >= SYNC_EVERY {
            last_sync = Instant::now();
            let mut d = run.diagram.doc.borrow_mut();
            if let Some(a) = d.autosave() {
                if let Err(e) = a.sync() {
                    d.status = format!("Autosave sync warning: {e}");
                }
            }
        }
    }

    let mut d = std::mem::replace(&mut *run.diagram.doc.borrow_mut(), Doc::new(""));
    if d.dirty && !discard {
        if let Some(a) = d.autosave() {
            let _ = a.sync();
        }
    } else {
        let _ = d.close();
    }
}
