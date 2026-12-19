//! `rethoc`: inspect, run and cross-check the rethoc regex engine.
//!
//! The inspection commands (`info`, `dot`, `dump`, `match`, `grep`) are
//! defined here.  The differential-checking commands (`brute`, `fuzz`,
//! `shrink`, `sweep`) live in [`check`].

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::process;
use std::str::FromStr;

use bpaf::{Args, Bpaf};
use rethoc_engine::{AnyMatcher, GroupedNfaMode, MatcherMemory, Regex, RegexConfig};

mod check;

fn parse_pattern(pattern: &str, config: RegexConfig) -> Regex {
    Regex::with_config(pattern, config).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        process::exit(1);
    })
}

/// Output format for the `info` and `dump` commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Text,
    Json,
    /// Rust `{:#?}` Debug output.
    Debug,
}

impl FromStr for Format {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            "debug" => Ok(Self::Debug),
            other => Err(format!(
                "unknown format `{other}` (expected text, json or debug)"
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

/// Compile options:
#[derive(Bpaf, Clone, Debug)]
pub(crate) struct CompileArgs {
    /// Max NFA states for repetition unrolling (0 disables unrolling, default 32)
    #[bpaf(long, argument("N"))]
    pub(crate) unroll_limit: Option<usize>,
    /// Do not merge adjacent repetitions with the same body
    #[bpaf(long)]
    pub(crate) no_merge: bool,
    /// Compile X{n,} (n >= 2) as X{n-1}X+
    #[bpaf(long)]
    pub(crate) decompose_unbounded: bool,
    /// Max estimated fully-unrolled states (default 2048)
    #[bpaf(long, argument("N"))]
    pub(crate) max_states: Option<usize>,
}

impl CompileArgs {
    /// Flags that select exactly `config`; `--max-states` only when it
    /// differs from the default.
    pub(crate) fn exact(config: &RegexConfig) -> Self {
        Self {
            unroll_limit: Some(config.max_unroll_states),
            no_merge: !config.merge_repetitions,
            decompose_unbounded: config.decompose_unbounded,
            max_states: Some(config.max_estimated_states)
                .filter(|&m| m != RegexConfig::default().max_estimated_states),
        }
    }

    /// The single configuration these flags describe.
    pub(crate) fn config(&self) -> RegexConfig {
        let mut config = RegexConfig::default();
        if let Some(u) = self.unroll_limit {
            config.max_unroll_states = u;
        }
        if let Some(m) = self.max_states {
            config.max_estimated_states = m;
        }
        config.merge_repetitions = !self.no_merge;
        config.decompose_unbounded = self.decompose_unbounded;
        if let Some(n) = check::regime().byte_class_min_states {
            config.byte_class_min_states = n;
        }
        config
    }

    /// Configurations the checking commands compile a pattern with.
    ///
    /// Without `--unroll-limit` or `--no-merge`, these are the three the
    /// test suite and the fuzzers use: default unrolling, unrolling off,
    /// and unrolling and merging off.  Either flag selects that single
    /// configuration instead.  `--decompose-unbounded` applies to each.
    pub(crate) fn check_configs(&self) -> Vec<RegexConfig> {
        if self.unroll_limit.is_some() || self.no_merge {
            return vec![self.config()];
        }
        [(None, true), (Some(0), true), (Some(0), false)]
            .into_iter()
            .map(|(unroll, merge)| {
                CompileArgs {
                    unroll_limit: unroll,
                    no_merge: !merge,
                    decompose_unbounded: self.decompose_unbounded,
                    max_states: self.max_states,
                }
                .config()
            })
            .collect()
    }

    /// The flags again, as command-line arguments (only those that were
    /// set, so a child process gets the same defaults).
    pub(crate) fn to_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(u) = self.unroll_limit {
            args.extend(["--unroll-limit".into(), u.to_string()]);
        }
        if self.no_merge {
            args.push("--no-merge".into());
        }
        if self.decompose_unbounded {
            args.push("--decompose-unbounded".into());
        }
        if let Some(m) = self.max_states {
            args.extend(["--max-states".into(), m.to_string()]);
        }
        args
    }
}

/// Inspect, run and cross-check the rethoc regex engine.
///
/// Inputs given to `brute`, `fuzz`, `shrink` and printed by them use
/// Rust byte escapes (`\n`, `\t`, `\\`, `\xNN`, ...).  Exit codes of the
/// checking commands: 0 clean, 1 mismatch, 2 usage error, 3 aborted
/// (watchdog, timeout, out of memory or crash), 4 pattern rejected.
#[derive(Bpaf, Clone, Debug)]
#[bpaf(options)]
enum Opts {
    /// Print diagnostic information about the compiled regex
    #[bpaf(command)]
    Info {
        /// Output format: text, json or debug
        #[bpaf(long, argument("FORMAT"), fallback(Format::Text))]
        format: Format,
        /// Also analyse the grouped NFA when Tier 1 or 2 runs the pattern
        #[bpaf(long)]
        grouped_nfa: bool,
        /// Also analyse the experimental sparse counting variant of the
        /// grouped NFA and report its admission (selection is unchanged)
        #[bpaf(long)]
        sparse_counting: bool,
        /// Also build the experimental compiled control variant of the
        /// grouped NFA and report its admission (selection is unchanged)
        #[bpaf(long)]
        compiled_control: bool,
        /// Also analyse Tier 3 and report its eligibility (it is never
        /// selected automatically)
        #[bpaf(long("tier3"))]
        tier3: bool,
        #[bpaf(external(compile_args))]
        compile: CompileArgs,
        #[bpaf(positional("PATTERN"))]
        pattern: String,
    },
    /// Output the NFA as a Graphviz DOT graph
    #[bpaf(command)]
    Dot {
        #[bpaf(external(compile_args))]
        compile: CompileArgs,
        #[bpaf(positional("PATTERN"))]
        pattern: String,
    },
    /// Match a pattern against one or more inputs (exits 1 if any does not match)
    #[bpaf(command("match"))]
    Match {
        /// Feed input in chunks of N bytes (default: whole input at once)
        #[bpaf(long, argument("N"))]
        chunk_size: Option<usize>,
        /// Force an execution tier (0 = NFA, 1-4 = DFA tiers)
        #[bpaf(long, argument("TIER"))]
        tier: Option<u8>,
        /// Force the grouped NFA (automatic selection otherwise picks the
        /// engine; `--tier` forces a numbered tier)
        #[bpaf(long)]
        grouped_nfa: bool,
        /// Force the experimental sparse counting variant of the grouped
        /// NFA; fails if it does not admit the pattern
        #[bpaf(long)]
        sparse_counting: bool,
        /// Force the experimental compiled control variant of the grouped
        /// NFA; fails if it does not admit the pattern
        #[bpaf(long)]
        compiled_control: bool,
        /// Print matcher state after each step
        #[bpaf(long)]
        debug: bool,
        #[bpaf(external(compile_args))]
        compile: CompileArgs,
        #[bpaf(positional("PATTERN"))]
        pattern: String,
        /// Literal input strings
        #[bpaf(positional("INPUT"), some("match needs at least one input"))]
        inputs: Vec<String>,
    },
    /// Print matching lines of a file, or of stdin (exits 1 if none matches)
    #[bpaf(command)]
    Grep {
        /// Force an execution tier (0 = NFA, 1-4 = DFA tiers)
        #[bpaf(long, argument("TIER"))]
        tier: Option<u8>,
        /// Force the grouped NFA
        #[bpaf(long)]
        grouped_nfa: bool,
        /// Force the experimental sparse counting variant of the grouped
        /// NFA; fails if it does not admit the pattern
        #[bpaf(long)]
        sparse_counting: bool,
        /// Force the experimental compiled control variant of the grouped
        /// NFA; fails if it does not admit the pattern
        #[bpaf(long)]
        compiled_control: bool,
        /// Print nothing; stop at the first matching line
        #[bpaf(short, long)]
        quiet: bool,
        #[bpaf(external(compile_args))]
        compile: CompileArgs,
        #[bpaf(positional("PATTERN"))]
        pattern: String,
        #[bpaf(positional("FILE"))]
        file: Option<String>,
    },
    /// Dump compiled NFA states, counters and analysis
    #[bpaf(command)]
    Dump {
        /// Output format: text or debug
        #[bpaf(long, argument("FORMAT"), fallback(Format::Text))]
        format: Format,
        /// Include tier-specific DFA analysis
        #[bpaf(long)]
        dfa: bool,
        /// Also analyse the grouped NFA when Tier 1 or 2 runs the pattern
        #[bpaf(long)]
        grouped_nfa: bool,
        /// Also analyse the experimental sparse counting variant of the
        /// grouped NFA and report its admission (selection is unchanged)
        #[bpaf(long)]
        sparse_counting: bool,
        /// Also build the experimental compiled control variant of the
        /// grouped NFA and report its admission (selection is unchanged)
        #[bpaf(long)]
        compiled_control: bool,
        /// Also analyse Tier 3 and report its eligibility (it is never
        /// selected automatically)
        #[bpaf(long("tier3"))]
        tier3: bool,
        #[bpaf(external(compile_args))]
        compile: CompileArgs,
        #[bpaf(positional("PATTERN"))]
        pattern: String,
    },
    /// Check every input over an alphabet up to a length against the regex crate
    #[bpaf(command)]
    Brute(#[bpaf(external(check::brute::brute_args))] check::brute::BruteArgs),
    /// Check a range of fuzz-generator seeds against the regex crate
    #[bpaf(command)]
    Fuzz(#[bpaf(external(check::fuzz::fuzz_args))] check::fuzz::FuzzArgs),
    /// Delete bytes from a mismatching input while it keeps mismatching
    #[bpaf(command)]
    Shrink(#[bpaf(external(check::shrink::shrink_args))] check::shrink::ShrinkArgs),
    /// Run `brute` over a family of generated patterns, each under a cap
    #[bpaf(command)]
    Sweep(#[bpaf(external(check::sweep::sweep_args))] check::sweep::SweepArgs),
}

fn parse_args() -> Opts {
    match opts().run_inner(Args::current_args()) {
        Ok(opts) => opts,
        Err(err) => {
            err.print_message(100);
            let code = err.exit_code();
            process::exit(if code == 0 { 0 } else { check::EXIT_USAGE });
        }
    }
}

/// Exit with a usage error unless `tier` is a valid tier number.
fn validate_tier(tier: Option<u8>) {
    if let Some(t) = tier
        && t > 4
    {
        eprintln!("error: --tier must be 0, 1, 2, 3, or 4");
        process::exit(check::EXIT_USAGE);
    }
}

/// Exit with a usage error if `--grouped-nfa`, `--sparse-counting` or
/// `--compiled-control` is combined with a tier selection, or with each
/// other: each selects one backend that is not a tier.
fn validate_grouped(variant: check::Variant, tier: Option<u8>, skip_tier: Option<u8>) {
    let flags = [
        ("--grouped-nfa", variant.grouped),
        ("--sparse-counting", variant.sparse),
        ("--compiled-control", variant.compiled),
    ];
    for (flag, set) in flags {
        if set && (tier.is_some() || skip_tier.is_some()) {
            eprintln!("error: {flag} cannot be combined with --tier or --skip-tier");
            process::exit(check::EXIT_USAGE);
        }
    }
    let set: Vec<&str> = flags.iter().filter(|f| f.1).map(|f| f.0).collect();
    if set.len() > 1 {
        eprintln!("error: {} cannot be combined with {}", set[0], set[1]);
        process::exit(check::EXIT_USAGE);
    }
}

/// The engine a `match` or `grep` runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Forced {
    /// Automatic selection.
    Auto,
    Tier(u8),
    Grouped,
    /// The experimental sparse counting variant of the grouped NFA.
    Sparse,
    /// The experimental compiled control variant of the grouped NFA.
    Compiled,
}

impl Forced {
    /// From `--tier` and the variant flags, already checked for combining
    /// them.
    fn new(tier: Option<u8>, variant: check::Variant) -> Self {
        match tier {
            Some(t) => Self::Tier(t),
            None if variant.grouped => Self::Grouped,
            None if variant.sparse => Self::Sparse,
            None if variant.compiled => Self::Compiled,
            None => Self::Auto,
        }
    }

    /// Have the compiler analyse what this choice needs.
    fn configure(self, config: &mut RegexConfig) {
        match self {
            Self::Grouped => config.grouped_nfa = GroupedNfaMode::Always,
            Self::Sparse => config.sparse_counting = true,
            Self::Compiled => config.compiled_control = true,
            Self::Tier(3) => config.tier3 = true,
            Self::Auto | Self::Tier(_) => {}
        }
    }

    /// A matcher on this engine, or why the regex cannot run on it: a
    /// forced engine is never replaced by another.
    fn matcher<'a>(
        self,
        memory: &'a mut MatcherMemory,
        regex: &'a Regex,
    ) -> Result<AnyMatcher<'a>, String> {
        match self {
            Self::Auto => Ok(memory.matcher(regex)),
            Self::Tier(tier) => memory.matcher_for_tier(regex, tier),
            Self::Grouped => memory.matcher_grouped(regex).map_err(|e| e.to_string()),
            Self::Sparse => memory.matcher_sparse(regex).map_err(|e| e.to_string()),
            Self::Compiled => memory.matcher_compiled(regex).map_err(|e| e.to_string()),
        }
    }
}

/// Exit with a usage error unless `--skip-tier` names a DFA tier and is
/// not combined with `--tier`.
fn validate_skip_tier(tier: Option<u8>, skip_tier: Option<u8>) {
    let Some(skip) = skip_tier else { return };
    if tier.is_some() {
        eprintln!("error: --tier and --skip-tier cannot be combined");
        process::exit(check::EXIT_USAGE);
    }
    if !(1..=4).contains(&skip) {
        eprintln!("error: --skip-tier must be 1, 2, 3, or 4");
        process::exit(check::EXIT_USAGE);
    }
}

fn run_info(pattern: &str, config: RegexConfig, format: Format) {
    let regex = parse_pattern(pattern, config);
    let info = regex.info();
    match format {
        Format::Text => {
            println!("Pattern: {pattern}");
            println!();
            println!("{info}");
        }
        Format::Json => {
            println!(
                "{}",
                serde_json::to_string(&info).expect("RegexInfo should serialize to JSON")
            );
        }
        Format::Debug => {
            println!("{:#?}", regex);
        }
    }
}

fn run_dot(pattern: &str, config: RegexConfig) {
    let regex = parse_pattern(pattern, config);
    let stdout = io::stdout();
    let mut out = stdout.lock();
    regex.to_dot(&mut out);
    out.flush().unwrap();
}

fn run_dump(pattern: &str, config: RegexConfig, format: Format, dfa: bool) {
    let regex = parse_pattern(pattern, config);
    match format {
        Format::Text => {
            print!("{}", regex.dump(dfa));
        }
        Format::Debug => {
            println!("{:#?}", regex);
        }
        Format::Json => {
            eprintln!("error: JSON format is not supported for 'dump' (use 'info' instead)");
            process::exit(check::EXIT_USAGE);
        }
    }
}

/// `match`: automatic selection, or a forced tier, the grouped NFA or
/// one of its experimental variants.
fn run_match(
    pattern: &str,
    inputs: &[String],
    chunk_size: Option<usize>,
    forced: Forced,
    mut config: RegexConfig,
    debug: bool,
) {
    forced.configure(&mut config);
    let regex = parse_pattern(pattern, config);
    let mut memory = check::new_memory();

    eprintln!("pattern: {pattern}");
    eprintln!("memory_size: {} bytes", regex.memory_size());
    if let Some(cs) = chunk_size {
        eprintln!("chunk_size: {cs}");
    }
    match forced {
        Forced::Tier(t) => eprintln!("tier: {t} (forced)"),
        Forced::Grouped => eprintln!("engine: grouped (forced)"),
        Forced::Sparse => eprintln!("engine: sparse (forced, experimental)"),
        Forced::Compiled => eprintln!("engine: compiled control (forced, experimental)"),
        Forced::Auto => eprintln!("engine: {} (automatic)", regex.engine()),
    }
    // A forced engine that cannot run the pattern is an error, before any
    // input: never a fallback.
    if let Err(e) = forced.matcher(&mut memory, &regex) {
        eprintln!("error: {e}");
        process::exit(1);
    }
    // The plan summary whenever the grouped NFA was analysed (forced, or
    // under automatic selection when neither Tier 1 nor Tier 2 applies).
    let info = regex.info();
    if let Some(g) = &info.grouped_nfa {
        eprintln!("grouped NFA: {g}");
    }
    if let Some(s) = &info.sparse_counting {
        eprintln!("sparse counting: {s}");
    }
    if let Some(c) = &info.compiled_control {
        eprintln!("compiled control: {c}");
    }
    eprintln!();

    let mut any_failed = false;
    for input in inputs {
        let bytes = input.as_bytes();
        let mut matcher = forced
            .matcher(&mut memory, &regex)
            .expect("the engine was checked before the first input");

        if debug {
            eprintln!("--- input: {:?} ---", input);
            eprintln!("[init] {:#?}", matcher);
        }

        match chunk_size {
            None => {
                // Feed entire input at once.
                matcher.chunk(bytes);
                if debug {
                    eprintln!("[after chunk({:?})] {}", input, matcher);
                }
            }
            Some(cs) => {
                // Feed in chunks of cs bytes.
                for (i, chunk) in bytes.chunks(cs).enumerate() {
                    matcher.chunk(chunk);
                    if debug {
                        let chunk_str = String::from_utf8_lossy(chunk);
                        eprintln!(
                            "[after chunk #{} {:?} (bytes {}..{})] {}",
                            i,
                            chunk_str,
                            i * cs,
                            i * cs + chunk.len(),
                            matcher
                        );
                    }
                }
            }
        }

        let matched = matcher.finish();

        if matched {
            println!("  \x1b[32mMATCH\x1b[0m  {:?}", input);
        } else {
            println!("  \x1b[31mNO MATCH\x1b[0m  {:?}", input);
            any_failed = true;
        }
    }

    if any_failed {
        process::exit(1);
    }
}

fn grep_matcher<'a>(
    memory: &'a mut MatcherMemory,
    regex: &'a Regex,
    forced: Forced,
) -> AnyMatcher<'a> {
    forced.matcher(memory, regex).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        process::exit(1);
    })
}

