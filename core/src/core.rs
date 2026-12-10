use crate::{
    __ToConsoleString, Backup, Outcome, Rewriter, SourceFile, Span, WarnFlags, Warning, config,
    framework::{self, Applicable, Postprocess, SourceFileSpanTestMap, SpanKind, ToImplementation},
    note, skill, source_warn, sqlite, util, warn,
};
use ansi_term::Style;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use elaborate::std::{
    env::{current_dir_wc, var_wc},
    fs::{OpenOptionsContext, write_wc},
    io::WriteContext,
    path::PathContext,
    process::CommandContext,
};
use heck::ToKebabCase;
use indexmap::IndexSet;
use indicatif::ProgressBar;
use itertools::{PeekNth, peek_nth};
use log::debug;
use once_cell::sync::OnceCell;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fmt::Display,
    io::IsTerminal,
    iter::Peekable,
    path::{Path, PathBuf},
    process::{Command, ExitCode, ExitStatus as StdExitStatus, Stdio},
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use strum::IntoEnumIterator;
use subprocess::{Exec, ExitStatus};

const DEFAULT_TIMEOUT: Duration = Duration::from_mins(1);

static CTRLC: AtomicBool = AtomicBool::new(false);

#[derive(Clone)]
pub(crate) struct Removal {
    pub span: Span,
    pub text: String,
    pub outcome: Outcome,
}

#[derive(Debug)]
enum MismatchKind {
    Missing,
    Unexpected,
}

impl Display for MismatchKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", format!("{self:?}").to_kebab_case())
    }
}

struct Mismatch {
    kind: MismatchKind,
    removal: Removal,
}

struct Context<'a> {
    opts: Necessist,
    root: Rc<PathBuf>,
    println: &'a dyn Fn(&dyn AsRef<str>),
    backend: Box<dyn framework::Interface>,
    progress: Option<&'a ProgressBar>,
}

impl Context<'_> {
    fn light(&self) -> LightContext<'_> {
        LightContext {
            opts: &self.opts,
            root: &self.root,
            println: self.println,
        }
    }
}

pub struct LightContext<'a> {
    pub opts: &'a Necessist,
    pub root: &'a Rc<PathBuf>,
    pub println: &'a dyn Fn(&dyn AsRef<str>),
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Default)]
pub struct Necessist {
    pub allow: Vec<Warning>,
    pub check_skill: Option<PathBuf>,
    pub default_config: bool,
    pub deny: Vec<Warning>,
    pub dump: bool,
    pub dump_candidate_counts: bool,
    pub dump_candidates: bool,
    pub filtered: bool,
    pub find_skill: bool,
    pub no_lines_or_columns: bool,
    pub no_local_functions: bool,
    pub no_sqlite: bool,
    pub quiet: bool,
    pub reset: bool,
    pub resume: bool,
    pub root: Option<PathBuf>,
    pub timeout: Option<u64>,
    pub verbose: bool,
    pub write: bool,
    pub source_files: Vec<PathBuf>,
    pub args: Vec<String>,
}

