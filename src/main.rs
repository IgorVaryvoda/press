//! Press — audit and convert a folder of images locally.
//!
//! The browser tools on imageguide.dev post files to a worker to convert them. This
//! does the same work locally, so auditing and conversion send nothing away and the
//! folder size is bounded by the disk rather than by a tab. Files move over the
//! network only when the user explicitly uses optional Sirv or Studio actions.

mod assets;
mod audit;
mod avif;
mod compare;
mod convert;
mod crash;
mod handoff;
mod job;
mod jxl;
mod local_ai;
mod manifest;
mod menus;
mod output;
mod raw;
mod recipe;
pub mod requirements;
mod saved_plan;
mod scan;
mod settings;
mod sirv;
mod studio;
mod studio_ledger;
mod supplier;
mod thumbs;
#[cfg(feature = "updater")]
mod update;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use convert::{Format, MaxEdge, Quality};
use gpui_kit::component::{ActiveTheme, Root};
use gpui_kit::platform::application;
use gpui_kit::{
    App, Bounds, Window, WindowBounds, WindowHandle, WindowOptions, prelude::*, px, size,
};
use scan::{Entry, format_bytes};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Write `text` to `out`. `Ok(false)` means the reader closed the pipe.
fn write_text(out: &mut impl std::io::Write, text: &str) -> std::io::Result<bool> {
    match out.write_all(text.as_bytes()) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(error) => Err(error),
    }
}

/// Every line the CLI writes goes through here.
///
/// `press audit big-folder | head` closes the pipe while Press is still writing, and
/// `println!` panics on that. The panic hook then files a crash report and the next
/// launch offers to send it, over a shell pipeline that worked. A reader that left is
/// the end of the run, not a crash, so it exits 0 and the hook stays installed for
/// everything that really is one.
fn print_text(text: &str) {
    print_text_with_code(text, 0)
}

/// The same guard for a command whose exit code is its result. `press audit |
/// head` has nothing to lose by exiting 0, but a saved-plan run that wrote half
/// its files must not report a clean run because the reader left: the code the
/// run earned survives the closed pipe.
fn print_text_with_code(text: &str, code: i32) {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    match write_text(&mut out, text) {
        Ok(true) => {}
        Ok(false) => std::process::exit(code),
        Err(error) => {
            eprintln!("press: could not write to stdout: {error}");
            std::process::exit(1);
        }
    }
}

/// `println!` for the CLI, through the guard above.
macro_rules! outln {
    ($($argument:tt)*) => {
        crate::print_text(&format!("{}\n", format_args!($($argument)*)))
    };
}

mod remote_cli;

/// The smallest compositor window that supports every production view.
const WINDOW_MIN_WIDTH: f32 = 760.;
const WINDOW_MIN_HEIGHT: f32 = 560.;
const WINDOW_DEFAULT_WIDTH: f32 = 900.;
const WINDOW_DEFAULT_HEIGHT: f32 = 640.;

/// Each command once: its name, its usage lines and its one-line summary. The
/// global help and `press <command> --help` both read this table, so the two
/// cannot describe a command differently.
const COMMANDS: &[(Command, &str, &str, &str)] = &[
    (
        Command::Audit,
        "audit",
        "  press audit <PATH> [--json]\n",
        "Read image headers without opening a window or writing files",
    ),
    (
        Command::Convert,
        "convert",
        "  press convert <PATH> [OPTIONS]\n",
        "Re-encode a file or folder into optimized/ without a window",
    ),
    (
        Command::Compare,
        "compare",
        "  press compare <FILE> [--out <PNG>] [OPTIONS]\n",
        "Encode one file in memory; report its size and pixel difference",
    ),
    (
        Command::Ai,
        "ai",
        "  press ai <remove-background|upscale> <FILE> [--allow-download] [OPTIONS]\n",
        "Remove a background or upscale 4x with the local AI engine",
    ),
    (
        Command::Sirv,
        "sirv",
        "  press sirv <status|push|pull> <FOLDER> [--remote <DIR>] [OPTIONS]\n",
        "Compare a folder with Sirv by name and size; push or pull the difference",
    ),
    (
        Command::Restore,
        "restore",
        "  press restore <PATH> [--json]\n",
        "Put back the originals a --replace run moved aside",
    ),
    (
        Command::Plan,
        "plan",
        "  press plan --root <PATH> --output <DIR> --plan <FILE> [OPTIONS]\n",
        "Save a portable conversion plan without writing images",
    ),
    (
        Command::Execute,
        "execute",
        "  press execute <FILE> --root <PATH> --output <DIR>\n\
         \x20     (--continue-unstarted|--retry-failed|--cancel|--reinstate-cancelled)\n",
        "Run a saved plan against explicitly rebound roots",
    ),
    (
        Command::Reconcile,
        "reconcile",
        "  press reconcile <FILE> --root <PATH> --output <DIR>\n",
        "Repair a saved plan receipt from installed outputs",
    ),
    (
        Command::Job,
        "job",
        "  press job list [--json]\n\
         \x20 press job show <ID> [--json]\n",
        "List saved product-set jobs, or show one job's products and views",
    ),
    (
        Command::Handoff,
        "handoff",
        "  press handoff <FILE>\n",
        "Validate an ImageGuide report into a pending local task",
    ),
    (
        Command::Check,
        "check",
        "  press check <FILE_OR_FOLDER> --requirements-file <FILE> [--json]\n",
        "Inspect actual output bytes against a local requirements snapshot",
    ),
    (
        Command::Supplier,
        "supplier",
        "  press supplier <PATH> <verb> [OPTIONS]\n",
        "Prepare, submit and reconcile product images as a supplier",
    ),
    (
        Command::Studio,
        "studio",
        "  press studio <credits|run|alt-text> [OPTIONS]\n\
         \x20 press studio <quote|accept|status|cancel|reconcile|retrieve> --fake <FILE>\n",
        "Run a Sirv Studio tool on one image, or rehearse a hosted operation",
    ),
    (
        Command::Skill,
        "skill",
        "  press skill [TOPIC]\n",
        "Print the bundled Agent Skill to stdout",
    ),
    (
        Command::Update,
        "update",
        "  press update\n",
        "Install the latest signed Press release",
    ),
    (Command::Help, "help", "", "Print this help"),
    (Command::Version, "version", "", "Print the version"),
];

const JSON_COMMANDS: &[Command] = &[
    Command::Audit,
    Command::Convert,
    Command::Compare,
    Command::Ai,
    Command::Sirv,
    Command::Restore,
    Command::Version,
    Command::Handoff,
    Command::Check,
    Command::Supplier,
    Command::Studio,
    Command::Plan,
    Command::Execute,
    Command::Reconcile,
    Command::Job,
];
const RECIPE_COMMANDS: &[Command] = &[Command::Convert, Command::Compare, Command::Plan];
const PLAN_COMMANDS: &[Command] = &[
    Command::Check,
    Command::Plan,
    Command::Execute,
    Command::Reconcile,
];

/// Each option once, with the commands that accept it. The global help lists
/// them all; a command's own help lists only what that command would not refuse.
const OPTIONS: &[(&[Command], &str)] = &[
    (
        JSON_COMMANDS,
        "  --json                    Write one schema-versioned JSON document\n",
    ),
    (
        &[
            Command::Audit,
            Command::Convert,
            Command::Sirv,
            Command::Plan,
        ],
        "  --no-subfolders           Read the folder itself, not the folders below it\n",
    ),
    (
        RECIPE_COMMANDS,
        "  --format <webp|avif|jxl|jpeg|same>\n\
         \x20                           Output format (default: webp); same keeps each\n\
         \x20                           source's own format and name\n",
    ),
    (
        RECIPE_COMMANDS,
        "  --jpeg                    Same as --format jpeg\n",
    ),
    (
        RECIPE_COMMANDS,
        "  --quality <1..100>        Lossy quality (default: 80)\n",
    ),
    (
        RECIPE_COMMANDS,
        "  --lossless                Lossless WebP or JPEG XL\n",
    ),
    (
        RECIPE_COMMANDS,
        "  --max-edge <pixels>       Downscale the longest edge; never upscale\n",
    ),
    (
        &[Command::Convert],
        "  --replace                 Convert in place; originals move to press-originals/\n",
    ),
    (
        &[
            Command::Convert,
            Command::Ai,
            Command::Studio,
            Command::Plan,
            Command::Execute,
            Command::Reconcile,
        ],
        "  -o, --output <dir>        Write converted files here instead of optimized/\n",
    ),
    (
        &[Command::Convert],
        "  --skip-existing           Skip a source whose output already matches this\n\
         \x20                           format, quality, max edge and AVIF speed\n",
    ),
    (
        &[Command::Convert],
        "  --dry-run                 Plan and project a conversion, write nothing\n",
    ),
    (
        &[Command::Sirv],
        "  --remote <dir>            The Sirv folder to compare with, such as /photos;\n\
         \x20                           defaults to the folder's pairing in the window\n\
         \x20 --allow-upload            Let push send files to Sirv, where they are public\n\
         \x20 --replace-changed         Also replace files whose size differs: on Sirv\n\
         \x20                           for push, on this computer for pull\n",
    ),
    (
        &[Command::Studio],
        "  --allow-upload            Let studio run send the image to Sirv Studio\n",
    ),
    (
        &[Command::Ai],
        "  --allow-download          Let first use download the pinned engine and\n\
         \x20                           model (about 100 MB, checked by SHA-256)\n",
    ),
    (
        &[Command::Compare],
        "  --out <file.png>          Write the original and the converted image side\n\
         \x20                           by side, original on the left\n",
    ),
    (
        &[Command::Convert, Command::Sirv],
        "  --progress                With --json, name each file on stderr as it\n\
         \x20                           finishes: [done/total] name status\n",
    ),
    (
        &[Command::Convert],
        "  --only <file>             Convert only this file of the folder, named\n\
         \x20                           relative to it or absolute; repeatable\n",
    ),
    (
        &[Command::Plan],
        "  --plan <file>             File to create for the plan command\n",
    ),
    (
        &[Command::Execute],
        "  --continue-unstarted      Execute only unstarted saved-plan items\n\
         \x20 --retry-failed            Execute only failed saved-plan items\n\
         \x20 --cancel                  Mark unstarted saved-plan items cancelled\n\
         \x20 --reinstate-cancelled     Put cancelled saved-plan items back, write nothing\n",
    ),
    (
        &[Command::Convert, Command::Plan],
        "  --target <recipe>=<dir>   Convert once more with a saved recipe into\n\
         \x20                           its own folder; repeatable, convert or plan\n",
    ),
    (
        &[Command::Convert, Command::Plan],
        "  --job <id>                Name mapped files <SKU>_<role> and deliver the\n\
         \x20                           saved job's targets; see press job list\n",
    ),
    (
        RECIPE_COMMANDS,
        "  --avif-speed <0..10>      libaom speed for AVIF output (default: 6);\n\
         \x20                           higher is faster and slightly larger\n",
    ),
    (
        RECIPE_COMMANDS,
        "  --preset-file <path>      Resolve a saved recipe file as the base;\n\
         \x20                           explicit flags override it field by field\n",
    ),
    (
        PLAN_COMMANDS,
        "  --requirements-file <file>\n\
         \x20                           Local requirements snapshot for check, plan,\n\
         \x20                           execute or reconcile\n",
    ),
    (
        &[
            Command::Handoff,
            Command::Plan,
            Command::Execute,
            Command::Reconcile,
        ],
        "  --root <dir>              Source folder for plan, execute and reconcile;\n\
         \x20                           the folder handoff maps resources against\n",
    ),
    (
        &[Command::Handoff],
        "  --deployed <dir>          Check the mapping against files in this local\n\
         \x20                           folder: filename, format and dimensions only,\n\
         \x20                           with no live site verification\n\
         \x20                           (needs handoff --root)\n",
    ),
    (
        &[Command::Supplier],
        "  --assignment <file>       Supplier assignment snapshot (needs supplier)\n",
    ),
    (
        &[Command::Supplier, Command::Studio],
        "  --fake <file>             Rehearsal script for supplier or studio service calls\n\
         \x20                           (required by the studio rehearsal verbs)\n",
    ),
    (
        &[Command::Studio],
        "  --tool <tool>             Studio tool for run; upscale for the rehearsal\n\
         \x20 --image <file>            The image for run, quote and acceptance\n\
         \x20 --url <https://…>         The public image alt-text describes\n\
         \x20 --allow-spend             Let run or alt-text spend Studio credits\n\
         \x20 --job <id>                Hosted job id for accept/status/cancel/reconcile/retrieve\n\
         \x20 --out <file>              Local destination for a retrieved result\n\
         \x20 --payer <id>              Explicit payer for a studio quote\n\
         \x20 --prompt <text>           The prompt run sends; a rehearsal keeps its hash\n",
    ),
    (
        &[Command::Window],
        "  --grid                    Open the window in gallery view\n",
    ),
];

const EXIT_STATUS: &str = "Exit status:\n\
    \x20 0  Complete success\n\
    \x20 1  The requested operation failed or was incomplete\n\
    \x20 2  Invalid invocation or target\n\n";

const JSON_NOTE: &str = "With --json, stdout contains only JSON; diagnostics go to stderr.\n";

fn command_named(name: &str) -> Option<Command> {
    COMMANDS.iter().find(|row| row.1 == name).map(|row| row.0)
}

/// The global help with no topic; with one, only that command's usage and the
/// options it accepts, so an agent reading `press convert --help` is not handed
/// the supplier and studio flags as well.
fn help(topic: Option<Command>) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let options = |command: Option<Command>| -> String {
        OPTIONS
            .iter()
            .filter(|(commands, _)| command.is_none_or(|command| commands.contains(&command)))
            .map(|(_, text)| *text)
            .collect()
    };
    if let Some((command, name, usage, summary)) = topic
        .and_then(|topic| COMMANDS.iter().find(|row| row.0 == topic))
        .copied()
    {
        let mut text = format!("press {name} — {summary}\n\n");
        if !usage.is_empty() {
            text.push_str(&format!("Usage:\n{usage}\n"));
        }
        text.push_str("Options:\n");
        text.push_str(&options(Some(command)));
        text.push_str("  -h, --help                Print this help\n\n");
        text.push_str(EXIT_STATUS);
        if JSON_COMMANDS.contains(&command) {
            text.push_str(JSON_NOTE);
        }
        return text;
    }
    let mut text = format!(
        "Press {version} — audit and optimise images locally\n\n\
         Usage:\n  press [PATH] [OPTIONS]\n"
    );
    for (_, _, usage, _) in COMMANDS {
        text.push_str(usage);
    }
    text.push_str("\nCommands:\n");
    for (_, name, _, summary) in COMMANDS {
        text.push_str(&format!("  {name:<10} {summary}\n"));
    }
    text.push_str("\nRun press <command> --help for one command's options.\n\nOptions:\n");
    text.push_str(&options(None));
    text.push_str(
        "  -h, --help                Print this help\n\
         \x20 -V, --version             Print the version\n\n\
         Compatibility:\n\
         \x20 --webp, --avif, --jxl and PATH --convert remain supported.\n\n",
    );
    text.push_str(EXIT_STATUS);
    text.push_str(JSON_NOTE);
    text.push_str(
        "audit and convert walk subfolders unless --no-subfolders is given, and say so.\n",
    );
    text
}

const AGENT_SKILL: &str = include_str!("../.agents/skills/press-cli/SKILL.md");

/// The skill's topic pages, printed by `press skill <topic>`. The core skill names
/// them, so an agent loads a page only when its task reaches that command, and a
/// skill installed as one file still reaches every page through the binary.
const SKILL_TOPICS: &[(&str, &str)] = &[
    (
        "plans",
        include_str!("../.agents/skills/press-cli/references/plans.md"),
    ),
    (
        "check",
        include_str!("../.agents/skills/press-cli/references/check.md"),
    ),
    (
        "handoff",
        include_str!("../.agents/skills/press-cli/references/handoff.md"),
    ),
    (
        "sirv",
        include_str!("../.agents/skills/press-cli/references/sirv.md"),
    ),
    (
        "studio",
        include_str!("../.agents/skills/press-cli/references/studio.md"),
    ),
    (
        "jobs",
        include_str!("../.agents/skills/press-cli/references/jobs.md"),
    ),
];

/// A persisted size can be absent or corrupted. Keep restore policy pure so native
/// startup and tests agree about the supported window.
fn restored_window_size(width: Option<f32>, height: Option<f32>) -> (f32, f32) {
    let width = width
        .filter(|value| value.is_finite())
        .unwrap_or(WINDOW_DEFAULT_WIDTH)
        .max(WINDOW_MIN_WIDTH);
    let height = height
        .filter(|value| value.is_finite())
        .unwrap_or(WINDOW_DEFAULT_HEIGHT)
        .max(WINDOW_MIN_HEIGHT);
    (width, height)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Window,
    Audit,
    Convert,
    Compare,
    Ai,
    Sirv,
    Handoff,
    Check,
    Supplier,
    Studio,
    Restore,
    Plan,
    Execute,
    Reconcile,
    Job,
    Skill,
    Update,
    Help,
    Version,
}

/// One `convert --target`: a saved recipe id and the output namespace under
/// the run's output root. Recipes resolve against personal saves first, then
/// built-ins, and refuse by name when missing.
struct TargetSpec {
    recipe: String,
    out: PathBuf,
}

struct Args {
    /// `None` when launched with no path: the window opens on its empty state.
    root: Option<PathBuf>,
    command: Command,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    /// `None` leaves the AVIF speed to the settings file, then to the default.
    avif_speed: Option<u8>,
    grid: bool,
    json: bool,
    /// Headless scope. The window has its own remembered chip for this.
    subfolders: bool,
    replace: bool,
    /// Where `convert` writes. `None` is the default `optimized/` beside the sources.
    /// The window has its own remembered Output setting.
    output: Option<PathBuf>,
    /// Where `handoff` looks for the reported files. `None` validates the
    /// report without mapping it. Every other command refuses the flag.
    map_root: Option<PathBuf>,
    /// The second local folder `handoff --root` checks filenames, formats and
    /// dimensions against. Spelled `--deployed` on the command line, which the
    /// flag keeps for compatibility; nothing here reaches a website. Needs
    /// `--root`; anything else refuses the flag.
    local_check_root: Option<PathBuf>,
    /// Explicit source root for saved-plan creation and execution. Handoff keeps
    /// its separate mapping root because imported reports have another contract.
    plan_root: Option<PathBuf>,
    /// Saved plan path to create. Execute and reconcile take their plan as the
    /// positional root value, so this flag is creation-only.
    plan_file: Option<PathBuf>,
    /// A bounded, user-authored requirements snapshot for `check`.
    requirements_file: Option<PathBuf>,
    /// One run per target for `convert`: a saved recipe id and the output
    /// namespace under the run's output root. Empty is a plain convert.
    targets: Vec<TargetSpec>,
    /// Supplier rehearsal: the verb and optional attempt id after the folder.
    supplier_verb: Option<String>,
    supplier_attempt: Option<String>,
    /// Assignment and rehearsal script files for supplier verbs.
    supplier_assignment: Option<PathBuf>,
    supplier_fake: Option<PathBuf>,
    /// Rehearsed hosted work: the verb after `studio`, with tool, image, job,
    /// output, payer and prompt carried as flags so agents spell every
    /// authorization explicitly.
    studio_verb: Option<String>,
    studio_tool: Option<String>,
    studio_image: Option<PathBuf>,
    studio_job: Option<String>,
    studio_out: Option<PathBuf>,
    studio_payer: Option<String>,
    studio_prompt: Option<String>,
    studio_fake: Option<PathBuf>,
    /// Leave a source alone when its planned output is already current.
    skip_existing: bool,
    /// Plan and project the conversion without writing anything.
    dry_run: bool,
    /// Saved-plan lifecycle mode. Exactly one is required for execute.
    continue_unstarted: bool,
    retry_failed: bool,
    cancel: bool,
    reinstate_cancelled: bool,
    unknown: Vec<String>,
    /// A preset file resolved as the recipe base. Explicit flags override it
    /// field by field; the window never reads it implicitly.
    preset: Option<crate::recipe::Recipe>,
    /// Canonical flags that overrode the preset, for the resolved-plan line.
    preset_overrides: Vec<&'static str>,
    /// The command `--help` asks about; `None` is the global help.
    help_topic: Option<Command>,
    /// `convert --only`: the files to convert, relative to the folder or absolute
    /// inside it. Empty converts the whole folder.
    only: Vec<PathBuf>,
    /// `convert --json --progress`: one stderr line per finished file, so a caller
    /// waiting on a long run can tell slow work from a stopped process.
    progress: bool,
    /// `compare --out`: the side-by-side PNG to write. `None` reports numbers only.
    compare_out: Option<PathBuf>,
    /// `ai`: which local tool, and consent to its one-time download.
    ai_tool: Option<crate::local_ai::Tool>,
    allow_download: bool,
    /// `sirv`: the verb, the remote folder, and consent to upload or replace.
    sirv_verb: Option<remote_cli::SirvVerb>,
    sirv_remote: Option<String>,
    allow_upload: bool,
    replace_changed: bool,
    /// Live `studio` verbs: consent to spend credits, and the public image URL
    /// alt text reads.
    allow_spend: bool,
    studio_url: Option<String>,
    /// `convert --job` and `plan --job`: a saved product-set job whose
    /// products name the outputs and whose targets, when it has any, are the
    /// run's targets.
    job: Option<String>,
    /// Whether the command line set format, quality, edge, speed or a preset
    /// file. A job's recipe targets refuse them rather than ignore them.
    explicit_settings: bool,
    /// `job`: the verb (`list` or `show`) and, for `show`, the job id.
    job_verb: Option<String>,
    job_name: Option<String>,
}

fn parse_args() -> Args {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match parse_args_from(arguments.iter().cloned()) {
        Ok(args) => args,
        Err(message) => {
            // The parse stopped at the mistake, so whether JSON was asked for is
            // read again from the whole line: an agent that passed --json gets a
            // document even when the flag it got wrong came first.
            let json = arguments
                .iter()
                .take_while(|argument| *argument != "--")
                .any(|argument| argument == "--json");
            let command = arguments
                .iter()
                .find(|argument| !argument.starts_with('-'))
                .and_then(|argument| command_named(argument))
                .unwrap_or(Command::Window);
            command_error(command_name(command), message, json, 2)
        }
    }
}

/// Pop the value for `flag`, refusing to eat the next flag by accident.
/// `press convert photos --output --replace` used to create a folder named
/// `--replace`; a value starting with `-` is always that mistake, never a path.
fn next_value(
    rest: &mut impl Iterator<Item = String>,
    flag: &str,
    need: &str,
) -> Result<String, String> {
    match rest.next() {
        Some(value) if !value.is_empty() && !value.starts_with('-') => Ok(value),
        Some(got) => Err(format!("{flag} needs {need}, got {got:?}")),
        None => Err(format!("{flag} needs {need}")),
    }
}

