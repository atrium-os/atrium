#![deny(clippy::undocumented_unsafe_blocks)]

pub mod subresource;
pub mod srcset;
pub mod geometry;
pub mod artifact;
// ★ Re-exported rather than re-implemented: `crate::dom::…` and
// `crate::parse::…` resolve exactly as before, so extracting these cost no
// churn at the call sites — which is the point of doing it this way round.
pub use navigator_dom::{dom, parse, profile};
pub mod engine;
pub mod boa_impl;
pub mod fetch;
pub mod selector;
pub mod serve;
pub mod modmirror;
pub mod timing;

use dom::Script;
use engine::{ScriptEngine, ScriptSource};
use std::collections::HashSet;
use fetch::Fetcher;

pub struct Conversion {
    /// ★ What the NORMALIZER will need and cannot fetch for itself: the
    /// document's stylesheets (with `@import` followed) and every image's
    /// intrinsic size and content address. Without these the normalizer
    /// emits a document with no styling and no images — which is exactly
    /// what the first corpus run through it looked like.
    pub subresources: subresource::Subresources,
    /// The TIER 2 artifact: the document after its scripts ran.
    pub html: String,
    /// ★ The TIER 1 artifact: the same document before any script ran.
    ///
    /// Kept because tier 2 is not a separate pipeline — it is tier 1's DOM
    /// plus whatever the scripts changed — so the fallback is already in
    /// hand and costs one extra serialization rather than a second parse.
    /// Holding it is what lets a POLICY choose per document instead of the
    /// converter deciding for everyone.
    pub html_tier1: String,
    /// ★ The scripts were deliberately NOT run (`convert_tier1`): this is
    /// the first-display artifact (legacy-web §5.4.5.7), published at tier 1
    /// whatever the document's scripts would have done, and replaced when the
    /// scripted conversion arrives.
    pub scripts_held: bool,
    pub engine: &'static str,
    pub elements_before: usize,
    /// Visible text (whitespace-collapsed) before and after scripts ran.
    pub text_before: usize,
    pub text_after: usize,
    /// ★ Set when the ORIGIN refused rather than served: a challenge page,
    /// not the site. `None` for an ordinary document.
    pub origin_refusal: Option<&'static str>,
    /// Document Profile v1 ceilings this document exceeds, if any.
    pub profile_violations: Vec<profile::Violation>,
    /// Removals refused by protected-subtree execution (experiment).
    pub removals_refused: u32,
    /// ★ What the page DOES when acted on, learned by running its JS as an
    /// oracle and discarding the result. Empty unless the engine was asked
    /// to explore.
    pub transitions: Vec<engine::Transition>,
    /// ★ Transitions that sibling elements share, recorded ONCE
    /// (legacy-web §5.4.5.6c). `transitions` holds only what no template
    /// covers; `expanded_transitions` gives the flat list.
    pub templates: Vec<engine::Template>,
    /// Interactive elements found — the denominator for `transitions`.
    pub interactive_found: u32,
    /// Per-element exploration coverage (legacy-web §5.4.5.6).
    pub coverage: Vec<engine::Interactive>,
    /// What exploration spent: handlers, probes, cuts, time.
    pub explore_stats: engine::ExploreStats,
    pub elements_after: usize,
    pub depth_after: usize,
    pub scripts_total: usize,
    /// ★ Scripts that use Media Source Extensions (fresco-video P3): a page
    /// whose videos a script feeds plays only in an engine island.
    pub mse_scripts: usize,
    pub external_total: usize,
    pub external_fetched: usize,
    pub external_failed: usize,
    /// ★ External scripts the same-origin gate refused (§5.4.1f): declared
    /// with another origin, so never fetched. Not counted as failed.
    pub external_refused: usize,
    pub scripts_run: usize,
    pub scripts_failed: usize,
    pub script_mutations: u64,
    pub errors: Vec<String>,
    pub missing: Vec<(String, u32)>,
    pub nulls: Vec<(String, u32)>,
    pub first_error: Option<String>,
    pub cause: Option<(String, String)>,
    pub verdict: Verdict,
    pub listeners_fired: u32,
    pub module_retries: u32,
    pub observers_registered: u32,
    pub mutation_records: u32,
    pub ce_upgrades: u32,
    pub history_writes: u32,
    pub history_refused: u32,
    pub events_dispatched: u32,
    pub event_listeners_run: u32,
    pub doc_writes: u32,
    pub doc_writes_refused: u32,
    pub injected_scripts_run: u32,
    pub injected_scripts_refused: u32,
    pub layout_reads: u32,
    /// Layout geometry (legacy-web §5.4.5.6e): observation only.
    pub geo: engine::GeoStats,
    pub timers_fired: u32,
    pub timers_dropped: u32,
    pub page_fetches: u32,
    pub page_fetch_failures: u32,
    pub page_blocked: u32,
    pub blocked_hosts: Vec<(String, u32)>,
    pub beacons_suppressed: u32,
    /// What pressing each consent control writes (`atrium-consent:<n>`).
    pub consents: Vec<Vec<String>>,
    /// Consent banners taken out of the document.
    pub banners_hidden: u32,
}