/// Necessist's main entrypoint.
///
/// Returns [`ExitCode::FAILURE`] if `--check-skill <PATH>` or `--find-skill` was passed and the
/// skill needs to be updated, and [`ExitCode::SUCCESS`] otherwise. Errors are the caller's to map
/// to an exit code.
// smoelius: The reason `framework` is not included as a field in `Necessist` is to avoid having
// to parameterize every function that takes a `Necessist` as an argument.
pub fn necessist<Identifier: Applicable + Display + IntoEnumIterator + ToImplementation>(
    opts: &Necessist,
    framework: framework::Auto<Identifier>,
) -> Result<ExitCode> {
    let opts = opts.clone();

    process_options(&opts)?;

    if let Some(check_skill_path) = &opts.check_skill {
        return skill::check(&opts, check_skill_path, opts.write).map(skill::Status::exit_code);
    }

    if opts.find_skill {
        return skill::find(opts.write).map(skill::Status::exit_code);
    }

    let root = opts
        .root
        .as_ref()
        .map_or_else(current_dir_wc, |path| {
            dunce::canonicalize(path)
                .with_context(|| format!("failed to canonicalize `{}`", path.display()))
        })
        .map(Rc::new)?;

    #[cfg(feature = "lock_root")]
    let _file: std::fs::File = lock_root(&root)?;

    let mut context = LightContext {
        opts: &opts,
        root: &root,
        println: &|_| {},
    };

    let println = |msg: &dyn AsRef<str>| {
        println!("{}", msg.as_ref());
    };

    if !opts.quiet {
        context.println = &println;
    }

    if opts.no_local_functions {
        warn(
            &context,
            Warning::OptionDeprecated,
            "--no-local-functions is now the default; hence, this option is deprecated",
            WarnFlags::empty(),
        )?;
    }

    let Some((backend, n_spans, source_file_span_test_map)) = prepare(&context, framework)? else {
        return Ok(ExitCode::SUCCESS);
    };

    let mut context = Context {
        opts,
        root,
        println: &|_| {},
        backend,
        progress: None,
    };

    if !context.opts.quiet {
        context.println = &println;
    }

    let progress =
        if var_wc("RUST_LOG").is_err() && !context.opts.quiet && std::io::stdout().is_terminal() {
            Some(ProgressBar::new(n_spans as u64))
        } else {
            None
        };

    let progress_println = |msg: &dyn AsRef<str>| {
        // SAFETY: This closure should only be called when `progress` is `Some`.
        // The unwrap is intentional - we want to panic if this invariant is violated.
        #[allow(clippy::unwrap_used)]
        progress.as_ref().unwrap().println(msg);
    };

    // Only set this function as the printer when `progress` exists
    if progress.is_some() {
        context.println = &progress_println;
        context.progress = progress.as_ref();
    }

    run(context, source_file_span_test_map).map(|()| ExitCode::SUCCESS)
}

#[allow(clippy::type_complexity)]
#[cfg_attr(dylint_lib = "supplementary", allow(commented_out_code))]
fn prepare<Identifier: Applicable + Display + IntoEnumIterator + ToImplementation>(
    context: &LightContext,
    framework: framework::Auto<Identifier>,
) -> Result<Option<(Box<dyn framework::Interface>, usize, SourceFileSpanTestMap)>> {
    if context.opts.default_config {
        default_config(context, context.root)?;
        return Ok(None);
    }

    let config = config::Toml::read(context, context.root)?;

    // An unfiltered `--dump` returns here, before a backend is resolved and before any source is
    // parsed, so it still works on a project whose framework cannot be determined or whose sources
    // no longer parse. `--dump --filtered` needs the candidates those steps produce, so it falls
    // through to the branch below.
    if context.opts.dump && !context.opts.filtered {
        let past_removals = past_removals_init_lazy(context)?;
        dump(context, &past_removals);
        return Ok(None);
    }

    let mut backend = backend_for_framework(context, framework)?;

    let paths = canonicalize_source_files(context)?;

    let (n_tests, source_file_span_test_map) = backend.parse(
        context,
        &config,
        &paths.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
    )?;

    let n_spans = source_file_span_test_map
        .values()
        .map(|span_test_maps| {
            span_test_maps
                .statement
                .values()
                .map(IndexSet::len)
                .sum::<usize>()
                + span_test_maps
                    .method_call
                    .values()
                    .map(IndexSet::len)
                    .sum::<usize>()
        })
        .sum();

    if context.opts.dump_candidates {
        dump_candidates(context, &source_file_span_test_map)?;
        return Ok(None);
    }

    if context.opts.dump_candidate_counts {
        dump_candidate_counts(context, &source_file_span_test_map);
        return Ok(None);
    }

    if context.opts.dump && context.opts.filtered {
        let past_removals = past_removals_init_lazy(context)?;
        dump_filtered(context, &past_removals, &source_file_span_test_map);
        return Ok(None);
    }

    // smoelius: Curious. The code used to look like:
    // ```
    //     (context.println)({
    //         let n_source_files = source_file_span_test_map.keys().len();
    //         &format!(
    //             ...
    //         )
    //     });
    // ```
    // But with Rust Edition 2024, that would cause the compiler to say:
    // ```
    // error[E0716]: temporary value dropped while borrowed
    //    --> core/src/core.rs:233:10
    //     |
    // 233 |            &format!(
    //     |   _________-^
    //     |  |__________|
    // 234 | ||             "{} candidates in {} test{} in {} source file{}",
    // 235 | ||             n_spans,
    // 236 | ||             n_tests,
    // ...   ||
    // 239 | ||             if n_source_files == 1 { "" } else { "s" }
    // 240 | ||         )
    //     | ||         ^
    //     | ||         |
    //     | ||_________temporary value is freed at the end of this statement
    //     |  |_________creates a temporary value which is freed while still in use
    //     |            borrow later used here
    //     |
    //     = note: consider using a `let` binding to create a longer lived value
    //     = note: this error originates in the macro `format` (in Nightly builds, run with -Z macro-backtrace for more info)
    // ```
    let n_source_files = source_file_span_test_map.keys().len();
    (context.println)(&format!(
        "{} candidates in {} test{} in {} source file{}",
        n_spans,
        n_tests,
        if n_tests == 1 { "" } else { "s" },
        n_source_files,
        if n_source_files == 1 { "" } else { "s" }
    ));

    Ok(Some((backend, n_spans, source_file_span_test_map)))
}