fn parse_args_from(mut rest: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut root = None;
    let mut command = Command::Window;
    let mut format = Format::WebP;
    let mut quality = Quality::lossy(80.);
    let mut max_edge = MaxEdge::FULL;
    let mut avif_speed = None;
    let mut grid = false;
    let mut json = false;
    let mut subfolders = true;
    let mut replace = false;
    let mut output = None;
    let mut map_root = None;
    let mut local_check_root = None;
    let mut plan_root = None;
    let mut plan_file = None;
    let mut requirements_file = None;
    let mut targets = Vec::new();
    let mut supplier_verb = None;
    let mut supplier_attempt = None;
    let mut supplier_assignment = None;
    let mut supplier_fake = None;
    let mut studio_verb = None;
    let mut studio_tool = None;
    let mut studio_image = None;
    let mut studio_job = None;
    let mut studio_out = None;
    let mut studio_payer = None;
    let mut studio_prompt = None;
    let mut studio_fake = None;
    let mut skip_existing = false;
    let mut dry_run = false;
    let mut continue_unstarted = false;
    let mut retry_failed = false;
    let mut reinstate_cancelled = false;
    let mut cancel = false;
    let mut unknown = Vec::new();
    let mut conversion_option = false;
    let mut preset = None;
    let mut format_set = false;
    let mut quality_set = false;
    let mut edge_set = false;
    let mut speed_set = false;
    let mut help_topic = None;
    let mut only = Vec::new();
    let mut progress = false;
    let mut compare_out = None;
    let mut ai_verb = None;
    let mut allow_download = false;
    let mut sirv_verb = None;
    let mut sirv_remote = None;
    let mut allow_upload = false;
    let mut allow_spend = false;
    let mut studio_url = None;
    let mut replace_changed = false;
    let mut job = None;
    let mut job_verb = None;
    let mut job_name = None;

    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "audit" if root.is_none() && command == Command::Window => command = Command::Audit,
            "convert" if root.is_none() && command == Command::Window => command = Command::Convert,
            "compare" if root.is_none() && command == Command::Window => command = Command::Compare,
            "ai" if root.is_none() && command == Command::Window => command = Command::Ai,
            "sirv" if root.is_none() && command == Command::Window => command = Command::Sirv,
            "plan" if root.is_none() && command == Command::Window => command = Command::Plan,
            "execute" if root.is_none() && command == Command::Window => command = Command::Execute,
            "reconcile" if root.is_none() && command == Command::Window => {
                command = Command::Reconcile
            }
            "job" if root.is_none() && command == Command::Window => command = Command::Job,
            "restore" if root.is_none() && command == Command::Window => command = Command::Restore,
            "handoff" if root.is_none() && command == Command::Window => command = Command::Handoff,
            "check" if root.is_none() && command == Command::Window => command = Command::Check,
            "supplier" if root.is_none() && command == Command::Window => {
                command = Command::Supplier
            }
            "studio" if root.is_none() && command == Command::Window => command = Command::Studio,
            "skill" if root.is_none() && command == Command::Window => command = Command::Skill,
            "update" if root.is_none() && command == Command::Window => command = Command::Update,
            "help" if root.is_none() && command == Command::Window => command = Command::Help,
            "version" if root.is_none() && command == Command::Window => command = Command::Version,
            "--convert" => select_command(&mut command, Command::Convert, "--convert")?,
            "--audit" => select_command(&mut command, Command::Audit, "--audit")?,
            "--format" => {
                conversion_option = true;
                format_set = true;
                let value = next_value(&mut rest, "--format", "webp, avif, jxl, jpeg, or same")?;
                format = match value.as_str() {
                    "webp" => Format::WebP,
                    "avif" => Format::Avif,
                    "jxl" => Format::JpegXl,
                    "jpeg" | "jpg" => Format::Jpeg,
                    "same" => Format::Same,
                    _ => {
                        return Err(format!(
                            "--format needs webp, avif, jxl, jpeg, or same, got {value:?}"
                        ));
                    }
                };
            }
            "--avif" => {
                conversion_option = true;
                format_set = true;
                format = Format::Avif;
            }
            "--jxl" => {
                conversion_option = true;
                format_set = true;
                format = Format::JpegXl;
            }
            "--jpeg" => {
                conversion_option = true;
                format_set = true;
                format = Format::Jpeg;
            }
            "--max-edge" => {
                conversion_option = true;
                edge_set = true;
                let value = next_value(&mut rest, "--max-edge", "a positive number")?;
                let edge = value
                    .parse()
                    .map_err(|_| format!("--max-edge needs a number, got {value:?}"))?;
                if edge == 0 {
                    return Err(format!("--max-edge needs a positive number, got {value:?}"));
                }
                max_edge = MaxEdge(Some(edge));
            }
            "-o" | "--output" => {
                conversion_option = true;
                let value = next_value(&mut rest, "--output", "a folder")?;
                output = Some(PathBuf::from(value));
            }
            "--root" => {
                let value = next_value(&mut rest, "--root", "a folder")?;
                if matches!(
                    command,
                    Command::Plan | Command::Execute | Command::Reconcile
                ) {
                    plan_root = Some(PathBuf::from(value));
                } else {
                    map_root = Some(PathBuf::from(value));
                }
            }
            "--plan" => {
                let value = next_value(&mut rest, "--plan", "a file")?;
                plan_file = Some(PathBuf::from(value));
            }
            "--requirements-file" => {
                let value = next_value(&mut rest, "--requirements-file", "a requirements file")?;
                requirements_file = Some(PathBuf::from(value));
            }
            "--assignment" => {
                let value = next_value(&mut rest, "--assignment", "an assignment file")?;
                supplier_assignment = Some(PathBuf::from(value));
            }
            "--fake" => {
                let value = next_value(&mut rest, "--fake", "a rehearsal script")?;
                if command == Command::Studio {
                    studio_fake = Some(PathBuf::from(value));
                } else {
                    supplier_fake = Some(PathBuf::from(value));
                }
            }
            "--tool" if command == Command::Studio => {
                studio_tool = Some(next_value(&mut rest, "--tool", "upscale")?);
            }
            "--image" if command == Command::Studio => {
                studio_image = Some(PathBuf::from(next_value(
                    &mut rest,
                    "--image",
                    "an image file",
                )?));
            }
            "--job" if command == Command::Studio => {
                studio_job = Some(next_value(&mut rest, "--job", "a hosted job id")?);
            }
            "--out" if command == Command::Compare => {
                compare_out = Some(PathBuf::from(next_value(
                    &mut rest,
                    "--out",
                    "a .png file",
                )?));
            }
            "--out" if command == Command::Studio => {
                studio_out = Some(PathBuf::from(next_value(
                    &mut rest,
                    "--out",
                    "a local output file",
                )?));
            }
            "--payer" if command == Command::Studio => {
                studio_payer = Some(next_value(&mut rest, "--payer", "an explicit payer id")?);
            }
            "--prompt" if command == Command::Studio => {
                studio_prompt = Some(next_value(&mut rest, "--prompt", "prompt text")?);
            }
            "--deployed" => {
                let value = next_value(&mut rest, "--deployed", "a folder")?;
                local_check_root = Some(PathBuf::from(value));
            }
            "--avif-speed" => {
                conversion_option = true;
                speed_set = true;
                let value = next_value(&mut rest, "--avif-speed", "a number from 0 to 10")?;
                let speed: u8 = value
                    .parse()
                    .map_err(|_| format!("--avif-speed needs a number, got {value:?}"))?;
                if speed > 10 {
                    return Err(format!("--avif-speed needs 0 to 10, got {value:?}"));
                }
                avif_speed = Some(speed);
            }
            "--preset-file" => {
                conversion_option = true;
                let value = next_value(&mut rest, "--preset-file", "a recipe file")?;
                let bytes = crate::job::read_bounded(
                    std::path::Path::new(&value),
                    crate::recipe::MAX_FILE_BYTES,
                    "preset",
                )
                .map_err(|_| format!("--preset-file cannot be read as a recipe: {value:?}"))?;
                let recipe = crate::recipe::parse_bytes(&bytes)
                    .map_err(|error| format!("--preset-file {value:?}: {error}"))?;
                preset = Some(recipe);
            }
            "--webp" => {
                conversion_option = true;
                format_set = true;
                format = Format::WebP;
            }
            "--replace" => {
                conversion_option = true;
                replace = true;
            }
            "--skip-existing" => {
                conversion_option = true;
                skip_existing = true;
            }
            "--only" => {
                conversion_option = true;
                only.push(PathBuf::from(next_value(
                    &mut rest,
                    "--only",
                    "a file in the folder",
                )?));
            }
            "--dry-run" => {
                conversion_option = true;
                dry_run = true;
            }
            "--continue-unstarted" => continue_unstarted = true,
            "--reinstate-cancelled" => reinstate_cancelled = true,
            "--retry-failed" => retry_failed = true,
            "--cancel" => cancel = true,
            "--job" if matches!(command, Command::Convert | Command::Plan) => {
                job = Some(next_value(&mut rest, "--job", "a saved job id")?);
            }
            "--target" => {
                let value =
                    next_value(&mut rest, "--target", "a recipe and folder like night=web")?;
                let Some((recipe, out)) = value.split_once('=') else {
                    return Err("--target needs a recipe and folder like night=web".into());
                };
                if recipe.trim().is_empty() || out.trim().is_empty() {
                    return Err("--target needs a recipe and folder like night=web".into());
                }
                targets.push(TargetSpec {
                    recipe: recipe.to_string(),
                    out: PathBuf::from(out),
                });
            }
            "--grid" => grid = true,
            "--progress" => progress = true,
            "--allow-download" => allow_download = true,
            "--allow-upload" => allow_upload = true,
            "--allow-spend" => allow_spend = true,
            "--url" if command == Command::Studio => {
                studio_url = Some(next_value(&mut rest, "--url", "a public https URL")?);
            }
            "--replace-changed" => replace_changed = true,
            "--remote" => sirv_remote = Some(next_value(&mut rest, "--remote", "a Sirv folder")?),
            "--json" => json = true,
            "--no-subfolders" => subfolders = false,
            "--lossless" => {
                conversion_option = true;
                quality = Quality::LOSSLESS;
                quality_set = true;
            }
            "--quality" => {
                conversion_option = true;
                quality_set = true;
                let value = next_value(&mut rest, "--quality", "a number from 1 to 100")?;
                let quality_value: f32 = value
                    .parse()
                    .map_err(|_| format!("--quality needs a number, got {value:?}"))?;
                if !quality_value.is_finite() {
                    return Err(format!("--quality needs a finite number, got {value:?}"));
                }
                if !(1. ..=100.).contains(&quality_value) {
                    return Err(format!("--quality needs 1 to 100, got {value:?}"));
                }
                quality = Quality::lossy(quality_value);
            }
            "-h" | "--help" => {
                if !matches!(command, Command::Window | Command::Help) {
                    help_topic = Some(command);
                }
                command = Command::Help;
            }
            "-V" | "--version" => command = Command::Version,
            "--" => {
                for argument in rest {
                    set_root(&mut root, argument)?;
                }
                break;
            }
            _ if argument.starts_with('-') => unknown.push(argument),
            _ if command == Command::Supplier && root.is_some() => {
                if supplier_verb.is_none() {
                    supplier_verb = Some(argument);
                } else if supplier_attempt.is_none() {
                    supplier_attempt = Some(argument);
                } else {
                    return Err("supplier takes a folder, a verb and at most an attempt id".into());
                }
            }
            _ if command == Command::Job => {
                if job_verb.is_none() {
                    job_verb = Some(argument);
                } else if job_name.is_none() {
                    job_name = Some(argument);
                } else {
                    return Err("job takes a verb and at most a job id".into());
                }
            }
            _ if command == Command::Ai && ai_verb.is_none() => ai_verb = Some(argument),
            _ if command == Command::Sirv && sirv_verb.is_none() => sirv_verb = Some(argument),
            _ if command == Command::Studio => {
                if studio_verb.is_none() {
                    studio_verb = Some(argument);
                } else {
                    return Err("studio takes a verb and options; it has no positional path".into());
                }
            }
            _ => set_root(&mut root, argument)?,
        }
    }

    if matches!(command, Command::Help | Command::Version) {
        // `press help convert` and `press --help convert` leave the command's
        // name where a path would go.
        let help_topic = help_topic.or_else(|| {
            root.as_deref()
                .and_then(|root| root.to_str())
                .and_then(command_named)
        });
        return Ok(Args {
            root,
            command,
            format,
            quality,
            max_edge,
            avif_speed,
            grid,
            json,
            subfolders,
            replace,
            output,
            map_root: None,
            local_check_root: None,
            plan_root: None,
            plan_file: None,
            requirements_file: None,
            targets: Vec::new(),
            supplier_verb: None,
            supplier_attempt: None,
            supplier_assignment: None,
            supplier_fake: None,
            studio_verb: None,
            studio_tool: None,
            studio_image: None,
            studio_job: None,
            studio_out: None,
            studio_payer: None,
            studio_prompt: None,
            studio_fake: None,
            skip_existing,
            dry_run,
            continue_unstarted,
            retry_failed,
            cancel,
            reinstate_cancelled,
            preset: None,
            preset_overrides: Vec::new(),
            help_topic,
            only: Vec::new(),
            progress,
            compare_out: None,
            ai_tool: None,
            allow_download: false,
            sirv_verb: None,
            sirv_remote: None,
            allow_upload: false,
            replace_changed: false,
            allow_spend: false,
            studio_url: None,
            job: None,
            explicit_settings: false,
            job_verb: None,
            job_name: None,
            unknown,
        });
    }
    // A preset file is the base recipe; explicit flags override it field by
    // field, in any order. Anything still unset keeps the parsed default.
    let mut preset_overrides = Vec::new();
    if let Some(recipe) = preset.as_ref() {
        let (recipe_format, recipe_quality, recipe_edge, recipe_speed) = recipe.effective();
        if !format_set {
            format = recipe_format;
        }
        if !quality_set {
            quality = recipe_quality;
        }
        if !edge_set {
            max_edge = recipe_edge;
        }
        if !speed_set {
            avif_speed = recipe_speed;
        }
        if quality_set {
            preset_overrides.push("--quality");
        }
        if edge_set {
            preset_overrides.push("--max-edge");
        }
        if speed_set {
            preset_overrides.push("--avif-speed");
        }
    }
    if command == Command::Restore && (conversion_option || grid) {
        return Err("restore takes only a folder".into());
    }
    if command == Command::Handoff && (conversion_option || grid) {
        return Err("handoff takes only a report file".into());
    }
    if map_root.is_some() && command != Command::Handoff {
        // `--root` belongs to whichever command it follows. Written before the
        // command, it lands here, and naming only handoff would send someone
        // typing `press --root src plan …` looking for a flag that is theirs.
        return Err(
            "--root comes after the command that takes it: handoff, plan, execute or reconcile"
                .into(),
        );
    }
    if plan_root.is_some()
        && !matches!(
            command,
            Command::Plan | Command::Execute | Command::Reconcile
        )
    {
        return Err("--root needs plan, execute or reconcile".into());
    }
    if plan_file.is_some() && command != Command::Plan {
        return Err("--plan needs plan".into());
    }
    if local_check_root.is_some() && (command != Command::Handoff || map_root.is_none()) {
        return Err("--deployed needs handoff --root".into());
    }
    if requirements_file.is_some()
        && !matches!(
            command,
            Command::Check | Command::Plan | Command::Execute | Command::Reconcile
        )
    {
        return Err("--requirements-file needs check, plan, execute or reconcile".into());
    }
    if command == Command::Check
        && (conversion_option
            || grid
            || !subfolders
            || output.is_some()
            || preset.is_some()
            || map_root.is_some()
            || local_check_root.is_some()
            || !targets.is_empty()
            || replace
            || skip_existing
            || dry_run
            || supplier_assignment.is_some()
            || supplier_fake.is_some()
            || supplier_verb.is_some()
            || supplier_attempt.is_some()
            || studio_verb.is_some()
            || studio_tool.is_some()
            || studio_image.is_some()
            || studio_job.is_some()
            || studio_out.is_some()
            || studio_payer.is_some()
            || studio_prompt.is_some()
            || studio_fake.is_some()
            || !unknown.is_empty())
    {
        return Err("check takes a file or folder, --requirements-file and --json only".into());
    }
    if command == Command::Check && requirements_file.is_none() {
        return Err("check needs --requirements-file <file>".into());
    }
    if command == Command::Job {
        let extra = conversion_option
            || grid
            || !subfolders
            || output.is_some()
            || preset.is_some()
            || map_root.is_some()
            || plan_root.is_some()
            || plan_file.is_some()
            || requirements_file.is_some()
            || !targets.is_empty()
            || replace
            || skip_existing
            || dry_run;
        match (job_verb.as_deref(), job_name.is_some()) {
            _ if extra => return Err("job takes a verb, a job id for show, and --json".into()),
            (Some("list"), false) | (Some("show"), true) => {}
            (Some("list"), true) => return Err("job list takes no job id".into()),
            (Some("show"), false) => return Err("job show needs a job id".into()),
            (Some(verb), _) => return Err(format!("unknown job verb {verb:?}")),
            (None, _) => return Err("job needs a verb: list or show".into()),
        }
    }
    if job.is_some() && !targets.is_empty() {
        return Err("--job delivers the job's own targets; --target needs a plain convert".into());
    }
    if job.is_some() && replace {
        return Err(
            "--job names outputs by product and role; replace mode keeps each original's name"
                .into(),
        );
    }
    if !targets.is_empty() && !matches!(command, Command::Convert | Command::Plan) {
        return Err("--target needs convert or plan".into());
    }
    if !targets.is_empty() && (format_set || quality_set || edge_set || speed_set) {
        return Err(
            "targets carry their own recipes: explicit conversion options need a plain convert"
                .into(),
        );
    }
    if progress && !matches!(command, Command::Convert | Command::Sirv) {
        return Err("--progress needs convert or sirv".into());
    }
    if progress && !json {
        return Err(
            "--progress needs --json; the text output already names each file as it finishes"
                .into(),
        );
    }
    if !only.is_empty() && command != Command::Convert {
        return Err("--only needs convert".into());
    }
    if !only.is_empty() && !targets.is_empty() {
        return Err("--only needs a plain convert; it takes no --target".into());
    }
    if !targets.is_empty() && preset.is_some() {
        return Err("targets carry their own recipes: --preset-file needs a plain convert".into());
    }
    if !targets.is_empty() && replace {
        return Err(
            "replace mode takes no --target: name one output namespace per target instead".into(),
        );
    }
    for spec in &targets {
        crate::output::normal_relative(&spec.out).map_err(|_| {
            format!(
                "--target {} names an output that is not a plain relative folder",
                spec.out.display()
            )
        })?;
    }
    for (index, left) in targets.iter().enumerate() {
        for right in &targets[index + 1..] {
            if left.out == right.out {
                return Err(format!("two targets write to {}", left.out.display()));
            }
            if left.out.starts_with(&right.out) || right.out.starts_with(&left.out) {
                return Err(format!(
                    "targets {} and {} overlap",
                    left.out.display(),
                    right.out.display()
                ));
            }
        }
    }
    if command != Command::Supplier
        && (supplier_verb.is_some()
            || supplier_attempt.is_some()
            || supplier_assignment.is_some()
            || supplier_fake.is_some())
    {
        return Err("--assignment, --fake and supplier verbs need supplier".into());
    }
    let live_studio = command == Command::Studio
        && studio_verb
            .as_deref()
            .is_some_and(|verb| remote_cli::STUDIO_LIVE_VERBS.contains(&verb));
    if command != Command::Studio
        && (studio_verb.is_some()
            || studio_tool.is_some()
            || studio_image.is_some()
            || studio_job.is_some()
            || studio_out.is_some()
            || studio_payer.is_some()
            || studio_prompt.is_some()
            || studio_fake.is_some())
    {
        return Err("studio verbs and options need studio".into());
    }
    if command == Command::Studio
        && (root.is_some()
            || format_set
            || quality_set
            || edge_set
            || speed_set
            || !only.is_empty()
            || progress
            || (output.is_some() && studio_verb.as_deref() != Some("run"))
            || grid
            || !subfolders
            || preset.is_some()
            || map_root.is_some()
            || local_check_root.is_some()
            || !targets.is_empty()
            || replace
            || skip_existing
            || dry_run
            || supplier_fake.is_some()
            || supplier_assignment.is_some()
            || supplier_verb.is_some()
            || supplier_attempt.is_some())
    {
        return Err("studio takes a verb and hosted rehearsal options only".into());
    }
    if command == Command::Studio {
        let Some(verb) = studio_verb.as_deref() else {
            return Err(
                "studio needs a verb: quote, accept, status, cancel, reconcile or retrieve".into(),
            );
        };
        if live_studio {
            if studio_fake.is_some()
                || studio_job.is_some()
                || studio_out.is_some()
                || studio_payer.is_some()
            {
                return Err(format!(
                    "studio {verb} reaches the live service; --fake, --job, --out and --payer \
                     belong to the rehearsal"
                ));
            }
            if (studio_tool.is_some() || studio_image.is_some() || studio_prompt.is_some())
                && verb != "run"
            {
                return Err("--tool, --image and --prompt need studio run".into());
            }
            if studio_url.is_some() && verb != "alt-text" {
                return Err("--url needs studio alt-text".into());
            }
            if let Some(tool) = studio_tool.as_deref()
                && !crate::studio::TOOLS
                    .iter()
                    .any(|known| known.slug() == tool)
            {
                return Err(format!(
                    "unknown studio tool {tool:?}; use one of {}",
                    remote_cli::studio_tools()
                ));
            }
        } else if !matches!(
            verb,
            "quote" | "accept" | "status" | "cancel" | "reconcile" | "retrieve"
        ) {
            return Err(format!("unknown studio verb {verb:?}"));
        } else if studio_url.is_some() {
            return Err("--url needs studio alt-text".into());
        }
        if !live_studio
            && let Some(tool) = studio_tool.as_deref()
            && tool != crate::studio_ledger::HOSTED_OPERATION
        {
            return Err(format!(
                "studio supports only {:?} in this rehearsal",
                crate::studio_ledger::HOSTED_OPERATION
            ));
        }
    }
    if command == Command::Supplier
        && (conversion_option
            || grid
            || !subfolders
            || output.is_some()
            || preset.is_some()
            || map_root.is_some()
            || local_check_root.is_some()
            || !targets.is_empty())
    {
        return Err("supplier takes a folder, a verb and --assignment/--fake only".into());
    }
    if matches!(command, Command::Execute | Command::Reconcile)
        && (format_set
            || quality_set
            || edge_set
            || speed_set
            || preset.is_some()
            || !targets.is_empty()
            || replace
            || skip_existing
            || dry_run)
    {
        return Err("saved plan execution uses the settings and mappings in the plan".into());
    }
    if command == Command::Reconcile
        && (continue_unstarted || retry_failed || cancel || reinstate_cancelled)
    {
        return Err("reconcile does not execute items".into());
    }
    if command == Command::Execute
        && u8::from(continue_unstarted)
            + u8::from(retry_failed)
            + u8::from(cancel)
            + u8::from(reinstate_cancelled)
            != 1
    {
        return Err(
            "execute needs exactly one of --continue-unstarted, --retry-failed, --cancel or \
             --reinstate-cancelled"
                .into(),
        );
    }
    if command == Command::Plan
        && (replace
            || skip_existing
            || dry_run
            || continue_unstarted
            || retry_failed
            || cancel
            || reinstate_cancelled)
    {
        return Err("plan saves a snapshot; execution flags need execute".into());
    }
    if json && !JSON_COMMANDS.contains(&command) {
        return Err(
            "--json needs an inspect, conversion, handoff, supplier or saved-plan command".into(),
        );
    }
    if !subfolders
        && !matches!(
            command,
            Command::Audit | Command::Convert | Command::Sirv | Command::Plan | Command::Window
        )
    {
        return Err("--no-subfolders needs audit, convert, sirv or plan".into());
    }
    if matches!(command, Command::Skill | Command::Update)
        && ((root.is_some() && command == Command::Update)
            || conversion_option
            || grid
            || json
            || !subfolders
            || !unknown.is_empty())
    {
        return Err(format!(
            "{} takes no arguments",
            if command == Command::Skill {
                "skill"
            } else {
                "update"
            }
        ));
    }
    let sirv_verb = match (command, sirv_verb.as_deref()) {
        (Command::Sirv, Some(name)) => Some(
            remote_cli::SirvVerb::named(name)
                .ok_or_else(|| format!("unknown sirv verb {name:?}"))?,
        ),
        (Command::Sirv, None) => return Err("sirv needs a verb: status, push or pull".into()),
        _ => None,
    };
    if (sirv_remote.is_some() || replace_changed) && command != Command::Sirv {
        return Err("--remote and --replace-changed need sirv".into());
    }
    let studio_verb_is = |names: &[&str]| {
        command == Command::Studio
            && studio_verb
                .as_deref()
                .is_some_and(|verb| names.contains(&verb))
    };
    if allow_upload && command != Command::Sirv && !studio_verb_is(&["run"]) {
        return Err("--allow-upload needs sirv push or studio run".into());
    }
    if allow_spend && !studio_verb_is(&["run", "alt-text"]) {
        return Err("--allow-spend needs studio run or studio alt-text".into());
    }
    if command == Command::Sirv
        && (conversion_option
            || grid
            || !targets.is_empty()
            || (allow_upload && sirv_verb != Some(remote_cli::SirvVerb::Push)))
    {
        return Err(
            "sirv takes a verb, one folder, --remote, --no-subfolders, --replace-changed, \
             --json and, for push, --allow-upload"
                .into(),
        );
    }
    if allow_download && command != Command::Ai {
        return Err("--allow-download needs ai".into());
    }
    let ai_tool = match (command, ai_verb.as_deref()) {
        (Command::Ai, Some("remove-background")) => Some(crate::local_ai::Tool::RemoveBackground),
        (Command::Ai, Some("upscale")) => Some(crate::local_ai::Tool::Upscale),
        (Command::Ai, Some(verb)) => return Err(format!("unknown ai verb {verb:?}")),
        (Command::Ai, None) => return Err("ai needs a verb: remove-background or upscale".into()),
        _ => None,
    };
    if command == Command::Ai
        && (format_set
            || quality_set
            || edge_set
            || speed_set
            || preset.is_some()
            || grid
            || !subfolders
            || replace
            || skip_existing
            || dry_run
            || !targets.is_empty())
    {
        return Err("ai takes a verb, one file, --output, --allow-download and --json".into());
    }
    if command == Command::Compare
        && (grid
            || !subfolders
            || output.is_some()
            || replace
            || skip_existing
            || dry_run
            || !targets.is_empty())
    {
        return Err("compare takes one file, recipe options, --out and --json".into());
    }
    if command == Command::Audit && conversion_option {
        return Err("audit does not accept conversion options".into());
    }
    if command == Command::Audit && grid {
        return Err("--grid is available only for the window".into());
    }
    if command == Command::Convert && grid {
        return Err("--grid is available only for the window".into());
    }
    if matches!(
        command,
        Command::Plan | Command::Execute | Command::Reconcile
    ) && grid
    {
        return Err("--grid is available only for the window".into());
    }
    if command == Command::Window && !subfolders {
        return Err(
            "--no-subfolders needs audit or convert; the window has a Subfolders chip".into(),
        );
    }
    if command == Command::Window && output.is_some() {
        return Err("--output needs convert; the window has its own Output setting".into());
    }
    if command == Command::Window && skip_existing {
        return Err("--skip-existing needs convert".into());
    }
    if command == Command::Window && dry_run {
        return Err("--dry-run needs convert".into());
    }
    if !format.supports_lossless() && quality == Quality::LOSSLESS {
        return Err("--lossless is available only with --webp or --jxl".into());
    }
    if replace && command != Command::Convert {
        return Err("--replace needs convert".into());
    }
    if replace && output.is_some() {
        return Err("--replace writes beside each source; it takes no --output".into());
    }
    match command {
        Command::Plan => {
            if root.is_some() {
                return Err("plan takes --root <folder>, not a positional path".into());
            }
            if plan_root.is_none() || output.is_none() || plan_file.is_none() {
                return Err(
                    "plan needs --root <folder>, --output <folder> and --plan <file>".into(),
                );
            }
        }
        Command::Execute | Command::Reconcile => {
            if root.is_none() {
                return Err(format!("{} needs a saved plan file", command_name(command)));
            }
            if plan_root.is_none() || output.is_none() {
                return Err(format!(
                    "{} needs --root <folder> and --output <folder>",
                    command_name(command)
                ));
            }
            if plan_file.is_some() {
                return Err("--plan is only for plan creation".into());
            }
        }
        _ => {
            if continue_unstarted
                || retry_failed
                || cancel
                || reinstate_cancelled
                || plan_root.is_some()
                || plan_file.is_some()
            {
                return Err("saved-plan options need plan, execute or reconcile".into());
            }
        }
    }

    let explicit_settings = format_set || quality_set || edge_set || speed_set || preset.is_some();
    Ok(Args {
        root,
        command,
        format,
        quality,
        max_edge,
        avif_speed,
        grid,
        json,
        subfolders,
        replace,
        output,
        map_root,
        local_check_root,
        plan_root,
        plan_file,
        requirements_file,
        targets,
        supplier_verb,
        supplier_attempt,
        supplier_assignment,
        supplier_fake,
        studio_verb,
        studio_tool,
        studio_image,
        studio_job,
        studio_out,
        studio_payer,
        studio_prompt,
        studio_fake,
        skip_existing,
        dry_run,
        continue_unstarted,
        retry_failed,
        cancel,
        reinstate_cancelled,
        preset,
        preset_overrides,
        help_topic: None,
        only,
        progress,
        compare_out,
        ai_tool,
        allow_download,
        sirv_verb,
        sirv_remote,
        allow_upload,
        replace_changed,
        allow_spend,
        studio_url,
        job,
        explicit_settings,
        job_verb,
        job_name,
        unknown,
    })
}

fn select_command(command: &mut Command, selected: Command, flag: &str) -> Result<(), String> {
    if *command != Command::Window && *command != selected {
        return Err(format!("{flag} conflicts with the selected command"));
    }
    *command = selected;
    Ok(())
}

fn command_name(command: Command) -> &'static str {
    match command {
        Command::Plan => "plan",
        Command::Execute => "execute",
        Command::Reconcile => "reconcile",
        Command::Job => "job",
        Command::Audit => "audit",
        Command::Convert => "convert",
        Command::Compare => "compare",
        Command::Ai => "ai",
        Command::Sirv => "sirv",
        Command::Handoff => "handoff",
        Command::Check => "check",
        Command::Supplier => "supplier",
        Command::Studio => "studio",
        Command::Restore => "restore",
        Command::Window => "window",
        Command::Skill => "skill",
        Command::Update => "update",
        Command::Help => "help",
        Command::Version => "version",
    }
}

/// Resolve each `--only` against the audited folder: relative to it, as the text
/// audit names files, or absolute, as the JSON audit does. A name that matches no
/// audited image is refused before anything is written, never silently dropped,
/// and the selection can only narrow the audit, so it cannot reach outside it.
fn select_only(
    only: &[PathBuf],
    root: &Path,
    scanned: &scan::Scan,
) -> Result<std::collections::HashSet<PathBuf>, String> {
    only.iter()
        .map(|wanted| {
            let full = root.join(wanted);
            // The walk starts from the canonical folder; a path typed through a
            // link to it names the same file under another spelling.
            let resolved = full
                .parent()
                .and_then(|parent| std::fs::canonicalize(parent).ok())
                .zip(full.file_name())
                .map(|(parent, name)| parent.join(name));
            scanned
                .entries
                .iter()
                .find(|entry| entry.path == full || Some(&entry.path) == resolved.as_ref())
                .map(|entry| entry.path.clone())
                .ok_or_else(|| {
                    format!(
                        "--only {} names no image in {}",
                        wanted.display(),
                        root.display()
                    )
                })
        })
        .collect()
}

fn set_root(root: &mut Option<PathBuf>, value: String) -> Result<(), String> {
    if root.is_some() {
        return Err("only one file or folder may be given".into());
    }
    *root = Some(PathBuf::from(value));
    Ok(())
}

#[derive(Serialize)]
struct ScanSummary {
    images: usize,
    bytes: u64,
    heavy: usize,
    mislabelled: usize,
    /// Always 0 since camera raw is decoded and listed. Kept so a schema 1
    /// reader that sums the skipped counts still finds every key it knows.
    camera_raw_skipped: usize,
    heic_skipped: usize,
    macos_packages_skipped: usize,
    unreadable: usize,
    walk_errors: usize,
    existing_outputs: usize,
}

impl ScanSummary {
    fn from_scan(scanned: &scan::Scan) -> Self {
        Self {
            images: scanned.entries.len(),
            bytes: scanned.entries.iter().map(|entry| entry.bytes).sum(),
            heavy: scanned
                .entries
                .iter()
                .filter(|entry| audit::is_heavy(entry))
                .count(),
            mislabelled: scanned
                .entries
                .iter()
                .filter(|entry| entry.extension_lies())
                .count(),
            camera_raw_skipped: 0,
            heic_skipped: scanned.skipped_heic,
            macos_packages_skipped: scanned.skipped_packages,
            unreadable: scanned.unreadable.len(),
            walk_errors: scanned.walk_errors.len(),
            existing_outputs: scanned.existing_output,
        }
    }
}

#[derive(Serialize)]
struct AuditFile {
    path: String,
    format: String,
    width: u32,
    height: u32,
    bytes: u64,
    bytes_per_pixel: f32,
    heavy: bool,
    mislabelled: bool,
}

#[derive(Serialize)]
struct AuditReport {
    schema_version: u32,
    command: &'static str,
    target: String,
    /// Whether the walk went below the target. The window reads one level by
    /// default, so a report has to say which job it describes. `null` for one
    /// file, which has no scope, rather than a `false` that reads as a choice.
    subfolders: Option<bool>,
    summary: ScanSummary,
    files: Vec<AuditFile>,
    unreadable: Vec<String>,
    walk_errors: Vec<String>,
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn sorted_paths(paths: &[PathBuf]) -> Vec<String> {
    let mut paths: Vec<String> = paths.iter().map(|path| path_text(path)).collect();
    paths.sort();
    paths
}

fn audit_files(entries: &[Entry]) -> Vec<AuditFile> {
    let mut files: Vec<_> = entries
        .iter()
        .map(|entry| AuditFile {
            path: path_text(&entry.path),
            format: scan::format_name(entry.format)
                .to_ascii_lowercase()
                .replace(' ', "_"),
            width: entry.width,
            height: entry.height,
            bytes: entry.bytes,
            bytes_per_pixel: entry.bytes_per_pixel(),
            heavy: audit::is_heavy(entry),
            mislabelled: entry.extension_lies(),
        })
        .collect();
    files.sort_by(|left, right| left.path.cmp(&right.path));
    files
}

fn audit_report(target: &Path, scanned: &scan::Scan, subfolders: Option<bool>) -> AuditReport {
    AuditReport {
        schema_version: 1,
        command: "audit",
        target: path_text(target),
        subfolders,
        summary: ScanSummary::from_scan(scanned),
        files: audit_files(&scanned.entries),
        unreadable: sorted_paths(&scanned.unreadable),
        walk_errors: sorted_paths(&scanned.walk_errors),
    }
}

fn write_json(value: &impl Serialize) -> Result<(), String> {
    write_json_with_code(value, 0)
}

fn write_json_with_code(value: &impl Serialize, code: i32) -> Result<(), String> {
    let document = serde_json::to_string(value).map_err(|error| error.to_string())?;
    print_text_with_code(&format!("{document}\n"), code);
    Ok(())
}

/// The scope, said on the summary line of both text outputs. A single file has
/// no scope to state.
fn scope_note(subfolders: Option<bool>) -> &'static str {
    match subfolders {
        Some(true) => ", subfolders included",
        Some(false) => ", subfolders excluded",
        None => "",
    }
}

fn print_audit(target: &Path, scanned: &scan::Scan, subfolders: Option<bool>) {
    let summary = ScanSummary::from_scan(scanned);
    outln!(
        "{} images, {} on disk, {} heavy, {} mislabelled{}",
        summary.images,
        format_bytes(summary.bytes),
        summary.heavy,
        summary.mislabelled,
        scope_note(subfolders)
    );
    // A phone folder is all HEIC, so the line above is four zeroes and the report
    // reads as a failure. The skipped count is the finding there.
    if summary.heic_skipped > 0 {
        outln!("{} HEIC skipped (not supported yet)", summary.heic_skipped);
    }
    for entry in &scanned.entries {
        let relative = entry.path.strip_prefix(target).unwrap_or(&entry.path);
        let mut findings = Vec::new();
        if audit::is_heavy(entry) {
            findings.push("heavy");
        }
        if entry.extension_lies() {
            findings.push("mislabelled");
        }
        outln!(
            "{:<52} {:<8} {:>5}x{:<5} {:>9}  {:>5.2} B/px  {}",
            relative.display(),
            scan::format_name(entry.format),
            entry.width,
            entry.height,
            format_bytes(entry.bytes),
            entry.bytes_per_pixel(),
            findings.join(", ")
        );
    }
}

fn print_scan_errors(scanned: &scan::Scan) {
    for path in &scanned.unreadable {
        eprintln!("press: could not read image {}", path.display());
    }
    for path in &scanned.walk_errors {
        eprintln!("press: could not enter {}", path.display());
    }
}

#[derive(Clone, Serialize)]
struct ConversionFile {
    source: String,
    status: &'static str,
    output: Option<String>,
    /// Where the plan sent this file, whether or not it was written. A skipped or
    /// dry-run file has no `output` of its own run to report, and this is the name a
    /// caller needs to find it.
    planned_output: Option<String>,
    source_bytes: u64,
    output_bytes: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
    error: Option<String>,
    /// Non-fatal adaptation the encoder made (such as flattening alpha onto white
    /// for JPEG). Omitted when none, so existing JSON consumers see no extra key
    /// on ordinary runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
    skipped: bool,
    /// Why the file was skipped. Errors and skips are named, not counted.
    reason: Option<String>,
}

struct ConversionRun {
    before: u64,
    after: u64,
    failed: usize,
    warned: usize,
    files: Vec<ConversionFile>,
    /// The run record on disk, or `None` when it could not be written. Replace
    /// mode's undo reads it, so a report that named one that is not there would
    /// be promising something.
    written_manifest: Option<PathBuf>,
    /// What a dry run projects the whole queue would write, and how many real encodes
    /// stand behind that number. `None` on a run that actually wrote.
    projected: Option<(u64, usize)>,
}

#[derive(Serialize)]
struct ConversionOptions {
    format: &'static str,
    quality: Option<f32>,
    max_edge: Option<u32>,
}