/// Parse, run the page's scripts once, and snapshot the result.
///
/// `base` is the document's own URL, needed to resolve `src` attributes.
/// External scripts are pulled through the `Fetcher` seam and run in document
/// order alongside inline ones.
pub fn convert_with(
    html: &str,
    base: Option<&str>,
    engine: &mut dyn ScriptEngine,
    fetcher: &mut dyn Fetcher,
) -> Conversion {
    // The CLI's convenience switch for the experiment; callers that want it
    // deterministically should use `convert_with_opts` and pass the flag.
    let protect = std::env::var("PRERENDER_PROTECT").ok().as_deref() == Some("1");
    convert_with_opts(html, base, engine, fetcher, protect)
}

/// `convert_with`, with the protected-subtree experiment under explicit
/// control rather than an environment variable.
///
/// ★ It is a PARAMETER because two tests toggling one env var in parallel
/// raced, and each saw the other's setting — a test that reads global
/// process state is not isolated, however careful it looks.
pub fn convert_with_opts(
    html: &str,
    base: Option<&str>,
    engine: &mut dyn ScriptEngine,
    fetcher: &mut dyn Fetcher,
    protect_parser_nodes: bool,
) -> Conversion {
    convert_impl(html, base, Some(engine), fetcher, protect_parser_nodes, Flow::ALONE, None)
}

/// Which artifact a progressive conversion has reached (§5.4.5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// The tier-1 conversion: parsed, no script run. First display.
    First,
    /// The scripts have settled (load, events, timers, the reader's sweep)
    /// and exploration has not started: the readable artifact
    /// (`artifact::emit_readable`). Its `transitions` are empty and
    /// `interactive_found` is 0, as a control conversion's are.
    Settled,
    /// Exploration is done: the transitions artifact
    /// (`artifact::emit_transitions`) is this conversion's.
    Done,
    /// ★ The first display's images (§5.4.5.7, the image-free first
    /// display): the `First` conversion again, its images now as `collect`
    /// writes them — those fetched so far, and (unless `complete`) the rest
    /// still pending. `artifact::emit_images` writes it; merged into the
    /// first artifact (`artifact::merge_images`), the complete one is the
    /// recording a tier-1 conversion that waited for its images writes.
    /// Comes between `First` and `Settled`, and only when the first
    /// artifact has an image pending.
    Images { complete: bool },
}

/// A partial `Stage::Images` is offered at most this often…
pub const IMAGES_EVERY: std::time::Duration = std::time::Duration::from_millis(250);
/// …and at most this many times: each one carries the whole list so far.
pub const MAX_PARTIAL_IMAGES: usize = 32;

/// ★★ A CONVERSION THAT NEVER MAKES A READER WAIT FOR THE WHOLE PIPELINE
/// (legacy-web §5.4.5.7). `on` is called in order as each artifact comes
/// to exist: the tier-1 conversion (no script fetched or run, and no image
/// fetched: each is `Pending`, `subresource::collect_first`); its images as
/// they arrive (`Stage::Images`, partial at most every `IMAGES_EVERY`, then
/// complete); the scripted conversion once its scripts settle, before
/// exploration; and the finished conversion. The tier-1 conversion's
/// fetches are remembered, so the scripted one does not pull a stylesheet
/// or an image twice. The returned conversion is the one
/// `convert_with_opts` would return, byte for byte in what it emits.
pub fn convert_progressive(
    html: &str,
    base: Option<&str>,
    engine: &mut dyn ScriptEngine,
    fetcher: &mut dyn Fetcher,
    protect_parser_nodes: bool,
    on: &mut dyn FnMut(Stage, &Conversion),
) -> Conversion {
    let mut first = {
        let _s = timing::span("first");
        convert_impl(html, base, None, fetcher, false, Flow { fresh: true, keep_after: true, defer_images: true }, None)
    };
    timing::checkpoint("first");
    on(Stage::First, &first);
    // ★ Then its images, as they arrive — before any script is fetched, so
    // the scripted conversion that follows finds every one in the memo and
    // is no later than it was when the first artifact waited for them.
    let pending = std::mem::take(&mut first.subresources.images);
    if pending.iter().any(|i| i.pending.is_some()) {
        let _s = timing::span("images");
        let dom = parse::parse(html);
        let (mut last, mut offered) = (std::time::Instant::now(), 0usize);
        let subs = subresource::collect_streaming(&dom, base, fetcher, &pending, &mut |now| {
            if offered >= MAX_PARTIAL_IMAGES || last.elapsed() < IMAGES_EVERY { return }
            first.subresources.images = now();
            on(Stage::Images { complete: false }, &first);
            (last, offered) = (std::time::Instant::now(), offered + 1);
        });
        first.subresources = subs;
        timing::mark("images");
        on(Stage::Images { complete: true }, &first);
    }
    drop(first);
    let full = {
        let mut settled = |c: &Conversion| { timing::mark("settled"); on(Stage::Settled, c) };
        convert_impl(html, base, Some(engine), fetcher, protect_parser_nodes,
                     Flow { fresh: false, keep_after: false, defer_images: false }, Some(&mut settled))
    };
    timing::mark("done");
    on(Stage::Done, &full);
    full
}

