#![forbid(unsafe_code)]

//! `ck-models` — the operator CLI, dispatched as `ck models <verb>`.
//!
//! `ck` resolves an unknown domain by running `ck-<domain>` from PATH with the
//! tail passed verbatim and the exit code propagated, so this binary needs no
//! registration and `ck` needs no change.
//!
//! # Why this talks to the daemon instead of opening the database
//!
//! The obvious implementation reads the SQLite file directly. It is wrong here,
//! for two reasons that were verified rather than assumed:
//!
//! **The lease.** `cortexkit-store`'s only production open path acquires the
//! single-writer lease, so a CLI using the supported API would be refused while
//! the daemon runs — or, worse, would succeed while the daemon is down and hold
//! the lease against its restart.
//!
//! **The path.** A reader that derives the store path by convention can land on
//! a different file than the module opened. subc's own storage resolver
//! documents the case: a module that keys its own storage before connecting can
//! end up with a nested database while an empty file sits at the conventional
//! path, and "a reader inspecting that directory would reasonably conclude the
//! module has an empty store". The daemon knows which file is real because it
//! handed the module the descriptor; the CLI does not.
//!
//! So the CLI is a subc consumer. It asks the module, and the module answers
//! from the store it actually opened.
//!
//! # Usage
//!
//! ```text
//! ck models status [--polls N]
//! ck models get [--provider P] [--model M] [--at MS] [--rates|--capabilities]
//!               [--include-retired] [--auth-method M]
//! ck models history --provider P --model M --fact rate.input
//!                   [--served] [--fact-prefix rate. (instead of --fact)]
//! ck models correct --provider P --model M --field rate.input
//!                   --from MS --until MS --reason <finding> [--commit]
//! ```

use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    io::{self, Write as _},
    path::{Path, PathBuf},
    process::{self, ExitCode},
    time::Duration,
};

mod catalog_json;
mod catalog_render;
mod judgment_notes;

use cortexkit_cli_output::{errln, Report};
use fusiform_core::upstream_facts::prefix;
use std::fmt::Write as _;
use subc_client_rs::consumer::{CallOptions, ConsumerOptions, SubcConsumer};
use subc_protocol::{BindIdentity, RouteTarget};

/// How long to wait for the module to answer.
///
/// Longer than a typical interactive call because a full catalog read renders
/// megabytes: measured, the whole fact set is 3.0 MB of JSON. A timeout that
/// fires on the largest legitimate response teaches an operator to distrust the
/// tool.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verb {
    Status,
    Get,
    History,
    PlanPrices,
    MarkArtifact,
    RetractArtifact,
    Correct,
    Grade,
    WithdrawGrade,
    Workload,
    Grades,
    Decommission,
    Restore,
    Marks,
}

#[derive(Clone, Copy)]
struct OptionSpec {
    flag: Flag,
    name: &'static str,
    value: Option<&'static str>,
    summary: &'static str,
    repeatable: bool,
}

impl OptionSpec {
    const fn repeatable(self, summary: &'static str) -> Self {
        Self {
            repeatable: true,
            summary,
            ..self
        }
    }

    fn matches(self, token: &str) -> bool {
        self.name == token
            || (self.flag == Flag::Help && token == "-h")
            || (self.flag == Flag::Reason && token.starts_with("--reason="))
    }
}

macro_rules! options {
    ($($flag:ident $constant:ident = $name:literal $([$value:literal])? => $summary:literal;)*) => {
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Flag { $($flag),* }

        $(const $constant: OptionSpec = OptionSpec {
            flag: Flag::$flag,
            name: $name,
            value: options!(@value $($value)?),
            summary: $summary,
            repeatable: false,
        };)*
    };
    (@value $value:literal) => { Some($value) };
    (@value) => { None };
}

options! {
    Help HELP = "--help" => "Print this help.";
    Subc SUBC = "--subc" ["path"] => "Use this SUBC connection file instead of discovering it.";
    Json JSON = "--json" => "Print the structured reply as JSON.";
    Provider PROVIDER = "--provider" ["id"] => "Select a provider.";
    Model MODEL = "--model" ["key"] => "Select a model by its key.";
    AuthMethod AUTH_METHOD = "--auth-method" ["method"] => "Select a billing plane (apikey, chatgpt, oauth, antigravity, gateway); requires a provider.";
    Fact FACT = "--fact" ["key"] => "Show history for one fact; exclusive with --fact-prefix.";
    FactPrefix FACT_PREFIX = "--fact-prefix" ["prefix"] => "List historical fact keys by prefix; exclusive with --fact.";
    Served SERVED = "--served" => "Show the dated-read timeline.";
    At AT = "--at" ["epoch-ms"] => "Resolve the read at this past instant.";
    Rates RATES = "--rates" => "Select pricing facts; combines with other selectors.";
    Capabilities CAPABILITIES = "--capabilities" => "Select capability and limit facts; combines with other selectors.";
    IncludeRetired INCLUDE_RETIRED = "--include-retired" => "Include models the upstream stopped publishing.";
    Polls POLLS = "--polls" ["n"] => "Show this many recent polls.";
    Observation OBSERVATION = "--observation" ["id"] => "Identify the poll; see `ck models status --polls N`.";
    Reason REASON = "--reason" ["text"] => "Explain the change or name the evidence record (also --reason=<text>).";
    Commit COMMIT = "--commit" => "Write the change; the default is to preview it.";
    Field FIELD = "--field" ["key"] => "Name an affected fact, e.g. rate.input; repeat to name more.";
    From FROM = "--from" ["epoch-ms"] => "Start of the bad window; use the earliest plausible instant if uncertain.";
    Until UNTIL = "--until" ["epoch-ms"] => "End of the bad window, when fusiform stopped recording the bad value.";
    Elo ELO = "--elo" ["n"] => "Set the positive chat ELO score; use with --eq.";
    Eq EQ = "--eq" ["n"] => "Set the positive chat EQ score; use with --elo.";
    Grade GRADE = "--grade" ["n"] => "Set the positive score for --kind, instead of --elo and --eq.";
    Kind KIND = "--kind" ["kind"] => "Select transcription, speech, image, video, search or decision.";
    Effort EFFORT = "--effort" ["effort"] => "Name the effort used to measure a chat ELO/EQ grade.";
    EffortGrade EFFORT_GRADE = "--effort-grade" ["effort"] => "Select a per-effort chat grade, instead of --kind or --effort.";
    Default DEFAULT = "--default" ["effort"] => "Set the default effort for this workload.";
    Minimum MINIMUM = "--minimum" ["effort"] => "Set the minimum effort; use with --default.";
    Exclude EXCLUDE = "--exclude" => "Exclude the model from this workload.";
    Withdraw WITHDRAW = "--withdraw" => "Withdraw the existing record without deleting its history.";
    Prefix PREFIX = "--prefix" ["prefix"] => "Filter keys by prefix (e.g. local:); exclusive with --model.";
}

const PROVIDER_MODEL: OptionSpec = OptionSpec {
    value: Some("id or provider/model"),
    summary: "Select a model by key, or by ID with --provider.",
    ..MODEL
};

#[derive(Clone, Copy)]
enum Positionals {
    None,
    Model,
    ModelAndWorkload,
}

struct VerbSpec {
    name: &'static str,
    verb: Verb,
    summary: &'static str,
    positionals: Positionals,
    options: &'static [OptionSpec],
}

impl VerbSpec {
    const fn new(
        name: &'static str,
        verb: Verb,
        summary: &'static str,
        positionals: Positionals,
        options: &'static [OptionSpec],
    ) -> Self {
        Self {
            name,
            verb,
            summary,
            positionals,
            options,
        }
    }

    fn options(&self) -> impl Iterator<Item = OptionSpec> + '_ {
        self.options.iter().copied().chain([SUBC, HELP])
    }

    fn option(&self, token: &str) -> Option<OptionSpec> {
        self.options().find(|option| option.matches(token))
    }
}

static VERBS: &[VerbSpec] = &{
    use Positionals::{Model, ModelAndWorkload, None};
    [
        VerbSpec::new(
            "status",
            Verb::Status,
            "Show recent polls, the catalog version, and row counts.",
            None,
            &[POLLS, JSON],
        ),
        VerbSpec::new(
            "get",
            Verb::Get,
            "Read the catalog.",
            None,
            &[
                PROVIDER,
                PROVIDER_MODEL,
                AUTH_METHOD,
                AT,
                FACT.repeatable("Select facts by key; repeat to combine with other selectors."),
                FACT_PREFIX
                    .repeatable("Select facts by prefix; repeat to combine with other selectors."),
                RATES,
                CAPABILITIES,
                INCLUDE_RETIRED,
                JSON,
            ],
        ),
        VerbSpec::new(
            "history",
            Verb::History,
            "Read every recorded era for one fact, or list matching historical keys.",
            None,
            &[PROVIDER, PROVIDER_MODEL, FACT, FACT_PREFIX, SERVED, JSON],
        ),
        VerbSpec::new(
            "plan-prices",
            Verb::PlanPrices,
            "Read curated subscription prices with sources and review dates.",
            None,
            &[PROVIDER, AT, JSON],
        ),
        VerbSpec::new(
            "mark-artifact",
            Verb::MarkArtifact,
            "Mark a poll that changed fusiform's representation, not upstream data.",
            None,
            &[OBSERVATION, REASON, COMMIT, JSON],
        ),
        VerbSpec::new(
            "retract-artifact",
            Verb::RetractArtifact,
            "Take back an artifact mark.",
            None,
            &[OBSERVATION, REASON, COMMIT, JSON],
        ),
        VerbSpec::new(
            "correct",
            Verb::Correct,
            "Record that fusiform's own data was wrong over a past window.",
            None,
            &[
                PROVIDER,
                PROVIDER_MODEL,
                FIELD.repeatable(FIELD.summary),
                FROM,
                UNTIL,
                REASON,
                COMMIT,
                JSON,
            ],
        ),
        VerbSpec::new(
            "grade",
            Verb::Grade,
            "Set chat or other model quality grades.",
            Model,
            &[
                MODEL,
                ELO,
                EQ,
                GRADE,
                KIND,
                EFFORT,
                EFFORT_GRADE,
                WITHDRAW,
                REASON,
                COMMIT,
                JSON,
            ],
        ),
        VerbSpec::new(
            "withdraw-grade",
            Verb::WithdrawGrade,
            "Withdraw a quality grade while retaining its history.",
            Model,
            &[MODEL, KIND, EFFORT_GRADE, REASON, COMMIT, JSON],
        ),
        VerbSpec::new(
            "workload",
            Verb::Workload,
            "Set, exclude, or withdraw a model's workload policy.",
            ModelAndWorkload,
            &[
                MODEL, DEFAULT, MINIMUM, EXCLUDE, WITHDRAW, REASON, COMMIT, JSON,
            ],
        ),
        VerbSpec::new(
            "grades",
            Verb::Grades,
            "Show current grades or the history for one model key.",
            None,
            &[MODEL, PREFIX, JSON],
        ),
        VerbSpec::new(
            "decommission",
            Verb::Decommission,
            "Veto routing to a model.",
            Model,
            &[MODEL, WITHDRAW, REASON, COMMIT, JSON],
        ),
        VerbSpec::new(
            "restore",
            Verb::Restore,
            "Use a model on this computer although the catalog took it out of routing. To undo your own decommission, use decommission --withdraw.",
            Model,
            &[MODEL, WITHDRAW, REASON, COMMIT, JSON],
        ),
        VerbSpec::new(
            "marks",
            Verb::Marks,
            "List decommissioned keys or the mark history for one model key.",
            None,
            &[MODEL, JSON],
        ),
    ]
};

fn top_help(out: &mut dyn io::Write) -> io::Result<()> {
    writeln!(out, "Usage: ck models <verb> [options]\n\nVerbs:")?;
    for spec in VERBS {
        writeln!(out, "  {:<18} {}", spec.name, spec.summary)?;
    }
    writeln!(out, "\nRun 'ck models <verb> --help' for usage.")
}

fn verb_help(out: &mut dyn io::Write, spec: &VerbSpec) -> io::Result<()> {
    let positionals = match spec.positionals {
        Positionals::None => "",
        Positionals::Model => " <model>",
        Positionals::ModelAndWorkload => " <model> <workload>",
    };
    writeln!(
        out,
        "Usage: ck models {}{positionals} [options]\n\n{}",
        spec.name, spec.summary
    )?;
    if matches!(spec.positionals, Positionals::ModelAndWorkload) {
        writeln!(
            out,
            "\nWorkloads: {}. Choose --default, --exclude, or --withdraw.",
            fusiform_protocol::WORKLOADS.join(", ")
        )?;
    }
    writeln!(out, "\nOptions:")?;
    for option in spec.options() {
        let label = match (option.flag, option.value) {
            (Flag::Help, _) => format!("{}, -h", option.name),
            (_, Some(value)) => format!("{} <{value}>", option.name),
            (_, None) => option.name.to_owned(),
        };
        writeln!(out, "  {label:<30} {}", option.summary)?;
    }
    Ok(())
}

/// The headline `ck --help` prints beside `models`.
///
/// Names what the domain answers rather than what it is, because the list is
/// read by someone deciding which verb to reach for.
/// The one line `ck --help` shows for this domain.
///
/// Describes rather than ENUMERATES, and that is the fix rather than the style.
/// It used to read "status, get, history, correct" and was accurate until two
/// more verbs shipped, at which point an operator reading `ck --help` saw four
/// of six and had no way to know the list was partial. A partial enumeration
/// reads exactly like a complete one.
///
/// Nothing could catch that: the string is not derived from the verb table and
/// no test compares them, so it goes stale silently every time a verb is added.
/// A sentence that stays true as the surface grows removes the failure mode
/// instead of pinning it — `ck models --help` prints the full list,
/// which is the place a complete enumeration belongs.
const CK_DOMAIN_HEADLINE: &str = "AI model catalog: prices, limits, and their history";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // Before argument parsing and before the environment is touched: a version
    // probe must work on a bare binary, because that is the situation a deploy
    // ladder and an incident responder invoke it in. Fleet convention, from
    // CKCRED via SUBC.
    let argv: Vec<_> = env::args_os().collect();
    let probe = match argv.as_slice() {
        [_, command] => Some(command.as_os_str()),
        _ => None,
    };
    if probe == Some(OsStr::new("--version")) || probe == Some(OsStr::new("-V")) {
        return finish(Output::Report.stdout(|out| {
            writeln!(
                out,
                "{}",
                fusiform_protocol::version_line("ck-models", env!("CARGO_PKG_VERSION"))
            )
        }));
    }

    // The domain probe, answered in the same place and for the same reason as
    // --version: before argument parsing, before the environment is touched,
    // and without a daemon connection. `ck` dispatches only to binaries that
    // opt in, so a probe that needed a running subc would make `ck models`
    // vanish whenever the daemon was down — exactly when an operator reaches
    // for it.
    //
    // Exactly one non-empty line, well inside the 2 s budget.
    if probe == Some(OsStr::new("--ck-domain")) {
        return finish(Output::Required.stdout(|out| writeln!(out, "{CK_DOMAIN_HEADLINE}")));
    }

    let (leading_json, argv) = leading_json(&argv[1..]);
    let Some((command, raw_options)) = argv.split_first() else {
        let error = if leading_json {
            "--json needs a verb"
        } else {
            "a verb is required"
        };
        return usage_error(None, error);
    };
    if command
        .to_str()
        .is_some_and(|token| HELP.matches(token) || token == "help")
    {
        if command == "help" && (leading_json || raw_options.iter().any(|arg| arg == JSON.name)) {
            return usage_error(None, "help does not accept --json");
        }
        return finish(Output::Report.stdout(top_help));
    }

    let spec = match command_spec(command) {
        Ok(spec) => spec,
        Err(e) => return usage_error(None, &e),
    };
    // Help wins even over incomplete or invalid options, so operators can ask
    // for usage without first getting the command right or reaching the daemon.
    if raw_options
        .iter()
        .any(|arg| arg.to_str().is_some_and(|token| HELP.matches(token)))
    {
        return finish(Output::Report.stdout(|out| verb_help(out, spec)));
    }
    let args = match parse_options(spec, raw_options.iter().cloned(), leading_json) {
        Ok(args) => args,
        Err(e) => return usage_error(Some(spec), &e),
    };
    let (tool, arguments) = match request_for(&args) {
        Ok(request) => request,
        Err(e) => return usage_error(Some(spec), &e),
    };

    disown_inherited_module_identity();
    finish(run(args, tool, arguments).await)
}

fn leading_json(argv: &[OsString]) -> (bool, &[OsString]) {
    match argv {
        [arg, rest @ ..] if arg == JSON.name => (true, rest),
        _ => (false, argv),
    }
}

fn command_spec(command: &OsStr) -> Result<&'static VerbSpec, String> {
    let name = command
        .to_str()
        .ok_or_else(|| format!("verb {command:?} must be valid UTF-8"))?;
    VERBS
        .iter()
        .find(|spec| spec.name == name)
        .ok_or_else(|| format!("unknown verb {name:?}"))
}

fn usage_error(spec: Option<&VerbSpec>, error: &str) -> ExitCode {
    let verb = spec.map_or_else(String::new, |spec| format!(" {}", spec.name));
    errln!("ck models: {error}; run 'ck models{verb} --help' for usage");
    ExitCode::from(2)
}

fn finish(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            errln!("ck models: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Clone, Copy)]
enum Output {
    Report,
    Required,
}

impl Output {
    fn stdout(
        self,
        write: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
    ) -> Result<(), String> {
        self.write(io::stdout().lock(), write)
            .map_err(|error| format!("could not write stdout: {error}"))
    }

    fn write(
        self,
        out: impl io::Write,
        write: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
    ) -> io::Result<()> {
        match self {
            Self::Report => in_blocks(Report::new(out), |out| write(out)),
            Self::Required => in_blocks(out, |out| write(out)),
        }
    }
}

/// Standard output writes at each end of a line, also to a file or a pipe, and the
/// whole catalog has hundreds of thousands of lines.
fn in_blocks<W: io::Write>(
    out: W,
    write: impl FnOnce(&mut io::BufWriter<W>) -> io::Result<()>,
) -> io::Result<()> {
    let mut out = io::BufWriter::with_capacity(64 * 1024, out);
    write(&mut out)?;
    out.flush()
}

/// Drop any module identity inherited from the environment.
///
/// `subc-client-rs` binds the connection's caller identity from the launch
/// environment. Remove it before connecting: an operator CLI is not the
/// supervised module whose shell it may have inherited.
///
/// Those variables are injected by the supervisor into a supervised module's
/// process. A CLI is not a module. But an operator running this from a shell
/// inside a module's environment — which is how an agent-driven invocation
/// happens — inherits that module's id and its live nonce, and every route this
/// CLI opens is then attributed to that module.
///
/// Found by running the CLI against a lab daemon, where it failed with
/// `bad_consumer_identity (consumer_identity for module_id 'aft' did not match
/// a supervised launch nonce)`. The failure was luck: the lab daemon has no
/// `aft` module, so the nonce did not match. Against the real daemon the nonce
/// WOULD have matched, the call would have succeeded, and the impersonation
/// would have been invisible.
///
/// Clearing them here rather than passing an explicit identity, because the
/// honest statement is that this process has no module identity at all — not
/// that it has a different one.
///
/// `SUBC_LAUNCH_NONCE_FD` goes too. The daemon now hands a module its nonce
/// through a pipe whose descriptor number that variable names, and a shell
/// spawned from the module inherits the variable without the pipe. The SDK
/// only reads the nonce after finding `SUBC_MODULE_ID`, so removing that is
/// enough today; but a reader that ever consulted the descriptor variable
/// first would read and close whatever unrelated file this process happens
/// to hold at that number.
fn disown_inherited_module_identity() {
    // Before any task is spawned, so no other thread can be reading the
    // environment concurrently.
    env::remove_var("SUBC_MODULE_ID");
    env::remove_var("SUBC_LAUNCH_NONCE");
    env::remove_var("SUBC_LAUNCH_NONCE_FD");
}

struct Args {
    verb: Verb,
    provider: Option<String>,
    auth_method: Option<String>,
    model: Option<String>,
    elo: Option<serde_json::Number>,
    eq: Option<serde_json::Number>,
    grade: Option<serde_json::Number>,
    kind: Option<String>,
    graded_effort: Option<String>,
    effort_grade: Option<String>,
    workload: Option<String>,
    effort_default: Option<String>,
    effort_minimum: Option<String>,
    exclude: bool,
    withdraw: bool,
    prefix: Option<String>,
    fact: Option<String>,
    fact_prefix: Option<String>,
    served: bool,
    at_ms: Option<i64>,
    prefixes: Vec<String>,
    include_retired: bool,
    polls: Option<u32>,
    fields: Vec<String>,
    from_ms: Option<i64>,
    until_ms: Option<i64>,
    reason: Option<String>,
    observation: Option<i64>,
    commit: bool,
    /// An explicit `--subc` path, or `None` to discover.
    ///
    /// An override is EXCLUSIVE rather than first-in-a-list: a path the operator
    /// named and got wrong must fail loudly, not fall through to whichever
    /// daemon discovery happens to find. Otherwise the reply is true and about
    /// the wrong machine, and every later conclusion inherits that while the
    /// operator believes they are reading the one they named.
    connection_file: Option<PathBuf>,
    json: bool,
}

/// The tool name and request body a command produces, with no I/O.
///
/// # Why this is a function and not the body of `run`
///
/// It was inline, so the only way to see a request was to send one — which
/// meant the REQUEST BODY had never been asserted anywhere. Mutation proved
/// the cost: flipping `!args.commit` to `args.commit`, turning every preview
/// into a write and every commit into a no-op, survived the whole suite.
///
/// A test of the parsed FLAG cannot catch that, and I wrote one first: it
/// proved `--commit` sets a bool and said nothing about what crosses the
/// wire. Same defect as testing a rendered field instead of rendered output,
/// which this repo has now produced three times in a day — the artifact under
/// test has to be the thing that ships.
fn request_for(args: &Args) -> Result<(&'static str, serde_json::Value), String> {
    match args.verb {
        Verb::Grade | Verb::WithdrawGrade | Verb::Decommission | Verb::Restore | Verb::Workload => {
            let model = args
                .model
                .as_ref()
                .ok_or("a positional <model> or --model <key> is required")?;
            let reason = args
                .reason
                .as_ref()
                .filter(|r| !r.trim().is_empty())
                .ok_or("a nonempty --reason is required")?;
            let mut body =
                serde_json::json!({"model":model,"reason":reason,"dry_run":!args.commit});
            if args.verb == Verb::Workload {
                let workload = args
                    .workload
                    .as_deref()
                    .filter(|w| fusiform_protocol::WORKLOADS.contains(w))
                    .ok_or("<workload> must be reason, code, synthesize, lookup or quick")?;
                body["workload"] = serde_json::json!(workload);
                if args.exclude && args.withdraw {
                    return Err("--exclude cannot be combined with --withdraw".into());
                }
                if args.exclude || args.withdraw {
                    if args.effort_default.is_some() || args.effort_minimum.is_some() {
                        return Err(
                            "--exclude and --withdraw cannot be combined with --default or --minimum".into(),
                        );
                    }
                    body[if args.exclude { "exclude" } else { "withdraw" }] =
                        serde_json::json!(true);
                } else {
                    body["effort_default"] = serde_json::json!(args
                        .effort_default
                        .as_deref()
                        .ok_or("workload requires --default, --exclude or --withdraw")?);
                    if let Some(effort) = &args.effort_minimum {
                        body["effort_minimum"] = serde_json::json!(effort);
                    }
                }
                return Ok((fusiform_protocol::TOOL_QUALITY_WORKLOAD, body));
            }
            if let Some(kind) = &args.kind {
                if !matches!(
                    kind.as_str(),
                    "transcription" | "speech" | "image" | "video" | "search" | "decision"
                ) {
                    return Err(
                        "--kind must be transcription, speech, image, video, search or decision"
                            .into(),
                    );
                }
                body["kind"] = serde_json::json!(kind);
            }
            if let Some(effort) = &args.effort_grade {
                if args.kind.is_some() || args.graded_effort.is_some() {
                    return Err("--effort-grade cannot be combined with --kind or --effort".into());
                }
                body["effort_grade"] = serde_json::json!(effort);
            }
            if args.verb == Verb::Grade && !args.withdraw {
                if let Some(effort) = &args.graded_effort {
                    if args.kind.is_some() {
                        return Err("--effort cannot be combined with --kind".into());
                    }
                    body["graded_effort"] = serde_json::json!(effort);
                }
                let dimensions = match (&args.elo, &args.eq, &args.grade, &args.kind) {
                    (Some(elo), Some(eq), None, None) => vec![("elo", elo), ("eq", eq)],
                    (None, None, Some(grade), Some(_)) => vec![("grade", grade)],
                    _ => return Err("grade needs either --elo and --eq without --kind, or --kind K --grade N, never both".into()),
                };
                for (name, value) in dimensions {
                    if !value.as_f64().is_some_and(|n| n.is_finite() && n > 0.0) {
                        return Err(format!("--{name} must be a finite positive number"));
                    }
                    body[name] = serde_json::Value::Number(value.clone());
                }
                Ok((fusiform_protocol::TOOL_QUALITY_GRADE, body))
            } else {
                if args.withdraw
                    && (args.elo.is_some()
                        || args.eq.is_some()
                        || args.grade.is_some()
                        || args.graded_effort.is_some())
                {
                    return Err(
                        "--withdraw cannot be combined with --elo, --eq, --grade or --effort"
                            .into(),
                    );
                }
                let tool = match args.verb {
                    Verb::Decommission => fusiform_protocol::TOOL_QUALITY_DECOMMISSION,
                    Verb::Restore => fusiform_protocol::TOOL_QUALITY_RESTORE,
                    _ => fusiform_protocol::TOOL_QUALITY_WITHDRAW,
                };
                if args.withdraw && matches!(args.verb, Verb::Decommission | Verb::Restore) {
                    body["withdraw"] = serde_json::json!(true);
                }
                Ok((tool, body))
            }
        }
        Verb::Grades => {
            if args.model.is_some() && args.prefix.is_some() {
                return Err("--model and --prefix are exclusive".into());
            }
            let mut body = serde_json::json!({});
            if let Some(model) = &args.model {
                body["model"] = serde_json::json!(model);
            }
            if let Some(prefix) = &args.prefix {
                body["prefix"] = serde_json::json!(prefix);
            }
            Ok((fusiform_protocol::TOOL_QUALITY_GRADES, body))
        }
        Verb::Marks => Ok((
            fusiform_protocol::TOOL_QUALITY_MARKS,
            args.model.as_ref().map_or_else(
                || serde_json::json!({}),
                |model| serde_json::json!({"model":model}),
            ),
        )),
        Verb::Status => {
            let mut a = serde_json::Map::new();
            if let Some(n) = args.polls {
                a.insert("polls".into(), serde_json::json!(n));
            }
            Ok((fusiform_protocol::TOOL_STATUS, serde_json::Value::Object(a)))
        }
        Verb::Get => {
            let mut a = serde_json::Map::new();
            if let Some(p) = &args.provider {
                a.insert("provider_id".into(), serde_json::json!(p));
            } else {
                a.insert("paged".into(), serde_json::json!(true));
            }
            if let Some(method) = &args.auth_method {
                a.insert("auth_method".into(), serde_json::json!(method));
            }
            if let Some(m) = &args.model {
                a.insert("model_id".into(), serde_json::json!(m));
            }
            if let Some(at) = args.at_ms {
                a.insert("at_ms".into(), serde_json::json!(at));
            }
            if !args.prefixes.is_empty() {
                a.insert("fact_prefixes".into(), serde_json::json!(args.prefixes));
            }
            if args.include_retired {
                a.insert("include_retired".into(), serde_json::json!(true));
            }
            Ok((fusiform_protocol::TOOL_GET, serde_json::Value::Object(a)))
        }
        Verb::History => {
            let provider = args.provider.as_ref().ok_or(MODEL_FORMS)?;
            let model = args.model.as_ref().ok_or("history needs --model")?;
            if args.fact.is_some() == args.fact_prefix.is_some() {
                return Err("history needs exactly one of --fact and --fact-prefix".into());
            }
            let mut body = serde_json::json!({"provider_id":provider, "model_id":model});
            if let Some(fact) = &args.fact {
                body["fact_key"] = fact.clone().into();
            }
            if let Some(prefix) = &args.fact_prefix {
                body["fact_prefix"] = prefix.clone().into();
            }
            if args.served {
                body["served"] = true.into();
            }
            Ok((fusiform_protocol::TOOL_HISTORY, body))
        }
        Verb::Correct => {
            let provider = args.provider.as_ref().ok_or(MODEL_FORMS)?;
            let model = args.model.as_ref().ok_or("correct needs --model")?;
            let reason = args
                .reason
                .as_ref()
                .ok_or("correct needs --reason naming the finding document")?;
            let from = args.from_ms.ok_or("correct needs --from")?;
            let until = args.until_ms.ok_or("correct needs --until")?;
            if args.fields.is_empty() {
                return Err("correct needs at least one --field".to_string());
            }

            // Fact keys are translated to the served FieldId spelling here so an
            // operator types what they already read in `history` and `get`
            // output, rather than a JSON object.
            let fields: Vec<serde_json::Value> = args
                .fields
                .iter()
                .map(|k| field_id_for_fact_key(k).map_err(|e| format!("--field: {e}")))
                .collect::<Result<_, _>>()?;

            Ok((
                fusiform_protocol::TOOL_CORRECT,
                serde_json::json!({
                    "provider_id": provider,
                    "model_id": model,
                    "fields": fields,
                    "affected_from_ms": from,
                    "affected_until_ms": until,
                    "reason": reason,
                    "dry_run": !args.commit,
                }),
            ))
        }
        Verb::PlanPrices => {
            let mut body = serde_json::Map::new();
            // Omitted rather than sent as null: the wire fields are
            // Option-with-default, and an explicit null would reach a
            // stricter future decoder as a value rather than an absence.
            if let Some(p) = &args.provider {
                body.insert("provider_id".into(), serde_json::json!(p));
            }
            if let Some(at) = args.at_ms {
                body.insert("at_ms".into(), serde_json::json!(at));
            }
            Ok((
                fusiform_protocol::TOOL_PLAN_PRICES,
                serde_json::Value::Object(body),
            ))
        }
        Verb::MarkArtifact => {
            let observation = args
                .observation
                .ok_or("mark-artifact needs --observation naming the poll")?;
            let reason = args
                .reason
                .as_ref()
                .ok_or("mark-artifact needs --reason naming the evidence record")?;
            Ok((
                fusiform_protocol::TOOL_MARK_ARTIFACT,
                serde_json::json!({
                    "observation_id": observation,
                    "reason": reason,
                    // Same inversion as `correct`: the wire asks whether this is
                    // a preview, and the flag asks whether to write.
                    "dry_run": !args.commit,
                }),
            ))
        }
        Verb::RetractArtifact => {
            let observation = args
                .observation
                .ok_or("retract-artifact needs --observation naming the marked poll")?;
            let reason = args
                .reason
                .as_ref()
                .ok_or("retract-artifact needs --reason: withdrawing a mark changes what every consumer of last_changed_at reads")?;
            Ok((
                fusiform_protocol::TOOL_RETRACT_ARTIFACT,
                serde_json::json!({
                    "observation_id": observation,
                    "reason": reason,
                    "dry_run": !args.commit,
                }),
            ))
        }
    }
}

/// Settle which model a `--model` that starts with its own provider's name means.
///
/// The prefix can be part of the ID (`openrouter/pareto-code` at `openrouter`) or
/// only repeat the provider (`openai/gpt-5.5` at `openai`). The ID as given wins.
/// The shorter one is taken only if the module says that it doesn't know the given one
/// and knows the shorter. A read of its own asks that, because the command itself can
/// be refused for other reasons, and a correction must not then land on another model.
///
/// A model that is gone has no current card, but it can have a past. So for a read of
/// the past, the shorter one is only returned, to ask for if the module has nothing
/// under the given one.
async fn choose_model_id<'a>(
    consumer: &SubcConsumer,
    args: &'a Args,
    arguments: &mut serde_json::Value,
) -> Option<&'a str> {
    let (provider, given) = (args.provider.as_ref()?, args.model.as_ref()?);
    let short = without_provider(given, provider).filter(|id| !id.is_empty())?;
    let card = |model: &str| {
        let read = serde_json::json!({
            "provider_id": provider, "model_id": model, "fact_prefixes": ["existence"],
        });
        call(consumer, fusiform_protocol::TOOL_GET, read)
    };
    // Any other error says nothing about the ID, so the given one stays.
    if !matches!(card(given).await, Err(CallFailure::NoCoverage(_))) {
        return None;
    }
    if args.verb == Verb::History || args.at_ms.is_some() {
        return Some(short);
    }
    if card(short).await.is_ok() {
        arguments["model_id"] = short.into();
    }
    None
}

