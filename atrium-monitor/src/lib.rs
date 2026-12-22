//! System Monitor's model (docs/spec/system-monitor.md §4): the rows of the
//! Apps tab made from two `Usage` answers, their sorting and selection, and
//! the System tab from two machine samples. The window is in [`ui`]; the
//! binary asks portcullisd and reads the sysctls.

pub mod ui;

use atrium_sysstats::Sample;
use portcullis_ipc::AppUsage;

/// Most rows the window keeps (portcullisd sends at most 256).
pub const MAX_ROWS: usize = 256;
/// Most bytes of an app's name shown.
pub const MAX_NAME: usize = 64;

/// One `Usage` answer and when it came, in monotonic nanoseconds.
#[derive(Debug, Clone, Default)]
pub struct Reading {
    pub at_ns: u64,
    pub apps: Vec<AppUsage>,
    pub truncated: bool,
}

/// One row of the Apps tab.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub instance: String,
    /// The app's own name; when two rows share one, its registry app id
    /// follows in brackets, since a name is only what a manifest says.
    pub name: String,
    pub app_id: String,
    /// "Personal" when the app is in no persona.
    pub persona: String,
    /// Out of all cores; `None` until two readings agree on the instance.
    pub cpu: Option<f32>,
    pub memory: Option<u64>,
    pub running: Option<u64>,
    pub windowed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Name,
    Persona,
    Cpu,
    Memory,
    Running,
}

impl Column {
    pub const ALL: [Column; 5] = [Column::Name, Column::Persona, Column::Cpu, Column::Memory, Column::Running];

    pub fn title(self) -> &'static str {
        match self {
            Column::Name => "App",
            Column::Persona => "Persona",
            Column::Cpu => "CPU",
            Column::Memory => "Memory",
            Column::Running => "Running",
        }
    }

    /// Numbers start with the largest first; words from A.
    pub fn starts_descending(self) -> bool {
        matches!(self, Column::Cpu | Column::Memory | Column::Running)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sort {
    pub by: Column,
    pub descending: bool,
}

impl Default for Sort {
    fn default() -> Sort {
        Sort { by: Column::Cpu, descending: true }
    }
}

impl Sort {
    /// A press on `c`'s heading: the other way if it is the sort already.
    pub fn press(self, c: Column) -> Sort {
        if self.by == c {
            Sort { by: c, descending: !self.descending }
        } else {
            Sort { by: c, descending: c.starts_descending() }
        }
    }
}

/// `s` with no control or bidi characters, at most [`MAX_NAME`] bytes: a
/// name comes from an app's own manifest.
pub fn shown_name(s: &str) -> String {
    let mut o = String::new();
    for c in s.chars().filter(|c| !c.is_control() && !atrium_chrome::is_bidi_control(*c)) {
        if o.len() + c.len_utf8() > MAX_NAME {
            o.push('…');
            break;
        }
        o.push(c);
    }
    o
}

/// The Apps tab.
#[derive(Debug, Clone, Default)]
pub struct Table {
    last: Option<Reading>,
    pub rows: Vec<Row>,
    pub truncated: bool,
    pub sort: Sort,
    /// The chosen row's instance; it goes when the instance does.
    pub selected: Option<String>,
}

impl Table {
    /// Take a new reading: CPU % from the change since the last one.
    pub fn read(&mut self, r: Reading, cores: u32) {
        let before = self.last.as_ref();
        let wall = before.and_then(|b| r.at_ns.checked_sub(b.at_ns)).unwrap_or(0);
        self.rows = r.apps.iter().take(MAX_ROWS).map(|a| {
            let was = before.and_then(|b| b.apps.iter().find(|p| p.instance == a.instance)).and_then(|p| p.cpu_ns);
            Row {
                instance: a.instance.clone(),
                name: shown_name(&a.name),
                app_id: shown_name(&a.app_id),
                persona: a.persona.as_deref().map(shown_name).unwrap_or_else(|| "Personal".into()),
                cpu: atrium_sysstats::cpu_percent(was, a.cpu_ns, wall, cores),
                memory: a.memory_bytes,
                running: a.running_secs,
                windowed: a.windowed,
            }
        }).collect();
        let names: Vec<String> = self.rows.iter().map(|r| r.name.clone()).collect();
        for row in &mut self.rows {
            if names.iter().filter(|n| **n == row.name).count() > 1 {
                row.name = format!("{} ({})", row.name, row.app_id);
            }
        }
        self.truncated = r.truncated || r.apps.len() > MAX_ROWS;
        if let Some(s) = &self.selected {
            if !self.rows.iter().any(|row| &row.instance == s) {
                self.selected = None;
            }
        }
        self.last = Some(r);
        self.order();
    }

    /// Sort the rows; an unknown value is always last, and ties go by name.
    pub fn order(&mut self) {
        let Sort { by, descending } = self.sort;
        self.rows.sort_by(|a, b| {
            use std::cmp::Ordering::*;
            let o = match by {
                Column::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                Column::Persona => a.persona.to_lowercase().cmp(&b.persona.to_lowercase()),
                Column::Cpu => match (a.cpu, b.cpu) {
                    (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Equal),
                    (Some(_), None) => return Less,
                    (None, Some(_)) => return Greater,
                    (None, None) => Equal,
                },
                Column::Memory | Column::Running => {
                    let (x, y) = if by == Column::Memory { (a.memory, b.memory) } else { (a.running, b.running) };
                    match (x, y) {
                        (Some(x), Some(y)) => x.cmp(&y),
                        (Some(_), None) => return Less,
                        (None, Some(_)) => return Greater,
                        (None, None) => Equal,
                    }
                }
            };
            let o = if descending { o.reverse() } else { o };
            o.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())).then_with(|| a.instance.cmp(&b.instance))
        });
    }

    pub fn sort_by(&mut self, c: Column) {
        self.sort = self.sort.press(c);
        self.order();
    }

    pub fn chosen(&self) -> Option<&Row> {
        let s = self.selected.as_ref()?;
        self.rows.iter().find(|r| &r.instance == s)
    }

    /// Move the selection `by` rows, starting at the top.
    pub fn step(&mut self, by: isize) {
        if self.rows.is_empty() {
            return;
        }
        let at = self.selected.as_ref().and_then(|s| self.rows.iter().position(|r| &r.instance == s));
        let next = match at {
            None => if by < 0 { self.rows.len() - 1 } else { 0 },
            Some(i) => i.saturating_add_signed(by).min(self.rows.len() - 1),
        };
        self.selected = Some(self.rows[next].instance.clone());
    }

    /// The whole CPU and memory of the listed apps.
    pub fn totals(&self) -> (Option<f32>, Option<u64>) {
        let cpu: Vec<f32> = self.rows.iter().filter_map(|r| r.cpu).collect();
        let mem: Vec<u64> = self.rows.iter().filter_map(|r| r.memory).collect();
        ((!cpu.is_empty()).then(|| cpu.iter().sum::<f32>().min(100.0)), (!mem.is_empty()).then(|| mem.iter().sum()))
    }
}

