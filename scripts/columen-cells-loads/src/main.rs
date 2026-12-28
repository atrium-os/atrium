//! The other side of the comparison (docs/spec/columen-scheduler.md
//! §17): the same loads and the same counting as the cells', each
//! thread a process of its own, because `nice` is a process's. Run as
//! root in a guest whose kernel has Laminar; it says on its output
//! what `columen-loads-report` reads.
//!
//! `columen-loads-laminar [--millis N] [--try]`: every load for so
//! long instead of its own time; with `--try` also where there is no
//! Laminar, without its lane.

use columen_loads::{
    AUDIO, AUDIO_BUDGET, AUDIO_PERIOD, Counted, IDLE, KEY, Kind, Load, MOST_NOTES, Machine, Room,
    SPARE, Span, TURNS, Thread, WEIGHTS, run,
};
use columen_rt::arch::x86_64::counter;
use std::io::{self, Read as _, Write as _};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Duration;

type Error = Box<dyn std::error::Error>;

/// How a load runs here.
struct Way {
    name: &'static str,
    load: Load,
    /// Whether the audio thread is in the lane.
    declared: bool,
    /// Whether a thread stays on the core the table names; else it is
    /// on any that a load uses.
    held: bool,
    /// Whether Laminar is told to be bad for it ([`BAD`]).
    bad: bool,
}

const fn way(name: &'static str, load: Load, declared: bool, held: bool) -> Way {
    Way {
        name,
        load,
        declared,
        held,
        bad: false,
    }
}

const WAYS: [Way; 9] = [
    way("audio", AUDIO, true, true),
    way("audio-undeclared", AUDIO, false, true),
    way("key", KEY, true, true),
    way("key-free", KEY, true, false),
    // The control: the rules have to find it.
    Way {
        bad: true,
        ..way("key-bad", KEY, true, true)
    },
    way("weights", WEIGHTS, true, true),
    way("weights-free", WEIGHTS, true, false),
    way("turns", TURNS, true, true),
    way("idle", IDLE, true, true),
];

/// What makes Laminar bad for whoever sleeps, with all of the load in
/// the realtime class at one priority, where it takes turns and asks
/// nothing else: slices of a tenth of a second, in ticks of the
/// statistics clock (127 in a second), however many wait.
const BAD: [(&str, &str); 2] = [("kern.sched.slice", "13"), ("kern.sched.slice_min", "13")];

/// The `nice` value for a weight, and what Laminar's table
/// (`laminar_nice_weight` in sched_laminar.c) has for it: the ones
/// nearest to twice and four times that of nought.
const fn nice(weight: u32) -> (i32, u32) {
    match weight {
        1 => (0, 1024),
        2 => (-3, 1991),
        _ => (-6, 3906),
    }
}

/// The processes have so long to be there before all begin, in
/// microseconds.
const BEFORE: u64 = 1_000_000;
/// How long after the end the notes are said, as the cells do.
const AFTER: u64 = 100_000;

struct Process {
    rate: u64,
}

impl Machine for Process {
    fn now(&self) -> u64 {
        counter()
    }

    fn sleep(&self, until: u64) {
        let left = u128::from(until.saturating_sub(counter()));
        let nanos = left * 1_000_000_000 / u128::from(self.rate);
        if nanos > 0 {
            std::thread::sleep(Duration::from_nanos(nanos.try_into().unwrap_or(u64::MAX)));
        }
    }
}

/// What a process is told, as words of its command line.
struct Told {
    way: usize,
    number: usize,
    span: Span,
    lane: bool,
}

fn number<T: std::str::FromStr>(word: Option<&String>) -> Result<T, Error> {
    let word = word.ok_or("a word is missing")?;
    word.parse()
        .map_err(|_| format!("no number: {word}").into())
}

