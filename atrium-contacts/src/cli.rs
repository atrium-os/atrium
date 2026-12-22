//! The `contacts` command (contacts.md §7): everything the window does
//! with cards, in Contacts' own console, over the same Album socket as
//! the window and as the same uid. It prints what others wrote, so text
//! goes through [`atrium_chrome::visible`] when the output is a terminal.

use std::io::Write;

use album::card::{Card, Day, Id, Labeled};
use album::store::Summary;
use album::wire::{Reply, Request};

/// What the command reaches: the persona's Album, and the system's vCard
/// decoder (for `import`; the file goes to it as a descriptor, and this
/// process never parses it).
pub trait Env {
    fn album(&mut self, r: &Request) -> Result<Reply, String>;
    fn decode(&mut self, file: std::fs::File) -> Result<Decoded, String>;
}

/// A file's cards, as the decoder read them, and what it left out.
#[derive(Debug, Default)]
pub struct Decoded {
    pub cards: Vec<Card>,
    pub notes: Vec<(String, u32)>,
}

pub const HELP: &str = "\
usage: contacts count
       contacts list [--all]
       contacts find WORDS...
       contacts show ID
       contacts add FIELDS...
       contacts edit ID FIELDS...
       contacts delete ID
       contacts deleted
       contacts restore ID
       contacts groups
       contacts import FILE [--keep-both]
       contacts export [--group GROUP]   (vCard 4.0 to standard output)
FIELDS: --given G --family F --name SHOWN --prefix P --suffix S
        --org O --title T --note N
        --email [LABEL=]ADDRESS --phone [LABEL=]NUMBER --link [LABEL=]URL
        --nickname N --group G --birthday YYYY-MM-DD|MM-DD
        (each of --email, --phone, --link, --nickname, --group may be
        given again; in edit, giving one replaces that whole list, and an
        empty value clears it)
ID: the first 4 or more hex digits of a card's id, as `list` shows them";

/// How a command ended: the exit status and what to say on stderr.
#[derive(Debug, PartialEq, Eq)]
pub struct Done {
    pub status: i32,
    pub said: String,
}

fn fail(said: impl Into<String>) -> Done {
    Done { status: 1, said: said.into() }
}

fn usage(said: impl Into<String>) -> Done {
    Done { status: 2, said: format!("{}\n{HELP}", said.into()) }
}

/// Run `args` (without the program name). `ask` reaches Album.
pub fn run(args: &[String], env: &mut dyn Env, out: &mut dyn Write, tty: bool) -> Done {
    let mut c = Cli { env, out, tty };
    let r = match args.first().map(String::as_str) {
        None | Some("help" | "--help" | "-h") => {
            return match writeln!(c.out, "{HELP}") {
                Ok(()) => Done { status: 0, said: String::new() },
                Err(e) => fail(e.to_string()),
            }
        }
        Some(cmd) => c.command(cmd, &args[1..]),
    };
    match r {
        Ok(()) => Done { status: 0, said: String::new() },
        Err(Stop::Usage(s)) => usage(s),
        Err(Stop::Failed(s)) => fail(s),
    }
}

enum Stop {
    Usage(String),
    Failed(String),
}

impl From<std::io::Error> for Stop {
    fn from(e: std::io::Error) -> Stop {
        Stop::Failed(e.to_string())
    }
}

struct Cli<'a> {
    env: &'a mut dyn Env,
    out: &'a mut dyn Write,
    tty: bool,
}

/// Open `path` for reading only if it is a regular file (never a link,
/// FIFO or device), at most the decoder's limit.
fn open_regular(path: &str) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).map_err(|e| e.to_string())?;
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() {
        return Err("not a file".into());
    }
    if m.len() > atrium_contacts_decode::MAX_FILE {
        return Err("larger than 64 MiB".into());
    }
    Ok(f)
}

fn short(id: Id) -> String {
    format!("{id:032x}")[..8].to_string()
}

fn unexpected(r: &Reply) -> Stop {
    Stop::Failed(format!("Album answered something else ({})", match r {
        Reply::Failed(_) => "a failure",
        _ => "another kind of answer",
    }))
}