/// The System tab.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Machine {
    pub cpu: Option<f32>,
    pub cores: Vec<Option<f32>>,
    pub memory_total: Option<u64>,
    pub memory_used: Option<u64>,
    pub load: Option<[f64; 3]>,
    pub uptime: Option<u64>,
    pub temperatures: Vec<Option<f32>>,
    pub battery: Option<u8>,
}

impl Machine {
    /// From the sample before and the one now.
    pub fn of(before: Option<&Sample>, now: &Sample) -> Machine {
        let (cores, cpu) = match before {
            Some(b) => (atrium_sysstats::busy(&b.cp_times, &now.cp_times), atrium_sysstats::busy_all(&b.cp_times, &now.cp_times)),
            None => (vec![None; now.cp_times.len() / atrium_sysstats::CPUSTATES], None),
        };
        Machine {
            cpu: cpu.map(|c| c * 100.0),
            cores: cores.into_iter().map(|c| c.map(|c| c * 100.0)).collect(),
            memory_total: now.physmem,
            memory_used: now.physmem.zip(now.free_bytes).and_then(|(p, f)| p.checked_sub(f)),
            load: now.load,
            uptime: now.boot_secs,
            temperatures: now.temperatures.clone(),
            battery: now.battery,
        }
    }
}

/// `v` %, or "—".
pub fn percent_words(v: Option<f32>) -> String {
    match v {
        None => "—".into(),
        Some(v) if v > 0.0 && v < 0.1 => "<0.1%".into(),
        Some(v) => format!("{v:.1}%"),
    }
}

/// `n` bytes in words, or "—".
pub fn bytes_words(n: Option<u64>) -> String {
    match n {
        None => "—".into(),
        Some(n) if n < 1 << 20 => format!("{} KB", n.div_ceil(1024)),
        Some(n) if n < 1 << 30 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        Some(n) => format!("{:.2} GB", n as f64 / (1u64 << 30) as f64),
    }
}