fn run(mut context: Context, source_file_span_test_map: SourceFileSpanTestMap) -> Result<()> {
    ctrlc::set_handler(|| CTRLC.store(true, Ordering::SeqCst))?;

    let past_removals = past_removals_init_lazy(&context.light())?;

    let mut past_removal_iter = past_removals.into_iter().peekable();

    for (source_file, span_test_maps) in source_file_span_test_map {
        let mut span_test_iter = peek_nth(span_test_maps.iter());

        let (mismatch, n) = skip_past_removals(&mut span_test_iter, &mut past_removal_iter);

        update_progress(&context, mismatch, n)?;

        if span_test_iter.peek().is_none() {
            continue;
        }

        (context.println)(&format!(
            "{}: dry running",
            util::strip_current_dir(&source_file).to_string_lossy()
        ));

        let result = context.backend.dry_run(&context.light(), &source_file);

        if let Err(error) = &result {
            source_warn(
                &context.light(),
                Warning::DryRunFailed,
                &source_file,
                &format!("dry run failed: {error:?}"),
                WarnFlags::empty(),
            )?;
        }

        if CTRLC.load(Ordering::SeqCst) {
            bail!("Ctrl-C detected");
        }

        if result.is_err() {
            let n = skip_present_spans(&context, span_test_iter)?;
            update_progress(&context, None, n)?;
            continue;
        }

        (context.println)(&format!(
            "{}: mutilating",
            util::strip_current_dir(&source_file).to_string_lossy()
        ));

        let mut instrumentation_backup =
            instrument_statements(&context, &source_file, &mut span_test_iter)?;

        loop {
            let (mismatch, n) = skip_past_removals(&mut span_test_iter, &mut past_removal_iter);

            update_progress(&context, mismatch, n)?;

            let Some((span, span_kind, test_names)) = span_test_iter.next() else {
                break;
            };

            if span_kind != SpanKind::Statement {
                drop(instrumentation_backup.take());
            }

            let text = span.source_text()?;

            let explicit_removal = instrumentation_backup.is_none()
                || span_kind != SpanKind::Statement
                || !context.backend.statement_is_instrumentable(span);

            let _explicit_backup = if explicit_removal {
                let replacement = if span_kind == SpanKind::Statement {
                    context.backend.statement_replacement(span)
                } else {
                    ""
                };
                let (_, explicit_backup) = span.replace(replacement)?;
                Some(explicit_backup)
            } else {
                None
            };

            let outcome =
                test_names
                    .into_iter()
                    .try_fold(Some(Outcome::Passed), |outcome, test_name| {
                        if outcome != Some(Outcome::Passed) {
                            return Ok(outcome);
                        }

                        let result = context.backend.exec(&context.light(), test_name, span)?;

                        match result {
                            Ok((exec, postprocess)) => {
                                // smoelius: Even if the removal is explicit (i.e., not with
                                // instrumentation), it doesn't hurt to set `NECESSIST_REMOVAL`.
                                let exec = exec.env("NECESSIST_REMOVAL", span.id());

                                perform_exec(&context, exec, postprocess)
                            }
                            Err(error) => {
                                assert!(
                                    explicit_removal,
                                    "instrumentation failed to build after it was verified to: \
                                     {error}"
                                );

                                Ok(Some(Outcome::Nonbuildable))
                            }
                        }
                    })?;

            if CTRLC.load(Ordering::SeqCst) {
                bail!("Ctrl-C detected");
            }

            if let Some(outcome) = outcome {
                emit(&mut context, span, &text, outcome)?;
            }

            update_progress(&context, None, 1)?;
        }
    }

    context.progress.map(ProgressBar::finish);

    Ok(())
}

pub trait IsSet {
    fn is_set(&self) -> bool;
}

impl IsSet for bool {
    fn is_set(&self) -> bool {
        *self
    }
}