#[derive(Serialize)]
struct ConversionSummary {
    attempted: usize,
    converted: usize,
    failed: usize,
    /// Sources left alone by `--skip-existing`. Never counted as converted or failed.
    skipped: usize,
    source_bytes: u64,
    output_bytes: u64,
    grew: bool,
    changed_bytes: u64,
    /// What a `--dry-run` projects the whole run would write, and how many real
    /// encodes stand behind that number. `null` on a run that actually wrote.
    projected_bytes: Option<u64>,
    projected_samples: Option<usize>,
}

/// One `--target` run inside a multi-target report: its recipe, namespace,
/// files and summary. A failed target never touches its siblings; each
/// section stands on its own manifest.
#[derive(Serialize)]
struct TargetSection {
    recipe: String,
    out: String,
    manifest: Option<String>,
    options: ConversionOptions,
    files: Vec<ConversionFile>,
    summary: ConversionSummary,
}

#[derive(Serialize)]
struct ConversionReport {
    schema_version: u32,
    command: &'static str,
    target: String,
    /// The proven destination. `None` when it never established: the run-level
    /// `error` below says why, and every file reports the same refusal.
    output: Option<String>,
    /// Why no destination established. `None` on a run that had one.
    error: Option<String>,
    /// Whether this run planned only. A dry run writes nothing and reports what it
    /// would have written.
    dry_run: bool,
    subfolders: Option<bool>,
    options: ConversionOptions,
    scan: ScanSummary,
    summary: ConversionSummary,
    manifest: Option<String>,
    backup: Option<String>,
    /// One section per `--target`, absent on a plain convert. Each section
    /// carries its own files, summary and manifest; the top-level `files`
    /// and `summary` cover every target together.
    targets: Option<Vec<TargetSection>>,
    files: Vec<ConversionFile>,
    unreadable: Vec<String>,
    walk_errors: Vec<String>,
}

/// The folder the walk treats as this run's output.
///
/// A chosen `--output` under the audited folder holds what the last run wrote, and a
/// walk that does not skip it audits its own output and offers it back for
/// conversion. An output anywhere else is outside the walk already, and the default
/// boundary stands so `optimized/` keeps being skipped and counted.
fn walk_output(target: &Path, chosen: Option<&Path>) -> PathBuf {
    let default = target.join(scan::OUTPUT_DIR);
    let Some(chosen) = chosen else {
        return default;
    };
    let (Ok(root), Ok(output)) = (
        scan::canonical_boundary(target),
        scan::canonical_boundary(chosen),
    ) else {
        return default;
    };
    // An output that is the audited folder is refused when the context is established,
    // with a reason. Handing it to the walk here would empty the audit first and the
    // refusal would arrive with nothing left to refuse.
    if output != root && output.starts_with(&root) {
        output
    } else {
        default
    }
}

/// The audited path in the one spelling every later boundary uses.
///
/// A folder resolves outright. A single file resolves only its parent and keeps
/// the name that was typed: following a final symlink would point the run at the
/// referent instead of the file that was chosen, and in replace mode that moves
/// somebody else's file, possibly from outside the folder. The parent is all the
/// root and the source have to agree on, because the root is what a record
/// spells its source relative to.
///
/// The kernel does the resolving, not a lexical walk. `link/../photo.png` names
/// the parent of what the link points at, and dropping the `..` against the
/// typed spelling first names a different folder: the run would then audit and
/// replace files under `link`'s own parent, which is not the folder that was
/// asked for. The target is already known to exist here, so this only ever
/// resolves a path the caller can reach.
fn audited_path(target: &Path, open_single: bool) -> std::io::Result<PathBuf> {
    if !open_single {
        return std::fs::canonicalize(target);
    }
    let name = target.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the path does not name a file",
        )
    })?;
    let parent = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    Ok(std::fs::canonicalize(parent)?.join(name))
}

/// The counts a run only mentions when they happened. Zero skipped and zero failed
/// is the ordinary case and does not need saying.
fn run_tail(skipped: usize, failed: usize) -> String {
    let mut tail = String::new();
    if skipped > 0 {
        tail.push_str(&format!(", {skipped} skipped"));
    }
    if failed > 0 {
        tail.push_str(&format!(", {failed} failed"));
    }
    tail
}

/// The size already on disk when `written` is not older than `source`, or `None` when
/// it is missing, stale, or unreadable.
///
/// A build step re-runs over a tree that mostly has not changed, and re-encoding a
/// file whose output already answers for it buys nothing but the time. Modification
/// time is the comparison a build step already trusts for everything else.
fn current_output_bytes(source: &Path, written: &Path) -> Option<u64> {
    let output = std::fs::metadata(written).ok()?;
    let source = std::fs::metadata(source).ok()?;
    (output.modified().ok()? >= source.modified().ok()?).then_some(output.len())
}

/// A planned run split into what still has to be converted and what is already there.
struct Queued<'a> {
    entries: Vec<&'a Entry>,
    planned: Vec<Result<PathBuf, convert::Failure>>,
    skipped: Vec<ConversionFile>,
}

/// Decide, per file and after planning, which sources `--skip-existing` leaves alone.
///
/// The plan covers every audited source, so dropping a file here cannot hand its name
/// to a sibling that would otherwise have collided with it: the next run, with
/// nothing to skip, plans the same names again.
///
/// A current output is skipped only when the manifest shows a run wrote it at
/// these settings. Records store the requested format label, so `--format same`
/// compares as `same` against `same`: per-file resolution happens at encode
/// time and is never recorded. An output no record names keeps the old
/// mtime-only skip, and one a record names at other settings is rebuilt.
#[allow(clippy::too_many_arguments)]
fn queue_run<'a>(
    entries: &[&'a Entry],
    planned: &[Result<PathBuf, convert::Failure>],
    skip_existing: bool,
    json: bool,
    manifest: &manifest::Manifest,
    root: &Path,
    out_dir: &Path,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    // The AVIF speed this run encodes at. Explicit like the rest of the
    // identity: the process-wide dial is main's business, not the planner's.
    avif_speed: Option<u8>,
) -> Queued<'a> {
    debug_assert_eq!(entries.len(), planned.len(), "one plan per audited source");
    let wanted = (format.label().to_string(), quality.label(), max_edge.0);
    let wanted_speed = crate::recipe::canonical_avif_speed(avif_speed);
    let wanted_recipe =
        crate::recipe::fingerprint_settings(format, quality, max_edge, wanted_speed);
    let matched = format!(
        "the output already matches {} {} {}",
        format.label(),
        quality.label(),
        max_edge.label()
    );
    let mut queued = Queued {
        entries: Vec::with_capacity(entries.len()),
        planned: Vec::with_capacity(entries.len()),
        skipped: Vec::new(),
    };
    for (entry, plan) in entries.iter().zip(planned) {
        let current = if skip_existing {
            plan.as_deref().ok().and_then(|written| {
                let bytes = current_output_bytes(&entry.path, written)?;
                Some((written, bytes))
            })
        } else {
            None
        };
        let Some((written, bytes)) = current else {
            queued.entries.push(entry);
            queued.planned.push(plan.clone());
            continue;
        };
        // A record at other settings is a stale file at this run's settings, so
        // only a matching record skips. An edited file is not the run's file at
        // all: rebuilding would eat the edit, so it keeps the legacy skip.
        let record = relative_pair(root, out_dir, &entry.path, written)
            .and_then(|(source, output)| manifest.latest(&source, &output));
        let (matches, stale) = match record {
            Some(record) if record.installed(written) => {
                let same = match &record.recipe {
                    // A fingerprinted record matches one fingerprint: any
                    // output-affecting setting changes it.
                    Some(fingerprint) => fingerprint == &wanted_recipe,
                    // Lines from before fingerprints fall back to the fields
                    // they kept, with an absent speed meaning the default.
                    None => {
                        record.format == wanted.0
                            && record.quality == wanted.1
                            && record.max_edge == wanted.2
                            && record.avif_speed == wanted_speed
                    }
                };
                // A recorded content hash beats timestamps: a same-second edit
                // with different bytes rebuilds, while identical bytes still
                // skip. Lines from before hashes keep the legacy decision.
                let source_matches = if record.source_hash.is_some() {
                    record.source_matches(&entry.path) == Some(true)
                } else {
                    true
                };
                let same = same && source_matches;
                (same, !same)
            }
            _ => (false, false),
        };
        if stale {
            queued.entries.push(entry);
            queued.planned.push(plan.clone());
            continue;
        }
        let reason = if matches {
            matched.clone()
        } else {
            "the output is not older than the source".to_string()
        };
        let written = plan.as_deref().ok().map(path_text);
        if !json {
            outln!(
                "{:<52} {:>9}  skipped, {}",
                entry.name(),
                format_bytes(bytes),
                reason
            );
        }
        queued.skipped.push(ConversionFile {
            source: path_text(&entry.path),
            status: "skipped",
            output: written.clone(),
            planned_output: written,
            source_bytes: entry.bytes,
            output_bytes: Some(bytes),
            width: None,
            height: None,
            error: None,
            warning: None,
            skipped: true,
            reason: Some(reason),
        });
    }
    queued
}

/// This source and output as manifest-relative paths, when both sit under the
/// roots the run was planned against.
fn relative_pair(
    root: &Path,
    out_dir: &Path,
    source: &Path,
    written: &Path,
) -> Option<(PathBuf, PathBuf)> {
    Some((
        source.strip_prefix(root).ok()?.to_path_buf(),
        written.strip_prefix(out_dir).ok()?.to_path_buf(),
    ))
}

/// Project what a run would write, by encoding a sample of it in memory.
///
/// The same sampling and the same projection the window's estimate uses, so a dry run
/// and the window cannot quote two different numbers for one folder. Nothing is
/// written: the samples are encoded and their lengths thrown away.
fn project_run(
    entries: &[&Entry],
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
) -> Option<(u64, usize)> {
    // `strata` reads a weight-sorted list: it takes one sample from the middle of each
    // slice and `project_total` scales that whole slice by the sample's ratio. In walk
    // order a slice mixes a 40MB photo with three thumbnails, and whichever one is
    // sampled speaks for bytes it has nothing to do with. The window sorts by weight
    // before it estimates; so does this, rather than trusting the caller's order.
    let mut entries: Vec<&Entry> = entries.to_vec();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.bytes));
    // One read of the speed dial for the whole projection, so every sample answers
    // for the same recipe the run would stamp.
    let avif_speed = crate::avif::speed();
    let weights: Vec<u64> = entries.iter().map(|entry| entry.bytes).collect();
    let slices = audit::sample_size(format).min(weights.len());
    let jobs = audit::strata(&weights, slices);
    // The window encodes its samples together, as many at once as a conversion
    // allows; a serial dry run made `--dry-run` feel like a conversion on
    // folders the window sizes in under a second. Indexed slots keep slice
    let sampled = &parking_lot::Mutex::new(vec![None; jobs.len()]);
    let next = &std::sync::atomic::AtomicUsize::new(0);
    let jobs = &jobs;
    let entries = &entries;
    let threads = convert::workers(format).min(jobs.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(move || {
                loop {
                    let job = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&(sample, slice_bytes)) = jobs.get(job) else {
                        return;
                    };
                    let entry = entries[sample];
                    // The same verdict the window and the run give: a refused
                    // sample stays out of the average and the total, so the
                    // projection never spends savings a refused file will not
                    // deliver. A backend failure is not a verdict — that sample
                    // stays unknown and borrows the average, as before.
                    let outcome = match convert::prepare(&entry.path, max_edge) {
                        Ok(prepared) => audit::sample_encode(
                            &prepared,
                            &entry.path,
                            entry.bytes,
                            format,
                            quality,
                            avif_speed,
                        ),
                        Err(convert::Failure::Failed) => audit::SampleOutcome::Unknown,
                        Err(_) => audit::SampleOutcome::Refused,
                    };
                    sampled.lock()[job] = Some((slice_bytes, outcome));
                }
            });
        }
    });
    let sampled: Vec<(u64, audit::SampleOutcome)> = sampled
        .lock()
        .iter()
        .map(|slot| slot.expect("every sample finished"))
        .collect();
    audit::project_total(&sampled).map(|(projected, counted, _)| (projected, counted))
}

/// Say what a conversion would do and what it would cost, without writing anything.
///
/// The plan is the real one, so the names reported here are the names a run would
/// write; a source whose plan was refused is named with its reason rather than
/// counted. `Format::resolve` runs here too, which is what catches `--format same`
/// over a container with no encoder and over a file whose extension lies.
///
/// The per-file refusals a dry run cannot make are the ones that need the
/// pixels of every file: an animated GIF, PNG, WebP or JPEG XL. Those still fail
/// on the real run, so a clean dry run is not a promise that every file converts.
/// What the samples prove — including a lossless request over a depth the format
/// cannot keep — stays out of the projection instead of borrowing the average.
fn dry_run_headless(
    queued: &Queued,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    json: bool,
) -> ConversionRun {
    let mut run = ConversionRun {
        before: 0,
        after: 0,
        failed: 0,
        warned: 0,
        files: Vec::with_capacity(queued.entries.len()),
        written_manifest: None,
        projected: None,
    };
    let mut writable: Vec<&Entry> = Vec::new();
    for (entry, plan) in queued.entries.iter().zip(&queued.planned) {
        // A file the encoder would refuse by name is a failure a dry run can see, and
        // reporting it as "planned" would send a caller off to look for an output that
        // was never going to exist.
        let resolved = plan
            .clone()
            .and_then(|written| format.resolve(&entry.path).map(|_| written));
        let (status, planned_output, error) = match resolved {
            Ok(written) => {
                run.before += entry.bytes;
                writable.push(entry);
                if !json {
                    outln!(
                        "{:<52} {:>9} -> {}",
                        entry.name(),
                        format_bytes(entry.bytes),
                        written.display()
                    );
                }
                ("planned", Some(path_text(&written)), None)
            }
            Err(failure) => {
                run.failed += 1;
                let reason = failure.reason();
                if !json {
                    outln!(
                        "{:<52} failed{}",
                        entry.name(),
                        reason
                            .as_deref()
                            .map(|reason| format!(": {reason}"))
                            .unwrap_or_default()
                    );
                }
                (
                    "failed",
                    None,
                    Some(reason.unwrap_or_else(|| "conversion failed".to_string())),
                )
            }
        };
        run.files.push(ConversionFile {
            source: path_text(&entry.path),
            status,
            output: None,
            planned_output,
            source_bytes: entry.bytes,
            output_bytes: None,
            width: None,
            height: None,
            error,
            warning: None,
            skipped: false,
            reason: None,
        });
    }
    run.projected = project_run(&writable, format, quality, max_edge);
    run.files
        .sort_by(|left, right| left.source.cmp(&right.source));

    if !json {
        let projection = match run.projected {
            Some((bytes, samples)) => format!(
                "projected {} from {samples} {} ({:+.0}%)",
                format_bytes(bytes),
                if samples == 1 { "sample" } else { "samples" },
                (bytes as f64 - run.before as f64) / run.before.max(1) as f64 * 100.
            ),
            None => "nothing encoded, so nothing to project".to_string(),
        };
        outln!(
            "\n{} to convert to {} at {} ({}): {}, {projection}{}",
            writable.len(),
            format.label(),
            quality.label(),
            max_edge.label(),
            format_bytes(run.before),
            run_tail(queued.skipped.len(), run.failed)
        );
        outln!("nothing written (dry run)");
    }
    run
}

/// Convert without opening a window, so the same work is scriptable and testable.
///
/// Only `queued.entries` are converted, each to the name `queue_run` kept for it. The
/// plan was made against every audited source, so a file left out of the queue still
/// holds the name it was given.
#[allow(clippy::too_many_arguments)]
fn convert_headless(
    root: &std::path::Path,
    queued: &Queued,
    destination: &convert::Destination,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    json: bool,
    progress: bool,
) -> ConversionRun {
    let out_dir = destination.out_dir;
    let entries = &queued.entries;
    let sources: Vec<PathBuf> = entries.iter().map(|entry| entry.path.clone()).collect();
    let by_path: HashMap<&Path, (&Entry, Option<&Path>)> = entries
        .iter()
        .zip(&queued.planned)
        .map(|(entry, plan)| (entry.path.as_path(), (*entry, plan.as_deref().ok())))
        .collect();

    // Lines arrive as files finish rather than in list order, which is what running
    // several at once looks like. The totals are the same either way.
    let totals = parking_lot::Mutex::new(ConversionRun {
        before: 0,
        after: 0,
        failed: 0,
        warned: 0,
        files: Vec::with_capacity(entries.len()),
        written_manifest: None,
        projected: None,
    });
    convert::convert_each(
        root,
        &sources,
        &queued.planned,
        destination,
        format,
        quality,
        max_edge,
        |source, converted| {
            let Some((entry, planned)) = by_path.get(source) else {
                return;
            };
            let mut totals = totals.lock();
            match converted {
                Ok(converted) => {
                    totals.before += entry.bytes;
                    totals.after += converted.bytes;
                    let warning = converted
                        .warning
                        .map(|warning| warning.reason().to_string());
                    if warning.is_some() {
                        totals.warned += 1;
                    }
                    let delta = entry.bytes as i64 - converted.bytes as i64;
                    let percent = delta as f64 / entry.bytes.max(1) as f64 * 100.;
                    let resized = if converted.width == entry.width {
                        String::new()
                    } else {
                        format!("  {}x{}", converted.width, converted.height)
                    };
                    let warning_note = warning
                        .as_deref()
                        .map(|reason| format!("  warning: {reason}"))
                        .unwrap_or_default();
                    if !json {
                        outln!(
                            "{:<52} {:>9} -> {:>9}  {percent:+.0}%{resized}{warning_note}",
                            entry.name(),
                            format_bytes(entry.bytes),
                            format_bytes(converted.bytes)
                        );
                    }
                    totals.files.push(ConversionFile {
                        source: path_text(source),
                        status: "converted",
                        output: Some(path_text(&converted.written)),
                        planned_output: planned.map(path_text),
                        source_bytes: entry.bytes,
                        output_bytes: Some(converted.bytes),
                        width: Some(converted.width),
                        height: Some(converted.height),
                        error: None,
                        warning,
                        skipped: false,
                        reason: None,
                    });
                }
                Err(error) => {
                    totals.failed += 1;
                    let reason = error
                        .reason()
                        .map(|reason| format!(": {reason}"))
                        .unwrap_or_default();
                    if !json {
                        outln!("{:<52} failed{reason}", entry.name());
                    }
                    totals.files.push(ConversionFile {
                        source: path_text(source),
                        status: "failed",
                        output: None,
                        planned_output: planned.map(path_text),
                        source_bytes: entry.bytes,
                        output_bytes: None,
                        width: None,
                        height: None,
                        error: Some(
                            error
                                .reason()
                                .unwrap_or_else(|| "conversion failed".to_string()),
                        ),
                        warning: None,
                        skipped: false,
                        reason: None,
                    });
                }
            }
            if progress {
                let finished = totals.files.last().map_or("", |file| file.status);
                eprintln!(
                    "[{}/{}] {} {finished}",
                    totals.files.len(),
                    entries.len(),
                    source.strip_prefix(root).unwrap_or(source).display()
                );
            }
        },
    );
    let mut totals = totals.into_inner();
    // Skipped files report alongside converted and failed ones: the text
    // lines already name them, and the JSON files array must show every
    // file's outcome in one place. The sort below orders the merger.
    totals.files.extend(queued.skipped.iter().cloned());
    totals
        .files
        .sort_by(|left, right| left.source.cmp(&right.source));
    // Each file appended its own line as it landed; this only names the file.
    let record = manifest::path(out_dir);
    totals.written_manifest = record.is_file().then_some(record);

    if !json {
        let growth = totals.after > totals.before;
        let delta = totals.before.abs_diff(totals.after);
        let percent = delta as f64 / totals.before.max(1) as f64 * 100.;
        let warned_tail = match totals.warned {
            0 => String::new(),
            1 => ", 1 flattened onto white".to_string(),
            count => format!(", {count} flattened onto white"),
        };
        outln!(
            "\n{} converted to {} at {} ({}): {} -> {}, {} {} ({percent:.0}%){}{warned_tail}",
            entries.len() - totals.failed,
            format.label(),
            quality.label(),
            max_edge.label(),
            format_bytes(totals.before),
            format_bytes(totals.after),
            if growth { "grew" } else { "saved" },
            format_bytes(delta),
            run_tail(queued.skipped.len(), totals.failed)
        );
        if entries.len() - totals.failed > 0 {
            outln!("written to {}", out_dir.display());
            if let Some(backups) = destination.backups {
                outln!(
                    "originals moved to {}; press restore {} puts them back",
                    backups.display(),
                    root.display()
                );
            }
        }
    }
    totals
}

#[derive(Serialize)]
struct HandoffMappingSummary {
    path_match: usize,
    candidate: usize,
    ambiguous: usize,
    unmatched: usize,
    out_of_scope: usize,
}

#[derive(Serialize)]
struct HandoffLocalSummary {
    local_match: usize,
    differs: usize,
    missing: usize,
    ambiguous: usize,
    /// Resources the check never looked for. A summary of matches alone
    /// would read as a complete checklist when it is not.
    not_checked: usize,
}

/// Where one scan happened, in the vocabulary of the flag that asked for it.
const SOURCE_SCAN: &str = "source_root";
const LOCAL_CHECK_SCAN: &str = "local_check_root";

/// What one header-only walk could not read, kept beside the results it
/// shortened and tagged with the root it came from. Names are bounded like a
/// mapping's choices — past `MAX_SHOWN_CHOICES` the omission count travels
/// instead of the paths — so a diagnostic never turns the report into a
/// directory listing. Files excluded by design are counted apart and are not
/// failures: no decoder is claimed for them here.
#[derive(Serialize)]
struct HandoffScanDiagnostics {
    root: String,
    scope: &'static str,
    /// Files that look like images by extension and would not decode.
    unreadable: Vec<String>,
    unreadable_total: usize,
    unreadable_omitted: usize,
    /// Directories the walk could not enter: every count beside them is short.
    walk_errors: Vec<String>,
    walk_errors_total: usize,
    walk_errors_omitted: usize,
    /// Always 0, kept for schema 1 readers like `camera_raw_skipped`.
    excluded_raw: usize,
    excluded_heic: usize,
    excluded_packages: usize,
    /// False when anything above could not be read or entered, which makes
    /// every result beside it provisional: a competing file may be unseen.
    complete: bool,
}

/// Sorted names up to the shared bound, with however many were left out.
fn bounded_paths(paths: &[PathBuf]) -> (Vec<String>, usize) {
    let mut names = sorted_paths(paths);
    let omitted = names.len().saturating_sub(handoff::MAX_SHOWN_CHOICES);
    names.truncate(handoff::MAX_SHOWN_CHOICES);
    (names, omitted)
}

fn scan_diagnostics(
    root: &Path,
    scope: &'static str,
    scanned: &scan::Scan,
) -> HandoffScanDiagnostics {
    let (unreadable, unreadable_omitted) = bounded_paths(&scanned.unreadable);
    let (walk_errors, walk_errors_omitted) = bounded_paths(&scanned.walk_errors);
    HandoffScanDiagnostics {
        root: path_text(root),
        scope,
        unreadable,
        unreadable_total: scanned.unreadable.len(),
        unreadable_omitted,
        walk_errors,
        walk_errors_total: scanned.walk_errors.len(),
        walk_errors_omitted,
        excluded_raw: 0,
        excluded_heic: scanned.skipped_heic,
        excluded_packages: scanned.skipped_packages,
        complete: scanned.unreadable.is_empty() && scanned.walk_errors.is_empty(),
    }
}

#[derive(Serialize)]
struct HandoffReport {
    schema_version: u32,
    command: &'static str,
    file: String,
    task: String,
    resources: usize,
    warnings: Vec<String>,
    pending: handoff::PendingHandoff,
    /// The mapped root, absent when the report was only validated.
    root: Option<String>,
    /// One entry per resource, in report order. Candidates need explicit
    /// confirmation before anything converts them.
    mappings: Option<Vec<handoff::Mapping>>,
    summary: Option<HandoffMappingSummary>,
    /// The second local folder checked, absent without `--deployed`. The
    /// flag keeps its spelling; the fields say what was actually read, and
    /// `local_evidence_scope` says how far the result reaches.
    local_root: Option<String>,
    local_checks: Option<Vec<handoff::LocalCheck>>,
    local_summary: Option<HandoffLocalSummary>,
    local_evidence_scope: Option<&'static str>,
    /// One entry per folder actually walked, empty when the report was only
    /// validated. These are this run's filesystem diagnostics; `pending`
    /// stays exactly what the producer sent and never acquires them.
    scans: Vec<HandoffScanDiagnostics>,
}

fn handoff_report(
    target: &Path,
    pending: &handoff::PendingHandoff,
    mapped: Option<(&PathBuf, &Vec<handoff::Mapping>)>,
    local: Option<(&PathBuf, &Vec<handoff::LocalCheck>)>,
    scans: Vec<HandoffScanDiagnostics>,
) -> HandoffReport {
    let (root, mappings, summary) = match mapped {
        None => (None, None, None),
        Some((root, mappings)) => {
            let mut summary = HandoffMappingSummary {
                path_match: 0,
                candidate: 0,
                ambiguous: 0,
                unmatched: 0,
                out_of_scope: 0,
            };
            for mapping in mappings {
                match mapping.verdict {
                    handoff::Verdict::PathMatch => summary.path_match += 1,
                    handoff::Verdict::Candidate => summary.candidate += 1,
                    handoff::Verdict::Ambiguous => summary.ambiguous += 1,
                    handoff::Verdict::Unmatched => summary.unmatched += 1,
                    handoff::Verdict::OutOfScope => summary.out_of_scope += 1,
                }
            }
            (Some(path_text(root)), Some(mappings.clone()), Some(summary))
        }
    };
    let (local_root, local_checks, local_summary, local_evidence_scope) = match local {
        None => (None, None, None, None),
        Some((root, checks)) => {
            let mut summary = HandoffLocalSummary {
                local_match: 0,
                differs: 0,
                missing: 0,
                ambiguous: 0,
                not_checked: 0,
            };
            for check in checks {
                match check.status {
                    handoff::LocalCheckStatus::LocalMatch => summary.local_match += 1,
                    handoff::LocalCheckStatus::Differs => summary.differs += 1,
                    handoff::LocalCheckStatus::Missing => summary.missing += 1,
                    handoff::LocalCheckStatus::Ambiguous => summary.ambiguous += 1,
                    handoff::LocalCheckStatus::NotChecked => summary.not_checked += 1,
                }
            }
            (
                Some(path_text(root)),
                Some(checks.clone()),
                Some(summary),
                Some(handoff::LOCAL_EVIDENCE_SCOPE),
            )
        }
    };
    HandoffReport {
        schema_version: 1,
        command: "handoff",
        file: path_text(target),
        task: pending.handoff.task.clone(),
        resources: pending.handoff.resources.len(),
        warnings: pending.warnings.clone(),
        pending: pending.clone(),
        root,
        mappings,
        summary,
        local_root,
        local_checks,
        local_summary,
        local_evidence_scope,
        scans,
    }
}

/// The validated task, briefly: warnings are diagnostics, so they go to
/// stderr beside the summary rather than into the task listing. With a
/// mapped root every resource gets one verdict line; candidates name the
/// file they resemble without claiming it. Local-check lines follow the same
/// shape under a heading that states how far they reach, and open findings
/// stay listed as page work, never as closed items. Each walked root reports
/// what it could not read directly under its own heading, so a short scan is
/// never invisible beside the results it shortened.
fn print_handoff(
    target: &Path,
    pending: &handoff::PendingHandoff,
    mapped: Option<(&PathBuf, &Vec<handoff::Mapping>)>,
    local: Option<(&PathBuf, &Vec<handoff::LocalCheck>)>,
    scans: &[HandoffScanDiagnostics],
) {
    outln!(
        "{}: task {} from {}: {} resources",
        target.display(),
        pending.handoff.task,
        pending.handoff.producer,
        pending.handoff.resources.len()
    );
    if let Some((root, mappings)) = mapped {
        outln!("mapped against {}", root.display());
        if let Some(diagnostics) = scans.iter().find(|scan| scan.scope == SOURCE_SCAN) {
            print_scan_diagnostics(diagnostics);
        }
        for mapping in mappings {
            let detail = mapping.paths.first().map(String::as_str).unwrap_or("-");
            outln!(
                "{} {}: {}",
                handoff::verdict_word(mapping.verdict),
                mapping.id,
                detail
            );
            for note in &mapping.notes {
                outln!("  note: {note}");
            }
        }
    }
    if let Some((root, checks)) = local {
        outln!("local file check under {}", root.display());
        outln!("  scope: {}", handoff::LOCAL_EVIDENCE_SCOPE);
        if let Some(diagnostics) = scans.iter().find(|scan| scan.scope == LOCAL_CHECK_SCAN) {
            print_scan_diagnostics(diagnostics);
        }
        for check in checks {
            let detail = check.paths.first().map(String::as_str).unwrap_or("-");
            outln!(
                "{} {}: {}",
                local_status_word(check.status),
                check.id,
                detail
            );
            for note in &check.notes {
                outln!("  note: {note}");
            }
        }
        // Every reported resource keeps its findings here, including one the
        // check never looked for: an unmatched image's page work is still open.
        // They are the producer's observations, listed as items, never as
        // instructions to carry out.
        let mut findings: Vec<&str> = pending
            .handoff
            .resources
            .iter()
            .flat_map(|resource| resource.findings.iter().map(String::as_str))
            .collect();
        findings.sort_unstable();
        findings.dedup();
        if !findings.is_empty() {
            outln!("open findings (page work, not closed here):");
            for finding in findings {
                outln!("  - {finding}");
            }
        }
    }
    for warning in &pending.warnings {
        eprintln!("press: handoff warning: {warning}");
    }
}

fn local_status_word(status: handoff::LocalCheckStatus) -> &'static str {
    match status {
        handoff::LocalCheckStatus::LocalMatch => "local_match",
        handoff::LocalCheckStatus::Differs => "differs",
        handoff::LocalCheckStatus::Missing => "missing",
        handoff::LocalCheckStatus::Ambiguous => "ambiguous",
        handoff::LocalCheckStatus::NotChecked => "not_checked",
    }
}

/// A scan's own shortfalls, printed under the heading of the root they belong
/// to. A complete walk with nothing excluded prints nothing.
fn print_scan_diagnostics(diagnostics: &HandoffScanDiagnostics) {
    if !diagnostics.complete {
        outln!(
            "  scan incomplete: {} would not decode, {} could not be entered",
            diagnostics.unreadable_total,
            diagnostics.walk_errors_total
        );
        for path in &diagnostics.unreadable {
            outln!("    would not decode: {path}");
        }
        if diagnostics.unreadable_omitted > 0 {
            outln!(
                "    …and {} more that would not decode",
                diagnostics.unreadable_omitted
            );
        }
        for path in &diagnostics.walk_errors {
            outln!("    could not enter: {path}");
        }
        if diagnostics.walk_errors_omitted > 0 {
            outln!(
                "    …and {} more that could not be entered",
                diagnostics.walk_errors_omitted
            );
        }
    }
    if diagnostics.excluded_heic + diagnostics.excluded_packages > 0 {
        outln!(
            "  excluded by design, not read here: {} heic, {} packages",
            diagnostics.excluded_heic,
            diagnostics.excluded_packages
        );
    }
}