fn run_grep(
    pattern: &str,
    file: Option<&str>,
    mut config: RegexConfig,
    quiet: bool,
    forced: Forced,
) {
    forced.configure(&mut config);
    let regex = parse_pattern(pattern, config);
    let mut memory = check::new_memory();
    // A forced engine is validated before any line is read, also for an
    // empty file.
    if forced != Forced::Auto {
        grep_matcher(&mut memory, &regex, forced);
    }

    let reader: Box<dyn BufRead> = match file {
        Some(path) => {
            let f = File::open(path).unwrap_or_else(|e| {
                eprintln!("error: cannot open {path}: {e}");
                process::exit(1);
            });
            Box::new(BufReader::new(f))
        }
        None => Box::new(BufReader::new(io::stdin())),
    };

    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut any_matched = false;

    for line_result in reader.lines() {
        let line = line_result.unwrap_or_else(|e| {
            eprintln!("error: reading input: {e}");
            process::exit(1);
        });
        let mut matcher = grep_matcher(&mut memory, &regex, forced);
        matcher.chunk(line.as_bytes());
        if matcher.finish() {
            if !quiet {
                writeln!(out, "{}", line).unwrap();
            }
            any_matched = true;
            if quiet {
                break;
            }
        }
    }

    if !any_matched {
        process::exit(1);
    }
}