impl<T> IsSet for Option<T> {
    fn is_set(&self) -> bool {
        self.is_some()
    }
}

macro_rules! incompatible {
    ($opts:ident, $x:ident, $($y:ident),+ $(,)?) => {
        // Compare the first option with every option that follows it.
        $(
            ensure!(
                !($opts.$x.is_set() && $opts.$y.is_set()),
                "--{} and --{} are incompatible",
                stringify!($x).to_kebab_case(),
                stringify!($y).to_kebab_case()
            );
        )+
        // Recurse on the remaining options.
        incompatible!($opts, $($y),+);
    };
    // Once only one option remains, there are no more pairs to check.
    ($opts:ident, $x:ident $(,)?) => {};
}

fn process_options(opts: &Necessist) -> Result<()> {
    // smoelius: These lists of incompatibilities are not exhaustive.
    incompatible!(
        opts,
        check_skill,
        default_config,
        dump,
        dump_candidates,
        dump_candidate_counts,
        find_skill,
        reset,
        resume
    );
    // smoelius: `--check-skill`, etc. cannot be passed with `--quiet`, because they output to the
    // console.
    incompatible!(
        opts,
        check_skill,
        dump,
        dump_candidates,
        dump_candidate_counts,
        find_skill,
        quiet
    );
    // smoelius: `--check-skill` and `--find-skill` cannot be passed with `--root`, because neither
    // requires source code.
    incompatible!(opts, check_skill, find_skill, root);
    // smoelius: `--dump`, etc. cannot be passed with `--no-sqlite`, because they operate on the
    // SQLite database.
    incompatible!(opts, dump, no_sqlite, reset, resume);
    // smoelius: `--quiet` and `--verbose` are contradictory.
    incompatible!(opts, quiet, verbose);

    // `--filtered` modifies `--dump`; on its own it has nothing to act on. Stating this as a
    // requirement rather than as pairwise incompatibilities also gives `--filtered` every
    // restriction `--dump` has, without repeating any of them.
    if opts.filtered && !opts.dump {
        bail!("--filtered can be used only with --dump");
    }

    if opts.write && opts.check_skill.is_none() && !opts.find_skill {
        bail!("--write can be used only with --check-skill <PATH> or --find-skill");
    }

    Ok(())
}

#[cfg(feature = "lock_root")]
fn lock_root(root: &Path) -> Result<std::fs::File> {
    if enabled("TRYCMD") {
        crate::flock::lock_path(root)
    } else {
        crate::flock::try_lock_path(root)
    }
    .with_context(|| format!("failed to lock `{}`", root.display()))
}

#[cfg(feature = "lock_root")]
fn enabled(key: &str) -> bool {
    var_wc(key).is_ok_and(|value| value != "0")
}

fn default_config(_context: &LightContext, root: &Path) -> Result<()> {
    let path_buf = root.join("necessist.toml");

    if path_buf.try_exists_wc()? {
        bail!(
            "a configuration file already exists at `{}`",
            path_buf.display()
        );
    }

    let toml = toml::to_string(&config::Toml::default())?;

    write_wc(path_buf, toml)
}

fn dump(context: &LightContext, removals: &[Removal]) {
    let mut other_than_passed = false;
    for removal in removals {
        emit_to_console(context, removal);
        other_than_passed |= removal.outcome != Outcome::Passed;
    }

    if !context.opts.verbose && other_than_passed {
        note(context, "more output would be produced with --verbose");
    }
}

fn dump_filtered(
    context: &LightContext,
    removals: &[Removal],
    source_file_span_test_map: &SourceFileSpanTestMap,
) {
    let mut other_than_passed = false;
    let mut n_hidden = 0;
    for removal in removals {
        let would_print = context.opts.verbose || removal.outcome == Outcome::Passed;
        if is_current_candidate(source_file_span_test_map, removal) {
            emit_to_console(context, removal);
            other_than_passed |= removal.outcome != Outcome::Passed;
        } else if would_print {
            n_hidden += 1;
        }
    }

    note(
        context,
        "an entry is shown when its span is still a removal candidate and the text Necessist read \
         at that span matches the text recorded with the entry; the outcome shown is the recorded \
         one, not one re-established against the current source",
    );

    if n_hidden > 0 {
        note(
            context,
            &format!(
                "{n_hidden} entr{} hidden by filtering",
                if n_hidden == 1 { "y was" } else { "ies were" }
            ),
        );
    }

    if !context.opts.verbose && other_than_passed {
        note(context, "more output would be produced with --verbose");
    }
}