/// Whether a conversion starts the stopwatch and the fetch memo afresh, and
/// whether it leaves the memo for a conversion that follows it.
#[derive(Clone, Copy)]
struct Flow { fresh: bool, keep_after: bool, defer_images: bool }
impl Flow { const ALONE: Flow = Flow { fresh: true, keep_after: false, defer_images: false }; }

/// What a conversion knows before any script runs, and every assembly of
/// its result needs.
#[derive(Clone)]
struct Pre {
    html_tier1: String,
    scripts_held: bool,
    engine: &'static str,
    before: usize,
    text_before: usize,
    origin_refusal: Option<&'static str>,
    profile_violations: Vec<profile::Violation>,
    scripts_total: usize,
    mse_scripts: usize,
    ext: (usize, usize, usize),
    /// External scripts refused by the same-origin gate, and every refusal
    /// (imports included) by `cross-origin script <host>`.
    ext_refused: usize,
    script_refusals: Vec<(String, u32)>,
}

/// Whether a script uses Media Source Extensions: it constructs or tests a
/// `MediaSource` (or Safari's `ManagedMediaSource`) or adds a source buffer.
pub fn uses_mse(text: &str) -> bool {
    text.contains("addSourceBuffer") || text.contains("MediaSource.isTypeSupported") || text.contains("new MediaSource")
        || text.contains("ManagedMediaSource") || text.contains("window.MediaSource")
}

/// The run's outcome as a `Conversion`.
fn assemble(dom: &dom::Dom, rep: engine::RunReport, subresources: subresource::Subresources, pre: Pre) -> Conversion {
    let verdict = classify(rep.first_error.as_deref(), rep.cause.as_ref());
    Conversion {
        subresources,
        html: dom.serialize(),
        html_tier1: pre.html_tier1,
        scripts_held: pre.scripts_held,
        engine: pre.engine,
        elements_before: pre.before,
        text_before: pre.text_before,
        origin_refusal: pre.origin_refusal,
        profile_violations: pre.profile_violations,
        text_after: dom.visible_text(dom.root()).split_whitespace()
            .map(str::len).sum::<usize>(),
        removals_refused: dom.removals_refused,
        transitions: rep.transitions,
        templates: rep.templates,
        interactive_found: rep.interactive_found,
        coverage: rep.coverage,
        explore_stats: rep.explore_stats,
        elements_after: dom.element_count(),
        depth_after: dom.max_depth(),
        scripts_total: pre.scripts_total,
        mse_scripts: pre.mse_scripts,
        external_total: pre.ext.0,
        external_fetched: pre.ext.1,
        external_failed: pre.ext.2,
        external_refused: pre.ext_refused,
        scripts_run: rep.scripts_run,
        scripts_failed: rep.scripts_failed,
        script_mutations: dom.script_mutations,
        listeners_fired: rep.listeners_fired,
        module_retries: rep.module_retries,
        observers_registered: rep.observers_registered,
        mutation_records: rep.mutation_records,
        ce_upgrades: rep.ce_upgrades,
        history_writes: rep.history_writes,
        history_refused: rep.history_refused,
        events_dispatched: rep.events_dispatched,
        event_listeners_run: rep.event_listeners_run,
        doc_writes: rep.doc_writes,
        doc_writes_refused: rep.doc_writes_refused,
        injected_scripts_run: rep.injected_scripts_run,
        injected_scripts_refused: rep.injected_scripts_refused,
        layout_reads: rep.layout_reads,
        geo: rep.geo,
        timers_fired: rep.timers_fired,
        timers_dropped: rep.timers_dropped,
        page_fetches: rep.page_fetches,
        page_fetch_failures: rep.page_fetch_failures,
        // ★ The script gate's refusals are page-network refusals in every
        // report, so a measurement that counts one counts the other.
        page_blocked: rep.page_blocked + pre.script_refusals.iter().map(|(_, n)| n).sum::<u32>(),
        blocked_hosts: {
            let mut b = pre.script_refusals.clone();
            b.extend(rep.blocked_hosts);
            b
        },
        beacons_suppressed: rep.beacons_suppressed,
        consents: rep.consents,
        banners_hidden: rep.banners_hidden,
        verdict,
        missing: rep.missing,
        first_error: rep.first_error,
        cause: rep.cause,
        nulls: rep.nulls,
        errors: rep.errors,
    }
}