fn labeled(v: &str) -> Labeled {
    match v.split_once('=') {
        Some((l, v)) if !l.contains('@') && !l.is_empty() && l.len() <= album::card::MAX_GROUP => {
            Labeled { label: l.into(), value: v.into() }
        }
        _ => Labeled { label: String::new(), value: v.into() },
    }
}

fn day(v: &str) -> Option<Day> {
    let parts: Vec<&str> = v.split('-').collect();
    let n = |s: &str| s.parse::<u16>().ok();
    let (year, month, d) = match parts.as_slice() {
        [y, m, d] if y.len() == 4 => (Some(n(y)?), n(m)?, n(d)?),
        [m, d] => (None, n(m)?, n(d)?),
        _ => return None,
    };
    Some(Day { year, month: u8::try_from(month).ok()?, day: u8::try_from(d).ok()? })
}

impl Cli<'_> {
    fn say(&self, s: &str) -> String {
        if self.tty { atrium_chrome::visible(s) } else { s.to_string() }
    }

    fn call(&mut self, r: &Request) -> Result<Reply, Stop> {
        match self.env.album(r) {
            Ok(Reply::Failed(e)) => Err(Stop::Failed(e.to_string())),
            Ok(r) => Ok(r),
            Err(e) => Err(Stop::Failed(e)),
        }
    }

    fn row(&mut self, s: &Summary) -> Result<(), Stop> {
        let line = format!("{}\t{}\t{}", short(s.id), s.name, s.line);
        let line = self.say(&line);
        writeln!(self.out, "{}", line.trim_end())?;
        Ok(())
    }

    fn id(&mut self, args: &[String]) -> Result<Id, Stop> {
        let Some(p) = args.first() else { return Err(Stop::Usage("which card?".into())) };
        let shown = self.say(p);
        match self.call(&Request::Prefix { hex: p.clone() })? {
            Reply::Ids(ids) => match ids.as_slice() {
                [id] => Ok(*id),
                [] => Err(Stop::Failed(format!("{shown}: no such card"))),
                _ => Err(Stop::Failed(format!("{shown}: more than one card; give more digits"))),
            },
            r => Err(unexpected(&r)),
        }
    }

    fn get(&mut self, id: Id) -> Result<Card, Stop> {
        match self.call(&Request::Get { id })? {
            Reply::Card(c) => Ok(c),
            r => Err(unexpected(&r)),
        }
    }

    fn command(&mut self, cmd: &str, args: &[String]) -> Result<(), Stop> {
        match cmd {
            "count" => match self.call(&Request::Count)? {
                Reply::Count(n) => Ok(writeln!(self.out, "{n}")?),
                r => Err(unexpected(&r)),
            },
            "list" => {
                let all = match args {
                    [] => false,
                    [a] if a == "--all" => true,
                    _ => return Err(Stop::Usage("list takes only --all".into())),
                };
                let mut after = None;
                loop {
                    let (rows, next) = match self.call(&Request::List { after, n: 500 })? {
                        Reply::Page { rows, next } => (rows, next),
                        r => return Err(unexpected(&r)),
                    };
                    for s in &rows {
                        self.row(s)?;
                    }
                    match next {
                        Some(n) if all => after = Some(n),
                        Some(_) => {
                            writeln!(self.out, "… more: contacts list --all")?;
                            return Ok(());
                        }
                        None => return Ok(()),
                    }
                }
            }
            "find" => {
                if args.is_empty() {
                    return Err(Stop::Usage("find what?".into()));
                }
                match self.call(&Request::Find { text: args.join(" "), n: 500 })? {
                    Reply::Rows(rows) => {
                        for s in &rows {
                            self.row(s)?;
                        }
                        Ok(())
                    }
                    r => Err(unexpected(&r)),
                }
            }
            "show" => {
                let id = self.id(args)?;
                let c = self.get(id)?;
                self.show(&c)
            }
            "add" => {
                let mut c = Card::default();
                self.fields(&mut c, args)?;
                match self.call(&Request::Put { card: c })? {
                    Reply::Card(c) => Ok(writeln!(self.out, "{}", short(c.id))?),
                    r => Err(unexpected(&r)),
                }
            }
            "edit" => {
                let id = self.id(args)?;
                let mut c = self.get(id)?;
                if args.len() < 2 {
                    return Err(Stop::Usage("edit which fields?".into()));
                }
                self.fields(&mut c, &args[1..])?;
                match self.call(&Request::Put { card: c })? {
                    Reply::Card(_) => Ok(()),
                    r => Err(unexpected(&r)),
                }
            }
            "delete" => {
                let id = self.id(args)?;
                let c = self.get(id)?;
                match self.call(&Request::Delete { id, rev: c.rev })? {
                    Reply::Done => Ok(()),
                    r => Err(unexpected(&r)),
                }
            }
            "deleted" => match self.call(&Request::Deleted)? {
                Reply::Deleted(rows) => {
                    for (_, s) in &rows {
                        self.row(s)?;
                    }
                    Ok(())
                }
                r => Err(unexpected(&r)),
            },
            "restore" => {
                let id = self.id(args)?;
                match self.call(&Request::Restore { id })? {
                    Reply::Card(_) => Ok(()),
                    r => Err(unexpected(&r)),
                }
            }
            "groups" => match self.call(&Request::Groups)? {
                Reply::Groups(g) => {
                    for (name, n) in &g {
                        let l = self.say(&format!("{name}\t{n}"));
                        writeln!(self.out, "{l}")?;
                    }
                    Ok(())
                }
                r => Err(unexpected(&r)),
            },
            "import" => self.import(args),
            "export" => {
                let group = match args {
                    [] => None,
                    [f, g] if f == "--group" => Some(g.clone()),
                    _ => return Err(Stop::Usage("export takes only --group GROUP".into())),
                };
                self.export(group.as_deref())
            }
            other => Err(Stop::Usage(format!("{}: not a contacts command", self.say(other)))),
        }
    }

    fn import(&mut self, args: &[String]) -> Result<(), Stop> {
        let (path, keep_both) = match args {
            [p] => (p, false),
            [p, k] | [k, p] if k == "--keep-both" => (p, true),
            _ => return Err(Stop::Usage("import FILE [--keep-both]".into())),
        };
        let file = open_regular(path).map_err(|e| Stop::Failed(format!("{}: {e}", self.say(path))))?;
        let d = self.env.decode(file).map_err(Stop::Failed)?;
        let (mut added, mut alike, mut refused) = (0u64, 0u64, Vec::<String>::new());
        let mut full = false;
        for batch in crate::batches(d.cards) {
            let n = batch.len();
            let each = match self.env.album(&Request::PutMany { cards: batch, keep_both }) {
                Ok(Reply::Each(each)) if each.len() == n => each,
                Ok(Reply::Failed(e)) => return Err(Stop::Failed(format!("{added} added, then: {e}"))),
                Ok(r) => return Err(unexpected(&r)),
                Err(e) => return Err(Stop::Failed(format!("{added} added, then: {e}"))),
            };
            for r in each {
                match r {
                    Ok(_) => added += 1,
                    Err(album::store::Error::Alike) => alike += 1,
                    Err(album::store::Error::Full) => full = true,
                    Err(e) => refused.push(e.to_string()),
                }
            }
            if full {
                refused.push("the address book is full; the rest were not added".into());
                break;
            }
        }
        writeln!(self.out, "{added} added")?;
        if alike > 0 {
            writeln!(self.out, "{alike} look like ones you have (same email or number): left out; --keep-both adds them")?;
        }
        if !refused.is_empty() {
            writeln!(self.out, "{} not kept ({})", refused.len(), self.say(&refused[0]))?;
        }
        for (what, n) in &d.notes {
            let l = self.say(&format!("left out: {what} ({n})"));
            writeln!(self.out, "{l}")?;
        }
        Ok(())
    }

    fn export(&mut self, group: Option<&str>) -> Result<(), Stop> {
        let mut after = None;
        loop {
            let (rows, next) = match self.call(&Request::List { after, n: 500 })? {
                Reply::Page { rows, next } => (rows, next),
                r => return Err(unexpected(&r)),
            };
            let ids: Vec<Id> = rows.iter().map(|r| r.id).collect();
            let env = &mut *self.env;
            let cards = album::wire::fetch(&ids, &mut |r: &Request| env.album(r)).map_err(Stop::Failed)?;
            for c in &cards {
                if group.is_none_or(|g| c.groups.iter().any(|x| x == g)) {
                    let mut v = String::new();
                    atrium_contacts_decode::write::card(c, &mut v);
                    self.out.write_all(v.as_bytes())?;
                }
            }
            match next {
                Some(n) => after = Some(n),
                None => return Ok(()),
            }
        }
    }

    fn fields(&mut self, c: &mut Card, args: &[String]) -> Result<(), Stop> {
        // A list named once in this command starts again from empty.
        let mut cleared: Vec<&str> = Vec::new();
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            let Some(v) = it.next() else {
                return Err(Stop::Usage(format!("{} needs a value", self.say(flag))));
            };
            let v = v.clone();
            let first = !cleared.contains(&flag.as_str());
            match flag.as_str() {
                "--given" => c.given = v,
                "--family" => c.family = v,
                "--name" => c.display = v,
                "--prefix" => c.prefix = v,
                "--suffix" => c.suffix = v,
                "--org" => c.org = v,
                "--title" => c.title = v,
                "--note" => c.note = v,
                "--birthday" if v.is_empty() => c.birthday = None,
                "--birthday" => c.birthday = Some(day(&v).ok_or_else(|| Stop::Usage(format!("{}: a birthday is YYYY-MM-DD or MM-DD", self.say(&v))))?),
                "--email" | "--phone" | "--link" => {
                    let list = match flag.as_str() {
                        "--email" => &mut c.emails,
                        "--phone" => &mut c.phones,
                        _ => &mut c.urls,
                    };
                    if first {
                        list.clear();
                    }
                    if !v.is_empty() {
                        list.push(labeled(&v));
                    }
                }
                "--nickname" | "--group" => {
                    let list = if flag == "--group" { &mut c.groups } else { &mut c.nicknames };
                    if first {
                        list.clear();
                    }
                    if !v.is_empty() {
                        list.push(v);
                    }
                }
                other => return Err(Stop::Usage(format!("{}: not a field", self.say(other)))),
            }
            if first {
                cleared.push(flag.as_str());
            }
        }
        Ok(())
    }

    fn show(&mut self, c: &Card) -> Result<(), Stop> {
        let mut t = format!("id\t{:032x}\nname\t{}\n", c.id, c.name());
        let mut put = |k: &str, v: &str| {
            if !v.is_empty() {
                // Multi-line values go on indented lines of their own.
                t.push_str(&format!("{k}\t{}\n", v.replace('\n', "\n\t")));
            }
        };
        put("prefix", &c.prefix);
        put("given", &c.given);
        put("family", &c.family);
        put("suffix", &c.suffix);
        put("org", &c.org);
        put("title", &c.title);
        for n in &c.nicknames {
            put("nickname", n);
        }
        for (k, v) in [("email", &c.emails), ("phone", &c.phones), ("link", &c.urls)] {
            for l in v.iter() {
                let s = if l.label.is_empty() { l.value.clone() } else { format!("{} ({})", l.value, l.label) };
                put(k, &s);
            }
        }
        for a in &c.addresses {
            let s = [&a.street, &a.city, &a.region, &a.code, &a.country].into_iter().filter(|p| !p.is_empty())
                .map(String::as_str).collect::<Vec<_>>().join("\n");
            put(if a.label.is_empty() { "address" } else { &a.label }, &s);
        }
        let d = |d: &Day| match d.year {
            Some(y) => format!("{y:04}-{:02}-{:02}", d.month, d.day),
            None => format!("{:02}-{:02}", d.month, d.day),
        };
        if let Some(b) = &c.birthday {
            put("birthday", &d(b));
        }
        if let Some(b) = &c.anniversary {
            put("anniversary", &d(b));
        }
        for g in &c.groups {
            put("group", g);
        }
        put("note", &c.note);
        let t = self.say(&t);
        self.out.write_all(t.as_bytes())?;
        Ok(())
    }
}