async fn run(args: Args, tool: &str, mut arguments: serde_json::Value) -> Result<(), String> {
    let consumer = connect(args.connection_file.as_deref()).await?;
    let short = choose_model_id(&consumer, &args, &mut arguments).await;
    let mut note = String::new();
    let response = if args.verb == Verb::Get && args.provider.is_none() {
        let merged =
            read_catalog_pages(arguments, |arguments| call(&consumer, tool, arguments)).await;
        consumer.close().await;
        let merged = merged?;
        if args.json {
            return Output::Required.stdout(|mut out| catalog_json::write(&mut out, &merged));
        }
        serde_json::to_value(merged).map_err(|e| e.to_string())?
    } else {
        let mut raw = call(&consumer, tool, arguments.clone()).await;
        let has_none = matches!(raw, Err(CallFailure::NoCoverage(_)));
        if let Some(short) = short.filter(|_| has_none) {
            arguments["model_id"] = short.into();
            // If neither exists, the refusal names what was typed.
            raw = call(&consumer, tool, arguments).await.or(raw);
        }
        let raw = raw.map_err(|e| e.to_string())?;
        let response = serde_json::from_slice(&raw)
            .map_err(|e| format!("{tool} returned a body that did not parse: {e}"))?;
        let mut history = None;
        if let Some(read) = judgment_notes::read_for(&args, &response) {
            let model = serde_json::json!({"model": args.model});
            history = match call(&consumer, read, model).await {
                Ok(raw) => serde_json::from_slice(&raw).ok(),
                // The model has no grades or marks at all.
                Err(CallFailure::NoCoverage(_)) => Some(serde_json::json!({})),
                // A write that was saved must not look like a failed one.
                Err(_) => None,
            };
        }
        consumer.close().await;
        note = judgment_notes::render(&args, &response, history.as_ref());
        response
    };

    let output = if args.json || args.commit || args.verb == Verb::Restore {
        Output::Required
    } else {
        Output::Report
    };
    output
        .stdout(|mut out| {
            write_reply(&mut out, &args, &response)?;
            write!(out, "{note}")
        })
        .map_err(|error| {
            if !args.commit {
                return error;
            }
            let recorded = match args.verb {
                Verb::Correct => response["written"] == true,
                Verb::MarkArtifact | Verb::RetractArtifact => response["committed"] == true,
                _ => response["dry_run"] == false,
            } || response["catalog_withheld"] == true;
            if recorded {
                format!("{error}; the change was recorded, do not retry it")
            } else {
                format!("{error}; the module answered the commit, check its result before retrying")
            }
        })
}

fn write_reply(
    out: &mut impl io::Write,
    args: &Args,
    response: &serde_json::Value,
) -> io::Result<()> {
    if args.json {
        serde_json::to_writer_pretty(&mut *out, response)?;
        return writeln!(out);
    }
    match args.verb {
        Verb::Status => print_status(out, response),
        Verb::Get => catalog_render::print_catalog(out, response),
        Verb::History => write!(out, "{}", render_history(response)),
        Verb::Correct => print_correction(out, response),
        Verb::PlanPrices => write!(out, "{}", render_plan_prices(response)),
        Verb::MarkArtifact => writeln!(out, "{}", render_mark(response)),
        Verb::RetractArtifact => writeln!(out, "{}", render_retraction(response)),
        Verb::Grade
        | Verb::WithdrawGrade
        | Verb::Grades
        | Verb::Decommission
        | Verb::Restore
        | Verb::Marks
        | Verb::Workload => {
            write!(out, "{}", render_grades(response))
        }
    }
}

#[derive(Debug)]
enum CallFailure {
    SnapshotChanged,
    NoCoverage(String),
    Other(String),
}

impl std::fmt::Display for CallFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SnapshotChanged => {
                f.write_str("catalog changed since the first page; restart from page one")
            }
            Self::NoCoverage(message) | Self::Other(message) => f.write_str(message),
        }
    }
}

impl From<String> for CallFailure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

fn classify_call_error(tool: &str, error: subc_client_rs::CallError) -> CallFailure {
    if let subc_client_rs::CallError::Module(body) = &error {
        // Keyed on the code alone: message text is for people and may change.
        if body.code == fusiform_protocol::CODE_CATALOG_CHANGED {
            return CallFailure::SnapshotChanged;
        }
        if body.code == fusiform_protocol::CODE_NO_COVERAGE {
            return CallFailure::NoCoverage(format!("{tool} failed: {error}"));
        }
    }
    CallFailure::Other(format!("{tool} failed: {error}"))
}

async fn read_catalog_pages<F, Fut>(
    first_request: serde_json::Value,
    mut fetch: F,
) -> Result<fusiform_protocol::CatalogGetResponse, String>
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, CallFailure>>,
{
    let mut restarts = 0;
    'restart: loop {
        let mut request = first_request.clone();
        let mut merged: Option<fusiform_protocol::CatalogGetResponse> = None;
        let mut seen_overrides = std::collections::HashSet::new();
        loop {
            let raw = match fetch(request.clone()).await {
                Ok(raw) => raw,
                Err(CallFailure::SnapshotChanged) => {
                    if restarts == 3 {
                        return Err("catalog kept changing; gave up after 3 restarts".into());
                    }
                    restarts += 1;
                    continue 'restart;
                }
                Err(error) => return Err(error.to_string()),
            };
            let mut page: fusiform_protocol::CatalogGetResponse = serde_json::from_slice(&raw)
                .map_err(|e| {
                    if e.is_data() {
                        format!("invalid catalog page: {e}")
                    } else {
                        format!(
                            "{} returned a body that did not parse: {e}",
                            fusiform_protocol::TOOL_GET
                        )
                    }
                })?;
            if merged.as_ref().is_some_and(|old| {
                old.catalog_version != page.catalog_version || old.trust_id != page.trust_id
            }) {
                if restarts == 3 {
                    return Err("catalog kept changing; gave up after 3 restarts".into());
                }
                restarts += 1;
                continue 'restart;
            }
            // Keep first-seen order, including on the first page. Index the
            // full row so two disclosures that differ only in value stay distinct.
            page.overrides.retain(|entry| {
                let fusiform_protocol::LocalOverrideWire {
                    key,
                    fact,
                    published,
                    local,
                    set_at_ms,
                    reason,
                } = entry;
                seen_overrides.insert((
                    key.clone(),
                    fact.clone(),
                    published.clone(),
                    local.clone(),
                    *set_at_ms,
                    reason.clone(),
                ))
            });
            let next = page.next_page_token.take();
            if let Some(merged) = &mut merged {
                // Total destructuring: a list field added to the response must
                // be merged here or this stops compiling. Naming the merged
                // fields one by one dropped `canonical_links` and
                // `wire_corrections` from every page after the first.
                let fusiform_protocol::CatalogGetResponse {
                    source: _,
                    trust_id: _,
                    next_page_token: _,
                    resolved_at_ms: _,
                    catalog_version: _,
                    models,
                    curated,
                    login_methods,
                    quality_scores,
                    overrides,
                    withheld,
                    retired,
                    uncertain,
                    aliased,
                    canonical_links,
                    speed_twins,
                    wire_corrections,
                    fact_overrides,
                    plane: _,
                    billing_rules,
                    time_windows,
                } = page;
                merged.models.extend(models);
                merged.curated.extend(curated);
                merged.login_methods.extend(login_methods);
                if quality_scores.as_ref().is_some_and(|incoming| {
                    merged
                        .quality_scores
                        .as_ref()
                        .is_none_or(|current| incoming.graded_at_ms > current.graded_at_ms)
                }) {
                    merged.quality_scores = quality_scores;
                }
                merged.overrides.extend(overrides);
                merged.withheld.extend(withheld);
                merged.retired.extend(retired);
                merged.uncertain.extend(uncertain);
                merged.aliased.extend(aliased);
                merged.canonical_links.extend(canonical_links);
                merged.speed_twins.extend(speed_twins);
                merged.wire_corrections.extend(wire_corrections);
                merged.fact_overrides.extend(fact_overrides);
                merged.billing_rules.extend(billing_rules);
                // Each page carries the definitions of its own providers only.
                merged.time_windows.extend(time_windows);
            } else {
                merged = Some(page);
            }
            match next {
                Some(token) => request["page_token"] = token.into(),
                None => return Ok(merged.unwrap()),
            }
        }
    }
}

/// The connection-file ladder now lives in `subc-transport`, and this CLI calls
/// it.
///
/// Four rungs were reproduced here, dated against `ck`'s own reader, because a
/// copy of a sibling's behaviour cannot break loudly: a divergence would send
/// this CLI to a path the daemon never wrote, and the reply would be true and
/// about the wrong machine.
///
/// The copy existed for a real reason — `bootstrap::connection_file_path()` is
/// the DAEMON'S WRITER, answering "where do I put the file", and in a shell
/// without `XDG_RUNTIME_DIR` it answers the temp fallback. Calling it made
/// `ck models status` fail naming a temp path while `ck health` served fine in
/// the same terminal (reported 2026-08-13). A writer's question cannot answer a
/// reader's one.
///
/// `subc_client_rs::discovery_candidates` is the reader, moved verbatim out of
/// `ck` so that no CLI reproduces it. Its exclusivity rules and its
/// empty-is-unset filter are the two properties this file used to state
/// separately, and a second statement of a rule is a thing that can drift from
/// it.
async fn connect(override_path: Option<&Path>) -> Result<SubcConsumer, String> {
    // The ladder is the transport crate's, not a copy of it.
    //
    // Four rungs lived here, dated against `ck`'s own reader because a copy
    // cannot break loudly: a divergence would send this CLI to a path the
    // daemon never wrote, and the reply would be true and about the wrong
    // machine. `subc_client_rs::discovery_candidates` is that reader, moved
    // verbatim into a library so no CLI has to reproduce it. The exclusivity of
    // `--subc` and `SUBC_CONNECTION_FILE` and the empty-is-unset filter now live
    // inside it, which is where a caller cannot reimplement them as "try it
    // first, fall through".
    let candidates = subc_client_rs::discovery_candidates(
        override_path,
        std::env::var_os("SUBC_CONNECTION_FILE").as_deref(),
    );

    let mut tried: Vec<String> = Vec::new();
    for path in &candidates {
        match SubcConsumer::connect(path, ConsumerOptions::default()).await {
            Ok(consumer) => return Ok(consumer),
            Err(e) => tried.push(format!("  {}: {e}", path.display())),
        }
    }

    // Name every candidate, not just the first file on the ladder.
    Err(format!(
        "could not reach subc. Tried {} path(s):\n{}\n\
         If the daemon is running, name its connection file with --subc.",
        candidates.len(),
        tried.join("\n")
    ))
}

async fn call(
    consumer: &SubcConsumer,
    tool: &str,
    arguments: serde_json::Value,
) -> Result<Vec<u8>, CallFailure> {
    // Through the owner's constructor: `BindIdentity` became non-exhaustive in
    // subc-protocol 0.18, so a struct literal here would break on every field
    // the owner adds — and, worse, a field added with a plausible default would
    // be filled by whoever absorbed the wave rather than by whoever knows what
    // it means.
    //
    // A per-invocation session: the CLI is not a durable participant, and
    // reusing one id across invocations would make two concurrent operator
    // commands look like one session to anything counting them.
    let identity = BindIdentity::new("fusiform-cli", format!("cli-{}", process::id()));

    let body = serde_json::to_vec(&serde_json::json!({
        "name": tool,
        "arguments": arguments,
    }))
    .map_err(|e| e.to_string())?;

    let opts = CallOptions {
        timeout: CALL_TIMEOUT,
        ..CallOptions::default()
    };

    consumer
        .call(
            RouteTarget::ToolProvider {
                module_id: fusiform_protocol::MODULE_ID.to_string(),
            },
            identity,
            body,
            opts,
        )
        .await
        .map_err(|e| classify_call_error(tool, e))
}

fn print_status(out: &mut impl io::Write, response: &serde_json::Value) -> io::Result<()> {
    let get = |k: &str| response.get(k);
    write!(out, "{}", render_status_source(response))?;
    if let Some(name) = get("legacy_store_moved_to").and_then(|v| v.as_str()) {
        writeln!(
            out,
            "Previous models.dev database moved to {name}; started with a fresh store."
        )?;
    }
    if get("history_loading").and_then(|v| v.as_bool()) == Some(true) {
        writeln!(
            out,
            "price history    still loading; dated reads, history and grading work once it is there"
        )?;
    }
    writeln!(
        out,
        "catalog version  {}",
        get("catalog_version")
            .and_then(|v| v.as_i64())
            .unwrap_or(-1)
    )?;
    if let Some(rates_version) = get("rates_version").and_then(|v| v.as_u64()) {
        writeln!(out, "rates version    {rates_version}")?;
    }
    let models = get("model_count").and_then(|v| v.as_i64()).unwrap_or(-1);
    // Pricing coverage beside the model total, because the total cannot express
    // it: measured on the live catalog, 420 of 6,293 models carry no rate at
    // all. Shown only when some model is unpriced, and omitted entirely by a
    // module too old to report it — an absent field is not zero coverage.
    let unpriced = get("models_priced")
        .and_then(|v| v.as_i64())
        .filter(|priced| *priced < models)
        .map(|priced| format!("  ({} with no rate)", models - priced))
        .unwrap_or_default();
    writeln!(out, "models           {models}{unpriced}")?;
    writeln!(
        out,
        "eras             {}",
        get("era_count").and_then(|v| v.as_i64()).unwrap_or(-1)
    )?;
    // Where the record starts, so an operator knows how far back `get --at`
    // can reach before it is refused. Omitted by a module too old to report
    // it, and on an empty store, rather than printed as a guess.
    if let Some(begins) = get("history_begins_at_ms").and_then(|v| v.as_i64()) {
        writeln!(out, "history from     {}", format_instant(begins))?;
    }
    write!(out, "{}", render_bus(response))?;
    // Failed polls across the WHOLE history, printed before the poll window
    // rather than inside it.
    //
    // The window is ten by default and the live store's only failure sits about
    // forty polls back, so an operator sees ten clean rows and nothing telling
    // them to look further. This line is what tells them, and it names the flag
    // that would show it — a count with no way to reach the detail is a
    // diagnostic an operator has to guess at.
    write!(out, "{}", render_failures(response))?;

    let Some(polls) = get("recent_polls").and_then(|v| v.as_array()) else {
        return Ok(());
    };
    if polls.is_empty() {
        // Distinct from "no changes": a store with no observations at all has
        // never polled, which is a different situation from polling quietly.
        return writeln!(out, "\nno polls recorded yet");
    }

    writeln!(out, "\nrecent polls (newest first)")?;
    if get("history_loading").and_then(|v| v.as_bool()) == Some(true)
        && polls.iter().all(|poll| poll["observation_id"].is_null())
    {
        writeln!(
            out,
            "  no observation ids yet: they change when the price history is there"
        )?;
    }
    for poll in polls {
        writeln!(out, "{}", render_status_poll(poll))?;
    }
    Ok(())
}

fn render_status_poll(poll: &serde_json::Value) -> String {
    let at = poll["observed_at_ms"].as_i64().unwrap_or(0);
    let outcome = poll["outcome"].as_str().unwrap_or("?");
    let observation = poll["observation_id"]
        .as_i64()
        .map(|id| format!("  observation {id}"))
        .unwrap_or_default();
    let class = poll["failure_class"]
        .as_str()
        .map(|c| format!(" ({c})"))
        .unwrap_or_default();
    let took = poll["duration_ms"]
        .as_i64()
        .map(|d| format!("  {d}ms"))
        .unwrap_or_default();
    format!(
        "  {}{observation}  {outcome}{class}{took}{}",
        format_instant(at),
        render_changes(poll.get("changes"))
    )
}

/// The failed-poll history line, or nothing when no poll has ever failed.
///
/// Returned rather than printed so the COMPOSED SENTENCE is what gets tested.
/// This file has already shipped `1 models arrived` to production: every unit
/// test of the pluralisation passed, because the pluralisation was correct and
/// the defect was in the caller. Nothing exercised the line an operator reads.
/// Whether readers are being woken on the bus, so an operator can check the
/// publisher without reading health metrics. Silent for a module too old to
/// report it. The counts are this process's only: a restart starts them again.
fn render_bus(response: &serde_json::Value) -> String {
    let failures = response
        .get("bus_publish_failures")
        .and_then(|v| v.as_u64())
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX));
    let published = response
        .get("bus_published_version")
        .and_then(|v| v.as_i64());
    if failures.is_none() && published.is_none() {
        return String::new();
    }
    let mut line = match published {
        Some(version) => format!("bus              published version {version}"),
        None => "bus              nothing published yet in this process".to_string(),
    };
    if let Some(failures) = failures.filter(|n| *n > 0) {
        line.push_str(&format!(", {} in this process", count(failures, "failure")));
        if let Some(error) = response.get("bus_last_error").and_then(|v| v.as_str()) {
            line.push_str(&format!(" (last: {error})"));
        }
    }
    line.push('\n');
    line
}

/// The first status line names where the catalog's facts come from.
///
/// The reply field is still called `source`, but the rendered label reads
/// `upstream`. Since fusiform became store-only, a line reading `source`
/// looks like the mode the CLI is in, when the value actually names where
/// the catalog's facts came from: models.dev, relayed by the signed store.
fn render_status_source(response: &serde_json::Value) -> String {
    let source = response["source"].as_str().unwrap_or("?");
    let mut out = format!("upstream         {source}\n");
    let store = &response["store"];
    let Some(url) = store["url"].as_str() else {
        return out;
    };
    let release = match store["release"].as_u64() {
        Some(number) => {
            let applied = store["applied_at_ms"]
                .as_i64()
                .map(|at| format!(" (applied {})", format_instant(at)))
                .unwrap_or_default();
            format!("release {number}{applied}")
        }
        None => "no release applied".into(),
    };
    let _ = writeln!(out, "store            {url}  {release}");
    if let Some(error) = store["last_error"].as_str() {
        let _ = writeln!(out, "store poll error {error}");
    }
    out
}

fn render_failures(response: &serde_json::Value) -> String {
    let Some(f) = response.get("failures") else {
        return String::new();
    };
    let (Some(ever), Some(at)) = (
        f.get("ever").and_then(|v| v.as_i64()),
        f.get("last_at_ms").and_then(|v| v.as_i64()),
    ) else {
        return String::new();
    };

    // The CLASS is what routes an operator: `network` sends them to the
    // upstream, `parse` to the payload, `implausible` to the shrink guard. A
    // count and an instant say THAT and WHEN; without the class the line says
    // something went wrong and not what.
    //
    // Omitted rather than filled when the module is too old to send it, because
    // an invented class sends an operator somewhere specific and wrong.
    let class = f
        .get("last_class")
        .and_then(|v| v.as_str())
        .map(|c| format!(" ({c})"))
        .unwrap_or_default();

    // The window that would actually reach the failure, from the module rather
    // than from a constant.
    //
    // This was `(--polls 60 to see it)`, hardcoded. True when written and
    // false by 2026-08-17: the recorded failure was 196 polls back, so the
    // hint sent an operator to run a costly query that would not show them the
    // failure it pointed at. A number describing a moving relationship has to
    // be computed from it.
    //
    // Absent for TWO reasons, and neither justifies inventing a number: the
    // module predates the field, or its store read failed (`observations_since`
    // is `.ok()`-ed at the producer, so an error arrives here as absence).
    //
    // Rendering nothing is right for both. A hint is an instruction an operator
    // follows, and a wrong one sends them to a window that does not contain the
    // failure — which is the defect the derived hint replaced, when a hardcoded
    // `--polls 60` pointed 196 polls short.
    //
    // What this cannot do is distinguish them, and that is a real limit rather
    // than an oversight: a store error and an old module produce the same
    // silence. Naming it here because the second cause is invisible from this
    // side — the value is honest, the ambiguity is the cost.
    let hint = f
        .get("polls_back")
        .and_then(|v| v.as_i64())
        .map(|n| format!("  (--polls {n} to see it)"))
        .unwrap_or_default();

    format!(
        "failed polls     {ever} ever, last {}{class}{hint}\n",
        format_instant(at)
    )
}