/// ★ TIER 1, FOR FIRST DISPLAY (legacy-web §5.4.5.7): parse, collect the
/// stylesheets and image sizes the parsed document names, serialize. No
/// script is fetched or run, so nothing here waits for the page's code;
/// the scripted conversion follows and replaces it.
pub fn convert_tier1(html: &str, base: Option<&str>, fetcher: &mut dyn Fetcher) -> Conversion {
    convert_impl(html, base, None, fetcher, false, Flow::ALONE, None)
}

fn convert_impl(
    html: &str,
    base: Option<&str>,
    mut engine: Option<&mut dyn ScriptEngine>,
    fetcher: &mut dyn Fetcher,
    protect_parser_nodes: bool,
    flow: Flow,
    mut settled: Option<&mut dyn FnMut(&Conversion)>,
) -> Conversion {
    let scripts_held = engine.is_none();
    // A conversion's fetches are its own (see `subresource::forget_fetched`).
    if flow.fresh {
        subresource::forget_fetched();
        timing::reset();
    }
    let parse_span = timing::span("html.parse");
    let mut dom = parse::parse(html);
    let before = dom.element_count();
    // ★ THE QUESTION TIER 2 ACTUALLY HAS TO ANSWER is not "did the scripts
    // run" but "is the artifact better than the raw HTML". Text length
    // before and after is the cheapest honest proxy: a converter that runs
    // everything cleanly and produces no more content than the parser did is
    // not earning its cost.
    let text_before = dom.visible_text(dom.root()).split_whitespace()
        .map(str::len).sum::<usize>();
    let html_tier1 = dom.serialize();
    // ★ Checked on the PARSED document, before scripts run. A profile
    // violation is a property of what was served, not of what our conversion
    // made of it.
    let profile_violations = profile::check(&dom, html.len());
    let origin_refusal = detect_origin_refusal(&dom);
    // ★ Say what is coming (§5.4.5.7, step 4): every stylesheet, image and
    // script the parsed document names, so a fetcher that can work in
    // parallel starts them now instead of one by one as each is asked for.
    // The order is the order they will be needed in: a conversion that
    // shows tier 1 first needs its sheets and images before any script.
    if flow.fresh {
        let (sheets, rest) = hints(&dom, base, scripts_held, flow.keep_after);
        for u in sheets { fetcher.hint(&u) }
        // ★ Cut A: a first display that does not wait for its images sizes
        // the ones the page leaves unsized from their headers, so their
        // first bytes are asked for next — after the stylesheets, ahead of
        // every image's body.
        if flow.defer_images { for u in header_hints(&dom, base) { fetcher.hint_header(&u) } }
        for u in rest { fetcher.hint(&u) }
    }
    // ★ Always recorded, because ANCHORING needs it too: a transition is
    // replayable against tier 1 only if its trigger came from the parser.
    // Protection is the separate, opt-in thing.
    dom.parser_nodes = dom.nodes.len() as dom::Handle;
    dom.protect_parser_nodes = protect_parser_nodes;
    drop(parse_span);

    let (mut ext_total, mut ext_ok, mut ext_fail) = (0, 0, 0);
    let mut fetch_errors: Vec<String> = vec![];
    // Mirror root for THIS conversion's module graph (see modmirror).
    //
    // ★ Per conversion, not per process: keyed only by pid, two conversions in
    // one process wrote the same mirrored paths and clobbered each other —
    // caught by two tests sharing a root, and it would equally affect any
    // caller converting more than one document in-process.
    static CONV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nth = CONV.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mirror_root = std::env::temp_dir()
        .join(format!("prerender-mods-{}-{nth}", std::process::id()));
    let _ = std::fs::create_dir_all(&mirror_root);
    let mirror_root = mirror_root.canonicalize().unwrap_or(mirror_root);
    let mut seen: HashSet<String> = HashSet::new();
    let mut scripts: Vec<ScriptSource> = vec![];
    let mut held = 0usize;
    let mut ext_refused = 0usize;
    // ★ Every script fetch goes through the same-origin gate (§5.4.1f):
    // declared scripts, modules and what they import.
    let mut gate = fetch::SameOriginScripts::new(&mut *fetcher, base);
    for s in dom::scripts_in_order(&dom) {
        if scripts_held { held += 1; continue }
        match s {
            Script::Inline { text, module, element } => {
                // An inline module is written into the document's own
                // directory in the mirror, so ITS relative imports resolve
                // exactly as the page intends.
                let path = if module {
                    base.and_then(|b| modmirror::mirror_path(&mirror_root, b))
                        .map(|p| p.with_file_name(format!("inline-{}.mjs", scripts.len())))
                        .and_then(|p| {
                            let _ = p.parent().map(std::fs::create_dir_all);
                            // pull in what the inline module imports
                            if let Some(b) = base {
                                if let Ok(bu) = url::Url::parse(b) {
                                    for spec in modmirror::scan_imports(&text) {
                                        if spec.starts_with('.') || spec.starts_with('/') {
                                            if let Ok(abs) = bu.join(&spec) {
                                                let _ = modmirror::mirror(&mut gate, abs.as_str(),
                                                    &mirror_root, &mut seen, 1, &mut fetch_errors);
                                            }
                                        }
                                    }
                                }
                            }
                            // ★ A failed mirror write used to yield None
                            // silently, and the inline module then ran with
                            // no path — failing later for a reason that had
                            // nothing to do with the page. Recorded instead.
                            match std::fs::write(&p, &text) {
                                Ok(()) => Some(p),
                                Err(e) => {
                                    fetch_errors.push(format!(
                                        "module mirror write failed for {}: {e}", p.display()));
                                    None
                                }
                            }
                        })
                } else { None };
                scripts.push(ScriptSource { text, module, path, element: Some(element) });
            }
            Script::External { href, module, element } => {
                ext_total += 1;
                match resolve(base, &href) {
                    None => { ext_fail += 1; fetch_errors.push(format!("unresolved src: {href}")); }
                    Some(abs) if !gate.allows(&abs) => {
                        // Refused before any byte is asked for, and counted.
                        ext_refused += 1;
                        let _ = gate.get(&abs);
                    }
                    Some(abs) => {
                        if module {
                            let _s = timing::span("module");
                            // A module and everything it imports, mirrored so
                            // Boa's loader can resolve relative specifiers.
                            match modmirror::mirror(&mut gate, &abs, &mirror_root,
                                                    &mut seen, 0, &mut fetch_errors) {
                                Some(path) => {
                                    ext_ok += 1;
                                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                                    scripts.push(ScriptSource { text, module: true, path: Some(path), element: Some(element) });
                                }
                                None => ext_fail += 1,
                            }
                        } else {
                            let _s = timing::span("script");
                            match gate.get(&abs) {
                                Ok(body) => { ext_ok += 1; scripts.push(ScriptSource { text: body, module, path: None, element: Some(element) }); }
                                Err(e) => { ext_fail += 1; fetch_errors.push(e); }
                            }
                        }
                    }
                }
            }
        }
    }

    let script_refusals = std::mem::take(&mut gate.refused);
    drop(gate);
    let pre = Pre {
        html_tier1, scripts_held, ext_refused, script_refusals,
        engine: engine.as_deref().map(|e| e.name()).unwrap_or("none"),
        before, text_before, origin_refusal, profile_violations,
        scripts_total: scripts.len() + held,
        mse_scripts: scripts.iter().filter(|s| uses_mse(&s.text)).count(),
        ext: (ext_total, ext_ok, ext_fail),
    };
    let mut rep = match engine.as_deref_mut() {
        Some(engine) => {
            engine.set_module_root(&mirror_root);
            engine.set_base_url(base);
            let _s = timing::span("js");
            match settled.as_deref_mut() {
                None => engine.run(&mut dom, &scripts),
                // ★ The readable artifact is assembled from the SETTLED
                // document, the way the final one is from the final
                // document: its subresources collected (through the same
                // memo, so nothing is fetched twice) and its measurements
                // those a control conversion reports.
                Some(cb) => engine.run_settled(&mut dom, &scripts, &mut |d, r| {
                    let subs = { let _s = timing::span("subresource"); subresource::collect(d, base, &mut *fetcher) };
                    let partial = engine::RunReport {
                        scripts_run: r.scripts_run, scripts_failed: r.scripts_failed,
                        ..engine::RunReport::default()
                    };
                    let c = { let _s = timing::span("serialize"); assemble(d, partial, subs, pre.clone()) };
                    cb(&c);
                }),
            }
        }
        None => engine::RunReport::default(),
    };
    // The fetch cache persists; the mirror is scratch for this conversion.
    let _ = std::fs::remove_dir_all(&mirror_root);
    rep.errors.extend(fetch_errors);
    // ★ Subresources are collected from the FINAL document — after scripts
    // ran — because that is the document the normalizer will be handed, and
    // a script may well have added the stylesheet or the image.
    let subresources = {
        let _s = timing::span("subresource");
        if flow.defer_images { subresource::collect_first(&dom, base, fetcher) } else { subresource::collect(&dom, base, fetcher) }
    };
    if !flow.keep_after { subresource::forget_fetched() }
    let _s = timing::span("serialize");
    assemble(&dom, rep, subresources, pre)
}