fn sysctl(name: &str) -> Result<String, Error> {
    let out = Command::new("sysctl").args(["-n", name]).output()?;
    if !out.status.success() {
        return Err(format!("no sysctl {name}").into());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

/// Be one thread, and say what it noted.
fn thread(told: &Told) -> Result<(), Error> {
    let way = WAYS.get(told.way).ok_or("no such load")?;
    let threads = way.load.threads;
    let thread: Thread = *threads.get(told.number).ok_or("no such thread")?;
    let cores = if way.held || thread.core == SPARE {
        thread.core..thread.core + 1
    } else {
        0..SPARE
    };
    system::hold(cores)?;
    // The weights are those of this load alone.
    let (value, weight) = nice(thread.weight);
    let went = system::nice(value);
    if told.lane {
        // In a try there may be no right to it.
        went?;
    }
    #[cfg(target_os = "freebsd")]
    if way.bad && thread.kind != Kind::Stall {
        system::take_turns()?;
    }
    // Open until the end: with it the promise goes.
    let lane = if thread.kind == Kind::Audio && way.declared && told.lane {
        Some(system::declare(AUDIO_BUDGET, AUDIO_PERIOD)?)
    } else {
        None
    };
    // Written once, so that no note is the first in its page.
    let mut pairs = vec![(1, 1); MOST_NOTES];
    let mut notes = Room::over(&mut pairs);
    let machine = Process {
        rate: told.span.rate,
    };
    if counter() >= told.span.start {
        return Err("it is there too late".into());
    }
    let number = u64::try_from(told.number)?;
    let Counted { off, short } = run(&machine, (number, thread), told.span, &mut notes);
    drop(lane);
    let after = told.span.counts(AFTER);
    machine.sleep(told.span.end.saturating_add(after));

    let mut out = io::BufWriter::new(io::stdout().lock());
    writeln!(out, "w {number:x} {weight:x}")?;
    for (at, length) in notes.pairs() {
        writeln!(out, "s {number:x} {at:x} {length:x}")?;
    }
    writeln!(out, "t {number:x} {off:x} {:x} {short:x}", notes.lost())?;
    out.flush()?;
    Ok(())
}

/// Give the kernel a value, and have the one it had.
fn set(name: &str, value: &str) -> Result<String, Error> {
    let had = sysctl(name)?;
    let word = format!("{name}={value}");
    let went = Command::new("sysctl")
        .arg(&word)
        .stdout(Stdio::null())
        .status()?;
    if !went.success() || sysctl(name)? != value {
        return Err(format!("not to be set: {word}").into());
    }
    Ok(had)
}

/// Values of the kernel's that go back to what they were.
struct Changed(Vec<(&'static str, String)>);

impl Changed {
    fn to(values: &[(&'static str, &str)]) -> Result<Changed, Error> {
        let mut changed = Changed(Vec::new());
        for (name, value) in values {
            changed.0.push((name, set(name, value)?));
        }
        Ok(changed)
    }

    fn back(&mut self) -> Result<(), Error> {
        while let Some((name, had)) = self.0.pop() {
            set(name, &had)?;
        }
        Ok(())
    }
}

/// Processes that do not outlast this one's interest in them.
struct Children(Vec<Child>);

impl Drop for Children {
    fn drop(&mut self) {
        for child in &mut self.0 {
            // One that has ended is not there to be stopped.
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Run a load, and pass on what its threads say.
fn load(way: usize, rate: u64, millis: Option<u64>, lane: bool) -> Result<(), Error> {
    let what = WAYS.get(way).ok_or("no such load")?;
    let own = std::env::current_exe()?;
    let mut span = Span {
        rate,
        start: 0,
        end: 0,
    };
    span.start = counter().saturating_add(span.counts(BEFORE));
    let long = millis.unwrap_or(what.load.millis);
    span.end = span
        .start
        .saturating_add(span.counts(long.saturating_mul(1000)));
    println!("run {} {rate:x} {long:x}", what.name);
    let mut children = Children(Vec::new());
    for number in 0..what.load.threads.len() {
        let words = [
            "--thread".to_owned(),
            way.to_string(),
            number.to_string(),
            rate.to_string(),
            span.start.to_string(),
            span.end.to_string(),
            lane.to_string(),
        ];
        let child = Command::new(&own)
            .args(words)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        children.0.push(child);
    }
    for (number, child) in children.0.iter_mut().enumerate() {
        let mut said = String::new();
        let out = child.stdout.as_mut().ok_or("no output")?;
        out.read_to_string(&mut said)?;
        if !child.wait()?.success() {
            return Err(format!("{}: thread {number} failed", what.name).into());
        }
        io::stdout().write_all(said.as_bytes())?;
    }
    println!("ran {}", what.name);
    Ok(())
}

/// Counts of the time counter in a second, where the kernel does not
/// say.
fn measured() -> u64 {
    let (from, since) = (counter(), std::time::Instant::now());
    std::thread::sleep(Duration::from_millis(200));
    let (counts, nanos) = (counter().saturating_sub(from), since.elapsed().as_nanos());
    let rate = u128::from(counts) * 1_000_000_000 / nanos.max(1);
    u64::try_from(rate).unwrap_or(0)
}

fn all(words: &[String]) -> Result<(), Error> {
    let (mut millis, mut trying) = (None, false);
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--millis" => millis = Some(number(words.next())?),
            "--try" => trying = true,
            _ => return Err("columen-loads-laminar [--millis N] [--try]".into()),
        }
    }
    let scheduler = sysctl("kern.sched.name").unwrap_or_else(|_| "unknown".to_owned());
    let lane = scheduler.eq_ignore_ascii_case("laminar");
    if !lane && !trying {
        return Err(format!("the scheduler is {scheduler}, not Laminar").into());
    }
    println!("scheduler {scheduler}");
    let rate = if lane {
        println!("kernel {}", sysctl("kern.version")?.replace('\n', " "));
        // A sleep ends when it is to, and not with others'.
        set("kern.timecounter.alloweddeviation", "0")?;
        sysctl("machdep.tsc_freq")?.parse()?
    } else {
        measured()
    };
    for (n, way) in WAYS.iter().enumerate() {
        let bad = if way.bad && lane { &BAD[..] } else { &[] };
        let mut changed = Changed::to(bad)?;
        load(n, rate, millis, lane)?;
        changed.back()?;
    }
    println!("loads done");
    Ok(())
}

fn main() -> ExitCode {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let went = match words.split_first() {
        Some((first, rest)) if first == "--thread" => (|| {
            let span = Span {
                rate: number(rest.get(2))?,
                start: number(rest.get(3))?,
                end: number(rest.get(4))?,
            };
            thread(&Told {
                way: number(rest.first())?,
                number: number(rest.get(1))?,
                span,
                lane: number(rest.get(5))?,
            })
        })(),
        _ => all(&words),
    };
    match went {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("columen-loads-laminar: {why}");
            ExitCode::FAILURE
        }
    }
}

/// What the kernel is asked for.
mod system {
    use std::fs::File;
    use std::io;
    use std::ops::Range;
    use std::os::fd::AsRawFd as _;

    fn went(answer: i32) -> io::Result<()> {
        if answer == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(not(target_os = "freebsd"))]
    use libc::cpu_set_t as Set;
    #[cfg(target_os = "freebsd")]
    use libc::cpuset_t as Set;

    /// Run on these cores and no other.
    pub fn hold(cores: Range<u32>) -> io::Result<()> {
        // SAFETY: a set of processors is an array of integers, for
        // which nought is a value.
        let mut set: Set = unsafe { std::mem::zeroed() };
        for core in cores {
            let core = usize::try_from(core).unwrap_or(usize::MAX);
            // SAFETY: the cores are of the table and below the four
            // there are, so within the set.
            unsafe { libc::CPU_SET(core, &mut set) };
        }
        let size = size_of_val(&set);
        #[cfg(target_os = "freebsd")]
        // SAFETY: the set is as long as is said, and minus one is this
        // process.
        let answer = unsafe {
            libc::cpuset_setaffinity(
                libc::CPU_LEVEL_WHICH,
                libc::CPU_WHICH_PID,
                -1,
                size,
                &raw const set,
            )
        };
        #[cfg(not(target_os = "freebsd"))]
        // SAFETY: the set is as long as is said, and nought is this
        // thread.
        let answer = unsafe { libc::sched_setaffinity(0, size, &raw const set) };
        went(answer)
    }

    /// This process's `nice` value.
    pub fn nice(value: i32) -> io::Result<()> {
        // SAFETY: it takes three numbers; nought is this process.
        went(unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, value) })
    }

    /// Into the realtime class, at the priority all have there.
    #[cfg(target_os = "freebsd")]
    pub fn take_turns() -> io::Result<()> {
        let mut to = libc::rtprio {
            type_: libc::RTP_PRIO_REALTIME,
            prio: 10,
        };
        // SAFETY: it reads the class and priority it is pointed to, and
        // nought is this process.
        went(unsafe { libc::rtprio(libc::RTP_SET, 0, &raw mut to) })
    }

    /// `struct lam_lane_req` of sched_laminar.c, in microseconds.
    #[repr(C)]
    struct Request {
        budget: u64,
        period: u64,
    }

    /// `LAMIOC_SPONSOR`, `_IOW('L', 1, struct lam_lane_req)`.
    const SPONSOR: u32 = 0x8010_4c01;
    const _: () = assert!(size_of::<Request>() == 0x10);

    /// Put this thread into the deadline lane until the file is closed.
    pub fn declare(budget: u64, period: u64) -> io::Result<File> {
        let lane = File::options()
            .read(true)
            .write(true)
            .open("/dev/laminar")?;
        let request = Request { budget, period };
        // SAFETY: the file is open, and the request is what the call of
        // this number reads.
        let answer = unsafe { libc::ioctl(lane.as_raw_fd(), SPONSOR.into(), &raw const request) };
        went(answer)?;
        Ok(lane)
    }
}