/// The whole history block as a string, printed once by the caller.
///
/// It printed directly until now, which is the one shape this codebase already
/// settled against: after a double-render defect the rule became that nothing
/// below the entry point prints, so a block added to one path and not another
/// is MISSING rather than doubled.
///
/// The concrete cost of the exception was that `render_last_changed` was
/// testable and the CALL that prints it was not — deleting the call survived
/// the whole suite. A function that prints cannot be driven by a test without
/// capturing stdout, so its callers go untested by construction, and this file
/// has now produced three served-but-unrendered fields.
fn render_history(response: &serde_json::Value) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{}/{}  {}\n",
        response
            .get("provider_id")
            .and_then(|v| v.as_str())
            .unwrap_or("?"),
        response
            .get("model_id")
            .and_then(|v| v.as_str())
            .unwrap_or("?"),
        response
            .get("fact_key")
            .or_else(|| response.get("fact_prefix"))
            .and_then(|v| v.as_str())
            .unwrap_or("?"),
    ));

    out.push('\n');

    if let Some(keys) = response.get("fact_keys").and_then(|value| value.as_array()) {
        for key in keys {
            let key = key.as_str().unwrap_or("?");
            let _ = writeln!(out, "  {key}");
            if let Some(segments) = response.get("served_by_key").and_then(|all| all.get(key)) {
                out.push_str(&render_history_segments(segments));
            }
        }
        if keys.is_empty() {
            out.push_str("no historical keys under this prefix\n");
        }
        return out;
    }
    if let Some(segments) = response.get("served") {
        out.push_str(&render_history_segments(segments));
        if let Some(origin) = response
            .get("inherited_from")
            .filter(|o| o["mapping"] == "current")
        {
            let _ = writeln!(
                out,
                "current alias mapping: {}/{} (not dated)",
                origin["provider_id"].as_str().unwrap_or("?"),
                origin["model_id"].as_str().unwrap_or("?")
            );
        }
        return out;
    }

    let Some(eras) = response.get("eras").and_then(|v| v.as_array()) else {
        return out;
    };
    if eras.is_empty() {
        if let Some(row) = response.get("curated").filter(|v| v.is_object()) {
            let _ = writeln!(
                out,
                "\nno eras here: this row is curated at read time, not stored upstream"
            );
            let _ = writeln!(out, "source: {}", row["source_ref"].as_str().unwrap_or("?"));
            return out;
        }
        // An empty history that is not an absence.
        //
        // The value IS served on this row, derived at serve time from another
        // provider's published price, so there are no eras here and never will
        // be. Saying "check the fact key" would send an operator to hunt a typo
        // in a key `catalog.get` had just answered.
        //
        // The origin is named because it is the actionable half: the question
        // behind "show me this fact's history" is when the price changed, and
        // that history exists — on the row this value came from.
        if let Some(origin) = response.get("inherited_from") {
            let provider = origin
                .get("provider_id")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            // The origin names its own model id when it differs from the one
            // asked about (a curated alias); an open-weight origin shares the
            // requested id and omits it.
            let target_model = origin.get("model_id").and_then(|v| v.as_str());
            let model = target_model
                .or_else(|| response.get("model_id").and_then(|v| v.as_str()))
                .unwrap_or("?");
            let fact = response
                .get("fact_key")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            if origin.get("basis").and_then(|v| v.as_str()) == Some("alias") {
                out.push_str(&format!(
                    "\nno eras here: fusiform never observed this id; it is a \
                     curated alias of {provider}/{model}, whose facts are served \
                     under it on current reads\n"
                ));
            } else {
                out.push_str(&format!(
                    "\nno eras here: this provider publishes no rate, so the value \
                     is served from {provider}'s card for the same weights\n"
                ));
            }
            out.push_str(&format!(
                "its history is at: ck models history --provider {provider} \
                 --model {model} --fact {fact}\n"
            ));
            return out;
        }
        // By the time this renders, the route has already refused an unknown
        // provider and an unknown model. So the remaining causes really are
        // about the fact: either the key is mistyped, or the model genuinely
        // has no era for it — a model with no reasoning rate, for instance.
        //
        // The earlier comment here named a typo in the key as the cause while
        // the route still answered all three cases identically, so an operator
        // who mistyped the MODEL was pointed at the key.
        out.push_str(
            "\nno eras recorded for this fact: the model exists, so check the \
             fact key\n",
        );
        return out;
    }

    out.push('\n');
    for era in eras {
        let at = era
            .get("boundary_at_ms")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let kind = era
            .get("boundary_kind")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let value = era.get("value").cloned().unwrap_or(serde_json::Value::Null);

        // The window is the honest part: for an observed boundary the change
        // happened somewhere inside it, and printing only the boundary would
        // imply fusiform saw the moment it happened.
        let window = match era.get("window_from_ms").and_then(|v| v.as_i64()) {
            Some(from) => format!(
                "  (changed between {} and {})",
                format_instant(from),
                format_instant(at)
            ),
            None => String::new(),
        };

        out.push_str(&format!(
            "  {}  {kind:<10} {value}{window}\n",
            format_instant(at)
        ));

        // A `corrected` boundary without its extent tells an operator that
        // something was wrong and not what. The reason is recorded in the
        // store; printing the kind alone leaves it there.
        if let Some(c) = era.get("correction") {
            let from = c
                .get("affected_from_ms")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let until = c
                .get("affected_until_ms")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let reason = c.get("reason").and_then(|v| v.as_str()).unwrap_or("");
            out.push_str(&format!(
                "                        corrects {} to {}: {reason}\n",
                format_instant(from),
                format_instant(until)
            ));
        }
    }

    out.push_str(&render_last_changed(response));
    out
}

fn render_history_segments(segments: &serde_json::Value) -> String {
    let mut out = String::new();
    for segment in segments.as_array().into_iter().flatten() {
        let from = format_instant(segment["from_ms"].as_i64().unwrap_or(0));
        let until = segment["until_ms"]
            .as_i64()
            .map(format_instant)
            .unwrap_or_else(|| "still in force".into());
        let state = segment["state"].as_str().unwrap_or("?");
        let _ = write!(out, "  {from} to {until}  {state}");
        if let Some(source) = segment["source"].as_str() {
            let _ = write!(out, " ({source})");
        }
        if let Some(value) = segment.get("value") {
            let _ = write!(out, " {value}");
        }
        if let Some(reason) = segment["reason"].as_str() {
            let _ = write!(out, " {reason}");
        }
        out.push('\n');
        if let Some(detail) = segment.get("override") {
            let _ = writeln!(
                out,
                "    source: {}; replaces: {}",
                detail["source_ref"].as_str().unwrap_or("?"),
                detail["replaces"]
            );
        }
        if let Some(detail) = segment.get("correction") {
            let _ = writeln!(
                out,
                "    correction {} to {}: {}",
                detail["affected_from_ms"],
                detail["affected_until_ms"],
                detail["reason"].as_str().unwrap_or("?")
            );
        }
    }
    if out.is_empty() {
        out.push_str("no dated segments\n");
    }
    out
}

/// When this fact's value last changed, printed after its recorded eras.
///
/// A poll may restate an unchanged value, so the newest era's boundary is not
/// necessarily the last change. The store excludes those representation-only
/// restatements before supplying this timestamp; the era list does not contain
/// enough information for the CLI to derive it.
///
/// Print it even when it agrees with the newest era. Otherwise silence would
/// mean either agreement or a daemon that did not supply the timestamp.
fn render_last_changed(response: &serde_json::Value) -> String {
    let Some(ms) = response.get("last_changed_at_ms").and_then(|v| v.as_i64()) else {
        // Absent on an older daemon, and absent when the store read failed.
        // Rendering nothing is honest for both: a wrong instant here is an
        // assertion about when a price last moved.
        return String::new();
    };

    let newest = response
        .get("eras")
        .and_then(|v| v.as_array())
        .and_then(|e| e.last())
        .and_then(|e| e.get("boundary_at_ms"))
        .and_then(|v| v.as_i64());

    match newest {
        Some(newest) if newest != ms => format!(
            "\nlast genuine change: {}\n  the newest era above is {}, which \
             restated a value already in force\n",
            format_instant(ms),
            format_instant(newest)
        ),
        _ => format!("\nlast genuine change: {}\n", format_instant(ms)),
    }
}

/// What a poll changed, as it appears at the end of a status line.
///
/// Extracted from the print loop so a test can read THE RENDERED LINE rather
/// than the pieces it is built from. The distinction is not academic: the
/// defect that shipped here was `1 models arrived`, which every unit test of
/// `plural` would have passed, because the defect was in the caller and the
/// tests were written in the dialect of tests rather than the dialect of the
/// output.
///
/// The parts are printed rather than the total, and only the non-zero ones, so
/// a line says what happened instead of how much happened. Measured over 11
/// hours of live polling: 72% of era churn was models arriving and leaving
/// rather than facts changing, because an arriving model writes one era per
/// fact it has. One real poll wrote 96 eras for 19 genuine changes.
///
/// Empty when the poll changed nothing, which is the ordinary case — a 304, an
/// unchanged document, or a failure.
fn render_changes(changes: Option<&serde_json::Value>) -> String {
    let Some(c) = changes else {
        return String::new();
    };
    let n = |k: &str| c.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
    let (changed, arrived, withdrawn) = (
        n("facts_changed"),
        n("models_arrived"),
        n("models_withdrawn"),
    );

    let mut parts = Vec::new();
    if changed > 0 {
        parts.push(format!("{} changed", count(changed as usize, "fact")));
    }
    if arrived > 0 {
        parts.push(format!("{} arrived", count(arrived as usize, "model")));
    }
    if withdrawn > 0 {
        parts.push(format!("{withdrawn} withdrawn"));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("  — {}", parts.join(", "))
}

/// The singular or plural form of a noun, for a count.
///
/// Every count in this output is a real quantity that is genuinely 1 sometimes
/// — many polls change exactly one fact, and a single model arriving is the
/// most common non-zero arrival — so "1 models arrived" is not a rare edge
/// case, it is the ordinary reading. Operator output that looks like a debug
/// print invites being read like one.
/// A count and its noun as ONE string: `1 fact`, `2 facts`, `0 facts`.
///
/// # Why this exists rather than a bare pluraliser
///
/// The pluraliser below is correct and always was. What shipped
/// `1 models arrived` to production was the CALLER: a format string with two
/// holes, one fed the count and the other fed a pluralisation of something
/// else. Every unit test of the pluraliser passed, because the pluraliser was
/// never wrong.
///
/// Two holes can disagree. One cannot. This takes the count once and renders
/// both halves from it, so the defect is not a mistake to avoid — it is a
/// sentence that cannot be written.
fn count(n: usize, noun: &str) -> String {
    format!("{n} {}", plural(n as i64, noun))
}

/// The bare pluraliser. **Call [`count`] instead.**
///
/// Correct, and never the thing that was wrong. What shipped `1 models
/// arrived` was a CALLER holding a count in one hole and a pluralisation in
/// the other; the same shape then produced `1 fact(s) would be corrected` and
/// `1 models at ...`, three separate times in one binary.
///
/// It has exactly one production caller — `count` — and
/// `every_plural_goes_through_count` fails if a second appears.
fn plural(n: i64, noun: &str) -> String {
    if n == 1 {
        noun.to_string()
    } else {
        format!("{noun}s")
    }
}

/// Render an epoch-millisecond instant.
///
/// Printed as the raw epoch value plus a UTC rendering, because an operator
/// comparing against a log line needs the number and an operator reading a
/// history needs the date. Formatting by hand rather than adding a date
/// dependency to a CLI that needs exactly this one thing.
fn format_instant(ms: i64) -> String {
    if ms <= 0 {
        return "-".to_string();
    }
    let secs = ms / 1000;
    let days = secs / 86_400;
    let time_of_day = secs % 86_400;
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02}Z [{ms} ms]",
        time_of_day / 3600,
        (time_of_day % 3600) / 60,
        time_of_day % 60
    )
}

/// Days since the Unix epoch to a civil date.
///
/// Howard Hinnant's `civil_from_days`, the same algorithm the standard date
/// libraries use. Correct across leap years and centuries, which a naive
/// division is not.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn verbs_accepting(token: &str) -> impl Iterator<Item = &'static VerbSpec> + '_ {
    VERBS
        .iter()
        .filter(move |spec| spec.option(token).is_some())
}

fn unknown_option(spec: &VerbSpec, token: &str) -> String {
    let verbs: Vec<_> = verbs_accepting(token)
        .map(|spec| format!("`{}`", spec.name))
        .collect();
    if verbs.is_empty() {
        format!("unknown option {token:?}")
    } else {
        format!(
            "{token} applies to {} only; not `{}`",
            verbs.join(", "),
            spec.name
        )
    }
}

fn parse_options(
    spec: &VerbSpec,
    mut it: impl Iterator<Item = OsString>,
    leading_json: bool,
) -> Result<Args, String> {
    if leading_json && spec.option(JSON.name).is_none() {
        return Err(unknown_option(spec, JSON.name));
    }
    let mut args = Args {
        verb: spec.verb,
        provider: None,
        auth_method: None,
        model: None,
        elo: None,
        eq: None,
        grade: None,
        kind: None,
        graded_effort: None,
        effort_grade: None,
        workload: None,
        effort_default: None,
        effort_minimum: None,
        exclude: false,
        withdraw: false,
        prefix: None,
        fact: None,
        fact_prefix: None,
        served: false,
        at_ms: None,
        prefixes: Vec::new(),
        include_retired: false,
        polls: None,
        fields: Vec::new(),
        from_ms: None,
        until_ms: None,
        reason: None,
        observation: None,
        commit: false,
        connection_file: None,
        json: leading_json,
    };

    let mut seen_values = BTreeSet::new();
    while let Some(token) = it.next() {
        let token = token
            .into_string()
            .map_err(|argument| format!("argument {argument:?} must be valid UTF-8"))?;
        let Some(option) = spec.option(&token) else {
            if !token.starts_with('-') {
                match spec.positionals {
                    Positionals::Model | Positionals::ModelAndWorkload if args.model.is_none() => {
                        seen_values.insert(Flag::Model);
                        args.model = Some(token);
                        continue;
                    }
                    Positionals::ModelAndWorkload if args.workload.is_none() => {
                        args.workload = Some(token);
                        continue;
                    }
                    _ => return Err(format!("unexpected argument {token:?}")),
                }
            }
            return Err(unknown_option(spec, &token));
        };
        let flag = option.name;
        let os_arg = if option.value.is_some() {
            if !option.repeatable && !seen_values.insert(option.flag) {
                return Err(format!("{flag} may be supplied only once"));
            }
            if let Some(inline) = token.strip_prefix("--reason=") {
                Some(OsString::from(inline))
            } else {
                let value = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
                if value
                    .to_str()
                    .is_some_and(|token| verbs_accepting(token).next().is_some())
                {
                    return Err(format!("{flag} needs a value before {value:?}"));
                }
                Some(value)
            }
        } else {
            None
        };
        if option.flag == Flag::Subc {
            args.connection_file = os_arg.map(PathBuf::from);
            continue;
        }
        let value = || {
            os_arg
                .expect("options taking a value have a value")
                .into_string()
                .map_err(|_| format!("{flag} needs a valid UTF-8 value"))
        };
        match option.flag {
            Flag::Help | Flag::Subc => {
                unreachable!("help and connection paths are handled separately")
            }
            Flag::Provider => args.provider = Some(value()?),
            Flag::AuthMethod => args.auth_method = Some(value()?),
            Flag::Model => args.model = Some(value()?),
            Flag::Kind => args.kind = Some(value()?),
            Flag::Effort => args.graded_effort = Some(value()?),
            Flag::EffortGrade => args.effort_grade = Some(value()?),
            Flag::Default => args.effort_default = Some(value()?),
            Flag::Minimum => args.effort_minimum = Some(value()?),
            Flag::Exclude => args.exclude = true,
            Flag::Withdraw => args.withdraw = true,
            Flag::Prefix => args.prefix = Some(value()?),
            Flag::Elo | Flag::Eq | Flag::Grade => {
                let number = serde_json::from_str::<serde_json::Number>(&value()?)
                    .map_err(|e| format!("{flag} needs a number: {e}"))?;
                if option.flag == Flag::Elo {
                    args.elo = Some(number);
                } else if option.flag == Flag::Eq {
                    args.eq = Some(number);
                } else {
                    args.grade = Some(number);
                }
            }
            Flag::Fact | Flag::FactPrefix if spec.verb == Verb::Get => {
                add_fact_prefixes(&mut args.prefixes, [value()?]);
            }
            Flag::Fact => args.fact = Some(value()?),
            Flag::FactPrefix => args.fact_prefix = Some(value()?),
            Flag::Served => args.served = true,
            Flag::At => {
                let raw = value()?;
                args.at_ms = Some(
                    raw.parse()
                        .map_err(|_| format!("--at needs epoch milliseconds, got {raw:?}"))?,
                );
            }
            Flag::Polls => {
                let raw = value()?;
                args.polls = Some(
                    raw.parse()
                        .map_err(|_| format!("--polls needs a number, got {raw:?}"))?,
                );
            }
            Flag::Field => args.fields.push(value()?),
            Flag::From => {
                let raw = value()?;
                args.from_ms = Some(
                    raw.parse()
                        .map_err(|_| format!("--from needs epoch milliseconds, got {raw:?}"))?,
                );
            }
            Flag::Until => {
                let raw = value()?;
                args.until_ms = Some(
                    raw.parse()
                        .map_err(|_| format!("--until needs epoch milliseconds, got {raw:?}"))?,
                );
            }
            Flag::Reason => args.reason = Some(value()?),
            Flag::Observation => {
                args.observation = Some(
                    value()?
                        .parse()
                        .map_err(|e| format!("--observation must be an integer: {e}"))?,
                )
            }
            Flag::Commit => args.commit = true,
            // Prefixes come from the store's own constants, not string
            // literals here. A prefix that matches nothing returns an empty
            // catalog rather than an error, so a drifted literal would make
            // `--rates` quietly print nothing at all.
            Flag::Rates => add_fact_prefixes(&mut args.prefixes, [prefix::RATE]),
            Flag::Capabilities => {
                add_fact_prefixes(&mut args.prefixes, [prefix::CAPABILITY, prefix::LIMIT]);
            }
            Flag::IncludeRetired => args.include_retired = true,
            Flag::Json => args.json = true,
        }
    }

    if spec.option(PROVIDER.name).is_some() && spec.option(MODEL.name).is_some() {
        split_model_key(&mut args)?;
    }
    if args.auth_method.is_some() && args.provider.is_none() {
        return Err("--auth-method requires --provider or --model <provider>/<model>".into());
    }
    Ok(args)
}

const MODEL_FORMS: &str = "use --model <provider>/<model> or --provider <id> --model <id>";

fn split_model_key(args: &mut Args) -> Result<(), String> {
    let Some(model) = args.model.clone() else {
        return Ok(());
    };
    // With --provider named, --model is that provider's own model ID, which may
    // itself contain slashes (OpenRouter's `nvidia/...`, Cloudflare's `@cf/...`).
    // Only the catalog can tell whether a leading `<provider>/` belongs to that
    // ID, so `choose_model_id` decides it once the module can be asked.
    if let Some(explicit) = args.provider.as_deref() {
        if without_provider(&model, explicit) == Some("") {
            return Err(format!(
                "--model {model:?} has an empty model ID; {MODEL_FORMS}"
            ));
        }
        return Ok(());
    }
    let Some((provider, id)) = model.split_once('/') else {
        return Err(MODEL_FORMS.into());
    };
    if provider.is_empty() || id.is_empty() {
        return Err(format!(
            "--model {model:?} has an empty provider or model ID; {MODEL_FORMS}"
        ));
    }
    args.provider = Some(provider.to_owned());
    args.model = Some(id.to_owned());
    Ok(())
}

fn without_provider<'a>(model: &'a str, provider: &str) -> Option<&'a str> {
    model.strip_prefix(provider)?.strip_prefix('/')
}

fn add_fact_prefixes(
    prefixes: &mut Vec<String>,
    inputs: impl IntoIterator<Item = impl Into<String>>,
) {
    for prefix in inputs {
        let prefix = prefix.into();
        if !prefixes.contains(&prefix) {
            prefixes.push(prefix);
        }
    }
}