/// The URLs a conversion of `dom` will ask for, in the order it will:
/// stylesheets, then (tier 1 first) images and scripts, or (scripts first)
/// scripts and images. Scripts are left out of a tier-1 conversion that no
/// scripted one follows. At most 512, http(s) only, each once.
/// The images whose headers a first display will ask for: every `<img>`
/// that does not declare both its width and height, in document order,
/// http(s) only, each once, at most 512.
fn header_hints(dom: &dom::Dom, base: Option<&str>) -> Vec<String> {
    let mut seen = HashSet::new();
    dom.by_tag_anywhere("img").into_iter().filter(|&h| !subresource::declares_size(dom, h) && !subresource::invisible_img(dom, h))
        .filter_map(|h| subresource::fetch_src(dom, h).and_then(|(v, _)| resolve(base, &v)))
        .filter(|u| (u.starts_with("https://") || u.starts_with("http://")) && u.len() <= serve::MAX_URL && !u.contains(['\n', '\r']))
        .filter(|u| seen.insert(u.clone())).take(512).collect()
}

/// (the stylesheets, then everything else) — see `hints_in_order`.
fn hints(dom: &dom::Dom, base: Option<&str>, tier1_first: bool, scripted_follows: bool) -> (Vec<String>, Vec<String>) {
    let all = hints_in_order(dom, base, tier1_first, scripted_follows);
    let sheets: HashSet<String> = dom.by_tag_anywhere("link").into_iter()
        .filter(|&h| dom.attr(h, "rel").is_some_and(|r| r.split_ascii_whitespace().any(|x| x.eq_ignore_ascii_case("stylesheet"))))
        .filter_map(|h| dom.attr(h, "href").and_then(|v| resolve(base, v))).collect();
    let n = all.iter().take_while(|u| sheets.contains(*u)).count();
    let mut all = all;
    let rest = all.split_off(n);
    (all, rest)
}