/// One failed row per scanned target, sharing the single reason the destination
/// never established. A refusal is a run-level failure, so the report still
/// names every target instead of failing the folder silently.
fn refused_files(scanned: &scan::Scan, reason: &str) -> Vec<ConversionFile> {
    let mut files: Vec<ConversionFile> = scanned
        .entries
        .iter()
        .map(|entry| ConversionFile {
            source: path_text(&entry.path),
            status: "failed",
            output: None,
            planned_output: None,
            source_bytes: entry.bytes,
            output_bytes: None,
            width: None,
            height: None,
            error: Some(reason.to_string()),
            warning: None,
            skipped: false,
            reason: None,
        })
        .collect();
    files.sort_by(|left, right| left.source.cmp(&right.source));
    files
}

/// The report for a destination that never established: a null output plus the
/// run-level error, with counts that agree with the refused files. Schema 2 is
/// when `output` went nullable and `error` arrived; readers must not read a
/// concrete output path off an older refused document.
#[allow(clippy::too_many_arguments)]
fn refused_report(
    target: &Path,
    scanned: &scan::Scan,
    scope: Option<bool>,
    dry_run: bool,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    reason: &str,
) -> ConversionReport {
    let files = refused_files(scanned, reason);
    ConversionReport {
        schema_version: 2,
        command: "convert",
        target: path_text(target),
        output: None,
        error: Some(reason.to_string()),
        dry_run,
        subfolders: scope,
        options: ConversionOptions {
            format: format.label(),
            quality: quality.0,
            max_edge: max_edge.0,
        },
        scan: ScanSummary::from_scan(scanned),
        summary: ConversionSummary {
            attempted: scanned.entries.len(),
            converted: 0,
            failed: files.len(),
            skipped: 0,
            source_bytes: 0,
            output_bytes: 0,
            grew: false,
            changed_bytes: 0,
            projected_bytes: None,
            projected_samples: None,
        },
        manifest: None,
        backup: None,
        files,
        targets: None,
        unreadable: sorted_paths(&scanned.unreadable),
        walk_errors: sorted_paths(&scanned.walk_errors),
    }
}

/// A destination that never established ends the process with a truthful report
/// instead of a bare stderr line. Text names each refused target and the
/// destination; JSON carries the refusal document. Always exits nonzero, even
/// when the scan found nothing to refuse.
#[allow(clippy::too_many_arguments)]
fn refused_headless(
    target: &Path,
    scanned: &scan::Scan,
    scope: Option<bool>,
    dry_run: bool,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    destination: &settings::Output,
    reason: &str,
    json: bool,
) -> ! {
    if !json {
        for entry in &scanned.entries {
            outln!("{:<52} failed: {reason}", entry.name());
        }
        eprintln!(
            "press: could not use output {}: {reason}",
            destination.label()
        );
    } else {
        let report = refused_report(
            target, scanned, scope, dry_run, format, quality, max_edge, reason,
        );
        if let Err(error) = write_json(&report) {
            eprintln!("press: could not write JSON: {error}");
            std::process::exit(1);
        }
    }
    std::process::exit(2);
}

/// Personal saves first, built-ins as fallback: a saved recipe with a
/// built-in id is the user overriding the default, not a collision.
fn target_library() -> Vec<crate::recipe::Recipe> {
    let mut library = Vec::new();
    if let Some(dir) = crate::recipe::dir() {
        let (mut saved, _) = crate::recipe::list(&dir);
        library.append(&mut saved);
    }
    library.extend(crate::recipe::Recipe::builtins());
    library
}

/// One section's summary from its queue and run, with the same arithmetic
/// as the single-target report: only re-encoded bytes count as output.
fn target_summary(
    attempted: usize,
    queued: &Queued,
    run: &ConversionRun,
    dry_run: bool,
) -> ConversionSummary {
    ConversionSummary {
        attempted,
        converted: if dry_run {
            0
        } else {
            queued.entries.len() - run.failed
        },
        failed: run.failed,
        skipped: queued.skipped.len(),
        source_bytes: run.before,
        output_bytes: if dry_run { 0 } else { run.after },
        grew: !dry_run && run.after > run.before,
        changed_bytes: if dry_run {
            0
        } else {
            run.before.abs_diff(run.after)
        },
        projected_bytes: run.projected.map(|(bytes, _)| bytes),
        projected_samples: run.projected.map(|(_, samples)| samples),
    }
}

/// One `convert` per `--target`: the same plan/queue/convert pipeline with
/// each target's recipe settings under its own namespace. Recipes resolve
/// before anything converts, so a missing recipe fails the run instead of
/// one sibling; a failed target never touches its siblings' outputs. Each
/// target owns its manifest, so refingerprinting and skip decisions stay
/// independent across namespaces.
#[allow(clippy::too_many_arguments)]
fn convert_targets(
    target: &Path,
    scanned: &scan::Scan,
    scope: Option<bool>,
    args: &Args,
    root: &Path,
    out_dir: &Path,
    unread: usize,
    job: Option<&crate::job::Job>,
    names: &std::collections::HashMap<PathBuf, Vec<String>>,
) -> ! {
    let library = target_library();
    let job_targets = cli_targets(args, job);
    let refuse = |message: String| -> ! { command_error("convert", message, args.json, 2) };
    if args.explicit_settings && job_targets.iter().any(|target| target.recipe.is_some()) {
        refuse(
            "targets carry their own recipes: explicit conversion options need a plain convert"
                .into(),
        );
    }
    if let Err(message) = crate::job::validate_target_namespaces(&job_targets) {
        refuse(message);
    }
    let prepared = match crate::job::prepare_targets(&job_targets, &library) {
        Ok(prepared) => prepared,
        Err(message) => refuse(message),
    };
    let all: Vec<&Entry> = scanned.entries.iter().collect();
    let sources: Vec<PathBuf> = scanned
        .entries
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    let (audited, row_sources, chosen) = named_rows(&all, names);
    let mut sections = Vec::new();
    let ambient_speed = avif::configured_speed();
    for prepared in &prepared {
        // A bare target runs the current settings; the CLI always names a
        // recipe, so this only fires for future callers.
        let (format, quality, max_edge, speed) = prepared.recipe.as_ref().map_or(
            (
                args.format,
                args.quality,
                args.max_edge,
                avif::configured_speed(),
            ),
            |recipe| recipe.effective(),
        );
        // Each target is an independent run. A pinned recipe speed must reach
        // the process-wide encoder, while an unpinned target restores the
        // ambient setting instead of inheriting its sibling's dial.
        let target_speed = speed.or(ambient_speed);
        avif::set_speed(target_speed.unwrap_or(avif::DEFAULT_SPEED));
        let out_t = out_dir.join(&prepared.out);
        if !args.json {
            outln!("target {} -> {}", prepared.id, out_t.display());
        }
        let recorded_t = manifest::load(&out_t);
        let destination_t = convert::Destination {
            out_dir: &out_t,
            backups: None,
            manifest: &recorded_t,
        };
        let planned_t = convert::plan_outputs_named(
            root,
            &row_sources,
            &sources,
            &destination_t,
            format,
            &chosen,
        );
        // `configured_speed` is the manifest representation. An explicit
        // default speed is equivalent to no setting, so use the normalized
        // value after setting the process-wide encoder dial.
        let configured_speed = avif::configured_speed();
        let queued_t = queue_run(
            &audited,
            &planned_t,
            args.skip_existing,
            args.json,
            &recorded_t,
            root,
            &out_t,
            format,
            quality,
            max_edge,
            configured_speed,
        );
        let mut run_t = if args.dry_run {
            dry_run_headless(&queued_t, format, quality, max_edge, args.json)
        } else {
            convert_headless(
                root,
                &queued_t,
                &destination_t,
                format,
                quality,
                max_edge,
                args.json,
                args.progress,
            )
        };
        run_t
            .files
            .sort_by(|left, right| left.source.cmp(&right.source));
        sections.push(TargetSection {
            recipe: prepared.id.clone(),
            out: path_text(&out_t),
            manifest: run_t.written_manifest.as_deref().map(path_text),
            options: ConversionOptions {
                format: format.label(),
                quality: quality.0,
                max_edge: max_edge.0,
            },
            summary: target_summary(audited.len(), &queued_t, &run_t, args.dry_run),
            files: std::mem::take(&mut run_t.files),
        });
    }
    let mut files: Vec<ConversionFile> = sections
        .iter()
        .flat_map(|section| section.files.clone())
        .collect();
    files.sort_by(|left, right| left.source.cmp(&right.source));
    let mut summary = ConversionSummary {
        attempted: 0,
        converted: 0,
        failed: 0,
        skipped: 0,
        source_bytes: 0,
        output_bytes: 0,
        grew: false,
        changed_bytes: 0,
        projected_bytes: None,
        projected_samples: None,
    };
    for section in &sections {
        let section = &section.summary;
        summary.attempted += section.attempted;
        summary.converted += section.converted;
        summary.failed += section.failed;
        summary.skipped += section.skipped;
        summary.source_bytes += section.source_bytes;
        summary.output_bytes += section.output_bytes;
        summary.changed_bytes += section.changed_bytes;
        summary.projected_bytes = summary
            .projected_bytes
            .map_or(section.projected_bytes, |total| {
                Some(total + section.projected_bytes.unwrap_or(0))
            });
        summary.projected_samples = summary
            .projected_samples
            .map_or(section.projected_samples, |total| {
                Some(total + section.projected_samples.unwrap_or(0))
            });
    }
    summary.grew = summary.output_bytes > summary.source_bytes;
    let failed = summary.failed;
    if args.json {
        let report = ConversionReport {
            schema_version: 2,
            command: "convert",
            target: path_text(target),
            output: Some(path_text(out_dir)),
            error: None,
            dry_run: args.dry_run,
            subfolders: scope,
            options: ConversionOptions {
                format: args.format.label(),
                quality: args.quality.0,
                max_edge: args.max_edge.0,
            },
            scan: ScanSummary::from_scan(scanned),
            manifest: None,
            backup: None,
            targets: Some(sections),
            summary,
            files,
            unreadable: sorted_paths(&scanned.unreadable),
            walk_errors: sorted_paths(&scanned.walk_errors),
        };
        if let Err(error) = write_json(&report) {
            eprintln!("press: could not write JSON: {error}");
            std::process::exit(1);
        }
    }
    std::process::exit(if failed + unread == 0 { 0 } else { 1 });
}

/// The run's targets: `--target` specs, each resolving its recipe for this run
/// only, or else the `--job`'s saved targets with their pinned snapshots.
fn cli_targets(args: &Args, job: Option<&crate::job::Job>) -> Vec<crate::job::JobTarget> {
    if args.targets.is_empty() {
        return job.map(|job| job.targets.clone()).unwrap_or_default();
    }
    args.targets
        .iter()
        .map(|spec| crate::job::JobTarget {
            id: spec.recipe.clone(),
            name: spec.recipe.clone(),
            recipe: Some(spec.recipe.clone()),
            recipe_snapshot: None,
            out: spec.out.clone(),
        })
        .collect()
}

fn saved_plan_targets(
    args: &Args,
    job: Option<&crate::job::Job>,
) -> Result<Vec<saved_plan::TargetInput>, String> {
    // A headless command runs on `Settings::default()`, never on the settings
    // file. Reading that file here would put a speed in the plan's recipe
    // fingerprint that `press convert` on the same machine never uses, and the
    // two would then refuse each other's outputs over a number that changes no
    // bytes at all outside AVIF.
    let configured_speed = args.avif_speed.map(|speed| speed.min(10));
    let job_targets = cli_targets(args, job);
    if job_targets.is_empty() {
        return Ok(vec![saved_plan::TargetInput {
            id: "default".into(),
            out: String::new(),
            recipe: saved_plan::EffectiveRecipe::from_settings(
                args.format,
                args.quality,
                args.max_edge,
                configured_speed,
            ),
        }]);
    }
    if args.explicit_settings && job_targets.iter().any(|target| target.recipe.is_some()) {
        return Err(
            "targets carry their own recipes: explicit conversion options need a plain plan".into(),
        );
    }
    crate::job::validate_target_namespaces(&job_targets)?;
    let library = target_library();
    let prepared = crate::job::prepare_targets(&job_targets, &library)?;
    prepared
        .into_iter()
        .map(|target| {
            // A job target that names no recipe runs the command's settings.
            let (format, quality, max_edge, speed) = target
                .recipe
                .map_or((args.format, args.quality, args.max_edge, None), |recipe| {
                    recipe.effective()
                });
            Ok(saved_plan::TargetInput {
                id: target.id,
                out: saved_plan::portable_relative(&target.out)?,
                recipe: saved_plan::EffectiveRecipe::from_settings(
                    format,
                    quality,
                    max_edge,
                    speed.or(configured_speed),
                ),
            })
        })
        .collect()
}

/// The two roots a saved-plan command binds, each resolved as what it really is.
///
/// The source folder is asked of the filesystem rather than of the path string.
/// `scan::canonical_boundary` folds `..` lexically because it also has to name
/// destinations that do not exist yet; a source folder is not one of those. It
/// is here now, and `link/..` is the parent of what the link points at, which
/// is the folder the kernel opens and the only one whose files a plan may go on
/// to hash, name relatively and convert.
fn saved_plan_context(source: &Path, output: &Path) -> Result<(PathBuf, PathBuf), String> {
    let resolved = std::fs::canonicalize(source).map_err(|error| {
        format!(
            "saved plan source {} cannot be established: {error}",
            source.display()
        )
    })?;
    if !resolved.is_dir() {
        return Err(format!(
            "saved plan source {} is not a folder",
            source.display()
        ));
    }
    let destination = settings::Output::Folder(output.to_path_buf());
    let context = destination.context(&resolved)?;
    Ok((resolved, context.output_root().to_path_buf()))
}

fn saved_plan_scan(source: &Path, output: &Path, subfolders: bool) -> Result<scan::Scan, String> {
    if subfolders {
        Ok(scan::scan(source, output))
    } else {
        scan::browse(source, output)
            .map(|browse| browse.scan)
            .map_err(|error| {
                format!(
                    "saved plan source {} cannot be read: {error}",
                    source.display()
                )
            })
    }
}

/// The rules a saved-plan command was given, parsed through the shared bounded
/// reader. A plan records only which snapshot it was reviewed against, so the
/// document itself has to arrive again with every command that uses it.
fn saved_plan_requirements(
    args: &Args,
) -> Result<Option<requirements::RequirementsSnapshot>, String> {
    args.requirements_file
        .as_deref()
        .map(requirements::parse_file)
        .transpose()
}

/// A refusal before the work: with `--json`, one document naming the command and
/// the error, so a caller that parses stdout never has to scrape stderr instead.
fn command_error(command: &str, error: String, json: bool, code: i32) -> ! {
    if json {
        let report = serde_json::json!({
            "schema_version": 1,
            "command": command,
            "status": "failed",
            "error": error,
        });
        if let Err(write_error) = write_json_with_code(&report, code) {
            eprintln!("press: could not write JSON: {write_error}");
            std::process::exit(1);
        }
    } else {
        eprintln!("press: {error}");
    }
    std::process::exit(code)
}

/// The saved job `--job` names, from the same library the window saves to.
fn saved_job(id: &str) -> Result<crate::job::Job, String> {
    let dir = crate::job::dir().ok_or("no config folder resolves, so no saved jobs exist")?;
    crate::job::load(&dir, id)
}

/// The job's output names keyed by canonical source path. A job records the
/// window's paths; the command line may reach the same files another way.
fn job_names(job: &crate::job::Job) -> std::collections::HashMap<PathBuf, Vec<String>> {
    crate::job::output_names(job)
        .into_iter()
        .map(|(path, stems)| (std::fs::canonicalize(&path).unwrap_or(path), stems))
        .collect()
}

/// One row per output: an entry the job does not name once, an entry it
/// names under several roles once per name.
fn named_rows<'a>(
    entries: &[&'a Entry],
    names: &std::collections::HashMap<PathBuf, Vec<String>>,
) -> (Vec<&'a Entry>, Vec<PathBuf>, Vec<Option<String>>) {
    let mut rows = Vec::with_capacity(entries.len());
    let mut sources = Vec::with_capacity(entries.len());
    let mut chosen = Vec::with_capacity(entries.len());
    for entry in entries {
        let key = std::fs::canonicalize(&entry.path).unwrap_or_else(|_| entry.path.clone());
        match names.get(&key) {
            Some(stems) => {
                for stem in stems {
                    rows.push(*entry);
                    sources.push(entry.path.clone());
                    chosen.push(Some(stem.clone()));
                }
            }
            None => {
                rows.push(*entry);
                sources.push(entry.path.clone());
                chosen.push(None);
            }
        }
    }
    (rows, sources, chosen)
}