fn main() {
    // Before any work, and before any child process is started.
    if let Err(message) = check::init_regime() {
        eprintln!("error: {message}");
        process::exit(check::EXIT_USAGE);
    }
    match parse_args() {
        Opts::Info {
            format,
            grouped_nfa,
            sparse_counting,
            compiled_control,
            tier3,
            compile,
            pattern,
        } => {
            let mut config = compile.config();
            if grouped_nfa {
                config.grouped_nfa = GroupedNfaMode::Always;
            }
            config.sparse_counting = sparse_counting;
            config.compiled_control = compiled_control;
            config.tier3 = tier3;
            run_info(&pattern, config, format)
        }
        Opts::Dot { compile, pattern } => run_dot(&pattern, compile.config()),
        Opts::Match {
            chunk_size,
            tier,
            grouped_nfa,
            sparse_counting,
            compiled_control,
            debug,
            compile,
            pattern,
            inputs,
        } => {
            let variant = check::Variant::new(grouped_nfa, sparse_counting, compiled_control);
            validate_tier(tier);
            validate_grouped(variant, tier, None);
            if chunk_size == Some(0) {
                eprintln!("error: --chunk-size must be > 0");
                process::exit(check::EXIT_USAGE);
            }
            run_match(
                &pattern,
                &inputs,
                chunk_size,
                Forced::new(tier, variant),
                compile.config(),
                debug,
            )
        }
        Opts::Grep {
            tier,
            grouped_nfa,
            sparse_counting,
            compiled_control,
            quiet,
            compile,
            pattern,
            file,
        } => {
            let variant = check::Variant::new(grouped_nfa, sparse_counting, compiled_control);
            validate_tier(tier);
            validate_grouped(variant, tier, None);
            run_grep(
                &pattern,
                file.as_deref(),
                compile.config(),
                quiet,
                Forced::new(tier, variant),
            )
        }
        Opts::Dump {
            format,
            dfa,
            grouped_nfa,
            sparse_counting,
            compiled_control,
            tier3,
            compile,
            pattern,
        } => {
            let mut config = compile.config();
            if grouped_nfa {
                config.grouped_nfa = GroupedNfaMode::Always;
            }
            config.sparse_counting = sparse_counting;
            config.compiled_control = compiled_control;
            config.tier3 = tier3;
            run_dump(&pattern, config, format, dfa)
        }
        Opts::Brute(args) => {
            validate_tier(args.tier);
            validate_skip_tier(args.tier, args.skip_tier);
            validate_grouped(args.variant(), args.tier, args.skip_tier);
            process::exit(check::brute::run(&args))
        }
        Opts::Fuzz(args) => {
            validate_tier(args.tier);
            validate_grouped(args.variant(), args.tier, None);
            process::exit(check::fuzz::run(&args))
        }
        Opts::Shrink(args) => {
            validate_tier(args.tier);
            validate_grouped(args.variant(), args.tier, None);
            process::exit(check::shrink::run(&args))
        }
        Opts::Sweep(args) => {
            validate_tier(args.tier);
            validate_skip_tier(args.tier, args.skip_tier);
            validate_grouped(args.variant(), args.tier, args.skip_tier);
            process::exit(check::sweep::run(&args))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `match --tier 3` requests Tier 3, which is not analysed otherwise.
    #[test]
    fn forced_tier3_requests_it() {
        let pattern = "(?:a|bb){2,3}c";
        // Not unrolled, so that it keeps its counter.
        let default = RegexConfig {
            max_unroll_states: 0,
            ..Default::default()
        };
        let mut memory = MatcherMemory::default();
        let plain = Regex::with_config(pattern, default.clone()).unwrap();
        assert!(Forced::Tier(3).matcher(&mut memory, &plain).is_err());
        let mut config = default.clone();
        Forced::Tier(3).configure(&mut config);
        assert!(config.tier3);
        let regex = Regex::with_config(pattern, config).unwrap();
        assert!(matches!(
            Forced::Tier(3).matcher(&mut memory, &regex),
            Ok(AnyMatcher::Tier3Dfa(_))
        ));
        let mut config = default;
        Forced::Tier(4).configure(&mut config);
        assert!(!config.tier3);
    }
}