/// Returns true if `removal`'s span is a removal candidate in `source_file_span_test_map` and the
/// source text at that span still matches `removal`'s stored text
///
/// Being a candidate does not put a span within the contents `SourceFile` cached: those are read
/// once per path, while a backend rereads the file when it parses it. `Span::source_text` reports
/// some such spans as an error and others as an `Ok` holding the wrong text, an overlong column
/// being clamped rather than rejected; an `Ok` is no evidence that the span is current, and the
/// comparison below decides either way.
///
/// The candidate check stays first for two reasons besides cost. It keeps `source_text` from being
/// called on a span this parse did not produce. And computing a span's offsets asserts that if the
/// text up to its end is all ASCII, so is the text up to its start -- automatic when the end
/// follows the start, but an entry read back from the database can hold a span where it is not.
fn is_current_candidate(
    source_file_span_test_map: &SourceFileSpanTestMap,
    removal: &Removal,
) -> bool {
    let Removal { span, text, .. } = removal;

    let Some(span_test_maps) = source_file_span_test_map.get(&span.source_file) else {
        return false;
    };

    if !span_test_maps.statement.contains_key(span)
        && !span_test_maps.method_call.contains_key(span)
    {
        return false;
    }

    span.source_text().is_ok_and(|current| current == *text)
}

fn backend_for_framework<Identifier: Applicable + Display + IntoEnumIterator + ToImplementation>(
    context: &LightContext,
    identifier: framework::Auto<Identifier>,
) -> Result<Box<dyn framework::Interface>> {
    let implementation = identifier.to_implementation(context)?;

    drop(identifier);

    implementation.ok_or_else(|| anyhow!("found no applicable frameworks"))
}

fn canonicalize_source_files(context: &LightContext) -> Result<Vec<PathBuf>> {
    context
        .opts
        .source_files
        .iter()
        .map(|path| {
            let path_to_canonicalize = if path.is_absolute() {
                path.clone()
            } else {
                context.root.join(path)
            };
            let path_buf = dunce::canonicalize(&path_to_canonicalize)
                .with_context(|| format!("failed to canonicalize `{}`", path.display()))?;
            ensure!(
                path_buf.starts_with(context.root.as_path()),
                "`{}` is not in `{}`",
                path_buf.display(),
                context.root.display()
            );
            Ok(path_buf)
        })
        .collect::<Result<Vec<_>>>()
}

#[must_use]
fn skip_past_removals<'a, I, J>(
    span_test_iter: &mut PeekNth<I>,
    removal_iter: &mut Peekable<J>,
) -> (Option<Mismatch>, usize)
where
    I: Iterator<Item = (&'a Span, SpanKind, &'a IndexSet<String>)>,
    J: Iterator<Item = Removal>,
{
    let mut mismatch = None;
    let mut n = 0;
    while let Some(&(span, _, _)) = span_test_iter.peek() {
        let Some(removal) = removal_iter.peek() else {
            break;
        };
        match span.cmp(&removal.span) {
            std::cmp::Ordering::Less => {
                mismatch = Some(Mismatch {
                    kind: MismatchKind::Unexpected,
                    removal: removal.clone(),
                });
                break;
            }
            std::cmp::Ordering::Equal => {
                let _: Option<(&Span, _, _)> = span_test_iter.next();
                let _removal: Option<Removal> = removal_iter.next();
                n += 1;
            }
            std::cmp::Ordering::Greater => {
                if mismatch.is_none() {
                    mismatch = Some(Mismatch {
                        kind: MismatchKind::Missing,
                        removal: removal.clone(),
                    });
                }
                let _removal: Option<Removal> = removal_iter.next();
            }
        }
    }

    (mismatch, n)
}

fn skip_present_spans<'a>(
    context: &Context,
    span_test_iter: impl IntoIterator<Item = (&'a Span, SpanKind, &'a IndexSet<String>)>,
) -> Result<usize> {
    let mut n = 0;

    let sqlite = sqlite_init_lazy(&context.light())?;

    for (span, _, _) in span_test_iter {
        if let Some(sqlite) = sqlite.borrow_mut().as_mut() {
            let text = span.source_text()?;
            let removal = Removal {
                span: span.clone(),
                text,
                outcome: Outcome::Skipped,
            };
            sqlite::insert(sqlite, &removal)?;
        }
        n += 1;
    }

    Ok(n)
}