/// `press job list` and `press job show <id>`: what the window's product sets
/// hold, for an agent that cannot see the rail. Read-only.
fn job_headless(args: &Args) -> ! {
    let refuse = |message: String| -> ! { command_error("job", message, args.json, 2) };
    let Some(dir) = crate::job::dir() else {
        refuse("no config folder resolves, so no saved jobs exist".into());
    };
    if args.job_verb.as_deref() == Some("list") {
        let (jobs, skipped) = crate::job::list(&dir);
        if args.json {
            let rows: Vec<_> = jobs
                .iter()
                .map(|job| {
                    serde_json::json!({
                        "id": job.id,
                        "name": job.name,
                        "revision": job.revision,
                        "source_roots": job.source_roots.iter().map(|root| path_text(root)).collect::<Vec<_>>(),
                        "products": job.products.len(),
                        "targets": job.targets.len(),
                    })
                })
                .collect();
            let report = serde_json::json!({
                "schema_version": 1,
                "command": "job",
                "verb": "list",
                "jobs": rows,
                "skipped": skipped,
            });
            if let Err(error) = write_json(&report) {
                eprintln!("press: could not write JSON: {error}");
                std::process::exit(1);
            }
        } else {
            if jobs.is_empty() {
                outln!("no saved jobs");
            }
            for job in &jobs {
                outln!(
                    "{}  {} · {} products · {} targets",
                    job.id,
                    job.name,
                    job.products.len(),
                    job.targets.len()
                );
            }
            for path in &skipped {
                outln!("skipped unreadable job file {path}");
            }
        }
        std::process::exit(0);
    }
    let id = args.job_name.as_deref().unwrap_or_default();
    let job = crate::job::load(&dir, id).unwrap_or_else(|message| refuse(message));
    let names = crate::job::output_names(&job);
    // ponytail: views resolve against the job's first source root, which is
    // the only one the window ever records; a multi-root job reads the rest
    // as missing until the window learns to record more.
    let root = job.source_roots.first().cloned().unwrap_or_default();
    let role_status = |status: crate::job::RoleStatus| match status {
        crate::job::RoleStatus::Ready => "ready",
        crate::job::RoleStatus::Stale => "changed",
        crate::job::RoleStatus::Missing => "missing",
        crate::job::RoleStatus::Unmapped => "unmapped",
    };
    let source_status = |status: crate::job::SourceStatus| match status {
        crate::job::SourceStatus::Fresh => "ready",
        crate::job::SourceStatus::Stale => "changed",
        crate::job::SourceStatus::Missing => "missing",
    };
    let products: Vec<_> = job
        .products
        .iter()
        .map(|product| {
            let states = crate::job::resolve_product(product, &root);
            let complete = !states.iter().any(|state| {
                state.required
                    && matches!(
                        state.status,
                        crate::job::RoleStatus::Unmapped | crate::job::RoleStatus::Missing
                    )
            });
            let roles: Vec<_> = product
                .roles
                .iter()
                .zip(&states)
                .map(|(role, state)| {
                    let files: Vec<_> = state
                        .sources
                        .iter()
                        .map(|source| {
                            serde_json::json!({
                                "path": path_text(&source.path),
                                "status": source_status(source.status),
                                "outputs": names.get(&source.path).cloned().unwrap_or_default(),
                            })
                        })
                        .collect();
                    serde_json::json!({
                        "id": role.id,
                        "label": role.label,
                        "required": role.required,
                        "status": role_status(state.status),
                        "files": files,
                    })
                })
                .collect();
            serde_json::json!({
                "id": product.id,
                "name": product.name,
                "sku_hint": product.sku_hint,
                "complete": complete,
                "roles": roles,
            })
        })
        .collect();
    let targets: Vec<_> = job
        .targets
        .iter()
        .map(|target| {
            serde_json::json!({
                "id": target.id,
                "name": target.name,
                "recipe": target.recipe,
                "out": path_text(&target.out),
            })
        })
        .collect();
    if args.json {
        let report = serde_json::json!({
            "schema_version": 1,
            "command": "job",
            "verb": "show",
            "job": {
                "id": job.id,
                "name": job.name,
                "revision": job.revision,
                "source_roots": job.source_roots.iter().map(|root| path_text(root)).collect::<Vec<_>>(),
                "targets": targets,
                "products": products,
            },
        });
        if let Err(error) = write_json(&report) {
            eprintln!("press: could not write JSON: {error}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    outln!("{} · {} (revision {})", job.id, job.name, job.revision);
    for root in &job.source_roots {
        outln!("source {}", root.display());
    }
    for target in &job.targets {
        outln!(
            "target {} -> {} ({})",
            target.id,
            target.out.display(),
            target.recipe.as_deref().unwrap_or("current settings")
        );
    }
    for product in &products {
        let complete = product["complete"].as_bool().unwrap_or(false);
        outln!(
            "{} {}{}",
            product["sku_hint"]
                .as_str()
                .filter(|sku| !sku.is_empty())
                .unwrap_or("-"),
            product["name"].as_str().unwrap_or_default(),
            if complete {
                ""
            } else {
                " · missing a required view"
            }
        );
        for role in product["roles"].as_array().into_iter().flatten() {
            let files = role["files"].as_array().map_or(0, Vec::len);
            outln!(
                "  {}{}: {} · {} file{}",
                role["id"].as_str().unwrap_or_default(),
                if role["required"].as_bool() == Some(true) {
                    " (required)"
                } else {
                    ""
                },
                role["status"].as_str().unwrap_or_default(),
                files,
                if files == 1 { "" } else { "s" }
            );
        }
    }
    std::process::exit(0);
}

fn saved_plan_error(command: &'static str, error: String, json: bool, code: i32) -> ! {
    if json {
        command_error(command, error, json, code)
    }
    eprintln!("press: {command}: {error}");
    std::process::exit(code)
}

fn saved_plan_headless(args: &Args) -> i32 {
    match args.command {
        Command::Plan => {
            let source_arg = args
                .plan_root
                .as_deref()
                .expect("parser requires plan root");
            let output_arg = args.output.as_deref().expect("parser requires plan output");
            let plan_path = args
                .plan_file
                .as_deref()
                .expect("parser requires plan file");
            let (source, output) = match saved_plan_context(source_arg, output_arg) {
                Ok(binding) => binding,
                Err(error) => saved_plan_error("plan", error, args.json, 2),
            };
            let scanned = match saved_plan_scan(&source, &output, args.subfolders) {
                Ok(scanned) => scanned,
                Err(error) => saved_plan_error("plan", error, args.json, 2),
            };
            let job = match args.job.as_deref().map(saved_job).transpose() {
                Ok(job) => job,
                Err(error) => saved_plan_error("plan", error, args.json, 2),
            };
            let names = job.as_ref().map(job_names).unwrap_or_default();
            let targets = match saved_plan_targets(args, job.as_ref()) {
                Ok(targets) => targets,
                Err(error) => saved_plan_error("plan", error, args.json, 2),
            };
            let requirements = match saved_plan_requirements(args) {
                Ok(requirements) => requirements,
                Err(error) => saved_plan_error("plan", error, args.json, 2),
            };
            let plan = match saved_plan::build(
                &source,
                &output,
                &scanned.entries,
                scanned.unreadable.len() + scanned.walk_errors.len(),
                targets,
                requirements.as_ref(),
                &names,
            ) {
                Ok(plan) => plan,
                Err(error) => saved_plan_error("plan", error, args.json, 2),
            };
            if let Err(error) = saved_plan::save_new(plan_path, &plan) {
                saved_plan_error("plan", error, args.json, 2);
            }
            if args.json {
                let report = serde_json::json!({
                    "schema_version": saved_plan::SCHEMA_VERSION,
                    "command": "plan",
                    "status": "planned",
                    "plan": plan,
                });
                if let Err(error) = write_json(&report) {
                    eprintln!("press: could not write JSON: {error}");
                    return 1;
                }
            } else {
                outln!(
                    "saved {} with {} sources and {} targets",
                    plan.plan_id,
                    plan.sources.len(),
                    plan.targets.len()
                );
            }
            0
        }
        Command::Execute | Command::Reconcile => {
            let command = command_name(args.command);
            let plan_path = args.root.as_deref().expect("parser requires plan path");
            let source_arg = args
                .plan_root
                .as_deref()
                .expect("parser requires plan root");
            let output_arg = args.output.as_deref().expect("parser requires plan output");
            let (source, output) = match saved_plan_context(source_arg, output_arg) {
                Ok(binding) => binding,
                Err(error) => saved_plan_error(command, error, args.json, 2),
            };
            let requirements = match saved_plan_requirements(args) {
                Ok(requirements) => requirements,
                Err(error) => saved_plan_error(command, error, args.json, 2),
            };
            let requirements = requirements.as_ref();
            let result = if args.command == Command::Execute {
                let mode = if args.continue_unstarted {
                    saved_plan::ExecutionMode::ContinueUnstarted
                } else if args.retry_failed {
                    saved_plan::ExecutionMode::RetryFailed
                } else if args.cancel {
                    saved_plan::ExecutionMode::Cancel
                } else if args.reinstate_cancelled {
                    saved_plan::ExecutionMode::ReinstateCancelled
                } else {
                    unreachable!("parser requires an execution mode")
                };
                // The command line runs a plan to its end: a stop here is the
                // person killing the process, and the run state survives that.
                saved_plan::execute(plan_path, &source, &output, mode, requirements, &mut |_| {
                    true
                })
            } else {
                saved_plan::reconcile(plan_path, &source, &output, requirements)
            };
            let result = match result {
                Ok(result) => result,
                Err(error) => saved_plan_error(command, error, args.json, 2),
            };
            if args.json {
                if let Err(error) = write_json_with_code(&result.report, result.exit_code) {
                    eprintln!("press: could not write JSON: {error}");
                    return 1;
                }
            } else {
                print_text_with_code(
                    &format!(
                        "{} {}: {} written, {} failed, {} unstarted, {} cancelled, {} requirements not met\n",
                        command,
                        result.report.plan_id,
                        result.report.counts.written,
                        result.report.counts.failed,
                        result.report.counts.unstarted,
                        result.report.counts.cancelled,
                        result.report.counts.requirements_failed
                    ),
                    result.exit_code,
                );
                if let Some(error) = &result.report.error {
                    eprintln!("press: {command}: {error}");
                }
                for item in &result.report.items {
                    if let Some(error) = &item.error {
                        eprintln!("press: {} {}: {error}", item.target_id, item.source);
                    }
                }
            }
            result.exit_code
        }
        _ => unreachable!("saved plan dispatch only accepts saved plan commands"),
    }
}

fn main() {
    let pending_crash = crash::pending_snapshot();
    crash::install();
    let args = parse_args();

    match args.command {
        Command::Help => {
            print_text(&help(args.help_topic));
            return;
        }
        Command::Version => {
            if args.json {
                let report = serde_json::json!({
                    "schema_version": 1,
                    "command": "version",
                    "version": env!("CARGO_PKG_VERSION"),
                });
                if let Err(error) = write_json(&report) {
                    eprintln!("press: could not write JSON: {error}");
                    std::process::exit(1);
                }
            } else {
                outln!("press {}", env!("CARGO_PKG_VERSION"));
            }
            return;
        }
        Command::Skill => {
            let Some(topic) = args.root.as_deref() else {
                print_text(AGENT_SKILL);
                return;
            };
            match SKILL_TOPICS
                .iter()
                .find(|(name, _)| Path::new(name) == topic)
            {
                Some((_, page)) => print_text(page),
                None => {
                    let names: Vec<&str> = SKILL_TOPICS.iter().map(|(name, _)| *name).collect();
                    eprintln!(
                        "press: no skill topic {}; topics: {}",
                        topic.display(),
                        names.join(", ")
                    );
                    std::process::exit(2);
                }
            }
            return;
        }
        Command::Update => {
            update_headless();
            return;
        }
        Command::Job => job_headless(&args),
        Command::Window
        | Command::Audit
        | Command::Convert
        | Command::Compare
        | Command::Ai
        | Command::Sirv
        | Command::Restore
        | Command::Plan
        | Command::Execute
        | Command::Reconcile
        | Command::Handoff
        | Command::Check
        | Command::Supplier
        | Command::Studio => {}
    }

    if args.command == Command::Window {
        for argument in &args.unknown {
            eprintln!("press: ignoring unknown option {argument}");
        }
    } else if let Some(first) = args.unknown.first() {
        command_error(
            command_name(args.command),
            format!("unknown option {first}"),
            args.json,
            2,
        );
    }
    let refuse =
        |message: String| -> ! { command_error(command_name(args.command), message, args.json, 2) };

    if args.command == Command::Studio
        && let Some(verb) = args
            .studio_verb
            .as_deref()
            .filter(|verb| remote_cli::STUDIO_LIVE_VERBS.contains(verb))
    {
        std::process::exit(remote_cli::studio_live(verb, &args));
    }

    if args.command == Command::Studio {
        std::process::exit(studio_headless(
            args.studio_verb.as_deref(),
            args.studio_tool.as_deref(),
            args.studio_image.as_deref(),
            args.studio_job.as_deref(),
            args.studio_out.as_deref(),
            args.studio_payer.as_deref(),
            args.studio_prompt.as_deref(),
            args.studio_fake.as_deref(),
            args.json,
        ));
    }

    if matches!(
        args.command,
        Command::Plan | Command::Execute | Command::Reconcile
    ) {
        std::process::exit(saved_plan_headless(&args));
    }

    // Headless commands do not inherit window state. An agent should get the same
    // audit and output location on every machine, independent of what its user last
    // clicked in the app.
    let remembered = if args.command == Command::Window {
        settings::load()
    } else {
        settings::Settings::default()
    };
    // Set before anything can encode. The flag wins over the settings file, and a
    // window launched with the flag writes it back, so the choice sticks.
    avif::set_speed(
        args.avif_speed
            .or(remembered.avif_speed)
            .unwrap_or(avif::DEFAULT_SPEED),
    );

    let target = args.root.clone().or_else(|| {
        remembered
            .folder
            .clone()
            .filter(|folder| folder.is_dir() && args.command == Command::Window)
    });

    let Some(target) = target else {
        if args.command != Command::Window {
            refuse(format!(
                "{} needs a file or folder",
                command_name(args.command)
            ));
        }
        // No path given: open the window on its empty state and let the user pick.
        return run_window(
            Launch {
                root: PathBuf::new(),
                entries: Vec::new(),
                skipped_heic: 0,
                skipped_packages: 0,
                unreadable: Vec::new(),
                walk_errors: Vec::new(),
                existing_output: 0,
                open_single: false,
                format: args.format,
                quality: args.quality,
                max_edge: args.max_edge,
                grid: args.grid,
                recent_folders: remembered.recent_folders.clone(),
                columns: remembered.columns,
                output: remembered.output.clone(),
                include_subfolders: remembered.include_subfolders,
                sidebar_open: !remembered.sidebar_collapsed,
                rail_width: remembered.rail_width,
            },
            None,
            pending_crash,
        );
    };

    if args.command == Command::Restore {
        if !target.is_dir() {
            refuse(format!("{} is not a folder", target.display()));
        }
        std::process::exit(restore_headless(&target, args.json));
    }

    if args.command == Command::Compare {
        std::process::exit(compare_headless(&target, &args));
    }

    if let Some(verb) = args.sirv_verb {
        std::process::exit(remote_cli::sirv_headless(verb, &target, &args));
    }

    if let Some(tool) = args.ai_tool {
        std::process::exit(ai_headless(tool, &target, &args));
    }

    if args.command == Command::Check {
        match check_headless(
            &target,
            args.requirements_file
                .as_deref()
                .expect("check requires a requirements file"),
            args.json,
        ) {
            Ok(code) => std::process::exit(code),
            Err((code, message)) => command_error("check", message, args.json, code),
        }
    }

    // Supplier verbs run a saved job's attempt queue: prepare off the folder's
    // files, submit and reconcile through an explicit rehearsal intake, and
    // cancel, correct or report locally. Only the attempt log is written.
    if args.command == Command::Supplier {
        if !target.is_dir() {
            refuse(format!("{} is not a folder", target.display()));
        }
        std::process::exit(supplier_headless(
            &target,
            args.supplier_verb.as_deref(),
            args.supplier_attempt.as_deref(),
            args.supplier_assignment.as_deref(),
            args.supplier_fake.as_deref(),
            args.json,
        ));
    }
    // A report import reads one file and validates it: no scan, no window,
    // no writes. Mapping its resources to a local folder is later work that
    // consumes the pending task printed here.
    if args.command == Command::Handoff {
        if !target.is_file() {
            refuse(format!("{} is not a report file", target.display()));
        }
        // Bound the read before parsing allocates: the schema check repeats
        // the cap for library callers that skip the CLI.
        let bytes =
            match crate::job::read_bounded(&target, handoff::MAX_FILE_BYTES, "handoff report") {
                Ok(bytes) => bytes,
                Err(error) => refuse(format!("{} cannot be read: {error}", target.display())),
            };
        match handoff::parse_bytes(&bytes) {
            Ok(pending) => {
                // Mapping reads the chosen root through the same header-only
                // walk as an audit. It never converts: candidates wait for
                // explicit confirmation.
                let mut scans = Vec::new();
                let mapped = match args.map_root.as_deref() {
                    None => None,
                    Some(map_root) => {
                        if !map_root.is_dir() {
                            refuse(format!("{} is not a folder", map_root.display()));
                        }
                        let scanned = scan::scan(map_root, &map_root.join(scan::OUTPUT_DIR));
                        scans.push(scan_diagnostics(map_root, SOURCE_SCAN, &scanned));
                        Some((
                            map_root.to_path_buf(),
                            handoff::map_to_root(&pending.handoff, map_root, &scanned.entries),
                        ))
                    }
                };
                let mapped = mapped.as_ref().map(|mapped| (&mapped.0, &mapped.1));
                // `--deployed` names a second folder on this machine. The
                // walk is the same header-only scan an audit uses, so the
                // check sees filenames, formats and dimensions there and
                // nothing about a website. Findings stay open either way.
                let local = match args.local_check_root.as_deref() {
                    None => None,
                    Some(local_root) => {
                        if !local_root.is_dir() {
                            refuse(format!("{} is not a folder", local_root.display()));
                        }
                        let local_scan = scan::scan(local_root, &local_root.join(scan::OUTPUT_DIR));
                        scans.push(scan_diagnostics(local_root, LOCAL_CHECK_SCAN, &local_scan));
                        let checks = match mapped {
                            Some((_, mappings)) => handoff::check_local_files(
                                &pending.handoff,
                                mappings,
                                &local_scan.entries,
                            ),
                            None => Vec::new(),
                        };
                        Some((local_root.to_path_buf(), checks))
                    }
                };
                let local = local.as_ref().map(|local| (&local.0, &local.1));
                // A walk that could not read everything leaves every result
                // beside it provisional — an unseen file may be the competing
                // match — so it is a failure on its own, with or without a
                // local check. Files excluded by design are not that: they are
                // counted and no decoder is claimed for them.
                let incomplete = scans.iter().any(|scan| !scan.complete);
                // Gaps in the local check are an incomplete checklist, not a
                // clean bill: exit 1 names work left, like a partial run. A
                // resource the check never looked for is such a gap, so a pass
                // needs one row per reported resource and every one of them
                // matching.
                let gaps = local.is_some_and(|(_, checks)| {
                    checks.len() != pending.handoff.resources.len()
                        || checks.iter().any(|check| {
                            !matches!(check.status, handoff::LocalCheckStatus::LocalMatch)
                        })
                });
                if args.json {
                    if write_json(&handoff_report(&target, &pending, mapped, local, scans)).is_err()
                    {
                        eprintln!("press: could not write JSON");
                        std::process::exit(1);
                    }
                } else {
                    print_handoff(&target, &pending, mapped, local, &scans);
                }
                std::process::exit(i32::from(incomplete || gaps));
            }
            Err(message) => refuse(format!("{}: {message}", target.display())),
        }
    }

    // A single file opens straight into the comparison. A folder opens the audit.
    let open_single = target.is_file();
    if !target.is_dir() && !open_single {
        refuse(format!("{} is not a file or folder", target.display()));
    }

    if args.command == Command::Window {
        return run_window(
            Launch {
                root: PathBuf::new(),
                entries: Vec::new(),
                skipped_heic: 0,
                skipped_packages: 0,
                unreadable: Vec::new(),
                walk_errors: Vec::new(),
                existing_output: 0,
                open_single: false,
                format: args.format,
                quality: args.quality,
                max_edge: args.max_edge,
                grid: args.grid,
                recent_folders: remembered.recent_folders.clone(),
                columns: remembered.columns,
                output: remembered.output.clone(),
                include_subfolders: remembered.include_subfolders,
                sidebar_open: !remembered.sidebar_collapsed,
                rail_width: remembered.rail_width,
            },
            Some(target),
            pending_crash,
        );
    }

    // Everything downstream of the walk derives its boundary from the canonical
    // spelling: the output context, the collision keys that protect audited
    // originals, the run record and the backup mirror. Resolving the audited path
    // once, before the walk, is what makes those one namespace. An alias left in
    // place is a second one, and the two never meet: `a.png` stops colliding with
    // the audited `a.webp` beside it, a WebP replaced by a WebP stops recognising
    // its own name, and a replace run overwrites an original it never backed up.
    // The typed path stays the one every report names.
    let audited = match audited_path(&target, open_single) {
        Ok(audited) => audited,
        Err(error) => refuse(format!("could not resolve {}: {error}", target.display())),
    };
    let (scanned, root) = if open_single {
        let parent = audited.parent().unwrap_or(Path::new(".")).to_path_buf();
        let Some(entry) = scan::probe(&audited) else {
            refuse(format!("{} is not an image", target.display()));
        };
        (
            scan::Scan {
                entries: vec![entry],
                skipped_heic: 0,
                skipped_packages: 0,
                unreadable: Vec::new(),
                walk_errors: Vec::new(),
                existing_output: 0,
            },
            parent,
        )
    } else if args.subfolders {
        let output = walk_output(&audited, args.output.as_deref());
        (scan::scan(&audited, &output), audited.clone())
    } else {
        // The one-level read names files by their canonical root, which the walk
        // already starts from, or the listing would lose its relative spelling.
        let output = walk_output(&audited, args.output.as_deref());
        match scan::browse(&audited, &output) {
            Ok(browsed) => (browsed.scan, audited.clone()),
            Err(error) => refuse(format!("{}: {error}", target.display())),
        }
    };
    print_scan_errors(&scanned);
    if open_single && !args.only.is_empty() {
        refuse("--only needs a folder, not one file".into());
    }
    let only = select_only(&args.only, &root, &scanned).unwrap_or_else(|message| refuse(message));
    let scope = (!open_single).then_some(args.subfolders);
    let unread = scanned.unreadable.len() + scanned.walk_errors.len();

    if args.command == Command::Audit {
        let written = if args.json {
            write_json(&audit_report(&target, &scanned, scope))
        } else {
            print_audit(&root, &scanned, scope);
            Ok(())
        };
        if let Err(error) = written {
            eprintln!("press: could not write JSON: {error}");
            std::process::exit(1);
        }
        std::process::exit(if unread == 0 { 0 } else { 1 });
    }

    if !args.json {
        outln!(
            "{} images, {} on disk{}",
            scanned.entries.len(),
            format_bytes(scanned.entries.iter().map(|entry| entry.bytes).sum()),
            scope_note(scope)
        );
        if scanned.skipped_heic > 0 {
            outln!("{} HEIC skipped (not supported yet)", scanned.skipped_heic);
        }
        match scanned.skipped_packages {
            0 => {}
            1 => outln!("1 macOS package skipped"),
            many => outln!("{many} macOS packages skipped"),
        }
    }
    // Headless writes the default `optimized/` unless `--replace` asks for the folder
    // itself or `--output` names another one. A chosen destination goes through the
    // boundary the window establishes, so the same refusals apply — an output that is
    // or contains the source, a symlinked final component. Refusing here names the
    // reason once instead of failing every file, and the report carries the canonical
    // root rather than what was typed.
    let destination = if args.replace {
        settings::Output::Replace
    } else {
        match args.output.clone() {
            Some(folder) => settings::Output::Folder(folder),
            None => settings::Output::Optimized,
        }
    };
    let context = match destination.context(&root) {
        Ok(context) => context,
        Err(message) => refused_headless(
            &target,
            &scanned,
            scope,
            args.dry_run,
            args.format,
            args.quality,
            args.max_edge,
            &destination,
            &message,
            args.json,
        ),
    };
    let out_dir = context.output_root().to_path_buf();
    let job = args
        .job
        .as_deref()
        .map(|id| saved_job(id).unwrap_or_else(|message| refuse(message)));
    let names = job.as_ref().map(job_names).unwrap_or_default();
    // Named targets run the same pipeline once each under their own
    // namespaces; the single-target flow below never sees them. A job's
    // targets are its targets, unless it has none.
    if !args.targets.is_empty() || job.as_ref().is_some_and(|job| !job.targets.is_empty()) {
        if !args.only.is_empty() {
            refuse("--only needs a plain convert; the job has delivery targets".into());
        }
        convert_targets(
            &target,
            &scanned,
            scope,
            &args,
            &root,
            &out_dir,
            unread,
            job.as_ref(),
            &names,
        );
    }
    let backups = args.replace.then(|| manifest::backup_root(&out_dir));
    let recorded = manifest::load(&out_dir);
    let destination = convert::Destination {
        out_dir: &out_dir,
        backups: backups.as_deref(),
        manifest: &recorded,
    };
    let sources: Vec<PathBuf> = scanned
        .entries
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    // Plan against every audited source first. `--skip-existing` then decides one file
    // at a time, so the names a run leaves alone are the names it would have written.
    let all: Vec<&Entry> = scanned.entries.iter().collect();
    let (rows, row_sources, chosen) = named_rows(&all, &names);
    let planned = convert::plan_outputs_named(
        &root,
        &row_sources,
        &sources,
        &destination,
        args.format,
        &chosen,
    );
    // `--only` drops files after planning, as `--skip-existing` does: a file
    // converted alone gets the name, and the mirrored place, a whole-folder run
    // would give it, rather than a fresh `optimized/` beside it.
    let (audited, planned): (Vec<&Entry>, Vec<_>) = rows
        .into_iter()
        .zip(planned)
        .filter(|(entry, _)| only.is_empty() || only.contains(&entry.path))
        .unzip();
    if !only.is_empty() && !args.json {
        outln!(
            "{} of {} selected with --only",
            audited.len(),
            scanned.entries.len()
        );
    }
    let queued = queue_run(
        &audited,
        &planned,
        args.skip_existing,
        args.json,
        &recorded,
        &root,
        &out_dir,
        args.format,
        args.quality,
        args.max_edge,
        avif::configured_speed(),
    );
    if let Some(recipe) = &args.preset
        && !args.json
    {
        let mut line = format!(
            "recipe {} ({} rev {})",
            recipe.name, recipe.id, recipe.revision
        );
        if !args.preset_overrides.is_empty() {
            line.push_str(&format!(" + {}", args.preset_overrides.join(" ")));
        }
        outln!("{line}");
    }
    let skipped = queued.skipped.len();

    let mut run = if args.dry_run {
        dry_run_headless(&queued, args.format, args.quality, args.max_edge, args.json)
    } else {
        convert_headless(
            &root,
            &queued,
            &destination,
            args.format,
            args.quality,
            args.max_edge,
            args.json,
            args.progress,
        )
    };
    let failed = run.failed;
    let converted = if args.dry_run {
        0
    } else {
        queued.entries.len() - failed
    };
    // A dry run wrote nothing, so its output and change totals are zero. What it read
    // and what it projects are the numbers that mean anything.
    let (output_bytes, changed_bytes) = if args.dry_run {
        (0, 0)
    } else {
        (run.after, run.before.abs_diff(run.after))
    };
    run.files
        .sort_by(|left, right| left.source.cmp(&right.source));
    if args.json {
        let report = ConversionReport {
            schema_version: 2,
            command: "convert",
            target: path_text(&target),
            output: Some(path_text(&out_dir)),
            error: None,
            dry_run: args.dry_run,
            subfolders: scope,
            options: ConversionOptions {
                format: args.format.label(),
                quality: args.quality.0,
                max_edge: args.max_edge.0,
            },
            scan: ScanSummary::from_scan(&scanned),
            manifest: run.written_manifest.as_deref().map(path_text),
            backup: backups.as_deref().map(path_text),
            summary: ConversionSummary {
                attempted: audited.len(),
                converted,
                failed,
                skipped,
                source_bytes: run.before,
                output_bytes,
                grew: run.after > run.before,
                changed_bytes,
                projected_bytes: run.projected.map(|(bytes, _)| bytes),
                projected_samples: run.projected.map(|(_, samples)| samples),
            },
            files: run.files,
            targets: None,
            unreadable: sorted_paths(&scanned.unreadable),
            walk_errors: sorted_paths(&scanned.walk_errors),
        };
        if let Err(error) = write_json(&report) {
            eprintln!("press: could not write JSON: {error}");
            std::process::exit(1);
        }
    }
    std::process::exit(if failed + unread == 0 { 0 } else { 1 });
}

/// Put back what a `--replace` run moved aside, and say what came back by name.
fn restore_headless(root: &Path, json: bool) -> i32 {
    let restore = manifest::restore(root);
    let code = i32::from(!restore.failures.is_empty());
    if json {
        let report = serde_json::json!({
            "schema_version": 1,
            "command": "restore",
            "target": path_text(root),
            "restored": restore.restored.iter().map(|path| path_text(path)).collect::<Vec<_>>(),
            "failures": restore.failures,
        });
        if let Err(error) = write_json_with_code(&report, code) {
            eprintln!("press: could not write JSON: {error}");
            return 1;
        }
        return code;
    }
    if restore.restored.is_empty() && restore.failures.is_empty() {
        outln!("no originals to restore in {}", root.display());
        return 0;
    }
    for original in &restore.restored {
        outln!("restored {}", original.display());
    }
    for failure in &restore.failures {
        eprintln!("press: could not restore {failure}");
    }
    outln!(
        "{} restored, {} left in place",
        restore.restored.len(),
        restore.failures.len()
    );
    code
}

#[derive(Serialize)]
struct CompareReport {
    schema_version: u32,
    command: &'static str,
    source: String,
    options: ConversionOptions,
    /// What the encoder wrote; `same` resolves to the source's own format here.
    format: &'static str,
    width: u32,
    height: u32,
    source_bytes: u64,
    converted_bytes: u64,
    saving_percent: f32,
    /// Peak signal-to-noise ratio over RGBA, in dB. `null` when the pixels are
    /// identical. A pixel difference, not a perceptual verdict.
    psnr_db: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<&'static str>,
    out: Option<String>,
}

/// Peak signal-to-noise ratio of two same-sized images, `None` when identical.
///
/// ponytail: plain RGBA PSNR, no perceptual weighting. It ranks settings for one
/// file well and compares two different photographs badly; a perceptual score
/// (SSIMULACRA2, DSSIM) needs a new dependency.
fn psnr(left: &image::RgbaImage, right: &image::RgbaImage) -> Option<f64> {
    let squared: f64 = left
        .as_raw()
        .iter()
        .zip(right.as_raw())
        .map(|(left, right)| (f64::from(*left) - f64::from(*right)).powi(2))
        .sum();
    let mse = squared / left.as_raw().len().max(1) as f64;
    (mse > 0.).then(|| 10. * (255f64.powi(2) / mse).log10())
}

/// Encode one file in memory and say what it would weigh and how far its pixels
/// moved. With `--out`, the two sides go into one PNG at the delivered resolution,
/// original on the left, so an agent that can see images can judge the trade
/// before anything is written. Nothing beside `--out` is ever written.
fn compare_headless(target: &Path, args: &Args) -> i32 {
    let fail =
        |code: i32, message: String| -> ! { command_error("compare", message, args.json, code) };
    if !target.is_file() || scan::probe(target).is_none() {
        fail(2, format!("{} is not an image file", target.display()));
    }
    if let Some(out) = &args.compare_out {
        if !out
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
        {
            fail(2, "--out needs a .png file".into());
        }
        if std::fs::canonicalize(out).ok() == std::fs::canonicalize(target).ok() {
            fail(
                2,
                "--out names the source; compare never writes over it".into(),
            );
        }
    }
    let trip = compare::round_trip(
        target,
        args.format,
        args.quality,
        args.max_edge,
        avif::speed(),
    )
    .unwrap_or_else(|failure| {
        fail(
            1,
            failure
                .reason()
                .unwrap_or_else(|| "conversion failed".to_string()),
        )
    });
    let source_bytes = trip.source.identity.bytes;
    let original = trip.source.image.into_rgba8();
    let converted = trip.converted.into_rgba8();
    let (width, height) = original.dimensions();
    let difference = psnr(&original, &converted);
    if let Some(out) = &args.compare_out {
        // A grey seam, so the edge between the two halves is never read as part
        // of either picture.
        const SEAM: u32 = 8;
        let mut canvas = image::RgbaImage::from_pixel(
            width * 2 + SEAM,
            height,
            image::Rgba([128, 128, 128, 255]),
        );
        image::imageops::replace(&mut canvas, &original, 0, 0);
        image::imageops::replace(&mut canvas, &converted, i64::from(width + SEAM), 0);
        if let Err(error) = canvas.save_with_format(out, image::ImageFormat::Png) {
            fail(1, format!("could not write {}: {error}", out.display()));
        }
    }
    let saving =
        (source_bytes as f32 - trip.converted_bytes as f32) / source_bytes.max(1) as f32 * 100.;
    if args.json {
        let report = CompareReport {
            schema_version: 1,
            command: "compare",
            source: path_text(target),
            options: ConversionOptions {
                format: args.format.label(),
                quality: args.quality.0,
                max_edge: args.max_edge.0,
            },
            format: trip.format.label(),
            width,
            height,
            source_bytes,
            converted_bytes: trip.converted_bytes,
            saving_percent: saving,
            psnr_db: difference,
            warning: trip.warning.map(convert::Warning::reason),
            out: args.compare_out.as_deref().map(path_text),
        };
        if let Err(error) = write_json(&report) {
            eprintln!("press: could not write JSON: {error}");
            return 1;
        }
    } else {
        outln!(
            "{}  {width}x{height}  {} -> {} {} {}, {} ({:+.0}%), {}",
            target.display(),
            format_bytes(source_bytes),
            trip.format.label(),
            args.quality.label(),
            args.max_edge.label(),
            format_bytes(trip.converted_bytes),
            -saving,
            difference.map_or("identical pixels".to_string(), |db| format!(
                "PSNR {db:.1} dB"
            ))
        );
        if let Some(warning) = trip.warning {
            outln!("warning: {}", warning.reason());
        }
        if let Some(out) = &args.compare_out {
            outln!("wrote {} (original left, converted right)", out.display());
        }
        outln!("nothing else written");
    }
    0
}

/// Run one local AI tool over one file, into the same output folder a conversion of
/// that file would use. The engine and model are downloaded only with explicit
/// consent: a command an agent runs never fetches 100 MB on its own initiative.
fn ai_headless(tool: local_ai::Tool, target: &Path, args: &Args) -> i32 {
    let fail = |code: i32, message: String| -> ! { command_error("ai", message, args.json, code) };
    let verb = match tool {
        local_ai::Tool::RemoveBackground => "remove-background",
        local_ai::Tool::Upscale => "upscale",
    };
    if !local_ai::available() {
        fail(
            2,
            "local AI has no engine on this platform; set PRESS_VISION_CLI to a vision.cpp \
             vision-cli"
                .into(),
        );
    }
    let Some(entry) = target.is_file().then(|| scan::probe(target)).flatten() else {
        fail(2, format!("{} is not an image file", target.display()));
    };
    if tool == local_ai::Tool::Upscale
        && let Err(message) = local_ai::upscale_dimensions(entry.width, entry.height)
    {
        fail(2, message);
    }
    let download = local_ai::setup_bytes(tool);
    if download > 0 && !args.allow_download {
        fail(
            2,
            format!(
                "first use downloads {} (the pinned engine and model, checked by SHA-256); \
                 run again with --allow-download",
                format_bytes(download)
            ),
        );
    }
    let audited = audited_path(target, true).unwrap_or_else(|error| {
        fail(
            2,
            format!("could not resolve {}: {error}", target.display()),
        )
    });
    let root = audited.parent().unwrap_or(Path::new(".")).to_path_buf();
    let destination = match args.output.clone() {
        Some(folder) => settings::Output::Folder(folder),
        None => settings::Output::Optimized,
    };
    let out_dir = destination
        .context(&root)
        .map(|context| context.output_root().to_path_buf())
        .unwrap_or_else(|message| fail(2, message));
    if download > 0 {
        eprintln!(
            "press: downloading {} once for local AI",
            format_bytes(download)
        );
    }
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let written = local_ai::prepare(tool, &cancelled)
        .and_then(|prepared| local_ai::process(prepared, &root, &out_dir, &audited, &cancelled))
        .unwrap_or_else(|message| fail(1, message));
    let result = scan::probe(&written);
    let (width, height) = result
        .as_ref()
        .map_or((0, 0), |entry| (entry.width, entry.height));
    let bytes = result.as_ref().map_or(0, |entry| entry.bytes);
    if args.json {
        let report = serde_json::json!({
            "schema_version": 1,
            "command": "ai",
            "tool": verb,
            "source": path_text(target),
            "output": path_text(&written),
            "width": width,
            "height": height,
            "bytes": bytes,
            "downloaded_bytes": download,
        });
        if let Err(error) = write_json(&report) {
            eprintln!("press: could not write JSON: {error}");
            return 1;
        }
    } else {
        outln!(
            "{verb} {} -> {} ({width}x{height}, {})",
            target.display(),
            written.display(),
            format_bytes(bytes)
        );
    }
    0
}

/// Inspect one output file or every regular file below a chosen output folder.
/// The requirement pack is local data; this command never uploads or rewrites.
fn check_headless(
    target: &Path,
    requirements_path: &Path,
    json: bool,
) -> Result<i32, (i32, String)> {
    let snapshot = requirements::parse_file(requirements_path).map_err(|error| (2, error))?;
    let (root, refs) = if target.is_file() {
        let root = target.parent().unwrap_or_else(|| Path::new("."));
        (
            root.to_path_buf(),
            vec![requirements::OutputRef {
                source: None,
                output: target
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| target.to_path_buf()),
                processing: None,
            }],
        )
    } else if target.is_dir() {
        let target = std::fs::canonicalize(target).map_err(|error| {
            (
                1,
                format!("could not resolve {}: {error}", target.display()),
            )
        })?;
        let requirements_path = std::fs::canonicalize(requirements_path)
            .map_err(|error| (2, format!("could not resolve requirements file: {error}")))?;
        let mut refs = Vec::new();
        for item in walkdir::WalkDir::new(&target).follow_links(false) {
            let item = item.map_err(|error| {
                (
                    1,
                    format!("could not inspect {}: {error}", target.display()),
                )
            })?;
            let path = item.path();
            if !item.file_type().is_file()
                || path.file_name() == Some(std::ffi::OsStr::new(manifest::NAME))
                || path == requirements_path
            {
                continue;
            }
            if refs.len() == requirements::MAX_OUTPUTS {
                return Err((
                    1,
                    format!(
                        "check found more than {} outputs",
                        requirements::MAX_OUTPUTS
                    ),
                ));
            }
            let Some(relative) = path.strip_prefix(&target).ok() else {
                continue;
            };
            refs.push(requirements::OutputRef {
                source: None,
                output: relative.to_path_buf(),
                processing: None,
            });
        }
        refs.sort_by(|left, right| left.output.cmp(&right.output));
        (target, refs)
    } else {
        return Err((2, format!("{} is not a file or folder", target.display())));
    };
    let receipt =
        requirements::inspect_outputs(&root, &refs, &snapshot).map_err(|error| (1, error))?;
    let result = if json {
        requirements::render_json(&receipt).map(|json| print_text(&format!("{json}\n")))
    } else {
        print_text(&requirements::render_report(&receipt));
        Ok(())
    };
    result.map_err(|error| (1, error))?;
    Ok(i32::from(!receipt.all_required_pass))
}

fn studio_error(error: studio_ledger::LedgerError) -> String {
    match error {
        studio_ledger::LedgerError::Refused(message)
        | studio_ledger::LedgerError::Transport(message)
        | studio_ledger::LedgerError::Unknown(message) => message,
    }
}

fn studio_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn studio_write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            format!(
                "{} cannot be created without replacing an existing file: {error}",
                path.display()
            )
        })?;
    if let Err(error) = file.write_all(bytes) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(format!("{} cannot be written: {error}", path.display()));
    }
    Ok(())
}

fn studio_job_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("h-{}-{nanos}", std::process::id())
}

fn studio_script(path: Option<&Path>) -> Result<studio_ledger::FakeLedgerScript, (i32, String)> {
    let Some(path) = path else {
        return Err((
            2,
            "studio verbs need --fake <script>; no production ledger exists".into(),
        ));
    };
    let bytes = studio_ledger::read_bounded(path, studio_ledger::MAX_FILE_BYTES)
        .map_err(|message| (2, message))?;
    studio_ledger::parse_script(&bytes).map_err(|message| (2, message))
}

fn studio_fields(
    verb: &str,
    json: bool,
    code: i32,
    fields: serde_json::Map<String, serde_json::Value>,
    error: Option<String>,
) -> i32 {
    let mut report = serde_json::Map::from_iter([
        ("schema_version".into(), serde_json::json!(1)),
        ("command".into(), serde_json::json!("studio")),
        ("verb".into(), serde_json::json!(verb)),
        ("rehearsal".into(), serde_json::json!(true)),
    ]);
    report.extend(fields);
    report.insert(
        "error".into(),
        error
            .clone()
            .map_or(serde_json::Value::Null, serde_json::Value::String),
    );
    if json {
        if let Err(write_error) = write_json(&serde_json::Value::Object(report)) {
            eprintln!("press: could not write JSON: {write_error}");
            return 1;
        }
    } else if let Some(error) = error {
        eprintln!("press: {error}");
    } else if verb == "quote" {
        let quote = report.get("quote").and_then(serde_json::Value::as_object);
        let field = |name: &str| {
            quote.and_then(|quote| quote.get(name)).map_or_else(
                || "?".into(),
                |value| {
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned)
                },
            )
        };
        let job = report
            .get("job")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?");
        outln!(
            "studio rehearsal quote: job {job}, operation {} v{}, model {}, payer {}, max credits {}, expires {}, cancellation {}",
            field("op"),
            field("op_version"),
            field("model_revision"),
            field("payer"),
            field("max_credits"),
            field("expires_at"),
            field("cancellation")
        );
    } else if let Some(state) = report.get("state").and_then(serde_json::Value::as_str) {
        let job = report
            .get("job")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?");
        if let Some(settlement) = report.get("settlement")
            && !settlement.is_null()
        {
            outln!(
                "studio rehearsal {verb}: job {job}, state {state}, settlement {}",
                settlement
            );
        } else {
            outln!("studio rehearsal {verb}: job {job}, state {state}");
        }
    } else {
        outln!("studio rehearsal {verb}: complete");
    }
    code
}

fn studio_require_job(job: Option<&str>) -> Result<&str, (i32, String)> {
    job.filter(|id| !id.trim().is_empty())
        .ok_or((2, "this studio verb needs --job <id>".into()))
}