fn hints_in_order(dom: &dom::Dom, base: Option<&str>, tier1_first: bool, scripted_follows: bool) -> Vec<String> {
    let attr_urls = |tag: &str, attr: &str, keep: &dyn Fn(navigator_dom::Handle) -> bool| -> Vec<String> {
        dom.by_tag_anywhere(tag).into_iter().filter(|&h| keep(h))
            .filter_map(|h| dom.attr(h, attr).and_then(|v| resolve(base, v))).collect()
    };
    let sheets = attr_urls("link", "href", &|h| dom.attr(h, "rel").is_some_and(|r| r.split_ascii_whitespace()
        .any(|x| x.eq_ignore_ascii_case("stylesheet"))));
    // A pixel is never fetched, so never hinted either.
    // The URL fetched: the `srcset` candidate picked for every reader, else `src`.
    let images: Vec<String> = dom.by_tag_anywhere("img").into_iter().filter(|&h| !subresource::invisible_img(dom, h))
        .filter_map(|h| subresource::fetch_src(dom, h).and_then(|(v, _)| resolve(base, &v))).collect();
    // ★ Only scripts the gate would fetch are hinted: a hint for a
    // cross-origin script would have fetchd's prefetcher fetch it anyway.
    let origin = base.and_then(|b| url::Url::parse(b).ok()).map(|u| u.origin());
    let scripts: Vec<String> = attr_urls("script", "src", &|_| true).into_iter()
        .filter(|u| fetch::script_allowed(origin.as_ref(), u)).collect();
    let order: Vec<Vec<String>> = match (tier1_first, scripted_follows) {
        (true, true) => vec![sheets, images, scripts],
        (true, false) => vec![sheets, images],
        (false, _) => vec![sheets, scripts, images],
    };
    let mut seen = HashSet::new();
    order.into_iter().flatten()
        .filter(|u| (u.starts_with("https://") || u.starts_with("http://")) && u.len() <= serve::MAX_URL && !u.contains(['\n', '\r']))
        .filter(|u| seen.insert(u.clone())).take(512).collect()
}

/// Resolve a `src` against the document base. Absolute URLs pass through;
/// protocol-relative and path-relative forms need the base, and without one
/// they are reported rather than guessed at.
fn resolve(base: Option<&str>, href: &str) -> Option<String> {
    let href = href.trim();
    if href.starts_with("http://") || href.starts_with("https://") {
        return Some(href.to_string());
    }
    let b = base?;
    let b = url::Url::parse(b).ok()?;
    b.join(href).ok().map(|u| u.to_string())
}

/// Back-compat: convert with no network and no base.
pub fn convert(html: &str, engine: &mut dyn ScriptEngine) -> Conversion {
    convert_with(html, None, engine, &mut fetch::NoNetwork)
}

/// What a document's conversion outcome tells us about OUR coverage.
///
/// ★ Only the FIRST failure is classified. Once a script has thrown, later
/// scripts may fail because the first one never defined what they use, so
/// counting every failure conflates one gap with its consequences.
///
/// ★★ This is a heuristic, not a browser diff. A true control runs the same
/// page in a real browser and compares; that is a much larger apparatus. The
/// label is therefore "likely", and the categories are chosen so the
/// uncertainty lands in `Unknown` rather than being hidden inside a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Verdict {
    /// Every script ran.
    #[default]
    Clean,
    /// The first failure is a gap in this converter.
    OurGap,
    /// The first failure is one a real browser would also hit — typically a
    /// site-wide bundle querying for elements absent from this page.
    BrowserToo,
    /// Cannot be attributed either way.
    Unknown,
}