fn update_progress(context: &Context, mismatch: Option<Mismatch>, n: usize) -> Result<()> {
    if let Some(Mismatch {
        kind,
        removal: Removal { span, text, .. },
    }) = mismatch
    {
        warn(
            &context.light(),
            Warning::FilesChanged,
            &format!(
                "\
configuration or source files have changed since necessist.db was created; the following entry is \
                 {kind}:
    {}: `{}`",
                span.to_console_string(),
                text.replace('\r', ""),
            ),
            WarnFlags::ONCE,
        )?;
    }

    if let Some(bar) = context.progress {
        bar.inc(n as u64);
    }

    Ok(())
}

fn dump_candidates(
    context: &LightContext,
    source_file_span_test_map: &SourceFileSpanTestMap,
) -> Result<()> {
    for span in source_file_span_test_map
        .values()
        .flat_map(|span_test_maps| {
            span_test_maps
                .statement
                .keys()
                .chain(span_test_maps.method_call.keys())
        })
    {
        let loc = if context.opts.no_lines_or_columns {
            span.source_file().to_console_string()
        } else {
            span.to_console_string()
        };
        let text = span.source_text()?;

        (context.println)(&format!("{loc}: `{}`", text.replace('\r', "")));
    }

    Ok(())
}

fn dump_candidate_counts(
    context: &LightContext,
    source_file_span_test_map: &SourceFileSpanTestMap,
) {
    let mut candidate_counts = source_file_span_test_map
        .iter()
        .map(|(source_file, span_test_maps)| {
            (
                span_test_maps.statement.keys().count() + span_test_maps.method_call.keys().count(),
                source_file,
            )
        })
        .collect::<Vec<_>>();

    candidate_counts.sort();

    let Some(width) = candidate_counts
        .iter()
        .map(|(count, _)| count.to_string().len())
        .max()
    else {
        return;
    };

    for (count, source_file) in candidate_counts {
        (context.println)(&format!(
            "{count:width$} {}",
            source_file.to_console_string(),
        ));
    }
}

fn instrument_statements<'a, I>(
    context: &Context,
    source_file: &SourceFile,
    span_test_iter: &mut PeekNth<I>,
) -> Result<Option<Backup>>
where
    I: Iterator<Item = (&'a Span, SpanKind, &'a IndexSet<String>)>,
{
    let backup = Backup::new(source_file)
        .with_context(|| format!("failed to backup `{}`", source_file.display()))?;

    let mut rewriter =
        Rewriter::with_offset_calculator(source_file.contents(), source_file.offset_calculator());

    let n_instrumentable_statements = count_instrumentable_statements(context, span_test_iter);

    context.backend.instrument_source_file(
        &context.light(),
        &mut rewriter,
        source_file,
        n_instrumentable_statements,
    )?;

    let mut i_span = 0;
    let mut n_instrumented_statements = 0;
    let mut insertion_map = BTreeMap::<_, Vec<_>>::new();
    // smoelius: Do not advance the underlying iterator while instrumenting. This way, if a
    // statement cannot be removed with instrumentation, it will be removed explicitly.
    while let Some((span, SpanKind::Statement, _)) = span_test_iter.peek_nth(i_span) {
        if context.backend.statement_is_instrumentable(span) {
            let (prefix, suffix) = context.backend.statement_prefix_and_suffix(span)?;
            let insertions = insertion_map.entry(span.start()).or_default();
            insertions.push(prefix);
            let insertions = insertion_map.entry(span.end()).or_default();
            insertions.push(suffix);
            n_instrumented_statements += 1;
        }
        i_span += 1;
    }

    assert_eq!(n_instrumentable_statements, n_instrumented_statements);

    for (line_column, insertions) in insertion_map {
        for insertion in insertions {
            source_file.insert(&mut rewriter, line_column, &insertion)?;
        }
    }

    let mut file = std::fs::OpenOptions::new()
        .truncate(true)
        .write(true)
        .open_wc(source_file)?;
    file.write_all_wc(rewriter.contents().as_bytes())?;
    drop(file);

    let result = context
        .backend
        .build_source_file(&context.light(), source_file);
    if let Err(error) = result {
        warn(
            &context.light(),
            Warning::InstrumentationNonbuildable,
            &format!(
                "instrumentation caused `{}` to be nonbuildable: {error:?}",
                source_file.to_console_string(),
            ),
            WarnFlags::empty(),
        )?;
        return Ok(None);
    }

    Ok(Some(backup))
}

