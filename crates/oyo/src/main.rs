//! Oyo CLI - terminal diff viewer TUI

use crate::app::menu::MenuHost;
mod app;
mod avatars;
mod blame;
mod color;
mod config;
mod control;
mod csv_preview;
mod dashboard;
mod footer;
mod forgejo;
mod gitlab;
mod input;
mod jless;
mod keybindings;
mod markdown;
mod remote;
mod remote_sync;
mod startup;
mod structured_preview;
mod syntax;
#[cfg(test)]
mod test_utils;
mod time_format;
mod toasts;
mod ui;
mod views;

use crate::dashboard::{
    Dashboard, DashboardConfig, DashboardContextMenuResult, DashboardSelection, DashboardState,
};
use crate::input::handle_app_key;
use crate::keybindings::{DashboardAction, DashboardFilterAction, Dispatch, Keybindings};
use crate::syntax::{list_syntax_themes, SyntaxEngine};
use crate::time_format::TimeFormatter;
use crate::toasts::ToastEvent;
use anyhow::{anyhow, Context, Result};
use app::{
    review::{
        ReviewAuthor, ReviewComment, ReviewCommentFilter, ReviewProviderComment,
        ReviewPullRequestTarget, ReviewRange, ReviewRemoteOption, ReviewSide, ReviewSyncAction,
        ReviewTargetKind, ReviewTargetMetadata,
    },
    App, ViewMode,
};
use clap::{Parser, Subcommand, ValueEnum};
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
        MouseButton, MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, EndSynchronizedUpdate,
        EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use oyo_core::{
    multi::{FileSide, RawFileDiff},
    DirectoryScanOptions, LineKind, MultiFileDiff, ViewLine,
};
use ratatui::prelude::*;
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::{hash_map::DefaultHasher, BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const INDEX_REF: &str = "INDEX";
const MAX_COALESCED_MOUSE_SCROLL_READS: usize = 4096;
const MAX_DISCRETE_MOUSE_SCROLL_ACTIONS_PER_FRAME: isize = 16;
const MAX_EXIT_INPUT_DRAIN_EVENTS: usize = 65_536;
const EXIT_INPUT_DRAIN: Duration = Duration::from_millis(100);
// Paces scroll redraws at up to ~120fps so high-refresh displays (e.g. ProMotion)
// get one paint per refresh instead of coalescing wheel events into 60fps jumps.
const MOUSE_SCROLL_FRAME: Duration = Duration::from_millis(8);
const MOUSE_SCROLL_MOMENTUM_LATCH: Duration = Duration::from_millis(40);
const MOUSE_SCROLL_MOMENTUM_CONTINUITY: Duration = Duration::from_millis(150);
const MOUSE_SCROLL_SUPPRESSION_CAP: Duration = Duration::from_secs(3);
/// Max pause between events that still belong to the same scroll run.
const MOUSE_SCROLL_STREAM_GAP: Duration = Duration::from_millis(100);
/// Minimum accumulated volume for a scroll run to count as a flick that can
/// leave a momentum tail behind. Gentle wiggle legs stay far below this.
const MOUSE_SCROLL_FLICK_VOLUME: isize = 10;
const OYO_CODE_REVIEW_SKILL: &str = include_str!("../docs/SKILL.md");
const OYO_CONTROL_SKILL: &str = include_str!("../docs/CONTROL.md");
const OYO_CODE_WALKTHROUGH_SKILL: &str = include_str!("../docs/WALKTHROUGH.md");

type TuiBackend = CrosstermBackend<Box<dyn io::Write>>;
type TuiTerminal = Terminal<TuiBackend>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MouseScrollTarget {
    CommandPalette,
    FileSearch,
    ReviewGrep,
    FilePanel,
    Step,
    Diff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingMouseScroll {
    target: MouseScrollTarget,
    delta: isize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BlockedMouseScroll {
    target: MouseScrollTarget,
    direction: isize,
}

/// A run of mouse scrolling in one direction: accumulated delta over events
/// that follow each other closely. Distinguishes a flick (dense, can leave a
/// momentum tail) from a gentle nudge (sparse, no momentum). `started_at`
/// orders overlapping runs: when opposite streams interleave, the older one
/// is the momentum tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MouseScrollRun {
    target: MouseScrollTarget,
    volume: isize,
    started_at: Instant,
    last_at: Instant,
}

impl MouseScrollRun {
    fn is_flick(&self) -> bool {
        self.volume >= MOUSE_SCROLL_FLICK_VOLUME
    }

    fn is_live(&self, target: MouseScrollTarget, now: Instant) -> bool {
        self.target == target && now.duration_since(self.last_at) <= MOUSE_SCROLL_STREAM_GAP
    }
}

/// Scroll runs tracked per direction, so a momentum tail's run keeps its
/// volume while the user's reversal events interleave with it.
#[derive(Clone, Copy, Debug, Default)]
struct MouseScrollRuns {
    backward: Option<MouseScrollRun>,
    forward: Option<MouseScrollRun>,
}

impl MouseScrollRuns {
    fn get(&self, direction: isize) -> Option<MouseScrollRun> {
        if direction < 0 {
            self.backward
        } else {
            self.forward
        }
    }

    fn slot(&mut self, direction: isize) -> &mut Option<MouseScrollRun> {
        if direction < 0 {
            &mut self.backward
        } else {
            &mut self.forward
        }
    }

    fn record(&mut self, target: MouseScrollTarget, delta: isize, now: Instant) {
        if delta == 0 {
            return;
        }
        let slot = self.slot(delta.signum());
        let continues_run = slot.is_some_and(|run| run.is_live(target, now));
        *slot = Some(match *slot {
            Some(run) if continues_run => MouseScrollRun {
                volume: run.volume.saturating_add(delta.abs()),
                last_at: now,
                ..run
            },
            _ => MouseScrollRun {
                target,
                volume: delta.abs(),
                started_at: now,
                last_at: now,
            },
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SuppressedMouseScroll {
    target: MouseScrollTarget,
    direction: isize,
    expires_at: Instant,
    hard_deadline: Instant,
}

#[derive(Parser, Debug)]
#[command(name = "oy")]
#[command(author, version, about = "A terminal diff viewer")]
#[command(subcommand_precedence_over_arg = true)]
struct Args {
    #[arg(
        long,
        help = "Use complete remote-file acquisition with the provider's file-list limits"
    )]
    remote_full: bool,

    #[command(subcommand)]
    command: Option<Command>,

    /// Files or directories to compare: old_file new_file
    /// Single file compares against HEAD (like git diff)
    /// Also works as a git external diff tool (git config diff.external oy)
    #[arg(num_args = 0..)]
    paths: Vec<PathBuf>,

    /// View mode: unified, split, or evolution
    #[arg(short, long)]
    view: Option<CliViewMode>,

    /// Animation speed in milliseconds
    #[arg(short, long, default_value = "200")]
    speed: u64,

    /// Name for this live TUI control session
    #[arg(long)]
    session: Option<String>,

    /// Auto-play through all changes
    #[arg(long)]
    autoplay: bool,

    /// Theme mode: dark or light
    #[arg(long, value_enum, global = true)]
    theme_mode: Option<CliThemeMode>,

    /// Theme name (overrides config)
    #[arg(long, global = true)]
    theme_name: Option<String>,

    /// Extra config file to merge after the default config (repeatable)
    #[arg(long = "config", value_name = "FILE", global = true)]
    config_files: Vec<PathBuf>,

    /// Syntax theme name or .tmTheme file (overrides config)
    #[arg(long, global = true)]
    syntax_theme: Option<String>,

    /// Dump syntax scopes for a file and exit
    #[arg(long, value_name = "FILE")]
    dump_scopes: Option<PathBuf>,

    /// Enable step mode
    #[arg(long, global = true, conflicts_with = "no_step")]
    step: bool,

    /// Disable stepping (kept for compatibility; now the default)
    #[arg(long, global = true, conflicts_with = "step")]
    no_step: bool,

    /// Show working tree changes (working tree vs HEAD)
    #[arg(long, conflicts_with_all = ["staged", "range"])]
    worktree: bool,

    /// Show staged changes (index vs HEAD)
    #[arg(long, alias = "cached", conflicts_with_all = ["worktree", "range"])]
    staged: bool,

    /// Diff a git range (e.g. HEAD~1..HEAD)
    #[arg(long, value_name = "RANGE", conflicts_with_all = ["worktree", "staged"])]
    range: Option<String>,

    /// Directory for review database
    #[arg(long, value_name = "DIR", global = true)]
    review_dir: Option<PathBuf>,

    /// Disable loading/saving persisted review state
    #[arg(long, global = true)]
    no_review_persist: bool,

    /// Respect git ignore files during directory scans
    #[arg(long, global = true, conflicts_with = "no_git_ignore")]
    git_ignore: bool,

    /// Do not respect git ignore files during directory scans
    #[arg(long, global = true, conflicts_with = "git_ignore")]
    no_git_ignore: bool,

    /// Glob patterns to exclude during directory scans (pipe-separated, repeatable)
    #[arg(long, value_name = "GLOBS", global = true)]
    ignore_glob: Vec<String>,
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// List built-in themes
    Themes,
    /// List syntax themes
    SyntaxThemes,
    /// Open History to pick a git range
    Log {
        /// Number of commits to show
        #[arg(long, default_value = "200")]
        limit: usize,
    },
    /// Show and manage saved reviews
    Review {
        /// Print JSON
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        command: Option<ReviewCommand>,
    },
    /// Control a running Oyo TUI
    #[command(visible_alias = "c")]
    Control {
        /// Name for this live TUI control session
        #[arg(short = 's', long, global = true)]
        session: Option<String>,
        #[command(subcommand)]
        command: Option<CtlCommand>,
    },
    /// Show Oyo agent skill helpers
    Skill {
        #[command(subcommand)]
        command: Option<SkillCommand>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum SkillName {
    Review,
    Control,
    Walkthrough,
}

impl SkillName {
    fn directory(self) -> &'static str {
        match self {
            SkillName::Review => "oyo-code-review",
            SkillName::Control => "oyo-tui-control",
            SkillName::Walkthrough => "oyo-code-walkthrough",
        }
    }

    fn content(self) -> &'static str {
        match self {
            SkillName::Review => OYO_CODE_REVIEW_SKILL,
            SkillName::Control => OYO_CONTROL_SKILL,
            SkillName::Walkthrough => OYO_CODE_WALKTHROUGH_SKILL,
        }
    }
}

#[derive(Debug, Subcommand)]
enum SkillCommand {
    /// Print a local Oyo skill path
    Path {
        /// Skill to print
        #[arg(value_enum, default_value_t = SkillName::Review)]
        skill: SkillName,
    },
}

#[derive(Debug, Subcommand)]
enum CtlCommand {
    /// List running TUI control sessions
    List {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Show session metadata
    Get {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Rename a TUI control session
    Rename {
        /// New session name
        name: String,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Show what the TUI is displaying now
    Where {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Show the loaded diff structure
    Diff {
        /// Print JSON
        #[arg(long)]
        json: bool,
        /// Include raw patch text when supported
        #[arg(long)]
        include_patch: bool,
    },
    /// Move forward
    Next {
        /// Repeat count
        #[arg(long, default_value_t = 1)]
        count: usize,
    },
    /// Move backward
    Prev {
        /// Repeat count
        #[arg(long, default_value_t = 1)]
        count: usize,
    },
    /// Move between hunks, or jump within the current hunk
    Hunk {
        /// next, prev, start or end
        mode: String,
        /// Repeat count for next/prev
        #[arg(long, default_value_t = 1)]
        count: usize,
    },
    /// Select a file, or pass next/prev
    File {
        /// File path, next or prev
        target: Option<String>,
        /// Open in a topbar tab
        #[arg(long)]
        new_tab: bool,
        /// Repeat count for next/prev
        #[arg(long, default_value_t = 1)]
        count: usize,
    },
    /// Jump to a file, line, hunk or step
    Goto {
        /// File path
        #[arg(long)]
        file: Option<String>,
        /// New-side line number
        #[arg(long, conflicts_with_all = ["old_line", "hunk", "step_number", "start", "end"])]
        new_line: Option<usize>,
        /// Old-side line number
        #[arg(long, conflicts_with_all = ["new_line", "hunk", "step_number", "start", "end"])]
        old_line: Option<usize>,
        /// Hunk number
        #[arg(long, conflicts_with_all = ["new_line", "old_line", "step_number", "start", "end"])]
        hunk: Option<usize>,
        /// Step number
        #[arg(long = "step-number", conflicts_with_all = ["new_line", "old_line", "hunk", "start", "end"])]
        step_number: Option<usize>,
        /// Jump to start
        #[arg(long, conflicts_with_all = ["new_line", "old_line", "hunk", "step_number", "end"])]
        start: bool,
        /// Jump to end
        #[arg(long, conflicts_with_all = ["new_line", "old_line", "hunk", "step_number", "start"])]
        end: bool,
    },
    /// Change the loaded review target
    Target {
        /// Commit, branch, bookmark, change ID, revset or range
        target: Option<String>,
        /// Load working tree changes
        #[arg(long, conflicts_with_all = ["staged", "target"])]
        worktree: bool,
        /// Load staged changes
        #[arg(long, conflicts_with_all = ["worktree", "target"])]
        staged: bool,
    },
    /// Set or cycle view mode
    View {
        /// unified, split, evolution, blame, preview, next or prev
        mode: String,
    },
    /// Set step mode
    Step {
        /// on, off or toggle
        mode: String,
    },
    /// Set watch mode
    Watch {
        /// on, off or toggle
        mode: String,
    },
    /// Change animation speed
    Speed {
        /// increase or decrease
        mode: String,
    },
    /// Set animation mode
    Animation {
        /// on, off or toggle
        mode: String,
    },
    /// Set line wrap mode
    Wrap {
        /// on, off or toggle
        mode: String,
    },
    /// Set syntax highlighting mode
    Syntax {
        /// on, off or toggle
        mode: String,
    },
    /// Set zen mode
    Zen {
        /// on, off or toggle
        mode: String,
    },
    /// Control the sidebar
    Sidebar {
        /// files, comments, close, toggle or focus
        mode: String,
    },
    /// Open a topbar tab
    Tab {
        /// help, settings, pr-comments, close or file
        kind: String,
        /// File path for `file`
        file: Option<String>,
    },
    /// Play visible steps with a delay
    Play {
        /// Start step: current, start, end or a 1-based step number
        #[arg(long)]
        from: Option<String>,
        /// End step: current, start, end or a 1-based step number
        #[arg(long)]
        to: Option<String>,
        /// Delay between visible steps, for example 700ms or 1s
        #[arg(long, default_value = "700ms")]
        delay: String,
    },
    /// Stop autoplay if it is running
    Pause,
    /// Cancel queued control work
    Cancel,
    /// Run a named TUI action
    Action {
        /// Action ID, for example normal.step_down
        id: String,
        /// Repeat count
        #[arg(long, default_value_t = 1)]
        count: usize,
    },
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
enum ReviewCommand {
    /// Show saved reviews for this workspace
    Log {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Show the review for the current target or revision
    Status {
        /// Commit, branch, bookmark, change ID, revset or range
        revision: Option<String>,
        /// Review target
        #[arg(
            short = 't',
            long = "target",
            value_name = "REV",
            conflicts_with = "revision"
        )]
        target: Option<String>,
        /// Only show unresolved comments
        #[arg(long)]
        unresolved: bool,
        /// Only show outdated comments
        #[arg(long, conflicts_with = "no_outdated")]
        outdated: bool,
        /// Hide outdated comments
        #[arg(long = "no-outdated")]
        no_outdated: bool,
        /// Only show comments with this ID, repeatable
        #[arg(long = "id")]
        ids: Vec<u64>,
        /// Only show comments changed at or after this Unix timestamp
        #[arg(long)]
        since: Option<u64>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Show and manage comments
    Comment {
        /// Saved review ID, commit, branch, bookmark, change ID, revset or range
        revision: Option<String>,
        /// Review target
        #[arg(
            short = 't',
            long = "target",
            value_name = "REV",
            conflicts_with = "revision"
        )]
        target: Option<String>,
        /// Only show unresolved comments
        #[arg(long)]
        unresolved: bool,
        /// Only show outdated comments
        #[arg(long, conflicts_with = "no_outdated")]
        outdated: bool,
        /// Hide outdated comments
        #[arg(long = "no-outdated")]
        no_outdated: bool,
        /// Filter by author name, email or username
        #[arg(long)]
        author: Option<String>,
        /// Filter by author type: human, agent or bot
        #[arg(long)]
        author_type: Option<String>,
        /// Only show comments with this ID, repeatable
        #[arg(long = "id")]
        ids: Vec<u64>,
        /// Only show comments changed at or after this Unix timestamp
        #[arg(long)]
        since: Option<u64>,
        /// Print JSON
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        command: Option<ReviewCommentCommand>,
    },
    /// Export the current target or revision review
    Export {
        /// Commit, branch, bookmark, change ID, revset or range
        revision: Option<String>,
        /// Review target
        #[arg(
            short = 't',
            long = "target",
            value_name = "REV",
            conflicts_with = "revision"
        )]
        target: Option<String>,
        /// Output format
        #[arg(long, value_enum, default_value_t = ReviewExportFormat::Markdown)]
        format: ReviewExportFormat,
        /// Write to a file instead of stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Pull provider comments into the local review
    Pull {
        #[arg(num_args = 0..=2, help = "Review URL, or local PR number, target or remote followed by an optional remote")]
        args: Vec<String>,
        #[arg(
            short = 't',
            long = "target",
            value_name = "REV",
            help = "Review URL or local review target"
        )]
        target: Option<String>,
        /// Pull request or merge request number
        #[arg(long, value_name = "NUMBER")]
        pr: Option<u64>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Push local review comments to the provider
    Push {
        #[arg(num_args = 0..=2, help = "Review URL, or local PR number, target or remote followed by an optional remote")]
        args: Vec<String>,
        #[arg(
            short = 't',
            long = "target",
            value_name = "REV",
            help = "Review URL or local review target"
        )]
        target: Option<String>,
        /// Pull request or merge request number
        #[arg(long, value_name = "NUMBER")]
        pr: Option<u64>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Reclaim space from safely expired deleted comments
    Gc {
        /// Commit, branch, bookmark, change ID, revset or range
        revision: Option<String>,
        /// Review target
        #[arg(
            short = 't',
            long = "target",
            value_name = "REV",
            conflicts_with = "revision"
        )]
        target: Option<String>,
        /// Report what would be reaped without changing the database
        #[arg(long)]
        dry_run: bool,
        /// Keep tombstones newer than this many days
        #[arg(long, default_value_t = 14)]
        grace: u64,
        /// Ignore the grace window
        #[arg(long)]
        prune_now: bool,
        /// Reap safe tombstones for every review in this database
        #[arg(long)]
        all: bool,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete the saved review for the current target or revision
    Abandon {
        /// Commit, branch, bookmark, change ID, revset or range
        revision: Option<String>,
        /// Review target
        #[arg(
            short = 't',
            long = "target",
            value_name = "REV",
            conflicts_with = "revision"
        )]
        target: Option<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ReviewCommentCommand {
    /// Add a comment
    New {
        /// Commit, branch, bookmark, change ID, revset or range
        revision: Option<String>,
        /// Review target
        #[arg(
            short = 't',
            long = "target",
            value_name = "REV",
            conflicts_with = "revision"
        )]
        target: Option<String>,
        /// Changed file path
        #[arg(long)]
        file: String,
        /// New-side line number
        #[arg(long, conflicts_with_all = ["old_line", "file_level"])]
        new_line: Option<usize>,
        /// Old-side line number
        #[arg(long, conflicts_with_all = ["new_line", "file_level"])]
        old_line: Option<usize>,
        /// Comment on the whole file
        #[arg(long, conflicts_with_all = ["new_line", "old_line"])]
        file_level: bool,
        /// Comment body
        #[arg(long)]
        body: String,
        /// Comment author type: human, agent or bot
        #[arg(long)]
        author_type: Option<String>,
        /// Comment author name
        #[arg(long)]
        author_name: Option<String>,
        /// Comment author email
        #[arg(long)]
        author_email: Option<String>,
        /// Comment author username, or provider=username, repeatable
        #[arg(long, value_name = "USERNAME")]
        author_username: Vec<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Edit a comment body
    Edit {
        /// Optional revision followed by a comment ID, or just a comment ID
        #[arg(num_args = 1..=2)]
        args: Vec<String>,
        /// Review target
        #[arg(short = 't', long = "target", value_name = "REV")]
        target: Option<String>,
        /// Comment body
        #[arg(long)]
        body: String,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Reply to a pulled review-thread comment
    Reply {
        /// Optional revision followed by a parent comment ID, or just a parent comment ID
        #[arg(num_args = 1..=2)]
        args: Vec<String>,
        /// Review target
        #[arg(short = 't', long = "target", value_name = "REV")]
        target: Option<String>,
        /// Reply body
        #[arg(long)]
        body: String,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove a comment
    Rm {
        /// Optional revision followed by a comment ID, or just a comment ID
        #[arg(num_args = 1..=2)]
        args: Vec<String>,
        /// Review target
        #[arg(short = 't', long = "target", value_name = "REV")]
        target: Option<String>,
        /// Confirm removal
        #[arg(long)]
        yes: bool,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Mark a comment resolved
    Resolve {
        /// Optional revision followed by a comment ID, or just a comment ID
        #[arg(num_args = 1..=2)]
        args: Vec<String>,
        /// Review target
        #[arg(short = 't', long = "target", value_name = "REV")]
        target: Option<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Mark a comment unresolved
    #[command(name = "unresolve", visible_alias = "reopen")]
    Reopen {
        /// Optional revision followed by a comment ID, or just a comment ID
        #[arg(num_args = 1..=2)]
        args: Vec<String>,
        /// Review target
        #[arg(short = 't', long = "target", value_name = "REV")]
        target: Option<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Apply comments from a JSON file, or '-' for stdin
    Apply {
        /// Optional revision followed by a JSON file, or just a JSON file
        #[arg(num_args = 1..=2)]
        args: Vec<String>,
        /// Review target
        #[arg(short = 't', long = "target", value_name = "REV")]
        target: Option<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ReviewExportFormat {
    Json,
    Markdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CliThemeMode {
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CliViewMode {
    /// Unified pane that morphs from old to new state
    Unified,
    /// Split view with synchronized stepping
    #[value(alias = "sbs")]
    Split,
    /// Evolution view - shows file morphing, deletions just disappear
    #[value(alias = "evo")]
    Evolution,
    /// Blame view - per-line blame gutter
    Blame,
    /// Preview view - rendered Markdown or source text
    Preview,
}

impl From<CliViewMode> for ViewMode {
    fn from(mode: CliViewMode) -> Self {
        match mode {
            CliViewMode::Unified => ViewMode::UnifiedPane,
            CliViewMode::Split => ViewMode::Split,
            CliViewMode::Evolution => ViewMode::Evolution,
            CliViewMode::Blame => ViewMode::Blame,
            CliViewMode::Preview => ViewMode::Preview,
        }
    }
}

/// Represents input mode detected from arguments
#[derive(Debug)]
enum InputMode {
    Remote {
        url: String,
    },
    /// Git external diff: path old-file old-hex old-mode new-file new-hex new-mode
    GitExternal {
        display_path: PathBuf,
        old_file: PathBuf,
        new_file: PathBuf,
    },
    /// Two files or directories to compare
    TwoPaths {
        old_path: PathBuf,
        new_path: PathBuf,
    },
    /// Single file compared against HEAD
    GitFile {
        path: PathBuf,
    },
    /// No args - try git uncommitted changes in current directory
    GitUncommitted,
    /// Staged changes (index vs HEAD)
    GitStaged,
    /// Git range
    GitRange {
        from: String,
        to: String,
    },
    /// jj revision or revset
    JjRevision {
        rev: String,
    },
    /// One file in a non-colocated jj workspace
    JjFile {
        path: PathBuf,
    },
    /// No valid input
    None,
}

#[derive(Debug)]
enum AppExit {
    Quit,
    HistorySelection(InputMode),
    Reload(InputMode, u64),
}

enum ControlTargetResolution {
    Reload(InputMode, u64),
    NoChanges,
    Failed(String),
}

fn resolve_control_target(
    mode: InputMode,
    seq: u64,
    config: &config::Config,
    args: &Args,
    save_previous: impl FnOnce() -> Result<()>,
) -> ControlTargetResolution {
    match build_diff_from_input_mode(&mode, config, args) {
        Ok(Some(_)) => match save_previous() {
            Ok(()) => ControlTargetResolution::Reload(mode, seq),
            Err(error) => ControlTargetResolution::Failed(error.to_string()),
        },
        Ok(None) => ControlTargetResolution::NoChanges,
        Err(error) => ControlTargetResolution::Failed(error.to_string()),
    }
}

fn resolve_view_mode(cli_view: Option<CliViewMode>, config: &config::Config) -> ViewMode {
    cli_view
        .map(Into::into)
        .or_else(|| config.parse_view_mode())
        .unwrap_or_default()
}

fn carry_control_session_name(
    name: &mut Option<String>,
    session: Option<&control::ControlSession>,
) {
    if let Some(session) = session {
        *name = Some(session.name().to_string());
    }
}

struct BuiltDiff {
    remote_validation: Option<std::sync::Arc<remote::stream::ValidatedSnapshot>>,
    multi_diff: MultiFileDiff,
    branch: Option<String>,
    workspace_root: Option<PathBuf>,
}

/// Detect if we're being called as a git external diff tool
/// Git calls: oy path old-file old-hex old-mode new-file new-hex new-mode
fn detect_input_mode(paths: &[PathBuf]) -> InputMode {
    detect_input_mode_in(paths, &std::env::current_dir().unwrap_or_default())
}

fn detect_input_mode_in(paths: &[PathBuf], cwd: &Path) -> InputMode {
    if paths.len() == 1 && paths[0].to_string_lossy().starts_with("https://") {
        return InputMode::Remote {
            url: paths[0].to_string_lossy().into_owned(),
        };
    }
    if paths.len() == 7 || paths.len() == 9 {
        // Git external diff format
        let display_path = if paths.len() == 9 {
            paths[7].clone()
        } else {
            paths[0].clone()
        };
        let old_file = paths[1].clone();
        let new_file = paths[4].clone();
        InputMode::GitExternal {
            display_path,
            old_file,
            new_file,
        }
    } else if paths.len() >= 2 {
        InputMode::TwoPaths {
            old_path: paths[0].clone(),
            new_path: paths[1].clone(),
        }
    } else if paths.len() == 1 {
        let value = paths[0].to_string_lossy();
        let argument_path = if paths[0].is_absolute() {
            paths[0].clone()
        } else {
            cwd.join(&paths[0])
        };
        let path_exists = argument_path.exists();
        if is_jj_repo(cwd) && should_treat_as_jj_revision(path_exists, &value) {
            let value = normalize_jj_revision(&value);
            let rev = if value != "@" && !value.contains("..") && jj_bookmark_exists(&value) {
                jj_bookmark_revset(&value)
            } else {
                value
            };
            InputMode::JjRevision { rev }
        } else if path_exists && is_jj_repo(cwd) && !oyo_core::git::is_git_repo(cwd) {
            let repo_root = jj_workspace_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
            let path = argument_path
                .canonicalize()
                .ok()
                .and_then(|path| {
                    repo_root
                        .canonicalize()
                        .ok()
                        .and_then(|root| path.strip_prefix(root).ok().map(Path::to_path_buf))
                })
                .unwrap_or_else(|| paths[0].clone());
            InputMode::JjFile { path }
        } else if !path_exists && oyo_core::git::is_git_repo(cwd) {
            git_ref_input_mode(cwd, &value).unwrap_or_else(|| InputMode::GitFile {
                path: paths[0].clone(),
            })
        } else {
            InputMode::GitFile {
                path: paths[0].clone(),
            }
        }
    } else if paths.is_empty() {
        if is_jj_repo(cwd) {
            InputMode::JjRevision {
                rev: default_jj_review_revision(),
            }
        } else {
            InputMode::GitUncommitted
        }
    } else {
        InputMode::None
    }
}

fn git_merge_base_in(root: &Path, from: &str, to: &str) -> Option<String> {
    let output = ProcessCommand::new("git")
        .arg("-C")
        .arg(root)
        .arg("merge-base")
        .arg(from)
        .arg(to)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let base = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!base.is_empty()).then_some(base)
}

fn git_merge_base(from: &str, to: &str) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    git_merge_base_in(&cwd, from, to)
}

fn normalize_jj_revision(revision: &str) -> String {
    revision.replacen("...", "..", 1)
}

fn parse_range(range: &str) -> Result<(String, String)> {
    if let Some((from, to)) = range.split_once("...") {
        if from.is_empty() || to.is_empty() {
            anyhow::bail!("Range must be in the form A..B or A...B");
        }
        if to.contains("..") {
            anyhow::bail!("Range must be in the form A..B or A...B");
        }
        let from = git_merge_base(from, to).unwrap_or_else(|| from.to_string());
        return Ok((from, to.to_string()));
    }
    if let Some((from, to)) = range.split_once("..") {
        if from.is_empty() || to.is_empty() {
            anyhow::bail!("Range must be in the form A..B or A...B");
        }
        if to.contains("..") {
            anyhow::bail!("Range must be in the form A..B or A...B");
        }
        return Ok((from.to_string(), to.to_string()));
    }
    anyhow::bail!("Range must be in the form A..B or A...B");
}

fn is_jj_repo(path: &Path) -> bool {
    jj_workspace_root(path).is_some()
}

fn jj_workspace_root(path: &Path) -> Option<PathBuf> {
    let output = ProcessCommand::new("jj")
        .arg("-R")
        .arg(path)
        .arg("--no-pager")
        .arg("--config")
        .arg("signing.behavior=\"drop\"")
        .arg("root")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!root.is_empty()).then(|| PathBuf::from(root))
}

fn split_ignore_globs(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|value| value.split('|'))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn looks_like_jj_external_diff_dirs(old_path: &Path, new_path: &Path) -> bool {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let old_abs = if old_path.is_absolute() {
        old_path.to_path_buf()
    } else {
        cwd.join(old_path)
    };
    let new_abs = if new_path.is_absolute() {
        new_path.to_path_buf()
    } else {
        cwd.join(new_path)
    };

    if old_abs.file_name().and_then(|name| name.to_str()) != Some("left") {
        return false;
    }
    if new_abs.file_name().and_then(|name| name.to_str()) != Some("right") {
        return false;
    }
    let Some(old_parent) = old_abs.parent() else {
        return false;
    };
    if new_abs.parent() != Some(old_parent) {
        return false;
    }

    old_parent
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.starts_with("jj-diff-"))
        .unwrap_or(false)
}

fn is_jj_diff_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.starts_with("jj-diff-"))
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after_name) = stat.rsplit_once(") ")?;
    let mut fields = after_name.split_whitespace();
    fields.next()?;
    fields.next()?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn parent_pid(_pid: u32) -> Option<u32> {
    None
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(not(target_os = "linux"))]
fn process_cwd(_pid: u32) -> Option<PathBuf> {
    None
}

fn infer_external_diff_workspace_root() -> Option<PathBuf> {
    let mut pid = parent_pid(std::process::id())?;
    for _ in 0..8 {
        if let Some(cwd) = process_cwd(pid) {
            if cwd.is_dir() && !is_jj_diff_dir(&cwd) {
                return Some(cwd);
            }
        }
        pid = parent_pid(pid)?;
    }
    None
}

fn directory_scan_options(
    config: &config::Config,
    args: &Args,
    old_path: &Path,
    new_path: &Path,
) -> DirectoryScanOptions {
    let vcs_external_diff = looks_like_jj_external_diff_dirs(old_path, new_path);
    let mut git_ignore = match config.files.scan.git_ignore {
        config::GitIgnoreMode::Auto => !vcs_external_diff,
        config::GitIgnoreMode::On => true,
        config::GitIgnoreMode::Off => false,
    };
    if args.git_ignore {
        git_ignore = true;
    }
    if args.no_git_ignore {
        git_ignore = false;
    }

    let mut ignore_globs = config.files.scan.ignore_globs.clone();
    ignore_globs.extend(split_ignore_globs(&args.ignore_glob));
    DirectoryScanOptions {
        git_ignore,
        ignore_globs,
    }
}

fn install_panic_terminal_restore() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stderr(), PopKeyboardEnhancementFlags);
        let _ = execute!(io::stderr(), DisableMouseCapture);
        drain_queued_input_events();
        let _ = disable_raw_mode();
        let _ = execute!(io::stderr(), LeaveAlternateScreen);
        default_hook(info);
    }));
}

fn setup_terminal() -> Result<TuiTerminal> {
    enable_raw_mode()?;
    let mut stdout: Box<dyn io::Write> = if io::stdout().is_terminal() {
        Box::new(io::stdout())
    } else {
        match OpenOptions::new().read(true).write(true).open("/dev/tty") {
            Ok(file) => Box::new(file),
            Err(_) => Box::new(io::stdout()),
        }
    };
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let _ = execute!(
        stdout,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    let backend = CrosstermBackend::new(stdout);
    let terminal = Terminal::new(backend)?;
    Ok(terminal)
}

fn setup_image_picker() -> Option<ratatui_image::picker::Picker> {
    ratatui_image::picker::Picker::from_query_stdio().ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditorSide {
    Old,
    New,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EditorFocus {
    side: EditorSide,
    line: usize,
}

struct EditorTarget {
    path: PathBuf,
    line: Option<usize>,
    cwd: Option<PathBuf>,
    refresh_after_edit: bool,
    snapshot_dir: Option<PathBuf>,
}

fn resolve_editor_command(config: &config::EditorConfig) -> String {
    fn non_empty(value: Option<String>) -> Option<String> {
        value
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    non_empty(config.command.clone())
        .or_else(|| non_empty(std::env::var("VISUAL").ok()))
        .or_else(|| non_empty(std::env::var("EDITOR").ok()))
        .unwrap_or_else(|| "vi".to_string())
}

fn current_editor_target(app: &mut App, needs_line: bool) -> Result<Option<EditorTarget>> {
    if !app.require_selected_complete_content() {
        return Ok(None);
    }
    let focus = if needs_line {
        current_editor_focus(app)
    } else {
        None
    };
    let side = focus.map(|focus| focus.side).unwrap_or(EditorSide::New);
    let line = focus.map(|focus| focus.line);

    let file_index = app.multi_diff.selected_index;
    let file = match app.multi_diff.current_file() {
        Some(file) => file.clone(),
        None => return Ok(None),
    };
    let display_path = match side {
        EditorSide::Old => file.old_path.clone().unwrap_or_else(|| file.path.clone()),
        EditorSide::New => file.path.clone(),
    };

    let file_side = match side {
        EditorSide::Old => FileSide::Old,
        EditorSide::New => FileSide::New,
    };
    if let Some(path) = (!app.is_remote_session())
        .then(|| app.multi_diff.existing_source_path(file_index, file_side))
        .flatten()
    {
        return Ok(Some(EditorTarget {
            path,
            line,
            cwd: app.multi_diff.repo_root().map(Path::to_path_buf),
            refresh_after_edit: true,
            snapshot_dir: None,
        }));
    }

    let Some((old_content, new_content)) = app.multi_diff.file_contents(file_index) else {
        return Ok(None);
    };
    let content = match side {
        EditorSide::Old => old_content,
        EditorSide::New => new_content,
    };
    let (path, snapshot_dir) = write_editor_snapshot(&display_path, side, content)?;
    Ok(Some(EditorTarget {
        path,
        line,
        cwd: None,
        refresh_after_edit: false,
        snapshot_dir: Some(snapshot_dir),
    }))
}

fn editor_needs_line(config: &config::EditorConfig) -> bool {
    if config.open_at_line {
        return true;
    }
    config
        .args
        .as_ref()
        .map(|args| args.iter().any(|arg| arg.contains("{line}")))
        .unwrap_or(false)
}

fn render_editor_template(template: &str, line: Option<usize>, path: &Path) -> String {
    let file = path.to_string_lossy();
    let line = line.unwrap_or(1).to_string();
    template.replace("{file}", &file).replace("{line}", &line)
}

fn render_editor_args(
    config: &config::EditorConfig,
    line: Option<usize>,
    path: &Path,
) -> Vec<String> {
    if let Some(args) = &config.args {
        return args
            .iter()
            .map(|arg| render_editor_template(arg, line, path))
            .collect();
    }

    let mut args = Vec::new();
    if config.open_at_line {
        if let Some(line) = line {
            args.push(format!("+{}", line));
        }
    }
    args.push(path.to_string_lossy().into_owned());
    args
}

fn snapshot_rel_path(path: &Path) -> PathBuf {
    let rel = path.components().filter_map(|component| match component {
        Component::Normal(part) => Some(part),
        _ => None,
    });
    let mut out = PathBuf::new();
    for part in rel {
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        out.push("file");
    }
    out
}

fn write_editor_snapshot(
    display_path: &Path,
    side: EditorSide,
    content: &str,
) -> Result<(PathBuf, PathBuf)> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let side_dir = match side {
        EditorSide::Old => "old",
        EditorSide::New => "new",
    };
    let snapshot_dir =
        std::env::temp_dir().join(format!("oy-editor-{}-{nanos}", std::process::id()));
    create_private_dir(&snapshot_dir)?;
    let mut path = snapshot_dir.join(side_dir);
    path.push(snapshot_rel_path(display_path));
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    write_private_snapshot(&path, content)?;
    Ok((path, snapshot_dir))
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700).create(path)?;
    Ok(())
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> Result<()> {
    fs::create_dir(path)?;
    Ok(())
}

fn create_private_dir_all(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    create_private_dir(path)
}

#[cfg(unix)]
fn write_private_snapshot(path: &Path, content: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(path)?
        .write_all(content.as_bytes())?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private_snapshot(path: &Path, content: &str) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(content.as_bytes())?;
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

fn current_editor_focus(app: &mut App) -> Option<EditorFocus> {
    let frame = app.animation_frame();
    let view = app.current_view_with_frame(frame);
    if app.stepping {
        return primary_editor_focus(&view)
            .or_else(|| active_editor_focus(&view))
            .or_else(|| visible_editor_focus(app, &view));
    }

    let hunk_cursor = {
        let state = app.multi_diff.current_navigator().state();
        state.last_nav_was_hunk && state.cursor_change.is_some()
    };
    if hunk_cursor {
        primary_editor_focus(&view).or_else(|| visible_editor_focus(app, &view))
    } else {
        visible_editor_focus(app, &view).or_else(|| primary_editor_focus(&view))
    }
}

fn primary_editor_focus(view: &[ViewLine]) -> Option<EditorFocus> {
    view.iter()
        .find(|line| line.is_primary_active)
        .and_then(editor_focus_for_line)
}

fn active_editor_focus(view: &[ViewLine]) -> Option<EditorFocus> {
    view.iter()
        .find(|line| line.is_active)
        .and_then(editor_focus_for_line)
}

fn editor_focus_for_line(line: &ViewLine) -> Option<EditorFocus> {
    if let Some(line_number) = line.new_line.filter(|line| *line > 0) {
        return Some(EditorFocus {
            side: EditorSide::New,
            line: line_number,
        });
    }
    line.old_line
        .filter(|line| *line > 0)
        .map(|line_number| EditorFocus {
            side: EditorSide::Old,
            line: line_number,
        })
}

fn visible_editor_focus(app: &App, view: &[ViewLine]) -> Option<EditorFocus> {
    let target = app.render_scroll_offset();
    match app.view_mode {
        ViewMode::Split => visible_split_editor_focus(app, view, target),
        ViewMode::Evolution => view
            .iter()
            .filter(|line| !matches!(line.kind, LineKind::Deleted | LineKind::PendingDelete))
            .enumerate()
            .skip_while(|(idx, _)| *idx < target)
            .find_map(|(_, line)| editor_focus_for_line(line)),
        _ => view.iter().skip(target).find_map(editor_focus_for_line),
    }
}

fn visible_split_editor_focus(app: &App, view: &[ViewLine], target: usize) -> Option<EditorFocus> {
    let mut old_idx = 0usize;
    let mut new_idx = 0usize;
    let mut old_match = None;
    let mut new_match = None;

    for line in view {
        let fold_line = crate::app::is_fold_line(line);
        let old_present = line.old_line.is_some() || fold_line;
        let new_present = (line.new_line.is_some()
            && !matches!(line.kind, LineKind::Deleted | LineKind::PendingDelete))
            || fold_line;

        if old_present || (app.split_align_lines && new_present) {
            if old_idx >= target && old_match.is_none() {
                old_match = line
                    .old_line
                    .filter(|line| *line > 0)
                    .map(|line_number| EditorFocus {
                        side: EditorSide::Old,
                        line: line_number,
                    });
            }
            old_idx += 1;
        }
        if new_present || (app.split_align_lines && old_present) {
            if new_idx >= target && new_match.is_none() {
                new_match = line
                    .new_line
                    .filter(|line| *line > 0)
                    .map(|line_number| EditorFocus {
                        side: EditorSide::New,
                        line: line_number,
                    })
                    .or_else(|| editor_focus_for_line(line));
            }
            new_idx += 1;
        }
        if new_match.is_some() {
            break;
        }
    }

    new_match.or(old_match)
}

fn drain_queued_input_events() {
    let started = Instant::now();
    for _ in 0..MAX_EXIT_INPUT_DRAIN_EVENTS {
        if started.elapsed() >= EXIT_INPUT_DRAIN {
            break;
        }
        match event::poll(Duration::from_millis(1)) {
            Ok(true) => {
                if event::read().is_err() {
                    break;
                }
            }
            Ok(false) | Err(_) => break,
        }
    }
}

fn restore_terminal(terminal: &mut TuiTerminal) -> Result<()> {
    let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    execute!(terminal.backend_mut(), DisableMouseCapture)?;
    drain_queued_input_events();
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

fn suspend_terminal_for_child(terminal: &mut TuiTerminal) -> Result<()> {
    restore_terminal(terminal)
}

fn resume_terminal_after_child(terminal: &mut TuiTerminal) -> Result<()> {
    enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture
    )?;
    let _ = execute!(
        terminal.backend_mut(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    terminal.clear()?;
    Ok(())
}

fn editor_process(command: &str, args: &[String], cwd: Option<&Path>) -> ProcessCommand {
    #[cfg(windows)]
    let mut child = {
        let mut parts = command.split_whitespace();
        let exe = parts.next().unwrap_or(command);
        let mut cmd = ProcessCommand::new(exe);
        cmd.args(parts);
        cmd
    };

    #[cfg(not(windows))]
    let mut child = {
        let mut cmd = ProcessCommand::new("sh");
        cmd.arg("-c")
            .arg(format!("exec {} \"$@\"", command))
            .arg("oy-editor");
        cmd
    };

    child.args(args);
    if let Some(cwd) = cwd {
        child.current_dir(cwd);
    }
    child
}

fn run_editor_command(
    command: &str,
    args: &[String],
    cwd: Option<&Path>,
    wait: bool,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let mut child = editor_process(command, args, cwd);
    if wait {
        return child.status().map(Some);
    }

    child
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = child.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(None)
}

fn open_current_file_in_editor(
    terminal: &mut TuiTerminal,
    app: &mut App,
    config: &config::EditorConfig,
) -> Result<()> {
    let Some(target) = current_editor_target(app, editor_needs_line(config))? else {
        return Ok(());
    };
    let command = resolve_editor_command(config);
    let args = render_editor_args(config, target.line, &target.path);

    if !config.wait {
        run_editor_command(&command, &args, target.cwd.as_deref(), false)?;
        return Ok(());
    }

    if let Err(error) = suspend_terminal_for_child(terminal) {
        if let Some(snapshot_dir) = target.snapshot_dir.as_deref() {
            let _ = fs::remove_dir_all(snapshot_dir);
        }
        return Err(error);
    }
    let editor_result = run_editor_command(&command, &args, target.cwd.as_deref(), true);
    let resume_result = resume_terminal_after_child(terminal);
    resume_result?;

    if editor_result.is_ok() && target.refresh_after_edit {
        app.refresh_current_file();
    }
    Ok(())
}

fn apply_config_to_app(app: &mut App, config: &config::Config, args: &Args, light_mode: bool) {
    let mut keybinding_warnings = Vec::new();
    app.keybindings =
        Keybindings::from_config_with_warnings(&config.keybindings, &mut keybinding_warnings);
    for warning in keybinding_warnings {
        eprintln!("Warning: {warning}");
    }

    app.zen_mode = config.ui.zen;
    app.animation_enabled = config.playback.animation;
    app.animation_duration = config.playback.animation_duration;
    app.file_panel_visible = config.files.panel_visible;
    app.set_incremental_review_default(config.review.incremental);
    app.file_panel_width = config.files.panel_width;
    app.file_panel_position = config.files.panel_position;
    app.file_count_mode = config.files.counts;
    app.file_git_ignore_mode = if args.git_ignore {
        config::GitIgnoreMode::On
    } else if args.no_git_ignore {
        config::GitIgnoreMode::Off
    } else {
        config.files.scan.git_ignore
    };
    app.auto_center = config.ui.auto_center;
    app.watch = config.ui.watch;
    app.overscroll = config.ui.overscroll;
    app.confirm_quit = config.ui.confirm_quit;
    app.topbar = config.ui.topbar;
    app.menu_bar = config.ui.menu_bar;
    app.line_wrap = config.ui.line_wrap;
    app.set_fold_context_lines(config.ui.fold_context_lines);
    app.set_fold_context_mode(config.ui.fold_context);
    app.scrollbar_visible = config.ui.scrollbar;
    app.strikethrough_deletions = config.ui.strikethrough_deletions;
    app.gutter_signs = config.ui.gutter_signs;
    app.toasts_enabled = config.ui.toasts.enabled;
    app.toast_position = config.ui.toasts.position;
    app.preview_change_bars = config.ui.diff.preview_change_bars;
    app.diff_bg = config.ui.diff.bg;
    app.diff_fg = config.ui.diff.fg;
    app.diff_highlight = config.ui.diff.highlight;
    app.diff_defer = config.ui.diff.defer;
    app.diff_idle_ms = config.ui.diff.idle_ms;
    app.diff_extent_marker = config.ui.diff.extent_marker;
    app.diff_extent_marker_scope = config.ui.diff.extent_marker_scope;
    app.diff_extent_marker_context = config.ui.diff.extent_marker_context;
    app.blame_enabled = config.ui.blame.enabled;
    app.blame_mode = config.ui.blame.mode;
    app.blame_hunk_hint_enabled = config.ui.blame.hunk_hint;
    app.blame_hunk_hint_enabled = config.ui.blame.hunk_hint;
    app.syntax_mode = config.ui.syntax.mode;
    app.syntax_theme = config.ui.syntax.theme.clone();
    app.syntax_warmup_active_lines = config.ui.syntax.warmup.active_lines;
    app.syntax_warmup_pending_lines = config.ui.syntax.warmup.pending_lines;
    app.syntax_warmup_idle_lines = config.ui.syntax.warmup.idle_lines;
    app.syntax_warmup_debounce_ms = config.ui.syntax.warmup.debounce_ms;
    app.unified_modified_step_mode = config.ui.unified.modified_step_mode;
    app.split_align_lines = config.ui.split.align_lines;
    app.split_align_fill = config.ui.split.align_fill.clone();
    app.evo_syntax = config.ui.evo.syntax;
    app.auto_step_on_enter = config.playback.auto_step_on_enter;
    app.auto_step_blank_files = config.playback.auto_step_blank_files;
    app.no_step_auto_jump_on_enter = config.no_step.auto_jump_on_enter;
    app.review_mention_file_scope = config.comments.mentions.file_scope;
    app.review_mention_finder = config.comments.mentions.finder;
    app.review_hooks = config.review.hooks.clone();
    app.review_actions = config.review.actions.clone();
    app.selection_actions = config.selection.actions.clone();
    app.hunk_wrap = config.navigation.wrap.hunk;
    app.step_wrap = config.navigation.wrap.step;
    app.primary_marker = config.ui.primary_marker.clone();
    app.primary_marker_right = config
        .ui
        .primary_marker_right
        .clone()
        .unwrap_or_else(|| "◀".to_string());
    app.extent_marker = config.ui.extent_marker_left().to_string();
    app.extent_marker_right = config
        .ui
        .extent_marker_right
        .clone()
        .unwrap_or_else(|| "┃".to_string());
    app.extent_marker_deleted = config.ui.extent_marker_deleted.clone();
    app.theme = config.ui.theme.resolve(light_mode);
    app.ui_theme_name = config.ui.theme.name.clone();
    app.time_format = TimeFormatter::new(&config.ui.time);
    app.theme_is_light = light_mode;
    app.start_syntax_engine_load();

    if args.step {
        app.stepping = true;
    } else if args.no_step {
        app.stepping = false;
    } else {
        app.stepping = config.ui.stepping;
    }
    if !app.stepping {
        app.enter_no_step_mode();
    }
    app.handle_file_enter();
}

fn default_review_base_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("oyo")
        .join("reviews")
}

fn oyo_skill_path(skill: SkillName) -> Result<PathBuf> {
    let path = dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("oyo")
        .join("skills")
        .join(skill.directory())
        .join("SKILL.md");
    if path.parent().is_some_and(|parent| !parent.exists()) {
        fs::create_dir_all(path.parent().unwrap()).context("Failed to create skill directory")?;
    }
    if fs::read_to_string(&path).ok().as_deref() != Some(skill.content()) {
        fs::write(&path, skill.content()).context("Failed to write Oyo skill")?;
    }
    Ok(path)
}

fn resolve_review_dir(path: PathBuf, workspace_root: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        workspace_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
            .join(path)
    }
}

fn review_base_dir(config: &config::Config, args: &Args, workspace_root: Option<&Path>) -> PathBuf {
    args.review_dir
        .clone()
        .or_else(|| config.review.dir.clone())
        .map(|path| resolve_review_dir(path, workspace_root))
        .unwrap_or_else(default_review_base_dir)
}

fn command_config_value(mut command: ProcessCommand, key: &str) -> Option<String> {
    let output = command.arg(key).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn strip_config_quotes(value: &str) -> String {
    let value = value.trim();
    serde_json::from_str::<String>(value).unwrap_or_else(|_| value.to_string())
}

fn username_provider(key: &str) -> Option<String> {
    if let Some(provider) = key.strip_prefix("usernames.") {
        return (!provider.is_empty()).then(|| provider.to_string());
    }
    if let Some(provider) = key.strip_prefix("user.") {
        if matches!(provider, "name" | "email" | "signingkey") {
            return None;
        }
        return Some(provider.trim_end_matches("_username").to_string());
    }
    key.strip_suffix(".user")
        .filter(|provider| !provider.is_empty())
        .map(ToString::to_string)
}

fn git_config_value(root: &Path, key: &str) -> Option<String> {
    let mut command = ProcessCommand::new("git");
    command.arg("-C").arg(root).arg("config").arg("--get");
    command_config_value(command, key)
}

fn git_usernames(root: &Path) -> BTreeMap<String, String> {
    let mut command = ProcessCommand::new("git");
    let output = command
        .arg("-C")
        .arg(root)
        .arg("config")
        .arg("--get-regexp")
        .arg("^(usernames\\.|user\\.|[A-Za-z0-9_-]+\\.user$)")
        .output()
        .ok();
    let mut usernames = BTreeMap::new();
    let Some(output) = output.filter(|output| output.status.success()) else {
        return usernames;
    };
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(key) = parts.next() else { continue };
        let Some(value) = parts.next() else { continue };
        if let Some(provider) = username_provider(key) {
            let value = strip_config_quotes(value);
            if !value.is_empty() {
                usernames.insert(provider, value);
            }
        }
    }
    usernames
}

fn jj_config_value(root: &Path, key: &str) -> Option<String> {
    let mut command = ProcessCommand::new("jj");
    command
        .arg("-R")
        .arg(root)
        .arg("--no-pager")
        .arg("--config")
        .arg("signing.behavior=\"drop\"")
        .arg("config")
        .arg("get");
    command_config_value(command, key).map(|value| strip_config_quotes(&value))
}

fn jj_usernames(root: &Path) -> BTreeMap<String, String> {
    let output = ProcessCommand::new("jj")
        .arg("-R")
        .arg(root)
        .arg("--no-pager")
        .arg("--config")
        .arg("signing.behavior=\"drop\"")
        .arg("config")
        .arg("list")
        .output()
        .ok();
    let mut usernames = BTreeMap::new();
    let Some(output) = output.filter(|output| output.status.success()) else {
        return usernames;
    };
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if let Some(provider) = username_provider(key.trim()) {
            let value = strip_config_quotes(value);
            if !value.is_empty() {
                usernames.insert(provider, value);
            }
        }
    }
    usernames
}

fn first_config_value(root: &Path, is_jj: bool, key: &str) -> Option<String> {
    if is_jj {
        jj_config_value(root, key).or_else(|| git_config_value(root, key))
    } else {
        git_config_value(root, key)
    }
}

fn github_avatar_url(username: &str) -> Option<String> {
    let username = username.trim().trim_start_matches('@');
    (!username.is_empty()).then(|| format!("https://github.com/{username}.png?size=64"))
}

fn review_author_for_workspace(root: Option<&Path>) -> Option<ReviewAuthor> {
    if let Ok(Some(author)) = review_author_from_env() {
        return Some(author);
    }
    let root = root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let is_jj = is_jj_repo(&root);
    let name = first_config_value(&root, is_jj, "user.name")?;
    let email = first_config_value(&root, is_jj, "user.email");
    let mut usernames = git_usernames(&root);
    if is_jj {
        usernames.extend(jj_usernames(&root));
    }
    review_author(name, email, None, usernames)
}

fn review_author(
    name: String,
    email: Option<String>,
    author_type: Option<String>,
    usernames: BTreeMap<String, String>,
) -> Option<ReviewAuthor> {
    let avatar_url = usernames
        .get("github")
        .and_then(|username| github_avatar_url(username));
    if let Some(url) = avatar_url.as_deref() {
        let _ = crate::avatars::cache_avatar_url(url);
    }
    Some(ReviewAuthor {
        name,
        email,
        author_type,
        usernames,
        avatar_url,
    })
}

fn parse_author_usernames(values: &[String]) -> Result<BTreeMap<String, String>> {
    let mut usernames = BTreeMap::new();
    for value in values {
        let (provider, username) = value
            .split_once('=')
            .map(|(provider, username)| (provider.trim(), username.trim()))
            .unwrap_or(("local", value.trim()));
        let username = username.trim_start_matches('@');
        if provider.is_empty() || username.is_empty() {
            anyhow::bail!("Pass --author-username as username or provider=username");
        }
        usernames.insert(provider.to_string(), username.to_string());
    }
    Ok(usernames)
}

fn review_author_type(value: Option<&str>) -> Result<Option<String>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if matches!(value, "human" | "agent" | "bot") {
        Ok(Some(value.to_string()))
    } else {
        anyhow::bail!("Pass --author-type as human, agent or bot")
    }
}

fn env_text(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_author_usernames() -> Vec<String> {
    env_text("OYO_REVIEW_AUTHOR_USERNAME")
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn review_author_from_env() -> Result<Option<ReviewAuthor>> {
    let name = env_text("OYO_REVIEW_AUTHOR_NAME");
    let email = env_text("OYO_REVIEW_AUTHOR_EMAIL");
    let author_type = env_text("OYO_REVIEW_AUTHOR_TYPE");
    let usernames = env_author_usernames();
    review_author_from_values(
        name.as_deref(),
        email.as_deref(),
        author_type.as_deref(),
        &usernames,
    )
}

fn review_author_from_cli(
    name: Option<&str>,
    email: Option<&str>,
    author_type: Option<&str>,
    username_values: &[String],
) -> Result<Option<ReviewAuthor>> {
    let env_name = env_text("OYO_REVIEW_AUTHOR_NAME");
    let env_email = env_text("OYO_REVIEW_AUTHOR_EMAIL");
    let env_author_type = env_text("OYO_REVIEW_AUTHOR_TYPE");
    let mut usernames = env_author_usernames();
    usernames.extend(username_values.iter().cloned());
    review_author_from_values(
        name.or(env_name.as_deref()),
        email.or(env_email.as_deref()),
        author_type.or(env_author_type.as_deref()),
        &usernames,
    )
}

fn review_author_from_values(
    name: Option<&str>,
    email: Option<&str>,
    author_type: Option<&str>,
    username_values: &[String],
) -> Result<Option<ReviewAuthor>> {
    if name.is_none() && email.is_none() && author_type.is_none() && username_values.is_empty() {
        return Ok(None);
    }
    let author_type = review_author_type(author_type)?;
    let usernames = parse_author_usernames(username_values)?;
    let name = name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .or_else(|| usernames.values().next().cloned())
        .or_else(|| {
            email
                .map(str::trim)
                .filter(|email| !email.is_empty())
                .map(ToString::to_string)
        })
        .or_else(|| match author_type.as_deref() {
            Some("agent") => Some("Agent".to_string()),
            Some("bot") => Some("Bot".to_string()),
            Some("human") => Some("Human".to_string()),
            _ => None,
        })
        .ok_or_else(|| anyhow!("Pass --author-name, --author-email or --author-username"))?;
    let email = email
        .map(str::trim)
        .filter(|email| !email.is_empty())
        .map(ToString::to_string);
    Ok(review_author(name, email, author_type, usernames))
}

fn run_jj(repo_root: &Path, args: &[&str]) -> Result<String> {
    let output = ProcessCommand::new("jj")
        .current_dir(repo_root)
        .arg("-R")
        .arg(repo_root)
        .arg("--no-pager")
        .arg("--config")
        .arg("signing.behavior=\"drop\"")
        .args(args)
        .output()
        .with_context(|| format!("Failed to run jj in {}", repo_root.display()))?;
    if !output.status.success() {
        anyhow::bail!(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub(crate) fn jj_revision_ids(repo_root: &Path, revision: &str) -> Option<(String, String)> {
    let output = run_jj(
        repo_root,
        &[
            "log",
            "--no-graph",
            "-r",
            revision,
            "-T",
            "change_id.shortest(8) ++ \"\\t\" ++ commit_id.shortest(8)",
        ],
    )
    .ok()?;
    let (change_id, commit_id) = output.trim().split_once('\t')?;
    Some((change_id.to_string(), commit_id.to_string()))
}

pub(crate) fn jj_evolog_commit_ids(repo_root: &Path, change_id: &str, limit: usize) -> Vec<String> {
    run_jj(
        repo_root,
        &[
            "evolog",
            "-r",
            change_id,
            "--no-graph",
            "-n",
            &limit.to_string(),
            "-T",
            "self.commit().commit_id() ++ \"\\n\"",
        ],
    )
    .map(|output| {
        output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

pub(crate) fn jj_working_copy_stamp(repo_root: &Path) -> Option<String> {
    run_jj(
        repo_root,
        &["log", "--no-graph", "-r", "@", "-T", "commit_id"],
    )
    .ok()
    .map(|stamp| stamp.trim().to_string())
}

fn run_jj_bytes(repo_root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = ProcessCommand::new("jj")
        .current_dir(repo_root)
        .arg("-R")
        .arg(repo_root)
        .arg("--no-pager")
        .arg("--config")
        .arg("signing.behavior=\"drop\"")
        .args(args)
        .output()
        .with_context(|| format!("Failed to run jj in {}", repo_root.display()))?;
    if !output.status.success() {
        anyhow::bail!(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(output.stdout)
}

fn jj_summary_paths(status: oyo_core::git::FileStatus, path: &str) -> (Option<String>, String) {
    if status != oyo_core::git::FileStatus::Renamed {
        return (None, path.to_string());
    }
    let Some(open) = path.find('{') else {
        return (None, path.to_string());
    };
    let Some(close_offset) = path[open + 1..].find('}') else {
        return (None, path.to_string());
    };
    let close = open + 1 + close_offset;
    let Some((old, new)) = path[open + 1..close].split_once(" => ") else {
        return (None, path.to_string());
    };
    let prefix = &path[..open];
    let suffix = &path[close + 1..];
    (
        Some(format!("{prefix}{old}{suffix}")),
        format!("{prefix}{new}{suffix}"),
    )
}

fn jj_diff_summary(
    repo_root: &Path,
    rev: &str,
    path: Option<&Path>,
) -> Result<(String, String, String)> {
    let rev = normalize_jj_revision(rev);
    let rev = rev.as_str();
    let path = path.map(|path| path.to_string_lossy());
    if rev.contains("..") {
        let (from, to) = parse_range(rev)?;
        let base = format!("fork_point(({from}) | ({to}))");
        let summary = if let Some(path) = path.as_deref() {
            run_jj(
                repo_root,
                &[
                    "diff",
                    "--from",
                    &base,
                    "--to",
                    &to,
                    "--summary",
                    "--",
                    path,
                ],
            )?
        } else {
            run_jj(
                repo_root,
                &["diff", "--from", &base, "--to", &to, "--summary"],
            )?
        };
        Ok((summary, base, to))
    } else {
        let summary = if let Some(path) = path.as_deref() {
            run_jj(repo_root, &["diff", "-r", rev, "--summary", "--", path])?
        } else {
            run_jj(repo_root, &["diff", "-r", rev, "--summary"])?
        };
        Ok((summary, format!("({rev})-"), rev.to_string()))
    }
}

fn jj_summary_entries(summary: &str) -> Vec<(oyo_core::git::FileStatus, Option<PathBuf>, PathBuf)> {
    summary
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let (status, path) = line.split_once(' ')?;
            let status = match status.chars().next().unwrap_or('M') {
                'A' => oyo_core::git::FileStatus::Added,
                'D' => oyo_core::git::FileStatus::Deleted,
                'R' => oyo_core::git::FileStatus::Renamed,
                _ => oyo_core::git::FileStatus::Modified,
            };
            let (old_path, path) = jj_summary_paths(status, path.trim());
            Some((status, old_path.map(PathBuf::from), PathBuf::from(path)))
        })
        .collect()
}

pub(crate) fn jj_diff_file_signature(
    repo_root: &Path,
    rev: &str,
) -> Result<Vec<(oyo_core::git::FileStatus, Option<PathBuf>, PathBuf)>> {
    let (summary, _, _) = jj_diff_summary(repo_root, rev, None)?;
    Ok(jj_summary_entries(&summary))
}

type JjBatchSides = (Vec<Option<Vec<u8>>>, Vec<Option<Vec<u8>>>);
type JjGitContent = (PathBuf, String, String);

fn jj_git_content(repo_root: &Path, old_rev: &str, new_rev: &str) -> Result<JjGitContent> {
    let git_root = PathBuf::from(run_jj(repo_root, &["git", "root"])?.trim());
    if [old_rev, new_rev].into_iter().any(|rev| {
        run_jj(
            repo_root,
            &["log", "--no-graph", "-r", rev, "-T", "conflict"],
        )
        .is_ok_and(|value| value.trim() == "true")
    }) {
        anyhow::bail!("jj conflict content needs file show");
    }
    let old_commit = run_jj(
        repo_root,
        &["log", "--no-graph", "-r", old_rev, "-T", "commit_id"],
    )?
    .trim()
    .to_string();
    let new_commit = run_jj(
        repo_root,
        &["log", "--no-graph", "-r", new_rev, "-T", "commit_id"],
    )?
    .trim()
    .to_string();
    Ok((git_root, old_commit, new_commit))
}

fn jj_git_batch_sides(
    git_content: &JjGitContent,
    entries: &[(oyo_core::git::FileStatus, Option<PathBuf>, PathBuf)],
) -> Result<JjBatchSides> {
    let (git_root, old_commit, new_commit) = git_content;
    let old_specs = entries
        .iter()
        .filter(|(status, _, _)| *status != oyo_core::git::FileStatus::Added)
        .map(|(_, old_path, path)| {
            format!(
                "{old_commit}:{}",
                old_path.as_deref().unwrap_or(path).display()
            )
        })
        .collect::<Vec<_>>();
    let new_specs = entries
        .iter()
        .filter(|(status, _, _)| *status != oyo_core::git::FileStatus::Deleted)
        .map(|(_, _, path)| format!("{new_commit}:{}", path.display()))
        .collect::<Vec<_>>();
    Ok((
        oyo_core::git::get_objects_batch(git_root, &old_specs, 32 * 1024 * 1024)?,
        oyo_core::git::get_objects_batch(git_root, &new_specs, 32 * 1024 * 1024)?,
    ))
}

fn build_jj_diff(repo_root: &Path, rev: &str, path: Option<&Path>) -> Result<MultiFileDiff> {
    let (summary, old_rev, new_rev) = jj_diff_summary(repo_root, rev, path)?;
    let mut entries = jj_summary_entries(&summary);
    if entries.is_empty() {
        if let Some(path) = path {
            entries.push((
                oyo_core::git::FileStatus::Modified,
                None,
                path.to_path_buf(),
            ));
        }
    }
    let git_content = jj_git_content(repo_root, &old_rev, &new_rev).ok();
    let colocated = repo_root.join(".git").exists();
    if entries.len() > 4 {
        let stats = git_content
            .as_ref()
            .and_then(|(git_root, old_commit, new_commit)| {
                oyo_core::git::get_diff_numstat(git_root, &[format!("{old_commit}..{new_commit}")])
                    .ok()
            });
        let pending = entries
            .into_iter()
            .map(|(status, old_path, path)| {
                let (old, new) = if let Some((git_root, old_commit, new_commit)) = &git_content {
                    let old = if status == oyo_core::git::FileStatus::Added {
                        oyo_core::multi::ContentSource::Empty
                    } else {
                        oyo_core::multi::ContentSource::GitObject {
                            repo_root: git_root.clone(),
                            spec: format!(
                                "{old_commit}:{}",
                                old_path.as_deref().unwrap_or(&path).display()
                            ),
                        }
                    };
                    let new = if status == oyo_core::git::FileStatus::Deleted {
                        oyo_core::multi::ContentSource::Empty
                    } else {
                        oyo_core::multi::ContentSource::GitObject {
                            repo_root: git_root.clone(),
                            spec: format!("{new_commit}:{}", path.display()),
                        }
                    };
                    (old, new)
                } else {
                    let old = if status == oyo_core::git::FileStatus::Added {
                        oyo_core::multi::ContentSource::Empty
                    } else {
                        oyo_core::multi::ContentSource::JjFile {
                            repo_root: repo_root.to_path_buf(),
                            revision: old_rev.clone(),
                            path: old_path.clone().unwrap_or_else(|| path.clone()),
                        }
                    };
                    let new = if status == oyo_core::git::FileStatus::Deleted {
                        oyo_core::multi::ContentSource::Empty
                    } else {
                        oyo_core::multi::ContentSource::JjFile {
                            repo_root: repo_root.to_path_buf(),
                            revision: new_rev.clone(),
                            path: path.clone(),
                        }
                    };
                    (old, new)
                };
                let (insertions, deletions) = stats
                    .as_ref()
                    .and_then(|stats| stats.get(&path).copied())
                    .unwrap_or((0, 0));
                let file = oyo_core::multi::FileEntry {
                    display_name: path.display().to_string(),
                    path,
                    old_path,
                    old_source_path: None,
                    new_source_path: None,
                    status,
                    insertions,
                    deletions,
                    binary: false,
                };
                (file, old, new)
            })
            .collect();
        let mut diff = MultiFileDiff::from_pending_files(
            Some(repo_root.to_path_buf()),
            pending,
            stats.is_some(),
        );
        if colocated {
            if let Some((_, old_commit, new_commit)) = git_content {
                let new_source = if rev.trim() == "@" {
                    oyo_core::multi::BlameSource::Worktree
                } else {
                    oyo_core::multi::BlameSource::Commit(new_commit)
                };
                diff.set_blame_sources(
                    oyo_core::multi::BlameSource::Commit(old_commit),
                    new_source,
                );
            }
        } else {
            diff.set_blame_sources(
                oyo_core::multi::BlameSource::JjRev(old_rev),
                oyo_core::multi::BlameSource::JjRev(new_rev),
            );
        }
        return Ok(diff);
    }
    let mut batched = git_content
        .as_ref()
        .and_then(|content| jj_git_batch_sides(content, &entries).ok())
        .map(|(old, new)| (old.into_iter(), new.into_iter()));
    let mut files = Vec::new();
    for (status, old_path, path) in entries {
        let (old_bytes, old_too_large) = if matches!(status, oyo_core::git::FileStatus::Added) {
            (Vec::new(), false)
        } else if let Some((old, _)) = batched.as_mut() {
            match old.next().flatten() {
                Some(bytes) => (bytes, false),
                None => (Vec::new(), true),
            }
        } else {
            (
                run_jj_bytes(
                    repo_root,
                    &[
                        "file",
                        "show",
                        "-r",
                        &old_rev,
                        old_path
                            .as_deref()
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .as_ref(),
                    ],
                )?,
                false,
            )
        };
        let (new_bytes, new_too_large) = if matches!(status, oyo_core::git::FileStatus::Deleted) {
            (Vec::new(), false)
        } else if let Some((_, new)) = batched.as_mut() {
            match new.next().flatten() {
                Some(bytes) => (bytes, false),
                None => (Vec::new(), true),
            }
        } else {
            (
                run_jj_bytes(
                    repo_root,
                    &[
                        "file",
                        "show",
                        "-r",
                        &new_rev,
                        path.to_string_lossy().as_ref(),
                    ],
                )?,
                false,
            )
        };
        let old_content = String::from_utf8_lossy(&old_bytes).to_string();
        let new_content = String::from_utf8_lossy(&new_bytes).to_string();
        let binary = old_too_large
            || new_too_large
            || old_content.contains('\0')
            || new_content.contains('\0');
        files.push(RawFileDiff {
            path: path.clone(),
            old_path,
            old_source_path: None,
            new_source_path: Some(repo_root.join(path)),
            status,
            old_content,
            new_content,
            binary,
        });
    }
    let mut diff = MultiFileDiff::from_raw_files(Some(repo_root.to_path_buf()), files);
    if colocated {
        if let Some((_, old_commit, new_commit)) = git_content {
            let new_source = if rev.trim() == "@" {
                oyo_core::multi::BlameSource::Worktree
            } else {
                oyo_core::multi::BlameSource::Commit(new_commit)
            };
            diff.set_blame_sources(oyo_core::multi::BlameSource::Commit(old_commit), new_source);
        }
    } else {
        diff.set_blame_sources(
            oyo_core::multi::BlameSource::JjRev(old_rev),
            oyo_core::multi::BlameSource::JjRev(new_rev),
        );
    }
    Ok(diff)
}

fn review_hash(value: &str) -> String {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn current_review_workspace() -> Result<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_default();
    if let Some(root) = jj_workspace_root(&cwd) {
        return Ok(root);
    }
    if oyo_core::git::is_git_repo(&cwd) {
        return oyo_core::git::get_repo_root(&cwd).context("Failed to get git repository root");
    }
    Ok(cwd)
}

fn git_revision_input_mode(revision: &str) -> Result<InputMode> {
    if revision.contains("..") {
        let (from, to) = parse_range(revision)?;
        Ok(InputMode::GitRange { from, to })
    } else {
        Ok(InputMode::GitRange {
            from: format!("{revision}^"),
            to: revision.to_string(),
        })
    }
}

fn git_branch_ref_exists(root: &Path, branch: &str) -> bool {
    [
        format!("refs/heads/{branch}"),
        format!("refs/remotes/{branch}"),
        format!("refs/remotes/origin/{branch}"),
    ]
    .iter()
    .any(|name| {
        ProcessCommand::new("git")
            .arg("-C")
            .arg(root)
            .arg("show-ref")
            .arg("--verify")
            .arg("--quiet")
            .arg(name)
            .status()
            .is_ok_and(|status| status.success())
    })
}

fn git_ref_input_mode(cwd: &Path, value: &str) -> Option<InputMode> {
    let root = oyo_core::git::get_repo_root(cwd).ok()?;
    if git_branch_ref_exists(&root, value) {
        let base = default_git_base_ref(&root, value).unwrap_or_else(|| format!("{value}^"));
        let from = git_merge_base_in(&root, &base, value).unwrap_or(base);
        return Some(InputMode::GitRange {
            from,
            to: value.to_string(),
        });
    }
    git_commit(&root, value).and_then(|_| git_revision_input_mode(value).ok())
}

fn default_git_base_ref(root: &Path, branch: &str) -> Option<String> {
    git_output(
        root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .ok()
    .filter(|base| base != branch)
    .or_else(|| {
        ["main", "master", "origin/main", "origin/master"]
            .into_iter()
            .find(|base| *base != branch && git_commit(root, base).is_some())
            .map(str::to_string)
    })
}

fn jj_bookmark_revset(bookmark: &str) -> String {
    format!("trunk()..{bookmark}")
}

fn jj_bookmarks_for_rev(rev: &str) -> Vec<String> {
    let Ok(root) = current_review_workspace() else {
        return Vec::new();
    };
    jj_bookmarks_for_rev_in(&root, rev)
}

fn jj_bookmarks_for_rev_in(root: &Path, rev: &str) -> Vec<String> {
    if !is_jj_repo(root) {
        return Vec::new();
    }
    run_jj(
        root,
        &[
            "log",
            "--no-graph",
            "-r",
            rev,
            "-T",
            "local_bookmarks.map(|b| b.name()).join(\" \")",
        ],
    )
    .ok()
    .and_then(|output| output.lines().next().map(str::to_string))
    .map(|line| line.split_whitespace().map(str::to_string).collect())
    .unwrap_or_default()
}

fn jj_bookmark_exists(bookmark: &str) -> bool {
    let Ok(root) = current_review_workspace() else {
        return false;
    };
    jj_bookmark_exists_in(&root, bookmark)
}

fn jj_bookmark_exists_in(root: &Path, bookmark: &str) -> bool {
    if !is_jj_repo(root) {
        return false;
    }
    run_jj(
        root,
        &[
            "bookmark",
            "list",
            "--template",
            "name ++ \"\\n\"",
            bookmark,
        ],
    )
    .ok()
    .is_some_and(|output| output.lines().any(|line| line.trim() == bookmark))
}

fn jj_revset_resolves(revset: &str) -> bool {
    let Ok(root) = current_review_workspace() else {
        return false;
    };
    if !is_jj_repo(&root) {
        return false;
    }
    run_jj(
        &root,
        &[
            "log",
            "--no-graph",
            "-r",
            revset,
            "-T",
            "commit_id.shortest(1) ++ \"\\n\"",
        ],
    )
    .is_ok()
}

fn should_treat_as_jj_revision(path_exists: bool, value: &str) -> bool {
    value == "@"
        || value.contains("..")
        || jj_bookmark_exists(value)
        || (!path_exists && jj_revset_resolves(value))
}

fn default_jj_review_revision() -> String {
    let bookmarks = jj_bookmarks_for_rev("@");
    match bookmarks.as_slice() {
        [bookmark] => jj_bookmark_revset(bookmark),
        _ => "@".to_string(),
    }
}

fn default_jj_review_label() -> String {
    let bookmarks = jj_bookmarks_for_rev("@");
    match bookmarks.as_slice() {
        [bookmark] => format!("@  {bookmark}"),
        _ => "@".to_string(),
    }
}

fn input_mode_for_control_target(target: control::ControlTarget, args: &Args) -> Result<InputMode> {
    match target {
        control::ControlTarget::Revision(target) => review_input_mode(Some(&target), args),
        control::ControlTarget::Worktree => Ok(InputMode::GitUncommitted),
        control::ControlTarget::Staged => Ok(InputMode::GitStaged),
    }
}

fn review_input_mode(revision: Option<&str>, args: &Args) -> Result<InputMode> {
    let cwd = std::env::current_dir().unwrap_or_default();
    if let Some(revision) = revision {
        let revision = revision.trim();
        if revision.starts_with("https://") {
            return Ok(InputMode::Remote {
                url: revision.to_owned(),
            });
        }
        if is_jj_repo(&cwd) {
            let revision = normalize_jj_revision(revision);
            let rev =
                if revision != "@" && !revision.contains("..") && jj_bookmark_exists(&revision) {
                    jj_bookmark_revset(&revision)
                } else {
                    revision
                };
            return Ok(InputMode::JjRevision { rev });
        }
        if oyo_core::git::is_git_repo(&cwd) {
            if revision == "@" {
                return Ok(InputMode::GitUncommitted);
            }
            if let Some(input_mode) = git_ref_input_mode(&cwd, revision) {
                return Ok(input_mode);
            }
        }
        return git_revision_input_mode(revision);
    }
    if args.worktree {
        return Ok(InputMode::GitUncommitted);
    }
    if args.staged {
        return Ok(InputMode::GitStaged);
    }
    if let Some(range) = args.range.as_deref() {
        if is_jj_repo(&cwd) {
            return Ok(InputMode::JjRevision {
                rev: normalize_jj_revision(range),
            });
        }
        let (from, to) = parse_range(range)?;
        return Ok(InputMode::GitRange { from, to });
    }
    if is_jj_repo(&cwd) {
        return Ok(InputMode::JjRevision {
            rev: default_jj_review_revision(),
        });
    }
    if oyo_core::git::is_git_repo(&cwd) {
        return Ok(InputMode::GitUncommitted);
    }
    Ok(detect_input_mode(&[]))
}

fn basic_review_target_metadata(label: impl Into<String>, vcs: &str) -> ReviewTargetMetadata {
    ReviewTargetMetadata {
        remote_snapshot: None,
        label: label.into(),
        vcs: vcs.to_string(),
        jj_change_id: None,
        jj_change_ids: None,
        jj_commit_id: None,
        git_base_ref: None,
        git_head_ref: None,
        git_base_commit: None,
        git_head_commit: None,
        branch: None,
        pr_provider: None,
        pr_repo: None,
        pr_number: None,
        author: None,
        timestamp: None,
        bookmarks: None,
    }
}

fn jj_target_metadata(label: &str, rev: &str) -> Option<ReviewTargetMetadata> {
    let root = current_review_workspace().ok()?;
    jj_target_metadata_in(&root, label, rev)
}

fn jj_target_metadata_in(root: &Path, label: &str, rev: &str) -> Option<ReviewTargetMetadata> {
    if !is_jj_repo(root) {
        return None;
    }
    let rev = normalize_jj_revision(rev);
    let output = ProcessCommand::new("jj")
        .arg("-R")
        .arg(root)
        .arg("--no-pager")
        .arg("--config")
        .arg("signing.behavior=\"drop\"")
        .arg("log")
        .arg("--no-graph")
        .arg("-r")
        .arg(&rev)
        .arg("-T")
        .arg("change_id.shortest(8) ++ \"\\t\" ++ commit_id.shortest(8) ++ \"\\t\" ++ author.email() ++ \"\\t\" ++ committer.timestamp().format(\"%Y-%m-%d %H:%M:%S\") ++ \"\\t\" ++ bookmarks ++ \"\\t\" ++ change_id ++ \"\\n\"")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let data = String::from_utf8_lossy(&output.stdout);
    let rows = data
        .lines()
        .map(|line| line.splitn(6, '\t').collect::<Vec<_>>())
        .filter(|parts| parts.len() == 6)
        .collect::<Vec<_>>();
    let parts = rows.first()?;
    let mut change_ids = rows
        .iter()
        .map(|parts| parts[5].trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    change_ids.sort();
    change_ids.dedup();
    let mut metadata = basic_review_target_metadata(label, "jj");
    metadata.jj_change_id = Some(parts[0].to_string());
    metadata.jj_change_ids = (!change_ids.is_empty()).then_some(change_ids);
    metadata.jj_commit_id = Some(parts[1].to_string());
    metadata.author = Some(parts[2].to_string());
    metadata.timestamp = Some(parts[3].to_string());
    metadata.bookmarks = (!parts[4].trim().is_empty()).then(|| parts[4].to_string());
    Some(metadata)
}

pub(crate) fn git_commit(root: &Path, rev: &str) -> Option<String> {
    if rev == INDEX_REF {
        return None;
    }
    let spec = format!("{rev}^{{commit}}");
    git_output(root, &["rev-parse", "--verify", &spec]).ok()
}

fn git_commit_author_time(root: &Path, commit: &str) -> (Option<String>, Option<String>) {
    git_output(
        root,
        &[
            "show",
            "-s",
            "--date=format:%Y-%m-%d %H:%M:%S",
            "--format=%ae%x09%cd",
            commit,
        ],
    )
    .ok()
    .and_then(|line| {
        let (author, timestamp) = line.split_once('\t')?;
        Some((Some(author.to_string()), Some(timestamp.to_string())))
    })
    .unwrap_or((None, None))
}

fn git_target_metadata_for_input_mode(input_mode: &InputMode) -> ReviewTargetMetadata {
    let cwd = std::env::current_dir().unwrap_or_default();
    let root = oyo_core::git::get_repo_root(&cwd).unwrap_or(cwd);
    let branch = oyo_core::git::get_current_branch(&root)
        .ok()
        .filter(|branch| branch != "HEAD");
    match input_mode {
        InputMode::GitRange { from, to } => {
            let mut metadata = basic_review_target_metadata(format!("{from}..{to}"), "git");
            metadata.git_base_ref = Some(from.clone());
            metadata.git_head_ref = Some(to.clone());
            metadata.git_base_commit = git_commit(&root, from);
            metadata.git_head_commit = git_commit(&root, to);
            metadata.branch = branch
                .filter(|branch| branch == to)
                .or_else(|| (!to.contains(['^', '~', ':']) && to != INDEX_REF).then(|| to.clone()));
            if let Some(commit) = metadata.git_head_commit.as_deref() {
                let (author, timestamp) = git_commit_author_time(&root, commit);
                metadata.author = author;
                metadata.timestamp = timestamp;
            }
            metadata
        }
        InputMode::GitStaged => {
            let mut metadata = basic_review_target_metadata("staged", "git");
            metadata.git_base_ref = Some("HEAD".to_string());
            metadata.git_head_ref = Some(INDEX_REF.to_string());
            metadata.git_base_commit = git_commit(&root, "HEAD");
            metadata.branch = branch;
            metadata
        }
        InputMode::GitUncommitted => {
            let mut metadata = basic_review_target_metadata("@", "git");
            metadata.git_base_ref = Some("HEAD".to_string());
            metadata.git_base_commit = git_commit(&root, "HEAD");
            metadata.branch = branch;
            metadata
        }
        InputMode::GitFile { path } => {
            let mut metadata = basic_review_target_metadata(path.display().to_string(), "git");
            metadata.git_base_ref = Some("HEAD".to_string());
            metadata.git_base_commit = git_commit(&root, "HEAD");
            metadata.branch = branch;
            metadata
        }
        _ => basic_review_target_metadata("current target", "git"),
    }
}

fn review_target_metadata_for_input_mode(input_mode: &InputMode) -> ReviewTargetMetadata {
    match input_mode {
        InputMode::Remote { url } => basic_review_target_metadata(
            remote::RemoteTarget::parse(url)
                .map(|target| target.canonical_url())
                .unwrap_or_else(|_| url.clone()),
            "remote",
        ),
        InputMode::JjRevision { rev } => {
            let label = rev.clone();
            jj_target_metadata(&label, rev)
                .unwrap_or_else(|| basic_review_target_metadata(label, "jj"))
        }
        InputMode::JjFile { path } => {
            let label = path.display().to_string();
            let rev = default_jj_review_revision();
            jj_target_metadata(&label, &rev)
                .unwrap_or_else(|| basic_review_target_metadata(label, "jj"))
        }
        _ => git_target_metadata_for_input_mode(input_mode),
    }
}

fn review_target_metadata(revision: Option<&str>, args: &Args) -> ReviewTargetMetadata {
    review_input_mode(revision, args)
        .map(|mode| review_target_metadata_for_input_mode(&mode))
        .unwrap_or_else(|_| {
            let vcs = if is_jj_repo(&std::env::current_dir().unwrap_or_default()) {
                "jj"
            } else {
                "git"
            };
            basic_review_target_metadata(review_target_label(revision, args), vcs)
        })
}

fn review_target_label(revision: Option<&str>, args: &Args) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    if let Some(revision) = revision {
        return revision.to_string();
    }
    if args.worktree {
        return "worktree".to_string();
    }
    if args.staged {
        return "staged".to_string();
    }
    if let Some(range) = args.range.as_deref() {
        return range.to_string();
    }
    if is_jj_repo(&cwd) {
        return default_jj_review_label();
    }
    if oyo_core::git::is_git_repo(&cwd) {
        return "@".to_string();
    }
    "current target".to_string()
}

#[allow(clippy::too_many_arguments)]
fn configure_review_state_for_app(
    app: &mut App,
    config: &config::Config,
    args: &Args,
    workspace_root: Option<PathBuf>,
    input_mode: &InputMode,
    revision: Option<&str>,
    pr: Option<&ProviderPr>,
    init: app::review::ReviewModeInit,
) -> Result<()> {
    use app::review::ReviewModeInit;

    let base = review_base_dir(config, args, workspace_root.as_deref());
    if matches!(init, ReviewModeInit::Load { .. }) {
        app.set_review_author(review_author_for_workspace(workspace_root.as_deref()));
    }
    app.set_review_workspace_root(workspace_root);
    app.set_review_base_dir(Some(base));
    let mut local_metadata = review_target_metadata_for_input_mode(input_mode);
    local_metadata.remote_snapshot = app.multi_diff.remote_snapshot.clone();
    if let Some(target) = local_metadata
        .remote_snapshot
        .as_ref()
        .and_then(|snapshot| snapshot["target"].as_str())
    {
        local_metadata.label = target.to_owned();
    }
    let target_metadata = pr
        .map(|pr| review_pr_target_metadata(pr, Some(&local_metadata)))
        .unwrap_or(local_metadata);
    app.set_review_target_metadata(Some(target_metadata.clone()));
    app.set_review_persist_enabled(!args.no_review_persist);
    app.set_review_filter_to_current_diff(matches!(
        input_mode,
        InputMode::GitUncommitted
            | InputMode::GitStaged
            | InputMode::GitFile { .. }
            | InputMode::JjFile { .. }
    ));
    match init {
        ReviewModeInit::Load { create: true } => app.enable_review_mode(),
        ReviewModeInit::Load { create: false } => app.load_review_mode(),
        ReviewModeInit::Abandon => app.configure_review_mode(init),
    }
    if pr.is_some() || matches!(input_mode, InputMode::Remote { .. }) {
        app.set_review_target_metadata(Some(target_metadata.clone()));
    }
    if matches!(init, ReviewModeInit::Abandon) {
        return Ok(());
    }
    if let InputMode::JjRevision { rev } = input_mode {
        if !app.review_has_stored_comments() && rev.contains("..") {
            let fingerprints = saved_review_fingerprints_for_jj_revset(config, args, rev)?;
            if fingerprints.len() > 1 {
                app.load_review_snapshots_into_current_target(&fingerprints);
                return Ok(());
            }
        }
    }
    if !app.review_has_stored_comments() && should_load_saved_review_fallback(input_mode) {
        if let Some(fingerprint) = saved_review_fingerprint_for_app_target(
            config,
            args,
            input_mode,
            revision,
            &target_metadata,
        )? {
            app.load_review_snapshot_into_current_target(&fingerprint);
        }
    }
    Ok(())
}

fn configure_remote_review_when_ready(
    app: &mut App,
    config: &std::sync::Arc<config::Config>,
    args: &std::sync::Arc<Args>,
    workspace: Option<PathBuf>,
    url: &str,
) -> Result<()> {
    if app.remote_manifest_complete() {
        return configure_review_state_for_app(
            app,
            config,
            args,
            workspace,
            &InputMode::Remote {
                url: url.to_owned(),
            },
            None,
            None,
            app::review::ReviewModeInit::Load { create: true },
        );
    }
    let review_config = config.clone();
    let review_args = args.clone();
    let review_url = url.to_owned();
    app.pending_remote_review = Some(Box::new(move |app| {
        configure_review_state_for_app(
            app,
            &review_config,
            &review_args,
            workspace.clone(),
            &InputMode::Remote {
                url: review_url.clone(),
            },
            None,
            None,
            app::review::ReviewModeInit::Load { create: true },
        )
    }));
    Ok(())
}

fn should_load_saved_review_fallback(input_mode: &InputMode) -> bool {
    if matches!(input_mode, InputMode::Remote { .. }) {
        return false;
    }
    !matches!(input_mode, InputMode::JjRevision { rev } if rev == "@")
}

fn review_app_for_target(
    config: &config::Config,
    args: &Args,
    revision: Option<&str>,
    create: bool,
) -> Result<App> {
    review_app_for_target_and_pr(
        config,
        args,
        revision,
        None,
        app::review::ReviewModeInit::Load { create },
    )
}

fn review_app_for_target_and_pr(
    config: &config::Config,
    args: &Args,
    revision: Option<&str>,
    pr: Option<&ProviderPr>,
    init: app::review::ReviewModeInit,
) -> Result<App> {
    let input_mode = review_input_mode(revision, args)?;
    let built = build_diff_from_input_mode(&input_mode, config, args)?
        .ok_or_else(|| anyhow!("No changes found."))?;
    let mut app = App::new(
        built.multi_diff,
        ViewMode::UnifiedPane,
        config.playback.speed,
        false,
        built.branch,
    );
    app.remote_validation = built.remote_validation;
    configure_review_state_for_app(
        &mut app,
        config,
        args,
        built.workspace_root,
        &input_mode,
        revision,
        pr,
        init,
    )?;
    Ok(app)
}

fn path_json(path: Option<PathBuf>) -> serde_json::Value {
    path.map(|path| serde_json::Value::String(path.to_string_lossy().to_string()))
        .unwrap_or(serde_json::Value::Null)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReviewTargetSummary {
    review_key: String,
    label: String,
    pr: Option<u64>,
}

fn review_target_summary(app: &App) -> ReviewTargetSummary {
    let metadata = app.review_target_metadata();
    let pr = metadata.and_then(|target| target.pr_number);
    let label = match (metadata, pr) {
        (Some(target), Some(number)) => {
            let noun = target
                .pr_provider
                .as_deref()
                .and_then(ReviewProviderKind::from_id)
                .unwrap_or(ReviewProviderKind::GitHub)
                .short_review_noun();
            target
                .branch
                .as_deref()
                .or(target.git_head_ref.as_deref())
                .map(|branch| format!("{noun} #{number} ({branch})"))
                .unwrap_or_else(|| format!("{noun} #{number}"))
        }
        (Some(target), None) if target.label == "@" => "working tree".to_string(),
        (Some(target), None) if target.label == "staged" => "staged changes".to_string(),
        (Some(target), None) => target.label.clone(),
        (None, None) => "current target".to_string(),
        (None, Some(_)) => unreachable!(),
    };
    ReviewTargetSummary {
        review_key: app.review_storage_key().to_string(),
        label,
        pr,
    }
}

fn review_json_with_target(app: &App, mut value: serde_json::Value) -> serde_json::Value {
    let target = review_target_summary(app);
    if let Some(object) = value.as_object_mut() {
        object.insert("reviewKey".to_string(), target.review_key.into());
        object.insert("target".to_string(), target.label.clone().into());
        object.insert("label".to_string(), target.label.into());
        object.insert("pr".to_string(), target.pr.into());
    }
    value
}

fn print_review_target_header(app: &App) {
    let color = review_cli_color_enabled();
    let label = review_target_summary(app).label;
    println!("Reviewing: {}", review_cli_paint(color, "36", &label));
}

fn review_gc_kib(bytes: u64) -> String {
    format!("{:.1} KiB", bytes as f64 / 1024.0)
}

fn print_review_gc(app: &App, result: &app::review::ReviewGcResult, json: bool) -> Result<()> {
    if json {
        let mut value = serde_json::to_value(result)?;
        if let Some(object) = value.as_object_mut() {
            object.insert("count".to_string(), result.reaped.len().into());
            object.insert(
                "reapedIds".to_string(),
                result
                    .reaped
                    .iter()
                    .map(|entry| entry.id)
                    .collect::<Vec<_>>()
                    .into(),
            );
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&review_json_with_target(app, value))?
        );
        return Ok(());
    }

    print_review_target_header(app);
    if result.reaped.is_empty() {
        println!("Nothing to reap.");
    } else if result.dry_run {
        println!(
            "Would reap {} tombstone(s), estimated ~{}.",
            result.reaped.len(),
            review_gc_kib(result.estimated_bytes)
        );
    } else {
        println!(
            "Reaped {} tombstone(s), reclaimed ~{} (DB {} -> {}).",
            result.reaped.len(),
            review_gc_kib(result.bytes_before.saturating_sub(result.bytes_after)),
            review_gc_kib(result.bytes_before),
            review_gc_kib(result.bytes_after)
        );
    }
    if result.held_pending_sync > 0 || result.held_within_grace > 0 {
        println!(
            "{} tombstone(s) held: pending sync ({}) / within grace ({}).",
            result.held_pending_sync + result.held_within_grace,
            result.held_pending_sync,
            result.held_within_grace
        );
    }
    Ok(())
}

fn review_status_json_value(app: &App, filter: &ReviewCommentFilter) -> serde_json::Value {
    let paths = app.review_paths();
    let rows = app.review_status_comment_rows_filtered(filter);
    let comments = rows
        .iter()
        .map(|row| {
            let mut item = serde_json::json!({
                "id": row.id,
                "subject": row.subject,
                "location": row.location,
                "preview": row.preview,
                "createdAt": row.created_at,
                "updatedAt": row.updated_at,
                "resolved": row.resolved,
                "outdated": row.outdated,
                "deleted": row.deleted,
            });
            if filter.since.is_some() {
                item["changeType"] = serde_json::Value::String(
                    if row.deleted {
                        "removed"
                    } else if row.created_at == row.updated_at {
                        "added"
                    } else {
                        "updated"
                    }
                    .to_string(),
                );
            }
            item
        })
        .collect::<Vec<_>>();
    let comment_count = comments.len();
    review_json_with_target(
        app,
        serde_json::json!({
            "workspaceRoot": app.review_workspace_root().unwrap_or_default(),
            "diffFingerprint": app.review_diff_fingerprint(),
            "reviewDir": path_json(paths.review_dir),
            "reviewDb": path_json(paths.db_file),
            "commentCount": comment_count,
            "comments": comments,
        }),
    )
}

fn ensure_review_filter_ids(app: &App, filter: &ReviewCommentFilter) -> Result<()> {
    if let Some(id) = app.missing_review_filter_id(filter) {
        anyhow::bail!("No comment matches id {id}.");
    }
    Ok(())
}

fn print_review_status(app: &App, json: bool, filter: &ReviewCommentFilter) -> Result<()> {
    ensure_review_filter_ids(app, filter)?;
    let rows = app.review_status_comment_rows_filtered(filter);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&review_status_json_value(app, filter))?
        );
        return Ok(());
    }
    let color = review_cli_color_enabled();
    print_review_target_header(app);
    if rows.is_empty() {
        println!("{}", review_cli_paint(color, "32", "No review comments."));
    } else {
        println!("Review comments:");
        for row in rows {
            let id = review_cli_paint(color, "1;38;5;8", &format!("#{}", row.id));
            let subject = review_cli_paint(color, "36", &review_cli_truncate(&row.subject, 34));
            let location = review_cli_paint(color, "2", &row.location);
            let preview = review_cli_truncate(&row.preview, 72);
            println!("{id} {subject} {location}  {preview}");
        }
    }
    if app.review_session_has_changes() {
        println!("{}", review_cli_paint(color, "33", "local changes"));
    }
    Ok(())
}

fn review_cli_color_enabled() -> bool {
    io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").map_or(true, |term| term != "dumb")
}

fn review_cli_paint(enabled: bool, code: &str, text: &str) -> String {
    if enabled {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn review_cli_colored_id(color: bool, value: &str, prefix_len: usize, prefix_code: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let prefix = value.chars().take(prefix_len.max(1)).collect::<String>();
    let rest = value.chars().skip(prefix_len.max(1)).collect::<String>();
    format!(
        "{}{}",
        review_cli_paint(color, prefix_code, &prefix),
        review_cli_paint(color, "1;38;5;8", &rest)
    )
}

fn review_cli_jj_id(color: bool, value: &str, first_code: &str) -> String {
    review_cli_colored_id(color, value, 1, first_code)
}

fn shortest_unique_prefix_len(value: &str, values: &[String]) -> usize {
    (1..=value.len())
        .find(|len| {
            let prefix = &value[..*len];
            values
                .iter()
                .filter(|candidate| candidate.starts_with(prefix))
                .count()
                == 1
        })
        .unwrap_or(value.len())
}

fn review_cli_truncate(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    if max_chars <= 3 {
        return "...".chars().take(max_chars).collect();
    }
    let keep = max_chars.saturating_sub(3);
    format!("{}...", value.chars().take(keep).collect::<String>())
}

fn review_cli_target_value(color: bool, target: &str) -> String {
    let range = target
        .split_once("...")
        .map(|(from, to)| (from, "...", to))
        .or_else(|| target.split_once("..").map(|(from, to)| (from, "..", to)));
    if let Some((from, sep, to)) = range {
        return format!(
            "{}{}{}",
            review_cli_paint(color, "35", from),
            review_cli_paint(color, "2", sep),
            review_cli_paint(color, "35", to)
        );
    }
    review_cli_paint(color, "36", target)
}

fn review_comment_count_label(count: usize) -> String {
    match count {
        0 => "0 comments".to_string(),
        1 => "1 comment".to_string(),
        n => format!("{n} comments"),
    }
}

fn saved_review_fingerprint(
    config: &config::Config,
    args: &Args,
    target: &str,
) -> Result<Option<String>> {
    if target.is_empty() || target.contains("..") {
        return Ok(None);
    }
    let current = review_app_for_target(config, args, None, false)
        .ok()
        .map(|app| app.review_storage_key().to_string());
    let current_metadata = review_target_metadata(None, args);
    let mut matches = review_log_entries_for_scope(config, args)?
        .into_iter()
        .filter(|entry| entry["commentCount"].as_u64().unwrap_or(0) > 0)
        .filter(|entry| {
            review_log_entry_match_ids_for_current(entry, current.as_deref(), &current_metadata)
                .iter()
                .any(|id| id.starts_with(target))
        })
        .filter_map(|entry| entry["diffFingerprint"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    matches.sort();
    matches.dedup();
    match matches.as_slice() {
        [] => Ok(None),
        [fingerprint] => Ok(Some(fingerprint.clone())),
        _ => anyhow::bail!("Saved review id '{target}' is ambiguous"),
    }
}

fn jj_change_id_sets_match(
    saved: &ReviewTargetMetadata,
    target: &ReviewTargetMetadata,
) -> Option<bool> {
    let saved = saved
        .jj_change_ids
        .as_ref()?
        .iter()
        .filter(|value| !value.trim().is_empty())
        .collect::<BTreeSet<_>>();
    let target = target
        .jj_change_ids
        .as_ref()?
        .iter()
        .filter(|value| !value.trim().is_empty())
        .collect::<BTreeSet<_>>();
    (!saved.is_empty() && !target.is_empty()).then_some(saved == target)
}

fn metadata_matches_target(saved: &ReviewTargetMetadata, target: &ReviewTargetMetadata) -> bool {
    if saved.pr_number.is_some()
        && saved.pr_number == target.pr_number
        && saved.pr_provider == target.pr_provider
        && saved
            .pr_repo
            .as_ref()
            .zip(target.pr_repo.as_ref())
            .is_some_and(|(saved, target)| saved.eq_ignore_ascii_case(target))
    {
        return true;
    }
    if saved.vcs != target.vcs {
        return false;
    }
    match saved.vcs.as_str() {
        "git" => match (&saved.git_head_commit, &target.git_head_commit) {
            (Some(saved_head), Some(target_head)) if saved_head == target_head => {
                saved.git_base_commit.is_none()
                    || target.git_base_commit.is_none()
                    || saved.git_base_commit == target.git_base_commit
            }
            _ => false,
        },
        "jj" => jj_change_id_sets_match(saved, target).unwrap_or_else(|| {
            saved
                .jj_change_id
                .as_ref()
                .zip(target.jj_change_id.as_ref())
                .is_some_and(|(saved_id, target_id)| saved_id == target_id)
                || saved
                    .jj_commit_id
                    .as_ref()
                    .zip(target.jj_commit_id.as_ref())
                    .is_some_and(|(saved_id, target_id)| saved_id == target_id)
        }),
        _ => false,
    }
}

fn metadata_in_current_scope(saved: &ReviewTargetMetadata, target: &ReviewTargetMetadata) -> bool {
    if saved.vcs != target.vcs {
        return false;
    }
    match saved.vcs.as_str() {
        "git" => {
            saved
                .branch
                .as_ref()
                .zip(target.branch.as_ref())
                .is_some_and(|(saved_branch, target_branch)| saved_branch == target_branch)
                || saved
                    .git_head_ref
                    .as_ref()
                    .zip(target.git_head_ref.as_ref())
                    .is_some_and(|(saved_ref, target_ref)| saved_ref == target_ref)
                || saved
                    .git_head_commit
                    .as_ref()
                    .zip(target.git_head_commit.as_ref())
                    .is_some_and(|(saved_commit, target_commit)| saved_commit == target_commit)
        }
        "jj" => jj_change_id_sets_match(saved, target).unwrap_or_else(|| {
            saved
                .jj_change_id
                .as_ref()
                .zip(target.jj_change_id.as_ref())
                .is_some_and(|(saved_id, target_id)| saved_id == target_id)
                || saved
                    .jj_commit_id
                    .as_ref()
                    .zip(target.jj_commit_id.as_ref())
                    .is_some_and(|(saved_id, target_id)| saved_id == target_id)
        }),
        _ => false,
    }
}

fn review_log_entries_for_scope(
    config: &config::Config,
    args: &Args,
) -> Result<Vec<serde_json::Value>> {
    let target = review_target_metadata(None, args);
    let current_mode = review_input_mode(None, args).ok();
    let current = review_app_for_target(config, args, None, false)
        .ok()
        .map(|app| app.review_storage_key().to_string());
    let current_diff_only = matches!(
        current_mode,
        Some(
            InputMode::GitUncommitted
                | InputMode::GitStaged
                | InputMode::GitFile { .. }
                | InputMode::JjFile { .. },
        )
    );
    let jj_stack_change_ids = match current_mode.as_ref() {
        Some(InputMode::JjRevision { rev }) if rev.contains("..") => {
            jj_revset_change_ids(rev).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let entries = review_log_entries(config, args)?
        .into_iter()
        .filter(|entry| {
            review_log_entry_metadata(entry).is_some_and(|metadata| metadata.vcs == "remote")
                || current.as_deref() == entry["diffFingerprint"].as_str()
                || (!current_diff_only
                    && review_log_entry_metadata(entry)
                        .as_ref()
                        .is_some_and(|metadata| {
                            metadata_in_current_scope(metadata, &target)
                                || metadata
                                    .jj_change_id
                                    .as_ref()
                                    .is_some_and(|id| jj_stack_change_ids.contains(id))
                        }))
        })
        .collect();
    Ok(dedupe_review_log_entries(
        entries,
        current.as_deref(),
        &target,
    ))
}

fn jj_revset_change_ids(revset: &str) -> Result<Vec<String>> {
    let root = current_review_workspace()?;
    if !is_jj_repo(&root) {
        return Ok(Vec::new());
    }
    let revset = normalize_jj_revision(revset);
    let output = run_jj(
        &root,
        &[
            "log",
            "--no-graph",
            "-r",
            &revset,
            "-T",
            "change_id.shortest(8) ++ \"\\n\"",
        ],
    )?;
    Ok(output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn saved_review_fingerprints_for_jj_revset(
    config: &config::Config,
    args: &Args,
    revset: &str,
) -> Result<Vec<String>> {
    let change_ids = jj_revset_change_ids(revset)?;
    if change_ids.len() <= 1 {
        return Ok(Vec::new());
    }
    let order = change_ids
        .iter()
        .enumerate()
        .map(|(index, id)| (id.clone(), index))
        .collect::<BTreeMap<_, _>>();
    let mut latest = BTreeMap::<String, (u64, String)>::new();
    for entry in review_log_entries(config, args)? {
        if entry["commentCount"].as_u64().unwrap_or(0) == 0 {
            continue;
        }
        let Some(metadata) = review_log_entry_metadata(&entry) else {
            continue;
        };
        if metadata.vcs != "jj" {
            continue;
        }
        let Some(change_id) = metadata.jj_change_id else {
            continue;
        };
        if !order.contains_key(&change_id) {
            continue;
        }
        let Some(fingerprint) = entry["diffFingerprint"].as_str() else {
            continue;
        };
        let updated = entry["updatedAt"].as_u64().unwrap_or(0);
        let replace = latest
            .get(&change_id)
            .is_none_or(|(seen_updated, _)| updated > *seen_updated);
        if replace {
            latest.insert(change_id, (updated, fingerprint.to_string()));
        }
    }
    let mut rows = latest
        .into_iter()
        .filter_map(|(change_id, (_updated, fingerprint))| {
            order.get(&change_id).map(|index| (*index, fingerprint))
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|(index, _)| *index);
    Ok(rows
        .into_iter()
        .map(|(_, fingerprint)| fingerprint)
        .collect())
}

fn saved_review_fingerprint_for_app_target(
    config: &config::Config,
    args: &Args,
    input_mode: &InputMode,
    revision: Option<&str>,
    target_metadata: &ReviewTargetMetadata,
) -> Result<Option<String>> {
    Ok(review_log_entries(config, args)?
        .into_iter()
        .filter(|entry| entry["commentCount"].as_u64().unwrap_or(0) > 0)
        .filter(|entry| {
            review_log_entry_metadata(entry)
                .as_ref()
                .is_some_and(|metadata| {
                    if revision.is_some() {
                        metadata_matches_target(metadata, target_metadata)
                    } else if matches!(
                        input_mode,
                        InputMode::GitUncommitted
                            | InputMode::GitStaged
                            | InputMode::GitFile { .. }
                            | InputMode::JjFile { .. }
                    ) {
                        false
                    } else {
                        metadata_in_current_scope(metadata, target_metadata)
                    }
                })
        })
        .filter_map(|entry| entry["diffFingerprint"].as_str().map(str::to_string))
        .next())
}

fn saved_review_fingerprint_for_target(
    config: &config::Config,
    args: &Args,
    target: &str,
) -> Result<Option<String>> {
    let target_metadata = review_target_metadata(Some(target), args);
    Ok(review_log_entries(config, args)?
        .into_iter()
        .filter(|entry| entry["commentCount"].as_u64().unwrap_or(0) > 0)
        .filter(|entry| {
            review_log_entry_metadata(entry)
                .as_ref()
                .is_some_and(|metadata| metadata_matches_target(metadata, &target_metadata))
        })
        .filter_map(|entry| entry["diffFingerprint"].as_str().map(str::to_string))
        .next())
}

fn load_jj_revset_snapshots_for_read(
    app: &mut App,
    config: &config::Config,
    args: &Args,
    target: Option<&str>,
) -> Result<()> {
    if app.review_has_stored_comments() {
        return Ok(());
    }
    let Some(target) = target.filter(|target| target.contains("..")) else {
        return Ok(());
    };
    let fingerprints = saved_review_fingerprints_for_jj_revset(config, args, target)?;
    if fingerprints.len() > 1 {
        app.load_review_snapshots_into_current_target(&fingerprints);
    }
    Ok(())
}

fn saved_pr_revision(metadata: &ReviewTargetMetadata) -> Option<String> {
    let base = metadata
        .git_base_commit
        .as_ref()
        .or(metadata.git_base_ref.as_ref())?;
    let head = metadata
        .git_head_commit
        .as_ref()
        .or(metadata.git_head_ref.as_ref())
        .or(metadata.branch.as_ref())?;
    let separator = if metadata.vcs == "jj" { ".." } else { "..." };
    Some(format!("{base}{separator}{head}"))
}

fn saved_pr_matches_current_head(
    saved: &ReviewTargetMetadata,
    current: &ReviewTargetMetadata,
) -> bool {
    saved.git_head_commit.as_ref().is_some_and(|saved_head| {
        current.git_head_commit.as_ref() == Some(saved_head)
            || current.git_base_commit.as_ref() == Some(saved_head)
    }) || current.jj_change_id.as_ref().is_some_and(|current_id| {
        saved.jj_change_id.as_ref() == Some(current_id)
            || saved
                .jj_change_ids
                .as_ref()
                .is_some_and(|ids| ids.contains(current_id))
    })
}

fn local_pr_review_metadata(
    entries: &[serde_json::Value],
    current: &ReviewTargetMetadata,
) -> Result<Option<ReviewTargetMetadata>> {
    let candidates = entries
        .iter()
        .filter_map(review_log_entry_metadata)
        .filter(|metadata| {
            metadata.pr_provider.is_some()
                && metadata.pr_repo.is_some()
                && metadata.pr_number.is_some()
                && saved_pr_revision(metadata).is_some()
        })
        .collect::<Vec<_>>();
    let scoped = candidates
        .iter()
        .filter(|metadata| metadata_in_current_scope(metadata, current))
        .cloned()
        .collect::<Vec<_>>();
    let matches = if scoped.is_empty() {
        candidates
            .into_iter()
            .filter(|metadata| saved_pr_matches_current_head(metadata, current))
            .collect::<Vec<_>>()
    } else {
        scoped
    };
    let identities = matches
        .iter()
        .filter_map(|metadata| {
            Some((
                metadata.pr_provider.clone()?,
                metadata.pr_repo.clone()?,
                metadata.pr_number?,
            ))
        })
        .collect::<BTreeSet<_>>();
    if identities.len() > 1 {
        anyhow::bail!("Several saved pull requests match this checkout. Pass a PR number.");
    }
    Ok(matches.into_iter().next())
}

fn canonical_review_target(cwd: &Path, target: &str) -> String {
    let target = target.trim();
    if !is_jj_repo(cwd) {
        return target.to_string();
    }
    let target = normalize_jj_revision(target);
    if target != "@" && !target.contains("..") && jj_bookmark_exists_in(cwd, &target) {
        jj_bookmark_revset(&target)
    } else {
        target
    }
}

fn resolve_review_target(
    config: &config::Config,
    args: &Args,
    explicit: Option<&str>,
) -> Result<Option<String>> {
    if let Some(target) = explicit {
        let cwd = std::env::current_dir().unwrap_or_default();
        return Ok(Some(canonical_review_target(&cwd, target)));
    }
    if args.worktree || args.staged || args.range.is_some() {
        return Ok(None);
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    if is_jj_repo(&cwd) || !oyo_core::git::is_git_repo(&cwd) {
        return Ok(None);
    }
    let root = oyo_core::git::get_repo_root(&cwd)?;
    let current = review_target_metadata(None, args);
    let Some(metadata) = local_pr_review_metadata(&review_log_entries(config, args)?, &current)?
    else {
        return Ok(None);
    };
    let Some(target) = saved_pr_revision(&metadata) else {
        return Ok(None);
    };
    let valid = parse_range(&target).is_ok_and(|(base, head)| {
        git_commit(&root, &base).is_some() && git_commit(&root, &head).is_some()
    });
    if valid {
        Ok(Some(target))
    } else {
        eprintln!(
            "Notice: the saved PR review for this checkout is unavailable; using the working tree."
        );
        Ok(None)
    }
}

fn combine_review_targets(targets: &[Option<&str>]) -> Result<Option<String>> {
    let targets = targets
        .iter()
        .flatten()
        .map(|target| target.trim())
        .collect::<Vec<_>>();
    if targets.iter().any(|target| target.is_empty()) {
        anyhow::bail!("Review target cannot be empty");
    }
    match targets.as_slice() {
        [] => Ok(None),
        [target] => Ok(Some((*target).to_string())),
        _ => anyhow::bail!("Pass the review target once, using -t/--target or a positional target"),
    }
}

/// Prints to stderr, so that JSON on stdout keeps its shape.
fn print_review_notices(app: &mut App) {
    for notice in app.take_review_notices() {
        eprintln!("Warning: {notice}");
    }
}

fn review_app_for_comment_target(
    config: &config::Config,
    args: &Args,
    target: Option<&str>,
) -> Result<App> {
    let mut app = find_review_app_for_comment_target(config, args, target)?;
    print_review_notices(&mut app);
    Ok(app)
}

fn find_review_app_for_comment_target(
    config: &config::Config,
    args: &Args,
    target: Option<&str>,
) -> Result<App> {
    let Some(target) = target else {
        return review_app_for_target(config, args, None, false);
    };
    if target.starts_with("https://") {
        return review_app_for_target(config, args, Some(target), false);
    }
    if let Some(fingerprint) = saved_review_fingerprint(config, args, target)? {
        let remote = review_log_entries_for_scope(config, args)?
            .into_iter()
            .find(|entry| {
                entry["diffFingerprint"].as_str() == Some(&fingerprint)
                    && entry["target"]["vcs"].as_str() == Some("remote")
            });
        if let Some(entry) = remote {
            let url = entry["target"]["label"]
                .as_str()
                .ok_or_else(|| anyhow!("Saved remote review has no target URL"))?;
            let mut app = review_app_for_target(config, args, Some(url), false)?;
            if !app.load_review_by_fingerprint(&fingerprint) {
                anyhow::bail!("Could not load saved remote review {target}");
            }
            return Ok(app);
        }
    }
    let mut app = review_app_for_target(config, args, None, false)?;
    if target == "@" {
        return review_app_for_target(config, args, Some("@"), false);
    }
    if is_jj_repo(&std::env::current_dir().unwrap_or_default())
        && !target.contains("..")
        && jj_bookmark_exists(target)
    {
        return review_app_for_target(config, args, Some(target), false);
    }
    if target.contains("..") {
        let mut app = review_app_for_target(config, args, Some(target), false)?;
        load_jj_revset_snapshots_for_read(&mut app, config, args, Some(target))?;
        return Ok(app);
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    if oyo_core::git::is_git_repo(&cwd) && git_ref_input_mode(&cwd, target).is_some() {
        return review_app_for_target(config, args, Some(target), false);
    }
    if let Some(fingerprint) = saved_review_fingerprint(config, args, target)? {
        if app.load_review_by_fingerprint(&fingerprint) {
            return Ok(app);
        }
    }
    if let Some(fingerprint) = saved_review_fingerprint_for_target(config, args, target)? {
        if app.load_review_by_fingerprint(&fingerprint) {
            return Ok(app);
        }
    }
    review_app_for_target(config, args, Some(target), false)
}

/// Unlike comment commands, status reads the target as a revision before it looks for a saved
/// review, so a jj change ID shows the review of that single change.
fn review_app_for_status_target(
    config: &config::Config,
    args: &Args,
    target: Option<&str>,
) -> Result<App> {
    let mut app = match review_app_for_target(config, args, target, false) {
        Ok(mut app) => {
            load_jj_revset_snapshots_for_read(&mut app, config, args, target)?;
            app
        }
        Err(_) if target.is_some_and(|target| !target.starts_with("https://")) => {
            find_review_app_for_comment_target(config, args, target)?
        }
        Err(error) => return Err(error),
    };
    print_review_notices(&mut app);
    Ok(app)
}

fn review_comments_json_value(
    app: &App,
    filter: &ReviewCommentFilter,
) -> Result<serde_json::Value> {
    let value = serde_json::from_str(&app.review_comments_json_filtered(filter))?;
    Ok(review_json_with_target(app, value))
}

fn print_review_comments(app: &App, json: bool, filter: &ReviewCommentFilter) -> Result<()> {
    ensure_review_filter_ids(app, filter)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&review_comments_json_value(app, filter)?)?
        );
        return Ok(());
    }
    let color = review_cli_color_enabled();
    print_review_target_header(app);
    let markdown = app.review_markdown_filtered_colored(filter, color);
    if markdown.trim().is_empty() {
        println!("{}", review_cli_paint(color, "32", "No review comments."));
    } else {
        println!("{markdown}");
    }
    Ok(())
}

fn write_export_output(output: Option<&Path>, data: &str) -> Result<()> {
    if let Some(path) = output {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, data)?;
    } else if data.ends_with('\n') {
        print!("{data}");
    } else {
        println!("{data}");
    }
    Ok(())
}

fn export_review(app: &App, format: ReviewExportFormat, output: Option<&Path>) -> Result<()> {
    let data = match format {
        ReviewExportFormat::Json => serde_json::to_string_pretty(&review_json_with_target(
            app,
            serde_json::from_str(&app.review_comments_json())?,
        ))?,
        ReviewExportFormat::Markdown => app.review_markdown(),
    };
    write_export_output(output, &data)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewProviderKind {
    GitHub,
    GitLab,
    Forgejo,
}

impl ReviewProviderKind {
    fn id(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::GitLab => "gitlab",
            Self::Forgejo => "forgejo",
        }
    }

    pub(crate) fn from_id(id: &str) -> Option<Self> {
        match id {
            "github" => Some(Self::GitHub),
            "gitlab" => Some(Self::GitLab),
            "forgejo" => Some(Self::Forgejo),
            _ => None,
        }
    }

    pub(crate) fn short_review_noun(self) -> &'static str {
        match self {
            Self::GitLab => "MR",
            Self::GitHub | Self::Forgejo => "PR",
        }
    }

    pub(crate) fn long_review_noun_title(self) -> &'static str {
        match self {
            Self::GitLab => "Merge request",
            Self::GitHub | Self::Forgejo => "Pull request",
        }
    }

    pub(crate) fn long_review_noun(self) -> &'static str {
        match self {
            Self::GitLab => "merge request",
            Self::GitHub | Self::Forgejo => "pull request",
        }
    }
}

#[derive(Debug, Clone)]
struct ReviewRemote {
    name: String,
    provider: ReviewProviderKind,
    host: String,
    repo: String,
}

#[derive(Debug, Clone)]
struct ProviderPr {
    provider: ReviewProviderKind,
    remote: String,
    host: String,
    repo: String,
    number: u64,
    title: String,
    url: String,
    base_branch: String,
    head_branch: String,
    base_commit: String,
    start_commit: Option<String>,
    head_commit: String,
}

#[derive(Debug, Clone)]
struct ProviderUser {
    login: String,
    avatar_url: Option<String>,
}

fn review_pull_request_target(pr: &ProviderPr) -> ReviewPullRequestTarget {
    ReviewPullRequestTarget {
        provider: pr.provider.id().to_string(),
        remote: pr.remote.clone(),
        repo: pr.repo.clone(),
        number: pr.number,
        title: pr.title.clone(),
    }
}

fn review_pr_target_metadata(
    pr: &ProviderPr,
    local: Option<&ReviewTargetMetadata>,
) -> ReviewTargetMetadata {
    let mut metadata = local.cloned().unwrap_or_else(|| {
        basic_review_target_metadata(format!("{}#{}", pr.provider.id(), pr.number), "git")
    });
    if metadata.vcs != "remote" {
        metadata.label = format!("{}#{}", pr.provider.id(), pr.number);
    }
    if metadata.git_base_ref.is_none() {
        metadata.git_base_ref = Some(pr.base_branch.clone());
    }
    if metadata.git_head_ref.is_none() {
        metadata.git_head_ref = Some(pr.head_branch.clone());
    }
    if metadata.git_head_commit.is_none() {
        metadata.git_base_commit = Some(pr.base_commit.clone());
        metadata.git_head_commit = Some(pr.head_commit.clone());
    } else if metadata.git_base_commit.is_none() {
        metadata.git_base_commit = Some(pr.base_commit.clone());
    }
    if metadata.vcs == "git" {
        metadata.branch = current_review_workspace()
            .ok()
            .and_then(|root| {
                let branch = oyo_core::git::get_current_branch(&root).ok()?;
                (git_commit(&root, &branch).as_deref() == Some(pr.head_commit.as_str()))
                    .then_some(branch)
            })
            .or(metadata.branch)
            .or_else(|| Some(pr.head_branch.clone()));
    }
    metadata.pr_provider = Some(pr.provider.id().to_string());
    metadata.pr_repo = Some(pr.repo.clone());
    metadata.pr_number = Some(pr.number);
    metadata
}

fn set_review_pr_target_metadata(app: &mut App, pr: &ProviderPr) {
    let metadata = review_pr_target_metadata(pr, app.review_target_metadata());
    app.set_review_target_metadata(Some(metadata));
}

#[derive(Debug, Clone, Deserialize)]
struct GhUser {
    login: String,
    #[serde(default)]
    avatar_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GhRepo {
    full_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    number: u64,
    title: String,
    url: String,
    base_ref_name: String,
    head_ref_name: String,
    base_ref_oid: String,
    head_ref_oid: String,
}

#[derive(Debug, Clone, Deserialize)]
struct GhCommentUser {
    login: String,
    #[serde(default)]
    avatar_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhComment {
    #[serde(default)]
    commit_id: Option<String>,
    #[serde(default)]
    original_commit_id: Option<String>,
    id: u64,
    body: String,
    path: String,
    #[serde(default)]
    line: Option<usize>,
    #[serde(default)]
    original_line: Option<usize>,
    #[serde(default)]
    side: Option<String>,
    #[serde(default)]
    in_reply_to_id: Option<u64>,
    user: GhCommentUser,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, Clone)]
struct GhProviderComment {
    comment: GhComment,
    thread_id: Option<String>,
    thread_resolved: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GhReviewThreadState {
    thread_id: String,
    resolved: bool,
}

#[derive(Debug, Deserialize)]
struct GhReviewThreadsResponse {
    data: GhReviewThreadsData,
}

#[derive(Debug, Deserialize)]
struct GhReviewThreadsData {
    repository: GhReviewThreadsRepository,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhReviewThreadsRepository {
    pull_request: GhReviewThreadsPullRequest,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhReviewThreadsPullRequest {
    review_threads: GhReviewThreadConnection,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhReviewThreadConnection {
    #[serde(default)]
    nodes: Vec<GhReviewThread>,
    page_info: GhPageInfo,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhReviewThread {
    id: String,
    is_resolved: bool,
    comments: GhReviewThreadComments,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhReviewThreadComments {
    #[serde(default)]
    nodes: Vec<GhReviewThreadComment>,
    page_info: GhPageInfo,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhReviewThreadComment {
    full_database_id: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhIssueComment {
    id: u64,
    body: String,
    user: GhCommentUser,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, Clone, Deserialize)]
struct GhReview {
    id: u64,
    body: Option<String>,
    state: String,
    user: Option<GhCommentUser>,
    submitted_at: Option<String>,
}

fn run_output(mut command: ProcessCommand) -> Result<String> {
    let output = command.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let message = if stderr.is_empty() {
            format!("command exited with status {}", output.status)
        } else {
            stderr
        };
        anyhow::bail!(message);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_output(root: &Path, args: &[&str]) -> Result<String> {
    let mut command = ProcessCommand::new("git");
    command.arg("-C").arg(root).args(args);
    run_output(command)
}

fn git_remotes(root: &Path) -> Vec<String> {
    git_output(root, &["remote"])
        .map(|out| out.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn parse_jj_git_remotes(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((parts.next()?.to_string(), parts.next()?.to_string()))
        })
        .collect()
}

fn jj_git_remotes(root: &Path) -> Vec<(String, String)> {
    if !is_jj_repo(root) {
        return Vec::new();
    }
    let mut command = ProcessCommand::new("jj");
    command
        .arg("-R")
        .arg(root)
        .arg("--no-pager")
        .arg("--color")
        .arg("never")
        .arg("git")
        .arg("remote")
        .arg("list");
    run_output(command)
        .map(|output| parse_jj_git_remotes(&output))
        .unwrap_or_default()
}

fn review_remotes(root: &Path) -> Vec<String> {
    let remotes = git_remotes(root);
    if remotes.is_empty() {
        jj_git_remotes(root)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    } else {
        remotes
    }
}

fn review_remote_url(root: &Path, name: &str) -> Result<String> {
    git_output(root, &["remote", "get-url", name]).or_else(|git_error| {
        jj_git_remotes(root)
            .into_iter()
            .find_map(|(remote, url)| (remote == name).then_some(url))
            .ok_or(git_error)
    })
}

fn default_review_remote(root: &Path) -> Result<String> {
    if let Ok(upstream) = git_output(
        root,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    ) {
        if let Some((remote, _)) = upstream.split_once('/') {
            if !remote.is_empty() {
                return Ok(remote.to_string());
            }
        }
    }
    let remotes = review_remotes(root);
    if remotes.iter().any(|remote| remote == "origin") {
        return Ok("origin".to_string());
    }
    remotes
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("No Git remote found."))
}

fn parse_remote_url(url: &str) -> Option<(String, String)> {
    let (authority, rest) = if let Some(rest) = url.strip_prefix("git@") {
        rest.split_once(':')?
    } else if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "ssh" | "https" | "http") {
            return None;
        }
        rest.split_once('/')?
    } else {
        return None;
    };
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = strip_numeric_port(authority);
    if host.is_empty() {
        return None;
    }
    let repo = rest.trim_end_matches(".git").trim_matches('/');
    let mut parts = repo.split('/');
    parts.next()?;
    parts.next()?;
    Some((host.to_string(), repo.to_string()))
}

fn strip_numeric_port(authority: &str) -> &str {
    let Some((host, port)) = authority.rsplit_once(':') else {
        return authority;
    };
    if !host.is_empty() && !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) {
        host
    } else {
        authority
    }
}

fn review_remote(root: &Path, remote: Option<&str>) -> Result<ReviewRemote> {
    let name = match remote {
        Some(remote) => remote.to_string(),
        None => default_review_remote(root)?,
    };
    let url = review_remote_url(root, &name)?;
    let Some((host, repo)) = parse_remote_url(&url) else {
        anyhow::bail!("Unsupported review remote URL: {url}");
    };
    let provider = review_provider_for_host(&host)
        .ok_or_else(|| anyhow!("Unsupported or unauthenticated review provider: {host}"))?;
    Ok(ReviewRemote {
        name,
        provider,
        host,
        repo,
    })
}

fn review_provider_for_host(host: &str) -> Option<ReviewProviderKind> {
    match host {
        "github.com" => Some(ReviewProviderKind::GitHub),
        "gitlab.com" => Some(ReviewProviderKind::GitLab),
        "codeberg.org" => Some(ReviewProviderKind::Forgejo),
        _ => {
            let forgejo_configured = forgejo::has_forgejo_token(host);
            let gitlab_configured = !forgejo_configured && glab_host_configured(host);
            review_provider_for_configured_host(host, forgejo_configured, gitlab_configured)
        }
    }
}

fn review_provider_for_configured_host(
    host: &str,
    forgejo_configured: bool,
    gitlab_configured: bool,
) -> Option<ReviewProviderKind> {
    match host {
        "github.com" => Some(ReviewProviderKind::GitHub),
        "gitlab.com" => Some(ReviewProviderKind::GitLab),
        "codeberg.org" => Some(ReviewProviderKind::Forgejo),
        _ if forgejo_configured => Some(ReviewProviderKind::Forgejo),
        _ if gitlab_configured => Some(ReviewProviderKind::GitLab),
        _ => None,
    }
}

fn glab_host_configured(host: &str) -> bool {
    let mut command = ProcessCommand::new("glab");
    command
        .arg("auth")
        .arg("status")
        .arg("--hostname")
        .arg(host)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command.status().is_ok_and(|status| status.success())
}

fn parse_sync_args(root: &Path, items: &[String]) -> Result<(Option<String>, String)> {
    let remotes = review_remotes(root);
    match items {
        [] => Ok((None, default_review_remote(root)?)),
        [one] if remotes.iter().any(|remote| remote == one) => Ok((None, one.clone())),
        [one] => Ok((Some(one.clone()), default_review_remote(root)?)),
        [target, remote] => Ok((Some(target.clone()), remote.clone())),
        _ => anyhow::bail!("Usage: oy review push [target] [remote]"),
    }
}

fn gh_json<T: for<'de> Deserialize<'de>>(host: &str, args: &[&str]) -> Result<T> {
    let mut command = ProcessCommand::new("gh");
    command.args(args).env("GH_HOST", host);
    if args.first() == Some(&"api") {
        command.args(["--hostname", host]);
    }
    let data = remote::run_command(command, None)?;
    if args.contains(&"--paginate") {
        let mut values = Vec::new();
        for page in serde_json::Deserializer::from_str(&data).into_iter::<Vec<serde_json::Value>>()
        {
            values.extend(page?);
        }
        return serde_json::from_value(serde_json::Value::Array(values))
            .map_err(|error| anyhow!(error));
    }
    let value: serde_json::Value = serde_json::from_str(&data)?;
    if value.get("errors").is_some_and(|errors| !errors.is_null()) {
        anyhow::bail!("GitHub GraphQL request failed: {}", value["errors"]);
    }
    serde_json::from_value(value).map_err(|error| anyhow!(error))
}

fn gh_whoami(host: &str) -> Result<ProviderUser> {
    let user: GhUser = gh_json(host, &["api", "user"])?;
    if let Some(url) = user.avatar_url.as_deref() {
        let _ = crate::avatars::cache_avatar_url(url);
    }
    Ok(ProviderUser {
        login: user.login,
        avatar_url: user.avatar_url,
    })
}

fn github_canonical_repo_with(
    repo: &str,
    fetch: impl FnOnce(&str) -> Result<GhRepo>,
) -> Result<String> {
    let endpoint = format!("repos/{repo}");
    let canonical = fetch(&endpoint)?.full_name;
    if canonical.trim().is_empty() {
        anyhow::bail!("GitHub returned an empty canonical repository name for {repo}");
    }
    Ok(canonical)
}

fn github_canonical_repo(host: &str, repo: &str) -> Result<String> {
    github_canonical_repo_with(repo, |endpoint| gh_json(host, &["api", endpoint]))
        .with_context(|| format!("Could not resolve canonical GitHub repository for {repo}"))
}

fn gh_pr_with(
    remote: &ReviewRemote,
    target: Option<&str>,
    canonical_repo: impl FnOnce(&str) -> Result<String>,
    fetch_pr: impl FnOnce(&[&str]) -> Result<GhPr>,
) -> Result<ProviderPr> {
    let canonical_repo = canonical_repo(&remote.repo)?;
    let qualified_repo = format!("{}/{}", remote.host, canonical_repo);
    let mut args = vec![
        "pr",
        "view",
        "--repo",
        &qualified_repo,
        "--json",
        "number,title,url,baseRefName,headRefName,baseRefOid,headRefOid",
    ];
    if let Some(target) = target {
        args.insert(2, target);
    }
    let pr = fetch_pr(&args).with_context(|| {
        format!(
            "No pull request found for {} in {}.",
            target.unwrap_or("the current branch"),
            canonical_repo
        )
    })?;
    Ok(ProviderPr {
        provider: remote.provider,
        remote: remote.name.clone(),
        host: remote.host.clone(),
        repo: canonical_repo,
        number: pr.number,
        title: pr.title,
        url: pr.url,
        base_branch: pr.base_ref_name,
        head_branch: pr.head_ref_name,
        base_commit: pr.base_ref_oid,
        start_commit: None,
        head_commit: pr.head_ref_oid,
    })
}

fn gh_pr(remote: &ReviewRemote, target: Option<&str>) -> Result<ProviderPr> {
    gh_pr_with(
        remote,
        target,
        |repo| github_canonical_repo(&remote.host, repo),
        |args| gh_json(&remote.host, args),
    )
}

fn gh_comments(pr: &ProviderPr) -> Result<Vec<GhComment>> {
    let endpoint = format!("repos/{}/pulls/{}/comments", pr.repo, pr.number);
    gh_json(&pr.host, &["api", &endpoint, "--paginate"])
}

fn insert_review_thread_states(
    states: &mut BTreeMap<u64, GhReviewThreadState>,
    threads: Vec<GhReviewThread>,
) {
    for thread in threads {
        for comment in thread.comments.nodes {
            let comment_id = comment.full_database_id.as_ref().and_then(|id| {
                id.as_u64()
                    .or_else(|| id.as_str().and_then(|id| id.parse().ok()))
            });
            if let Some(comment_id) = comment_id {
                states.insert(
                    comment_id,
                    GhReviewThreadState {
                        thread_id: thread.id.clone(),
                        resolved: thread.is_resolved,
                    },
                );
            }
        }
    }
}

fn gh_review_thread_states(pr: &ProviderPr) -> Result<BTreeMap<u64, GhReviewThreadState>> {
    const QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!, $endCursor: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $endCursor) {
        nodes {
          id
          isResolved
          comments(first: 100) { nodes { fullDatabaseId } pageInfo { hasNextPage endCursor } }
        }
        pageInfo { hasNextPage endCursor }
      }
    }
  }
}
"#;
    let (owner, name) = pr
        .repo
        .split_once('/')
        .ok_or_else(|| anyhow!("GitHub repository must use owner/name format."))?;
    let query = format!("query={QUERY}");
    let owner = format!("owner={owner}");
    let name = format!("name={name}");
    let number = format!("number={}", pr.number);
    let mut end_cursor = None;
    let mut states = BTreeMap::new();
    let mut seen_cursors = BTreeSet::new();
    loop {
        if seen_cursors.len() >= 100 {
            anyhow::bail!("GitHub review thread pagination limit reached");
        }
        let mut args = vec![
            "api",
            "graphql",
            "-f",
            query.as_str(),
            "-f",
            owner.as_str(),
            "-f",
            name.as_str(),
            "-F",
            number.as_str(),
        ];
        let cursor_arg = end_cursor
            .as_ref()
            .map(|cursor| format!("endCursor={cursor}"));
        if let Some(cursor) = cursor_arg.as_deref() {
            args.extend(["-f", cursor]);
        }
        let response: GhReviewThreadsResponse = gh_json(&pr.host, &args)?;
        let mut threads = response.data.repository.pull_request.review_threads;
        for thread in &mut threads.nodes {
            let mut cursors = BTreeSet::new();
            while thread.comments.page_info.has_next_page {
                let cursor = thread
                    .comments
                    .page_info
                    .end_cursor
                    .as_ref()
                    .ok_or_else(|| {
                        anyhow!("GitHub nested comment pagination returned no cursor")
                    })?;
                if cursors.len() >= 100 || !cursors.insert(cursor.clone()) {
                    anyhow::bail!("GitHub nested comment pagination did not complete");
                }
                let query = "query=query($id: ID!, $cursor: String!) { node(id: $id) { ... on PullRequestReviewThread { comments(first: 100, after: $cursor) { nodes { fullDatabaseId } pageInfo { hasNextPage endCursor } } } } }";
                let value: serde_json::Value = gh_json(
                    &pr.host,
                    &[
                        "api",
                        "graphql",
                        "-f",
                        query,
                        "-f",
                        &format!("id={}", thread.id),
                        "-f",
                        &format!("cursor={cursor}"),
                    ],
                )?;
                let next: GhReviewThreadComments =
                    serde_json::from_value(value["data"]["node"]["comments"].clone())?;
                thread.comments.nodes.extend(next.nodes);
                thread.comments.page_info = next.page_info;
            }
        }
        insert_review_thread_states(&mut states, threads.nodes);
        if !threads.page_info.has_next_page {
            break;
        }
        end_cursor = threads.page_info.end_cursor;
        if end_cursor
            .as_ref()
            .is_none_or(|cursor| !seen_cursors.insert(cursor.clone()))
        {
            anyhow::bail!("GitHub review thread pagination returned no cursor.");
        }
    }
    Ok(states)
}

fn gh_issue_comments(pr: &ProviderPr) -> Result<Vec<GhIssueComment>> {
    let endpoint = format!("repos/{}/issues/{}/comments", pr.repo, pr.number);
    gh_json(&pr.host, &["api", &endpoint, "--paginate"])
}

fn gh_reviews(pr: &ProviderPr) -> Result<Vec<GhReview>> {
    let endpoint = format!("repos/{}/pulls/{}/reviews", pr.repo, pr.number);
    gh_json(&pr.host, &["api", &endpoint, "--paginate"])
}

fn add_login(value: &serde_json::Value, users: &mut BTreeSet<String>) {
    if let Some(login) = value.get("login").and_then(serde_json::Value::as_str) {
        users.insert(login.to_string());
    }
}

fn github_conversation_comment_users(
    pr: &ProviderPr,
    current_login: &str,
) -> Result<BTreeSet<String>> {
    let value: serde_json::Value = gh_json(
        &pr.host,
        &[
            "pr",
            "view",
            &pr.number.to_string(),
            "--repo",
            &format!("{}/{}", pr.host, pr.repo),
            "--json",
            "author,reviewRequests,reviews",
        ],
    )?;
    let mut users = BTreeSet::from([current_login.to_string()]);
    add_login(&value["author"], &mut users);
    if let Some(reviews) = value["reviews"].as_array() {
        for review in reviews {
            add_login(&review["author"], &mut users);
        }
    }
    if let Some(requests) = value["reviewRequests"].as_array() {
        for request in requests {
            add_login(&request["requestedReviewer"], &mut users);
        }
    }
    Ok(users)
}

fn parse_github_time(value: &str) -> u64 {
    OffsetDateTime::parse(value, &Rfc3339)
        .ok()
        .and_then(|date| u64::try_from(date.unix_timestamp()).ok())
        .unwrap_or(0)
}

fn provider_revision(target: Option<&str>, pr: &ProviderPr, jj: bool, pinned: bool) -> String {
    let separator = if jj { ".." } else { "..." };
    let revision = match target {
        Some(target) if target.contains("..") => target.to_string(),
        Some(target) if pinned => format!("{}{separator}{target}", pr.base_commit),
        _ if pinned => format!("{}{separator}{}", pr.base_commit, pr.head_commit),
        _ => format!("{}{separator}{}", pr.base_branch, pr.head_branch),
    };
    if jj {
        normalize_jj_revision(&revision)
    } else {
        revision
    }
}

fn verify_pr_revision_head(
    workspace: &Path,
    revision: &str,
    pr: &ProviderPr,
    jj: bool,
) -> Result<()> {
    let (_, head) = parse_range(revision)?;
    let commit = if jj {
        let output = run_jj(
            workspace,
            &[
                "log",
                "--no-graph",
                "-r",
                &head,
                "-T",
                "commit_id ++ \"\\n\"",
            ],
        )?;
        let commits = output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<BTreeSet<_>>();
        match commits.len() {
            1 => commits.iter().next().unwrap().to_string(),
            0 => anyhow::bail!("Review target head '{head}' is not available locally."),
            _ => anyhow::bail!("Review target head '{head}' resolves to several commits."),
        }
    } else {
        git_commit(workspace, &head)
            .ok_or_else(|| anyhow!("Review target head '{head}' is not available locally."))?
    };
    if !commit.eq_ignore_ascii_case(&pr.head_commit) {
        anyhow::bail!(
            "Review target head {commit} does not match {} #{} head {}.",
            pr.provider.short_review_noun(),
            pr.number,
            pr.head_commit
        );
    }
    Ok(())
}

fn github_issue_comment_to_review_comment(
    app: &App,
    pr: &ProviderPr,
    current_login: &str,
    comment: GhIssueComment,
) -> Result<ReviewComment> {
    let avatar_url = comment.user.avatar_url.clone();
    let login = comment.user.login;
    let provider_id = pr.provider.id();
    let mut usernames = BTreeMap::new();
    usernames.insert(provider_id.to_string(), login.clone());
    let data = serde_json::json!({
        "version": 1,
        "comments": [{
            "file": pr.title.clone(),
            "kind": "pr",
            "author": {
                "name": login.clone(),
                "usernames": usernames,
                "avatarUrl": avatar_url
            },
            "canEdit": login == current_login,
            "provider": {
                "provider": provider_id,
                "remote": pr.remote.clone(),
                "repo": pr.repo.clone(),
                "prNumber": pr.number,
                "commentId": comment.id.to_string(),
                "authorUsername": login,
                "prTitle": pr.title.clone(),
                "apiKind": "issue",
                "syncState": "clean"
            },
            "createdAt": parse_github_time(&comment.created_at),
            "updatedAt": parse_github_time(&comment.updated_at),
            "body": comment.body
        }]
    });
    let comments = app
        .parse_review_comments_json_for_sync(&data.to_string())
        .map_err(|error| anyhow!(error))?;
    comments
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("Provider comment did not map to this diff."))
}

fn github_review_state_label(state: &str) -> &'static str {
    match state {
        "APPROVED" => "Approved",
        "CHANGES_REQUESTED" => "Changes requested",
        "COMMENTED" => "Commented",
        "DISMISSED" => "Dismissed",
        "PENDING" => "Pending",
        _ => "Reviewed",
    }
}

fn github_review_to_review_comment(
    app: &App,
    pr: &ProviderPr,
    review: GhReview,
) -> Result<Option<ReviewComment>> {
    let body = review.body.as_deref().unwrap_or_default().trim();
    if body.is_empty() {
        return Ok(None);
    }
    let user = review.user.unwrap_or(GhCommentUser {
        login: "ghost".to_string(),
        avatar_url: None,
    });
    let avatar_url = user.avatar_url.clone();
    let login = user.login;
    let provider_id = pr.provider.id();
    let mut usernames = BTreeMap::new();
    usernames.insert(provider_id.to_string(), login.clone());
    let state = github_review_state_label(&review.state);
    let data = serde_json::json!({
        "version": 1,
        "comments": [{
            "file": pr.title.clone(),
            "kind": "pr",
            "author": {
                "name": login.clone(),
                "usernames": usernames,
                "avatarUrl": avatar_url
            },
            "canEdit": false,
            "provider": {
                "provider": provider_id,
                "remote": pr.remote.clone(),
                "repo": pr.repo.clone(),
                "prNumber": pr.number,
                "commentId": review.id.to_string(),
                "authorUsername": login,
                "prTitle": pr.title.clone(),
                "apiKind": "review_submission",
                "syncState": "clean"
            },
            "createdAt": parse_github_time(review.submitted_at.as_deref().unwrap_or_default()),
            "updatedAt": parse_github_time(review.submitted_at.as_deref().unwrap_or_default()),
            "body": format!("Review state: {state}\n\n{body}")
        }]
    });
    let comments = app
        .parse_review_comments_json_for_sync(&data.to_string())
        .map_err(|error| anyhow!(error))?;
    Ok(comments.into_iter().next())
}

fn github_comment_to_review_comment(
    app: &App,
    pr: &ProviderPr,
    current_login: &str,
    provider_comment: GhProviderComment,
) -> Result<ReviewComment> {
    let GhProviderComment {
        comment,
        thread_id,
        thread_resolved,
    } = provider_comment;
    let side = match comment.side.as_deref() {
        Some("LEFT") => Some(ReviewSide::Old),
        _ => Some(ReviewSide::New),
    };
    let line = match side {
        Some(ReviewSide::Old) => comment.line.or(comment.original_line),
        _ => comment.line.or(comment.original_line),
    }
    .unwrap_or(0);
    let (old_range, new_range) = match side {
        Some(ReviewSide::Old) => (
            Some(ReviewRange {
                start: line,
                end: line,
            }),
            None,
        ),
        _ => (
            None,
            Some(ReviewRange {
                start: line,
                end: line,
            }),
        ),
    };
    let avatar_url = comment.user.avatar_url.clone();
    let login = comment.user.login;
    let provider_id = pr.provider.id();
    let mut usernames = BTreeMap::new();
    usernames.insert(provider_id.to_string(), login.clone());
    let data = serde_json::json!({
        "version": 1,
        "comments": [{
            "file": comment.path,
            "kind": if line == 0 { "file" } else { "line" },
            "outdated": comment.line.is_none(),
            "reviewedHead": if comment.line.is_some() { comment.commit_id.as_deref() } else { comment.original_commit_id.as_deref() },
            "side": side.map(|side| side.as_str()),
            "oldRange": old_range,
            "newRange": new_range,
            "author": {
                "name": login.clone(),
                "usernames": usernames,
                "avatarUrl": avatar_url
            },
            "canEdit": login == current_login,
            "provider": {
                "provider": provider_id,
                "remote": pr.remote.clone(),
                "repo": pr.repo.clone(),
                "prNumber": pr.number,
                "commentId": comment.id.to_string(),
                "inReplyToId": comment.in_reply_to_id.map(|id| id.to_string()),
                "threadId": thread_id,
                "threadResolved": thread_resolved,
                "authorUsername": login,
                "prTitle": pr.title.clone(),
                "apiKind": "review",
                "syncState": "clean"
            },
            "createdAt": parse_github_time(&comment.created_at),
            "updatedAt": parse_github_time(&comment.updated_at),
            "resolved": thread_resolved.unwrap_or(false),
            "body": comment.body
        }]
    });
    let comments = app
        .parse_review_comments_json_for_sync(&data.to_string())
        .map_err(|error| anyhow!(error))?;
    comments
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("Provider comment did not map to this diff."))
}

fn gh_api_json<T: for<'de> Deserialize<'de>>(
    host: &str,
    method: &str,
    endpoint: &str,
    body: serde_json::Value,
) -> Result<T> {
    let mut command = ProcessCommand::new("gh");
    command
        .arg("api")
        .args(["--hostname", host])
        .arg("-X")
        .arg(method)
        .arg(endpoint)
        .arg("-H")
        .arg("Content-Type: application/json")
        .arg("--input")
        .arg("-");
    let data = remote::run_command(command, Some(&body.to_string()))?;
    serde_json::from_str(&data).map_err(|error| anyhow!(error))
}

fn gh_api_no_output(host: &str, method: &str, endpoint: &str) -> Result<()> {
    let mut command = ProcessCommand::new("gh");
    command
        .arg("api")
        .args(["--hostname", host])
        .arg("-X")
        .arg(method)
        .arg(endpoint);
    remote::run_command(command, None).map(|_| ())
}

fn github_side(side: Option<ReviewSide>) -> &'static str {
    match side {
        Some(ReviewSide::Old) => "LEFT",
        _ => "RIGHT",
    }
}

fn github_comment_body(pr: &ProviderPr, comment: &ReviewComment) -> Result<serde_json::Value> {
    let anchor = &comment.anchor;
    let mut body = serde_json::json!({
        "body": comment.body,
        "commit_id": pr.head_commit,
        "path": anchor.file_path,
    });
    match anchor.kind {
        ReviewTargetKind::PullRequest => {
            anyhow::bail!("Pull request comments use the issue comment endpoint");
        }
        ReviewTargetKind::File => {
            body["subject_type"] = serde_json::Value::String("file".to_string());
        }
        ReviewTargetKind::Line | ReviewTargetKind::Hunk => {
            let side = anchor.side.unwrap_or(ReviewSide::New);
            let line = match side {
                ReviewSide::Old => anchor.old_range,
                ReviewSide::New => anchor.new_range,
            }
            .or(anchor.new_range)
            .or(anchor.old_range)
            .map(|range| range.end)
            .ok_or_else(|| anyhow!("Comment {} has no line anchor", comment.id))?;
            body["side"] = serde_json::Value::String(github_side(Some(side)).to_string());
            body["line"] = serde_json::Value::Number(serde_json::Number::from(line));
        }
    }
    Ok(body)
}

fn github_repo_endpoint(pr: &ProviderPr, path: impl std::fmt::Display) -> String {
    format!("repos/{}/{path}", pr.repo)
}

fn github_create_comment(pr: &ProviderPr, comment: &ReviewComment) -> Result<GhComment> {
    let endpoint = github_repo_endpoint(pr, format!("pulls/{}/comments", pr.number));
    let body = github_comment_body(pr, comment).map_err(remote_sync::WriteFailure::NotAttempted)?;
    gh_api_json(&pr.host, "POST", &endpoint, body)
}

fn github_create_reply(pr: &ProviderPr, parent_comment_id: &str, body: &str) -> Result<GhComment> {
    let endpoint = github_repo_endpoint(
        pr,
        format!("pulls/{}/comments/{parent_comment_id}/replies", pr.number),
    );
    gh_api_json(
        &pr.host,
        "POST",
        &endpoint,
        serde_json::json!({ "body": body }),
    )
}

fn github_update_comment(pr: &ProviderPr, comment_id: &str, body: &str) -> Result<GhComment> {
    let endpoint = github_repo_endpoint(pr, format!("pulls/comments/{comment_id}"));
    gh_api_json(
        &pr.host,
        "PATCH",
        &endpoint,
        serde_json::json!({ "body": body }),
    )
}

fn ignore_github_delete_not_found(result: Result<()>) -> Result<()> {
    match result {
        Err(error) if error.to_string().to_ascii_lowercase().contains("http 404") => Ok(()),
        result => result,
    }
}

fn github_delete_comment(pr: &ProviderPr, comment_id: &str) -> Result<()> {
    let endpoint = github_repo_endpoint(pr, format!("pulls/comments/{comment_id}"));
    ignore_github_delete_not_found(gh_api_no_output(&pr.host, "DELETE", &endpoint))
}

fn github_create_issue_comment(pr: &ProviderPr, body: &str) -> Result<GhIssueComment> {
    let endpoint = github_repo_endpoint(pr, format!("issues/{}/comments", pr.number));
    gh_api_json(
        &pr.host,
        "POST",
        &endpoint,
        serde_json::json!({ "body": body }),
    )
}

fn github_update_issue_comment(
    pr: &ProviderPr,
    comment_id: &str,
    body: &str,
) -> Result<GhIssueComment> {
    let endpoint = github_repo_endpoint(pr, format!("issues/comments/{comment_id}"));
    gh_api_json(
        &pr.host,
        "PATCH",
        &endpoint,
        serde_json::json!({ "body": body }),
    )
}

fn github_delete_issue_comment(pr: &ProviderPr, comment_id: &str) -> Result<()> {
    let endpoint = github_repo_endpoint(pr, format!("issues/comments/{comment_id}"));
    ignore_github_delete_not_found(gh_api_no_output(&pr.host, "DELETE", &endpoint))
}

fn github_set_review_thread_resolved(
    pr: &ProviderPr,
    thread_id: &str,
    resolved: bool,
) -> Result<()> {
    let mutation = if resolved {
        "resolveReviewThread"
    } else {
        "unresolveReviewThread"
    };
    let query = format!(
        "query=mutation($threadId: ID!) {{ {mutation}(input: {{threadId: $threadId}}) {{ thread {{ id isResolved }} }} }}"
    );
    let thread_id = format!("threadId={thread_id}");
    let _: serde_json::Value = gh_json(
        &pr.host,
        &[
            "api",
            "graphql",
            "-f",
            query.as_str(),
            "-f",
            thread_id.as_str(),
        ],
    )?;
    Ok(())
}

fn clean_provider_link(
    pr: &ProviderPr,
    remote_user: &str,
    comment: &GhComment,
) -> ReviewProviderComment {
    ReviewProviderComment {
        provider: pr.provider.id().to_string(),
        remote: pr.remote.clone(),
        repo: pr.repo.clone(),
        pr_number: pr.number,
        comment_id: comment.id.to_string(),
        in_reply_to_id: comment.in_reply_to_id.map(|id| id.to_string()),
        thread_id: None,
        thread_resolved: None,
        resolved_dirty: false,
        author_username: Some(remote_user.to_string()),
        pr_title: Some(pr.title.clone()),
        pr_url: Some(pr.url.clone()),
        api_kind: "review".to_string(),
        sync_state: "clean".to_string(),
    }
}

fn clean_issue_provider_link(
    pr: &ProviderPr,
    remote_user: &str,
    comment: &GhIssueComment,
) -> ReviewProviderComment {
    ReviewProviderComment {
        provider: pr.provider.id().to_string(),
        remote: pr.remote.clone(),
        repo: pr.repo.clone(),
        pr_number: pr.number,
        comment_id: comment.id.to_string(),
        in_reply_to_id: None,
        thread_id: None,
        thread_resolved: None,
        resolved_dirty: false,
        author_username: Some(remote_user.to_string()),
        pr_title: Some(pr.title.clone()),
        pr_url: Some(pr.url.clone()),
        api_kind: "issue".to_string(),
        sync_state: "clean".to_string(),
    }
}

fn sync_pr_target(target: Option<&str>) -> Option<&str> {
    target.map(|target| {
        target
            .rsplit_once("...")
            .or_else(|| target.rsplit_once(".."))
            .map(|(_, head)| head)
            .unwrap_or(target)
    })
}

pub(crate) fn usable_sync_pr_target(target: &str) -> Option<&str> {
    let target = sync_pr_target(Some(target))?.trim();
    (!target.is_empty()
        && !matches!(
            target,
            "@" | "HEAD" | "INDEX" | "staged" | "worktree" | "current target"
        ))
    .then_some(target)
}

trait ReviewProviderAdapter: Send + Sync {
    fn prepare_review_stream(
        &self,
        _target: &remote::RemoteTarget,
    ) -> Result<Option<remote::identity::PreparedReview>> {
        Ok(None)
    }
    fn remote_snapshot_matches(
        &self,
        target: &remote::RemoteTarget,
        descriptor: &serde_json::Value,
    ) -> Result<bool> {
        Ok(self.remote_snapshot(target)?.matches_descriptor(descriptor))
    }

    fn remote_json(&self, host: &str, endpoint: &str) -> Result<serde_json::Value>;
    fn remote_snapshot(&self, target: &remote::RemoteTarget) -> Result<remote::RemoteSnapshot>;
    fn find_pr(&self, remote: &ReviewRemote, target: Option<&str>) -> Result<ProviderPr>;
    fn whoami(&self, pr: &ProviderPr) -> Result<ProviderUser>;
    fn fetch_comments(&self, pr: ProviderPr, user: ProviderUser) -> Result<ReviewPullRemoteData>;
    fn push_ops<'a>(
        &self,
        pr: &'a ProviderPr,
        user: &'a ProviderUser,
    ) -> Box<dyn ReviewProviderPushOps + 'a>;
}

struct GithubProvider;

impl ReviewProviderAdapter for GithubProvider {
    fn prepare_review_stream(
        &self,
        target: &remote::RemoteTarget,
    ) -> Result<Option<remote::identity::PreparedReview>> {
        remote::identity::PreparedReview::github(target)
    }
    fn remote_snapshot_matches(
        &self,
        target: &remote::RemoteTarget,
        descriptor: &serde_json::Value,
    ) -> Result<bool> {
        if matches!(target.kind, remote::RemoteTargetKind::Review(_)) {
            remote::identity::verify_current(target, descriptor)
        } else {
            Ok(self.remote_snapshot(target)?.matches_descriptor(descriptor))
        }
    }

    fn remote_json(&self, host: &str, endpoint: &str) -> Result<serde_json::Value> {
        remote::github::json(host, endpoint)
    }
    fn remote_snapshot(&self, target: &remote::RemoteTarget) -> Result<remote::RemoteSnapshot> {
        remote::github_snapshot(self, target)
    }
    fn find_pr(&self, remote: &ReviewRemote, target: Option<&str>) -> Result<ProviderPr> {
        gh_pr(remote, target)
    }

    fn whoami(&self, pr: &ProviderPr) -> Result<ProviderUser> {
        gh_whoami(&pr.host)
    }

    fn fetch_comments(&self, pr: ProviderPr, user: ProviderUser) -> Result<ReviewPullRemoteData> {
        fetch_github_comments_for_pull(pr, user)
    }

    fn push_ops<'a>(
        &self,
        pr: &'a ProviderPr,
        user: &'a ProviderUser,
    ) -> Box<dyn ReviewProviderPushOps + 'a> {
        Box::new(GithubPushOps { pr, user })
    }
}

static GITHUB_PROVIDER: GithubProvider = GithubProvider;
static GITLAB_PROVIDER: gitlab::GitlabProvider = gitlab::GitlabProvider;
static FORGEJO_PROVIDER: forgejo::ForgejoProvider = forgejo::ForgejoProvider;

fn provider_adapter(kind: ReviewProviderKind) -> Result<&'static dyn ReviewProviderAdapter> {
    match kind {
        ReviewProviderKind::GitHub => Ok(&GITHUB_PROVIDER),
        ReviewProviderKind::GitLab => Ok(&GITLAB_PROVIDER),
        ReviewProviderKind::Forgejo => Ok(&FORGEJO_PROVIDER),
    }
}

fn provider_pr(remote: &ReviewRemote, target: Option<&str>) -> Result<ProviderPr> {
    provider_adapter(remote.provider)?.find_pr(remote, target)
}

fn provider_whoami(pr: &ProviderPr) -> Result<ProviderUser> {
    provider_adapter(pr.provider)?.whoami(pr)
}

fn sync_lookup_target_in(workspace: &Path, supplied_target: Option<&str>) -> Result<String> {
    if let Some(target) = supplied_target.and_then(usable_sync_pr_target) {
        return Ok(target.to_string());
    }
    if let Some(branch) = git_output(workspace, &["branch", "--show-current"])
        .ok()
        .filter(|branch| !branch.trim().is_empty())
    {
        return Ok(branch);
    }
    if is_jj_repo(workspace) {
        let bookmarks = jj_bookmarks_for_rev_in(workspace, "@");
        return match bookmarks.as_slice() {
            [bookmark] => Ok(bookmark.clone()),
            [] => anyhow::bail!(
                "Could not determine a pull request target from the open review or jj bookmark. Pass a review target."
            ),
            _ => anyhow::bail!(
                "Several jj bookmarks point to the working copy. Pass a review target."
            ),
        };
    }
    anyhow::bail!(
        "Could not determine a pull request target from the open review or Git branch. Pass a review target."
    )
}

fn resolve_sync_target_parts_with_revision(
    lookup_target: Option<String>,
    revision_target: Option<String>,
    remote_name: String,
    pinned_pr: bool,
) -> Result<(Option<String>, ReviewRemote, ProviderPr, String)> {
    let workspace = current_review_workspace()?;
    let remote = review_remote(&workspace, Some(&remote_name))?;
    let lookup_target = sync_lookup_target_in(&workspace, lookup_target.as_deref())?;
    let pr = provider_pr(&remote, Some(&lookup_target))?;
    let jj = is_jj_repo(&workspace);
    let revision = provider_revision(revision_target.as_deref(), &pr, jj, pinned_pr);
    let revision = if !jj
        && revision_target
            .as_deref()
            .is_none_or(|target| !target.contains("..") || target.contains("..."))
    {
        let (base_target, head) = parse_range(&revision)?;
        let base = git_merge_base_in(&workspace, &base_target, &head).ok_or_else(|| {
            anyhow!(
                "Could not determine the merge base for {} #{}. Fetch its history and retry.",
                pr.provider.short_review_noun(),
                pr.number
            )
        })?;
        format!("{base}...{head}")
    } else {
        revision
    };
    if pinned_pr {
        verify_pr_revision_head(&workspace, &revision, &pr, jj)?;
    }
    Ok((revision_target, remote, pr, revision))
}

fn resolve_sync_target_parts(
    target: Option<String>,
    remote_name: String,
) -> Result<(Option<String>, ReviewRemote, ProviderPr, String)> {
    resolve_sync_target_parts_with_revision(target.clone(), target, remote_name, false)
}

fn resolve_sync_target_items(
    items: &[String],
) -> Result<(Option<String>, ReviewRemote, ProviderPr, String)> {
    let workspace = current_review_workspace()?;
    let (target, remote_name) = parse_sync_args(&workspace, items)?;
    resolve_sync_target_parts(target, remote_name)
}

fn sync_pr_number(value: &str) -> Option<u64> {
    value
        .strip_prefix('#')
        .or_else(|| value.strip_prefix('!'))
        .unwrap_or(value)
        .parse()
        .ok()
}

fn saved_pr_remote_name(workspace: &Path, metadata: &ReviewTargetMetadata) -> Option<String> {
    let provider = metadata.pr_provider.as_deref()?;
    let repo = metadata.pr_repo.as_deref()?;
    review_remotes(workspace).into_iter().find(|name| {
        review_remote(workspace, Some(name)).is_ok_and(|remote| {
            remote.provider.id() == provider && remote.repo.eq_ignore_ascii_case(repo)
        })
    })
}

fn resolve_sync_target(
    config: &config::Config,
    args: &Args,
    items: &[String],
    option_target: Option<&str>,
    option_pr: Option<u64>,
) -> Result<(Option<String>, ReviewRemote, ProviderPr, String)> {
    let workspace = current_review_workspace()?;
    let (positional_target, mut remote_name) = parse_sync_args(&workspace, items)?;
    let positional_pr = positional_target.as_deref().and_then(sync_pr_number);
    if option_pr.is_some() && positional_pr.is_some() {
        anyhow::bail!("Pass the pull request number once.");
    }
    let pr_number = option_pr.or(positional_pr);
    if pr_number == Some(0) {
        anyhow::bail!("Pull request number must be greater than zero.");
    }
    let positional_revision = if positional_pr.is_some() {
        None
    } else {
        positional_target
    };
    let explicit_revision =
        combine_review_targets(&[option_target, positional_revision.as_deref()])?;

    if let Some(number) = pr_number {
        return resolve_sync_target_parts_with_revision(
            Some(number.to_string()),
            explicit_revision,
            remote_name,
            true,
        );
    }
    if let Some(target) = explicit_revision {
        return resolve_sync_target_parts(Some(target), remote_name);
    }

    let current = review_target_metadata(None, args);
    if let Some(metadata) = local_pr_review_metadata(&review_log_entries(config, args)?, &current)?
    {
        if items.is_empty() {
            remote_name = saved_pr_remote_name(&workspace, &metadata).ok_or_else(|| {
                anyhow!(
                    "No Git remote matches the saved pull request repository {}. Pass a remote.",
                    metadata.pr_repo.as_deref().unwrap_or_default()
                )
            })?;
        }
        let number = metadata
            .pr_number
            .ok_or_else(|| anyhow!("Saved pull request has no number."))?;
        return resolve_sync_target_parts_with_revision(
            Some(number.to_string()),
            None,
            remote_name,
            true,
        );
    }

    let target = resolve_review_target(config, args, None)?;
    resolve_sync_target_parts(target, remote_name)
}

fn review_app_for_pr(
    config: &config::Config,
    args: &Args,
    revision: &str,
    pr: &ProviderPr,
    create: bool,
) -> Result<App> {
    review_app_for_target_and_pr(
        config,
        args,
        Some(revision),
        Some(pr),
        app::review::ReviewModeInit::Load { create },
    )
}

#[derive(Debug, Default)]
struct ReviewPullStats {
    pulled: usize,
    skipped: usize,
    changed: Vec<u64>,
    save_error: Option<String>,
}

#[derive(Debug, Default)]
struct ReviewPushStats {
    created: usize,
    updated: usize,
    threads_updated: usize,
    deleted: usize,
    skipped: usize,
    changed: Vec<u64>,
    unsent: bool,
    warnings: Vec<String>,
    save_error: Option<String>,
}

impl ReviewPushStats {
    /// A warning alone does not fail a push: the change may have been sent.
    fn ok(&self) -> bool {
        !self.unsent && self.save_error.is_none()
    }
}

#[derive(Debug)]
struct ReviewPushChange {
    id: u64,
    submitted: ReviewComment,
    provider: ReviewProviderComment,
}

#[derive(Debug)]
struct ReviewPushThreadChange {
    provider: String,
    repo: String,
    pr_number: u64,
    thread_id: String,
    resolved: bool,
    comment_states: Vec<(u64, bool)>,
}

#[derive(Debug)]
struct ReviewPushOutcome {
    created: usize,
    updated: usize,
    deleted: usize,
    skipped: usize,
    changes: Vec<ReviewPushChange>,
    thread_changes: Vec<ReviewPushThreadChange>,
    /// A change that should have reached the provider did not, or may not have.
    unsent: bool,
    warnings: Vec<String>,
}

#[derive(Debug)]
enum ReviewPullRemoteData {
    GitHub {
        pr: ProviderPr,
        user: ProviderUser,
        provider_comments: Vec<GhProviderComment>,
        issue_comments: Vec<GhIssueComment>,
        reviews: Vec<GhReview>,
        conversation_users: BTreeSet<String>,
    },
    GitLab {
        pr: ProviderPr,
        user: ProviderUser,
        discussions: Vec<gitlab::GlDiscussion>,
    },
    Forgejo {
        pr: ProviderPr,
        user: ProviderUser,
        review_comments: Vec<forgejo::FjReviewComments>,
        issue_comments: Vec<forgejo::FjIssueComment>,
    },
}

impl ReviewPullRemoteData {
    fn pr(&self) -> &ProviderPr {
        match self {
            Self::GitHub { pr, .. } | Self::GitLab { pr, .. } | Self::Forgejo { pr, .. } => pr,
        }
    }

    fn user(&self) -> &ProviderUser {
        match self {
            Self::GitHub { user, .. } | Self::GitLab { user, .. } | Self::Forgejo { user, .. } => {
                user
            }
        }
    }
}

fn fetch_provider_comments_for_pull(
    pr: ProviderPr,
    user: ProviderUser,
) -> Result<ReviewPullRemoteData> {
    provider_adapter(pr.provider)?.fetch_comments(pr, user)
}

fn fetch_github_comments_for_pull(
    pr: ProviderPr,
    user: ProviderUser,
) -> Result<ReviewPullRemoteData> {
    let thread_states = gh_review_thread_states(&pr)?;
    let provider_comments = gh_comments(&pr)?
        .into_iter()
        .map(|comment| {
            let thread = thread_states.get(&comment.id).or_else(|| {
                comment
                    .in_reply_to_id
                    .and_then(|comment_id| thread_states.get(&comment_id))
            });
            GhProviderComment {
                thread_id: thread.map(|thread| thread.thread_id.clone()),
                thread_resolved: thread.map(|thread| thread.resolved),
                comment,
            }
        })
        .collect();
    let issue_comments = gh_issue_comments(&pr)?;
    let reviews = gh_reviews(&pr)?;
    let conversation_users = github_conversation_comment_users(&pr, &user.login)?;
    Ok(ReviewPullRemoteData::GitHub {
        pr,
        user,
        provider_comments,
        issue_comments,
        reviews,
        conversation_users,
    })
}

fn save_pulled_comments(app: &mut App, data: ReviewPullRemoteData) -> Result<ReviewPullStats> {
    let unsaved = |error| {
        Some(format!(
            "Could not save pulled comments. Pull again. {error:#}"
        ))
    };
    let mut stats = ReviewPullStats::default();
    let target = remote_sync::publication_target(app, data.pr());
    let _guard = match remote_sync::push_journal(app)
        .map(|path| remote_sync::publication_lock(&path, &target, true))
        .transpose()
    {
        Ok(guard) => guard,
        Err(error) => {
            stats.save_error = unsaved(error);
            return Ok(stats);
        }
    };
    remote_sync::recover_receipts(app, &target)?;
    if let Err(error) = apply_provider_comments_to_app(app, data, &mut stats) {
        stats.save_error = unsaved(error);
    }
    stats.pulled = stats.changed.len();
    Ok(stats)
}

fn apply_provider_comments_to_app(
    app: &mut App,
    data: ReviewPullRemoteData,
    stats: &mut ReviewPullStats,
) -> Result<()> {
    app.retry_failed_review_save()?;
    match data {
        ReviewPullRemoteData::GitHub {
            pr,
            user,
            provider_comments,
            issue_comments,
            reviews,
            conversation_users,
        } => {
            app.canonicalize_review_provider_repo(pr.provider.id(), pr.number, &pr.repo);
            app.retry_failed_review_save()?;
            for comment in provider_comments {
                match github_comment_to_review_comment(app, &pr, &user.login, comment) {
                    Ok(comment) => stats
                        .changed
                        .push(app.try_import_provider_comment(comment)?),
                    Err(_) => stats.skipped += 1,
                }
            }
            for comment in issue_comments {
                if !conversation_users.contains(&comment.user.login) {
                    stats.skipped += 1;
                    continue;
                }
                match github_issue_comment_to_review_comment(app, &pr, &user.login, comment) {
                    Ok(comment) => stats
                        .changed
                        .push(app.try_import_provider_comment(comment)?),
                    Err(_) => stats.skipped += 1,
                }
            }
            for review in reviews {
                match github_review_to_review_comment(app, &pr, review) {
                    Ok(Some(comment)) => {
                        stats
                            .changed
                            .push(app.try_import_provider_comment(comment)?);
                    }
                    Ok(None) => {}
                    Err(_) => stats.skipped += 1,
                }
            }
        }
        ReviewPullRemoteData::GitLab {
            pr,
            user,
            discussions,
        } => {
            for discussion in discussions {
                for comment in
                    gitlab::discussion_to_review_comments(app, &pr, &user.login, discussion)
                {
                    match comment {
                        Ok(comment) => stats
                            .changed
                            .push(app.try_import_provider_comment(comment)?),
                        Err(_) => stats.skipped += 1,
                    }
                }
            }
        }
        ReviewPullRemoteData::Forgejo {
            pr,
            user,
            review_comments,
            issue_comments,
        } => {
            for comment in forgejo::review_comments_to_oyo(app, &pr, &user.login, review_comments) {
                match comment {
                    Ok(comment) => stats
                        .changed
                        .push(app.try_import_provider_comment(comment)?),
                    Err(_) => stats.skipped += 1,
                }
            }
            for comment in issue_comments {
                match forgejo::issue_comment_to_oyo(app, &pr, &user.login, comment) {
                    Ok(comment) => stats
                        .changed
                        .push(app.try_import_provider_comment(comment)?),
                    Err(_) => stats.skipped += 1,
                }
            }
        }
    }
    Ok(())
}

fn pull_provider_comments_into_app(
    app: &mut App,
    pr: &ProviderPr,
    user: &ProviderUser,
) -> Result<ReviewPullStats> {
    let data = fetch_provider_comments_for_pull(pr.clone(), user.clone())?;
    save_pulled_comments(app, data)
}

trait ReviewProviderPushOps {
    fn select_comment(&mut self, _comment: &ReviewComment) {}
    fn provider_label(&self) -> &'static str;
    fn create_root(&mut self, comment: &ReviewComment) -> Result<ReviewProviderComment>;
    fn create_reply(
        &mut self,
        provider: &ReviewProviderComment,
        body: &str,
    ) -> Result<ReviewProviderComment>;
    fn update(
        &mut self,
        provider: &ReviewProviderComment,
        body: &str,
    ) -> Result<ReviewProviderComment>;
    fn delete(&mut self, provider: &ReviewProviderComment) -> Result<()>;
    fn set_thread_resolved(&mut self, thread_id: &str, resolved: bool) -> Result<()>;
}

struct GithubPushOps<'a> {
    pr: &'a ProviderPr,
    user: &'a ProviderUser,
}

impl ReviewProviderPushOps for GithubPushOps<'_> {
    fn provider_label(&self) -> &'static str {
        "GitHub"
    }

    fn create_root(&mut self, comment: &ReviewComment) -> Result<ReviewProviderComment> {
        if comment.anchor.kind == ReviewTargetKind::PullRequest {
            let remote_comment = github_create_issue_comment(self.pr, &comment.body)?;
            Ok(clean_issue_provider_link(
                self.pr,
                &self.user.login,
                &remote_comment,
            ))
        } else {
            let remote_comment = github_create_comment(self.pr, comment)?;
            Ok(clean_provider_link(
                self.pr,
                &self.user.login,
                &remote_comment,
            ))
        }
    }

    fn create_reply(
        &mut self,
        provider: &ReviewProviderComment,
        body: &str,
    ) -> Result<ReviewProviderComment> {
        let parent_comment_id = provider
            .in_reply_to_id
            .as_deref()
            .ok_or_else(|| anyhow!("Reply is missing a parent comment id."))?;
        let remote_comment = github_create_reply(self.pr, parent_comment_id, body)?;
        Ok(clean_provider_link(
            self.pr,
            &self.user.login,
            &remote_comment,
        ))
    }

    fn update(
        &mut self,
        provider: &ReviewProviderComment,
        body: &str,
    ) -> Result<ReviewProviderComment> {
        if provider.api_kind == "issue" {
            let remote_comment = github_update_issue_comment(self.pr, &provider.comment_id, body)?;
            Ok(clean_issue_provider_link(
                self.pr,
                &self.user.login,
                &remote_comment,
            ))
        } else {
            let remote_comment = github_update_comment(self.pr, &provider.comment_id, body)?;
            Ok(clean_provider_link(
                self.pr,
                &self.user.login,
                &remote_comment,
            ))
        }
    }

    fn delete(&mut self, provider: &ReviewProviderComment) -> Result<()> {
        if provider.api_kind == "issue" {
            github_delete_issue_comment(self.pr, &provider.comment_id)
        } else {
            github_delete_comment(self.pr, &provider.comment_id)
        }
    }

    fn set_thread_resolved(&mut self, thread_id: &str, resolved: bool) -> Result<()> {
        github_set_review_thread_resolved(self.pr, thread_id, resolved)
    }
}

#[cfg(test)]
fn push_review_comments_to_provider_with<R, F>(
    comments: Vec<ReviewComment>,
    pr: &ProviderPr,
    user: &ProviderUser,
    create_reply: R,
    set_thread_resolved: F,
) -> Result<ReviewPushOutcome>
where
    R: FnMut(&str, &str) -> Result<GhComment>,
    F: FnMut(&str, bool) -> Result<()>,
{
    struct GithubClosurePushOps<'a, R, F> {
        pr: &'a ProviderPr,
        user: &'a ProviderUser,
        create_reply: R,
        set_thread_resolved: F,
    }

    impl<R, F> ReviewProviderPushOps for GithubClosurePushOps<'_, R, F>
    where
        R: FnMut(&str, &str) -> Result<GhComment>,
        F: FnMut(&str, bool) -> Result<()>,
    {
        fn provider_label(&self) -> &'static str {
            "GitHub"
        }

        fn create_root(&mut self, _comment: &ReviewComment) -> Result<ReviewProviderComment> {
            unreachable!()
        }

        fn create_reply(
            &mut self,
            provider: &ReviewProviderComment,
            body: &str,
        ) -> Result<ReviewProviderComment> {
            let parent_comment_id = provider
                .in_reply_to_id
                .as_deref()
                .ok_or_else(|| anyhow!("Reply is missing a parent comment id."))?;
            let remote_comment = (self.create_reply)(parent_comment_id, body)?;
            Ok(clean_provider_link(
                self.pr,
                &self.user.login,
                &remote_comment,
            ))
        }

        fn update(
            &mut self,
            _provider: &ReviewProviderComment,
            _body: &str,
        ) -> Result<ReviewProviderComment> {
            unreachable!()
        }

        fn delete(&mut self, _provider: &ReviewProviderComment) -> Result<()> {
            unreachable!()
        }

        fn set_thread_resolved(&mut self, thread_id: &str, resolved: bool) -> Result<()> {
            (self.set_thread_resolved)(thread_id, resolved)
        }
    }

    let mut ops = GithubClosurePushOps {
        pr,
        user,
        create_reply,
        set_thread_resolved,
    };
    push_review_comments_to_provider_with_ops(comments, pr, &mut ops)
}

fn push_review_comments_to_provider(
    comments: Vec<ReviewComment>,
    pr: &ProviderPr,
    user: &ProviderUser,
    journal: Option<PathBuf>,
) -> Result<ReviewPushOutcome> {
    let ops = provider_adapter(pr.provider)?.push_ops(pr, user);
    let mut ops = remote_sync::JournaledPushOps::for_checkout(ops, pr, journal);
    push_review_comments_to_provider_with_ops(comments, pr, &mut ops)
}

/// The answer to a write does not name the review thread.
fn keep_thread_link(answer: &mut ReviewProviderComment, sent: &ReviewProviderComment) {
    answer.in_reply_to_id.clone_from(&sent.in_reply_to_id);
    answer.thread_id.clone_from(&sent.thread_id);
    answer.thread_resolved = sent.thread_resolved;
    answer.resolved_dirty = sent.resolved_dirty;
}

fn push_review_comments_to_provider_with_ops<O>(
    comments: Vec<ReviewComment>,
    pr: &ProviderPr,
    ops: &mut O,
) -> Result<ReviewPushOutcome>
where
    O: ReviewProviderPushOps + ?Sized,
{
    let mut comments = comments;
    comments.sort_by_key(|comment| {
        match (
            comment.deleted,
            comment
                .provider
                .as_ref()
                .and_then(|provider| provider.in_reply_to_id.as_ref())
                .is_some(),
        ) {
            (true, true) => 0,
            (true, false) => 1,
            _ => 2,
        }
    });

    for comment in &comments {
        let Some(provider) = comment.provider.as_ref() else {
            continue;
        };
        if !comment.can_edit
            || comment.deleted
            || provider.provider != pr.provider.id()
            || provider.repo != pr.repo
            || provider.pr_number != pr.number
            || !provider.comment_id.is_empty()
        {
            continue;
        }
        if provider.api_kind != "review"
            || provider.thread_id.is_none()
            || provider.in_reply_to_id.is_none()
        {
            anyhow::bail!(
                "Reply comment {} is not linked to a remote review thread",
                comment.id
            );
        }
    }

    let mut pending_threads = BTreeMap::new();
    let mut thread_comment_states = BTreeMap::<String, Vec<(u64, bool)>>::new();
    for comment in &comments {
        let Some(provider) = comment.provider.as_ref() else {
            continue;
        };
        if comment.deleted
            || provider.provider != pr.provider.id()
            || provider.repo != pr.repo
            || provider.pr_number != pr.number
            || provider.api_kind != "review"
        {
            continue;
        }
        let (Some(thread_id), Some(remote_resolved)) =
            (provider.thread_id.as_deref(), provider.thread_resolved)
        else {
            continue;
        };
        thread_comment_states
            .entry(thread_id.to_string())
            .or_default()
            .push((comment.id, comment.resolved));
        if comment.resolved != remote_resolved || provider.resolved_dirty {
            if let Some(existing) = pending_threads.insert(thread_id.to_string(), comment.resolved)
            {
                if existing != comment.resolved {
                    anyhow::bail!(
                        "Review thread {thread_id} has conflicting local resolved states. Pull and retry."
                    );
                }
            }
        }
    }
    let mut created = 0usize;
    let mut updated = 0usize;
    let mut deleted = 0usize;
    let mut skipped = 0usize;
    let mut changes = Vec::new();
    let mut unsent = false;
    let mut warnings = Vec::new();
    let mut pending_replies = Vec::new();
    for comment in comments {
        ops.select_comment(&comment);
        if !comment.can_edit {
            skipped += 1;
            continue;
        }
        let provider = comment.provider.clone();
        if let Some(provider) = provider.as_ref() {
            if provider.provider != pr.provider.id()
                || provider.repo != pr.repo
                || provider.pr_number != pr.number
            {
                skipped += 1;
                continue;
            }
            if provider.comment_id.is_empty() {
                if !comment.deleted {
                    pending_replies.push((comment.clone(), provider.clone()));
                }
                continue;
            }
            if comment.deleted {
                if provider.sync_state != "deleted" {
                    continue;
                }
                if let Err(error) = ops.delete(provider) {
                    if error.is::<forgejo::ReviewCleanupFailed>() {
                        warnings.push(format!("Comment {}: {error:#}", comment.id));
                    } else {
                        skipped += 1;
                        unsent = true;
                        warnings.push(format!("Could not delete comment {}: {error}", comment.id));
                        continue;
                    }
                }
                changes.push(ReviewPushChange {
                    submitted: comment.clone(),
                    id: comment.id,
                    provider: provider.clone(),
                });
                deleted += 1;
                continue;
            }
            if provider.sync_state == "dirty" {
                let mut clean_provider = match ops.update(provider, &comment.body) {
                    Ok(provider) => provider,
                    Err(error) => {
                        skipped += 1;
                        unsent = true;
                        warnings.push(format!("Could not update comment {}: {error}", comment.id));
                        continue;
                    }
                };
                keep_thread_link(&mut clean_provider, provider);
                changes.push(ReviewPushChange {
                    submitted: comment.clone(),
                    id: comment.id,
                    provider: clean_provider,
                });
                updated += 1;
            }
            continue;
        }
        if comment.deleted {
            continue;
        }
        if comment.in_reply_to.is_some() {
            skipped += 1;
            continue;
        }
        let mut provider = match ops.create_root(&comment) {
            Ok(provider) => provider,
            Err(error) => {
                skipped += 1;
                unsent = true;
                warnings.push(format!("Could not publish comment {}: {error}", comment.id));
                continue;
            }
        };
        provider.resolved_dirty = comment.resolved;
        changes.push(ReviewPushChange {
            submitted: comment.clone(),
            id: comment.id,
            provider,
        });
        created += 1;
    }

    for (comment, provider) in pending_replies {
        ops.select_comment(&comment);
        let id = comment.id;
        let body = &comment.body;
        let parent_comment_id = provider.in_reply_to_id.as_deref().unwrap_or_default();
        match ops.create_reply(&provider, body) {
            Ok(mut clean_provider) => {
                keep_thread_link(&mut clean_provider, &provider);
                changes.push(ReviewPushChange {
                    submitted: comment.clone(),
                    id,
                    provider: clean_provider,
                });
                created += 1;
            }
            Err(error) => {
                skipped += 1;
                unsent = true;
                warnings.push(format!(
                    "Could not reply to {} review comment {parent_comment_id}: {error}",
                    ops.provider_label()
                ));
            }
        }
    }

    let mut thread_changes = Vec::new();
    for (thread_id, resolved) in pending_threads {
        match ops.set_thread_resolved(&thread_id, resolved) {
            Ok(()) => {
                thread_changes.push(ReviewPushThreadChange {
                    provider: pr.provider.id().to_string(),
                    repo: pr.repo.clone(),
                    pr_number: pr.number,
                    comment_states: thread_comment_states.remove(&thread_id).unwrap_or_default(),
                    thread_id,
                    resolved,
                });
            }
            Err(error) => {
                skipped += 1;
                let action = if resolved { "resolve" } else { "unresolve" };
                unsent = true;
                warnings.push(format!(
                    "Could not {action} {} review thread {thread_id}: {error}",
                    ops.provider_label()
                ));
            }
        }
    }
    Ok(ReviewPushOutcome {
        created,
        updated,
        deleted,
        skipped,
        changes,
        thread_changes,
        unsent,
        warnings,
    })
}

fn apply_push_outcome_to_app(app: &mut App, outcome: ReviewPushOutcome) -> ReviewPushStats {
    let mut changed = Vec::new();
    let threads_updated = outcome.thread_changes.len();
    for change in outcome.changes {
        if app.apply_review_comment_receipt(&change.submitted, change.provider) {
            changed.push(change.id);
        }
    }
    for change in outcome.thread_changes {
        changed.extend(app.mark_review_thread_synced(
            &change.provider,
            &change.repo,
            change.pr_number,
            &change.thread_id,
            change.resolved,
            &change.comment_states,
        ));
    }
    changed.sort_unstable();
    changed.dedup();
    ReviewPushStats {
        created: outcome.created,
        updated: outcome.updated,
        threads_updated,
        deleted: outcome.deleted,
        skipped: outcome.skipped,
        changed,
        unsent: outcome.unsent,
        warnings: outcome.warnings,
        save_error: None,
    }
}

fn unsaved_push_stats(error: &anyhow::Error) -> ReviewPushStats {
    ReviewPushStats {
        save_error: Some(format!("{error:#}")),
        ..Default::default()
    }
}

fn save_push_outcome(app: &mut App, outcome: ReviewPushOutcome) -> ReviewPushStats {
    let mut stats = apply_push_outcome_to_app(app, outcome);
    stats.save_error = app.retry_failed_review_save().err().map(|error| {
        format!("The changes were pushed, but the review was not saved. Push again to finish; posted comments are not posted again. {error:#}")
    });
    stats
}

fn push_app_comments_to_provider(
    app: &mut App,
    pr: &ProviderPr,
    user: &ProviderUser,
) -> Result<ReviewPushStats> {
    app.canonicalize_review_provider_repo(pr.provider.id(), pr.number, &pr.repo);
    remote_sync::recover_receipts(app, &pr.url)?;
    let comments = match app.review_comments_for_sync() {
        Ok(comments) => comments,
        Err(error) => return Ok(unsaved_push_stats(&error)),
    };
    let journal = remote_sync::push_journal(app);
    let outcome = push_review_comments_to_provider(comments, pr, user, journal)?;
    Ok(save_push_outcome(app, outcome))
}

enum ReviewSyncWorkerResult {
    Pull {
        action: ReviewSyncAction,
        data: Box<ReviewPullRemoteData>,
    },
    Push {
        action: ReviewSyncAction,
        pr: Box<ProviderPr>,
        user: ProviderUser,
        outcome: ReviewPushOutcome,
    },
}

struct ReviewSyncWorker {
    rx: std::sync::mpsc::Receiver<Result<ReviewSyncWorkerResult>>,
    remote_context: Option<remote_sync::RemoteReviewContext>,
    canceled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for ReviewSyncWorker {
    fn drop(&mut self) {
        self.canceled
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

struct ReviewPrLookupWorker {
    rx: std::sync::mpsc::Receiver<Result<ProviderPr>>,
}

fn spawn_review_pr_lookup_worker(target: Option<String>) -> ReviewPrLookupWorker {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let items = target.into_iter().collect::<Vec<_>>();
        let result = resolve_sync_target_items(&items).map(|(_, _, pr, _)| pr);
        let _ = tx.send(result);
    });
    ReviewPrLookupWorker { rx }
}

fn spawn_review_pull_worker(
    action: ReviewSyncAction,
    target: Option<String>,
    remote: String,
) -> ReviewSyncWorker {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| {
            let (_target, _remote, pr, _revision) = resolve_sync_target_parts(target, remote)?;
            let user = provider_whoami(&pr)?;
            let data = fetch_provider_comments_for_pull(pr, user)?;
            Ok(ReviewSyncWorkerResult::Pull {
                action,
                data: Box::new(data),
            })
        })();
        let _ = tx.send(result);
    });
    ReviewSyncWorker {
        rx,
        remote_context: None,
        canceled: Default::default(),
    }
}

fn spawn_review_push_worker(
    action: ReviewSyncAction,
    pr: ProviderPr,
    user: ProviderUser,
    comments: Vec<ReviewComment>,
    journal: Option<PathBuf>,
) -> ReviewSyncWorker {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| {
            let outcome = push_review_comments_to_provider(comments, &pr, &user, journal)?;
            Ok(ReviewSyncWorkerResult::Push {
                action,
                pr: Box::new(pr),
                user,
                outcome,
            })
        })();
        let _ = tx.send(result);
    });
    ReviewSyncWorker {
        rx,
        remote_context: None,
        canceled: Default::default(),
    }
}

fn spawn_review_push_request_worker(
    action: ReviewSyncAction,
    target: Option<String>,
    remote: String,
    comments: Vec<ReviewComment>,
    journal: Option<PathBuf>,
) -> ReviewSyncWorker {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| {
            let (_target, _remote, pr, _revision) = resolve_sync_target_parts(target, remote)?;
            let user = provider_whoami(&pr)?;
            let outcome = push_review_comments_to_provider(comments, &pr, &user, journal)?;
            Ok(ReviewSyncWorkerResult::Push {
                action,
                pr: Box::new(pr),
                user,
                outcome,
            })
        })();
        let _ = tx.send(result);
    });
    ReviewSyncWorker {
        rx,
        remote_context: None,
        canceled: Default::default(),
    }
}

/// Ends the sync with an error if the review cannot be saved.
fn comments_to_push(app: &mut App) -> Option<Vec<ReviewComment>> {
    app.review_comments_for_sync()
        .map_err(|error| {
            app.set_review_sync_status(None);
            app.notify(ToastEvent::SelectionActionFailed(format!("{error:#}")));
        })
        .ok()
}

fn review_remote_options() -> Result<Vec<ReviewRemoteOption>> {
    let workspace = current_review_workspace()?;
    let mut options = Vec::new();
    for name in review_remotes(&workspace) {
        let label = review_remote_url(&workspace, &name)
            .ok()
            .and_then(|url| parse_remote_url(&url).map(|(_, repo)| repo).or(Some(url)))
            .unwrap_or_default();
        options.push(ReviewRemoteOption { name, label });
    }
    Ok(options)
}

fn handle_review_pull_command(
    items: &[String],
    target: Option<&str>,
    pr_number: Option<u64>,
    json: bool,
    config: &config::Config,
    args: &Args,
) -> Result<()> {
    if let Some(url) = target
        .or_else(|| items.first().map(String::as_str))
        .filter(|target| target.starts_with("https://"))
    {
        if pr_number.is_some() || items.len() > usize::from(target.is_none()) {
            anyhow::bail!("A review URL already identifies its provider and review; omit the PR number and remote name");
        }
        return remote_sync::run_cli(ReviewSyncAction::Pull, url, json, config, args);
    }
    let (_target, _remote, pr, revision) =
        resolve_sync_target(config, args, items, target, pr_number)?;
    let mut app = review_app_for_pr(config, args, &revision, &pr, true)?;
    print_review_notices(&mut app);
    let user = provider_whoami(&pr)?;
    let stats = pull_provider_comments_into_app(&mut app, &pr, &user);
    print_review_notices(&mut app);
    let stats = stats?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&review_json_with_target(
                &app,
                serde_json::json!({
                    "ok": stats.save_error.is_none(),
                    "provider": pr.provider.id(),
                    "repo": pr.repo,
                    "url": pr.url,
                    "revision": revision,
                    "baseCommit": pr.base_commit,
                    "headCommit": pr.head_commit,
                    "pulled": stats.pulled,
                    "skipped": stats.skipped,
                    "changedComments": stats.changed,
                    "saveError": stats.save_error,
                }),
            ))?
        );
    } else {
        print_review_target_header(&app);
        println!("Pulled {} comments from {}.", stats.pulled, pr.url);
        if stats.skipped > 0 {
            println!(
                "Skipped {} comments that do not map to this diff.",
                stats.skipped
            );
        }
    }
    stats.save_error.map_or(Ok(()), |error| Err(anyhow!(error)))
}

fn handle_review_push_command(
    items: &[String],
    target: Option<&str>,
    pr_number: Option<u64>,
    json: bool,
    config: &config::Config,
    args: &Args,
) -> Result<()> {
    if let Some(url) = target
        .or_else(|| items.first().map(String::as_str))
        .filter(|target| target.starts_with("https://"))
    {
        if pr_number.is_some() || items.len() > usize::from(target.is_none()) {
            anyhow::bail!("A review URL already identifies its provider and review; omit the PR number and remote name");
        }
        return remote_sync::run_cli(ReviewSyncAction::Push, url, json, config, args);
    }
    let (_target, _remote, pr, revision) =
        resolve_sync_target(config, args, items, target, pr_number)?;
    let mut app = review_app_for_pr(config, args, &revision, &pr, false)?;
    print_review_notices(&mut app);
    let user = provider_whoami(&pr)?;
    let stats = push_app_comments_to_provider(&mut app, &pr, &user);
    print_review_notices(&mut app);
    let stats = stats?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&review_json_with_target(
                &app,
                serde_json::json!({
                    "ok": stats.ok(),
                    "provider": pr.provider.id(),
                    "repo": pr.repo,
                    "url": pr.url,
                    "revision": revision,
                    "baseCommit": pr.base_commit,
                    "headCommit": pr.head_commit,
                    "created": stats.created,
                    "updated": stats.updated,
                    "threadsUpdated": stats.threads_updated,
                    "deleted": stats.deleted,
                    "skipped": stats.skipped,
                    "changedComments": stats.changed,
                    "warnings": stats.warnings,
                    "saveError": stats.save_error,
                }),
            ))?
        );
    } else {
        print_review_target_header(&app);
        println!(
            "Pushed {} created, {} updated and {} deleted comments, plus {} thread updates, to {}.",
            stats.created, stats.updated, stats.deleted, stats.threads_updated, pr.url
        );
        if stats.skipped > 0 {
            println!("Skipped {} comments or thread updates.", stats.skipped);
        }
        for warning in stats.warnings {
            eprintln!("Warning: {warning}");
        }
    }
    if let Some(error) = stats.save_error {
        anyhow::bail!("{error}");
    }
    if stats.unsent {
        anyhow::bail!("Some changes could not be published. Drafts were kept.");
    }
    Ok(())
}

fn review_log_entries(config: &config::Config, args: &Args) -> Result<Vec<serde_json::Value>> {
    let workspace = current_review_workspace()?;
    let base = review_base_dir(config, args, Some(&workspace));
    let local_root = base.join(review_hash(&workspace.to_string_lossy()));
    if !base.exists() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for directory in fs::read_dir(&base)? {
        let root = directory?.path();
        let db_path = root.join("review.db");
        if !db_path.is_file() {
            continue;
        }
        let conn =
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut stmt = conn.prepare(
            "SELECT r.review_key, r.updated_at, r.target_json, COUNT(c.id)
             FROM reviews r LEFT JOIN comments c ON c.review_key = r.review_key
             GROUP BY r.review_key, r.updated_at, r.target_json ORDER BY r.updated_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let metadata = row.get::<_, Option<String>>(2)?.and_then(|json| serde_json::from_str::<ReviewTargetMetadata>(&json).ok());
            let remote = metadata.as_ref().is_some_and(|metadata| metadata.vcs == "remote");
            Ok((remote, serde_json::json!({
                "workspaceRoot": if remote { None } else { Some(workspace.to_string_lossy().to_string()) },
                "reviewDir": root.to_string_lossy(), "reviewDb": db_path.to_string_lossy(),
                "diffFingerprint": row.get::<_, String>(0)?, "reviewKey": row.get::<_, String>(0)?,
                "updatedAt": row.get::<_, i64>(1)?.max(0) as u64,
                "target": metadata, "commentCount": row.get::<_, i64>(3)?.max(0) as u64,
            })))
        })?;
        for row in rows {
            let (remote, entry) = row?;
            if remote || root == local_root {
                entries.push(entry);
            }
        }
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry["updatedAt"].as_u64().unwrap_or(0)));
    Ok(entries)
}

fn review_log_entry_metadata(entry: &serde_json::Value) -> Option<ReviewTargetMetadata> {
    serde_json::from_value::<ReviewTargetMetadata>(entry["target"].clone()).ok()
}

fn review_log_comment_count(entry: &serde_json::Value) -> u64 {
    entry["commentCount"].as_u64().unwrap_or(0)
}

fn review_log_dedupe_key(
    entry: &serde_json::Value,
    current: Option<&str>,
    current_metadata: &ReviewTargetMetadata,
) -> String {
    let fingerprint = entry["diffFingerprint"].as_str().unwrap_or_default();
    if review_log_entry_matches_current(entry, current, current_metadata) {
        return format!(
            "current:{}",
            review_target_metadata_display_id(current_metadata, fingerprint)
        );
    }
    if let Some(metadata) = review_log_entry_metadata(entry) {
        let id = match metadata.vcs.as_str() {
            "git" => metadata
                .git_head_commit
                .or(metadata.git_base_commit)
                .or(metadata.branch)
                .or(metadata.git_head_ref),
            "jj" => metadata.jj_change_id.or(metadata.jj_commit_id),
            _ => None,
        };
        if let Some(id) = id.filter(|id| !id.trim().is_empty()) {
            return format!("{}:{id}", metadata.vcs);
        }
    }
    format!("fingerprint:{fingerprint}")
}

fn dedupe_review_log_entries(
    entries: Vec<serde_json::Value>,
    current: Option<&str>,
    current_metadata: &ReviewTargetMetadata,
) -> Vec<serde_json::Value> {
    let mut out = Vec::<serde_json::Value>::new();
    let mut seen = BTreeMap::<String, usize>::new();
    for entry in entries {
        let key = review_log_dedupe_key(&entry, current, current_metadata);
        if let Some(idx) = seen.get(&key).copied() {
            if review_log_comment_count(&out[idx]) == 0 && review_log_comment_count(&entry) > 0 {
                out[idx] = entry;
            }
        } else {
            seen.insert(key, out.len());
            out.push(entry);
        }
    }
    out
}

fn review_target_metadata_display_id(metadata: &ReviewTargetMetadata, fallback: &str) -> String {
    match metadata.vcs.as_str() {
        "remote" => Some(metadata.label.clone()),
        "git" => metadata
            .git_head_commit
            .clone()
            .or(metadata.git_base_commit.clone()),
        "jj" => metadata
            .jj_change_id
            .clone()
            .or(metadata.jj_commit_id.clone()),
        _ => None,
    }
    .unwrap_or_else(|| fallback.to_string())
}

fn review_target_metadata_match_ids(
    metadata: &ReviewTargetMetadata,
    fallback: &str,
) -> Vec<String> {
    let mut ids = match metadata.vcs.as_str() {
        "remote" => vec![Some(metadata.label.clone())],
        "git" => vec![
            metadata.git_head_commit.clone(),
            metadata.git_base_commit.clone(),
        ],
        "jj" => vec![metadata.jj_change_id.clone(), metadata.jj_commit_id.clone()],
        _ => Vec::new(),
    }
    .into_iter()
    .flatten()
    .filter(|id| !id.is_empty())
    .collect::<Vec<_>>();
    if !fallback.is_empty() {
        ids.push(fallback.to_string());
    }
    ids.sort();
    ids.dedup();
    ids
}

fn review_log_entry_display_id(entry: &serde_json::Value) -> String {
    let fingerprint = entry["diffFingerprint"].as_str().unwrap_or_default();
    review_log_entry_metadata(entry)
        .map(|metadata| review_target_metadata_display_id(&metadata, fingerprint))
        .unwrap_or_else(|| fingerprint.to_string())
}

fn review_log_entry_matches_current(
    entry: &serde_json::Value,
    current: Option<&str>,
    current_metadata: &ReviewTargetMetadata,
) -> bool {
    let fingerprint = entry["diffFingerprint"].as_str().unwrap_or_default();
    current == Some(fingerprint)
        || review_log_entry_metadata(entry)
            .as_ref()
            .is_some_and(|metadata| metadata_in_current_scope(metadata, current_metadata))
}

fn review_log_entry_display_id_for_current(
    entry: &serde_json::Value,
    current: Option<&str>,
    current_metadata: &ReviewTargetMetadata,
) -> String {
    let fingerprint = entry["diffFingerprint"].as_str().unwrap_or_default();
    if review_log_entry_matches_current(entry, current, current_metadata) {
        review_target_metadata_display_id(current_metadata, fingerprint)
    } else {
        review_log_entry_display_id(entry)
    }
}

fn review_log_entry_match_ids_for_current(
    entry: &serde_json::Value,
    current: Option<&str>,
    current_metadata: &ReviewTargetMetadata,
) -> Vec<String> {
    let fingerprint = entry["diffFingerprint"].as_str().unwrap_or_default();
    if review_log_entry_matches_current(entry, current, current_metadata) {
        review_target_metadata_match_ids(current_metadata, fingerprint)
    } else {
        review_log_entry_metadata(entry)
            .map(|metadata| review_target_metadata_match_ids(&metadata, fingerprint))
            .unwrap_or_else(|| vec![fingerprint.to_string()])
    }
}

fn print_review_log(config: &config::Config, args: &Args, json: bool) -> Result<()> {
    let entries = review_log_entries_for_scope(config, args)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }
    if entries.is_empty() {
        let color = review_cli_color_enabled();
        println!("{}", review_cli_paint(color, "32", "No saved reviews."));
        return Ok(());
    }
    let current = review_app_for_target(config, args, None, false)
        .ok()
        .map(|app| app.review_storage_key().to_string());
    let current_metadata = review_target_metadata(None, args);
    let color = review_cli_color_enabled();
    let display_ids = entries
        .iter()
        .filter(|entry| entry["commentCount"].as_u64().unwrap_or(0) > 0)
        .map(|entry| {
            review_log_entry_display_id_for_current(entry, current.as_deref(), &current_metadata)
        })
        .collect::<Vec<_>>();
    let jj_commit_ids = entries
        .iter()
        .filter(|entry| entry["commentCount"].as_u64().unwrap_or(0) > 0)
        .filter_map(|entry| {
            let fingerprint = entry["diffFingerprint"].as_str().unwrap_or_default();
            if current.as_deref() == Some(fingerprint) {
                current_metadata.jj_commit_id.clone()
            } else {
                review_log_entry_metadata(entry).and_then(|metadata| metadata.jj_commit_id)
            }
        })
        .collect::<Vec<_>>();
    let mut printed = false;
    let mut current_marked = false;
    for entry in entries {
        let count = entry["commentCount"].as_u64().unwrap_or(0) as usize;
        if count == 0 {
            continue;
        }
        let fingerprint = entry["diffFingerprint"].as_str().unwrap_or_default();
        let matches_current =
            review_log_entry_matches_current(&entry, current.as_deref(), &current_metadata);
        let current_target = matches_current && !current_marked;
        current_marked |= matches_current;
        let marker = if current_target { "@" } else { "○" };
        let marker = review_cli_paint(
            color,
            if current_target { "1;38;5;2" } else { "38;5;2" },
            marker,
        );
        let metadata = if current_target {
            Some(current_metadata.clone())
        } else {
            review_log_entry_metadata(&entry)
        };
        match metadata {
            Some(metadata) if metadata.vcs == "jj" => {
                let change_id = metadata.jj_change_id.unwrap_or(metadata.label.clone());
                let commit_id = metadata.jj_commit_id.unwrap_or_default();
                let mut line = format!(
                    "{marker}  {}",
                    review_cli_jj_id(
                        color,
                        &change_id,
                        if current_target {
                            "1;38;5;13"
                        } else {
                            "1;38;5;5"
                        },
                    )
                );
                if let Some(author) = metadata.author.filter(|value| !value.trim().is_empty()) {
                    line.push(' ');
                    line.push_str(&review_cli_paint(color, "38;5;3", &author));
                }
                if let Some(timestamp) = metadata.timestamp.filter(|value| !value.trim().is_empty())
                {
                    line.push(' ');
                    line.push_str(&review_cli_paint(
                        color,
                        if current_target { "38;5;14" } else { "38;5;6" },
                        &timestamp,
                    ));
                }
                if let Some(bookmarks) = metadata.bookmarks.filter(|value| !value.trim().is_empty())
                {
                    line.push(' ');
                    line.push_str(&review_cli_paint(color, "38;5;5", &bookmarks));
                }
                if !commit_id.is_empty() {
                    line.push(' ');
                    let prefix_len = shortest_unique_prefix_len(&commit_id, &jj_commit_ids).min(8);
                    line.push_str(&review_cli_colored_id(
                        color,
                        &commit_id,
                        prefix_len,
                        if current_target {
                            "1;38;5;12"
                        } else {
                            "1;38;5;4"
                        },
                    ));
                }
                println!("{line}");
            }
            Some(metadata) if metadata.vcs == "git" => {
                let id = metadata
                    .git_head_commit
                    .clone()
                    .or(metadata.git_base_commit.clone())
                    .unwrap_or_else(|| fingerprint.to_string());
                let short = id.chars().take(8).collect::<String>();
                let prefix_len = shortest_unique_prefix_len(&id, &display_ids).min(8);
                let mut line = format!(
                    "{marker}  {}",
                    review_cli_colored_id(
                        color,
                        &short,
                        prefix_len,
                        if current_target {
                            "1;38;5;12"
                        } else {
                            "1;38;5;4"
                        },
                    )
                );
                if let Some(author) = metadata.author.filter(|value| !value.trim().is_empty()) {
                    line.push(' ');
                    line.push_str(&review_cli_paint(color, "38;5;3", &author));
                }
                if let Some(timestamp) = metadata.timestamp.filter(|value| !value.trim().is_empty())
                {
                    line.push(' ');
                    line.push_str(&review_cli_paint(
                        color,
                        if current_target { "38;5;14" } else { "38;5;6" },
                        &timestamp,
                    ));
                }
                let label = metadata
                    .pr_number
                    .map(|number| {
                        format!(
                            "{}#{}",
                            metadata.pr_provider.as_deref().unwrap_or("pr"),
                            number
                        )
                    })
                    .or(metadata.branch)
                    .or(metadata.git_head_ref);
                if let Some(label) = label.filter(|value| !value.trim().is_empty()) {
                    line.push(' ');
                    line.push_str(&review_cli_paint(color, "38;5;5", &label));
                }
                println!("{line}");
            }
            _ => {
                let label = if current_target {
                    review_cli_target_value(color, &current_metadata.label)
                } else {
                    let short = fingerprint.chars().take(8).collect::<String>();
                    let prefix_len = shortest_unique_prefix_len(fingerprint, &display_ids).min(8);
                    review_cli_colored_id(color, &short, prefix_len, "1;38;5;12")
                };
                println!("{marker}  {label}");
            }
        }
        println!(
            "{}  {}",
            review_cli_paint(color, "38;5;6", "│"),
            review_cli_paint(color, "33", &review_comment_count_label(count))
        );
        printed = true;
    }
    if printed {
        println!("~");
    } else {
        println!("{}", review_cli_paint(color, "32", "No saved reviews."));
    }
    Ok(())
}

fn mutation_json(app: &App, changed: Vec<u64>) -> Result<()> {
    let paths = app.review_paths();
    println!(
        "{}",
        serde_json::to_string_pretty(&review_json_with_target(
            app,
            serde_json::json!({
                "ok": true,
                "workspaceRoot": app.review_workspace_root().unwrap_or_default(),
                "diffFingerprint": app.review_diff_fingerprint(),
                "reviewDir": path_json(paths.review_dir),
                "reviewDb": path_json(paths.db_file),
                "commentCount": app.review_comment_count(),
                "changedComments": changed,
            }),
        ))?
    );
    Ok(())
}

fn abandon_json(app: &App, removed: bool) -> Result<()> {
    let paths = app.review_paths();
    println!(
        "{}",
        serde_json::to_string_pretty(&review_json_with_target(
            app,
            serde_json::json!({
                "ok": true,
                "abandoned": removed,
                "workspaceRoot": app.review_workspace_root().unwrap_or_default(),
                "diffFingerprint": app.review_diff_fingerprint(),
                "reviewDir": path_json(paths.review_dir),
                "reviewDb": path_json(paths.db_file),
                "commentCount": app.review_comment_count(),
            }),
        ))?
    );
    Ok(())
}

fn parse_comment_id_args(
    items: &[String],
    option_target: Option<&str>,
) -> Result<(Option<String>, u64)> {
    match items {
        [id] => Ok((option_target.map(str::to_string), id.parse()?)),
        [revision, id] => Ok((
            combine_review_targets(&[option_target, Some(revision)])?,
            id.parse()?,
        )),
        _ => anyhow::bail!("Pass a comment ID, with an optional review target"),
    }
}

fn handle_review_comment_command(
    command: &Option<ReviewCommentCommand>,
    outer_target: Option<&str>,
    default_json: bool,
    filter: &ReviewCommentFilter,
    config: &config::Config,
    args: &Args,
) -> Result<()> {
    match command {
        None => {
            let target = resolve_review_target(config, args, outer_target)?;
            let app = review_app_for_comment_target(config, args, target.as_deref())?;
            print_review_comments(&app, default_json, filter)
        }
        Some(ReviewCommentCommand::New {
            revision,
            target,
            file,
            new_line,
            old_line,
            file_level,
            body,
            author_type,
            author_name,
            author_email,
            author_username,
            json,
        }) => {
            let explicit =
                combine_review_targets(&[outer_target, target.as_deref(), revision.as_deref()])?;
            let target = resolve_review_target(config, args, explicit.as_deref())?;
            let mut app = review_app_for_target(config, args, target.as_deref(), true)?;
            print_review_notices(&mut app);
            if let Some(author) = review_author_from_cli(
                author_name.as_deref(),
                author_email.as_deref(),
                author_type.as_deref(),
                author_username,
            )? {
                app.set_review_author(Some(author));
            }
            let (kind, side, old_range, new_range) = if *file_level {
                (ReviewTargetKind::File, None, None, None)
            } else if let Some(line) = new_line {
                (
                    ReviewTargetKind::Line,
                    Some(ReviewSide::New),
                    None,
                    Some(ReviewRange {
                        start: *line,
                        end: *line,
                    }),
                )
            } else if let Some(line) = old_line {
                (
                    ReviewTargetKind::Line,
                    Some(ReviewSide::Old),
                    Some(ReviewRange {
                        start: *line,
                        end: *line,
                    }),
                    None,
                )
            } else {
                anyhow::bail!("Pass --new-line, --old-line or --file-level");
            };
            let id = app
                .add_review_comment_from_cli(file, kind, side, old_range, new_range, body.clone())
                .map_err(|error| anyhow!(error))?;
            if *json {
                mutation_json(&app, vec![id])
            } else {
                print_review_target_header(&app);
                println!("Added comment {id}.");
                Ok(())
            }
        }
        Some(ReviewCommentCommand::Edit {
            args: items,
            target,
            body,
            json,
        }) => {
            let explicit = combine_review_targets(&[outer_target, target.as_deref()])?;
            let (target, comment_id) = parse_comment_id_args(items, explicit.as_deref())?;
            let target = resolve_review_target(config, args, target.as_deref())?;
            let mut app = review_app_for_comment_target(config, args, target.as_deref())?;
            if !app.edit_review_comment_from_cli(comment_id, body.clone())? {
                anyhow::bail!("No comment matches id {comment_id}");
            }
            if *json {
                mutation_json(&app, vec![comment_id])
            } else {
                print_review_target_header(&app);
                println!("Edited comment {comment_id}.");
                Ok(())
            }
        }
        Some(ReviewCommentCommand::Reply {
            args: items,
            target,
            body,
            json,
        }) => {
            let explicit = combine_review_targets(&[outer_target, target.as_deref()])?;
            let (target, parent_id) = parse_comment_id_args(items, explicit.as_deref())?;
            let target = resolve_review_target(config, args, target.as_deref())?;
            let mut app = review_app_for_comment_target(config, args, target.as_deref())?;
            let id = app
                .add_review_reply_from_cli(parent_id, body.clone())
                .map_err(|error| anyhow!(error))?;
            if *json {
                mutation_json(&app, vec![id])
            } else {
                print_review_target_header(&app);
                println!("Replied to comment {parent_id} with comment {id}.");
                Ok(())
            }
        }
        Some(ReviewCommentCommand::Rm {
            args: items,
            target,
            yes,
            json,
        }) => {
            let explicit = combine_review_targets(&[outer_target, target.as_deref()])?;
            let (target, comment_id) = parse_comment_id_args(items, explicit.as_deref())?;
            let target = resolve_review_target(config, args, target.as_deref())?;
            let mut app = review_app_for_comment_target(config, args, target.as_deref())?;
            let Some(deleted_ids) = app.review_comment_delete_ids(comment_id) else {
                anyhow::bail!("No comment matches id {comment_id}");
            };
            let reply_count = deleted_ids.len().saturating_sub(1);
            let replies = if reply_count == 1 { "reply" } else { "replies" };
            if !yes {
                if reply_count > 0 {
                    anyhow::bail!(
                        "Pass --yes to remove this comment and its {reply_count} {replies}"
                    );
                }
                anyhow::bail!("Pass --yes to remove a comment");
            }
            if !app.remove_review_comment_from_cli(comment_id)? {
                anyhow::bail!("No comment matches id {comment_id}");
            }
            if *json {
                mutation_json(&app, deleted_ids)
            } else {
                print_review_target_header(&app);
                if reply_count > 0 {
                    println!("Removed comment {comment_id} and {reply_count} {replies}.");
                } else {
                    println!("Removed comment {comment_id}.");
                }
                Ok(())
            }
        }
        Some(ReviewCommentCommand::Resolve {
            args: items,
            target,
            json,
        }) => {
            let explicit = combine_review_targets(&[outer_target, target.as_deref()])?;
            let (target, comment_id) = parse_comment_id_args(items, explicit.as_deref())?;
            let target = resolve_review_target(config, args, target.as_deref())?;
            let mut app = review_app_for_comment_target(config, args, target.as_deref())?;
            if app.review_comment_is_reply_id(comment_id) {
                anyhow::bail!("Replies can't be resolved - resolve the parent comment.");
            }
            if !app.set_review_comment_resolved_from_cli(comment_id, true)? {
                anyhow::bail!("No comment matches id {comment_id}");
            }
            if *json {
                mutation_json(&app, vec![comment_id])
            } else {
                print_review_target_header(&app);
                println!("Resolved comment {comment_id}.");
                Ok(())
            }
        }
        Some(ReviewCommentCommand::Reopen {
            args: items,
            target,
            json,
        }) => {
            let explicit = combine_review_targets(&[outer_target, target.as_deref()])?;
            let (target, comment_id) = parse_comment_id_args(items, explicit.as_deref())?;
            let target = resolve_review_target(config, args, target.as_deref())?;
            let mut app = review_app_for_comment_target(config, args, target.as_deref())?;
            if app.review_comment_is_reply_id(comment_id) {
                anyhow::bail!("Replies can't be resolved - resolve the parent comment.");
            }
            if !app.set_review_comment_resolved_from_cli(comment_id, false)? {
                anyhow::bail!("No comment matches id {comment_id}");
            }
            if *json {
                mutation_json(&app, vec![comment_id])
            } else {
                print_review_target_header(&app);
                println!("Reopened comment {comment_id}.");
                Ok(())
            }
        }
        Some(ReviewCommentCommand::Apply {
            args: items,
            target,
            json,
        }) => {
            let (positional_target, input) = match items.as_slice() {
                [input] => (None, input.as_str()),
                [revision, input] => (Some(revision.as_str()), input.as_str()),
                _ => anyhow::bail!("Usage: oy review comment apply [revision] <file|->"),
            };
            let explicit =
                combine_review_targets(&[outer_target, target.as_deref(), positional_target])?;
            let target = resolve_review_target(config, args, explicit.as_deref())?;
            let mut data = String::new();
            if input == "-" {
                io::stdin().read_to_string(&mut data)?;
            } else {
                data = std::fs::read_to_string(input)
                    .with_context(|| format!("Failed to read comments file: {input}"))?;
            }
            let mut app = review_app_for_target(config, args, target.as_deref(), true)?;
            print_review_notices(&mut app);
            let ids = app
                .apply_review_comments_from_cli(&data)
                .map_err(|error| anyhow!(error))?;
            if *json {
                mutation_json(&app, ids)
            } else {
                print_review_target_header(&app);
                println!("Applied {} comments.", ids.len());
                Ok(())
            }
        }
    }
}

fn print_ctl_sessions(sessions: &[control::ControlSessionInfo], json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "sessions": sessions }))?
        );
        return Ok(());
    }
    if sessions.is_empty() {
        println!("No Oyo sessions running.");
        return Ok(());
    }
    println!("{:<20} {:<36} TARGET", "SESSION", "WORKSPACE");
    for session in sessions {
        println!(
            "{:<20} {:<36} {}",
            session.name,
            review_cli_truncate(&session.workspace.display().to_string(), 36),
            session.target
        );
    }
    Ok(())
}

fn print_ctl_response(response: &control::ControlResponse, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(response)?);
    } else if let Some(message) = response.message.as_deref() {
        println!("{message}");
    }
    Ok(())
}

fn ctl_request(command: &CtlCommand) -> Option<control::ControlRequest> {
    match command {
        CtlCommand::List { .. } => None,
        CtlCommand::Get { .. } => Some(control::ControlRequest::Get),
        CtlCommand::Rename { name, .. } => {
            Some(control::ControlRequest::Rename { name: name.clone() })
        }
        CtlCommand::Where { .. } => Some(control::ControlRequest::Where),
        CtlCommand::Diff { include_patch, .. } => Some(control::ControlRequest::Diff {
            include_patch: *include_patch,
        }),
        CtlCommand::Next { count } => Some(control::ControlRequest::Next { count: *count }),
        CtlCommand::Prev { count } => Some(control::ControlRequest::Prev { count: *count }),
        CtlCommand::Hunk { mode, count } => Some(control::ControlRequest::Hunk {
            mode: mode.clone(),
            count: *count,
        }),
        CtlCommand::File {
            target,
            new_tab,
            count,
        } => Some(control::ControlRequest::File {
            target: target.clone(),
            new_tab: *new_tab,
            count: *count,
        }),
        CtlCommand::Goto {
            file,
            new_line,
            old_line,
            hunk,
            step_number,
            start,
            end,
        } => Some(control::ControlRequest::Goto {
            file: file.clone(),
            new_line: *new_line,
            old_line: *old_line,
            hunk: *hunk,
            step: *step_number,
            start: *start,
            end: *end,
        }),
        CtlCommand::Target {
            target,
            worktree,
            staged,
        } => Some(control::ControlRequest::Target {
            target: target.clone(),
            worktree: *worktree,
            staged: *staged,
        }),
        CtlCommand::View { mode } => Some(control::ControlRequest::View { mode: mode.clone() }),
        CtlCommand::Step { mode } => Some(control::ControlRequest::Step { mode: mode.clone() }),
        CtlCommand::Watch { mode } => Some(control::ControlRequest::Watch { mode: mode.clone() }),
        CtlCommand::Speed { mode } => Some(control::ControlRequest::Speed { mode: mode.clone() }),
        CtlCommand::Animation { mode } => {
            Some(control::ControlRequest::Animation { mode: mode.clone() })
        }
        CtlCommand::Wrap { mode } => Some(control::ControlRequest::Wrap { mode: mode.clone() }),
        CtlCommand::Syntax { mode } => Some(control::ControlRequest::Syntax { mode: mode.clone() }),
        CtlCommand::Zen { mode } => Some(control::ControlRequest::Zen { mode: mode.clone() }),
        CtlCommand::Sidebar { mode } => {
            Some(control::ControlRequest::Sidebar { mode: mode.clone() })
        }
        CtlCommand::Tab { kind, file } => Some(control::ControlRequest::Tab {
            kind: kind.clone(),
            file: file.clone(),
        }),
        CtlCommand::Play { .. } => None,
        CtlCommand::Pause => Some(control::ControlRequest::Pause),
        CtlCommand::Cancel => Some(control::ControlRequest::Cancel),
        CtlCommand::Action { id, count } => Some(control::ControlRequest::Action {
            id: id.clone(),
            count: *count,
        }),
    }
}

fn ctl_json(command: &CtlCommand) -> bool {
    match command {
        CtlCommand::List { json }
        | CtlCommand::Get { json }
        | CtlCommand::Rename { json, .. }
        | CtlCommand::Where { json }
        | CtlCommand::Diff { json, .. } => *json,
        _ => false,
    }
}

fn parse_ctl_delay(value: &str) -> Result<Duration> {
    let value = value.trim();
    if let Some(ms) = value.strip_suffix("ms") {
        return Ok(Duration::from_millis(ms.trim().parse()?));
    }
    if let Some(seconds) = value.strip_suffix('s') {
        let seconds = seconds.trim().parse::<f64>()?;
        if !seconds.is_finite() || seconds < 0.0 {
            anyhow::bail!("Delay must be a positive duration");
        }
        return Ok(Duration::from_secs_f64(seconds));
    }
    Ok(Duration::from_millis(value.parse()?))
}

fn handle_ctl_command(command: &Command, args: &Args) -> Result<()> {
    let Command::Control { command, session } = command else {
        return Ok(());
    };
    let default_command = CtlCommand::List { json: false };
    let command = command.as_ref().unwrap_or(&default_command);
    let json = ctl_json(command);
    if matches!(command, CtlCommand::List { .. }) {
        return print_ctl_sessions(&control::list_sessions(), json);
    }
    let workspace = current_review_workspace().ok();
    let session_name = session.as_deref().or(args.session.as_deref());
    let session = control::resolve_session(session_name, workspace.as_deref())?;
    if let CtlCommand::Play { from, to, delay } = command {
        let delay_ms = parse_ctl_delay(delay)?
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let response = control::send_request(
            &session,
            &control::ControlRequest::Play {
                from: from.clone(),
                to: to.clone(),
                delay_ms,
            },
        )?;
        return print_ctl_response(&response, false);
    }
    let request = ctl_request(command).expect("control request");
    let response = control::send_request(&session, &request)?;
    print_ctl_response(&response, json)
}

fn review_outdated_filter(outdated: bool, no_outdated: bool) -> Option<bool> {
    if outdated {
        Some(true)
    } else if no_outdated {
        Some(false)
    } else {
        None
    }
}

fn handle_review_command(command: &Command, config: &config::Config, args: &Args) -> Result<()> {
    let Command::Review { json, command } = command else {
        return Ok(());
    };
    match command {
        None => print_review_log(config, args, *json),
        Some(ReviewCommand::Log { json }) => print_review_log(config, args, *json),
        Some(ReviewCommand::Status {
            revision,
            target,
            unresolved,
            outdated,
            no_outdated,
            ids,
            since,
            json,
        }) => {
            let explicit = combine_review_targets(&[revision.as_deref(), target.as_deref()])?;
            let target = resolve_review_target(config, args, explicit.as_deref())?;
            let app = review_app_for_status_target(config, args, target.as_deref())?;
            let filter = ReviewCommentFilter {
                unresolved: *unresolved,
                outdated: review_outdated_filter(*outdated, *no_outdated),
                ids: ids.clone(),
                since: *since,
                ..ReviewCommentFilter::default()
            };
            print_review_status(&app, *json, &filter)
        }
        Some(ReviewCommand::Comment {
            revision,
            target,
            unresolved,
            outdated,
            no_outdated,
            author,
            author_type,
            ids,
            since,
            json,
            command,
        }) => {
            let filter = ReviewCommentFilter {
                unresolved: *unresolved,
                outdated: review_outdated_filter(*outdated, *no_outdated),
                author: author.clone(),
                author_type: review_author_type(author_type.as_deref())?,
                since: *since,
                ids: ids.clone(),
            };
            let target = combine_review_targets(&[revision.as_deref(), target.as_deref()])?;
            handle_review_comment_command(command, target.as_deref(), *json, &filter, config, args)
        }
        Some(ReviewCommand::Export {
            revision,
            target,
            format,
            output,
        }) => {
            let explicit = combine_review_targets(&[revision.as_deref(), target.as_deref()])?;
            let target = resolve_review_target(config, args, explicit.as_deref())?;
            let mut app = review_app_for_target(config, args, target.as_deref(), false)?;
            load_jj_revset_snapshots_for_read(&mut app, config, args, target.as_deref())?;
            print_review_notices(&mut app);
            export_review(&app, *format, output.as_deref())
        }
        Some(ReviewCommand::Pull {
            args: items,
            target,
            pr,
            json,
        }) => handle_review_pull_command(items, target.as_deref(), *pr, *json, config, args),
        Some(ReviewCommand::Push {
            args: items,
            target,
            pr,
            json,
        }) => handle_review_push_command(items, target.as_deref(), *pr, *json, config, args),
        Some(ReviewCommand::Gc {
            revision,
            target,
            dry_run,
            grace,
            prune_now,
            all,
            json,
        }) => {
            let explicit = combine_review_targets(&[revision.as_deref(), target.as_deref()])?;
            let target = resolve_review_target(config, args, explicit.as_deref())?;
            let mut app = review_app_for_target(config, args, target.as_deref(), false)?;
            print_review_notices(&mut app);
            let result = app
                .gc_review_tombstones(*all, *grace, *prune_now, *dry_run)
                .map_err(anyhow::Error::msg)?;
            print_review_gc(&app, &result, *json)
        }
        Some(ReviewCommand::Abandon {
            revision,
            target,
            json,
        }) => {
            let explicit = combine_review_targets(&[revision.as_deref(), target.as_deref()])?;
            let target = resolve_review_target(config, args, explicit.as_deref())?;
            let mut app = review_app_for_target_and_pr(
                config,
                args,
                target.as_deref(),
                None,
                app::review::ReviewModeInit::Abandon,
            )?;
            let removed = app
                .abandon_review_from_cli()
                .map_err(|error| anyhow!("{error:#}"))?;
            if *json {
                abandon_json(&app, removed)
            } else if removed {
                print_review_target_header(&app);
                println!("Abandoned review.");
                Ok(())
            } else {
                print_review_target_header(&app);
                println!("No saved review.");
                Ok(())
            }
        }
    }
}

fn build_diff_from_input_mode(
    input_mode: &InputMode,
    config: &config::Config,
    args: &Args,
) -> Result<Option<BuiltDiff>> {
    if let InputMode::Remote { url } = input_mode {
        return remote::build(url).map(Some);
    }
    let (mut multi_diff, git_branch, workspace_root) = match input_mode {
        InputMode::Remote { .. } => unreachable!(),
        InputMode::GitExternal {
            display_path,
            old_file,
            new_file,
        } => {
            let old_bytes = if old_file.to_string_lossy() == "/dev/null" {
                Vec::new()
            } else {
                std::fs::read(old_file)
                    .context(format!("Failed to read old file: {}", old_file.display()))?
            };

            let new_bytes = if new_file.to_string_lossy() == "/dev/null" {
                Vec::new()
            } else {
                std::fs::read(new_file)
                    .context(format!("Failed to read new file: {}", new_file.display()))?
            };

            let branch =
                oyo_core::git::get_current_branch(&std::env::current_dir().unwrap_or_default())
                    .ok();

            let cwd = std::env::current_dir().unwrap_or_default();
            let new_source = cwd.join(display_path);
            let diff = MultiFileDiff::from_file_pair_with_sources(
                display_path.clone(),
                old_bytes,
                new_bytes,
                None,
                Some(new_source),
            );
            (diff, branch, Some(cwd))
        }
        InputMode::TwoPaths { old_path, new_path } => {
            let mut workspace_root = None;
            let diff = if old_path.is_dir() && new_path.is_dir() {
                let scan_options = directory_scan_options(config, args, old_path, new_path);
                let mut diff =
                    MultiFileDiff::from_directories_with_options(old_path, new_path, &scan_options)
                        .context("Failed to create diff from directories")?;
                if looks_like_jj_external_diff_dirs(old_path, new_path) {
                    if let Some(root) = infer_external_diff_workspace_root() {
                        workspace_root = Some(root.clone());
                        diff.set_source_roots(root.clone(), root);
                    } else {
                        diff.clear_source_roots();
                    }
                }
                diff
            } else {
                let old_bytes = if old_path.to_string_lossy() == "/dev/null" {
                    Vec::new()
                } else {
                    std::fs::read(old_path)
                        .context(format!("Failed to read: {}", old_path.display()))?
                };
                let new_bytes = if new_path.to_string_lossy() == "/dev/null" {
                    Vec::new()
                } else {
                    std::fs::read(new_path)
                        .context(format!("Failed to read: {}", new_path.display()))?
                };

                let old_source =
                    (old_path.to_string_lossy() != "/dev/null").then(|| old_path.clone());
                let new_source =
                    (new_path.to_string_lossy() != "/dev/null").then(|| new_path.clone());
                MultiFileDiff::from_file_pair_with_sources(
                    new_path.clone(),
                    old_bytes,
                    new_bytes,
                    old_source,
                    new_source,
                )
            };
            (diff, None, workspace_root)
        }
        InputMode::GitFile { path } => {
            let cwd = std::env::current_dir().unwrap_or_default();
            if !oyo_core::git::is_git_repo(&cwd) {
                anyhow::bail!(
                    "Not in a git repository.\n\
                     \n\
                     Usage: oy <file>\n\
                     \n\
                     Or use: oy <old_file> <new_file>"
                );
            }

            let repo_root =
                oyo_core::git::get_repo_root(&cwd).context("Failed to get git repository root")?;
            let abs_path = if path.is_absolute() {
                path.clone()
            } else {
                cwd.join(path)
            };
            if abs_path.exists() && abs_path.is_dir() {
                anyhow::bail!("Expected a file path: {}", path.display());
            }

            let rel_path = abs_path.strip_prefix(&repo_root).with_context(|| {
                format!("Path is outside the git repository: {}", path.display())
            })?;

            let head_exists =
                oyo_core::git::get_file_at_commit_size(&repo_root, "HEAD", rel_path).is_some();
            let work_exists = abs_path.exists();
            if !head_exists && !work_exists {
                anyhow::bail!("File not found in HEAD or working tree: {}", path.display());
            }

            let old_bytes = if head_exists {
                oyo_core::git::get_head_content_bytes(&repo_root, rel_path)
                    .context("Failed to read file from HEAD")?
            } else {
                Vec::new()
            };
            let new_bytes = if work_exists {
                std::fs::read(&abs_path)
                    .context(format!("Failed to read: {}", abs_path.display()))?
            } else {
                Vec::new()
            };

            let diff = MultiFileDiff::from_file_pair_with_sources(
                rel_path.to_path_buf(),
                old_bytes,
                new_bytes,
                None,
                Some(abs_path),
            );
            let branch = oyo_core::git::get_current_branch(&repo_root).ok();
            (diff, branch, Some(repo_root))
        }
        InputMode::GitUncommitted => {
            let cwd = std::env::current_dir().unwrap_or_default();
            if !oyo_core::git::is_git_repo(&cwd) {
                anyhow::bail!(
                    "Not in a git repository.\n\
                     \n\
                     Usage: oy <old_file> <new_file>\n\
                     \n\
                     Or run from a git repository to diff uncommitted changes."
                );
            }

            let repo_root =
                oyo_core::git::get_repo_root(&cwd).context("Failed to get git repository root")?;
            let changes = oyo_core::git::get_uncommitted_changes(&repo_root)
                .context("Failed to get uncommitted changes")?;
            let branch = oyo_core::git::get_current_branch(&repo_root).ok();
            let diff = if changes.len() > 4 {
                MultiFileDiff::from_git_changes_lazy(repo_root.clone(), changes)
            } else {
                MultiFileDiff::from_git_changes(repo_root.clone(), changes)
            }
            .context("Failed to create diff from git changes")?;
            (diff, branch, Some(repo_root))
        }
        InputMode::GitStaged => {
            let cwd = std::env::current_dir().unwrap_or_default();
            if !oyo_core::git::is_git_repo(&cwd) {
                anyhow::bail!(
                    "Not in a git repository.\n\
                     \n\
                     Usage: oy --staged\n\
                     \n\
                     Or run from a git repository."
                );
            }

            let repo_root =
                oyo_core::git::get_repo_root(&cwd).context("Failed to get git repository root")?;
            let changes = oyo_core::git::get_staged_changes(&repo_root)
                .context("Failed to get staged changes")?;
            let branch = oyo_core::git::get_current_branch(&repo_root).ok();
            let diff = if changes.len() > 4 {
                MultiFileDiff::from_git_staged_lazy(repo_root.clone(), changes)
            } else {
                MultiFileDiff::from_git_staged(repo_root.clone(), changes)
            }
            .context("Failed to create diff from staged changes")?;
            (diff, branch, Some(repo_root))
        }
        InputMode::GitRange { from, to } => {
            let cwd = std::env::current_dir().unwrap_or_default();
            if !oyo_core::git::is_git_repo(&cwd) {
                anyhow::bail!(
                    "Not in a git repository.\n\
                     \n\
                     Usage: oy --range A..B\n\
                     \n\
                     Or run from a git repository."
                );
            }

            let repo_root =
                oyo_core::git::get_repo_root(&cwd).context("Failed to get git repository root")?;
            let is_index_from = from == INDEX_REF;
            let is_index_to = to == INDEX_REF;
            let (_changes, diff) = if is_index_from || is_index_to {
                let (commit, to_index) = if is_index_to {
                    (from.clone(), true)
                } else {
                    (to.clone(), false)
                };
                let reverse = !to_index;
                let changes =
                    oyo_core::git::get_changes_between_index(&repo_root, &commit, reverse)
                        .context("Failed to get index range changes")?;
                let diff = if changes.len() > 4 {
                    MultiFileDiff::from_git_index_range_lazy(
                        repo_root.clone(),
                        changes.clone(),
                        commit,
                        to_index,
                    )
                } else {
                    MultiFileDiff::from_git_index_range(
                        repo_root.clone(),
                        changes.clone(),
                        commit,
                        to_index,
                    )
                }
                .context("Failed to create diff from index range")?;
                (changes, diff)
            } else {
                let changes = oyo_core::git::get_changes_between(&repo_root, from, to)
                    .context("Failed to get range changes")?;
                let diff = if changes.len() > 4 {
                    MultiFileDiff::from_git_range_lazy(
                        repo_root.clone(),
                        changes.clone(),
                        from.clone(),
                        to.clone(),
                    )
                } else {
                    MultiFileDiff::from_git_range(
                        repo_root.clone(),
                        changes.clone(),
                        from.clone(),
                        to.clone(),
                    )
                }
                .context("Failed to create diff from range")?;
                (changes, diff)
            };
            let branch = oyo_core::git::get_current_branch(&repo_root).ok();
            (diff, branch, Some(repo_root))
        }
        InputMode::JjRevision { rev } => {
            let cwd = std::env::current_dir().unwrap_or_default();
            let repo_root = jj_workspace_root(&cwd).context("Not in a jj workspace")?;
            let diff = build_jj_diff(&repo_root, rev, None)?;
            (diff, Some(rev.clone()), Some(repo_root))
        }
        InputMode::JjFile { path } => {
            let cwd = std::env::current_dir().unwrap_or_default();
            let repo_root = jj_workspace_root(&cwd).context("Not in a jj workspace")?;
            let rev = default_jj_review_revision();
            let diff = build_jj_diff(&repo_root, &rev, Some(path))?;
            (diff, Some(rev), Some(repo_root))
        }
        InputMode::None => {
            anyhow::bail!(
                "Usage: oy <old_file> <new_file>\n\
                 Usage: oy <file>\n\
                 \n\
                 Or run from a git repository to diff uncommitted changes."
            );
        }
    };

    if let Some(request) = multi_diff.take_pending_content_for(multi_diff.selected_index) {
        let content = app::load_content_request_sync(request);
        multi_diff.apply_prepared_content(multi_diff.selected_index, content);
        multi_diff.ensure_full_navigator(multi_diff.selected_index);
    }

    Ok(Some(BuiltDiff {
        remote_validation: None,
        multi_diff,
        branch: git_branch,
        workspace_root,
    }))
}

fn main() {
    if let Err(error) = run() {
        let mut message = error.to_string();
        while let Some(stripped) = message.strip_prefix("Error: ") {
            message = stripped.to_string();
        }
        eprintln!("{message}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    install_panic_terminal_restore();
    let args = std::sync::Arc::new(Args::parse());
    remote::stream::set_patch_enabled(!args.remote_full);
    let view_limit = match &args.command {
        Some(Command::Themes) => {
            for name in config::list_ui_themes() {
                println!("{name}");
            }
            return Ok(());
        }
        Some(Command::SyntaxThemes) => {
            for name in list_syntax_themes() {
                println!("{name}");
            }
            return Ok(());
        }
        Some(Command::Log { limit }) => Some(*limit),
        Some(Command::Skill { .. })
        | Some(Command::Control { .. })
        | Some(Command::Review { .. })
        | None => None,
    };
    let mut config = if args.config_files.is_empty() {
        config::Config::load()
    } else {
        config::Config::load_with_extra(&args.config_files).map_err(|e| anyhow!(e))?
    };
    if let Some(path) = args.dump_scopes.as_deref() {
        if let Some(name) = args.theme_name.as_deref() {
            config.ui.theme.name = Some(name.to_string());
        }
        if let Some(name) = args.syntax_theme.as_deref() {
            config.ui.syntax.theme = name.to_string();
        }
        let light_mode = match args.theme_mode {
            Some(CliThemeMode::Light) => true,
            Some(CliThemeMode::Dark) => false,
            None => config.ui.theme.is_light_mode(),
        };
        let content =
            std::fs::read_to_string(path).context(format!("Failed to read: {}", path.display()))?;
        let file_name = path.to_string_lossy();
        let engine = SyntaxEngine::new(&config.ui.syntax.theme, light_mode);
        println!("syntax: {}", engine.syntax_name_for_file(&file_name));
        let mut entries: Vec<(String, usize)> = engine
            .collect_scopes(&content, &file_name)
            .into_iter()
            .collect();
        entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (scope, count) in entries {
            println!("{count}\t{scope}");
        }
        return Ok(());
    }

    if let Some(name) = args.theme_name.as_deref() {
        config.ui.theme.name = Some(name.to_string());
    }
    if let Some(name) = args.syntax_theme.as_deref() {
        config.ui.syntax.theme = name.to_string();
    }
    if config.ui.syntax.theme.trim().is_empty() {
        if let Some(name) = config.ui.theme.name.clone() {
            config.ui.syntax.theme = name;
        } else {
            config.ui.syntax.theme = "ansi".to_string();
        }
    }
    MultiFileDiff::set_diff_max_bytes(config.ui.diff.max_bytes);
    MultiFileDiff::set_full_context_max_bytes(config.ui.diff.full_context_max_bytes);
    MultiFileDiff::set_diff_defer(config.ui.diff.defer);

    // Compute theme mode: CLI overrides config, default to dark
    let light_mode = match args.theme_mode {
        Some(CliThemeMode::Light) => true,
        Some(CliThemeMode::Dark) => false,
        None => config.ui.theme.is_light_mode(),
    };

    if let Some(Command::Skill { command }) = args.command.as_ref() {
        let default_command = SkillCommand::Path {
            skill: SkillName::Review,
        };
        match command.as_ref().unwrap_or(&default_command) {
            SkillCommand::Path { skill } => println!("{}", oyo_skill_path(*skill)?.display()),
        }
        return Ok(());
    }

    if let Some(command @ Command::Control { .. }) = args.command.as_ref() {
        return handle_ctl_command(command, &args);
    }

    if let Some(command @ Command::Review { .. }) = args.command.as_ref() {
        return handle_review_command(command, &config, &args);
    }

    let config = std::sync::Arc::new(config);
    let mut dashboard_state = None;
    let mut menu_bar = config.ui.menu_bar;
    let history_runtime = HistoryRuntime {
        config: &config,
        args: &args,
        light: light_mode,
        theme_name: config.ui.theme.name.as_deref(),
        remote: None,
    };
    if let Some(limit) = view_limit {
        let mut terminal = setup_terminal()?;
        let image_picker = setup_image_picker();
        let (mut input_mode, mut history_app) = match run_commit_picker(
            &mut terminal,
            &history_runtime,
            limit,
            None,
            None,
            &mut dashboard_state,
            &mut menu_bar,
        )? {
            HistoryOutcome::Selected(selection) => (history_input(selection), None),
            HistoryOutcome::Remote { url, app } => (InputMode::Remote { url }, Some(app)),
            HistoryOutcome::Cancel | HistoryOutcome::Quit => {
                restore_terminal(&mut terminal)?;
                return Ok(());
            }
        };

        let mut exit_message: Option<String> = None;
        let mut review_hook_warnings = Vec::new();
        let mut runtime_theme: Option<(config::ResolvedTheme, Option<String>)> = None;
        let mut control_last_applied_seq = 0;
        let mut control_session_name = args.session.clone();
        loop {
            let empty_message = match &input_mode {
                InputMode::GitUncommitted => Some("No uncommitted changes found.".to_string()),
                InputMode::GitStaged => Some("No staged changes found.".to_string()),
                InputMode::GitRange { from, to } => {
                    Some(format!("No changes in range {}..{}.", from, to))
                }
                _ => Some("No changes found.".to_string()),
            };
            let mut prepared_control = None;
            let mut app = if let Some(app) = history_app.take() {
                *app
            } else if let InputMode::Remote { url } = &input_mode {
                match startup::remote_app(
                    &mut terminal,
                    url,
                    config.clone(),
                    args.clone(),
                    light_mode,
                    control_session_name.clone(),
                    control_last_applied_seq,
                ) {
                    Ok(Some((app, control))) => {
                        prepared_control = Some(control);
                        app
                    }
                    Ok(None) => break,
                    Err(error) => {
                        restore_terminal(&mut terminal)?;
                        return Err(error);
                    }
                }
            } else {
                let built = match build_diff_from_input_mode(&input_mode, &config, &args) {
                    Ok(Some(result)) => result,
                    Ok(None) => {
                        exit_message = empty_message;
                        break;
                    }
                    Err(error) => {
                        restore_terminal(&mut terminal)?;
                        return Err(error);
                    }
                };

                let view_mode = resolve_view_mode(args.view, &config);
                let speed = if args.speed != 200 {
                    args.speed
                } else {
                    config.playback.speed
                };
                let autoplay = args.autoplay || config.playback.autoplay;

                let mut app = App::new(built.multi_diff, view_mode, speed, autoplay, built.branch);
                app.remote_validation = built.remote_validation;
                if let (InputMode::JjRevision { rev }, Some(repo_root)) =
                    (&input_mode, built.workspace_root.as_ref())
                {
                    app.set_jj_watch_target(repo_root.clone(), rev.clone());
                }
                if let Some(picker) = image_picker.as_ref() {
                    app.set_image_picker(picker.clone());
                }
                app.no_changes_message = empty_message.clone();
                apply_config_to_app(&mut app, &config, &args, light_mode);
                if let Some((theme, name)) = &runtime_theme {
                    app.theme = theme.clone();
                    app.ui_theme_name = name.clone();
                }
                configure_review_state_for_app(
                    &mut app,
                    &config,
                    &args,
                    built.workspace_root,
                    &input_mode,
                    None,
                    None,
                    app::review::ReviewModeInit::Load { create: true },
                )?;
                app.start_content_loading();

                app
            };
            if let Some(picker) = image_picker.as_ref() {
                app.set_image_picker(picker.clone());
            }
            if let Some((theme, name)) = &runtime_theme {
                app.theme = theme.clone();
                app.ui_theme_name = name.clone();
            }

            app.menu_bar = menu_bar;
            let exit = run_app(
                &mut terminal,
                &mut app,
                RunContext {
                    config: &config,
                    args: &args,
                    control_last_applied_seq,
                    control_session_name: &mut control_session_name,
                    prepared_control,
                    input_mode: &input_mode,
                    dashboard_state: &mut dashboard_state,
                    menu_bar: &mut menu_bar,
                },
            )?;
            review_hook_warnings.extend(app.take_review_hook_warnings());
            runtime_theme = Some((app.theme.clone(), app.ui_theme_name.clone()));
            match exit {
                AppExit::Quit => break,
                AppExit::Reload(mode, seq) => {
                    dashboard_state = None;
                    input_mode = mode;
                    control_last_applied_seq = seq;
                }
                AppExit::HistorySelection(mode) => {
                    input_mode = mode;
                }
            }
        }

        restore_terminal(&mut terminal)?;
        for warning in review_hook_warnings {
            eprintln!("Warning: {warning}");
        }
        if let Some(message) = exit_message {
            println!("{message}");
        }
        return Ok(());
    }

    let mut input_mode = if args.paths.len() == 7 {
        detect_input_mode(&args.paths)
    } else if args.worktree || args.staged || args.range.is_some() {
        if !args.paths.is_empty() {
            anyhow::bail!("--worktree/--staged/--range cannot be used with file paths");
        }
        if let Some(range) = args.range.as_deref() {
            let cwd = std::env::current_dir().unwrap_or_default();
            if is_jj_repo(&cwd) {
                InputMode::JjRevision {
                    rev: normalize_jj_revision(range),
                }
            } else {
                let (from, to) = parse_range(range)?;
                InputMode::GitRange { from, to }
            }
        } else if args.staged {
            InputMode::GitStaged
        } else {
            InputMode::GitUncommitted
        }
    } else {
        detect_input_mode(&args.paths)
    };

    let empty_message = match &input_mode {
        InputMode::GitUncommitted => Some("No uncommitted changes found.".to_string()),
        InputMode::GitStaged => Some("No staged changes found.".to_string()),
        InputMode::GitRange { from, to } => Some(format!("No changes in range {}..{}.", from, to)),
        _ => Some("No changes found.".to_string()),
    };
    let prefetched = if matches!(input_mode, InputMode::Remote { .. }) {
        None
    } else {
        Some(
            match build_diff_from_input_mode(&input_mode, &config, &args) {
                Ok(Some(result)) => result,
                Ok(None) => {
                    if let Some(message) = empty_message {
                        println!("{message}");
                    }
                    return Ok(());
                }
                Err(error) => return Err(error),
            },
        )
    };
    let mut terminal = setup_terminal()?;
    let mut image_picker = if matches!(input_mode, InputMode::Remote { .. }) {
        Some(ratatui_image::picker::Picker::halfblocks())
    } else {
        setup_image_picker()
    };
    let mut image_picker_remote_fallback = matches!(input_mode, InputMode::Remote { .. });

    let mut exit_message: Option<String> = None;
    let mut review_hook_warnings = Vec::new();
    let mut runtime_theme: Option<(config::ResolvedTheme, Option<String>)> = None;
    let mut pending_diff = prefetched;
    let mut control_last_applied_seq = 0;
    let mut control_session_name = args.session.clone();
    loop {
        let empty_message = match &input_mode {
            InputMode::GitUncommitted => Some("No uncommitted changes found.".to_string()),
            InputMode::GitStaged => Some("No staged changes found.".to_string()),
            InputMode::GitRange { from, to } => {
                Some(format!("No changes in range {}..{}.", from, to))
            }
            _ => Some("No changes found.".to_string()),
        };
        if image_picker_remote_fallback && !matches!(input_mode, InputMode::Remote { .. }) {
            image_picker = setup_image_picker();
            image_picker_remote_fallback = false;
        }
        let mut prepared_control = None;
        let mut app = if let InputMode::Remote { url } = &input_mode {
            match startup::remote_app(
                &mut terminal,
                url,
                config.clone(),
                args.clone(),
                light_mode,
                control_session_name.clone(),
                control_last_applied_seq,
            ) {
                Ok(Some((app, control))) => {
                    prepared_control = Some(control);
                    app
                }
                Ok(None) => break,
                Err(error) => {
                    restore_terminal(&mut terminal)?;
                    return Err(error);
                }
            }
        } else {
            let built = if let Some(result) = pending_diff.take() {
                result
            } else {
                match build_diff_from_input_mode(&input_mode, &config, &args) {
                    Ok(Some(result)) => result,
                    Ok(None) => {
                        exit_message = empty_message;
                        break;
                    }
                    Err(error) => {
                        restore_terminal(&mut terminal)?;
                        return Err(error);
                    }
                }
            };

            let view_mode = resolve_view_mode(args.view, &config);
            let speed = if args.speed != 200 {
                args.speed
            } else {
                config.playback.speed
            };
            let autoplay = args.autoplay || config.playback.autoplay;

            let mut app = App::new(built.multi_diff, view_mode, speed, autoplay, built.branch);
            app.remote_validation = built.remote_validation;
            if let (InputMode::JjRevision { rev }, Some(repo_root)) =
                (&input_mode, built.workspace_root.as_ref())
            {
                app.set_jj_watch_target(repo_root.clone(), rev.clone());
            }
            if let Some(picker) = image_picker.as_ref() {
                app.set_image_picker(picker.clone());
            }
            app.no_changes_message = empty_message.clone();
            apply_config_to_app(&mut app, &config, &args, light_mode);
            if let Some((theme, name)) = &runtime_theme {
                app.theme = theme.clone();
                app.ui_theme_name = name.clone();
            }
            configure_review_state_for_app(
                &mut app,
                &config,
                &args,
                built.workspace_root,
                &input_mode,
                None,
                None,
                app::review::ReviewModeInit::Load { create: true },
            )?;
            app.start_content_loading();

            app
        };
        if let Some(picker) = image_picker.as_ref() {
            app.set_image_picker(picker.clone());
        }
        if let Some((theme, name)) = &runtime_theme {
            app.theme = theme.clone();
            app.ui_theme_name = name.clone();
        }

        app.menu_bar = menu_bar;
        let exit = run_app(
            &mut terminal,
            &mut app,
            RunContext {
                config: &config,
                args: &args,
                control_last_applied_seq,
                control_session_name: &mut control_session_name,
                prepared_control,
                input_mode: &input_mode,
                dashboard_state: &mut dashboard_state,
                menu_bar: &mut menu_bar,
            },
        )?;
        review_hook_warnings.extend(app.take_review_hook_warnings());
        runtime_theme = Some((app.theme.clone(), app.ui_theme_name.clone()));
        match exit {
            AppExit::Quit => break,
            AppExit::Reload(mode, seq) => {
                dashboard_state = None;
                input_mode = mode;
                pending_diff = None;
                control_last_applied_seq = seq;
            }
            AppExit::HistorySelection(mode) => {
                input_mode = mode;
                pending_diff = None;
            }
        }
    }

    restore_terminal(&mut terminal)?;
    for warning in review_hook_warnings {
        eprintln!("Warning: {warning}");
    }
    if let Some(message) = exit_message {
        println!("{message}");
    }

    Ok(())
}

struct RunContext<'a> {
    config: &'a std::sync::Arc<config::Config>,
    args: &'a std::sync::Arc<Args>,
    control_last_applied_seq: u64,
    control_session_name: &'a mut Option<String>,
    prepared_control: Option<Result<control::ControlSession, String>>,
    input_mode: &'a InputMode,
    dashboard_state: &'a mut Option<DashboardState>,
    menu_bar: &'a mut bool,
}

fn run_app(terminal: &mut TuiTerminal, app: &mut App, context: RunContext<'_>) -> Result<AppExit> {
    let RunContext {
        config,
        args,
        control_last_applied_seq,
        control_session_name,
        prepared_control,
        input_mode,
        dashboard_state,
        menu_bar,
    } = context;
    let editor_config = &config.editor;
    let mut pending_event: Option<Event> = None;
    let mut needs_draw = true;
    let mut scroll_draw_pending = false;
    let mut last_scroll_draw = Instant::now() - MOUSE_SCROLL_FRAME;
    let mut pending_mouse_scroll: Option<PendingMouseScroll> = None;
    let mut blocked_mouse_scroll: Option<BlockedMouseScroll> = None;
    let mut momentum_mouse_scroll: Option<SuppressedMouseScroll> = None;
    let mut mouse_scroll_runs = MouseScrollRuns::default();
    let mut review_sync_worker: Option<ReviewSyncWorker> = None;
    let mut review_sync_pull_stats: Option<ReviewPullStats> = None;
    let mut review_pr_lookup_worker = (!app.is_remote_session()
        && app.review_pull_request_lookup_needed())
    .then(|| spawn_review_pr_lookup_worker(app.review_pull_request_lookup_target(None)));
    let workspace = app
        .review_workspace_root()
        .map(PathBuf::from)
        .or_else(|| {
            (!app.is_remote_session())
                .then(|| current_review_workspace().ok())
                .flatten()
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let mut control_session = match prepared_control.unwrap_or_else(|| {
        control::ControlSession::start(
            &workspace,
            &app.control_target_label(),
            control_session_name.as_deref(),
            control_last_applied_seq,
        )
        .map_err(|error| error.to_string())
    }) {
        Ok(session) => Some(session),
        Err(error) => {
            app.notify(ToastEvent::SelectionActionFailed(format!(
                "Control disabled: {error}"
            )));
            None
        }
    };
    app.set_control_session_name(
        control_session
            .as_ref()
            .map(|session| session.name().to_string()),
    );
    carry_control_session_name(control_session_name, control_session.as_ref());

    let mut remote_paste = RemotePaste::default();
    loop {
        *menu_bar = app.menu_bar;
        remote_paste.set(app.remote_open.is_some())?;
        if scroll_draw_pending && last_scroll_draw.elapsed() >= MOUSE_SCROLL_FRAME {
            needs_draw = true;
        }
        if needs_draw {
            let scroll_before_draw = app.scroll_offset;
            let applied_mouse_scroll = pending_mouse_scroll;
            if apply_pending_mouse_scroll(app, &mut pending_mouse_scroll) {
                scroll_draw_pending = false;
            }
            // Synchronized updates (CSI 2026) make the terminal present the frame
            // atomically, preventing tearing mid-paint; unsupported terminals ignore it.
            let _ = execute!(terminal.backend_mut(), BeginSynchronizedUpdate);
            let draw_result = terminal.draw(|f| ui::draw(f, app)).map(|_| ());
            let _ = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
            draw_result.map_err(|e| anyhow!("{e}"))?;
            app.multi_diff.mark_content_presented();
            needs_draw = false;
            last_scroll_draw = Instant::now();
            update_mouse_scroll_block(
                &mut blocked_mouse_scroll,
                applied_mouse_scroll,
                scroll_before_draw,
                app.scroll_offset,
            );

            // Clear active change after render (one-frame extent marker display when animation disabled)
            if app.clear_active_on_next_render {
                app.multi_diff.current_navigator().clear_active_change();
                app.clear_active_on_next_render = false;
                needs_draw = true;
            }
            if needs_draw {
                continue;
            }
        }

        let poll_timeout = if scroll_draw_pending {
            MOUSE_SCROLL_FRAME
                .checked_sub(last_scroll_draw.elapsed())
                .unwrap_or_default()
        } else {
            if app.remote_open.as_ref().is_some_and(|entry| entry.busy()) {
                Duration::from_millis(16)
            } else {
                app.redraw_interval()
            }
        };
        let event = if let Some(event) = pending_event.take() {
            Some(event)
        } else if input_event_poll(poll_timeout)? {
            Some(input_event_read()?)
        } else {
            None
        };

        if let Some(event) = event {
            if let Some(session) = control_session.as_mut() {
                session.preempt(app);
            }
            app.mark_user_input();
            needs_draw = true;
            if !is_mouse_scroll_event(&event) {
                blocked_mouse_scroll = None;
                momentum_mouse_scroll = None;
                if apply_pending_mouse_scroll(app, &mut pending_mouse_scroll) {
                    scroll_draw_pending = false;
                }
            }
            match event {
                Event::Paste(text) => {
                    if let Some(entry) = app.remote_open.as_mut() {
                        entry.insert(&text);
                        app.reset_picker_cursor();
                    }
                }
                Event::Mouse(mouse) if app.remote_open.is_some() => {
                    app.reset_picker_cursor();
                    if let Some(action) = app.remote_open.as_ref().unwrap().mouse_action(mouse) {
                        if app.remote_open.as_mut().unwrap().handle_action(action) {
                            app.remote_open = None;
                        }
                        app.keybindings.clear_sequence();
                    }
                }
                Event::Mouse(me) => {
                    if app.show_help || app.show_path_popup {
                        continue;
                    }
                    app.reset_count();
                    app.remember_diff_line_hover(me.column, me.row);
                    if let Some(button) = toast_mouse_button(me.kind) {
                        if app.handle_toast_click(me.column, me.row, button) {
                            continue;
                        }
                    }
                    if app.status_mode_menu_open() {
                        match me.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                app.handle_status_mode_menu_click(me.column, me.row);
                                continue;
                            }
                            MouseEventKind::Down(MouseButton::Right) => {
                                if !app.open_status_mode_menu(me.column, me.row) {
                                    app.close_status_mode_menu();
                                }
                                continue;
                            }
                            MouseEventKind::Moved => {
                                if !app.update_status_mode_menu_hover(me.column, me.row) {
                                    needs_draw = false;
                                }
                                continue;
                            }
                            MouseEventKind::ScrollUp
                            | MouseEventKind::ScrollDown
                            | MouseEventKind::ScrollLeft
                            | MouseEventKind::ScrollRight => {
                                app.close_status_mode_menu();
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if app.review_comment_context_menu.is_some() {
                        match me.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                app.handle_review_comment_context_menu_click(me.column, me.row);
                                continue;
                            }
                            MouseEventKind::Moved => {
                                if !app.update_review_comment_context_menu_hover(me.column, me.row)
                                {
                                    needs_draw = false;
                                }
                                continue;
                            }
                            MouseEventKind::ScrollUp
                            | MouseEventKind::ScrollDown
                            | MouseEventKind::ScrollLeft
                            | MouseEventKind::ScrollRight => {
                                app.close_review_comment_context_menu();
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if app.file_context_menu.is_some() {
                        match me.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                app.handle_file_context_menu_click(me.column, me.row);
                                continue;
                            }
                            MouseEventKind::Down(MouseButton::Right) => {
                                if !app.open_file_context_menu(me.column, me.row) {
                                    app.close_file_context_menu();
                                }
                                continue;
                            }
                            MouseEventKind::Moved => {
                                if !app.update_file_context_menu_hover(me.column, me.row) {
                                    needs_draw = false;
                                }
                                continue;
                            }
                            MouseEventKind::ScrollUp
                            | MouseEventKind::ScrollDown
                            | MouseEventKind::ScrollLeft
                            | MouseEventKind::ScrollRight => {
                                app.close_file_context_menu();
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if app.command_palette_active() {
                        match me.kind {
                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                                if queue_mouse_scroll(
                                    app,
                                    MouseScrollTarget::CommandPalette,
                                    me.kind,
                                    &mut pending_event,
                                    &mut pending_mouse_scroll,
                                    &mut blocked_mouse_scroll,
                                    &mut momentum_mouse_scroll,
                                    &mut mouse_scroll_runs,
                                    last_scroll_draw,
                                )? {
                                    schedule_mouse_scroll_draw(
                                        &mut needs_draw,
                                        &mut scroll_draw_pending,
                                        last_scroll_draw,
                                    );
                                } else {
                                    needs_draw = false;
                                    scroll_draw_pending = false;
                                }
                            }
                            MouseEventKind::Down(MouseButton::Left)
                                if !app.handle_command_palette_click(me.column, me.row) =>
                            {
                                app.stop_command_palette();
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.file_search_active() {
                        match me.kind {
                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                                if queue_mouse_scroll(
                                    app,
                                    MouseScrollTarget::FileSearch,
                                    me.kind,
                                    &mut pending_event,
                                    &mut pending_mouse_scroll,
                                    &mut blocked_mouse_scroll,
                                    &mut momentum_mouse_scroll,
                                    &mut mouse_scroll_runs,
                                    last_scroll_draw,
                                )? {
                                    schedule_mouse_scroll_draw(
                                        &mut needs_draw,
                                        &mut scroll_draw_pending,
                                        last_scroll_draw,
                                    );
                                } else {
                                    needs_draw = false;
                                    scroll_draw_pending = false;
                                }
                            }
                            MouseEventKind::Down(MouseButton::Left)
                                if !app.handle_file_search_click(me.column, me.row) =>
                            {
                                app.stop_file_search();
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.review_grep_active() {
                        match me.kind {
                            MouseEventKind::Moved => {
                                let hover_changed = app
                                    .update_review_grep_scope_hover(me.column, me.row)
                                    | app.update_review_grep_list_hover(me.column, me.row);
                                needs_draw |= hover_changed;
                            }
                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                                if queue_mouse_scroll(
                                    app,
                                    MouseScrollTarget::ReviewGrep,
                                    me.kind,
                                    &mut pending_event,
                                    &mut pending_mouse_scroll,
                                    &mut blocked_mouse_scroll,
                                    &mut momentum_mouse_scroll,
                                    &mut mouse_scroll_runs,
                                    last_scroll_draw,
                                )? {
                                    schedule_mouse_scroll_draw(
                                        &mut needs_draw,
                                        &mut scroll_draw_pending,
                                        last_scroll_draw,
                                    );
                                } else {
                                    needs_draw = false;
                                    scroll_draw_pending = false;
                                }
                            }
                            MouseEventKind::Down(MouseButton::Left)
                                if !app.handle_review_grep_click(me.column, me.row) =>
                            {
                                app.stop_review_grep();
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.comment_picker_active() {
                        match me.kind {
                            MouseEventKind::ScrollUp => app.move_comment_picker_selection(-1),
                            MouseEventKind::ScrollDown => app.move_comment_picker_selection(1),
                            MouseEventKind::Down(MouseButton::Left)
                                if !app.handle_comment_picker_click(me.column, me.row) =>
                            {
                                app.stop_comment_picker();
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.theme_picker_active() {
                        match me.kind {
                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                                if matches!(me.kind, MouseEventKind::ScrollUp) {
                                    app.move_theme_picker_selection(-1);
                                } else {
                                    app.move_theme_picker_selection(1);
                                }
                            }
                            MouseEventKind::Down(MouseButton::Left)
                                if !app.handle_theme_picker_click(me.column, me.row) =>
                            {
                                app.stop_theme_picker();
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.session_rename_active() {
                        if me.kind == MouseEventKind::Down(MouseButton::Left) {
                            app.handle_session_rename_click(me.column, me.row);
                        }
                        continue;
                    }
                    if app.review_remote_picker_active() {
                        match me.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                app.handle_review_remote_picker_click(me.column, me.row);
                            }
                            MouseEventKind::Moved
                                if !app.update_review_remote_picker_hover(me.column, me.row) =>
                            {
                                needs_draw = false;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.settings_leave_confirmation_active() {
                        match me.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                app.handle_settings_leave_click(me.column, me.row);
                            }
                            MouseEventKind::Moved
                                if !app.update_settings_leave_hover(me.column, me.row) =>
                            {
                                needs_draw = false;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.settings_reset_confirmation_active() {
                        match me.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                app.handle_settings_reset_click(me.column, me.row);
                            }
                            MouseEventKind::Moved
                                if !app.update_settings_reset_hover(me.column, me.row) =>
                            {
                                needs_draw = false;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.quit_confirmation_active() {
                        match me.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                app.handle_quit_confirmation_click(me.column, me.row);
                            }
                            MouseEventKind::Moved
                                if !app
                                    .update_review_delete_confirmation_hover(me.column, me.row) =>
                            {
                                needs_draw = false;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.review_delete_confirmation_active() {
                        match me.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                app.handle_review_delete_confirmation_click(me.column, me.row);
                            }
                            MouseEventKind::Moved
                                if !app
                                    .update_review_delete_confirmation_hover(me.column, me.row) =>
                            {
                                needs_draw = false;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.handle_menu_mouse(me) {
                        continue;
                    }
                    match me.kind {
                        MouseEventKind::Down(MouseButton::Left) => {
                            if app.handle_search_bar_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_no_changes_dashboard_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_all_reviewed_show_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_no_changes_quit_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_selection_toolbar_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_review_editor_toolbar_click(me.column, me.row) {
                                continue;
                            }
                            if app.dismiss_selection_toolbar_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_status_comments_mouse_down(me.column, me.row) {
                                continue;
                            }
                            if app.handle_status_file_mouse_down(me.column, me.row) {
                                continue;
                            }
                            if app.handle_status_bar_mouse_down(
                                me.column,
                                me.row,
                                me.modifiers.contains(KeyModifiers::CONTROL),
                            ) {
                                continue;
                            }
                            if app.handle_topbar_mouse_down(me.column, me.row) {
                                continue;
                            }
                            if app.handle_settings_click(me.column, me.row) {
                                continue;
                            }
                            if app.start_file_panel_resize(me.column, me.row) {
                                continue;
                            }
                            if app.start_file_panel_scrollbar_drag(me.column, me.row) {
                                continue;
                            }
                            if app.start_diff_scrollbar_drag(me.column, me.row) {
                                continue;
                            }
                            if app.handle_fold_context_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_review_line_add_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_pr_comment_view_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_review_preview_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_review_file_comment_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_preview_link_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_binary_preview_click(me.column, me.row) {
                                continue;
                            }
                            if app.handle_structured_preview_click(me.column, me.row) {
                                continue;
                            }
                            if app.start_diff_selection(me.column, me.row) {
                                continue;
                            }
                            if app.handle_file_list_click(
                                me.column,
                                me.row,
                                me.modifiers.contains(KeyModifiers::CONTROL),
                            ) {
                                continue;
                            }
                        }
                        MouseEventKind::Down(MouseButton::Right)
                            if app.open_status_mode_menu(me.column, me.row) =>
                        {
                            continue;
                        }
                        MouseEventKind::Down(MouseButton::Right)
                            if app.open_file_context_menu(me.column, me.row) =>
                        {
                            continue;
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            if app.drag_topbar_tab(me.column, me.row) {
                                continue;
                            }
                            if app.drag_file_panel_scrollbar(me.row) {
                                continue;
                            }
                            if app.drag_diff_scrollbar(me.row) {
                                continue;
                            }
                            if app.drag_diff_selection(me.column, me.row) {
                                continue;
                            }
                            if let Ok((cols, _)) = crossterm::terminal::size() {
                                if app.drag_file_panel_resize(me.column, cols) {
                                    continue;
                                }
                            }
                        }
                        MouseEventKind::Up(MouseButton::Left) => {
                            if app.finish_topbar_drag() {
                                continue;
                            }
                            if app.finish_file_panel_scrollbar_drag() {
                                continue;
                            }
                            if app.finish_diff_scrollbar_drag() {
                                continue;
                            }
                            if app.finish_diff_selection(me.column, me.row) {
                                continue;
                            }
                            app.end_file_panel_resize();
                        }
                        MouseEventKind::Moved => {
                            let search_changed = app.update_search_bar_hover(me.column, me.row);
                            let topbar_changed = app.update_topbar_hover(me.column, me.row);
                            let settings_changed = app.update_settings_hover(me.column, me.row);
                            if !search_changed && !topbar_changed && !settings_changed {
                                needs_draw = false;
                            }
                        }
                        MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight
                            if app.mouse_over_selection_toolbar(me.column, me.row) =>
                        {
                            let delta = if matches!(me.kind, MouseEventKind::ScrollLeft) {
                                -1
                            } else {
                                1
                            };
                            needs_draw = app.scroll_selection_toolbar_actions(delta);
                        }
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            if app.mouse_over_selection_toolbar(me.column, me.row) =>
                        {
                            let delta = if matches!(me.kind, MouseEventKind::ScrollUp) {
                                -1
                            } else {
                                1
                            };
                            needs_draw = app.scroll_selection_toolbar_actions(delta);
                        }
                        MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight
                            if app.mouse_over_review_editor_toolbar(me.column, me.row) =>
                        {
                            let delta = if matches!(me.kind, MouseEventKind::ScrollLeft) {
                                -1
                            } else {
                                1
                            };
                            needs_draw = app.scroll_review_editor_toolbar(delta);
                        }
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            if app.mouse_over_review_editor_toolbar(me.column, me.row) =>
                        {
                            let delta = if matches!(me.kind, MouseEventKind::ScrollUp) {
                                -1
                            } else {
                                1
                            };
                            needs_draw = app.scroll_review_editor_toolbar(delta);
                        }
                        MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight
                            if app.mouse_over_topbar(me.column, me.row) =>
                        {
                            let delta = if matches!(me.kind, MouseEventKind::ScrollLeft) {
                                -1
                            } else {
                                1
                            };
                            needs_draw = app.scroll_topbar_tabs(delta);
                        }
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            if app.mouse_over_topbar(me.column, me.row) =>
                        {
                            let delta = if matches!(me.kind, MouseEventKind::ScrollUp) {
                                -1
                            } else {
                                1
                            };
                            needs_draw = app.scroll_topbar_tabs(delta);
                        }
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            if app.active_settings_view()
                                && app.mouse_over_diff_view(me.column, me.row) =>
                        {
                            app.move_settings_selection(matches!(
                                me.kind,
                                MouseEventKind::ScrollDown
                            ));
                        }
                        kind if app.mouse_over_diff_view(me.column, me.row)
                            && mouse_horizontal_scroll_delta(kind, me.modifiers).is_some() =>
                        {
                            needs_draw = app.scroll_diff_horizontally(
                                mouse_horizontal_scroll_delta(kind, me.modifiers).unwrap_or(0),
                            );
                        }
                        MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
                            let delta =
                                mouse_horizontal_scroll_delta(me.kind, me.modifiers).unwrap_or(0);
                            needs_draw = app.scroll_diff_horizontally(delta);
                        }
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                            let target = if app.mouse_over_file_panel(me.column, me.row) {
                                MouseScrollTarget::FilePanel
                            } else if app.view_mode != ViewMode::Preview
                                && app.stepping
                                && app.current_file_diff_ready()
                            {
                                MouseScrollTarget::Step
                            } else {
                                MouseScrollTarget::Diff
                            };
                            if queue_mouse_scroll(
                                app,
                                target,
                                me.kind,
                                &mut pending_event,
                                &mut pending_mouse_scroll,
                                &mut blocked_mouse_scroll,
                                &mut momentum_mouse_scroll,
                                &mut mouse_scroll_runs,
                                last_scroll_draw,
                            )? {
                                schedule_mouse_scroll_draw(
                                    &mut needs_draw,
                                    &mut scroll_draw_pending,
                                    last_scroll_draw,
                                );
                            } else {
                                needs_draw = false;
                                scroll_draw_pending = false;
                            }
                        }
                        _ => {}
                    }
                }
                Event::Resize(_, _) => {
                    app.menu.clear_geometry();
                    app.session_rename_footer_hits.clear();
                    app.set_review_delete_confirmation_hits(Vec::new());
                    if let Some(entry) = &mut app.remote_open {
                        entry.footer_hits.clear();
                    }
                }
                Event::Key(key)
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    handle_app_key(app, key, &mut pending_event, terminal, editor_config)?;
                }
                _ => {}
            }
        } else if scroll_draw_pending {
            needs_draw = true;
        }

        if app.tick() && !(scroll_draw_pending && last_scroll_draw.elapsed() < MOUSE_SCROLL_FRAME) {
            needs_draw = true;
        }
        let (replacement, remote_redraw) = poll_remote_open(app, config, args);
        needs_draw |= remote_redraw;
        if let Some(mut replacement) = replacement {
            if let Some(session) = control_session.as_mut() {
                session.preempt(app);
            }
            review_sync_worker = None;
            review_sync_pull_stats = None;
            review_pr_lookup_worker = None;
            replacement.retain_review_hook_warnings(app.take_review_hook_warnings());
            replacement.set_control_session_name(app.control_session_name().map(str::to_owned));
            *app = replacement;
            needs_draw = true;
        }
        if let Some(name) = app.take_pending_session_rename() {
            if let Some(session) = control_session.as_mut() {
                match session.rename(&name) {
                    Ok(info) => {
                        *control_session_name = Some(info.name.clone());
                        app.set_control_session_name(Some(info.name));
                        app.notify(ToastEvent::SessionRenamed);
                    }
                    Err(error) => app.notify(ToastEvent::SelectionActionFailed(error.to_string())),
                }
            }
            needs_draw = true;
        }
        if let Some(session) = control_session.as_mut() {
            let poll = session.poll(app);
            carry_control_session_name(control_session_name, Some(session));
            if poll.redraw {
                needs_draw = true;
            }
            if let Some((target, seq)) = poll.target {
                match input_mode_for_control_target(target, args) {
                    Ok(mode) => match resolve_control_target(mode, seq, config, args, || {
                        app.save_review_for_switch()
                    }) {
                        ControlTargetResolution::Reload(mode, seq) => {
                            return Ok(AppExit::Reload(mode, seq));
                        }
                        ControlTargetResolution::NoChanges => {
                            let message = "Target has no changes".to_string();
                            session.target_failed(seq, message.clone());
                            app.notify(ToastEvent::SelectionActionFailed(message));
                        }
                        ControlTargetResolution::Failed(error) => {
                            let message = format!("Target failed: {error}");
                            session.target_failed(seq, message.clone());
                            app.notify(ToastEvent::SelectionActionFailed(message));
                        }
                    },
                    Err(error) => {
                        let message = format!("Target failed: {error}");
                        session.target_failed(seq, message.clone());
                        app.notify(ToastEvent::SelectionActionFailed(message));
                    }
                }
                needs_draw = true;
            }
        }

        let pr_lookup_result =
            review_pr_lookup_worker
                .as_ref()
                .and_then(|worker| match worker.rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        Some(Err(anyhow!("Review request lookup stopped.")))
                    }
                });
        if let Some(result) = pr_lookup_result {
            review_pr_lookup_worker = None;
            if let Ok(pr) = result {
                app.set_review_pull_request_target(Some(review_pull_request_target(&pr)));
                needs_draw = true;
            }
        }

        if review_sync_worker
            .as_ref()
            .and_then(|worker| worker.remote_context.as_ref())
            .is_some_and(|context| !context.matches_app(app))
        {
            review_sync_worker = None;
            app.set_review_sync_status(None);
            app.notify(ToastEvent::SelectionActionFailed(
                "Review changed during sync. Pull again for the displayed revision.".to_owned(),
            ));
            needs_draw = true;
        }
        let worker_result =
            review_sync_worker
                .as_ref()
                .and_then(|worker| match worker.rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        Some(Err(anyhow!("Review sync worker stopped.")))
                    }
                });
        if let Some(result) = worker_result {
            review_sync_worker = None;
            match result {
                Ok(ReviewSyncWorkerResult::Pull { action, data }) => {
                    let pr = data.pr().clone();
                    let user = data.user().clone();
                    app.set_review_author_provider_avatar(
                        pr.provider.id(),
                        &user.login,
                        user.avatar_url.clone(),
                    );
                    app.set_review_pull_request_target(Some(review_pull_request_target(&pr)));
                    set_review_pr_target_metadata(app, &pr);
                    match save_pulled_comments(app, *data) {
                        Ok(ReviewPullStats {
                            save_error: Some(error),
                            ..
                        }) => {
                            review_sync_pull_stats = None;
                            app.set_review_sync_status(None);
                            app.notify(ToastEvent::SelectionActionFailed(format!(
                                "Pull failed: {error}"
                            )));
                        }
                        Ok(pull) if action == ReviewSyncAction::Sync => {
                            if let Some(comments) = comments_to_push(app) {
                                review_sync_pull_stats = Some(pull);
                                review_sync_worker = Some(if app.is_remote_session() {
                                    remote_sync::spawn(
                                        ReviewSyncAction::Push,
                                        remote_sync::RemoteReviewContext::from_app(app)?,
                                        comments,
                                    )
                                } else {
                                    let journal = remote_sync::push_journal(app);
                                    spawn_review_push_worker(action, pr, user, comments, journal)
                                });
                            }
                        }
                        Ok(pull) => {
                            app.mark_review_session_clean();
                            app.set_review_sync_status(None);
                            app.notify(ToastEvent::SelectionActionStarted(format!(
                                "Pulled {} comments",
                                pull.pulled
                            )));
                        }
                        Err(error) => {
                            app.set_review_sync_status(None);
                            app.notify(ToastEvent::SelectionActionFailed(format!(
                                "Pull failed: {error}"
                            )));
                        }
                    }
                }
                Ok(ReviewSyncWorkerResult::Push {
                    action,
                    pr,
                    user,
                    outcome,
                }) => {
                    app.canonicalize_review_provider_repo(pr.provider.id(), pr.number, &pr.repo);
                    app.set_review_author_provider_avatar(
                        pr.provider.id(),
                        &user.login,
                        user.avatar_url.clone(),
                    );
                    let push = save_push_outcome(app, outcome);
                    if !app.is_remote_session() {
                        remote_sync::note_unreadable_entries(app, &pr.url);
                    }
                    if push.ok() {
                        app.mark_review_session_clean();
                    }
                    app.set_review_sync_status(None);
                    if let Some(error) = push.save_error {
                        review_sync_pull_stats = None;
                        app.notify(ToastEvent::SelectionActionFailed(error));
                    } else if action == ReviewSyncAction::Sync {
                        let pull = review_sync_pull_stats.take().unwrap_or(ReviewPullStats {
                            pulled: 0,
                            skipped: 0,
                            changed: Vec::new(),
                            save_error: None,
                        });
                        app.notify(ToastEvent::SelectionActionStarted(format!(
                            "Synced: pulled {}, created {}, updated {}, deleted {}, threads {}",
                            pull.pulled,
                            push.created,
                            push.updated,
                            push.deleted,
                            push.threads_updated
                        )));
                    } else {
                        app.notify(ToastEvent::SelectionActionStarted(format!(
                            "Pushed: created {}, updated {}, deleted {}, threads {}",
                            push.created, push.updated, push.deleted, push.threads_updated
                        )));
                    }
                    for warning in push.warnings {
                        app.notify(ToastEvent::SelectionActionFailed(warning));
                    }
                }
                Err(error) => {
                    review_sync_pull_stats = None;
                    let action = app.review_sync_status().unwrap_or(ReviewSyncAction::Sync);
                    app.set_review_sync_status(None);
                    let label = match action {
                        ReviewSyncAction::Sync => "Sync",
                        ReviewSyncAction::Pull => "Pull",
                        ReviewSyncAction::Push => "Push",
                    };
                    app.notify(ToastEvent::SelectionActionFailed(format!(
                        "{label} failed: {error}"
                    )));
                }
            }
            needs_draw = true;
        }

        if let Some(request) = app.take_review_sync_requested() {
            if app.is_remote_session() {
                if review_sync_worker.is_some() {
                    app.notify(ToastEvent::SelectionActionFailed(
                        "Review sync is already running".to_owned(),
                    ));
                } else {
                    match remote_sync::RemoteReviewContext::from_app(app) {
                        Ok(context) => {
                            if let Err(error) = context.recover_receipts(app) {
                                app.notify(ToastEvent::SelectionActionFailed(format!(
                                    "Could not recover published comments: {error}"
                                )));
                                needs_draw = true;
                                continue;
                            }
                            app.set_review_sync_status(Some(request.action));
                            review_sync_pull_stats = None;
                            let comments = match request.action {
                                ReviewSyncAction::Push => comments_to_push(app),
                                ReviewSyncAction::Pull | ReviewSyncAction::Sync => Some(Vec::new()),
                            };
                            review_sync_worker = comments.map(|comments| {
                                remote_sync::spawn(request.action, context, comments)
                            });
                        }
                        Err(error) => {
                            app.notify(ToastEvent::SelectionActionFailed(error.to_string()))
                        }
                    }
                }
                needs_draw = true;
                continue;
            }
            match request.remote {
                None => match review_remote_options() {
                    Ok(remotes) if remotes.is_empty() => app.notify(
                        ToastEvent::SelectionActionFailed("No Git remotes found".to_string()),
                    ),
                    Ok(remotes) if remotes.len() == 1 => app.request_review_sync_action(
                        request.action,
                        remotes.first().map(|remote| remote.name.clone()),
                    ),
                    Ok(remotes) => app.open_review_remote_picker(request.action, remotes),
                    Err(error) => app.notify(ToastEvent::SelectionActionFailed(format!(
                        "Sync failed: {error}"
                    ))),
                },
                Some(_) if review_sync_worker.is_some() => {
                    app.notify(ToastEvent::SelectionActionFailed(
                        "Review sync is already running".to_string(),
                    ));
                }
                Some(remote) => {
                    app.set_review_sync_status(Some(request.action));
                    review_sync_pull_stats = None;
                    let target = app.review_pull_request_lookup_target(Some(&remote));
                    review_sync_worker = match request.action {
                        ReviewSyncAction::Push => comments_to_push(app).map(|comments| {
                            let journal = remote_sync::push_journal(app);
                            spawn_review_push_request_worker(
                                request.action,
                                target,
                                remote,
                                comments,
                                journal,
                            )
                        }),
                        ReviewSyncAction::Pull | ReviewSyncAction::Sync => {
                            Some(spawn_review_pull_worker(request.action, target, remote))
                        }
                    };
                }
            }
            needs_draw = true;
        }

        if app.open_dashboard {
            app.open_dashboard = false;
            if !oyo_core::git::is_git_repo(&std::env::current_dir().unwrap_or_default()) {
                app.notify(ToastEvent::SelectionActionFailed(
                    "Commit history requires a local checkout".to_owned(),
                ));
                needs_draw = true;
                continue;
            }
            if let Err(error) = app.save_review_for_switch() {
                app.notify(ToastEvent::SelectionActionFailed(error.to_string()));
                needs_draw = true;
                continue;
            }
            let runtime = HistoryRuntime {
                config,
                args,
                light: app.theme_is_light,
                theme_name: app.ui_theme_name.as_deref(),
                remote: Some(RemoteOpenContext::from_app(app)),
            };
            match run_commit_picker(
                terminal,
                &runtime,
                match args.command {
                    Some(Command::Log { limit }) => limit,
                    _ => 200,
                },
                (!app.is_remote_session()).then_some(input_mode),
                Some(&app.theme),
                dashboard_state,
                &mut app.menu_bar,
            )? {
                HistoryOutcome::Cancel => {
                    needs_draw = true;
                    continue;
                }
                HistoryOutcome::Quit => {
                    app.request_quit();
                    needs_draw = true;
                    continue;
                }
                HistoryOutcome::Selected(selection) => {
                    *menu_bar = app.menu_bar;
                    return Ok(AppExit::HistorySelection(history_input(selection)));
                }
                HistoryOutcome::Remote {
                    app: mut replacement,
                    ..
                } => {
                    if let Some(session) = control_session.as_mut() {
                        session.preempt(app);
                    }
                    review_sync_worker = None;
                    review_sync_pull_stats = None;
                    review_pr_lookup_worker = None;
                    replacement.retain_review_hook_warnings(app.take_review_hook_warnings());
                    replacement
                        .set_control_session_name(app.control_session_name().map(str::to_owned));
                    *app = *replacement;
                    needs_draw = true;
                    continue;
                }
            }
        }
        if app.should_quit {
            return Ok(AppExit::Quit);
        }
    }
}

fn coalesce_key_repeats(
    first: KeyEvent,
    pending_event: &mut Option<Event>,
) -> std::io::Result<usize> {
    let mut count = 1usize;
    let same_key = |next: &KeyEvent| next.code == first.code && next.modifiers == first.modifiers;
    while input_event_poll(Duration::from_millis(0))? {
        let next = input_event_read()?;
        match next {
            Event::Key(key)
                if same_key(&key)
                    && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
            {
                count += 1;
            }
            _ => {
                *pending_event = Some(next);
                break;
            }
        }
    }
    Ok(count)
}

fn toast_mouse_button(kind: MouseEventKind) -> Option<crate::toasts::ToastMouseButton> {
    match kind {
        MouseEventKind::Down(MouseButton::Left) => Some(crate::toasts::ToastMouseButton::Left),
        MouseEventKind::Down(MouseButton::Right) => Some(crate::toasts::ToastMouseButton::Right),
        _ => None,
    }
}

/// Progress of a char stream toward matching the tail of an SGR mouse report
/// (`[<button;column;rowM` or `m` — everything after the sequence's ESC byte).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SgrFragmentState {
    Invalid,
    Incomplete,
    Complete,
}

fn sgr_mouse_fragment_state(fragment: &str) -> SgrFragmentState {
    let mut chars = fragment.chars();
    for expected in ['[', '<'] {
        match chars.next() {
            None => return SgrFragmentState::Incomplete,
            Some(ch) if ch == expected => {}
            Some(_) => return SgrFragmentState::Invalid,
        }
    }
    for section in 0..3usize {
        let is_last_section = section == 2;
        let mut digits = 0usize;
        loop {
            match chars.next() {
                None => return SgrFragmentState::Incomplete,
                Some(ch) if ch.is_ascii_digit() => {
                    digits += 1;
                    if digits > 4 {
                        return SgrFragmentState::Invalid;
                    }
                }
                Some(';') if !is_last_section && digits > 0 => break,
                Some('M' | 'm') if is_last_section && digits > 0 => {
                    return if chars.next().is_none() {
                        SgrFragmentState::Complete
                    } else {
                        SgrFragmentState::Invalid
                    };
                }
                Some(_) => return SgrFragmentState::Invalid,
            }
        }
    }
    SgrFragmentState::Incomplete
}

// When a fast wheel flood splits a terminal write right after a mouse
// sequence's ESC byte, crossterm reports a bare Esc key and then delivers the
// remaining bytes as plain character keys ("[<64;40;20M" = prev-file, comment,
// count keys...). After a bare Esc, wait briefly for those characters and
// swallow the whole run when they spell out a mouse report; no human can type
// it that fast, so real input is never eaten.
const SGR_FRAGMENT_FIRST_CHAR_WAIT: Duration = Duration::from_millis(40);
const SGR_FRAGMENT_NEXT_CHAR_WAIT: Duration = Duration::from_millis(5);

thread_local! {
    static REPLAYED_INPUT_EVENTS: std::cell::RefCell<std::collections::VecDeque<Event>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

fn input_event_poll(timeout: Duration) -> std::io::Result<bool> {
    if REPLAYED_INPUT_EVENTS.with(|queue| !queue.borrow().is_empty()) {
        return Ok(true);
    }
    event::poll(timeout)
}

fn input_event_read() -> std::io::Result<Event> {
    loop {
        let replayed = REPLAYED_INPUT_EVENTS.with(|queue| queue.borrow_mut().pop_front());
        if let Some(event) = replayed {
            return Ok(event);
        }
        let event = event::read()?;
        if is_bare_escape_key(&event) && swallow_sgr_mouse_fragment()? {
            continue;
        }
        return Ok(event);
    }
}

fn is_bare_escape_key(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key)
            if key.code == KeyCode::Esc
                && key.modifiers.is_empty()
                && matches!(key.kind, KeyEventKind::Press)
    )
}

fn sgr_fragment_char(event: &Event) -> Option<char> {
    match event {
        Event::Key(key)
            if matches!(key.kind, KeyEventKind::Press)
                && key.modifiers.difference(KeyModifiers::SHIFT).is_empty() =>
        {
            match key.code {
                KeyCode::Char(ch) => Some(ch),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Returns true when a complete SGR mouse report fragment followed the bare
/// Esc and was dropped. Otherwise replays whatever was consumed, in order.
fn swallow_sgr_mouse_fragment() -> std::io::Result<bool> {
    let mut consumed: Vec<Event> = Vec::new();
    let mut fragment = String::new();
    let mut wait = SGR_FRAGMENT_FIRST_CHAR_WAIT;
    loop {
        if !event::poll(wait)? {
            break;
        }
        let event = event::read()?;
        let Some(ch) = sgr_fragment_char(&event) else {
            consumed.push(event);
            break;
        };
        consumed.push(event);
        fragment.push(ch);
        match sgr_mouse_fragment_state(&fragment) {
            SgrFragmentState::Complete => return Ok(true),
            SgrFragmentState::Invalid => break,
            SgrFragmentState::Incomplete => {}
        }
        wait = SGR_FRAGMENT_NEXT_CHAR_WAIT;
    }
    REPLAYED_INPUT_EVENTS.with(|queue| queue.borrow_mut().extend(consumed));
    Ok(false)
}

fn schedule_mouse_scroll_draw(
    needs_draw: &mut bool,
    scroll_draw_pending: &mut bool,
    last_scroll_draw: Instant,
) {
    *scroll_draw_pending = true;
    *needs_draw = last_scroll_draw.elapsed() >= MOUSE_SCROLL_FRAME;
}

fn is_mouse_scroll_event(event: &Event) -> bool {
    matches!(event, Event::Mouse(mouse) if mouse_scroll_delta(mouse.kind).is_some()
        || mouse_horizontal_scroll_delta(mouse.kind, mouse.modifiers).is_some())
}

fn mouse_horizontal_scroll_delta(kind: MouseEventKind, modifiers: KeyModifiers) -> Option<isize> {
    match kind {
        MouseEventKind::ScrollLeft => Some(-1),
        MouseEventKind::ScrollRight => Some(1),
        MouseEventKind::ScrollUp if modifiers.contains(KeyModifiers::SHIFT) => Some(-1),
        MouseEventKind::ScrollDown if modifiers.contains(KeyModifiers::SHIFT) => Some(1),
        _ => None,
    }
}

fn mouse_scroll_delta(kind: MouseEventKind) -> Option<isize> {
    match kind {
        MouseEventKind::ScrollUp => Some(-1),
        MouseEventKind::ScrollDown => Some(1),
        _ => None,
    }
}

fn collect_mouse_scroll_delta(
    kind: MouseEventKind,
    pending_event: &mut Option<Event>,
    read_until: Instant,
) -> std::io::Result<isize> {
    let mut reads = 1usize;
    let mut delta = mouse_scroll_delta(kind).unwrap_or(0);
    let direction = delta.signum();
    while reads < MAX_COALESCED_MOUSE_SCROLL_READS {
        let timeout = read_until
            .checked_duration_since(Instant::now())
            .unwrap_or_default();
        if !input_event_poll(timeout)? {
            break;
        }
        let next = input_event_read()?;
        match next {
            Event::Mouse(mouse) => {
                if let Some(next_delta) = mouse_scroll_delta(mouse.kind) {
                    if next_delta.signum() != direction {
                        *pending_event = Some(Event::Mouse(mouse));
                        break;
                    }
                    reads = reads.saturating_add(1);
                    delta = delta.saturating_add(next_delta);
                } else {
                    *pending_event = Some(Event::Mouse(mouse));
                    break;
                }
            }
            _ => {
                *pending_event = Some(next);
                break;
            }
        }
    }
    Ok(delta)
}

fn mouse_scroll_action_cap(target: MouseScrollTarget) -> Option<isize> {
    match target {
        MouseScrollTarget::Diff => None,
        MouseScrollTarget::CommandPalette
        | MouseScrollTarget::FileSearch
        | MouseScrollTarget::ReviewGrep
        | MouseScrollTarget::FilePanel
        | MouseScrollTarget::Step => Some(MAX_DISCRETE_MOUSE_SCROLL_ACTIONS_PER_FRAME),
    }
}

fn clamp_mouse_scroll_delta(target: MouseScrollTarget, delta: isize) -> isize {
    if let Some(cap) = mouse_scroll_action_cap(target) {
        delta.clamp(-cap, cap)
    } else {
        delta
    }
}

fn blocks_mouse_scroll(
    blocked: Option<BlockedMouseScroll>,
    target: MouseScrollTarget,
    delta: isize,
) -> bool {
    delta != 0
        && blocked.is_some_and(|block| block.target == target && block.direction == delta.signum())
}

/// Trackpad flicks keep emitting momentum wheel events long after the finger
/// left, and the terminal gives no phase info to tell them apart from real
/// input. Mimic what native scroll views do: a direction reversal starts a new
/// gesture that cancels the old one, so events in the old direction are
/// treated as the momentum tail and swallowed while their stream stays
/// continuous.
///
/// Two safeguards keep deliberate input out of the suppression: only a flick
/// can leave a tail, so a reversal after gentle scrolling arms nothing; and a
/// tail streams straight through the reversal, so it must show up within the
/// short latch window right after the flip or suppression disarms. Together
/// they keep quick wiggles (whose legs are at least ~100ms apart) fully
/// responsive. Once latched, a gap in the stream means the tail ended and the
/// direction is real input again; a hard cap guarantees a deliberate sustained
/// scroll is never eaten for long.
fn cancels_momentum_scroll(
    momentum: &mut Option<SuppressedMouseScroll>,
    runs: &MouseScrollRuns,
    target: MouseScrollTarget,
    delta: isize,
    now: Instant,
) -> bool {
    if delta == 0 {
        return false;
    }
    if let Some(current) = *momentum {
        if current.target == target && now < current.expires_at {
            if delta.signum() == current.direction {
                *momentum = Some(SuppressedMouseScroll {
                    expires_at: (now + MOUSE_SCROLL_MOMENTUM_CONTINUITY).min(current.hard_deadline),
                    ..current
                });
                return true;
            }
            return false;
        }
        *momentum = None;
    }
    let opposite_direction = -delta.signum();
    let opposite_run = runs
        .get(opposite_direction)
        .filter(|run| run.is_live(target, now) && run.is_flick());
    if let Some(opposite) = opposite_run {
        // Only the older of two interleaved streams can be a momentum tail;
        // if our own direction's run predates the opposite one, the opposite
        // stream is the user's counter-scroll, not leftover momentum.
        let own_run_is_older = runs
            .get(delta.signum())
            .is_some_and(|run| run.is_live(target, now) && run.started_at < opposite.started_at);
        if !own_run_is_older {
            *momentum = Some(SuppressedMouseScroll {
                target,
                direction: opposite_direction,
                expires_at: now + MOUSE_SCROLL_MOMENTUM_LATCH,
                hard_deadline: now + MOUSE_SCROLL_SUPPRESSION_CAP,
            });
        }
    }
    false
}

fn update_mouse_scroll_block(
    blocked: &mut Option<BlockedMouseScroll>,
    applied: Option<PendingMouseScroll>,
    scroll_before: usize,
    scroll_after: usize,
) {
    let Some(scroll) = applied else {
        return;
    };
    if scroll.target != MouseScrollTarget::Diff || scroll.delta == 0 {
        return;
    }
    if scroll_before == scroll_after {
        *blocked = Some(BlockedMouseScroll {
            target: scroll.target,
            direction: scroll.delta.signum(),
        });
    } else {
        *blocked = None;
    }
}

fn push_pending_mouse_scroll(
    pending: &mut Option<PendingMouseScroll>,
    target: MouseScrollTarget,
    delta: isize,
) -> Option<PendingMouseScroll> {
    if delta == 0 {
        return None;
    }
    let Some(current) = pending.as_mut() else {
        *pending = Some(PendingMouseScroll {
            target,
            delta: clamp_mouse_scroll_delta(target, delta),
        });
        return None;
    };
    if current.target != target {
        let old = pending.take();
        *pending = Some(PendingMouseScroll {
            target,
            delta: clamp_mouse_scroll_delta(target, delta),
        });
        return old;
    }
    if current.delta.signum() != delta.signum() {
        current.delta = clamp_mouse_scroll_delta(target, delta);
    } else {
        current.delta = clamp_mouse_scroll_delta(target, current.delta.saturating_add(delta));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn queue_mouse_scroll(
    app: &mut App,
    target: MouseScrollTarget,
    kind: MouseEventKind,
    pending_event: &mut Option<Event>,
    pending: &mut Option<PendingMouseScroll>,
    blocked: &mut Option<BlockedMouseScroll>,
    momentum: &mut Option<SuppressedMouseScroll>,
    scroll_runs: &mut MouseScrollRuns,
    last_scroll_draw: Instant,
) -> std::io::Result<bool> {
    let delta =
        collect_mouse_scroll_delta(kind, pending_event, last_scroll_draw + MOUSE_SCROLL_FRAME)?;
    let now = Instant::now();
    let swallowed = cancels_momentum_scroll(momentum, scroll_runs, target, delta, now);
    // Swallowed momentum still counts toward its run so the tail's flick
    // status survives while user events interleave with it.
    scroll_runs.record(target, delta, now);
    if swallowed {
        return Ok(false);
    }
    if blocks_mouse_scroll(*blocked, target, delta) {
        return Ok(false);
    }
    if delta != 0 {
        *blocked = None;
    }
    if let Some(scroll) = push_pending_mouse_scroll(pending, target, delta) {
        apply_mouse_scroll(app, scroll);
    }
    Ok(true)
}

fn apply_pending_mouse_scroll(app: &mut App, pending: &mut Option<PendingMouseScroll>) -> bool {
    let Some(scroll) = pending.take() else {
        return false;
    };
    apply_mouse_scroll(app, scroll);
    true
}

fn apply_mouse_scroll(app: &mut App, scroll: PendingMouseScroll) {
    let delta = scroll.delta;
    if delta == 0 {
        return;
    }
    match scroll.target {
        MouseScrollTarget::CommandPalette => {
            if app.command_palette_active() {
                app.move_command_palette_selection(delta);
            }
        }
        MouseScrollTarget::FileSearch => {
            if app.file_search_active() {
                app.move_file_search_selection(delta);
            }
        }
        MouseScrollTarget::ReviewGrep => {
            if app.review_grep_active() {
                app.move_review_grep_selection(delta);
            }
        }
        MouseScrollTarget::FilePanel | MouseScrollTarget::Step | MouseScrollTarget::Diff => {
            app.clear_diff_selection();
            for _ in 0..delta.unsigned_abs() {
                match scroll.target {
                    MouseScrollTarget::FilePanel if delta < 0 => app.scroll_file_panel_up(),
                    MouseScrollTarget::FilePanel => app.scroll_file_panel_down(),
                    MouseScrollTarget::Step
                        if delta < 0 && app.stepping && app.current_file_diff_ready() =>
                    {
                        app.prev_step();
                    }
                    MouseScrollTarget::Step if app.stepping && app.current_file_diff_ready() => {
                        app.next_step();
                    }
                    MouseScrollTarget::Diff if delta < 0 => app.scroll_up(),
                    MouseScrollTarget::Diff => app.scroll_down(),
                    _ => {}
                }
            }
        }
    }
}

fn history_input(selection: DashboardSelection) -> InputMode {
    match selection {
        DashboardSelection::Uncommitted => InputMode::GitUncommitted,
        DashboardSelection::Staged => InputMode::GitStaged,
        DashboardSelection::Range { from, to } => InputMode::GitRange { from, to },
    }
}

enum HistoryOutcome {
    Cancel,
    Quit,
    Selected(DashboardSelection),
    Remote { url: String, app: Box<App> },
}

struct HistoryRuntime<'a> {
    config: &'a std::sync::Arc<config::Config>,
    args: &'a std::sync::Arc<Args>,
    light: bool,
    theme_name: Option<&'a str>,
    remote: Option<RemoteOpenContext>,
}

fn run_dashboard<B: Backend>(
    terminal: &mut Terminal<B>,
    dashboard: &mut Dashboard,
    runtime: &HistoryRuntime<'_>,
) -> Result<HistoryOutcome> {
    let tick_rate = Duration::from_millis(100);
    let mut needs_draw = true;
    let mut paste = RemotePaste::default();

    loop {
        paste.set(dashboard.remote_open.is_some())?;
        let mut context = runtime.remote.clone().unwrap_or_else(|| RemoteOpenContext {
            view_mode: resolve_view_mode(runtime.args.view, runtime.config),
            speed: if runtime.args.speed != 200 {
                runtime.args.speed
            } else {
                runtime.config.playback.speed
            },
            theme: dashboard.theme().clone(),
            light: runtime.light,
            theme_name: runtime.theme_name.map(str::to_owned),
            menu_bar: dashboard.menu_bar,
        });
        context.menu_bar = dashboard.menu_bar;
        let remote_url = dashboard
            .remote_open
            .as_ref()
            .map(|entry| entry.text.trim().to_owned())
            .unwrap_or_default();
        if let Some(app) = poll_remote_candidate(
            &mut dashboard.remote_open,
            &context,
            runtime.config,
            runtime.args,
            || Ok(()),
        ) {
            return Ok(HistoryOutcome::Remote {
                url: remote_url,
                app: Box::new(app),
            });
        }
        if dashboard.quit_requested {
            return Ok(HistoryOutcome::Quit);
        }
        if needs_draw {
            terminal
                .draw(|f| dashboard.draw(f))
                .map_err(|e| anyhow!("{e}"))?;
            needs_draw = false;
        }

        if !event::poll(tick_rate)? {
            needs_draw |= dashboard.tick() || dashboard.remote_open.is_some();
            continue;
        }

        needs_draw = true;
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if let Some(mut entry) = dashboard.remote_open.take() {
                    if !entry.handle_key(key, dashboard.keybindings_mut()) {
                        dashboard.remote_open = Some(entry);
                    }
                    continue;
                }
                if dashboard.menu.open.is_some() {
                    dashboard.handle_menu_key(key);
                    continue;
                }
                if !dashboard.filter_active()
                    && !dashboard.context_menu_open()
                    && !dashboard.keybindings_mut().dashboard_sequence_pending()
                {
                    match dashboard.keybindings_mut().dashboard_menu(key) {
                        Dispatch::Matched(crate::keybindings::GlobalAction::OpenMenu) => {
                            dashboard.open_menu(0);
                            continue;
                        }
                        Dispatch::Pending => continue,
                        _ => {}
                    }
                }
                let list_height =
                    dashboard.list_height(terminal.size().map_err(|e| anyhow!("{e}"))?.height);
                if dashboard.context_menu_open() {
                    dashboard.close_context_menu();
                    if key.code == KeyCode::Esc {
                        continue;
                    }
                }
                if dashboard.filter_active() {
                    match dashboard.keybindings_mut().dashboard_filter(key) {
                        Dispatch::Matched(DashboardFilterAction::Cancel) => {
                            dashboard.stop_filter();
                        }
                        Dispatch::Matched(DashboardFilterAction::Accept) => {
                            if let Some(selection) = dashboard.selection() {
                                return Ok(HistoryOutcome::Selected(selection));
                            }
                        }
                        Dispatch::Matched(DashboardFilterAction::Clear) => {
                            dashboard.clear_filter();
                        }
                        Dispatch::Matched(DashboardFilterAction::Backspace) => {
                            dashboard.pop_filter_char();
                        }
                        Dispatch::Matched(DashboardFilterAction::SelectNext) => {
                            dashboard.move_selection(1, list_height);
                        }
                        Dispatch::Matched(DashboardFilterAction::SelectPrev) => {
                            dashboard.move_selection(-1, list_height);
                        }
                        Dispatch::Matched(DashboardFilterAction::PageDown) => {
                            dashboard.page_down(list_height);
                        }
                        Dispatch::Matched(DashboardFilterAction::PageUp) => {
                            dashboard.page_up(list_height);
                        }
                        Dispatch::Matched(DashboardFilterAction::SelectFirst) => {
                            dashboard.select_first(list_height);
                        }
                        Dispatch::Matched(DashboardFilterAction::SelectLast) => {
                            dashboard.select_last(list_height);
                        }
                        Dispatch::Pending => {}
                        Dispatch::Unmatched => {
                            if let Some(ch) = printable_dashboard_char(key) {
                                dashboard.push_filter_char(ch);
                            }
                        }
                    }
                    continue;
                }
                match dashboard.keybindings_mut().dashboard(key) {
                    Dispatch::Matched(DashboardAction::Cancel) => {
                        return Ok(HistoryOutcome::Cancel)
                    }
                    Dispatch::Matched(DashboardAction::Quit) => return Ok(HistoryOutcome::Quit),
                    Dispatch::Matched(DashboardAction::StartFilter) => {
                        dashboard.start_filter();
                    }
                    Dispatch::Matched(DashboardAction::ClearPin) => {
                        dashboard.clear_pin();
                    }
                    Dispatch::Matched(DashboardAction::TogglePin) => {
                        dashboard.toggle_hovered_pin();
                    }
                    Dispatch::Matched(DashboardAction::SelectHovered) => {
                        dashboard.select_hovered();
                    }
                    Dispatch::Matched(DashboardAction::Accept) => {
                        if let Some(selection) = dashboard.selection() {
                            return Ok(HistoryOutcome::Selected(selection));
                        }
                    }
                    Dispatch::Matched(DashboardAction::SelectNext) => {
                        dashboard.move_selection(1, list_height);
                    }
                    Dispatch::Matched(DashboardAction::SelectPrev) => {
                        dashboard.move_selection(-1, list_height);
                    }
                    Dispatch::Matched(DashboardAction::PageDown) => {
                        dashboard.page_down(list_height);
                    }
                    Dispatch::Matched(DashboardAction::PageUp) => {
                        dashboard.page_up(list_height);
                    }
                    Dispatch::Matched(DashboardAction::SelectFirst) => {
                        dashboard.select_first(list_height);
                    }
                    Dispatch::Matched(DashboardAction::SelectLast) => {
                        dashboard.select_last(list_height);
                    }
                    Dispatch::Pending | Dispatch::Unmatched => {}
                }
            }
            Event::Resize(_, _) => {
                dashboard.menu.clear_geometry();
                if let Some(entry) = &mut dashboard.remote_open {
                    entry.footer_hits.clear();
                }
            }
            Event::Paste(text) => {
                if let Some(entry) = &mut dashboard.remote_open {
                    entry.insert(&text);
                }
            }
            Event::Mouse(mouse) if dashboard.remote_open.is_some() => {
                if let Some(action) = dashboard.remote_open.as_ref().unwrap().mouse_action(mouse) {
                    if dashboard
                        .remote_open
                        .as_mut()
                        .unwrap()
                        .handle_action(action)
                    {
                        dashboard.remote_open = None;
                    }
                    dashboard.keybindings_mut().clear_sequence();
                }
            }
            Event::Mouse(mouse) => {
                if dashboard.handle_menu_mouse(mouse) {
                    continue;
                }
                let list_height =
                    dashboard.list_height(terminal.size().map_err(|e| anyhow!("{e}"))?.height);
                if dashboard.context_menu_open() {
                    match mouse.kind {
                        MouseEventKind::Down(MouseButton::Left) => {
                            match dashboard.handle_context_menu_click(mouse.column, mouse.row) {
                                Some(DashboardContextMenuResult::Open(selection)) => {
                                    return Ok(HistoryOutcome::Selected(selection));
                                }
                                Some(DashboardContextMenuResult::Handled) => {}
                                None => {}
                            }
                            continue;
                        }
                        MouseEventKind::Down(MouseButton::Right) => {
                            if !dashboard.open_context_menu(mouse.column, mouse.row) {
                                dashboard.close_context_menu();
                            }
                            continue;
                        }
                        MouseEventKind::Moved => {
                            if !dashboard.update_context_menu_hover(mouse.column, mouse.row) {
                                needs_draw = false;
                            }
                            continue;
                        }
                        MouseEventKind::ScrollUp
                        | MouseEventKind::ScrollDown
                        | MouseEventKind::ScrollLeft
                        | MouseEventKind::ScrollRight => {
                            dashboard.close_context_menu();
                            continue;
                        }
                        _ => {}
                    }
                }
                dashboard.update_hover(mouse.column, mouse.row);
                match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        dashboard.move_selection(-3, list_height);
                        dashboard.update_hover(mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollDown => {
                        dashboard.move_selection(3, list_height);
                        dashboard.update_hover(mouse.column, mouse.row);
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if dashboard.handle_filter_mouse_down(mouse.column, mouse.row) {
                            continue;
                        }
                        if let Some(action) = dashboard.footer_action_at(mouse.column, mouse.row) {
                            match action {
                                DashboardAction::Quit => return Ok(HistoryOutcome::Quit),
                                DashboardAction::Accept => {
                                    if let Some(selection) = dashboard.selection() {
                                        return Ok(HistoryOutcome::Selected(selection));
                                    }
                                }
                                DashboardAction::TogglePin => dashboard.toggle_hovered_pin(),
                                DashboardAction::SelectHovered => {
                                    dashboard.select_hovered();
                                }
                                DashboardAction::ClearPin => dashboard.clear_pin(),
                                _ => {}
                            }
                            continue;
                        }
                        if mouse.modifiers.contains(KeyModifiers::CONTROL) {
                            dashboard.toggle_pin_at_mouse(mouse.column, mouse.row);
                            continue;
                        }
                        if dashboard.select_at_mouse(mouse.column, mouse.row).is_some() {
                            if let Some(selection) = dashboard.selection() {
                                return Ok(HistoryOutcome::Selected(selection));
                            }
                        }
                    }
                    MouseEventKind::Down(MouseButton::Right) => {
                        dashboard.open_context_menu(mouse.column, mouse.row);
                    }
                    MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left) => {}
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn printable_dashboard_char(key: KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(ch)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            Some(ch)
        }
        _ => None,
    }
}

fn dashboard_selection_for_input(input_mode: &InputMode) -> Option<DashboardSelection> {
    match input_mode {
        InputMode::GitUncommitted => Some(DashboardSelection::Uncommitted),
        InputMode::GitStaged => Some(DashboardSelection::Staged),
        InputMode::GitRange { from, to } => Some(DashboardSelection::Range {
            from: from.clone(),
            to: to.clone(),
        }),
        _ => None,
    }
}

fn run_commit_picker<B: Backend>(
    terminal: &mut Terminal<B>,
    runtime: &HistoryRuntime<'_>,
    limit: usize,
    initial: Option<&InputMode>,
    theme_override: Option<&config::ResolvedTheme>,
    previous: &mut Option<DashboardState>,
    menu_bar: &mut bool,
) -> Result<HistoryOutcome> {
    let config = runtime.config;
    let light_mode = runtime.light;
    let cwd = std::env::current_dir().unwrap_or_default();
    if !oyo_core::git::is_git_repo(&cwd) {
        anyhow::bail!("Not in a git repository.");
    }

    let repo_root =
        oyo_core::git::get_repo_root(&cwd).context("Failed to get git repository root")?;
    let branch = oyo_core::git::get_current_branch(&repo_root).ok();
    let commits =
        oyo_core::git::get_recent_commits(&repo_root, limit).context("Failed to get commits")?;
    let working_changes = oyo_core::git::get_uncommitted_changes(&repo_root)
        .context("Failed to get uncommitted changes")?;
    let staged_changes =
        oyo_core::git::get_staged_changes(&repo_root).context("Failed to get staged changes")?;

    let theme = theme_override
        .cloned()
        .unwrap_or_else(|| config.ui.theme.resolve(light_mode));
    let time_format = TimeFormatter::new(&config.ui.time);
    let mut dashboard = Dashboard::new(DashboardConfig {
        repo_root,
        branch,
        commits,
        working_files: working_changes.len(),
        staged_files: staged_changes.len(),
        theme,
        primary_marker: config.ui.primary_marker.clone(),
        extent_marker: config.ui.extent_marker_left().to_string(),
        time_format,
        keybindings: Keybindings::from_config(&config.keybindings),
    });
    if let Some(selection) = initial
        .and_then(dashboard_selection_for_input)
        .or_else(|| previous.as_ref().map(|state| state.selection().clone()))
    {
        dashboard.restore_selection(&selection, previous.as_ref());
    }

    dashboard.menu_bar = *menu_bar;
    let outcome = run_dashboard(terminal, &mut dashboard, runtime)?;
    *menu_bar = dashboard.menu_bar;
    *previous = dashboard.state();
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::{
        basic_review_target_metadata, blocks_mouse_scroll, build_jj_diff, cancels_momentum_scroll,
        canonical_review_target, carry_control_session_name, clean_issue_provider_link,
        clean_provider_link, combine_review_targets, config, dedupe_review_log_entries,
        default_review_remote, detect_input_mode, detect_input_mode_in, gh_pr_with, git_output,
        git_ref_input_mode, github_canonical_repo_with, github_comment_to_review_comment,
        github_repo_endpoint, github_review_to_review_comment, gitlab,
        ignore_github_delete_not_found, insert_review_thread_states, jj_bookmark_revset,
        jj_bookmarks_for_rev_in, jj_summary_paths, jj_target_metadata_in, local_pr_review_metadata,
        metadata_matches_target, mouse_horizontal_scroll_delta, normalize_jj_revision,
        parse_jj_git_remotes, parse_range, parse_remote_url, parse_sync_args, provider_revision,
        push_pending_mouse_scroll, push_review_comments_to_provider_with,
        push_review_comments_to_provider_with_ops, render_editor_args, resolve_control_target,
        resolve_view_mode, review_author_from_cli, review_comments_json_value,
        review_pr_target_metadata, review_provider_for_configured_host, review_remote,
        review_status_json_value, review_target_summary, run_editor_command, saved_pr_revision,
        set_review_pr_target_metadata, sgr_mouse_fragment_state, should_load_saved_review_fallback,
        sync_lookup_target_in, sync_pr_number, update_mouse_scroll_block, verify_pr_revision_head,
        write_editor_snapshot, Args, BlockedMouseScroll, Command, ControlTargetResolution,
        EditorSide, GhComment, GhCommentUser, GhIssueComment, GhPr, GhProviderComment, GhRepo,
        GhReview, GhReviewThreadsResponse, InputMode, MouseScrollRuns, MouseScrollTarget,
        PendingMouseScroll, ProviderPr, ProviderUser, ReviewCommand, ReviewCommentCommand,
        ReviewProviderKind, ReviewProviderPushOps, ReviewRemote, ReviewTargetMetadata,
        SgrFragmentState, MAX_DISCRETE_MOUSE_SCROLL_ACTIONS_PER_FRAME, MOUSE_SCROLL_FLICK_VOLUME,
        MOUSE_SCROLL_SUPPRESSION_CAP,
    };
    use crate::app::{
        review::{
            ReviewAnchor, ReviewComment, ReviewCommentFilter, ReviewProviderComment,
            ReviewPullRequestTarget, ReviewRange, ReviewSide, ReviewTargetKind,
        },
        App, ViewMode,
    };
    use anyhow::{anyhow, Context as _, Result};
    use clap::Parser;
    use crossterm::event::{KeyModifiers, MouseEventKind};
    use oyo_core::MultiFileDiff;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command as ProcessCommand;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "oyo-main-test-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn test_jj(repo: &Path, args: &[&str]) {
        let output = ProcessCommand::new("jj")
            .current_dir(repo)
            .arg("-R")
            .arg(repo)
            .arg("--config")
            .arg("signing.behavior=\"drop\"")
            .args(args)
            .output()
            .expect("run jj");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn test_github_remote(repo: &str) -> ReviewRemote {
        ReviewRemote {
            name: "origin".to_string(),
            provider: ReviewProviderKind::GitHub,
            host: "github.com".to_string(),
            repo: repo.to_string(),
        }
    }

    pub(crate) fn test_provider_pr() -> ProviderPr {
        ProviderPr {
            provider: ReviewProviderKind::GitHub,
            remote: "origin".to_string(),
            host: "github.com".to_string(),
            repo: "owner/repo".to_string(),
            number: 7,
            title: "PR".to_string(),
            url: "https://github.com/owner/repo/pull/7".to_string(),
            base_branch: "main".to_string(),
            head_branch: "feature".to_string(),
            base_commit: "base".to_string(),
            start_commit: None,
            head_commit: "head".to_string(),
        }
    }

    fn test_gitlab_pr() -> ProviderPr {
        ProviderPr {
            provider: ReviewProviderKind::GitLab,
            remote: "origin".to_string(),
            host: "gitlab.com".to_string(),
            repo: "group/sub/repo".to_string(),
            number: 1,
            title: "MR".to_string(),
            url: "https://gitlab.com/group/sub/repo/-/merge_requests/1".to_string(),
            base_branch: "main".to_string(),
            head_branch: "feature".to_string(),
            base_commit: "base".to_string(),
            start_commit: Some("start".to_string()),
            head_commit: "head".to_string(),
        }
    }

    fn sync_comment(
        id: u64,
        api_kind: &str,
        thread_id: Option<&str>,
        remote_resolved: Option<bool>,
        resolved: bool,
    ) -> ReviewComment {
        ReviewComment {
            local_key: crate::app::review::new_review_local_key(),
            pending_snapshot: None,
            resolution_snapshot: None,
            id,
            anchor: ReviewAnchor {
                file_index: 0,
                file_path: "file.rs".to_string(),
                kind: ReviewTargetKind::Line,
                side: Some(ReviewSide::New),
                old_range: None,
                new_range: Some(ReviewRange { start: 1, end: 1 }),
                hunk_id: None,
                display_idx_hint: None,
                anchor_key: format!("line-{id}"),
                snapshot: None,
            },
            body: format!("comment {id}"),
            author: None,
            can_edit: false,
            resolved,
            outdated: false,
            reanchored: false,
            deleted: false,
            provider: Some(ReviewProviderComment {
                provider: "github".to_string(),
                remote: "origin".to_string(),
                repo: "owner/repo".to_string(),
                pr_number: 7,
                comment_id: id.to_string(),
                in_reply_to_id: None,
                thread_id: thread_id.map(str::to_string),
                thread_resolved: remote_resolved,
                resolved_dirty: false,
                author_username: Some("reviewer".to_string()),
                pr_title: Some("PR".to_string()),
                pr_url: Some("https://github.com/owner/repo/pull/7".to_string()),
                api_kind: api_kind.to_string(),
                sync_state: "clean".to_string(),
            }),
            in_reply_to: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn remote_preparation_save_failure_retains_editable_url_without_replacement() {
        let diff = oyo_core::MultiFileDiff::from_file_pair(
            "file".into(),
            "file".into(),
            "old\n".into(),
            "new\n".into(),
        );
        let app = crate::app::App::new(diff, crate::app::ViewMode::UnifiedPane, 0, false, None);
        let context = super::RemoteOpenContext::from_app(&app);
        let mut remote = crate::app::remote_open::RemoteOpen::new();
        remote.text = "https://github.com/o/r/pull/1".into();
        remote.phase = crate::app::remote_open::RemoteOpenPhase::Preparing(Box::new(app));
        let mut slot = Some(remote);
        let config = std::sync::Arc::new(crate::config::Config::default());
        let args = std::sync::Arc::new(<super::Args as clap::Parser>::parse_from(["oy"]));
        let result = super::poll_remote_candidate(&mut slot, &context, &config, &args, || {
            anyhow::bail!("save failed")
        });
        assert!(result.is_none());
        assert_eq!(slot.as_ref().unwrap().text, "https://github.com/o/r/pull/1");
        assert_eq!(slot.as_ref().unwrap().error(), Some("save failed"));
        assert!(!slot.as_ref().unwrap().busy());
    }

    #[test]
    fn remote_failure_requests_redraw_and_keeps_the_current_review() {
        let diff = || {
            oyo_core::MultiFileDiff::from_file_pair(
                "file".into(),
                "file".into(),
                "old\n".into(),
                "new\n".into(),
            )
        };
        let mut app =
            crate::app::App::new(diff(), crate::app::ViewMode::UnifiedPane, 0, false, None);
        let mut candidate =
            crate::app::App::new(diff(), crate::app::ViewMode::Split, 0, false, None);
        candidate.multi_diff.mark_diff_failed(0);
        app.start_remote_open();
        let entry = app.remote_open.as_mut().unwrap();
        entry.text = "https://github.com/o/r/pull/1".into();
        entry.phase = crate::app::remote_open::RemoteOpenPhase::Preparing(Box::new(candidate));
        let config = std::sync::Arc::new(crate::config::Config::default());
        let args = std::sync::Arc::new(<super::Args as clap::Parser>::parse_from(["oy"]));
        let (replacement, redraw) = super::poll_remote_open(&mut app, &config, &args);
        assert!(replacement.is_none());
        assert!(redraw);
        assert_eq!(app.view_mode, crate::app::ViewMode::UnifiedPane);
        assert!(app.remote_open.as_ref().unwrap().error().is_some());
        assert_eq!(
            app.remote_open.as_ref().unwrap().text,
            "https://github.com/o/r/pull/1"
        );
        let (replacement, redraw) = super::poll_remote_open(&mut app, &config, &args);
        assert!(replacement.is_none());
        assert!(!redraw);
    }

    #[test]
    fn configured_self_hosted_review_providers_are_detected() {
        assert_eq!(
            review_provider_for_configured_host("source.example.org", true, false),
            Some(ReviewProviderKind::Forgejo)
        );
        assert_eq!(
            review_provider_for_configured_host("git.example.org", false, true),
            Some(ReviewProviderKind::GitLab)
        );
        assert_eq!(
            review_provider_for_configured_host("git.example.org", false, false),
            None
        );
    }

    #[test]
    fn review_provider_uses_pr_or_mr_nouns() {
        assert_eq!(ReviewProviderKind::GitHub.short_review_noun(), "PR");
        assert_eq!(
            ReviewProviderKind::GitHub.long_review_noun(),
            "pull request"
        );
        assert_eq!(ReviewProviderKind::Forgejo.short_review_noun(), "PR");
        assert_eq!(
            ReviewProviderKind::Forgejo.long_review_noun(),
            "pull request"
        );
        assert_eq!(ReviewProviderKind::GitLab.short_review_noun(), "MR");
        assert_eq!(
            ReviewProviderKind::GitLab.long_review_noun(),
            "merge request"
        );
        assert_eq!(
            ReviewProviderKind::GitHub.long_review_noun_title(),
            "Pull request"
        );
        assert_eq!(
            ReviewProviderKind::GitLab.long_review_noun_title(),
            "Merge request"
        );
    }

    #[test]
    fn gitlab_remote_url_preserves_nested_group_path() {
        assert_eq!(
            parse_remote_url("git@gitlab.com:group/subgroup/repo.git"),
            Some(("gitlab.com".to_string(), "group/subgroup/repo".to_string()))
        );
        assert_eq!(
            parse_remote_url("ssh://git@github.com:22/cli/cli.git"),
            Some(("github.com".to_string(), "cli/cli".to_string()))
        );
        assert_eq!(
            parse_remote_url("https://someone@github.com/owner/repo.git"),
            Some(("github.com".to_string(), "owner/repo".to_string()))
        );
        assert_eq!(
            parse_remote_url("ssh://user@gitlab.com/group/project.git"),
            Some(("gitlab.com".to_string(), "group/project".to_string()))
        );
    }

    #[test]
    fn jj_remote_list_parses_ssh_https_and_multiple_remotes() {
        assert_eq!(
            parse_jj_git_remotes(
                "origin git@github.com:owner/repo.git\nupstream https://gitlab.com/group/repo.git\n"
            ),
            vec![
                (
                    "origin".to_string(),
                    "git@github.com:owner/repo.git".to_string()
                ),
                (
                    "upstream".to_string(),
                    "https://gitlab.com/group/repo.git".to_string()
                )
            ]
        );
    }

    #[test]
    fn review_remote_discovers_shared_git_remotes_from_secondary_jj_workspace() {
        if ProcessCommand::new("jj").arg("--version").output().is_err() {
            return;
        }
        let root = temp_path("secondary-jj-remote");
        let primary = root.join("primary");
        let secondary = root.join("secondary");
        fs::create_dir_all(&root).unwrap();
        let output = ProcessCommand::new("jj")
            .arg("git")
            .arg("init")
            .arg("--colocate")
            .arg(&primary)
            .output()
            .expect("init jj repo");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        test_jj(
            &primary,
            &[
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:owner/repo.git",
            ],
        );
        test_jj(&primary, &["workspace", "add", secondary.to_str().unwrap()]);
        assert!(!secondary.join(".git").exists());
        assert!(secondary.join(".jj").exists());
        assert!(git_output(&secondary, &["remote"]).is_err());

        assert_eq!(default_review_remote(&secondary).unwrap(), "origin");
        assert_eq!(
            parse_sync_args(&secondary, &["origin".to_string()]).unwrap(),
            (None, "origin".to_string())
        );
        let remote = review_remote(&secondary, Some("origin")).unwrap();
        assert_eq!(remote.name, "origin");
        assert_eq!(remote.provider, ReviewProviderKind::GitHub);
        assert_eq!(remote.host, "github.com");
        assert_eq!(remote.repo, "owner/repo");

        test_jj(&primary, &["git", "remote", "remove", "origin"]);
        test_jj(
            &primary,
            &[
                "git",
                "remote",
                "add",
                "upstream",
                "https://github.com/other/repo.git",
            ],
        );
        assert_eq!(default_review_remote(&secondary).unwrap(), "upstream");
        assert_eq!(review_remote(&secondary, None).unwrap().repo, "other/repo");

        test_jj(&primary, &["git", "remote", "remove", "upstream"]);
        assert_eq!(
            default_review_remote(&secondary).unwrap_err().to_string(),
            "No Git remote found."
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn plain_git_review_remote_still_uses_git() {
        let repo = temp_path("plain-git-remote");
        fs::create_dir_all(&repo).unwrap();
        git_output(&repo, &["init"]).unwrap();
        git_output(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/owner/repo.git",
            ],
        )
        .unwrap();
        let remote = review_remote(&repo, None).unwrap();
        assert_eq!(remote.name, "origin");
        assert_eq!(remote.repo, "owner/repo");
        fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn github_canonical_repo_drives_all_mutation_endpoints_and_provider_links() {
        let response: GhRepo = serde_json::from_value(serde_json::json!({
            "full_name": "new-owner/new-repo"
        }))
        .unwrap();
        let canonical = github_canonical_repo_with("old-owner/old-repo", |endpoint| {
            assert_eq!(endpoint, "repos/old-owner/old-repo");
            Ok(response)
        })
        .unwrap();
        let mut pr = test_provider_pr();
        pr.repo = canonical.clone();
        let endpoints = [
            github_repo_endpoint(&pr, format!("pulls/{}/comments", pr.number)),
            github_repo_endpoint(&pr, format!("pulls/{}/comments/10/replies", pr.number)),
            github_repo_endpoint(&pr, "pulls/comments/10"),
            github_repo_endpoint(&pr, "pulls/comments/10"),
            github_repo_endpoint(&pr, format!("issues/{}/comments", pr.number)),
            github_repo_endpoint(&pr, "issues/comments/20"),
            github_repo_endpoint(&pr, "issues/comments/20"),
        ];
        assert_eq!(endpoints.len(), 7);
        assert!(endpoints
            .iter()
            .all(|endpoint| endpoint.starts_with("repos/new-owner/new-repo/")));

        let user = GhCommentUser {
            login: "reviewer".to_string(),
            avatar_url: None,
        };
        let review = GhComment {
            commit_id: None,
            original_commit_id: None,
            id: 10,
            body: "Review".to_string(),
            path: "f.txt".to_string(),
            line: Some(1),
            original_line: None,
            side: Some("RIGHT".to_string()),
            in_reply_to_id: None,
            user: user.clone(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        let issue = GhIssueComment {
            id: 20,
            body: "Conversation".to_string(),
            user,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        assert_eq!(clean_provider_link(&pr, "me", &review).repo, canonical);
        assert_eq!(
            clean_issue_provider_link(&pr, "me", &issue).repo,
            "new-owner/new-repo"
        );

        let diff = MultiFileDiff::from_file_pair(
            PathBuf::from("file.rs"),
            PathBuf::from("file.rs"),
            "old\n".to_string(),
            "new\n".to_string(),
        );
        let mut app = App::new(diff, ViewMode::UnifiedPane, 0, false, None);
        app.set_review_persist_enabled(false);
        app.enable_review_mode();
        let old_id = app.upsert_provider_review_comment(sync_comment(
            10,
            "review",
            Some("thread"),
            Some(false),
            false,
        ));
        assert!(app.canonicalize_review_provider_repo("github", pr.number, "new-owner/new-repo"));
        let mut incoming = sync_comment(10, "review", Some("thread"), Some(false), false);
        incoming.provider.as_mut().unwrap().repo = "new-owner/new-repo".to_string();
        let canonical_id = app.upsert_provider_review_comment(incoming);
        assert_eq!(old_id, canonical_id);
        assert_eq!(app.review_comment_count(), 1);
    }

    #[test]
    fn github_pr_canonicalizes_repo_before_lookup() {
        let remote = test_github_remote("old-owner/old-repo");
        let canonicalized = std::cell::Cell::new(false);
        let pr = gh_pr_with(
            &remote,
            Some("feature"),
            |repo| {
                assert_eq!(repo, "old-owner/old-repo");
                canonicalized.set(true);
                Ok("new-owner/new-repo".to_string())
            },
            |args| {
                assert!(canonicalized.get());
                assert_eq!(args[2], "feature");
                assert_eq!(args[4], "github.com/new-owner/new-repo");
                Ok(GhPr {
                    number: 7,
                    title: "PR".to_string(),
                    url: "https://github.com/new-owner/new-repo/pull/7".to_string(),
                    base_ref_name: "main".to_string(),
                    head_ref_name: "feature".to_string(),
                    base_ref_oid: "base".to_string(),
                    head_ref_oid: "head".to_string(),
                })
            },
        )
        .unwrap();
        assert_eq!(pr.repo, "new-owner/new-repo");
    }

    #[test]
    fn github_pr_lookup_error_uses_canonical_repo() {
        let remote = test_github_remote("old-owner/old-repo");
        let error = gh_pr_with(
            &remote,
            Some("feature"),
            |_| Ok("new-owner/new-repo".to_string()),
            |_| Err(anyhow!("not found")),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("new-owner/new-repo"));
        assert!(!error.contains("old-owner/old-repo"));
    }

    #[test]
    fn github_canonical_repo_failure_stops_before_pr_lookup() {
        let remote = test_github_remote("old-owner/old-repo");
        let queried = std::cell::Cell::new(false);
        let result = gh_pr_with(
            &remote,
            Some("feature"),
            |_| Err(anyhow!("HTTP 500")),
            |_| {
                queried.set(true);
                unreachable!()
            },
        );
        assert!(result.is_err());
        assert!(!queried.get());
    }

    #[test]
    fn github_delete_treats_not_found_as_already_deleted() {
        assert!(ignore_github_delete_not_found(Err(anyhow!("gh: Not Found (HTTP 404)"))).is_ok());
        assert!(ignore_github_delete_not_found(Err(anyhow!(
            "gh: Internal Server Error (HTTP 500)"
        )))
        .is_err());
    }

    #[test]
    fn github_review_thread_graphql_maps_comment_ids() {
        let response: GhReviewThreadsResponse = serde_json::from_value(serde_json::json!({
            "data": {
                "repository": {
                    "pullRequest": {
                        "reviewThreads": {
                            "nodes": [{
                                "id": "PRRT_thread",
                                "isResolved": true,
                                "comments": { "nodes": [{ "fullDatabaseId": "42" }], "pageInfo": {"hasNextPage": false, "endCursor": null} }
                            }],
                            "pageInfo": { "hasNextPage": false, "endCursor": null }
                        }
                    }
                }
            }
        }))
        .unwrap();
        let mut states = std::collections::BTreeMap::new();
        insert_review_thread_states(
            &mut states,
            response.data.repository.pull_request.review_threads.nodes,
        );

        assert_eq!(states[&42].thread_id, "PRRT_thread");
        assert!(states[&42].resolved);
    }

    #[test]
    fn github_review_comment_imports_thread_and_resolved_state() {
        let diff = MultiFileDiff::from_file_pair(
            PathBuf::from("file.rs"),
            PathBuf::from("file.rs"),
            "old\n".to_string(),
            "new\n".to_string(),
        );
        let app = App::new(diff, ViewMode::UnifiedPane, 0, false, None);
        let comment = github_comment_to_review_comment(
            &app,
            &test_provider_pr(),
            "me",
            GhProviderComment {
                comment: GhComment {
                    commit_id: None,
                    original_commit_id: None,
                    id: 42,
                    body: "review".to_string(),
                    path: "file.rs".to_string(),
                    line: Some(1),
                    original_line: Some(1),
                    side: Some("RIGHT".to_string()),
                    in_reply_to_id: Some(41),
                    user: GhCommentUser {
                        login: "reviewer".to_string(),
                        avatar_url: None,
                    },
                    created_at: "2026-01-01T00:00:00Z".to_string(),
                    updated_at: "2026-01-01T00:00:00Z".to_string(),
                },
                thread_id: Some("PRRT_thread".to_string()),
                thread_resolved: Some(true),
            },
        )
        .unwrap();

        assert!(comment.resolved);
        let provider = comment.provider.unwrap();
        assert_eq!(provider.thread_id.as_deref(), Some("PRRT_thread"));
        assert_eq!(provider.thread_resolved, Some(true));
        assert_eq!(provider.in_reply_to_id.as_deref(), Some("41"));
        assert_eq!(provider.comment_id, "42");
        assert_eq!(provider.api_kind, "review");
        assert_eq!(provider.sync_state, "clean");
    }

    #[test]
    fn github_review_body_imports_as_read_only_conversation_comment_idempotently() {
        assert_eq!(super::github_review_state_label("COMMENTED"), "Commented");
        assert_eq!(super::github_review_state_label("APPROVED"), "Approved");
        assert_eq!(
            super::github_review_state_label("CHANGES_REQUESTED"),
            "Changes requested"
        );
        let diff = MultiFileDiff::from_file_pair(
            PathBuf::from("file.rs"),
            PathBuf::from("file.rs"),
            "old\n".to_string(),
            "new\n".to_string(),
        );
        let mut app = App::new(diff, ViewMode::UnifiedPane, 0, false, None);
        app.set_review_persist_enabled(false);
        app.enable_review_mode();
        let review = GhReview {
            id: 4_690_177_737,
            body: Some("I don't see any issues with integrations.".to_string()),
            state: "APPROVED".to_string(),
            user: Some(GhCommentUser {
                login: "remotelytrue".to_string(),
                avatar_url: None,
            }),
            submitted_at: Some("2026-01-01T00:00:00Z".to_string()),
        };
        let comment = github_review_to_review_comment(&app, &test_provider_pr(), review.clone())
            .unwrap()
            .unwrap();
        assert_eq!(comment.anchor.kind, ReviewTargetKind::PullRequest);
        assert_eq!(
            comment.body,
            "Review state: Approved\n\nI don't see any issues with integrations."
        );
        assert!(!comment.can_edit);
        assert_eq!(
            comment
                .author
                .as_ref()
                .and_then(|author| author.usernames.get("github"))
                .map(String::as_str),
            Some("remotelytrue")
        );
        let provider = comment.provider.as_ref().unwrap();
        assert_eq!(provider.comment_id, "4690177737");
        assert_eq!(provider.api_kind, "review_submission");
        assert_eq!(provider.sync_state, "clean");

        let first = app.upsert_provider_review_comment(comment);
        let second = app.upsert_provider_review_comment(
            github_review_to_review_comment(&app, &test_provider_pr(), review)
                .unwrap()
                .unwrap(),
        );
        assert_eq!(first, second);
        assert_eq!(app.review_comment_count(), 1);
        assert!(!app.pull_request_comment_can_reply(first));

        let empty = GhReview {
            id: 2,
            body: Some("  ".to_string()),
            state: "COMMENTED".to_string(),
            user: Some(GhCommentUser {
                login: "reviewer".to_string(),
                avatar_url: None,
            }),
            submitted_at: Some("2026-01-01T00:00:00Z".to_string()),
        };
        assert!(
            github_review_to_review_comment(&app, &test_provider_pr(), empty)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn gitlab_discussion_mapping_inherits_root_position_for_replies() {
        let diff = MultiFileDiff::from_file_pair(
            PathBuf::from("app.py"),
            PathBuf::from("app.py"),
            "one\ntwo\nthree\n".to_string(),
            "one\ntwo changed\nthree\n".to_string(),
        );
        let app = App::new(diff, ViewMode::UnifiedPane, 0, false, None);
        let discussion: gitlab::GlDiscussion = serde_json::from_value(serde_json::json!({
            "id": "disc-1",
            "resolved": true,
            "notes": [
                {
                    "id": 101,
                    "body": "root",
                    "system": false,
                    "author": { "username": "reviewer", "name": "Reviewer" },
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                    "position": { "new_path": "app.py", "old_path": "app.py", "old_line": 2, "new_line": 2 },
                    "resolved": true
                },
                {
                    "id": 102,
                    "body": "reply",
                    "system": false,
                    "author": { "username": "me", "name": "Me" },
                    "created_at": "2026-01-01T00:01:00Z",
                    "updated_at": "2026-01-01T00:01:00Z",
                    "position": null,
                    "resolved": true
                }
            ]
        }))
        .unwrap();

        let comments =
            gitlab::discussion_to_review_comments(&app, &test_gitlab_pr(), "me", discussion)
                .into_iter()
                .collect::<Result<Vec<_>>>()
                .unwrap();

        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].anchor.file_path, "app.py");
        assert_eq!(
            comments[0].anchor.old_range,
            Some(ReviewRange { start: 2, end: 2 })
        );
        assert_eq!(
            comments[1].anchor.new_range,
            Some(ReviewRange { start: 2, end: 2 })
        );
        assert!(comments.iter().all(|comment| comment.resolved));
        let root = comments[0].provider.as_ref().unwrap();
        let reply = comments[1].provider.as_ref().unwrap();
        assert_eq!(root.provider, "gitlab");
        assert_eq!(root.repo, "group/sub/repo");
        assert_eq!(root.thread_id.as_deref(), Some("disc-1"));
        assert_eq!(root.thread_resolved, Some(true));
        assert_eq!(root.in_reply_to_id, None);
        assert_eq!(reply.comment_id, "102");
        assert_eq!(reply.in_reply_to_id.as_deref(), Some("101"));
        assert_eq!(reply.thread_id.as_deref(), Some("disc-1"));
        assert_eq!(reply.api_kind, "review");
        assert_eq!(
            comments[0]
                .author
                .as_ref()
                .and_then(|author| author.usernames.get("gitlab"))
                .map(String::as_str),
            Some("reviewer")
        );
    }

    #[test]
    fn gitlab_positionless_discussion_maps_to_merge_request_comment() {
        let diff = MultiFileDiff::from_file_pair(
            PathBuf::from("app.py"),
            PathBuf::from("app.py"),
            "old\n".to_string(),
            "new\n".to_string(),
        );
        let app = App::new(diff, ViewMode::UnifiedPane, 0, false, None);
        let discussion: gitlab::GlDiscussion = serde_json::from_value(serde_json::json!({
            "id": "disc-general",
            "notes": [{
                "id": 201,
                "body": "General feedback",
                "system": false,
                "author": { "username": "reviewer", "name": "Reviewer" },
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
                "position": null
            }]
        }))
        .unwrap();

        let comments =
            gitlab::discussion_to_review_comments(&app, &test_gitlab_pr(), "me", discussion)
                .into_iter()
                .collect::<Result<Vec<_>>>()
                .unwrap();

        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].anchor.kind, ReviewTargetKind::PullRequest);
        let provider = comments[0].provider.as_ref().unwrap();
        assert_eq!(provider.api_kind, "issue");
        assert_eq!(provider.thread_id.as_deref(), Some("disc-general"));
        assert_eq!(provider.comment_id, "201");
    }

    #[test]
    fn sync_enriches_context_line_with_old_and_new_ranges() {
        let diff = MultiFileDiff::from_file_pair(
            PathBuf::from("app.py"),
            PathBuf::from("app.py"),
            "same\n".to_string(),
            "same\nadded\n".to_string(),
        );
        let mut app = App::new(diff, ViewMode::UnifiedPane, 0, false, None);
        app.set_review_persist_enabled(false);
        app.enable_review_mode();
        app.add_review_comment_from_cli(
            "app.py",
            ReviewTargetKind::Line,
            Some(ReviewSide::New),
            None,
            Some(ReviewRange { start: 1, end: 1 }),
            "context".to_string(),
        )
        .unwrap();

        let comments = app.review_comments_for_sync().unwrap();
        assert_eq!(
            comments[0].anchor.old_range,
            Some(ReviewRange { start: 1, end: 1 })
        );
        assert_eq!(
            comments[0].anchor.new_range,
            Some(ReviewRange { start: 1, end: 1 })
        );
    }

    #[test]
    fn gitlab_positioned_body_uses_json_position_and_diff_refs() {
        let comment = sync_comment(9, "review", None, None, false);
        let body = gitlab::positioned_discussion_body(&test_gitlab_pr(), &comment).unwrap();
        assert_eq!(body["body"], "comment 9");
        assert_eq!(body["position"]["position_type"], "text");
        assert_eq!(body["position"]["base_sha"], "base");
        assert_eq!(body["position"]["start_sha"], "start");
        assert_eq!(body["position"]["head_sha"], "head");
        assert_eq!(body["position"]["new_path"], "file.rs");
        assert_eq!(body["position"]["old_path"], "file.rs");
        assert_eq!(body["position"]["new_line"], 1);
        assert!(body["position"].get("old_line").is_none());

        let mut context = comment.clone();
        context.anchor.old_range = Some(ReviewRange { start: 1, end: 1 });
        let context_body = gitlab::positioned_discussion_body(&test_gitlab_pr(), &context).unwrap();
        assert_eq!(context_body["position"]["old_line"], 1);
        assert_eq!(context_body["position"]["new_line"], 1);

        let mut hunk = context.clone();
        hunk.anchor.kind = ReviewTargetKind::Hunk;
        hunk.anchor.side = None;
        let hunk_body = gitlab::positioned_discussion_body(&test_gitlab_pr(), &hunk).unwrap();
        assert!(hunk_body["position"].get("old_line").is_none());
        assert_eq!(hunk_body["position"]["new_line"], 1);

        let mut removed = comment.clone();
        removed.anchor.side = Some(ReviewSide::Old);
        removed.anchor.old_range = Some(ReviewRange { start: 1, end: 1 });
        removed.anchor.new_range = None;
        let removed_body = gitlab::positioned_discussion_body(&test_gitlab_pr(), &removed).unwrap();
        assert_eq!(removed_body["position"]["old_line"], 1);
        assert!(removed_body["position"].get("new_line").is_none());

        assert_eq!(
            gitlab::percent_encode("group/sub repo/repo"),
            "group%2Fsub%20repo%2Frepo"
        );

        let mut wrong_side = comment;
        wrong_side.anchor.side = Some(ReviewSide::Old);
        assert!(gitlab::positioned_discussion_body(&test_gitlab_pr(), &wrong_side).is_err());
    }

    #[test]
    fn gitlab_positioned_response_validation_rejects_general_note() {
        let discussion: gitlab::GlDiscussion = serde_json::from_value(serde_json::json!({
            "id": "disc-1",
            "notes": [{
                "id": 101,
                "body": "root",
                "system": false,
                "author": { "username": "me" },
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
                "position": null
            }]
        }))
        .unwrap();

        assert!(gitlab::ensure_positioned_discussion(&discussion)
            .unwrap_err()
            .to_string()
            .contains("unpositioned"));
    }

    #[test]
    fn provider_push_dispatch_covers_create_reply_resolve_edit_and_delete() {
        struct MockOps {
            calls: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        }

        impl ReviewProviderPushOps for MockOps {
            fn provider_label(&self) -> &'static str {
                "Mock"
            }

            fn create_root(&mut self, comment: &ReviewComment) -> Result<ReviewProviderComment> {
                self.calls
                    .borrow_mut()
                    .push(format!("create:{}", comment.id));
                let mut provider = comment.provider.clone().unwrap_or_else(|| {
                    let mut provider = sync_comment(
                        100 + comment.id,
                        "review",
                        Some("new-thread"),
                        Some(false),
                        false,
                    )
                    .provider
                    .unwrap();
                    provider.provider = "gitlab".to_string();
                    provider.repo = "group/sub/repo".to_string();
                    provider.pr_number = 1;
                    provider
                });
                provider.comment_id = format!("new-{}", comment.id);
                provider.sync_state = "clean".to_string();
                Ok(provider)
            }

            fn create_reply(
                &mut self,
                provider: &ReviewProviderComment,
                body: &str,
            ) -> Result<ReviewProviderComment> {
                self.calls.borrow_mut().push(format!(
                    "reply:{}:{body}",
                    provider.in_reply_to_id.as_deref().unwrap_or_default()
                ));
                let mut clean = provider.clone();
                clean.comment_id = "reply-remote".to_string();
                clean.sync_state = "clean".to_string();
                Ok(clean)
            }

            fn update(
                &mut self,
                provider: &ReviewProviderComment,
                body: &str,
            ) -> Result<ReviewProviderComment> {
                self.calls
                    .borrow_mut()
                    .push(format!("update:{}:{body}", provider.comment_id));
                let mut clean = provider.clone();
                clean.sync_state = "clean".to_string();
                Ok(clean)
            }

            fn delete(&mut self, provider: &ReviewProviderComment) -> Result<()> {
                self.calls
                    .borrow_mut()
                    .push(format!("delete:{}", provider.comment_id));
                Err(anyhow!("HTTP 403")).context(crate::forgejo::ReviewCleanupFailed)
            }

            fn set_thread_resolved(&mut self, thread_id: &str, resolved: bool) -> Result<()> {
                self.calls
                    .borrow_mut()
                    .push(format!("resolve:{thread_id}:{resolved}"));
                Ok(())
            }
        }

        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut root = sync_comment(1, "review", None, None, false);
        root.provider = None;
        root.can_edit = true;

        let mut reply = sync_comment(2, "review", Some("thread-1"), Some(false), false);
        reply.can_edit = true;
        reply.body = "reply body".to_string();
        {
            let provider = reply.provider.as_mut().unwrap();
            provider.provider = "gitlab".to_string();
            provider.repo = "group/sub/repo".to_string();
            provider.pr_number = 1;
            provider.comment_id.clear();
            provider.in_reply_to_id = Some("10".to_string());
            provider.sync_state = "dirty".to_string();
        }

        let mut update = sync_comment(3, "review", Some("thread-2"), Some(false), false);
        update.can_edit = true;
        update.body = "updated body".to_string();
        {
            let provider = update.provider.as_mut().unwrap();
            provider.provider = "gitlab".to_string();
            provider.repo = "group/sub/repo".to_string();
            provider.pr_number = 1;
            provider.comment_id = "20".to_string();
            provider.sync_state = "dirty".to_string();
        }

        let mut delete = sync_comment(4, "review", Some("thread-3"), Some(false), false);
        delete.can_edit = true;
        delete.deleted = true;
        {
            let provider = delete.provider.as_mut().unwrap();
            provider.provider = "gitlab".to_string();
            provider.repo = "group/sub/repo".to_string();
            provider.pr_number = 1;
            provider.comment_id = "30".to_string();
            provider.sync_state = "deleted".to_string();
        }

        let mut resolve = sync_comment(5, "review", Some("thread-4"), Some(false), true);
        resolve.can_edit = true;
        {
            let provider = resolve.provider.as_mut().unwrap();
            provider.provider = "gitlab".to_string();
            provider.repo = "group/sub/repo".to_string();
            provider.pr_number = 1;
        }

        let mut ops = MockOps {
            calls: calls.clone(),
        };
        let outcome = push_review_comments_to_provider_with_ops(
            vec![root, reply, update, delete, resolve],
            &test_gitlab_pr(),
            &mut ops,
        )
        .unwrap();
        let calls = calls.borrow().clone();

        assert!(calls.contains(&"create:1".to_string()));
        assert!(calls.contains(&"reply:10:reply body".to_string()));
        assert!(calls.contains(&"update:20:updated body".to_string()));
        assert!(calls.contains(&"delete:30".to_string()));
        assert!(calls.contains(&"resolve:thread-4:true".to_string()));
        assert_eq!(outcome.created, 2);
        assert_eq!(outcome.updated, 1);
        assert_eq!(outcome.deleted, 1);
        assert_eq!(outcome.thread_changes.len(), 1);
        assert_eq!(outcome.warnings.len(), 1);
        let mut app = App::new(
            MultiFileDiff::from_file_pair("a".into(), "a".into(), "a\n".into(), "b\n".into()),
            ViewMode::UnifiedPane,
            0,
            false,
            None,
        );
        assert!(crate::apply_push_outcome_to_app(&mut app, outcome).ok());
    }

    #[test]
    fn github_push_creates_review_thread_reply_and_marks_it_clean() {
        let mut reply = sync_comment(2, "review", Some("PRRT_thread"), Some(false), false);
        reply.can_edit = true;
        reply.body = "Thread reply".to_string();
        let provider = reply.provider.as_mut().unwrap();
        provider.comment_id.clear();
        provider.in_reply_to_id = Some("42".to_string());
        provider.sync_state = "dirty".to_string();
        let mut calls = Vec::new();

        let outcome = push_review_comments_to_provider_with(
            vec![reply],
            &test_provider_pr(),
            &ProviderUser {
                login: "me".to_string(),
                avatar_url: None,
            },
            |parent_id, body| {
                calls.push((parent_id.to_string(), body.to_string()));
                Ok(GhComment {
                    commit_id: None,
                    original_commit_id: None,
                    id: 99,
                    body: body.to_string(),
                    path: "file.rs".to_string(),
                    line: Some(1),
                    original_line: None,
                    side: Some("RIGHT".to_string()),
                    in_reply_to_id: Some(42),
                    user: GhCommentUser {
                        login: "me".to_string(),
                        avatar_url: None,
                    },
                    created_at: "2026-01-01T00:00:00Z".to_string(),
                    updated_at: "2026-01-01T00:00:00Z".to_string(),
                })
            },
            |_thread_id, _resolved| unreachable!(),
        )
        .unwrap();

        assert_eq!(calls, vec![("42".to_string(), "Thread reply".to_string())]);
        assert_eq!(outcome.created, 1);
        let provider = &outcome.changes[0].provider;
        assert_eq!(provider.comment_id, "99");
        assert_eq!(provider.in_reply_to_id.as_deref(), Some("42"));
        assert_eq!(provider.thread_id.as_deref(), Some("PRRT_thread"));
        assert_eq!(provider.sync_state, "clean");
    }

    #[test]
    fn github_reply_failures_keep_successful_reply_bookkeeping() {
        let make_reply = |id, parent_id: &str| {
            let mut reply = sync_comment(id, "review", Some("PRRT_thread"), Some(false), false);
            reply.can_edit = true;
            let provider = reply.provider.as_mut().unwrap();
            provider.comment_id.clear();
            provider.in_reply_to_id = Some(parent_id.to_string());
            provider.sync_state = "dirty".to_string();
            reply
        };
        let mut calls = Vec::new();

        let outcome = push_review_comments_to_provider_with(
            vec![make_reply(2, "42"), make_reply(3, "43")],
            &test_provider_pr(),
            &ProviderUser {
                login: "me".to_string(),
                avatar_url: None,
            },
            |parent_id, body| {
                calls.push(parent_id.to_string());
                if parent_id == "43" {
                    anyhow::bail!("parent deleted")
                }
                Ok(GhComment {
                    commit_id: None,
                    original_commit_id: None,
                    id: 99,
                    body: body.to_string(),
                    path: "file.rs".to_string(),
                    line: Some(1),
                    original_line: None,
                    side: Some("RIGHT".to_string()),
                    in_reply_to_id: Some(42),
                    user: GhCommentUser {
                        login: "me".to_string(),
                        avatar_url: None,
                    },
                    created_at: "2026-01-01T00:00:00Z".to_string(),
                    updated_at: "2026-01-01T00:00:00Z".to_string(),
                })
            },
            |_thread_id, _resolved| unreachable!(),
        )
        .unwrap();

        assert_eq!(calls, vec!["42", "43"]);
        assert_eq!(outcome.created, 1);
        assert_eq!(outcome.changes.len(), 1);
        assert_eq!(outcome.changes[0].id, 2);
        assert_eq!(outcome.warnings.len(), 1);
        assert!(outcome.warnings[0].contains("parent deleted"));
    }

    #[test]
    fn malformed_reply_is_rejected_before_remote_mutation() {
        let mut reply = sync_comment(2, "review", None, None, false);
        reply.can_edit = true;
        let provider = reply.provider.as_mut().unwrap();
        provider.comment_id.clear();
        provider.in_reply_to_id = Some("42".to_string());
        let mut calls = 0usize;

        let error = push_review_comments_to_provider_with(
            vec![reply],
            &test_provider_pr(),
            &ProviderUser {
                login: "me".to_string(),
                avatar_url: None,
            },
            |_parent_id, _body| {
                calls += 1;
                unreachable!()
            },
            |_thread_id, _resolved| unreachable!(),
        )
        .unwrap_err();

        assert_eq!(calls, 0);
        assert!(error
            .to_string()
            .contains("not linked to a remote review thread"));
    }

    #[test]
    fn local_reply_children_are_not_pushed_to_provider() {
        let mut reply = sync_comment(2, "review", None, None, false);
        reply.can_edit = true;
        reply.provider = None;
        reply.in_reply_to = Some(1);

        let outcome = push_review_comments_to_provider_with(
            vec![reply],
            &test_provider_pr(),
            &ProviderUser {
                login: "me".to_string(),
                avatar_url: None,
            },
            |_parent_id, _body| unreachable!(),
            |_thread_id, _resolved| unreachable!(),
        )
        .unwrap();

        assert_eq!(outcome.created, 0);
        assert_eq!(outcome.skipped, 1);
        assert!(outcome.changes.is_empty());
    }

    #[test]
    fn github_push_resolves_each_review_thread_once_and_skips_other_comments() {
        let mut local = sync_comment(4, "review", None, None, true);
        local.provider = None;
        let comments = vec![
            sync_comment(1, "review", Some("PRRT_thread"), Some(false), true),
            sync_comment(2, "review", Some("PRRT_thread"), Some(false), true),
            sync_comment(3, "issue", None, None, true),
            sync_comment(5, "review", Some("PRRT_clean"), Some(true), true),
            local,
        ];
        let mut calls = Vec::new();
        let outcome = push_review_comments_to_provider_with(
            comments,
            &test_provider_pr(),
            &ProviderUser {
                login: "me".to_string(),
                avatar_url: None,
            },
            |_parent_id, _body| unreachable!(),
            |thread_id, resolved| {
                calls.push((thread_id.to_string(), resolved));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(calls, vec![("PRRT_thread".to_string(), true)]);
        assert_eq!(outcome.updated, 0);
        assert_eq!(outcome.thread_changes.len(), 1);
    }

    #[test]
    fn github_thread_permission_error_is_a_push_warning() {
        let outcome = push_review_comments_to_provider_with(
            vec![sync_comment(
                1,
                "review",
                Some("PRRT_thread"),
                Some(false),
                true,
            )],
            &test_provider_pr(),
            &ProviderUser {
                login: "me".to_string(),
                avatar_url: None,
            },
            |_parent_id, _body| unreachable!(),
            |_thread_id, _resolved| anyhow::bail!("forbidden"),
        )
        .unwrap();

        assert_eq!(outcome.thread_changes.len(), 0);
        assert_eq!(outcome.warnings.len(), 1);
        assert!(outcome.warnings[0].contains("forbidden"));
    }

    #[test]
    fn github_push_unresolves_review_thread() {
        let mut calls = Vec::new();
        let outcome = push_review_comments_to_provider_with(
            vec![sync_comment(
                1,
                "review",
                Some("PRRT_thread"),
                Some(true),
                false,
            )],
            &test_provider_pr(),
            &ProviderUser {
                login: "me".to_string(),
                avatar_url: None,
            },
            |_parent_id, _body| unreachable!(),
            |thread_id, resolved| {
                calls.push((thread_id.to_string(), resolved));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(calls, vec![("PRRT_thread".to_string(), false)]);
        assert_eq!(outcome.thread_changes.len(), 1);
    }

    #[test]
    fn git_branch_arg_maps_to_branch_range() {
        let root = temp_path("branch-range");
        std::fs::create_dir_all(&root).unwrap();
        let run = |args: &[&str]| {
            let status = ProcessCommand::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        run(&["init", "-q"]);
        run(&["config", "user.name", "Reviewer"]);
        run(&["config", "user.email", "reviewer@example.com"]);
        std::fs::write(root.join("file.txt"), "old\n").unwrap();
        run(&["add", "file.txt"]);
        run(&["-c", "commit.gpgsign=false", "commit", "-qm", "initial"]);
        run(&["checkout", "-qb", "feature"]);
        let base = ProcessCommand::new("git")
            .arg("-C")
            .arg(&root)
            .args(["rev-parse", "HEAD~0"])
            .output()
            .unwrap();
        let base = String::from_utf8_lossy(&base.stdout).trim().to_string();

        let mode = git_ref_input_mode(&root, "feature").unwrap();

        assert!(matches!(
            mode,
            InputMode::GitRange { ref from, ref to } if from == &base && to == "feature"
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn local_pr_review_target_uses_newest_matching_branch_review() {
        let entries = vec![
            serde_json::json!({
                "reviewKey": "git:branch:new",
                "target": {
                    "label": "github#7",
                    "vcs": "git",
                    "gitBaseRef": "main",
                    "gitHeadRef": "feature",
                    "gitBaseCommit": "base-oid",
                    "gitHeadCommit": "head-oid",
                    "branch": "feature",
                    "prProvider": "github",
                    "prRepo": "owner/repo",
                    "prNumber": 7
                }
            }),
            serde_json::json!({
                "reviewKey": "git:branch:old",
                "target": {
                    "label": "github#6",
                    "vcs": "git",
                    "gitBaseRef": "old-main",
                    "gitHeadRef": "feature",
                    "branch": "feature",
                    "prNumber": 6
                }
            }),
        ];

        let mut current = basic_review_target_metadata("@", "git");
        current.branch = Some("feature".to_string());
        current.git_base_commit = Some("head-oid".to_string());
        let metadata = local_pr_review_metadata(&entries, &current)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved_pr_revision(&metadata).as_deref(),
            Some("base-oid...head-oid")
        );

        current.branch = Some("other".to_string());
        current.git_base_commit = Some("other-oid".to_string());
        assert_eq!(local_pr_review_metadata(&entries, &current).unwrap(), None);
    }

    #[test]
    fn explicit_pr_uses_commit_range_and_keeps_local_range() {
        let pr = test_provider_pr();
        assert_eq!(
            provider_revision(None, &pr, false, true),
            format!("{}...{}", pr.base_commit, pr.head_commit)
        );
        assert_eq!(
            provider_revision(Some("origin/main...pr-7"), &pr, false, true),
            "origin/main...pr-7"
        );
        assert_eq!(sync_pr_number("7"), Some(7));
        assert_eq!(sync_pr_number("#7"), Some(7));
        assert_eq!(sync_pr_number("0"), Some(0));
        assert_eq!(sync_pr_number("feature"), None);

        let args = Args::try_parse_from(["oy", "review", "pull", "7", "-t", "origin/main...pr-7"])
            .unwrap();
        assert!(matches!(
            args.command,
            Some(Command::Review {
                command: Some(ReviewCommand::Pull { ref args, ref target, pr: None, .. }),
                ..
            }) if args == &["7"] && target.as_deref() == Some("origin/main...pr-7")
        ));
    }

    #[test]
    fn pr_metadata_replaces_worktree_commits_but_keeps_range_commits() {
        let pr = test_provider_pr();
        let mut worktree = basic_review_target_metadata("@", "git");
        worktree.git_base_commit = Some("local-head".to_string());
        let associated = review_pr_target_metadata(&pr, Some(&worktree));
        assert_eq!(
            associated.git_base_commit.as_deref(),
            Some(pr.base_commit.as_str())
        );
        assert_eq!(
            associated.git_head_commit.as_deref(),
            Some(pr.head_commit.as_str())
        );

        let mut range = basic_review_target_metadata("base...feature", "git");
        range.git_base_commit = Some("merge-base".to_string());
        range.git_head_commit = Some(pr.head_commit.clone());
        let associated = review_pr_target_metadata(&pr, Some(&range));
        assert_eq!(associated.git_base_commit.as_deref(), Some("merge-base"));
        assert_eq!(
            associated.git_head_commit.as_deref(),
            Some(pr.head_commit.as_str())
        );

        let mut older = associated.clone();
        older.vcs = "jj".to_string();
        older.git_base_commit = Some("old-base".to_string());
        assert!(metadata_matches_target(&older, &associated));
    }

    #[test]
    fn explicit_pr_rejects_a_different_local_head() {
        let root = temp_path("pr-head");
        fs::create_dir_all(&root).unwrap();
        git_output(&root, &["init"]).unwrap();
        git_output(&root, &["config", "user.name", "Reviewer"]).unwrap();
        git_output(&root, &["config", "user.email", "reviewer@example.com"]).unwrap();
        fs::write(root.join("file.txt"), "base\n").unwrap();
        git_output(&root, &["add", "file.txt"]).unwrap();
        git_output(
            &root,
            &["-c", "commit.gpgsign=false", "commit", "-m", "base"],
        )
        .unwrap();
        let base = git_output(&root, &["rev-parse", "HEAD"]).unwrap();
        fs::write(root.join("file.txt"), "head\n").unwrap();
        git_output(&root, &["add", "file.txt"]).unwrap();
        git_output(
            &root,
            &["-c", "commit.gpgsign=false", "commit", "-m", "head"],
        )
        .unwrap();
        let head = git_output(&root, &["rev-parse", "HEAD"]).unwrap();
        let mut pr = test_provider_pr();
        pr.base_commit = base.clone();
        pr.head_commit = head.clone();

        verify_pr_revision_head(&root, &format!("{base}...{head}"), &pr, false).unwrap();
        assert!(
            verify_pr_revision_head(&root, &format!("{base}...{base}"), &pr, false)
                .unwrap_err()
                .to_string()
                .contains("does not match")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_target_flags_and_positionals_trim_to_the_same_value() {
        let status_flag =
            Args::try_parse_from(["oy", "review", "status", "-t", " feature", "--json"]).unwrap();
        let comment_flag =
            Args::try_parse_from(["oy", "review", "comment", "-t", " feature", "--json"]).unwrap();
        let new_flag = Args::try_parse_from([
            "oy",
            "review",
            "comment",
            "new",
            "-t",
            " feature",
            "--file",
            "f.txt",
            "--new-line",
            "1",
            "--body",
            "A",
        ])
        .unwrap();
        let positional =
            Args::try_parse_from(["oy", "review", "status", "feature", "--json"]).unwrap();

        let status_target = match status_flag.command.unwrap() {
            Command::Review {
                command:
                    Some(ReviewCommand::Status {
                        revision, target, ..
                    }),
                ..
            } => combine_review_targets(&[revision.as_deref(), target.as_deref()]).unwrap(),
            _ => panic!("unexpected status command"),
        };
        let comment_target = match comment_flag.command.unwrap() {
            Command::Review {
                command:
                    Some(ReviewCommand::Comment {
                        revision, target, ..
                    }),
                ..
            } => combine_review_targets(&[revision.as_deref(), target.as_deref()]).unwrap(),
            _ => panic!("unexpected comment command"),
        };
        let new_target = match new_flag.command.unwrap() {
            Command::Review {
                command:
                    Some(ReviewCommand::Comment {
                        revision,
                        target,
                        command:
                            Some(ReviewCommentCommand::New {
                                revision: inner_revision,
                                target: inner_target,
                                ..
                            }),
                        ..
                    }),
                ..
            } => combine_review_targets(&[
                revision.as_deref(),
                target.as_deref(),
                inner_revision.as_deref(),
                inner_target.as_deref(),
            ])
            .unwrap(),
            _ => panic!("unexpected new comment command"),
        };
        let positional_target = match positional.command.unwrap() {
            Command::Review {
                command:
                    Some(ReviewCommand::Status {
                        revision, target, ..
                    }),
                ..
            } => combine_review_targets(&[revision.as_deref(), target.as_deref()]).unwrap(),
            _ => panic!("unexpected positional command"),
        };

        assert_eq!(status_target.as_deref(), Some("feature"));
        assert_eq!(status_target, comment_target);
        assert_eq!(status_target, new_target);
        assert_eq!(status_target, positional_target);
    }

    #[test]
    fn review_target_option_parses_before_or_after_comment_subcommand() {
        let before =
            Args::try_parse_from(["oy", "review", "comment", "-t", "feature", "resolve", "1"])
                .unwrap();
        let after =
            Args::try_parse_from(["oy", "review", "comment", "resolve", "-t", "feature", "1"])
                .unwrap();

        let target = |args: Args| match args.command.unwrap() {
            Command::Review {
                command:
                    Some(ReviewCommand::Comment {
                        target: outer,
                        command: Some(ReviewCommentCommand::Resolve { target: inner, .. }),
                        ..
                    }),
                ..
            } => outer.or(inner),
            _ => panic!("unexpected review command"),
        };
        assert_eq!(target(before).as_deref(), Some("feature"));
        assert_eq!(target(after).as_deref(), Some("feature"));
    }

    #[test]
    fn review_reply_command_parses_parent_body_target_and_json() {
        let args = Args::try_parse_from([
            "oy", "review", "comment", "reply", "42", "--body", "Fixed", "--target", "feature",
            "--json",
        ])
        .unwrap();

        match args.command.unwrap() {
            Command::Review {
                command:
                    Some(ReviewCommand::Comment {
                        command:
                            Some(ReviewCommentCommand::Reply {
                                args,
                                target,
                                body,
                                json,
                            }),
                        ..
                    }),
                ..
            } => {
                assert_eq!(args, vec!["42"]);
                assert_eq!(target.as_deref(), Some("feature"));
                assert_eq!(body, "Fixed");
                assert!(json);
            }
            _ => panic!("unexpected review command"),
        }
    }

    #[test]
    fn jj_range_normalization_accepts_git_muscle_memory() {
        assert_eq!(normalize_jj_revision("main...feature"), "main..feature");
        assert_eq!(normalize_jj_revision("main..feature"), "main..feature");
        assert_eq!(
            normalize_jj_revision("trunk()..feature"),
            "trunk()..feature"
        );
    }

    #[test]
    fn jj_bookmark_lookup_uses_clean_local_names() {
        if ProcessCommand::new("jj").arg("--version").output().is_err() {
            return;
        }
        let base = temp_path("jj-clean-bookmarks");
        let repo = base.join("work");
        let remote = base.join("remote.git");
        std::fs::create_dir_all(&repo).unwrap();
        let git_init = ProcessCommand::new("git")
            .args(["init", "--bare", "--quiet"])
            .arg(&remote)
            .output()
            .unwrap();
        assert!(git_init.status.success());
        let jj_init = ProcessCommand::new("jj")
            .arg("--config")
            .arg("signing.behavior=\"drop\"")
            .args(["git", "init", "--colocate"])
            .arg(&repo)
            .output()
            .unwrap();
        assert!(
            jj_init.status.success(),
            "{}",
            String::from_utf8_lossy(&jj_init.stderr)
        );
        test_jj(&repo, &["config", "set", "--repo", "user.name", "Test"]);
        test_jj(
            &repo,
            &["config", "set", "--repo", "user.email", "test@example.com"],
        );
        std::fs::write(repo.join("file.txt"), "base\n").unwrap();
        test_jj(&repo, &["commit", "-m", "base"]);
        test_jj(&repo, &["bookmark", "create", "main", "-r", "@-"]);
        let remote = remote.to_str().unwrap();
        let git_remote = ProcessCommand::new("git")
            .current_dir(&repo)
            .args(["remote", "add", "origin", remote])
            .output()
            .unwrap();
        assert!(git_remote.status.success());
        test_jj(
            &repo,
            &["git", "push", "--remote", "origin", "--bookmark", "main"],
        );
        std::fs::write(repo.join("file.txt"), "base\nahead\n").unwrap();
        test_jj(&repo, &["commit", "-m", "ahead"]);
        test_jj(&repo, &["bookmark", "set", "main", "-r", "@-"]);

        assert_eq!(jj_bookmarks_for_rev_in(&repo, "main"), vec!["main"]);
        test_jj(&repo, &["bookmark", "create", "also", "-r", "main"]);
        let mut bookmarks = jj_bookmarks_for_rev_in(&repo, "main");
        bookmarks.sort();
        assert_eq!(bookmarks, vec!["also", "main"]);
        test_jj(&repo, &["bookmark", "delete", "also"]);
        test_jj(&repo, &["bookmark", "delete", "main"]);
        assert!(jj_bookmarks_for_rev_in(&repo, "main@origin").is_empty());

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn open_jj_review_target_beats_detached_git_head_and_bookmark_is_fallback() {
        if ProcessCommand::new("jj").arg("--version").output().is_err() {
            return;
        }
        let repo = temp_path("jj-sync-target");
        std::fs::create_dir_all(&repo).unwrap();
        let init = ProcessCommand::new("jj")
            .arg("--config")
            .arg("signing.behavior=\"drop\"")
            .args(["git", "init", "--colocate"])
            .arg(&repo)
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        test_jj(&repo, &["config", "set", "--repo", "user.name", "Test"]);
        test_jj(
            &repo,
            &["config", "set", "--repo", "user.email", "test@example.com"],
        );
        std::fs::write(repo.join("file.txt"), "base\n").unwrap();
        test_jj(&repo, &["commit", "-m", "base"]);
        test_jj(&repo, &["bookmark", "create", "fallback", "-r", "@"]);
        assert_eq!(
            git_output(&repo, &["branch", "--show-current"]).unwrap(),
            ""
        );

        let diff = MultiFileDiff::from_file_pair(
            PathBuf::from("file.txt"),
            PathBuf::from("file.txt"),
            "base\n".to_string(),
            "changed\n".to_string(),
        );
        let mut app = App::new(diff, ViewMode::UnifiedPane, 0, false, None);
        app.set_review_persist_enabled(false);
        app.set_review_target_metadata(Some(basic_review_target_metadata("file.txt", "jj")));
        assert_eq!(app.review_pull_request_lookup_target(None), None);
        app.set_review_target_metadata(Some(basic_review_target_metadata("main..@", "jj")));
        assert_eq!(app.review_pull_request_lookup_target(None), None);
        assert_eq!(
            sync_lookup_target_in(&repo, Some("main..@")).unwrap(),
            "fallback"
        );
        app.set_review_target_metadata(Some(basic_review_target_metadata(
            "main..open-feature",
            "jj",
        )));
        let open_target = app.review_pull_request_lookup_target(None);
        assert_eq!(open_target.as_deref(), Some("main..open-feature"));
        assert_eq!(
            sync_lookup_target_in(&repo, open_target.as_deref()).unwrap(),
            "open-feature"
        );
        app.set_review_pull_request_target(Some(ReviewPullRequestTarget {
            provider: "github".to_string(),
            remote: "origin".to_string(),
            repo: "owner/repo".to_string(),
            number: 7,
            title: "PR".to_string(),
        }));
        assert_eq!(
            app.review_pull_request_lookup_target(Some("origin"))
                .as_deref(),
            Some("7")
        );
        assert_eq!(
            app.review_pull_request_lookup_target(Some("upstream"))
                .as_deref(),
            Some("main..open-feature")
        );
        assert_eq!(sync_lookup_target_in(&repo, None).unwrap(), "fallback");

        test_jj(&repo, &["bookmark", "delete", "fallback"]);
        let error = sync_lookup_target_in(&repo, None).unwrap_err().to_string();
        assert!(error.contains("Pass a review target"));
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn provider_revision_uses_the_workspace_range_syntax() {
        let pr = test_provider_pr();
        assert_eq!(provider_revision(None, &pr, true, false), "main..feature");
        assert_eq!(provider_revision(None, &pr, false, false), "main...feature");
        assert_eq!(
            provider_revision(Some("other...feature"), &pr, true, false),
            "other..feature"
        );
    }

    #[test]
    fn parse_range_accepts_double_dot() {
        let (from, to) = parse_range("HEAD~1..HEAD").unwrap();
        assert_eq!(from, "HEAD~1");
        assert_eq!(to, "HEAD");
    }

    #[test]
    fn parse_range_accepts_triple_dot() {
        let (from, to) = parse_range("main...feature").unwrap();
        assert_eq!(from, "main");
        assert_eq!(to, "feature");
    }

    #[test]
    fn parse_range_rejects_empty_bounds() {
        assert!(parse_range("..HEAD").is_err());
        assert!(parse_range("HEAD..").is_err());
        assert!(parse_range("...HEAD").is_err());
        assert!(parse_range("HEAD...").is_err());
    }

    #[test]
    fn parse_range_rejects_extra_separators() {
        assert!(parse_range("A..B..C").is_err());
        assert!(parse_range("A...B..C").is_err());
    }

    #[test]
    fn parse_range_rejects_missing_separator() {
        assert!(parse_range("HEAD").is_err());
    }

    #[test]
    fn jj_rename_summary_paths_expand_braces() {
        let (old, new) =
            jj_summary_paths(oyo_core::git::FileStatus::Renamed, "src/{old.rs => new.rs}");
        assert_eq!(old.as_deref(), Some("src/old.rs"));
        assert_eq!(new, "src/new.rs");
    }

    #[test]
    fn jj_merge_ranges_use_endpoint_tree_diff() {
        if ProcessCommand::new("jj").arg("--version").output().is_err() {
            return;
        }
        let repo = temp_path("jj-merge-range");
        std::fs::create_dir_all(&repo).unwrap();
        let init = ProcessCommand::new("jj")
            .arg("--config")
            .arg("signing.behavior=\"drop\"")
            .args(["git", "init"])
            .arg(&repo)
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        test_jj(&repo, &["config", "set", "--repo", "user.name", "Test"]);
        test_jj(
            &repo,
            &["config", "set", "--repo", "user.email", "test@example.com"],
        );
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        test_jj(&repo, &["commit", "-m", "base"]);
        test_jj(&repo, &["bookmark", "create", "main", "-r", "@-"]);
        test_jj(
            &repo,
            &[
                "config",
                "set",
                "--repo",
                "revset-aliases.'trunk()'",
                "main",
            ],
        );
        test_jj(&repo, &["new", "main"]);
        std::fs::write(repo.join("feature.txt"), "feature\n").unwrap();
        test_jj(&repo, &["commit", "-m", "feature"]);
        test_jj(&repo, &["bookmark", "create", "feature", "-r", "@-"]);
        test_jj(&repo, &["new", "main"]);
        std::fs::write(repo.join("main.txt"), "main\n").unwrap();
        test_jj(&repo, &["commit", "-m", "main"]);
        test_jj(&repo, &["bookmark", "set", "main", "-r", "@-"]);

        let diverged = build_jj_diff(&repo, "trunk()..feature", None).unwrap();
        assert!(diverged
            .files
            .iter()
            .any(|file| file.path == Path::new("feature.txt")));
        assert!(!diverged
            .files
            .iter()
            .any(|file| file.path == Path::new("main.txt")));

        test_jj(&repo, &["new", "feature", "main"]);
        std::fs::write(repo.join("merge.txt"), "merge\n").unwrap();
        test_jj(&repo, &["commit", "-m", "merge"]);
        test_jj(&repo, &["bookmark", "set", "feature", "-r", "@-"]);
        test_jj(&repo, &["edit", "feature"]);

        let old_range = ProcessCommand::new("jj")
            .current_dir(&repo)
            .arg("-R")
            .arg(&repo)
            .args(["diff", "-r", "trunk()..feature", "--summary"])
            .output()
            .unwrap();
        assert!(!old_range.status.success());

        assert!(matches!(
            detect_input_mode_in(&[PathBuf::from("main...feature")], &repo),
            InputMode::JjRevision { rev } if rev == "main..feature"
        ));
        let range = build_jj_diff(&repo, "trunk()..feature", None).unwrap();
        let explicit_range = build_jj_diff(&repo, "main..feature", None).unwrap();
        let git_style_range = build_jj_diff(&repo, "main...feature", None).unwrap();
        assert_eq!(jj_bookmark_revset("feature"), "trunk()..feature");
        assert_eq!(
            range
                .files
                .iter()
                .map(|file| file.path.as_path())
                .collect::<Vec<_>>(),
            explicit_range
                .files
                .iter()
                .map(|file| file.path.as_path())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            explicit_range
                .files
                .iter()
                .map(|file| file.path.as_path())
                .collect::<Vec<_>>(),
            git_style_range
                .files
                .iter()
                .map(|file| file.path.as_path())
                .collect::<Vec<_>>()
        );
        assert!(range
            .files
            .iter()
            .any(|file| file.path == Path::new("feature.txt")));
        assert!(range
            .files
            .iter()
            .any(|file| file.path == Path::new("merge.txt")));
        assert!(!range
            .files
            .iter()
            .any(|file| file.path == Path::new("main.txt")));
        assert!(matches!(
            range.blame_sources(),
            Some((
                oyo_core::multi::BlameSource::Commit(_),
                oyo_core::multi::BlameSource::Commit(_)
            ))
        ));
        let working_copy = build_jj_diff(&repo, "@", None).unwrap();
        assert!(matches!(
            working_copy.blame_sources(),
            Some((
                oyo_core::multi::BlameSource::Commit(_),
                oyo_core::multi::BlameSource::Worktree
            ))
        ));

        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn jj_range_review_keeps_comments_across_amends_and_equivalent_revsets() {
        if ProcessCommand::new("jj").arg("--version").output().is_err() {
            return;
        }
        let repo = temp_path("jj-range-review-key");
        let storage = temp_path("jj-range-review-storage");
        std::fs::create_dir_all(&repo).unwrap();
        let init = ProcessCommand::new("jj")
            .arg("--config")
            .arg("signing.behavior=\"drop\"")
            .args(["git", "init"])
            .arg(&repo)
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        test_jj(&repo, &["config", "set", "--repo", "user.name", "Test"]);
        test_jj(
            &repo,
            &["config", "set", "--repo", "user.email", "test@example.com"],
        );
        std::fs::write(repo.join("f.txt"), "base\n").unwrap();
        test_jj(&repo, &["commit", "-m", "base"]);
        test_jj(&repo, &["bookmark", "create", "main", "-r", "@-"]);
        test_jj(
            &repo,
            &[
                "config",
                "set",
                "--repo",
                "revset-aliases.'trunk()'",
                "main",
            ],
        );
        test_jj(&repo, &["new", "main"]);
        std::fs::write(repo.join("f.txt"), "base\none\n").unwrap();
        test_jj(&repo, &["bookmark", "create", "feature", "-r", "@"]);

        let flag_target = canonical_review_target(&repo, " feature");
        assert_eq!(flag_target, "trunk()..feature");
        let first_metadata = jj_target_metadata_in(&repo, &flag_target, &flag_target).unwrap();
        let first_commit = first_metadata.jj_commit_id.clone();
        assert_eq!(first_metadata.jj_change_ids.as_ref().map(Vec::len), Some(1));
        let mut first = App::new(
            build_jj_diff(&repo, &flag_target, None).unwrap(),
            ViewMode::UnifiedPane,
            0,
            false,
            None,
        );
        first.set_review_workspace_root(Some(repo.clone()));
        first.set_review_base_dir(Some(storage.clone()));
        first.set_review_target_metadata(Some(first_metadata.clone()));
        first.enable_review_mode();
        let review_key = first.review_storage_key().to_string();
        first
            .add_review_comment_from_cli(
                "f.txt",
                ReviewTargetKind::Line,
                Some(ReviewSide::New),
                None,
                Some(ReviewRange { start: 2, end: 2 }),
                "A".to_string(),
            )
            .unwrap();
        drop(first);

        std::fs::write(repo.join("f.txt"), "base\none\ntwo\n").unwrap();
        let list_target = canonical_review_target(&repo, "feature");
        assert_eq!(flag_target, list_target);
        let amended_metadata = jj_target_metadata_in(&repo, &list_target, &list_target).unwrap();
        assert_eq!(first_metadata.jj_change_ids, amended_metadata.jj_change_ids);
        assert_ne!(first_commit, amended_metadata.jj_commit_id);
        let mut amended = App::new(
            build_jj_diff(&repo, &list_target, None).unwrap(),
            ViewMode::UnifiedPane,
            0,
            false,
            None,
        );
        amended.set_review_workspace_root(Some(repo.clone()));
        amended.set_review_base_dir(Some(storage.clone()));
        amended.set_review_target_metadata(Some(amended_metadata));
        amended.load_review_mode();
        assert_eq!(amended.review_storage_key(), review_key);
        assert_eq!(amended.review_comment_count(), 1);
        amended
            .add_review_comment_from_cli(
                "f.txt",
                ReviewTargetKind::Line,
                Some(ReviewSide::New),
                None,
                Some(ReviewRange { start: 3, end: 3 }),
                "B".to_string(),
            )
            .unwrap();
        drop(amended);

        let mut reopened = App::new(
            build_jj_diff(&repo, "main..feature", None).unwrap(),
            ViewMode::UnifiedPane,
            0,
            false,
            None,
        );
        reopened.set_review_workspace_root(Some(repo.clone()));
        reopened.set_review_base_dir(Some(storage.clone()));
        reopened.set_review_target_metadata(Some(
            jj_target_metadata_in(&repo, "main..feature", "main..feature").unwrap(),
        ));
        reopened.load_review_mode();
        assert_eq!(reopened.review_storage_key(), review_key);
        assert_eq!(reopened.review_comment_count(), 2);

        let _ = std::fs::remove_dir_all(repo);
        let _ = std::fs::remove_dir_all(storage);
    }

    #[test]
    fn non_colocated_jj_diff_uses_jj_blame_sources() {
        if ProcessCommand::new("jj").arg("--version").output().is_err() {
            return;
        }
        let repo = temp_path("jj-native-blame");
        std::fs::create_dir_all(&repo).unwrap();
        let init = ProcessCommand::new("jj")
            .arg("--config")
            .arg("signing.behavior=\"drop\"")
            .args(["git", "init", "--no-colocate"])
            .arg(&repo)
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        test_jj(&repo, &["config", "set", "--repo", "user.name", "Test"]);
        test_jj(
            &repo,
            &["config", "set", "--repo", "user.email", "test@example.com"],
        );
        std::fs::write(repo.join("file.txt"), "committed\n").unwrap();
        std::fs::write(repo.join("clean.txt"), "clean\n").unwrap();
        test_jj(&repo, &["commit", "-m", "base"]);
        std::fs::write(repo.join("file.txt"), "committed\nchanged\n").unwrap();

        let mode = detect_input_mode_in(&[PathBuf::from("file.txt")], &repo);
        assert!(matches!(
            mode,
            InputMode::JjFile { path } if path == Path::new("file.txt")
        ));
        let diff = build_jj_diff(&repo, "@", Some(Path::new("file.txt"))).unwrap();
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].path, Path::new("file.txt"));
        let clean = build_jj_diff(&repo, "@", Some(Path::new("clean.txt"))).unwrap();
        assert_eq!(clean.files.len(), 1);
        assert_eq!(clean.files[0].path, Path::new("clean.txt"));
        assert_eq!(
            (clean.files[0].insertions, clean.files[0].deletions),
            (0, 0)
        );

        assert_eq!(
            diff.blame_sources(),
            Some((
                oyo_core::multi::BlameSource::JjRev("(@)-".to_string()),
                oyo_core::multi::BlameSource::JjRev("@".to_string()),
            ))
        );
        let entries = crate::blame::blame_range(
            &repo,
            Path::new("file.txt"),
            1,
            2,
            &oyo_core::multi::BlameSource::JjRev("@".to_string()),
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        assert!(!entries[0].1.author.is_empty());
        assert_eq!(entries[0].1.summary, "base");
        assert!(!entries[0].1.uncommitted);
        assert!(entries[1].1.uncommitted);
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn jj_at_does_not_load_saved_fingerprint_fallback() {
        assert!(!should_load_saved_review_fallback(&InputMode::JjRevision {
            rev: "@".to_string(),
        }));
        assert!(should_load_saved_review_fallback(&InputMode::JjRevision {
            rev: "trunk()..feature".to_string(),
        }));
    }

    #[test]
    fn detect_input_mode_single_path() {
        let paths = vec![PathBuf::from("main.rs")];
        match detect_input_mode(&paths) {
            InputMode::GitFile { path } => assert_eq!(path, PathBuf::from("main.rs")),
            _ => panic!("unexpected input mode"),
        }
    }

    #[test]
    fn detects_git_external_rename_argument_form() {
        let paths = [
            "a.txt",
            "/tmp/old-file",
            "old-hex",
            "100644",
            "/tmp/new-file",
            "new-hex",
            "100644",
            "b.txt",
            "R100",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();

        assert!(matches!(
            detect_input_mode_in(&paths, Path::new("/tmp")),
            InputMode::GitExternal { display_path, old_file, new_file }
                if display_path == Path::new("b.txt")
                    && old_file == Path::new("/tmp/old-file")
                    && new_file == Path::new("/tmp/new-file")
        ));
    }

    #[test]
    fn bad_control_target_is_reported_as_a_failure_outcome() {
        let args = Args::try_parse_from(["oy"]).unwrap();
        let missing_file = temp_path("missing-external-diff");
        let outcome = resolve_control_target(
            InputMode::GitExternal {
                display_path: PathBuf::from("file.txt"),
                old_file: missing_file,
                new_file: PathBuf::from("/dev/null"),
            },
            1,
            &config::Config::default(),
            &args,
            || Ok(()),
        );
        assert!(matches!(
            outcome,
            ControlTargetResolution::Failed(message) if message.contains("Failed to read old file")
        ));
    }

    #[test]
    fn control_target_fails_when_the_current_review_cannot_be_saved() {
        let args = Args::try_parse_from(["oy"]).unwrap();
        let old_file = temp_path("control-target-save");
        std::fs::write(&old_file, "old\n").unwrap();
        let outcome = resolve_control_target(
            InputMode::GitExternal {
                display_path: PathBuf::from("file.txt"),
                old_file: old_file.clone(),
                new_file: PathBuf::from("/dev/null"),
            },
            1,
            &config::Config::default(),
            &args,
            || anyhow::bail!("save failed"),
        );
        let _ = std::fs::remove_file(old_file);
        assert!(matches!(
            outcome,
            ControlTargetResolution::Failed(message) if message == "save failed"
        ));
    }

    #[test]
    fn explicit_view_mode_overrides_configured_mode() {
        let explicit = Args::try_parse_from(["oy", "--view", "split"]).unwrap();
        let default = Args::try_parse_from(["oy"]).unwrap();
        let mut config = config::Config::default();
        config.ui.view_mode = Some("evolution".to_string());

        assert_eq!(resolve_view_mode(explicit.view, &config), ViewMode::Split);
        assert_eq!(default.view, None);
        assert_eq!(
            resolve_view_mode(default.view, &config),
            ViewMode::Evolution
        );
    }

    #[test]
    fn renamed_control_session_name_survives_a_new_session() {
        let workspace = temp_path("renamed-control-session");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session =
            crate::control::ControlSession::start(&workspace, "target", None, 0).unwrap();
        let renamed = format!("mysess-{}", std::process::id());
        session.rename(&renamed).unwrap();
        let mut session_name = None;
        carry_control_session_name(&mut session_name, Some(&session));
        drop(session);

        let next = crate::control::ControlSession::start(
            &workspace,
            "new-target",
            session_name.as_deref(),
            1,
        )
        .unwrap();
        assert_eq!(next.name(), renamed);
        drop(next);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn mouse_scroll_preserves_diff_delta_and_reverses_pending_delta() {
        let mut pending = None;

        assert_eq!(
            push_pending_mouse_scroll(&mut pending, MouseScrollTarget::Diff, 100),
            None
        );
        assert_eq!(
            push_pending_mouse_scroll(&mut pending, MouseScrollTarget::Diff, 50),
            None
        );
        assert_eq!(
            pending,
            Some(PendingMouseScroll {
                target: MouseScrollTarget::Diff,
                delta: 150,
            })
        );

        assert_eq!(
            push_pending_mouse_scroll(&mut pending, MouseScrollTarget::Diff, -3),
            None
        );
        assert_eq!(
            pending,
            Some(PendingMouseScroll {
                target: MouseScrollTarget::Diff,
                delta: -3,
            })
        );
    }

    #[test]
    fn mouse_scroll_flushes_when_target_changes() {
        let mut pending = Some(PendingMouseScroll {
            target: MouseScrollTarget::Diff,
            delta: 5,
        });

        assert_eq!(
            push_pending_mouse_scroll(&mut pending, MouseScrollTarget::Step, -100),
            Some(PendingMouseScroll {
                target: MouseScrollTarget::Diff,
                delta: 5,
            })
        );
        assert_eq!(
            pending,
            Some(PendingMouseScroll {
                target: MouseScrollTarget::Step,
                delta: -MAX_DISCRETE_MOUSE_SCROLL_ACTIONS_PER_FRAME,
            })
        );
    }

    #[test]
    fn mouse_scroll_blocks_same_direction_at_edge() {
        let mut blocked = None;

        update_mouse_scroll_block(
            &mut blocked,
            Some(PendingMouseScroll {
                target: MouseScrollTarget::Diff,
                delta: 42,
            }),
            10,
            10,
        );

        assert_eq!(
            blocked,
            Some(BlockedMouseScroll {
                target: MouseScrollTarget::Diff,
                direction: 1,
            })
        );
        assert!(blocks_mouse_scroll(blocked, MouseScrollTarget::Diff, 1));
        assert!(!blocks_mouse_scroll(blocked, MouseScrollTarget::Diff, -1));
    }

    fn runs_with(direction: isize, volume: isize, at: Instant) -> MouseScrollRuns {
        let mut runs = MouseScrollRuns::default();
        runs.record(MouseScrollTarget::Diff, direction * volume, at);
        runs
    }

    fn flick_runs(direction: isize, at: Instant) -> MouseScrollRuns {
        runs_with(direction, MOUSE_SCROLL_FLICK_VOLUME * 4, at)
    }

    fn gentle_runs(direction: isize, at: Instant) -> MouseScrollRuns {
        runs_with(direction, 2, at)
    }

    #[test]
    fn mouse_scroll_reversal_cancels_momentum_mid_scroll() {
        let now = Instant::now();
        let mut momentum = None;
        let scrolling_up = flick_runs(-1, now);

        // A direction flip starts a new gesture: it passes through and arms
        // suppression of the old direction.
        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            1,
            now,
        ));
        assert!(momentum.is_some());

        // The tail streams through the flip, confirming momentum within the
        // latch window; it stays swallowed while the new gesture's events keep
        // flowing.
        assert!(cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            -5,
            now + Duration::from_millis(20),
        ));
        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            2,
            now + Duration::from_millis(60),
        ));
        assert!(cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            -1,
            now + Duration::from_millis(150),
        ));
    }

    #[test]
    fn mouse_scroll_wiggle_stays_responsive_without_momentum() {
        let now = Instant::now();
        let mut momentum = None;
        let scrolling_up = gentle_runs(-1, now);
        let scrolling_down = gentle_runs(1, now);

        // Wiggle leg down after gentle scrolling: no flick, nothing arms.
        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            1,
            now,
        ));

        // No tail arrives within the latch window, so the wiggle-back leg
        // 100ms later is real input and passes.
        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_down,
            MouseScrollTarget::Diff,
            -1,
            now + Duration::from_millis(100),
        ));

        // And so does the next alternation.
        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            1,
            now + Duration::from_millis(200),
        ));
    }

    #[test]
    fn mouse_scroll_same_direction_does_not_arm_momentum_cancellation() {
        let now = Instant::now();
        let mut momentum = None;
        let scrolling_up = flick_runs(-1, now);

        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            -3,
            now,
        ));
        assert!(momentum.is_none());
    }

    #[test]
    fn mouse_scroll_flick_reversal_disarms_when_no_tail_appears() {
        let now = Instant::now();
        let mut momentum = None;
        let scrolling_up = flick_runs(-1, now);
        let scrolling_down = flick_runs(1, now);

        // Reversal after a flick arms the latch...
        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            1,
            now,
        ));
        assert!(momentum.is_some());

        // ...but no tail shows up inside the latch window, so a wiggle-back
        // leg after it is real input and passes.
        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_down,
            MouseScrollTarget::Diff,
            -1,
            now + Duration::from_millis(100),
        ));
    }

    #[test]
    fn mouse_scroll_stale_tail_never_arms_against_newer_counter_scroll() {
        let now = Instant::now();
        let mut momentum = None;

        // An up flick's tail (older run) interleaves with the user's newer
        // down scroll, both dense enough to be flicks.
        let mut runs = MouseScrollRuns::default();
        runs.record(
            MouseScrollTarget::Diff,
            -(MOUSE_SCROLL_FLICK_VOLUME * 4),
            now,
        );
        let user_at = now + Duration::from_millis(50);
        runs.record(
            MouseScrollTarget::Diff,
            MOUSE_SCROLL_FLICK_VOLUME * 4,
            user_at,
        );

        // A leftover tail event escaping suppression must not flip the
        // roles and start swallowing the user's down scroll.
        let tail_at = user_at + Duration::from_millis(10);
        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &runs,
            MouseScrollTarget::Diff,
            -1,
            tail_at,
        ));
        assert!(
            momentum.is_none(),
            "older stream must not arm suppression against the newer one"
        );

        // While the user's down events still re-arm against the older tail.
        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &runs,
            MouseScrollTarget::Diff,
            1,
            tail_at,
        ));
        assert_eq!(momentum.map(|state| state.direction), Some(-1));
    }

    #[test]
    fn mouse_scroll_runs_accumulate_per_direction_and_reset_on_pause() {
        let now = Instant::now();
        let mut runs = MouseScrollRuns::default();

        runs.record(MouseScrollTarget::Diff, -4, now);
        runs.record(MouseScrollTarget::Diff, -8, now + Duration::from_millis(50));
        assert!(runs
            .get(-1)
            .is_some_and(|run| run.volume == 12 && run.is_flick()));

        // Opposite-direction events accumulate separately, so an interleaved
        // tail keeps its flick status.
        runs.record(MouseScrollTarget::Diff, 1, now + Duration::from_millis(60));
        assert!(runs.get(-1).is_some_and(|run| run.volume == 12));
        assert!(runs
            .get(1)
            .is_some_and(|run| run.volume == 1 && !run.is_flick()));

        // A pause starts a fresh run in that direction.
        runs.record(
            MouseScrollTarget::Diff,
            -2,
            now + Duration::from_millis(300),
        );
        assert!(runs
            .get(-1)
            .is_some_and(|run| run.volume == 2 && !run.is_flick()));
    }

    #[test]
    fn mouse_scroll_momentum_tail_renews_suppression_until_a_gap() {
        let now = Instant::now();
        let mut momentum = None;
        let scrolling_up = flick_runs(-1, now);

        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            1,
            now,
        ));

        // The tail confirms within the latch window, then keeps getting
        // swallowed well past it because each swallowed event renews the
        // continuity window.
        let mut at = now + Duration::from_millis(20);
        assert!(cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            -3,
            at,
        ));
        for _ in 0..10 {
            at += Duration::from_millis(100);
            assert!(cancels_momentum_scroll(
                &mut momentum,
                &scrolling_up,
                MouseScrollTarget::Diff,
                -3,
                at,
            ));
        }

        // A gap longer than the continuity window means the tail ended: the
        // old direction is real input again, itself a reversal that arms
        // suppression against the (still live) opposite flick.
        let gap_at = at + Duration::from_millis(200);
        let scrolling_down = flick_runs(1, gap_at);
        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_down,
            MouseScrollTarget::Diff,
            -1,
            gap_at,
        ));
        assert_eq!(
            momentum.map(|state| state.direction),
            Some(1),
            "gap should re-arm suppression against the previous direction"
        );
    }

    #[test]
    fn mouse_scroll_suppression_hard_cap_lets_sustained_scrolling_through() {
        let now = Instant::now();
        let mut momentum = None;
        let scrolling_up = flick_runs(-1, now);

        assert!(!cancels_momentum_scroll(
            &mut momentum,
            &scrolling_up,
            MouseScrollTarget::Diff,
            1,
            now,
        ));

        // Even a gapless old-direction stream stops being swallowed once the
        // hard cap elapses.
        let mut at = now;
        let mut swallowed = 0usize;
        for _ in 0..200 {
            at += Duration::from_millis(30);
            if cancels_momentum_scroll(
                &mut momentum,
                &scrolling_up,
                MouseScrollTarget::Diff,
                -1,
                at,
            ) {
                swallowed += 1;
            } else {
                break;
            }
        }
        assert!(swallowed > 0);
        assert!(
            at - now <= MOUSE_SCROLL_SUPPRESSION_CAP + Duration::from_millis(100),
            "suppression outlived the hard cap: {:?}",
            at - now
        );
    }

    #[test]
    fn sgr_mouse_fragment_matches_scroll_and_click_reports() {
        assert_eq!(
            sgr_mouse_fragment_state("[<64;40;20M"),
            SgrFragmentState::Complete
        );
        assert_eq!(
            sgr_mouse_fragment_state("[<65;120;3M"),
            SgrFragmentState::Complete
        );
        assert_eq!(
            sgr_mouse_fragment_state("[<0;1;1m"),
            SgrFragmentState::Complete
        );

        for prefix in ["", "[", "[<", "[<64", "[<64;", "[<64;40", "[<64;40;20"] {
            assert_eq!(
                sgr_mouse_fragment_state(prefix),
                SgrFragmentState::Incomplete,
                "prefix: {prefix:?}"
            );
        }

        assert_eq!(sgr_mouse_fragment_state("q"), SgrFragmentState::Invalid);
        assert_eq!(sgr_mouse_fragment_state("[q"), SgrFragmentState::Invalid);
        assert_eq!(sgr_mouse_fragment_state("[<;"), SgrFragmentState::Invalid);
        assert_eq!(
            sgr_mouse_fragment_state("[<64;40M"),
            SgrFragmentState::Invalid
        );
        assert_eq!(
            sgr_mouse_fragment_state("[<64;40;20Mx"),
            SgrFragmentState::Invalid
        );
        assert_eq!(
            sgr_mouse_fragment_state("[<12345"),
            SgrFragmentState::Invalid
        );
    }

    #[test]
    fn horizontal_mouse_scroll_supports_native_and_shift_wheel() {
        assert_eq!(
            mouse_horizontal_scroll_delta(MouseEventKind::ScrollLeft, KeyModifiers::empty()),
            Some(-1)
        );
        assert_eq!(
            mouse_horizontal_scroll_delta(MouseEventKind::ScrollRight, KeyModifiers::empty()),
            Some(1)
        );
        assert_eq!(
            mouse_horizontal_scroll_delta(MouseEventKind::ScrollUp, KeyModifiers::SHIFT),
            Some(-1)
        );
        assert_eq!(
            mouse_horizontal_scroll_delta(MouseEventKind::ScrollDown, KeyModifiers::SHIFT),
            Some(1)
        );
        assert_eq!(
            mouse_horizontal_scroll_delta(MouseEventKind::ScrollDown, KeyModifiers::empty()),
            None
        );
    }

    #[test]
    fn mouse_scroll_does_not_block_after_movement() {
        let mut blocked = Some(BlockedMouseScroll {
            target: MouseScrollTarget::Diff,
            direction: 1,
        });

        update_mouse_scroll_block(
            &mut blocked,
            Some(PendingMouseScroll {
                target: MouseScrollTarget::Diff,
                delta: 42,
            }),
            10,
            20,
        );

        assert_eq!(blocked, None);
    }

    #[test]
    fn cli_author_accepts_usernames() {
        let usernames = vec!["@helper".to_string(), "forge=oyo-agent".to_string()];
        let author = review_author_from_cli(Some("Oyo agent"), None, Some("agent"), &usernames)
            .unwrap()
            .unwrap();

        assert_eq!(author.name, "Oyo agent");
        assert_eq!(author.author_type.as_deref(), Some("agent"));
        assert_eq!(author.usernames["local"], "helper");
        assert_eq!(author.usernames["forge"], "oyo-agent");
    }

    #[test]
    fn review_status_json_comment_count_uses_filtered_count() {
        let diff = MultiFileDiff::from_file_pair(
            PathBuf::from("old.txt"),
            PathBuf::from("new.txt"),
            "old\n".to_string(),
            "new\n".to_string(),
        );
        let mut app = App::new(diff, ViewMode::UnifiedPane, 0, false, None);
        app.set_review_persist_enabled(false);
        app.enable_review_mode();
        set_review_pr_target_metadata(&mut app, &test_provider_pr());
        app.add_review_comment_from_cli(
            "new.txt",
            ReviewTargetKind::Line,
            Some(ReviewSide::New),
            None,
            Some(ReviewRange { start: 1, end: 1 }),
            "open".to_string(),
        )
        .unwrap();
        let resolved = app
            .add_review_comment_from_cli(
                "new.txt",
                ReviewTargetKind::Line,
                Some(ReviewSide::New),
                None,
                Some(ReviewRange { start: 1, end: 1 }),
                "done".to_string(),
            )
            .unwrap();
        assert!(app
            .set_review_comment_resolved_from_cli(resolved, true)
            .unwrap());

        let value = review_status_json_value(
            &app,
            &ReviewCommentFilter {
                unresolved: true,
                ..ReviewCommentFilter::default()
            },
        );

        assert_eq!(value["commentCount"], 1);
        assert_eq!(value["comments"].as_array().unwrap().len(), 1);
        assert_eq!(value["pr"], 7);
        assert_eq!(value["label"], "PR #7 (feature)");
        assert_eq!(value["target"], value["label"]);
        assert!(value["reviewKey"]
            .as_str()
            .is_some_and(|key| !key.is_empty()));
        let comments = review_comments_json_value(&app, &ReviewCommentFilter::default()).unwrap();
        assert_eq!(comments["reviewKey"], value["reviewKey"]);
        assert_eq!(comments["label"], value["label"]);
        assert_eq!(comments["pr"], value["pr"]);
    }

    #[test]
    fn review_target_summary_uses_merge_request_noun() {
        let diff = MultiFileDiff::from_file_pair(
            PathBuf::from("old.txt"),
            PathBuf::from("new.txt"),
            "old\n".to_string(),
            "new\n".to_string(),
        );
        let mut app = App::new(diff, ViewMode::UnifiedPane, 0, false, None);
        set_review_pr_target_metadata(&mut app, &test_gitlab_pr());

        assert_eq!(review_target_summary(&app).label, "MR #1 (feature)");
    }

    #[test]
    fn review_log_dedupes_current_git_snapshots() {
        let current = ReviewTargetMetadata {
            remote_snapshot: None,
            label: "feature".to_string(),
            vcs: "git".to_string(),
            jj_change_id: None,
            jj_change_ids: None,
            jj_commit_id: None,
            git_base_ref: Some("main".to_string()),
            git_head_ref: Some("feature".to_string()),
            git_base_commit: Some("base".to_string()),
            git_head_commit: Some("head".to_string()),
            branch: Some("feature".to_string()),
            pr_provider: None,
            pr_repo: None,
            pr_number: None,
            author: None,
            timestamp: None,
            bookmarks: None,
        };
        let entries = vec![
            serde_json::json!({
                "diffFingerprint": "newer",
                "target": {
                    "label": "feature",
                    "vcs": "git",
                    "gitBaseCommit": "head",
                    "branch": "feature"
                },
                "commentCount": 4
            }),
            serde_json::json!({
                "diffFingerprint": "older",
                "target": {
                    "label": "feature",
                    "vcs": "git",
                    "gitHeadCommit": "head",
                    "branch": "feature"
                },
                "commentCount": 4
            }),
        ];

        let deduped = dedupe_review_log_entries(entries, None, &current);

        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0]["diffFingerprint"], "newer");
    }

    #[test]
    fn editor_default_args_open_at_line() {
        let config = config::EditorConfig::default();
        let args = render_editor_args(&config, Some(42), Path::new("src/main.rs"));
        assert_eq!(args, vec!["+42", "src/main.rs"]);
        assert!(config.wait);
    }

    #[test]
    fn editor_template_args_replace_file_and_line() {
        let config = config::EditorConfig {
            command: Some("code".to_string()),
            args: Some(vec!["--goto".to_string(), "{file}:{line}".to_string()]),
            open_at_line: true,
            wait: false,
        };
        let args = render_editor_args(&config, Some(42), Path::new("src/main.rs"));
        assert_eq!(args, vec!["--goto", "src/main.rs:42"]);
    }

    #[cfg(unix)]
    #[test]
    fn editor_command_can_launch_without_waiting() {
        let dir = temp_path("detached-editor");
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("done");
        let args = vec![
            "-c".to_string(),
            "sleep 0.2; printf done > \"$1\"".to_string(),
            "sh".to_string(),
            marker.to_string_lossy().into_owned(),
        ];

        assert!(run_editor_command("sh", &args, None, false)
            .unwrap()
            .is_none());
        assert!(!marker.exists());

        let deadline = Instant::now() + Duration::from_secs(2);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read_to_string(&marker).unwrap(), "done");
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn editor_snapshots_are_private_to_the_current_user() {
        use std::os::unix::fs::PermissionsExt;

        let (path, snapshot_dir) =
            write_editor_snapshot(Path::new("src/main.rs"), EditorSide::New, "secret\n").unwrap();
        let dir_mode = fs::metadata(&snapshot_dir).unwrap().permissions().mode();
        let file_mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o077, 0);
        assert_eq!(file_mode & 0o077, 0);
        assert_eq!(file_mode & 0o222, 0);
        assert_eq!(fs::read_to_string(&path).unwrap(), "secret\n");
        fs::remove_dir_all(snapshot_dir).unwrap();
    }
}

#[derive(Default)]
struct RemotePaste(bool);

impl RemotePaste {
    fn set(&mut self, enabled: bool) -> io::Result<()> {
        if self.0 != enabled {
            if enabled {
                execute!(io::stderr(), EnableBracketedPaste)?;
            } else {
                execute!(io::stderr(), DisableBracketedPaste)?;
            }
            self.0 = enabled;
        }
        Ok(())
    }
}

impl Drop for RemotePaste {
    fn drop(&mut self) {
        let _ = self.set(false);
    }
}

#[derive(Clone)]
struct RemoteOpenContext {
    view_mode: app::ViewMode,
    speed: u64,
    theme: config::ResolvedTheme,
    light: bool,
    theme_name: Option<String>,
    menu_bar: bool,
}

impl RemoteOpenContext {
    fn from_app(app: &App) -> Self {
        Self {
            view_mode: app.view_mode,
            speed: app.animation_speed,
            theme: app.theme.clone(),
            light: app.theme_is_light,
            theme_name: app.ui_theme_name.clone(),
            menu_bar: app.menu_bar,
        }
    }
}

fn poll_remote_open(
    app: &mut App,
    config: &std::sync::Arc<config::Config>,
    args: &std::sync::Arc<Args>,
) -> (Option<App>, bool) {
    let context = RemoteOpenContext::from_app(app);
    let mut entry = app.remote_open.take();
    let phase = entry
        .as_ref()
        .map(|entry| std::mem::discriminant(&entry.phase));
    let result = poll_remote_candidate(&mut entry, &context, config, args, || {
        app.save_review_for_switch()
    });
    let redraw = phase
        != entry
            .as_ref()
            .map(|entry| std::mem::discriminant(&entry.phase));
    app.remote_open = entry;
    (result, redraw)
}

fn poll_remote_candidate(
    entry: &mut Option<app::remote_open::RemoteOpen>,
    context: &RemoteOpenContext,
    config: &std::sync::Arc<config::Config>,
    args: &std::sync::Arc<Args>,
    mut save_previous: impl FnMut() -> Result<()>,
) -> Option<App> {
    use app::remote_open::RemoteOpenPhase;
    let mut remote_entry = entry.take()?;
    if let Some(result) = remote_entry.poll() {
        match result {
            Ok(opened) => {
                let built = opened.built;
                let mut candidate = App::new(
                    built.multi_diff,
                    context.view_mode,
                    context.speed,
                    false,
                    built.branch,
                );
                candidate.remote_validation = built.remote_validation;
                candidate.remote_stream = opened.patch_session;
                apply_config_to_app(&mut candidate, config, args, context.light);
                candidate.theme = context.theme.clone();
                candidate.ui_theme_name = context.theme_name.clone();
                candidate.menu_bar = context.menu_bar;
                candidate.set_image_picker(ratatui_image::picker::Picker::halfblocks());
                candidate.start_content_loading();
                remote_entry.phase = RemoteOpenPhase::Preparing(Box::new(candidate));
            }
            Err(error) => remote_entry.fail(error),
        }
    }
    if let RemoteOpenPhase::Preparing(candidate) = &mut remote_entry.phase {
        candidate.poll_content_responses();
        candidate.poll_diff_responses();
        candidate.queue_current_file_diff();
        let ready = candidate.multi_diff.file_count() == 0
            || candidate
                .multi_diff
                .has_patch_display(candidate.multi_diff.selected_index)
            || !matches!(
                candidate
                    .multi_diff
                    .diff_status(candidate.multi_diff.selected_index),
                oyo_core::multi::DiffStatus::Loading
                    | oyo_core::multi::DiffStatus::Deferred
                    | oyo_core::multi::DiffStatus::Computing
            );
        if ready
            && candidate.multi_diff.file_count() > 0
            && candidate
                .multi_diff
                .diff_status(candidate.multi_diff.selected_index)
                == oyo_core::multi::DiffStatus::Failed
        {
            remote_entry
                .fail("Unable to load the remote diff. Your current review is still open.".into());
            *entry = Some(remote_entry);
            return None;
        }
        if ready {
            if let Err(error) = save_previous() {
                remote_entry.fail(error.to_string());
                *entry = Some(remote_entry);
                return None;
            }
            match configure_remote_review_when_ready(
                candidate,
                config,
                args,
                None,
                remote_entry.text.trim(),
            ) {
                Ok(()) => {
                    candidate.move_selection_off_hidden_reviewed_file();
                    let RemoteOpenPhase::Preparing(candidate) = remote_entry.phase else {
                        unreachable!()
                    };
                    return Some(*candidate);
                }
                Err(error) => remote_entry.fail(error.to_string()),
            }
        }
    }
    *entry = Some(remote_entry);
    None
}