/// Translate a served fact key into the wire form of its typed correction field.
fn field_id_for_fact_key(key: &str) -> Result<serde_json::Value, String> {
    let fields = correction_fields();
    // Prices in a mode or above a context tier can't be listed, only recognized.
    let field = fields
        .get(key)
        .cloned()
        .or_else(|| fusiform_core::upstream_facts::price_correction_field(key));
    let Some(field) = field else {
        return Err(format!(
            "{key:?} is not a fact this catalog can correct; expected one of: {}\n\
             A token price can add .above_context.<tokens>, .mode.<name>, or both in that order.",
            fields
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    serde_json::to_value(field)
        .map_err(|error| format!("could not encode correction field: {error}"))
}

fn correction_fields() -> &'static std::collections::BTreeMap<String, fusiform_core::FieldId> {
    use fusiform_core::{
        upstream_facts::{price_correction_field, price_keys, FactKey},
        CapabilityId, FieldId, LimitId, ModelAttributeId, WireAttributeId,
    };
    use std::{collections::BTreeMap, sync::LazyLock};

    // Use the same field-to-fact mapping as the store. Both translation and
    // help use this index, so the CLI never advertises keys it cannot send.
    static FIELDS: LazyLock<BTreeMap<String, FieldId>> = LazyLock::new(|| {
        [FieldId::Existence, FieldId::ProviderName]
            .into_iter()
            .chain([LimitId::Context, LimitId::Output].map(|limit| FieldId::Limit { limit }))
            .chain(
                [
                    ModelAttributeId::Name,
                    ModelAttributeId::Family,
                    ModelAttributeId::OpenWeights,
                    ModelAttributeId::CanonicalId,
                    ModelAttributeId::Status,
                    ModelAttributeId::Type,
                    ModelAttributeId::ReleaseDate,
                ]
                .map(|attribute| FieldId::Model { attribute }),
            )
            .chain(
                [
                    WireAttributeId::Npm,
                    WireAttributeId::Api,
                    WireAttributeId::Shape,
                ]
                .map(|attribute| FieldId::Wire { attribute }),
            )
            .chain(
                [
                    CapabilityId::Reasoning,
                    CapabilityId::ReasoningOptions,
                    CapabilityId::StructuredOutput,
                    CapabilityId::Temperature,
                    CapabilityId::ToolCall,
                    CapabilityId::Attachment,
                    CapabilityId::InputModalities,
                    CapabilityId::OutputModalities,
                ]
                .map(|capability| FieldId::Capability { capability }),
            )
            .chain(price_keys().filter_map(price_correction_field))
            .filter_map(|field| {
                FactKey::for_field(field.clone()).map(|key| (key.as_str().to_owned(), field))
            })
            .collect()
    });
    &FIELDS
}

/// Print what a correction did, or would do.
/// What marking a poll would do, or did.
///
/// # Why the two counts are printed as a difference
///
/// The operator's question is whether this id names the poll they mean, and the
/// discriminating number is how many of its eras RESTATE the claim already in
/// force. On the 2026-08-16 poll that is 17,454 of 17,455 — and the one era
/// that is not a restatement is a genuine upstream change that survives the
/// mark. Printing a percentage would hide exactly the case that decided the
/// design, so both numbers are shown and the remainder is named.
/// Render curated subscription prices.
///
/// A REFUSAL IS PRINTED, not skipped. "Nobody has curated this tier" and "the
/// vendor publishes no price for it" are different states and only the second
/// is a completed job — dropping refusals would make a backlog look finished.
///
/// Every row carries its source and review date, because a curated plane has no
/// fetch: nothing can ever contradict a stale row, so the date is the only
/// liveness signal and an operator reading a price should see how old the
/// looking is.
fn render_plan_prices(response: &serde_json::Value) -> String {
    let mut out = String::new();
    let rows = response["prices"].as_array().cloned().unwrap_or_default();

    if rows.is_empty() {
        out.push_str("no curated subscription prices\n");
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    for row in &rows {
        let provider = row["provider_id"].as_str().unwrap_or("?");
        let tier = row["tier"].as_str().unwrap_or("?");

        let value = match row["price"].as_object() {
            Some(a) => {
                let units = a["minor_units"].as_i64().unwrap_or(0);
                let exponent = a["exponent"].as_i64().unwrap_or(0);
                let currency = a["currency"].as_str().unwrap_or("?");
                let period = a["period"].as_str().unwrap_or("?");
                // Rendered from the exponent rather than assuming cents: the
                // wire carries the scale precisely so a reader does not have to
                // guess it, and guessing is how a 100x error looks correct.
                let scale = 10f64.powi(exponent as i32);
                format!("{:.2} {currency}/{period}", units as f64 / scale)
            }
            None => row["refusal_reason"]
                .as_str()
                .map(|r| format!("no price — {r}"))
                .unwrap_or_else(|| "no price, and no reason recorded".to_string()),
        };

        out.push_str(&format!("  {provider}/{tier}  {value}\n"));

        let review = row["review_by_ms"].as_i64().unwrap_or(0);
        let overdue = now > review;
        out.push_str(&format!(
            "      established by {} on {}{}\n      source {}\n",
            row["established_by"].as_str().unwrap_or("?"),
            format_instant(row["established_at_ms"].as_i64().unwrap_or(0)),
            if overdue {
                // Named at the row rather than summarised at the end: an
                // operator reads the price and stops, so a warning below the
                // list is one they never reach.
                format!(", REVIEW OVERDUE since {}", format_instant(review))
            } else {
                format!(", review by {}", format_instant(review))
            },
            row["source_ref"].as_str().unwrap_or("?"),
        ));
        match row.get("quota_value").filter(|v| !v.is_null()) {
            Some(value) => match serde_json::from_value(value.clone()) {
                Ok(value) => out.push_str(&render_quota_value(&value)),
                Err(_) => out.push_str("      quota value unknown (malformed response)\n"),
            },
            None => out.push_str("      quota value unknown (not curated)\n"),
        }
        match row.get("service_tiers").filter(|v| !v.is_null()) {
            Some(value) => match serde_json::from_value(value.clone()) {
                Ok(value) => out.push_str(&render_service_tiers(&value)),
                Err(_) => out.push_str("      service tiers unknown (malformed response)\n"),
            },
            None => out.push_str("      service tiers unknown (not curated)\n"),
        }
        for group in response
            .get("service_tier_models")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter(|group| {
                group["provider_id"].as_str() == Some(provider)
                    && group["tier"].as_str() == Some(tier)
            })
        {
            match serde_json::from_value(group.clone()) {
                Ok(group) => out.push_str(&render_service_tier_model(&group)),
                Err(_) => out.push_str("      model tiers unknown (malformed response)\n"),
            }
        }
        match row.get("concurrency").filter(|v| !v.is_null()) {
            Some(value) => match serde_json::from_value(value.clone()) {
                Ok(value) => out.push_str(&render_concurrency(&value)),
                Err(_) => out.push_str("      concurrency unknown (malformed response)\n"),
            },
            None => out.push_str("      concurrency unknown (not curated)\n"),
        }
    }

    for row in response["quota_pools"].as_array().into_iter().flatten() {
        let provider = row["provider_id"].as_str().unwrap_or("?");
        let pool = row["pool_id"].as_str().unwrap_or("?");
        let models: Vec<_> = row["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        out.push_str(&format!(
            "  {provider}/{pool}  quota pool ({} {}): {}\n",
            models.len(),
            if models.len() == 1 { "model" } else { "models" },
            models.join(", ")
        ));
    }

    if let Some(policy) = response["unit_policy"]
        .as_str()
        .filter(|_| !rows.is_empty())
    {
        out.push_str(&format!("\n{policy}\n"));
    }
    if let Some(entries) = response["credit_billing"]
        .as_array()
        .filter(|rows| !rows.is_empty())
    {
        out.push_str("\nBought credit or extra usage\n");
        for entry in entries {
            match serde_json::from_value(entry.clone()) {
                Ok(entry) => out.push_str(&render_credit_billing(&entry)),
                Err(_) => out.push_str("  billing unknown (malformed response)\n"),
            }
        }
    }
    out
}

fn render_credit_billing(entry: &fusiform_protocol::CreditBillingWire) -> String {
    use fusiform_protocol::CreditBillingWire;
    let sign_in = match entry.auth_method.0.as_str() {
        "chatgpt" => "ChatGPT sign-in",
        "oauth" => "OAuth sign-in",
        "apikey" => "API key",
        "antigravity" => "Antigravity sign-in",
        "gateway" => "gateway sign-in",
        other => other,
    };
    let known = entry.basis == CreditBillingWire::LIST_PRICE
        && entry
            .above_context
            .as_deref()
            .is_none_or(|mode| mode == CreditBillingWire::BASE);
    let summary = if known {
        "billed at the list price"
    } else {
        "billing unknown"
    };
    let mut out = format!("  {} ({sign_in}): {summary}\n", entry.provider_id);
    out.push_str(&format!(
        "      from {}",
        format_instant(entry.established_at_ms)
    ));
    if let Some(end) = entry.until_ms {
        out.push_str(&format!(" until {}", format_instant(end)));
    }
    out.push('\n');
    if !known {
        return out;
    }
    let token_class = |key: &str| key.strip_prefix("rate.").unwrap_or(key).replace('_', " ");
    for (from, to) in &entry.billed_as {
        if from == "rate.cache_write" && to == "rate.input" {
            out.push_str("      Cache writes count as ordinary input, whatever their lifetime.\n");
        } else {
            out.push_str(&format!(
                "      {} tokens are billed as {} tokens.\n",
                token_class(from),
                token_class(to)
            ));
        }
    }
    if entry.above_context.as_deref() == Some(CreditBillingWire::BASE) {
        out.push_str("      Long prompts use the base price, with no long-prompt surcharge.\n");
    }
    if entry
        .unstated
        .iter()
        .any(|rule| rule == CreditBillingWire::ABOVE_CONTEXT)
    {
        out.push_str("      The long-prompt rule is not stated for every plan; amounts that rely on it are estimates.\n");
    }
    if entry
        .unstated
        .iter()
        .any(|rule| rule != CreditBillingWire::ABOVE_CONTEXT)
    {
        out.push_str("      Other billing rules are unstated; treat the amount as an estimate.\n");
    }
    out
}

fn render_quota_value(value: &fusiform_protocol::QuotaValueWire) -> String {
    use fusiform_protocol::QuotaValueWire;
    match value {
        QuotaValueWire::Measured {
            low,
            high,
            basis,
            token_mix,
            established_by,
            source_ref,
            as_of_ms,
            review_by_ms,
        } => format!(
            "      quota value {}–{}x (list-price USD / subscription capacity USD)\n\
             \x20     basis {basis}\n      token mix {token_mix}\n\
             \x20     established by {established_by}\n      source {source_ref}\n\
             \x20     as of {}, review by {}\n",
            render_quota_decimal(low),
            render_quota_decimal(high),
            format_instant(*as_of_ms),
            format_instant(*review_by_ms),
        ),
        QuotaValueWire::NotEstablished {
            refusal_reason,
            review_by_ms,
        } => format!(
            "      quota value not established — {refusal_reason}\n      review by {}\n",
            format_instant(*review_by_ms),
        ),
    }
}

fn render_concurrency(value: &fusiform_protocol::ConcurrencyWire) -> String {
    let scope = match value.scope {
        fusiform_protocol::ConcurrencyScope::Account => "account (all models together)",
        fusiform_protocol::ConcurrencyScope::AccountModel => {
            "account_model (each model separately)"
        }
    };
    let mut out = format!(
        "      concurrency: {} concurrent requests, scope {scope}\n",
        value.limit
    );
    if let Some(per_model) = &value.per_model {
        for (model, limit) in per_model {
            out.push_str(&format!("        {model}: {limit} concurrent requests\n"));
        }
    }
    out.push_str(&format!(
        "        established on {}, review by {}\n        source {}\n        quote {}\n",
        format_instant(value.established_at_ms),
        format_instant(value.review_by_ms),
        value.source_ref,
        value.quote,
    ));
    out
}

fn render_service_tiers(value: &fusiform_protocol::ServiceTiersWire) -> String {
    use fusiform_protocol::ServiceTiersWire;
    match value {
        ServiceTiersWire::Established {
            tiers,
            source_ref,
            established_by,
            established_at_ms,
            review_by_ms,
        } => {
            let tiers = tiers
                .iter()
                .map(|tier| {
                    let name = tier.tier.as_str();
                    let credits = tier
                        .credit_rate
                        .as_ref()
                        .map(|rate| format!(", {}x credits", render_quota_decimal(rate)))
                        .unwrap_or_default();
                    format!(
                        "{name} ({}x usage{credits})",
                        render_quota_decimal(&tier.included_usage_rate)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "      service tiers: {tiers}\n      established by {established_by} on {}\n\
                 \x20     source {source_ref}\n      review by {}\n",
                format_instant(*established_at_ms),
                format_instant(*review_by_ms),
            )
        }
        ServiceTiersWire::NotEstablished {
            refusal_reason,
            review_by_ms,
        } => format!(
            "      service tiers not established: {refusal_reason}\n      review by {}\n",
            format_instant(*review_by_ms),
        ),
    }
}

fn render_service_tier_model(group: &fusiform_protocol::ServiceTierModelWire) -> String {
    // The wire carries model-specific rates at the top level because they are
    // one list across plans; the text view joins each group back onto its plan
    // so a reader comparing plans meets each plan's own rates with it. For a
    // named model these rates replace the plan-wide ones above, while unnamed
    // models keep them — which is why the plan-wide rate is the highest among
    // the plan's models rather than the rate for any one of them.
    let mode = group.mode.as_str();
    let credits = group
        .credit_rate
        .as_ref()
        .map(|rate| format!(", {}x credits", render_quota_decimal(rate)))
        // Absent means the vendor states no purchased-credit rate, never zero.
        .unwrap_or_default();
    format!(
        "      model tiers  {mode} for {}: {}x usage{credits} (review by {})\n",
        group.models.join(", "),
        render_quota_decimal(&group.included_usage_rate),
        format_instant(group.review_by_ms),
    )
}

fn render_quota_decimal(value: &fusiform_protocol::QuotaDecimal) -> String {
    // Format the integer digits directly: a float can round a curated endpoint.
    let digits = value.units.to_string();
    let exponent = value.exponent as usize;
    if exponent == 0 {
        digits
    } else if digits.len() > exponent {
        let split = digits.len() - exponent;
        format!("{}.{}", &digits[..split], &digits[split..])
    } else {
        format!("0.{}{}", "0".repeat(exponent - digits.len()), digits)
    }
}

fn render_mark(response: &serde_json::Value) -> String {
    let n = |k: &str| response.get(k).and_then(|v| v.as_i64());
    let committed = response
        .get("committed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut out = String::new();
    let id = n("observation_id").unwrap_or_default();
    if let Some(at) = n("observed_at_ms") {
        out.push_str(&format!(
            "observation {id}  observed {}\n",
            format_instant(at)
        ));
    } else {
        out.push_str(&format!("observation {id}\n"));
    }

    match (n("restating_eras"), n("total_eras")) {
        (Some(same), Some(total)) => {
            out.push_str(&format!(
                "  {} of {} restate the value already in force\n",
                same,
                count(total.max(0) as usize, "era")
            ));
            let genuine = total - same;
            if genuine > 0 {
                // Named rather than left to subtraction: these are the eras the
                // mark KEEPS, and an operator who does not know they exist reads
                // the mark as deleting the whole poll.
                out.push_str(&format!(
                    "  {} carr{} a different value and would survive the mark\n",
                    count(genuine.max(0) as usize, "era"),
                    if genuine == 1 { "ies" } else { "y" }
                ));
            }
        }
        _ => out.push_str("  era counts unavailable\n"),
    }

    out.push_str(if committed {
        "\nmarked. last_changed_at now skips the restating eras of this poll."
    } else {
        "\npreview only. Re-run with --commit to record it."
    });
    out
}

/// What withdrawing a mark would do, or did.
fn render_retraction(response: &serde_json::Value) -> String {
    let flag = |k: &str| response.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
    let id = response
        .get("observation_id")
        .and_then(|v| v.as_i64())
        .unwrap_or_default();

    // "Nothing to take back" is reported as its own outcome rather than as a
    // quiet success. A retraction against an unmarked poll changes nothing, and
    // telling an operator it is done would leave them believing they had fixed
    // something.
    if !flag("had_live_mark") {
        return format!("observation {id} carries no live mark. Nothing to retract.");
    }

    if flag("committed") {
        format!(
            "observation {id}: mark withdrawn. last_changed_at counts this poll's \
             eras again, and both the mark and this retraction stay on the record."
        )
    } else {
        format!(
            "observation {id} carries a live mark.\n\npreview only. Re-run with \
             --commit to withdraw it."
        )
    }
}

fn print_correction(out: &mut impl io::Write, response: &serde_json::Value) -> io::Result<()> {
    let written = response
        .get("written")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let facts = response
        .get("facts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    if response["catalog_withheld"] == true {
        return writeln!(
            out,
            "recorded the correction. {CATALOG_WITHHELD}, so its facts aren't shown."
        );
    }
    if written {
        writeln!(
            out,
            "recorded a correction over {}",
            count(facts.len(), "fact")
        )?;
    } else {
        writeln!(
            out,
            "PREVIEW — nothing written. {} would be corrected.",
            count(facts.len(), "fact")
        )?;
    }
    writeln!(out)?;
    writeln!(
        out,
        "  window   {} to {}",
        format_instant(
            response
                .get("affected_from_ms")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
        ),
        format_instant(
            response
                .get("affected_until_ms")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
        ),
    )?;
    if let Some(reason) = response.get("reason").and_then(|v| v.as_str()) {
        writeln!(out, "  reason   {reason}")?;
    }
    writeln!(out)?;
    writeln!(
        out,
        "  reads inside that window will refuse and name this correction."
    )?;
    writeln!(out, "  the value below stays in force and is NOT changed:")?;
    writeln!(out)?;

    for fact in &facts {
        let key = fact.get("fact_key").and_then(|v| v.as_str()).unwrap_or("?");
        let value = fact
            .get("value")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into());
        let since = fact
            .get("current_since_ms")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        writeln!(out, "    {key:<32}  {value}")?;
        writeln!(
            out,
            "    {:<32}  in force since {}",
            "",
            format_instant(since)
        )?;
    }

    if !written {
        writeln!(out)?;
        writeln!(out, "  add --commit to record it.")?;
    }
    Ok(())
}

/// A saved write whose reply may not show the catalog any more.
const CATALOG_WITHHELD: &str = "The catalog can't be read right now";

fn render_grades(response: &serde_json::Value) -> String {
    let mut out = String::new();
    if response["catalog_withheld"] == true {
        return format!("Committed. {CATALOG_WITHHELD}, so what it reaches isn't shown.\n");
    }
    if let Some(dry_run) = response.get("dry_run").and_then(serde_json::Value::as_bool) {
        out.push_str(if dry_run {
            "Preview (nothing written)\n"
        } else {
            "Committed\n"
        });
        out.push_str(&format!(
            "Reaches {} served rows: {}\n",
            response["affected_count"], response["affected_ids"]
        ));
        out.push_str(&format!(
            "Current: {}\nNew: {}\n",
            response["current"], response["new"]
        ));
    } else if let Some(rows) = response["marks"].as_array() {
        for row in rows {
            out.push_str(&format!(
                "{}  decommissioned={}  {}  {}: {}\n",
                row["model"].as_str().unwrap_or("?"),
                row["decommissioned"],
                format_instant(row["recorded_at_ms"].as_i64().unwrap_or(0)),
                row["marked_by"].as_str().unwrap_or("?"),
                row["reason"].as_str().unwrap_or("?")
            ));
        }
        if rows.is_empty() {
            out.push_str("No current decommissioned keys.\n");
        }
    } else if let Some(rows) = response["grades"].as_array() {
        // Older servers send neither of these lists.
        let listed = |key: &str| response[key].as_array().map_or(&[][..], Vec::as_slice);
        let (efforts, workloads) = (listed("effort_grades"), listed("workloads"));
        for row in rows.iter().chain(efforts) {
            let dimensions = row
                .get("grade")
                .filter(|grade| !grade.is_null())
                .map_or_else(
                    || {
                        row["kind"].as_str().map_or_else(
                            || format!("elo={} eq={}", row["elo"], row["eq"]),
                            |kind| format!("kind={kind}"),
                        )
                    },
                    |grade| format!("kind={} grade={grade}", row["kind"].as_str().unwrap_or("?")),
                );
            let measured_at = row["graded_effort"]
                .as_str()
                .map(|effort| format!(" graded_effort={effort}"))
                .unwrap_or_default();
            let effort = row["effort_grade"]
                .as_str()
                .map(|effort| format!("effort={effort} "))
                .unwrap_or_default();
            out.push_str(&format!(
                "{}  {effort}{}{measured_at}{}  {}  {}: {}\n",
                row["model"].as_str().unwrap_or("?"),
                dimensions,
                if row["withdrawn"] == true {
                    " (withdrawn)"
                } else {
                    ""
                },
                format_instant(row["recorded_at_ms"].as_i64().unwrap_or(0)),
                row["graded_by"].as_str().unwrap_or("?"),
                row["reason"].as_str().unwrap_or("?")
            ));
        }
        for row in workloads {
            let mut setting = format!("workload={}", row["workload"].as_str().unwrap_or("?"));
            for (field, label) in [("effort_default", "default"), ("effort_minimum", "minimum")] {
                if let Some(effort) = row[field].as_str() {
                    setting.push_str(&format!(" {label}={effort}"));
                }
            }
            if row["excluded"] == true {
                setting.push_str(" excluded");
            }
            if row["withdrawn"] == true {
                setting.push_str(" (withdrawn)");
            }
            out.push_str(&format!(
                "{}  {setting}  {}  {}: {}\n",
                row["model"].as_str().unwrap_or("?"),
                format_instant(row["recorded_at_ms"].as_i64().unwrap_or(0)),
                row["set_by"].as_str().unwrap_or("?"),
                row["reason"].as_str().unwrap_or("?")
            ));
        }
        if rows.is_empty() && efforts.is_empty() && workloads.is_empty() {
            out.push_str("No current quality grades.\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::catalog_render::{render_billing_plane, render_catalog_models};

    #[test]
    fn stdout_flush_errors_follow_the_output_policy() {
        struct Sink {
            bytes: Vec<u8>,
            error: io::ErrorKind,
        }
        impl io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(self.error.into())
            }
        }

        use io::ErrorKind::{BrokenPipe, StorageFull};
        for (output, error, expected) in [
            (Output::Report, BrokenPipe, None),
            (Output::Required, BrokenPipe, Some(BrokenPipe)),
            (Output::Report, StorageFull, Some(StorageFull)),
            (Output::Required, StorageFull, Some(StorageFull)),
        ] {
            let mut sink = Sink {
                bytes: Vec::new(),
                error,
            };
            let result = output.write(&mut sink, |out| out.write_all(b"reply\n"));
            assert_eq!(sink.bytes, b"reply\n");
            assert_eq!(result.err().map(|error| error.kind()), expected);
        }
    }

    #[test]
    fn a_whole_catalog_is_written_in_blocks() {
        #[derive(Default)]
        struct Sink {
            bytes: Vec<u8>,
            writes: usize,
        }
        impl io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.bytes.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let models: std::collections::BTreeMap<_, _> = (0..10_000)
            .map(|n| (format!("p/{n:05}"), serde_json::json!({"limit.output": n})))
            .collect();
        let reply = serde_json::json!({
            "source": "models.dev", "catalog_version": 1, "resolved_at_ms": 1, "models": models,
        });
        let catalog = serde_json::from_value(reply.clone()).unwrap();
        let mut sink = Sink::default();
        // As standard output is.
        let out = io::LineWriter::new(&mut sink);
        Output::Required
            .write(out, |mut out| catalog_json::write(&mut out, &catalog))
            .unwrap();
        let mut expected = serde_json::to_vec_pretty(&reply).unwrap();
        expected.push(b'\n');
        assert!(sink.bytes == expected, "the same bytes");
        // Each block can leave the start of a line for a write of its own.
        let most = 2 * (expected.len() / (64 * 1024) + 1);
        assert!(sink.writes <= most, "{} writes, not {most}", sink.writes);
    }

    fn help_text(spec: &VerbSpec) -> String {
        let mut output = Vec::new();
        verb_help(&mut output, spec).unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn every_dispatched_verb_documents_its_accepted_options() {
        let mut top = Vec::new();
        top_help(&mut top).unwrap();
        let top = String::from_utf8(top).unwrap();
        assert!(top.contains("ck models <verb> --help"));
        for spec in VERBS {
            assert!(top
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{} ", spec.name))));
            let help = help_text(spec);
            assert!(help.starts_with(&format!("Usage: ck models {} ", spec.name)));
            assert!(help.contains("--help, -h"));
            for option in spec.options() {
                assert_eq!(
                    help.lines()
                        .filter(|line| {
                            line.trim_start()
                                .split_ascii_whitespace()
                                .next()
                                .is_some_and(|name| name.trim_end_matches(',') == option.name)
                        })
                        .count(),
                    1,
                    "{} must list {} once: {help}",
                    spec.name,
                    option.name
                );
            }
        }
    }

    #[test]
    fn every_dispatched_verb_writes_the_structured_reply_in_json_mode() {
        let response = serde_json::json!({"result": ["test reply", 42]});
        for spec in VERBS {
            // Use an option with a value between possible --json positions.
            for words in [
                ["ck-models", "--json", spec.name, "--subc", "path"],
                ["ck-models", spec.name, "--json", "--subc", "path"],
                ["ck-models", spec.name, "--subc", "path", "--json"],
            ] {
                let args = parse_args(words.map(OsString::from)).unwrap();
                let mut output = Vec::new();
                write_reply(&mut output, &args, &response).unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&output).unwrap(),
                    response,
                    "{words:?}"
                );
            }
        }
    }

    #[test]
    fn verb_specific_flags_are_refused_when_unused() {
        for (argv, flag) in [
            (
                &[
                    "correct",
                    "--provider",
                    "p",
                    "--model",
                    "m",
                    "--fact",
                    "rate.input",
                ][..],
                "--fact",
            ),
            (&["get", "--polls", "3"][..], "--polls"),
            (&["status", "--include-retired"][..], "--include-retired"),
            (&["get", "--commit"][..], "--commit"),
            (&["status", "--rates"][..], "--rates"),
        ] {
            let result = parse_args(
                std::iter::once("ck-models")
                    .chain(argv.iter().copied())
                    .map(OsString::from),
            )
            .and_then(|args| request_for(&args));
            let error = result.expect_err("a flag must not be ignored");
            assert!(error.contains(flag), "{argv:?}: {error}");
        }
    }

    #[test]
    fn correction_diagnostic_names_only_translatable_fields() {
        let diagnostic = field_id_for_fact_key("not_a_fact").unwrap_err();
        let listed = diagnostic
            .split_once("expected one of: ")
            .unwrap()
            .1
            .lines()
            .next()
            .unwrap();
        assert_eq!(
            listed
                .split(", ")
                .collect::<std::collections::BTreeSet<_>>(),
            fusiform_store::ingest::SERVED_FACT_NAMESPACE
                .iter()
                .copied()
                .collect()
        );
        for key in listed.split(", ") {
            let wire =
                field_id_for_fact_key(key).unwrap_or_else(|e| panic!("advertised {key}, but {e}"));
            let field = serde_json::from_value::<fusiform_core::FieldId>(wire).unwrap();
            let fact = fusiform_core::upstream_facts::FactKey::for_field(field).unwrap();
            assert_eq!(fact.as_str(), key);
        }
        assert_eq!(
            field_id_for_fact_key("provider.name").unwrap(),
            serde_json::json!({"field":"provider_name"})
        );
        assert_eq!(
            field_id_for_fact_key("rate.input.mode.fast").unwrap(),
            serde_json::json!({"field":"mode_rate","class":"input","mode":"fast"})
        );
        assert!(field_id_for_fact_key("rate.typo").is_err());
        assert!(field_id_for_fact_key("rate.input.mode.BAD").is_err());
        assert!(field_id_for_fact_key("rate.input_image.mode.BAD").is_err());
        for key in [
            "rate.input_video",
            "rate.input_video.per_second",
            "rate.output_image.mode.priority",
            "rate.input.above_context.200000",
            "rate.input.above_context.200000.mode.fast",
        ] {
            assert_eq!(
                field_id_for_fact_key(key).unwrap(),
                serde_json::json!({"field":"rate_key","key":key})
            );
        }
    }

    /// People copy these commands, so each one has to work as it is written.
    #[test]
    fn every_command_on_the_module_page_is_accepted() {
        let page = include_str!("../../../docs/module/fusiform.md");
        // A placeholder where a number belongs.
        let page = page.replace("<epoch-ms>", "1");
        let mut checked = 0;
        for (command, _) in page
            .split("ck models ")
            .skip(1)
            .filter_map(|rest| rest.split_once(['`', '\n']))
            .filter(|(command, _)| !command.contains("help"))
        {
            // Every second piece was between quotes.
            let words: Vec<OsString> = command
                .split('"')
                .enumerate()
                .flat_map(|(i, piece)| match i % 2 {
                    0 => piece.split_whitespace().map(OsString::from).collect(),
                    _ => vec![OsString::from(piece)],
                })
                .collect();
            command_spec(&words[0]).unwrap_or_else(|error| panic!("{command}: {error}"));
            // A verb alone only names the command.
            if words.len() > 1 {
                let argv = std::iter::once(OsString::from("ck-models")).chain(words);
                let args = parse_args(argv).unwrap_or_else(|error| panic!("{command}: {error}"));
                request_for(&args).unwrap_or_else(|error| panic!("{command}: {error}"));
                checked += 1;
            }
        }
        assert!(checked > 10, "only {checked} commands found");
    }

    #[test]
    fn a_write_reason_does_not_consume_a_switch() {
        let request = |args: &[&str]| {
            let args = super::parse_args(args.iter().map(std::ffi::OsString::from))?;
            super::request_for(&args)
        };
        for switch in ["--commit", "--json"] {
            let mut args = vec!["ck-models", "decommission", "zeta/mini", "--reason", switch];
            if switch != "--commit" {
                args.push("--commit");
            }
            let result = request(&args);
            assert!(
                result
                    .as_ref()
                    .is_err_and(|error| error.contains("--reason needs a value")),
                "{result:?}"
            );
        }

        let (_, literal) = request(&[
            "ck-models",
            "decommission",
            "zeta/mini",
            "--reason=--json",
            "--commit",
        ])
        .unwrap();
        assert_eq!(literal["reason"], "--json");
        assert_eq!(literal["dry_run"], false);
        let (_, negative) = request(&["ck-models", "get", "--at", "-10"]).unwrap();
        assert_eq!(negative["at_ms"], -10);
    }

    #[test]
    fn quality_effort_commands_select_the_exact_judgment() {
        use super::*;
        let request = |args: &[&str]| {
            request_for(
                &parse_args(
                    std::iter::once("ck-models")
                        .chain(args.iter().copied())
                        .map(OsString::from),
                )
                .unwrap(),
            )
        };
        let (tool, args) = request(&[
            "grade",
            "lab/model",
            "--elo",
            "1",
            "--eq",
            "2",
            "--effort",
            "high",
            "--reason",
            "measured",
        ])
        .unwrap();
        assert_eq!(tool, "quality.grade");
        assert_eq!(
            args,
            serde_json::json!({"model":"lab/model","elo":1,"eq":2,"graded_effort":"high","dry_run":true,"reason":"measured"})
        );
        let (tool, args) = request(&[
            "grade",
            "lab/model",
            "--effort-grade",
            "low",
            "--withdraw",
            "--commit",
            "--reason",
            "retract",
        ])
        .unwrap();
        assert_eq!(tool, "quality.withdraw");
        assert_eq!(
            args,
            serde_json::json!({"model":"lab/model","effort_grade":"low","dry_run":false,"reason":"retract"})
        );
        let (tool, args) = request(&[
            "workload",
            "lab/model",
            "reason",
            "--default",
            "high",
            "--minimum",
            "low",
            "--commit",
            "--reason",
            "tested",
        ])
        .unwrap();
        assert_eq!(tool, "quality.workload");
        assert_eq!(
            args,
            serde_json::json!({"model":"lab/model","workload":"reason","effort_default":"high","effort_minimum":"low","dry_run":false,"reason":"tested"})
        );
        assert!(request(&[
            "workload",
            "lab/model",
            "reason",
            "--default",
            "high",
            "--withdraw",
            "--reason",
            "invalid"
        ])
        .is_err());
    }
    #[test]
    fn workload_exclude_previews_unless_committed_and_refuses_other_actions() {
        use super::*;

        let request = |flags: &[&str]| {
            request_for(
                &parse_args(
                    [
                        "ck-models",
                        "workload",
                        "lab/model",
                        "reason",
                        "--reason",
                        "evaluation",
                    ]
                    .into_iter()
                    .chain(flags.iter().copied())
                    .map(OsString::from),
                )
                .unwrap(),
            )
        };
        for (flags, dry_run) in [
            (&["--exclude"][..], true),
            (&["--exclude", "--commit"][..], false),
        ] {
            let (tool, body) = request(flags).unwrap();
            assert_eq!(tool, "quality.workload");
            assert_eq!(
                body,
                serde_json::json!({"model":"lab/model","workload":"reason","exclude":true,"dry_run":dry_run,"reason":"evaluation"})
            );
        }
        for conflict in [
            &["--default", "high"][..],
            &["--minimum", "low"][..],
            &["--withdraw"][..],
        ] {
            let flags: Vec<_> = std::iter::once("--exclude")
                .chain(conflict.iter().copied())
                .collect();
            assert!(request(&flags).is_err(), "{flags:?}");
        }
    }
    #[test]
    fn decommission_cli_preview_commit_and_listing() {
        use super::*;
        for command in ["decommission", "restore"] {
            for commit in [false, true] {
                let mut argv = vec![
                    "ck-fusiform",
                    command,
                    "openai/gpt-4.1",
                    "--reason",
                    "evaluation",
                ];
                if commit {
                    argv.push("--commit");
                }
                let args = parse_args(argv.into_iter().map(OsString::from)).unwrap();
                let (tool, body) = request_for(&args).unwrap();
                assert_eq!(tool, format!("quality.{command}"));
                assert_eq!(
                    body,
                    serde_json::json!({"model":"openai/gpt-4.1","reason":"evaluation","dry_run":!commit})
                );
                let help = help_text(command_spec(OsStr::new(command)).unwrap());
                assert!(help.starts_with(&format!("Usage: ck models {command} <model> ")));
                assert!(help.contains("--reason <text>") && help.contains("--commit"));
            }
        }
        let args = parse_args(
            ["ck-fusiform", "marks", "--model", "openai/gpt-4.1"]
                .into_iter()
                .map(OsString::from),
        )
        .unwrap();
        assert_eq!(
            request_for(&args).unwrap(),
            (
                "quality.marks",
                serde_json::json!({"model":"openai/gpt-4.1"})
            )
        );
        let text = render_grades(
            &serde_json::json!({"marks":[{"model":"openai/gpt-4.1","decommissioned":true,"marked_by":"operator","recorded_at_ms":123,"reason":"retired"}]}),
        );
        assert!(text.contains("openai/gpt-4.1  decommissioned=true") && text.contains("retired"));
    }

    #[test]
    fn quality_grade_commands_preview_commit_and_exact_numbers() {
        let parse =
            |words: &[&str]| super::parse_args(words.iter().map(std::ffi::OsString::from)).unwrap();
        for command in ["grade", "withdraw-grade"] {
            for commit in [false, true] {
                let mut words = vec![
                    "ck-fusiform",
                    command,
                    "lab/model",
                    "--reason",
                    "evaluation",
                ];
                if command == "grade" {
                    words.extend(["--elo", "1234.500", "--eq", "1599.800"]);
                }
                if commit {
                    words.push("--commit");
                }
                let (tool, body) = super::request_for(&parse(&words)).unwrap();
                assert_eq!(
                    tool,
                    if command == "grade" {
                        "quality.grade"
                    } else {
                        "quality.withdraw"
                    }
                );
                assert_eq!(body["dry_run"], !commit);
                assert_eq!(body["model"], "lab/model");
                if command == "grade" {
                    assert_eq!(body["elo"].to_string(), "1234.500");
                    assert_eq!(body["eq"].to_string(), "1599.800");
                }
            }
        }
        for words in [
            vec!["ck-fusiform", "grades"],
            vec!["ck-fusiform", "grades", "--model", "lab/model"],
        ] {
            let (tool, body) = super::request_for(&parse(&words)).unwrap();
            assert_eq!(tool, "quality.grades");
            assert_eq!(body.get("model").is_some(), words.len() == 4);
        }
        for token in ["0", "-1", "1e9999"] {
            assert!(super::request_for(&parse(&[
                "ck-fusiform",
                "grade",
                "lab/model",
                "--elo",
                token,
                "--eq",
                "1",
                "--reason",
                "evaluation"
            ]))
            .is_err());
        }
        assert!(super::request_for(&parse(&[
            "ck-fusiform",
            "grade",
            "lab/model",
            "--reason",
            "evaluation"
        ]))
        .is_err());
        let rendered = super::render_grades(
            &serde_json::json!({"grades":[{"model":"lab/model","elo":null,"eq":null,"withdrawn":true,"graded_by":"operator","reason":"retracted","recorded_at_ms":123}]}),
        );
        for expected in ["lab/model", "withdrawn", "operator", "retracted", "1970"] {
            assert!(rendered.contains(expected), "{rendered}");
        }
    }

    #[test]
    fn grade_history_lists_effort_grades_and_workload_settings() {
        let row = |extra: serde_json::Value| {
            let mut row = serde_json::json!({
                "model":"lab/model", "withdrawn":false, "reason":"measured", "recorded_at_ms":123
            });
            let fields = extra.as_object().unwrap().clone();
            row.as_object_mut().unwrap().extend(fields);
            row
        };
        let rendered = super::render_grades(&serde_json::json!({
            "grades": [
                row(serde_json::json!({"graded_effort":"low", "elo":1300, "eq":1100,
                    "graded_by":"operator"})),
            ],
            "effort_grades": [
                row(serde_json::json!({"effort_grade":"high", "elo":null, "eq":null,
                    "withdrawn":true, "graded_by":"user"})),
                row(serde_json::json!({"effort_grade":"high", "elo":1200, "eq":1000,
                    "graded_by":"operator"})),
            ],
            "workloads": [
                row(serde_json::json!({"workload":"code", "withdrawn":true, "set_by":"user"})),
                row(serde_json::json!({"workload":"code", "excluded":true, "set_by":"user"})),
                row(serde_json::json!({"workload":"code", "effort_default":"high",
                    "effort_minimum":"low", "set_by":"operator"})),
            ],
        }));
        let lines: Vec<_> = rendered.lines().collect();
        assert_eq!(lines.len(), 6, "{rendered}");
        for (line, expected, by) in [
            (0, "elo=1300 eq=1100 graded_effort=low", "operator"),
            (1, "effort=high elo=null eq=null (withdrawn)", "user"),
            (2, "effort=high elo=1200 eq=1000", "operator"),
            (3, "workload=code (withdrawn)", "user"),
            (4, "workload=code excluded", "user"),
            (5, "workload=code default=high minimum=low", "operator"),
        ] {
            assert!(
                lines[line].contains(&format!("lab/model  {expected}  "))
                    && lines[line].contains(&format!("{by}: measured")),
                "{rendered}"
            );
        }
    }

    #[test]
    fn quality_grade_media_cli_exact_numbers_and_exclusive_dimensions() {
        let request = |extra: &[&str]| {
            let mut words = vec![
                "ck-fusiform",
                "grade",
                "lab/transcribe",
                "--reason",
                "evaluation",
            ];
            words.extend_from_slice(extra);
            let args = super::parse_args(words.iter().map(std::ffi::OsString::from))?;
            super::request_for(&args)
        };
        for commit in [false, true] {
            let mut extra = vec!["--kind", "transcription", "--grade", "87.500"];
            if commit {
                extra.push("--commit");
            }
            let (tool, body) = request(&extra).unwrap();
            assert_eq!(tool, "quality.grade");
            assert_eq!(body["grade"].to_string(), "87.500");
            assert_eq!(body["kind"], "transcription");
            assert_eq!(body["dry_run"], !commit);
            assert!(body.get("elo").is_none() && body.get("eq").is_none());
        }
        for extra in [
            vec!["--grade", "1", "--elo", "2", "--eq", "3"],
            vec!["--grade", "1", "--eq", "2"],
            vec!["--grade", "1", "--elo", "2"],
            vec!["--elo", "1"],
            vec!["--grade", "0"],
            vec!["--grade", "-1"],
            vec!["--grade", "1e9999"],
            vec!["--grade", "null"],
            vec!["--grade", "1"],
            vec!["--kind", "unknown", "--grade", "1"],
            vec!["--kind", "speech", "--elo", "1", "--eq", "2"],
        ] {
            assert!(request(&extra).is_err(), "{extra:?}");
        }
        for command in ["grades", "withdraw-grade", "get"] {
            let result = super::parse_args(
                ["ck-fusiform", command, "--grade", "1"]
                    .iter()
                    .map(std::ffi::OsString::from),
            )
            .and_then(|args| super::request_for(&args));
            assert!(result.unwrap_err().contains("--grade"));
        }
        let rendered = super::render_grades(
            &serde_json::json!({"grades":[{"model":"lab/transcribe","kind":"transcription","grade":87.5,"elo":null,"eq":null,"withdrawn":false,"graded_by":"operator","reason":"evaluation","recorded_at_ms":123}]}),
        );
        assert!(rendered.contains("grade=87.5"), "{rendered}");
        assert!(rendered.contains("kind=transcription"), "{rendered}");
        assert!(!rendered.contains("elo="), "{rendered}");
        assert!(help_text(command_spec(OsStr::new("grade")).unwrap()).contains("--grade <n>"));
    }

    #[test]
    fn quality_grade_kind_withdrawals_and_prefix_filters() {
        let request = |words: &[&str]| {
            let args = super::parse_args(words.iter().map(std::ffi::OsString::from))?;
            super::request_for(&args)
        };
        for (key, kind) in [("exa/search", "search"), ("fixture/decision", "decision")] {
            let (_, body) = request(&[
                "ck-fusiform",
                "grade",
                key,
                "--kind",
                kind,
                "--grade",
                "85",
                "--reason",
                "evaluation",
            ])
            .unwrap();
            assert_eq!(body["kind"], kind);
        }
        let (tool, body) = request(&["ck-fusiform", "grades", "--prefix", "local:"]).unwrap();
        assert_eq!(tool, "quality.grades");
        assert_eq!(body, serde_json::json!({"prefix":"local:"}));
        assert!(request(&[
            "ck-fusiform",
            "grades",
            "--prefix",
            "local:",
            "--model",
            "local:apple/transcriber"
        ])
        .is_err());
        for commit in [false, true] {
            let mut words = vec![
                "ck-fusiform",
                "withdraw-grade",
                "local:apple/transcriber",
                "--kind",
                "transcription",
                "--reason",
                "withdrawn",
            ];
            if commit {
                words.push("--commit");
            }
            let (tool, body) = request(&words).unwrap();
            assert_eq!(tool, "quality.withdraw");
            assert_eq!(body["kind"], "transcription");
            assert_eq!(body["dry_run"], !commit);
        }
        for words in [
            vec!["ck-fusiform", "get", "--prefix", "local:"],
            vec!["ck-fusiform", "grades", "--kind", "image"],
            vec!["ck-fusiform", "get", "--kind", "image"],
        ] {
            assert!(request(&words).is_err());
        }
    }
    use super::*;

    /// A mode rate key translates to the `mode_rate` field id, carrying the
    /// mode name so the correction maps back to exactly this key.
    ///
    /// Without the mode branch the key falls through to the base-rate arm as
    /// class `input.mode.fast`, which the route refuses with a serde message
    /// about an unknown variant instead of recording the correction.
    #[test]
    fn a_mode_rate_key_translates_to_a_mode_rate_field() {
        let field = field_id_for_fact_key("rate.input.mode.fast").unwrap();
        assert_eq!(
            field,
            serde_json::json!({"field": "mode_rate", "class": "input", "mode": "fast"})
        );
        // Control: a base rate still takes the base arm.
        assert_eq!(
            field_id_for_fact_key("rate.input").unwrap(),
            serde_json::json!({"field": "rate", "class": "input"})
        );
    }

    /// Date arithmetic, against instants whose rendering is known independently.
    ///
    /// Hand-written calendar code fails in the way that matters least often and
    /// costs most: it is right for today's date and wrong across a leap day or
    /// a century boundary, so it looks correct for months. The expected strings
    /// here were produced by `date -u -r <seconds>` rather than by this code.
    ///
    /// One of them was not, on the first attempt: an expected time was written
    /// from memory under a comment claiming it came from `date`, and the run
    /// showed the code right and the expectation wrong by eight hours. A cited
    /// source that was not consulted is worse than an uncited guess, because it
    /// stops the next reader from checking.
    /// A refusal row is PRINTED with its reason, not skipped.
    ///
    /// Dropping it would make "nobody has curated this tier" and "the vendor
    /// publishes no price for it" look identical at the only surface an
    /// operator reads — and only the second is a completed job, so a backlog
    /// would look finished.
    #[test]
    fn a_refusal_row_is_rendered_with_its_reason() {
        let response = serde_json::json!({
            "prices": [
                {
                    "provider_id": "anthropic", "tier": "max_20x",
                    "price": {"minor_units": 20000, "exponent": 2,
                              "currency": "USD", "period": "month"},
                    "boundary_at_ms": 1, "established_by": "fusi",
                    "established_at_ms": 1_000, "review_by_ms": 9_000_000_000_000i64,
                    "source_ref": "https://example/max"
                },
                {
                    // A DIFFERENT EXPONENT, and the fixture is wrong without it.
                    //
                    // Every other row here is exponent 2, which IS 100 — so a
                    // renderer that hardcodes cents produces identical output
                    // and the assertion cannot tell the two apart. Measured:
                    // replacing the exponent maths with a literal 100 survived
                    // the whole suite until this row existed.
                    //
                    // Nanodollars are what the catalog's rates use, so this is
                    // the shape a future plane could carry rather than an
                    // invented case.
                    "provider_id": "acme", "tier": "nano",
                    "price": {"minor_units": 7_500_000_000i64, "exponent": 9,
                              "currency": "USD", "period": "month"},
                    "boundary_at_ms": 1, "established_by": "fusi",
                    "established_at_ms": 1_000, "review_by_ms": 9_000_000_000_000i64,
                    "source_ref": "https://example/nano"
                },
                {
                    "provider_id": "openai", "tier": "pro",
                    "refusal_reason": "tier string does not resolve",
                    "boundary_at_ms": 1, "established_by": "fusi",
                    "established_at_ms": 1_000, "review_by_ms": 9_000_000_000_000i64,
                    "source_ref": "https://example/pro"
                }
            ],
            "resolved_at_ms": 2_000,
            "unit_policy": "US list price, monthly-billed, web subscription."
        });

        let out = render_plan_prices(&response);

        // The price is scaled by the wire's EXPONENT, not by an assumed 100.
        // Guessing the scale is how a 100x error renders as a plausible number.
        assert!(
            out.contains("anthropic/max_20x  200.00 USD/month"),
            "the priced row must render from its own exponent: {out}"
        );
        assert!(
            out.contains("acme/nano  7.50 USD/month"),
            "a nanodollar price must render from exponent 9, not assumed \
             cents — a hardcoded scale gives 75000000.00 here: {out}"
        );
        assert!(
            out.contains("openai/pro  no price — tier string does not resolve"),
            "a refusal must be printed WITH its reason: {out}"
        );
        assert!(
            out.contains("https://example/pro"),
            "a refusal must carry the source that does NOT publish the price, \
             so a reviewer checks the same page rather than guessing: {out}"
        );
        assert!(
            out.contains("monthly-billed"),
            "the basis travels with the prices: {out}"
        );
        assert!(
            !out.contains("OVERDUE"),
            "a row inside its review window must not be flagged: {out}"
        );
    }

    /// An overdue row says so ON THE ROW, not in a summary below the list.
    ///
    /// An operator reads the price and stops. A warning under the last row is
    /// one they never reach, which makes it a warning that exists for the
    /// author rather than the reader.
    #[test]
    fn an_overdue_row_is_flagged_where_the_price_is() {
        let response = serde_json::json!({
            "prices": [{
                "provider_id": "acme", "tier": "pro",
                "price": {"minor_units": 2000, "exponent": 2,
                          "currency": "USD", "period": "month"},
                "boundary_at_ms": 1, "established_by": "fusi",
                "established_at_ms": 1_000,
                "review_by_ms": 1_000,
                "source_ref": "https://example"
            }],
            "resolved_at_ms": 2_000,
            "unit_policy": "x"
        });

        let out = render_plan_prices(&response);
        assert!(
            out.contains("REVIEW OVERDUE since 1970-01-01"),
            "an overdue row must name it with the date: {out}"
        );

        let price_line = out.lines().position(|l| l.contains("acme/pro"));
        let warn_line = out.lines().position(|l| l.contains("OVERDUE"));
        assert!(
            warn_line.unwrap() - price_line.unwrap() <= 2,
            "the warning must sit with the price it is about: {out}"
        );
    }

    #[test]
    fn quota_value_renders_its_range_and_provenance() {
        let response = serde_json::json!({"prices":[{
            "provider_id":"anthropic", "tier":"max_20x",
            "price":{"minor_units":20000,"exponent":2,"currency":"USD","period":"month"},
            "quota_value": {
                "state":"measured", "low":{"units":574,"exponent":1},
                "high":{"units":608,"exponent":1}, "basis":"weekly capacity consumed",
                "token_mix":"cache-heavy coding", "established_by":"ASTRO",
                "source_ref":"daily observations", "as_of_ms":1791504000000i64,
                "review_by_ms":1794182400000i64
            }
        }]});
        let out = render_plan_prices(&response);
        for term in [
            "quota value 57.4–60.8x",
            "list-price USD / subscription capacity USD",
            "basis weekly capacity consumed",
            "token mix cache-heavy coding",
            "established by ASTRO",
            "source daily observations",
            "as of 2026-10-09",
            "review by 2026-11-09",
        ] {
            assert!(out.contains(term), "missing {term:?}: {out}");
        }
        assert_eq!(
            render_quota_decimal(&fusiform_protocol::QuotaDecimal {
                units: 1,
                exponent: 6
            }),
            "0.000001"
        );
        assert_eq!(
            render_quota_decimal(&fusiform_protocol::QuotaDecimal {
                units: i64::MAX,
                exponent: 0
            }),
            "9223372036854775807"
        );
    }

    #[test]
    fn quota_value_renders_refusal_and_uncurated_rows_distinctly() {
        let response = serde_json::json!({"prices":[{
            "provider_id":"openai", "tier":"pro_100",
            "quota_value":{"state":"not_established", "refusal_reason":"no confirmed account", "review_by_ms":1797552000000i64}
        }, {"provider_id":"openai", "tier":"pro"}]});
        let out = render_plan_prices(&response);
        assert!(
            out.contains("quota value not established — no confirmed account"),
            "{out}"
        );
        assert!(out.contains("review by 2026-12-18"), "{out}");
        assert_eq!(
            out.matches("quota value unknown (not curated)").count(),
            1,
            "{out}"
        );
        assert!(
            !out.contains("quota value 0"),
            "absence must not invent zero: {out}"
        );
    }

    #[test]
    fn quota_pools_render_one_line_per_pool_with_the_models() {
        let response = serde_json::json!({"prices":[], "quota_pools":[
            {"provider_id":"p", "pool_id":"Weekly", "models":["p/a", "p/b"]},
            {"provider_id":"q", "pool_id":"few-hours", "models":["q/x"]}
        ]});
        let output = render_plan_prices(&response);
        assert_eq!(
            output.lines().skip(1).collect::<Vec<_>>(),
            [
                "  p/Weekly  quota pool (2 models): p/a, p/b",
                "  q/few-hours  quota pool (1 model): q/x",
            ]
        );
        assert_eq!(
            render_plan_prices(&serde_json::json!({"prices":[]})),
            "no curated subscription prices\n"
        );
    }

    #[test]
    fn concurrency_renders_scope_overrides_and_provenance() {
        let mut response = serde_json::json!({"prices":[{
            "provider_id":"acme", "tier":"pro",
            "concurrency":{
                "limit":3, "scope":"account", "source_ref":"https://example/concurrency",
                "quote":"Three concurrent requests per account.",
                "established_at_ms":1793404800000i64, "review_by_ms":1798588800000i64
            }
        }]});
        let out = render_plan_prices(&response);
        for term in [
            "concurrency: 3 concurrent requests, scope account (all models together)",
            "established on 2026-10-31",
            "review by 2026-12-30",
            "source https://example/concurrency",
            "quote Three concurrent requests per account.",
        ] {
            assert!(out.contains(term), "missing {term}: {out}");
        }
        response["prices"][0]["concurrency"]["scope"] = "account_model".into();
        response["prices"][0]["concurrency"]["per_model"] = serde_json::json!({"acme/model-a":2});
        let out = render_plan_prices(&response);
        assert!(
            out.contains("scope account_model (each model separately)"),
            "{out}"
        );
        assert!(out.contains("acme/model-a: 2 concurrent requests"), "{out}");
    }

    #[test]
    fn concurrency_absence_is_unknown_not_unlimited_or_zero() {
        let out = render_plan_prices(
            &serde_json::json!({"prices":[{"provider_id":"acme", "tier":"pro"}]}),
        );
        assert!(out.contains("concurrency unknown (not curated)"), "{out}");
        assert!(
            !out.contains("concurrency: 0") && !out.contains("unlimited"),
            "{out}"
        );
    }

    #[test]
    fn service_tiers_render_rates_and_provenance() {
        let response = serde_json::json!({"prices":[{
            "provider_id":"openai", "tier":"pro_500",
            "service_tiers": {
                "state":"established",
                "tiers":[
                    {"tier":"fast", "included_usage_rate":{"units":25,"exponent":1}, "credit_rate":{"units":2,"exponent":0}},
                    {"tier":"ultrafast", "included_usage_rate":{"units":8,"exponent":0}, "credit_rate":{"units":6,"exponent":0}}
                ],
                "source_ref":"quoted speed page", "established_by":"fusiform",
                "established_at_ms":1793404800000i64, "review_by_ms":1795996800000i64
            }
        }]});
        let out = render_plan_prices(&response);
        for term in [
            "service tiers: fast (2.5x usage, 2x credits), ultrafast (8x usage, 6x credits)",
            "established by fusiform on 2026-10-31",
            "source quoted speed page",
            "review by 2026-11-30",
        ] {
            assert!(out.contains(term), "missing {term:?}: {out}");
        }
    }

    #[test]
    fn service_tiers_omit_unstated_purchased_credit_rates() {
        let response = serde_json::json!({"prices":[{
            "provider_id":"kimi-code-plan-global", "tier":"allegro",
            "service_tiers": {"state":"established",
                "tiers":[{"tier":"fast","included_usage_rate":{"units":2,"exponent":0}}],
                "source_ref":"Kimi membership", "established_by":"fusiform",
                "established_at_ms":1794700800000i64, "review_by_ms":1799884800000i64
            }
        }]});
        let out = render_plan_prices(&response);
        assert!(out.contains("service tiers: fast (2x usage)"), "{out}");
        assert!(!out.contains("credits"), "{out}");
    }

    #[test]
    fn service_tiers_render_refusal_and_unknown_distinctly() {
        let response = serde_json::json!({"prices":[{
            "provider_id":"openai", "tier":"pro_100",
            "service_tiers":{"state":"not_established", "refusal_reason":"no published entitlement", "review_by_ms":1795996800000i64}
        }, {"provider_id":"anthropic", "tier":"pro"}]});
        let out = render_plan_prices(&response);
        assert!(
            out.contains("service tiers not established: no published entitlement"),
            "{out}"
        );
        assert!(out.contains("review by 2026-11-30"), "{out}");
        assert_eq!(
            out.matches("service tiers unknown (not curated)").count(),
            1,
            "{out}"
        );
        assert!(
            !out.contains("service tiers: "),
            "absence must not imply no tiers: {out}"
        );
    }

    #[test]
    fn model_tiers_render_per_plan_rates_with_review() {
        let response = serde_json::json!({
            "prices": [
                {"provider_id":"openai", "tier":"pro_200",
                 "service_tiers": {"state":"established",
                     "tiers":[{"tier":"fast", "included_usage_rate":{"units":25,"exponent":1}, "credit_rate":{"units":2,"exponent":0}}],
                     "source_ref":"quoted speed page", "established_by":"fusiform",
                     "established_at_ms":1795996800000i64, "review_by_ms":1798588800000i64}},
                {"provider_id":"openai", "tier":"pro_500",
                 "service_tiers": {"state":"established",
                     "tiers":[{"tier":"fast", "included_usage_rate":{"units":25,"exponent":1}, "credit_rate":{"units":2,"exponent":0}}],
                     "source_ref":"quoted speed page", "established_by":"fusiform",
                     "established_at_ms":1795996800000i64, "review_by_ms":1798588800000i64}},
                {"provider_id":"anthropic", "tier":"pro"}
            ],
            "service_tier_models": [
                {"provider_id":"openai", "tier":"pro_200", "mode":"fast",
                 "models":["openai/gpt-6.2-astra", "openai/gpt-6.2-sol"],
                 "included_usage_rate":{"units":2,"exponent":0}, "credit_rate":{"units":2,"exponent":0},
                 "source_ref":"https://example.test/pricing", "quote":"GPT-6.2 Astra   GPT-6.2 Sol | 2x | 2x",
                 "established_at_ms":1795996800000i64, "review_by_ms":1798588800000i64},
                {"provider_id":"openai", "tier":"pro_200", "mode":"ultrafast",
                 "models":["openai/gpt-6.2-sol"],
                 "included_usage_rate":{"units":6,"exponent":0}, "credit_rate":{"units":3,"exponent":0},
                 "source_ref":"https://example.test/pricing", "quote":"GPT-6.2 Astra   GPT-6.2 Sol | 6x | 3x",
                 "established_at_ms":1795996800000i64, "review_by_ms":1803801600000i64},
                {"provider_id":"openai", "tier":"pro_500", "mode":"fast",
                 "models":["openai/gpt-6.2-astra"],
                 "included_usage_rate":{"units":2,"exponent":0},
                 "source_ref":"https://example.test/pricing", "quote":"no purchased-credit rate stated",
                 "established_at_ms":1795996800000i64, "review_by_ms":1798588800000i64}
            ]
        });
        let out = render_plan_prices(&response);
        for term in [
            "model tiers  fast for openai/gpt-6.2-astra, openai/gpt-6.2-sol: 2x usage, 2x credits (review by 2026-12-30",
            "model tiers  ultrafast for openai/gpt-6.2-sol: 6x usage, 3x credits (review by 2027-02-28",
            "model tiers  fast for openai/gpt-6.2-astra: 2x usage (review by 2026-12-30",
        ] {
            assert!(out.contains(term), "missing {term:?}: {out}");
        }
        // An unstated purchased-credit rate is omitted, never printed as zero.
        let unstated = out
            .lines()
            .find(|line| line.contains("model tiers  fast for openai/gpt-6.2-astra:"))
            .unwrap();
        assert!(!unstated.contains("credits"), "{out}");
        assert!(
            !out.contains("0x usage") && !out.contains("0x credits"),
            "{out}"
        );
        // Groups sit under their own plan: after its service tiers, before the next plan.
        let lines: Vec<_> = out.lines().collect();
        let price_200 = lines
            .iter()
            .position(|l| l.contains("openai/pro_200"))
            .unwrap();
        let tiers_200 = lines
            .iter()
            .position(|l| l.contains("service tiers:"))
            .unwrap();
        let first_group = lines
            .iter()
            .position(|l| l.contains("model tiers"))
            .unwrap();
        let price_500 = lines
            .iter()
            .position(|l| l.contains("openai/pro_500"))
            .unwrap();
        assert!(
            price_200 < tiers_200 && tiers_200 < first_group && first_group < price_500,
            "{out}"
        );
        // The plan with no groups prints nothing new.
        assert_eq!(out.matches("model tiers").count(), 3, "{out}");
    }

    #[test]
    fn model_tiers_absent_when_no_groups_apply() {
        let out = render_plan_prices(&serde_json::json!({"prices": [{
            "provider_id":"openai", "tier":"pro_100",
            "service_tiers": {"state":"established",
                "tiers":[{"tier":"fast", "included_usage_rate":{"units":25,"exponent":1}, "credit_rate":{"units":2,"exponent":0}}],
                "source_ref":"quoted speed page", "established_by":"fusiform",
                "established_at_ms":1795996800000i64, "review_by_ms":1798588800000i64}
        }]}));
        assert!(
            !out.contains("model tiers"),
            "a plan with no groups prints nothing new: {out}"
        );
    }

    #[test]
    fn get_rejects_model_only_instead_of_sending_an_invalid_page_request() {
        let error = parse_args(["ck-models", "get", "--model", "m"].map(OsString::from))
            .err()
            .unwrap();
        assert!(error.contains("--model <provider>/<model>"));
        assert!(error.contains("--provider <id> --model <id>"));
    }

    #[test]
    fn provider_model_keys_split_only_at_the_first_slash() {
        for (verb, extra) in [
            ("get", &[][..]),
            ("history", &["--fact", "existence"][..]),
            (
                "correct",
                &[
                    "--field",
                    "existence",
                    "--from",
                    "1",
                    "--until",
                    "2",
                    "--reason",
                    "source",
                ][..],
            ),
        ] {
            let (provider, id) = ("cloudflare-workers-ai", "@cf/cloudflare/clef");
            let key = format!("{provider}/{id}");
            let args = parse_args(
                ["ck-models", verb, "--model", key.as_str()]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
            .unwrap();
            let (_, body) = request_for(&args).unwrap();
            assert_eq!(body["provider_id"], provider);
            assert_eq!(body["model_id"], id);
            assert!(body.get("paged").is_none());
        }
        // With --provider named, a bare model ID that itself contains slashes
        // is sent verbatim instead of being split at its first slash.
        for (provider, id) in [
            ("openrouter", "nvidia/nemotron-3.5-embed-1b:free"),
            ("cloudflare-workers-ai", "@cf/cloudflare/clef"),
            // An ID can start with its own provider's name.
            ("openrouter", "openrouter/pareto-code"),
        ] {
            let args = parse_args(
                ["ck-models", "get", "--provider", provider, "--model", id].map(OsString::from),
            )
            .unwrap();
            let (_, body) = request_for(&args).unwrap();
            assert_eq!(body["provider_id"], provider);
            assert_eq!(body["model_id"], id);
        }
        let args = parse_args(
            [
                "ck-models",
                "get",
                "--model",
                "openai/gpt-6.2-astra",
                "--auth-method",
                "apikey",
            ]
            .map(OsString::from),
        )
        .unwrap();
        assert_eq!(
            request_for(&args).unwrap().1,
            serde_json::json!({"provider_id":"openai", "model_id":"gpt-6.2-astra", "auth_method":"apikey"})
        );
    }

    #[test]
    fn get_combines_rate_and_capability_fact_selectors() {
        let args =
            parse_args(["ck-models", "get", "--rates", "--capabilities"].map(OsString::from))
                .unwrap();
        let (_, payload) = request_for(&args).unwrap();
        assert_eq!(
            payload["fact_prefixes"],
            serde_json::json!(["rate.", "capability.", "limit."])
        );
    }

    #[test]
    fn get_combines_and_deduplicates_explicit_fact_selectors() {
        let args = parse_args(
            [
                "ck-models",
                "get",
                "--fact",
                "rate.input",
                "--rates",
                "--fact",
                "limit.output",
                "--fact-prefix",
                "rate.",
                "--fact",
                "rate.input",
            ]
            .map(OsString::from),
        )
        .unwrap();
        let (_, payload) = request_for(&args).unwrap();
        assert_eq!(
            payload["fact_prefixes"],
            serde_json::json!(["rate.input", "rate.", "limit.output"])
        );
    }

    #[test]
    fn repeated_single_value_options_are_named_and_refused() {
        for (argv, option) in [
            (
                &["ck-models", "get", "--provider", "a", "--provider", "b"][..],
                "--provider",
            ),
            (
                &["ck-models", "grade", "p/m", "--reason=a", "--reason", "b"][..],
                "--reason",
            ),
            (
                &["ck-models", "grade", "p/m", "--model", "p/other"][..],
                "--model",
            ),
            (
                &["ck-models", "history", "--fact", "x", "--fact", "y"][..],
                "--fact",
            ),
        ] {
            let result = parse_args(argv.iter().copied().map(OsString::from));
            assert_eq!(
                result.err().as_deref(),
                Some(format!("{option} may be supplied only once").as_str()),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn status_poll_identifies_the_observation_and_exact_instant() {
        let row =
            serde_json::json!({"observation_id":37, "observed_at_ms":1299, "outcome":"changed"});
        assert_eq!(
            render_status_poll(&row),
            "  1970-01-01 00:00:01Z [1299 ms]  observation 37  changed"
        );
    }

    #[test]
    fn instants_render_as_the_dates_they_are() {
        // One millisecond after the epoch, which is still second zero.
        assert_eq!(format_instant(1), "1970-01-01 00:00:00Z [1 ms]");
        // date -u -r 1 => Thu Jan  1 00:00:01 UTC 1970
        assert_eq!(format_instant(1_000), "1970-01-01 00:00:01Z [1000 ms]");

        // A leap day, which a naive 365-day division gets wrong.
        // date -u -r 1709208000 => Thu Feb 29 12:00:00 UTC 2024
        assert_eq!(
            format_instant(1_709_208_000_000),
            "2024-02-29 12:00:00Z [1709208000000 ms]"
        );

        // 2000 is a leap year (divisible by 400) while 1900 is not: the two
        // cases a "divisible by 4" rule gets backwards.
        // date -u -r 951825600 => Tue Feb 29 12:00:00 UTC 2000
        assert_eq!(
            format_instant(951_825_600_000),
            "2000-02-29 12:00:00Z [951825600000 ms]"
        );

        // A timestamp taken from a real upstream observation, kept as a fixed
        // value so the rendering can be checked against an independent source.
        // date -u -r 1784494281 => Sun Jul 19 20:51:21 UTC 2026
        assert_eq!(
            format_instant(1_784_494_281_391),
            "2026-07-19 20:51:21Z [1784494281391 ms]"
        );

        // Year boundaries in both directions.
        // date -u -r 1767225599 => Wed Dec 31 23:59:59 UTC 2025
        assert_eq!(
            format_instant(1_767_225_599_000),
            "2025-12-31 23:59:59Z [1767225599000 ms]"
        );
        // date -u -r 1767225600 => Thu Jan  1 00:00:00 UTC 2026
        assert_eq!(
            format_instant(1_767_225_600_000),
            "2026-01-01 00:00:00Z [1767225600000 ms]"
        );
    }

    /// A module identity inherited from the environment is dropped.
    ///
    /// The SDK binds a consumer's caller identity at connection time. Clearing
    /// the launch environment before connecting keeps this CLI an unsupervised
    /// operator rather than the module whose shell it inherited.
    ///
    /// Found against a live daemon: the CLI inherited `SUBC_MODULE_ID=aft` from
    /// the shell it was run in and every route it opened was attributed to that
    /// module. It failed only because the lab daemon has no `aft` module, so
    /// the nonce did not match. Against the daemon that launched the shell it
    /// would have matched, and the impersonation would have been silent.
    #[test]
    fn an_inherited_module_identity_is_dropped() {
        // Deliberately set both, as a supervised module's environment has them.
        env::set_var("SUBC_MODULE_ID", "aft");
        env::set_var("SUBC_LAUNCH_NONCE", "a-live-nonce");
        env::set_var("SUBC_LAUNCH_NONCE_FD", "7:12345");
        assert!(
            env::var("SUBC_MODULE_ID").is_ok(),
            "the test must actually set the variable, or it proves nothing"
        );

        disown_inherited_module_identity();

        assert!(
            env::var("SUBC_MODULE_ID").is_err(),
            "an inherited module id must not survive: this CLI is not a module"
        );
        assert!(
            env::var("SUBC_LAUNCH_NONCE").is_err(),
            "an inherited launch nonce must not survive"
        );
        assert!(
            env::var("SUBC_LAUNCH_NONCE_FD").is_err(),
            "an inherited nonce descriptor must not survive"
        );
    }

    /// A zero or negative instant renders as absent rather than as 1970.
    ///
    /// A missing timestamp printed as `1970-01-01` reads like a real date and
    /// sends an operator looking for what happened in 1970.
    #[test]
    fn an_absent_instant_is_not_printed_as_1970() {
        assert_eq!(format_instant(0), "-");
        assert_eq!(format_instant(-1), "-");
    }

    /// Every month renders with the right number of days around it.
    ///
    /// Walks a full non-leap year day by day and checks the sequence never
    /// skips or repeats, which catches an off-by-one in the month arithmetic
    /// that a handful of spot checks would miss.
    #[test]
    fn a_full_year_of_days_is_continuous() {
        let start = 1_735_689_600i64; // 2025-01-01T00:00:00Z
        let mut expected_day = 1u32;
        let mut expected_month = 1u32;
        const DAYS: [u32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

        for offset in 0..365 {
            let ms = (start + offset * 86_400) * 1000;
            let rendered = format_instant(ms);
            let want = format!("2025-{expected_month:02}-{expected_day:02} 00:00:00Z [{ms} ms]");
            assert_eq!(rendered, want, "day {offset} of 2025");

            expected_day += 1;
            if expected_day > DAYS[(expected_month - 1) as usize] {
                expected_day = 1;
                expected_month += 1;
            }
        }
        assert_eq!(expected_month, 13, "the walk must cover all twelve months");
    }

    /// Counts read as English, including when they are 1.
    ///
    /// Not cosmetic. Every count in the status output is genuinely 1 sometimes
    /// — many polls change exactly one fact, and a single model arriving is
    /// the most common non-zero arrival — so "1 models arrived" is the
    /// ordinary reading rather than a rare edge case. It shipped to production
    /// and appeared in the first status read after placement.
    /// `plural` has exactly ONE production caller, and it is `count`.
    ///
    /// Three times in this binary a caller held the count in one hole and the
    /// pluralisation in another: `1 models arrived`, `1 fact(s) would be
    /// corrected`, `1 models at ...`. Each was fixed where it was found, and
    /// the shape came back, because a fixed instance leaves the pattern
    /// available to the next person writing a line.
    ///
    /// So the shape is fenced rather than the instances: a second production
    /// caller of `plural` fails here. Reading the source is the only way to
    /// ask this question — a value-based test cannot distinguish a correct
    /// two-hole caller from the one that will drift.
    #[test]
    fn every_plural_goes_through_count() {
        let src = include_str!("main.rs");
        let (production, _tests) = src
            .split_once("#[cfg(test)]")
            .expect("this file has a test module");

        // The split assumes ALL production code precedes the FIRST test
        // module, and a test module added mid-file silently breaks it.
        //
        // That happened while adding `render_last_changed`: a test module
        // placed before the status renderers moved the split point up by ~360
        // lines, so this fence stopped scanning the production code after it
        // and kept passing. A guard that quietly narrows its own scope is worse
        // than no guard, because the green is unchanged.
        //
        // A line floor catches it — the slice cannot lose a third of itself
        // unnoticed. Set below the current size so ordinary edits do not trip
        // it, and well above the truncated slice that prompted it.
        let production_lines = production.lines().count();
        assert!(
            production_lines > 1_200,
            "the production slice is only {production_lines} lines, so a \
             #[cfg(test)] module was added ABOVE production code and this fence \
             is no longer scanning all of it. Move the test module to the end \
             of the file"
        );

        let catalog = include_str!("catalog_render.rs");
        let catalog_production = catalog.split("#[cfg(test)]").next().unwrap();
        let violations = plural_caller_violations(&format!("{production}\n{catalog_production}"));
        assert!(
            violations.is_empty(),
            "plural must have exactly one production caller (count): {violations:?}. Use count(n, noun)."
        );
    }

    fn plural_caller_violations(production: &str) -> Vec<String> {
        let callers: Vec<&str> = production
            .lines()
            .filter(|l| l.contains("plural("))
            .filter(|l| !l.trim_start().starts_with("//") && !l.trim_start().starts_with("///"))
            .filter(|l| !l.contains("fn plural("))
            .collect();
        let mut violations = Vec::new();
        if callers.len() != 1 {
            violations.push(format!("caller count: {}", callers.len()));
        }
        if let Some(caller) = callers.first() {
            if !caller.contains("format!(\"{n} {}\"") {
                violations.push(format!("not count: {caller}"));
            }
        }
        violations
    }

    #[test]
    fn planted_extra_plural_caller_is_reported() {
        let production = "format!(\"{n} {}\", plural(n, noun));\nplural(n, noun);";
        assert_eq!(plural_caller_violations(production), ["caller count: 2"]);
    }

    /// A count and its noun cannot disagree, because there is one of them.
    ///
    /// The production defect this closes was never in the pluraliser: it was a
    /// caller with two holes in a format string. `1` is the COMMON case in
    /// this catalog — most polls change one fact, most reads withhold one —
    /// so it is the case a hand-picked fixture treats as a boundary and real
    /// data treats as the norm.
    /// Flags whose absence from the request FAILS SILENTLY, asserted on the
    /// request body.
    ///
    /// `request_for` was extracted so a request could be examined without
    /// sending one, and this covers the arms whose flags go wrong quietly:
    ///
    /// - `--at` dropped means a point-in-time read answers with CURRENT values.
    ///   The response is well-formed, the numbers are real, and an operator
    ///   reading history gets today's catalog believing it is the past. That
    ///   confusion has a precedent: a shrunken current read and a historical
    ///   read are already hard to tell apart at the version field, and this
    ///   would make them identical at the values too.
    /// - a prefix filter dropped means `--rates` returns the WHOLE catalog
    ///   rather than the rate plane, which is loud enough to notice; but a
    ///   filter that reaches the wire WRONG returns an empty catalog, which
    ///   reads as "this catalog has no prices". The constants are held against
    ///   real fact keys in fusiform-store; what is checked here is that they
    ///   arrive at all.
    /// - `--include-retired` dropped silently hides models the upstream
    ///   stopped publishing, which is the difference between "retired" and
    ///   "never existed" — the distinction this whole store is built to keep.
    /// - `--auth-method` dropped answers with API rates instead of the requested
    ///   billing plane, so plausible numbers conceal the wrong billing claim.
    #[test]
    fn flags_that_fail_silently_reach_the_request() {
        let body = |argv: &[&str]| -> serde_json::Value {
            let full: Vec<std::ffi::OsString> = std::iter::once("ck-models")
                .chain(argv.iter().copied())
                .map(std::ffi::OsString::from)
                .collect();
            let args = parse_args(full).expect("these arguments must parse");
            request_for(&args).expect("this request must build").1
        };

        // --at must reach the wire, and its ABSENCE must leave the field out
        // rather than send a zero: at_ms 0 is a real instant (1970), and a
        // read resolved there returns nothing while looking like a valid
        // point-in-time answer.
        let past = body(&["get", "--at", "1786000000000"]);
        assert_eq!(
            past["at_ms"],
            serde_json::json!(1_786_000_000_000i64),
            "--at must reach the request, or a point-in-time read silently \
             answers with current values"
        );
        let now = body(&["get"]);
        assert!(
            now.get("at_ms").is_none(),
            "without --at the field must be ABSENT, not zero: {now}"
        );

        for method in ["apikey", "chatgpt", "oauth", "antigravity", "gateway"] {
            let plane = body(&["get", "--provider", "openai", "--auth-method", method]);
            assert_eq!(
                plane["auth_method"],
                serde_json::json!(method),
                "--auth-method must reach the request, not silently serve API rates"
            );
            assert_eq!(plane["provider_id"], "openai");
        }
        for current in [now, body(&["get", "--provider", "openai"])] {
            assert!(
                current.get("auth_method").is_none(),
                "without --auth-method the field must be absent: {current}"
            );
        }

        // The plane filters must arrive, and must differ from each other.
        let rates = body(&["get", "--rates"]);
        let caps = body(&["get", "--capabilities"]);
        assert_eq!(
            rates["fact_prefixes"],
            serde_json::json!([fusiform_core::upstream_facts::prefix::RATE]),
            "--rates must send the rate prefix"
        );
        assert_eq!(
            caps["fact_prefixes"],
            serde_json::json!([
                fusiform_core::upstream_facts::prefix::CAPABILITY,
                fusiform_core::upstream_facts::prefix::LIMIT
            ]),
            "--capabilities must send both the capability and limit planes: \
             a limit is a capacity claim and an operator asking about \
             capabilities means both"
        );
        assert_ne!(
            rates["fact_prefixes"], caps["fact_prefixes"],
            "the two filters must differ, or one of them selects the wrong plane"
        );
        assert!(
            body(&["get"]).get("fact_prefixes").is_none(),
            "with no filter the field must be absent, or every read is filtered"
        );

        // --include-retired must arrive, and must default to absent.
        assert_eq!(
            body(&["get", "--include-retired"])["include_retired"],
            serde_json::json!(true),
            "--include-retired must reach the request, or a retired model is \
             indistinguishable from one that never existed"
        );
        assert!(
            body(&["get"]).get("include_retired").is_none(),
            "the default must not send the flag"
        );

        // A verb that cannot use --at must REFUSE it, not drop it.
        //
        // This assertion started as "history must carry --at" and failed,
        // which is how the flag's silent uselessness was found: history has no
        // instant field at all, so the flag had been accepted and discarded
        // since the verb existed.
        let refused = |argv: &[&str]| -> String {
            let full: Vec<std::ffi::OsString> = std::iter::once("ck-models")
                .chain(argv.iter().copied())
                .map(std::ffi::OsString::from)
                .collect();
            parse_args(full)
                .and_then(|args| request_for(&args))
                .expect_err("this must be refused")
        };

        assert!(
            refused(&["get", "--auth-method", "chatgpt"])
                .contains("--auth-method requires --provider"),
            "a billing plane cannot be selected without its provider"
        );
        for mut argv in [
            vec!["status"],
            vec![
                "history",
                "--provider",
                "openai",
                "--model",
                "m",
                "--fact",
                "rate.input",
            ],
            vec![
                "correct",
                "--provider",
                "openai",
                "--model",
                "m",
                "--field",
                "rate.input",
                "--from",
                "1",
                "--until",
                "2",
                "--reason",
                "example.md",
            ],
            vec!["plan-prices"],
            vec![
                "mark-artifact",
                "--observation",
                "1",
                "--reason",
                "example.md",
            ],
            vec![
                "retract-artifact",
                "--observation",
                "1",
                "--reason",
                "example.md",
            ],
        ] {
            let command = argv[0];
            let _ = body(&argv);
            argv.extend(["--auth-method", "chatgpt"]);
            let msg = refused(&argv);
            assert!(
                msg.contains("--auth-method applies to `get` only"),
                "{command} must refuse a billing plane rather than ignore it: {msg}"
            );
        }

        for argv in [
            vec![
                "history",
                "--provider",
                "anthropic",
                "--model",
                "claude-sonnet-4-5",
                "--fact",
                "limit.context",
                "--at",
                "1786000000000",
            ],
            vec!["status", "--at", "1786000000000"],
        ] {
            let msg = refused(&argv);
            assert!(
                msg.contains("--at applies to `get`, `plan-prices` only"),
                "{:?} must refuse --at rather than ignore it, got: {msg}",
                argv[0]
            );
        }

        // Control: the verbs that DO resolve an instant must still accept it,
        // or the refusal above is just a broken flag.
        assert_eq!(
            body(&["get", "--at", "1786000000000"])["at_ms"],
            serde_json::json!(1_786_000_000_000i64),
            "control: get must still carry --at"
        );
        assert_eq!(
            body(&["plan-prices", "--at", "1786000000000"])["at_ms"],
            serde_json::json!(1_786_000_000_000i64),
            "control: plan-prices must carry --at"
        );
    }

    /// A dated subscription read reaches the wire instead of being refused.
    ///
    /// `plan.prices` answers every read with `at_ms`, so a `--at` the CLI
    /// refused would leave an operator with no way to ask what a plan cost
    /// on the day a bill covered. The field is asserted on the request body,
    /// because a flag that parses but never crosses the wire fails silently:
    /// the response is well-formed and current, and nothing says it is not
    /// the past that was asked for.
    #[test]
    fn plan_prices_carries_a_dated_read() {
        let body = |argv: &[&str]| -> serde_json::Value {
            let full: Vec<std::ffi::OsString> = std::iter::once("ck-models")
                .chain(argv.iter().copied())
                .map(std::ffi::OsString::from)
                .collect();
            let args = parse_args(full).expect("these arguments must parse");
            let (tool, payload) = request_for(&args).expect("this request must build");
            assert_eq!(tool, fusiform_protocol::TOOL_PLAN_PRICES);
            payload
        };

        assert_eq!(
            body(&["plan-prices", "--at", "1786000000000"])["at_ms"],
            serde_json::json!(1_786_000_000_000i64),
            "--at must reach a plan-prices request, or the read silently answers current prices"
        );
        assert_eq!(
            body(&[
                "plan-prices",
                "--provider",
                "openai",
                "--at",
                "1786000000000"
            ]),
            serde_json::json!({"provider_id": "openai", "at_ms": 1_786_000_000_000i64}),
            "a dated read narrows by provider and instant together"
        );
        assert!(
            body(&["plan-prices"]).get("at_ms").is_none(),
            "without --at the field must be ABSENT, not zero: 0 is a real instant (1970)"
        );
        // The same epoch-milliseconds parsing `get` uses, including negatives.
        assert_eq!(
            body(&["plan-prices", "--at", "-10"])["at_ms"],
            serde_json::json!(-10i64),
        );
        let bad = parse_args(
            ["ck-models", "plan-prices", "--at", "yesterday"].map(std::ffi::OsString::from),
        );
        assert!(
            bad.is_err_and(|e| e.contains("--at needs epoch milliseconds")),
            "a non-numeric --at must be refused the same way get refuses it"
        );
    }

    #[test]
    fn credit_billing_text_names_paid_extras_and_the_exceptions_after_prices() {
        let document: serde_json::Value = serde_json::from_str(include_str!(
            "../../fusiform-module/data/credit-billing.json"
        ))
        .unwrap();
        let mut reply = serde_json::json!({"prices":[{"provider_id":"openai", "tier":"plus"}]});
        assert!(!render_plan_prices(&reply).contains("Bought credit or extra usage"));
        reply["credit_billing"] = document["entries"].clone();
        let text = render_plan_prices(&reply);
        let (prices, extras) = text.split_once("Bought credit or extra usage\n").unwrap();
        assert!(prices.contains("openai/plus"));
        for expected in [
            "anthropic (OAuth sign-in): billed at the list price",
            "openai (ChatGPT sign-in): billed at the list price",
            "Cache writes count as ordinary input",
            "Long prompts use the base price",
            "amounts that rely on it are estimates",
            &format_instant(1_798_790_400_000),
        ] {
            assert!(
                extras.contains(expected),
                "{expected:?} is missing from {extras:?}"
            );
        }
    }

    #[test]
    fn billed_as_rates_name_the_target_class_and_tier() {
        let response = serde_json::json!({
            "models": {"openai/gpt-5.6-luna": {
                "rate.cache_write": {"state": "billed_as", "key": "rate.input"},
                "rate.cache_write.above_context.272000": {
                    "state": "billed_as", "key": "rate.input.above_context.272000"
                },
                "rate.input": {"state": "stated_zero", "reason": "explicit_zero"}
            }}
        });
        let out = render_catalog_models(&response, response["models"].as_object().unwrap());
        assert!(out.contains("billed as input\n"), "{out}");
        assert!(
            out.contains("billed as input.above_context.272000\n"),
            "{out}"
        );
        assert!(!out.contains("\"billed_as\""), "{out}");
        assert!(
            out.contains("\"state\":\"stated_zero\""),
            "other values retain their JSON: {out}"
        );
    }

    #[test]
    fn the_plane_and_each_rule_source_render_on_named_and_bulk_reads() {
        let response = serde_json::json!({
            "models": {"openai/gpt-5.6-luna": {"limit.context": 272000}},
            "plane": {
                "provider_id": "openai", "auth_method": "chatgpt", "kind": "quota_proxy",
                "source_ref": "https://example.com/plane", "review_by_ms": 1_767_225_600_000_i64
            },
            "billing_rules": [{
                "model": "openai/gpt-5.6-luna", "fact_key": "rate.cache_write",
                "state": "billed_as", "as_class": "input", "source_ref": "https://example.com/base-rule",
                "established_by": "base-reviewer", "established_at_ms": 1_735_689_600_000_i64,
                "review_by_ms": 1_767_225_600_000_i64
            }, {
                "model": "openai/gpt-5.6-luna", "fact_key": "rate.cache_write.above_context.272000",
                "state": "billed_as", "as_class": "input", "source_ref": "https://example.com/tier-rule",
                "established_by": "tier-reviewer", "established_at_ms": 1_735_689_600_000_i64,
                "review_by_ms": 1_767_225_600_000_i64
            }, {
                "model": "openai/gpt-image-1", "fact_key": "rate.cache_write",
                "state": "not_established", "as_class": "input", "source_ref": "https://example.com/unknown-rule",
                "established_by": "unknown-reviewer", "established_at_ms": 1_735_689_600_000_i64,
                "review_by_ms": 1_767_225_600_000_i64
            }, {
                "model": "openai/gpt-image-1", "fact_key": "rate.reasoning",
                "state": "stated_zero", "source_ref": "https://example.com/zero-rule",
                "established_by": "zero-reviewer", "established_at_ms": 1_735_689_600_000_i64,
                "review_by_ms": 1_767_225_600_000_i64
            }]
        });
        for bulk in [false, true] {
            let mut response = response.clone();
            if bulk {
                response["models"]["openai/gpt-image-1"] =
                    serde_json::json!({"model.name": "GPT Image 1"});
            } else {
                response["billing_rules"]
                    .as_array_mut()
                    .unwrap()
                    .truncate(2);
            }
            let out = render_catalog_models(&response, response["models"].as_object().unwrap());
            for expected in [
                "billing plane: openai/chatgpt (quota_proxy)",
                "quota proxies, not amounts billed",
                "source https://example.com/plane",
                "review by 2026-01-01 00:00:00Z",
                "openai/gpt-5.6-luna  rate.cache_write  billed as input\n",
                "rate.cache_write.above_context.272000  billed as input.above_context.272000\n",
                "source https://example.com/base-rule",
                "source https://example.com/tier-rule",
                "established by base-reviewer on 2025-01-01 00:00:00Z",
                "established by tier-reviewer on 2025-01-01 00:00:00Z",
            ] {
                assert!(
                    out.contains(expected),
                    "bulk={bulk} must render {expected:?}: {out}"
                );
            }
            if bulk {
                for expected in [
                    "rate.cache_write  not established (would be billed as input)",
                    "rate.reasoning  stated zero",
                    "source https://example.com/unknown-rule",
                    "source https://example.com/zero-rule",
                ] {
                    assert!(out.contains(expected), "{out}");
                }
            }
            assert_eq!(out.matches("billing plane:").count(), 1, "{out}");
            assert_eq!(out.matches("billing rules:").count(), 1, "{out}");
        }
    }

    #[test]
    fn ordinary_reads_have_no_billing_block_and_upstream_planes_invent_no_source() {
        let ordinary = serde_json::json!({
            "models": {"openai/gpt-5.6-luna": {"limit.context": 272000}}
        });
        assert_eq!(render_billing_plane(&ordinary), "");
        assert_eq!(
            render_billing_plane(&serde_json::json!({"plane": null, "billing_rules": []})),
            ""
        );
        let out = render_catalog_models(&ordinary, ordinary["models"].as_object().unwrap());
        assert_eq!(
            out,
            "\nopenai/gpt-5.6-luna\n  limit.context                       272000\n"
        );

        let upstream = serde_json::json!({
            "models": {},
            "plane": {"provider_id": "openai", "auth_method": "apikey", "kind": "upstream"}
        });
        let out = render_catalog_models(&upstream, upstream["models"].as_object().unwrap());
        assert_eq!(out, "\nbilling plane: openai/apikey (upstream)\n\n");
    }

    /// `--commit` and the wire's `dry_run` are OPPOSITE polarities, asserted
    /// on the REQUEST BODY rather than the parsed flag.
    ///
    /// The CLI sends `"dry_run": !args.commit`. One flipped `!` turns every
    /// preview into a write or every commit into a no-op — the first rewrites
    /// the past for an operator who asked only to look, the second reports a
    /// correction that never happened.
    ///
    /// MY FIRST VERSION OF THIS TEST ASSERTED ON `args.commit` AND THE
    /// MUTATION SURVIVED. Proving the flag parses says nothing about what
    /// crosses the wire, and the builder was inline in `run` beside the
    /// network call, so no test could reach it. That is why `request_for`
    /// exists: the artifact under test has to be the thing that ships.
    #[test]
    fn the_commit_flag_inverts_into_dry_run_on_the_wire() {
        let body = |extra: &[&str]| -> serde_json::Value {
            let mut argv: Vec<std::ffi::OsString> = vec![
                "ck-models".into(),
                "correct".into(),
                "--provider".into(),
                "anthropic".into(),
                "--model".into(),
                "claude-sonnet-4-5".into(),
                "--field".into(),
                "limit.context".into(),
                "--from".into(),
                "1000".into(),
                "--until".into(),
                "2000".into(),
                "--reason".into(),
                "docs/findings/x.md".into(),
            ];
            argv.extend(extra.iter().map(|s| std::ffi::OsString::from(*s)));
            let args = parse_args(argv).expect("these arguments must parse");
            request_for(&args).expect("this request must build").1
        };

        // Absent: the case an operator hits by default, and the one that must
        // never write.
        assert_eq!(
            body(&[])["dry_run"],
            serde_json::json!(true),
            "without --commit the wire must carry dry_run TRUE: a preview that \
             writes is the worst outcome this command has"
        );

        // Present: a write.
        assert_eq!(
            body(&["--commit"])["dry_run"],
            serde_json::json!(false),
            "with --commit the wire must carry dry_run FALSE, or an operator \
             is told a correction was recorded when nothing happened"
        );

        // And they must differ, which catches a builder that hardcodes either.
        assert_ne!(
            body(&[])["dry_run"],
            body(&["--commit"])["dry_run"],
            "the flag must change the request, or it does nothing at all"
        );
    }

    #[test]
    fn a_count_and_its_noun_are_rendered_together() {
        assert_eq!(count(1, "fact"), "1 fact");
        assert_eq!(count(0, "fact"), "0 facts");
        assert_eq!(count(2, "fact"), "2 facts");
        assert_eq!(count(1, "model"), "1 model");

        // The composed lines an operator actually reads, at the count that
        // occurs most.
        assert_eq!(
            format!(
                "PREVIEW — nothing written. {} would be corrected.",
                count(1, "fact")
            ),
            "PREVIEW — nothing written. 1 fact would be corrected."
        );
        assert_eq!(
            format!("recorded a correction over {}", count(1, "fact")),
            "recorded a correction over 1 fact"
        );
    }

    #[test]
    fn a_count_of_one_reads_as_english() {
        assert_eq!(plural(1, "fact"), "fact");
        assert_eq!(plural(1, "model"), "model");

        // Zero is plural in English, and the boundary is worth pinning because
        // the obvious implementation (`n > 1`) gets it wrong.
        assert_eq!(plural(0, "fact"), "facts");
        assert_eq!(plural(2, "model"), "models");
        assert_eq!(plural(24, "fact"), "facts");
    }

    /// The rendered line reads as English, for the counts a real poll produces.
    ///
    /// Asserts on the OUTPUT rather than on the pieces. `1 models arrived`
    /// shipped to production and would have passed any test of `plural` in
    /// isolation, because the defect was in the caller: the unit test was
    /// written in the dialect of tests, and the defect lived in the dialect of
    /// the output.
    ///
    /// The inputs are real poll compositions read off the live store, not
    /// hand-picked numbers. A single model arriving is the most common non-zero
    /// arrival, so the 1 case is the ordinary reading rather than a boundary.
    #[test]
    fn a_rendered_change_line_reads_as_english() {
        let line = |changed, arrived, withdrawn| {
            render_changes(Some(&serde_json::json!({
                "facts_changed": changed,
                "models_arrived": arrived,
                "models_withdrawn": withdrawn,
            })))
        };

        // Measured polls, from `ck models status` on the production store.
        assert_eq!(line(24, 0, 0), "  \u{2014} 24 facts changed");
        assert_eq!(line(7, 1, 0), "  \u{2014} 7 facts changed, 1 model arrived");
        assert_eq!(line(1, 0, 0), "  \u{2014} 1 fact changed");
        assert_eq!(
            line(19, 7, 0),
            "  \u{2014} 19 facts changed, 7 models arrived"
        );
        assert_eq!(line(0, 0, 1), "  \u{2014} 1 withdrawn");

        // A poll that changed nothing renders nothing, rather than a dash with
        // an empty list after it.
        assert_eq!(line(0, 0, 0), "");
        assert_eq!(render_changes(None), "");
    }

    #[test]
    fn the_failure_line_routes_an_operator() {
        // With a class: the line must name where to look.
        let with_class = serde_json::json!({
            "failures": { "ever": 1, "last_at_ms": 1_786_609_178_000i64,
                          "last_class": "network", "polls_back": 196 }
        });
        let line = render_failures(&with_class);
        assert!(
            line.contains("(network)"),
            "the class routes the operator and must appear: {line}"
        );
        assert!(
            line.contains("--polls 196"),
            "the hint must carry the window the MODULE derived, not a constant. \
             It was hardcoded to 60, which was true when written and wrong by \
             2026-08-17 when the failure sat 196 polls back — the operator ran \
             a costly query and still did not see it: {line}"
        );

        // Without one — an older module. The line must still report, and must
        // NOT invent a class.
        let no_class = serde_json::json!({
            "failures": { "ever": 2, "last_at_ms": 1_786_609_178_000i64 }
        });
        let line = render_failures(&no_class);
        assert!(
            !line.contains("--polls"),
            "a module too old to derive the window must produce NO hint: a \
             wrong number is worse than none, because the operator acts on it \
             either way: {line}"
        );
        assert!(
            line.contains("2 ever"),
            "the count must survive a module too old to send the class: {line}"
        );
        // Named classes rather than any parenthesis: the line legitimately
        // carries "(--polls 60 to see it)", so a bare paren check fails on
        // correct output. My first version did exactly that — an assertion
        // testing a character rather than the property.
        for word in ["network", "http_status", "parse", "implausible"] {
            assert!(
                !line.contains(word),
                "no class must be invented when the producer sent none — a \
                 wrong cause sends an operator somewhere specific and wrong. \
                 Found {word:?} in: {line}"
            );
        }

        // Nothing ever failed: silence, not a zero.
        assert_eq!(
            render_failures(&serde_json::json!({})),
            "",
            "a clean history must print nothing rather than a zero line"
        );
    }

    #[test]
    fn store_status_source_lines_show_release_or_none_applied() {
        let applied = serde_json::json!({
            "source": "models.dev",
            "store": {"url": "https://models.example/", "release": 7, "applied_at_ms": 2000},
        });
        assert_eq!(
            render_status_source(&applied),
            "upstream         models.dev\nstore            https://models.example/  release 7 (applied 1970-01-01 00:00:02Z [2000 ms])\n"
        );
        let pending = serde_json::json!({
            "source": "models.dev",
            "store": {"url": "https://models.example/", "release": null, "last_error": "network unavailable"},
        });
        assert_eq!(
            render_status_source(&pending),
            "upstream         models.dev\nstore            https://models.example/  no release applied\nstore poll error network unavailable\n"
        );
        assert_eq!(
            render_status_source(&serde_json::json!({"source": "models.dev"})),
            "upstream         models.dev\n"
        );
    }

    #[test]
    fn store_status_prints_the_legacy_archive_only_when_reported() {
        let mut status = serde_json::json!({"source": "models.dev"});
        let render = |status: &serde_json::Value| {
            let mut bytes = Vec::new();
            print_status(&mut bytes, status).unwrap();
            String::from_utf8(bytes).unwrap()
        };
        assert!(!render(&status).contains("Previous models.dev database"));
        status["legacy_store_moved_to"] = "store.models-dev-20231114T221320Z.db".into();
        assert!(render(&status).contains(
            "Previous models.dev database moved to store.models-dev-20231114T221320Z.db; started with a fresh store."
        ));
    }

    #[test]
    fn status_says_when_the_history_is_still_loading() {
        let mut status = serde_json::json!({"source": "models.dev"});
        let render = |status: &serde_json::Value| {
            let mut bytes = Vec::new();
            print_status(&mut bytes, status).unwrap();
            String::from_utf8(bytes).unwrap()
        };
        assert!(!render(&status).contains("price history"));
        status["history_loading"] = true.into();
        assert!(render(&status).contains("price history    still loading"));

        let reason = "no observation ids yet";
        let mut poll = serde_json::json!({"observed_at_ms":1299, "outcome":"changed"});
        status["recent_polls"] = serde_json::json!([poll]);
        assert!(render(&status).contains(reason));
        // An older module still sends them.
        poll["observation_id"] = 37.into();
        status["recent_polls"] = serde_json::json!([poll]);
        assert!(!render(&status).contains(reason));
    }

    #[test]
    fn a_saved_write_without_catalog_data_claims_nothing_about_the_catalog() {
        let mark = render_grades(&serde_json::json!({
            "dry_run":false, "model":"p/m", "current":null, "affected_count":0,
            "new":{"model":"p/m", "decommissioned":false}, "affected_ids":[],
            "catalog_withheld":true,
        }));
        assert!(mark.starts_with("Committed. "), "{mark}");
        let mut correction = Vec::new();
        let reply = serde_json::json!({"written":true, "facts":[], "catalog_withheld":true});
        print_correction(&mut correction, &reply).unwrap();
        let correction = String::from_utf8(correction).unwrap();
        assert!(correction.starts_with("recorded the correction. "));
        for text in [mark, correction] {
            assert!(text.contains(CATALOG_WITHHELD), "{text}");
            assert!(!text.contains('0') && !text.contains("false"), "{text}");
        }
    }

    #[test]
    fn the_bus_line_reports_the_publisher() {
        let healthy = serde_json::json!({
            "bus_published_version": 1_794_797_372_999i64, "bus_publish_failures": 0,
        });
        assert_eq!(
            render_bus(&healthy),
            "bus              published version 1794797372999\n"
        );
        let failing = serde_json::json!({
            "bus_published_version": null, "bus_publish_failures": 3,
            "bus_last_error": "ck-bus unavailable",
        });
        assert_eq!(
            render_bus(&failing),
            "bus              nothing published yet in this process, 3 failures \
             in this process (last: ck-bus unavailable)\n"
        );
        // A module too old to report the bus prints nothing, not a guess.
        assert_eq!(render_bus(&serde_json::json!({})), "");
    }
}

#[cfg(test)]
fn parse_args(argv: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    let argv: Vec<_> = argv.into_iter().skip(1).collect();
    let (json, argv) = leading_json(&argv);
    let (command, options) = argv.split_first().ok_or("a verb is required")?;
    parse_options(command_spec(command)?, options.iter().cloned(), json)
}

#[cfg(test)]
mod connection_discovery_tests {
    use super::*;

    // Windows paths use UTF-16 code units rather than Unix path bytes.
    #[cfg(unix)]
    #[test]
    fn an_explicit_connection_path_keeps_its_os_bytes() {
        use std::os::unix::ffi::OsStringExt as _;

        let path = OsString::from_vec(b"/dev/null/\xff".to_vec());
        let args = parse_args([
            "ck-models".into(),
            "status".into(),
            "--subc".into(),
            path.clone(),
        ])
        .unwrap();
        assert_eq!(args.connection_file, Some(PathBuf::from(path)));
    }

    #[cfg(windows)]
    #[test]
    fn an_explicit_connection_path_keeps_its_unpaired_surrogate() {
        use std::os::windows::ffi::OsStringExt as _;

        let path = OsString::from_wide(&[b'C' as u16, b':' as u16, b'\\' as u16, 0xD800]);
        let args = parse_args([
            "ck-models".into(),
            "status".into(),
            "--subc".into(),
            path.clone(),
        ])
        .unwrap();
        assert_eq!(args.connection_file, Some(PathBuf::from(path)));
    }

    /// This CLI CALLS the shared ladder rather than resolving one.
    ///
    /// The rungs, their exclusivity and the empty-is-unset filter are tested
    /// where they live, in `subc-transport`. Restating them here would be a
    /// second statement of the same rule, free to drift from the one that
    /// governs — which is the defect this migration removed rather than a
    /// second layer of safety.
    ///
    /// What is asserted here is the property that belongs to fusiform: an
    /// explicit path stays exclusive across the call boundary, so a `--subc`
    /// an operator got wrong fails loudly instead of answering from whichever
    /// daemon discovery happens to find. That is fusiform's requirement of the
    /// helper, and it is the one thing a change on the other side could break
    /// without this file changing at all.
    #[test]
    fn an_explicit_path_stays_exclusive_through_the_call() {
        let explicit = PathBuf::from("/lab/subc.json");
        let got = subc_client_rs::discovery_candidates(Some(&explicit), None);
        assert_eq!(
            got,
            vec![explicit.clone()],
            "a named path must be the ONLY candidate: {got:?}"
        );

        // CONTROL: without an explicit path the helper discovers candidates of
        // its own, so the assertion above cannot pass by the helper returning
        // the same list for every input. The number of rungs is the platform's
        // business: Unix offers several, while Windows has a single one in the
        // temp folder.
        let discovered = subc_client_rs::discovery_candidates(None, None);
        assert!(
            !discovered.is_empty() && !discovered.contains(&explicit),
            "discovery must offer its own candidates, else the exclusivity \
             assertion above is vacuous: {discovered:?}"
        );
    }
}

#[cfg(test)]
mod render_once_tests {
    use super::catalog_render::render_catalog_models;

    /// A single-model read renders its facts exactly once.
    ///
    /// # The defect
    ///
    /// `render_single_model` both PRINTED its output and RETURNED it, and the
    /// caller printed the return. So every single-model read showed the model
    /// and every fact twice, under a header correctly reading "1 model".
    ///
    /// It survived because the duplicate is the second screenful. `--json`
    /// carries one model, the header says one model, and every hand check of
    /// this path went through `head`, which cuts before the repeat. Found by
    /// driving a correction end to end against a live lab daemon and reading
    /// the whole output rather than the top of it.
    ///
    /// The mixed shape came from making the override block testable: the block
    /// was returned so a test could hold it beside the fact value, and the
    /// printing was left in place beneath it. A function that both prints and
    /// returns the same text has two callers by construction.
    #[test]
    fn a_single_model_renders_its_facts_exactly_once() {
        let response = serde_json::json!({
            "models": {
                "crossmodel/deepseek/deepseek-v4-flash": {
                    "rate.input": {"state": "priced", "units": 405000000},
                    "limit.context": 1000000
                }
            }
        });
        let models = response["models"].as_object().unwrap();
        let out = render_catalog_models(&response, models);

        assert_eq!(
            out.matches("crossmodel/deepseek/deepseek-v4-flash").count(),
            1,
            "the model identity must appear once; it appeared twice for as long \
             as this function both printed and returned: {out}"
        );
        assert_eq!(
            out.matches("rate.input").count(),
            1,
            "each fact must appear once: {out}"
        );
    }
}

#[cfg(test)]
mod mark_render_tests {
    use super::*;

    /// The rendered preview names the eras that would SURVIVE the mark.
    ///
    /// # Why this line exists rather than a percentage
    ///
    /// The 2026-08-16 poll is 17,454 restatements and ONE genuine upstream
    /// change. An operator who does not know that era exists reads the mark as
    /// deleting the whole poll, and the number that tells them is the
    /// remainder — which a ratio rounds away entirely.
    #[test]
    fn the_preview_names_the_eras_that_survive() {
        let rendered = render_mark(&serde_json::json!({
            "observation_id": 203,
            "committed": false,
            "restating_eras": 17_454,
            "total_eras": 17_455,
            "observed_at_ms": 1_786_529_249_396i64
        }));

        assert!(
            rendered.contains("17454 of 17455 eras"),
            "both counts must appear so the difference is visible: {rendered}"
        );
        assert!(
            rendered.contains("1 era carries a different value"),
            "the surviving era must be named, singular: {rendered}"
        );
        assert!(
            rendered.contains("preview only"),
            "an uncommitted mark must say so: {rendered}"
        );
        assert!(
            !rendered.contains("marked."),
            "a preview must not claim it marked anything: {rendered}"
        );
    }

    /// A poll with nothing to keep says nothing about survivors.
    ///
    /// CONTROL for the test above: without this, a renderer that always prints
    /// the survivor line would pass, and an operator marking a pure artifact
    /// would be told an era survives when none does.
    #[test]
    fn a_pure_artifact_poll_claims_no_survivors() {
        let rendered = render_mark(&serde_json::json!({
            "observation_id": 7,
            "committed": true,
            "restating_eras": 40,
            "total_eras": 40,
            "observed_at_ms": 1_786_529_249_396i64
        }));

        assert!(
            !rendered.contains("survive"),
            "no era survives a poll that is entirely restatement: {rendered}"
        );
        assert!(
            rendered.contains("marked."),
            "a committed mark must say it wrote: {rendered}"
        );
    }
}

#[cfg(test)]
mod retraction_render_tests {
    use super::*;

    /// An unmarked poll is told so, not congratulated.
    ///
    /// A retraction against a poll carrying no mark is a successful call that
    /// changes nothing. Rendering it as done would leave an operator believing
    /// they had fixed something — the same shape as a preview that reads like a
    /// commit.
    #[test]
    fn nothing_to_retract_says_so() {
        let rendered = render_retraction(&serde_json::json!({
            "observation_id": 7, "committed": false, "had_live_mark": false
        }));
        assert!(
            rendered.contains("no live mark") && rendered.contains("Nothing to retract"),
            "an unmarked poll must be named as such: {rendered}"
        );
        assert!(
            !rendered.contains("preview"),
            "there is nothing to preview when there is nothing to withdraw: {rendered}"
        );
    }

    /// A live mark previews, and a committed retraction says what changed.
    ///
    /// CONTROL for the test above: without this, a renderer that always
    /// reported "nothing to retract" would pass.
    #[test]
    fn a_live_mark_previews_then_commits() {
        let preview = render_retraction(&serde_json::json!({
            "observation_id": 203, "committed": false, "had_live_mark": true
        }));
        assert!(
            preview.contains("preview only"),
            "a live mark must preview before withdrawing: {preview}"
        );

        let done = render_retraction(&serde_json::json!({
            "observation_id": 203, "committed": true, "had_live_mark": true
        }));
        assert!(
            done.contains("withdrawn") && done.contains("stay on the record"),
            "a committed retraction must say what changed AND that the mark \
             survives, since the log is what an operator reads next: {done}"
        );
    }
}

/// Tests for [`render_last_changed`].
///
/// AT THE END OF THE FILE, deliberately. `every_plural_goes_through_count`
/// splits this file at the first `#[cfg(test)]` and scans everything before it
/// as production. A test module placed mid-file moves that split point and
/// silently shrinks what the fence checks — which is exactly what happened
/// when these tests were first written above the status renderers. The fence
/// now asserts a line floor, and this module stays down here.
#[cfg(test)]
mod last_changed_tests {
    use super::*;

    fn response(last_changed: Option<i64>, newest_era: i64) -> serde_json::Value {
        let mut v = serde_json::json!({
            "eras": [
                {"boundary_at_ms": newest_era - 1000, "boundary_kind": "observed"},
                {"boundary_at_ms": newest_era, "boundary_kind": "observed"}
            ]
        });
        if let Some(ms) = last_changed {
            v["last_changed_at_ms"] = serde_json::json!(ms);
        }
        v
    }

    /// The ordinary case: the newest era IS the genuine change.
    #[test]
    fn agreement_still_prints_the_instant() {
        let out = render_last_changed(&response(Some(2_000_000), 2_000_000));
        assert!(
            out.contains("last genuine change"),
            "silence on agreement would leave the line's absence ambiguous \
             between 'they agree' and 'this build does not print it': {out}"
        );
        assert!(
            !out.contains("restated"),
            "and must not claim a restatement that did not happen: {out}"
        );
    }

    /// The case the field exists for: an artifact poll restated the value, so
    /// the newest era is NOT when the price moved.
    #[test]
    fn a_restating_newest_era_is_called_out() {
        let out = render_last_changed(&response(Some(1_000_000), 2_000_000));
        assert!(
            out.contains("restated a value already in force"),
            "when the two differ the operator must be told WHY, or the line \
             reads as a contradiction of the eras printed above it: {out}"
        );
        assert!(out.contains(&format_instant(1_000_000)), "{out}");
        assert!(out.contains(&format_instant(2_000_000)), "{out}");
    }

    /// An older daemon, or a store read that failed: render nothing.
    ///
    /// A wrong instant here is an assertion about when a price last moved,
    /// which is the kind of claim a caller acts on.
    #[test]
    fn an_absent_field_renders_nothing() {
        assert_eq!(render_last_changed(&response(None, 2_000_000)), "");
    }
}

/// Tests for [`render_history`], the whole block rather than its parts.
///
/// AT THE END OF THE FILE: `every_plural_goes_through_count` splits this file
/// at the first `#[cfg(test)]`, and a module placed mid-file silently shrinks
/// what that fence scans. It happened once already.
#[cfg(test)]
mod render_history_tests {
    use super::*;

    /// The whole reason `print_history` became `render_history`.
    ///
    /// Every field this renderer gained was testable in isolation while the
    /// CALL that emits it was not, because a function that prints can only be
    /// driven by capturing stdout. Three served fields reached the wire and
    /// were rendered nowhere before this was fixed, and each was a separate
    /// edit no test could reach.
    ///
    /// Now the block is a value, so the composed output is assertable and a
    /// dropped section fails by name.
    #[test]
    fn the_block_carries_every_section_it_is_composed_of() {
        let response = serde_json::json!({
            "provider_id": "zai",
            "model_id": "glm-x",
            "fact_key": "rate.input",
            "last_changed_at_ms": 1_000_000,
            "eras": [{
                "boundary_at_ms": 2_000_000,
                "boundary_kind": "observed",
                "value": {"state": "priced", "units": 75_000_000},
                "window_from_ms": 1_900_000
            }]
        });

        let out = render_history(&response);

        assert!(out.contains("zai/glm-x"), "the identity line: {out}");
        assert!(out.contains("rate.input"), "the fact key: {out}");
        assert!(out.contains("observed"), "the era row: {out}");
        assert!(out.contains("changed between"), "the era window: {out}");
        assert!(
            out.contains("last genuine change"),
            "the derived instant, which was served for a day and printed \
             nowhere: {out}"
        );
    }

    /// An inherited rate explains itself instead of denying the fact exists.
    ///
    /// The control is the arm below: the same empty-era shape WITHOUT an
    /// origin must still say something useful, or this test passes against a
    /// build that prints the inheritance note unconditionally.
    #[test]
    fn an_empty_history_with_an_origin_names_where_to_look() {
        let response = serde_json::json!({
            "provider_id": "ollama-cloud",
            "model_id": "glm-x",
            "fact_key": "rate.input",
            "eras": [],
            "inherited_from": {"provider_id": "zai", "family": "glm"}
        });

        let out = render_history(&response);
        assert!(
            out.contains("served from zai's card"),
            "the operator must learn why there are no eras: {out}"
        );
        assert!(
            out.contains("--provider zai"),
            "and be handed the command that finds the real history: {out}"
        );
        assert!(
            !out.contains("check the fact key"),
            "and must NOT be sent to hunt a typo in a key catalog.get just \
             answered: {out}"
        );
    }

    /// An alias id points at the TARGET's model id, not the alias id: the
    /// history lives on a row with a different model id, and a hint reusing
    /// the requested id would send the operator to a row that does not exist.
    #[test]
    fn an_alias_history_points_at_the_target_row() {
        let response = serde_json::json!({
            "provider_id": "google",
            "model_id": "antigravity-gemini-3.8-flash",
            "fact_key": "rate.input",
            "eras": [],
            "inherited_from": {
                "provider_id": "google",
                "model_id": "gemini-3.8-flash",
                "family": "gemini-flash",
                "basis": "alias"
            }
        });

        let out = render_history(&response);
        assert!(
            out.contains(
                "ck models history --provider google --model gemini-3.8-flash --fact rate.input"
            ),
            "the hint must name the target row: {out}"
        );
        assert!(
            out.contains("curated alias of google/gemini-3.8-flash"),
            "{out}"
        );
        assert!(
            !out.contains("same weights"),
            "an alias is not open-weight inheritance: {out}"
        );
    }

    /// Control: an empty history with no origin keeps the older message.
    #[test]
    fn an_empty_history_without_an_origin_still_points_at_the_key() {
        let response = serde_json::json!({
            "provider_id": "anthropic",
            "model_id": "claude-x",
            "fact_key": "rate.reasoning",
            "eras": []
        });

        let out = render_history(&response);
        assert!(
            out.contains("check the fact key"),
            "control: without an inheritance origin the key really is the \
             remaining cause: {out}"
        );
        assert!(
            !out.contains("served from"),
            "and nothing may claim an inheritance that did not happen: {out}"
        );
    }
}

#[cfg(test)]
mod curated_render_tests {
    use super::catalog_render::{render_catalog_models, render_quality_scores};
    #[test]
    fn quality_scores_render_exact_decimals_and_disclosure_once() {
        let response: serde_json::Value = serde_json::from_str(
            r#"{
            "models":{"reseller/m":{"quality.elo":1284,"quality.eq":1599.8}},
            "quality_scores":{"graded_by":"operator","graded_at_ms":123}
        }"#,
        )
        .unwrap();
        for bulk in [false, true] {
            let mut response = response.clone();
            if bulk {
                response["models"]["reseller/n"] = serde_json::json!({"quality.elo":1000});
            }
            let text = render_catalog_models(&response, response["models"].as_object().unwrap());
            assert!(text.contains("quality.elo"));
            assert!(text.contains("1284"));
            assert!(text.contains("quality.eq"));
            assert!(text.contains("1599.8"));
            assert_eq!(
                text.matches("quality scores: graded by operator").count(),
                1
            );
        }
        let mut empty = response;
        empty.as_object_mut().unwrap().remove("quality_scores");
        assert!(render_quality_scores(&empty).is_empty());
    }

    use super::*;

    #[test]
    fn composed_catalog_text_discloses_curated_login_restrictions_and_source() {
        let response = serde_json::json!({
            "models": {"meta/muse-wonder-full-1.0": {"limit.context":1048576}},
            "curated": [{"model":"meta/muse-wonder-full-1.0", "auth_methods":["oauth"],
                "source_ref":"Authenticated probes; https://models.dev/models.json", "review_by_ms":1797033600000i64}]
        });
        for bulk in [false, true] {
            let mut response = response.clone();
            if bulk {
                response["models"]["meta/other"] = serde_json::json!({"limit.context":100});
            }
            let text = render_catalog_models(&response, response["models"].as_object().unwrap());
            assert_eq!(
                text.matches("curated: meta/muse-wonder-full-1.0 (not stored upstream)")
                    .count(),
                1
            );
            assert!(text.contains("allowed login methods: oauth (all others refused)"));
            assert!(text.contains("source: Authenticated probes; https://models.dev/models.json"));
            assert!(text.contains("review by: 1797033600000"));
        }
    }

    #[test]
    fn composed_catalog_text_discloses_an_alias_and_its_source() {
        let response = serde_json::json!({
            "models": {"google/antigravity-gemini-4-argon": {"limit.context":1048576}},
            "aliased": [{"model":"google/antigravity-gemini-4-argon",
                "target_provider_id":"google", "target_model_id":"gemini-4-argon",
                "source_ref":"antigravity-auth@48919aa7 model-registry.ts"}]
        });
        for bulk in [false, true] {
            let mut response = response.clone();
            if bulk {
                response["models"]["google/other"] = serde_json::json!({"limit.context":100});
            }
            let text = render_catalog_models(&response, response["models"].as_object().unwrap());
            assert_eq!(
                text.matches(
                    "aliased: google/antigravity-gemini-4-argon serves google/gemini-4-argon (prices borrowed)"
                )
                .count(),
                1,
                "{text}"
            );
            assert!(text.contains("source: antigravity-auth@48919aa7 model-registry.ts"));
        }
        // Control: a read with no alias prints no alias line.
        let plain = serde_json::json!({"models": {"google/gemini-4-argon": {"limit.context":1}}});
        assert!(
            !render_catalog_models(&plain, plain["models"].as_object().unwrap())
                .contains("aliased:")
        );
    }

    #[test]
    fn composed_catalog_text_discloses_a_fact_override_and_its_source() {
        let response = serde_json::json!({
            "models": {"google/antigravity-gemini-4-argon": {"limit.output":65536}},
            "fact_overrides": [{"model":"google/antigravity-gemini-4-argon",
                "provider_id":"google", "model_id":"gemini-4-argon",
                "fact_key":"limit.output", "value":65536, "replaces":32768,
                "reason":"models.dev records the non-streaming cap",
                "source_ref":"https://ai.google.dev/gemini-api/docs/models/gemini-4-argon",
                "quote":"q", "established_by":"fusiform",
                "established_at_ms":1792972800000i64, "review_by_ms":1798156800000i64}]
        });
        for bulk in [false, true] {
            let mut response = response.clone();
            if bulk {
                response["models"]["google/other"] = serde_json::json!({"limit.output":100});
            }
            let text = render_catalog_models(&response, response["models"].as_object().unwrap());
            assert_eq!(
                text.matches(
                    "overridden: google/antigravity-gemini-4-argon limit.output = 65536 \
                     (upstream publishes 32768; not stored upstream)"
                )
                .count(),
                1,
                "{text}"
            );
            assert!(
                text.contains("declared for: google/gemini-4-argon"),
                "{text}"
            );
            assert!(text.contains("reason: models.dev records the non-streaming cap"));
            assert!(text
                .contains("source: https://ai.google.dev/gemini-api/docs/models/gemini-4-argon"));
            assert!(text.contains("established by fusiform on "));
        }
        // Control: a read with no override prints no override line.
        let plain = serde_json::json!({"models": {"google/gemini-4-argon": {"limit.output":1}}});
        assert!(
            !render_catalog_models(&plain, plain["models"].as_object().unwrap())
                .contains("overridden:")
        );
    }

    #[test]
    fn an_addition_override_says_upstream_publishes_no_value() {
        let response = serde_json::json!({
            "models": {"anthropic/claude-opus-5-5": {"capability.server_side_fallback":true}},
            "fact_overrides": [{"model":"anthropic/claude-opus-5-5",
                "provider_id":"anthropic", "model_id":"claude-opus-5-5",
                "fact_key":"capability.server_side_fallback", "value":true, "replaces":null,
                "reason":"r", "source_ref":"s", "quote":"q", "established_by":"fusiform",
                "established_at_ms":1792972800000i64, "review_by_ms":1798156800000i64}]
        });
        let text = render_catalog_models(&response, response["models"].as_object().unwrap());
        assert!(
            text.contains(
                "overridden: anthropic/claude-opus-5-5 capability.server_side_fallback = true \
                 (upstream publishes no value; not stored upstream)"
            ),
            "{text}"
        );
        assert!(!text.contains("publishes null"), "{text}");
    }

    #[test]
    fn composed_curated_history_text_does_not_suggest_checking_the_fact_key() {
        let response = serde_json::json!({"provider_id":"meta", "model_id":"muse-wonder-full-1.0", "fact_key":"limit.context", "eras":[],
            "curated":{"source_ref":"Authenticated probes"}});
        let text = render_history(&response);
        assert!(text.contains("curated at read time, not stored upstream"));
        assert!(text.contains("source: Authenticated probes"));
        assert!(!text.contains("check the fact key"));
    }
}

#[cfg(test)]
mod paging_tests {
    use super::*;
    use serde_json::{json, Value};
    use std::collections::VecDeque;

    async fn read_pages<F, Fut>(arguments: Value, mut fetch: F) -> Result<Value, String>
    where
        F: FnMut(Value) -> Fut,
        Fut: std::future::Future<Output = Result<Value, CallFailure>>,
    {
        let merged = read_catalog_pages(arguments, |arguments| {
            let reply = fetch(arguments);
            async move { reply.await.map(|page| serde_json::to_vec(&page).unwrap()) }
        })
        .await?;
        Ok(serde_json::to_value(merged).unwrap())
    }

    #[tokio::test]
    async fn paging_loop_deduplicates_overrides_in_first_seen_order() {
        let first = json!({"key":"p/m","fact":"limit.context","published":1,"local":2,"set_at_ms":1000,"reason":"first"});
        let mut distinct = first.clone();
        distinct["local"] = 3.into();
        let mut pages = VecDeque::from([page(3, "p", Some("next")), page(3, "q", None)]);
        pages[0]["overrides"] = json!([first, first]);
        pages[1]["overrides"] = json!([first, distinct, distinct]);
        let merged = read_pages(json!({"paged":true}), |_| {
            std::future::ready(Ok(pages.pop_front().unwrap()))
        })
        .await
        .unwrap();
        assert_eq!(merged["overrides"], json!([first, distinct]));
    }

    fn page(version: i64, provider: &str, next: Option<&str>) -> Value {
        let mut page = json!({
            "source":"models.dev", "catalog_version":version, "resolved_at_ms":1000,
            "models":{format!("{provider}/m"):{"limit.context":100}},
            "curated":[{"model":format!("{provider}/m"),"auth_methods":["oauth"],"source_ref":"synthetic","review_by_ms":2000}]
        });
        if let Some(next) = next {
            page["next_page_token"] = next.into();
        }
        page
    }

    #[test]
    fn whole_catalog_requests_page_but_provider_reads_do_not() {
        for flags in [
            vec!["ck-models", "get"],
            vec!["ck-models", "get", "--at", "1000", "--rates"],
        ] {
            let args = parse_args(flags.into_iter().map(OsString::from)).unwrap();
            let (_, request) = request_for(&args).unwrap();
            assert_eq!(request["paged"], true);
            assert!(request.get("page_token").is_none());
        }
        let args = parse_args(
            ["ck-models", "get", "--provider", "openai"]
                .into_iter()
                .map(OsString::from),
        )
        .unwrap();
        let (_, request) = request_for(&args).unwrap();
        assert!(request.get("paged").is_none());
    }

    #[tokio::test]
    async fn paging_loop_merges_and_restarts_on_version_change() {
        let mut pages = VecDeque::from([
            Ok(page(1, "discard", Some("old"))),
            Ok(page(2, "also-discard", None)),
            Ok(page(2, "a", Some("new"))),
            Ok(page(2, "b", None)),
        ]);
        let mut requests = Vec::new();
        let result = read_pages(json!({"paged":true,"fact_prefixes":["limit."]}), |args| {
            requests.push(args);
            std::future::ready(pages.pop_front().expect("unexpected extra request"))
        })
        .await
        .unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[0].get("page_token").is_none());
        assert_eq!(requests[1]["page_token"], "old");
        assert!(requests[2].get("page_token").is_none());
        assert_eq!(requests[3]["page_token"], "new");
        assert!(requests
            .iter()
            .all(|r| r["fact_prefixes"] == json!(["limit."])));
        assert_eq!(result["catalog_version"], 2);
        assert_eq!(
            result["models"],
            json!({"a/m":{"limit.context":100},"b/m":{"limit.context":100}})
        );
        assert_eq!(result["curated"].as_array().unwrap().len(), 2);
        assert!(result.get("next_page_token").is_none());
    }

    #[tokio::test]
    async fn paging_loop_does_not_merge_pages_from_different_trust_periods() {
        let old_id = "a".repeat(32);
        let new_id = "b".repeat(32);
        let mut first = page(2, "discard", Some("old"));
        first["trust_id"] = old_id.into();
        let mut second = page(2, "also-discard", None);
        second["trust_id"] = new_id.clone().into();
        let mut restarted = page(2, "fresh", None);
        restarted["trust_id"] = new_id.clone().into();
        let mut pages = VecDeque::from([Ok(first), Ok(second), Ok(restarted)]);
        let result = read_pages(json!({"paged": true}), |_| {
            std::future::ready(pages.pop_front().expect("unexpected extra request"))
        })
        .await
        .unwrap();
        assert_eq!(result["models"], json!({"fresh/m":{"limit.context":100}}));
        assert_eq!(result["trust_id"], new_id);
    }

    #[tokio::test]
    async fn paging_loop_keeps_newest_quality_attribution() {
        let mut first = page(2, "a", Some("next"));
        first["quality_scores"] = json!({"graded_by":"new","graded_at_ms":2000});
        let mut second = page(2, "b", None);
        second["quality_scores"] = json!({"graded_by":"old","graded_at_ms":1000});
        let mut pages = VecDeque::from([Ok(first), Ok(second)]);
        let result = read_pages(json!({"paged":true}), |_| {
            std::future::ready(pages.pop_front().unwrap())
        })
        .await
        .unwrap();
        assert_eq!(
            result["quality_scores"],
            json!({"graded_by":"new","graded_at_ms":2000}),
            "quality attribution must describe the newest judgment across pages"
        );
    }

    #[tokio::test]
    async fn paging_loop_keeps_disclosures_from_later_pages() {
        // Disclosures are scoped to the providers on each page, so a later page
        // carries entries the first one does not. Losing them would print a
        // corrected or linked row without saying why.
        let mut second = page(2, "b", None);
        second["quality_scores"] = json!({"graded_by":"operator","graded_at_ms":123});
        second["login_methods"] = json!([{
            "model":"b/m", "auth_methods":["apikey"], "source_ref":"s", "review_by_ms":2000
        }]);
        second["models"]["b/m"]["quality.elo"] = json!(1284);
        second["speed_twins"] = json!([{
            "model":"b/m", "twin":"b/m-fast", "mode":"fast", "label":"Highspeed",
            "source_ref":"s", "review_by_ms":2000
        }]);
        second["canonical_links"] = json!([{
            "model":"b/m", "canonical_id":"lab/m", "source_ref":"s", "quote":"q",
            "lab_source_ref":"l", "lab_quote":"lq", "review_by_ms":2000
        }]);
        second["wire_corrections"] = json!([{
            "provider":"b", "model":"m", "field":"wire.api", "withheld":false,
            "source_ref":{"repo":"r","commit":"c","file":"f"},
            "established_by":"e", "established_at_ms":1000, "review_by_ms":2000
        }]);
        second["fact_overrides"] = json!([{
            "model":"b/m", "provider_id":"b", "model_id":"m", "fact_key":"limit.output",
            "value":200, "replaces":100, "reason":"r", "source_ref":"s", "quote":"q",
            "established_by":"e", "established_at_ms":1000, "review_by_ms":2000
        }]);
        let mut pages = VecDeque::from([Ok(page(2, "a", Some("next"))), Ok(second)]);
        let result = read_pages(json!({"paged":true}), |_| {
            std::future::ready(pages.pop_front().unwrap())
        })
        .await
        .unwrap();
        assert_eq!(result["canonical_links"][0]["model"], "b/m");
        assert_eq!(result["speed_twins"][0]["twin"], "b/m-fast");
        assert_eq!(
            result["quality_scores"],
            json!({"graded_by":"operator","graded_at_ms":123})
        );
        assert_eq!(result["models"]["b/m"]["quality.elo"], 1284);
        assert_eq!(result["wire_corrections"][0]["provider"], "b");
        assert_eq!(result["fact_overrides"][0]["model"], "b/m");
        assert_eq!(result["login_methods"][0]["model"], "b/m");
        assert_eq!(
            result["login_methods"][0]["auth_methods"],
            json!(["apikey"])
        );
        assert_eq!(result["curated"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn paging_loop_restarts_snapshot_refusals_and_bounds_restarts() {
        let mut pages = VecDeque::from([
            Ok(page(1, "discard", Some("old"))),
            Err(CallFailure::SnapshotChanged),
            Ok(page(2, "a", None)),
        ]);
        let result = read_pages(json!({"paged":true}), |_| {
            std::future::ready(pages.pop_front().unwrap())
        })
        .await
        .unwrap();
        assert_eq!(result["models"], json!({"a/m":{"limit.context":100}}));
        let mut calls = 0;
        let error = read_pages(json!({"paged":true}), |_| {
            calls += 1;
            std::future::ready(Err(CallFailure::SnapshotChanged))
        })
        .await
        .unwrap_err();
        assert_eq!(calls, 4);
        assert!(error.contains("after 3 restarts"));
        let mut calls = 0;
        let error = read_pages(json!({"paged":true}), |_| {
            calls += 1;
            std::future::ready(Ok(page(calls, "a", Some("next"))))
        })
        .await
        .unwrap_err();
        assert_eq!(calls, 8);
        assert!(error.contains("after 3 restarts"));
    }

    #[test]
    fn only_snapshot_module_refusals_trigger_a_restart() {
        let message = "catalog changed since the first page; restart from page one";
        for (code, text, restart) in [
            (fusiform_protocol::CODE_CATALOG_CHANGED, message, true),
            // The code decides, never the text: reworded, it still restarts.
            (fusiform_protocol::CODE_CATALOG_CHANGED, "reworded", true),
            // And the same text under another code does not.
            (fusiform_protocol::CODE_REFUSED, message, false),
            (fusiform_protocol::CODE_BAD_REQUEST, message, false),
        ] {
            let body: subc_protocol::ErrorBody =
                serde_json::from_value(json!({"code":code,"message":text})).unwrap();
            let error = classify_call_error("catalog.get", subc_client_rs::CallError::Module(body));
            assert_eq!(matches!(error, CallFailure::SnapshotChanged), restart);
        }
    }
}

#[cfg(test)]
mod unknown_model_refusal_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn module_refusal_text_passes_through_and_codes_still_drive_lookup() {
        // `choose_model_id` and `run` decide whether to try a shorter model id
        // from CallFailure::NoCoverage (the refusal code), never the message.
        for model_id in ["claude-sonnet-5.6", "anthropic/claude-sonnet-5.6"] {
            let message = format!(
                "Model Catalog doesn't know model \"{model_id}\" under provider \"anthropic\". Did you mean \"anthropic/claude-sonnet-5-6\"?"
            );
            let body: subc_protocol::ErrorBody = serde_json::from_value(
                json!({"code": fusiform_protocol::CODE_NO_COVERAGE, "message": message}),
            )
            .unwrap();
            let failure =
                classify_call_error("catalog.get", subc_client_rs::CallError::Module(body));
            assert!(matches!(failure, CallFailure::NoCoverage(_)));
            let printed = failure.to_string();
            assert!(printed.contains(&message), "{printed}");
            assert!(printed.contains("anthropic/claude-sonnet-5-6"), "{printed}");
        }

        let message =
            "Model Catalog doesn't know model \"anthropic/claude-sonnet-5.6\". Did you mean \"anthropic/claude-sonnet-5-6\"?";
        for (code, tool) in [
            (fusiform_protocol::CODE_BAD_REQUEST, "quality.grade"),
            ("provider_removed", "catalog.own_save"),
        ] {
            let body: subc_protocol::ErrorBody =
                serde_json::from_value(json!({"code":code,"message":message})).unwrap();
            let failure = classify_call_error(tool, subc_client_rs::CallError::Module(body));
            assert!(matches!(failure, CallFailure::Other(_)));
            assert!(failure.to_string().contains(message));
        }
    }
}

#[cfg(test)]
mod served_history_tests {
    use super::*;

    fn request(flags: &[&str]) -> Result<(&'static str, serde_json::Value), String> {
        let mut argv = vec![
            "ck-models",
            "history",
            "--provider",
            "openai",
            "--model",
            "gpt-realtime-2.1",
        ];
        argv.extend_from_slice(flags);
        request_for(&parse_args(argv.into_iter().map(OsString::from))?)
    }

    #[test]
    fn history_served_and_prefix_flags_cross_the_wire() {
        let (_, body) = request(&["--fact", "rate.cached_input_audio", "--served"]).unwrap();
        assert_eq!(body["served"], true);
        assert_eq!(body["fact_key"], "rate.cached_input_audio");
        assert!(body.get("fact_prefix").is_none());
        let (_, body) = request(&["--fact-prefix", "rate."]).unwrap();
        assert_eq!(body["fact_prefix"], "rate.");
        assert!(body.get("fact_key").is_none() && body.get("served").is_none());
        assert!(request(&[]).unwrap_err().contains("exactly one"));
        assert!(request(&["--fact", "rate.input", "--fact-prefix", "rate."])
            .unwrap_err()
            .contains("exactly one"));
    }

    #[test]
    fn history_renders_served_states_sources_and_key_lists() {
        let response = serde_json::json!({"provider_id":"openai", "model_id":"gpt-realtime-2.1", "fact_key":"rate.cached_input_audio", "eras":[], "served":[
            {"from_ms":1000, "until_ms":2000, "state":"absent"},
            {"from_ms":2000, "until_ms":3000, "state":"value", "source":"override", "value":{"units":7}, "override":{"source_ref":"quoted source", "replaces":null}},
            {"from_ms":3000, "until_ms":4000, "state":"refused", "reason":"correction", "correction":{"affected_from_ms":3000, "affected_until_ms":3999, "reason":"wrong scale"}},
            {"from_ms":4000, "until_ms":null, "state":"refused", "reason":"no_coverage"}
        ]});
        let text = render_history(&response);
        for expected in [
            "absent",
            "value (override)",
            "quoted source",
            "replaces: null",
            "refused correction",
            "wrong scale",
            "no_coverage",
            "still in force",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(!text.contains("check the fact key"));
        let listed = render_history(
            &serde_json::json!({"provider_id":"openai", "model_id":"gpt-realtime-2.1", "fact_prefix":"rate.", "fact_keys":["rate.input", "rate.output"]}),
        );
        assert!(
            listed.contains("rate.\n") && listed.contains("  rate.input\n  rate.output\n"),
            "{listed}"
        );
        let alias = render_history(
            &serde_json::json!({"provider_id":"google", "model_id":"alias", "served":[], "inherited_from":{"provider_id":"google", "model_id":"target", "mapping":"current"}}),
        );
        assert!(alias.contains("current alias mapping: google/target (not dated)"));
    }
}