fn count_instrumentable_statements<'a, I>(
    context: &Context,
    span_test_iter: &mut PeekNth<I>,
) -> usize
where
    I: Iterator<Item = (&'a Span, SpanKind, &'a IndexSet<String>)>,
{
    let mut i_span = 0;
    let mut n_instrumentable_statements = 0;
    while let Some((span, SpanKind::Statement, _)) = span_test_iter.peek_nth(i_span) {
        n_instrumentable_statements +=
            usize::from(context.backend.statement_is_instrumentable(span));
        i_span += 1;
    }
    n_instrumentable_statements
}

fn perform_exec(
    context: &Context,
    exec: Exec,
    postprocess: Option<Box<Postprocess>>,
) -> Result<Option<Outcome>> {
    debug!("{exec:?}");

    #[cfg(all(feature = "limit_threads", unix))]
    let nprocs_prev = rlimit::set_soft_rlimit(
        rlimit::Resource::NPROC,
        *rlimit::NPROC_INIT + rlimit::NPROC_ALLOWANCE,
    )?;

    let job = exec.start().with_context(|| "failed to start exec")?;
    let status = if let Some(dur) = timeout(&context.opts) {
        job.wait_timeout(dur)
            .with_context(|| format!("`wait_timeout` failed for job: {job:?}"))?
    } else {
        job.wait()
            .map(Option::Some)
            .with_context(|| format!("`wait` failed for job: {job:?}"))?
    };

    #[cfg(all(feature = "limit_threads", unix))]
    rlimit::set_soft_rlimit(rlimit::Resource::NPROC, nprocs_prev)?;

    if status.is_some() {
        if let Some(postprocess) = postprocess
            && !postprocess(&context.light(), job)?
        {
            return Ok(None);
        }
    } else {
        let pid = job.pid();
        transitive_kill(pid)?;
        let _: ExitStatus = job
            .wait()
            .with_context(|| format!("`wait` failed for job: {job:?}"))?;
    }

    let Some(status) = status else {
        return Ok(Some(Outcome::TimedOut));
    };

    Ok(Some(if status.success() {
        Outcome::Passed
    } else {
        Outcome::Failed
    }))
}

fn emit(context: &mut Context, span: &Span, text: &str, outcome: Outcome) -> Result<()> {
    let removal = Removal {
        span: span.clone(),
        text: text.to_owned(),
        outcome,
    };

    let sqlite = sqlite_init_lazy(&context.light())?;

    if let Some(sqlite) = sqlite.borrow_mut().as_mut() {
        sqlite::insert(sqlite, &removal)?;
    }

    emit_to_console(&context.light(), &removal);

    Ok(())
}

fn emit_to_console(context: &LightContext, removal: &Removal) {
    let Removal {
        span,
        text,
        outcome,
    } = removal;

    if !context.opts.quiet && (context.opts.verbose || *outcome == Outcome::Passed) {
        let loc = if context.opts.no_lines_or_columns {
            span.source_file().to_console_string()
        } else {
            span.to_console_string()
        };
        let msg = format!(
            "{loc}: `{}` {}",
            text.replace('\r', ""),
            if std::io::stdout().is_terminal() {
                outcome.style().bold()
            } else {
                Style::default()
            }
            .paint(outcome.to_string())
        );
        (context.println)(&msg);
    }
}

fn sqlite_init_lazy(context: &LightContext) -> Result<Rc<RefCell<Option<sqlite::Sqlite>>>> {
    let (sqlite, _) = sqlite_and_past_removals_init_lazy(context)?;
    Ok(sqlite)
}

fn past_removals_init_lazy(context: &LightContext) -> Result<Vec<Removal>> {
    let (_, past_removals) = sqlite_and_past_removals_init_lazy(context)?;
    Ok(past_removals.take())
}

thread_local! {
    #[allow(clippy::type_complexity)]
    static SQLITE_AND_PAST_REMOVALS: OnceCell<(
        Rc<RefCell<Option<sqlite::Sqlite>>>,
        Rc<RefCell<Vec<Removal>>>,
    )> = const { OnceCell::new() };
}