/// `secs` as "3 h 4 min", or "—".
pub fn time_words(secs: Option<u64>) -> String {
    match secs {
        None => "—".into(),
        Some(s) if s < 60 => format!("{s} s"),
        Some(s) if s < 3600 => format!("{} min", s / 60),
        Some(s) if s < 86_400 => format!("{} h {} min", s / 3600, s % 3600 / 60),
        Some(s) => format!("{} d {} h", s / 86_400, s % 86_400 / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn app(instance: &str, name: &str, cpu_ns: Option<u64>, memory: Option<u64>) -> AppUsage {
        AppUsage {
            instance: instance.into(),
            app_id: format!("org.example.{name}"),
            name: name.into(),
            persona: None,
            running_secs: Some(60),
            cpu_ns,
            memory_bytes: memory,
            swap_bytes: None,
            read_bytes: None,
            write_bytes: None,
            net_rx: None,
            net_tx: None,
            windowed: true,
        }
    }

    #[test]
    fn cpu_comes_from_two_readings_of_the_same_instance() {
        let mut t = Table::default();
        t.read(Reading { at_ns: 0, apps: vec![app("a", "Mail", Some(0), Some(1 << 20)), app("b", "Files", Some(0), None)], truncated: false }, 2);
        assert!(t.rows.iter().all(|r| r.cpu.is_none()), "one reading: no CPU %");
        t.read(Reading { at_ns: 1_000_000_000, apps: vec![app("a", "Mail", Some(500_000_000), Some(1 << 20)), app("c", "Files", Some(900_000_000), None)], truncated: false }, 2);
        let mail = t.rows.iter().find(|r| r.name == "Mail").unwrap();
        assert_eq!(mail.cpu, Some(25.0));
        let files = t.rows.iter().find(|r| r.name == "Files").unwrap();
        assert_eq!(files.cpu, None, "a new instance has no CPU % yet");
        assert_eq!(t.rows[0].name, "Mail", "CPU first, unknown last");
    }

    #[test]
    fn sorting_keeps_unknowns_last_both_ways() {
        let mut t = Table::default();
        t.read(Reading { at_ns: 0, apps: vec![app("a", "b-app", None, Some(5)), app("b", "A-app", None, None), app("c", "c-app", None, Some(9))], truncated: false }, 1);
        t.sort_by(Column::Memory);
        let names: Vec<&str> = t.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["c-app", "b-app", "A-app"]);
        t.sort_by(Column::Memory);
        let names: Vec<&str> = t.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["b-app", "c-app", "A-app"], "ascending, unknown still last");
        t.sort_by(Column::Name);
        assert!(!t.sort.descending);
        assert_eq!(t.rows[0].name, "A-app", "names ignore case");
    }

    #[test]
    fn the_selection_follows_its_instance_and_goes_with_it() {
        let mut t = Table::default();
        t.read(Reading { at_ns: 0, apps: vec![app("a", "Mail", None, None), app("b", "Files", None, None)], truncated: false }, 1);
        t.step(1);
        let first = t.selected.clone().unwrap();
        t.step(1);
        t.step(1);
        assert_ne!(t.selected.as_ref(), Some(&first));
        let kept = t.selected.clone().unwrap();
        t.sort_by(Column::Name);
        assert_eq!(t.selected.as_ref(), Some(&kept), "sorting keeps it");
        let left: Vec<AppUsage> = vec![app(&first, "Other", None, None)];
        t.read(Reading { at_ns: 1, apps: left, truncated: false }, 1);
        assert_eq!(t.selected, None, "the instance ended");
    }

    #[test]
    fn two_apps_with_one_name_are_told_apart_by_their_ids() {
        let mut t = Table::default();
        let mut fake = app("b", "Mail", None, None);
        fake.app_id = "org.evil.mail".into();
        t.read(Reading { at_ns: 0, apps: vec![app("a", "Mail", None, None), fake, app("c", "Files", None, None)], truncated: false }, 1);
        let mut names: Vec<&str> = t.rows.iter().map(|r| r.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["Files", "Mail (org.evil.mail)", "Mail (org.example.Mail)"]);
    }

    #[test]
    fn names_from_manifests_are_cleaned_and_cut() {
        assert_eq!(shown_name("Ma\u{202e}il\n"), "Mail");
        let long = "x".repeat(200);
        let s = shown_name(&long);
        assert!(s.len() <= MAX_NAME + '…'.len_utf8() && s.ends_with('…'));
    }

    #[test]
    fn machine_from_two_samples() {
        let a = Sample { cp_times: vec![0; 10], physmem: Some(8 << 30), free_bytes: Some(6 << 30), ..Sample::default() };
        let b = Sample { cp_times: vec![30, 0, 0, 0, 10, 0, 0, 0, 0, 40], ..a.clone() };
        let first = Machine::of(None, &a);
        assert_eq!(first.cpu, None);
        assert_eq!(first.cores, vec![None, None]);
        let m = Machine::of(Some(&a), &b);
        assert_eq!(m.cpu, Some(37.5));
        assert_eq!(m.cores, vec![Some(75.0), Some(0.0)]);
        assert_eq!(m.memory_used, Some(2 << 30));
        assert_eq!(Machine::of(None, &Sample::default()).memory_used, None, "unknown, not 0");
    }

    #[test]
    fn words() {
        assert_eq!(percent_words(None), "—");
        assert_eq!(percent_words(Some(0.05)), "<0.1%");
        assert_eq!(percent_words(Some(12.34)), "12.3%");
        assert_eq!(bytes_words(Some(3 << 20)), "3.0 MB");
        assert_eq!(time_words(Some(3725)), "1 h 2 min");
        assert_eq!(time_words(None), "—");
    }
}