#[allow(clippy::too_many_arguments)]
fn studio_headless(
    verb: Option<&str>,
    tool: Option<&str>,
    image: Option<&Path>,
    job_id: Option<&str>,
    output: Option<&Path>,
    payer: Option<&str>,
    prompt: Option<&str>,
    fake: Option<&Path>,
    json: bool,
) -> i32 {
    let Some(verb) = verb else {
        return studio_fields(
            "",
            json,
            2,
            serde_json::Map::new(),
            Some(
                "studio needs a verb: quote, accept, status, cancel, reconcile or retrieve".into(),
            ),
        );
    };
    let Some(dir) = studio_ledger::studio_dir() else {
        return studio_fields(
            verb,
            json,
            2,
            serde_json::Map::new(),
            Some("no config folder resolves on this machine".into()),
        );
    };
    let run = || -> Result<(serde_json::Map<String, serde_json::Value>, i32), (i32, String)> {
        match verb {
            "quote" => {
                let Some(tool) = tool else {
                    return Err((2, "studio quote needs --tool upscale".into()));
                };
                let Some(image) = image else {
                    return Err((2, "studio quote needs --image <file>".into()));
                };
                let Some(payer) = payer else {
                    return Err((2, "studio quote needs --payer <id>".into()));
                };
                let script = studio_script(fake)?;
                let bytes = studio_ledger::read_bounded(image, studio_ledger::MAX_INPUT_BYTES)
                    .map_err(|message| (2, message))?;
                let capabilities = studio_ledger::Capabilities {
                    operations: script.capabilities.clone(),
                };
                let mut ledger = studio_ledger::FakeLedger::rehearsing(&script);
                let prompt_hash = prompt.map(|text| studio_hash(text.as_bytes()));
                let quote = studio_ledger::request_quote(
                    &mut ledger,
                    &capabilities,
                    tool,
                    studio_ledger::HOSTED_OPERATION_VERSION,
                    &studio_hash(&bytes),
                    bytes.len() as u64,
                    prompt_hash.as_deref(),
                    payer,
                )
                .map_err(studio_error)
                .map_err(|message| (1, message))?;
                let id = studio_job_id();
                let job = studio_ledger::open_job(&id, payer, quote.clone());
                let _lock = studio_ledger::lock_job(&dir, &id).map_err(|message| (1, message))?;
                studio_ledger::save_job(&dir, &job).map_err(|message| (1, message))?;
                Ok((
                    serde_json::Map::from_iter([
                        ("job".into(), serde_json::json!(id)),
                        ("state".into(), serde_json::json!(job.state)),
                        (
                            "quote".into(),
                            serde_json::to_value(quote).unwrap_or_default(),
                        ),
                    ]),
                    0,
                ))
            }
            "accept" | "status" | "cancel" | "reconcile" | "retrieve" => {
                let id = studio_require_job(job_id)?;
                let script = studio_script(fake)?;
                let _lock = studio_ledger::lock_job(&dir, id).map_err(|message| (1, message))?;
                let mut job = studio_ledger::load_job(&dir, id).map_err(|message| (2, message))?;
                if verb == "accept" {
                    let Some(image) = image else {
                        return Err((
                            2,
                            "studio accept needs --image <file> to recheck the quoted input".into(),
                        ));
                    };
                    let bytes = studio_ledger::read_bounded(image, studio_ledger::MAX_INPUT_BYTES)
                        .map_err(|message| (2, message))?;
                    let hash = studio_hash(&bytes);
                    if bytes.len() as u64 != job.quote.input_bytes || hash != job.quote.input_hash {
                        return Err((
                            1,
                            "the quoted input changed; request a new quote before accepting".into(),
                        ));
                    }
                }
                let journal = dir.join(format!("{id}.rehearsal.json"));
                let mut ledger = studio_ledger::FakeLedger::rehearsing_journaled(&script, &journal)
                    .map_err(|message| (1, message))?;
                let result = match verb {
                    "accept" => {
                        if job.state == studio_ledger::HostedState::Quoted {
                            studio_ledger::begin_accept(&mut job)
                                .map_err(studio_error)
                                .map_err(|message| (1, message))?;
                            studio_ledger::save_job(&dir, &job).map_err(|message| (1, message))?;
                        }
                        studio_ledger::accept_job(&mut ledger, &mut job)
                    }
                    "status" => studio_ledger::poll_job(&mut ledger, &mut job),
                    "cancel" => studio_ledger::cancel_job(&mut ledger, &mut job),
                    "reconcile" => studio_ledger::reconcile_job(&mut ledger, &mut job),
                    "retrieve" => {
                        let Some(output) = output else {
                            return Err((2, "studio retrieve needs --out <file>".into()));
                        };
                        let bytes = studio_ledger::retrieve_job(&mut ledger, &job)
                            .map_err(studio_error)
                            .map_err(|message| (1, message))?;
                        if bytes.len() as u64 > studio_ledger::MAX_INPUT_BYTES {
                            return Err((1, "the rehearsal result exceeds its bound".into()));
                        }
                        studio_write_new(output, &bytes).map_err(|message| (1, message))?;
                        return Ok((
                            serde_json::Map::from_iter([
                                ("job".into(), serde_json::json!(id)),
                                ("state".into(), serde_json::json!(job.state)),
                                ("output".into(), serde_json::json!(path_text(output))),
                                ("bytes".into(), serde_json::json!(bytes.len())),
                            ]),
                            0,
                        ));
                    }
                    _ => unreachable!(),
                };
                let error = result.err().map(studio_error);
                studio_ledger::save_job(&dir, &job).map_err(|message| (1, message))?;
                let code = if matches!(
                    job.state,
                    studio_ledger::HostedState::Submitting | studio_ledger::HostedState::Unresolved
                ) {
                    1
                } else {
                    0
                };
                if let Some(error) = error {
                    return Err((code.max(1), error));
                }
                Ok((
                    serde_json::Map::from_iter([
                        ("job".into(), serde_json::json!(id)),
                        ("state".into(), serde_json::json!(job.state)),
                        ("server_job".into(), serde_json::json!(job.server_job)),
                        ("settlement".into(), serde_json::json!(job.settlement)),
                    ]),
                    code,
                ))
            }
            _ => unreachable!(),
        }
    };
    match run() {
        Ok((fields, code)) => studio_fields(verb, json, code, fields, None),
        Err((code, error)) => {
            let mut fields = serde_json::Map::new();
            if let Some(id) = job_id
                && let Ok(job) = studio_ledger::load_job(&dir, id)
            {
                fields.insert("job".into(), serde_json::json!(id));
                fields.insert("state".into(), serde_json::json!(job.state));
                fields.insert("server_job".into(), serde_json::json!(job.server_job));
            }
            studio_fields(verb, json, code, fields, Some(error))
        }
    }
}

/// Supplier rehearsal verbs over a saved job: prepare mappings into attempts,
/// submit them through an explicit `--fake` rehearsal intake, and reconcile,
/// cancel or correct the queue. Reads the job library and the folder's files;
/// writes only the attempt log beside the library. Submission without `--fake`
/// refuses: there is no production intake to send to yet.
#[allow(clippy::too_many_arguments)]
fn supplier_headless(
    target: &Path,
    verb: Option<&str>,
    attempt: Option<&str>,
    assignment: Option<&Path>,
    fake: Option<&Path>,
    json: bool,
) -> i32 {
    let Some(verb) = verb else {
        eprintln!(
            "press: supplier needs a verb: prepare, submit, status, cancel, correct or reconcile"
        );
        return 2;
    };
    if !matches!(
        verb,
        "prepare" | "submit" | "status" | "cancel" | "correct" | "reconcile"
    ) {
        eprintln!("press: unknown supplier verb {verb:?}");
        return 2;
    }
    if matches!(verb, "cancel" | "correct") && attempt.is_none() {
        eprintln!("press: supplier {verb} needs an attempt id");
        return 2;
    }
    let job = match supplier::open_job_for_checked(target) {
        Ok(Some(job)) => job,
        Ok(None) => {
            eprintln!("press: no saved job covers {}", target.display());
            return 2;
        }
        Err(message) => {
            eprintln!("press: {message}");
            return 2;
        }
    };
    let Some(dir) = crate::job::dir() else {
        eprintln!("press: no config folder resolves on this machine");
        return 2;
    };
    let _lock = match supplier::MutationLock::acquire(&dir, &job.id) {
        Ok(lock) => lock,
        Err(message) => {
            eprintln!("press: {message}");
            return 1;
        }
    };
    let log_path = match supplier::attempt_log_path(&dir, &job.id) {
        Ok(path) => path,
        Err(message) => {
            eprintln!("press: {message}");
            return 1;
        }
    };
    let mut log = match supplier::load_log(&dir, &job.id) {
        Ok(log) => log,
        Err(_message)
            if matches!(
                std::fs::symlink_metadata(&log_path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            ) =>
        {
            supplier::AttemptLog::open(&job.id)
        }
        Err(message) => {
            eprintln!("press: {message}");
            return 1;
        }
    };
    if verb != "status"
        && log
            .attempts
            .iter()
            .any(|attempt| !attempt.context_complete())
    {
        eprintln!(
            "press: supplier attempt log contains legacy attempts without full context; preserved, but cannot be reused"
        );
        return 1;
    }
    let report = match verb {
        "prepare" => supplier_prepare(&dir, &job, &mut log, assignment, json),
        "submit" => supplier_submit(&dir, &job, &mut log, assignment, fake, json),
        "status" => supplier_status(&job, &log, json),
        "cancel" => supplier_cancel(&dir, &mut log, attempt.unwrap_or_default(), json),
        "correct" => supplier_correct(&dir, &job, &mut log, attempt.unwrap_or_default(), json),
        _ => supplier_reconcile(&dir, &mut log, fake, json),
    };
    match report {
        Ok(code) => code,
        Err((code, message)) => {
            eprintln!("press: {message}");
            code
        }
    }
}

/// Readiness shared by verbs that walk mappings: the assignment file and the
/// resolved target fingerprint every attempt pins.
struct SupplierReady {
    assignment: supplier::Assignment,
    fingerprint: String,
}

fn supplier_ready(
    job: &crate::job::Job,
    assignment: Option<&Path>,
) -> Result<SupplierReady, (i32, String)> {
    let Some(path) = assignment else {
        return Err((
            2,
            "supplier prepare and submit need --assignment <file>".into(),
        ));
    };
    let bytes = supplier::read_bounded(path, "assignment").map_err(|message| (2, message))?;
    let assignment = supplier::parse_assignment(&bytes).map_err(|message| (2, message))?;
    let fingerprint = match crate::job::resolve_target(job, &target_library()) {
        Ok(None) => crate::recipe::fingerprint_settings(
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            crate::avif::configured_speed(),
        ),
        Ok(Some(recipe)) => {
            let (format, quality, max_edge, speed) = recipe.effective();
            crate::recipe::fingerprint_settings(format, quality, max_edge, speed)
        }
        Err(message) => return Err((2, message)),
    };
    Ok(SupplierReady {
        assignment,
        fingerprint,
    })
}

/// The job's mappings in stable order: every verb walks the same sequence.
fn supplier_mappings(
    job: &crate::job::Job,
) -> Vec<(&crate::job::ProductSet, &crate::job::Mapping)> {
    let mut mappings: Vec<(&crate::job::ProductSet, &crate::job::Mapping)> = job
        .products
        .iter()
        .flat_map(|product| {
            product
                .mappings
                .iter()
                .map(move |mapping| (product, mapping))
        })
        .collect();
    mappings.sort_by(|left, right| left.1.id.cmp(&right.1.id));
    mappings
}

fn supplier_binding_error(
    product: &crate::job::ProductSet,
    assignment: &supplier::Assignment,
    mapping: &crate::job::Mapping,
) -> Option<String> {
    let binding = product.binding.as_ref()?;
    if binding.workspace != assignment.workspace
        || binding.supplier != assignment.supplier
        || binding.product != product.id
        || binding.slot != mapping.role_id
    {
        Some(format!(
            "mapping {:?} has a server binding outside assignment {:?}",
            mapping.id, assignment.id
        ))
    } else {
        None
    }
}

fn supplier_prepare(
    dir: &Path,
    job: &crate::job::Job,
    log: &mut supplier::AttemptLog,
    assignment: Option<&Path>,
    json: bool,
) -> Result<i32, (i32, String)> {
    let ready = supplier_ready(job, assignment)?;
    log.validate_context(&ready.assignment)
        .map_err(|message| (1, message))?;
    let mut prepared = Vec::new();
    let mut skipped = Vec::new();
    for (product, mapping) in supplier_mappings(job) {
        if let Some(reason) = supplier_binding_error(product, &ready.assignment, mapping) {
            skipped.push(reason);
            continue;
        }
        match supplier::prepare_mapping_for_product(
            log,
            &ready.assignment,
            &ready.fingerprint,
            &product.id,
            mapping,
        ) {
            supplier::PrepareOutcome::Ready(id) => prepared.push((mapping.id.clone(), id)),
            supplier::PrepareOutcome::Skipped(reason) => skipped.push(reason),
        }
    }
    supplier::save_log(dir, log).map_err(|message| (1, message))?;
    if json {
        write_json(&serde_json::json!({
            "schema_version": 1,
            "command": "supplier",
            "verb": "prepare",
            "job": job.id,
            "prepared": prepared.iter().map(|(mapping, attempt)| serde_json::json!({
                "mapping": mapping, "attempt": attempt
            })).collect::<Vec<_>>(),
            "skipped": skipped,
        }))
        .map_err(|error| (1, format!("could not write JSON: {error}")))?;
    } else {
        outln!(
            "prepared {} attempts ({} skipped)",
            prepared.len(),
            skipped.len()
        );
        for (mapping, attempt) in &prepared {
            outln!("  {mapping} -> {attempt}");
        }
        for reason in &skipped {
            outln!("  skipped: {reason}");
        }
    }
    Ok(0)
}

/// A rehearsal intake, explicitly opted in: without `--fake` there is no
/// intake to send to, and submission refuses rather than inventing one.
fn supplier_fake(
    fake: Option<&Path>,
    dir: &Path,
    job_id: &str,
) -> Result<supplier::FakeIntake, (i32, String)> {
    let Some(path) = fake else {
        return Err((
            2,
            "supplier submit and reconcile rehearse with --fake <script>: no production intake exists yet".into(),
        ));
    };
    let bytes = supplier::read_bounded(path, "rehearsal script").map_err(|message| (2, message))?;
    let script = supplier::parse_script(&bytes).map_err(|message| (2, message))?;
    // Accepted receipts journal beside the attempt log under the job's id,
    // so later runs and other scripts reconcile what this one sent instead
    // of meeting a server with amnesia.
    let journal = dir.join(format!("{job_id}.rehearsal.json"));
    supplier::FakeIntake::rehearsing_journaled(&script, &journal).map_err(|message| (1, message))
}

fn supplier_submit(
    dir: &Path,
    job: &crate::job::Job,
    log: &mut supplier::AttemptLog,
    assignment: Option<&Path>,
    fake: Option<&Path>,
    json: bool,
) -> Result<i32, (i32, String)> {
    let ready = supplier_ready(job, assignment)?;
    log.validate_context(&ready.assignment)
        .map_err(|message| (1, message))?;
    let mut intake = supplier_fake(fake, dir, &job.id)?;
    let mut sent = Vec::new();
    let mut failed = Vec::new();
    for (product, mapping) in supplier_mappings(job) {
        if let Some(reason) = supplier_binding_error(product, &ready.assignment, mapping) {
            failed.push(reason);
            continue;
        }
        let attempt = match supplier::prepare_mapping_for_product(
            log,
            &ready.assignment,
            &ready.fingerprint,
            &product.id,
            mapping,
        ) {
            supplier::PrepareOutcome::Ready(id) => id,
            supplier::PrepareOutcome::Skipped(reason) => {
                failed.push(reason);
                continue;
            }
        };
        if log
            .attempts
            .iter()
            .find(|known| known.id == attempt)
            .is_some_and(|known| known.state != supplier::AttemptState::Prepared)
        {
            continue;
        }
        let bytes = match std::fs::read(&mapping.source.path) {
            Ok(bytes) => bytes,
            Err(_) => {
                failed.push(format!("mapping {:?} cannot be read", mapping.id));
                continue;
            }
        };
        match supplier::submit_attempt(dir, log, &mut intake, &attempt, &bytes) {
            Ok(receipt) => sent.push((attempt, receipt)),
            Err(error) => failed.push(supplier_intake_error(&attempt, error)),
        }
    }
    intake.save_journal().map_err(|message| (1, message))?;
    if json {
        write_json(&serde_json::json!({
            "schema_version": 1,
            "command": "supplier",
            "verb": "submit",
            "job": job.id,
            "sent": sent.iter().map(|(attempt, receipt)| serde_json::json!({
                "attempt": attempt,
                "state": receipt.state,
                "receipt": receipt.receipt,
            })).collect::<Vec<_>>(),
            "failed": failed,
        }))
        .map_err(|error| (1, format!("could not write JSON: {error}")))?;
    } else {
        outln!("sent {} attempts ({} failed)", sent.len(), failed.len());
        for (attempt, receipt) in &sent {
            outln!("  {attempt}: {:?} {}", receipt.state, receipt.receipt);
        }
        for error in &failed {
            eprintln!("press: {error}");
        }
    }
    Ok(i32::from(!failed.is_empty()))
}

fn supplier_intake_error(attempt: &str, error: supplier::IntakeError) -> String {
    match error {
        supplier::IntakeError::Revoked(reason) => format!("{attempt}: revoked: {reason}"),
        supplier::IntakeError::PolicyChanged { current } => {
            format!("{attempt}: policy moved to {current}; refresh requirements and resubmit")
        }
        supplier::IntakeError::Duplicate { receipt, .. } => {
            format!("{attempt}: already received as {receipt}")
        }
        supplier::IntakeError::Transport(reason) => format!("{attempt}: {reason}"),
        supplier::IntakeError::Rejected { reason } => format!("{attempt}: rejected: {reason}"),
        supplier::IntakeError::PayloadMismatch {
            expected_hash,
            actual_hash,
            expected_bytes,
            actual_bytes,
        } => format!(
            "{attempt}: prepared bytes do not match ({expected_bytes} bytes/{expected_hash}, got {actual_bytes} bytes/{actual_hash})"
        ),
    }
}

fn supplier_status(
    job: &crate::job::Job,
    log: &supplier::AttemptLog,
    json: bool,
) -> Result<i32, (i32, String)> {
    if json {
        write_json(&serde_json::json!({
            "schema_version": 1,
            "command": "supplier",
            "verb": "status",
            "job": job.id,
            "pending": log.pending().len(),
            "attempts": log.attempts,
        }))
        .map_err(|error| (1, format!("could not write JSON: {error}")))?;
    } else {
        outln!(
            "job {}: {} attempts ({} pending)",
            job.id,
            log.attempts.len(),
            log.pending().len()
        );
        for attempt in &log.attempts {
            outln!(
                "  {} {} {:?} {}",
                attempt.id,
                attempt.mapping_id,
                attempt.state,
                attempt.receipt.as_deref().unwrap_or("-")
            );
        }
    }
    Ok(0)
}

fn supplier_cancel(
    dir: &Path,
    log: &mut supplier::AttemptLog,
    attempt: &str,
    json: bool,
) -> Result<i32, (i32, String)> {
    match log.cancel(attempt) {
        Ok(()) => {
            supplier::save_log(dir, log).map_err(|message| (1, message))?;
            if json {
                write_json(&serde_json::json!({
                    "schema_version": 1,
                    "command": "supplier",
                    "verb": "cancel",
                    "attempt": attempt,
                    "state": "cancelled",
                }))
                .map_err(|error| (1, format!("could not write JSON: {error}")))?;
            } else {
                outln!("cancelled {attempt}");
            }
            Ok(0)
        }
        Err(message) => Err((1, message)),
    }
}

fn supplier_correct(
    dir: &Path,
    job: &crate::job::Job,
    log: &mut supplier::AttemptLog,
    attempt: &str,
    json: bool,
) -> Result<i32, (i32, String)> {
    let rejected = log
        .attempts
        .iter()
        .find(|known| known.id == attempt)
        .cloned();
    let Some(rejected) = rejected else {
        return Err((1, format!("no attempt named {attempt:?} exists")));
    };
    let Some((_, mapping)) = supplier_mappings(job)
        .into_iter()
        .find(|(_, mapping)| mapping.id == rejected.mapping_id)
    else {
        return Err((1, format!("mapping {:?} left the job", rejected.mapping_id)));
    };
    // Corrections carry the file as it reads now, not the bytes that were
    // rejected: review refused those.
    let len = std::fs::metadata(&mapping.source.path)
        .map(|metadata| metadata.len())
        .map_err(|_| (1, format!("mapping {:?} cannot be read", mapping.id)))?;
    let hash = crate::manifest::hash_file(&mapping.source.path)
        .map_err(|_| (1, format!("mapping {:?} cannot be read", mapping.id)))?;
    let correction = log
        .correct(attempt, &hash, len, &rejected.recipe_fingerprint)
        .map_err(|message| (1, message))?;
    supplier::save_log(dir, log).map_err(|message| (1, message))?;
    if json {
        write_json(&serde_json::json!({
            "schema_version": 1,
            "command": "supplier",
            "verb": "correct",
            "attempt": correction,
            "correction_of": attempt,
        }))
        .map_err(|error| (1, format!("could not write JSON: {error}")))?;
    } else {
        outln!("correction {correction} answers {attempt}");
    }
    Ok(0)
}

fn supplier_reconcile(
    dir: &Path,
    log: &mut supplier::AttemptLog,
    fake: Option<&Path>,
    json: bool,
) -> Result<i32, (i32, String)> {
    let mut intake = supplier_fake(fake, dir, &log.job_id)?;
    let failures = supplier::reconcile(dir, log, &mut intake).map_err(|message| (1, message))?;
    intake.save_journal().map_err(|message| (1, message))?;
    let pending = log.pending().len();
    if json {
        write_json(&serde_json::json!({
            "schema_version": 1,
            "command": "supplier",
            "verb": "reconcile",
            "pending": pending,
            "failed": failures,
            "attempts": log.attempts,
        }))
        .map_err(|error| (1, format!("could not write JSON: {error}")))?;
    } else {
        outln!("reconciled; {pending} attempts still pending");
        for failure in &failures {
            eprintln!("press: {failure}");
        }
    }
    Ok(i32::from(!failures.is_empty()))
}

fn update_headless() {
    #[cfg(feature = "updater")]
    {
        let result = update::check().and_then(|check| match check {
            update::Check::Available(update) => update.download_and_install()
                .map(|()| outln!("Press updated; start it again to use the new version"))
                .map_err(|error| error.to_string()),
            update::Check::Current => {
                outln!("Press {} is up to date", env!("CARGO_PKG_VERSION"));
                Ok(())
            }
            update::Check::Unsupported => Err(
                "this installation cannot self-update; use its package manager or replace it manually".into(),
            ),
        });
        if let Err(error) = result {
            eprintln!("press: {error}");
            std::process::exit(1);
        }
    }

    #[cfg(not(feature = "updater"))]
    {
        eprintln!("press: this build has no self-updater; update it with its package manager");
        std::process::exit(1);
    }
}

fn reveal_path(path: &Path) -> std::io::Result<()> {
    open_with_desktop(path)
}

fn open_with_desktop(target: impl AsRef<std::ffi::OsStr>) -> std::io::Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(target)
        .spawn()
        .map(|_| ())
}

/// Build the audit view for a window. Shared by the app and the screenshot harness
/// so that what gets captured is the thing that ships.
fn init_theme(cx: &mut App) {
    // Must run before any component type is constructed.
    gpui_kit::component::init(cx);
    // Dark by default. Judging compression against a bright chrome is a bad idea,
    // and the comparison view is full-bleed imagery either way.
    gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
    // The stock dark theme paints `primary` white, which makes the one button that
    // commits work a white slab and leaves nothing to point at anything else. This
    // app already has a blue.
    //
    // `update`, not `global_mut`: controls paint from the token set and their
    // labels from the colour set, and `update` carries each colour edit into its
    // token and into Base's copy (scrollbars, text views). Edited through
    // `global_mut`, the two halves drifted and a blue button got black text.
    gpui_kit::component::Theme::update(cx, |theme| {
        // One neutral ramp, barely blue, so the imagery in the table carries the
        // colour and the chrome reads as an instrument panel rather than a website.
        // Flat and hairline-precise: surfaces are separated by a line or a stripe,
        // never by a gradient or a shadow, which is what a pro Mac app looks like.
        let background = gpui_kit::Hsla::from(gpui_kit::rgb(0x0b0e14));
        let surface = gpui_kit::Hsla::from(gpui_kit::rgb(0x121926));
        let table = gpui_kit::Hsla::from(gpui_kit::rgb(0x0b0e14));
        // Every other row. The zebra does the work the row hairlines used to.
        let stripe = gpui_kit::Hsla::from(gpui_kit::rgb(0x0d111a));
        let border = gpui_kit::Hsla::from(gpui_kit::rgb(0x1b2331));
        let foreground = gpui_kit::Hsla::from(gpui_kit::rgb(0xe6ecf4));
        let muted = gpui_kit::Hsla::from(gpui_kit::rgb(0x8b98ab));
        let base = gpui_kit::Hsla::from(gpui_kit::rgb(0x4c8dff));
        let hover = gpui_kit::Hsla::from(gpui_kit::rgb(0x65a0ff));
        let active = gpui_kit::Hsla::from(gpui_kit::rgb(0x3b79e6));
        let focus = gpui_kit::Hsla::from(gpui_kit::rgb(0x8fbcff));

        theme.background = background;
        theme.secondary = surface;
        theme.table = table;
        theme.input = border;
        theme.border = border;
        theme.foreground = foreground;
        theme.muted_foreground = muted;
        theme.group_box = surface;
        theme.group_box_foreground = foreground;
        theme.list_hover = gpui_kit::Hsla::from(gpui_kit::rgb(0x141c28));
        theme.list_active = gpui_kit::Hsla::from(gpui_kit::rgb(0x16233a));
        theme.list_active_border = base;
        theme.table_head = gpui_kit::Hsla::from(gpui_kit::rgb(0x10151d));
        theme.table_head_foreground = muted;
        theme.table_hover = gpui_kit::Hsla::from(gpui_kit::rgb(0x131a25));
        // The stripe separates the rows, so a hairline under every one of them was
        // the same edge drawn twice.
        theme.table_row_border = gpui_kit::transparent_black();
        theme.table_even = stripe;
        theme.ring = focus;

        theme.primary = base;
        theme.primary_hover = hover;
        theme.primary_active = active;
        theme.primary_foreground = gpui_kit::white();
        theme.button_primary = base;
        theme.button_primary_hover = hover;
        theme.button_primary_active = active;
        theme.button_primary_foreground = gpui_kit::white();

        // The two findings share one amber, and saved bytes are the one green.
        theme.yellow = gpui_kit::Hsla::from(gpui_kit::rgb(0xe0b054));
        theme.green = gpui_kit::Hsla::from(gpui_kit::rgb(0x4ade80));

        // SF Pro Text for words, Fira Code for every measured number. A column of
        // byte counts in a proportional face will not align down its right edge,
        // and an audit that will not align is not an audit.
        theme.font_family = "SF Pro Text".into();
        theme.mono_font_family = "Fira Code".into();
        theme.mono_font_size = px(12.);

        // Toasts land in the list's lower-left corner. The library puts them top
        // right, which in this window is the table header, the first rows, the
        // panel's title, its destination line and its replace switch — a run's
        // failure covered the very results it was reporting, and an error stays up
        // until it is dismissed. The bottom margin clears the status bar and the
        // floating bar so a message never lands on a control.
        theme.notification.placement = gpui_kit::Anchor::BottomLeft;
        theme.notification.margins.bottom = px(audit::BAR_CLEARANCE + 16.);
    });
}

/// Everything the window needs to open. A struct rather than nine positional
/// arguments, three of which are `usize` and two of which are `bool`.
struct Launch {
    root: PathBuf,
    entries: Vec<Entry>,
    skipped_heic: usize,
    skipped_packages: usize,
    unreadable: Vec<PathBuf>,
    walk_errors: Vec<PathBuf>,
    existing_output: usize,
    open_single: bool,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    grid: bool,
    recent_folders: Vec<PathBuf>,
    columns: settings::ColumnPrefs,
    output: settings::Output,
    include_subfolders: bool,
    sidebar_open: bool,
    rail_width: Option<f32>,
}

/// The update banner sits above the audit; `Root` mounts dialogs, sheets and
/// notifications over both on its own.
struct WindowContent {
    audit: gpui_kit::Entity<audit::Audit>,
}

impl Render for WindowContent {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<Self>,
    ) -> impl IntoElement {
        let content = gpui_kit::div().flex().flex_col().size_full();
        #[cfg(not(feature = "updater"))]
        let _ = cx;
        #[cfg(feature = "updater")]
        let content = content.children(self.audit.update(cx, |audit, cx| audit.update_banner(cx)));
        gpui_kit::div()
            .relative()
            .size_full()
            .child(content.child(gpui_kit::div().flex_1().min_h_0().child(self.audit.clone())))
    }
}

fn run_window(launch: Launch, startup_path: Option<PathBuf>, pending_crash: Option<PathBuf>) {
    application()
        // Every `IconName` is an SVG loaded through the app's asset source. Without
        // this the icons resolve to nothing and the toolbar renders as bare words.
        .with_assets(assets::Assets)
        .run(move |cx: &mut App| {
            init_theme(cx);
            // GPUI's macOS default keeps the process alive after the last window
            // closes, which suits a document-based app with a menu bar to come back
            // through. This is a single-window tool: the red light means quit.
            cx.set_quit_mode(gpui_kit::QuitMode::LastWindowClosed);

            // The thumbnail cache grows with every folder ever opened. Bound it once,
            // here, where a whole-directory pass costs a thread nobody waits for.
            cx.background_executor()
                .spawn(async { thumbs::trim_cache() })
                .detach();

            let remembered = settings::load();
            let (width, height) = restored_window_size(remembered.width, remembered.height);
            let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
            let mut audit_slot = None;
            let root = cx
                .open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        window_min_size: Some(size(px(WINDOW_MIN_WIDTH), px(WINDOW_MIN_HEIGHT))),
                        // Matches the desktop entry cargo-packager derives from
                        // product-name; a mismatch loses the icon under Wayland.
                        app_id: Some("press".to_string()),
                        ..Default::default()
                    },
                    |window, cx| {
                        let audit = audit::build_audit(launch, window, cx);
                        audit_slot = Some(audit.clone());
                        // Root owns modal state; WindowContent paints its overlays.
                        let content = cx.new(|_cx| {
                            #[cfg(feature = "updater")]
                            _cx.observe(&audit, |_, _, cx| cx.notify()).detach();
                            WindowContent { audit }
                        });
                        cx.new(|cx| Root::new(content, window, cx).bg(cx.theme().background))
                    },
                )
                .unwrap();
            if let Some(audit) = audit_slot {
                if let Some(path) = startup_path {
                    audit.update(cx, |audit, cx| audit.request_path(path, cx));
                }
                #[cfg(feature = "updater")]
                audit.update(cx, |audit, cx| audit.check_for_updates(false, cx));
                // cfg! keeps the call compiled (and the module alive) on every
                // platform while running it only where a menu bar exists.
                if cfg!(target_os = "macos") {
                    menus::init(audit.clone(), cx);
                }
                audit::register_quit_flush(audit, cx);
            }
            cx.activate(true);
            schedule_pending_crash_prompt(&root, cx, pending_crash, crash::defer_prompt);
        });
}