#[allow(clippy::type_complexity)]
fn sqlite_and_past_removals_init_lazy(
    context: &LightContext,
) -> Result<(
    Rc<RefCell<Option<sqlite::Sqlite>>>,
    Rc<RefCell<Vec<Removal>>>,
)> {
    SQLITE_AND_PAST_REMOVALS.with(|sqlite_and_past_removals| {
        sqlite_and_past_removals
            .get_or_try_init(|| {
                if context.opts.no_sqlite {
                    Ok((
                        Rc::new(RefCell::new(None)),
                        Rc::new(RefCell::new(Vec::new())),
                    ))
                } else {
                    let (sqlite, mut past_removals) = sqlite::init(
                        context,
                        context.root,
                        context.opts.dump,
                        context.opts.reset,
                        context.opts.resume,
                    )?;
                    past_removals.sort_by(|left, right| left.span.cmp(&right.span));
                    Ok((
                        Rc::new(RefCell::new(Some(sqlite))),
                        Rc::new(RefCell::new(past_removals)),
                    ))
                }
            })
            .cloned()
    })
}

#[allow(clippy::module_name_repetitions)]
#[cfg(all(feature = "limit_threads", unix))]
mod rlimit {
    use anyhow::{Context, Result};
    use elaborate::std::process::CommandContext;
    pub use rlimit::Resource;
    use rlimit::{getrlimit, setrlimit};
    use std::{process::Command, sync::LazyLock};

    #[allow(clippy::unwrap_used)]
    pub static NPROC_INIT: LazyLock<u64> = LazyLock::new(|| {
        let output = Command::new("ps").arg("-eL").output_wc().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        stdout.lines().count().try_into().unwrap()
    });

    // smoelius: Limit the number of threads that a test can allocate to approximately 1024 (an
    // arbitrary choice).
    //
    // The limit is not strict for the following reason. `NPROC_INIT` counts the number of threads
    // *started by any user*. But `setrlimit` (used to enforce the limit) applies to just the
    // current user. So by setting the limit to `NPROC_INIT + NPROC_ALLOWANCE`, the number of
    // threads the test can allocate is actually 1024 plus the number of threads started by other
    // users.
    pub const NPROC_ALLOWANCE: u64 = 1024;

    pub fn set_soft_rlimit(resource: Resource, limit: u64) -> Result<u64> {
        let (soft, hard) = getrlimit(resource)
            .with_context(|| format!("`getrlimit` failed for resource: {resource:?}"))?;
        setrlimit(Resource::NPROC, std::cmp::min(hard, limit), hard)
            .with_context(|| format!("`setrlimit` failed for resource: {resource:?}"))?;
        Ok(soft)
    }
}

fn timeout(opts: &Necessist) -> Option<Duration> {
    match opts.timeout {
        None => Some(DEFAULT_TIMEOUT),
        Some(0) => None,
        Some(secs) => Some(Duration::from_secs(secs)),
    }
}

#[cfg_attr(dylint_lib = "supplementary", allow(commented_out_code))]
fn transitive_kill(pid: u32) -> Result<()> {
    let mut pids = vec![(pid, false)];

    while let Some((pid, visited)) = pids.pop() {
        if visited {
            let _status: StdExitStatus = kill()
                .arg(pid.to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status_wc()?;
            // smoelius: The process may have already exited.
            // ensure!(status.success());
        } else {
            pids.push((pid, true));

            for line in child_processes(pid)? {
                let pid = line
                    .parse::<u32>()
                    .with_context(|| format!("failed to parse `{line}`"))?;
                pids.push((pid, false));
            }
        }
    }

    Ok(())
}

#[cfg(not(windows))]
fn kill() -> Command {
    Command::new("kill")
}

#[cfg(windows)]
fn kill() -> Command {
    let mut command = Command::new("taskkill");
    command.args(["/f", "/pid"]);
    command
}

#[cfg(not(windows))]
fn child_processes(pid: u32) -> Result<Vec<String>> {
    let output = Command::new("pgrep")
        .args(["-P", &pid.to_string()])
        .output_wc()?;
    let stdout = String::from_utf8(output.stdout)?;
    Ok(stdout.lines().map(ToOwned::to_owned).collect())
}

#[cfg(windows)]
fn child_processes(pid: u32) -> Result<Vec<String>> {
    let mut command = Command::new("powershell");
    command.arg(format!(
        r#"(Get-CimInstance -ClassName Win32_Process -Filter "ParentProcessId = {pid}").ProcessId"#
    ));
    let output = command.output()?;
    let stdout = String::from_utf8(output.stdout)?;
    Ok(stdout.lines().map(|s| s.trim_end().to_owned()).collect())
}