fn classify(first: Option<&str>, cause: Option<&(String, String)>) -> Verdict {
    let Some(e) = first else { return Verdict::Clean };
    // An environment probe reporting that we are not a usable browser is, by
    // its own account, our gap.
    if e.contains("not supported in this browser") { return Verdict::OurGap; }
    // Unambiguously ours, whatever preceded them.
    if e.contains("is not defined")
        || e.contains("not a callable")
        || e.contains("SyntaxError")
        || e.contains("could not open file")
        || e.contains("bare module specifier")
        || e.contains("module pending")
    {
        return Verdict::OurGap;
    }
    // ★ For a null/undefined throw, the PROXIMATE CAUSE decides — the last
    // recorded event before it, not a document-wide tally. A tally let a miss
    // from an unrelated script outvote the real cause and misclassified a
    // genuine browser-too failure as ours.
    if e.contains("cannot convert 'null' or 'undefined'") {
        return match cause.map(|(k, _)| k.as_str()) {
            Some("no-match") => Verdict::BrowserToo,
            Some("missing") | Some("ours") => Verdict::OurGap,
            _ => Verdict::Unknown,
        };
    }
    Verdict::Unknown
}

// ── Measurement, and the policy that reads it ───────────────────────────
//
// ★ THE CONVERTER MEASURES; THE POLICY DECIDES. These are deliberately
// separate types. A converter that silently returned a different artifact
// than the one its scripts produced would be making a product judgement
// inside an instrument, and the judgement would be invisible to the caller
// and untestable on its own.

impl Conversion {
    /// Every transition the recording stands for: the plain ones, then each
    /// template's instances in order. What a consumer replays, and what a
    /// recorder without templates would have written (plus the predicted
    /// instances it could not reach).
    pub fn expanded_transitions(&self) -> Vec<engine::Transition> {
        let mut v = self.transitions.clone();
        for t in &self.templates {
            v.extend(t.instances.iter().filter_map(|i| t.expand(i)));
        }
        v
    }

    /// Fraction of the document's visible text that survived its scripts.
    /// 1.0 is unchanged, above 1.0 means content was added, below means lost.
    /// A document with no text to begin with returns 1.0: nothing was lost.
    pub fn text_retained(&self) -> f64 {
        if self.text_before == 0 { return 1.0 }
        self.text_after as f64 / self.text_before as f64
    }
}

/// Which artifact a policy chose, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// The pre-script document: content taken from the HTML alone.
    One,
    /// The prerendered document: scripts ran and their result was kept.
    Two,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierDecision {
    pub tier: Tier,
    /// Why this tier, in words meant for a report rather than a log.
    pub reason: &'static str,
}

/// ★ NEVER EMIT AN ARTIFACT WORSE THAN THE INPUT.
///
/// Running a page's scripts is not automatically an improvement. Measured
/// over 84 scripted documents: 19 gained visible text, 63 were unchanged, and
/// 2 came out WORSE — bbc.co.uk runs all 70 of its scripts clean and drops
/// from 2,825 visible words to 970, because it is a hydrating app whose first
/// act is to tear down server-rendered content and whose re-render never
/// arrives (its data is cross-origin and refused, its chunks come from
/// dynamic import). For a document like that, tier 1 is the better artifact.
///
/// This is a FLOOR, not a quality check. A page that replaces good content
/// with an equal volume of worse content passes it, and it is named as a
/// floor so it is not trusted as more.
#[derive(Debug, Clone, Copy)]
pub struct TierPolicy {
    /// Minimum fraction of visible text a conversion must retain to be kept.
    ///
    /// The corpus separates cleanly: the one catastrophic case retains 0.346
    /// and the only other loss retains 0.996 (38 characters, noise). Any
    /// value between those two behaves identically here, so this default is
    /// chosen with margin on both sides rather than tuned — and it is the
    /// number an operator should expect to set deliberately.
    pub min_text_retained: f64,
    /// Documents with less visible text than this are exempt: an app shell
    /// that is empty before and after has not lost anything, and a ratio
    /// computed over a handful of characters is noise.
    pub text_floor: usize,
}

impl Default for TierPolicy {
    fn default() -> Self {
        Self { min_text_retained: 0.80, text_floor: 200 }
    }
}

impl TierPolicy {
    pub fn decide(&self, c: &Conversion) -> TierDecision {
        if c.scripts_held {
            return TierDecision { tier: Tier::One, reason: "first display: scripts not run yet" };
        }
        if c.scripts_total == 0 {
            return TierDecision { tier: Tier::One, reason: "no scripts to run" };
        }
        if c.text_before < self.text_floor {
            return TierDecision {
                tier: Tier::Two,
                reason: "too little text to judge; nothing to protect",
            };
        }
        if c.text_retained() < self.min_text_retained {
            return TierDecision {
                tier: Tier::One,
                reason: "conversion removed reader-visible content",
            };
        }
        TierDecision { tier: Tier::Two, reason: "conversion retained the content" }
    }