/// The Root owns the dialog layer, so wait until its window exists before asking
/// crash reporting to defer its prompt onto that still-open window.
fn schedule_pending_crash_prompt(
    root: &WindowHandle<Root>,
    cx: &mut App,
    pending_crash: Option<PathBuf>,
    defer_prompt: impl FnOnce(&Window, &mut App, Option<PathBuf>),
) {
    root.update(cx, |_, window, cx| defer_prompt(window, cx, pending_crash))
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Context, IntoElement, Render, TestAppContext};

    /// A reader that has gone away, and a stdout that is genuinely broken.
    struct FailingWriter(std::io::ErrorKind);

    impl std::io::Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(self.0))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct CrashWindowHarness;

    impl Render for CrashWindowHarness {
        fn render(
            &mut self,
            _window: &mut gpui_kit::Window,
            _cx: &mut Context<Self>,
        ) -> impl IntoElement {
            gpui_kit::div().size_full()
        }
    }

    fn parse(arguments: &[&str]) -> Result<Args, String> {
        parse_args_from(arguments.iter().map(|argument| (*argument).to_string()))
    }

    /// macOS hands out `/var/folders/...`, and `/var` is a symlink to `/private/var`.
    /// `Context` canonicalizes its roots, so a fixture that starts from the aliased
    /// spelling compares two different names.
    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("press-cli-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root.canonicalize().unwrap()
    }

    fn write_photo(path: &Path, width: u32, height: u32) {
        convert::tests::photo(width, height).save(path).unwrap();
    }

    fn probe_all(paths: &[PathBuf]) -> Vec<Entry> {
        paths
            .iter()
            .map(|path| scan::probe(path).expect("the fixture is an image"))
            .collect()
    }

    /// Plan a run over every entry, the way `main` does.
    #[allow(clippy::too_many_arguments)]
    fn plan_queue<'a>(
        root: &Path,
        destination: &convert::Destination,
        entries: &'a [Entry],
        format: Format,
        quality: Quality,
        max_edge: MaxEdge,
        skip_existing: bool,
        avif_speed: Option<u8>,
    ) -> Queued<'a> {
        let sources: Vec<PathBuf> = entries.iter().map(|entry| entry.path.clone()).collect();
        let planned = convert::plan_outputs(root, &sources, &sources, destination, format);
        let audited: Vec<&Entry> = entries.iter().collect();
        queue_run(
            &audited,
            &planned,
            skip_existing,
            true,
            destination.manifest,
            root,
            destination.out_dir,
            format,
            quality,
            max_edge,
            avif_speed,
        )
    }

    /// The same plan against a destination with no history, which is every run that
    /// is not replacing.
    fn plan_run<'a>(
        root: &Path,
        out_dir: &Path,
        entries: &'a [Entry],
        format: Format,
        skip_existing: bool,
    ) -> Queued<'a> {
        plan_queue(
            root,
            &convert::tests::plain(out_dir),
            entries,
            format,
            Quality::lossy(80.),
            MaxEdge::FULL,
            skip_existing,
            None,
        )
    }

    fn convert_all(
        root: &Path,
        out_dir: &Path,
        entries: &[Entry],
        format: Format,
    ) -> ConversionRun {
        let destination = convert::tests::plain(out_dir);
        let queued = plan_queue(
            root,
            &destination,
            entries,
            format,
            Quality::lossy(80.),
            MaxEdge::FULL,
            false,
            None,
        );
        convert_headless(
            root,
            &queued,
            &destination,
            format,
            Quality::lossy(80.),
            MaxEdge::FULL,
            true,
            false,
        )
    }

    #[test]
    fn flags_parse_into_their_fields() {
        let cases = [
            (
                vec!["--convert", "--avif", "--quality", "40", "x"],
                Command::Convert,
                Format::Avif,
                Quality::lossy(40.),
                MaxEdge::FULL,
                false,
                false,
                "x",
            ),
            (
                vec!["--max-edge", "1600", "--lossless", "--grid", "x"],
                Command::Window,
                Format::WebP,
                Quality::LOSSLESS,
                MaxEdge(Some(1600)),
                true,
                false,
                "x",
            ),
            (
                vec!["convert", "x", "--format", "jxl", "--lossless", "--json"],
                Command::Convert,
                Format::JpegXl,
                Quality::LOSSLESS,
                MaxEdge::FULL,
                false,
                true,
                "x",
            ),
        ];

        for (arguments, command, format, quality, max_edge, grid, json, root) in cases {
            let args = parse(&arguments).unwrap();
            assert_eq!(args.command, command);
            assert_eq!(args.format, format);
            assert_eq!(args.quality, quality);
            assert_eq!(args.max_edge, max_edge);
            assert_eq!(args.grid, grid);
            assert_eq!(args.json, json);
            assert_eq!(args.root, Some(PathBuf::from(root)));
        }
    }

    #[test]
    fn saved_plan_commands_require_explicit_bindings_and_one_mode() {
        let plan = parse(&[
            "plan",
            "--root",
            "source",
            "--output",
            "output",
            "--plan",
            "plan.json",
        ])
        .unwrap();
        assert_eq!(plan.command, Command::Plan);
        assert_eq!(plan.plan_root.as_deref(), Some(Path::new("source")));
        assert_eq!(plan.plan_file.as_deref(), Some(Path::new("plan.json")));
        assert_eq!(plan.output.as_deref(), Some(Path::new("output")));

        let execute = parse(&[
            "execute",
            "plan.json",
            "--root",
            "source",
            "--output",
            "output",
            "--retry-failed",
        ])
        .unwrap();
        assert_eq!(execute.command, Command::Execute);
        assert!(execute.retry_failed);
        assert!(!execute.continue_unstarted);

        assert!(
            parse(&[
                "execute",
                "plan.json",
                "--root",
                "source",
                "--output",
                "output"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "execute",
                "plan.json",
                "--root",
                "source",
                "--output",
                "output",
                "--continue-unstarted",
                "--retry-failed",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "reconcile",
                "plan.json",
                "--root",
                "source",
                "--output",
                "output",
                "--cancel",
            ])
            .is_err()
        );
        assert!(parse(&["convert", "source", "--cancel"]).is_err());
        assert!(
            parse(&[
                "plan",
                "--root",
                "source",
                "--output",
                "output",
                "--plan",
                "plan.json",
                "--cancel",
            ])
            .is_err()
        );
    }

    #[test]
    fn the_jpeg_and_same_formats_parse_and_refuse_lossless() {
        assert_eq!(parse(&["--jpeg", "x"]).unwrap().format, Format::Jpeg);
        assert_eq!(
            parse(&["--format", "jpeg", "x"]).unwrap().format,
            Format::Jpeg
        );
        assert_eq!(
            parse(&["convert", "x", "--format", "same", "--max-edge", "1600"])
                .unwrap()
                .format,
            Format::Same
        );
        assert!(parse(&["--jpeg", "--lossless"]).is_err());
        assert!(parse(&["--format", "same", "--lossless"]).is_err());
        match parse(&["--format", "bmp"]) {
            Err(error) => assert!(error.contains("same"), "{error}"),
            Ok(_) => panic!("an unknown format must be an error"),
        }
    }

    #[test]
    fn a_bad_quality_value_is_an_error_not_a_default() {
        match parse(&["--quality", "abc"]) {
            Err(error) => assert!(error.contains("--quality")),
            Ok(_) => panic!("a bad quality value must be an error"),
        }
    }

    #[test]
    fn a_non_finite_quality_is_an_error() {
        for value in ["NaN", "inf", "-inf"] {
            assert!(parse(&["--quality", value]).is_err(), "accepted {value}");
        }
    }

    #[test]
    fn quality_outside_the_documented_range_is_an_error() {
        for value in ["0", "101", "-3"] {
            assert!(parse(&["--quality", value]).is_err(), "accepted {value}");
        }
    }

    #[test]
    fn lossless_avif_is_rejected_in_either_flag_order() {
        assert!(parse(&["--avif", "--lossless"]).is_err());
        assert!(parse(&["--lossless", "--avif"]).is_err());
    }

    #[test]
    fn a_bad_max_edge_value_is_an_error_not_a_default() {
        match parse(&["--max-edge", "abc"]) {
            Err(error) => assert!(error.contains("--max-edge")),
            Ok(_) => panic!("a bad max edge value must be an error"),
        }
    }

    #[test]
    fn a_zero_max_edge_is_an_error() {
        match parse(&["--max-edge", "0"]) {
            Err(error) => assert!(error.contains("--max-edge")),
            Ok(_) => panic!("a zero max edge must be an error"),
        }
    }

    /// Zero is a real speed, so it cannot be dropped as falsy, and the range is
    /// libaom's own. An unset flag stays unset: the settings file is asked next.
    #[test]
    fn the_avif_speed_flag_takes_zero_to_ten_and_nothing_else() {
        assert_eq!(
            parse(&["--avif-speed", "8", "x"]).unwrap().avif_speed,
            Some(8)
        );
        assert_eq!(
            parse(&["--avif-speed", "0", "x"]).unwrap().avif_speed,
            Some(0)
        );
        assert_eq!(parse(&["--avif", "x"]).unwrap().avif_speed, None);
        for value in ["11", "-1", "fast"] {
            match parse(&["--avif-speed", value]) {
                Err(error) => assert!(error.contains("--avif-speed"), "{value}: {error}"),
                Ok(_) => panic!("accepted --avif-speed {value}"),
            }
        }
        // It changes the output, so it is a conversion option like the rest.
        assert!(parse(&["audit", "x", "--avif-speed", "8"]).is_err());
    }

    fn preset_fixture(dir: &std::path::Path) -> String {
        let path = dir.join("night.json");
        std::fs::write(
            &path,
            r#"{"schema":1,"id":"night","name":"Night","revision":2,"provenance":"personal","format":"avif","quality":{"lossy":60.0},"max_edge":2400,"avif_speed":9}"#,
        )
        .unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn preset_file_resolves_base_and_explicit_flags_override_in_any_order() {
        let base = temp_root("preset-base");
        let file = preset_fixture(&base);
        let args = parse(&["--preset-file", &file, "x"]).unwrap();
        assert_eq!(args.format, Format::Avif);
        assert_eq!(args.quality, Quality::lossy(60.));
        assert_eq!(args.max_edge, MaxEdge(Some(2400)));
        assert_eq!(args.avif_speed, Some(9));
        let preset = args.preset.expect("the base recipe is kept");
        assert_eq!((preset.name.as_str(), preset.revision), ("Night", 2));
        assert!(args.preset_overrides.is_empty());
        // An explicit flag wins no matter which side of the file it stands on.
        for argv in [
            vec!["--preset-file", file.as_str(), "--quality", "70", "x"],
            vec!["--quality", "70", "--preset-file", file.as_str(), "x"],
        ] {
            let args = parse(&argv).unwrap();
            assert_eq!(args.quality, Quality::lossy(70.));
            assert_eq!(
                args.format,
                Format::Avif,
                "the base still provides the rest"
            );
            assert_eq!(args.preset_overrides, ["--quality"]);
        }
        // The window resolves the same base through the same code.
        let args = parse(&["--preset-file", &file, "--max-edge", "1600"]).unwrap();
        assert_eq!(args.max_edge, MaxEdge(Some(1600)));
        assert_eq!(args.preset_overrides, ["--max-edge"]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn preset_file_failures_name_the_file() {
        let base = temp_root("preset-bad");
        assert!(parse(&["--preset-file", "--quality"]).is_err());
        let missing = base.join("missing.json");
        match parse(&["--preset-file", &missing.to_string_lossy(), "x"]) {
            Err(error) => assert!(error.contains("--preset-file"), "{error}"),
            Ok(_) => panic!("a missing preset file must fail"),
        }
        let bad = base.join("bad.json");
        std::fs::write(&bad, b"{\"schema\":99}").unwrap();
        match parse(&["--preset-file", &bad.to_string_lossy(), "x"]) {
            Err(error) => assert!(error.contains("--preset-file"), "{error}"),
            Ok(_) => panic!("a future-schema preset must fail"),
        }
        assert!(parse(&["audit", "x", "--preset-file", "f"]).is_err());
        assert!(parse(&["restore", "x", "--preset-file", "f"]).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_missing_value_is_an_error() {
        for arguments in [
            ["--quality"].as_slice(),
            ["--max-edge"].as_slice(),
            ["--avif-speed"].as_slice(),
            ["--preset-file"].as_slice(),
        ] {
            assert!(parse(arguments).is_err());
        }
    }

    #[test]
    fn an_unknown_option_is_collected_not_a_path() {
        let args = parse(&["--nope", "/tmp"]).unwrap();
        assert_eq!(args.root, Some(PathBuf::from("/tmp")));
        assert_eq!(args.unknown, ["--nope"]);
    }

    #[test]
    fn a_double_dash_ends_option_parsing() {
        let args = parse(&["--", "-photos"]).unwrap();
        assert_eq!(args.root, Some(PathBuf::from("-photos")));
        assert!(args.unknown.is_empty());
    }

    #[test]
    fn headless_commands_are_strict_and_take_one_target() {
        let audit = parse(&["audit", "/photos", "--json"]).unwrap();
        assert_eq!(audit.command, Command::Audit);
        assert!(audit.json);
        assert!(parse(&["audit", "/photos", "--quality", "80"]).is_err());
        assert!(parse(&["convert", "one", "two"]).is_err());
        assert!(parse(&["--json", "/photos"]).is_err());
    }

    /// Headless conversion establishes the same output context as the window, so the
    /// default destination has to keep working through it.
    #[test]
    fn headless_conversion_writes_into_the_established_default_output() {
        let root = std::env::temp_dir().join(format!("press-headless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // macOS hands out `/var/folders/...`, and `/var` is a symlink to
        // `/private/var`. `Context` canonicalizes its roots, so a fixture that
        // starts from the aliased spelling compares two different names.
        let root = root.canonicalize().unwrap();
        let source = root.join("photo.png");
        image::RgbImage::from_fn(64, 64, |x, y| {
            let hash = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(2_246_822_519);
            image::Rgb([(hash >> 8) as u8, (hash >> 16) as u8, (hash >> 24) as u8])
        })
        .save(&source)
        .unwrap();
        let entries = probe_all(&[source]);

        let context = settings::Output::Optimized
            .context(&root)
            .expect("the default output establishes");
        let run = convert_all(&root, context.output_root(), &entries, Format::WebP);

        assert_eq!(run.failed, 0);
        assert_eq!(run.files.len(), 1);
        assert_eq!(run.files[0].status, "converted");
        assert!(root.join(scan::OUTPUT_DIR).join("photo.webp").is_file());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_output_folder_is_a_conversion_option_with_a_short_alias() {
        for flag in ["--output", "-o"] {
            assert_eq!(
                parse(&["convert", "/photos", flag, "/exports"])
                    .unwrap()
                    .output,
                Some(PathBuf::from("/exports")),
                "{flag}"
            );
        }
        assert!(parse(&["convert", "/photos"]).unwrap().output.is_none());
        assert!(parse(&["convert", "/photos", "--output"]).is_err());
        assert!(parse(&["convert", "/photos", "--output", ""]).is_err());
        assert!(parse(&["audit", "/photos", "--output", "/exports"]).is_err());
        assert!(parse(&["/photos", "--output", "/exports"]).is_err());
        assert!(parse(&["update", "-o", "/exports"]).is_err());
    }

    #[test]
    fn options_refuse_to_eat_the_next_flag_as_their_value() {
        assert!(parse(&["convert", "/photos", "--output", "--replace"]).is_err());
        assert!(parse(&["convert", "/photos", "-o", "--json"]).is_err());
        assert!(parse(&["convert", "/photos", "--format", "--replace"]).is_err());
        assert!(parse(&["convert", "/photos", "--max-edge", "--dry-run"]).is_err());
        assert!(parse(&["convert", "/photos", "--avif-speed", "--json"]).is_err());
        assert!(parse(&["convert", "/photos", "--quality", "--json"]).is_err());
        assert!(
            parse(&["convert", "/photos", "-o", "--output"])
                .is_err_and(|message| message.contains("--output needs a folder"))
        );
        assert_eq!(
            parse(&["convert", "/photos", "--output", "/exports"])
                .unwrap()
                .output,
            Some(PathBuf::from("/exports"))
        );
        assert!(matches!(
            parse(&["convert", "/photos", "--format", "avif"])
                .unwrap()
                .format,
            Format::Avif
        ));
        assert_eq!(
            parse(&["convert", "/photos", "--max-edge", "1600"])
                .unwrap()
                .max_edge
                .0,
            Some(1600)
        );
        assert_eq!(
            parse(&["convert", "/photos", "--avif-speed", "6"])
                .unwrap()
                .avif_speed,
            Some(6)
        );
    }

    /// `--output` establishes the window's own boundary, so a folder outside the
    /// audited tree has to take every file, subfolders and all.
    #[test]
    fn a_chosen_output_folder_outside_the_root_takes_every_file() {
        let base = temp_root("output");
        let root = base.join("photos");
        let album = root.join("album");
        std::fs::create_dir_all(&album).unwrap();
        let exports = base.join("exports");
        write_photo(&root.join("one.png"), 64, 64);
        write_photo(&album.join("two.png"), 48, 48);
        let entries = probe_all(&[root.join("one.png"), album.join("two.png")]);

        let context = settings::Output::Folder(exports.clone())
            .context(&root)
            .expect("a folder outside the root establishes");
        assert_eq!(context.output_root(), exports);
        let run = convert_all(&root, context.output_root(), &entries, Format::WebP);

        assert_eq!(run.failed, 0);
        assert_eq!(run.files.len(), 2);
        assert!(run.files.iter().all(|file| file.status == "converted"));
        assert!(exports.join("one.webp").is_file());
        assert!(exports.join("album").join("two.webp").is_file());
        assert!(!root.join(scan::OUTPUT_DIR).exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn skip_existing_is_a_conversion_option() {
        assert!(
            parse(&["convert", "/photos", "--skip-existing"])
                .unwrap()
                .skip_existing
        );
        assert!(!parse(&["convert", "/photos"]).unwrap().skip_existing);
        assert!(parse(&["audit", "/photos", "--skip-existing"]).is_err());
        assert!(parse(&["/photos", "--skip-existing"]).is_err());
        assert!(parse(&["skill", "--skip-existing"]).is_err());
    }

    #[test]
    fn targets_name_a_recipe_and_a_namespace() {
        let args = parse(&["convert", "/photos", "--target", "night=web"]).unwrap();
        assert_eq!(args.targets.len(), 1);
        assert_eq!(args.targets[0].recipe, "night");
        assert_eq!(args.targets[0].out.as_os_str(), "web");
        let args = parse(&[
            "convert",
            "/photos",
            "--target",
            "night=web",
            "--target",
            "night=small",
        ])
        .unwrap();
        assert_eq!(args.targets.len(), 2);
        assert!(parse(&["convert", "/photos", "--target", "night"]).is_err());
        assert!(parse(&["convert", "/photos", "--target", "=web"]).is_err());
        assert!(parse(&["convert", "/photos", "--target", "night="]).is_err());
        assert!(parse(&["audit", "x", "--target", "night=web"]).is_err());
        assert!(parse(&["convert", "x", "--target", "night=web", "--replace"]).is_err());
        assert!(parse(&["convert", "x", "--target", "night=web", "--quality", "70"]).is_err());
        assert!(
            parse(&[
                "convert",
                "x",
                "--target",
                "night=web",
                "--preset-file",
                "f"
            ])
            .is_err()
        );
        assert!(parse(&["convert", "x", "--target", "n=/abs"]).is_err());
        assert!(parse(&["convert", "x", "--target", "n=a", "--target", "m=a"]).is_err());
        assert!(parse(&["convert", "x", "--target", "n=a", "--target", "m=a/b"]).is_err());
    }

    /// `press skill` prints the checked-in document verbatim, so the agent
    /// contract cannot drift from the file agents actually read.
    #[test]
    fn the_printed_skill_is_the_checked_in_skill() {
        for marker in [
            "press convert <file-or-folder> --format webp --quality 80 --json",
            "schema-two error document",
            "recipe fingerprint and the source content hash",
            "press compare <file> --format avif --quality 60 --json",
        ] {
            assert!(
                AGENT_SKILL.contains(marker),
                "the skill still says: {marker}"
            );
        }
        // Every topic the core names is one the binary prints, and the other way
        // round, so an agent following the table never meets a missing page.
        for (name, page) in SKILL_TOPICS {
            assert!(
                AGENT_SKILL.contains(&format!("| `{name}` |")),
                "the core names {name}"
            );
            assert!(page.starts_with("# "), "{name} is a page");
        }
        assert_eq!(AGENT_SKILL.matches("\n| `").count(), SKILL_TOPICS.len());
        let handoff = SKILL_TOPICS.iter().find(|(name, _)| *name == "handoff");
        assert!(handoff.is_some_and(|(_, page)| page.contains("Map an ImageGuide report")));
        assert!(parse(&["skill", "plans"]).is_ok());
        assert!(parse(&["update", "plans"]).is_err());
    }

    /// An agent asking one command for help gets that command's options, by any of
    /// the three spellings, and not every other command's flags with them.
    #[test]
    fn a_command_s_help_lists_only_the_options_it_accepts() {
        for arguments in [
            &["convert", "--help"][..],
            &["help", "convert"],
            &["--help", "convert"],
            &["convert", "photos", "-h"],
        ] {
            assert_eq!(
                parse(arguments).unwrap().help_topic,
                Some(Command::Convert),
                "{arguments:?}"
            );
        }
        assert_eq!(parse(&["photos", "--help"]).unwrap().help_topic, None);
        let convert = help(Some(Command::Convert));
        assert!(convert.contains("--dry-run"), "{convert}");
        assert!(!convert.contains("--payer"), "{convert}");
        assert!(!convert.contains("press audit"), "{convert}");
        assert!(help(None).contains("--payer"));
        for (command, ..) in COMMANDS {
            assert!(help(Some(*command)).contains("--help"));
        }
    }

    #[test]
    fn psnr_is_none_for_identical_pixels_and_falls_as_they_move() {
        let base = image::RgbaImage::from_pixel(4, 4, image::Rgba([100, 100, 100, 255]));
        let near = image::RgbaImage::from_pixel(4, 4, image::Rgba([101, 100, 100, 255]));
        let far = image::RgbaImage::from_pixel(4, 4, image::Rgba([140, 100, 100, 255]));
        assert_eq!(psnr(&base, &base), None);
        let (near, far) = (psnr(&base, &near).unwrap(), psnr(&base, &far).unwrap());
        assert!(near > far, "{near} > {far}");
        // One step on one of four channels: MSE 0.25, so 10*log10(255²/0.25).
        assert!((near - 54.15).abs() < 0.01, "{near}");
    }

    #[test]
    fn compare_takes_one_file_and_recipe_options() {
        let parsed = parse(&["compare", "a.png", "--avif", "--out", "pair.png", "--json"]).unwrap();
        assert_eq!(parsed.command, Command::Compare);
        assert_eq!(parsed.compare_out, Some(PathBuf::from("pair.png")));
        assert!(parse(&["compare", "a.png", "--replace"]).is_err());
        assert!(parse(&["compare", "a.png", "--output", "x"]).is_err());
        assert!(parse(&["compare", "a.png", "--target", "recommended=web"]).is_err());
        assert!(parse(&["convert", "a.png", "--out", "pair.png"]).is_err());
    }

    #[test]
    fn ai_takes_a_tool_one_file_and_consent() {
        let parsed = parse(&["ai", "upscale", "a.png", "--allow-download", "--json"]).unwrap();
        assert_eq!(parsed.ai_tool, Some(crate::local_ai::Tool::Upscale));
        assert_eq!(parsed.root, Some(PathBuf::from("a.png")));
        assert!(parsed.allow_download);
        assert_eq!(
            parse(&["ai", "remove-background", "a.png"])
                .unwrap()
                .ai_tool,
            Some(crate::local_ai::Tool::RemoveBackground)
        );
        assert!(parse(&["ai", "a.png"]).is_err(), "a path is not a verb");
        assert!(parse(&["ai"]).is_err());
        assert!(parse(&["ai", "upscale", "a.png", "--avif"]).is_err());
        assert!(parse(&["convert", "a.png", "--allow-download"]).is_err());
    }

    #[test]
    fn sirv_takes_a_verb_a_folder_and_per_run_consent() {
        let parsed = parse(&[
            "sirv",
            "push",
            "photos",
            "--remote",
            "/web",
            "--allow-upload",
            "--replace-changed",
        ])
        .unwrap();
        assert_eq!(parsed.sirv_verb, Some(remote_cli::SirvVerb::Push));
        assert_eq!(parsed.sirv_remote.as_deref(), Some("/web"));
        assert!(parsed.allow_upload && parsed.replace_changed);
        assert!(
            parse(&["sirv", "photos"]).is_err(),
            "a folder is not a verb"
        );
        assert!(parse(&["sirv", "pull", "photos", "--allow-upload"]).is_err());
        assert!(parse(&["sirv", "status", "photos", "--avif"]).is_err());
        assert!(parse(&["convert", "photos", "--allow-upload"]).is_err());
        assert!(parse(&["convert", "photos", "--remote", "/web"]).is_err());
    }

    #[test]
    fn live_studio_verbs_take_their_own_consent_and_no_rehearsal_flags() {
        let parsed = parse(&[
            "studio",
            "run",
            "--tool",
            "background-removal",
            "--image",
            "a.png",
            "--allow-upload",
            "--allow-spend",
            "--output",
            "out",
        ])
        .unwrap();
        assert!(parsed.allow_upload && parsed.allow_spend);
        assert_eq!(parsed.output, Some(PathBuf::from("out")));
        assert!(
            parse(&[
                "studio",
                "alt-text",
                "--url",
                "https://a/b.jpg",
                "--allow-spend"
            ])
            .is_ok()
        );
        assert!(parse(&["studio", "credits"]).is_ok());
        assert!(parse(&["studio", "credits", "--allow-spend"]).is_err());
        assert!(parse(&["studio", "alt-text", "--allow-upload"]).is_err());
        assert!(parse(&["studio", "run", "--tool", "sharpen"]).is_err());
        assert!(parse(&["studio", "run", "--fake", "script.json"]).is_err());
        assert!(parse(&["studio", "quote", "--allow-spend"]).is_err());
        assert!(parse(&["studio", "quote", "--output", "out"]).is_err());
        assert!(parse(&["studio", "credits", "--url", "https://a/b.jpg"]).is_err());
    }

    #[test]
    fn only_belongs_to_a_plain_convert() {
        let parsed = parse(&["convert", "photos", "--only", "a.png", "--only", "b/c.png"]).unwrap();
        assert_eq!(
            parsed.only,
            [PathBuf::from("a.png"), PathBuf::from("b/c.png")]
        );
        assert!(parse(&["audit", "photos", "--only", "a.png"]).is_err());
        assert!(parse(&["photos", "--only", "a.png"]).is_err());
        assert!(
            parse(&[
                "convert",
                "photos",
                "--only",
                "a.png",
                "--target",
                "recommended=web"
            ])
            .is_err()
        );
        assert!(parse(&["convert", "photos", "--only", "--json"]).is_err());
    }

    /// The point of the flag: a re-run over a tree that mostly has not changed does
    /// the work only for the files that did.
    #[test]
    fn skip_existing_leaves_a_current_output_and_converts_a_stale_one() {
        let base = temp_root("skip");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let out_dir = base.join("exports");
        std::fs::create_dir_all(&out_dir).unwrap();
        write_photo(&root.join("current.png"), 64, 64);
        write_photo(&root.join("stale.png"), 64, 64);
        let entries = probe_all(&[root.join("current.png"), root.join("stale.png")]);

        // One output is written now, so it is not older than its source. The other is
        // backdated, which is what an edited source looks like to the next run.
        std::fs::write(out_dir.join("current.webp"), b"already converted").unwrap();
        std::fs::write(out_dir.join("stale.webp"), b"out of date").unwrap();
        let stale = std::fs::File::options()
            .write(true)
            .open(out_dir.join("stale.webp"))
            .unwrap();
        stale
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        drop(stale);

        let queued = plan_run(&root, &out_dir, &entries, Format::WebP, true);

        assert_eq!(queued.skipped.len(), 1);
        assert_eq!(
            queued.skipped[0].source,
            path_text(&root.join("current.png"))
        );
        assert!(queued.skipped[0].skipped);
        assert_eq!(
            queued.skipped[0].reason.as_deref(),
            Some("the output is not older than the source")
        );
        assert_eq!(queued.skipped[0].output_bytes, Some(17));
        assert_eq!(queued.entries.len(), 1);
        assert_eq!(queued.entries[0].path, root.join("stale.png"));

        let run = convert_headless(
            &root,
            &queued,
            &convert::tests::plain(&out_dir),
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            true,
            false,
        );
        assert_eq!(run.failed, 0);
        // The report names every outcome: the converted stale file and the
        // skipped current one side by side.
        assert_eq!(run.files.len(), 2);
        assert!(run.files.iter().any(|file| file.status == "converted"));
        assert!(run.files.iter().any(|file| file.status == "skipped"));
        // The skipped output is untouched; the stale one was rewritten.
        assert_eq!(
            std::fs::read(out_dir.join("current.webp")).unwrap(),
            b"already converted"
        );
        assert!(std::fs::metadata(out_dir.join("stale.webp")).unwrap().len() > 100);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn skip_existing_rebuilds_when_bytes_changed_under_the_same_timestamp() {
        let base = temp_root("skip-hash");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let out_dir = base.join("exports");
        std::fs::create_dir_all(&out_dir).unwrap();
        let source = root.join("shot.png");
        write_photo(&source, 64, 64);
        let output = out_dir.join("shot.webp");
        std::fs::write(&output, b"already converted").unwrap();
        record_at(
            &root,
            &out_dir,
            &source,
            &output,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            None,
        );
        // Different bytes, then backdate the source so timestamps alone would
        // call the output current: only the recorded content hash rebuilds.
        write_photo(&source, 32, 32);
        backdate(&source);
        let entries = probe_all(&[source]);
        let queued = plan_history(
            &root,
            &out_dir,
            &entries,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            true,
            None,
        );
        assert!(
            queued.skipped.is_empty(),
            "the edit rebuilds despite the timestamps"
        );
        assert_eq!(queued.entries.len(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Plan with the manifest the out dir actually holds, the way `main` does.
    #[allow(clippy::too_many_arguments)]
    fn plan_history<'a>(
        root: &Path,
        out_dir: &Path,
        entries: &'a [Entry],
        format: Format,
        quality: Quality,
        max_edge: MaxEdge,
        skip_existing: bool,
        avif_speed: Option<u8>,
    ) -> Queued<'a> {
        let recorded = manifest::load(out_dir);
        let destination = convert::Destination {
            out_dir,
            backups: None,
            manifest: &recorded,
        };
        let sources: Vec<PathBuf> = entries.iter().map(|entry| entry.path.clone()).collect();
        let planned = convert::plan_outputs(root, &sources, &sources, &destination, format);
        let audited: Vec<&Entry> = entries.iter().collect();
        queue_run(
            &audited,
            &planned,
            skip_existing,
            true,
            &recorded,
            root,
            out_dir,
            format,
            quality,
            max_edge,
            avif_speed,
        )
    }

    fn backdate(path: &Path) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("the fixture opens")
            .set_modified(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000),
            )
            .expect("the mtime is set");
    }

    #[allow(clippy::too_many_arguments)]
    fn record_at(
        root: &Path,
        out_dir: &Path,
        source: &Path,
        output: &Path,
        format: Format,
        quality: Quality,
        max_edge: MaxEdge,
        avif_speed: Option<u8>,
    ) {
        let record = manifest::Stamp::with_speed(format, quality, max_edge, avif_speed)
            .record((root, out_dir), source, output, output, None)
            .expect("the run records");
        manifest::append_record(out_dir, &record).expect("the record appends");
    }

    #[test]
    fn skip_existing_rebuilds_when_the_quality_changed() {
        let base = temp_root("skip-quality");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let out_dir = base.join("exports");
        std::fs::create_dir_all(&out_dir).unwrap();
        write_photo(&root.join("shot.png"), 64, 64);
        let entries = probe_all(&[root.join("shot.png")]);
        // An earlier run wrote this output at q60, and it is still current.
        std::fs::write(out_dir.join("shot.webp"), b"already converted").unwrap();
        backdate(&root.join("shot.png"));
        record_at(
            &root,
            &out_dir,
            &root.join("shot.png"),
            &out_dir.join("shot.webp"),
            Format::WebP,
            Quality::lossy(60.),
            MaxEdge::FULL,
            None,
        );
        let queued = plan_history(
            &root,
            &out_dir,
            &entries,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            true,
            None,
        );
        assert!(queued.skipped.is_empty(), "a quality change rebuilds");
        assert_eq!(queued.entries.len(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn skip_existing_skips_when_settings_match() {
        let base = temp_root("skip-match");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let out_dir = base.join("exports");
        std::fs::create_dir_all(&out_dir).unwrap();
        write_photo(&root.join("shot.png"), 64, 64);
        let entries = probe_all(&[root.join("shot.png")]);
        std::fs::write(out_dir.join("shot.webp"), b"already converted").unwrap();
        backdate(&root.join("shot.png"));
        record_at(
            &root,
            &out_dir,
            &root.join("shot.png"),
            &out_dir.join("shot.webp"),
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            None,
        );
        let queued = plan_history(
            &root,
            &out_dir,
            &entries,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            true,
            None,
        );
        assert_eq!(queued.skipped.len(), 1);
        assert!(queued.entries.is_empty());
        assert_eq!(
            queued.skipped[0].reason.as_deref(),
            Some("the output already matches webp q80 full")
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn skip_existing_rebuilds_when_the_avif_speed_changed() {
        let base = temp_root("skip-speed");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let out_dir = base.join("exports");
        std::fs::create_dir_all(&out_dir).unwrap();
        write_photo(&root.join("shot.png"), 64, 64);
        let entries = probe_all(&[root.join("shot.png")]);
        std::fs::write(out_dir.join("shot.avif"), b"already converted").unwrap();
        backdate(&root.join("shot.png"));
        // The record is stamped at speed 9; the run wants the default.
        record_at(
            &root,
            &out_dir,
            &root.join("shot.png"),
            &out_dir.join("shot.avif"),
            Format::Avif,
            Quality::lossy(60.),
            MaxEdge::FULL,
            Some(9),
        );
        let queued = plan_history(
            &root,
            &out_dir,
            &entries,
            Format::Avif,
            Quality::lossy(60.),
            MaxEdge::FULL,
            true,
            None,
        );
        assert!(queued.skipped.is_empty(), "a speed change rebuilds");
        assert_eq!(queued.entries.len(), 1);
        let queued = plan_history(
            &root,
            &out_dir,
            &entries,
            Format::Avif,
            Quality::lossy(60.),
            MaxEdge::FULL,
            true,
            Some(9),
        );
        assert_eq!(queued.skipped.len(), 1, "the same speed still skips");
        // And back: a default-speed record is stale under a speed-9 run.
        record_at(
            &root,
            &out_dir,
            &root.join("shot.png"),
            &out_dir.join("shot.avif"),
            Format::Avif,
            Quality::lossy(60.),
            MaxEdge::FULL,
            None,
        );
        let queued = plan_history(
            &root,
            &out_dir,
            &entries,
            Format::Avif,
            Quality::lossy(60.),
            MaxEdge::FULL,
            true,
            Some(9),
        );
        assert!(queued.skipped.is_empty(), "a speed change rebuilds");
        assert_eq!(queued.entries.len(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn skip_existing_converts_a_stale_output() {
        let base = temp_root("skip-stale");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let out_dir = base.join("exports");
        std::fs::create_dir_all(&out_dir).unwrap();
        write_photo(&root.join("shot.png"), 64, 64);
        let entries = probe_all(&[root.join("shot.png")]);
        // The output predates the source even though a record describes it.
        std::fs::write(out_dir.join("shot.webp"), b"out of date").unwrap();
        backdate(&out_dir.join("shot.webp"));
        record_at(
            &root,
            &out_dir,
            &root.join("shot.png"),
            &out_dir.join("shot.webp"),
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            None,
        );
        let queued = plan_history(
            &root,
            &out_dir,
            &entries,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            true,
            None,
        );
        assert!(queued.skipped.is_empty(), "a stale output converts");
        assert_eq!(queued.entries.len(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Without the flag nothing is skipped, however current the output is.
    #[test]
    fn a_run_without_skip_existing_queues_every_file() {
        let base = temp_root("no-skip");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let out_dir = base.join("exports");
        std::fs::create_dir_all(&out_dir).unwrap();
        write_photo(&root.join("one.png"), 48, 48);
        let entries = probe_all(&[root.join("one.png")]);
        std::fs::write(out_dir.join("one.webp"), b"already converted").unwrap();

        let queued = plan_run(&root, &out_dir, &entries, Format::WebP, false);

        assert!(queued.skipped.is_empty());
        assert_eq!(queued.entries.len(), 1);
        assert_eq!(run_tail(0, 0), "");
        assert_eq!(run_tail(2, 1), ", 2 skipped, 1 failed");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn dry_run_is_a_conversion_option() {
        assert!(parse(&["convert", "/photos", "--dry-run"]).unwrap().dry_run);
        assert!(!parse(&["convert", "/photos"]).unwrap().dry_run);
        assert!(
            parse(&["convert", "/photos", "--dry-run", "--json"])
                .unwrap()
                .json
        );
        assert!(
            parse(&["convert", "/photos", "--dry-run", "--skip-existing"])
                .unwrap()
                .skip_existing
        );
        assert!(parse(&["audit", "/photos", "--dry-run"]).is_err());
        assert!(parse(&["/photos", "--dry-run"]).is_err());
        assert!(parse(&["update", "--dry-run"]).is_err());
    }

    /// A dry run has to be worth reading and cost nothing: real planned names, a
    /// projection off real encodes, and not one byte on disk.
    #[test]
    fn a_dry_run_plans_and_projects_without_writing_anything() {
        let base = temp_root("dry");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let out_dir = base.join("exports");
        write_photo(&root.join("one.png"), 96, 96);
        write_photo(&root.join("two.png"), 96, 96);
        let entries = probe_all(&[root.join("one.png"), root.join("two.png")]);
        let queued = plan_run(&root, &out_dir, &entries, Format::WebP, false);

        let run = dry_run_headless(
            &queued,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            true,
        );

        assert_eq!(run.failed, 0);
        assert_eq!(run.files.len(), 2);
        assert!(run.files.iter().all(|file| file.status == "planned"));
        assert!(run.files.iter().all(|file| file.output.is_none()));
        assert_eq!(
            run.files[0].planned_output,
            Some(path_text(&out_dir.join("one.webp")))
        );
        assert!(run.before > 0);
        assert_eq!(run.after, 0);
        let (projected, samples) = run.projected.expect("real encodes stand behind this");
        assert!(projected > 0, "a dry run projects a size");
        assert_eq!(samples, 2);
        assert!(!out_dir.exists(), "a dry run writes nothing");

        let report = ConversionReport {
            schema_version: 2,
            command: "convert",
            target: path_text(&root),
            output: Some(path_text(&out_dir)),
            error: None,
            dry_run: true,
            subfolders: Some(true),
            options: ConversionOptions {
                format: Format::WebP.label(),
                quality: Some(80.),
                max_edge: None,
            },
            scan: ScanSummary::from_scan(&scan::Scan {
                entries: entries.clone(),
                skipped_heic: 0,
                skipped_packages: 0,
                unreadable: vec![],
                walk_errors: vec![],
                existing_output: 0,
            }),
            summary: ConversionSummary {
                attempted: entries.len(),
                converted: 0,
                failed: 0,
                skipped: 0,
                source_bytes: run.before,
                output_bytes: 0,
                grew: false,
                changed_bytes: 0,
                projected_bytes: Some(projected),
                projected_samples: Some(samples),
            },
            manifest: None,
            backup: None,
            files: run.files,
            targets: None,
            unreadable: vec![],
            walk_errors: vec![],
        };
        let json = serde_json::to_value(report).unwrap();
        assert_eq!(json["schema_version"], 2);
        assert!(
            json["error"].is_null(),
            "a run with a destination has no run error"
        );
        assert_eq!(json["dry_run"], true);
        assert_eq!(json["summary"]["converted"], 0);
        assert_eq!(json["summary"]["projected_bytes"], projected);
        assert_eq!(json["files"][0]["status"], "planned");
        assert!(json["files"][0]["planned_output"].is_string());
        std::fs::remove_dir_all(&base).unwrap();
    }
    /// A destination that never established is a run-level failure: every scanned
    /// target reports the one refusal, the document carries a null output plus the
    /// error, and the counts agree. An empty scan keeps the error with zero files.
    #[test]
    fn headless_invalid_output_context_reports_every_target_failed() {
        let base = temp_root("refused-output");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        write_photo(&root.join("one.png"), 16, 16);
        write_photo(&root.join("two.png"), 16, 16);
        let entries = probe_all(&[root.join("one.png"), root.join("two.png")]);
        let scanned = scan::Scan {
            entries,
            skipped_heic: 0,
            skipped_packages: 0,
            unreadable: vec![],
            walk_errors: vec![],
            existing_output: 0,
        };
        let reason = "output component is not a directory: /photos/optimized";
        let files = refused_files(&scanned, reason);
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|file| file.status == "failed"));
        assert!(
            files
                .iter()
                .all(|file| file.error.as_deref() == Some(reason)),
            "every target names the one refusal"
        );
        assert!(files.iter().all(|file| file.output.is_none()));

        let report = refused_report(
            &root,
            &scanned,
            Some(true),
            false,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            reason,
        );
        let json = serde_json::to_value(report).unwrap();
        assert_eq!(json["schema_version"], 2);
        assert!(json["output"].is_null());
        assert_eq!(json["error"].as_str(), Some(reason));
        assert_eq!(json["summary"]["attempted"], 2);
        assert_eq!(json["summary"]["converted"], 0);
        assert_eq!(json["summary"]["failed"], 2);
        assert_eq!(json["files"].as_array().unwrap().len(), 2);

        let empty = scan::Scan {
            entries: vec![],
            skipped_heic: 0,
            skipped_packages: 0,
            unreadable: vec![],
            walk_errors: vec![],
            existing_output: 0,
        };
        let json = serde_json::to_value(refused_report(
            &root,
            &empty,
            Some(true),
            false,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            reason,
        ))
        .unwrap();
        assert_eq!(json["error"].as_str(), Some(reason));
        assert_eq!(json["summary"]["attempted"], 0);
        assert!(json["files"].as_array().unwrap().is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A symlinked audited root establishes beneath its canonical target, so the
    /// report names the real destination rather than what was typed.
    #[cfg(unix)]
    #[test]
    fn headless_symlinked_root_reports_the_canonical_output() {
        use std::os::unix::fs::symlink;

        let base = temp_root("refused-alias").canonicalize().unwrap();
        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let alias = base.join("alias");
        symlink(&target, &alias).unwrap();
        let context = settings::Output::Optimized
            .context(&alias)
            .expect("an aliased root establishes");
        assert_eq!(context.output_root(), target.join(scan::OUTPUT_DIR));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn headless_symlinked_root_reports_the_canonical_output() {
        let base = temp_root("refused-alias").canonicalize().unwrap();
        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let alias = base.join("alias");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                alias.to_str().unwrap(),
                target.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let context = settings::Output::Optimized
            .context(&alias)
            .expect("an aliased root establishes");
        assert_eq!(context.output_root(), target.join(scan::OUTPUT_DIR));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The sampler takes one file from the middle of each slice and scales the whole
    /// slice by it. Handed a list in walk order, a slice pairs a heavy photo with a
    /// thumbnail and the thumbnail's ratio speaks for both, so the projection follows
    /// the small files. Sorted by weight, each heavy slice is sampled by a heavy file.
    #[test]
    fn a_projection_weighs_the_heavy_files_by_their_own_ratio() {
        let base = temp_root("projection");
        std::fs::create_dir_all(&base).unwrap();
        // Two per slice, sampled at the second: heavy files sit on the even positions,
        // where walk order would leave every one of them unsampled.
        let mut paths = Vec::new();
        for index in 0..64 {
            let path = base.join(format!("photo-{index:02}.png"));
            if index < 16 && index % 2 == 0 {
                write_photo(&path, 64, 64);
            } else {
                write_photo(&path, 16, 16);
            }
            paths.push(path);
        }
        let entries = probe_all(&paths);
        let heavy: u64 = entries.iter().filter(|entry| entry.bytes > 10_000).count() as u64;
        assert_eq!(heavy, 8, "the fixture has a heavy tail to weigh");
        let walk_order: Vec<&Entry> = entries.iter().collect();

        let truth: u64 = entries
            .iter()
            .map(|entry| {
                let (image, profile) =
                    scan::decode_for_conversion(&entry.path, MaxEdge::FULL).unwrap();
                convert::encode(
                    &image,
                    Format::WebP,
                    Quality::lossy(80.),
                    profile.as_deref(),
                )
                .unwrap()
                .len() as u64
            })
            .sum();
        let (projected, samples) = project_run(
            &walk_order,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
        )
        .expect("real encodes stand behind this");

        assert_eq!(samples, 32);
        assert!(truth > 0);
        let error = projected.abs_diff(truth) as f64 / truth as f64;
        assert!(
            error < 0.2,
            "projected {projected} against a real {truth}, {:.0}% out",
            error * 100.
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// `--format same` refuses a file whose name and bytes disagree, and a dry run can
    /// see that without decoding anything. Calling it "planned" would send a caller
    /// looking for an output that was never going to exist.
    #[test]
    fn a_dry_run_names_a_file_the_encoder_would_refuse_by_name() {
        let base = temp_root("refused");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let out_dir = base.join("exports");
        let liar = root.join("mislabelled.jpg");
        convert::tests::photo(48, 48)
            .save_with_format(&liar, image::ImageFormat::Png)
            .unwrap();
        write_photo(&root.join("honest.png"), 48, 48);
        let entries = probe_all(&[root.join("honest.png"), liar.clone()]);
        assert!(
            entries.iter().any(|entry| entry.extension_lies()),
            "the fixture lies about its extension"
        );

        let queued = plan_run(&root, &out_dir, &entries, Format::Same, false);
        let run = dry_run_headless(
            &queued,
            Format::Same,
            Quality::lossy(80.),
            MaxEdge::FULL,
            true,
        );

        assert_eq!(run.failed, 1);
        let refused = run
            .files
            .iter()
            .find(|file| file.source == path_text(&liar))
            .expect("the mislabelled file is reported");
        assert_eq!(refused.status, "failed");
        assert!(refused.planned_output.is_none());
        assert!(
            refused
                .error
                .as_deref()
                .is_some_and(|reason| reason.contains("named .jpg but the bytes are PNG")),
            "{:?}",
            refused.error
        );
        let planned = run
            .files
            .iter()
            .filter(|file| file.status == "planned")
            .count();
        assert_eq!(planned, 1);
        assert!(!out_dir.exists(), "a dry run writes nothing");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn convert_headless_flattens_transparent_png_to_jpeg_with_a_warning() {
        let base = temp_root("jpeg-flatten-cli");
        let root = base.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let out_dir = base.join("exports");
        let cutout = root.join("emaillist.png");
        let mut buffer = image::RgbaImage::from_pixel(32, 16, image::Rgba([20, 40, 60, 255]));
        for y in 0..16 {
            for x in 0..16 {
                buffer.put_pixel(x, y, image::Rgba([0, 0, 0, 0]));
            }
        }
        image::DynamicImage::ImageRgba8(buffer)
            .save_with_format(&cutout, image::ImageFormat::Png)
            .unwrap();

        let entries = probe_all(&[cutout]);
        let queued = plan_run(&root, &out_dir, &entries, Format::Jpeg, false);
        let manifest = manifest::Manifest::default();
        let destination = convert::Destination {
            out_dir: &out_dir,
            backups: None,
            manifest: &manifest,
        };
        let run = convert_headless(
            &root,
            &queued,
            &destination,
            Format::Jpeg,
            Quality::lossy(90.),
            MaxEdge::FULL,
            true,
            false,
        );

        assert_eq!(run.failed, 0);
        assert_eq!(run.warned, 1);
        assert_eq!(run.files.len(), 1);
        assert_eq!(run.files[0].status, "converted");
        assert_eq!(run.files[0].error, None);
        assert_eq!(
            run.files[0].warning.as_deref(),
            Some("transparency flattened onto white")
        );
        let written = out_dir.join("emaillist.jpg");
        let decoded = image::open(&written).expect("written JPEG opens").to_rgb8();
        assert!(
            decoded.get_pixel(4, 8).0.iter().all(|&c| c > 245),
            "transparent pixels flattened to white"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A chosen output under the audited folder is this run's own output. The walk has
    /// to skip it, or the next run audits what the last one wrote.
    #[test]
    fn a_chosen_output_under_the_root_becomes_the_walk_boundary() {
        let base = temp_root("boundary");
        let root = base.join("photos");
        std::fs::create_dir_all(root.join("exports")).unwrap();
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();

        assert_eq!(
            walk_output(&root, Some(&root.join("exports"))),
            root.join("exports")
        );
        assert_eq!(
            walk_output(&root, Some(&elsewhere)),
            root.join(scan::OUTPUT_DIR)
        );
        assert_eq!(walk_output(&root, None), root.join(scan::OUTPUT_DIR));
        // The context refuses this one by name; the walk must not empty the audit
        // before that refusal arrives.
        assert_eq!(walk_output(&root, Some(&root)), root.join(scan::OUTPUT_DIR));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The scriptable half of replace mode: convert in place, keep every original,
    /// and leave a record `press restore` can read on a later run.
    #[test]
    fn headless_replace_converts_in_place_and_restores_from_the_record() {
        let root = std::env::temp_dir().join(format!("press-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("album")).unwrap();
        let root = root.canonicalize().unwrap();
        let source = root.join("album").join("photo.png");
        image::RgbImage::from_fn(64, 64, |x, y| {
            let hash = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(2_246_822_519);
            image::Rgb([(hash >> 8) as u8, (hash >> 16) as u8, (hash >> 24) as u8])
        })
        .save(&source)
        .unwrap();
        let original = std::fs::read(&source).unwrap();
        let entries = vec![scan::probe(&source).expect("the fixture is an image")];

        let context = settings::Output::Replace
            .context(&root)
            .expect("replace mode establishes");
        let backups = manifest::backup_root(context.output_root());
        let recorded = manifest::load(context.output_root());
        let destination = convert::Destination {
            out_dir: context.output_root(),
            backups: Some(&backups),
            manifest: &recorded,
        };
        let queued = plan_queue(
            &root,
            &destination,
            &entries,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            false,
            None,
        );
        let run = convert_headless(
            &root,
            &queued,
            &destination,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            true,
            false,
        );

        assert_eq!(run.failed, 0);
        assert_eq!(run.files.len(), 1);
        assert_eq!(run.files[0].status, "converted");
        assert!(root.join("album").join("photo.webp").is_file());
        assert!(!source.exists(), "the original left its own name");
        assert_eq!(
            std::fs::read(backups.join("album").join("photo.png")).unwrap(),
            original,
            "the original is kept byte for byte"
        );
        assert_eq!(run.written_manifest, Some(manifest::path(&root)));
        let recorded = manifest::load(&root);
        assert_eq!(recorded.outputs.len(), 1);
        assert_eq!(recorded.outputs[0].source, Path::new("album/photo.png"));
        assert_eq!(
            recorded.outputs[0].backup.as_deref(),
            Some(Path::new("album/photo.png"))
        );
        assert_eq!(recorded.outputs[0].source_bytes, original.len() as u64);

        assert_eq!(restore_headless(&root, false), 0);
        assert_eq!(std::fs::read(&source).unwrap(), original);
        assert!(!root.join("album").join("photo.webp").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn replacing_and_restoring_are_their_own_invocations() {
        let replace = parse(&["convert", "/photos", "--replace"]).unwrap();
        assert_eq!(replace.command, Command::Convert);
        assert!(replace.replace);
        assert!(!parse(&["convert", "/photos"]).unwrap().replace);

        let restore = parse(&["restore", "/photos"]).unwrap();
        assert_eq!(restore.command, Command::Restore);
        assert_eq!(restore.root.as_deref(), Some(Path::new("/photos")));

        assert!(
            parse(&["/photos", "--replace"]).is_err(),
            "replacing is never something the window inherits from a flag"
        );
        assert!(
            parse(&["convert", "/photos", "--replace", "--output", "/exports"]).is_err(),
            "a chosen output and replacing are two answers to the same question"
        );
        assert!(
            parse(&["convert", "/photos", "--replace", "--dry-run"])
                .unwrap()
                .dry_run,
            "a replace run can be planned without moving an original"
        );
        assert!(parse(&["restore", "/photos", "--json"]).unwrap().json);
        assert!(parse(&["restore", "/photos", "--avif"]).is_err());
    }

    /// Walk errors need a directory the process may not enter, which no
    /// portable fixture can arrange without changing permissions. The scan
    /// carries them as plain paths, so the diagnostic is exercised from a
    /// synthetic scan instead.
    #[test]
    fn scan_diagnostics_name_a_bounded_few_and_count_the_rest() {
        let many: Vec<PathBuf> = (0..11)
            .map(|n| PathBuf::from(format!("/r/{n:02}.png")))
            .collect();
        let scanned = scan::Scan {
            entries: Vec::new(),
            skipped_heic: 1,
            skipped_packages: 0,
            unreadable: many,
            walk_errors: vec![PathBuf::from("/r/locked")],
            existing_output: 0,
        };
        let diagnostics = scan_diagnostics(Path::new("/r"), SOURCE_SCAN, &scanned);
        assert_eq!(diagnostics.scope, SOURCE_SCAN);
        assert_eq!(diagnostics.root, "/r");
        // The names stop at the shared bound; the remainder travels as a count.
        assert_eq!(diagnostics.unreadable.len(), handoff::MAX_SHOWN_CHOICES);
        assert_eq!(diagnostics.unreadable_total, 11);
        assert_eq!(
            diagnostics.unreadable_omitted,
            11 - handoff::MAX_SHOWN_CHOICES
        );
        assert_eq!(diagnostics.unreadable[0], "/r/00.png");
        assert_eq!(diagnostics.walk_errors, vec!["/r/locked".to_string()]);
        assert_eq!(diagnostics.walk_errors_total, 1);
        assert_eq!(diagnostics.walk_errors_omitted, 0);
        assert!(
            !diagnostics.complete,
            "an unenterable folder shortens the walk"
        );
        // HEIC is excluded by design, counted rather than blamed: leaving it
        // out is policy, not a failure to read it.
        assert_eq!(diagnostics.excluded_heic, 1);
        let excluded_only = scan::Scan {
            entries: Vec::new(),
            skipped_heic: 4,
            skipped_packages: 5,
            unreadable: Vec::new(),
            walk_errors: Vec::new(),
            existing_output: 0,
        };
        let diagnostics = scan_diagnostics(Path::new("/r"), LOCAL_CHECK_SCAN, &excluded_only);
        assert!(
            diagnostics.complete,
            "excluded types do not make a walk incomplete"
        );
    }

    #[test]
    fn handoff_takes_only_a_report_file() {
        let handoff = parse(&["handoff", "report.json"]).unwrap();
        assert_eq!(handoff.command, Command::Handoff);
        assert!(parse(&["handoff", "report.json", "--json"]).unwrap().json);
        assert!(parse(&["handoff", "report.json", "--quality", "80"]).is_err());
        assert!(parse(&["handoff", "report.json", "--grid"]).is_err());
        assert!(parse(&["handoff", "report.json", "--no-subfolders"]).is_err());
        assert!(parse(&["handoff", "report.json", "--output", "out"]).is_err());
        assert!(parse(&["handoff", "report.json", "--dry-run"]).is_err());
        assert!(parse(&["handoff", "report.json", "--skip-existing"]).is_err());
        assert!(
            parse(&["handoff", "report.json", "--root", "photos"])
                .unwrap()
                .map_root
                .is_some()
        );
        assert!(parse(&["audit", "x", "--root", "photos"]).is_err());
        assert!(parse(&["convert", "x", "--root", "photos"]).is_err());
        assert!(
            parse(&[
                "handoff",
                "r.json",
                "--root",
                "photos",
                "--deployed",
                "live"
            ])
            .unwrap()
            .local_check_root
            .is_some()
        );
        assert!(parse(&["handoff", "r.json", "--deployed", "live"]).is_err());
        assert!(parse(&["convert", "x", "--deployed", "live"]).is_err());
    }

    #[test]
    fn supplier_takes_a_folder_a_verb_and_rehearsal_files() {
        let args = parse(&[
            "supplier",
            "/photos",
            "submit",
            "--assignment",
            "a.json",
            "--fake",
            "s.json",
            "--json",
        ])
        .unwrap();
        assert_eq!(args.command, Command::Supplier);
        assert_eq!(args.supplier_verb.as_deref(), Some("submit"));
        assert!(args.supplier_assignment.is_some());
        assert!(args.supplier_fake.is_some());
        assert!(args.json);
        assert!(parse(&["supplier", "/photos", "submit", "--quality", "80"]).is_err());
        assert!(parse(&["supplier", "/photos", "submit", "--root", "x"]).is_err());
        assert!(parse(&["audit", "x", "status", "--assignment", "a"]).is_err());
        assert!(parse(&["convert", "x", "status", "--fake", "s"]).is_err());
        assert!(parse(&["supplier", "/photos", "submit", "a1", "extra"]).is_err());
    }

    #[test]
    fn no_subfolders_narrows_the_headless_scope_and_is_stated_in_the_output() {
        assert!(parse(&["audit", "/photos"]).unwrap().subfolders);
        assert!(
            !parse(&["audit", "/photos", "--no-subfolders"])
                .unwrap()
                .subfolders
        );
        assert!(
            !parse(&["convert", "/photos", "--no-subfolders", "--avif"])
                .unwrap()
                .subfolders
        );
        assert!(parse(&["--no-subfolders", "/photos"]).is_err());
        assert!(parse(&["update", "--no-subfolders"]).is_err());
        assert_eq!(scope_note(Some(true)), ", subfolders included");
        assert_eq!(scope_note(Some(false)), ", subfolders excluded");
        assert_eq!(scope_note(None), "");
    }

    #[test]
    fn update_is_a_targetless_command() {
        assert_eq!(parse(&["update"]).unwrap().command, Command::Update);
        assert!(parse(&["update", "/tmp"]).is_err());
    }

    #[test]
    fn audit_json_has_a_stable_schema_and_the_ui_findings() {
        let scanned = scan::Scan {
            entries: vec![Entry {
                path: PathBuf::from("/photos/heavy.png"),
                format: image::ImageFormat::Png.into(),
                width: 100,
                height: 100,
                bytes: 40_000,
            }],
            skipped_heic: 0,
            skipped_packages: 0,
            unreadable: vec![],
            walk_errors: vec![],
            existing_output: 3,
        };

        let json =
            serde_json::to_value(audit_report(Path::new("/photos"), &scanned, Some(true))).unwrap();
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["subfolders"], true);
        assert_eq!(json["summary"]["heavy"], 1);
        assert_eq!(
            json["summary"]["camera_raw_skipped"], 0,
            "a schema 1 key stays after raw became readable"
        );
        assert_eq!(json["files"][0]["path"], "/photos/heavy.png");
        assert_eq!(json["files"][0]["heavy"], true);
    }

    #[test]
    fn a_heic_only_folder_reports_its_count_in_the_json_summary() {
        let scanned = scan::Scan {
            entries: vec![],
            skipped_heic: 4,
            skipped_packages: 0,
            unreadable: vec![],
            walk_errors: vec![],
            existing_output: 0,
        };

        let json = serde_json::to_value(audit_report(Path::new("/photos"), &scanned, Some(false)))
            .unwrap();
        assert_eq!(json["subfolders"], false);
        let single =
            serde_json::to_value(audit_report(Path::new("/photo.png"), &scanned, None)).unwrap();
        assert!(
            single["subfolders"].is_null(),
            "one file has no scope to claim"
        );
        // The whole point: zero images is not the whole story, and a caller that
        // reads only `images` would call an iPhone folder empty.
        assert_eq!(json["summary"]["images"], 0);
        assert_eq!(json["summary"]["heic_skipped"], 4);
    }

    /// `press audit big-folder | head` closes the pipe under Press. That is the reader
    /// leaving, and it must not reach the panic hook; anything else still has to be
    /// reported as the failure it is.
    #[test]
    fn a_closed_reader_ends_a_write_cleanly_and_a_real_failure_stays_an_error() {
        let mut closed = FailingWriter(std::io::ErrorKind::BrokenPipe);
        assert!(
            !write_text(&mut closed, "a line\n").expect("a closed reader is not an error"),
            "a closed pipe ends the run rather than failing it"
        );

        let mut broken = FailingWriter(std::io::ErrorKind::PermissionDenied);
        let error = write_text(&mut broken, "a line\n").expect_err("a real failure is an error");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);

        let mut written = Vec::new();
        assert!(write_text(&mut written, "a line\n").unwrap());
        assert_eq!(written, b"a line\n");
    }

    #[gpui_kit::test]
    fn windowed_startup_runs_the_crash_prompt_hook(cx: &mut TestAppContext) {
        cx.update(init_theme);
        let report = PathBuf::from("crash-00000000000000000001-42-0000.log");
        let scheduled = std::rc::Rc::new(std::cell::RefCell::new(None));
        let scheduled_prompt = scheduled.clone();
        let root = cx.add_window(|window, cx| {
            let harness = cx.new(|_| CrashWindowHarness);
            Root::new(harness, window, cx)
        });
        cx.update(|cx| {
            schedule_pending_crash_prompt(&root, cx, Some(report.clone()), move |_, _, actual| {
                *scheduled_prompt.borrow_mut() = actual
            });
        });
        assert_eq!(*scheduled.borrow(), Some(report));
    }
}