    /// The artifact this policy would publish, with the decision that chose
    /// it. Returning both is deliberate: the choice must travel WITH the
    /// bytes, or a reader cannot tell which pipeline produced what they see.
    pub fn artifact<'a>(&self, c: &'a Conversion) -> (&'a str, TierDecision) {
        let d = self.decide(c);
        (match d.tier { Tier::One => &c.html_tier1, Tier::Two => &c.html }, d)
    }
}

pub use engine::{Effect, Instance, Template, Transition};

/// ★ A CHALLENGE PAGE IS NOT THE SITE, and converting one produces an
/// artifact that looks like a successful conversion of a document reading
/// "Just a moment...". Spec §5.4.1b: surface the refusal instead.
///
/// ★★ THE RULE IS DELIBERATELY CONSERVATIVE, because the obvious version is
/// wrong: an article ABOUT CAPTCHAs contains the word "captcha", and a news
/// story about Cloudflare quotes its interstitial. So a marker alone never
/// decides. A challenge page is also EMPTY — it has no article behind it —
/// and requiring both means a real document can carry any of these phrases
/// without being mistaken for a wall.
fn detect_origin_refusal(dom: &dom::Dom) -> Option<&'static str> {
    const MARKERS: &[(&str, &str)] = &[
        ("just a moment", "interstitial challenge"),
        ("cf-browser-verification", "interstitial challenge"),
        ("cf_chl_", "interstitial challenge"),
        ("attention required!", "interstitial challenge"),
        ("checking your browser before", "interstitial challenge"),
        ("access to this page has been denied", "origin denied access"),
        ("access denied", "origin denied access"),
        ("you have been blocked", "origin denied access"),
        ("are you a robot", "bot check"),
        ("verify you are human", "bot check"),
        ("enable javascript and cookies to continue", "bot check"),
    ];
    // The whole point: a document with real content is not a wall, whatever
    // words it happens to contain.
    let visible = dom.visible_text(dom.root());
    if visible.split_whitespace().map(str::len).sum::<usize>() >= 200 {
        return None;
    }
    let hay = visible.to_ascii_lowercase();
    let title = dom.by_tag("title").first().map(|&h| dom.text_content(h))
        .unwrap_or_default().to_ascii_lowercase();
    for (needle, reason) in MARKERS {
        if title.contains(needle) || hay.contains(needle) {
            return Some(reason);
        }
    }
    None
}

#[cfg(test)]
mod w16_tests {
    use super::*;

    #[test]
    fn peek_range_bounds_and_report_line_guards() {
        assert_eq!(fetch::clamp_peek_range(10, usize::MAX - 2, 10), (10, 10));
        assert_eq!(fetch::clamp_peek_range(10, 4, usize::MAX), (4, 10));
        assert_eq!(fetch::clamp_peek_range(100, 10, 20), (10, 30));

        assert!(serve::checked_peek_bounds(0, 1, 10));
        assert!(!serve::checked_peek_bounds(0, 0, 10));
        assert!(!serve::checked_peek_bounds(usize::MAX, 1, 10));
        assert!(!serve::checked_peek_bounds(0, 1, serve::MAX_URL + 1));

        assert!(serve::is_report_line_bytes(b"R\tok"));
        assert!(serve::is_report_line_bytes(b"A1\trest"));
        assert!(!serve::is_report_line_bytes(b"\tbad"));
        assert!(!serve::is_report_line_bytes(b"ABC\tbad"));
        assert!(!serve::is_report_line_bytes(b"a\tbad"));
        assert!(!serve::is_report_line_bytes(b"NO_TAB"));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_clamp_peek_range_in_bounds_no_overflow() {
        let body_len: usize = kani::any();
        let start: usize = kani::any();
        let len: usize = kani::any();
        let (a, b) = fetch::clamp_peek_range(body_len, start, len);
        assert!(a <= b);
        assert!(b <= body_len);
    }

    #[kani::proof]
    fn prove_checked_peek_bounds_no_overflow() {
        let start: usize = kani::any();
        let len: usize = kani::any();
        let url_len: usize = kani::any();
        if serve::checked_peek_bounds(start, len, url_len) {
            assert!(url_len <= serve::MAX_URL);
            assert!(len > 0);
            let end = start.checked_add(len);
            assert!(end.is_some());
            assert!(end.unwrap() <= serve::MAX_PEEK);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_is_report_line_bytes_strict_tag() {
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        let raw = &buf[..len];
        if serve::is_report_line_bytes(raw) {
            assert!(raw.len() >= 2);
            assert!(raw[0].is_ascii_uppercase());
            assert!(raw[1] == b'\t' || (raw.len() >= 3 && raw[2] == b'\t'));
        }
    }
}
