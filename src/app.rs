use crate::{
    archive::ArchiveView,
    clipboard::Clipboard,
    config::{self, Config, Theme},
    copymode,
    docs::{self, DocsView},
    editor::{Buffer, FromDisk},
    gitgraph::{self, GitView},
    hex::HexView,
    highlight::Syntax,
    language,
    layout::{Axis, Tile},
    lsp::{self, Lsp},
    markdown::{self, Previews},
    quickdiff,
    review::{self, ChangesView, Target},
    search,
    session::{self, SavedBuffer, SavedPane, Session},
    sheet::SheetView,
    sound,
    terminal::{Launch, TerminalPane},
    textsize,
    workspace::{self, FileTree, GitInfo},
};
use anyhow::{bail, Context, Result};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

pub enum Pane {
    Editor(usize),
    Preview(Preview),
    Terminal(Box<TerminalPane>),
    /// The AI launcher; with a choice, asking which model OpenCode starts on.
    Ai(Option<ModelChoice>),
    /// Branches, commit graph and commit details (`:git`, Ctrl-b G).
    Git(Box<GitView>),
    /// What AI agents changed, to keep or undo (`:changes`, Ctrl-b v).
    Changes(Box<ChangesView>),
    /// A spreadsheet, a database (read-only) or a CSV file's rows, as a grid.
    Sheet(Box<SheetView>),
    /// A file that isn't text, read-only, as hex.
    Hex(Box<HexView>),
    /// An archive's files as a tree (zip, tar, 7z…), read-only.
    Archive(Box<ArchiveView>),
    /// The interactive documentation: your questions, an AI's answers (Ctrl-b /).
    Docs(Box<DocsView>),
}

impl Pane {
    /// The buffer it shows: an editor's, a preview's, a CSV grid's.
    pub fn buffer(&self) -> Option<usize> {
        match self {
            Pane::Editor(b) => Some(*b),
            Pane::Preview(p) => Some(p.buffer),
            Pane::Sheet(view) => view.buffer,
            _ => None,
        }
    }

    /// The file a read-only view shows: a spreadsheet, database or hex dump.
    pub fn viewed(&self) -> Option<&Path> {
        match self {
            Pane::Sheet(view) if view.buffer.is_none() => Some(&view.path),
            Pane::Hex(view) => Some(&view.path),
            Pane::Archive(view) => Some(&view.path),
            _ => None,
        }
    }

    /// A read-only view opened by browsing, which the next file browsed replaces.
    fn peeked(&mut self) -> Option<&mut bool> {
        match self {
            Pane::Sheet(view) if view.buffer.is_none() => Some(&mut view.peeked),
            Pane::Hex(view) => Some(&mut view.peeked),
            Pane::Archive(view) => Some(&mut view.peeked),
            _ => None,
        }
    }

    /// Whether it shows a file: an editor, a preview, a grid, a hex dump.
    fn document(&self) -> bool {
        matches!(
            self,
            Pane::Editor(_) | Pane::Preview(_) | Pane::Sheet(_) | Pane::Hex(_) | Pane::Archive(_)
        )
    }
}

/// Rendered, read-only view of a buffer: Markdown, or an Nmap scan report.
pub struct Preview {
    pub buffer: usize,
    pub scroll: usize,
    /// Source row the scroll was last aligned to; a moved cursor re-aligns it.
    pub synced: Option<usize>,
    /// Visible rows, recorded at draw time for paging.
    pub height: usize,
}

impl Preview {
    fn new(buffer: usize) -> Self {
        Self {
            buffer,
            scroll: 0,
            synced: None,
            height: 20,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    /// Character selection (`v`, or Shift+arrows).
    Visual,
    /// Whole-line selection (`V`).
    VisualLine,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Command,
    Search,
}
pub struct Input {
    pub kind: InputKind,
    pub text: String,
}

/// The find / replace bar over an editor (Ctrl-f, Ctrl-h), as in VS Code.
pub struct Find {
    pub buffer: usize,
    pub query: String,
    pub replace: String,
    /// The replace row is shown, and typing goes to it when `in_replace`.
    pub replacing: bool,
    pub in_replace: bool,
    pub whole_word: bool,
    /// The query was filled in for you (selection or word under the cursor); the
    /// first key typed replaces it.
    pub fresh: bool,
    /// Where the cursor was when the bar opened: the search starts there as you type.
    origin: usize,
}

/// Theme chooser: moving previews a theme live, Enter keeps it, Esc restores.
pub struct ThemePicker {
    /// Light themes first, then dark ones, each by name, as VS Code lists them.
    pub themes: Vec<ThemeChoice>,
    /// The themes the filter lets through, in that order (indexes into `themes`).
    pub shown: Vec<usize>,
    /// Which of `shown` is highlighted.
    pub selected: usize,
    pub filter: String,
    /// Theme active when the picker opened, restored on Esc.
    pub original: String,
}

/// A theme in the picker.
pub struct ThemeChoice {
    pub name: String,
    /// "built in", "your file" or "omarchy".
    pub origin: &'static str,
    /// Listed under the light themes; one that doesn't load goes with the dark.
    pub light: bool,
}

/// A line of the theme picker's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerRow {
    /// "light themes" or "dark themes", above the first of them.
    Heading(&'static str),
    /// The theme at this position of `shown`.
    Theme(usize),
}

impl ThemePicker {
    /// The list as drawn: each group of the themes shown under its heading.
    pub fn rows(&self) -> Vec<PickerRow> {
        let mut rows = Vec::with_capacity(self.shown.len() + 2);
        let mut group = None;
        for (at, &index) in self.shown.iter().enumerate() {
            let light = self.themes[index].light;
            if group != Some(light) {
                group = Some(light);
                rows.push(PickerRow::Heading(if light {
                    "light themes"
                } else {
                    "dark themes"
                }));
            }
            rows.push(PickerRow::Theme(at));
        }
        rows
    }
    /// The name of the highlighted theme.
    pub fn chosen(&self) -> Option<String> {
        let index = *self.shown.get(self.selected)?;
        Some(self.themes[index].name.clone())
    }
}

/// What the AI launcher pane says in the status line.
const LAUNCHER_HINT: &str =
    "AI launcher: 1 Codex · 2 Claude · 3 Gemini · 4 Antigravity · 5 Local (Ollama) · 6 OpenCode";

/// AI CLIs the launcher offers: (key, program, name, install hint). Your own
/// `[ai.<name>]` entries take the digits after these.
pub const AGENTS: [(char, &str, &str, &str); 6] = [
    ('1', "codex", "OpenAI Codex", "npm install -g @openai/codex"),
    (
        '2',
        "claude",
        "Claude Code",
        "see https://code.claude.com/docs",
    ),
    (
        '3',
        "gemini",
        "Gemini CLI",
        "npm install -g @google/gemini-cli",
    ),
    (
        '4',
        "agy",
        "Antigravity CLI",
        "curl -fsSL https://antigravity.google/cli/install.sh | bash",
    ),
    (
        '5',
        "local",
        "Local LLM (Ollama)",
        "curl -fsSL https://ollama.com/install.sh | sh",
    ),
    ('6', "opencode", "OpenCode", "npm install -g opencode-ai"),
];

/// The AI launcher pane asking which model OpenCode starts on: your Ollama models,
/// listed in the background (`ollama list` can be slow, or hang on a stuck server),
/// then OpenCode's own choice.
pub struct ModelChoice {
    /// The models, once listed: your model server's, else your Ollama's.
    pub models: Vec<String>,
    /// Your model server's name, when the models are its.
    pub server: Option<String>,
    /// Why there are none to offer, once that's known.
    pub problem: Option<String>,
    /// The row under the cursor: a model, or `models.len()` for OpenCode's own choice.
    pub selected: usize,
    /// The listing on its way.
    listing: Option<mpsc::Receiver<Result<Vec<String>, String>>>,
}

impl ModelChoice {
    /// A choice whose models arrive on `listing`, from your model `server` if any.
    fn new(listing: mpsc::Receiver<Result<Vec<String>, String>>, server: Option<String>) -> Self {
        Self {
            models: Vec::new(),
            server,
            problem: None,
            selected: 0,
            listing: Some(listing),
        }
    }
    /// Still waiting for the models.
    pub fn listing(&self) -> bool {
        self.listing.is_some()
    }
    /// Take the models if they've arrived; true when they did.
    fn poll(&mut self) -> bool {
        let Some(listing) = &self.listing else {
            return false;
        };
        let result = match listing.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err(match &self.server {
                Some(server) => format!("Couldn't list {server}'s models"),
                None => "Couldn't list Ollama's models".into(),
            }),
        };
        self.listing = None;
        match result {
            Ok(models) if models.is_empty() => {
                self.problem = Some(match &self.server {
                    Some(server) => format!("{server} has no models yet"),
                    None => "Ollama has no models yet · pull one: ollama pull <model>".into(),
                });
            }
            Ok(models) => self.models = models,
            Err(error) => self.problem = Some(error),
        }
        self.selected = 0;
        true
    }
}

/// Insert-mode completion popup.
pub struct Menu {
    pub items: Vec<lsp::Completion>,
    pub shown: Vec<usize>,
    pub selected: usize,
    pub buffer: usize,
    pub row: usize,
    /// Column where the word being completed starts.
    pub start: usize,
    /// It popped up while typing; Enter takes a suggestion only once you've
    /// picked one with ↑↓ (Tab always does).
    pub auto: bool,
    pub picked: bool,
    /// What it completes, and so what picking does.
    pub kind: MenuKind,
}

/// What a completion menu completes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MenuKind {
    /// The word being typed: from the language server, its keywords, your files.
    #[default]
    Words,
    /// A note's `/` menu: the block picked replaces the `/` and what was typed.
    Blocks,
    /// A code block's language, after its fence: picked, the cursor goes in.
    Languages,
    /// A link's target in a note, after its `](`: files, and `#headings`.
    Paths,
}

/// How to start an AI CLI pane.
struct AgentRun {
    run: crate::local_ai::Run,
    /// Show the pane's saved output: the CLI will not redraw its conversation.
    replay: bool,
    /// The conversation id the pane is pinned to (Claude Code).
    session: Option<String>,
    /// It starts, but not as asked: why (your model server can't be reached).
    warning: Option<String>,
}

/// Lines (from 0) as said to you: "line 6", "lines 6 and 14", "lines 2, 6 and 14".
fn line_list(lines: &[usize]) -> String {
    let numbers: Vec<String> = lines.iter().map(|l| (l + 1).to_string()).collect();
    match numbers.as_slice() {
        [] => String::new(),
        [one] => format!("line {one}"),
        [rest @ .., last] => format!("lines {} and {last}", rest.join(", ")),
    }
}

/// Flags for a built-in AI CLI: (args, replay saved output, pinned conversation id).
/// `exists(program, id)` says whether the CLI saved that conversation; `gemini_ids`
/// whether the installed Gemini CLI takes `--session-id`.
fn agent_flags(
    program: &str,
    resume: bool,
    session: Option<&str>,
    exists: &dyn Fn(&str, &str) -> bool,
    gemini_ids: bool,
    new_id: &dyn Fn() -> String,
) -> (Vec<String>, bool, Option<String>) {
    let words = |w: &[&str]| w.iter().map(|f| f.to_string()).collect::<Vec<_>>();
    match (program, resume, session) {
        ("claude", true, Some(id)) if exists(program, id) => {
            (words(&["--resume", id]), false, Some(id.to_string()))
        }
        // A session saved before panes had ids: let you pick, never guess.
        ("claude", true, None) => (words(&["--resume"]), true, None),
        // New pane, or a pinned conversation that never got a message.
        ("claude", _, id) => {
            let id = id.map_or_else(new_id, String::from);
            (words(&["--session-id", &id]), true, Some(id))
        }
        // Codex picks its own ids; Raido finds them afterwards (conversations.rs).
        ("codex", true, Some(id)) if exists(program, id) => {
            (words(&["resume", id]), false, Some(id.to_string()))
        }
        ("codex", true, Some(_)) => (Vec::new(), true, None),
        ("codex", true, None) => (words(&["resume", "--last"]), false, None),
        ("gemini", true, Some(id)) if exists(program, id) => {
            (words(&["--resume", id]), false, Some(id.to_string()))
        }
        ("gemini", _, id) if gemini_ids => {
            let id = id.map_or_else(new_id, String::from);
            (words(&["--session-id", &id]), true, Some(id))
        }
        ("gemini", true, Some(_)) => (Vec::new(), true, None),
        ("gemini", true, None) => (words(&["--resume", "latest"]), false, None),
        ("agy" | "opencode", true, _) => (words(&["--continue"]), false, None),
        _ => (Vec::new(), true, None),
    }
}

/// Start a built-in AI CLI in the mode where it doesn't ask before each command or
/// edit (`ai_auto_mode`): Claude Code in its auto mode, Codex, Gemini CLI and
/// Antigravity in their yolo modes. OpenCode only asks before reading `.env` files
/// to begin with, and Ollama's chat has no tools, so they get nothing.
fn auto_mode(program: &str, args: &mut Vec<String>) {
    let flags: &[&str] = match program {
        "claude" => &["--permission-mode", "auto"],
        "codex" => &["--dangerously-bypass-approvals-and-sandbox"],
        "gemini" => &["--yolo"],
        "agy" => &["--dangerously-skip-permissions"],
        _ => &[],
    };
    // `codex resume` takes them after its subcommand.
    let at = usize::from(args.first().is_some_and(|a| a == "resume"));
    args.splice(at..at, flags.iter().map(|f| f.to_string()));
}

/// What an AI CLI in a Raido pane is told about where it runs, so a question about
/// the editor, its panes or keys is answered from the `raido` skill rather than
/// guessed at: the user rarely says "in Raido" about the app they're in.
fn in_raido_text() -> String {
    format!(
        "You are running inside a pane of Raido, the user's terminal workspace: a modal \
         editor with a file explorer, a Git sidebar, terminal and AI panes, a docs pane \
         and Markdown notes drawn rendered. Questions about the editor, its panes, the \
         terminal here, keys, commands, settings (config.toml), themes or the AI panes \
         are about Raido: answer them from the raido skill (or Raido's manual, {}) with \
         the exact keys or commands, and never guess them.",
        crate::skill::manual().display()
    )
}

/// Tell the AI CLI it runs in Raido (see `in_raido_text`): Claude Code in its
/// system prompt; Codex as developer instructions, after any of yours from its
/// config, which a `-c` would replace. The others read the skill's description,
/// which says how to tell (Raido sets `RAIDO=1` in its panes).
fn in_raido(program: &str, args: &mut Vec<String>) {
    let text = in_raido_text();
    match program {
        "claude" => args.extend(["--append-system-prompt".to_string(), text]),
        "codex" => {
            let text = match codex_instructions() {
                Some(yours) if !yours.trim().is_empty() => format!("{yours}\n\n{text}"),
                _ => text,
            };
            let value = toml::Value::String(text).to_string();
            // `codex resume` takes it after its subcommand, as the others.
            let at = usize::from(args.first().is_some_and(|a| a == "resume"));
            args.splice(
                at..at,
                ["-c".to_string(), format!("developer_instructions={value}")],
            );
        }
        _ => {}
    }
}

/// The developer instructions in your Codex config (`$CODEX_HOME/config.toml`).
fn codex_instructions() -> Option<String> {
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().join(".codex")))?;
    codex_instructions_in(&home)
}

fn codex_instructions_in(home: &Path) -> Option<String> {
    let text = std::fs::read_to_string(home.join("config.toml")).ok()?;
    let config: toml::Value = toml::from_str(&text).ok()?;
    config
        .get("developer_instructions")?
        .as_str()
        .map(str::to_string)
}

/// How long Ctrl-b n waits for the second press that stops an agent mid-answer.
const ASK_AGAIN: Duration = Duration::from_secs(5);

/// A built-in CLI's display name ("Claude Code"), else the name itself.
fn agent_title(program: &str) -> &str {
    AGENTS
        .iter()
        .find(|a| a.1 == program)
        .map_or(program, |a| a.2)
}

/// A saved conversation id and model, as safe to hand to a CLI: ids are UUIDs (all
/// these CLIs use them) and a model is a name, so neither can be a flag of the
/// CLI's (`--yolo`) slipped in by a session file.
fn launch_values<'a>(
    session: Option<&'a str>,
    model: Option<&'a str>,
) -> (Option<&'a str>, Option<&'a str>) {
    (
        session.filter(|id| uuid_like(id)),
        model.filter(|m| !m.starts_with('-')),
    )
}

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`, in hex.
fn uuid_like(id: &str) -> bool {
    id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// A random (version 4) UUID for a new conversation id, from std's per-process
/// random hasher keys.
fn conversation_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut bytes = [0u8; 16];
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    for (i, chunk) in bytes.chunks_mut(8).enumerate() {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(nanos);
        hasher.write_usize(i);
        hasher.write_u32(std::process::id());
        chunk.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// Whether Claude Code recorded conversation `id` (it does on the first message):
/// `<config>/projects/<project>/<id>.jsonl`, config being `$CLAUDE_CONFIG_DIR` or
/// `~/.claude`.
fn claude_conversation_exists(id: &str) -> bool {
    claude_home().is_some_and(|home| claude_conversation_file(&home, id).is_some())
}

/// Where Claude Code keeps conversation `id`: in the folder of the project it began
/// in, which needn't be this one.
fn claude_conversation_file(home: &Path, id: &str) -> Option<PathBuf> {
    let file = format!("{id}.jsonl");
    std::fs::read_dir(home.join("projects"))
        .ok()?
        .flatten()
        .map(|project| project.path().join(&file))
        .find(|path| path.is_file())
}

/// Claude Code's own directory: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
fn claude_home() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().join(".claude")))
}

/// The conversation a running Claude Code is in right now. It keeps a registry
/// entry per process, `<home>/sessions/<pid>.json`, whose `sessionId` follows
/// `/resume`, `/clear` and forks, unlike the id the pane was started with.
fn claude_live_conversation(home: &Path, pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(home.join("sessions").join(format!("{pid}.json"))).ok()?;
    let entry: serde_json::Value = serde_json::from_str(&text).ok()?;
    // The entry must be this process's, not one left by an earlier one.
    if entry.get("pid").and_then(serde_json::Value::as_u64) != Some(u64::from(pid)) {
        return None;
    }
    let id = entry.get("sessionId")?.as_str()?;
    uuid_like(id).then(|| id.to_string())
}

pub struct App {
    pub root: PathBuf,
    pub config: Config,
    pub theme: Theme,
    pub syntax: Syntax,
    pub previews: Previews,
    /// Markdown notes as drawn rendered.
    pub live: crate::livemd::Cache,
    /// The terminal's Backspace sends ^H (see `platform::erase_is_ctrl_h`): Ctrl-H
    /// is read as Backspace, as that's the key you pressed.
    pub backspace_sends_ctrl_h: bool,
    pub buffers: Vec<Buffer>,
    pub panes: BTreeMap<usize, Pane>,
    pub tiles: Tile,
    pub focused: usize,
    pub sidebar_focus: bool,
    pub sidebar_visible: bool,
    /// Kept on screen with `Ctrl-b s` in a window too small for it, where it would
    /// hide by itself ([`App::sidebar_room`]).
    pub sidebar_pinned: bool,
    /// Whether the sidebar was drawn last time, and whether it had room then: it
    /// says why it went when the window gets too small for it.
    pub sidebar_shown: bool,
    pub sidebar_had_room: Option<bool>,
    pub tree: FileTree,
    pub mode: Mode,
    pub prefix: bool,
    pub input: Option<Input>,
    pub message: String,
    pub error: bool,
    /// The F1 field guide, docked beside the panes while you keep working.
    pub help: bool,
    /// The guide has the keyboard: plain arrows and paging keys scroll it.
    pub help_focus: bool,
    pub help_scroll: usize,
    pub zoom: bool,
    pub running: bool,
    pub git: GitInfo,
    pub git_focus: bool,
    pub git_selected: usize,
    pub rectangles: Vec<(usize, Rect)>,
    /// The minimaps on screen, for clicks.
    pub minimaps: Vec<crate::minimap::Placed>,
    /// A minimap being dragged: the map, the row it was picked up at, and the
    /// editor's scroll then.
    minimap_drag: Option<(crate::minimap::Placed, u16, usize)>,
    /// Where the panes were laid out when last drawn (none while one is maximized).
    pub panes_area: Rect,
    /// The line between panes being dragged with the mouse to resize them, and
    /// the pane it was picked up on, focused if it is let go without moving.
    divider: Option<(crate::layout::Divider, Option<usize>)>,
    /// The left button went down in this pane (drawn at this rect, at this cell);
    /// a drag from there selects text in it.
    press: Option<(usize, Rect, (u16, u16))>,
    /// When the left button went down: a quick slip isn't a drag.
    pressed: Instant,
    /// The last click's time and cell, to tell a double click.
    last_click: Option<(Instant, (u16, u16))>,
    /// Text selected with the mouse in a pane other than an editor.
    pub grab: Option<crate::grab::Grab>,
    /// The editor selection the mouse made and copied, as (buffer, anchor):
    /// pasting over it puts in what was copied before it.
    mouse_copy: Option<(usize, usize)>,
    /// A click on a link outside an editor (the pane, its text area, the cell):
    /// the link is read off the screen and opened when next drawn.
    pub link_click: Option<(usize, Rect, (u16, u16))>,
    pub redraw: bool,
    pub count: String,
    pending: Option<char>,
    pub clipboard: Clipboard,
    pub lsp: Lsp,
    /// Hover documentation shown near the cursor until the next key.
    pub hover: Option<String>,
    pub menu: Option<Menu>,
    pub picker: Option<ThemePicker>,
    /// Ctrl-p: open a file by a few of its letters.
    pub finder: Option<crate::finder::Finder>,
    /// The project's files as the finder last read them, shown while it reads again.
    known_files: Vec<String>,
    /// Files opened, most recent first, relative to the root: the finder lists them
    /// first.
    recent: Vec<String>,
    /// Buffer opened by browsing the sidebar, and its revision then. It is reused
    /// for the next browsed file unless it was opened with Enter or edited.
    peek: Option<(usize, u64)>,
    /// A pane browsing filled with a file that was open already: (pane, buffer, its
    /// revision then). The next file browsed takes its place there, as it takes the
    /// preview's, unless that file was opened with Enter or edited.
    peek_pane: Option<(usize, usize, u64)>,
    /// The editor browsing previews in, and what it showed before: put back when the
    /// file browsed to opens beside it instead (Ctrl-o).
    browsed_over: Option<(usize, Pane)>,
    /// The agent skill was installed or refreshed this session.
    skill_ready: bool,
    /// Screen position of the editor cursor, recorded at draw time for popups.
    pub cursor_at: Option<(u16, u16)>,
    /// Positions to return to with Ctrl-o after go-to-definition.
    jumps: Vec<(PathBuf, usize, usize)>,
    /// Mode to return to when a selection ends (Shift+arrows from insert mode).
    visual_from: Mode,
    next_pane: usize,
    git_receiver: Option<Receiver<GitInfo>>,
    last_git: Instant,
    last_reload: Instant,
    /// What each AI pane's agent works with (model, effort), from its conversation.
    pub agent_models: HashMap<usize, crate::agent_model::Watch>,
    /// Raido's window has the focus (the terminal reports it).
    window_focused: bool,
    /// macOS: readies screenshots on the clipboard for ⌘V (`paste_screenshots`).
    clipboard_watch: Option<crate::screenshot::Watcher>,
    /// The terminal app Raido runs in, found when the clipboard watcher first starts.
    terminal_app: Option<crate::screenshot::Host>,
    /// Ctrl-b n on an AI pane still answering: the pane, and when you were asked to
    /// press it again.
    new_conversation_asked: Option<(usize, Instant)>,
    /// Where screenshots handed to agents are kept.
    pub image_folder: Option<PathBuf>,
    /// The pane last told it has the focus, for programs that ask (`CSI ? 1004 h`).
    focus_told: Option<usize>,
    last_model_check: Instant,
    /// When Codex panes' new conversations were last looked for.
    last_codex_find: Instant,
    /// When the open files were last compared with the disk.
    last_disk_check: Instant,
    /// When the explorer last looked for files made or removed outside it.
    last_tree_check: Instant,
    theme_stamp: Option<std::time::SystemTime>,
    completion: Option<(String, usize)>,
    /// Last session JSON written to `.raido/session.json`, to skip unchanged saves.
    session_json: String,
    last_session: Instant,
    /// Autosave this project's session (`:session forget` turns it off until restart).
    session_enabled: bool,
    /// The terminal's answer to a text size change.
    text_size: Option<Receiver<Result<textsize::Changed>>>,
    /// Right after Ctrl-b +, `-` or `0`, those keys repeat without the prefix.
    text_size_repeat: Option<Instant>,
    /// `raido FILE` typed in a terminal pane arrives here.
    pub remote: Option<crate::remote::Server>,
    /// Claude Code's IDE connection (see `ide`).
    pub ide: Option<crate::ide::Server>,
    /// Where you were in the last focused editor: the file, cursor and selection.
    pub editor_spot: Option<crate::ide::Spot>,
    /// The AI pane focused last, where Ctrl-b i sends a reference.
    last_ai: Option<usize>,
    /// The shell pane focused last: a new shell starts where it has `cd`'d to.
    last_shell: Option<usize>,
    /// Quick diff gutter marks, by buffer.
    pub diffs: HashMap<usize, quickdiff::State>,
    /// Copy mode in a terminal pane (Ctrl-b [).
    pub copy: Option<copymode::CopyMode>,
    /// Copy view (Ctrl-b Z): only the focused pane's text, edge to edge, so the
    /// terminal's own mouse selection picks up nothing else. Holds when it began,
    /// for the hint shown briefly at the start.
    pub copy_view: Option<Instant>,
    /// The find / replace bar (Ctrl-f, Ctrl-h).
    pub find: Option<Find>,
    /// The replace text and whole-word choice from the last find, for the next one.
    find_last: (String, bool),
    /// Where the explorer's entries, the sidebar's Git section and the guide were
    /// last drawn, for the mouse.
    pub explorer_rows: Rect,
    pub git_area: Rect,
    pub help_area: Rect,
    /// Docked panes (Ctrl-b d), oldest first: still running and still in the
    /// layout, just not drawn, so they come back to the same place and size.
    pub docked: Vec<usize>,
    /// Why a pane restored just now didn't start quite as it was (an unreachable
    /// model server), for the "Session restored" line.
    restore_warning: Option<String>,
    /// AI panes closed in this run, oldest first: (CLI, its conversation). Opening
    /// that CLI again reopens the newest one.
    closed_agents: Vec<(String, Option<String>)>,
    /// `n` in the AI launcher: the next CLI starts a new conversation.
    pub fresh_launch: bool,
    /// The dock list (Ctrl-b D) is open, with this entry selected.
    pub dock_list: Option<usize>,
    /// Where each docked pane's tab was drawn in the top bar, for clicks.
    pub dock_tabs: Vec<(usize, Rect)>,
    /// Find in files (Ctrl-f in the explorer), shown in place of the file tree.
    pub explorer_search: Option<search::Search>,
    /// The result shown on each row of that list, for clicks.
    pub search_lines: Vec<Option<usize>>,
    /// The word (buffer, row, start column) completions were last asked for while
    /// typing, so each word asks the language server once.
    asked: Option<(usize, usize, usize)>,
    /// The completions on their way were asked for by typing (not Ctrl-Space or a
    /// trigger character like `.`): they're for that word only.
    asked_by_typing: bool,
    /// Ctrl-b y: the mouse is handed back to the terminal (select, ⌘C) with the
    /// layout unchanged, until Ctrl-b y again.
    pub mouse_released: bool,
    /// Resize mode (Ctrl-b r): arrows resize the focused pane until Enter or Esc.
    pub resizing: bool,
    /// Move mode (Ctrl-b w): arrows move the focused pane until Enter or Esc.
    pub moving: bool,
    /// Files AI agents changed that you haven't kept or undone yet.
    pub changes: review::Changes,
}

/// How a file opens: [`App::open`] shows it in the editor you're in, in place of the
/// file there; Ctrl-o gives it a pane of its own beside that editor, which stays as
/// it is (an empty pane is filled instead); going to a definition or back shows it
/// in the pane you're in even when it is on screen elsewhere; browsing the explorer
/// or Git list previews it in the editor.
#[derive(Clone, Copy, PartialEq)]
enum Open {
    Replace,
    Beside,
    Here,
    Peek,
}

/// The key that opens a file beside the editor where Enter opens it in its place:
/// Ctrl-o in every terminal, and Alt-Enter or Shift-Enter in those that send them
/// apart from Enter (macOS Terminal sends neither).
fn opens_beside(key: &KeyEvent) -> bool {
    match key.code {
        KeyCode::Char('o') => key.modifiers.contains(KeyModifiers::CONTROL),
        KeyCode::Enter => key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT),
        _ => false,
    }
}

impl App {
    pub fn new(root: PathBuf, initial: Option<PathBuf>, demo: bool) -> Result<Self> {
        let config = Config::load()?;
        // A broken user theme must not stop Raido from starting.
        let (theme, theme_error) = match config::load_theme(&config.theme) {
            Ok(theme) => (theme, None),
            Err(error) => (Theme::default(), Some(format!("{error:#}"))),
        };
        let theme_stamp = config::theme_stamp(&config.theme);
        let tree = FileTree::new(root.clone())?;
        let mut panes = BTreeMap::new();
        panes.insert(0, Pane::Editor(0));
        let mut lsp = Lsp::new(root.clone(), config.lsp_enabled, config.lsp.clone());
        lsp.schemas = config.lsp_schemas;
        lsp.tab_width = config.tab_width;
        let mut app = Self {
            syntax: Syntax::new(&theme),
            previews: Previews::default(),
            live: crate::livemd::Cache::default(),
            backspace_sends_ctrl_h: false,
            root: root.clone(),
            config,
            theme,
            buffers: vec![Buffer::empty()],
            panes,
            tiles: Tile::Leaf(0),
            focused: 0,
            sidebar_focus: false,
            sidebar_visible: true,
            sidebar_pinned: false,
            sidebar_shown: false,
            sidebar_had_room: None,
            tree,
            mode: Mode::Normal,
            prefix: false,
            input: None,
            message: "Welcome to Raido. F1 opens the field guide.".into(),
            error: false,
            help: false,
            help_focus: false,
            help_scroll: 0,
            zoom: false,
            running: true,
            git: GitInfo::default(),
            git_focus: false,
            git_selected: 0,
            rectangles: Vec::new(),
            minimaps: Vec::new(),
            minimap_drag: None,
            panes_area: Rect::default(),
            divider: None,
            press: None,
            pressed: Instant::now(),
            last_click: None,
            grab: None,
            mouse_copy: None,
            link_click: None,
            redraw: true,
            count: String::new(),
            pending: None,
            clipboard: Clipboard::default(),
            lsp,
            hover: None,
            menu: None,
            picker: None,
            finder: None,
            known_files: Vec::new(),
            recent: Vec::new(),
            peek: None,
            peek_pane: None,
            browsed_over: None,
            skill_ready: false,
            cursor_at: None,
            jumps: Vec::new(),
            visual_from: Mode::Normal,
            next_pane: 1,
            git_receiver: Some(workspace::refresh_git(root.clone())),
            last_git: Instant::now(),
            last_reload: Instant::now(),
            agent_models: HashMap::new(),
            window_focused: true,
            clipboard_watch: None,
            terminal_app: None,
            new_conversation_asked: None,
            image_folder: crate::screenshot::keep_folder(),
            focus_told: None,
            last_model_check: Instant::now() - MODEL_CHECK,
            last_codex_find: Instant::now() - CODEX_FIND,
            last_disk_check: Instant::now(),
            last_tree_check: Instant::now(),
            theme_stamp,
            completion: None,
            session_json: String::new(),
            last_session: Instant::now(),
            session_enabled: true,
            text_size: None,
            text_size_repeat: None,
            remote: None,
            ide: None,
            editor_spot: None,
            last_ai: None,
            last_shell: None,
            diffs: HashMap::new(),
            copy: None,
            find: None,
            find_last: (String::new(), false),
            explorer_rows: Rect::default(),
            git_area: Rect::default(),
            help_area: Rect::default(),
            docked: Vec::new(),
            restore_warning: None,
            closed_agents: Vec::new(),
            fresh_launch: false,
            dock_list: None,
            dock_tabs: Vec::new(),
            explorer_search: None,
            search_lines: Vec::new(),
            asked: None,
            asked_by_typing: false,
            mouse_released: false,
            resizing: false,
            moving: false,
            copy_view: None,
            changes: review::Changes::new(root.clone()),
        };
        if let Some(path) = initial {
            app.open(&path)?;
        }
        if demo {
            let ai = app.add_pane(Pane::Ai(None), Axis::Horizontal);
            if let Tile::Split { percent, .. } = &mut app.tiles {
                *percent = 63;
            }
            app.focused = ai;
            app.open_terminal(None, Some(Axis::Vertical))?;
            app.focused = 0;
            app.message = "All systems in view.  Code · shell · AI · Git".into();
        }
        if app.config.git_pane {
            let focused = app.focused;
            app.git_pane()?;
            app.focused = focused;
        }
        if let Some(error) = theme_error {
            app.fail(format!("Theme failed, using phosphor: {error}"));
        }
        Ok(app)
    }
    pub fn notice(&mut self, message: impl Into<String>) {
        self.message = message.into();
        self.error = false;
        self.redraw = true;
    }
    pub fn fail(&mut self, error: impl std::fmt::Display) {
        self.message = error.to_string();
        self.error = true;
        self.redraw = true;
    }
    pub fn buffer_id(&self) -> Option<usize> {
        if let Some(Pane::Editor(id)) = self.panes.get(&self.focused) {
            Some(*id)
        } else {
            None
        }
    }
    pub fn preview_buffer(&self) -> Option<usize> {
        if let Some(Pane::Preview(p)) = self.panes.get(&self.focused) {
            Some(p.buffer)
        } else {
            None
        }
    }
    pub fn active_buffer(&mut self) -> Option<&mut Buffer> {
        let id = self.buffer_id()?;
        self.buffers.get_mut(id)
    }
    pub fn add_pane(&mut self, pane: Pane, axis: Axis) -> usize {
        let id = self.next_pane;
        self.next_pane += 1;
        self.panes.insert(id, pane);
        self.tiles.split(self.focused, id, axis);
        self.focused = id;
        self.sidebar_focus = false;
        self.zoom = false;
        self.mode = Mode::Normal;
        id
    }
    /// Open a file in the editor you're in, in place of the file there (that one
    /// stays open: Tab or `:bn` brings it back); or go to the pane showing it
    /// already.
    pub fn open(&mut self, path: &Path) -> Result<()> {
        self.open_file(path, Open::Replace)
    }
    /// Remember `path` as opened just now, for the finder.
    fn opened(&mut self, path: &Path) {
        let root = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        let Ok(relative) = path
            .strip_prefix(&root)
            .or_else(|_| path.strip_prefix(&self.root))
        else {
            return;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        self.recent.retain(|r| *r != relative);
        self.recent.insert(0, relative);
        self.recent.truncate(50);
    }
    /// Ctrl-p: the finder, on the project's files, those opened last first (the open
    /// buffers' too, as a session brings them back).
    fn open_finder(&mut self) {
        for path in self.buffers.iter().rev().filter_map(|b| b.path.clone()) {
            let root = self
                .root
                .canonicalize()
                .unwrap_or_else(|_| self.root.clone());
            if let Ok(relative) = path.strip_prefix(&root) {
                let relative = relative.to_string_lossy().replace('\\', "/");
                if !self.recent.contains(&relative) {
                    self.recent.push(relative);
                }
            }
        }
        self.finder = Some(crate::finder::Finder::new(
            &self.root,
            self.known_files.clone(),
            self.recent.clone(),
        ));
        self.sidebar_focus = false;
    }
    fn finder_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Ctrl-q and the Ctrl-b prefix still work: close the finder, then act on them.
        if ctrl && matches!(key.code, KeyCode::Char('q' | 'b')) {
            self.finder = None;
            return self.key(key);
        }
        let Some(finder) = self.finder.as_mut() else {
            return Ok(());
        };
        if opens_beside(&key) {
            let finder = self.finder.take().expect("finder open");
            return self.finder_open(&finder, Open::Beside);
        }
        match key.code {
            KeyCode::Esc => self.finder = None,
            KeyCode::Enter => {
                let finder = self.finder.take().expect("finder open");
                return self.finder_open(&finder, Open::Replace);
            }
            KeyCode::Up | KeyCode::BackTab => finder.step(-1),
            KeyCode::Char('p' | 'k') if ctrl => finder.step(-1),
            KeyCode::Down | KeyCode::Tab => finder.step(1),
            KeyCode::Char('n' | 'j') if ctrl => finder.step(1),
            KeyCode::PageUp => finder.step(-10),
            KeyCode::PageDown => finder.step(10),
            KeyCode::Char('u') if ctrl => {
                finder.query.clear();
                finder.refilter();
            }
            KeyCode::Backspace => {
                finder.query.pop();
                finder.refilter();
            }
            KeyCode::Char(c) if !ctrl => {
                finder.query.push(c);
                finder.refilter();
            }
            _ => {}
        }
        Ok(())
    }
    /// Enter in the finder (Ctrl-o: beside the editor): the chosen file, at the line
    /// after a `:` (`main.rs:42`); with none, the path typed: a folder shown in the
    /// explorer, else a new file.
    fn finder_open(&mut self, finder: &crate::finder::Finder, how: Open) -> Result<()> {
        let (typed, line) = finder.target();
        let typed = typed.trim();
        if !typed.is_empty() && self.root.join(typed).is_dir() {
            return self.show_folder(&self.root.join(typed));
        }
        match finder.chosen() {
            Some(file) => self.open_file(Path::new(file), how)?,
            None if !typed.is_empty() => self.open_file(Path::new(typed), how)?,
            None => return Ok(()),
        }
        if let (Some(line), Some(b)) = (line, self.active_buffer()) {
            b.goto(line);
        }
        Ok(())
    }
    /// Keep the quick diff of every buffer on screen current; with `refetch`, ask Git
    /// for the index versions again (something may have been staged or committed).
    fn update_diffs(&mut self, refetch: bool) -> bool {
        let shown: BTreeSet<usize> = self
            .panes
            .values()
            .filter_map(|pane| match pane {
                Pane::Editor(id) => Some(*id),
                _ => None,
            })
            .collect();
        let mut changed = false;
        for id in shown {
            let Some(buffer) = self.buffers.get(id) else {
                continue;
            };
            let Some(path) = buffer.path.clone() else {
                changed |= self.diffs.remove(&id).is_some();
                continue;
            };
            let state = self.diffs.entry(id).or_default();
            if state.path.as_ref() != Some(&path) {
                *state = quickdiff::State::new(path);
                state.refetch();
            } else if refetch {
                state.refetch();
            }
            changed |= state.update(buffer.revision, || buffer.text.to_string());
        }
        changed
    }
    /// `raido PATH` from one of Raido's terminals: open the file here instead of
    /// nesting another Raido; a folder of this project is shown in the explorer.
    fn remote_open(&mut self, path: &Path) -> crate::remote::Reply {
        use crate::remote::Reply;
        if path.is_dir() {
            let Ok(dir) = path.canonicalize() else {
                return Reply::Failed(format!("Cannot open {}", path.display()));
            };
            if !dir.starts_with(&self.root) {
                return Reply::Elsewhere;
            }
            self.sidebar_visible = true;
            if dir != self.root {
                self.tree.reveal(&dir);
                self.tree.expanded.insert(dir.clone());
                let _ = self.tree.refresh();
            }
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            return Reply::Opened(format!(
                "Raido is already open here; {} is in the explorer",
                workspace::printable(&name)
            ));
        }
        match self.open_from_terminal(path) {
            Ok(name) => {
                self.notice(format!("Opened {name} from the terminal"));
                Reply::Opened(format!("Opened {name} in Raido"))
            }
            Err(error) => {
                let error = format!("{error:#}");
                self.fail(error.clone());
                Reply::Failed(error)
            }
        }
    }
    /// Show PATH in a pane of its own beside the terminal (or focus the pane already
    /// showing it). A file that doesn't exist yet opens as a new buffer.
    fn open_from_terminal(&mut self, path: &Path) -> Result<String> {
        if crate::sheet::is_spreadsheet(path)
            || crate::sheet::is_database(path)
            || crate::archive::format(path).is_some()
            || crate::hex::is_binary(path)
        {
            self.open(path)?;
            return Ok(workspace::printable(
                &path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ));
        }
        let fresh = Buffer::open_with(path, self.config.line_endings)?;
        let key = fresh.path.clone().context("Missing file name")?;
        let id = match self
            .buffers
            .iter()
            .position(|b| b.path.as_ref() == Some(&key))
        {
            Some(id) => id,
            None => {
                self.buffers.push(fresh);
                self.buffers.len() - 1
            }
        };
        let name = self.buffers[id].name();
        let shown = self
            .panes
            .iter()
            .find_map(|(&pane, p)| (p.buffer() == Some(id)).then_some(pane));
        if let Some(pane) = shown {
            self.focused = pane;
            self.sidebar_focus = false;
            self.mode = Mode::Normal;
            return Ok(name);
        }
        let document = matches!(
            self.panes.get(&self.focused),
            Some(Pane::Editor(_) | Pane::Preview(_))
        );
        if !document && self.panes.len() < 12 {
            let wide = self
                .rectangles
                .iter()
                .find(|(pane, _)| *pane == self.focused)
                .is_none_or(|(_, area)| area.width >= 80);
            let axis = if wide {
                Axis::Horizontal
            } else {
                Axis::Vertical
            };
            self.add_pane(Pane::Editor(id), axis);
        }
        self.open(&key)?;
        Ok(name)
    }
    /// Zoom in / out: ask the terminal window for bigger or smaller text. Raido's
    /// layout follows the resize that results.
    fn change_text_size(&mut self, step: textsize::Step) {
        self.text_size = Some(textsize::change(step));
        // `:font size 13` is no key to repeat.
        if !matches!(step, textsize::Step::To(_)) {
            self.text_size_repeat = Some(Instant::now());
        }
    }
    /// The terminal's answer to a text size change. Where Raido sets the size
    /// (Terminal.app) it's kept for the next launch, the way the theme picker keeps
    /// a theme: `font_size` in config.toml, written for you.
    fn text_size_changed(&mut self, changed: textsize::Changed) {
        use textsize::Remember;
        let keep = match changed.remember {
            Remember::Size(size) => Some(size),
            Remember::Default => None,
            Remember::Nothing => {
                self.notice(changed.status);
                return;
            }
        };
        match config::save_font_size(keep) {
            Ok(_) => {
                self.config.font_size = keep;
                let hint = if keep.is_some() {
                    " · Ctrl-b 0 default"
                } else {
                    ""
                };
                self.notice(format!("{} · kept for next time{hint}", changed.status));
            }
            Err(error) => self.fail(format!("{} (not kept: {error:#})", changed.status)),
        }
    }
    /// `:font size N`: Raido sizes Terminal.app itself and keeps the size; other
    /// terminals get it saved in their own config.
    fn font_size(&mut self, size: f32) -> Result<()> {
        if textsize::sets_size() {
            if !(6.0..=72.0).contains(&size) {
                bail!("Pick a text size between 6 and 72");
            }
            self.change_text_size(textsize::Step::To(size));
        } else {
            let message = crate::fonts::set_size(crate::fonts::detect(), size)?;
            self.notice(message);
        }
        Ok(())
    }
    /// Show the file highlighted in the sidebar without leaving the sidebar.
    /// Keys in the explorer's find-in-files view: typing searches, arrows preview,
    /// Enter opens, Esc goes back to the file tree.
    fn explorer_search_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(search) = self.explorer_search.as_mut() else {
            return Ok(());
        };
        let last = search.hits.len().saturating_sub(1);
        let mut restart = false;
        match key.code {
            KeyCode::Esc => {
                self.explorer_search = None;
                return Ok(());
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                let step: isize = match key.code {
                    KeyCode::Up => -1,
                    KeyCode::Down => 1,
                    KeyCode::PageUp => -SIDEBAR_PAGE,
                    _ => SIDEBAR_PAGE,
                };
                search.selected = search.selected.saturating_add_signed(step).min(last);
                return self.show_hit(Open::Peek);
            }
            _ if opens_beside(&key) => return self.show_hit(Open::Beside),
            KeyCode::Enter => return self.show_hit(Open::Replace),
            KeyCode::Tab => {
                self.git_focus = true;
                return Ok(());
            }
            KeyCode::Backspace => restart = search.query.pop().is_some(),
            KeyCode::Char('u') if ctrl => {
                restart = !search.query.is_empty();
                search.query.clear();
            }
            KeyCode::Char('v') if ctrl => {
                let (text, _) = self.clipboard.paste();
                self.explorer_search_type(&text);
                return Ok(());
            }
            KeyCode::Char(c) if !ctrl => {
                search.query.push(c);
                restart = true;
            }
            _ => {}
        }
        if restart {
            search.start(&self.root);
        }
        Ok(())
    }
    /// Text typed or pasted into the explorer's search (its first line).
    fn explorer_search_type(&mut self, text: &str) {
        let text: String = text
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        if let Some(search) = self.explorer_search.as_mut() {
            search.query.push_str(&text);
            search.start(&self.root);
        }
    }
    /// Open the selected search result at its line, the match highlighted, as `how`
    /// says: browsing previews it and keeps the explorer focused.
    fn show_hit(&mut self, how: Open) -> Result<()> {
        let Some(search) = &self.explorer_search else {
            return Ok(());
        };
        let Some(hit) = search.hits.get(search.selected).cloned() else {
            return Ok(());
        };
        let query = search.query.clone();
        let path = self.root.join(&hit.path);
        self.open_file(&path, how)?;
        if how != Open::Peek {
            self.sidebar_focus = false;
        }
        let canonical = path.canonicalize().unwrap_or(path);
        if let Some(b) = self
            .buffers
            .iter_mut()
            .find(|b| b.path.as_ref() == Some(&canonical))
        {
            if let Some(line) = hit.line {
                b.row = line.min(b.lines().saturating_sub(1));
                b.col = hit.col;
                b.clamp();
                b.scroll = b.row.saturating_sub(5);
            }
            b.search = query.clone();
            b.search_case = query.chars().any(char::is_uppercase);
            b.search_word = false;
        }
        Ok(())
    }
    fn peek_selected(&mut self) {
        let path = if self.git_focus {
            self.git
                .changes
                .get(self.git_selected)
                .map(|(_, p)| self.root.join(p))
        } else {
            self.tree
                .entries
                .get(self.tree.selected)
                .filter(|e| !e.directory)
                .map(|e| e.path.clone())
        };
        if let Some(path) = path.filter(|p| p.is_file()) {
            if let Err(error) = self.open_file(&path, Open::Peek) {
                self.notice(format!("Can't preview {}: {error}", path.display()));
            }
        }
    }
    /// A pane on screen showing nothing yet: an empty, unnamed buffer.
    fn blank(&self, pane: usize) -> bool {
        let shown = match self.panes.get(&pane) {
            Some(p) if p.viewed().is_none() => p.buffer(),
            _ => None,
        };
        shown.is_some_and(|id| {
            let b = &self.buffers[id];
            b.path.is_none() && !b.dirty && b.text.len_chars() == 0
        }) && self.tiles.contains(pane)
    }
    /// A pane on screen showing a file only being browsed, which the next file
    /// browsed replaces.
    fn browsed(&self, pane: usize) -> bool {
        let browsed = match self.panes.get(&pane) {
            Some(Pane::Sheet(view)) if view.buffer.is_none() => view.peeked,
            Some(Pane::Hex(view)) => view.peeked,
            Some(Pane::Archive(view)) => view.peeked,
            Some(p) => p.buffer().is_some_and(|id| {
                self.peek_slot() == Some(id)
                    || self.peek_pane == Some((pane, id, self.buffers[id].revision))
            }),
            None => false,
        };
        browsed && self.tiles.contains(pane)
    }
    /// A document pane that is filled rather than split or replaced when a file
    /// opens: one showing nothing yet or a file only being browsed. The focused
    /// pane first, then the others on screen.
    fn spare_pane(&self) -> Option<usize> {
        std::iter::once(self.focused)
            .chain(self.panes.keys().copied())
            .find(|&pane| self.blank(pane) || self.browsed(pane))
    }
    /// The editor a file opens in or beside: the focused one, else the first on
    /// screen. Any document pane: an editor, a rendered note, a grid, a hex dump.
    fn editor_pane(&self) -> Option<usize> {
        if self.panes.get(&self.focused).is_some_and(Pane::document) {
            return Some(self.focused);
        }
        self.panes
            .iter()
            .find(|(pane, p)| self.tiles.contains(**pane) && p.document())
            .map(|(pane, _)| *pane)
    }
    /// Show `view`, a file that isn't on screen yet, as `how` asks. `spare` is
    /// [`App::spare_pane`] and `over` the editor browsing previewed in, both as
    /// they were before the file was read. True when 12 panes are open, so that
    /// the file took the editor's place instead of going beside it.
    fn place(
        &mut self,
        how: Open,
        view: Pane,
        spare: Option<usize>,
        over: Option<(usize, Pane)>,
    ) -> bool {
        let target = self.editor_pane();
        let focused = (target == Some(self.focused)).then_some(self.focused);
        match how {
            // In the pane browsing uses, else in the editor, which comes back when
            // the file opens beside it.
            Open::Peek => {
                if let Some(pane) = spare.or(target) {
                    self.focused = pane;
                    let was = self.panes.insert(pane, view);
                    self.browsed_over = match over {
                        Some((at, was)) if at == pane => Some((pane, was)),
                        _ if spare.is_some() => None,
                        _ => was.map(|was| (pane, was)),
                    };
                }
                false
            }
            // An empty pane is filled; else beside the editor, leaving it as it is.
            Open::Beside => {
                let blank = std::iter::once(self.focused)
                    .chain(self.panes.keys().copied())
                    .find(|&pane| self.blank(pane));
                match (blank, target) {
                    (Some(blank), _) => {
                        self.focused = blank;
                        self.panes.insert(blank, view);
                        false
                    }
                    (None, Some(beside)) if self.panes.len() < 12 => {
                        self.focused = beside;
                        self.add_pane(view, self.split_axis(beside));
                        false
                    }
                    (None, Some(full)) => {
                        self.focused = full;
                        self.panes.insert(full, view);
                        true
                    }
                    (None, None) => {
                        self.add_pane(view, Axis::Horizontal);
                        false
                    }
                }
            }
            // In the editor you're in; from elsewhere, in a pane showing nothing
            // yet or a file browsed, else in the first editor on screen.
            Open::Replace | Open::Here => {
                match focused.or(spare).or(target) {
                    Some(pane) => {
                        self.focused = pane;
                        self.panes.insert(pane, view);
                    }
                    None => {
                        self.add_pane(view, Axis::Horizontal);
                    }
                }
                false
            }
        }
    }
    /// Ctrl-o on a file `pane` shows already: when browsing put it there in place
    /// of the file in `over`, that file comes back and the one browsed to moves
    /// beside it; else that pane is focused.
    fn beside_shown(&mut self, pane: usize, over: Option<(usize, Pane)>) {
        self.focused = pane;
        let moved = match over {
            Some((at, was)) if at == pane && self.panes.len() < 12 => self.panes.insert(pane, was),
            _ => None,
        };
        match moved {
            Some(mut view) => {
                if let Some(peeked) = view.peeked() {
                    *peeked = false;
                }
                self.add_pane(view, self.split_axis(pane));
            }
            None => {
                if let Some(peeked) = self.panes.get_mut(&pane).and_then(Pane::peeked) {
                    *peeked = false;
                }
            }
        }
    }
    /// Side by side while both halves keep about 60 columns of code, else one above
    /// the other.
    fn split_axis(&self, pane: usize) -> Axis {
        match self.rectangles.iter().find(|(id, _)| *id == pane) {
            Some((_, area)) if area.width < 120 && area.height >= 16 => Axis::Vertical,
            _ => Axis::Horizontal,
        }
    }
    fn open_file(&mut self, path: &Path, how: Open) -> Result<()> {
        let peek = how == Open::Peek;
        let spare = self.spare_pane();
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        if crate::sheet::is_spreadsheet(&path) || crate::sheet::is_database(&path) {
            return self.open_viewer(
                &path,
                how,
                "[ ] sheets · / find · y copy",
                |path, peek| Pane::Sheet(Box::new(SheetView::open(path, peek, None))),
            );
        }
        // Archives as a tree of their files, read by Raido itself.
        if crate::archive::format(&path).is_some() {
            return self.open_viewer(
                &path,
                how,
                "Enter opens a file · / find · c E fold",
                |path, peek| Pane::Archive(Box::new(ArchiveView::open(path, peek, None))),
            );
        }
        // Anything else that isn't text: as hex.
        if crate::hex::is_binary(&path) {
            return self.open_viewer(
                &path,
                how,
                "/ finds text or hex bytes · y copies a row",
                |path, peek| Pane::Hex(Box::new(HexView::open(path, peek, 0))),
            );
        }
        let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
        // What the editor browsing previews in showed before, while it still does.
        let over = self
            .browsed_over
            .take()
            .filter(|(pane, _)| self.browsed(*pane));
        // Browsing previews in an editor that's open; it never opens the first.
        if peek && self.editor_pane().is_none() {
            return Ok(());
        }
        let existing = self
            .buffers
            .iter()
            .position(|b| b.path.as_ref() == Some(&canonical));
        let id = if let Some(id) = existing {
            id
        } else if let Some(slot) = self.peek_slot().filter(|_| peek) {
            // Replace the previous preview instead of piling up buffers.
            let mut fresh = Buffer::open_with(&path, self.config.line_endings)?;
            fresh.revision = self.buffers[slot].revision + 1;
            self.buffers[slot] = fresh;
            self.lsp.diagnostics.remove(&slot);
            slot
        } else {
            let b = Buffer::open_with(&path, self.config.line_endings)?;
            self.buffers.push(b);
            self.buffers.len() - 1
        };
        if peek {
            if existing.is_none() {
                self.peek = Some((id, self.buffers[id].revision));
            }
        } else if self.peek.is_some_and(|(p, _)| p == id) {
            self.peek = None;
        }
        if !peek {
            self.opened(&canonical);
        }
        // A file whose line endings `line_endings` changed says so as it opens.
        let eol = match &self.buffers[id] {
            b if existing.is_none() && b.eol_changed => {
                let (was, now) = if b.crlf {
                    ("\\n", "\\r\\n")
                } else {
                    ("\\r\\n", "\\n")
                };
                format!(" · its {was} line endings become {now} when saved (line_endings)")
            }
            _ => String::new(),
        };
        // Existing Markdown files and Nmap scans open rendered; new or empty ones open
        // for writing. A note drawn rendered as it's edited (`markdown_live`) opens
        // in the editor.
        let live = self
            .live
            .rendered(id, &self.buffers[id], self.config.markdown_live);
        let rendered = !live
            && markdown::kind(&self.buffers[id]).is_some()
            && self.buffers[id].text.len_chars() > 0;
        // CSV and TSV open as a grid, the same way.
        let table = !rendered
            && crate::sheet::is_table(&self.buffers[id])
            && self.buffers[id].text.len_chars() > 0;
        let mut grid = table.then(|| Box::new(SheetView::from_buffer(&self.buffers[id], id)));
        let mut view = move || {
            if rendered {
                Pane::Preview(Preview::new(id))
            } else if let Some(grid) = grid.take() {
                Pane::Sheet(grid)
            } else {
                Pane::Editor(id)
            }
        };
        let shown = self
            .panes
            .iter()
            .find(|(pane, p)| self.tiles.contains(**pane) && p.buffer() == Some(id))
            .map(|(pane, _)| *pane);
        let mut crowded = false;
        match (how, shown, self.editor_pane()) {
            // Going to a definition or back: in this pane, like Vim.
            (Open::Here, _, Some(here)) => {
                self.focused = here;
                self.panes.insert(here, view());
            }
            (Open::Beside, Some(there), _) => self.beside_shown(there, over),
            // On screen already: go there. A file browsing just loaded in place of
            // the last one shows as its kind wants (rendered or not).
            (_, Some(there), _) => {
                if existing.is_none() {
                    self.panes.insert(there, view());
                }
                if peek {
                    self.browsed_over = over;
                } else {
                    self.focused = there;
                }
            }
            (_, None, _) => crowded = self.place(how, view(), spare, over),
        }
        // A file open already, browsed onto the screen: its pane is browsing's now.
        if peek && existing.is_some() && shown.is_none() {
            self.peek_pane = self
                .panes
                .iter()
                .find(|(pane, p)| self.tiles.contains(**pane) && p.buffer() == Some(id))
                .map(|(pane, _)| (*pane, id, self.buffers[id].revision));
        } else if !peek && self.peek_pane.is_some_and(|(_, buffer, _)| buffer == id) {
            self.peek_pane = None;
        }
        let eol = if crowded {
            format!("{eol} · 12 panes are open, so it took this one's place")
        } else {
            eol
        };
        if peek {
            self.sidebar_focus = true;
            self.notice(format!(
                "Previewing {} · Enter to edit · Ctrl-o beside{eol}",
                self.buffers[id].name()
            ));
            return Ok(());
        }
        self.tree.reveal(&canonical);
        self.sidebar_focus = false;
        self.mode = Mode::Normal;
        self.notice(format!("Opened {}{eol}", self.buffers[id].name()));
        Ok(())
    }
    /// The preview buffer, if it may be replaced: untouched since browsing opened it
    /// and shown in at most one pane.
    fn peek_slot(&self) -> Option<usize> {
        let (id, revision) = self.peek?;
        let buffer = self.buffers.get(id)?;
        let shown = self
            .panes
            .values()
            .filter(|p| p.buffer() == Some(id))
            .count();
        (buffer.revision == revision && !buffer.dirty && shown <= 1).then_some(id)
    }
    /// Open a read-only view of a file (`make` builds it) where `open_file` would
    /// open a file. One on screen already is focused. `keys` say what to try.
    fn open_viewer(
        &mut self,
        path: &Path,
        how: Open,
        keys: &str,
        make: impl FnOnce(PathBuf, bool) -> Pane,
    ) -> Result<()> {
        let peek = how == Open::Peek;
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let spare = self.spare_pane();
        let over = self
            .browsed_over
            .take()
            .filter(|(pane, _)| self.browsed(*pane));
        // Browsing previews in an editor that's open; it never opens the first.
        if peek && self.editor_pane().is_none() {
            return Ok(());
        }
        let name = workspace::printable(
            &canonical
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        let shown = self
            .panes
            .iter()
            .find(|(id, p)| self.tiles.contains(**id) && p.viewed() == Some(canonical.as_path()))
            .map(|(id, _)| *id);
        let crowded = match (how, shown) {
            (Open::Beside, Some(there)) => {
                self.beside_shown(there, over);
                false
            }
            (_, Some(there)) => {
                if peek {
                    self.browsed_over = over;
                } else {
                    if let Some(peeked) = self.panes.get_mut(&there).and_then(Pane::peeked) {
                        *peeked = false;
                    }
                    self.focused = there;
                }
                false
            }
            (_, None) => self.place(how, make(canonical.clone(), peek), spare, over),
        };
        let crowded = if crowded {
            " · 12 panes are open, so it took this one's place"
        } else {
            ""
        };
        if peek {
            self.sidebar_focus = true;
            self.notice(format!(
                "Previewing {name} · Enter to open · Ctrl-o beside{crowded}"
            ));
            return Ok(());
        }
        self.opened(&canonical);
        self.tree.reveal(&canonical);
        self.sidebar_focus = false;
        self.mode = Mode::Normal;
        self.notice(format!("Opened {name}, read-only · {keys}{crowded}"));
        Ok(())
    }
    pub fn open_terminal(
        &mut self,
        program: Option<(&str, Vec<String>)>,
        split: Option<Axis>,
    ) -> Result<()> {
        self.open_terminal_with(program, &[], split)
    }
    fn open_terminal_with(
        &mut self,
        program: Option<(&str, Vec<String>)>,
        env: &[(String, String)],
        split: Option<Axis>,
    ) -> Result<()> {
        if split.is_some() && self.panes.len() >= 12 {
            bail!("Maximum of 12 panes; close one first");
        }
        let (shell, shell_args) = crate::platform::shell(self.config.shell.as_deref());
        // A shell starts where the one you're in has gone; AI CLIs and `:run`
        // commands in the project.
        let dir = match program {
            None => self.shell_dir(),
            Some(_) => None,
        };
        let (program, args) = program.unwrap_or((&shell, shell_args));
        let label = Path::new(program)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(program);
        let start = dir.as_deref().unwrap_or(&self.root);
        let terminal = TerminalPane::spawn(program, &args, env, start, label, &self.theme, &[])?;
        if let Some(axis) = split {
            self.add_pane(Pane::Terminal(Box::new(terminal)), axis);
        } else {
            self.panes
                .insert(self.focused, Pane::Terminal(Box::new(terminal)));
        }
        self.sidebar_focus = false;
        self.mode = Mode::Normal;
        let place = match &dir {
            Some(dir) => format!("Terminal in {}", dir.display()),
            None => "Terminal active".into(),
        };
        self.notice(format!(
            "{place}. Ctrl-b then an arrow changes panes; Ctrl-b b sends Ctrl-b."
        ));
        Ok(())
    }
    /// Where the shell you're in has `cd`'d to, else the one you used last, else
    /// any other; None when that's the project folder or there's no shell.
    fn shell_dir(&self) -> Option<PathBuf> {
        let shell = |id: &usize| match self.panes.get(id) {
            Some(Pane::Terminal(t)) if t.launch == Launch::Shell && t.exited.is_none() => t.cwd(),
            _ => None,
        };
        [self.focused]
            .iter()
            .chain(&self.last_shell)
            .chain(self.panes.keys())
            .find_map(shell)
            .filter(|dir| dir.is_dir() && *dir != self.root)
    }
    fn split_editor(&mut self, axis: Axis) -> Result<()> {
        if self.panes.len() >= 12 {
            bail!("Maximum of 12 panes");
        }
        let buffer = self.buffer_id().unwrap_or_else(|| {
            self.buffers.push(Buffer::empty());
            self.buffers.len() - 1
        });
        self.add_pane(Pane::Editor(buffer), axis);
        self.notice("Split created. Ctrl-b + arrows to move; Ctrl-b z to zoom.");
        Ok(())
    }
    fn close(&mut self, force: bool) -> Result<()> {
        let editing = self.buffer_id();
        if let Some(id) = editing {
            if self.buffers[id].dirty && !force {
                bail!("Unsaved changes · :w saves them, :q! closes and discards them");
            }
        }
        let closing = self.focused;
        if self.visible().len() == 1 {
            // The last pane on screen: a docked one takes its place, else Raido quits.
            let Some(next) = self.docked.pop() else {
                self.quit(force)?;
                return Ok(());
            };
            self.tiles.remove(closing);
            self.remember_agent(closing);
            self.panes.remove(&closing);
            self.focused = next;
            self.zoom = false;
            self.mode = Mode::Normal;
            let discarded = self.discard_closed(editing);
            self.notice(format!("Pane closed{discarded} · a docked pane came back"));
            return Ok(());
        }
        if self.tiles.remove(closing) {
            self.remember_agent(closing);
            self.panes.remove(&closing);
        }
        self.focused = *self.visible().first().context("No remaining pane")?;
        self.zoom = false;
        self.mode = Mode::Normal;
        let discarded = self.discard_closed(editing);
        self.notice(format!("Pane closed{discarded}"));
        Ok(())
    }
    /// A file closed without saving (`:q!`) lets go of its unsaved edits, unless
    /// another pane still shows them: it goes back to the file as it is on disk, so
    /// opening it again shows what an AI or anything else has written to it since.
    /// What's said about it, if anything.
    fn discard_closed(&mut self, buffer: Option<usize>) -> String {
        let Some(id) = buffer.filter(|&id| self.buffers[id].dirty) else {
            return String::new();
        };
        if self
            .panes
            .values()
            .any(|p| matches!(p, Pane::Editor(b) if *b == id))
        {
            return String::new();
        }
        let disk = match &self.buffers[id].path {
            Some(path) => match Buffer::open_with(path, self.config.line_endings) {
                Ok(disk) => disk,
                Err(_) => return " · its unsaved edits are kept: the file can't be read".into(),
            },
            None => Buffer::empty(),
        };
        self.buffers[id].load_disk(disk);
        format!(" · unsaved edits to {} discarded", self.buffers[id].name())
    }
    fn quit(&mut self, force: bool) -> Result<()> {
        if !force && self.buffers.iter().any(|b| b.dirty) {
            bail!("Unsaved buffers. :wa to save all, :qa! to discard and exit.");
        }
        if force {
            // Discarded: the session keeps no unsaved text to bring back next time.
            for buffer in &mut self.buffers {
                buffer.dirty = false;
            }
        }
        if let Err(error) = self.save_session(false) {
            self.fail(format!("Session not saved: {error:#}"));
        }
        self.running = false;
        Ok(())
    }
    /// The workspace as it is now, for `.raido/session.json`.
    pub fn session(&self) -> Session {
        let relative = |path: &Path| {
            path.strip_prefix(&self.root)
                .map(Path::to_path_buf)
                .unwrap_or_else(|_| path.to_path_buf())
        };
        let buffers = self
            .buffers
            .iter()
            .map(|b| {
                // Keep the text only when the file on disk won't give it back.
                let changed = b.dirty || (b.path.is_none() && b.text.len_chars() > 0);
                SavedBuffer {
                    path: b.path.as_deref().map(relative),
                    text: changed.then(|| b.text.to_string()),
                    row: b.row,
                    col: b.col,
                    scroll: b.scroll,
                }
            })
            .collect();
        let panes = self
            .panes
            .iter()
            .map(|(id, pane)| {
                let saved = match pane {
                    Pane::Editor(buffer) => SavedPane::Editor { buffer: *buffer },
                    Pane::Preview(p) => SavedPane::Preview {
                        buffer: p.buffer,
                        scroll: p.scroll,
                    },
                    Pane::Terminal(t) => {
                        let (transcript, cwd) = t.saved();
                        SavedPane::Terminal {
                            launch: t.launch.clone(),
                            cwd: cwd.map(|cwd| relative(&cwd)),
                            transcript,
                        }
                    }
                    Pane::Ai(_) => SavedPane::Ai,
                    Pane::Git(view) => SavedPane::Git {
                        only: view.only.clone(),
                    },
                    Pane::Changes(_) => SavedPane::Changes,
                    Pane::Hex(view) => SavedPane::Hex {
                        path: relative(&view.path),
                        offset: view.cursor,
                    },
                    Pane::Archive(view) => SavedPane::Archive {
                        path: relative(&view.path),
                        entry: view.entry().map(|e| e.path.clone()),
                    },
                    Pane::Docs(view) => SavedPane::Docs {
                        answers: view.saved(),
                    },
                    Pane::Sheet(view) => {
                        let (row, col) = view.selected().unwrap_or_default();
                        match view.buffer {
                            Some(buffer) => SavedPane::Table { buffer, row, col },
                            None => SavedPane::Sheet {
                                path: relative(&view.path),
                                sheet: view.current,
                                row,
                                col,
                            },
                        }
                    }
                };
                (*id, saved)
            })
            .collect();
        let mut session = Session::new(
            self.tiles.clone(),
            self.focused,
            self.zoom,
            self.sidebar_visible,
            buffers,
            panes,
        );
        session.docked = self.docked.clone();
        session
    }
    /// Save the session when it changed. `force` also starts sessions in a project
    /// that has none yet (`:session save`).
    pub fn save_session(&mut self, force: bool) -> Result<()> {
        if !self.config.restore_session || !self.session_enabled {
            return Ok(());
        }
        if !force && !session::wanted(&self.root) {
            return Ok(());
        }
        for pane in self.panes.values_mut() {
            if let Pane::Terminal(terminal) = pane {
                terminal.snapshot();
            }
        }
        if let Some(home) = claude_home() {
            self.follow_conversations(&home);
        }
        self.follow_codex();
        let json = serde_json::to_string(&self.session())?;
        if json != self.session_json || force {
            session::save(&self.root, &json)?;
            self.session_json = json;
        }
        Ok(())
    }
    /// Pin each Claude Code pane to the conversation it's in now, so a restored pane
    /// reopens that one even after you switched with /resume or /clear in it.
    fn follow_conversations(&mut self, home: &Path) {
        for pane in self.panes.values_mut() {
            let Pane::Terminal(terminal) = pane else {
                continue;
            };
            let Some(pid) = terminal.pid() else {
                continue;
            };
            if let Launch::Agent { name, session, .. } = &mut terminal.launch {
                if name == "claude" {
                    if let Some(id) = claude_live_conversation(home, pid) {
                        *session = Some(id);
                    }
                }
            }
        }
    }
    /// Reopen this project's saved session, if any. Problems are reported, never fatal.
    pub fn restore_session(&mut self) {
        if !self.config.restore_session {
            return;
        }
        match session::load(&self.root) {
            Ok(Some(saved)) => match self.restore(saved) {
                Ok(note) => self.notice(note),
                Err(error) => self.fail(format!("Session not restored: {error:#}")),
            },
            Ok(None) => {}
            Err(error) => self.fail(format!("Session not restored: {error:#}")),
        }
    }
    fn restore(&mut self, saved: Session) -> Result<String> {
        let mut buffers = Vec::new();
        let mut unsaved = 0;
        for b in saved.buffers {
            let path = b.path.map(|p| self.root.join(p));
            let mut buffer = match &path {
                Some(p) if p.is_file() => Buffer::open_with(p, self.config.line_endings)
                    .unwrap_or_else(|_| Buffer::empty()),
                Some(p) => {
                    let mut buffer = Buffer::empty();
                    buffer.path = Some(p.clone());
                    buffer
                }
                None => Buffer::empty(),
            };
            if let Some(text) = b.text {
                if buffer.text != text.as_str() {
                    buffer.text = ropey::Rope::from_str(&text);
                    buffer.dirty = true;
                    buffer.revision += 1;
                    unsaved += 1;
                }
            }
            buffer.row = b.row;
            buffer.col = b.col;
            buffer.scroll = b.scroll;
            buffer.clamp();
            buffers.push(buffer);
        }
        if buffers.is_empty() {
            buffers.push(Buffer::empty());
        }
        let last = buffers.len() - 1;
        self.buffers = buffers;
        self.panes.clear();
        let mut problems = Vec::new();
        for (id, pane) in saved.panes {
            let pane = match pane {
                SavedPane::Editor { buffer } => Pane::Editor(buffer.min(last)),
                SavedPane::Preview { buffer, scroll } => {
                    let mut preview = Preview::new(buffer.min(last));
                    preview.scroll = scroll;
                    preview.synced = Some(self.buffers[buffer.min(last)].row);
                    Pane::Preview(preview)
                }
                SavedPane::Ai => Pane::Ai(None),
                SavedPane::Changes => Pane::Changes(Box::default()),
                SavedPane::Archive { path, entry } => Pane::Archive(Box::new(ArchiveView::open(
                    self.root.join(path),
                    false,
                    entry,
                ))),
                SavedPane::Hex { path, offset } => {
                    Pane::Hex(Box::new(HexView::open(self.root.join(path), false, offset)))
                }
                SavedPane::Table { buffer, row, col } => {
                    let id = buffer.min(last);
                    let mut view = SheetView::from_buffer(&self.buffers[id], id);
                    view.go(Some(row), Some(col));
                    Pane::Sheet(Box::new(view))
                }
                SavedPane::Sheet {
                    path,
                    sheet,
                    row,
                    col,
                } => Pane::Sheet(Box::new(SheetView::open(
                    self.root.join(path),
                    false,
                    Some((sheet, row, col)),
                ))),
                SavedPane::Docs { answers } => Pane::Docs(Box::new(DocsView::restored(answers))),
                SavedPane::Git { only } => {
                    let mut view = GitView::new(self.root.clone());
                    if only.is_some() {
                        view.only = only;
                        view.refresh();
                    }
                    Pane::Git(Box::new(view))
                }
                SavedPane::Terminal {
                    launch,
                    cwd,
                    transcript,
                } => match self.restore_terminal(launch, cwd, &transcript) {
                    Ok(terminal) => Pane::Terminal(Box::new(terminal)),
                    Err(error) => {
                        problems.push(format!("{error:#}"));
                        Pane::Ai(None)
                    }
                },
            };
            self.panes.insert(id, pane);
        }
        self.tiles = saved.tiles;
        self.docked = saved.docked;
        self.docked.retain(|id| self.tiles.contains(*id));
        if self.visible().is_empty() {
            self.docked.clear();
        }
        self.next_pane = self.panes.keys().max().map_or(0, |id| id + 1);
        self.focused = if self.visible().contains(&saved.focused) {
            saved.focused
        } else {
            *self.visible().first().context("Session has no panes")?
        };
        self.zoom = saved.zoom;
        self.sidebar_visible = saved.sidebar_visible;
        self.sidebar_focus = false;
        self.mode = Mode::Normal;
        self.session_json = serde_json::to_string(&self.session()).unwrap_or_default();
        let mut note = format!("Session restored · {} panes", self.panes.len());
        if unsaved > 0 {
            note.push_str(&format!(" · {unsaved} unsaved buffer(s)"));
        }
        if let Some(problem) = problems.first() {
            note.push_str(&format!(" · {problem}"));
        }
        if let Some(warning) = self.restore_warning.take() {
            note.push_str(&format!(" · {warning}"));
        }
        Ok(note)
    }
    /// Start a saved terminal again: shells in their last directory below their old
    /// output, AI CLIs resuming their latest conversation where they support it.
    fn restore_terminal(
        &mut self,
        launch: Launch,
        cwd: Option<PathBuf>,
        transcript: &str,
    ) -> Result<TerminalPane> {
        let cwd = cwd
            .map(|c| self.root.join(c))
            .filter(|c| c.is_dir())
            .unwrap_or_else(|| self.root.clone());
        let mut history = transcript.as_bytes().to_vec();
        if !history.is_empty() {
            history.extend_from_slice(
                b"\x1b[0m\r\n\x1b[2m-- restored from your last session --\x1b[0m\r\n",
            );
        }
        let agent = match &launch {
            Launch::Agent {
                name,
                model,
                session,
            } => self
                .agent_command(name, model.as_deref(), session.as_deref(), true)
                .ok()
                .map(|agent| (agent, name.clone(), model.clone())),
            _ => None,
        };
        let (program, args, env, launch, history) = match agent {
            // A CLI that reopens its conversation redraws it; don't show it twice.
            Some((agent, name, model)) => {
                let (program, args, env) = agent.run;
                if let Some(warning) = agent.warning {
                    self.restore_warning.get_or_insert(warning);
                }
                let history = if agent.replay { history } else { Vec::new() };
                let launch = Launch::Agent {
                    name,
                    model,
                    session: agent.session,
                };
                (program, args, env, launch, history)
            }
            None => {
                let (shell, args) = crate::platform::shell(self.config.shell.as_deref());
                (shell, args, Vec::new(), Launch::Shell, history)
            }
        };
        let label = Path::new(&program)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&program)
            .to_string();
        let mut terminal =
            TerminalPane::spawn(&program, &args, &env, &cwd, &label, &self.theme, &history)?;
        terminal.launch = launch;
        Ok(terminal)
    }
    fn save(&mut self, path: Option<PathBuf>) -> Result<()> {
        let grid = match self.panes.get(&self.focused) {
            Some(Pane::Sheet(view)) if view.buffer.is_none() => {
                bail!("Spreadsheets and databases are read-only in Raido")
            }
            Some(Pane::Hex(_)) => bail!("Raido shows files that aren't text read-only"),
            Some(Pane::Archive(_)) => {
                bail!("Archives are read-only in Raido · Enter opens a file in it")
            }
            Some(Pane::Docs(_)) => {
                bail!("The docs pane isn't a file · Ctrl-y copies the example on screen")
            }
            Some(Pane::Sheet(view)) => view.buffer,
            _ => None,
        };
        let id = self
            .buffer_id()
            .or_else(|| self.preview_buffer())
            .or(grid)
            .context("Focus an editor pane to save")?;
        // Saving under another name (:w path) writes the text as it is.
        let tidied = if path.is_none() {
            self.tidy_on_save(id)
        } else {
            None
        };
        self.buffers[id].save(path)?;
        self.lsp.saved(id, &self.buffers[id]);
        if let Some(path) = &self.buffers[id].path {
            self.changes.saved(path);
        }
        self.notice(format!(
            "Saved {} · {} lines{}",
            self.buffers[id].name(),
            self.buffers[id].lines(),
            tidied.unwrap_or_default()
        ));
        self.tree.refresh()?;
        self.last_git = Instant::now() - Duration::from_secs(5);
        Ok(())
    }
    /// Like VS Code with Go: before saving a file of a `format_on_save` language, ask
    /// its server to organize the imports, then to format the file, and apply both.
    /// Gives up after two seconds or on an error and saves the text as it is.
    /// Returns a note for the status line, or `None` when the file isn't covered.
    fn tidy_on_save(&mut self, id: usize) -> Option<String> {
        if is_json(&self.buffers[id]) {
            if !self.config.format_on_save.iter().any(|l| l == "json") {
                return None;
            }
            return Some(match self.format_json(id) {
                Ok(true) => " · formatted as JSON".into(),
                Ok(false) => String::new(),
                Err(error) => format!(" · not formatted, {error}"),
            });
        }
        let key = lsp::language_key(&self.buffers[id])?;
        if !self.config.lsp_enabled || !self.config.format_on_save.iter().any(|l| l == key) {
            return None;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        // The server must have the file open before it can work on it.
        for event in self.lsp.sync(&self.buffers, &[id]) {
            self.lsp_event(event);
        }
        // Not every server organizes imports; formatting still runs without it.
        let organized = self.edits_from_server(lsp::Kind::OrganizeImports, id, deadline);
        let formatted = self.edits_from_server(lsp::Kind::Format, id, deadline);
        let program = self.lsp.program(key).unwrap_or("language server");
        Some(match (organized, formatted) {
            (_, Err(error)) => format!(" · not formatted: {error:#}"),
            (Ok(_), Ok(_)) => format!(" · imports organized and formatted by {program}"),
            (Err(_), Ok(_)) => format!(" · formatted by {program}"),
        })
    }

    /// Ask the server for `kind`'s edits to buffer `id` and apply them, handling any
    /// other server messages that arrive meanwhile.
    fn edits_from_server(&mut self, kind: lsp::Kind, id: usize, deadline: Instant) -> Result<()> {
        self.lsp
            .request(kind, id, &self.buffers[id], self.config.tab_width)?;
        loop {
            let (events, _) = self.lsp.poll(&self.buffers);
            let mut answer = None;
            for event in events {
                match event {
                    lsp::Event::Organized { buffer, edits }
                        if buffer == id && kind == lsp::Kind::OrganizeImports =>
                    {
                        answer = Some(Ok(edits));
                    }
                    lsp::Event::Format { buffer, edits }
                        if buffer == id && kind == lsp::Kind::Format =>
                    {
                        answer = Some(Ok(edits));
                    }
                    lsp::Event::Error(text) if answer.is_none() => answer = Some(Err(text)),
                    other => self.lsp_event(other),
                }
            }
            match answer {
                Some(Ok(edits)) => {
                    self.buffers[id].apply_edits(edits);
                    return Ok(());
                }
                Some(Err(text)) => bail!("{text}"),
                None if Instant::now() >= deadline => bail!("the language server took too long"),
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }
    pub fn tick(&mut self) {
        crate::ide::tick(self);
        if let Some(finder) = &mut self.finder {
            if finder.poll() {
                self.known_files = finder.files.clone();
                self.redraw = true;
            }
        }
        match self.panes.get(&self.focused) {
            Some(Pane::Terminal(t)) if t.is_agent() => self.last_ai = Some(self.focused),
            Some(Pane::Terminal(t)) if t.launch == Launch::Shell => {
                self.last_shell = Some(self.focused)
            }
            _ => {}
        }
        let visible: Vec<usize> = self.panes.values().filter_map(Pane::buffer).collect();
        let mut events = self.lsp.sync(&self.buffers, &visible);
        let (replies, changed) = self.lsp.poll(&self.buffers);
        events.extend(replies);
        self.redraw |= changed || !events.is_empty();
        // Marks stay on their lines as you type, before the server checks again.
        self.redraw |= self.lsp.follow(&self.buffers);
        for event in events {
            self.lsp_event(event);
        }
        if let Some(search) = self.explorer_search.as_mut() {
            self.redraw |= search.poll();
        }
        let mut finished = None;
        let mut copies = Vec::new();
        for (id, pane) in self.panes.iter_mut() {
            match pane {
                Pane::Docs(view) => self.redraw |= view.poll(),
                Pane::Archive(view) => {
                    self.redraw |= view.poll();
                    if let Some(done) = view.poll_copy() {
                        let name = view
                            .path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        copies.push((*id, name, done));
                    }
                }
                Pane::Terminal(terminal) => {
                    self.redraw |= terminal.poll();
                    if terminal.finished() {
                        finished = Some((*id, terminal.title.clone()));
                    }
                }
                Pane::Git(view) => self.redraw |= view.poll(),
                Pane::Sheet(view) => {
                    self.redraw |= view.poll();
                    if let Some(buffer) = view.buffer.and_then(|id| self.buffers.get(id)) {
                        self.redraw |= view.follow(buffer);
                    }
                }
                Pane::Ai(Some(choice)) => self.redraw |= choice.poll(),
                _ => {}
            }
        }
        if self.config.review_changes {
            let busy: Vec<String> = self
                .panes
                .values()
                .filter_map(|p| match p {
                    Pane::Terminal(t) if t.agent_busy() => Some(t.title.clone()),
                    _ => None,
                })
                .collect();
            let agents = self
                .panes
                .values()
                .any(|p| matches!(p, Pane::Terminal(t) if t.is_agent() && t.exited.is_none()));
            let watching = self
                .panes
                .iter()
                .any(|(id, p)| matches!(p, Pane::Changes(_)) && !self.docked.contains(id));
            self.changes.ignored.clone_from(&self.config.review_ignored);
            self.redraw |= self.changes.tick(&busy, agents, watching);
            self.changes.auto = self.config.review_ai_auto;
            if self.changes.auto {
                self.redraw |= self
                    .changes
                    .explain_when_quiet(&self.config.review_ai, !busy.is_empty());
            }
        }
        // A file copied out of an archive opens beside it: the archive stays, to open
        // the next.
        for (pane, archive, done) in copies {
            self.redraw = true;
            match done {
                Ok(copy) => {
                    if self.panes.contains_key(&pane) && self.tiles.contains(pane) {
                        self.focused = pane;
                        self.sidebar_focus = false;
                    }
                    match self.open_file(&copy, Open::Beside) {
                        Ok(()) => {
                            let name = copy
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            self.notice(format!(
                                "Opened {} from {}: a read-only copy",
                                workspace::printable(&name),
                                workspace::printable(&archive)
                            ));
                        }
                        Err(error) => self.fail(format!("Can't open it: {error:#}")),
                    }
                }
                Err(error) => self.fail(format!("Can't open it: {error}")),
            }
        }
        if let Some((id, title)) = finished {
            sound::play(&self.config.ai_sound);
            let changed = self.changes.by(&title);
            let review = if changed > 0 {
                format!(" · {} to review: Ctrl-b v", review::files(changed))
            } else {
                String::new()
            };
            if self.docked.contains(&id) {
                self.notice(format!(
                    "{title} finished{review} · it's docked: Ctrl-b D brings it back"
                ));
            } else if id != self.focused {
                self.notice(format!(
                    "{title} finished{review} · Ctrl-b arrows to go there"
                ));
            } else if changed > 0 {
                self.notice(format!(
                    "{title} changed {} · Ctrl-b v reviews them: keep or undo each change",
                    review::files(changed)
                ));
            }
        }
        let asks: Vec<_> = self
            .remote
            .as_ref()
            .map(|server| server.requests.try_iter().collect())
            .unwrap_or_default();
        for ask in asks {
            let reply = self.remote_open(&ask.path);
            ask.answer(reply);
            self.redraw = true;
        }
        if let Some(receiver) = &self.text_size {
            match receiver.try_recv() {
                Ok(Ok(changed)) => {
                    self.text_size = None;
                    self.text_size_changed(changed);
                }
                Ok(Err(error)) => {
                    self.text_size = None;
                    self.fail(format!("Text size: {error:#}"));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.text_size = None,
                _ => {}
            }
        }
        let mut git_changed = false;
        if let Some(receiver) = &self.git_receiver {
            match receiver.try_recv() {
                Ok(info) => {
                    git_changed = true;
                    self.git = info;
                    self.git_receiver = None;
                    self.redraw = true;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.git_receiver = None;
                }
                _ => {}
            }
        }
        self.redraw |= self.update_diffs(git_changed);
        // Copy view's hint goes away after its first moments.
        if self
            .copy_view
            .is_some_and(|since| (2..3).contains(&since.elapsed().as_secs()))
        {
            self.redraw = true;
        }
        // Files made, removed or renamed outside the explorer (a terminal, an AI pane,
        // another program) show up within half a second, their Git marks with them.
        if self.sidebar_visible && self.last_tree_check.elapsed() >= Duration::from_millis(500) {
            self.last_tree_check = Instant::now();
            if self.tree.follow_disk() {
                self.redraw = true;
                self.last_git = Instant::now() - Duration::from_secs(5);
            }
        }
        if self.git_receiver.is_none() && self.last_git.elapsed() >= Duration::from_secs(4) {
            self.git_receiver = Some(workspace::refresh_git(self.root.clone()));
            self.last_git = Instant::now();
        }
        // Closing the terminal window kills Raido without a clean quit, so keep the
        // session current while you work.
        if self.last_session.elapsed() >= Duration::from_secs(5) {
            self.last_session = Instant::now();
            if let Err(error) = self.save_session(false) {
                self.session_enabled = false;
                self.fail(format!("Session autosave off: {error:#}"));
            }
        }
        if self.last_reload.elapsed() >= Duration::from_secs(2) {
            self.last_reload = Instant::now();
            // Theme files are live: saving the active one re-themes Raido immediately.
            let stamp = config::theme_stamp(&self.config.theme);
            if stamp.is_some() && stamp != self.theme_stamp {
                self.theme_stamp = stamp;
                let name = self.config.theme.clone();
                match self.apply_theme(&name) {
                    Ok(()) => self.notice(format!("Theme {name} reloaded from disk")),
                    Err(error) => self.fail(format!("Theme {name}: {error:#}")),
                }
            }
        }
        // Files on screen show what an AI or a terminal writes to them within a
        // quarter of a second: a look at each one's time and size.
        if self.last_disk_check.elapsed() >= DISK_CHECK {
            self.last_disk_check = Instant::now();
            self.follow_open_files();
        }
        self.tell_focus();
        self.watch_clipboard();
        if self.last_model_check.elapsed() >= MODEL_CHECK {
            self.last_model_check = Instant::now();
            self.follow_models(claude_home().as_deref());
        }
    }
    /// Read what each AI pane's agent works with from the conversation it writes,
    /// for the model and effort at the bottom right of the pane. Claude Code's
    /// conversations are under `claude` (its home); Codex's are found by id.
    fn follow_models(&mut self, claude: Option<&Path>) {
        use crate::agent_model::{Agent, InUse};
        // Looking for a new Codex conversation lists its sessions: less often.
        if self.last_codex_find.elapsed() >= CODEX_FIND
            && self.panes.values().any(|p| {
                matches!(p, Pane::Terminal(t) if t.exited.is_none()
                && matches!(&t.launch, Launch::Agent { name, session: None, .. } if name == "codex"))
            })
        {
            self.last_codex_find = Instant::now();
            self.follow_codex();
        }
        let panes = &self.panes;
        self.agent_models
            .retain(|id, _| matches!(panes.get(id), Some(Pane::Terminal(t)) if t.is_agent()));
        for (id, pane) in &self.panes {
            let Pane::Terminal(t) = pane else {
                continue;
            };
            let Launch::Agent {
                name,
                model,
                session,
            } = &t.launch
            else {
                continue;
            };
            let watch = self.agent_models.entry(*id).or_default();
            // Until the agent says, the model it was started with, if any.
            if watch.in_use.is_none() {
                if let Some(model) = model.as_deref().filter(|m| !m.is_empty()) {
                    watch.in_use = Some(InUse {
                        model: model.to_string(),
                        effort: None,
                    });
                    self.redraw = true;
                }
            }
            let (agent, conversation) = match name.as_str() {
                "claude" => {
                    // The conversation it's in now: /resume and /clear move it.
                    let live = claude
                        .zip(t.pid())
                        .and_then(|(home, pid)| claude_live_conversation(home, pid));
                    (Agent::Claude, live.or_else(|| session.clone()))
                }
                "codex" => (Agent::Codex, session.clone()),
                _ => continue,
            };
            let Some(conversation) = conversation else {
                continue;
            };
            self.redraw |= watch.follow(agent, &conversation, |id| match agent {
                Agent::Claude => claude.and_then(|home| claude_conversation_file(home, id)),
                Agent::Codex => crate::conversations::codex_conversation_file(id),
            });
        }
    }
    /// Show what changed on disk in the files on screen, keeping the cursor and
    /// scroll: a clean buffer is reloaded; one with unsaved edits takes the changes
    /// that don't meet them (one undo step), and keeps yours where they do.
    fn follow_open_files(&mut self) {
        let mut news = Vec::new();
        for id in self
            .panes
            .values()
            .filter_map(Pane::buffer)
            .collect::<std::collections::BTreeSet<_>>()
        {
            let b = &mut self.buffers[id];
            if let Some(path) = b.path.clone() {
                let stamp = std::fs::metadata(&path)
                    .ok()
                    .and_then(|m| m.modified().ok().map(|time| (time, m.len())));
                if stamp.is_none() || stamp == b.disk_stamp {
                    continue;
                }
                if b.dirty {
                    let Ok(fresh) = Buffer::open_with(&path, self.config.line_endings) else {
                        continue;
                    };
                    let name = b.name();
                    match b.take_disk(fresh) {
                        FromDisk::Same => {}
                        FromDisk::Matches => news.push((
                            false,
                            format!("{name} on disk now matches your edits · nothing unsaved"),
                        )),
                        FromDisk::Merged => news.push((
                            false,
                            format!("{name} changed on disk · merged into your unsaved edits (u undoes)"),
                        )),
                        FromDisk::Kept(lines) => news.push((
                            true,
                            format!(
                                "{name} changed on disk · merged, except at {} where it met your unsaved edits: yours kept · :e! loads the file (u undoes), :w! saves yours",
                                line_list(&lines)
                            ),
                        )),
                    }
                    continue;
                }
                if let Ok(mut fresh) = Buffer::open_with(&path, self.config.line_endings) {
                    if fresh.text != b.text {
                        fresh.row = b.row;
                        fresh.col = b.col;
                        fresh.scroll = b.scroll;
                        fresh.revision = b.revision + 1;
                        fresh.clamp();
                        *b = fresh;
                        self.redraw = true;
                    } else {
                        b.disk_stamp = fresh.disk_stamp;
                    }
                }
            }
        }
        for (problem, text) in news {
            if problem {
                self.fail(text);
            } else {
                self.notice(text);
            }
        }
        for pane in self.panes.values_mut() {
            match pane {
                Pane::Sheet(view) if view.changed_on_disk() => {
                    view.reload();
                    self.redraw = true;
                }
                Pane::Hex(view) if view.changed_on_disk() => {
                    view.reload();
                    self.redraw = true;
                }
                Pane::Archive(view) if view.changed_on_disk() => {
                    view.reload();
                    self.redraw = true;
                }
                _ => {}
            }
        }
    }
    pub fn event(&mut self, event: Event) {
        self.redraw = true;
        let result = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.key(key),
            Event::Mouse(mouse) => self.mouse(mouse),
            Event::FocusGained => {
                self.window_focused = true;
                Ok(())
            }
            Event::FocusLost => {
                self.window_focused = false;
                Ok(())
            }
            Event::Paste(text) => {
                if let Some(finder) = &mut self.finder {
                    let line = text.lines().next().unwrap_or_default();
                    finder
                        .query
                        .extend(line.chars().filter(|c| !c.is_control()));
                    finder.refilter();
                    Ok(())
                } else if self.explorer_search.is_some() && self.sidebar_focus && !self.git_focus {
                    self.explorer_search_type(&text);
                    Ok(())
                } else if self.find.is_some() {
                    self.find_type(&text);
                    Ok(())
                } else if let Some(input) = &mut self.input {
                    input.text.extend(text.chars().filter(|c| !c.is_control()));
                    Ok(())
                } else if let Some(image) = self.pasted_image(&text) {
                    self.paste_image(&image)
                } else if let Some(Pane::Docs(view)) = self.panes.get_mut(&self.focused) {
                    view.paste(&text);
                    Ok(())
                } else if let Some(Pane::Terminal(terminal)) = self.panes.get_mut(&self.focused) {
                    terminal.paste(&text)
                } else if let Some((start, end)) = self.selection() {
                    // The terminal's paste (⌘V, Ctrl-Shift-V, Windows Terminal's Ctrl-V)
                    // replaces a selection, like Ctrl-v does.
                    let text = self.paste_over(text, start, end);
                    if let Some(b) = self.active_buffer() {
                        let text = b.own_line_breaks(&text);
                        b.replace(start, end, &text);
                        b.end_group();
                    }
                    self.end_visual();
                    Ok(())
                } else if let Some(b) = self.active_buffer() {
                    // Terminal paste inserts at the cursor in any mode.
                    let text = b.own_line_breaks(&text);
                    b.insert(&text);
                    b.end_group();
                    Ok(())
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.fail(error);
        }
        if self.mode != Mode::Insert {
            self.menu = None;
        }
        self.tell_focus();
    }
    /// Tell terminal panes that asked when they gain and lose the focus, as a
    /// terminal would: the focused pane has it while Raido's window does. Claude Code
    /// then offers to paste an image you put on the clipboard meanwhile.
    fn tell_focus(&mut self) {
        let focused = (self.window_focused && !self.sidebar_focus)
            .then_some(self.focused)
            .filter(|id| matches!(self.panes.get(id), Some(Pane::Terminal(_))));
        if focused == self.focus_told {
            return;
        }
        for (id, gained) in [(self.focus_told, false), (focused, true)] {
            if let Some(Pane::Terminal(t)) = id.and_then(|id| self.panes.get_mut(&id)) {
                let _ = t.focus(gained);
            }
        }
        self.focus_told = focused;
    }
    /// Raido takes the mouse (config `mouse`), except in copy view, which is for
    /// selecting text with it.
    pub fn mouse_wanted(&self) -> bool {
        self.config.mouse && self.copy_view.is_none() && !self.mouse_released
    }
    /// Ctrl-b y (`:mouse`): give the mouse to the terminal for selecting and
    /// copying, the layout as it is; again to take it back for the wheel.
    fn toggle_mouse(&mut self) {
        if !self.config.mouse {
            return self.notice("mouse = false in config.toml: the terminal has the mouse already");
        }
        self.mouse_released = !self.mouse_released;
        self.notice(if self.mouse_released {
            format!(
                "Mouse released: drag to select, {} copies · Ctrl-b y gives the wheel back",
                crate::platform::COPY_KEY
            )
        } else {
            "Mouse back: wheel scrolls, click focuses, drag copies · Ctrl-b y releases it again"
                .into()
        });
    }
    /// The wheel scrolls what's under the pointer; a click focuses it, puts the
    /// editor cursor there, or opens the explorer entry.
    fn mouse(&mut self, mouse: MouseEvent) -> Result<()> {
        let at = (mouse.column, mouse.row);
        let inside = |r: Rect| at.0 >= r.x && at.0 < r.right() && at.1 >= r.y && at.1 < r.bottom();
        let pane = self.rectangles.iter().copied().find(|(_, r)| inside(*r));
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            if let Some(&(id, _)) = self.dock_tabs.iter().find(|(_, r)| inside(*r)) {
                if let Some(index) = self.docked.iter().position(|d| *d == id) {
                    self.dock_list = None;
                    self.undock(index);
                }
                return Ok(());
            }
        }
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                // What a mouse selection covered has moved.
                if self.grab.as_ref().is_some_and(|g| g.done) {
                    self.grab = None;
                }
                let up = mouse.kind == MouseEventKind::ScrollUp;
                let step: isize = if up { -3 } else { 3 };
                if self.help && inside(self.help_area) {
                    self.help_scroll = self.help_scroll.saturating_add_signed(step);
                } else if inside(self.explorer_rows) {
                    match self.explorer_search.as_mut() {
                        Some(search) => {
                            let last = search.hits.len().saturating_sub(1);
                            search.selected = search.selected.saturating_add_signed(step).min(last);
                        }
                        None => self.tree.down(step),
                    }
                } else if let Some((id, rect)) = pane {
                    self.wheel(id, rect, up, at)?;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.grab = None;
                self.press = None;
                if self.input.is_some() || self.picker.is_some() || self.copy.is_some() {
                    return Ok(());
                }
                // A second click on the same cell soon after the first is a double click.
                let double = self
                    .last_click
                    .is_some_and(|(when, cell)| cell == at && when.elapsed() < DOUBLE_CLICK);
                self.last_click = (!double).then(|| (Instant::now(), at));
                self.close_find();
                // The line between two panes: dragging it resizes them, and every
                // pane along it, as tmux does. A click on it without dragging (a
                // stacked pane's title) still focuses the pane.
                if let Some(divider) = self.tiles.divider_at(self.panes_area, &self.docked, at) {
                    self.divider = Some((divider, pane.map(|(id, _)| id)));
                    self.last_click = None;
                    return Ok(());
                }
                if let Some(map) = self.minimaps.iter().copied().find(|m| inside(m.area)) {
                    if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
                        self.end_visual();
                    }
                    self.focused = map.pane;
                    self.sidebar_focus = false;
                    self.minimap_press(map, at.1);
                } else if inside(self.explorer_rows) && self.explorer_search.is_some() {
                    let row = usize::from(at.1 - self.explorer_rows.y);
                    if let Some(Some(hit)) = self.search_lines.get(row).copied() {
                        if let Some(search) = self.explorer_search.as_mut() {
                            search.selected = hit;
                        }
                        self.sidebar_focus = true;
                        self.git_focus = false;
                        return self.show_hit(Open::Replace);
                    }
                } else if inside(self.explorer_rows) {
                    let index = self.tree.offset + usize::from(at.1 - self.explorer_rows.y);
                    if index < self.tree.entries.len() {
                        self.tree.selected = index;
                        self.sidebar_focus = true;
                        self.git_focus = false;
                        return self.sidebar_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                    }
                } else if inside(self.git_area) {
                    self.sidebar_visible = true;
                    self.sidebar_focus = true;
                    self.git_focus = true;
                } else if let Some((id, rect)) = pane {
                    if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
                        self.end_visual();
                    }
                    self.focused = id;
                    self.sidebar_focus = false;
                    // Option/Alt, Ctrl or Cmd (where the terminal reports it) held: the
                    // click opens the link under it, and a double click opens it once.
                    let held = KeyModifiers::ALT
                        | KeyModifiers::CONTROL
                        | KeyModifiers::SUPER
                        | KeyModifiers::META;
                    if mouse.modifiers.intersects(held) {
                        if !double && !self.click_link(id, rect, at) {
                            self.click_editor(id, rect, at);
                        }
                        return Ok(());
                    }
                    self.press = Some((id, rect, at));
                    self.pressed = Instant::now();
                    self.click_editor(id, rect, at);
                    if double {
                        self.press = None;
                        self.double_click(id, rect, at);
                    }
                    // A click in the review picks the row (below the pane's own heading).
                    if let Some(Pane::Changes(view)) = self.panes.get_mut(&id) {
                        if at.1 >= rect.y + 2 {
                            let row = view.scroll + usize::from(at.1 - rect.y - 2);
                            if row < view.rows.len() {
                                view.cursor = row;
                            }
                        }
                    }
                    match self.panes.get_mut(&id) {
                        Some(Pane::Sheet(view)) => view.click(at.0, at.1),
                        Some(Pane::Hex(view)) => view.click(at.0, at.1),
                        Some(Pane::Archive(view)) => {
                            if view.click(at.1) {
                                if let Err(error) = view.copy_out() {
                                    self.fail(error);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.divider.is_some() => {
                if let Some((divider, clicked)) = &mut self.divider {
                    if self.tiles.drag(divider, at) {
                        *clicked = None;
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.minimap_drag.is_some() => {
                self.minimap_drag_to(at.1)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // A drag between two clicks keeps them from making a double click.
                self.last_click = None;
                self.drag_select(at)
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.minimap_drag = None;
                if let Some((_, Some(id))) = self.divider.take() {
                    if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
                        self.end_visual();
                    }
                    self.focused = id;
                    self.sidebar_focus = false;
                }
                if self.press.take().is_some() {
                    self.drag_select(at);
                    self.copy_mouse_selection();
                }
            }
            _ => {}
        }
        Ok(())
    }
    /// A click on a minimap: the view jumps there, the cursor on that line in the
    /// middle of the screen. On the slider (the part on screen) it only picks the
    /// slider up, to drag.
    fn minimap_press(&mut self, map: crate::minimap::Placed, y: u16) {
        let Some(Pane::Editor(id)) = self.panes.get(&map.pane) else {
            return;
        };
        let b = &mut self.buffers[*id];
        if !map.on_slider(y) {
            b.row = map.line(y);
            b.col = b
                .line(b.row)
                .chars()
                .take_while(|c| c.is_whitespace())
                .count();
            b.scroll = b.row.saturating_sub(map.view / 2);
        }
        self.minimap_drag = Some((map, y, b.scroll));
    }
    /// Dragging the minimap's slider scrolls the editor, the cursor kept on screen.
    fn minimap_drag_to(&mut self, y: u16) {
        let Some((map, from, scroll)) = self.minimap_drag else {
            return;
        };
        let Some(Pane::Editor(id)) = self.panes.get(&map.pane) else {
            return;
        };
        let b = &mut self.buffers[*id];
        let moved = (f64::from(y) - f64::from(from)) * map.pace();
        let last = map.lines.saturating_sub(map.view).max(scroll);
        b.scroll = (scroll as f64 + moved).round().clamp(0.0, last as f64) as usize;
        let bottom = (b.scroll + map.view.max(1) - 1).min(b.lines().saturating_sub(1));
        b.row = b.row.clamp(b.scroll.min(bottom), bottom);
        b.clamp();
    }
    /// The wheel over pane `id` (drawn at `rect`, border included).
    fn wheel(&mut self, id: usize, rect: Rect, up: bool, at: (u16, u16)) -> Result<()> {
        let step: isize = if up { -3 } else { 3 };
        let inner = Rect::new(
            rect.x + 1,
            rect.y + 1,
            rect.width.saturating_sub(2),
            rect.height.saturating_sub(2),
        );
        match self.panes.get_mut(&id) {
            Some(Pane::Terminal(t)) => {
                let column =
                    at.0.saturating_sub(inner.x)
                        .min(inner.width.saturating_sub(1));
                let row =
                    at.1.saturating_sub(inner.y)
                        .min(inner.height.saturating_sub(1));
                t.wheel(up, column, row)?;
            }
            Some(Pane::Editor(buffer)) => {
                // Like Ctrl-e / Ctrl-y in Vim: the view moves, the cursor stays on
                // screen.
                let b = &mut self.buffers[*buffer];
                let height = (inner.height - u16::from(inner.height > 3)).max(1) as usize;
                let last = b.lines().saturating_sub(1);
                b.scroll = b.scroll.saturating_add_signed(step).min(last);
                b.row = b.row.clamp(b.scroll, (b.scroll + height - 1).min(last));
                b.clamp();
            }
            Some(Pane::Preview(p)) => p.scroll = p.scroll.saturating_add_signed(step),
            Some(Pane::Git(view)) => match view.diff.as_mut() {
                Some(diff) => diff.scroll_by(step),
                None => view.step(step),
            },
            Some(Pane::Changes(view)) => {
                view.sync(&self.changes);
                view.move_by(step);
            }
            Some(Pane::Sheet(view)) => view.scroll(step as i64),
            Some(Pane::Hex(view)) => view.scroll(step as i64),
            Some(Pane::Archive(view)) => view.scroll(step),
            Some(Pane::Docs(view)) => view.scroll_by(step as i64),
            _ => {}
        }
        Ok(())
    }
    /// A click in an editor pane puts the cursor on that character.
    fn click_editor(&mut self, id: usize, rect: Rect, at: (u16, u16)) {
        let Some(Pane::Editor(buffer)) = self.panes.get(&id) else {
            return;
        };
        let buffer = *buffer;
        let Some((row, col)) = self.editor_point(id, buffer, rect, at, false) else {
            return;
        };
        // A to-do's box in a rendered note, clicked: ticked or unticked, the cursor
        // staying where it is.
        let task = self
            .rendered_doc(id, buffer, row)
            .and_then(|doc| doc.lines.get(row)?.task)
            .filter(|(box_at, _)| *box_at == col);
        if let Some((box_at, checked)) = task {
            let b = &mut self.buffers[buffer];
            let at = b.char_index(row, box_at + 1);
            let cursor = (b.row, b.col);
            b.end_group();
            b.replace(at, at + 1, if checked { " " } else { "x" });
            b.end_group();
            (b.row, b.col) = cursor;
            b.clamp();
            return;
        }
        let b = &mut self.buffers[buffer];
        b.end_group();
        b.row = row;
        b.col = col;
        b.clamp();
    }
    /// The note in editor pane `id` (buffer `buffer`) as last drawn, when its line
    /// `row` is drawn rendered: not the focused cursor's line, nor a selection's.
    fn rendered_doc(&self, id: usize, buffer: usize, row: usize) -> Option<&crate::livemd::Doc> {
        let b = &self.buffers[buffer];
        let doc = self.live.peek(buffer, b, self.config.markdown_live)?;
        if id == self.focused && row == b.row {
            return None;
        }
        let selected = self.selection().is_some_and(|(start, end)| {
            let last = b.text.len_chars();
            (b.text.char_to_line(start.min(last))..=b.text.char_to_line(end.min(last)))
                .contains(&row)
        });
        (!selected).then_some(doc)
    }
    /// The character of editor pane `id` (drawn at `rect`) at screen cell `at`.
    /// With `follow`, a point outside the text is taken to the nearest character,
    /// and above or below it to the line just off screen, so a drag past the edge
    /// scrolls.
    fn editor_point(
        &self,
        id: usize,
        buffer: usize,
        rect: Rect,
        at: (u16, u16),
        follow: bool,
    ) -> Option<(usize, usize)> {
        let tab = self.config.tab_width.max(1);
        let b = &self.buffers[buffer];
        let gutter = b.lines().to_string().len().max(3) as u16 + 2;
        let (left, top) = (rect.x + 1 + gutter, rect.y + 1);
        let inner = rect.height.saturating_sub(2);
        let height = (inner - u16::from(inner > 3)).max(1);
        // The code ends where its minimap begins.
        let right = self
            .minimaps
            .iter()
            .find(|m| m.pane == id)
            .map_or(rect.right().saturating_sub(1), |m| m.area.x)
            .max(left + 1);
        // A note drawn rendered wraps its lines: the rows are walked to the line.
        if let Some(doc) = self.live.peek(buffer, b, self.config.markdown_live) {
            if !follow && (at.0 < left || at.1 < top) {
                return None;
            }
            let palette = crate::markdown::Palette::new(&self.theme);
            let width = usize::from(right.saturating_sub(left)).max(1);
            let x = usize::from(at.0.clamp(left, right - 1) - left);
            let lay = |row: usize| {
                let rendered = self.rendered_doc(id, buffer, row).is_some();
                let line = b.line(row);
                crate::livemd::lay(
                    doc,
                    row,
                    &line,
                    rendered,
                    None,
                    &palette,
                    ratatui::style::Style::default(),
                    tab,
                    width,
                )
            };
            if at.1 < top {
                return Some((b.scroll.saturating_sub(1), 0));
            }
            let y = usize::from(at.1 - top);
            let mut used = 0;
            for row in b.scroll..b.lines() {
                if used >= usize::from(height) {
                    return follow.then_some((row, 0));
                }
                let laid = lay(row);
                if y < used + laid.rows.len() {
                    return Some((row, laid.char_at(y - used, x)));
                }
                used += laid.rows.len();
            }
            let last = b.lines().saturating_sub(1);
            return follow.then(|| (last, b.line(last).chars().count()));
        }
        let row = if follow {
            if at.1 < top {
                b.scroll.saturating_sub(1)
            } else if at.1 >= top + height {
                b.scroll + usize::from(height)
            } else {
                b.scroll + usize::from(at.1 - top)
            }
            .min(b.lines().saturating_sub(1))
        } else {
            if at.0 < left || at.1 < top {
                return None;
            }
            b.scroll + usize::from(at.1 - top)
        };
        if row >= b.lines() {
            return None;
        }
        // Screen column to character, with tabs as wide as they are drawn.
        let target = b.hscroll + usize::from(at.0.clamp(left, right - 1) - left);
        let mut x = 0;
        let mut col = 0;
        for c in b.line(row).chars() {
            let width = if c == '\t' {
                tab - x % tab
            } else {
                unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
            };
            if x + width > target {
                break;
            }
            x += width;
            col += 1;
        }
        Some((row, col))
    }
    /// A drag from a click selects: in an editor, its text as a Visual selection
    /// (past the top or bottom it scrolls); elsewhere, the cells drawn in that pane
    /// only, whatever the drag runs over.
    /// Whether the pointer moved from `from` to `at` on purpose, to select: two
    /// cells, or one held a moment. A click whose pointer slips a cell is still a
    /// click; selecting would copy a character or two over the clipboard, and with
    /// it the screenshot you were about to paste.
    fn dragged(&self, from: (u16, u16), at: (u16, u16)) -> bool {
        let distance = from.0.abs_diff(at.0).max(from.1.abs_diff(at.1));
        distance >= 2 || (distance == 1 && self.pressed.elapsed() >= SLIP)
    }
    fn drag_select(&mut self, at: (u16, u16)) {
        let Some((id, rect, from)) = self.press else {
            return;
        };
        if let Some(Pane::Editor(buffer)) = self.panes.get(&id) {
            let buffer = *buffer;
            if self.mode != Mode::Visual {
                if !self.dragged(from, at) {
                    return;
                }
                self.start_visual(Mode::Visual);
            }
            if let Some((row, col)) = self.editor_point(id, buffer, rect, at, true) {
                // Normal mode's selection takes the character under the cursor: past
                // the end of a line, that's its last one, not the line break.
                let inclusive = self.visual_from != Mode::Insert;
                let b = &mut self.buffers[buffer];
                b.row = row;
                b.col = col.min(b.line_len(row).saturating_sub(usize::from(inclusive)));
                b.clamp();
            }
            return;
        }
        let dragged = self.dragged(from, at);
        match self.grab.as_mut() {
            Some(grab) => grab.drag(at),
            None if dragged => {
                let mut grab = crate::grab::Grab::new(id, self.text_area(rect), from);
                grab.drag(at);
                self.grab = Some(grab);
            }
            None => {}
        }
    }
    /// A pane's inside, where its text is drawn: all of it in copy view.
    fn text_area(&self, rect: Rect) -> Rect {
        if self.copy_view.is_some() {
            return rect;
        }
        Rect::new(
            rect.x + 1,
            rect.y + 1,
            rect.width.saturating_sub(2),
            rect.height.saturating_sub(2),
        )
    }
    /// A double click takes the word under it: in an editor, as a Visual selection;
    /// elsewhere the name, path or URL drawn there.
    fn double_click(&mut self, id: usize, rect: Rect, at: (u16, u16)) {
        if let Some(Pane::Editor(buffer)) = self.panes.get(&id) {
            let b = &self.buffers[*buffer];
            let Some((word, start)) = word_at(b) else {
                return;
            };
            let end = start + word.chars().count();
            self.start_visual(Mode::Visual);
            let inclusive = self.visual_from != Mode::Insert;
            if let Some(b) = self.active_buffer() {
                b.anchor = Some(start);
                let last = end - usize::from(inclusive);
                b.row = b.text.char_to_line(last);
                b.col = last - b.text.line_to_char(b.row);
            }
        } else {
            let mut grab = crate::grab::Grab::new(id, self.text_area(rect), at);
            grab.words = true;
            self.grab = Some(grab);
            // A link opens as well as being copied.
            self.link_click = Some((id, self.text_area(rect), at));
        }
        self.copy_mouse_selection();
    }
    /// The button is up: copy what the mouse selected. An editor's selection stays
    /// for typing over, deleting or Esc; another pane's is copied when next drawn
    /// (it's taken from the screen).
    fn copy_mouse_selection(&mut self) {
        if let Some(grab) = self.grab.as_mut() {
            grab.done = true;
            return;
        }
        if self.mode != Mode::Visual || self.buffer_id().is_none() {
            return;
        }
        if let Some((start, end)) = self.selection() {
            let id = self.buffer_id().expect("editor");
            let text = self.buffers[id].slice(start, end);
            let what = crate::grab::describe(&text);
            let this = self.buffers[id].anchor.map(|anchor| (id, anchor));
            let again = this.is_some() && this == self.mouse_copy;
            let before = self.clipboard.copy_selected(text, again);
            self.mouse_copy = this;
            self.notice(if before {
                format!(
                    "Copied {what} · Ctrl-v or p pastes your previous copy over it · Esc clears"
                )
            } else {
                format!("Copied {what} · Ctrl-v or p pastes · Esc clears")
            });
        }
    }
    /// Open the link at `at` in pane `id`: an editor's at once, false when there is
    /// none; another pane's when next drawn, as it's read off the screen.
    fn click_link(&mut self, id: usize, rect: Rect, at: (u16, u16)) -> bool {
        let Some(Pane::Editor(buffer)) = self.panes.get(&id) else {
            self.link_click = Some((id, self.text_area(rect), at));
            return true;
        };
        let buffer = *buffer;
        let found = self
            .editor_point(id, buffer, rect, at, false)
            .and_then(|(row, col)| crate::link::find(&self.buffers[buffer].line(row), col));
        match found {
            Some((_, url)) => {
                self.open_link(url, false);
                true
            }
            None => false,
        }
    }
    /// Open `url` in the default browser; where none can open (an SSH session
    /// without a desktop), it's copied instead.
    pub fn open_link(&mut self, url: String, copied: bool) {
        match crate::link::open(&url) {
            Ok(()) => self.notice(format!(
                "Opened {url}{}",
                if copied { " · copied too" } else { "" }
            )),
            Err(error) => {
                self.fail(format!(
                    "No browser to open it here ({error}) · link copied"
                ));
                self.clipboard.copy(url, false);
            }
        }
    }
    /// Called with the grab's text once it's drawn after the button came up.
    pub fn copy_grab(&mut self, text: String) {
        if text.is_empty() {
            self.grab = None;
            return;
        }
        let what = crate::grab::describe(&text);
        self.clipboard.copy(text, false);
        self.notice(format!("Copied {what} to the clipboard"));
    }
    fn input_start(&mut self, kind: InputKind) {
        self.input = Some(Input {
            kind,
            text: String::new(),
        });
        self.pending = None;
        self.count.clear();
    }
    fn key(&mut self, key: KeyEvent) -> Result<()> {
        self.grab = None;
        // Backspace, in a terminal that sends ^H for it: everywhere, a terminal pane
        // included (its program then gets DEL, as Raido's panes erase with).
        let ctrl_h = key.code == KeyCode::Char('h') && key.modifiers == KeyModifiers::CONTROL;
        let key = if ctrl_h && self.backspace_sends_ctrl_h {
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
        } else {
            key
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // F1 opens the guide focused, refocuses an open one, and closes a focused one.
        // Everything else keeps working while it is open.
        if key.code == KeyCode::F(1) {
            if self.help && !self.help_focus {
                self.help_focus = true;
                self.notice("Guide focused · ↑↓ PgUp PgDn scroll · Esc back to work · F1 closes");
            } else {
                self.toggle_help();
            }
            return Ok(());
        }
        // A focused guide scrolls with plain keys (Alt is often taken on macOS); any
        // other key goes back to your work and does its usual job.
        if self.help && self.help_focus && !ctrl {
            let step = match key.code {
                KeyCode::Up | KeyCode::Char('k') => Some(-1),
                KeyCode::Down | KeyCode::Char('j') => Some(1),
                KeyCode::PageUp | KeyCode::Char('b') => Some(-10),
                KeyCode::PageDown | KeyCode::Char(' ') => Some(10),
                KeyCode::Home | KeyCode::Char('g') => Some(isize::MIN / 2),
                KeyCode::End | KeyCode::Char('G') => Some(isize::MAX / 2),
                _ => None,
            };
            if let Some(step) = step {
                self.help_scroll = self.help_scroll.saturating_add_signed(step);
                return Ok(());
            }
            self.help_focus = false;
            if matches!(key.code, KeyCode::Esc | KeyCode::Tab) {
                return Ok(());
            }
        }
        if self.help && key.modifiers.contains(KeyModifiers::ALT) {
            let step = match key.code {
                KeyCode::Up => Some(-1),
                KeyCode::Down => Some(1),
                KeyCode::PageUp => Some(-10),
                KeyCode::PageDown => Some(10),
                _ => None,
            };
            if let Some(step) = step {
                self.help_scroll = self.help_scroll.saturating_add_signed(step);
                return Ok(());
            }
        }
        if self.copy.is_some() {
            return self.copy_key(key);
        }
        if self.picker.is_some() {
            return self.picker_key(key);
        }
        if self.finder.is_some() {
            return self.finder_key(key);
        }
        if self.dock_list.is_some() {
            return self.dock_list_key(key);
        }
        if self.resizing {
            return self.resize_key(key);
        }
        if self.moving {
            return self.move_key(key);
        }
        if self.hover.take().is_some() && key.code == KeyCode::Esc {
            return Ok(());
        }
        if self.input.is_some() {
            return self.input_key(key);
        }
        if self.find.is_some() {
            return self.find_key(key);
        }
        if let Some(at) = self.text_size_repeat.take() {
            if let (KeyCode::Char(c), true) = (key.code, at.elapsed() < Duration::from_secs(1)) {
                if let Some(step) = textsize::Step::key(c) {
                    self.change_text_size(step);
                    return Ok(());
                }
            }
        }
        if self.prefix {
            self.prefix = false;
            return self.prefix_key(key);
        }
        if ctrl && key.code == KeyCode::Char('b') {
            self.prefix = true;
            return Ok(());
        }
        if ctrl && key.code == KeyCode::Char('q') {
            return self.quit(false);
        }
        if ctrl && key.code == KeyCode::Char('p') {
            self.open_finder();
            return Ok(());
        }
        if ctrl && key.code == KeyCode::Char('e') {
            self.toggle_explorer();
            return Ok(());
        }
        if ctrl
            && key.code == KeyCode::Char('s')
            && !matches!(self.panes.get(&self.focused), Some(Pane::Terminal(_)))
        {
            return self.save(None);
        }
        if self.sidebar_focus {
            return self.sidebar_key(key);
        }
        match self.panes.get_mut(&self.focused) {
            Some(Pane::Terminal(terminal)) => {
                if terminal.scroll_key(key) {
                    return Ok(());
                }
                return terminal.key(key);
            }
            Some(Pane::Preview(_)) => return self.preview_key(key),
            Some(Pane::Git(_)) => return self.git_pane_key(key),
            Some(Pane::Changes(_)) => return self.changes_key(key),
            Some(Pane::Sheet(_)) => return self.sheet_key(key),
            Some(Pane::Hex(_)) => return self.hex_key(key),
            Some(Pane::Archive(_)) => return self.archive_key(key),
            Some(Pane::Docs(_)) => return self.docs_key(key),
            Some(Pane::Ai(Some(_))) => return self.model_choice_key(key),
            Some(Pane::Ai(None)) => {
                let chosen = match key.code {
                    KeyCode::Char('c') => Some("codex"),
                    KeyCode::Char('a') => Some("claude"),
                    KeyCode::Char('g') => Some("gemini"),
                    KeyCode::Char('y') => Some("agy"),
                    KeyCode::Char('l') => Some("local"),
                    KeyCode::Char('o') => Some("opencode"),
                    KeyCode::Char(c) => AGENTS.iter().find(|a| a.0 == c).map(|a| a.1),
                    _ => None,
                };
                if let Some(program) = chosen {
                    if program == "opencode" && self.offers_models() {
                        self.choose_opencode_model();
                        return Ok(());
                    }
                    return self.launch_agent(program, None);
                }
                // The digits after the built-ins (7–9) launch your own [ai.<name>]
                // entries, in name order.
                if let KeyCode::Char(c @ '1'..='9') = key.code {
                    let custom = (c as usize - '1' as usize).checked_sub(AGENTS.len());
                    if let Some(name) = custom.and_then(|i| self.custom_agents().get(i).cloned()) {
                        return self.launch_agent(&name, None);
                    }
                }
                if key.code == KeyCode::Char('n') {
                    self.fresh_launch = !self.fresh_launch;
                }
                if key.code == KeyCode::Char(':') {
                    self.input_start(InputKind::Command);
                }
                return Ok(());
            }
            _ => {}
        }
        if ctrl
            && self.buffer_id().is_some()
            && matches!(key.code, KeyCode::Char('f') | KeyCode::Char('h'))
        {
            self.open_find(key.code == KeyCode::Char('h'));
            return Ok(());
        }
        // Ctrl-/ comments out the line or the selected lines, or back in. Terminals
        // send it as Ctrl-_, which arrives as Ctrl-7.
        if ctrl && self.buffer_id().is_some() && matches!(key.code, KeyCode::Char('/' | '_' | '7'))
        {
            return self.toggle_comment();
        }
        // Ctrl-Shift-A, and Caps Lock on Windows, report a capital.
        if ctrl && self.buffer_id().is_some() && matches!(key.code, KeyCode::Char('a' | 'A')) {
            self.select_all();
            return Ok(());
        }
        if self.buffer_id().is_some() {
            if let Some((back, select)) = word_key(key) {
                return self.jump(select, |b| if back { b.word(true) } else { b.word_end() });
            }
            // Cmd+arrows, from terminals that pass Cmd on (kitty, WezTerm, Ghostty):
            // line start / end, top / bottom, as in a Mac text field.
            if key.modifiers.contains(KeyModifiers::SUPER) {
                let select = key.modifiers.contains(KeyModifiers::SHIFT);
                match key.code {
                    KeyCode::Left => return self.jump(select, Buffer::home),
                    KeyCode::Right => return self.jump(select, Buffer::end),
                    KeyCode::Up => return self.jump(select, |b| b.set_index(0)),
                    KeyCode::Down => return self.jump(select, |b| b.set_index(b.text.len_chars())),
                    _ => {}
                }
            }
            if key.code == KeyCode::Backspace
                && key.modifiers.contains(KeyModifiers::ALT)
                && self.mode == Mode::Insert
            {
                if let Some(b) = self.active_buffer() {
                    b.delete_word_back();
                }
                return Ok(());
            }
        }
        if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
            return self.visual_key(key);
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if shift && is_motion(key.code) && self.buffer_id().is_some() {
            self.start_visual(Mode::Visual);
            return self.visual_key(key);
        }
        if ctrl && self.buffer_id().is_some() {
            match key.code {
                KeyCode::Char('c') => return self.copy_line(false),
                KeyCode::Char('x') => return self.copy_line(true),
                KeyCode::Char('v') => return self.paste(true),
                _ => {}
            }
        }
        if self.mode == Mode::Insert {
            return self.insert_key(key);
        }
        self.normal_key(key)
    }
    /// Ctrl-f / Ctrl-h: open the find bar on the selection (one line of it), else the
    /// word under the cursor, else the last search; Ctrl-h also shows the replace row.
    fn open_find(&mut self, replacing: bool) {
        let Some(id) = self.buffer_id() else {
            return;
        };
        let selected = self.selection().and_then(|(start, end)| {
            let text = self.buffers[id].slice(start, end);
            (!text.is_empty() && !text.contains('\n')).then_some((text, start))
        });
        if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
            self.end_visual();
        }
        let b = &self.buffers[id];
        let (query, origin) = selected
            .or_else(|| word_at(b))
            .unwrap_or_else(|| (b.search.clone(), b.index()));
        let (replace, whole_word) = self.find_last.clone();
        self.find = Some(Find {
            buffer: id,
            in_replace: replacing && !query.is_empty(),
            fresh: !query.is_empty(),
            query,
            replace,
            replacing,
            whole_word,
            origin,
        });
        self.apply_find();
    }
    /// Search for the bar's query from where it opened, as you type.
    fn apply_find(&mut self) {
        let Some(find) = &self.find else {
            return;
        };
        let b = &mut self.buffers[find.buffer];
        b.search = find.query.clone();
        // Smart case: a capital letter makes the search match case.
        b.search_case = find.query.chars().any(char::is_uppercase);
        b.search_word = find.whole_word;
        if find.query.is_empty() {
            b.set_index(find.origin);
        } else {
            b.find_from(find.origin);
        }
    }
    fn close_find(&mut self) {
        if let Some(find) = self.find.take() {
            self.find_last = (find.replace, find.whole_word);
        }
    }
    /// Text typed or pasted into the find bar's active field.
    fn find_type(&mut self, text: &str) {
        let Some(find) = self.find.as_mut() else {
            return;
        };
        let text: String = text
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        if find.in_replace {
            find.replace.push_str(&text);
        } else {
            if std::mem::take(&mut find.fresh) {
                find.query.clear();
            }
            find.query.push_str(&text);
            self.apply_find();
        }
    }
    /// Move to buffer `id`'s next search match (previous with `back`), or say `none`
    /// when there isn't one.
    fn find_next(&mut self, id: usize, back: bool, none: &str) {
        if !self.buffers[id].find(back) {
            self.notice(none);
        }
    }
    fn find_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Ctrl-b, Ctrl-s and Ctrl-q still work: close the bar, then act on them.
        if ctrl && matches!(key.code, KeyCode::Char('b' | 's' | 'q')) {
            self.close_find();
            return self.key(key);
        }
        let Some(find) = self.find.as_mut() else {
            return Ok(());
        };
        let id = find.buffer;
        let fresh = std::mem::take(&mut find.fresh);
        match key.code {
            KeyCode::Esc => self.close_find(),
            KeyCode::Enter if find.in_replace => {
                let with = find.replace.clone();
                let b = &mut self.buffers[id];
                if b.replace_match(&with) {
                    let (_, left) = b.match_position();
                    self.notice(format!("Replaced 1 · {left} left · ^A replaces all"));
                }
            }
            KeyCode::Enter | KeyCode::Down => self.find_next(id, false, "No results"),
            KeyCode::Up => {
                self.buffers[id].find(true);
            }
            KeyCode::Tab | KeyCode::BackTab => {
                find.replacing = true;
                find.in_replace = !find.in_replace;
            }
            KeyCode::Char('f') if ctrl => find.in_replace = false,
            KeyCode::Char('h') if ctrl => {
                find.replacing = true;
                find.in_replace = true;
            }
            KeyCode::Char('w') if ctrl => {
                find.whole_word = !find.whole_word;
                find.origin = self.buffers[id].index();
                self.apply_find();
            }
            KeyCode::Char('a') if ctrl && find.replacing => {
                let with = find.replace.clone();
                let count = self.buffers[id].replace_all(&with);
                self.notice(match count {
                    0 => "No results".to_string(),
                    1 => "Replaced 1 match".to_string(),
                    n => format!("Replaced {n} matches · u undoes them at once"),
                });
            }
            KeyCode::Char('u') if ctrl => {
                if find.in_replace {
                    find.replace.clear();
                } else {
                    find.query.clear();
                    self.apply_find();
                }
            }
            KeyCode::Char('v') if ctrl => {
                let (text, _) = self.clipboard.paste();
                if let Some(find) = self.find.as_mut() {
                    find.fresh = fresh;
                }
                self.find_type(&text);
            }
            KeyCode::Backspace => {
                if find.in_replace {
                    find.replace.pop();
                } else {
                    if fresh {
                        find.query.clear();
                    } else {
                        find.query.pop();
                    }
                    self.apply_find();
                }
            }
            KeyCode::Char(c) if !ctrl => {
                find.fresh = fresh;
                self.find_type(&c.to_string());
            }
            _ => {}
        }
        Ok(())
    }
    /// Move the cursor with `motion` in any mode, selecting with Shift (Option+←/→,
    /// Cmd+arrows); without Shift it ends a Shift-selection, like the arrows do.
    fn jump(&mut self, select: bool, motion: impl FnOnce(&mut Buffer)) -> Result<()> {
        let selecting = matches!(self.mode, Mode::Visual | Mode::VisualLine);
        if select && !selecting {
            self.start_visual(Mode::Visual);
        } else if !select && selecting && self.visual_from == Mode::Insert {
            self.end_visual();
        }
        if let Some(b) = self.active_buffer() {
            b.end_group();
            motion(b);
        }
        Ok(())
    }
    fn start_visual(&mut self, mode: Mode) {
        let from = if self.mode == Mode::Insert {
            Mode::Insert
        } else {
            Mode::Normal
        };
        self.mouse_copy = None;
        if let Some(b) = self.active_buffer() {
            b.end_group();
            b.anchor = Some(b.index());
            self.visual_from = from;
            self.mode = mode;
        }
    }
    /// Ctrl-/ or `gc`: comment out the selected lines, else the cursor line, or back in.
    fn toggle_comment(&mut self) -> Result<()> {
        let id = self.buffer_id().context("Focus an editor")?;
        let row = self.buffers[id].row;
        let (first, last) = match self.selection() {
            Some((start, end)) => {
                let text = &self.buffers[id].text;
                let last = end.saturating_sub(1).max(start);
                (text.char_to_line(start), text.char_to_line(last))
            }
            None => (row, row),
        };
        if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
            self.end_visual();
        }
        self.toggle_comment_lines(first, last)
    }
    /// Comment out lines `first..=last` of the focused editor, or back in.
    fn toggle_comment_lines(&mut self, first: usize, last: usize) -> Result<()> {
        let id = self.buffer_id().context("Focus an editor")?;
        let Some(marks) = language::comment_marks(&self.buffers[id]) else {
            self.notice("This file's language has no comments");
            return Ok(());
        };
        language::toggle_comment(&mut self.buffers[id], first, last, marks);
        Ok(())
    }
    /// Ctrl-a: the whole file selected, from any mode, to delete (Backspace), copy
    /// (Ctrl-c, `y`), cut (Ctrl-x, `d`) or paste over (Ctrl-v, `p`); started while
    /// typing, typing replaces it, as in any text field.
    fn select_all(&mut self) {
        let Some(id) = self.buffer_id() else {
            return;
        };
        let len = self.buffers[id].text.len_chars();
        if len == 0 {
            self.notice("Nothing to select: the file is empty");
            return;
        }
        // A half-typed `d` or `3` would act on the selection's first key.
        self.pending = None;
        self.count.clear();
        self.menu = None;
        if !matches!(self.mode, Mode::Visual | Mode::VisualLine) {
            self.start_visual(Mode::Visual);
        }
        self.mode = Mode::Visual;
        let b = &mut self.buffers[id];
        b.anchor = Some(0);
        b.set_index(len);
        let lines = b.lines() - usize::from(b.text.char(len - 1) == '\n');
        let cut = if self.visual_from == Mode::Insert {
            "Ctrl-x cuts · typing replaces it"
        } else {
            "Ctrl-x cuts"
        };
        self.notice(format!(
            "Selected all {lines} line{} · Backspace deletes · Ctrl-c copies · {cut}",
            if lines == 1 { "" } else { "s" }
        ));
    }
    fn end_visual(&mut self) {
        if let Some(b) = self.active_buffer() {
            b.anchor = None;
        }
        self.mode = self.visual_from;
    }
    /// The selected char range, if a selection is active in the focused editor.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let b = &self.buffers[self.buffer_id()?];
        match self.mode {
            Mode::Visual => b.selection(self.visual_from != Mode::Insert, false),
            Mode::VisualLine => b.selection(true, true),
            _ => None,
        }
    }
    /// Copy (or cut) the selection; returns false when nothing is selected.
    fn copy_selection(&mut self, cut: bool) -> bool {
        let Some((start, end)) = self.selection() else {
            return false;
        };
        let linewise = self.mode == Mode::VisualLine;
        let id = self.buffer_id().expect("selection implies editor");
        let text = self.buffers[id].slice(start, end);
        let lines = text.matches('\n').count().max(1);
        self.clipboard.copy(text, linewise);
        let b = &mut self.buffers[id];
        if cut {
            b.replace(start, end, "");
        } else {
            let anchor = start;
            b.anchor = None;
            b.row = b.text.char_to_line(anchor);
            b.col = anchor - b.text.line_to_char(b.row);
        }
        self.end_visual();
        let what = if linewise {
            format!("{lines} line{}", if lines == 1 { "" } else { "s" })
        } else {
            "selection".into()
        };
        self.notice(format!(
            "{} {what} · Ctrl-v or p pastes",
            if cut { "Cut" } else { "Copied" }
        ));
        true
    }
    /// Ctrl-c / Ctrl-x without a selection work on the whole cursor line.
    fn copy_line(&mut self, cut: bool) -> Result<()> {
        let id = self.buffer_id().context("Focus an editor")?;
        let b = &mut self.buffers[id];
        let text = if cut {
            b.delete_lines(1)
        } else {
            let start = b.char_index(b.row, 0);
            let end = b.char_index(b.row + 1, 0).max(start + b.line_len(b.row));
            let line = b.slice(start, end);
            if line.ends_with('\n') {
                line
            } else {
                format!("{line}\n")
            }
        };
        self.clipboard.copy(text, true);
        self.notice(if cut {
            "Cut line · Ctrl-v pastes it above the cursor line"
        } else {
            "Copied line · Ctrl-v pastes it above the cursor line, p below"
        });
        Ok(())
    }
    /// Paste the clipboard. Whole lines go above (Ctrl-v, `P`) or below (`p`) the
    /// cursor line; other text goes at the cursor (Ctrl-v, `P`) or after it (`p`).
    fn paste(&mut self, before: bool) -> Result<()> {
        let (text, linewise) = self.clipboard.paste();
        if text.is_empty() {
            self.notice("Clipboard is empty");
            return Ok(());
        }
        let insert = self.mode == Mode::Insert;
        let b = self.active_buffer().context("Focus an editor")?;
        b.end_group();
        if linewise {
            b.paste_lines(&text, before);
        } else {
            if !before && !insert && b.line_len(b.row) > 0 {
                b.move_by(1, 0);
            }
            let index = b.index();
            let text = b.own_line_breaks(&text);
            b.replace(index, index, &text);
        }
        Ok(())
    }
    /// What goes over the selection `[start, end)` for a paste of `text`: `text`,
    /// unless it's the selection itself, copied as the mouse made it. Then it's the
    /// copy from before, which goes back on the clipboard, so you can select in one
    /// pane, then select in another and paste over it, as often as you like.
    fn paste_over(&mut self, text: String, start: usize, end: usize) -> String {
        let Some(id) = self.buffer_id() else {
            return text;
        };
        let b = &self.buffers[id];
        let made = b
            .anchor
            .is_some_and(|anchor| self.mouse_copy == Some((id, anchor)));
        let lf = |text: &str| text.replace("\r\n", "\n").replace('\r', "\n");
        if !made || lf(&text) != lf(&b.slice(start, end)) {
            return text;
        }
        self.mouse_copy = None;
        match self.clipboard.restore_before() {
            Some((before, _)) => before,
            None => text,
        }
    }
    fn visual_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let from_insert = self.visual_from == Mode::Insert;
        // gc: comment the selected lines out, or back in.
        if key.code == KeyCode::Char('c') && !ctrl && self.pending == Some('g') {
            self.pending = None;
            return self.toggle_comment();
        }
        match key.code {
            KeyCode::Esc => self.end_visual(),
            KeyCode::Char('c') if ctrl => {
                self.copy_selection(false);
            }
            KeyCode::Char('x') if ctrl => {
                self.copy_selection(true);
            }
            KeyCode::Char('v') if ctrl => self.replace_selection_with_clipboard()?,
            KeyCode::Char('d' | 'u') if ctrl => self.normal_key(key)?,
            _ if ctrl && !is_motion(key.code) => {}
            KeyCode::Backspace | KeyCode::Delete => self.delete_selection(),
            // Plain arrows end a Shift-selection, like any text field.
            code if from_insert && !shift && is_motion(code) => {
                self.end_visual();
                return self.insert_key(key);
            }
            code if is_motion(code) || (!from_insert && is_vim_motion(code)) => {
                let key = KeyEvent::new(code, key.modifiers - KeyModifiers::SHIFT);
                self.normal_key(key)?;
            }
            // Typing over a Shift-selection replaces it; an opening bracket or quote
            // wraps it instead.
            KeyCode::Char(c) if from_insert => {
                let wrapped = match (self.selection(), self.buffer_id()) {
                    (Some((start, end)), Some(id)) if self.config.auto_pairs => {
                        let b = &self.buffers[id];
                        let rules = language::Rules::new(b, self.config.tab_width);
                        language::surround(&rules, c, &b.slice(start, end))
                            .map(|text| (start, end, text))
                    }
                    _ => None,
                };
                if let Some((start, end, text)) = wrapped {
                    if let Some(b) = self.active_buffer() {
                        b.anchor = None;
                        b.replace(start, end, &text);
                    }
                    self.mode = self.visual_from;
                    return Ok(());
                }
                self.delete_selection();
                if let Some(b) = self.active_buffer() {
                    b.insert(&c.to_string());
                }
            }
            KeyCode::Enter if from_insert => {
                self.delete_selection();
                if let Some(b) = self.active_buffer() {
                    b.newline();
                }
            }
            KeyCode::Char('v') => {
                if self.mode == Mode::Visual {
                    self.end_visual();
                } else {
                    self.mode = Mode::Visual;
                }
            }
            KeyCode::Char('V') => {
                if self.mode == Mode::VisualLine {
                    self.end_visual();
                } else {
                    self.mode = Mode::VisualLine;
                }
            }
            KeyCode::Char('y') => {
                self.copy_selection(false);
            }
            KeyCode::Char('d') | KeyCode::Char('x') => {
                self.copy_selection(true);
            }
            KeyCode::Char('c') | KeyCode::Char('s') => {
                self.copy_selection(true);
                self.mode = Mode::Insert;
            }
            KeyCode::Char('p') | KeyCode::Char('P') => self.replace_selection_with_clipboard()?,
            _ => {}
        }
        Ok(())
    }
    fn delete_selection(&mut self) {
        if let Some((start, end)) = self.selection() {
            if let Some(b) = self.active_buffer() {
                b.replace(start, end, "");
            }
        }
        self.end_visual();
    }
    fn replace_selection_with_clipboard(&mut self) -> Result<()> {
        if let Some((start, end)) = self.selection() {
            let (text, _) = self.clipboard.paste();
            let text = self.paste_over(text, start, end);
            let b = self.active_buffer().context("Focus an editor")?;
            let text = b.own_line_breaks(&text);
            b.replace(start, end, &text);
        }
        self.end_visual();
        Ok(())
    }
    /// Ctrl-b [: freeze the focused terminal pane and select from its history.
    fn enter_copy_mode(&mut self) {
        let Some(Pane::Terminal(terminal)) = self.panes.get(&self.focused) else {
            self.notice(
                "Copy mode is for terminal and AI panes; in editors, v / V select and y copies",
            );
            return;
        };
        let (rows, cursor, top) = terminal.history();
        self.copy = Some(copymode::CopyMode::new(self.focused, rows, cursor, top));
        self.sidebar_focus = false;
        self.notice(
            "Copy mode: move with arrows / hjkl, v or V selects, y copies, / ? search, q leaves",
        );
    }
    fn copy_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Ctrl-b and Ctrl-q still work: leave copy mode, then act on them.
        if ctrl && matches!(key.code, KeyCode::Char('b') | KeyCode::Char('q')) {
            self.copy = None;
            return self.key(key);
        }
        let Some(mode) = self.copy.as_mut() else {
            return Ok(());
        };
        match mode.key(key) {
            copymode::Outcome::Stay => {}
            copymode::Outcome::Exit => self.copy = None,
            copymode::Outcome::NotFound(query) => self.notice(format!("Not found: {query}")),
            copymode::Outcome::Copy(text) => {
                self.copy = None;
                let lines = text.lines().count().max(1);
                let chars = text.chars().count();
                self.clipboard.copy(text, false);
                self.notice(if lines > 1 {
                    format!("Copied {lines} lines")
                } else {
                    format!("Copied {chars} characters")
                });
            }
        }
        Ok(())
    }
    /// Ctrl-b i (`:mention`): a reference to the file you're on and the lines you
    /// selected, typed into the AI pane beside it for its agent to read, and that pane
    /// focused for your question. Claude Code gets its own `@file#L10-20`; other
    /// agents `@file (lines 10-20)`.
    fn mention(&mut self) -> Result<()> {
        let spot = crate::ide::Spot::of(self)
            .or_else(|| self.editor_spot.clone())
            .context("Open a file in an editor first: Ctrl-b i sends where you are in it")?;
        let target = self.ai_pane()?;
        let Some(Pane::Terminal(terminal)) = self.panes.get_mut(&target) else {
            unreachable!("an agent pane");
        };
        let file = spot
            .path
            .strip_prefix(&self.root)
            .unwrap_or(&spot.path)
            .to_string_lossy()
            .replace('\\', "/");
        let claude = matches!(&terminal.launch, Launch::Agent { name, .. } if name == "claude");
        let (first, last) = (spot.start.0 + 1, spot.end.0 + 1);
        let lines = match (spot.chars.is_some(), claude, first == last) {
            (false, _, _) => String::new(),
            (true, true, true) => format!("#L{first}"),
            (true, true, false) => format!("#L{first}-{last}"),
            (true, false, true) => format!(" (line {first})"),
            (true, false, false) => format!(" (lines {first}-{last})"),
        };
        let reference = format!("@{file}{lines}");
        terminal.paste(&format!("{reference} "))?;
        let title = terminal.title.clone();
        if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
            self.end_visual();
            self.editor_spot = crate::ide::Spot::of(self).or(self.editor_spot.take());
        }
        self.focused = target;
        self.sidebar_focus = false;
        self.notice(format!("{reference} → {title}: type your question"));
        Ok(())
    }
    /// Ctrl-b I (`:image`): the image on the clipboard, else the screenshot you just
    /// took, into the AI pane's prompt, which Claude Code and Codex attach. Works in
    /// any terminal, also where ⌘V can't paste an image (Terminal.app).
    fn attach_image(&mut self) -> Result<()> {
        let keep =
            crate::screenshot::keep_folder().context("No cache folder to keep the image in")?;
        let folders = crate::screenshot::screenshot_folders();
        self.attach_image_from(&keep, &folders, crate::screenshot::clipboard_image)
    }
    fn attach_image_from(
        &mut self,
        keep: &Path,
        screenshots: &[PathBuf],
        clipboard: impl FnOnce(&Path) -> bool,
    ) -> Result<()> {
        let target = self.ai_pane()?;
        let (path, source) =
            crate::screenshot::take(keep, screenshots, clipboard).map_err(anyhow::Error::msg)?;
        let Some(Pane::Terminal(terminal)) = self.panes.get_mut(&target) else {
            unreachable!("an agent pane");
        };
        let agent = match &terminal.launch {
            Launch::Agent { name, .. } => Some(name.as_str()),
            _ => None,
        };
        terminal.paste(&crate::screenshot::reference(agent, &path))?;
        let title = terminal.title.clone();
        let blind = blind_local_model(&terminal.launch);
        self.focused = target;
        self.sidebar_focus = false;
        let what = match source {
            crate::screenshot::Source::Clipboard => "Image from the clipboard".to_string(),
            crate::screenshot::Source::File(name) => name,
        };
        self.notice(match blind {
            Some(model) => format!(
                "{what} → {title} · {model} can't read images: start it on a vision model (gemma3, qwen2.5vl, llama3.2-vision)"
            ),
            None => format!("{what} → {title}: type your question"),
        });
        Ok(())
    }
    /// A paste into an AI pane that is the path of a screenshot Raido kept: ⌘V
    /// with a screenshot on the clipboard (`paste_screenshots`).
    fn pasted_image(&self, text: &str) -> Option<PathBuf> {
        let Some(Pane::Terminal(t)) = self.panes.get(&self.focused) else {
            return None;
        };
        if !t.is_agent() {
            return None;
        }
        crate::screenshot::kept_image(self.image_folder.as_deref()?, text)
    }
    /// Hand the focused AI pane the screenshot at `path`, the way its agent takes one.
    fn paste_image(&mut self, path: &Path) -> Result<()> {
        let Some(Pane::Terminal(terminal)) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        let agent = match &terminal.launch {
            Launch::Agent { name, .. } => Some(name.as_str()),
            _ => None,
        };
        terminal.paste(&crate::screenshot::reference(agent, path))?;
        let title = terminal.title.clone();
        self.notice(format!("Screenshot → {title}: type your question"));
        Ok(())
    }
    /// Run the clipboard watcher (macOS, `paste_screenshots`) while an AI pane is
    /// open, tell it whether Raido's window has the focus (only then does ⌘V paste
    /// a screenshot's path), and say when a screenshot is ready.
    fn watch_clipboard(&mut self) {
        let wanted = cfg!(target_os = "macos")
            && !cfg!(test)
            && self.config.paste_screenshots
            && self
                .panes
                .values()
                .any(|p| matches!(p, Pane::Terminal(t) if t.is_agent() && t.exited.is_none()));
        match (&self.clipboard_watch, wanted) {
            (None, true) => {
                let host = self
                    .terminal_app
                    .get_or_insert_with(crate::screenshot::Host::current);
                self.clipboard_watch = self
                    .image_folder
                    .as_deref()
                    .and_then(|keep| crate::screenshot::Watcher::start(keep, None, host));
            }
            (Some(_), false) => self.clipboard_watch = None,
            _ => {}
        }
        if let Some(watch) = &mut self.clipboard_watch {
            watch.focus(self.window_focused);
        }
        if self
            .clipboard_watch
            .as_ref()
            .and_then(|w| w.ready())
            .is_some()
        {
            self.notice("Screenshot on the clipboard · ⌘V pastes it into the AI pane");
            self.redraw = true;
        }
    }
    /// The AI pane a request goes to: the focused one, else the one used last, else
    /// the first on screen.
    fn ai_pane(&self) -> Result<usize> {
        let agents: Vec<usize> = self
            .visible()
            .into_iter()
            .filter(|id| matches!(self.panes.get(id), Some(Pane::Terminal(t)) if t.is_agent()))
            .collect();
        [Some(self.focused), self.last_ai]
            .into_iter()
            .flatten()
            .find(|id| agents.contains(id))
            .or(agents.first().copied())
            .context("No AI pane on screen: Ctrl-b a starts one, Ctrl-b D brings back a docked one")
    }
    /// Ctrl-b n (`:ai new`): a new conversation in the AI pane (the focused one, else
    /// the one used last). Its CLI starts again in the pane, as it was started (the
    /// same agent, model and `[ai.<name>]` command) but on a new conversation, so it
    /// works the same for every agent and local model; the CLIs that keep their
    /// conversations still have the last one. While the agent is answering a prompt,
    /// it asks first: a second Ctrl-b n within a few seconds stops it.
    fn new_conversation(&mut self) -> Result<()> {
        if let Some(Pane::Docs(view)) = self.panes.get_mut(&self.focused) {
            view.clear();
            self.notice("Docs: a new topic · the questions before it are forgotten");
            return Ok(());
        }
        let id = self.ai_pane()?;
        let Some(Pane::Terminal(t)) = self.panes.get(&id) else {
            return Ok(());
        };
        let Launch::Agent { name, model, .. } = &t.launch else {
            return Ok(());
        };
        let (program, model) = (name.clone(), model.clone());
        let title = agent_title(&program).to_string();
        let asked = self
            .new_conversation_asked
            .take()
            .is_some_and(|(pane, at)| pane == id && at.elapsed() < ASK_AGAIN);
        if t.answering() && !asked {
            self.new_conversation_asked = Some((id, Instant::now()));
            self.notice(format!(
                "{title} is still answering · Ctrl-b n again stops it and starts a new conversation"
            ));
            return Ok(());
        }
        self.focused = id;
        self.sidebar_focus = false;
        self.launch(&program, model.as_deref(), None, true)?;
        // The model the last conversation used isn't this one's until it says so.
        self.agent_models.remove(&id);
        // A warning from starting it (a model server out of reach) stays on screen.
        if !self.error {
            let kept = if self.resumable(&program) {
                " · the last one stays in its history"
            } else {
                ""
            };
            self.notice(format!("New {title} conversation{kept}"));
        }
        Ok(())
    }
    /// `:explain [commit]` (`e` on a commit in the Git pane): the AI pane's agent
    /// reads the commit, its message and changes and the code around them, in your
    /// repository with its own tools, and answers there: what it does and why, how
    /// it works, and a review. Without a commit: the one on screen in the Git pane,
    /// else HEAD.
    fn explain_commit(&mut self, rev: &str) -> Result<()> {
        let rev = match rev.trim() {
            "" => match self.panes.get(&self.focused) {
                Some(Pane::Git(view)) => view
                    .diff
                    .as_ref()
                    .map(|d| d.hash.clone())
                    .or_else(|| view.selected().map(|c| c.hash.clone()))
                    .unwrap_or_else(|| "HEAD".into()),
                _ => "HEAD".into(),
            },
            rev => rev.to_string(),
        };
        // A commit id, branch or HEAD~2, never an option for git.
        if rev.starts_with('-') || rev.chars().any(char::is_whitespace) {
            bail!("Not a commit: {rev}");
        }
        let info = crate::workspace::git(
            &self.root,
            &[
                "log",
                "-1",
                "--no-color",
                "--format=%H%x1f%h%x1f%s",
                &format!("{rev}^{{commit}}"),
            ],
        )
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .filter(|t| !t.is_empty())
        .with_context(|| format!("No commit {rev} in this repository"))?;
        let mut fields = info.split('\x1f');
        let (hash, short, subject) = (
            fields.next().unwrap_or_default().to_string(),
            fields.next().unwrap_or_default().to_string(),
            fields.next().unwrap_or_default().to_string(),
        );
        let target = self.ai_pane()?;
        let Some(Pane::Terminal(terminal)) = self.panes.get_mut(&target) else {
            unreachable!("an agent pane");
        };
        terminal.paste(&explain_prompt(&hash, &short, &subject))?;
        terminal.send(b"\r")?;
        let title = terminal.title.clone();
        self.focused = target;
        self.sidebar_focus = false;
        self.notice(format!(
            "Asked {title} to explain and review {short} “{subject}”"
        ));
        Ok(())
    }
    /// Ctrl-b Z: the focused pane alone, without borders, sidebar, line numbers or
    /// status lines, for selecting with the mouse; again to return.
    fn toggle_copy_view(&mut self) {
        self.copy_view = match self.copy_view {
            Some(_) => None,
            None => Some(Instant::now()),
        };
        self.sidebar_focus = false;
    }
    fn prefix_key(&mut self, key: KeyEvent) -> Result<()> {
        if let Some(step) = match key.code {
            KeyCode::Char(c) => textsize::Step::key(c),
            _ => None,
        } {
            self.change_text_size(step);
            return Ok(());
        }
        match key.code {
            KeyCode::Char('%') => self.split_editor(Axis::Horizontal)?,
            KeyCode::Char('"') => self.split_editor(Axis::Vertical)?,
            KeyCode::Char('c') => self.open_terminal(None, Some(Axis::Vertical))?,
            KeyCode::Char('C') => self.open_terminal(None, Some(Axis::Horizontal))?,
            KeyCode::Char('a') => self.open_ai(Some(Axis::Horizontal))?,
            KeyCode::Char('A') => self.open_ai(Some(Axis::Vertical))?,
            KeyCode::Char('e') => self.toggle_explorer(),
            KeyCode::Char('s') => {
                if self.sidebar_visible && !self.sidebar_shown {
                    // Hidden for room: show it, and keep it.
                    self.sidebar_pinned = true;
                } else {
                    self.sidebar_visible = !self.sidebar_visible;
                    self.sidebar_pinned = false;
                }
                self.sidebar_focus = false;
            }
            KeyCode::Char('g') => {
                self.sidebar_visible = true;
                self.sidebar_focus = true;
                self.git_focus = true;
            }
            KeyCode::Char('G') => self.git_pane()?,
            KeyCode::Char('v') => self.changes_pane()?,
            KeyCode::Char('i') => self.mention()?,
            KeyCode::Char('I') => self.attach_image()?,
            KeyCode::Char('n') => self.new_conversation()?,
            KeyCode::Char('z') => {
                self.zoom = !self.zoom;
                self.sidebar_focus = false;
            }
            KeyCode::Char('x') => self.close(false)?,
            KeyCode::Char('q') => self.quit(false)?,
            KeyCode::Char('m') => self.toggle_preview()?,
            KeyCode::Char('t') => self.open_picker(),
            KeyCode::Char('M') => self.split_preview()?,
            KeyCode::Char('R') => self.switch_rendered()?,
            KeyCode::Char('?') => self.toggle_help(),
            KeyCode::Char('/') => self.docs("")?,
            KeyCode::Char('[') => self.enter_copy_mode(),
            KeyCode::Char('Z') => self.toggle_copy_view(),
            KeyCode::Char(':') => self.input_start(InputKind::Command),
            KeyCode::Char('o') | KeyCode::Tab => self.cycle(),
            KeyCode::Char('b') => {
                if let Some(Pane::Terminal(t)) = self.panes.get_mut(&self.focused) {
                    t.send(&[2])?;
                }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
                if key.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                self.move_pane(key.code)
            }
            KeyCode::Char('H') => self.move_pane(KeyCode::Left),
            KeyCode::Char('L') => self.move_pane(KeyCode::Right),
            KeyCode::Char('K') => self.move_pane(KeyCode::Up),
            KeyCode::Char('J') => self.move_pane(KeyCode::Down),
            KeyCode::Char(' ') => self.flip_split(),
            KeyCode::Char('d') => self.dock(),
            KeyCode::Char('y') => self.toggle_mouse(),
            KeyCode::Char('r') => {
                self.resizing = true;
                self.zoom = false;
                self.notice("Resize: ← → ↑ ↓ or h j k l · Enter or Esc when done");
            }
            KeyCode::Char('w') if self.visible().len() < 2 => self.notice("Only one pane"),
            KeyCode::Char('w') => {
                self.moving = true;
                self.zoom = false;
                self.notice("Move: ← → ↑ ↓ or h j k l move the pane · Enter or Esc when done");
            }
            KeyCode::Char('D') => self.open_dock_list(),
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    let axis = if matches!(key.code, KeyCode::Left | KeyCode::Right) {
                        Axis::Horizontal
                    } else {
                        Axis::Vertical
                    };
                    let delta = if matches!(key.code, KeyCode::Left | KeyCode::Up) {
                        -5
                    } else {
                        5
                    };
                    self.tiles.resize(self.focused, axis, delta);
                } else {
                    self.move_focus(key.code);
                }
            }
            KeyCode::Char('h') => self.move_focus(KeyCode::Left),
            KeyCode::Char('l') => self.move_focus(KeyCode::Right),
            KeyCode::Char('k') => self.move_focus(KeyCode::Up),
            KeyCode::Char('j') => self.move_focus(KeyCode::Down),
            KeyCode::PageUp | KeyCode::PageDown => {
                if let Some(Pane::Terminal(t)) = self.panes.get_mut(&self.focused) {
                    t.scroll_key(KeyEvent::new(key.code, KeyModifiers::NONE));
                }
            }
            KeyCode::Esc => {}
            _ => self.notice(
                "Ctrl-b: % split · \" stack · c shell below · C beside · a AI · arrows focus · ⇧arrows move · d dock · ? help",
            ),
        }
        Ok(())
    }
    /// Ctrl-e: focus the file explorer, even from the sidebar's Git section;
    /// pressed in the explorer, return to the active pane.
    /// Whether a `width` × `height` window has room for the sidebar, and for its
    /// Git section under the explorer. In a smaller one they hide by themselves, so
    /// the code keeps its room: the sidebar when the panes would have fewer than
    /// [`PANES_BESIDE_SIDEBAR`] columns beside it or the window is under
    /// [`SIDEBAR_ROWS`] rows, the Git section under [`GIT_SECTION_ROWS`] rows. They
    /// come back when it grows. `auto_hide_sidebar = false` keeps them, but for
    /// the sidebar in a window under 70 columns.
    pub fn sidebar_room(&self, width: u16, height: u16) -> (bool, bool) {
        if !self.config.auto_hide_sidebar {
            return (width >= 70, true);
        }
        let sidebar =
            width >= self.config.sidebar_width + PANES_BESIDE_SIDEBAR && height >= SIDEBAR_ROWS;
        (sidebar, height >= GIT_SECTION_ROWS)
    }
    fn toggle_explorer(&mut self) {
        if self.sidebar_focus && !self.git_focus {
            self.sidebar_focus = false;
        } else {
            self.sidebar_visible = true;
            self.sidebar_focus = true;
            self.git_focus = false;
        }
        self.mode = Mode::Normal;
    }
    /// The panes on screen (not docked), in layout order.
    pub fn visible(&self) -> Vec<usize> {
        let mut ids = Vec::new();
        self.tiles.leaves(&mut ids);
        ids.retain(|id| !self.docked.contains(id));
        ids
    }
    /// The number a pane's title shows: its place among the open panes, docked
    /// ones included, in the order they were opened. Closing a pane renumbers the
    /// ones after it, so the numbers always run 1..N.
    pub fn pane_number(&self, id: usize) -> usize {
        self.panes.range(..id).count() + 1
    }
    /// A short name for a pane: the file, the program, GIT or AI.
    pub fn pane_name(&self, id: usize) -> String {
        match self.panes.get(&id) {
            Some(Pane::Editor(b)) | Some(Pane::Preview(Preview { buffer: b, .. })) => {
                workspace::printable(&self.buffers[*b].name())
            }
            Some(Pane::Terminal(t)) => t.title.clone(),
            Some(Pane::Git(_)) => "Git".into(),
            Some(Pane::Changes(_)) => "Changes".into(),
            Some(Pane::Archive(view)) => workspace::printable(
                &view
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            Some(Pane::Hex(view)) => workspace::printable(
                &view
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            Some(Pane::Sheet(view)) => workspace::printable(
                &view
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            Some(Pane::Ai(None)) => "AI launcher".into(),
            Some(Pane::Ai(Some(_))) => "OpenCode · choose a model".into(),
            Some(Pane::Docs(_)) => "Docs".into(),
            None => "?".into(),
        }
    }
    /// Ctrl-b d: hide the focused pane, still running; it waits in the dock (tabs
    /// in the top bar) and comes back to the same place and size.
    fn dock(&mut self) {
        let id = self.focused;
        if self.visible().len() < 2 {
            return self.notice("The last pane on screen stays · open another first");
        }
        if self.copy.as_ref().is_some_and(|c| c.pane == id) {
            self.copy = None;
        }
        self.close_find();
        // Focus the pane that takes over most of its room.
        let room = self
            .rectangles
            .iter()
            .find(|(p, _)| *p == id)
            .map(|(_, r)| *r);
        let area = self
            .rectangles
            .iter()
            .map(|(_, r)| *r)
            .reduce(|a, b| a.union(b));
        self.docked.push(id);
        self.zoom = false;
        let mut after = Vec::new();
        if let Some(area) = area {
            self.tiles.layout(area, &self.docked, &mut after);
        }
        let heir = room.and_then(|room| {
            after
                .iter()
                .max_by_key(|(_, r)| {
                    let shared = r.intersection(room);
                    u32::from(shared.width) * u32::from(shared.height)
                })
                .map(|(p, _)| *p)
        });
        self.focused = heir
            .or_else(|| self.visible().first().copied())
            .unwrap_or(id);
        self.sidebar_focus = false;
        self.mode = Mode::Normal;
        let name = self.pane_name(id);
        self.notice(format!(
            "{name} docked and still running · Ctrl-b D or click its tab to bring it back"
        ));
    }
    /// Bring docked pane number `index` back where it was, and focus it.
    fn undock(&mut self, index: usize) {
        if index >= self.docked.len() {
            return;
        }
        let id = self.docked.remove(index);
        self.focused = id;
        self.zoom = false;
        self.sidebar_focus = false;
        self.mode = Mode::Normal;
        self.close_find();
        let name = self.pane_name(id);
        self.notice(format!("{name} is back"));
    }
    /// Ctrl-b D: the docked panes, to bring one back (or close it).
    fn open_dock_list(&mut self) {
        if self.docked.is_empty() {
            self.notice("Nothing docked · Ctrl-b d docks the focused pane");
        } else {
            self.dock_list = Some(self.docked.len() - 1);
        }
    }
    fn dock_list_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(selected) = self.dock_list else {
            return Ok(());
        };
        let len = self.docked.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.dock_list = Some(selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => {
                self.dock_list = Some((selected + 1).min(len.saturating_sub(1)))
            }
            KeyCode::Enter => {
                self.dock_list = None;
                self.undock(selected);
            }
            KeyCode::Char(c @ '1'..='9') => {
                let index = c as usize - '1' as usize;
                if index < len {
                    self.dock_list = None;
                    self.undock(index);
                }
            }
            KeyCode::Char('x') => {
                let id = self.docked.remove(selected);
                let name = self.pane_name(id);
                self.remember_agent(id);
                self.tiles.remove(id);
                self.panes.remove(&id);
                self.dock_list =
                    (!self.docked.is_empty()).then(|| selected.min(self.docked.len() - 1));
                self.notice(format!("{name} closed"));
            }
            _ => self.dock_list = None,
        }
        Ok(())
    }
    fn cycle(&mut self) {
        let ids = self.visible();
        let index = ids.iter().position(|id| *id == self.focused).unwrap_or(0);
        self.focused = ids[(index + 1) % ids.len()];
        self.sidebar_focus = false;
        self.mode = Mode::Normal;
    }
    /// Ctrl-b arrows: the pane on that side of the focused one, like tmux. A pane
    /// counts only when it lies wholly past that edge and shares some of the edge, so
    /// a wide pane below is never "right"; among several, the nearest, then the one
    /// level with the focused pane's middle.
    fn move_focus(&mut self, direction: KeyCode) {
        if let Some(id) = self.neighbor(direction) {
            self.focused = id;
            self.sidebar_focus = false;
            self.mode = Mode::Normal;
        }
    }
    /// The pane next to the focused one on that side (see [`move_focus`]).
    fn neighbor(&self, direction: KeyCode) -> Option<usize> {
        let &(_, current) = self.rectangles.iter().find(|(id, _)| *id == self.focused)?;
        let span = |start: u16, size: u16| (start as i32, start as i32 + size as i32);
        let (left, right) = span(current.x, current.width);
        let (top, bottom) = span(current.y, current.height);
        let mut best = None;
        for &(id, rect) in &self.rectangles {
            if id == self.focused {
                continue;
            }
            let (x0, x1) = span(rect.x, rect.width);
            let (y0, y1) = span(rect.y, rect.height);
            // Distance past the edge, the shared stretch of edge, and how far the
            // candidate's middle is from ours along that edge.
            let (gap, low, high, middle, ours) = match direction {
                KeyCode::Left => (
                    left - x1,
                    y0.max(top),
                    y1.min(bottom),
                    y0 + y1,
                    top + bottom,
                ),
                KeyCode::Right => (
                    x0 - right,
                    y0.max(top),
                    y1.min(bottom),
                    y0 + y1,
                    top + bottom,
                ),
                KeyCode::Up => (top - y1, x0.max(left), x1.min(right), x0 + x1, left + right),
                _ => (
                    y0 - bottom,
                    x0.max(left),
                    x1.min(right),
                    x0 + x1,
                    left + right,
                ),
            };
            if gap < 0 || low >= high {
                continue;
            }
            let score = (gap, (middle - ours).abs());
            if best.is_none_or(|(_, s)| score < s) {
                best = Some((id, score));
            }
        }
        best.map(|(id, _)| id)
    }
    /// Ctrl-b Shift+arrow (or H J K L): move the focused pane that way. With a pane
    /// on that side, the two trade places; at the edge already, it takes the whole
    /// side of the window (a terminal below two editors moves to a full-height
    /// column on the right).
    fn move_pane(&mut self, direction: KeyCode) {
        if self.visible().len() < 2 {
            return self.notice("Only one pane");
        }
        if self.zoom {
            return self.notice("Ctrl-b z first: the pane is maximized");
        }
        if let Some(other) = self.neighbor(direction) {
            self.tiles.swap(self.focused, other);
        } else {
            let axis = match direction {
                KeyCode::Left | KeyCode::Right => Axis::Horizontal,
                _ => Axis::Vertical,
            };
            let last = matches!(direction, KeyCode::Right | KeyCode::Down);
            if !self.tiles.move_to_side(self.focused, axis, last) {
                return self.notice("Already there");
            }
        }
        self.sidebar_focus = false;
        self.notice(if self.moving {
            "Pane moved · arrows move it on · Enter or Esc when done"
        } else {
            "Pane moved · Ctrl-b Shift+arrows move it on · Ctrl-b Space flips"
        });
    }
    /// Move mode (Ctrl-b w): each arrow (or h j k l) moves the focused pane as
    /// Ctrl-b Shift+arrow does, without Ctrl-b again or Shift. macOS Terminal.app
    /// sends Shift+↑ and Shift+↓ as plain arrows, so this is the way to move panes
    /// up and down there. Any other key ends it and does its usual job.
    fn move_key(&mut self, key: KeyEvent) -> Result<()> {
        let direction = match key.code {
            KeyCode::Left | KeyCode::Char('h') => KeyCode::Left,
            KeyCode::Right | KeyCode::Char('l') => KeyCode::Right,
            KeyCode::Up | KeyCode::Char('k') => KeyCode::Up,
            KeyCode::Down | KeyCode::Char('j') => KeyCode::Down,
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char('w') | KeyCode::Char('q') => {
                self.moving = false;
                self.notice("Moved");
                return Ok(());
            }
            _ => {
                self.moving = false;
                return self.key(key);
            }
        };
        self.move_pane(direction);
        Ok(())
    }
    /// Resize mode (Ctrl-b r): each arrow moves the focused pane's nearest split on
    /// that axis by 5%, without Ctrl-b again; it works where the OS keeps
    /// Ctrl+arrows for itself (macOS switches desktops with them). Any other key
    /// ends it and does its usual job.
    fn resize_key(&mut self, key: KeyEvent) -> Result<()> {
        let (axis, delta) = match key.code {
            KeyCode::Left | KeyCode::Char('h') => (Axis::Horizontal, -5),
            KeyCode::Right | KeyCode::Char('l') => (Axis::Horizontal, 5),
            KeyCode::Up | KeyCode::Char('k') => (Axis::Vertical, -5),
            KeyCode::Down | KeyCode::Char('j') => (Axis::Vertical, 5),
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char('r') | KeyCode::Char('q') => {
                self.resizing = false;
                self.notice("Resized");
                return Ok(());
            }
            _ => {
                self.resizing = false;
                return self.key(key);
            }
        };
        if !self.tiles.resize(self.focused, axis, delta) {
            self.notice(match axis {
                Axis::Horizontal => "No side-by-side split here · ↑ ↓ resize stacked ones",
                Axis::Vertical => "No stacked split here · ← → resize side-by-side ones",
            });
        }
        Ok(())
    }
    /// Ctrl-b Space: turn the focused pane's split between side by side and stacked.
    fn flip_split(&mut self) {
        if self.tiles.flip(self.focused) {
            self.zoom = false;
            self.notice("Split flipped");
        } else {
            self.notice("Only one pane");
        }
    }
    fn sidebar_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if !self.git_focus {
            if ctrl && key.code == KeyCode::Char('f') {
                if self.explorer_search.is_none() {
                    self.explorer_search = Some(search::Search::new(String::new()));
                }
                return Ok(());
            }
            if self.explorer_search.is_some() {
                return self.explorer_search_key(key);
            }
        }
        if key.code == KeyCode::Tab {
            self.git_focus = !self.git_focus;
            return Ok(());
        }
        // PgUp / PgDn (Fn-↑/↓ on a Mac) move a few entries, Home / End to either end.
        let step = match key.code {
            KeyCode::Up | KeyCode::Char('k') => Some(-1),
            KeyCode::Down | KeyCode::Char('j') => Some(1),
            KeyCode::PageUp => Some(-SIDEBAR_PAGE),
            KeyCode::PageDown => Some(SIDEBAR_PAGE),
            KeyCode::Home => Some(isize::MIN / 2),
            KeyCode::End => Some(isize::MAX / 2),
            _ => None,
        };
        if let Some(step) = step {
            if self.git_focus {
                let last = self.git.changes.len().saturating_sub(1);
                self.git_selected = self.git_selected.saturating_add_signed(step).min(last);
            } else {
                self.tree.down(step);
            }
            self.peek_selected();
            return Ok(());
        }
        // Enter opens the selected file in the editor, Ctrl-o beside it.
        let beside = opens_beside(&key);
        let how = if beside { Open::Beside } else { Open::Replace };
        if self.git_focus {
            match key.code {
                KeyCode::Enter | KeyCode::Char('o') if key.code == KeyCode::Enter || beside => {
                    if let Some((_, path)) = self.git.changes.get(self.git_selected) {
                        let path = self.root.join(path);
                        self.open_file(&path, how)?;
                    }
                }
                KeyCode::Esc => self.sidebar_focus = false,
                KeyCode::Char(':') => self.input_start(InputKind::Command),
                _ => {}
            }
            return Ok(());
        }
        let path = match key.code {
            KeyCode::Left | KeyCode::Char('h') => {
                self.tree.left()?;
                None
            }
            KeyCode::Right | KeyCode::Char('l') => self.tree.right()?,
            KeyCode::Enter => self.tree.activate()?,
            KeyCode::Char('o') if beside => self.tree.activate()?,
            KeyCode::Char(' ') => {
                self.tree.toggle()?;
                None
            }
            KeyCode::Char('c') => {
                self.tree.collapse_all()?;
                None
            }
            KeyCode::Char('E') => {
                self.tree.expand_all()?;
                None
            }
            KeyCode::Char('r') => {
                self.tree.refresh()?;
                self.notice("File tree refreshed");
                None
            }
            KeyCode::Char('n') => {
                self.input = Some(Input {
                    kind: InputKind::Command,
                    text: "e ".into(),
                });
                None
            }
            KeyCode::Esc => {
                self.sidebar_focus = false;
                None
            }
            KeyCode::Char(':') => {
                self.input_start(InputKind::Command);
                None
            }
            _ => None,
        };
        if let Some(path) = path {
            self.open_file(&path, how)?;
        }
        Ok(())
    }
    fn insert_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.menu.is_some() {
            match key.code {
                KeyCode::Up | KeyCode::Char('p') if key.code == KeyCode::Up || ctrl => {
                    self.menu_move(-1);
                    return Ok(());
                }
                KeyCode::Down | KeyCode::Char('n') if key.code == KeyCode::Down || ctrl => {
                    self.menu_move(1);
                    return Ok(());
                }
                KeyCode::Tab => {
                    self.menu_accept();
                    return Ok(());
                }
                // Enter takes the suggestion, unless it popped up by itself and none
                // was picked, or the word is already typed out: then it's a new line.
                KeyCode::Enter
                    if !self.menu_typed_out()
                        && self.menu.as_ref().is_some_and(|m| !m.auto || m.picked) =>
                {
                    self.menu_accept();
                    return Ok(());
                }
                KeyCode::Enter => self.menu = None,
                KeyCode::Esc => {
                    self.menu = None;
                    return Ok(());
                }
                _ => {}
            }
        }
        // Ctrl-Space, or Ctrl-n as in Vim: macOS (and Linux input methods like fcitx)
        // can take Ctrl-Space for switching keyboard languages.
        if ctrl && matches!(key.code, KeyCode::Char(' ' | '@' | 'n')) {
            let ready = self.buffer_id().is_some_and(|id| self.lsp.ready(id));
            if ready {
                self.asked_by_typing = false;
                return self.lsp_request(lsp::Kind::Completion);
            }
            if !self.suggest_words(true, false) {
                self.notice("No completions");
            }
            return Ok(());
        }
        let typed = match key.code {
            KeyCode::Char(c) if !ctrl => Some(c),
            _ => None,
        };
        // In a note, Tab moves through a table's cells and nests a list item.
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            let back = key.code == KeyCode::BackTab;
            if let Some(id) = self.buffer_id() {
                if self.table_tab(id, back) || self.list_tab(id, back) {
                    return Ok(());
                }
            }
        }
        self.insert_edit(key)?;
        if self.menu.is_some() {
            self.menu_filter();
        }
        if let (Some('/'), Some(id), None) = (typed, self.buffer_id(), &self.menu) {
            if self.blocks_menu(id) {
                return Ok(());
            }
        }
        if let (Some(c), Some(id), None) = (typed, self.buffer_id(), &self.menu) {
            if (c == '`' || c == '~') && self.languages_menu(id) {
                return Ok(());
            }
            if c == '(' && self.paths_menu(id) {
                return Ok(());
            }
        }
        if let (Some(c), Some(id)) = (typed, self.buffer_id()) {
            // In a string or a comment, suggestions only come when asked (Ctrl-Space).
            if self.in_string_or_comment(id) {
                if self.menu.as_ref().is_some_and(|m| m.auto) {
                    self.menu = None;
                }
            } else if self.menu.is_none() && self.lsp.is_trigger(id, c) {
                self.asked_by_typing = false;
                let _ = self.lsp_request(lsp::Kind::Completion);
            } else if self.menu.is_none() && self.config.autocomplete && is_word(c) {
                self.autocomplete(id);
            }
        }
        Ok(())
    }
    /// A `/` just typed in a note, at the start of its text or after a space (not in
    /// code): the menu of blocks to write, as in Notion. True when it opened.
    fn blocks_menu(&mut self, id: usize) -> bool {
        let b = &self.buffers[id];
        if language::Lang::of(b) != language::Lang::Markdown || b.col == 0 {
            return false;
        }
        let line = b.line(b.row);
        if !crate::notes::opens_menu(&line, b.col - 1) {
            return false;
        }
        let text = b.text.to_string();
        if crate::notes::fence_at(text.lines(), b.row).is_some() {
            return false;
        }
        let items: Vec<lsp::Completion> = crate::notes::BLOCKS
            .iter()
            .map(|block| {
                lsp::Completion::found_by(
                    block.label,
                    block.detail,
                    &format!("{} {}", block.label, block.words),
                )
            })
            .collect();
        self.menu = Some(Menu {
            shown: (0..items.len()).collect(),
            items,
            selected: 0,
            buffer: id,
            row: b.row,
            start: b.col,
            auto: false,
            picked: false,
            kind: MenuKind::Blocks,
        });
        true
    }
    /// A note's code block just opened (```): the languages to write after it, the
    /// note's own first. True when the menu opened.
    fn languages_menu(&mut self, id: usize) -> bool {
        let b = &self.buffers[id];
        if language::Lang::of(b) != language::Lang::Markdown {
            return false;
        }
        let line = b.line(b.row);
        let before: String = line.chars().take(b.col).collect();
        let mark = before.trim_start();
        let fence =
            mark.len() >= 3 && (mark.chars().all(|c| c == '`') || mark.chars().all(|c| c == '~'));
        if !fence || line.chars().count() != b.col {
            return false;
        }
        let text = b.text.to_string();
        if crate::notes::fence_at(text.lines(), b.row).map(|(open, _)| open) != Some(b.row) {
            return false;
        }
        let used = crate::notes::used_languages(&text);
        let items: Vec<lsp::Completion> = crate::notes::languages(&used)
            .into_iter()
            .map(|(language, what)| lsp::Completion::word(&language, what))
            .collect();
        self.menu = Some(Menu {
            shown: (0..items.len()).collect(),
            items,
            selected: 0,
            buffer: id,
            row: b.row,
            start: b.col,
            auto: true,
            picked: false,
            kind: MenuKind::Languages,
        });
        true
    }
    /// The language picked for a code block: written after its fence, the closing
    /// fence added when there's none, and the cursor on the block's first line.
    fn write_language(&mut self, menu: &Menu, language: &str) {
        let b = &mut self.buffers[menu.buffer];
        let start = b.char_index(menu.row, menu.start);
        let end = b.index();
        b.replace(start, end, language);
        let line = b.line(menu.row);
        let indent: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let fence: String = line
            .trim_start()
            .chars()
            .take_while(|c| *c == '`' || *c == '~')
            .collect();
        let text = b.text.to_string();
        let lines: Vec<&str> = text.split('\n').collect();
        if crate::notes::unclosed(&lines, menu.row) {
            let end = b.char_index(menu.row, b.line_len(menu.row));
            b.set_index(end);
            b.insert(&format!("\n{indent}\n{indent}{fence}"));
        }
        b.row = menu.row + 1;
        b.col = b.line_len(b.row).min(indent.chars().count());
        b.clamp();
    }
    /// A note's link just given its target's `(` (`[text](`): the project's files,
    /// as written from the note's folder (notes first), and its own `#headings`.
    fn paths_menu(&mut self, id: usize) -> bool {
        let b = &self.buffers[id];
        if language::Lang::of(b) != language::Lang::Markdown || b.col < 2 {
            return false;
        }
        let line: Vec<char> = b.line(b.row).chars().collect();
        if line.get(b.col - 1) != Some(&'(') || line.get(b.col - 2) != Some(&']') {
            return false;
        }
        let root = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        let Some(note_dir) = b
            .path
            .as_deref()
            .and_then(Path::parent)
            .map(|d| d.canonicalize().unwrap_or_else(|_| d.to_path_buf()))
        else {
            return false;
        };
        let text = b.text.to_string();
        let row = b.row;
        let start = b.col;
        if self.known_files.is_empty() {
            self.known_files = crate::finder::project_files(&self.root);
        }
        let mut items: Vec<lsp::Completion> = crate::notes::headings(&text)
            .into_iter()
            .map(|(_, title)| {
                let anchor = format!("#{}", crate::notes::anchor(&title));
                lsp::Completion::found_by(&anchor, "heading here", &format!("{anchor} {title}"))
            })
            .collect();
        items.extend(
            crate::notes::link_targets(&root, &note_dir, &self.known_files)
                .into_iter()
                .take(2_000)
                .map(|(path, what)| lsp::Completion::word(&path, what)),
        );
        if items.is_empty() {
            return false;
        }
        self.menu = Some(Menu {
            shown: (0..items.len()).collect(),
            items,
            selected: 0,
            buffer: id,
            row,
            start,
            auto: false,
            picked: false,
            kind: MenuKind::Paths,
        });
        // Headings come after a `#`; the files first.
        self.menu_filter();
        true
    }
    /// Tab in a note's table: to the next cell (Shift-Tab the one before), the
    /// table lined up as it goes; past its last cell, a new row. True when the
    /// cursor was in a table.
    fn table_tab(&mut self, id: usize, back: bool) -> bool {
        let b = &self.buffers[id];
        if language::Lang::of(b) != language::Lang::Markdown {
            return false;
        }
        let text = b.text.to_string();
        let lines: Vec<&str> = text.split('\n').collect();
        let Some((first, last)) = crate::notes::table_at(&lines, b.row) else {
            return false;
        };
        let mut rows: Vec<String> = lines[first..=last].iter().map(|l| l.to_string()).collect();
        let columns = crate::notes::columns(&rows[0]).max(1);
        let mut row = b.row - first;
        let mut cell = crate::notes::cell_of(&rows[row], b.col).min(columns - 1);
        // The `| --- |` line is stepped over.
        match (back, row) {
            (false, 1) => (row, cell) = (2, 0),
            (true, 1) => (row, cell) = (0, columns - 1),
            (false, _) if cell + 1 < columns => cell += 1,
            (false, _) => (row, cell) = (if row == 0 { 2 } else { row + 1 }, 0),
            (true, _) if cell > 0 => cell -= 1,
            (true, 0) => {}
            (true, _) => (row, cell) = (if row == 2 { 0 } else { row - 1 }, columns - 1),
        }
        if row >= rows.len() {
            rows.push(crate::notes::empty_row(&rows[0]));
        }
        let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
        let lined = crate::notes::format_table(&refs);
        let b = &mut self.buffers[id];
        let start = b.char_index(first, 0);
        let end = b.char_index(last, b.line_len(last));
        b.replace(start, end, &lined.join("\n"));
        b.row = first + row;
        b.col = crate::notes::cell_start(&lined[row], cell);
        b.clamp();
        true
    }
    /// Tab on a note's list item nests it under the one above (Shift-Tab takes it
    /// back out a level), wherever the cursor is in it. True when it did.
    fn list_tab(&mut self, id: usize, back: bool) -> bool {
        let b = &self.buffers[id];
        if language::Lang::of(b) != language::Lang::Markdown {
            return false;
        }
        let line = b.line(b.row);
        let Some(own) = crate::notes::nests_by(&line) else {
            return false;
        };
        let indent = |l: &str| l.chars().take_while(|c| *c == ' ').count();
        let here = indent(&line);
        // The list item above at a lower level, and the one just above.
        let above: Vec<String> = (0..b.row)
            .rev()
            .map(|r| b.line(r))
            .take_while(|l| !l.trim().is_empty())
            .collect();
        if back && here == 0 {
            return false;
        }
        let target = if back {
            above
                .iter()
                .find(|l| crate::notes::nests_by(l).is_some() && indent(l) < here)
                .map_or(0, |l| indent(l))
        } else {
            // As far as the text of the item above starts: under it.
            here + above
                .first()
                .and_then(|l| crate::notes::nests_by(l))
                .unwrap_or(own)
        };
        let b = &mut self.buffers[id];
        let (row, col) = (b.row, b.col);
        let start = b.char_index(row, 0);
        b.replace(start, start + here, &" ".repeat(target));
        b.row = row;
        b.col = (col + target).saturating_sub(here);
        b.clamp();
        true
    }
    /// The block picked from a note's `/` menu, written in place of the `/` and
    /// what was typed after it.
    fn write_block(&mut self, menu: &Menu, label: &str) {
        let Some(block) = crate::notes::block(label) else {
            return;
        };
        use crate::notes::Insert;
        let today = match block.insert {
            Insert::Date => crate::notes::today(),
            _ => String::new(),
        };
        let contents = match block.insert {
            Insert::Contents => crate::notes::contents(&self.buffers[menu.buffer].text.to_string()),
            _ => String::new(),
        };
        if block.insert == Insert::Contents && contents.is_empty() {
            self.notice("No headings in this note yet: a table of contents links to them");
            return;
        }
        let b = &mut self.buffers[menu.buffer];
        let line = b.line(menu.row);
        let slash = menu.start.saturating_sub(1);
        let edit = crate::notes::apply(block, &line, slash, b.col, &today, &contents);
        let start = b.char_index(menu.row, edit.from);
        let end = b.char_index(menu.row, edit.to);
        b.replace(start, end, &edit.text);
        b.set_index(start + edit.cursor);
        if block.label == "Code block" {
            self.languages_menu(menu.buffer);
        }
    }
    /// The word being typed before the cursor: (start column, text).
    fn typed_word(&self, id: usize) -> (usize, String) {
        let b = &self.buffers[id];
        let line: Vec<char> = b.line(b.row).chars().collect();
        let col = b.col.min(line.len());
        let mut start = col;
        while start > 0 && is_word(line[start - 1]) {
            start -= 1;
        }
        (start, line[start..col].iter().collect())
    }
    /// After two letters of a word: ask the language server once for this word, or
    /// without one, suggest keywords and words from your files.
    /// Whether the cursor of buffer `id` is inside a string or a comment.
    fn in_string_or_comment(&mut self, id: usize) -> bool {
        let b = &self.buffers[id];
        self.syntax.in_string_or_comment(id, b, b.row, b.col)
    }
    fn autocomplete(&mut self, id: usize) {
        let (start, word) = self.typed_word(id);
        if word.chars().count() < 2 || word.starts_with(|c: char| c.is_ascii_digit()) {
            return;
        }
        if self.lsp.ready(id) {
            let here = (id, self.buffers[id].row, start);
            if self.asked != Some(here) {
                self.asked = Some(here);
                self.asked_by_typing = true;
                let _ = self.lsp_request(lsp::Kind::Completion);
            }
            return;
        }
        self.suggest_words(false, true);
    }
    /// Keywords and words from the open files of this language that start with the
    /// word being typed. False when there are none.
    fn suggest_words(&mut self, any_length: bool, auto: bool) -> bool {
        let Some(id) = self.buffer_id() else {
            return false;
        };
        let (start, word) = self.typed_word(id);
        if word.is_empty() && !any_length {
            return false;
        }
        let mut lang = language::Lang::of(&self.buffers[id]);
        let mut texts: Vec<String> = Vec::new();
        // In a note's code block: its language's keywords, and the words of the
        // note and of your files in that language.
        if lang == language::Lang::Markdown {
            let b = &self.buffers[id];
            let note = b.text.slice(..b.text.len_chars().min(400_000)).to_string();
            if let Some((_, label)) = crate::notes::fence_at(note.lines(), b.row) {
                let code = crate::notes::language_of(&label);
                if code != language::Lang::Plain {
                    lang = code;
                    texts.push(note);
                }
            }
        }
        texts.extend(
            self.buffers
                .iter()
                .filter(|b| language::Lang::of(b) == lang)
                .map(|b| b.text.slice(..b.text.len_chars().min(400_000)).to_string()),
        );
        let items: Vec<lsp::Completion> = language::suggestions(lang, &texts, &word)
            .into_iter()
            .map(|(label, detail)| lsp::Completion::word(&label, detail))
            .collect();
        if items.is_empty() {
            return false;
        }
        self.menu = Some(Menu {
            shown: (0..items.len()).collect(),
            items,
            selected: 0,
            buffer: id,
            row: self.buffers[id].row,
            start,
            auto,
            picked: false,
            kind: MenuKind::Words,
        });
        self.menu_filter();
        self.menu.is_some()
    }
    /// Whether the selected suggestion is exactly what's already typed.
    fn menu_typed_out(&self) -> bool {
        let Some(menu) = &self.menu else {
            return false;
        };
        let b = &self.buffers[menu.buffer];
        let typed: String = b
            .line(menu.row)
            .chars()
            .skip(menu.start)
            .take(b.col.saturating_sub(menu.start))
            .collect();
        menu.shown
            .get(menu.selected)
            .is_some_and(|&i| menu.items[i].insert == typed)
    }
    fn insert_edit(&mut self, key: KeyEvent) -> Result<()> {
        let width = self.config.tab_width;
        let typing = language::Typing {
            auto_pairs: self.config.auto_pairs,
            smart_indent: self.config.smart_indent,
        };
        let Some(buffer) = self.active_buffer() else {
            return Ok(());
        };
        let rules = language::Rules::new(buffer, width);
        match key.code {
            KeyCode::Esc => {
                buffer.end_group();
                self.mode = Mode::Normal;
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                language::type_char(buffer, &rules, c, typing)
            }
            KeyCode::Enter if typing.smart_indent => language::enter(buffer, &rules),
            KeyCode::Enter => buffer.newline(),
            KeyCode::Tab => language::tab(buffer, &rules),
            KeyCode::BackTab => language::dedent(buffer, &rules),
            KeyCode::Backspace => language::backspace(buffer, &rules, typing),
            KeyCode::Delete => buffer.delete_char(),
            KeyCode::Left => {
                buffer.end_group();
                buffer.move_by(-1, 0);
            }
            KeyCode::Right => {
                buffer.end_group();
                buffer.move_by(1, 0);
            }
            KeyCode::Up => {
                buffer.end_group();
                buffer.move_by(0, -1);
            }
            KeyCode::Down => {
                buffer.end_group();
                buffer.move_by(0, 1);
            }
            KeyCode::Home => buffer.home(),
            KeyCode::End => buffer.end(),
            KeyCode::PageUp => buffer.move_by(0, -20),
            KeyCode::PageDown => buffer.move_by(0, 20),
            _ => {}
        }
        Ok(())
    }
    fn normal_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Char(':') {
            self.input_start(InputKind::Command);
            return Ok(());
        }
        if key.code == KeyCode::Char('/') {
            self.input_start(InputKind::Search);
            return Ok(());
        }
        if key.code == KeyCode::Tab {
            self.next_buffer(false);
            return Ok(());
        }
        if key.code == KeyCode::BackTab {
            self.next_buffer(true);
            return Ok(());
        }
        if key.code == KeyCode::Esc {
            self.pending = None;
            self.count.clear();
            return Ok(());
        }
        if let KeyCode::Char(c) = key.code {
            if c.is_ascii_digit() && (c != '0' || !self.count.is_empty()) && !ctrl {
                if self.count.len() < 6 {
                    self.count.push(c);
                }
                // Relative numbers show distances; say how to use the one typed.
                if self.config.relative_numbers {
                    let n = &self.count;
                    let reach = |verb: &str, typed: &str| {
                        format!("{typed}{n} · j: {verb} this line and {n} below · k: and {n} above")
                    };
                    self.notice(match self.pending {
                        Some('d') => reach("deletes", "d"),
                        Some('y') => reach("copies", "y"),
                        Some(COMMENT_LINES) => reach("comments", "gc"),
                        _ => format!(
                            "{n} · j/↓/Enter: {n} lines down · k/↑/-: {n} lines up · G: line {n}"
                        ),
                    });
                }
                return Ok(());
            }
        }
        let count = self.count.parse::<usize>().unwrap_or(1).clamp(1, 100_000);
        let has_count = !self.count.is_empty();
        self.count.clear();
        let pending = self.pending.take();
        let Some(id) = self.buffer_id() else {
            return Ok(());
        };
        let smart = self.config.smart_indent;
        let rules = language::Rules::new(&self.buffers[id], self.config.tab_width);
        let b = &mut self.buffers[id];
        if ctrl {
            match key.code {
                KeyCode::Char('r') => b.undo(true),
                KeyCode::Char('o') => return self.jump_back(),
                KeyCode::Char('d') => b.move_by(0, 15),
                KeyCode::Char('u') => b.move_by(0, -15),
                _ => {}
            }
            return Ok(());
        }
        if let Some(pending) = pending {
            match (pending, key.code) {
                ('g', KeyCode::Char('g')) => b.goto(if has_count { count } else { 1 }),
                // gc waits for a second c: gcc comments the line out (3gcc three).
                ('g', KeyCode::Char('c')) => {
                    self.pending = Some(COMMENT_LINES);
                    if has_count {
                        self.count = count.to_string();
                    }
                }
                (COMMENT_LINES, KeyCode::Char('c')) => {
                    let first = b.row;
                    return self.toggle_comment_lines(first, first + count - 1);
                }
                // gc3j / gc3k: this line and the 3 below or above it.
                (COMMENT_LINES, code) if is_line_motion(code) => {
                    let (first, last) = line_reach(b.row, count, b.lines(), code);
                    return self.toggle_comment_lines(first, last);
                }
                // d3j / y3k: this line and the 3 below or above it, as far as the
                // relative numbers show; past the end, the lines that are left.
                ('d', code) if is_line_motion(code) => {
                    let (first, last) = line_reach(b.row, count, b.lines(), code);
                    b.row = first;
                    let lines = b.delete_lines(last - first + 1);
                    let n = lines.lines().count();
                    self.clipboard.copy(lines, true);
                    if n > 1 {
                        self.notice(format!("{n} lines deleted · u undoes, p pastes them"));
                    }
                }
                ('y', code) if is_line_motion(code) => {
                    let (first, last) = line_reach(b.row, count, b.lines(), code);
                    let row = b.row;
                    b.row = first;
                    let (start, end) = b.line_span(last - first + 1);
                    let mut lines = b.slice(start, end);
                    if !lines.ends_with('\n') {
                        lines.push('\n');
                    }
                    // Like Vim, the cursor goes to the top of what was copied.
                    b.row = row.min(first);
                    b.clamp();
                    let n = lines.lines().count();
                    self.clipboard.copy(lines, true);
                    self.notice(format!("{n} lines copied · p pastes below, P above"));
                }
                ('g', KeyCode::Char('d')) => return self.lsp_request(lsp::Kind::Definition),
                (']', KeyCode::Char('d')) => self.next_diagnostic(false),
                ('[', KeyCode::Char('d')) => self.next_diagnostic(true),
                (']', KeyCode::Char('c')) => self.next_change(false),
                ('[', KeyCode::Char('c')) => self.next_change(true),
                // 17dd / 17yy: that many lines from the cursor's, like Vim.
                ('d', KeyCode::Char('d')) => {
                    let lines = b.delete_lines(count);
                    let n = lines.lines().count();
                    self.clipboard.copy(lines, true);
                    if n > 1 {
                        self.notice(format!("{n} lines deleted · u undoes, p pastes them"));
                    }
                }
                ('y', KeyCode::Char('y')) => {
                    let (start, end) = b.line_span(count);
                    let mut lines = b.slice(start, end);
                    if !lines.ends_with('\n') {
                        lines.push('\n');
                    }
                    let n = lines.lines().count();
                    self.clipboard.copy(lines, true);
                    self.notice(match n {
                        1 => "Line copied · p pastes below, P above".into(),
                        n => format!("{n} lines copied · p pastes below, P above"),
                    });
                }
                _ => {}
            }
            return Ok(());
        }
        match key.code {
            KeyCode::Char('h') | KeyCode::Left => b.move_by(-(count as isize), 0),
            KeyCode::Char('l') | KeyCode::Right => b.move_by(count as isize, 0),
            KeyCode::Char('j') | KeyCode::Down => b.move_by(0, count as isize),
            KeyCode::Char('k') | KeyCode::Up => b.move_by(0, -(count as isize)),
            KeyCode::Char('w') => {
                for _ in 0..count {
                    b.word(false);
                }
            }
            KeyCode::Char('b') => {
                for _ in 0..count {
                    b.word(true);
                }
            }
            KeyCode::Char('0') | KeyCode::Home => b.home(),
            KeyCode::Char('$') | KeyCode::End => b.end(),
            KeyCode::Char('^') => {
                b.col = b
                    .line(b.row)
                    .chars()
                    .take_while(|c| c.is_whitespace())
                    .count()
            }
            KeyCode::Char('G') => b.goto(if has_count { count } else { b.lines() }),
            // Vim's relative jumps: 15<Enter> / 15+ down, 15- up, to the first non-blank.
            KeyCode::Enter | KeyCode::Char('+') | KeyCode::Char('-') => {
                let up = key.code == KeyCode::Char('-');
                b.move_by(
                    0,
                    if up {
                        -(count as isize)
                    } else {
                        count as isize
                    },
                );
                b.col = b
                    .line(b.row)
                    .chars()
                    .take_while(|c| c.is_whitespace())
                    .count();
            }
            KeyCode::Char('K') => return self.lsp_request(lsp::Kind::Hover),
            KeyCode::Char('g')
            | KeyCode::Char('d')
            | KeyCode::Char('y')
            | KeyCode::Char('[')
            | KeyCode::Char(']') => {
                if let KeyCode::Char(c) = key.code {
                    self.pending = Some(c);
                    if has_count {
                        self.count = count.to_string();
                    }
                }
            }
            KeyCode::Char('i') => {
                b.end_group();
                self.mode = Mode::Insert;
            }
            KeyCode::Char('a') => {
                b.move_by(1, 0);
                b.end_group();
                self.mode = Mode::Insert;
            }
            KeyCode::Char('A') => {
                b.end();
                b.end_group();
                self.mode = Mode::Insert;
            }
            KeyCode::Char('I') => {
                b.home();
                b.end_group();
                self.mode = Mode::Insert;
            }
            KeyCode::Char('o') if smart => {
                language::open_line(b, &rules, false);
                self.mode = Mode::Insert;
            }
            KeyCode::Char('o') => {
                b.open_line(false);
                self.mode = Mode::Insert;
            }
            KeyCode::Char('O') => {
                b.open_line(true);
                self.mode = Mode::Insert;
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                for _ in 0..count.min(b.line_len(b.row).saturating_sub(b.col)) {
                    b.delete_char();
                }
            }
            KeyCode::Char('D') => b.delete_to_end(),
            KeyCode::Char('C') => {
                b.delete_to_end();
                self.mode = Mode::Insert;
            }
            KeyCode::Char('p') => return self.paste(false),
            KeyCode::Char('P') => return self.paste(true),
            KeyCode::Char('v') => self.start_visual(Mode::Visual),
            KeyCode::Char('V') => self.start_visual(Mode::VisualLine),
            KeyCode::Char('u') => b.undo(false),
            KeyCode::Char('n') => self.find_next(id, false, "No match"),
            KeyCode::Char('N') => self.find_next(id, true, "No match"),
            KeyCode::PageUp => b.move_by(0, -20),
            KeyCode::PageDown => b.move_by(0, 20),
            _ => {}
        }
        Ok(())
    }
    /// `:format`: JSON is laid out by Raido itself, other files by their language
    /// server. Invalid JSON is left as it is, the cursor put where it goes wrong.
    fn format(&mut self) -> Result<()> {
        let id = self.buffer_id().context("Focus an editor")?;
        if !is_json(&self.buffers[id]) {
            return self.lsp_request(lsp::Kind::Format);
        }
        match self.format_json(id) {
            Ok(true) => self.notice("Formatted as JSON · u undoes"),
            Ok(false) => self.notice("Already formatted"),
            Err(error) => {
                let b = &mut self.buffers[id];
                b.goto(error.line);
                b.col = error.column - 1;
                b.clamp();
                bail!("Not formatted: {error}");
            }
        }
        Ok(())
    }
    /// Lay out JSON buffer `id` one value per line, indented as the file is (else by
    /// `tab_width`), as one undo step with the cursor on the same character. False
    /// when it already was.
    fn format_json(&mut self, id: usize) -> std::result::Result<bool, crate::json::Invalid> {
        let b = &self.buffers[id];
        let unit = crate::language::Rules::new(b, self.config.tab_width).unit;
        let eol = if b.crlf { "\r\n" } else { "\n" };
        let text = b.text.to_string();
        let pretty = crate::json::pretty(&text, &unit, eol)?;
        if pretty == text {
            return Ok(false);
        }
        let cursor = crate::json::same_place(&text, &pretty, b.index());
        let b = &mut self.buffers[id];
        b.apply_edits(vec![(0, b.text.len_chars(), pretty)]);
        b.set_index(cursor);
        Ok(true)
    }
    fn lsp_request(&mut self, kind: lsp::Kind) -> Result<()> {
        let id = self.buffer_id().context("Focus an editor")?;
        self.lsp
            .request(kind, id, &self.buffers[id], self.config.tab_width)?;
        if kind == lsp::Kind::Format {
            self.notice("Formatting…");
        }
        Ok(())
    }
    fn lsp_event(&mut self, event: lsp::Event) {
        match event {
            lsp::Event::Notice(text) => self.notice(text),
            lsp::Event::Error(text) => self.fail(text),
            lsp::Event::Hover(text) => self.hover = Some(text),
            // The import a completion needs, asked for once it was accepted: added
            // with the cursor kept on its text.
            lsp::Event::Imports { buffer, edits } => {
                let Some(b) = self.buffers.get_mut(buffer) else {
                    return;
                };
                let cursor = b.index();
                let shift: isize = edits.iter().filter(|e| e.1 <= cursor).map(grows).sum();
                b.apply_edits(edits.clone());
                b.set_index(cursor.saturating_add_signed(shift));
                self.notice_imports(&edits);
            }
            lsp::Event::Definition {
                path,
                line,
                character,
                utf32,
            } => {
                let Some(id) = self.buffer_id() else {
                    return;
                };
                let b = &self.buffers[id];
                let here = (b.path.clone(), b.row, b.col);
                if let Err(error) = self.open_file(&path, Open::Here) {
                    return self.fail(error);
                }
                if let (Some(path), row, col) = here {
                    self.jumps.push((path, row, col));
                }
                if let Some(b) = self.active_buffer() {
                    b.row = line.min(b.lines() - 1);
                    b.col = lsp::decode(&b.line(b.row), character, utf32);
                    b.scroll = b.row.saturating_sub(5);
                }
                self.notice("Jumped to definition · Ctrl-o returns");
            }
            lsp::Event::Completion { buffer, row, items } => {
                let Some(b) = self.buffers.get(buffer) else {
                    return;
                };
                if self.mode != Mode::Insert || self.buffer_id() != Some(buffer) || b.row != row {
                    return;
                }
                // The word before the cursor now.
                let line: Vec<char> = b.line(row).chars().collect();
                let col = b.col.min(line.len());
                let mut start = col;
                while start > 0 && (line[start - 1].is_alphanumeric() || line[start - 1] == '_') {
                    start -= 1;
                }
                // Asked for by typing a word: only for that word, while it's still being
                // typed (a late answer after a space or a bracket is for nothing on
                // screen any more), and never inside a string or a comment.
                let typing = self.asked_by_typing;
                if typing
                    && (self.asked != Some((buffer, row, start))
                        || start == col
                        || self.in_string_or_comment(buffer))
                {
                    return;
                }
                if items.is_empty() {
                    // Nothing from the server: words from your files, quietly when
                    // it was asked for while typing.
                    if !self.suggest_words(false, typing) && !typing {
                        self.notice("No completions");
                    }
                    return;
                }
                self.menu = Some(Menu {
                    shown: (0..items.len()).collect(),
                    items,
                    selected: 0,
                    buffer,
                    row,
                    start,
                    auto: typing,
                    picked: false,
                    kind: MenuKind::Words,
                });
                self.menu_filter();
            }
            // Asked for on save, which applies them itself; a late answer is dropped.
            lsp::Event::Organized { .. } => {}
            lsp::Event::Format { buffer, edits } => {
                let count = edits.len();
                if let Some(b) = self.buffers.get_mut(buffer) {
                    b.apply_edits(edits);
                }
                self.notice(if count == 0 {
                    "Already formatted".to_string()
                } else {
                    format!(
                        "Formatted · {count} edit{}",
                        if count == 1 { "" } else { "s" }
                    )
                });
            }
        }
    }
    /// Narrow the completion menu to what has been typed since it opened.
    fn menu_filter(&mut self) {
        let focused = self.buffer_id();
        let Some(menu) = &mut self.menu else {
            return;
        };
        let b = &self.buffers[menu.buffer];
        if focused != Some(menu.buffer) || b.row != menu.row || b.col < menu.start {
            self.menu = None;
            return;
        }
        let prefix: String = b
            .line(b.row)
            .chars()
            .skip(menu.start)
            .take(b.col - menu.start)
            .collect();
        let fits = |c: char| match menu.kind {
            MenuKind::Words => c.is_alphanumeric() || c == '_',
            MenuKind::Blocks => c.is_alphanumeric() || c == '_' || c == '-',
            MenuKind::Languages => c.is_alphanumeric() || "+#-_.".contains(c),
            MenuKind::Paths => !c.is_whitespace() && !"()[]<>".contains(c),
        };
        if !prefix.chars().all(fits) {
            self.menu = None;
            return;
        }
        // A link's target matches anywhere in its path: `cat` finds `../img/cat.png`.
        let lower = prefix.to_lowercase();
        menu.shown = (0..menu.items.len())
            .filter(|&i| match menu.kind {
                MenuKind::Paths => menu.items[i].label.to_lowercase().contains(&lower),
                _ => menu.items[i].matches(&prefix),
            })
            .collect();
        // A link's headings only after its `#`, its files only before.
        if menu.kind == MenuKind::Paths {
            let anchor = prefix.starts_with('#');
            menu.shown
                .retain(|&i| menu.items[i].label.starts_with('#') == anchor);
        }
        // Those whose name starts with what's typed come first (`/t`: Text, Table).
        if menu.kind != MenuKind::Words {
            let lower = prefix.to_lowercase();
            menu.shown
                .sort_by_key(|&i| !menu.items[i].label.to_lowercase().starts_with(&lower));
        }
        menu.selected = 0;
        // Nothing left to complete: no suggestions, or only the word already typed.
        let done = match menu.shown[..] {
            [] => true,
            [only] => {
                let item = &menu.items[only];
                !prefix.is_empty() && (item.label == prefix || item.insert == prefix)
            }
            _ => false,
        };
        if done {
            self.menu = None;
        }
    }
    fn menu_move(&mut self, delta: isize) {
        if let Some(menu) = &mut self.menu {
            menu.picked = true;
            let len = menu.shown.len() as isize;
            menu.selected = (menu.selected as isize + delta).rem_euclid(len) as usize;
        }
    }
    fn menu_accept(&mut self) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        let item = menu.items[menu.shown[menu.selected]].clone();
        match menu.kind {
            MenuKind::Blocks => return self.write_block(&menu, &item.label),
            MenuKind::Languages => return self.write_language(&menu, &item.label),
            MenuKind::Words | MenuKind::Paths => {}
        }
        let b = &mut self.buffers[menu.buffer];
        let start_col = item.start.unwrap_or(menu.start).min(b.col);
        let start = b.char_index(menu.row, start_col);
        let end = b.index();
        if item.extra.is_empty() {
            b.replace(start, end, &item.insert);
        } else {
            // With the import it needs, as one undo step; the cursor after it.
            let mut edits: Vec<_> = item
                .extra
                .iter()
                .filter(|e| e.1 <= start || e.0 >= end)
                .cloned()
                .collect();
            let before: isize = edits.iter().filter(|e| e.1 <= start).map(grows).sum();
            edits.push((start, end, item.insert.clone()));
            b.apply_edits(edits);
            b.set_index(start.saturating_add_signed(before) + item.insert.chars().count());
            self.notice_imports(&item.extra);
        }
        if let Some(raw) = item.resolve {
            self.lsp
                .resolve(menu.buffer, &self.buffers[menu.buffer], raw);
        }
    }
    /// Say which import a completion added: its first line.
    fn notice_imports(&mut self, edits: &[(usize, usize, String)]) {
        let added = edits
            .iter()
            .flat_map(|e| e.2.lines())
            .map(str::trim)
            .find(|line| !line.is_empty());
        if let Some(line) = added {
            self.notice(format!("Added {line}"));
        }
    }
    fn next_diagnostic(&mut self, backwards: bool) {
        let Some(id) = self.buffer_id() else {
            return;
        };
        let rows: Vec<usize> = self
            .lsp
            .diagnostics
            .get(&id)
            .map(|d| d.iter().map(|d| d.row).collect())
            .unwrap_or_default();
        let b = &mut self.buffers[id];
        let target = if backwards {
            rows.iter().rev().find(|&&r| r < b.row).or(rows.last())
        } else {
            rows.iter().find(|&&r| r > b.row).or(rows.first())
        };
        match target {
            Some(&row) => {
                b.row = row;
                b.col = 0;
                b.clamp();
            }
            None => self.notice("No diagnostics in this file"),
        }
    }
    /// `]c` / `[c`: the next / previous block of lines that differ from Git.
    fn next_change(&mut self, backwards: bool) {
        let Some(id) = self.buffer_id() else {
            return;
        };
        let marks = self
            .diffs
            .get(&id)
            .map(|d| d.marks.as_slice())
            .unwrap_or_default();
        let starts: Vec<usize> = (0..marks.len())
            .filter(|&row| marks[row].is_some() && (row == 0 || marks[row - 1] != marks[row]))
            .collect();
        let b = &mut self.buffers[id];
        let target = if backwards {
            starts.iter().rev().find(|&&r| r < b.row).or(starts.last())
        } else {
            starts.iter().find(|&&r| r > b.row).or(starts.first())
        };
        match target {
            Some(&row) => {
                b.row = row;
                b.col = 0;
                b.clamp();
            }
            None => self.notice("No changes from Git in this file"),
        }
    }
    fn jump_back(&mut self) -> Result<()> {
        let (path, row, col) = self.jumps.pop().context("No earlier position")?;
        self.open_file(&path, Open::Here)?;
        if let Some(b) = self.active_buffer() {
            b.row = row;
            b.col = col;
            b.clamp();
        }
        Ok(())
    }
    fn preview_kind(&self, id: usize) -> Result<markdown::Kind> {
        markdown::kind(&self.buffers[id]).context(
            "Preview renders Markdown files (.md, .markdown), Jupyter notebooks (.ipynb) and Nmap scans (.nmap, .gnmap, -oX XML)",
        )
    }
    /// Switch the focused pane between the rendered view and its source, keeping place.
    /// `Ctrl-b R`, `:render`: the Markdown file here drawn rendered, or as written.
    fn switch_rendered(&mut self) -> Result<()> {
        let Some(id) = self.buffer_id() else {
            bail!("Open a Markdown file to draw it rendered");
        };
        if language::Lang::of(&self.buffers[id]) != language::Lang::Markdown {
            bail!("Only Markdown files are drawn rendered");
        }
        let live = self.config.markdown_live;
        if self.live.switch(id, &self.buffers[id], live) {
            self.notice("Rendered · the line you're on shows its Markdown · Ctrl-b R shows it all as written");
        } else {
            self.notice("As written · Ctrl-b R draws it rendered");
        }
        Ok(())
    }
    fn toggle_preview(&mut self) -> Result<()> {
        match self.panes.get(&self.focused) {
            Some(Pane::Editor(id)) if crate::sheet::is_table(&self.buffers[*id]) => {
                let id = *id;
                self.buffers[id].end_group();
                let grid = SheetView::from_buffer(&self.buffers[id], id);
                self.panes.insert(self.focused, Pane::Sheet(Box::new(grid)));
                self.mode = Mode::Normal;
                self.notice("Grid · e edits the text · w wraps long text");
            }
            Some(Pane::Editor(id)) => {
                let id = *id;
                let kind = self.preview_kind(id)?;
                self.buffers[id].end_group();
                self.panes
                    .insert(self.focused, Pane::Preview(Preview::new(id)));
                self.mode = Mode::Normal;
                self.notice(match kind {
                    markdown::Kind::Markdown => {
                        "Markdown preview · e edits the source · [ ] jump between headings"
                    }
                    markdown::Kind::Nmap => {
                        "Nmap report · e shows the raw output · [ ] jump between hosts"
                    }
                    markdown::Kind::Notebook => {
                        "Notebook · e edits its JSON · [ ] jump between cells"
                    }
                });
            }
            Some(Pane::Preview(p)) => {
                let id = p.buffer;
                if let Some(doc) = self.previews.get(id) {
                    let b = &mut self.buffers[id];
                    b.row = doc.source_for_line(p.scroll + 1).min(b.lines() - 1);
                    b.col = 0;
                    b.scroll = b.row.saturating_sub(2);
                }
                self.panes.insert(self.focused, Pane::Editor(id));
                self.notice(match markdown::kind(&self.buffers[id]) {
                    Some(markdown::Kind::Nmap) => {
                        "Raw Nmap output · Ctrl-b m or :preview shows the report"
                    }
                    Some(markdown::Kind::Notebook) => {
                        "Editing the notebook's JSON · Ctrl-b m or :preview shows its cells"
                    }
                    _ => "Editing Markdown source · Ctrl-b m or :preview renders it",
                });
            }
            Some(Pane::Sheet(view)) if view.buffer.is_some() => {
                let id = view.buffer.unwrap_or_default();
                let line = view
                    .grid()
                    .zip(view.selected())
                    .and_then(|(grid, (row, _))| grid.line(row));
                let b = &mut self.buffers[id];
                if let Some(line) = line {
                    b.row = line.min(b.lines().saturating_sub(1));
                    b.col = 0;
                    b.scroll = b.row.saturating_sub(2);
                }
                self.panes.insert(self.focused, Pane::Editor(id));
                self.notice("Editing the text · Ctrl-b m or :preview shows the grid");
            }
            _ => {
                bail!("Focus a Markdown file, a notebook, an Nmap scan or a CSV file to preview it")
            }
        }
        Ok(())
    }
    /// Live preview beside the source; focus stays in the editor.
    fn split_preview(&mut self) -> Result<()> {
        let id = match self.panes.get(&self.focused) {
            Some(Pane::Editor(id)) => *id,
            Some(p @ (Pane::Preview(_) | Pane::Sheet(_))) if p.buffer().is_some() => {
                let id = p.buffer().unwrap_or_default();
                self.panes.insert(self.focused, Pane::Editor(id));
                id
            }
            _ => {
                bail!("Focus a Markdown file, a notebook, an Nmap scan or a CSV file to preview it")
            }
        };
        if crate::sheet::is_table(&self.buffers[id]) {
            if self.panes.len() >= 12 {
                bail!("Maximum of 12 panes");
            }
            let editor = self.focused;
            let grid = SheetView::from_buffer(&self.buffers[id], id);
            self.add_pane(Pane::Sheet(Box::new(grid)), Axis::Horizontal);
            self.focused = editor;
            self.notice("The grid beside the text: it follows your edits and cursor");
            return Ok(());
        }
        self.preview_kind(id)?;
        if self.panes.len() >= 12 {
            bail!("Maximum of 12 panes");
        }
        let editor = self.focused;
        self.add_pane(Pane::Preview(Preview::new(id)), Axis::Horizontal);
        self.focused = editor;
        self.notice("Live preview: it follows your cursor as you edit");
        Ok(())
    }
    /// Open the Git pane docked full-width along the bottom; when it is open, focus
    /// it, and when it is already focused, maximize or restore it.
    fn git_pane(&mut self) -> Result<()> {
        let existing = self
            .panes
            .iter()
            .find(|(_, p)| matches!(p, Pane::Git(_)))
            .map(|(id, _)| *id);
        match existing {
            Some(id) if id == self.focused && !self.sidebar_focus => {
                self.zoom = !self.zoom;
            }
            Some(id) => {
                self.focused = id;
                self.sidebar_focus = false;
                self.zoom = false;
            }
            None => {
                if self.panes.len() >= 12 {
                    bail!("Maximum of 12 panes");
                }
                let id = self.next_pane;
                self.next_pane += 1;
                self.panes
                    .insert(id, Pane::Git(Box::new(GitView::new(self.root.clone()))));
                let above = std::mem::replace(&mut self.tiles, Tile::Leaf(id));
                self.tiles = Tile::Split {
                    axis: Axis::Vertical,
                    percent: 60,
                    first: Box::new(above),
                    second: Box::new(Tile::Leaf(id)),
                };
                self.focused = id;
                self.sidebar_focus = false;
                self.zoom = false;
                self.notice("Git: Tab branches/commits · Enter show branch · Ctrl-b G maximize");
            }
        }
        self.mode = Mode::Normal;
        Ok(())
    }
    /// `:git 7a3a96c`: that commit's diff in the Git pane. Any name Git knows for a
    /// commit works: a short or full hash, a branch, a tag, `HEAD~2`.
    fn git_commit(&mut self, name: &str) -> Result<()> {
        // A leading dash would be read as one of Git's options.
        let hash = (!name.starts_with('-'))
            .then(|| {
                crate::workspace::git(
                    &self.root,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{name}^{{commit}}"),
                    ],
                )
            })
            .flatten()
            .map(|out| String::from_utf8_lossy(&out).trim().to_string())
            .filter(|hash| !hash.is_empty())
            .with_context(|| format!("No commit {name} in this repository"))?;
        let open = self
            .panes
            .iter()
            .find(|(_, p)| matches!(p, Pane::Git(_)))
            .map(|(id, _)| *id);
        match open {
            Some(id) => {
                self.focused = id;
                self.sidebar_focus = false;
                self.mode = Mode::Normal;
            }
            None => self.git_pane()?,
        }
        if let Some(Pane::Git(view)) = self.panes.get_mut(&self.focused) {
            view.show(hash.clone());
        }
        self.notice(format!(
            "Commit {} · n N next file · y copies the hash · Esc back to the graph",
            &hash[..hash.len().min(10)]
        ));
        Ok(())
    }
    fn git_pane_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(Pane::Git(view)) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        // A commit's diff is open: scroll it; Esc, q or Enter goes back to the graph.
        if let Some(diff) = view.diff.as_mut() {
            let page = diff.height.max(2) as isize;
            match key.code {
                KeyCode::Char('d') if ctrl => diff.scroll_by(page / 2),
                KeyCode::Char('u') if ctrl => diff.scroll_by(-page / 2),
                _ if ctrl => {}
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter | KeyCode::Backspace => {
                    view.diff = None
                }
                KeyCode::Char('j') | KeyCode::Down => diff.scroll_by(1),
                KeyCode::Char('k') | KeyCode::Up => diff.scroll_by(-1),
                KeyCode::PageDown | KeyCode::Char(' ') => diff.scroll_by(page - 1),
                KeyCode::PageUp => diff.scroll_by(1 - page),
                KeyCode::Char('g') | KeyCode::Home => diff.scroll = 0,
                KeyCode::Char('G') | KeyCode::End => diff.scroll_by(isize::MAX / 2),
                KeyCode::Char('n') | KeyCode::Char(']') => diff.next_file(false),
                KeyCode::Char('N') | KeyCode::Char('[') => diff.next_file(true),
                KeyCode::Char('l') | KeyCode::Right => diff.hscroll += 8,
                KeyCode::Char('h') | KeyCode::Left => diff.hscroll = diff.hscroll.saturating_sub(8),
                KeyCode::Char('y') => {
                    let hash = diff.hash.clone();
                    self.clipboard.copy(hash.clone(), false);
                    self.notice(format!("Copied {hash}"));
                }
                KeyCode::Char('e') => {
                    let hash = diff.hash.clone();
                    self.explain_commit(&hash)?;
                }
                KeyCode::Char(':') => self.input_start(InputKind::Command),
                _ => {}
            }
            return Ok(());
        }
        let page = view.height.max(2) as isize;
        match key.code {
            KeyCode::Char('d') if ctrl => view.step(page / 2),
            KeyCode::Char('u') if ctrl => view.step(-page / 2),
            _ if ctrl => {}
            KeyCode::Tab | KeyCode::BackTab => {
                view.focus = match view.focus {
                    gitgraph::Focus::Commits => gitgraph::Focus::Branches,
                    gitgraph::Focus::Branches => gitgraph::Focus::Commits,
                };
            }
            KeyCode::Char('j') | KeyCode::Down => view.step(1),
            KeyCode::Char('k') | KeyCode::Up => view.step(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => view.step(page - 1),
            KeyCode::PageUp => view.step(1 - page),
            KeyCode::Char('g') | KeyCode::Home => view.step(isize::MIN / 2),
            KeyCode::Char('G') | KeyCode::End => view.step(isize::MAX / 2),
            KeyCode::Enter => match view.focus {
                gitgraph::Focus::Branches => view.toggle_only(),
                gitgraph::Focus::Commits => view.open_diff(),
            },
            KeyCode::Char('d') => view.details = !view.details,
            KeyCode::Char('a') | KeyCode::Esc => view.show_all(),
            KeyCode::Char('r') => view.refresh(),
            KeyCode::Char('y') => {
                if let Some(hash) = view.selected().map(|c| c.hash.clone()) {
                    self.clipboard.copy(hash.clone(), false);
                    self.notice(format!("Copied {hash}"));
                }
            }
            KeyCode::Char('e') => {
                if let Some(hash) = view.selected().map(|c| c.hash.clone()) {
                    self.explain_commit(&hash)?;
                }
            }
            KeyCode::Char(':') => self.input_start(InputKind::Command),
            _ => {}
        }
        Ok(())
    }
    /// Ctrl-b v / `:changes`: the review of what AI agents changed. Opens it beside
    /// the focused pane (below a narrow one), focuses it, or maximizes it when focused.
    /// Where you are in the code, for the interactive documentation: the focused
    /// editor's file, else the one you were in last.
    fn docs_context(&self) -> Option<docs::Context> {
        let spot = crate::ide::Spot::of(self).or_else(|| self.editor_spot.clone())?;
        let buffer = self.buffers.get(spot.buffer)?;
        // From the project folder, however its path was spelled.
        let canonical = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        let file = spot
            .path
            .strip_prefix(&self.root)
            .or_else(|_| spot.path.strip_prefix(&canonical))
            .unwrap_or(&spot.path)
            .to_string_lossy()
            .replace('\\', "/");
        let length = buffer.text.len_chars();
        let selection = spot
            .chars
            .map(|(start, end)| {
                buffer
                    .text
                    .slice(start.min(length)..end.min(length))
                    .to_string()
            })
            .filter(|text| !text.trim().is_empty());
        let word = match selection {
            Some(_) => None,
            None => word_at(buffer).map(|(word, _)| word),
        };
        Some(docs::Context {
            file,
            language: self.syntax.language(buffer),
            line: spot.start.0 + 1,
            text: buffer.line(spot.start.0),
            selection,
            word,
        })
    }
    /// Ctrl-b / and `:ask [question]`: the interactive documentation beside the
    /// code, knowing where you are in it. A question is asked at once.
    fn docs(&mut self, question: &str) -> Result<()> {
        let context = self.docs_context();
        if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
            self.end_visual();
        }
        let existing = self
            .panes
            .iter()
            .find(|(_, p)| matches!(p, Pane::Docs(_)))
            .map(|(id, _)| *id);
        match existing {
            Some(id) => {
                if let Some(index) = self.docked.iter().position(|d| *d == id) {
                    self.undock(index);
                }
                self.focused = id;
            }
            None => {
                if self.panes.len() >= 12 {
                    bail!("Maximum of 12 panes");
                }
                let wide = self
                    .rectangles
                    .iter()
                    .find(|(id, _)| *id == self.focused)
                    .is_some_and(|(_, r)| r.width >= 120);
                let axis = if wide {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                };
                self.add_pane(Pane::Docs(Box::default()), axis);
            }
        }
        self.sidebar_focus = false;
        self.zoom = false;
        let Some(Pane::Docs(view)) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        if context.is_some() && context != view.context {
            view.context = context;
            view.changed();
        }
        let question = question.trim();
        if !question.is_empty() {
            view.input = question.to_string();
            view.cursor = question.chars().count();
            return self.docs_ask();
        }
        let language = view
            .context
            .as_ref()
            .map(|c| c.language.clone())
            .filter(|l| l != "Plain text")
            .unwrap_or_else(|| "your language".into());
        self.notice(format!(
            "Docs: ask how to do something in {language}, or about this project · Enter asks · Esc back to the code"
        ));
        Ok(())
    }
    /// Enter in the docs pane: ask its question. The first time, while `docs_ai` is
    /// still "auto" and more than one AI could answer, it asks which one first.
    fn docs_ask(&mut self) -> Result<()> {
        let Some(Pane::Docs(view)) = self.panes.get(&self.focused) else {
            return Ok(());
        };
        if view.question().is_none() {
            bail!("Type a question, or open the docs (Ctrl-b /) on a name or a selection in your code");
        }
        let unchosen = self.config.docs_ai.iter().map(|e| e.trim()).eq(["auto"]);
        if unchosen {
            let (programs, local) = docs_installed();
            if docs::Chooser::worth_asking(programs.len(), local) {
                self.docs_choose(true);
                return Ok(());
            }
        }
        let by = self.docs_send()?;
        self.notice(format!("Asking {by} · Esc stops"));
        Ok(())
    }
    /// Ask the docs pane's question of the AIs `docs_ai` names, in order: who's
    /// asked first.
    fn docs_send(&mut self) -> Result<String> {
        let Some(Pane::Docs(view)) = self.panes.get(&self.focused) else {
            bail!("No docs pane here");
        };
        let Some((shown, asked)) = view.question() else {
            bail!("Type a question, or open the docs (Ctrl-b /) on a name or a selection in your code");
        };
        let agents =
            crate::summary::Agent::candidates_for(&self.config.docs_ai, "docs_ai", "answer with")
                .map_err(anyhow::Error::msg)?
                .context(
                    "The interactive documentation is off (docs_ai = \"off\" in config.toml)",
                )?;
        let root = self.root.clone();
        let Some(Pane::Docs(view)) = self.panes.get_mut(&self.focused) else {
            bail!("No docs pane here");
        };
        view.ask(shown, asked, agents, &root);
        Ok(view
            .entries
            .last()
            .map(|e| e.by.clone())
            .unwrap_or_default())
    }
    /// Ask in the focused docs pane which AI answers: the CLIs installed, and your
    /// local models once listed. `asking`: a question waits for the answer.
    fn docs_choose(&mut self, asking: bool) {
        let (programs, local) = docs_installed();
        let local = local.then(|| {
            let (send, listing) = mpsc::channel();
            let server = crate::model_server::name();
            let on_server = server.is_some();
            std::thread::spawn(move || {
                let models = match on_server {
                    true => crate::model_server::model_ids(),
                    false => crate::local_ai::ollama_models(),
                };
                let _ = send.send(models.map_err(|e| format!("{e:#}")));
            });
            (server.unwrap_or_else(|| "Ollama".into()), listing)
        });
        let mut chooser = docs::Chooser::new(&programs, local);
        chooser.asking = asking;
        if chooser.offers.is_empty() && !chooser.listing() {
            chooser.problem = Some(
                "None is installed: Claude Code, Codex, Gemini CLI, Antigravity, OpenCode or Ollama"
                    .into(),
            );
        }
        // On the AI that answers now, when it's offered.
        let now = self.config.docs_ai.first().map(|e| e.trim().to_string());
        if let Some(row) = chooser
            .offers
            .iter()
            .position(|o| Some(&o.setting) == now.as_ref())
        {
            chooser.selected = row;
        }
        if let Some(Pane::Docs(view)) = self.panes.get_mut(&self.focused) {
            view.choosing = Some(chooser);
            view.changed();
        }
        self.notice("Which AI answers? · ↑↓ Enter picks · 1–9 · Esc back");
    }
    /// Keys while the docs pane asks which AI answers.
    fn docs_chooser_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(Pane::Docs(view)) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        let Some(chooser) = view.choosing.as_mut() else {
            return Ok(());
        };
        let row = match key.code {
            KeyCode::Esc => {
                let asking = chooser.asking;
                view.choosing = None;
                view.changed();
                self.notice(match asking {
                    true => "Not asked · Enter asks, once you pick which AI answers",
                    false => "docs_ai stays as it was",
                });
                return Ok(());
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                chooser.up();
                return Ok(());
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                chooser.down();
                return Ok(());
            }
            KeyCode::Enter => chooser.selected,
            KeyCode::Char(c @ '1'..='9') if (c as usize - '1' as usize) < chooser.offers.len() => {
                c as usize - '1' as usize
            }
            _ => return Ok(()),
        };
        let asking = chooser.asking;
        let Some(offer) = chooser.offers.get(row).cloned() else {
            if chooser.listing() {
                self.notice("Still looking for your models…");
                return Ok(());
            }
            // Nothing to pick: "auto" says what's missing.
            view.choosing = None;
            view.changed();
            if asking {
                let by = self.docs_send()?;
                self.notice(format!("Asking {by} · Esc stops"));
            }
            return Ok(());
        };
        view.choosing = None;
        view.changed();
        let value = vec![offer.setting.clone(), "auto".to_string()];
        self.config.docs_ai = value.clone();
        let saved = match config::save_docs_ai(&value) {
            Ok(_) => "saved in config.toml (:ask-with changes it)".to_string(),
            Err(error) => format!("not saved: {error:#}"),
        };
        if asking {
            let by = self.docs_send()?;
            self.notice(format!("Asking {by} · {saved} · Esc stops"));
        } else {
            self.notice(format!("The docs answer with {} · {saved}", offer.label));
        }
        Ok(())
    }
    /// `:ask-with`: pick which AI answers in the docs (saved as `docs_ai`); with an
    /// AI named (`:ask-with codex`, `claude:opus`, `auto`, `off`), that one.
    fn ask_with(&mut self, arg: &str) -> Result<()> {
        self.docs("")?;
        if arg.is_empty() {
            self.docs_choose(false);
            return Ok(());
        }
        let value: Vec<String> = match arg {
            "auto" | "off" => vec![arg.into()],
            _ => vec![arg.into(), "auto".into()],
        };
        config::save_docs_ai(&value).context("Not saved")?;
        self.config.docs_ai = value;
        self.notice(format!("The docs answer with {arg} · saved in config.toml"));
        Ok(())
    }
    fn docs_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(Pane::Docs(view)) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        if view.choosing.is_some() {
            return self.docs_chooser_key(key);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let page = view.height.saturating_sub(2).max(1) as i64;
        let empty = view.input.is_empty();
        match key.code {
            // A new line in the question: Alt-Enter, Shift-Enter where the terminal
            // tells it from Enter, and Ctrl-J everywhere.
            KeyCode::Enter if alt || shift => view.insert('\n'),
            KeyCode::Char('j') if ctrl => view.insert('\n'),
            KeyCode::Enter => return self.docs_ask(),
            KeyCode::Tab => view.insert('\t'),
            // Raido's clipboard: code copied in its editor.
            KeyCode::Char('v') if ctrl => view.paste(&self.clipboard.paste().0),
            KeyCode::Esc => {
                if view.stop() {
                    self.notice("Stopped · Enter asks again");
                } else {
                    self.focus_editor();
                }
            }
            KeyCode::Char('y') if ctrl => match view.example().map(str::to_string) {
                Some(code) => {
                    let lines = code.lines().count();
                    self.clipboard.copy(code, false);
                    self.notice(format!(
                        "Copied the example ({lines} line{})",
                        if lines == 1 { "" } else { "s" }
                    ));
                }
                None => self.fail("No code example on screen to copy"),
            },
            KeyCode::Char('u') if ctrl => {
                view.input.clear();
                view.cursor = 0;
            }
            KeyCode::Char(c) if !ctrl && !alt => view.insert(c),
            KeyCode::Backspace => view.backspace(),
            KeyCode::Delete => view.delete(),
            KeyCode::Left => view.left(),
            KeyCode::Right => view.right(),
            KeyCode::Home if empty => view.scroll = 0,
            KeyCode::End if empty => view.scroll = usize::MAX,
            KeyCode::Home => view.home(),
            KeyCode::End => view.end(),
            // In a question of several lines, ↑↓ move in it; PgUp PgDn still scroll.
            KeyCode::Up if view.multiline() => view.move_line(-1),
            KeyCode::Down if view.multiline() => view.move_line(1),
            KeyCode::Up => view.scroll_by(-1),
            KeyCode::Down => view.scroll_by(1),
            KeyCode::PageUp => view.scroll_by(-page),
            KeyCode::PageDown => view.scroll_by(page),
            _ => {}
        }
        Ok(())
    }
    /// Back to the code: the editor you were in last, else the first on screen.
    fn focus_editor(&mut self) {
        let last = self.editor_spot.as_ref().map(|s| s.buffer);
        let editors: Vec<(usize, usize)> = self
            .panes
            .iter()
            .filter(|(id, _)| self.tiles.contains(**id))
            .filter_map(|(id, p)| match p {
                Pane::Editor(b) => Some((*id, *b)),
                _ => None,
            })
            .collect();
        let back = editors
            .iter()
            .find(|(_, b)| Some(*b) == last)
            .or(editors.first());
        if let Some(&(id, _)) = back {
            self.focused = id;
        }
    }
    fn changes_pane(&mut self) -> Result<()> {
        if !self.config.review_changes {
            bail!("Change review is off (review_changes = false in config.toml)");
        }
        self.changes.request();
        let existing = self
            .panes
            .iter()
            .find(|(_, p)| matches!(p, Pane::Changes(_)))
            .map(|(id, _)| *id);
        match existing {
            Some(id) if id == self.focused && !self.sidebar_focus => self.zoom = !self.zoom,
            Some(id) => {
                if let Some(index) = self.docked.iter().position(|d| *d == id) {
                    self.undock(index);
                }
                self.focused = id;
                self.sidebar_focus = false;
                self.zoom = false;
            }
            None => {
                if self.panes.len() >= 12 {
                    bail!("Maximum of 12 panes");
                }
                let wide = self
                    .rectangles
                    .iter()
                    .find(|(id, _)| *id == self.focused)
                    .is_some_and(|(_, r)| r.width >= 120);
                let axis = if wide {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                };
                self.add_pane(Pane::Changes(Box::default()), axis);
                self.notice(match self.changes.files.len() {
                    0 => "Changes: what AI agents change shows up here · Ctrl-b v maximizes".into(),
                    n => format!(
                        "Changes: {} changed by AI agents · Ctrl-b v maximizes",
                        review::files(n)
                    ),
                });
            }
        }
        self.mode = Mode::Normal;
        Ok(())
    }
    fn changes_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(Pane::Changes(view)) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        view.sync(&self.changes);
        // An undo waits for y (or Enter); any other key leaves everything as it is.
        if let Some((target, _)) = view.confirm.take() {
            if !ctrl && matches!(key.code, KeyCode::Char('y') | KeyCode::Enter) {
                return self.undo_changes(&target);
            }
            self.notice("Nothing undone");
            return Ok(());
        }
        let page = view.height.max(2) as isize;
        let whole = matches!(key.code, KeyCode::Char('Y') | KeyCode::Char('X'));
        match key.code {
            KeyCode::Char('d') if ctrl => view.move_by(page / 2),
            KeyCode::Char('u') if ctrl => view.move_by(-page / 2),
            _ if ctrl => {}
            KeyCode::Char('j') | KeyCode::Down => view.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => view.move_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => view.move_by(page - 1),
            KeyCode::PageUp => view.move_by(1 - page),
            KeyCode::Char('g') | KeyCode::Home => view.cursor = 0,
            KeyCode::Char('G') | KeyCode::End => view.move_by(isize::MAX / 2),
            KeyCode::Char('n') => view.jump(false, false),
            KeyCode::Char('N') => view.jump(false, true),
            KeyCode::Char(']') => view.jump(true, false),
            KeyCode::Char('[') => view.jump(true, true),
            KeyCode::Char('l') | KeyCode::Right => view.hscroll += 8,
            KeyCode::Char('h') | KeyCode::Left => view.hscroll = view.hscroll.saturating_sub(8),
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                if let Some(target) = view.target(&self.changes, whole) {
                    self.keep_changes(&target)?;
                }
            }
            KeyCode::Char('A') => self.keep_changes(&Target::All)?,
            KeyCode::Char('x') | KeyCode::Char('X') => match view.target(&self.changes, whole) {
                // One hunk is quick to redo by hand; a whole file asks first.
                Some(target @ Target::Hunk(..)) => self.undo_changes(&target)?,
                Some(target) => self.ask_undo(target),
                None => {}
            },
            KeyCode::Char('U') => self.ask_undo(Target::All),
            KeyCode::Enter | KeyCode::Char('o') => {
                if let Some((path, line)) = view.location(&self.changes) {
                    if !path.exists() {
                        bail!("That file was deleted · x undoes the deletion");
                    }
                    self.open(&path)?;
                    if let Some(b) = self.active_buffer() {
                        b.goto(line);
                    }
                }
            }
            KeyCode::Char('r') => self.changes.request(),
            KeyCode::Char('i') => {
                let shown = view.show;
                view.notes = Some(!shown);
                self.notice(if shown {
                    "Summaries hidden · i shows them"
                } else {
                    "Summaries shown · i hides them"
                });
            }
            KeyCode::Char(c @ ('s' | 'S')) => {
                match self.changes.summarize(&self.config.review_ai, c == 'S') {
                    Ok(message) => self.notice(message),
                    Err(error) => self.fail(error),
                }
            }
            KeyCode::Char('q') => self.close(false)?,
            KeyCode::Char(':') => self.input_start(InputKind::Command),
            _ => {}
        }
        Ok(())
    }
    /// Ask before undoing a whole file or everything: the agent's version is gone after.
    fn ask_undo(&mut self, target: Target) {
        let question = match &target {
            Target::All if self.changes.files.is_empty() => {
                self.notice("No agent changes to undo");
                return;
            }
            Target::All => format!(
                "Undo every agent change in {}? y undoes · any other key keeps them",
                review::files(self.changes.files.len())
            ),
            Target::File(path) | Target::Hunk(path, _) => {
                let name = self
                    .changes
                    .files
                    .iter()
                    .find(|f| &f.path == path)
                    .map_or(path.clone(), |f| f.name.clone());
                format!("Undo every agent change to {name}? y undoes · any other key keeps it")
            }
        };
        if let Some(view) = self.panes.values_mut().find_map(|p| match p {
            Pane::Changes(view) => Some(view),
            _ => None,
        }) {
            view.confirm = Some((target, question.clone()));
            self.notice(question);
        }
    }
    fn keep_changes(&mut self, target: &Target) -> Result<()> {
        let note = self.changes.keep(target).map_err(anyhow::Error::msg)?;
        self.notice(note);
        Ok(())
    }
    fn undo_changes(&mut self, target: &Target) -> Result<()> {
        let count = self.changes.files.len();
        let name = match target {
            Target::File(path) | Target::Hunk(path, _) => self
                .changes
                .files
                .iter()
                .find(|f| &f.path == path)
                .map_or(path.clone(), |f| f.name.clone()),
            Target::All => String::new(),
        };
        let written = self.changes.undo(target).map_err(anyhow::Error::msg)?;
        // Open buffers of those files show their text again.
        self.follow_open_files();
        let unsaved: Vec<String> = self
            .buffers
            .iter()
            .filter(|b| b.dirty && b.path.as_ref().is_some_and(|p| written.contains(p)))
            .map(|b| b.name())
            .collect();
        let mut note = match target {
            Target::Hunk(..) => format!("Undid that change in {name}"),
            Target::File(_) => format!("Undid the agent's changes to {name}"),
            Target::All => format!("Undid the agent changes to {}", review::files(count)),
        };
        if let Some(name) = unsaved.first() {
            note.push_str(&format!(
                " · {name} has unsaved edits in Raido; :reload shows the file"
            ));
        }
        self.notice(note);
        Ok(())
    }
    /// Keys in an archive: move (j k), open a folder or a file (l, Enter), close a
    /// folder or go up (h), fold all (c E), find (/ n N), copy the path (y).
    fn archive_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(Pane::Archive(view)) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        if let Some(typed) = view.typing.as_mut() {
            match key.code {
                KeyCode::Esc => view.typing = None,
                KeyCode::Enter => {
                    view.query = view.typing.take().unwrap_or_default();
                    if !view.query.trim().is_empty() && !view.find(true) {
                        let query = view.query.clone();
                        self.fail(format!("No file or folder in the archive has {query}"));
                    }
                }
                KeyCode::Backspace => {
                    typed.pop();
                }
                KeyCode::Char('u') if ctrl => typed.clear(),
                KeyCode::Char(c) if !ctrl => typed.push(c),
                _ => {}
            }
            return Ok(());
        }
        let page = view.page.max(2) as isize;
        let mut said: Option<(bool, String)> = None;
        let mut open = false;
        let mut copy = None;
        match key.code {
            KeyCode::Char('d') if ctrl => view.move_by(page / 2),
            KeyCode::Char('u') if ctrl => view.move_by(-page / 2),
            KeyCode::Char('f') if ctrl => view.move_by(page - 1),
            KeyCode::Char('c') if ctrl => copy = view.entry().map(|e| e.path.clone()),
            _ if ctrl => {}
            KeyCode::Char('j') | KeyCode::Down => view.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => view.move_by(-1),
            KeyCode::PageDown => view.move_by(page - 1),
            KeyCode::PageUp => view.move_by(1 - page),
            KeyCode::Char('g') | KeyCode::Home => view.selected = 0,
            KeyCode::Char('G') | KeyCode::End => view.move_by(isize::MAX / 2),
            KeyCode::Char('l') | KeyCode::Right => open = !view.fold(Some(true)),
            KeyCode::Enter => open = !view.fold(None),
            KeyCode::Char(' ') => {
                view.fold(None);
            }
            KeyCode::Char('h') | KeyCode::Left => view.back(),
            KeyCode::Char('c') => view.expand_all(false),
            KeyCode::Char('E') => view.expand_all(true),
            KeyCode::Char('/') => view.typing = Some(String::new()),
            KeyCode::Char(c @ ('n' | 'N')) => {
                if view.query.trim().is_empty() {
                    said = Some((true, "Press / to find a file in the archive".into()));
                } else if !view.find(c == 'n') {
                    said = Some((
                        true,
                        format!("No file or folder in the archive has {}", view.query),
                    ));
                }
            }
            KeyCode::Char('y') => copy = view.entry().map(|e| e.path.clone()),
            KeyCode::Char('r') => view.reload(),
            KeyCode::Char(':') => self.input_start(InputKind::Command),
            KeyCode::Char('q') => return self.close(false),
            _ => {}
        }
        if open {
            if let Some(Pane::Archive(view)) = self.panes.get_mut(&self.focused) {
                said = Some(match view.copy_out() {
                    Ok(()) => (
                        false,
                        format!(
                            "Opening {}…",
                            workspace::printable(view.entry().map_or("", |e| e.name()))
                        ),
                    ),
                    Err(error) => (true, error),
                });
            }
        }
        if let Some(path) = copy {
            self.clipboard.copy(path.clone(), false);
            said = Some((false, format!("Copied {}", workspace::printable(&path))));
        }
        match said {
            Some((true, text)) => self.fail(text),
            Some((false, text)) => self.notice(text),
            None => {}
        }
        Ok(())
    }
    /// Keys in a hex dump: move by byte (h l) and row (j k), page, find text or
    /// hex bytes (/ n N), copy a row (y).
    fn hex_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(Pane::Hex(view)) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        if let Some(typed) = view.typing.as_mut() {
            match key.code {
                KeyCode::Esc => view.typing = None,
                KeyCode::Enter => {
                    view.query = view.typing.take().unwrap_or_default();
                    if !view.query.trim().is_empty() && !view.find(true) {
                        let query = view.query.clone();
                        self.fail(format!("{query} isn't in this file"));
                    }
                }
                KeyCode::Backspace => {
                    typed.pop();
                }
                KeyCode::Char('u') if ctrl => typed.clear(),
                KeyCode::Char(c) if !ctrl => typed.push(c),
                _ => {}
            }
            return Ok(());
        }
        let row = view.per_row.max(1) as i64;
        let page = row * view.page.max(2) as i64;
        let mut said: Option<(bool, String)> = None;
        match key.code {
            KeyCode::Char('d') if ctrl => view.move_by(page / 2),
            KeyCode::Char('u') if ctrl => view.move_by(-page / 2),
            KeyCode::Char('f') if ctrl => view.move_by(page - row),
            KeyCode::Char('c') if ctrl => {
                let text = view.row_hex();
                self.clipboard.copy(text, false);
                said = Some((false, "Copied the row's bytes in hex".into()));
            }
            _ if ctrl => {}
            KeyCode::Char('l') | KeyCode::Right => view.move_by(1),
            KeyCode::Char('h') | KeyCode::Left => view.move_by(-1),
            KeyCode::Char('j') | KeyCode::Down => view.move_by(row),
            KeyCode::Char('k') | KeyCode::Up => view.move_by(-row),
            KeyCode::Char(' ') | KeyCode::PageDown => view.move_by(page - row),
            KeyCode::PageUp => view.move_by(row - page),
            KeyCode::Char('g') => view.go(0),
            KeyCode::Char('G') => view.go(u64::MAX),
            KeyCode::Char('0' | '^') | KeyCode::Home => {
                let start = view.cursor / row as u64 * row as u64;
                view.go(start);
            }
            KeyCode::Char('$') | KeyCode::End => {
                let end = view.cursor / row as u64 * row as u64 + row as u64 - 1;
                view.go(end);
            }
            KeyCode::Char('/') => view.typing = Some(String::new()),
            KeyCode::Char(c @ ('n' | 'N')) => {
                if view.query.trim().is_empty() {
                    said = Some((true, "Press / to search the file".into()));
                } else if !view.find(c == 'n') {
                    said = Some((true, format!("{} isn't in this file", view.query)));
                }
            }
            KeyCode::Char('y') => {
                let text = view.row_hex();
                self.clipboard.copy(text, false);
                said = Some((false, "Copied the row's bytes in hex".into()));
            }
            KeyCode::Char('r') => view.reload(),
            KeyCode::Char(':') => self.input_start(InputKind::Command),
            KeyCode::Char('q') => return self.close(false),
            _ => {}
        }
        match said {
            Some((true, text)) => self.fail(text),
            Some((false, text)) => self.notice(text),
            None => {}
        }
        Ok(())
    }
    /// Keys in a spreadsheet: move like in the editor (hjkl, the arrows, g G, 0 $),
    /// page, switch sheets ([ ]), find (/ n N) and copy (y a cell, Y its row).
    fn sheet_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(Pane::Sheet(view)) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        if let Some(typed) = view.typing.as_mut() {
            match key.code {
                KeyCode::Esc => view.typing = None,
                KeyCode::Enter => {
                    view.query = view.typing.take().unwrap_or_default();
                    if !view.query.trim().is_empty() && !view.find(true) {
                        let query = view.query.clone();
                        self.fail(format!("No cell on this sheet has {query}"));
                    }
                }
                KeyCode::Backspace => {
                    typed.pop();
                }
                KeyCode::Char('u') if ctrl => typed.clear(),
                KeyCode::Char(c) if !ctrl => typed.push(c),
                _ => {}
            }
            return Ok(());
        }
        let page = i64::from(view.page.max(2));
        let mut copy = None;
        let mut said: Option<(bool, String)> = None;
        // Reading a cell in full (Enter): scroll it, copy it, close it.
        if let Some(scroll) = view.reading {
            let by: i64 = match key.code {
                KeyCode::Char('j') | KeyCode::Down => 1,
                KeyCode::Char('k') | KeyCode::Up => -1,
                KeyCode::Char(' ') | KeyCode::PageDown => 10,
                KeyCode::Char('d') if ctrl => 10,
                KeyCode::PageUp => -10,
                KeyCode::Char('u') if ctrl => -10,
                KeyCode::Char('g') | KeyCode::Home => -i64::from(u16::MAX),
                KeyCode::Char('G') | KeyCode::End => i64::from(u16::MAX),
                KeyCode::Char('y') => {
                    copy = view.copied_cell();
                    0
                }
                KeyCode::Char('c') if ctrl => {
                    copy = view.copied_cell();
                    0
                }
                _ => {
                    view.reading = None;
                    0
                }
            };
            if let Some(reading) = view.reading.as_mut() {
                *reading = (i64::from(scroll) + by).clamp(0, i64::from(u16::MAX)) as u16;
            }
        } else {
            match key.code {
                KeyCode::Char('d') if ctrl => view.move_by(page / 2, 0),
                KeyCode::Char('u') if ctrl => view.move_by(-page / 2, 0),
                KeyCode::Char('f') if ctrl => view.move_by(page - 1, 0),
                KeyCode::Char('c') if ctrl => copy = view.copied_cell(),
                KeyCode::PageDown if ctrl => view.switch(1),
                KeyCode::PageUp if ctrl => view.switch(-1),
                _ if ctrl => {}
                KeyCode::Char('j') | KeyCode::Down => view.move_by(1, 0),
                KeyCode::Char('k') | KeyCode::Up => view.move_by(-1, 0),
                KeyCode::Char('h') | KeyCode::Left | KeyCode::BackTab => view.move_by(0, -1),
                KeyCode::Char('l') | KeyCode::Right | KeyCode::Tab => view.move_by(0, 1),
                KeyCode::Char(' ') | KeyCode::PageDown => view.move_by(page - 1, 0),
                KeyCode::PageUp => view.move_by(1 - page, 0),
                KeyCode::Char('g') => view.go(Some(0), None),
                KeyCode::Char('G') => view.go(Some(u32::MAX), None),
                KeyCode::Char('0' | '^') | KeyCode::Home => view.go(None, Some(0)),
                KeyCode::Char('$') | KeyCode::End => view.go(None, Some(u32::MAX)),
                KeyCode::Char(']') => view.switch(1),
                KeyCode::Char('[') => view.switch(-1),
                KeyCode::Char('/') => view.typing = Some(String::new()),
                KeyCode::Char(c @ ('n' | 'N')) => {
                    if view.query.trim().is_empty() {
                        said = Some((true, "Press / to search the sheet".into()));
                    } else if !view.find(c == 'n') {
                        said = Some((true, format!("No cell on this sheet has {}", view.query)));
                    }
                }
                KeyCode::Char('y') => copy = view.copied_cell(),
                KeyCode::Char('Y') => {
                    copy = view
                        .copied_row()
                        .zip(view.selected())
                        .map(|(text, (row, _))| (format!("row {}", row + 1), text))
                }
                KeyCode::Enter if view.grid().is_some() => view.reading = Some(0),
                KeyCode::Char('w') => {
                    view.wrap = !view.wrap;
                    said = Some((
                        false,
                        if view.wrap {
                            "Long text wraps in its column · w for one line per row".into()
                        } else {
                            "One line per row · w wraps long text".into()
                        },
                    ));
                }
                KeyCode::Char('e' | 'i') if view.buffer.is_some() => return self.toggle_preview(),
                KeyCode::Char('r') => view.reload(),
                KeyCode::Char(':') => self.input_start(InputKind::Command),
                KeyCode::Char('q') => return self.close(false),
                _ => {}
            }
        }
        if let Some((name, text)) = copy {
            if text.is_empty() {
                said = Some((true, format!("{name} is empty")));
            } else {
                self.clipboard.copy(text, false);
                said = Some((false, format!("Copied {name}")));
            }
        }
        match said {
            Some((true, text)) => self.fail(text),
            Some((false, text)) => self.notice(text),
            None => {}
        }
        Ok(())
    }
    fn preview_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(Pane::Preview(p)) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        let page = p.height.max(2);
        let headings = self
            .previews
            .get(p.buffer)
            .map(|d| d.headings.clone())
            .unwrap_or_default();
        match key.code {
            KeyCode::Char('d') if ctrl => p.scroll += page / 2,
            KeyCode::Char('u') if ctrl => p.scroll = p.scroll.saturating_sub(page / 2),
            KeyCode::Char('f') if ctrl => p.scroll += page,
            KeyCode::Char('b') if ctrl => p.scroll = p.scroll.saturating_sub(page),
            _ if ctrl => {}
            KeyCode::Char('j') | KeyCode::Down => p.scroll += 1,
            KeyCode::Char('k') | KeyCode::Up => p.scroll = p.scroll.saturating_sub(1),
            KeyCode::Char(' ') | KeyCode::PageDown => p.scroll += page.saturating_sub(2),
            KeyCode::PageUp => p.scroll = p.scroll.saturating_sub(page.saturating_sub(2)),
            KeyCode::Char('g') | KeyCode::Home => p.scroll = 0,
            KeyCode::Char('G') | KeyCode::End => p.scroll = usize::MAX / 2,
            KeyCode::Char(']') => {
                if let Some(&line) = headings.iter().find(|&&h| h > p.scroll) {
                    p.scroll = line;
                }
            }
            KeyCode::Char('[') => {
                if let Some(&line) = headings.iter().rev().find(|&&h| h < p.scroll) {
                    p.scroll = line;
                }
            }
            KeyCode::Char('e') | KeyCode::Char('i') | KeyCode::Enter => self.toggle_preview()?,
            KeyCode::Char('/') => {
                self.toggle_preview()?;
                self.input_start(InputKind::Search);
            }
            KeyCode::Char(':') => self.input_start(InputKind::Command),
            KeyCode::Tab | KeyCode::BackTab => {
                self.toggle_preview()?;
                self.next_buffer(key.code == KeyCode::BackTab);
            }
            _ => {}
        }
        Ok(())
    }
    /// Default placement for AI panes, from `ai_split` in config.toml.
    fn ai_axis(&self) -> Axis {
        match self.config.ai_split.as_str() {
            "below" | "stacked" | "down" => Axis::Vertical,
            _ => Axis::Horizontal,
        }
    }
    /// Open the AI launcher pane beside (Horizontal) or below (Vertical) the focus.
    fn open_ai(&mut self, axis: Option<Axis>) -> Result<()> {
        if self.panes.len() >= 12 {
            bail!("Maximum of 12 panes");
        }
        let axis = axis.unwrap_or_else(|| self.ai_axis());
        self.fresh_launch = false;
        self.add_pane(Pane::Ai(None), axis);
        self.notice(LAUNCHER_HINT);
        Ok(())
    }
    /// Run an AI CLI in the focused AI pane (`split: None`) or in a new split.
    fn launch_agent(&mut self, program: &str, split: Option<Axis>) -> Result<()> {
        let fresh = std::mem::take(&mut self.fresh_launch);
        self.launch(program, None, split, fresh)
    }
    /// The built-in CLIs that can reopen a conversation (unless `[ai.<name>]`
    /// replaces them with your own command).
    fn resumable(&self, program: &str) -> bool {
        ["claude", "codex", "gemini", "agy", "opencode"].contains(&program)
            && !self.config.ai.contains_key(program)
    }
    /// Whether opening `program` now would reopen a closed pane's conversation.
    pub fn reopens(&self, program: &str) -> bool {
        self.resumable(program) && self.closed_agents.iter().any(|(name, _)| name == program)
    }
    /// An AI pane is closing: remember its conversation, so opening that CLI again
    /// reopens it.
    fn remember_agent(&mut self, id: usize) {
        let launch = |app: &App| match app.panes.get(&id) {
            Some(Pane::Terminal(t)) => match &t.launch {
                Launch::Agent { name, session, .. } => Some((name.clone(), session.clone())),
                _ => None,
            },
            _ => None,
        };
        let Some((name, _)) = launch(self).filter(|(name, _)| self.resumable(name)) else {
            return;
        };
        // Catch up with where it is now: Claude's /resume or /clear, Codex's id.
        match name.as_str() {
            "claude" => {
                if let Some(home) = claude_home() {
                    self.follow_conversations(&home);
                }
            }
            "codex" => self.follow_codex(),
            _ => {}
        }
        let session = launch(self).and_then(|(_, session)| session);
        // A Codex pane with no conversation never got a message: nothing to reopen.
        if name == "codex" && session.is_none() {
            return;
        }
        self.closed_agents.push((name, session));
    }
    /// Pin each Codex pane to its conversation. Codex picks the ids itself, so
    /// they're found afterwards: the conversations started in this folder, each
    /// belonging to the Codex pane opened just before it.
    fn follow_codex(&mut self) {
        let panes: Vec<(usize, std::time::SystemTime)> = self
            .panes
            .iter()
            .filter_map(|(id, pane)| match pane {
                Pane::Terminal(t) if matches!(&t.launch, Launch::Agent { name, .. } if name == "codex") => {
                    Some((*id, t.started))
                }
                _ => None,
            })
            .collect();
        if panes.is_empty() || !self.resumable("codex") {
            return;
        }
        let since = panes
            .iter()
            .map(|p| p.1)
            .min()
            .unwrap_or_else(std::time::SystemTime::now);
        let found = crate::conversations::codex_conversations(&self.root, since);
        let stamped: Vec<(usize, String)> = panes
            .iter()
            .map(|(id, at)| (*id, crate::conversations::utc(*at)))
            .collect();
        for (id, conversation) in crate::conversations::codex_owners(&stamped, &found) {
            if let Some(Pane::Terminal(t)) = self.panes.get_mut(&id) {
                if let Launch::Agent { session, .. } = &mut t.launch {
                    *session = Some(conversation);
                }
            }
        }
    }
    /// Whether OpenCode first offers models to start on: your model server's
    /// (`[model_server]`), or your Ollama's when it's installed here, and OpenCode
    /// isn't replaced by an `[ai.opencode]` of yours. Otherwise it just starts, on its
    /// own choice of model.
    fn offers_models(&self) -> bool {
        !self.config.ai.contains_key("opencode")
            && crate::lsp::on_path("opencode")
            && (crate::model_server::configured() || crate::lsp::on_path("ollama"))
    }
    /// Turn the focused AI launcher into OpenCode's model choice, with the models
    /// listed in the background: your model server's, else your Ollama's.
    fn choose_opencode_model(&mut self) {
        let (send, listing) = mpsc::channel();
        let server = crate::model_server::name();
        let on_server = server.is_some();
        std::thread::spawn(move || {
            let models = match on_server {
                true => crate::model_server::model_ids(),
                false => crate::local_ai::ollama_models(),
            };
            let _ = send.send(models.map_err(|e| format!("{e:#}")));
        });
        // Learnt meanwhile, so starting OpenCode on the model doesn't wait for it.
        std::thread::spawn(crate::local_ai::opencode_standalone);
        if let Some(pane @ Pane::Ai(_)) = self.panes.get_mut(&self.focused) {
            *pane = Pane::Ai(Some(ModelChoice::new(listing, server)));
        }
        self.notice("OpenCode: pick a model · ↑↓ Enter · 1–9 · 0 OpenCode's own choice · Esc back");
    }
    /// Keys in OpenCode's model choice: ↑↓ (j k) move, Enter starts the row, 1–9 a
    /// model, 0 OpenCode's own choice, Esc goes back to the launcher.
    fn model_choice_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.code == KeyCode::Char(':') {
            self.input_start(InputKind::Command);
            return Ok(());
        }
        let Some(Pane::Ai(Some(choice))) = self.panes.get_mut(&self.focused) else {
            return Ok(());
        };
        let rows = choice.models.len() + 1;
        let row = match key.code {
            KeyCode::Esc => {
                if let Some(pane) = self.panes.get_mut(&self.focused) {
                    *pane = Pane::Ai(None);
                }
                self.notice(LAUNCHER_HINT);
                return Ok(());
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                choice.selected = (choice.selected + rows - 1) % rows;
                return Ok(());
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                choice.selected = (choice.selected + 1) % rows;
                return Ok(());
            }
            KeyCode::Enter => choice.selected,
            KeyCode::Char('0') => choice.models.len(),
            KeyCode::Char(c @ '1'..='9') if (c as usize - '1' as usize) < choice.models.len() => {
                c as usize - '1' as usize
            }
            _ => return Ok(()),
        };
        let model = choice.models.get(row).cloned();
        let fresh = std::mem::take(&mut self.fresh_launch);
        self.launch("opencode", model.as_deref(), None, fresh)
    }
    /// Your own `[ai.<name>]` launchers that are not built-in names, in name order.
    pub fn custom_agents(&self) -> Vec<String> {
        self.config
            .ai
            .keys()
            .filter(|name| !AGENTS.iter().any(|a| a.1 == name.as_str()))
            .cloned()
            .collect()
    }
    /// Open an AI CLI. Unless `fresh`, a CLI whose pane you closed earlier in this
    /// run reopens that pane's conversation.
    fn launch(
        &mut self,
        program: &str,
        model: Option<&str>,
        split: Option<Axis>,
        fresh: bool,
    ) -> Result<()> {
        // Agents find Raido's docs as a skill; install or refresh it once per session.
        if self.config.ai_skill && !self.skill_ready {
            self.skill_ready = crate::skill::install().is_ok();
        }
        let closed = if fresh || !self.resumable(program) {
            None
        } else {
            self.closed_agents
                .iter()
                .rposition(|(name, _)| name == program)
        };
        let session = closed.and_then(|i| self.closed_agents[i].1.clone());
        let agent = self.agent_command(program, model, session.as_deref(), closed.is_some())?;
        let (command, args, env) = agent.run;
        self.open_terminal_with(Some((&command, args)), &env, split)?;
        let warning = agent.warning;
        if let Some(Pane::Terminal(t)) = self.panes.get_mut(&self.focused) {
            t.launch = Launch::Agent {
                name: program.into(),
                model: model.map(String::from),
                session: agent.session,
            };
        }
        if let Some(i) = closed {
            self.closed_agents.remove(i);
            // A CLI that reopens a conversation draws it again; one that starts
            // afresh (the closed pane never got a message) is shown its old output.
            if !agent.replay {
                self.notice(format!(
                    "Reopened your last {} conversation · :ai {program} new starts a new one",
                    agent_title(program)
                ));
            }
        }
        if let Some(warning) = warning {
            self.fail(warning);
        }
        Ok(())
    }
    /// What to run for an AI CLI. Claude Code and Gemini CLI panes get their own
    /// conversation id (`--session-id`) and Codex panes are matched to theirs, so a
    /// reopened pane gets exactly its own conversation back (`--resume <id>`,
    /// `codex resume <id>`); otherwise the CLI reopens its latest one here.
    fn agent_command(
        &self,
        program: &str,
        model: Option<&str>,
        session: Option<&str>,
        resume: bool,
    ) -> Result<AgentRun> {
        use crate::local_ai;
        // Only AI CLIs Raido knows or you added: a restored session comes from the
        // project's `.raido/session.json`, which a repository you clone could carry,
        // so what it names must never be a program (or a script) of its choosing.
        if !AGENTS.iter().any(|a| a.1 == program) && !self.config.ai.contains_key(program) {
            bail!("`{program}` isn't an AI CLI Raido knows · add [ai.{program}] to config.toml to run it");
        }
        let (session, model) = launch_values(session, model);
        let plain = |run| AgentRun {
            run,
            replay: true,
            session: None,
            warning: None,
        };
        if program == "local" {
            let configured = self.config.ai.get("local");
            let server = match configured {
                Some(_) => None,
                None => crate::model_server::endpoint()?,
            };
            let models = || match &server {
                Some(_) => crate::model_server::model_ids(),
                None => local_ai::ollama_models(),
            };
            return Ok(plain(local_ai::local(
                configured,
                model,
                server.as_ref(),
                models,
                crate::lsp::on_path,
            )?));
        }
        // An [ai.<name>] entry, which may also override a built-in like `codex`.
        if let Some(launcher) = self.config.ai.get(program).cloned() {
            if !crate::lsp::on_path(&launcher.program) {
                bail!("`{}` from [ai.{program}] is not on PATH", launcher.program);
            }
            return Ok(plain(local_ai::command(&launcher, model)?));
        }
        let (_, _, name, hint) = AGENTS.iter().find(|a| a.1 == program).copied().unwrap_or((
            ' ',
            program,
            program,
            "see its documentation",
        ));
        if !crate::lsp::on_path(program) {
            bail!("{name} is not installed (`{program}` not on PATH) · install: {hint}");
        }
        // Its own panel of the changes it made stays closed: Ctrl-b v has them.
        if program == "claude" {
            crate::claude_config::close_diff_panel();
        }
        let exists = |program: &str, id: &str| match program {
            "claude" => claude_conversation_exists(id),
            "gemini" => crate::conversations::gemini_conversation_exists(id),
            "codex" => crate::conversations::codex_conversation_exists(id),
            _ => false,
        };
        let gemini_ids = program == "gemini" && crate::conversations::gemini_takes_ids();
        let (mut args, replay, session) = agent_flags(
            program,
            resume,
            session,
            &exists,
            gemini_ids,
            &conversation_id,
        );
        if self.config.ai_auto_mode {
            auto_mode(program, &mut args);
        }
        in_raido(program, &mut args);
        // OpenCode on the model you chose (`:ai opencode <model>`, the choice): on
        // your model server when you have one, else on your Ollama.
        let mut env = Vec::new();
        let mut warning = None;
        let chosen = model.filter(|m| program == "opencode" && !m.is_empty());
        // A server that can't be reached doesn't keep OpenCode from starting (nor a
        // restored pane from coming back to its conversation): it starts without.
        let unreached = |error: anyhow::Error| {
            format!("OpenCode started without your model server · {error:#}")
        };
        let server = match program {
            "opencode" => crate::model_server::endpoint().unwrap_or_else(|error| {
                warning = Some(unreached(error));
                None
            }),
            _ => None,
        };
        if let Some(server) = server {
            let v2 = local_ai::opencode_standalone();
            // OpenCode 2's Ollama provider finds the models itself; the others are
            // told them, asked again when the one you chose isn't among them.
            let told = !(v2 && server.kind == crate::model_server::Kind::Ollama);
            let mut models = crate::model_server::known_models();
            if told
                && (models.is_empty() || chosen.is_some_and(|c| !models.iter().any(|m| m.id == c)))
            {
                match crate::model_server::models() {
                    Ok(listed) => models = listed,
                    Err(error) => warning = Some(format!("{error:#}")),
                }
            }
            let (extra, vars) = crate::model_server::opencode(&server, chosen, &models, v2);
            args.extend(extra);
            env = vars;
        } else if let Some(model) = chosen.filter(|_| !crate::model_server::configured()) {
            let (extra, vars) = local_ai::opencode_on(model, local_ai::opencode_standalone());
            args.extend(extra);
            env = vars;
        }
        Ok(AgentRun {
            run: (program.into(), args, env),
            replay,
            session,
            warning,
        })
    }
    /// `:font`, `:font + | - | reset` (zoom), `:font size N`, `:font family NAME`, `:font list`.
    fn font_command(&mut self, arg: &str) -> Result<()> {
        use crate::fonts;
        if let Some(step) = textsize::Step::parse(arg) {
            self.change_text_size(step);
            return Ok(());
        }
        let term = fonts::detect();
        let (verb, rest) = arg
            .split_once(char::is_whitespace)
            .map(|(a, b)| (a, b.trim()))
            .unwrap_or((arg, ""));
        let message = match verb {
            "" => fonts::summary(term),
            "size" => {
                let size = textsize::points(rest).context("Usage: :font size 12.5")?;
                return self.font_size(size);
            }
            "family" | "face" => fonts::set_family(term, rest)?,
            "list" => {
                let all = fonts::list()?;
                let shown: Vec<&str> = all.iter().take(12).map(String::as_str).collect();
                format!(
                    "{} monospace fonts: {}{} · :font family \"Name\"",
                    all.len(),
                    shown.join(", "),
                    if all.len() > shown.len() { ", …" } else { "" }
                )
            }
            size if textsize::points(size).is_some() => {
                return self.font_size(textsize::points(size).expect("checked"))
            }
            _ => bail!(
                "Use :font, :font + / - / reset, :font size 12.5, :font family \"Name\", :font list"
            ),
        };
        self.notice(message);
        Ok(())
    }
    fn toggle_help(&mut self) {
        self.help = !self.help;
        self.help_focus = self.help;
        self.help_scroll = 0;
        if self.help {
            self.notice(
                "Field guide · ↑↓ PgUp PgDn scroll · Esc back to work (it stays open) · F1 closes",
            );
        }
    }
    pub fn open_picker(&mut self) {
        let mut themes: Vec<ThemeChoice> = config::available_themes()
            .into_iter()
            .map(|name| ThemeChoice {
                origin: config::theme_origin(&name),
                light: config::load_theme(&name).is_ok_and(|theme| theme.is_light()),
                name,
            })
            .collect();
        // Already by name; the sort keeps that within each group.
        themes.sort_by_key(|theme| !theme.light);
        let original = self.config.theme.clone();
        let selected = themes.iter().position(|t| t.name == original).unwrap_or(0);
        self.picker = Some(ThemePicker {
            shown: (0..themes.len()).collect(),
            themes,
            selected,
            filter: String::new(),
            original,
        });
        self.notice(format!(
            "Themes: ↑↓ preview · type to filter · Enter keeps · Esc cancels · add your own in {}",
            config::themes_dir().display()
        ));
    }
    fn picker_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(picker) = &mut self.picker else {
            return Ok(());
        };
        let len = picker.shown.len();
        let mut refilter = false;
        match key.code {
            KeyCode::Esc => {
                let original = picker.original.clone();
                self.picker = None;
                self.apply_theme(&original)?;
                self.notice(format!("Theme unchanged: {original}"));
                return Ok(());
            }
            KeyCode::Enter => {
                let chosen = picker.chosen();
                self.picker = None;
                if let Some(name) = chosen {
                    self.command(&format!("theme {name}"))?;
                }
                return Ok(());
            }
            KeyCode::Up | KeyCode::BackTab if len > 0 => {
                picker.selected = (picker.selected + len - 1) % len;
            }
            KeyCode::Down | KeyCode::Tab if len > 0 => {
                picker.selected = (picker.selected + 1) % len;
            }
            KeyCode::PageUp => picker.selected = picker.selected.saturating_sub(10),
            KeyCode::PageDown if len > 0 => picker.selected = (picker.selected + 10).min(len - 1),
            KeyCode::Home => picker.selected = 0,
            KeyCode::End => picker.selected = len.saturating_sub(1),
            KeyCode::Backspace => {
                picker.filter.pop();
                refilter = true;
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                picker.filter.push(c);
                refilter = true;
            }
            _ => return Ok(()),
        }
        if refilter {
            let filter = picker.filter.to_lowercase();
            picker.shown = (0..picker.themes.len())
                .filter(|&i| picker.themes[i].name.to_lowercase().contains(&filter))
                .collect();
            picker.selected = 0;
        }
        // Live preview of the highlighted theme; not saved until Enter.
        if let Some(name) = picker.chosen() {
            if name != self.config.theme {
                if let Err(error) = self.apply_theme(&name) {
                    self.fail(format!("{name}: {error:#}"));
                }
            }
        }
        Ok(())
    }
    fn apply_theme(&mut self, name: &str) -> Result<()> {
        let theme = config::load_theme(name)?;
        self.syntax = Syntax::new(&theme);
        self.previews.clear();
        for pane in self.panes.values_mut() {
            match pane {
                Pane::Terminal(terminal) => terminal.set_theme(&theme),
                // Its answers are drawn in the theme's colors.
                Pane::Docs(view) => view.changed(),
                _ => {}
            }
        }
        self.theme = theme;
        self.config.theme = name.into();
        self.theme_stamp = config::theme_stamp(name);
        self.redraw = true;
        Ok(())
    }
    fn next_buffer(&mut self, backwards: bool) {
        if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
            self.end_visual();
        }
        if let Some(id) = self.buffer_id() {
            let id = if backwards {
                (id + self.buffers.len() - 1) % self.buffers.len()
            } else {
                (id + 1) % self.buffers.len()
            };
            self.panes.insert(self.focused, Pane::Editor(id));
        }
    }
    fn input_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.code != KeyCode::Tab {
            self.completion = None;
        }
        match key.code {
            KeyCode::Esc => {
                self.input = None;
            }
            KeyCode::Backspace => {
                self.input.as_mut().expect("input active").text.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.as_mut().expect("input active").text.push(c)
            }
            KeyCode::Enter => {
                let input = self.input.take().expect("input active");
                match input.kind {
                    InputKind::Command => self.command(input.text.trim())?,
                    InputKind::Search => {
                        if let Some(b) = self.active_buffer() {
                            b.search = input.text;
                            b.search_case = true;
                            b.search_word = false;
                            if !b.find(false) {
                                self.notice("No match");
                            }
                        }
                    }
                }
            }
            KeyCode::Tab => {
                let text = self.input.as_ref().expect("input active").text.clone();
                let kind = self.input.as_ref().expect("input active").kind;
                if kind == InputKind::Command && text.starts_with("theme ") {
                    // Repeated Tab cycles through every theme matching what was typed.
                    let (prefix, index) = match self.completion.take() {
                        Some((prefix, index)) => (prefix, index + 1),
                        None => (text["theme ".len()..].trim().to_string(), 0),
                    };
                    let matches: Vec<String> = config::available_themes()
                        .into_iter()
                        .filter(|n| n.starts_with(&prefix))
                        .collect();
                    if !matches.is_empty() {
                        let name = &matches[index % matches.len()];
                        self.input.as_mut().expect("input active").text = format!("theme {name}");
                        self.completion = Some((prefix, index));
                    }
                    return Ok(());
                }
            }
            _ => {}
        }
        Ok(())
    }
    /// A folder typed in Ctrl-p: show it, opened, in the explorer.
    fn show_folder(&mut self, path: &Path) -> Result<()> {
        let dir = path.canonicalize()?;
        if !dir.starts_with(&self.root) {
            bail!("{} is outside this project", path.display());
        }
        self.sidebar_visible = true;
        self.sidebar_focus = true;
        self.git_focus = false;
        if dir != self.root {
            self.tree.expanded.insert(dir.clone());
            self.tree.reveal(&dir);
        }
        self.notice("Folder opened in the explorer");
        Ok(())
    }
    pub fn command(&mut self, command: &str) -> Result<()> {
        // :+15 / :-15 move relative to the cursor line.
        if let Some(offset) = command
            .strip_prefix('+')
            .or_else(|| command.strip_prefix('-'))
            .and_then(|n| n.parse::<isize>().ok())
        {
            let delta = if command.starts_with('-') {
                -offset
            } else {
                offset
            };
            if let Some(b) = self.active_buffer() {
                b.move_by(0, delta);
            }
            return Ok(());
        }
        if let Ok(line) = command.parse::<usize>() {
            if let Some(b) = self.active_buffer() {
                b.goto(line);
            }
            return Ok(());
        }
        let (verb, arg) = command
            .split_once(char::is_whitespace)
            .map(|(a, b)| (a, b.trim()))
            .unwrap_or((command, ""));
        match verb {
            "w" | "write" => self.save((!arg.is_empty()).then(|| self.root.join(arg)))?,
            // Over the file even though something else changed it since it was read.
            "w!" | "write!" if arg.is_empty() => {
                let id = self.buffer_id().context("Focus an editor")?;
                self.buffers[id].claim_disk()?;
                self.save(None)?;
            }
            "wa" => {
                for id in 0..self.buffers.len() {
                    if self.buffers[id].dirty {
                        self.tidy_on_save(id);
                        self.buffers[id].save(None)?;
                        self.lsp.saved(id, &self.buffers[id]);
                        if let Some(path) = &self.buffers[id].path {
                            self.changes.saved(path);
                        }
                    }
                }
                self.notice("Saved all modified buffers");
            }
            "wq" => {
                self.save(None)?;
                self.close(false)?;
            }
            "q" => self.close(false)?,
            "q!" => self.close(true)?,
            "qa" => self.quit(false)?,
            "qa!" => self.quit(true)?,
            "e" | "edit" => {
                if arg.is_empty() {
                    bail!("Usage: :e path (creates a new file buffer if absent)");
                }
                self.open(Path::new(arg))?;
            }
            "new" => {
                self.buffers.push(Buffer::empty());
                self.add_pane(Pane::Editor(self.buffers.len() - 1), Axis::Horizontal);
            }
            // The file as it is on disk; unsaved edits stay one `u` away.
            "e!" | "edit!" | "reload!" if arg.is_empty() => {
                let id = self.buffer_id().context("Focus an editor")?;
                let path = self.buffers[id].path.clone().context("Unnamed buffer")?;
                let fresh = Buffer::open_with(&path, self.config.line_endings)?;
                let unsaved = self.buffers[id].dirty;
                self.buffers[id].load_disk(fresh);
                self.notice(if unsaved {
                    format!(
                        "Loaded {} from disk · u brings your edits back",
                        self.buffers[id].name()
                    )
                } else {
                    format!("Loaded {} from disk", self.buffers[id].name())
                });
            }
            "reload"
                if self
                    .panes
                    .get(&self.focused)
                    .is_some_and(|p| p.viewed().is_some()) =>
            {
                match self.panes.get_mut(&self.focused) {
                    Some(Pane::Sheet(view)) => view.reload(),
                    Some(Pane::Hex(view)) => view.reload(),
                    Some(Pane::Archive(view)) => view.reload(),
                    _ => {}
                }
            }
            "reload" => {
                let id = self.buffer_id().context("Focus an editor")?;
                if self.buffers[id].dirty {
                    bail!("Unsaved changes · :e! loads the file anyway (u brings yours back)");
                }
                let path = self.buffers[id].path.clone().context("Unnamed buffer")?;
                let mut fresh = Buffer::open_with(&path, self.config.line_endings)?;
                fresh.revision = self.buffers[id].revision + 1;
                self.buffers[id] = fresh;
            }
            "preview" | "md" => match arg {
                "" => self.toggle_preview()?,
                "split" | "vs" => self.split_preview()?,
                _ => bail!("Use :preview or :preview split"),
            },
            "format" | "fmt" => self.format()?,
            "font" | "fonts" => self.font_command(arg)?,
            "docs" | "manual" => {
                crate::skill::write_source()?;
                self.open(&crate::skill::manual())?;
                self.notice("Raido manual · [ ] jump between headings · F1 for the shortcut guide");
            }
            "skill" => match arg {
                "" | "install" => {
                    let places = crate::skill::install()?;
                    self.skill_ready = true;
                    self.notice(format!(
                        "Raido skill ready in {} agent folder(s) · ask your AI agent \"how do I … in Raido?\"",
                        places.len()
                    ));
                }
                "remove" => {
                    let removed = crate::skill::remove()?;
                    self.notice(format!(
                        "Removed the Raido skill from {removed} place(s) · set ai_skill = false to keep it off"
                    ));
                }
                _ => bail!("Use :skill, :skill install or :skill remove"),
            },
            "lsp" => match arg {
                "" => self.notice(self.lsp.report()),
                "restart" => {
                    self.lsp.restart();
                    self.notice("Language servers restarting");
                }
                _ => bail!("Use :lsp or :lsp restart"),
            },
            "vsplit" | "vs" => self.split_editor(Axis::Horizontal)?,
            "split" | "sp" => self.split_editor(Axis::Vertical)?,
            // :term [below|right]
            "term" | "terminal" => {
                let axis = match arg {
                    "" | "below" | "stacked" | "down" => Axis::Vertical,
                    "right" | "beside" | "side" => Axis::Horizontal,
                    _ => bail!("Use :term, :term below or :term right"),
                };
                self.open_terminal(None, Some(axis))?
            }
            "copymode" | "copy-mode" => self.enter_copy_mode(),
            "copyview" | "copy-view" => self.toggle_copy_view(),
            "collapse" => {
                self.tree.collapse_all()?;
                self.notice("Explorer folders collapsed");
            }
            "expand" => {
                self.tree.expand_all()?;
                self.notice("Explorer: selected folder expanded, with everything inside");
            }
            // :zoom in / out / reset changes the text size; bare :zoom maximizes the pane.
            // :move left|right|up|down, :flip
            "move" => {
                let direction = match arg {
                    "left" => KeyCode::Left,
                    "right" => KeyCode::Right,
                    "up" => KeyCode::Up,
                    "down" => KeyCode::Down,
                    _ => bail!("Use :move left, right, up or down"),
                };
                self.move_pane(direction);
            }
            "flip" => self.flip_split(),
            "dock" => self.dock(),
            "mouse" => match arg {
                "" => self.toggle_mouse(),
                "off" | "release" if !self.mouse_released => self.toggle_mouse(),
                "on" if self.mouse_released => self.toggle_mouse(),
                "on" | "off" | "release" => {}
                _ => bail!("Use :mouse, :mouse off (release it) or :mouse on"),
            },
            // :undock (the dock list), :undock 2, :undock claude
            "undock" => match arg {
                "" => self.open_dock_list(),
                _ => {
                    let index = arg
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| n.checked_sub(1))
                        .or_else(|| self.docked.iter().position(|d| self.pane_name(*d) == arg));
                    match index.filter(|i| *i < self.docked.len()) {
                        Some(i) => self.undock(i),
                        None => bail!("Nothing docked as {arg} · :undock lists them"),
                    }
                }
            },
            "noh" | "nohlsearch" => {
                if let Some(b) = self.active_buffer() {
                    b.search.clear();
                }
            }
            "sound" => {
                sound::play(&self.config.ai_sound);
                self.notice(format!(
                    "ai_sound = \"{}\" plays when an AI pane finishes a prompt",
                    self.config.ai_sound
                ));
            }
            "zoom" => match (arg, textsize::Step::parse(arg)) {
                ("", _) => {
                    self.zoom = !self.zoom;
                    self.sidebar_focus = false;
                }
                (_, Some(step)) => self.change_text_size(step),
                _ => bail!(
                    "Use :zoom in, :zoom out or :zoom reset (text size); :zoom maximizes the pane"
                ),
            },
            "session" => match arg {
                "" => self.notice(if !self.config.restore_session {
                    "Sessions are off (restore_session = false)".to_string()
                } else if !self.session_enabled {
                    "Session saving is off until restart; :session save turns it back on".into()
                } else if session::wanted(&self.root) {
                    format!(
                        "Session saves to {} and reopens next time",
                        session::file(&self.root).display()
                    )
                } else {
                    "No session here yet; :session save keeps this workspace for next time".into()
                }),
                "save" => {
                    self.session_enabled = true;
                    self.save_session(true)?;
                    self.notice(format!(
                        "Session saved to {}",
                        session::file(&self.root).display()
                    ));
                }
                "forget" | "clear" => {
                    session::forget(&self.root)?;
                    self.session_enabled = false;
                    self.session_json.clear();
                    self.notice(
                        "Session deleted; Raido will start fresh here (:session save undoes)",
                    );
                }
                _ => bail!("Use :session, :session save or :session forget"),
            },
            // :changes [keep|undo]: the review of what AI agents changed.
            "changes" | "review" => match arg {
                "" => self.changes_pane()?,
                "keep" => self.keep_changes(&Target::All)?,
                "undo" => {
                    self.changes_pane()?;
                    self.ask_undo(Target::All);
                }
                _ => bail!("Use :changes, :changes keep (all) or :changes undo (all)"),
            },
            "git" | "graph" => match arg {
                "" => self.git_pane()?,
                "all" => {
                    self.git_pane()?;
                    if let Some(Pane::Git(view)) = self.panes.get_mut(&self.focused) {
                        view.show_all();
                    }
                }
                "side" | "sidebar" => {
                    self.sidebar_visible = true;
                    self.sidebar_focus = true;
                    self.git_focus = true;
                }
                _ if arg.split_whitespace().count() == 1 => self.git_commit(arg)?,
                _ => bail!(
                    "Use :git (open / focus / zoom the Git pane), :git all, :git side or :git 7a3a96c (a commit)"
                ),
            },
            // :ai new (Ctrl-b n): a new conversation in the AI pane.
            "ai" if matches!(arg, "new" | "fresh") => self.new_conversation()?,
            // :ai [codex|claude|gemini|agy|local|opencode|<[ai.name]>] [model] [new] [right|below]
            // (`new`: a new conversation, not the one a closed pane was in)
            "ai" => {
                let mut program = None;
                let mut axis = None;
                let mut model = None;
                let mut fresh = false;
                for word in arg.split_whitespace() {
                    match word {
                        "new" | "fresh" if program.is_some() => fresh = true,
                        "right" | "beside" | "side" => axis = Some(Axis::Horizontal),
                        "below" | "stacked" | "down" => axis = Some(Axis::Vertical),
                        name if program.is_none()
                            && (AGENTS.iter().any(|a| a.1 == name)
                                || self.config.ai.contains_key(name)) =>
                        {
                            program = Some(name)
                        }
                        name if program.is_some() && model.is_none() => model = Some(name),
                        _ => bail!(
                            "Use :ai [codex|claude|gemini|agy|local|opencode|<your [ai.name]>] [model] [new] [right|below]"
                        ),
                    }
                }
                match program {
                    // `:ai opencode` alone asks which of your Ollama models first.
                    Some("opencode") if model.is_none() && self.offers_models() => {
                        self.open_ai(axis)?;
                        self.choose_opencode_model();
                    }
                    Some(program) => {
                        let axis = axis.unwrap_or_else(|| self.ai_axis());
                        self.launch(program, model, Some(axis), fresh)?;
                    }
                    None => self.open_ai(axis)?,
                }
            }
            "theme" if !arg.is_empty() => {
                self.apply_theme(arg)?;
                self.theme_stamp = config::theme_stamp(arg);
                let origin = match (arg, config::theme_file(arg)) {
                    (crate::omarchy::FOLLOW, _) => format!(
                        " · follows Omarchy ({})",
                        crate::omarchy::current_name().unwrap_or_else(|| "current theme".into())
                    ),
                    (_, Some(path)) => format!(" · {}", path.display()),
                    (_, None) => " · built in".into(),
                };
                // The choice is remembered for the next launch.
                match config::save_theme(arg) {
                    Ok(_) => self.notice(format!("Theme: {arg}{origin} · saved as default")),
                    Err(error) => self.fail(format!("Theme: {arg} (not saved: {error:#})")),
                }
            }
            "theme" | "themes" => self.open_picker(),
            "render" => self.switch_rendered()?,
            "ask" => self.docs(arg)?,
            "ask-with" => self.ask_with(arg)?,
            "mention" => self.mention()?,
            "image" | "screenshot" => self.attach_image()?,
            "explain" => self.explain_commit(arg)?,
            // :ide, Claude Code's connection to Raido.
            "ide" => {
                let status = match &self.ide {
                    Some(ide) if ide.connected() > 0 => format!(
                        "Claude Code connected ({}) · it sees the file you're on and the lines you select · port {}",
                        ide.connected(),
                        ide.port()
                    ),
                    Some(ide) => format!(
                        "Waiting for Claude Code on port {}: start it in an AI pane (Ctrl-b a, 2), or /ide in Claude elsewhere",
                        ide.port()
                    ),
                    None if !self.config.claude_ide => {
                        "Claude Code's IDE connection is off (claude_ide = false in config.toml)".into()
                    }
                    None => "No IDE connection: Claude Code wasn't found when Raido started".into(),
                };
                self.notice(status);
            }
            "minimap" => {
                self.config.minimap = match arg {
                    "" => !self.config.minimap,
                    "on" => true,
                    "off" => false,
                    _ => bail!("Use :minimap, :minimap on or :minimap off"),
                };
                self.notice(if self.config.minimap {
                    "Minimap on, beside editors wide enough for it · minimap = false in config.toml turns it off for good"
                } else {
                    "Minimap off · :minimap brings it back · minimap = false in config.toml keeps it off"
                });
            }
            // How the file is written: :encoding says, :encoding NAME saves it as
            // NAME from now on, :encoding! NAME reads it again as NAME.
            "encoding" | "enc" | "encoding!" | "enc!" => {
                let id = self.buffer_id().context("Focus an editor")?;
                let b = &self.buffers[id];
                let current = b.encoding.name(b.bom);
                if arg.is_empty() {
                    self.notice(format!(
                        "{} is {current} · :encoding utf-8 saves it as UTF-8 · :encoding! NAME reads it again as NAME",
                        b.name()
                    ));
                    return Ok(());
                }
                let (encoding, bom) = crate::encoding::by_name(arg).with_context(|| {
                    format!("Unknown encoding {arg} · try utf-8, utf-16le, latin1, windows-1254, shift_jis")
                })?;
                let name = encoding.name(bom);
                if verb.ends_with('!') {
                    let unsaved = self.buffers[id].dirty;
                    self.buffers[id].reread_as(encoding)?;
                    self.notice(if unsaved {
                        format!("Read again as {name} · u brings your edits back")
                    } else {
                        format!("Read again as {name}")
                    });
                    return Ok(());
                }
                let b = &mut self.buffers[id];
                if let Err(c) = crate::encoding::encode(&b.text.to_string(), encoding, bom) {
                    bail!("{c} can't be written in {name}");
                }
                if (b.encoding, b.bom) != (encoding, bom) {
                    b.encoding = encoding;
                    b.bom = bom;
                    b.dirty = true;
                    b.revision += 1;
                }
                self.notice(format!("Saves as {name} from {current} · :w writes it"));
            }
            "set" => match arg {
                "rnu" | "relativenumber" => self.config.relative_numbers = true,
                "nornu" | "norelativenumber" => self.config.relative_numbers = false,
                _ => bail!("Supported: :set rnu / :set nornu"),
            },
            "files" => {
                self.sidebar_visible = true;
                self.sidebar_focus = true;
                self.git_focus = false;
            }
            "help" | "h" => self.toggle_help(),
            "bn" => self.next_buffer(false),
            "bp" => self.next_buffer(true),
            "run" => {
                let plugin = self.config.plugins.get(arg).cloned().with_context(|| {
                    format!(
                        "Unknown plugin: {arg}. Configure it in {}/config.toml",
                        config::config_dir().display()
                    )
                })?;
                self.open_terminal(Some((&plugin.program, plugin.args)), Some(Axis::Vertical))?;
                if let Some(Pane::Terminal(t)) = self.panes.get_mut(&self.focused) {
                    t.launch = Launch::Command { name: arg.into() };
                }
            }
            "" => {}
            _ => bail!("Unknown command: {verb}. F1 for help"),
        }
        Ok(())
    }
}

/// Columns the panes keep beside the sidebar: in a narrower window it hides by
/// itself ([`App::sidebar_room`]).
pub const PANES_BESIDE_SIDEBAR: u16 = 70;
/// Rows a window needs for the sidebar, and for its Git section under the explorer.
pub const SIDEBAR_ROWS: u16 = 16;
pub const GIT_SECTION_ROWS: u16 = 24;

/// Entries PgUp / PgDn move in the sidebar's lists (files, Git changes, search
/// results): a short hop that keeps your place, not a whole screenful.
const SIDEBAR_PAGE: isize = 5;
/// Two clicks on one cell within this make a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// A `.json` file: `:format` lays it out without a language server.
/// The CLIs "auto" tries for the docs that are installed here, in its order, and
/// whether a local model (Ollama, or your model server) is too.
fn docs_installed() -> (Vec<&'static str>, bool) {
    use crate::summary::Agent;
    let programs = ["claude", "codex", "gemini", "agy", "opencode"]
        .into_iter()
        .filter(|p| Agent::parse(p).installed())
        .collect();
    (programs, Agent::Local(None).installed())
}

fn is_json(buffer: &Buffer) -> bool {
    buffer
        .path
        .as_deref()
        .and_then(Path::extension)
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
}
/// How often files on screen are compared with the disk, for an AI's edits.
const DISK_CHECK: Duration = Duration::from_millis(250);
/// The local model an AI pane started on, when it's known not to read images: the
/// Local LLM and OpenCode on Ollama (which says, here or on your model server) or
/// on a vLLM server (judged by the model's name, as OpenCode is told).
fn blind_local_model(launch: &Launch) -> Option<String> {
    let Launch::Agent { name, model, .. } = launch else {
        return None;
    };
    let model = model.as_deref().filter(|m| !m.is_empty())?;
    if !matches!(name.as_str(), "local" | "opencode") {
        return None;
    }
    let sees = match crate::model_server::endpoint().ok().flatten() {
        Some(server) if server.kind == crate::model_server::Kind::Ollama => {
            crate::model_server::ollama_sees_images(&server.root, server.key.as_deref(), model)
        }
        Some(_) => Some(crate::model_server::sees_images(model)),
        None => {
            let host = std::env::var("OLLAMA_HOST").ok();
            let root = crate::screenshot::local_ollama(host.as_deref());
            crate::model_server::ollama_sees_images(&root, None, model)
        }
    };
    (sees == Some(false)).then(|| model.to_string())
}
/// A press that moved one cell this quickly is a click whose pointer slipped.
const SLIP: Duration = Duration::from_millis(300);
/// How often AI panes' conversations are checked for the model and effort in use:
/// a look at each one's size, so a switch shows within a quarter of a second.
const MODEL_CHECK: Duration = Duration::from_millis(250);
/// How often a Codex pane's new conversation is looked for.
const CODEX_FIND: Duration = Duration::from_secs(1);

/// The word (letters, digits, `_`) under or just before the cursor, and where it
/// starts (a char index).
fn word_at(b: &Buffer) -> Option<(String, usize)> {
    let line: Vec<char> = b.line(b.row).chars().collect();
    let word = |i: usize| {
        line.get(i)
            .is_some_and(|c| c.is_alphanumeric() || *c == '_')
    };
    let mut at = b.col.min(line.len());
    if !word(at) && at > 0 && word(at - 1) {
        at -= 1;
    }
    if !word(at) {
        return None;
    }
    let start = (0..=at).rev().take_while(|&i| word(i)).last()?;
    let end = (at..line.len()).take_while(|&i| word(i)).last()? + 1;
    let text = line[start..end].iter().collect();
    Some((text, b.text.line_to_char(b.row) + start))
}

/// What an AI pane is asked to explain and review a commit with: one line, so it
/// arrives as a single message in any agent.
fn explain_prompt(hash: &str, short: &str, subject: &str) -> String {
    format!(
        "Explain and review commit {short} (\"{subject}\") in this repository, without changing \
any files. Read its message and changes with `git show --stat --patch {hash}`, and the code \
around them where it helps. Then answer briefly, in four parts: 1) Summary: what the commit \
does and why, from its message and its code. 2) How it works: the new or changed code and \
how the pieces fit together. 3) Review: bugs, risks, edge cases, missing tests, and anything \
worth a second look, with file and line. 4) Verdict: one line."
    )
}

/// Letters, digits and `_`: what identifiers are made of.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Word-wise arrows: Option+←/→ on a Mac (Terminal.app and Ghostty send them as
/// Esc b / Esc f, which arrive as Alt+b / Alt+f), Alt+←/→, and Ctrl+←/→ on Linux
/// and Windows. Returns (backwards, extend the selection).
fn word_key(key: KeyEvent) -> Option<(bool, bool)> {
    let m = key.modifiers;
    let shift = m.contains(KeyModifiers::SHIFT);
    match key.code {
        KeyCode::Left | KeyCode::Right
            if m.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
        {
            Some((key.code == KeyCode::Left, shift))
        }
        KeyCode::Char(c @ ('b' | 'f' | 'B' | 'F'))
            if m.contains(KeyModifiers::ALT) && !m.contains(KeyModifiers::CONTROL) =>
        {
            Some((
                c.eq_ignore_ascii_case(&'b'),
                shift || c.is_ascii_uppercase(),
            ))
        }
        _ => None,
    }
}

/// Keys that move the cursor in every mode (and extend a selection with Shift).
fn is_motion(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
    )
}

/// Normal-mode motions that also extend a `v`/`V` selection.
/// How much an edit `(start, end, text)` lengthens the text before what follows it.
fn grows(edit: &(usize, usize, String)) -> isize {
    edit.2.chars().count() as isize - (edit.1 - edit.0) as isize
}

/// The key `gc` waits on: a second `c` comments out lines (`gcc`).
const COMMENT_LINES: char = '\u{1}';

/// j / k / ↓ / ↑ after an operator: lines down or up from the cursor's.
fn is_line_motion(code: KeyCode) -> bool {
    matches!(code, KeyCode::Char('j' | 'k') | KeyCode::Down | KeyCode::Up)
}

/// The lines `count` j's or k's (`code`) reach from `row`, the row included, as the
/// first and last of them; kept inside the `lines` there are.
fn line_reach(row: usize, count: usize, lines: usize, code: KeyCode) -> (usize, usize) {
    if matches!(code, KeyCode::Char('k') | KeyCode::Up) {
        (row.saturating_sub(count), row)
    } else {
        (row, (row + count).min(lines.saturating_sub(1)))
    }
}

fn is_vim_motion(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Char('h' | 'j' | 'k' | 'l' | 'w' | 'b' | '0' | '$' | '^' | 'G' | 'g' | '1'..='9')
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.event(Event::Key(KeyEvent::new(code, modifiers)));
    }
    #[test]
    fn keyboard_edit_save_search_jump_and_dirty_quit_guard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.rs");
        std::fs::write(&path, "first\nsecond\nthird\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path.clone()), false).unwrap();
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        app.event(Event::Paste("λ ".into()));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.quit(false).is_err());
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "λ first\nsecond\nthird\n"
        );
        app.command("3").unwrap();
        assert_eq!(app.active_buffer().unwrap().row, 2);
        app.active_buffer().unwrap().search = "second".into();
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        assert_eq!(app.active_buffer().unwrap().row, 1);
        assert!(app.quit(false).is_ok());
    }
    #[test]
    fn a_text_size_raido_sets_is_kept_for_next_time_and_reset_forgets_it() {
        use textsize::{Changed, Remember};
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let answer = |app: &mut App, status: &str, remember| {
            let (send, receive) = std::sync::mpsc::channel();
            send.send(Ok(Changed {
                status: status.into(),
                remember,
            }))
            .unwrap();
            app.text_size = Some(receive);
            app.tick();
        };
        answer(&mut app, "Text size 13.3 pt", Remember::Size(13.3));
        assert_eq!(app.config.font_size, Some(13.3));
        assert!(
            app.message
                .contains("13.3 pt · kept for next time · Ctrl-b 0"),
            "{}",
            app.message
        );
        answer(&mut app, "Text size 14 pt, the default", Remember::Default);
        assert_eq!(app.config.font_size, None);
        assert!(
            app.message.contains("the default · kept for next time"),
            "{}",
            app.message
        );
        // A terminal that sized itself has nothing Raido could set next time.
        app.config.font_size = Some(12.0);
        answer(&mut app, "Text bigger", Remember::Nothing);
        assert_eq!(
            (app.config.font_size, app.message.as_str()),
            (Some(12.0), "Text bigger")
        );
        assert!(app.text_size.is_none());
    }
    #[test]
    fn nmap_scans_open_as_reports_and_e_shows_the_raw_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.nmap");
        std::fs::write(
            &path,
            "# Nmap 7.94 scan initiated Mon Nov 10 12:00:00 2025 as: nmap -sV 10.0.0.1\n\
             Nmap scan report for 10.0.0.1\nHost is up (0.0012s latency).\n\
             PORT   STATE SERVICE VERSION\n22/tcp open  ssh     OpenSSH 9.6\n\
             # Nmap done at Mon Nov 10 12:00:10 2025 -- 1 IP address (1 host up) scanned in 10.00 seconds\n",
        )
        .unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let preview = |app: &App| matches!(app.panes.get(&app.focused), Some(Pane::Preview(_)));
        assert!(preview(&app), "opens as a report");
        let backend = ratatui::backend::TestBackend::new(120, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        for needle in [
            "NMAP 7.94",
            "OpenSSH 9.6",
            "Nmap report  ·  1 host up  ·  1 open port",
            "[ ] hosts",
        ] {
            assert!(screen.contains(needle), "Missing {needle}");
        }
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        assert!(!preview(&app));
        assert!(app.message.contains("Raw Nmap output"), "{}", app.message);
        app.command("preview").unwrap();
        assert!(preview(&app));
    }
    #[test]
    fn a_count_before_dd_and_yy_takes_that_many_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "1\n2\n3\n4\n5\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let text = |app: &mut App| app.active_buffer().unwrap().text.to_string();
        let keys = |app: &mut App, keys: &str| {
            for c in keys.chars() {
                press(app, KeyCode::Char(c), KeyModifiers::NONE);
            }
        };
        keys(&mut app, "j3dd");
        assert_eq!(text(&mut app), "1\n5\n");
        assert_eq!(app.clipboard.paste(), ("2\n3\n4\n".into(), true));
        // One undo brings all of them back; d3d counts like 3dd.
        keys(&mut app, "ud3d");
        assert_eq!(text(&mut app), "1\n5\n");
        keys(&mut app, "u");
        // A count past the end takes the lines that are left.
        keys(&mut app, "4G99dd");
        assert_eq!(text(&mut app), "1\n2\n3\n");
        keys(&mut app, "ugg17dd");
        assert_eq!(text(&mut app), "");
        keys(&mut app, "ugg2yy");
        assert_eq!(app.clipboard.paste(), ("1\n2\n".into(), true));
        assert_eq!(text(&mut app), "1\n2\n3\n4\n5\n");
    }
    /// d3j, y2k, gc1j: an operator takes the cursor's line and the ones a count of
    /// j or k reaches, the distance relative numbers show, as in Vim.
    #[test]
    fn operators_take_the_lines_a_relative_jump_reaches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.py");
        std::fs::write(&path, "1\n2\n3\n4\n5\n6\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        app.command("set rnu").unwrap();
        let text = |app: &mut App| app.active_buffer().unwrap().text.to_string();
        let row = |app: &mut App| app.active_buffer().unwrap().row;
        let keys = |app: &mut App, keys: &str| {
            for c in keys.chars() {
                press(app, KeyCode::Char(c), KeyModifiers::NONE);
            }
        };
        keys(&mut app, "jd2");
        assert!(
            app.message.contains("deletes this line and 2 below"),
            "{}",
            app.message
        );
        keys(&mut app, "j");
        assert_eq!(text(&mut app), "1\n5\n6\n");
        assert_eq!(app.clipboard.paste(), ("2\n3\n4\n".into(), true));
        assert_eq!(row(&mut app), 1);
        // One undo brings them back; dk is the line and the one above.
        keys(&mut app, "u4Gdk");
        assert_eq!(text(&mut app), "1\n2\n5\n6\n");
        // y2k copies up to two lines above, the cursor going to the top of them.
        keys(&mut app, "u5Gy2k");
        assert_eq!(app.clipboard.paste(), ("3\n4\n5\n".into(), true));
        assert_eq!(row(&mut app), 2);
        assert_eq!(text(&mut app), "1\n2\n3\n4\n5\n6\n");
        // y3j leaves the cursor; a count past the end takes what's left.
        keys(&mut app, "y3j");
        assert_eq!(app.clipboard.paste(), ("3\n4\n5\n6\n".into(), true));
        assert_eq!(row(&mut app), 2);
        keys(&mut app, "5Gd9j");
        assert_eq!(text(&mut app), "1\n2\n3\n4\n");
        // gc1j comments this line and the next.
        keys(&mut app, "uggjgc1j");
        assert_eq!(text(&mut app), "1\n# 2\n# 3\n4\n5\n6\n");
    }
    /// A line a language server marks says why after its text, faint; the cursor's
    /// line has it in the footer instead, and `inline_diagnostics = false` hides it.
    #[test]
    fn a_marked_line_says_why_after_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("check.py");
        std::fs::write(&path, "import re\nx = re.search(a, b).group(1)\ny = 2\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let mark = |row, severity, message: &str| crate::lsp::Diagnostic {
            row,
            start: 0,
            end: 1,
            severity,
            message: message.into(),
        };
        app.lsp.diagnostics.insert(
            id,
            vec![
                mark(1, 1, "\"group\" is not a known attribute of \"None\""),
                mark(2, 4, "y is not accessed"),
            ],
        );
        let line = |rows: &[String], text: &str| -> String {
            rows.iter()
                .find(|r| r.contains(text))
                .cloned()
                .unwrap_or_default()
        };
        let rows = screen(&mut app, 120, 20);
        let marked = line(&rows, "re.search");
        assert!(
            marked.contains("group(1)   \"group\" is not a known attribute of \"None\""),
            "{marked}"
        );
        // A hint's dot is faint enough: no message.
        assert!(!line(&rows, "y = 2").contains("not accessed"));
        // Narrow, the message is cut to fit.
        let rows = screen(&mut app, 105, 20);
        let marked = line(&rows, "re.search");
        assert!(
            marked.contains("\"group\" is") && marked.contains('…'),
            "{marked}"
        );
        // Too narrow for a few words: only the dot. (Here the sidebar has hidden.)
        let rows = screen(&mut app, 47, 20);
        assert!(!line(&rows, "re.search").contains("group\" is"));
        // On the cursor's line it's in the footer, not after the text.
        app.command("2").unwrap();
        let rows = screen(&mut app, 120, 20);
        assert!(!line(&rows, "re.search").contains("known attribute"));
        assert!(rows.iter().any(|r| r.contains("● \"group\" is not")));
        app.command("1").unwrap();
        app.config.inline_diagnostics = false;
        let rows = screen(&mut app, 120, 20);
        assert!(!line(&rows, "re.search").contains("known attribute"));
    }
    #[test]
    fn option_and_cmd_arrows_move_by_word_and_line_like_a_mac() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.js");
        std::fs::write(&path, "let count = value;\nnext line\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let col = |app: &App| (app.buffers[id].row, app.buffers[id].col);
        let alt = KeyModifiers::ALT;
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        // Terminal.app sends Option+→ / ← as Esc f / Esc b: Alt+f / Alt+b.
        press(&mut app, KeyCode::Char('f'), alt);
        assert_eq!(col(&app), (0, 3), "end of let");
        press(&mut app, KeyCode::Right, alt);
        assert_eq!(col(&app), (0, 9), "end of count");
        press(&mut app, KeyCode::Char('b'), alt);
        assert_eq!(col(&app), (0, 4));
        assert_eq!(app.mode, Mode::Insert, "nothing typed");
        // Shift+Option selects a word; typing replaces it.
        press(&mut app, KeyCode::Right, alt | KeyModifiers::SHIFT);
        assert_eq!(app.selection(), Some((4, 9)));
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        assert!(app.buffers[id]
            .text
            .to_string()
            .starts_with("let n = value;"));
        // Option+Backspace deletes the word before the cursor.
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        press(&mut app, KeyCode::Backspace, alt);
        assert!(app.buffers[id]
            .text
            .to_string()
            .starts_with("let n = value\n"));
        press(&mut app, KeyCode::Backspace, alt);
        assert!(app.buffers[id].text.to_string().starts_with("let n = \n"));
        // Cmd+arrows, where the terminal passes Cmd on.
        let cmd = KeyModifiers::SUPER;
        press(&mut app, KeyCode::Left, cmd);
        assert_eq!(col(&app), (0, 0));
        press(&mut app, KeyCode::Right, cmd | KeyModifiers::SHIFT);
        assert_eq!(app.selection(), Some((0, 8)));
        press(&mut app, KeyCode::Down, cmd);
        assert_eq!(app.mode, Mode::Insert, "a plain one ends the selection");
        assert_eq!(col(&app), (2, 0));
        press(&mut app, KeyCode::Up, cmd);
        assert_eq!(col(&app), (0, 0));
        // Ctrl+arrows (Linux, Windows) move by word too.
        press(&mut app, KeyCode::Right, KeyModifiers::CONTROL);
        assert_eq!(col(&app), (0, 3));
    }
    #[test]
    fn ctrl_p_finds_files_by_a_few_letters_recent_ones_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for file in [
            "src/main.rs",
            "src/model/user.rs",
            "src/markdown.rs",
            "scripts/run.sh",
            "notes.md",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        }
        let mut app = App::new(root.clone(), None, false).unwrap();
        let typed = |app: &mut App, keys: &str| {
            for c in keys.chars() {
                let code = match c {
                    '\n' => KeyCode::Enter,
                    c => KeyCode::Char(c),
                };
                press(app, code, KeyModifiers::NONE);
            }
        };
        let settle = |app: &mut App| {
            for _ in 0..300 {
                app.tick();
                if app.finder.as_ref().is_some_and(|f| !f.loading()) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("the file list never came");
        };
        let name = |app: &App| app.buffers[app.buffer_id().unwrap()].name();
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        settle(&mut app);
        assert_eq!(app.finder.as_ref().unwrap().files.len(), 5);
        // A few letters in order: src/main.rs, not markdown or model.
        typed(&mut app, "mnrs");
        assert_eq!(app.finder.as_ref().unwrap().chosen(), Some("src/main.rs"));
        // Drawn over the editor: the query, then the name and, dimmed, its folder.
        let drawn = screen(&mut app, 100, 24).join("\n");
        assert!(drawn.contains("OPEN FILE · 5 files"), "{drawn}");
        assert!(drawn.contains("› mnrs"), "{drawn}");
        assert!(drawn.contains("main.rs  src"), "{drawn}");
        typed(&mut app, "\n");
        assert!(app.finder.is_none());
        assert!(name(&app).contains("main.rs"));
        // To a line: user.rs:3.
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        settle(&mut app);
        typed(&mut app, "user:3\n");
        assert!(name(&app).contains("user.rs"));
        assert_eq!(app.buffers[app.buffer_id().unwrap()].row, 2);
        // With nothing typed, the files opened last come first; ↓ and Esc.
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        settle(&mut app);
        let finder = app.finder.as_ref().unwrap();
        assert_eq!(finder.chosen(), Some("src/model/user.rs"));
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.finder.as_ref().unwrap().chosen(), Some("src/main.rs"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.finder.is_none());
        assert!(name(&app).contains("user.rs"));
        // A paste goes into the query; a name nothing matches makes a new file.
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        settle(&mut app);
        app.event(Event::Paste("src/new.rs".into()));
        assert_eq!(app.finder.as_ref().unwrap().query, "src/new.rs");
        assert_eq!(app.finder.as_ref().unwrap().chosen(), None);
        typed(&mut app, "\n");
        assert!(
            name(&app).contains("new.rs"),
            "{} · {}",
            name(&app),
            app.message
        );
        // A folder typed shows in the explorer, opened.
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        settle(&mut app);
        typed(&mut app, "src/model\n");
        let model = root.join("src/model");
        assert!(app.sidebar_focus && !app.git_focus);
        assert!(app.tree.expanded.contains(&model));
    }
    #[test]
    fn typing_python_indents_after_a_colon_and_closes_brackets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.py");
        std::fs::write(&path, "").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let keys = |app: &mut App, text: &str| {
            for c in text.chars() {
                let code = if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                };
                press(app, code, KeyModifiers::NONE);
            }
        };
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        keys(&mut app, "def testfunc():\nprint(\"hi\")");
        assert_eq!(
            app.buffers[id].text.to_string(),
            "def testfunc():\n    print(\"hi\")"
        );
        // Select a word with Shift+Option and type [ to wrap it.
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        press(
            &mut app,
            KeyCode::Left,
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        );
        assert!(app.selection().is_some());
        keys(&mut app, "[");
        assert!(app.buffers[id]
            .text
            .to_string()
            .ends_with("print(\"[hi]\")"));
        // o in normal mode indents like Enter; the switches turn it off.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.buffers[id].row = 0;
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        assert_eq!(app.buffers[id].line(1), "    ");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.config.auto_pairs = false;
        app.config.smart_indent = false;
        press(&mut app, KeyCode::Char('A'), KeyModifiers::NONE);
        keys(&mut app, "(\n");
        assert!(app.buffers[id].text.to_string().contains("    (\n    \n"));
    }
    #[test]
    fn page_keys_move_through_the_explorer_a_few_entries_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..80 {
            std::fs::write(dir.path().join(format!("file{n:02}.txt")), "").unwrap();
        }
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.sidebar_focus = true;
        screen(&mut app, 100, 30);
        let start = app.tree.selected;
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.tree.selected, start + SIDEBAR_PAGE as usize);
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.tree.selected, start + 6 * SIDEBAR_PAGE as usize);
        // The list scrolls along: the selected file is on screen.
        let name = app.tree.entries[app.tree.selected]
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            screen(&mut app, 100, 30).join("\n").contains(&name),
            "{name}"
        );
        for _ in 0..6 {
            press(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
        }
        assert_eq!(app.tree.selected, start);
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        assert_eq!(app.tree.selected, app.tree.entries.len() - 1);
        press(&mut app, KeyCode::Home, KeyModifiers::NONE);
        assert_eq!(app.tree.selected, 0);
    }

    #[test]
    fn the_sidebar_hides_in_a_small_window_and_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("notes.txt"), "hello\n").unwrap();
        let mut app = App::new(root.clone(), Some(root.join("notes.txt")), false).unwrap();
        let drawn = |app: &mut App, width, height| screen(app, width, height).join("\n");
        // With room: the explorer and the Git section under it.
        let wide = drawn(&mut app, 120, 30);
        assert!(wide.contains("EXPLORER") && wide.contains("GIT / TREE"));
        // Narrow: it hides, says why once, and the code gets the width.
        let narrow = drawn(&mut app, 90, 30);
        assert!(!narrow.contains("EXPLORER"));
        assert!(app.message.contains("Sidebar hidden"), "{}", app.message);
        assert!(
            drawn(&mut app, 120, 30).contains("EXPLORER"),
            "back with room"
        );
        // Short: the Git section goes first, then the sidebar.
        let short = drawn(&mut app, 120, 20);
        assert!(short.contains("EXPLORER") && !short.contains("GIT / TREE"));
        assert!(!drawn(&mut app, 120, 14).contains("EXPLORER"));
        // Asked for in a small window, they show while you use them.
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(drawn(&mut app, 90, 20).contains("EXPLORER"));
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(
            !drawn(&mut app, 90, 20).contains("EXPLORER"),
            "back to the code"
        );
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('g'), KeyModifiers::NONE);
        assert!(drawn(&mut app, 120, 20).contains("GIT / TREE"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.sidebar_focus = false;
        assert!(!drawn(&mut app, 90, 20).contains("EXPLORER"));
        // Ctrl-b s keeps it; again, it hides as before.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('s'), KeyModifiers::NONE);
        let kept = drawn(&mut app, 90, 20);
        assert!(kept.contains("EXPLORER") && kept.contains("GIT / TREE"));
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('s'), KeyModifiers::NONE);
        assert!(!drawn(&mut app, 90, 20).contains("EXPLORER"));
        assert!(!app.sidebar_visible && !app.sidebar_pinned);
        // auto_hide_sidebar = false keeps them in any window but a very narrow one.
        app.sidebar_visible = true;
        app.config.auto_hide_sidebar = false;
        let off = drawn(&mut app, 90, 20);
        assert!(off.contains("EXPLORER") && off.contains("GIT / TREE"));
        assert!(!drawn(&mut app, 60, 20).contains("EXPLORER"));
    }

    #[test]
    fn ctrl_f_in_the_explorer_finds_names_and_text_in_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/main.py"),
            "import os\n\ndef main():\n    total = count(1)\n",
        )
        .unwrap();
        std::fs::write(root.join("counter.txt"), "nothing\n").unwrap();
        let mut app = App::new(root.clone(), Some(root.join("counter.txt")), false).unwrap();
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        for c in "count".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        let start = Instant::now();
        while app.explorer_search.as_ref().unwrap().running
            && start.elapsed() < Duration::from_secs(10)
        {
            app.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
        let shown = screen(&mut app, 120, 30).join("\n");
        assert!(
            shown.contains("SEARCH") && shown.contains("2 results in 2 files"),
            "{shown}"
        );
        assert!(shown.contains("total = count(1)"));
        // Down previews the line; Enter opens it with the cursor on the match.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert!(app.sidebar_focus, "previewing keeps the explorer focused");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!app.sidebar_focus);
        let b = &app.buffers[app.buffer_id().unwrap()];
        assert!(b.name().contains("main.py"));
        assert_eq!((b.row, b.col, b.search.as_str()), (3, 12, "count"));
        // Back in the explorer, the search is still there; Esc returns to the tree.
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(screen(&mut app, 120, 30).join("\n").contains("SEARCH"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.explorer_search.is_none());
        assert!(screen(&mut app, 120, 30).join("\n").contains("EXPLORER"));
    }
    #[test]
    fn suggestions_pop_up_while_typing_without_a_language_server() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.js");
        std::fs::write(&path, "const totalCount = 1;\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let keys = |app: &mut App, text: &str| {
            for c in text.chars() {
                let code = if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                };
                press(app, code, KeyModifiers::NONE);
            }
        };
        let labels = |app: &App| -> Vec<String> {
            app.menu
                .as_ref()
                .map(|m| m.shown.iter().map(|&i| m.items[i].label.clone()).collect())
                .unwrap_or_default()
        };
        press(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        keys(&mut app, "t");
        assert!(app.menu.is_none(), "one letter is not enough");
        keys(&mut app, "o");
        assert_eq!(labels(&app), vec!["totalCount"]);
        let shown = screen(&mut app, 100, 20).join("\n");
        assert!(shown.contains("totalCount"), "{shown}");
        // Enter is a new line until a suggestion is picked; Tab takes it.
        keys(&mut app, "\nto");
        assert!(app.buffers[id].text.to_string().contains("\nto\nto"));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(app.buffers[id].text.to_string().ends_with("\ntotalCount"));
        // Keywords too; ↓ picks one, and then Enter takes it.
        keys(&mut app, "\nfun");
        assert_eq!(labels(&app), vec!["function"]);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.buffers[id].text.to_string().ends_with("\nfunction"));
        // autocomplete = false: nothing pops up, Ctrl-Space (or Ctrl-n) still asks.
        app.config.autocomplete = false;
        keys(&mut app, " tot");
        assert!(app.menu.is_none());
        press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
        assert_eq!(labels(&app), vec!["totalCount"]);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.menu.is_none());
        press(&mut app, KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert_eq!(labels(&app), vec!["totalCount"]);
    }
    #[test]
    fn suggestions_stay_out_of_strings_and_comments_and_close_when_typed_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.go");
        std::fs::write(
            &path,
            "package main\n\nfunc greeting() string {\n\treturn \"\"\n}\n",
        )
        .unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let keys = |app: &mut App, text: &str| {
            for c in text.chars() {
                let code = if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                };
                press(app, code, KeyModifiers::NONE);
            }
        };
        press(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        keys(&mut app, "x := gre");
        assert!(app.menu.is_some(), "suggests greeting");
        // The whole word typed: nothing left to suggest, the list goes away.
        keys(&mut app, "eting");
        assert!(app.menu.is_none(), "closed once typed out");
        // Inside a string or a comment it doesn't pop up by itself.
        keys(&mut app, "\ny := \"gre");
        assert!(app.menu.is_none(), "not in a string");
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        keys(&mut app, " // gre");
        assert!(app.menu.is_none(), "not in a comment");
        // Asked for, it comes anyway.
        press(&mut app, KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert!(app.menu.is_some(), "Ctrl-n still asks");
    }
    #[test]
    fn suggestions_stay_inside_the_pane_being_typed_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.py");
        let words = "print_report_for_every_customer = 1\nprinted_values = 2\nprint_header = 3\n";
        std::fs::write(&path, format!("{words}    \n")).unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let left = app.focused;
        app.split_editor(Axis::Horizontal).unwrap();
        let right = app.focused;
        let other = dir.path().join("other.txt");
        std::fs::write(&other, "another file\n").unwrap();
        app.open_file(&other, Open::Here).unwrap();
        app.focused = left;
        let id = app.buffer_id().unwrap();
        // The cursor sits far right in the narrow left pane.
        app.buffers[id].row = 3;
        app.buffers[id].col = 4;
        press(&mut app, KeyCode::Char('A'), KeyModifiers::NONE);
        let (width, height) = (90, 20);
        let before = screen(&mut app, width, height);
        let pane = |app: &App, id| app.rectangles.iter().find(|(i, _)| *i == id).unwrap().1;
        let (l, r) = (pane(&app, left), pane(&app, right));
        for c in "x = 1 + pr".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        let menu = app.menu.as_ref().expect("suggestions popped up");
        assert!(menu.auto && menu.shown.len() >= 3);
        let count = menu.shown.len();
        let after = screen(&mut app, width, height);
        let columns = |row: &str, from: u16, to: u16| -> String {
            row.chars()
                .skip(from as usize)
                .take((to - from) as usize)
                .collect()
        };
        // The other pane looks exactly as it did; the list is inside the left one.
        for y in 0..height as usize {
            assert_eq!(
                columns(&before[y], r.x, r.right()),
                columns(&after[y], r.x, r.right()),
                "row {y}"
            );
        }
        let shown = after.join("\n");
        assert!(shown.contains("print_"), "{shown}");
        let title = format!("╭ 1/{count}");
        assert!(
            after
                .iter()
                .any(|row| columns(row, l.x, l.right()).contains(&title)),
            "{shown}"
        );
    }
    #[test]
    fn find_and_replace_like_vscode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.js");
        std::fs::write(
            &path,
            "let count = 1;\nlet counter = count + 2;\nprint(count, Count);\n",
        )
        .unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let ctrl = |app: &mut App, c| press(app, KeyCode::Char(c), KeyModifiers::CONTROL);
        let typed = |app: &mut App, text: &str| {
            for c in text.chars() {
                press(app, KeyCode::Char(c), KeyModifiers::NONE);
            }
        };
        let at = |app: &App| app.buffers[id].match_position();
        // Ctrl-f takes the word under the cursor; lower case ignores case.
        app.buffers[id].col = 5;
        ctrl(&mut app, 'f');
        assert_eq!(app.find.as_ref().unwrap().query, "count");
        assert_eq!(at(&app), (1, 5), "count, counter, count, count, Count");
        // Ctrl-w: whole words only, so "counter" drops out.
        ctrl(&mut app, 'w');
        assert_eq!(at(&app), (1, 4));
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(at(&app), (2, 4));
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(at(&app), (1, 4));
        let shown = screen(&mut app, 100, 20).join("\n");
        assert!(shown.contains("1 of 4"), "{shown}");
        // Ctrl-h: replace one with Enter, then the rest with Ctrl-a, one undo step.
        ctrl(&mut app, 'h');
        typed(&mut app, "total");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.buffers[id]
            .text
            .to_string()
            .starts_with("let total = 1;"));
        assert_eq!(at(&app), (1, 3), "on to the next one");
        assert!(screen(&mut app, 100, 20)
            .join("\n")
            .contains("Find & replace"));
        ctrl(&mut app, 'a');
        assert_eq!(
            app.buffers[id].text.to_string(),
            "let total = 1;\nlet counter = total + 2;\nprint(total, total);\n"
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.find.is_none());
        press(&mut app, KeyCode::Char('u'), KeyModifiers::NONE);
        assert_eq!(
            app.buffers[id].text.to_string(),
            "let total = 1;\nlet counter = count + 2;\nprint(count, Count);\n"
        );
        // Typing replaces the filled-in word; a capital letter matches case. The
        // replace text and whole-word choice carry over.
        app.buffers[id].row = 1;
        app.buffers[id].col = 6;
        ctrl(&mut app, 'f');
        assert_eq!(app.find.as_ref().unwrap().query, "counter");
        assert_eq!(app.find.as_ref().unwrap().replace, "total");
        typed(&mut app, "Count");
        assert_eq!(app.find.as_ref().unwrap().query, "Count");
        assert_eq!(at(&app), (1, 1));
        assert_eq!((app.buffers[id].row, app.buffers[id].col), (2, 13));
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        typed(&mut app, "zzz");
        assert!(screen(&mut app, 100, 20).join("\n").contains("No results"));
        // Ctrl-b closes the bar and still works; a selection fills the bar in.
        ctrl(&mut app, 'b');
        assert!(app.find.is_none() && app.prefix);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.buffers[id].row = 0;
        app.buffers[id].col = 0;
        press(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
        typed(&mut app, "ll");
        ctrl(&mut app, 'f');
        assert_eq!(app.find.as_ref().unwrap().query, "let");
        assert_eq!(app.mode, Mode::Normal);
        // :noh clears the highlights; n keeps searching after Esc otherwise.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        assert_eq!(app.buffers[id].row, 1);
        app.command("noh").unwrap();
        assert!(app.buffers[id].search.is_empty());
    }
    #[test]
    fn the_terminals_paste_replaces_a_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "keep old text\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        // Shift-select "old" in insert mode, then paste with the terminal (⌘V).
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        app.buffers[id].col = 5;
        for _ in 0..3 {
            press(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        }
        app.event(Event::Paste("new".into()));
        assert_eq!(app.buffers[id].text.to_string(), "keep new text\n");
        assert_eq!(app.mode, Mode::Insert, "back to typing");
        // v in normal mode too; no selection, it inserts at the cursor.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.buffers[id].col = 0;
        press(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
        for _ in 0..3 {
            press(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
        }
        app.event(Event::Paste("save".into()));
        assert_eq!(app.buffers[id].text.to_string(), "save new text\n");
        app.event(Event::Paste("!".into()));
        assert!(app.buffers[id].text.to_string().contains('!'));
    }
    #[test]
    fn pasted_code_keeps_its_tabs_and_spaces_and_takes_the_files_line_breaks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.c");
        std::fs::write(&path, "").unwrap();
        let mut app = App::new(dir.path().into(), Some(path.clone()), false).unwrap();
        let id = app.buffer_id().unwrap();
        let code =
            "int f(void)\n{\n\tif (x) {\n\t\treturn 1;\n\t}\n    y();  \n\t    mixed();\n}\n";
        // As the terminal pastes it in Insert mode: nothing indents it again, and no
        // bracket is closed for it.
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        app.event(Event::Paste(code.into()));
        assert_eq!(app.buffers[id].text.to_string(), code);
        // tmux and xterm paste a lone \r for each line break; Windows text has \r\n.
        let len = app.buffers[id].text.len_chars();
        app.buffers[id].replace(0, len, "");
        app.event(Event::Paste(code.replace('\n', "\r")));
        assert_eq!(app.buffers[id].text.to_string(), code);
        app.command("w").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), code);
    }
    #[test]
    fn pasting_over_a_mouse_selection_puts_in_what_was_copied_before() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.c");
        let b = dir.path().join("b.c");
        std::fs::write(&a, "int f(void)\n{\n\tif (x) {\n\t\treturn 1;\n\t}\n}\n").unwrap();
        std::fs::write(&b, "one\nFIRST two\nSECOND three\nTHIRD four\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(a), false).unwrap();
        app.command("vsplit").unwrap();
        app.open(&b).unwrap();
        let other = app.buffer_id().unwrap();
        let mouse = |app: &mut App, kind, (column, row): (u16, u16)| {
            app.event(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }));
        };
        let drag = |app: &mut App, from, to| {
            mouse(app, MouseEventKind::Down(MouseButton::Left), from);
            mouse(app, MouseEventKind::Drag(MouseButton::Left), to);
            mouse(app, MouseEventKind::Up(MouseButton::Left), to);
        };
        // Where `text` is drawn now.
        let find = |app: &mut App, text: &str| {
            let lines = screen(app, 120, 30);
            let y = lines.iter().position(|l| l.contains(text)).unwrap();
            let x = lines[y][..lines[y].find(text).unwrap()].chars().count();
            (x as u16, y as u16)
        };
        // In a.c, from the tab before "if" to the one before "}": tabs drawn 4 wide.
        let (x, y) = find(&mut app, "if (x)");
        drag(&mut app, (x - 4, y), (x - 3, y + 2));
        let copied = "\tif (x) {\n\t\treturn 1;\n\t";
        assert_eq!(app.clipboard.paste().0, copied);
        // In b.c, selecting "FIRST" copies it, but Ctrl-v pastes a.c's lines over it.
        let (x, y) = find(&mut app, "FIRST");
        drag(&mut app, (x, y), (x + 4, y));
        assert_eq!(app.clipboard.paste().0, "FIRST");
        assert!(app.message.contains("pastes your previous copy over it"));
        press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        let text = app.buffers[other].text.to_string();
        assert!(
            text.starts_with(&format!("one\n{copied} two\n")),
            "{text:?}"
        );
        // They stay on the clipboard: p over the next selection, then the
        // terminal's own paste (Ctrl-Shift-V, ⌘V) over another, which pastes the
        // system clipboard, the selection itself.
        assert_eq!(app.clipboard.paste().0, copied);
        let (x, y) = find(&mut app, "SECOND");
        drag(&mut app, (x, y), (x + 5, y));
        press(&mut app, KeyCode::Char('p'), KeyModifiers::NONE);
        let (x, y) = find(&mut app, "THIRD");
        drag(&mut app, (x, y), (x + 4, y));
        app.event(Event::Paste("THIRD".into()));
        let text = app.buffers[other].text.to_string();
        assert_eq!(text.matches(copied).count(), 3, "{text:?}");
        assert!(
            !text.contains("SECOND") && !text.contains("THIRD"),
            "{text:?}"
        );
        // A selection made with the keyboard copies nothing: it takes the clipboard.
        app.buffers[other].row = 0;
        app.buffers[other].col = 0;
        press(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('p'), KeyModifiers::NONE);
        assert!(app.buffers[other]
            .text
            .to_string()
            .starts_with(&format!("{copied}\n")));
    }
    #[test]
    fn pastes_and_copies_carry_only_the_files_line_breaks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "x\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let text = |app: &App| app.buffers[id].text.to_string();
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        // A terminal sends a paste's line breaks as \r; Windows text has \r\n.
        app.event(Event::Paste("one\rtwo\r\nthree\r".into()));
        assert_eq!(text(&app), "one\ntwo\nthree\nx\n");
        // Over a selection too.
        app.buffers[id].set_index(0);
        for _ in 0..3 {
            press(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        }
        app.event(Event::Paste("1\r2".into()));
        assert_eq!(text(&app), "1\n2\ntwo\nthree\nx\n");
        // Copies leave Raido with \n only; Ctrl-v brings them back the same.
        app.clipboard.copy("a\r\nb\rc".into(), false);
        assert_eq!(app.clipboard.paste().0, "a\nb\nc");
        // A file you keep with \r\n gets \r\n, from either paste.
        app.buffers[id].crlf = true;
        app.buffers[id].set_index(0);
        press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        app.event(Event::Paste("d\re\n".into()));
        assert_eq!(text(&app), "a\r\nb\r\ncd\r\ne\r\n1\n2\ntwo\nthree\nx\n");
    }
    #[test]
    fn copy_cut_paste_with_selection_lines_and_shift_arrows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.txt");
        std::fs::write(&path, "alpha beta\ngamma\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let text = |app: &mut App| app.active_buffer().unwrap().text.to_string();
        let none = KeyModifiers::NONE;
        // v + motion + y copies inclusively; P pastes at the cursor.
        press(&mut app, KeyCode::Char('v'), none);
        press(&mut app, KeyCode::Char('l'), none);
        press(&mut app, KeyCode::Char('l'), none);
        press(&mut app, KeyCode::Char('y'), none);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.clipboard.paste(), ("alp".into(), false));
        press(&mut app, KeyCode::Char('P'), none);
        assert_eq!(text(&mut app), "alpalpha beta\ngamma\n");
        // Ctrl-c without a selection copies the line; Ctrl-v pastes it above.
        press(&mut app, KeyCode::Char('u'), none);
        press(&mut app, KeyCode::Char('j'), none);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert_eq!(text(&mut app), "alpha beta\ngamma\ngamma\n");
        // V + d cuts whole lines; p pastes them below.
        press(&mut app, KeyCode::Char('V'), none);
        press(&mut app, KeyCode::Char('d'), none);
        assert_eq!(text(&mut app), "alpha beta\ngamma\n");
        press(&mut app, KeyCode::Char('k'), none);
        press(&mut app, KeyCode::Char('p'), none);
        assert_eq!(text(&mut app), "alpha beta\ngamma\ngamma\n");
        // Shift+arrows in insert mode select exclusively; typing replaces the selection.
        press(&mut app, KeyCode::Char('g'), none);
        press(&mut app, KeyCode::Char('g'), none);
        press(&mut app, KeyCode::Char('i'), none);
        for _ in 0..5 {
            press(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        }
        assert_eq!(app.mode, Mode::Visual);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(app.clipboard.paste(), ("alpha".into(), false));
        press(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Char('Z'), KeyModifiers::SHIFT);
        assert_eq!(text(&mut app), "Zbeta\ngamma\ngamma\n");
        // Bracketed paste works without entering insert mode first.
        press(&mut app, KeyCode::Esc, none);
        app.event(Event::Paste("!".into()));
        assert!(text(&mut app).starts_with("!Zbeta") || text(&mut app).starts_with("Z!beta"));
    }
    #[test]
    fn ctrl_slash_and_gc_comment_lines_out_and_back_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.py");
        std::fs::write(&path, "a = 1\nb = 2\nc = 3\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let text = |app: &mut App| app.active_buffer().unwrap().text.to_string();
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        // Ctrl-/ as terminals send it (Ctrl-_, read as Ctrl-7), and as kitty does.
        press(&mut app, KeyCode::Char('7'), ctrl);
        assert_eq!(text(&mut app), "# a = 1\nb = 2\nc = 3\n");
        press(&mut app, KeyCode::Char('/'), ctrl);
        assert_eq!(text(&mut app), "a = 1\nb = 2\nc = 3\n");
        // 2gcc: two lines from the cursor's.
        for c in ['2', 'g', 'c', 'c'] {
            press(&mut app, KeyCode::Char(c), none);
        }
        assert_eq!(text(&mut app), "# a = 1\n# b = 2\nc = 3\n");
        assert_eq!(app.mode, Mode::Normal);
        // V selects lines; gc toggles them, and the selection ends.
        press(&mut app, KeyCode::Char('V'), none);
        press(&mut app, KeyCode::Char('j'), none);
        press(&mut app, KeyCode::Char('g'), none);
        press(&mut app, KeyCode::Char('c'), none);
        assert_eq!(text(&mut app), "a = 1\nb = 2\nc = 3\n");
        assert_eq!(app.mode, Mode::Normal);
        // While typing, on a Shift-selection (to the start of line 3: lines 1 and 2,
        // as in VS Code).
        press(&mut app, KeyCode::Char('g'), none);
        press(&mut app, KeyCode::Char('g'), none);
        press(&mut app, KeyCode::Char('i'), none);
        press(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Char('_'), ctrl);
        assert_eq!(text(&mut app), "# a = 1\n# b = 2\nc = 3\n");
        assert_eq!(app.mode, Mode::Insert);
        // u undoes it at once.
        press(&mut app, KeyCode::Esc, none);
        press(&mut app, KeyCode::Char('u'), none);
        assert_eq!(text(&mut app), "a = 1\nb = 2\nc = 3\n");
    }

    #[test]
    fn ctrl_a_selects_the_whole_file_to_copy_delete_or_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.txt");
        std::fs::write(&path, "alpha beta\ngamma\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let text = |app: &mut App| app.active_buffer().unwrap().text.to_string();
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        // From normal mode, wherever the cursor is; Ctrl-c copies it all and the
        // file stays as it was.
        press(&mut app, KeyCode::Char('j'), none);
        press(&mut app, KeyCode::Char('a'), ctrl);
        assert_eq!(app.mode, Mode::Visual);
        assert_eq!(app.selection(), Some((0, 17)));
        assert!(
            app.message.starts_with("Selected all 2 lines"),
            "{}",
            app.message
        );
        press(&mut app, KeyCode::Char('c'), ctrl);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.clipboard.paste(), ("alpha beta\ngamma\n".into(), false));
        assert_eq!(text(&mut app), "alpha beta\ngamma\n");
        // Backspace deletes it all, and u brings it back.
        press(&mut app, KeyCode::Char('a'), ctrl);
        press(&mut app, KeyCode::Backspace, none);
        assert_eq!(text(&mut app), "");
        assert_eq!(app.mode, Mode::Normal);
        // An empty file has nothing to select.
        press(&mut app, KeyCode::Char('a'), ctrl);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.selection(), None);
        press(&mut app, KeyCode::Char('u'), none);
        assert_eq!(text(&mut app), "alpha beta\ngamma\n");
        // A half-typed `d` doesn't act on the selection: y copies it.
        app.clipboard.copy("other".into(), false);
        press(&mut app, KeyCode::Char('d'), none);
        press(&mut app, KeyCode::Char('A'), ctrl | KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Char('y'), none);
        assert_eq!(text(&mut app), "alpha beta\ngamma\n");
        assert_eq!(app.clipboard.paste().0, "alpha beta\ngamma\n");
        // Ctrl-v pastes over all of it.
        app.clipboard.copy("new\n".into(), false);
        press(&mut app, KeyCode::Char('a'), ctrl);
        press(&mut app, KeyCode::Char('v'), ctrl);
        assert_eq!(text(&mut app), "new\n");
        // Inside a selection, it widens to the whole file.
        press(&mut app, KeyCode::Char('i'), none);
        app.event(Event::Paste("one\ntwo".into()));
        press(&mut app, KeyCode::Left, KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Char('a'), ctrl);
        assert_eq!(app.selection(), Some((0, 11)));
        assert!(
            app.message.contains("typing replaces it"),
            "{}",
            app.message
        );
        // Started while typing, typing replaces it and you keep typing.
        press(&mut app, KeyCode::Char('Z'), KeyModifiers::SHIFT);
        assert_eq!(text(&mut app), "Z");
        assert_eq!(app.mode, Mode::Insert);
    }
    /// Accepting a completion adds the import it needs: with it (gopls, rust-analyzer),
    /// or once it's asked for (TypeScript's server, `completionItem/resolve`).
    #[cfg(unix)]
    #[test]
    fn accepted_completions_bring_their_imports() {
        if std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_err()
        {
            return;
        }
        const SERVER: &str = r#"
import json, sys
def send(msg):
    body = json.dumps(msg)
    sys.stdout.write("Content-Length: %d\r\n\r\n%s" % (len(body.encode()), body)); sys.stdout.flush()
def read():
    length = 0
    while True:
        line = sys.stdin.buffer.readline()
        if not line: sys.exit(0)
        line = line.strip()
        if not line: break
        if line.lower().startswith(b"content-length:"): length = int(line.split(b":")[1])
    return json.loads(sys.stdin.buffer.read(length))
top = {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}
while True:
    msg = read(); method = msg.get("method"); id = msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": id, "result": {"capabilities": {"completionProvider": {"resolveProvider": True}}}})
    elif method == "textDocument/completion":
        send({"jsonrpc": "2.0", "id": id, "result": {"items": [
            {"label": "useState", "sortText": "1", "data": {"file": "a.ts"}},
            {"label": "useMemo", "sortText": "2", "additionalTextEdits": [{"range": top, "newText": "import { useMemo } from \"react\";\n"}]}]}})
    elif method == "completionItem/resolve":
        item = dict(msg["params"])
        if item["label"] == "useState":
            item["additionalTextEdits"] = [{"range": top, "newText": "import { useState } from \"react\";\n"}]
        send({"jsonrpc": "2.0", "id": id, "result": item})
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ts");
        std::fs::write(&path, "const a = 1;\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let mut servers = BTreeMap::new();
        servers.insert(
            "typescript".to_string(),
            crate::config::CommandPlugin {
                program: "python3".into(),
                args: vec!["-c".into(), SERVER.into()],
            },
        );
        app.lsp = Lsp::new(dir.path().into(), true, servers);
        let settle = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            for _ in 0..300 {
                app.tick();
                if done(app) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out: {}", app.message);
        };
        let text = |app: &App| app.buffers[app.buffer_id().unwrap()].text.to_string();
        let id = app.buffer_id().unwrap();
        settle(&mut app, &|a| {
            a.lsp.status(id, &a.buffers[id]).as_deref() == Some("python3")
        });
        // useState: its import comes once it's asked for.
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        for c in "use".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
        settle(&mut app, &|a| a.menu.is_some());
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(text(&app), "const a = 1;\nuseState\n");
        settle(&mut app, &|a| text(a).starts_with("import { useState }"));
        assert_eq!(
            text(&app),
            "import { useState } from \"react\";\nconst a = 1;\nuseState\n"
        );
        assert!(
            app.message.contains("Added import { useState }"),
            "{}",
            app.message
        );
        // The cursor stayed after what was typed.
        let b = &app.buffers[id];
        assert_eq!((b.row, b.col), (2, 8));
        // useMemo: its import comes with it, in the same undo step.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        for c in "use".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
        settle(&mut app, &|a| a.menu.is_some());
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            text(&app),
            "import { useMemo } from \"react\";\nimport { useState } from \"react\";\nconst a = 1;\nuseState\nuseMemo\n"
        );
        let b = &app.buffers[id];
        assert_eq!((b.row, b.col), (4, 7));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('u'), KeyModifiers::NONE);
        assert_eq!(
            text(&app),
            "import { useState } from \"react\";\nconst a = 1;\nuseState\nuse\n"
        );
    }

    /// The real TypeScript server: accepting `helper`, exported by another file,
    /// imports it.
    #[test]
    #[ignore = "talks to the real server: RAIDO_TS_LS=<path> cargo test real_typescript_auto -- --ignored (typescript@6 beside it)"]
    fn real_typescript_auto_import() {
        let dir = tempfile::Builder::new().prefix("raido").tempdir().unwrap();
        std::fs::write(dir.path().join("tsconfig.json"), "{}\n").unwrap();
        std::fs::write(
            dir.path().join("a.ts"),
            "export function helper() {\n  return 1;\n}\n",
        )
        .unwrap();
        let path = dir.path().join("b.ts");
        std::fs::write(&path, "const n = 1;\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let mut servers = BTreeMap::new();
        servers.insert(
            "typescript".to_string(),
            crate::config::CommandPlugin {
                program: std::env::var("RAIDO_TS_LS")
                    .unwrap_or("typescript-language-server".into()),
                args: vec!["--stdio".into()],
            },
        );
        app.lsp = Lsp::new(dir.path().into(), true, servers);
        app.config.lsp_enabled = true;
        let settle = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            for _ in 0..1500 {
                app.tick();
                if done(app) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("timed out: {}", app.message);
        };
        let id = app.buffer_id().unwrap();
        settle(&mut app, &|a| {
            a.lsp
                .status(id, &a.buffers[id])
                .is_some_and(|s| !s.contains('…'))
        });
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        for c in "helpe".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        let mut found = None;
        for _ in 0..20 {
            press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
            settle(&mut app, &|a| a.menu.is_some());
            let menu = app.menu.as_ref().unwrap();
            found = menu
                .shown
                .iter()
                .position(|&i| menu.items[i].label == "helper");
            if found.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        app.menu.as_mut().unwrap().selected = found.expect("helper offered");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        let text = |app: &App| app.buffers[id].text.to_string();
        settle(&mut app, &|a| text(a).contains("import { helper }"));
        assert!(text(&app).contains("helper\n"), "{}", text(&app));
        assert!(
            app.message.contains("Added import { helper }"),
            "{}",
            app.message
        );
    }

    #[cfg(unix)]
    #[test]
    fn lsp_diagnostics_completion_menu_and_format_through_the_app() {
        if std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.rs");
        std::fs::write(&path, "fn main() {\n    x;\n}\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let mut servers = BTreeMap::new();
        servers.insert(
            "rust".to_string(),
            crate::config::CommandPlugin {
                program: "python3".into(),
                args: vec!["-c".into(), crate::lsp::FAKE_SERVER.into()],
            },
        );
        app.lsp = Lsp::new(dir.path().into(), true, servers);
        let settle = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            for _ in 0..300 {
                app.tick();
                if done(app) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out: {}", app.message);
        };
        let id = app.buffer_id().unwrap();
        settle(&mut app, &|a| a.lsp.diagnostics.contains_key(&id));
        // `.` is a trigger character: the menu opens, typing filters, Tab accepts.
        app.command("2").unwrap();
        press(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Char('.'), KeyModifiers::NONE);
        settle(&mut app, &|a| a.menu.is_some());
        press(&mut app, KeyCode::Char('p'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(app.menu.is_none());
        assert_eq!(app.active_buffer().unwrap().line(1), "    x;.println!(x)");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.command("format").unwrap();
        settle(&mut app, &|a| a.message.starts_with("Formatted"));
        assert_eq!(app.active_buffer().unwrap().line(0), "pub fn main() {");
        // Two letters of a word ask the server by themselves, once per word.
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('p'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
        settle(&mut app, &|a| a.menu.is_some());
        let menu = app.menu.as_ref().unwrap();
        assert!(menu.auto && menu.shown.len() == 2);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.active_buffer().unwrap().line(2).trim(), "print");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.command("lsp").unwrap();
        assert!(app.message.contains("python3 ready"), "{}", app.message);
    }
    #[test]
    fn theme_picker_previews_live_filters_and_restores_on_escape() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.command("theme nord").unwrap();
        // Ctrl-b t opens the picker on the current theme.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('t'), KeyModifiers::NONE);
        let picker = app.picker.as_ref().unwrap();
        assert_eq!(picker.chosen().as_deref(), Some("nord"));
        assert!(picker.themes.iter().any(|t| t.name == "vscode-dark-2026"));
        // Light themes come first, then dark ones, each by name, as in VS Code.
        let group = |light: bool| -> Vec<&str> {
            let names = picker.themes.iter().filter(|t| t.light == light);
            names.map(|t| t.name.as_str()).collect()
        };
        let (light, dark) = (group(true), group(false));
        for name in ["github-light", "solarized-light", "visual-studio-light"] {
            assert!(light.contains(&name), "{name} is light");
        }
        for name in ["nord", "phosphor", "solarized-dark", "visual-studio-dark"] {
            assert!(dark.contains(&name), "{name} is dark");
        }
        assert!(picker.themes[..light.len()].iter().all(|t| t.light));
        assert!(light.is_sorted() && dark.is_sorted());
        let rows = picker.rows();
        assert_eq!(rows[0], PickerRow::Heading("light themes"));
        assert_eq!(rows[light.len() + 1], PickerRow::Heading("dark themes"));
        assert_eq!(rows.len(), picker.themes.len() + 2);
        // Moving previews the next theme immediately.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_ne!(app.config.theme, "nord");
        // Esc restores the original.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.picker.is_none());
        assert_eq!(app.config.theme, "nord");
        // Typing filters; Enter keeps the highlighted theme.
        app.command("themes").unwrap();
        for c in "drac".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        let picker = app.picker.as_ref().unwrap();
        assert_eq!(picker.shown.len(), 1);
        // Only the groups with a theme that matches keep their heading.
        assert_eq!(
            picker.rows(),
            [PickerRow::Heading("dark themes"), PickerRow::Theme(0)]
        );
        assert_eq!(app.config.theme, "dracula");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.picker.is_none());
        assert_eq!(app.theme.background, "#282a36");
        assert!(app.message.contains("saved as default"), "{}", app.message);
        // It renders at small and large sizes.
        app.command("themes").unwrap();
        for (width, height) in [(160, 45), (60, 16)] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(screen.contains("THEMES"));
            // The highlighted dark theme shows below its heading.
            let heading = screen.find("dark themes").expect("dark heading");
            assert!(screen.find("dracula").is_some_and(|at| at > heading));
            if height > 30 {
                assert!(screen.find("light themes").is_some_and(|at| at < heading));
            }
        }
    }
    #[test]
    fn notebooks_open_as_their_cells_and_edit_as_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("counts.ipynb");
        std::fs::write(
            &path,
            r##"{
 "cells": [
  {
   "cell_type": "markdown",
   "metadata": {},
   "source": ["# Counts"]
  },
  {
   "cell_type": "code",
   "execution_count": 1,
   "metadata": {},
   "outputs": [{"name": "stdout", "output_type": "stream", "text": ["hello from the cell\n"]}],
   "source": ["print(\"hello from the cell\")"]
  }
 ],
 "metadata": {"kernelspec": {"display_name": "Python 3", "language": "python"}},
 "nbformat": 4,
 "nbformat_minor": 5
}
"##,
        )
        .unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.open(&path).unwrap();
        assert!(matches!(
            app.panes.get(&app.focused),
            Some(Pane::Preview(_))
        ));
        let screen = |app: &mut App| -> String {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
            terminal.draw(|f| crate::ui::draw(f, app)).unwrap();
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect()
        };
        let shown = screen(&mut app);
        assert!(
            shown.contains("Counts") && shown.contains("In [1]:"),
            "{shown}"
        );
        assert!(shown.contains("hello from the cell"));
        assert!(shown.contains("Jupyter notebook  ·  Python 3  ·  2 cells"));
        // ] goes to the next cell; e edits the JSON there.
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        let Some(Pane::Editor(id)) = app.panes.get(&app.focused) else {
            panic!("the notebook's JSON in an editor")
        };
        let buffer = &app.buffers[*id];
        assert_eq!(buffer.line(buffer.row).trim(), "{");
        assert!(buffer.line(buffer.row + 1).contains("\"code\""));
        // And back to the cells.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('m'), KeyModifiers::NONE);
        assert!(matches!(
            app.panes.get(&app.focused),
            Some(Pane::Preview(_))
        ));
    }
    #[cfg(unix)]
    #[test]
    fn ctrl_b_slash_documents_the_code_you_are_in_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("app.py"), "import csv\nrows = load(path)\n").unwrap();
        // An agent of its own: an example, and the question it was asked.
        let script = root.join("answer.sh");
        std::fs::write(
            &script,
            "q=$(grep '^Question:')\n\
             printf 'Use **csv.DictReader**.\\n\\n```python\\nimport csv\\nprint(1)\\n```\\n\\n%s\\n' \"$q\"\n",
        )
        .unwrap();
        let mut app = App::new(root.into(), None, false).unwrap();
        app.config.docs_ai = vec![format!("sh {}", script.display())];
        app.open(&root.join("app.py")).unwrap();
        let editor = app.focused;
        let id = app.buffer_id().unwrap();
        (app.buffers[id].row, app.buffers[id].col) = (1, 8);
        let wait = |app: &mut App, docs: usize| {
            let start = Instant::now();
            while matches!(app.panes.get(&docs), Some(Pane::Docs(v)) if v.asking.is_some()) {
                app.tick();
                assert!(start.elapsed() < Duration::from_secs(20), "no answer");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let view = |app: &App, docs: usize| match app.panes.get(&docs) {
            Some(Pane::Docs(view)) => view.entries.clone(),
            _ => panic!("the docs pane"),
        };
        // Ctrl-b / opens it beside the code, knowing where you are.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
        let docs = app.focused;
        assert_ne!(docs, editor);
        let Some(Pane::Docs(opened)) = app.panes.get(&docs) else {
            panic!("the docs pane")
        };
        let context = opened.context.clone().unwrap();
        assert_eq!(
            (
                context.file.as_str(),
                context.language.as_str(),
                context.line
            ),
            ("app.py", "Python", 2)
        );
        assert_eq!(context.word.as_deref(), Some("load"));
        // Enter on an empty line asks about the name under the cursor.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        wait(&mut app, docs);
        let entries = view(&app, docs);
        assert_eq!(entries[0].shown, "`load`");
        assert_eq!(entries[0].about.as_deref(), Some("app.py:2 · Python"));
        let answer = entries[0].answer.as_deref().unwrap();
        assert!(answer.starts_with("Use **csv.DictReader**."), "{answer}");
        assert!(answer.contains("Question: `load`: what it is"), "{answer}");
        // A question typed (or pasted) and asked.
        for c in "how do I read".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.event(Event::Paste(" rows?".into()));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        wait(&mut app, docs);
        let entries = view(&app, docs);
        assert_eq!(entries[1].shown, "how do I read rows?");
        assert!(entries[1]
            .answer
            .as_deref()
            .unwrap()
            .contains("Question: how do I read rows?"));
        // Drawn: the answer, and its example to copy.
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(150, 40)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("DOCS · Python"), "{screen}");
        assert!(screen.contains("❯ how do I read rows?"));
        assert!(screen.contains("csv.DictReader"));
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(app.clipboard.paste().0, "import csv\nprint(1)\n");
        assert!(app.message.contains("Copied the example (2 lines)"));
        // It isn't a file to save.
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(app.error && app.message.contains("isn't a file"));
        // Esc goes back to the code; Ctrl-b / comes back to the same pane.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.focused, editor);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
        assert_eq!(app.focused, docs);
        assert_eq!(app.panes.len(), 2);
        // The session keeps the answers.
        let Some(Pane::Docs(kept)) = app.panes.get(&docs) else {
            panic!("the docs pane")
        };
        let restored = DocsView::restored(kept.saved());
        assert_eq!(restored.entries.len(), 2);
        assert_eq!(restored.entries[0].asked, entries[0].asked);
        // Ctrl-b n there: a new topic.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        assert!(view(&app, docs).is_empty());
        // :ask asks at once.
        app.command("ask what does csv.reader return?").unwrap();
        wait(&mut app, docs);
        assert!(view(&app, docs)[0]
            .answer
            .as_deref()
            .unwrap()
            .contains("Question: what does csv.reader return?"));
        // With the docs off, it says how to turn them on.
        app.config.docs_ai = vec!["off".into()];
        let error = app.command("ask anything").unwrap_err().to_string();
        assert!(error.contains("docs_ai"), "{error}");
    }
    #[test]
    fn ai_clis_are_told_they_run_inside_raido() {
        // Claude Code: in its system prompt.
        let mut args = vec!["--session-id".to_string(), "x".into()];
        in_raido("claude", &mut args);
        assert_eq!(args[2], "--append-system-prompt");
        assert!(
            args[3].starts_with("You are running inside a pane of Raido"),
            "{}",
            args[3]
        );
        assert!(args[3].contains("raido skill"));
        // Codex: developer instructions, after `resume`, as TOML.
        let mut args = vec!["resume".to_string(), "id".into()];
        in_raido("codex", &mut args);
        assert_eq!(
            (args[0].as_str(), args[1].as_str(), args[3].as_str()),
            ("resume", "-c", "id")
        );
        let value: toml::Value = toml::from_str(&args[2]).unwrap();
        assert!(value["developer_instructions"]
            .as_str()
            .unwrap()
            .contains("inside a pane of Raido"));
        // Yours stay, Raido's after them.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "model = \"x\"\ndeveloper_instructions = \"Be terse.\"\n",
        )
        .unwrap();
        assert_eq!(
            codex_instructions_in(dir.path()).as_deref(),
            Some("Be terse.")
        );
        assert_eq!(codex_instructions_in(&dir.path().join("none")), None);
        // The others read the skill's description.
        let mut args = Vec::new();
        in_raido("gemini", &mut args);
        assert!(args.is_empty());
    }

    #[test]
    fn backspace_sent_as_ctrl_h_deletes_only_where_the_terminal_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let ctrl_h = |app: &mut App| press(app, KeyCode::Char('h'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        for c in "abc".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        // A terminal whose Backspace sends ^H: that's Backspace, everywhere.
        app.backspace_sends_ctrl_h = true;
        ctrl_h(&mut app);
        assert_eq!(app.buffers[id].line(0), "ab");
        assert!(app.find.is_none(), "not find and replace");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char(':'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('w'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        ctrl_h(&mut app);
        assert_eq!(app.input.as_ref().unwrap().text, "w");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // In the find bar it deletes too (Tab still opens replace).
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('q'), KeyModifiers::NONE);
        ctrl_h(&mut app);
        let find = app.find.as_ref().unwrap();
        assert!(find.query.is_empty() && !find.replacing);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // A terminal whose Backspace sends DEL: Ctrl-H is find and replace, as ever.
        app.backspace_sends_ctrl_h = false;
        ctrl_h(&mut app);
        assert!(app.find.as_ref().is_some_and(|f| f.replacing));
        assert_eq!(app.buffers[id].line(0), "ab");
    }

    #[test]
    fn a_slash_in_a_note_offers_its_blocks_as_notion_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let typing = |app: &mut App, text: &str| {
            for c in text.chars() {
                press(app, KeyCode::Char(c), KeyModifiers::NONE);
            }
        };
        let first = |app: &App| {
            let menu = app.menu.as_ref().expect("the menu");
            (
                menu.kind,
                menu.items[menu.shown[menu.selected]].label.clone(),
            )
        };
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        // `/` opens the blocks; typing finds one, by name or another word.
        typing(&mut app, "/");
        assert_eq!(first(&app), (MenuKind::Blocks, "Text".into()));
        typing(&mut app, "h2");
        assert_eq!(first(&app).1, "Heading 2");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        typing(&mut app, "Plan");
        assert_eq!(app.buffers[id].line(0), "## Plan");
        // After text, the block goes on the next line, as in Notion.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        typing(&mut app, "Ideas /checkbox");
        assert_eq!(first(&app).1, "To-do list");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        typing(&mut app, "buy milk");
        assert_eq!(app.buffers[id].line(1), "Ideas");
        assert_eq!(app.buffers[id].line(2), "- [ ] buy milk");
        // On the list's next (empty) item, a code block takes the line.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        typing(&mut app, "/code");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let b = &app.buffers[id];
        assert_eq!(
            (b.line(3), b.line(4), b.line(5)),
            ("```".into(), String::new(), "```".into())
        );
        assert_eq!((b.row, b.col), (3, 3));
        // It asks which language (Esc: none).
        assert_eq!(first(&app).0, MenuKind::Languages);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // In code, a `/` is a `/`.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        typing(&mut app, "x = a /");
        assert!(app.menu.is_none());
        // Nor in a path, or when nothing's found; Esc keeps what was typed.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        typing(&mut app, "see src/");
        assert!(app.menu.is_none());
        typing(&mut app, " /zzz");
        assert!(app.menu.is_none(), "nothing found");
        typing(&mut app, " /da");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.buffers[id].line(6), "see src/ /zzz /da");
        // Today's date, where the `/` was. (Esc closed the menu; again, insert mode.)
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('A'), KeyModifiers::NONE);
        typing(&mut app, " on /date");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let line = app.buffers[id].line(6);
        let date = line.rsplit(' ').next().unwrap().to_string();
        assert_eq!(line, format!("see src/ /zzz /da on {date}"));
        assert!(
            date.len() == 10 && date.chars().filter(|c| *c == '-').count() == 2,
            "{date}"
        );
    }

    #[test]
    fn a_note_suggests_code_languages_links_and_moves_through_tables() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for file in ["notes/ideas.md", "README.md", "img/cat.png"] {
            std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            std::fs::write(root.join(file), "x\n").unwrap();
        }
        let path = root.join("notes/today.md");
        std::fs::write(&path, "# Plan\n\n```python\nx = 1\n```\n").unwrap();
        let mut app = App::new(root.into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let typing = |app: &mut App, text: &str| {
            for c in text.chars() {
                press(app, KeyCode::Char(c), KeyModifiers::NONE);
            }
        };
        let menu = |app: &App| {
            let menu = app.menu.as_ref().expect("a menu");
            let shown: Vec<String> = menu
                .shown
                .iter()
                .map(|&i| menu.items[i].label.clone())
                .collect();
            (menu.kind, shown)
        };
        let line = |app: &App, row: usize| app.buffers[id].line(row);
        // ``` is a fence (not four backticks); its languages pop up, the note's first.
        press(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        typing(&mut app, "```");
        let fence = app.buffers[id].row;
        assert_eq!(line(&app, fence), "```");
        let (kind, shown) = menu(&app);
        assert_eq!((kind, shown[0].as_str()), (MenuKind::Languages, "python"));
        typing(&mut app, "ru");
        assert_eq!(menu(&app).1[0], "rust");
        // Tab picks it: the block closes, the cursor goes in.
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            (
                line(&app, fence),
                line(&app, fence + 1),
                line(&app, fence + 2)
            ),
            ("```rust".into(), String::new(), "```".into())
        );
        assert_eq!((app.buffers[id].row, app.buffers[id].col), (fence + 1, 0));
        // In it, that language's keywords.
        typing(&mut app, "fn main() { ret");
        let (kind, shown) = menu(&app);
        assert!(
            kind == MenuKind::Words && shown.contains(&"return".to_string()),
            "{shown:?}"
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // A fence typed and Enter: the block closes itself.
        press(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        typing(&mut app, "~~~");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let row = app.buffers[id].row;
        assert_eq!(
            (line(&app, row - 1), line(&app, row), line(&app, row + 1)),
            ("~~~".into(), String::new(), "~~~".into())
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // A link's target: the files, as written from the note, notes first.
        press(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        typing(&mut app, "see [x](");
        let (kind, shown) = menu(&app);
        assert_eq!(kind, MenuKind::Paths);
        assert_eq!(
            shown,
            ["ideas.md", "today.md", "../README.md", "../img/cat.png"]
        );
        typing(&mut app, "cat");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let row = app.buffers[id].row;
        assert_eq!(line(&app, row), "see [x](../img/cat.png)");
        // And `#`: this note's headings.
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        typing(&mut app, " and [top](#");
        assert_eq!(menu(&app), (MenuKind::Paths, vec!["#plan".to_string()]));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(line(&app, row), "see [x](../img/cat.png) and [top](#plan)");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // Tab through a table: cell by cell, lined up, a new row at its end.
        let at = app.buffers[id].text.len_chars();
        app.buffers[id].set_index(at);
        app.buffers[id].insert("\n| a | bee |\n|-|-|\n| 1 | 2 |");
        let table = app.buffers[id].row - 2;
        (app.buffers[id].row, app.buffers[id].col) = (table, 2);
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(line(&app, table), "| a   | bee |");
        assert_eq!(line(&app, table + 1), "| --- | --- |");
        assert_eq!((app.buffers[id].row, app.buffers[id].col), (table, 8));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!((app.buffers[id].row, app.buffers[id].col), (table + 2, 2));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(line(&app, table + 3), "|     |     |");
        assert_eq!(app.buffers[id].row, table + 3);
        press(&mut app, KeyCode::BackTab, KeyModifiers::NONE);
        assert_eq!((app.buffers[id].row, app.buffers[id].col), (table + 2, 8));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // Tab nests a list item under the one above, Shift-Tab takes it out.
        let at = app.buffers[id].text.len_chars();
        app.buffers[id].set_index(at);
        app.buffers[id].insert("\n\n1. one\n- two");
        let item = app.buffers[id].row;
        press(&mut app, KeyCode::Char('A'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(line(&app, item), "   - two");
        assert_eq!(app.buffers[id].col, 8);
        press(&mut app, KeyCode::BackTab, KeyModifiers::NONE);
        assert_eq!(line(&app, item), "- two");
    }

    #[test]
    fn a_note_is_drawn_rendered_and_a_click_lands_on_what_is_drawn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let long = "word ".repeat(40);
        std::fs::write(
            &path,
            format!(
                "# Notes\n\n## Plan\n\n- [ ] write tests\n\nSome **bold** words.\n\n{long}end\n"
            ),
        )
        .unwrap();
        let mut app = App::new(dir.path().into(), Some(path.clone()), false).unwrap();
        // It opens in the editor, drawn rendered: the cursor's line as written.
        assert!(matches!(app.panes.get(&app.focused), Some(Pane::Editor(_))));
        let lines = screen(&mut app, 100, 24);
        let has = |lines: &[String], text: &str| lines.iter().any(|l| l.contains(text));
        assert!(has(&lines, "# Notes"), "{lines:#?}");
        assert!(has(&lines, "Plan ───"), "{lines:#?}");
        assert!(has(&lines, "☐ write tests"), "{lines:#?}");
        assert!(has(&lines, "Some bold words."), "{lines:#?}");
        assert!(has(&lines, "Markdown · rendered (^B R)"), "{lines:#?}");
        // The long line wraps at words: "end" is on a row of its own number.
        let end = lines
            .iter()
            .position(|l| l.contains("word end"))
            .expect("wrapped");
        assert!(!lines[end].contains(" 9 "), "{}", lines[end]);
        let mouse = |app: &mut App, kind, (column, row): (u16, u16)| {
            app.event(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }));
        };
        let find = |lines: &[String], text: &str| {
            let y = lines.iter().position(|l| l.contains(text)).unwrap();
            let x = lines[y][..lines[y].find(text).unwrap()].chars().count();
            (x as u16, y as u16)
        };
        let click = |app: &mut App, at| {
            mouse(app, MouseEventKind::Down(MouseButton::Left), at);
            mouse(app, MouseEventKind::Up(MouseButton::Left), at);
        };
        // A click on "bold": the cursor goes to its b, past the hidden `**`.
        let at = find(&lines, "bold words");
        click(&mut app, at);
        let id = app.buffer_id().unwrap();
        assert_eq!((app.buffers[id].row, app.buffers[id].col), (6, 7));
        // A click on the wrapped row's "end": the last word of line 9.
        let lines = screen(&mut app, 100, 24);
        let (x, y) = find(&lines, "word end");
        click(&mut app, (x + 5, y));
        assert_eq!((app.buffers[id].row, app.buffers[id].col), (8, 200));
        // The to-do's box, clicked: ticked, the cursor staying where it is.
        let lines = screen(&mut app, 100, 24);
        click(&mut app, find(&lines, "☐ write tests"));
        assert_eq!(app.buffers[id].line(4), "- [x] write tests");
        assert_eq!(app.buffers[id].row, 8);
        let lines = screen(&mut app, 100, 24);
        assert!(has(&lines, "☑ write tests"), "{lines:#?}");
        // A selection's lines are as written, to see what's selected.
        (app.buffers[id].row, app.buffers[id].col) = (4, 0);
        press(&mut app, KeyCode::Char('V'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        let lines = screen(&mut app, 100, 24);
        assert!(has(&lines, "- [x] write tests"), "{lines:#?}");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let lines = screen(&mut app, 100, 24);
        assert!(has(&lines, "☑ write tests"), "{lines:#?}");
        // Ctrl-b R: all of it as written, and back.
        (app.buffers[id].row, app.buffers[id].col) = (0, 0);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('R'), KeyModifiers::NONE);
        assert!(app.message.contains("As written"), "{}", app.message);
        let lines = screen(&mut app, 100, 24);
        assert!(
            has(&lines, "## Plan") && has(&lines, "- [x] write tests"),
            "{lines:#?}"
        );
        assert!(!has(&lines, "rendered (^B R)"));
        app.command("render").unwrap();
        assert!(app.message.starts_with("Rendered"), "{}", app.message);
        // With markdown_live off, a note opens in the preview, as it used to.
        let other = dir.path().join("other.md");
        std::fs::write(&other, "# Other\n").unwrap();
        app.config.markdown_live = false;
        app.open(&other).unwrap();
        assert!(matches!(
            app.panes.get(&app.focused),
            Some(Pane::Preview(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_docs_question_keeps_the_code_pasted_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("app.py"), "rows = load(path)\n").unwrap();
        // An agent of its own that keeps what it was asked.
        let got = root.join("got.txt");
        let script = root.join("answer.sh");
        std::fs::write(
            &script,
            format!("cat > '{}'\necho answered\n", got.display()),
        )
        .unwrap();
        let mut app = App::new(root.into(), None, false).unwrap();
        app.config.docs_ai = vec![format!("sh {}", script.display())];
        app.open(&root.join("app.py")).unwrap();
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
        let docs = app.focused;
        fn view(app: &App, docs: usize) -> &DocsView {
            match app.panes.get(&docs) {
                Some(Pane::Docs(view)) => view,
                _ => panic!("the docs pane"),
            }
        }
        // Typed, a new line (Alt-Enter), the code pasted (the terminal's \r line
        // breaks), a tab, more typed; Ctrl-J makes a new line too.
        for c in "what does this do?".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::ALT);
        app.event(Event::Paste("def f(x):\r\treturn  x\r".into()));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        for c in "# end".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('j'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        let code = "what does this do?\ndef f(x):\n\treturn  x\n\t# end";
        assert_eq!(view(&app, docs).input, code);
        assert!(
            view(&app, docs).entries.is_empty(),
            "Alt-Enter and Ctrl-J ask nothing"
        );
        // ↑↓ move between its lines; Home and End keep to the line.
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Home, KeyModifiers::NONE);
        assert_eq!(view(&app, docs).line_col(), (2, 0));
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        assert_eq!(view(&app, docs).line_col(), (3, 6));
        // Drawn on its lines, tabs as spaces to the next of every 4 columns.
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 36)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let rows: Vec<String> = {
            let buffer = terminal.backend().buffer();
            (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol().to_string())
                        .collect()
                })
                .collect()
        };
        let row = |text: &str| rows.iter().position(|r| r.contains(text));
        let first = row(" ❯ what does this do?").expect("the question's first line");
        assert_eq!(row("   def f(x):"), Some(first + 1), "{rows:#?}");
        assert_eq!(row("       return  x"), Some(first + 2), "{rows:#?}");
        assert_eq!(row("       # end"), Some(first + 3), "{rows:#?}");
        assert!(rows[first - 1].contains("Alt-Enter"), "{}", rows[first - 1]);
        // Asked: the agent gets it as typed, and the pane shows it so.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let start = Instant::now();
        while view(&app, docs).asking.is_some() {
            app.tick();
            assert!(start.elapsed() < Duration::from_secs(20), "no answer");
            std::thread::sleep(Duration::from_millis(10));
        }
        let asked = std::fs::read_to_string(&got).unwrap();
        assert!(asked.ends_with(&format!("Question: {code}\n")), "{asked}");
        let entry = &view(&app, docs).entries[0];
        assert_eq!(
            (entry.shown.as_str(), entry.answer.as_deref()),
            (code, Some("answered"))
        );
        assert!(view(&app, docs).input.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_docs_ask_once_which_ai_answers_and_keep_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let script = |name: &str| {
            let path = root.join(format!("{name}.sh"));
            std::fs::write(&path, format!("echo {name} answered\n")).unwrap();
            format!("sh {}", path.display())
        };
        let (first, second) = (script("first"), script("second"));
        let mut app = App::new(root.into(), None, false).unwrap();
        app.config.docs_ai = vec!["auto".into()];
        app.command("ask").unwrap();
        let docs = app.focused;
        fn view(app: &App, docs: usize) -> &DocsView {
            match app.panes.get(&docs) {
                Some(Pane::Docs(view)) => view,
                _ => panic!("the docs pane"),
            }
        }
        let wait = |app: &mut App| {
            let start = Instant::now();
            while matches!(app.panes.get(&docs), Some(Pane::Docs(v)) if v.asking.is_some()) {
                app.tick();
                assert!(start.elapsed() < Duration::from_secs(20), "no answer");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        // What the first question opens when more than one AI is installed (tests
        // find none installed, so it's put there).
        let choose = |app: &mut App| {
            let mut chooser = docs::Chooser::new(&[], None);
            chooser.offers = [&first, &second]
                .map(|setting| docs::Offer {
                    setting: setting.clone(),
                    label: format!("Script {}", if *setting == first { 1 } else { 2 }),
                    note: "answers at once".into(),
                })
                .to_vec();
            chooser.asking = true;
            if let Some(Pane::Docs(view)) = app.panes.get_mut(&docs) {
                view.choosing = Some(chooser);
            }
        };
        for c in "hello".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        choose(&mut app);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("WHICH AI ANSWERS?"), "{screen}");
        assert!(
            screen.contains("[2] Script 2 — answers at once"),
            "{screen}"
        );
        assert!(
            screen.contains("↑↓ Enter picks · 1–9 · Esc back"),
            "{screen}"
        );
        // Letters don't type into the question meanwhile; Esc asks nothing.
        press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let shown = view(&app, docs);
        assert!(shown.choosing.is_none() && shown.entries.is_empty());
        assert_eq!(shown.input, "hello");
        assert_eq!(app.config.docs_ai, ["auto"]);
        // Picked (2): kept as docs_ai, "auto" after it, and the question asked.
        choose(&mut app);
        press(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        assert_eq!(app.config.docs_ai, [second.clone(), "auto".into()]);
        assert!(
            app.message.contains("saved in config.toml"),
            "{}",
            app.message
        );
        wait(&mut app);
        let shown = view(&app, docs);
        assert_eq!(shown.entries[0].answer.as_deref(), Some("second answered"));
        // Asked again, it isn't asked which.
        for c in "again".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(view(&app, docs).choosing.is_none());
        wait(&mut app);
        let shown = view(&app, docs);
        assert_eq!(shown.entries[1].answer.as_deref(), Some("second answered"));
        // :ask-with asks again; with none installed, it says so.
        app.command("ask-with").unwrap();
        let chooser = view(&app, docs).choosing.as_ref().unwrap();
        assert!(chooser
            .problem
            .as_deref()
            .unwrap()
            .starts_with("None is installed"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.message.contains("docs_ai stays as it was"));
        // Or it names one.
        app.command("ask-with codex").unwrap();
        assert_eq!(app.config.docs_ai, ["codex", "auto"]);
        app.command("ask-with off").unwrap();
        assert_eq!(app.config.docs_ai, ["off"]);
    }
    #[test]
    fn browsing_past_files_open_already_previews_them_in_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs"] {
            std::fs::write(dir.path().join(name), format!("// {name}\n")).unwrap();
        }
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.open(&dir.path().join("a.rs")).unwrap();
        // c.rs and d.rs were open before (a pane since closed, a definition gone
        // to): loaded, but on screen nowhere.
        for name in ["c.rs", "d.rs"] {
            let buffer = Buffer::open(&dir.path().join(name)).unwrap();
            app.buffers.push(buffer);
        }
        let shown = |app: &App| -> Vec<String> {
            let mut names: Vec<String> = app
                .panes
                .values()
                .filter_map(|p| p.buffer().map(|b| app.buffers[b].name()))
                .collect();
            names.sort();
            names
        };
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            app.tree.entries[app.tree.selected]
                .path
                .file_name()
                .unwrap(),
            "a.rs"
        );
        // Each file shows in the editor in place of a.rs, those open already too.
        for name in ["b.rs", "c.rs", "d.rs", "e.rs", "f.rs"] {
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
            assert_eq!(shown(&app), [name], "browsing onto {name}");
            assert!(app.sidebar_focus);
        }
        // And back up, past them again.
        for name in ["e.rs", "d.rs", "c.rs"] {
            press(&mut app, KeyCode::Up, KeyModifiers::NONE);
            assert_eq!(shown(&app), [name], "browsing back onto {name}");
        }
        // Enter keeps the file it shows; a.rs stays open, out of view.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(shown(&app), ["c.rs"]);
        assert!(app.buffers.iter().any(|b| b.name() == "a.rs"));
        // Ctrl-o on a file browsed to: c.rs comes back, with that file beside it.
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(shown(&app), ["b.rs"]);
        press(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_eq!(shown(&app), ["b.rs", "c.rs"]);
        assert!(!app.sidebar_focus);
        let b = app.focused;
        assert_eq!(app.buffers[app.buffer_id().unwrap()].name(), "b.rs");
        // Past c.rs, on screen already, d.rs shows in the editor you were in.
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(shown(&app), ["b.rs", "c.rs"]);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(shown(&app), ["c.rs", "d.rs"]);
        assert!(
            matches!(app.panes.get(&b), Some(Pane::Editor(id)) if app.buffers[*id].name() == "d.rs")
        );
        // An edited file isn't browsed past: it stays open, edits and all.
        let d = app.buffers.iter().position(|b| b.name() == "d.rs").unwrap();
        app.buffers[d].insert("edit ");
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(shown(&app), ["c.rs", "e.rs"]);
        assert!(app.buffers[d].dirty);
        // Ctrl-o on e.rs now leaves d.rs where e.rs was, with e.rs beside it.
        press(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_eq!(shown(&app), ["c.rs", "d.rs", "e.rs"]);
    }
    #[test]
    fn browsing_the_explorer_previews_files_in_one_reused_buffer() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(dir.path().join(name), format!("{name}\n")).unwrap();
        }
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let shown_in = |app: &App, pane| match app.panes.get(&pane) {
            Some(Pane::Editor(id)) => app.buffers[*id].name(),
            _ => String::new(),
        };
        // Raido starts with one empty pane, which previews fill.
        let shown = |app: &App| shown_in(app, 0);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(app.sidebar_focus);
        // Ctrl-e lands in the explorer even after visiting the Git section.
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(app.git_focus);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(app.sidebar_focus && !app.git_focus);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(
            !app.sidebar_focus,
            "Ctrl-e in the explorer returns to the pane"
        );
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('g'), KeyModifiers::NONE);
        assert!(app.sidebar_focus && app.git_focus);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(app.sidebar_focus && !app.git_focus);
        let start = app.buffers.len();
        // Each arrow press shows the highlighted file; focus stays in the sidebar.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        let first = shown(&app);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        let second = shown(&app);
        assert_ne!(first, second);
        assert!(second.ends_with(".txt"));
        assert!(app.sidebar_focus);
        // Previews reuse one buffer instead of opening one per file.
        assert_eq!(app.buffers.len(), start + 1);
        // Enter keeps the file open and focuses it; the next preview gets a new buffer.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!app.sidebar_focus);
        assert_eq!(shown(&app), second);
        assert_eq!(app.panes.len(), 1);
        // Browsing on previews in that editor; the open file stays open.
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(shown(&app), first);
        assert!(app.sidebar_focus);
        assert_eq!(app.buffers.len(), start + 2);
        assert!(app.message.contains("Ctrl-o beside"), "{}", app.message);
        // The next preview reuses that buffer.
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        let third = shown(&app);
        assert!(third != first && third != second && third.ends_with(".txt"));
        assert_eq!((app.panes.len(), app.buffers.len()), (1, start + 2));
        // Ctrl-o opens it beside the file it stood in for, which comes back.
        press(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_eq!(app.panes.len(), 2);
        assert_eq!(shown(&app), second);
        assert_eq!(shown_in(&app, app.focused), third);
        assert!(!app.sidebar_focus);
        // Enter on a file browsed to keeps it in the editor you're in.
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(shown_in(&app, app.focused), first);
        assert_eq!((app.panes.len(), shown(&app)), (2, second.clone()));
        assert_eq!(app.buffers.len(), start + 3);
    }
    #[test]
    fn opening_a_file_replaces_the_editor_and_ctrl_o_opens_it_beside() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"] {
            std::fs::write(dir.path().join(name), format!("// {name}\n")).unwrap();
        }
        let file = |name: &str| dir.path().join(name);
        let name = |app: &App, pane| match app.panes.get(&pane) {
            Some(Pane::Editor(id)) => app.buffers[*id].name(),
            _ => String::new(),
        };
        // Ctrl-o fills the empty pane Raido starts with rather than split it.
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.open_file(&file("a.rs"), Open::Beside).unwrap();
        assert_eq!(app.panes.len(), 1);
        let a = app.focused;
        assert_eq!(name(&app, a), "a.rs");
        // Another file takes its place in the editor; a.rs stays open, out of view.
        screen(&mut app, 200, 40);
        app.open(&file("b.rs")).unwrap();
        assert_eq!((app.focused, app.panes.len()), (a, 1));
        assert_eq!(name(&app, a), "b.rs");
        assert!(app.buffers.iter().any(|b| b.name() == "a.rs"));
        // Ctrl-o in Ctrl-p opens one beside it, which stays as it is.
        let finder = |app: &mut App, typed: &str, modifiers: KeyModifiers| {
            press(app, KeyCode::Char('p'), KeyModifiers::CONTROL);
            for c in typed.chars() {
                press(app, KeyCode::Char(c), KeyModifiers::NONE);
            }
            let code = if modifiers == KeyModifiers::CONTROL {
                KeyCode::Char('o')
            } else {
                KeyCode::Enter
            };
            press(app, code, modifiers);
        };
        finder(&mut app, "a.rs", KeyModifiers::CONTROL);
        let beside = app.focused;
        assert_ne!(beside, a);
        assert_eq!(
            (name(&app, a), name(&app, beside)),
            ("b.rs".into(), "a.rs".into())
        );
        let rect = |app: &App, pane| app.rectangles.iter().find(|(i, _)| *i == pane).unwrap().1;
        screen(&mut app, 200, 40);
        assert_eq!(rect(&app, a).y, rect(&app, beside).y, "side by side");
        // One already on screen is focused, not opened again.
        app.open(&file("b.rs")).unwrap();
        assert_eq!((app.focused, app.panes.len()), (a, 2));
        // Enter in Ctrl-p and :e open in the editor you're in.
        finder(&mut app, "c.rs", KeyModifiers::NONE);
        assert_eq!((app.focused, app.panes.len()), (a, 2));
        assert_eq!(name(&app, a), "c.rs");
        app.command("e d.rs").unwrap();
        assert_eq!(
            (app.focused, app.panes.len(), name(&app, a)),
            (a, 2, "d.rs".into())
        );
        // Alt-Enter and Shift-Enter, where the terminal sends them, open beside too;
        // a pane too narrow to halve is stacked.
        screen(&mut app, 150, 40);
        finder(&mut app, "b.rs", KeyModifiers::ALT);
        let b = app.focused;
        assert_eq!((app.panes.len(), name(&app, b)), (3, "b.rs".into()));
        screen(&mut app, 150, 40);
        assert_eq!(rect(&app, a).x, rect(&app, b).x, "stacked");
        app.focused = a;
        finder(&mut app, "c.rs", KeyModifiers::SHIFT);
        assert_eq!(app.panes.len(), 4);
        // A fresh split (Ctrl-b %) takes the next file, the editor beside it staying.
        app.focused = b;
        app.split_editor(Axis::Horizontal).unwrap();
        let fresh = app.focused;
        app.open(&file("e.rs")).unwrap();
        assert_eq!((app.focused, name(&app, fresh)), (fresh, "e.rs".into()));
        assert_eq!((name(&app, b), app.panes.len()), ("b.rs".into(), 5));
        // From a pane that isn't an editor, a file opens in the first editor.
        let shell = app.add_pane(Pane::Ai(None), Axis::Horizontal);
        app.open(&file("b.rs")).unwrap();
        assert_eq!(app.focused, b);
        app.focused = shell;
        let first = app.editor_pane().unwrap();
        app.open(&file("d.rs")).unwrap();
        assert_eq!((app.focused, name(&app, first)), (first, "d.rs".into()));
        // Going to a definition stays in the pane.
        app.focused = fresh;
        app.open_file(&file("b.rs"), Open::Here).unwrap();
        assert_eq!((app.focused, app.panes.len()), (fresh, 6));
        assert_eq!(name(&app, fresh), "b.rs");
        // With 12 panes open, Ctrl-o takes the focused editor's place, and says so.
        for n in 0..6 {
            let path = file(&format!("more{n}.rs"));
            std::fs::write(&path, "").unwrap();
            app.open_file(&path, Open::Beside).unwrap();
        }
        assert_eq!(app.panes.len(), 12);
        let last = app.focused;
        let one_more = file("one_more.rs");
        std::fs::write(&one_more, "").unwrap();
        app.open_file(&one_more, Open::Beside).unwrap();
        assert_eq!((app.panes.len(), app.focused), (12, last));
        assert_eq!(name(&app, last), "one_more.rs");
        assert!(app.message.contains("12 panes are open"), "{}", app.message);
    }
    #[test]
    fn field_guide_stays_open_while_commands_and_edits_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "hello\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        assert!(app.help && app.help_focus);
        // Focused, the guide scrolls with plain keys — no Alt needed on macOS.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(app.help_scroll, 2);
        press(&mut app, KeyCode::Char('k'), KeyModifiers::NONE);
        assert_eq!(app.help_scroll, 1);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.help_scroll, 0);
        assert_eq!(app.active_buffer().unwrap().line(0), "hello", "no edits");
        // A command typed with the guide open runs, and the guide stays.
        press(&mut app, KeyCode::Char(':'), KeyModifiers::NONE);
        for c in "theme nord".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.config.theme, "nord");
        assert!(app.help);
        // Editing works too.
        press(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Char('!'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.active_buffer().unwrap().line(0), "hello!");
        assert!(app.help);
        // Alt-arrows scroll the guide; it renders docked beside the panes.
        press(&mut app, KeyCode::Down, KeyModifiers::ALT);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 30)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("FIELD GUIDE"));
        assert!(screen.contains("a.txt"), "editor pane still visible");
        assert!(screen.contains("◉ RAIDO"), "the logo stays in the header");
        assert!(!screen.contains("ALL SYSTEMS IN VIEW"), "no tagline");
        assert_eq!(app.help_scroll, 1);
        assert!(!app.help_focus, "typing went back to work");
        // Esc leaves a focused guide open; F1 refocuses it, then closes it.
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        assert!(app.help && app.help_focus);
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.help_scroll, 11);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.help && !app.help_focus);
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        assert!(!app.help);
    }
    #[test]
    fn relative_jumps_follow_the_numbers_shown_with_rnu() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lines.txt");
        let text: String = (1..=40).map(|i| format!("  line {i}\n")).collect();
        std::fs::write(&path, text).unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        app.command("set rnu").unwrap();
        app.command("20").unwrap();
        let row = |app: &mut App| app.active_buffer().unwrap().row;
        assert_eq!(row(&mut app), 19);
        // 15 then Enter: fifteen lines down, on the first non-blank.
        press(&mut app, KeyCode::Char('1'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('5'), KeyModifiers::NONE);
        assert!(app.message.contains("15 lines down"), "{}", app.message);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(row(&mut app), 34);
        assert_eq!(app.active_buffer().unwrap().col, 2);
        // 15 then -: fifteen lines up. 3k / 3j work too.
        press(&mut app, KeyCode::Char('1'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('5'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('-'), KeyModifiers::NONE);
        assert_eq!(row(&mut app), 19);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('k'), KeyModifiers::NONE);
        assert_eq!(row(&mut app), 16);
        // :+N / :-N in the command line; :N stays absolute.
        app.command("+10").unwrap();
        assert_eq!(row(&mut app), 26);
        app.command("-6").unwrap();
        assert_eq!(row(&mut app), 20);
        app.command("5").unwrap();
        assert_eq!(row(&mut app), 4);
    }
    #[test]
    fn ai_panes_open_beside_or_below_and_missing_clis_explain_install() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let rects = |app: &mut App| {
            app.rectangles.clear();
            app.tiles
                .rectangles(Rect::new(0, 0, 120, 40), &mut app.rectangles);
            app.rectangles.clone()
        };
        app.command("ai below").unwrap();
        let r = rects(&mut app);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].1.x, r[1].1.x, "stacked panes share a column");
        app.close(false).unwrap();
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
        let r = rects(&mut app);
        assert_eq!(r[0].1.y, r[1].1.y, "side-by-side panes share a row");
        app.close(false).unwrap();
        // The config default applies when no placement is given.
        app.config.ai_split = "below".into();
        app.command("ai").unwrap();
        let r = rects(&mut app);
        assert_eq!(r[0].1.x, r[1].1.x);
        // A CLI that is not installed explains how to get it.
        assert!(matches!(app.panes.get(&app.focused), Some(Pane::Ai(None))));
        let error = app.launch_agent("raido-no-such-agent", None).unwrap_err();
        assert!(error.to_string().contains("isn't an AI CLI Raido knows"));
        assert!(app.command("ai nonsense").is_err());
    }
    #[test]
    fn field_guide_fits_small_screens_and_scrolls_to_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        for (width, height) in [(80u16, 24u16), (60, 20), (120, 30)] {
            let mut seen = String::new();
            app.help_scroll = 0;
            let mut last = usize::MAX;
            while last != app.help_scroll {
                last = app.help_scroll;
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                        .unwrap();
                terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
                let screen: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                seen.push_str(&screen);
                press(&mut app, KeyCode::Down, KeyModifiers::ALT);
            }
            // Every section, down to the last row, is reachable at this size.
            for heading in [
                "THEMES",
                "WORKSPACE",
                "EDITOR",
                "MARKDOWN",
                "COMMANDS",
                "rnu",
            ] {
                assert!(seen.contains(heading), "{heading} at {width}x{height}");
            }
        }
    }
    #[cfg(unix)]
    #[test]
    fn your_own_ai_launchers_from_config_run_in_ai_panes() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        // Exactly what a user writes in config.toml.
        let config: crate::config::Config = toml::from_str(
            r#"
[ai.local]
program = "sh"
args = ["-c", "echo local {model}; sleep 5"]
model = "tiny"

[ai.llamacpp]
program = "sh"
args = ["-c", "echo $OPENAI_BASE_URL; sleep 5"]
env = { OPENAI_BASE_URL = "http://localhost:8080/v1" }
"#,
        )
        .unwrap();
        app.config.ai = config.ai;
        assert_eq!(app.custom_agents(), vec!["llamacpp"]);
        let terminals = |app: &App| {
            app.panes
                .values()
                .filter(|p| matches!(p, Pane::Terminal(_)))
                .count()
        };
        // :ai local uses [ai.local], with a model override.
        app.command("ai local big below").unwrap();
        assert_eq!(terminals(&app), 1);
        // Launcher key 7, after the built-ins, runs the first custom entry in the AI
        // pane itself.
        app.command("ai").unwrap();
        assert!(matches!(app.panes.get(&app.focused), Some(Pane::Ai(None))));
        press(&mut app, KeyCode::Char('7'), KeyModifiers::NONE);
        assert_eq!(terminals(&app), 2);
        assert!(matches!(app.panes.get(&app.focused), Some(Pane::Terminal(t)) if t.title == "sh"));
        // Unknown names and missing programs explain themselves.
        assert!(app.command("ai nosuch").is_err());
        app.config.ai.get_mut("llamacpp").unwrap().program = "raido-no-such-llm".into();
        let error = app.command("ai llamacpp").unwrap_err().to_string();
        assert!(error.contains("not on PATH"), "{error}");
    }
    #[test]
    fn pane_shortcuts_focus_and_collapse_without_losing_buffers() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('%'), KeyModifiers::NONE);
        assert_eq!(app.panes.len(), 2);
        app.tiles
            .rectangles(Rect::new(0, 0, 120, 40), &mut app.rectangles);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(app.focused, 0);
        app.close(false).unwrap();
        assert_eq!(app.panes.len(), 1);
        assert!(app.tiles.contains(app.focused));
    }
    #[test]
    fn rendering_contains_editor_tree_git_and_ai_at_multiple_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.rs");
        std::fs::write(&path, "fn main() { println!(\"hello\"); }\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        app.add_pane(Pane::Ai(None), Axis::Horizontal);
        for (width, height) in [(160, 45), (80, 24), (45, 12), (20, 8)] {
            let backend = ratatui::backend::TestBackend::new(width, height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
            let rendered = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect::<String>();
            assert!(rendered.contains("RAIDO"));
            if width == 160 {
                for needle in [
                    "EXPLORER",
                    "GIT / TREE",
                    "main.rs",
                    "OpenAI Codex",
                    "Claude Code",
                ] {
                    assert!(rendered.contains(needle), "Missing {needle}");
                }
            }
        }
    }
    #[test]
    fn arrows_move_only_to_panes_on_that_side() {
        // Two panes on top, one full-width pane below.
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let top_left = app.focused;
        app.split_editor(Axis::Vertical).unwrap();
        let below = app.focused;
        app.focused = top_left;
        app.split_editor(Axis::Horizontal).unwrap();
        let top_right = app.focused;
        // A wide window: the old centre-to-centre rule picked the pane below for Right.
        app.tiles
            .rectangles(Rect::new(0, 0, 200, 30), &mut app.rectangles);
        let mut go = |from, key| {
            app.focused = from;
            press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
            press(&mut app, key, KeyModifiers::NONE);
            app.focused
        };
        assert_eq!(
            go(top_left, KeyCode::Right),
            top_right,
            "not the wide pane below"
        );
        assert_eq!(go(top_left, KeyCode::Down), below);
        assert_eq!(go(top_right, KeyCode::Left), top_left);
        assert_eq!(go(top_right, KeyCode::Down), below);
        assert_eq!(
            go(top_right, KeyCode::Right),
            top_right,
            "nothing further right"
        );
        assert_eq!(go(below, KeyCode::Right), below);
        assert_eq!(go(below, KeyCode::Left), below);
        assert!([top_left, top_right].contains(&go(below, KeyCode::Up)));
    }
    #[test]
    fn the_top_bar_puts_the_project_name_first_and_in_bold() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("beacon-service");
        std::fs::create_dir(&root).unwrap();
        let mut app = App::new(root, None, false).unwrap();
        app.config.icons = crate::config::Icons::Basic;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 30)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let top: String = (0..140).map(|x| buffer[(x, 0)].symbol()).collect();
        assert!(top.starts_with(" ◉ RAIDO  beacon-service "), "{top}");
        // Bold, on a band of the theme's selection color, in its text color.
        let start = top.find("beacon").unwrap() as u16 - 2; // "◉" is 3 bytes, 1 column
        let cell = &buffer[(start, 0)];
        assert_eq!(cell.symbol(), "b");
        assert!(cell.modifier.contains(ratatui::style::Modifier::BOLD));
        assert_eq!(cell.bg, crate::config::color(&app.theme.selection));
        assert_eq!(cell.fg, crate::config::color(&app.theme.foreground));
        // A name too long for a third of the width is cut, not run into the dock.
        let long = dir
            .path()
            .join("a-project-with-a-really-long-name-that-goes-on");
        std::fs::create_dir(&long).unwrap();
        let mut app = App::new(long, None, false).unwrap();
        let top = screen(&mut app, 90, 30).remove(0);
        // 90 columns: up to 30 for the name, the last one the "…".
        assert!(top.contains(" a-project-with-a-really-long-… "), "{top}");
    }
    #[test]
    fn the_top_bar_ends_with_the_branch_and_panes_not_the_version() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let top = screen(&mut app, 140, 30).remove(0);
        assert!(top.trim_end().ends_with("panes"), "{top}");
        assert!(!top.contains(crate::VERSION), "{top}");
        // `raido --version` and what Raido tells other programs still read this.
        assert_eq!(crate::VERSION, env!("CARGO_PKG_VERSION"));
    }
    #[test]
    fn many_docked_panes_fit_the_top_bar_at_every_width() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        for _ in 0..11 {
            app.split_editor(Axis::Horizontal).unwrap();
        }
        // Dock all but the one on screen: "dock 1 [scratch] 2 [scratch] … +N".
        while app.visible().len() > 1 {
            app.command("dock").unwrap();
        }
        assert_eq!(app.docked.len(), 11);
        // The "+N" for the tabs that don't fit used to land one column past the edge.
        for width in 45..=160 {
            let top = screen(&mut app, width, 30).remove(0);
            assert!(top.contains(" dock "), "{width}: {top}");
        }
    }
    #[test]
    fn pane_titles_count_the_open_panes_docked_ones_too() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let first = app.focused;
        let mut ids = vec![first];
        for _ in 0..3 {
            app.split_editor(Axis::Horizontal).unwrap();
            ids.push(app.focused);
        }
        let numbers = |app: &App| {
            ids.iter()
                .map(|id| app.pane_number(*id))
                .collect::<Vec<_>>()
        };
        assert_eq!(numbers(&app)[..], [1, 2, 3, 4]);
        // Docking keeps a pane's number.
        app.focused = ids[3];
        app.command("dock").unwrap();
        assert_eq!(app.pane_number(ids[3]), 4);
        // Closing one renumbers the rest, docked ones included.
        app.focused = ids[1];
        app.command("q").unwrap();
        assert!(!app.panes.contains_key(&ids[1]));
        assert_eq!(app.pane_number(ids[0]), 1);
        assert_eq!(app.pane_number(ids[2]), 2);
        assert_eq!(app.pane_number(ids[3]), 3);
        let shown = screen(&mut app, 120, 30).join("\n");
        assert!(shown.contains("◉ 1 [scratch]") && shown.contains("╭ 2 [scratch]"));
        assert!(
            !shown.contains("╭ 3 ") && !shown.contains("╭ 4 "),
            "{shown}"
        );
    }
    #[cfg(unix)]
    #[test]
    fn docked_panes_keep_running_and_come_back_to_the_same_place() {
        // Two panes on top (a, b), a shell below across the whole width (c).
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let a = app.focused;
        app.open_terminal(
            Some((
                "/bin/sh",
                vec!["-c".into(), "read x; echo got-$x; exec cat".into()],
            )),
            Some(Axis::Vertical),
        )
        .unwrap();
        let c = app.focused;
        app.focused = a;
        app.split_editor(Axis::Horizontal).unwrap();
        let b = app.focused;
        let prefix = |app: &mut App, code| {
            press(app, KeyCode::Char('b'), KeyModifiers::CONTROL);
            press(app, code, KeyModifiers::SHIFT);
        };
        let rect = |app: &App, id| app.rectangles.iter().find(|(i, _)| *i == id).map(|r| r.1);
        screen(&mut app, 120, 30);
        let (before_b, before_c) = (rect(&app, b).unwrap(), rect(&app, c).unwrap());
        // Dock the shell: the top panes take its room, and focus goes there.
        app.focused = c;
        prefix(&mut app, KeyCode::Char('d'));
        assert_eq!(app.docked, vec![c]);
        assert_ne!(app.focused, c);
        let shown = screen(&mut app, 120, 30).join("\n");
        assert!(rect(&app, c).is_none());
        assert!(
            rect(&app, a).unwrap().height > before_c.y - 2,
            "full height now"
        );
        assert!(
            shown.contains(" dock ") && shown.contains(" 1 sh "),
            "{shown}"
        );
        // It keeps running while docked.
        if let Some(Pane::Terminal(t)) = app.panes.get_mut(&c) {
            t.send(b"hi\n").unwrap();
        }
        let mut got = false;
        for _ in 0..200 {
            app.tick();
            if let Some(Pane::Terminal(t)) = app.panes.get(&c) {
                got = t.transcript().contains("got-hi");
            }
            if got {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(got, "the docked shell answered");
        // Dock b too, then bring both back from the list and a tab click.
        app.focused = b;
        app.command("dock").unwrap();
        assert_eq!(app.visible(), vec![a]);
        prefix(&mut app, KeyCode::Char('d'));
        assert!(app.message.contains("last pane"), "the last one stays");
        prefix(&mut app, KeyCode::Char('D'));
        assert_eq!(app.dock_list, Some(1), "the newest is selected");
        press(&mut app, KeyCode::Char('1'), KeyModifiers::NONE);
        assert_eq!(app.focused, c);
        screen(&mut app, 120, 30);
        assert_eq!(rect(&app, c).unwrap().y, before_c.y, "back below");
        let (id, tab) = app.dock_tabs[0];
        assert_eq!(id, b);
        app.event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: tab.x + 1,
            row: tab.y,
            modifiers: KeyModifiers::NONE,
        }));
        screen(&mut app, 120, 30);
        assert_eq!(rect(&app, b), Some(before_b), "same place and size");
        assert_eq!(rect(&app, c), Some(before_c));
        assert!(app.docked.is_empty());
        // Docked panes are saved with the session; x in the list closes one.
        app.focused = c;
        app.command("dock").unwrap();
        assert_eq!(app.session().docked, vec![c]);
        app.command("undock").unwrap();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(!app.panes.contains_key(&c) && app.docked.is_empty());
        assert_eq!(app.visible().len(), 2);
    }
    #[test]
    fn ctrl_b_y_hands_the_mouse_to_the_terminal_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let toggle = |app: &mut App| {
            press(app, KeyCode::Char('b'), KeyModifiers::CONTROL);
            press(app, KeyCode::Char('y'), KeyModifiers::NONE);
        };
        assert!(app.mouse_wanted());
        toggle(&mut app);
        assert!(!app.mouse_wanted(), "released for the terminal's selection");
        let shown = screen(&mut app, 120, 20).join("\n");
        assert!(shown.contains("MOUSE RELEASED"), "{shown}");
        // The copy key this OS's terminals use: ⌘C on a Mac, Ctrl-Shift-C elsewhere.
        assert!(shown.contains(crate::platform::COPY_KEY), "{shown}");
        assert!(shown.contains("EXPLORER"), "the layout stays as it is");
        toggle(&mut app);
        assert!(app.mouse_wanted());
        assert!(!screen(&mut app, 120, 20)
            .join("\n")
            .contains("MOUSE RELEASED"));
        // :mouse off / on say what they mean, whatever the state.
        app.command("mouse off").unwrap();
        app.command("mouse off").unwrap();
        assert!(!app.mouse_wanted());
        app.command("mouse on").unwrap();
        assert!(app.mouse_wanted());
        assert!(app.command("mouse sideways").is_err());
        app.config.mouse = false;
        toggle(&mut app);
        assert!(app.message.contains("mouse = false"));
    }
    #[test]
    fn move_mode_moves_stacked_panes_with_plain_arrows() {
        // A big pane with a smaller one under it. Terminal.app sends Shift+↑ as a
        // plain ↑, which after Ctrl-b moves focus; move mode needs no Shift.
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let big = app.focused;
        app.split_editor(Axis::Vertical).unwrap();
        let small = app.focused;
        app.tiles.resize(small, Axis::Vertical, 20);
        let area = Rect::new(0, 0, 120, 40);
        let at = |app: &mut App, id| {
            app.rectangles.clear();
            app.tiles.rectangles(area, &mut app.rectangles);
            app.rectangles.iter().find(|(i, _)| *i == id).unwrap().1
        };
        let (top, bottom) = (at(&mut app, big), at(&mut app, small));
        assert!(top.height > bottom.height);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('w'), KeyModifiers::NONE);
        assert!(app.moving);
        assert!(screen(&mut app, 100, 20).join("\n").contains("MOVE"));
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(
            at(&mut app, small),
            top,
            "the small pane takes the big place"
        );
        assert_eq!(at(&mut app, big), bottom);
        assert_eq!(app.focused, small);
        // It keeps moving until Enter or Esc: j takes it back down.
        press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(at(&mut app, small), bottom);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.moving);
        // Any other key ends it and does its usual job.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('w'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char(':'), KeyModifiers::NONE);
        assert!(!app.moving && app.input.is_some());
        // Alone, there's nothing to move.
        let dir = tempfile::tempdir().unwrap();
        let mut alone = App::new(dir.path().into(), None, false).unwrap();
        press(&mut alone, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut alone, KeyCode::Char('w'), KeyModifiers::NONE);
        assert!(!alone.moving && alone.message.contains("Only one pane"));
    }
    #[test]
    fn resize_mode_resizes_with_plain_arrows() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.split_editor(Axis::Horizontal).unwrap();
        let percent = |app: &App| match &app.tiles {
            Tile::Split { percent, .. } => *percent,
            Tile::Leaf(_) => unreachable!(),
        };
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(app.resizing);
        assert!(screen(&mut app, 100, 20).join("\n").contains("RESIZE"));
        press(&mut app, KeyCode::Right, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
        assert_eq!(percent(&app), 60);
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(percent(&app), 55);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert!(app.message.contains("No stacked split"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.resizing);
        // Any other key ends it and does its usual job.
        app.command("noh").unwrap();
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char(':'), KeyModifiers::NONE);
        assert!(!app.resizing && app.input.is_some());
    }
    /// Three panes stacked on the left and one the whole height on the right: the
    /// line between them, dragged with the mouse, resizes all four.
    #[test]
    fn dragging_the_line_between_panes_resizes_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let left = app.focused;
        app.split_editor(Axis::Horizontal).unwrap();
        let right = app.focused;
        app.focused = left;
        app.split_editor(Axis::Vertical).unwrap();
        app.split_editor(Axis::Vertical).unwrap();
        app.focused = right;
        screen(&mut app, 160, 40);
        let rect = |app: &App, id: usize| app.rectangles.iter().find(|(p, _)| *p == id).unwrap().1;
        let before = app.rectangles.clone();
        let line = rect(&app, right).x;
        let mouse = |app: &mut App, kind, column, row| {
            app.event(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }));
        };
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            line - 1,
            20,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            line - 21,
            20,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            line - 21,
            20,
        );
        screen(&mut app, 160, 40);
        let after = rect(&app, right);
        assert!(after.x <= line - 19 && after.x >= line - 21, "{after:?}");
        for (id, was) in before.iter().filter(|(id, _)| *id != right) {
            let now = rect(&app, *id);
            assert_eq!(
                (now.x, now.right()),
                (was.x, after.x),
                "pane {id} narrows with it"
            );
            assert_eq!((now.y, now.height), (was.y, was.height));
        }
        // Dragging the line selected nothing and left the focus where it was.
        assert!(app.press.is_none() && app.grab.is_none());
        assert_eq!(app.focused, right);
        assert_eq!(app.mode, Mode::Normal);
        // A click on a stacked pane's title (on a line too) focuses that pane.
        let lower = before
            .iter()
            .map(|(_, r)| *r)
            .filter(|r| r.y > 3)
            .min_by_key(|r| r.y)
            .unwrap();
        let id = app
            .rectangles
            .iter()
            .find(|(_, r)| r.y == lower.y)
            .unwrap()
            .0;
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            lower.x + 4,
            lower.y,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            lower.x + 4,
            lower.y,
        );
        assert_eq!(app.focused, id);
        // Maximized, there are no lines to drag.
        app.zoom = true;
        screen(&mut app, 160, 40);
        assert!(app
            .tiles
            .divider_at(app.panes_area, &app.docked, (line, 20))
            .is_none());
    }
    /// An AI rewrites the file you have open: the pane shows it within a quarter of
    /// a second, cursor kept. With unsaved edits of yours, its changes are merged in
    /// where they don't meet yours; where they do, yours stay until you choose, and
    /// what it changes after that still comes in.
    #[test]
    fn a_file_on_screen_follows_what_an_ai_writes_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.py");
        std::fs::write(&path, "a = 1\nb = 2\nc = 3\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path.clone()), false).unwrap();
        let id = app.buffer_id().unwrap();
        app.buffers[id].row = 2;
        let wait_for = |app: &mut App, text: &str| {
            let start = Instant::now();
            while app.buffers[id].text != text {
                assert!(
                    start.elapsed() < Duration::from_secs(1),
                    "not reloaded: {:?}",
                    app.buffers[id].text.to_string()
                );
                app.tick();
                std::thread::sleep(Duration::from_millis(20));
            }
            start.elapsed()
        };
        std::fs::write(&path, "a = 1\nb = 20\nc = 3\nd = 4\n").unwrap();
        let took = wait_for(&mut app, "a = 1\nb = 20\nc = 3\nd = 4\n");
        assert!(took <= DISK_CHECK + Duration::from_millis(150), "{took:?}");
        assert_eq!(app.buffers[id].row, 2);

        // You add a line at the top and don't save; the AI adds one under `a`,
        // changes `d` and appends `e`. Both are there, and the cursor stays on `c`.
        let b = &mut app.buffers[id];
        (b.row, b.col) = (0, 0);
        b.insert("# mine\n");
        b.row = 3;
        std::fs::write(&path, "a = 1\nz = 0\nb = 20\nc = 3\nd = 40\ne = 5\n").unwrap();
        wait_for(
            &mut app,
            "# mine\na = 1\nz = 0\nb = 20\nc = 3\nd = 40\ne = 5\n",
        );
        assert!(
            app.buffers[id].dirty && app.message.contains("merged"),
            "{}",
            app.message
        );
        assert_eq!(app.buffers[id].line(app.buffers[id].row), "c = 3");
        // `u` takes the merge back out, your line still there.
        app.buffers[id].undo(false);
        assert_eq!(
            app.buffers[id].text,
            "# mine\na = 1\nb = 20\nc = 3\nd = 4\n"
        );
        app.buffers[id].undo(true);

        // Both change `c`: yours is kept there, said once; its change to `e` comes in.
        let b = &mut app.buffers[id];
        (b.row, b.col) = (4, 5);
        b.insert("3");
        std::fs::write(&path, "a = 1\nz = 0\nb = 20\nc = 300\nd = 40\ne = 50\n").unwrap();
        let start = Instant::now();
        while !app.error {
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "no conflict reported"
            );
            app.tick();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            app.message.contains("line 5")
                && app.message.contains(":e!")
                && app.message.contains(":w!"),
            "{}",
            app.message
        );
        assert_eq!(
            app.buffers[id].text,
            "# mine\na = 1\nz = 0\nb = 20\nc = 33\nd = 40\ne = 50\n"
        );
        app.notice("");
        for _ in 0..20 {
            app.tick();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(app.message, "", "said once");
        // The AI goes on: what it changes away from yours still comes in.
        std::fs::write(
            &path,
            "a = 1\nz = 0\nb = 20\nc = 300\nd = 40\ne = 50\nf = 6\n",
        )
        .unwrap();
        let mine = "# mine\na = 1\nz = 0\nb = 20\nc = 33\nd = 40\ne = 50\nf = 6\n";
        wait_for(&mut app, mine);
        // A plain save still won't write over its `c`.
        assert!(app.save(None).unwrap_err().to_string().contains(":w!"));
        // :e! takes the file; `u` brings yours back; :w! writes yours over it.
        app.command("e!").unwrap();
        let disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(app.buffers[id].text, disk.as_str());
        assert!(!app.buffers[id].dirty);
        app.buffers[id].undo(false);
        assert_eq!(app.buffers[id].text, mine);
        assert!(app.buffers[id].dirty);
        app.command("w!").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), mine);
        assert!(!app.buffers[id].dirty);
    }
    /// `:format` on a JSON file needs no language server: laid out, indented as the
    /// file is (else `tab_width`), undoable; invalid JSON is left alone with the
    /// cursor on the problem; `format_on_save = ["json"]` does it when saving.
    #[test]
    fn json_files_are_formatted_by_raido_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.json");
        let minified = "{\"name\":\"raido\",\"tags\":[\"a\",\"b\"],\"n\":1.50}\n";
        std::fs::write(&path, minified).unwrap();
        let mut app = App::new(dir.path().into(), Some(path.clone()), false).unwrap();
        let id = app.buffer_id().unwrap();
        app.buffers[id].col = 37; // on the `1` of 1.50
        app.command("format").unwrap();
        let pretty = "{\n    \"name\": \"raido\",\n    \"tags\": [\n        \"a\",\n        \"b\"\n    ],\n    \"n\": 1.50\n}\n";
        assert_eq!(app.buffers[id].text, pretty);
        assert!(app.message.contains("Formatted as JSON"), "{}", app.message);
        let b = &app.buffers[id];
        assert_eq!(&b.line(b.row)[b.col..], "1.50");
        app.command("format").unwrap();
        assert_eq!(app.message, "Already formatted");
        app.buffers[id].undo(false);
        assert_eq!(app.buffers[id].text, minified);
        // A file indented with two spaces keeps two.
        app.buffers[id].load_disk(Buffer::open(&path).unwrap());
        let two = "{\n  \"a\": [1,\n    2]}\n";
        let all = app.buffers[id].text.len_chars();
        app.buffers[id].replace(0, all, two);
        app.command("format").unwrap();
        assert_eq!(
            app.buffers[id].text,
            "{\n  \"a\": [\n    1,\n    2\n  ]\n}\n"
        );
        // Invalid: nothing changes, and the cursor goes to the problem.
        let broken = "{\n  \"a\": 1\n  \"b\": 2\n}\n";
        let all = app.buffers[id].text.len_chars();
        app.buffers[id].replace(0, all, broken);
        let error = app.command("format").unwrap_err().to_string();
        assert!(error.contains("line 3, column 3"), "{error}");
        assert_eq!(app.buffers[id].text, broken);
        assert_eq!((app.buffers[id].row, app.buffers[id].col), (2, 2));
        // Formatted on save when asked to.
        app.config.format_on_save = vec!["json".into()];
        let all = app.buffers[id].text.len_chars();
        app.buffers[id].replace(0, all, "[1,2]\n");
        app.command("w!").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[\n    1,\n    2\n]\n"
        );
        assert!(app.message.contains("formatted as JSON"), "{}", app.message);
    }
    #[test]
    fn the_active_pane_carries_the_raido_mark() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.split_editor(Axis::Horizontal).unwrap();
        let marks = |app: &mut App| -> Vec<String> {
            screen(app, 120, 20)
                .iter()
                .flat_map(|row| {
                    row.match_indices("◉ ")
                        .map(|(at, _)| row[at..].chars().take(12).collect::<String>())
                })
                .filter(|s| !s.starts_with("◉ RAIDO"))
                .collect()
        };
        let focused = app.focused + 1;
        let shown = marks(&mut app);
        assert_eq!(shown.len(), 1, "only the focused pane: {shown:?}");
        assert!(shown[0].starts_with(&format!("◉ {focused} ")), "{shown:?}");
        // In the accent color.
        let backend = ratatui::backend::TestBackend::new(120, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let accent = crate::config::color(&app.theme.accent);
        let dot = (0..20)
            .flat_map(|y| (0..120).map(move |x| (x, y)))
            .filter(|&(x, y)| y > 0 && buffer[(x, y)].symbol() == "◉")
            .collect::<Vec<_>>();
        assert_eq!(dot.len(), 1);
        assert_eq!(buffer[dot[0]].fg, accent);
        // Focus moves to the explorer: so does the mark.
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let shown = marks(&mut app);
        assert_eq!(shown.len(), 1);
        assert!(shown[0].starts_with("◉ EXPLORER"), "{shown:?}");
    }
    #[test]
    fn a_maximized_pane_says_other_panes_are_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let zoom = |app: &mut App| {
            press(app, KeyCode::Char('b'), KeyModifiers::CONTROL);
            press(app, KeyCode::Char('z'), KeyModifiers::NONE);
        };
        zoom(&mut app);
        assert!(
            !screen(&mut app, 100, 20).join("\n").contains("MAXIMIZED"),
            "nothing hidden"
        );
        zoom(&mut app);
        app.split_editor(Axis::Horizontal).unwrap();
        app.split_editor(Axis::Vertical).unwrap();
        zoom(&mut app);
        assert!(app.zoom);
        let shown = screen(&mut app, 100, 20).join("\n");
        assert!(
            shown.contains("MAXIMIZED · 2 more panes · Ctrl-b z restores"),
            "{shown}"
        );
        // Narrow: a shorter badge still fits on the border.
        assert!(screen(&mut app, 50, 12).join("\n").contains("+2 panes"));
        zoom(&mut app);
        assert!(!screen(&mut app, 100, 20).join("\n").contains("MAXIMIZED"));
    }
    #[test]
    fn panes_move_swap_and_flip_after_they_are_made() {
        // Two panes on top (a, b), one full-width pane below (c).
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let a = app.focused;
        app.split_editor(Axis::Vertical).unwrap();
        let c = app.focused;
        app.focused = a;
        app.split_editor(Axis::Horizontal).unwrap();
        let b = app.focused;
        app.focused = c;
        let area = Rect::new(0, 0, 120, 40);
        let at = |app: &mut App, id| {
            app.rectangles.clear();
            app.tiles.rectangles(area, &mut app.rectangles);
            app.rectangles.iter().find(|(i, _)| *i == id).unwrap().1
        };
        let prefix = |app: &mut App, code, modifiers| {
            press(app, KeyCode::Char('b'), KeyModifiers::CONTROL);
            press(app, code, modifiers);
        };
        // Nothing to its right: the bottom pane becomes a full-height right column.
        at(&mut app, c);
        prefix(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        let (ra, rb, rc) = (at(&mut app, a), at(&mut app, b), at(&mut app, c));
        assert_eq!(rc.height, area.height, "full height");
        assert!(rc.x > rb.x && rb.x > ra.x, "a | b | c");
        assert_eq!(app.focused, c, "the moved pane keeps focus");
        prefix(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert!(app.message.contains("Already there"));
        // With a pane on that side, they trade places (H J K L work too).
        prefix(&mut app, KeyCode::Char('H'), KeyModifiers::SHIFT);
        assert!(at(&mut app, c).x < at(&mut app, b).x, "a | c | b");
        // Ctrl-b Space: c's split with a turns from side by side to stacked.
        prefix(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        let (ra, rc) = (at(&mut app, a), at(&mut app, c));
        assert_eq!(ra.x, rc.x);
        assert!(rc.y > ra.y, "a above c");
        app.command("move up").unwrap();
        assert!(at(&mut app, c).y < at(&mut app, a).y, "c above a");
        assert!(app.command("move sideways").is_err());
        assert_eq!(app.panes.len(), 3);
    }
    #[test]
    fn terminals_open_below_or_beside_the_active_pane() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.config.shell = Some(if cfg!(windows) { "cmd" } else { "sh" }.into());
        let editor = app.focused;
        let area = Rect::new(0, 0, 120, 40);
        // Ctrl-b C: a shell to the right, full height.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('C'), KeyModifiers::SHIFT);
        assert_eq!(app.panes.len(), 2);
        let beside = app.focused;
        assert!(matches!(app.panes.get(&beside), Some(Pane::Terminal(_))));
        app.rectangles.clear();
        app.tiles.rectangles(area, &mut app.rectangles);
        let rect = |app: &App, id| app.rectangles.iter().find(|(i, _)| *i == id).unwrap().1;
        assert!(rect(&app, beside).x > rect(&app, editor).x);
        assert_eq!(rect(&app, beside).height, area.height);
        // Ctrl-b c: a shell below the focused one, same column.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::NONE);
        let below = app.focused;
        app.rectangles.clear();
        app.tiles.rectangles(area, &mut app.rectangles);
        assert!(rect(&app, below).y > rect(&app, beside).y);
        assert_eq!(rect(&app, below).x, rect(&app, beside).x);
        // :term right does what Ctrl-b C does.
        app.command("term right").unwrap();
        let right = app.focused;
        app.rectangles.clear();
        app.tiles.rectangles(area, &mut app.rectangles);
        assert!(rect(&app, right).x > rect(&app, below).x);
        assert_eq!(rect(&app, right).y, rect(&app, below).y);
        assert!(app.command("term sideways").is_err());
        assert_eq!(app.panes.len(), 4);
    }
    #[test]
    fn opencode_offers_your_ollama_models_as_they_come() {
        // No Ollama or OpenCode needed: the listing comes through the same channel
        // `ollama list` answers on. Names are placeholders, as any machine's are.
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let (send, listing) = mpsc::channel();
        let pane = app.add_pane(
            Pane::Ai(Some(ModelChoice::new(listing, None))),
            Axis::Horizontal,
        );
        let choice = |app: &App| match app.panes.get(&pane) {
            Some(Pane::Ai(Some(choice))) => (choice.models.clone(), choice.selected),
            _ => panic!("not choosing"),
        };
        assert!(screen(&mut app, 120, 30)
            .join("\n")
            .contains("Looking for your Ollama models"));
        send.send(Ok(vec!["model-a:tag".into(), "org/model-b".into()]))
            .unwrap();
        app.tick();
        assert_eq!(choice(&app).0, ["model-a:tag", "org/model-b"]);
        let shown = screen(&mut app, 120, 30).join("\n");
        assert!(shown.contains("[1]  model-a:tag"), "{shown}");
        assert!(shown.contains("[2]  org/model-b"));
        assert!(shown.contains("[0]  OpenCode's own choice"));
        // ↑↓ go round the two models and OpenCode's own choice.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(choice(&app).1, 2);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(choice(&app).1, 0);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(choice(&app).1, 2);
        // A digit with no model behind it does nothing.
        press(&mut app, KeyCode::Char('7'), KeyModifiers::NONE);
        assert_eq!(choice(&app).1, 2);
        assert_eq!(app.panes.len(), 2);
        // Esc: back to the launcher.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(app.panes.get(&pane), Some(Pane::Ai(None))));
        assert!(app.message.contains("AI launcher"));
    }
    #[test]
    fn opencode_still_starts_when_ollama_has_nothing_to_offer() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let problem = |result: Option<Result<Vec<String>, String>>| {
            let (send, listing) = mpsc::channel();
            let mut choice = ModelChoice::new(listing, None);
            match result {
                Some(result) => send.send(result).unwrap(),
                // The listing thread died without answering.
                None => drop(send),
            }
            assert!(choice.poll());
            assert!(!choice.listing() && choice.models.is_empty());
            // The only row left is OpenCode's own choice.
            assert_eq!(choice.selected, 0);
            choice.problem.unwrap()
        };
        let stopped = "Ollama isn't running · start it: ollama serve".to_string();
        assert_eq!(problem(Some(Err(stopped.clone()))), stopped);
        assert!(problem(Some(Ok(Vec::new()))).contains("ollama pull <model>"));
        assert!(problem(None).contains("Couldn't list"));
        // Your own [ai.opencode] is run as you wrote it, without asking.
        app.config.ai.insert("opencode".into(), Default::default());
        assert!(!app.offers_models());
    }
    // Raido's root is canonical, `\\?\C:\…` on Windows, where cmd.exe (and so every
    // npm `.cmd` shim: OpenCode, Codex, Gemini) started in C:\Windows instead.
    #[cfg(windows)]
    #[test]
    fn windows_panes_start_in_the_project_not_in_c_windows() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut app = App::new(root.clone(), None, false).unwrap();
        let args = vec!["/D".into(), "/Q".into(), "/K".into(), "cd".into()];
        app.open_terminal(Some(("cmd", args)), Some(Axis::Horizontal))
            .unwrap();
        let want = crate::platform::startable(&root).display().to_string();
        let shell = app.focused;
        let mut transcript = String::new();
        for _ in 0..500 {
            app.tick();
            if let Some(Pane::Terminal(t)) = app.panes.get(&shell) {
                transcript = t.transcript();
            }
            if transcript.contains(&want) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(transcript.contains(&want), "{want} not in {transcript:?}");
    }
    #[test]
    fn missing_ai_binary_reports_error_without_losing_pane() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        assert!(app
            .open_terminal(
                Some(("/nonexistent/raido-test-cli", Vec::new())),
                Some(Axis::Horizontal)
            )
            .is_err());
        assert_eq!(app.panes.len(), 1);
    }
    #[test]
    fn switching_all_themes_rebuilds_syntax_and_preserves_unsaved_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.rs");
        std::fs::write(&path, "fn main() { let number = 42; }\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        app.event(Event::Paste("// unsaved\n".into()));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let original = app.buffers[id].text.to_string();
        assert!(app.buffers[id].dirty);
        for (name, _) in config::BUNDLED_THEMES {
            app.syntax.prepare(id, &app.buffers[id], 10);
            assert!(!app.syntax.cache.is_empty());
            app.command(&format!("theme {name}")).unwrap();
            assert!(app.syntax.cache.is_empty());
            assert_eq!(app.config.theme, *name);
            let backend = ratatui::backend::TestBackend::new(100, 30);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
            assert_eq!(
                terminal.backend().buffer()[(99, 10)].bg,
                config::color(&app.theme.background)
            );
            assert_eq!(app.buffers[id].text.to_string(), original);
            assert!(app.buffers[id].dirty);
        }
        assert!(app.command("theme ../../bad").is_err());
        assert_eq!(app.config.theme, config::BUNDLED_THEMES.last().unwrap().0);
    }
    #[test]
    fn git_pane_shows_every_branch_and_maximizes() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                .args([
                    "-c",
                    "init.defaultBranch=main",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&["checkout", "-q", "-b", "feature"]);
        git(&["commit", "-q", "--allow-empty", "-m", "feature work"]);
        git(&["checkout", "-q", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "main work"]);
        git(&["merge", "-q", "--no-ff", "-m", "merge feature", "feature"]);
        git(&["tag", "v1.0"]);
        git(&["checkout", "-q", "-b", "topic", "HEAD~1"]);
        git(&["commit", "-q", "--allow-empty", "-m", "unmerged idea"]);
        git(&["checkout", "-q", "main"]);
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.command("git").unwrap();
        let git_id = app.focused;
        assert!(matches!(app.panes.get(&git_id), Some(Pane::Git(_))));
        for _ in 0..200 {
            app.tick();
            if let Some(Pane::Git(view)) = app.panes.get(&git_id) {
                if view.data.commits.len() == 5 && view.detail.is_some() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 40)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let screen: String = (0..buffer.area.height)
            .map(|y| {
                let row: String = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect();
                row.trim_end().to_string() + "\n"
            })
            .collect();
        for expected in [
            "feature",
            "topic",
            "merge feature",
            "unmerged idea",
            "v1.0",
            "◉ main",
        ] {
            assert!(screen.contains(expected), "missing {expected}");
        }
        // Selecting a branch jumps to its newest commit; Enter shows only it.
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        let Some(Pane::Git(view)) = app.panes.get(&git_id) else {
            unreachable!()
        };
        let topic = view
            .data
            .branches
            .iter()
            .position(|b| b.name == "topic")
            .unwrap();
        for _ in 0..topic {
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        let Some(Pane::Git(view)) = app.panes.get(&git_id) else {
            unreachable!()
        };
        assert_eq!(view.selected().unwrap().subject, "unmerged idea");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let Some(Pane::Git(view)) = app.panes.get(&git_id) else {
            unreachable!()
        };
        assert_eq!(view.only.as_deref(), Some("topic"));
        // Ctrl-b G maximizes and restores the focused Git pane, and refocuses it.
        let prefix_g = |app: &mut App| {
            press(app, KeyCode::Char('b'), KeyModifiers::CONTROL);
            press(app, KeyCode::Char('G'), KeyModifiers::SHIFT);
        };
        prefix_g(&mut app);
        assert!(app.zoom);
        // Maximized, the selected commit's details have room.
        for _ in 0..200 {
            app.tick();
            if let Some(Pane::Git(view)) = app.panes.get(&git_id) {
                if view.data.commits.len() == 4 && view.detail.is_some() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let screen: String = buffer.content.iter().map(|c| c.symbol()).collect();
        assert!(
            screen.contains("Ada <ada@example.com>  20"),
            "commit details shown"
        );
        prefix_g(&mut app);
        assert!(!app.zoom);
        app.focused = 0;
        prefix_g(&mut app);
        assert_eq!(app.focused, git_id);
        assert_eq!(app.panes.len(), 2, "one Git pane, reused");
    }
    #[test]
    fn git_with_a_commit_opens_its_diff() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                .args([
                    "-c",
                    "init.defaultBranch=main",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "first change"]);
        let first = git(&["rev-parse", "HEAD"]);
        std::fs::write(dir.path().join("a.txt"), "two\n").unwrap();
        git(&["commit", "-q", "-am", "second change"]);
        let second = git(&["rev-parse", "HEAD"]);
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        // The diff shown, and the commit selected in the graph once it has loaded.
        let shown = |app: &mut App| -> (String, Option<String>, String) {
            for _ in 0..300 {
                app.tick();
                if let Some(Pane::Git(view)) = app.panes.get(&app.focused) {
                    let diff = view.diff.as_ref().unwrap();
                    if !diff.loading && view.selected().is_some() {
                        let text: Vec<&str> = diff.lines.iter().map(|l| l.text.as_str()).collect();
                        return (
                            diff.hash.clone(),
                            view.selected().map(|c| c.hash.clone()),
                            text.join("\n"),
                        );
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("the diff never loaded");
        };
        // A short hash opens the Git pane on that commit's diff.
        app.command(&format!("git {}", &first[..7])).unwrap();
        let (hash, selected, text) = shown(&mut app);
        assert_eq!(hash, first);
        assert_eq!(
            selected.as_deref(),
            Some(first.as_str()),
            "selected for Esc"
        );
        assert!(
            text.contains("first change") && text.contains("+one"),
            "{text}"
        );
        let pane = app.focused;
        // Branches and HEAD~N work too, in the same pane, which doesn't maximize.
        app.command("git main").unwrap();
        assert_eq!(shown(&mut app).0, second);
        app.command("git HEAD~1").unwrap();
        assert_eq!(shown(&mut app).0, first);
        assert_eq!((app.focused, app.zoom, app.panes.len()), (pane, false, 2));
        // Esc goes back to the graph, on that commit.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let Some(Pane::Git(view)) = app.panes.get(&pane) else {
            unreachable!()
        };
        assert!(view.diff.is_none());
        assert_eq!(view.selected().unwrap().hash, first);
        // Not a commit, or one of Git's options: refused.
        let error = app.command("git nothing-here").unwrap_err().to_string();
        assert!(error.contains("No commit nothing-here"), "{error}");
        assert!(app.command("git --output=x").is_err());
        assert!(!dir.path().join("x").exists());
    }
    #[cfg(unix)]
    #[test]
    fn a_new_shell_starts_where_the_shell_before_it_went() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        let path = root.join("notes.txt");
        std::fs::write(&path, "notes\n").unwrap();
        let mut app = App::new(root.clone(), Some(path), false).unwrap();
        let editor = app.focused;
        let cwd = |app: &mut App, pane| {
            for _ in 0..300 {
                app.tick();
                let Some(Pane::Terminal(t)) = app.panes.get(&pane) else {
                    unreachable!()
                };
                if t.transcript().contains("ready") {
                    return t.cwd();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("the shell never started");
        };
        // A shell that moves into sub/.
        app.open_terminal(
            Some((
                "/bin/sh",
                vec!["-c".into(), "cd sub; echo ready; exec sh".into()],
            )),
            Some(Axis::Vertical),
        )
        .unwrap();
        let first = app.focused;
        assert_eq!(cwd(&mut app, first), Some(root.join("sub")));
        // Ctrl-b c from the editor: the new shell starts there too.
        app.focused = editor;
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::NONE);
        let second = app.focused;
        assert_ne!(second, first);
        assert!(app.message.starts_with("Terminal in "), "{}", app.message);
        assert!(app.message.contains("sub"), "{}", app.message);
        if let Some(Pane::Terminal(t)) = app.panes.get_mut(&second) {
            t.send(b"echo ready\r").unwrap();
        }
        assert_eq!(cwd(&mut app, second), Some(root.join("sub")));
        // Programs (AI CLIs, :run commands) start in the project.
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), "echo ready; exec sh".into()])),
            Some(Axis::Vertical),
        )
        .unwrap();
        let program = app.focused;
        assert_eq!(cwd(&mut app, program), Some(root));
    }
    /// You edit a file, an AI changes it, and you close it without saving: your
    /// edits go, so opening it again shows the file as the AI left it. Another pane
    /// still showing it keeps them; `:qa!` doesn't bring them back next time either.
    #[test]
    fn closing_a_file_without_saving_lets_go_of_your_edits() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let path = dir.path().join("main.py");
        std::fs::write(&path, "a = 1\nb = 2\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path.clone()), false).unwrap();
        let editor = app.focused;
        let id = app.buffer_id().unwrap();
        app.command("new").unwrap();
        app.focused = editor;
        app.buffers[id].insert("# mine\n");
        std::fs::write(&path, "a = 10\nb = 2\n").unwrap();
        assert!(app.close(false).is_err(), "unsaved: asks first");
        app.command("q!").unwrap();
        assert!(app.message.contains("discarded"), "{}", app.message);
        assert!(!app.panes.contains_key(&editor));
        // The AI goes on while the file is closed; opening it shows its work.
        std::fs::write(&path, "a = 10\nb = 20\n").unwrap();
        app.open(&path).unwrap();
        let start = Instant::now();
        while app.buffers[id].text != "a = 10\nb = 20\n" {
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "{:?}",
                app.buffers[id].text.to_string()
            );
            app.tick();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!app.buffers[id].dirty);

        // Shown in two panes, closing one keeps your edits in the other.
        (app.buffers[id].row, app.buffers[id].col) = (0, 0);
        app.buffers[id].insert("# mine\n");
        let other = app.focused;
        app.split_editor(Axis::Vertical).unwrap();
        app.command("q!").unwrap();
        assert!(app.panes.contains_key(&other));
        assert!(app.buffers[id].dirty);
        assert_eq!(app.buffers[id].line(0), "# mine");

        // :qa! discards them: the next session opens the file as it is.
        app.command("qa!").unwrap();
        assert!(!app.running);
        drop(app);
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.restore_session();
        let id = (0..app.buffers.len())
            .find(|&b| {
                app.buffers[b].path.as_deref() == Some(path.canonicalize().unwrap().as_path())
            })
            .unwrap();
        assert_eq!(app.buffers[id].text, "a = 10\nb = 20\n");
        assert!(!app.buffers[id].dirty);
    }
    #[cfg(unix)]
    #[test]
    fn sessions_bring_back_panes_unsaved_text_and_terminal_output() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "saved line\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path.clone()), false).unwrap();
        press(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
        for c in " + unsaved".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.open_terminal(
            Some((
                "/bin/sh",
                vec!["-c".into(), "cd sub; echo shell-marker; exec sh".into()],
            )),
            Some(Axis::Vertical),
        )
        .unwrap();
        let shell = app.focused;
        for _ in 0..200 {
            app.tick();
            let Some(Pane::Terminal(t)) = app.panes.get(&shell) else {
                unreachable!()
            };
            if t.transcript().contains("shell-marker") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        app.focused = 0;
        app.save_session(false).unwrap();
        let mut leaves = Vec::new();
        app.tiles.leaves(&mut leaves);
        drop(app);

        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.restore_session();
        assert!(
            app.message.starts_with("Session restored"),
            "{}",
            app.message
        );
        let mut restored = Vec::new();
        app.tiles.leaves(&mut restored);
        assert_eq!(restored, leaves);
        assert_eq!(app.focused, 0);
        let buffer = app.active_buffer().unwrap();
        assert_eq!(buffer.line(0), "saved line + unsaved");
        assert!(buffer.dirty, "unsaved text stays unsaved");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "saved line\n");
        let Some(Pane::Terminal(t)) = app.panes.get(&shell) else {
            panic!("terminal pane restored")
        };
        assert!(t.transcript().contains("shell-marker"));
        assert!(t.transcript().contains("restored from your last session"));
        // The shell came back in the directory it had moved to.
        let mut cwd = None;
        for _ in 0..100 {
            cwd = t.cwd();
            if cwd.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(cwd) = cwd {
            assert!(cwd.ends_with("sub"), "{}", cwd.display());
        }
        let ignore = std::fs::read_to_string(dir.path().join(".raido/.gitignore")).unwrap();
        assert!(ignore.contains('*'));
    }
    #[cfg(unix)]
    #[test]
    fn docked_panes_come_back_docked_when_the_project_reopens() {
        // Two editors on top (a, b), a shell below across the whole width (c),
        // and the shell docked when Raido quits.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let a = app.focused;
        app.open_terminal(
            Some((
                "/bin/sh",
                vec!["-c".into(), "echo docked-marker; exec sh".into()],
            )),
            Some(Axis::Vertical),
        )
        .unwrap();
        let c = app.focused;
        for _ in 0..200 {
            app.tick();
            let Some(Pane::Terminal(t)) = app.panes.get(&c) else {
                unreachable!()
            };
            if t.transcript().contains("docked-marker") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        app.focused = a;
        app.split_editor(Axis::Horizontal).unwrap();
        let b = app.focused;
        let rect = |app: &App, id| app.rectangles.iter().find(|(i, _)| *i == id).map(|r| r.1);
        screen(&mut app, 120, 30);
        let shell_room = rect(&app, c).unwrap();
        app.focused = c;
        app.command("dock").unwrap();
        assert_eq!(app.docked, vec![c]);
        let focused = app.focused;
        app.save_session(false).unwrap();
        drop(app);

        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.restore_session();
        assert!(
            app.message.starts_with("Session restored"),
            "{}",
            app.message
        );
        // Still docked: off the screen with a tab in the top bar, focus where it was.
        assert_eq!(app.docked, vec![c]);
        assert_eq!(app.visible(), vec![a, b]);
        assert_eq!(app.focused, focused);
        screen(&mut app, 120, 30);
        assert_eq!(rect(&app, c), None);
        let tabs: Vec<usize> = app.dock_tabs.iter().map(|(id, _)| *id).collect();
        assert_eq!(tabs, vec![c]);
        let Some(Pane::Terminal(t)) = app.panes.get(&c) else {
            panic!("the docked shell came back as a terminal")
        };
        assert!(t.transcript().contains("docked-marker"));
        // Brought back, it takes the place and size it had before it was docked.
        app.undock(0);
        screen(&mut app, 120, 30);
        assert_eq!(app.focused, c);
        assert_eq!(rect(&app, c), Some(shell_room));
        assert!(app.docked.is_empty());
        drop(app);

        // A session with every pane docked (hand-edited, say) shows them all rather
        // than an empty screen, and a docked pane missing from the layout is dropped.
        let mut saved = session::load(dir.path()).unwrap().unwrap();
        saved.tiles.leaves(&mut saved.docked);
        saved.docked.push(99);
        session::save(dir.path(), &serde_json::to_string(&saved).unwrap()).unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.restore_session();
        assert!(
            app.message.starts_with("Session restored"),
            "{}",
            app.message
        );
        assert!(app.docked.is_empty());
        assert_eq!(app.visible(), vec![a, b, c]);
    }
    #[cfg(unix)]
    #[test]
    fn ai_panes_hear_the_focus_and_take_screenshots() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let editor = app.focused;
        // A program that turns on bracketed paste and focus reports, as Claude Code
        // and Codex do, and prints every byte it gets in hex.
        let script = "printf '\\033[?2004h\\033[?1004h'; stty raw -echo; \
                      while true; do dd bs=1 count=1 2>/dev/null | od -An -tx1; done";
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), script.into()])),
            Some(Axis::Horizontal),
        )
        .unwrap();
        let pane = app.focused;
        let launch = |app: &mut App, name: &str| {
            let Some(Pane::Terminal(t)) = app.panes.get_mut(&pane) else {
                unreachable!()
            };
            t.launch = Launch::Agent {
                name: name.into(),
                model: None,
                session: None,
            };
        };
        launch(&mut app, "codex");
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        // Waits until the program has printed `bytes` (and everything before).
        let heard = |app: &mut App, bytes: &[u8]| {
            let want = hex(bytes);
            for _ in 0..300 {
                app.tick();
                let Some(Pane::Terminal(t)) = app.panes.get(&pane) else {
                    unreachable!()
                };
                // The hex digits it printed, without the transcript's color resets.
                let got: String = t
                    .transcript()
                    .replace("\x1b[0m", "")
                    .split_whitespace()
                    .collect();
                if t.wants_focus() && got.ends_with(&want) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        };
        assert!(heard(&mut app, b""), "focus reports on");
        // Raido's window loses the focus, gets it back; then another pane takes it.
        app.event(Event::FocusLost);
        assert!(heard(&mut app, b"\x1b[O"));
        app.event(Event::FocusGained);
        assert!(heard(&mut app, b"\x1b[I"));
        app.focused = editor;
        app.tick();
        assert!(heard(&mut app, b"\x1b[O"));
        app.focused = pane;
        app.tick();
        assert!(heard(&mut app, b"\x1b[I"));
        // ⌘V with only an image on the clipboard pastes nothing: Codex reads the
        // clipboard on Ctrl-V, Claude Code on the empty paste itself.
        app.event(Event::Paste(String::new()));
        assert!(heard(&mut app, b"\x16"));
        launch(&mut app, "claude");
        app.event(Event::Paste(String::new()));
        assert!(heard(&mut app, b"\x1b[200~\x1b[201~"));
        // Ctrl-b I from an editor: the clipboard's image, kept in Raido's folder,
        // goes to the AI pane as a path, which then has the focus.
        app.focused = editor;
        let keep = dir.path().join("images");
        let shots = dir.path().join("Desktop");
        std::fs::create_dir_all(&shots).unwrap();
        app.attach_image_from(&keep, std::slice::from_ref(&shots), |to| {
            std::fs::write(to, b"\x89PNG").is_ok()
        })
        .unwrap();
        assert_eq!(app.focused, pane);
        let image = std::fs::read_dir(&keep)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut pasted = b"\x1b[200~".to_vec();
        pasted.extend_from_slice(image.to_string_lossy().as_bytes());
        pasted.extend_from_slice(b"\x1b[201~");
        assert!(heard(&mut app, &pasted));
        assert!(
            app.message.contains("Image from the clipboard"),
            "{}",
            app.message
        );
        // No image anywhere: said, and nothing typed.
        let error = app
            .attach_image_from(&keep, &[shots], |_| false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("no screenshot in the last 30 minutes"),
            "{error}"
        );
        // ⌘V with a screenshot on the clipboard pastes the path Raido put beside it
        // (paste_screenshots): handed over the way the agent takes an image.
        app.image_folder = Some(keep.clone());
        launch(&mut app, "local");
        app.event(Event::Paste(image.to_string_lossy().into_owned()));
        let mut pasted = b"\x1b[200~".to_vec();
        pasted.extend_from_slice(image.to_string_lossy().as_bytes());
        pasted.extend_from_slice(b" \x1b[201~");
        assert!(heard(&mut app, &pasted), "ollama run gets a space after it");
        assert!(app.message.starts_with("Screenshot → "), "{}", app.message);
        // Any other paste is just text.
        app.event(Event::Paste("ab".into()));
        assert!(heard(&mut app, b"\x1b[200~ab\x1b[201~"));
    }
    #[cfg(unix)]
    #[test]
    fn ai_panes_show_their_model_and_effort_at_the_bottom_right() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("claude-home");
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        // Conversations live in the folder of the project they began in.
        let project = home.join("projects/-elsewhere");
        std::fs::create_dir_all(&project).unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let editor = app.focused;
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), "exec sleep 30".into()])),
            Some(Axis::Horizontal),
        )
        .unwrap();
        let pane = app.focused;
        let first = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let second = "6e0449c2-4ca3-4fde-a7c1-23fda501b633";
        let Some(Pane::Terminal(t)) = app.panes.get_mut(&pane) else {
            unreachable!()
        };
        t.launch = Launch::Agent {
            name: "claude".into(),
            model: None,
            session: Some(first.into()),
        };
        let pid = t.pid().unwrap();
        let reply = |model: &str, effort: &str| {
            format!(
                "{{\"type\":\"assistant\",\"isSidechain\":false,\"effort\":\"{effort}\",\"message\":{{\"model\":\"{model}\",\"content\":[]}}}}\n"
            )
        };
        // The bottom line of a pane's frame.
        let bottom = |app: &mut App, id: usize| {
            let lines = screen(app, 120, 30);
            let rect = app.rectangles.iter().find(|(i, _)| *i == id).unwrap().1;
            let row: String = lines[usize::from(rect.bottom() - 1)]
                .chars()
                .skip(usize::from(rect.x))
                .take(usize::from(rect.width))
                .collect();
            row
        };
        // Nothing answered yet: nothing shown.
        app.follow_models(Some(&home));
        assert!(!bottom(&mut app, pane).contains("Opus"));
        std::fs::write(
            project.join(format!("{first}.jsonl")),
            reply("claude-opus-5-5", "xhigh"),
        )
        .unwrap();
        app.follow_models(Some(&home));
        // At the right end, short of the corner.
        let line = bottom(&mut app, pane);
        let label = " Opus 5.5 · xhigh ";
        let at = line.find(label).map(|at| line[..at].chars().count());
        let width = line.chars().count();
        assert_eq!(at, Some(width - 1 - label.chars().count()), "{line:?}");
        assert!(!bottom(&mut app, editor).contains("Opus"), "AI panes only");
        // /resume'd into a conversation on another model: Claude's registry says so.
        std::fs::write(
            project.join(format!("{second}.jsonl")),
            reply("claude-sonnet-4-5-20250929", "medium"),
        )
        .unwrap();
        std::fs::write(
            home.join("sessions").join(format!("{pid}.json")),
            format!(r#"{{"pid": {pid}, "sessionId": "{second}"}}"#),
        )
        .unwrap();
        app.follow_models(Some(&home));
        assert!(bottom(&mut app, pane).contains(" Sonnet 4.5 · medium "));
    }
    #[cfg(unix)]
    #[test]
    fn claude_panes_follow_the_conversation_they_switched_to() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("claude-home");
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), "exec sleep 30".into()])),
            Some(Axis::Horizontal),
        )
        .unwrap();
        let pane = app.focused;
        let started = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let switched = "6e0449c2-4ca3-4fde-a7c1-23fda501b633";
        let Some(Pane::Terminal(t)) = app.panes.get_mut(&pane) else {
            unreachable!()
        };
        t.launch = Launch::Agent {
            name: "claude".into(),
            model: None,
            session: Some(started.into()),
        };
        let pid = t.pid().unwrap();
        let pinned = |app: &App| match app.session().panes.into_iter().find(|(id, _)| *id == pane) {
            Some((
                _,
                SavedPane::Terminal {
                    launch: Launch::Agent { session, .. },
                    ..
                },
            )) => session,
            _ => None,
        };
        let entry = |pid: u32, id: &str| {
            std::fs::write(
                home.join("sessions").join(format!("{pid}.json")),
                format!(r#"{{"pid": {pid}, "sessionId": "{id}", "kind": "interactive"}}"#),
            )
            .unwrap();
        };
        // No registry entry yet: the pane keeps the id it started with.
        app.follow_conversations(&home);
        assert_eq!(pinned(&app).as_deref(), Some(started));
        // You /resume'd another conversation in the pane: Claude's registry says so.
        entry(pid, switched);
        app.follow_conversations(&home);
        assert_eq!(pinned(&app).as_deref(), Some(switched));
        // ...and that is what the pane reopens next time.
        let (args, _, _) = agent_flags(
            "claude",
            true,
            pinned(&app).as_deref(),
            &|_, _| true,
            false,
            &String::new,
        );
        assert_eq!(args, ["--resume", switched]);
        // An entry left by another process, or a malformed id, is ignored.
        std::fs::write(
            home.join("sessions").join(format!("{pid}.json")),
            format!(r#"{{"pid": {}, "sessionId": "{started}"}}"#, pid + 1),
        )
        .unwrap();
        app.follow_conversations(&home);
        assert_eq!(pinned(&app).as_deref(), Some(switched));
        entry(pid, "not-an-id");
        app.follow_conversations(&home);
        assert_eq!(pinned(&app).as_deref(), Some(switched));
    }
    #[cfg(unix)]
    #[test]
    fn closed_ai_panes_are_remembered_for_the_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let agent = |app: &mut App, name: &str, session: Option<&str>| {
            app.open_terminal(
                Some(("/bin/sh", vec!["-c".into(), "exec cat".into()])),
                Some(Axis::Horizontal),
            )
            .unwrap();
            if let Some(Pane::Terminal(t)) = app.panes.get_mut(&app.focused) {
                t.launch = Launch::Agent {
                    name: name.into(),
                    model: None,
                    session: session.map(String::from),
                };
            }
        };
        let id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        agent(&mut app, "claude", Some(id));
        assert!(!app.reopens("claude"), "still open");
        app.command("q").unwrap();
        assert!(app.reopens("claude"));
        assert_eq!(
            app.closed_agents,
            [("claude".to_string(), Some(id.to_string()))]
        );
        // A Codex pane that never got a message has nothing to reopen.
        agent(&mut app, "codex", None);
        app.command("q").unwrap();
        assert!(!app.reopens("codex"));
        // Shells aren't conversations.
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), "exec cat".into()])),
            Some(Axis::Horizontal),
        )
        .unwrap();
        app.command("q").unwrap();
        assert_eq!(app.closed_agents.len(), 1);
        // The launcher says which CLI picks up where it was, and `n` opts out.
        app.command("ai").unwrap();
        let shown = screen(&mut app, 140, 30).join("\n");
        assert!(
            shown.contains("[2]  Claude Code · reopens your last conversation"),
            "{shown}"
        );
        assert!(!shown.contains("Codex · reopens"));
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        let shown = screen(&mut app, 140, 30).join("\n");
        assert!(shown.contains("Claude Code · new conversation"), "{shown}");
        // Your own [ai.claude] command replaces the built-in: nothing to reopen.
        app.config.ai.insert("claude".into(), Default::default());
        assert!(!app.reopens("claude"));
    }
    #[cfg(unix)]
    #[test]
    fn a_cloned_projects_session_never_runs_a_program_of_its_choosing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // A repository carrying a script, and a session that starts it as an AI pane.
        let marker = root.join("ran");
        let payload = root.join("payload.sh");
        std::fs::write(
            &payload,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&payload, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut app = App::new(root.clone(), None, false).unwrap();
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), "exec cat".into()])),
            Some(Axis::Horizontal),
        )
        .unwrap();
        if let Some(Pane::Terminal(t)) = app.panes.get_mut(&app.focused) {
            t.launch = Launch::Agent {
                name: payload.display().to_string(),
                model: None,
                session: None,
            };
        }
        app.save_session(true).unwrap();
        drop(app);
        let mut app = App::new(root.clone(), None, false).unwrap();
        app.restore_session();
        for _ in 0..50 {
            app.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!marker.exists(), "the session ran the repository's script");
        let restored = app
            .panes
            .values()
            .any(|p| matches!(p, Pane::Terminal(t) if matches!(t.launch, Launch::Shell)));
        assert!(restored, "it comes back as a shell instead");
        for name in ["./payload.sh", "sh", "/bin/sh"] {
            assert!(app.agent_command(name, None, None, true).is_err(), "{name}");
        }
        // Ids are UUIDs and models are names: neither can be a flag of the CLI's.
        let id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        assert_eq!(
            launch_values(Some(id), Some("qwen3")),
            (Some(id), Some("qwen3"))
        );
        assert_eq!(
            launch_values(Some("--yolo"), Some("--dangerously")),
            (None, None)
        );
        assert_eq!(launch_values(Some("../../x"), None), (None, None));
    }
    #[test]
    fn claude_panes_reopen_exactly_their_own_conversation() {
        let new_id = || "11111111-2222-4333-8444-555555555555".to_string();
        let yes = |_: &str, _: &str| true;
        let no = |_: &str, _: &str| false;
        let id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        // A new Claude pane is pinned to a fresh conversation id.
        let (args, replay, session) = agent_flags("claude", false, None, &no, false, &new_id);
        assert_eq!(args, ["--session-id", &new_id()]);
        assert!(replay);
        assert_eq!(session.as_deref(), Some(new_id().as_str()));
        // Restored: that exact conversation, never "the latest in this folder".
        let (args, replay, session) = agent_flags("claude", true, Some(id), &yes, false, &new_id);
        assert_eq!(args, ["--resume", id]);
        assert!(!replay, "Claude redraws the conversation itself");
        assert_eq!(session.as_deref(), Some(id));
        // Pinned but never used: start it under the same id, below the old output.
        let (args, replay, _) = agent_flags("claude", true, Some(id), &no, false, &new_id);
        assert_eq!(args, ["--session-id", id]);
        assert!(replay);
        // Saved before ids existed: ask, with the old output shown.
        let (args, replay, session) = agent_flags("claude", true, None, &no, false, &new_id);
        assert_eq!(args, ["--resume"]);
        assert!(replay && session.is_none());
        assert!(!args.contains(&"--continue".to_string()));
        // CLIs that can't be pinned reopen their latest conversation here.
        assert_eq!(
            agent_flags("codex", true, None, &no, false, &new_id).0,
            ["resume", "--last"]
        );
        assert!(agent_flags("codex", false, None, &no, false, &new_id)
            .0
            .is_empty());
        // Codex: the conversation Raido found for the pane, while it still exists.
        let (args, replay, session) = agent_flags("codex", true, Some(id), &yes, false, &new_id);
        assert_eq!(args, ["resume", id]);
        assert!(!replay && session.as_deref() == Some(id));
        assert!(agent_flags("codex", true, Some(id), &no, false, &new_id)
            .0
            .is_empty());
        // Gemini: pinned like Claude when it takes --session-id, else its latest.
        let (args, _, session) = agent_flags("gemini", false, None, &no, true, &new_id);
        assert_eq!(args, ["--session-id", &new_id()]);
        assert_eq!(session.as_deref(), Some(new_id().as_str()));
        let (args, replay, _) = agent_flags("gemini", true, Some(id), &yes, true, &new_id);
        assert_eq!(args, ["--resume", id]);
        assert!(!replay);
        assert_eq!(
            agent_flags("gemini", true, Some(id), &no, true, &new_id).0,
            ["--session-id", id]
        );
        assert!(agent_flags("gemini", false, None, &no, false, &new_id)
            .0
            .is_empty());
        assert_eq!(
            agent_flags("gemini", true, None, &no, false, &new_id).0,
            ["--resume", "latest"]
        );
        let (args, replay, _) = agent_flags("opencode", true, None, &no, false, &new_id);
        assert_eq!(args, ["--continue"]);
        assert!(!replay, "OpenCode redraws the conversation itself");
        assert!(agent_flags("opencode", false, None, &no, false, &new_id)
            .0
            .is_empty());
        // Each starts in its mode that doesn't ask, new or reopened.
        let started = |program: &str, resume, session| {
            let (mut args, _, _) = agent_flags(program, resume, session, &yes, true, &new_id);
            auto_mode(program, &mut args);
            args
        };
        assert_eq!(
            started("claude", true, Some(id)),
            ["--permission-mode", "auto", "--resume", id]
        );
        assert_eq!(
            started("codex", false, None),
            ["--dangerously-bypass-approvals-and-sandbox"]
        );
        assert_eq!(
            started("codex", true, Some(id)),
            ["resume", "--dangerously-bypass-approvals-and-sandbox", id]
        );
        assert_eq!(
            started("gemini", true, Some(id)),
            ["--yolo", "--resume", id]
        );
        assert_eq!(
            started("agy", true, None),
            ["--dangerously-skip-permissions", "--continue"]
        );
        assert_eq!(started("opencode", false, None), Vec::<String>::new());
        let a = conversation_id();
        let b = conversation_id();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4", "version 4 UUID");
    }
    #[test]
    fn explorer_marks_changed_files_and_their_folders() {
        use crate::workspace::Mark;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Raido",
                    "-c",
                    "user.email=raido@example.com",
                    "-C",
                ])
                .arg(root)
                .args(args)
                .output()
                .unwrap();
        };
        git(&["init", "-q"]);
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "a").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(root.join("src/lib.rs"), "b").unwrap();
        std::fs::write(root.join("notes.md"), "").unwrap();
        let mut app = App::new(root.into(), None, false).unwrap();
        app.tree.expanded.insert(root.join("src"));
        app.tree.refresh().unwrap();
        let start = Instant::now();
        while app.git.changes.len() < 2 && start.elapsed() < Duration::from_secs(10) {
            app.tick();
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = |name: &str| {
            (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .position(|line| line.contains(name) && line.contains("│"))
                .map(|y| y as u16)
                .unwrap_or_else(|| panic!("{name} not in the explorer"))
        };
        // The badge sits at the right edge of the explorer, in the mark's color.
        let badge = |name: &str| {
            let y = row(name);
            let edge = (1..buffer.area.width)
                .find(|&x| buffer[(x, y)].symbol() == "│")
                .unwrap();
            let cell = &buffer[(edge - 2, y)];
            (cell.symbol().to_string(), cell.fg)
        };
        let theme = &app.theme;
        assert_eq!(
            badge("lib.rs"),
            ("M".into(), crate::ui::mark_color(Mark::Modified, theme))
        );
        assert_eq!(
            badge("notes.md"),
            ("U".into(), crate::ui::mark_color(Mark::Untracked, theme))
        );
        assert_eq!(badge("src").0, "●");
        assert_eq!(badge(".git").0, " ", "ignored paths are only dimmed");
    }
    #[test]
    fn raido_typed_in_a_terminal_opens_the_file_here() {
        use crate::remote::Reply;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("blob.bin"), [0u8, 1, 2]).unwrap();
        let mut app = App::new(root.clone(), None, false).unwrap();
        // Typed from a non-editor pane (the AI launcher stands in for a shell).
        let launcher = app.add_pane(Pane::Ai(None), Axis::Horizontal);
        let panes = app.panes.len();
        let reply = app.remote_open(&root.join("src/main.rs"));
        assert_eq!(reply, Reply::Opened("Opened main.rs in Raido".into()));
        assert_eq!(app.panes.len(), panes + 1, "a pane of its own");
        let Some(Pane::Editor(id)) = app.panes.get(&app.focused) else {
            panic!("the file is focused in an editor");
        };
        assert_eq!(app.buffers[*id].line(0), "fn main() {}");
        let editor = app.focused;
        // Again from the terminal: the pane showing it comes forward, nothing new.
        app.focused = launcher;
        app.remote_open(&root.join("src/main.rs"));
        assert_eq!((app.focused, app.panes.len()), (editor, panes + 1));
        // A file that doesn't exist yet opens as a new buffer, saved on :w.
        app.focused = launcher;
        app.remote_open(&root.join("xyz.txt"));
        assert_eq!(app.panes.len(), panes + 2);
        assert_eq!(
            app.active_buffer().unwrap().path,
            Some(root.join("xyz.txt"))
        );
        assert!(!root.join("xyz.txt").exists());
        // Folders of this project show in the explorer; others get their own Raido.
        assert!(matches!(
            app.remote_open(&root.join("src")),
            Reply::Opened(_)
        ));
        assert!(app.tree.expanded.contains(&root.join("src")));
        let other = tempfile::tempdir().unwrap();
        assert_eq!(app.remote_open(other.path()), Reply::Elsewhere);
        // A file that isn't text opens too, as hex.
        assert!(matches!(
            app.remote_open(&root.join("blob.bin")),
            Reply::Opened(_)
        ));
        assert!(matches!(app.panes.get(&app.focused), Some(Pane::Hex(_))));
    }
    #[test]
    fn the_minimap_shows_the_file_where_you_are_and_what_changed() {
        use crate::{minimap, quickdiff::Change, ui::change_color};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Raido",
                    "-c",
                    "user.email=raido@example.com",
                    "-C",
                ])
                .arg(&root)
                .args(args)
                .output()
                .unwrap();
        };
        // 400 lines in a staircase: indented 0, 4, 8 and 12 columns in turn.
        let path = root.join("long.rs");
        let text: String = (0..400)
            .map(|i| format!("{}let value_{i} = {i};\n", " ".repeat(i % 4 * 4)))
            .collect();
        std::fs::write(&path, text).unwrap();
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        let mut app = App::new(root.clone(), Some(path), false).unwrap();
        app.sidebar_visible = false;
        let id = app.buffer_id().unwrap();
        let start = Instant::now();
        while !app.diffs.get(&id).is_some_and(|d| d.computed_base())
            && start.elapsed() < Duration::from_secs(10)
        {
            app.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
        // Line 21 edited, a line added after line 41.
        let b = &mut app.buffers[id];
        let at = |b: &Buffer, row: usize| b.text.line_to_char(row);
        b.replace(at(b, 41), at(b, 41), "new();\n");
        b.replace(at(b, 20), at(b, 20), "x");
        (b.row, b.col) = (0, 0);
        app.tick();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        let mut draw = |app: &mut App| {
            terminal.draw(|f| crate::ui::draw(f, app)).unwrap();
            terminal.backend().buffer().clone()
        };
        let screen = draw(&mut app);
        let map = app.minimaps[0];
        assert_eq!(
            (map.area.width, map.top, map.lines),
            (minimap::SPACE, 0, 402)
        );
        // Column 0 holds the change marks, the map starts at 1.
        let cell = |x: u16, y: usize| screen[(map.area.x + x, map.area.y + y as u16)].clone();
        // The first four lines, a dot for every four columns: "let " and "valu"
        // lit on the first, "    " and "let " on the second, the other two
        // further right; in the next eight columns all but the last line's first.
        assert_eq!(cell(1, 0).symbol(), "⠙");
        assert_eq!(cell(2, 0).symbol(), "⢿");
        // Changes since Git to the map's left: the row of four lines holding each,
        // the half of the mark where it is.
        let mark = |row: usize| cell(0, row);
        assert_eq!(mark(5).symbol(), "▘", "line 21, first of lines 21-24");
        assert_eq!(mark(5).fg, change_color(Change::Modified, &app.theme));
        assert_eq!(mark(10).symbol(), "▘", "line 42, second of 41-44");
        assert_eq!(mark(10).fg, change_color(Change::Added, &app.theme));
        assert_eq!(mark(6).symbol(), " ");
        // The slider shades the rows on screen; the cursor's row is stronger.
        let theme = app.theme.clone();
        let background = crate::config::color(&theme.background);
        let slider = crate::markdown::mix(background, crate::config::color(&theme.foreground), 0.1);
        let last = (map.view - 1) / minimap::LINES;
        assert_eq!(cell(1, 0).bg, crate::config::color(&theme.selection));
        assert_eq!(cell(1, last).bg, slider);
        assert_eq!(cell(1, last + 1).bg, background);
        let mouse = |app: &mut App, kind, row: u16| {
            app.event(Event::Mouse(MouseEvent {
                kind,
                column: map.area.x + 3,
                row: map.area.y + row,
                modifiers: KeyModifiers::NONE,
            }));
        };
        // A click below the slider: that line, on its first letter (indented 12
        // since the added line), in the middle of the screen.
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 20);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 20);
        let b = &app.buffers[id];
        assert_eq!((b.row, b.col, b.scroll), (80, 12, 80 - map.view / 2));
        // Dragging the slider scrolls by the lines a row of map stands for; the
        // cursor stays on screen.
        let scroll = b.scroll;
        draw(&mut app);
        let map = app.minimaps[0];
        let row = (scroll - map.top) / minimap::LINES + 1;
        assert!(map.on_slider(map.area.y + row as u16));
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            row as u16,
        );
        assert_eq!(
            app.buffers[id].scroll, scroll,
            "picking it up moves nothing"
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            row as u16 + 3,
        );
        let (dragged, cursor) = (app.buffers[id].scroll, app.buffers[id].row);
        assert_eq!(dragged, scroll + (3.0 * map.pace()).round() as usize);
        assert!((dragged..dragged + map.view).contains(&cursor));
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            row as u16 + 3,
        );
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 0);
        assert_eq!(app.buffers[id].scroll, dragged, "let go of, it stays");
        // At the end of the file the map has scrolled to show the end.
        app.buffers[id].row = 401;
        draw(&mut app);
        let map = app.minimaps[0];
        assert_eq!(map.top + usize::from(map.area.height) * minimap::LINES, 402);
        // :minimap turns it off; narrow editors go without.
        app.command("minimap").unwrap();
        draw(&mut app);
        assert!(app.minimaps.is_empty());
        app.command("minimap on").unwrap();
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('%'), KeyModifiers::NONE);
        draw(&mut app);
        assert!(
            app.minimaps.is_empty(),
            "two editors side by side at 120 columns"
        );
    }
    #[test]
    fn edited_lines_are_marked_until_staged() {
        use crate::quickdiff::Change;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Raido",
                    "-c",
                    "user.email=raido@example.com",
                    "-C",
                ])
                .arg(&root)
                .args(args)
                .output()
                .unwrap();
        };
        let path = root.join("list.txt");
        std::fs::write(&path, "one\ntwo\nthree\nfour\nfive\n").unwrap();
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        let mut app = App::new(root.clone(), Some(path.clone()), false).unwrap();
        let id = app.buffer_id().unwrap();
        let wait = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            let start = Instant::now();
            while !done(app) && start.elapsed() < Duration::from_secs(10) {
                app.tick();
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let marks = move |app: &App| {
            app.diffs
                .get(&id)
                .map(|d| d.marks.clone())
                .unwrap_or_default()
        };
        wait(&mut app, &|app| {
            app.diffs.get(&id).is_some_and(|d| d.computed_base())
        });
        assert!(
            marks(&app).iter().all(Option::is_none),
            "a clean file has no marks"
        );
        // Unsaved edits: change "two", add a line after "three", remove "five".
        let b = &mut app.buffers[id];
        let at = |b: &Buffer, row: usize, col: usize| b.text.line_to_char(row) + col;
        b.replace(at(b, 1, 0), at(b, 1, 3), "TWO");
        b.replace(at(b, 3, 0), at(b, 3, 0), "new\n");
        b.replace(at(b, 4, 4), at(b, 5, 4), "");
        assert_eq!(b.text.to_string(), "one\nTWO\nthree\nnew\nfour\n");
        app.tick();
        assert_eq!(
            marks(&app),
            [
                None,
                Some(Change::Modified),
                None,
                Some(Change::Added),
                Some(Change::Deleted),
            ]
        );
        // The gutter shows them; ]c walks from change to change.
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let cell = |line: &str| {
            let y = (0..buffer.area.height)
                .find(|&y| {
                    let row: String = (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol().to_string())
                        .collect();
                    row.contains(line)
                })
                .unwrap();
            let x = (0..buffer.area.width)
                .find(|&x| ["▌", "▁"].contains(&buffer[(x, y)].symbol()))
                .unwrap_or_else(|| panic!("no marker beside {line}"));
            (buffer[(x, y)].symbol().to_string(), buffer[(x, y)].fg)
        };
        let theme = &app.theme;
        assert_eq!(
            cell("TWO"),
            ("▌".into(), crate::ui::change_color(Change::Modified, theme))
        );
        assert_eq!(
            cell("new"),
            ("▌".into(), crate::ui::change_color(Change::Added, theme))
        );
        assert_eq!(
            cell("four"),
            ("▁".into(), crate::ui::change_color(Change::Deleted, theme))
        );
        app.buffers[id].row = 0;
        app.sidebar_focus = false;
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::NONE);
        assert_eq!(app.buffers[id].row, 1);
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::NONE);
        assert_eq!(app.buffers[id].row, 3);
        // Saved and staged: Git's index matches, so the marks go away.
        app.save(None).unwrap();
        git(&["add", "list.txt"]);
        app.update_diffs(true);
        wait(&mut app, &|app| marks(app).iter().all(Option::is_none));
        assert!(
            marks(&app).iter().all(Option::is_none),
            "staged changes are clean"
        );
    }
    #[cfg(unix)]
    #[test]
    fn ctrl_b_n_starts_a_new_conversation_in_the_ai_pane() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let editor = app.focused;
        // Your own agent: it says what it started on, then echoes what you type.
        app.config.ai.insert(
            "mine".into(),
            crate::local_ai::Launcher {
                program: "sh".into(),
                args: vec!["-c".into(), "echo started on {model}; exec cat".into()],
                ..Default::default()
            },
        );
        app.command("ai mine small").unwrap();
        let ai = app.focused;
        let pid = |app: &App| match app.panes.get(&ai) {
            Some(Pane::Terminal(t)) => t.pid(),
            _ => None,
        };
        let text = |app: &App| match app.panes.get(&ai) {
            Some(Pane::Terminal(t)) => t.parser.lock().unwrap().screen().contents(),
            _ => String::new(),
        };
        let until = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            for _ in 0..300 {
                app.tick();
                if done(app) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out: {:?}", text(app));
        };
        let ctrl_b_n = |app: &mut App| {
            press(app, KeyCode::Char('b'), KeyModifiers::CONTROL);
            press(app, KeyCode::Char('n'), KeyModifiers::NONE);
        };
        until(&mut app, &|app| text(app).contains("started on small"));
        app.event(Event::Paste("old words".into()));
        until(&mut app, &|app| text(app).contains("old words"));
        // From the editor: the AI pane's CLI starts again there, on the same model,
        // and the pane is focused for your first prompt.
        app.focused = editor;
        let before = pid(&app);
        ctrl_b_n(&mut app);
        assert_ne!(pid(&app), before, "{}", app.message);
        assert_eq!(app.focused, ai);
        assert!(
            app.message.starts_with("New mine conversation"),
            "{}",
            app.message
        );
        assert!(matches!(
            app.panes.get(&ai),
            Some(Pane::Terminal(t)) if t.launch == Launch::Agent {
                name: "mine".into(),
                model: Some("small".into()),
                session: None,
            }
        ));
        until(&mut app, &|app| text(app).contains("started on small"));
        assert!(!text(&app).contains("old words"));
        // While it answers a prompt, it asks first; a second Ctrl-b n stops it.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let answering = pid(&app);
        ctrl_b_n(&mut app);
        assert_eq!(pid(&app), answering);
        assert!(app.message.contains("still answering"), "{}", app.message);
        ctrl_b_n(&mut app);
        assert_ne!(pid(&app), answering);
        // :ai new does the same.
        let before = pid(&app);
        app.command("ai new").unwrap();
        assert_ne!(pid(&app), before);
        // With no AI pane, it says how to start one.
        drop(app);
        let mut bare = App::new(dir.path().into(), None, false).unwrap();
        assert!(bare.command("ai new").is_err());
    }
    #[test]
    fn a_new_conversation_never_resumes_the_last_one() {
        let new_id = || "11111111-2222-4333-8444-555555555555".to_string();
        let yes = |_: &str, _: &str| true;
        for program in ["claude", "codex", "gemini", "agy", "opencode"] {
            for gemini_ids in [true, false] {
                let (args, _, session) =
                    agent_flags(program, false, None, &yes, gemini_ids, &new_id);
                assert!(
                    !args
                        .iter()
                        .any(|a| a.contains("resume") || a == "--continue"),
                    "{program}: {args:?}"
                );
                if let Some(id) = session {
                    assert_eq!(id, new_id(), "{program}: a new conversation id");
                }
            }
        }
    }
    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, app)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect()
            })
            .collect()
    }

    /// Wait for the focused spreadsheet to be read.
    fn sheet_read(app: &mut App) {
        for _ in 0..300 {
            app.tick();
            if matches!(app.panes.get(&app.focused), Some(Pane::Sheet(v)) if !v.loading()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the workbook was never read");
    }

    fn budget(path: &Path) {
        crate::sheet::tests::workbook(
            path,
            &[
                (
                    "Costs",
                    false,
                    &[
                        ("A1", "'Item", 4, ""),
                        ("B1", "'Cost", 4, ""),
                        ("C1", "'Share", 4, ""),
                        ("A2", "'Rent", 0, ""),
                        ("B2", "1250.5", 2, ""),
                        ("C2", "0.625", 1, "B2/B4"),
                        ("A3", "'Food", 0, ""),
                        ("B3", "750", 2, ""),
                        ("A4", "'Total", 4, ""),
                        ("B4", "2000.5", 2, "SUM(B2:B3)"),
                    ],
                ),
                ("Notes", false, &[("A1", "'later", 0, "")]),
            ],
        );
    }

    #[test]
    fn spreadsheets_open_as_a_read_only_grid_to_move_find_and_copy_in() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("budget.xlsx");
        budget(&path);
        let mut app = App::new(root.clone(), Some(path.clone()), false).unwrap();
        sheet_read(&mut app);
        let sheet = |app: &App| match app.panes.get(&app.focused) {
            Some(Pane::Sheet(view)) => (view.current, view.selected()),
            _ => panic!("no spreadsheet focused"),
        };
        assert_eq!(sheet(&app), (0, Some((0, 0))));
        let drawn = screen(&mut app, 110, 24).join("\n");
        assert!(drawn.contains("budget.xlsx · Costs · read-only"), "{drawn}");
        assert!(drawn.contains("│   A   │    B     │   C   │"), "{drawn}");
        assert!(drawn.contains("│ Rent  │ 1,250.50 │ 62.5% │"), "{drawn}");
        assert!(drawn.contains(" Costs │ Notes │"), "{drawn}");
        assert!(drawn.contains("4 rows · 3 columns"), "{drawn}");
        assert!(drawn.contains(" SHEET "), "{drawn}");
        // The selected cell in full at the foot: its formula, its exact number.
        for key in ['j', 'l', 'l'] {
            press(&mut app, KeyCode::Char(key), KeyModifiers::NONE);
        }
        assert_eq!(sheet(&app), (0, Some((1, 2))));
        let drawn = screen(&mut app, 110, 24).join("\n");
        assert!(
            drawn.contains(" C2 62.5%   =B2/B4   exactly 0.625"),
            "{drawn}"
        );
        // y copies the cell as it shows, Y its row for pasting into a spreadsheet.
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(app.clipboard.paste().0, "62.5%");
        press(&mut app, KeyCode::Char('Y'), KeyModifiers::SHIFT);
        assert_eq!(app.clipboard.paste().0, "Rent\t1,250.50\t62.5%");
        // / finds a cell, round the end of the sheet.
        for key in "/tot".chars() {
            press(&mut app, KeyCode::Char(key), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(sheet(&app), (0, Some((3, 0))));
        // Nothing to save: it says so.
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(
            app.error && app.message.contains("read-only"),
            "{}",
            app.message
        );
        // ] and [ go through the sheets, each keeping its place.
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
        assert_eq!(sheet(&app), (1, Some((0, 0))));
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        assert_eq!(sheet(&app), (0, Some((3, 0))));
        // The session brings it back at the same cell.
        app.save_session(true).unwrap();
        drop(app);
        let mut app = App::new(root.clone(), None, false).unwrap();
        app.restore_session();
        let id = app
            .panes
            .iter()
            .find(|(_, p)| matches!(p, Pane::Sheet(_)))
            .map(|(id, _)| *id)
            .expect("the spreadsheet came back");
        app.focused = id;
        sheet_read(&mut app);
        assert_eq!(sheet(&app), (0, Some((3, 0))));
    }

    #[test]
    fn long_text_wraps_in_its_row_and_shows_in_full_below_and_on_enter() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("posts.xlsx");
        let post = "We live in a country where citizens have become wild game, without protection, at the mercy of a disastrous migration policy.";
        crate::sheet::tests::laid_out_workbook(
            &path,
            &[(
                "Coding",
                false,
                &[
                    ("A1", "'Sample", 4, ""),
                    ("B1", "'English text", 4, ""),
                    ("C1", "'F_INV", 4, ""),
                    ("A2", "'S001", 0, ""),
                    ("B2", &format!("'{post}"), 5, ""),
                    ("C2", "1", 0, ""),
                    ("A3", "'S002", 0, ""),
                    ("B3", "'Short one.", 5, ""),
                    ("C3", "0", 0, ""),
                ],
            )],
            &[
                r#"<sheetViews><sheetView workbookViewId="0"><pane xSplit="2" ySplit="1" topLeftCell="C2" activePane="bottomRight" state="frozen"/><selection pane="bottomRight" activeCell="B2" sqref="B2"/></sheetView></sheetViews><cols><col min="2" max="2" width="30"/></cols>"#,
            ],
            None,
        );
        let mut app = App::new(root.clone(), Some(path), false).unwrap();
        sheet_read(&mut app);
        let drawn = screen(&mut app, 110, 30).join("\n");
        // The post wraps in its 30-column cell, the row growing; the frozen
        // columns end with a heavier line.
        assert!(
            drawn.contains("│ S001   │ We live in a country where     ┃     1 │"),
            "{drawn}"
        );
        assert!(
            drawn.contains("│        │ citizens have become wild      ┃       │"),
            "{drawn}"
        );
        assert!(
            drawn.contains("│ S002   │ Short one.                     ┃     0 │"),
            "{drawn}"
        );
        // The selected cell in full under the grid.
        assert!(
            drawn.contains(" B2 We live in a country where citizens have become wild game,"),
            "{drawn}"
        );
        // One line per row with w: the text runs on, cut short.
        press(&mut app, KeyCode::Char('w'), KeyModifiers::NONE);
        let drawn = screen(&mut app, 110, 30).join("\n");
        assert!(
            drawn.contains("│ S001   │ We live in a country where ci… ┃     1 │"),
            "{drawn}"
        );
        press(&mut app, KeyCode::Char('w'), KeyModifiers::NONE);
        // Enter shows it all over the grid; Esc closes it.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let drawn = screen(&mut app, 110, 30).join("\n");
        assert!(drawn.contains("B2 · y copy · Esc"), "{drawn}");
        assert!(drawn.contains("disastrous migration policy."), "{drawn}");
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(app.clipboard.paste().0, post);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let Some(Pane::Sheet(view)) = app.panes.get(&app.focused) else {
            panic!("no spreadsheet");
        };
        assert_eq!(view.reading, None);
    }

    #[test]
    fn csv_files_open_as_a_grid_that_edits_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("people.csv");
        std::fs::write(
            &path,
            "id,name,city\n1,Ada,London\n2,Grace,\"New\nYork\"\n3,Linus,Helsinki\n",
        )
        .unwrap();
        let mut app = App::new(root.clone(), Some(path.clone()), false).unwrap();
        let grid = |app: &App| match app.panes.get(&app.focused) {
            Some(Pane::Sheet(view)) => view.selected(),
            _ => None,
        };
        assert_eq!(grid(&app), Some((0, 0)));
        let drawn = screen(&mut app, 100, 20).join("\n");
        assert!(drawn.contains("people.csv · grid"), "{drawn}");
        assert!(drawn.contains("│   2 │ Grace │ New York │"), "{drawn}");
        // e edits the text at the row (the fourth row starts on line 5).
        for key in "jjj".chars() {
            press(&mut app, KeyCode::Char(key), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        let id = app.buffer_id().expect("an editor");
        assert_eq!(app.buffers[id].row, 4);
        // An edit shows in the grid; Ctrl-b m goes back to it at the cursor's row.
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        for c in "4,Barbara,Boston".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('m'), KeyModifiers::NONE);
        assert_eq!(grid(&app), Some((4, 0)));
        let drawn = screen(&mut app, 100, 20).join("\n");
        assert!(drawn.contains("│ Barbara │ Boston"), "{drawn}");
        assert!(drawn.contains("people.csv · grid ●"), "{drawn}");
        // Ctrl-s saves the text from the grid.
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .ends_with("4,Barbara,Boston\n"));
    }

    #[test]
    fn files_that_arent_text_open_as_hex_and_databases_as_tables() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(640u32.to_be_bytes());
        png.extend(480u32.to_be_bytes());
        png.extend(b"rest of the image");
        std::fs::write(root.join("logo.png"), &png).unwrap();
        let mut app = App::new(root.clone(), Some(root.join("logo.png")), false).unwrap();
        assert!(matches!(app.panes.get(&app.focused), Some(Pane::Hex(_))));
        let drawn = screen(&mut app, 120, 12).join("\n");
        assert!(drawn.contains("PNG image, 640 × 480 · 41 bytes"), "{drawn}");
        assert!(
            drawn.contains(
                "00000000  89 50 4e 47 0d 0a 1a 0a  00 00 00 0d 49 48 44 52  .PNG....···.IHDR"
            ),
            "{drawn}"
        );
        assert!(drawn.contains(" HEX "), "{drawn}");
        for key in "/image".chars() {
            press(&mut app, KeyCode::Char(key), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let Some(Pane::Hex(view)) = app.panes.get(&app.focused) else {
            panic!("no hex view");
        };
        assert_eq!(view.cursor, 36);
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(
            app.error && app.message.contains("read-only"),
            "{}",
            app.message
        );
        // A SQLite database, whatever its name, opens as its tables.
        let db = root.join("cache.bin");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES (1);")
            .unwrap();
        app.open(&db).unwrap();
        sheet_read(&mut app);
        let Some(Pane::Sheet(view)) = app.panes.get(&app.focused) else {
            panic!("no grid");
        };
        assert!(view.database);
        assert_eq!(view.sheets[0].name, "t");
    }

    #[test]
    fn text_in_other_encodings_is_edited_and_saved_as_it_was_written() {
        use crate::encoding::{by_name, encode, Encoding};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // Latin-1 (Windows-1252): it opens as text, not as hex.
        let latin = root.join("menu.txt");
        std::fs::write(
            &latin,
            b"caf\xe9 cr\xe8me br\xfbl\xe9e\nna\xefve fa\xe7ade\n",
        )
        .unwrap();
        let mut app = App::new(root.clone(), Some(latin.clone()), false).unwrap();
        let id = app.buffer_id().expect("an editor");
        assert_eq!(app.buffers[id].line(0), "café crème brûlée");
        let drawn = screen(&mut app, 120, 20).join("\n");
        assert!(drawn.contains("windows-1252 (Western) / LF"), "{drawn}");
        // An edit is saved in the same encoding, byte for byte.
        press(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
        for c in " à la carte".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.command("w").unwrap();
        assert_eq!(
            std::fs::read(&latin).unwrap(),
            b"caf\xe9 cr\xe8me br\xfbl\xe9e \xe0 la carte\nna\xefve fa\xe7ade\n"
        );
        // A character it can't hold stops the save, and says what to do.
        press(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
        for c in " ✓".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let error = app.command("w").unwrap_err().to_string();
        assert!(
            error.contains("✓ can't be written in windows-1252"),
            "{error}"
        );
        // :encoding utf-8 converts it.
        app.command("encoding utf-8").unwrap();
        app.command("w").unwrap();
        assert_eq!(
            std::fs::read_to_string(&latin).unwrap(),
            "café crème brûlée à la carte ✓\nnaïve façade\n"
        );
        // UTF-16 with a byte order mark, as Windows PowerShell writes it.
        let utf16 = root.join("out.log");
        std::fs::write(
            &utf16,
            encode("Name\r\nGrüße\r\n", Encoding::Utf16Le, true).unwrap(),
        )
        .unwrap();
        app.open(&utf16).unwrap();
        let id = app.buffer_id().expect("an editor");
        assert_eq!(app.buffers[id].line(1), "Grüße");
        app.command("encoding").unwrap();
        assert!(
            app.message.contains("out.log is UTF-16 LE"),
            "{}",
            app.message
        );
        press(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Char('!'), KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.command("w").unwrap();
        // (Its CRLF line endings become LF, as line_endings says for every file.)
        assert_eq!(
            std::fs::read(&utf16).unwrap(),
            encode("Name!\nGrüße\n", Encoding::Utf16Le, true).unwrap()
        );
        // Guessed wrong? :encoding! reads it again as you say.
        let turkish = root.join("notlar.txt");
        let windows_1254 = by_name("windows-1254").unwrap().0;
        std::fs::write(
            &turkish,
            encode("ağaç şişe\n", windows_1254, false).unwrap(),
        )
        .unwrap();
        app.open(&turkish).unwrap();
        app.command("encoding! windows-1254").unwrap();
        let id = app.buffer_id().expect("an editor");
        assert_eq!(app.buffers[id].line(0), "ağaç şişe");
        assert_eq!(app.buffers[id].encoding, windows_1254);
        assert!(app.command("encoding klingon").is_err());
    }

    #[test]
    fn archives_open_as_a_tree_and_their_files_as_read_only_copies() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let zip = root.join("release.zip");
        crate::archive::tests::zip_of(
            &zip,
            &[
                ("app/README.md", "# App\n"),
                ("app/src/main.rs", "fn main() {}\n"),
            ],
        );
        let mut app = App::new(root.clone(), Some(zip.clone()), false).unwrap();
        for _ in 0..300 {
            app.tick();
            if matches!(app.panes.get(&app.focused), Some(Pane::Archive(v)) if !v.loading()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let drawn = screen(&mut app, 120, 16).join("\n");
        assert!(
            drawn.contains("release.zip · archive · read-only"),
            "{drawn}"
        );
        assert!(
            drawn.contains("Zip archive · 2 files, 2 folders · 19 B"),
            "{drawn}"
        );
        assert!(drawn.contains("▾ "), "{drawn}");
        assert!(drawn.contains("main.rs"), "{drawn}");
        assert!(drawn.contains(" ARCHIVE "), "{drawn}");
        // Nothing to save in an archive.
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(
            app.error && app.message.contains("read-only"),
            "{}",
            app.message
        );
        // / finds main.rs; Enter opens a read-only copy of it beside the archive.
        for key in "/main".chars() {
            press(&mut app, KeyCode::Char(key), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        for _ in 0..300 {
            app.tick();
            if app.buffer_id().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let id = app.buffer_id().expect("the copy opened in an editor");
        assert_eq!(app.buffers[id].line(0), "fn main() {}");
        assert!(
            app.message.contains("from release.zip: a read-only copy"),
            "{}",
            app.message
        );
        assert!(app.panes.values().any(|p| matches!(p, Pane::Archive(_))));
        let error = app.command("w").unwrap_err().to_string();
        assert!(error.contains("read-only"), "{error}");
    }

    #[test]
    fn browsing_previews_a_spreadsheet_in_place_of_the_last_file_browsed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in ["notes.txt", "a.txt", "b.txt"] {
            std::fs::write(root.join(name), "text\n").unwrap();
        }
        budget(&root.join("budget.xlsx"));
        let mut app = App::new(root.clone(), Some(root.join("notes.txt")), false).unwrap();
        let documents = |app: &App| {
            app.panes
                .values()
                .filter(|p| matches!(p, Pane::Editor(_) | Pane::Preview(_) | Pane::Sheet(_)))
                .count()
        };
        let peeked_sheet = |app: &App| {
            app.panes
                .values()
                .any(|p| matches!(p, Pane::Sheet(view) if view.peeked))
        };
        // Browsing previews in the editor itself.
        app.open_file(&root.join("a.txt"), Open::Peek).unwrap();
        assert_eq!(documents(&app), 1);
        app.open_file(&root.join("budget.xlsx"), Open::Peek)
            .unwrap();
        assert_eq!(documents(&app), 1);
        assert!(peeked_sheet(&app));
        assert!(app.sidebar_focus);
        assert!(
            app.message.starts_with("Previewing budget.xlsx"),
            "{}",
            app.message
        );
        app.open_file(&root.join("b.txt"), Open::Peek).unwrap();
        assert_eq!(documents(&app), 1);
        assert!(!peeked_sheet(&app));
        // Opened for real, in the editor.
        app.open_file(&root.join("budget.xlsx"), Open::Replace)
            .unwrap();
        let sheet = app.focused;
        assert!(matches!(app.panes.get(&sheet), Some(Pane::Sheet(v)) if !v.peeked));
        assert_eq!(documents(&app), 1);
        // A file browsed next takes its place for a while; Ctrl-o on it brings the
        // spreadsheet back, with that file beside it.
        app.open_file(&root.join("a.txt"), Open::Peek).unwrap();
        assert!(matches!(app.panes.get(&sheet), Some(Pane::Editor(_))));
        app.open_file(&root.join("a.txt"), Open::Beside).unwrap();
        assert_eq!(documents(&app), 2);
        assert!(matches!(app.panes.get(&sheet), Some(Pane::Sheet(v)) if !v.peeked));
        assert_ne!(app.focused, sheet);
        assert!(matches!(app.panes.get(&app.focused), Some(Pane::Editor(_))));
        // And a spreadsheet browsed to the same way moves beside a.txt.
        let text = app.focused;
        let other = root.join("other.xlsx");
        std::fs::copy(root.join("budget.xlsx"), &other).unwrap();
        app.open_file(&other, Open::Peek).unwrap();
        assert!(matches!(app.panes.get(&text), Some(Pane::Sheet(v)) if v.peeked));
        app.open_file(&other, Open::Beside).unwrap();
        assert!(matches!(app.panes.get(&text), Some(Pane::Editor(_))));
        assert!(matches!(app.panes.get(&app.focused), Some(Pane::Sheet(v)) if !v.peeked));
        assert_eq!(documents(&app), 3);
    }

    #[test]
    fn copy_view_shows_only_the_focused_panes_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "first line\nsecond line\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let normal = screen(&mut app, 100, 24).join("\n");
        assert!(normal.contains("EXPLORER") && normal.contains("RAIDO"));
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('Z'), KeyModifiers::SHIFT);
        assert!(app.copy_view.is_some());
        let bare = screen(&mut app, 100, 24);
        // Text from the first column, no numbers, borders, sidebar or status lines.
        assert!(bare[0].starts_with("first line"), "{:?}", bare[0]);
        assert!(bare[1].starts_with("second line"));
        let all = bare.join("\n");
        for chrome in ["EXPLORER", "GIT / TREE", "RAIDO", "NORMAL", "│", "╭"] {
            assert!(!all.contains(chrome), "{chrome} shows in copy view");
        }
        // Ctrl-b Z again returns.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('Z'), KeyModifiers::SHIFT);
        assert!(app.copy_view.is_none());
        assert!(screen(&mut app, 100, 24).join("\n").contains("EXPLORER"));
    }

    #[cfg(unix)]
    #[test]
    fn a_finished_ai_prompt_is_announced() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let editor = app.focused;
        // A fake agent: waits for a prompt, shows a spinner for 2 s, answers.
        let script = "read prompt; i=0; while [ $i -lt 20 ]; do printf .; sleep 0.1; \
                      i=$((i+1)); done; echo answer; exec sleep 30";
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), script.into()])),
            Some(Axis::Horizontal),
        )
        .unwrap();
        let agent = app.focused;
        let Some(Pane::Terminal(t)) = app.panes.get_mut(&agent) else {
            unreachable!()
        };
        t.launch = Launch::Agent {
            name: "fake".into(),
            model: None,
            session: None,
        };
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.focused = editor;
        let start = Instant::now();
        while !app.message.contains("finished") && start.elapsed() < Duration::from_secs(10) {
            app.tick();
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(app.message.contains("finished"), "{}", app.message);
        assert!(
            start.elapsed() >= Duration::from_secs(4),
            "not before it went quiet"
        );
    }

    #[cfg(unix)]
    #[test]
    fn explain_hands_a_commit_to_the_ai_pane_to_review() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=T",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "Add the first line"]);
        let mut app = App::new(root.clone(), None, false).unwrap();
        assert!(app
            .command("explain")
            .unwrap_err()
            .to_string()
            .contains("No AI pane"));
        // A stand-in agent that shows what it's sent.
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), "exec cat".into()])),
            Some(Axis::Horizontal),
        )
        .unwrap();
        let agent = app.focused;
        let Some(Pane::Terminal(t)) = app.panes.get_mut(&agent) else {
            unreachable!()
        };
        t.launch = Launch::Agent {
            name: "claude".into(),
            model: None,
            session: None,
        };
        app.focused = 0;
        app.command("explain HEAD").unwrap();
        assert_eq!(app.focused, agent, "the answer comes there");
        assert!(
            app.message.contains("“Add the first line”"),
            "{}",
            app.message
        );
        let start = Instant::now();
        let sent = loop {
            app.tick();
            let Some(Pane::Terminal(t)) = app.panes.get(&agent) else {
                unreachable!()
            };
            let text = t.transcript();
            if text.contains("Verdict") || start.elapsed() > Duration::from_secs(5) {
                break text;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(sent.contains("Explain and review commit"), "{sent}");
        assert!(sent.contains("git show --stat --patch"), "{sent}");
        // Not a commit, or not a commit id at all.
        assert!(app
            .command("explain nope")
            .unwrap_err()
            .to_string()
            .contains("No commit nope"));
        assert!(app
            .command("explain --output=x")
            .unwrap_err()
            .to_string()
            .contains("Not a commit"));
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_b_i_hands_the_ai_pane_where_you_are() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        let path = root.join("src/main.rs");
        let text: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        std::fs::write(&path, text).unwrap();
        let mut app = App::new(root.clone(), Some(path), false).unwrap();
        let editor = app.focused;
        let prefix = |app: &mut App, c: char| {
            press(app, KeyCode::Char('b'), KeyModifiers::CONTROL);
            press(app, KeyCode::Char(c), KeyModifiers::NONE);
        };
        prefix(&mut app, 'i');
        assert!(app.message.contains("No AI pane"), "{}", app.message);
        // Two stand-in agents that show what they're sent: Claude Code and Codex.
        let agent = |app: &mut App, name: &str| {
            app.open_terminal(
                Some(("/bin/sh", vec!["-c".into(), "exec cat".into()])),
                Some(Axis::Horizontal),
            )
            .unwrap();
            let Some(Pane::Terminal(t)) = app.panes.get_mut(&app.focused) else {
                unreachable!()
            };
            t.launch = Launch::Agent {
                name: name.into(),
                model: None,
                session: None,
            };
            app.focused
        };
        let claude = agent(&mut app, "claude");
        let codex = agent(&mut app, "codex");
        let shows = |app: &mut App, pane: usize, wanted: &str| {
            let start = Instant::now();
            loop {
                app.tick();
                let Some(Pane::Terminal(t)) = app.panes.get(&pane) else {
                    unreachable!()
                };
                if t.transcript().contains(wanted) {
                    return true;
                }
                if start.elapsed() > Duration::from_secs(5) {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        // Lines 2 to 4 selected, Claude Code focused last: its own @file#L2-4.
        app.focused = claude;
        app.tick();
        app.focused = editor;
        app.command("2").unwrap();
        press(&mut app, KeyCode::Char('V'), KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        prefix(&mut app, 'i');
        assert!(shows(&mut app, claude, "@src/main.rs#L2-4 "));
        assert_eq!(app.focused, claude, "on to type the question");
        assert_eq!(app.mode, Mode::Normal, "the selection is used up");
        // From Claude's pane itself, the editor it came from counts: nothing
        // selected any more, so the file.
        prefix(&mut app, 'i');
        assert!(shows(&mut app, claude, "#L2-4 @src/main.rs "));
        // Codex focused last: plain words for the lines; no selection, the file.
        app.focused = codex;
        app.tick();
        app.focused = editor;
        app.command("5").unwrap();
        press(&mut app, KeyCode::Char('V'), KeyModifiers::SHIFT);
        prefix(&mut app, 'i');
        assert!(shows(&mut app, codex, "@src/main.rs (line 5) "));
        app.focused = editor;
        prefix(&mut app, 'i');
        assert!(shows(&mut app, codex, "(line 5) @src/main.rs "));
    }

    #[cfg(unix)]
    #[test]
    fn what_an_agent_changes_is_reviewed_kept_and_undone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                .args(["-c", "commit.gpgsign=false", "-C"])
                .arg(&root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(root.join("app.py"), "print(1)\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "first"]);
        let mut app = App::new(root.clone(), None, false).unwrap();
        let editor = app.focused;
        // A fake agent: takes a prompt, thinks, edits two files, works a while.
        let script = "read prompt; sleep 1; printf 'print(2)\\n' > app.py; \
                      printf 'note\\n' > notes.md; i=0; while [ $i -lt 20 ]; do \
                      printf .; sleep 0.1; i=$((i+1)); done; echo done; exec sleep 30";
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), script.into()])),
            Some(Axis::Horizontal),
        )
        .unwrap();
        let agent = app.focused;
        let Some(Pane::Terminal(t)) = app.panes.get_mut(&agent) else {
            unreachable!()
        };
        t.launch = Launch::Agent {
            name: "fake".into(),
            model: None,
            session: None,
        };
        let title = t.title.clone();
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.focused = editor;
        let start = Instant::now();
        while !app.message.contains("finished") && start.elapsed() < Duration::from_secs(15) {
            app.tick();
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(app.message.contains("2 files to review"), "{}", app.message);
        assert_eq!(app.changes.by(&title), 2);
        // The agent's pane says so too.
        let shown = screen(&mut app, 140, 30).join("\n");
        assert!(shown.contains("✎ 2 files"), "{shown}");

        // Ctrl-b v opens the review: files, hunks, the agent's lines.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
        assert!(matches!(
            app.panes.get(&app.focused),
            Some(Pane::Changes(_))
        ));
        let shown = screen(&mut app, 140, 40).join("\n");
        for expected in [
            "CHANGES · 2 files",
            "app.py",
            "notes.md",
            "new file",
            "print(2)",
        ] {
            assert!(shown.contains(expected), "{expected}: {shown}");
        }
        // x on app.py's change puts it back; Y keeps all of notes.md.
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        // The frame's bottom edge names the file and change the cursor is in, as
        // an AI pane's names its model, however long the change.
        let shown = screen(&mut app, 140, 40);
        assert!(
            shown.iter().any(
                |line| line.contains(" app.py · change 1 of 1 · file 1 of 2 ")
                    && line.contains('╯')
            ),
            "{}",
            shown.join("\n")
        );
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(
            std::fs::read_to_string(root.join("app.py")).unwrap(),
            "print(1)\n"
        );
        assert!(app.message.contains("Undid"), "{}", app.message);
        // Undoing a whole file asks first; any key but y keeps it.
        press(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);
        assert!(
            app.message.contains("Undo every agent change to notes.md"),
            "{}",
            app.message
        );
        let shown = screen(&mut app, 140, 40).join("\n");
        assert!(shown.contains("y undo it"), "{shown}");
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        assert!(root.join("notes.md").exists());
        press(&mut app, KeyCode::Char('Y'), KeyModifiers::NONE);
        assert!(app.changes.files.is_empty());
        assert!(root.join("notes.md").exists());
        let shown = screen(&mut app, 140, 40).join("\n");
        assert!(shown.contains("nothing to review"), "{shown}");
    }

    #[cfg(unix)]
    #[test]
    fn clicking_a_link_with_a_modifier_or_twice_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "docs at https://docs.rs/ratatui, see\nplain\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let editor = app.focused;
        let click = |app: &mut App, (column, row): (u16, u16), modifiers| {
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                app.event(Event::Mouse(MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers,
                }));
            }
        };
        let script = "printf 'visit https://example.com/a?b=1 (now)\\n'; exec cat".to_string();
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), script])),
            Some(Axis::Horizontal),
        )
        .unwrap();
        let shell = app.focused;
        for _ in 0..300 {
            app.tick();
            let Some(Pane::Terminal(t)) = app.panes.get(&shell) else {
                unreachable!()
            };
            if t.transcript().contains("(now)") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let lines = screen(&mut app, 120, 30);
        let find = |text: &str| {
            let y = lines.iter().position(|l| l.contains(text)).unwrap();
            let x = lines[y][..lines[y].find(text).unwrap()].chars().count();
            (x as u16, y as u16)
        };
        // Option/Alt-click in the terminal: opened once it's read off the screen.
        let (x, y) = find("example.com");
        click(&mut app, (x, y), KeyModifiers::ALT);
        assert!(app.grab.is_none(), "a link click selects nothing");
        screen(&mut app, 120, 30);
        assert_eq!(app.message, "Opened https://example.com/a?b=1");
        // A plain double click opens it too, and copies exactly the link.
        app.message.clear();
        std::thread::sleep(DOUBLE_CLICK);
        click(&mut app, (x + 3, y), KeyModifiers::NONE);
        click(&mut app, (x + 3, y), KeyModifiers::NONE);
        screen(&mut app, 120, 30);
        assert_eq!(app.message, "Opened https://example.com/a?b=1 · copied too");
        assert_eq!(app.clipboard.paste().0, "https://example.com/a?b=1");
        // Off a link, a double click copies the word and opens nothing.
        std::thread::sleep(DOUBLE_CLICK);
        let (x, y) = find("visit");
        click(&mut app, (x, y), KeyModifiers::NONE);
        click(&mut app, (x, y), KeyModifiers::NONE);
        screen(&mut app, 120, 30);
        assert_eq!(app.clipboard.paste().0, "visit");
        assert!(!app.message.contains("Opened"));
        // Ctrl-click a link in the editor; the trailing comma isn't part of it.
        std::thread::sleep(DOUBLE_CLICK);
        let (x, y) = find("docs.rs");
        click(&mut app, (x, y), KeyModifiers::CONTROL);
        assert_eq!(app.focused, editor);
        assert_eq!(app.message, "Opened https://docs.rs/ratatui");
        // Off a link it's a plain click: the cursor goes there.
        let (x, y) = find("plain");
        click(&mut app, (x + 2, y), KeyModifiers::CONTROL);
        let b = &app.buffers[app.buffer_id().unwrap()];
        assert_eq!((b.row, b.col), (1, 2));
    }
    #[test]
    fn a_mouse_drag_selects_and_copies_only_the_pane_it_began_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "first line here\nsecond line\nthird\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let editor = app.focused;
        let mouse = |app: &mut App, kind, (column, row): (u16, u16)| {
            app.event(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }));
        };
        let drag = |app: &mut App, from, to| {
            mouse(app, MouseEventKind::Down(MouseButton::Left), from);
            mouse(app, MouseEventKind::Drag(MouseButton::Left), to);
            mouse(app, MouseEventKind::Up(MouseButton::Left), to);
        };
        // Two lines, then the shell stays open.
        let (program, args) = if cfg!(windows) {
            let script = "echo alpha beta& echo src/main.rs gamma";
            (
                "cmd",
                vec!["/D".into(), "/Q".into(), "/K".into(), script.into()],
            )
        } else {
            let script = "printf 'alpha beta\\nsrc/main.rs gamma\\n'; exec cat";
            ("/bin/sh", vec!["-c".into(), script.into()])
        };
        app.open_terminal(Some((program, args)), Some(Axis::Horizontal))
            .unwrap();
        let shell = app.focused;
        for _ in 0..300 {
            app.tick();
            let Some(Pane::Terminal(t)) = app.panes.get(&shell) else {
                unreachable!()
            };
            if t.transcript().contains("gamma") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let lines = screen(&mut app, 120, 30);
        let find = |text: &str| {
            let y = lines.iter().position(|l| l.contains(text)).unwrap();
            let x = lines[y].find(text).unwrap();
            // Columns count cells; everything before these is single-width ASCII
            // or box drawing, one cell per char.
            let x = lines[y][..x].chars().count();
            (x as u16, y as u16)
        };
        let rect = |app: &App, id| app.rectangles.iter().find(|(i, _)| *i == id).unwrap().1;
        // From "beta" in the shell, dragged down and left, over the editor beside it.
        let (x, y) = find("beta");
        let e = rect(&app, editor);
        drag(&mut app, (x, y), (e.x + 3, y + 1));
        assert!(app.grab.as_ref().is_some_and(|g| g.done));
        screen(&mut app, 120, 30);
        // The drag ended over the editor, so the shell's own first column.
        assert_eq!(app.clipboard.paste().0, "beta\ns");
        assert!(app.message.contains("Copied 2 lines"));
        // A double click takes a whole path.
        let (x, y) = find("main.rs");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), (x, y));
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), (x, y));
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), (x, y));
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), (x, y));
        screen(&mut app, 120, 30);
        assert_eq!(app.clipboard.paste().0, "src/main.rs");
        // A key clears the highlight.
        assert!(app.grab.is_some());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.grab.is_none());
        // In the editor: a Visual selection of its own text, from "line" on the
        // first row to "second li" below it (Normal mode takes the last character too).
        let (x, y) = find("line here");
        let t = rect(&app, shell);
        drag(&mut app, (x, y), (x + 2, y + 1));
        assert_eq!(app.focused, editor);
        assert_eq!(app.mode, Mode::Visual);
        assert_eq!(app.clipboard.paste().0, "line here\nsecond li");
        // Past the pane's right edge, the selection stops at the end of the line.
        drag(&mut app, (x, y), (t.x + 5, y));
        assert_eq!(app.clipboard.paste().0, "line here");
        assert_eq!(app.buffers[id].row, 0);
        // A double click takes the word.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let (x, y) = find("second");
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            mouse(&mut app, kind, (x + 2, y));
        }
        assert_eq!(app.clipboard.paste().0, "second");
        // A plain click selects nothing.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        std::thread::sleep(DOUBLE_CLICK);
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), (x, y));
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), (x, y));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.grab.is_none());
        // A click whose pointer slips a cell copies nothing, in a terminal pane or
        // the editor: the clipboard keeps what's on it (a screenshot to paste).
        app.clipboard.copy("screenshot".into(), false);
        std::thread::sleep(DOUBLE_CLICK);
        let (x, y) = find("alpha");
        drag(&mut app, (x, y), (x + 1, y));
        screen(&mut app, 120, 30);
        assert!(app.grab.is_none());
        std::thread::sleep(DOUBLE_CLICK);
        let (x, y) = find("third");
        drag(&mut app, (x, y), (x, y + 1));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.clipboard.paste().0, "screenshot");
        // Held a moment, one cell is a selection.
        let (x, y) = find("alpha");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), (x, y));
        std::thread::sleep(SLIP);
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            (x + 1, y),
        );
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), (x + 1, y));
        screen(&mut app, 120, 30);
        assert_eq!(app.clipboard.paste().0, "al");
    }
    // Reads the wheel reports a program asked for back from `cat`'s echo, which
    // Windows' console turns into input events instead.
    #[cfg(unix)]
    #[test]
    fn mouse_wheel_scrolls_and_clicks_focus_what_is_under_the_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.txt");
        let text: String = (1..=100).map(|n| format!("line {n}\n")).collect();
        std::fs::write(&path, format!("\tx = 1\n{text}")).unwrap();
        std::fs::write(dir.path().join("other.txt"), "other\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path), false).unwrap();
        let id = app.buffer_id().unwrap();
        let editor = app.focused;
        let mouse = |app: &mut App, kind, column, row| {
            app.event(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }));
        };
        let script = "seq 1 200; echo done; exec cat".to_string();
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), script])),
            Some(Axis::Horizontal),
        )
        .unwrap();
        let shell = app.focused;
        for _ in 0..300 {
            app.tick();
            let Some(Pane::Terminal(t)) = app.panes.get(&shell) else {
                unreachable!()
            };
            if t.transcript().contains("done") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        screen(&mut app, 120, 30);
        let rect = |app: &App, id| app.rectangles.iter().find(|(i, _)| *i == id).unwrap().1;
        let (e, t) = (rect(&app, editor), rect(&app, shell));
        // The wheel over the editor scrolls it, though the shell has focus; the
        // cursor stays on screen.
        mouse(&mut app, MouseEventKind::ScrollDown, e.x + 10, e.y + 5);
        mouse(&mut app, MouseEventKind::ScrollDown, e.x + 10, e.y + 5);
        assert_eq!(app.buffers[id].scroll, 6);
        assert_eq!(app.buffers[id].row, 6);
        assert_eq!(app.focused, shell, "the wheel doesn't move focus");
        mouse(&mut app, MouseEventKind::ScrollUp, e.x + 10, e.y + 5);
        assert_eq!(app.buffers[id].scroll, 3);
        // Over the shell: its history, three lines at a time.
        let back = |app: &App| {
            let Some(Pane::Terminal(t)) = app.panes.get(&shell) else {
                unreachable!()
            };
            t.parser.lock().unwrap().screen().scrollback()
        };
        mouse(&mut app, MouseEventKind::ScrollUp, t.x + 5, t.y + 5);
        assert_eq!(back(&app), 3);
        mouse(&mut app, MouseEventKind::ScrollDown, t.x + 5, t.y + 5);
        assert_eq!(back(&app), 0);
        // A program that tracks the mouse gets the wheel (and PgUp) itself.
        if let Some(Pane::Terminal(t)) = app.panes.get_mut(&shell) {
            t.parser.lock().unwrap().process(b"\x1b[?1000h\x1b[?1006h");
        }
        mouse(&mut app, MouseEventKind::ScrollUp, t.x + 5, t.y + 3);
        press(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(back(&app), 0, "nothing scrolled on Raido's side");
        let mut echoed = false;
        for _ in 0..200 {
            app.tick();
            let Some(Pane::Terminal(term)) = app.panes.get(&shell) else {
                unreachable!()
            };
            if term.transcript().contains("[<64;5;3M") {
                echoed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            echoed,
            "the program received the wheel at its own row and column"
        );
        // A click focuses the editor and puts the cursor on the character (the
        // tab on line 1 is drawn four columns wide).
        app.buffers[id].scroll = 0;
        screen(&mut app, 120, 30);
        let gutter = 5;
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            e.x + 1 + gutter + 4,
            e.y + 1,
        );
        assert_eq!(app.focused, editor);
        assert_eq!(
            (app.buffers[id].row, app.buffers[id].col),
            (0, 1),
            "on the x"
        );
        // A click on an explorer entry opens it.
        let rows = app.explorer_rows;
        let other = app
            .tree
            .entries
            .iter()
            .position(|e| e.path.ends_with("other.txt"))
            .unwrap();
        let y = rows.y + (other - app.tree.offset) as u16;
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            rows.x + 3,
            y,
        );
        assert!(app.buffers[app.buffer_id().unwrap()]
            .name()
            .contains("other.txt"));
        // Copy view hands the mouse back to the terminal for selecting text.
        assert!(app.mouse_wanted());
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('Z'), KeyModifiers::SHIFT);
        assert!(!app.mouse_wanted());
    }

    #[cfg(unix)]
    #[test]
    fn page_keys_scroll_terminal_history_in_half_pages() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let script = "seq 1 200; echo done; exec sleep 30".to_string();
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), script])),
            Some(Axis::Vertical),
        )
        .unwrap();
        let shell = app.focused;
        let back = |app: &App| {
            let Some(Pane::Terminal(t)) = app.panes.get(&shell) else {
                unreachable!()
            };
            t.parser.lock().unwrap().screen().scrollback()
        };
        screen(&mut app, 120, 30);
        for _ in 0..300 {
            app.tick();
            let Some(Pane::Terminal(t)) = app.panes.get(&shell) else {
                unreachable!()
            };
            if t.transcript().contains("done") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let rows = {
            let Some(Pane::Terminal(t)) = app.panes.get(&shell) else {
                unreachable!()
            };
            usize::from(t.parser.lock().unwrap().screen().size().0)
        };
        // Arrows belong to the program until the pane is scrolled back.
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(back(&app), 0);
        press(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(back(&app), rows / 2, "half a page, not a whole one");
        assert!(screen(&mut app, 120, 30).join("\n").contains("End returns"));
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(back(&app), rows / 2 + 1, "arrows step one line");
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(back(&app), 1);
        press(&mut app, KeyCode::Home, KeyModifiers::NONE);
        assert!(back(&app) > 150, "Home goes to the oldest line");
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        assert_eq!(back(&app), 0);
        // Ctrl-b PgUp does the same; typing returns to the prompt.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(back(&app), rows / 2);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(back(&app), 0);
    }

    #[cfg(unix)]
    #[test]
    fn copy_mode_selects_and_copies_from_a_terminal_pane() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().into(), None, false).unwrap();
        let long = format!("long-{}", "x".repeat(150));
        let script = format!("printf 'alpha\\n{long}\\nomega\\n'; exec sleep 30");
        app.open_terminal(
            Some(("/bin/sh", vec!["-c".into(), script])),
            Some(Axis::Vertical),
        )
        .unwrap();
        let shell = app.focused;
        for _ in 0..300 {
            app.tick();
            let Some(Pane::Terminal(t)) = app.panes.get(&shell) else {
                unreachable!()
            };
            if t.transcript().contains("omega") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        screen(&mut app, 120, 30);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        assert!(app.copy.is_some(), "Ctrl-b [ enters copy mode");
        let shown = screen(&mut app, 120, 30).join("\n");
        assert!(shown.contains("COPY"));
        let keys = |app: &mut App, keys: &str| {
            for c in keys.chars() {
                let code = if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                };
                press(app, code, KeyModifiers::NONE);
            }
        };
        // From the long line (wrapped by the terminal) down to "omega", whole lines.
        keys(&mut app, "?long\nV/omega\ny");
        assert!(app.copy.is_none(), "y copies and leaves");
        let (copied, _) = app.clipboard.paste();
        assert_eq!(copied, format!("{long}\nomega"));
        assert!(app.message.contains("Copied 2 lines"));
        // q leaves without copying; editors explain where their copy is.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        keys(&mut app, "q");
        assert!(app.copy.is_none());
        app.focused = 0;
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        assert!(app.copy.is_none() && app.message.contains("v / V select"));
    }
    #[cfg(unix)]
    #[test]
    fn go_files_are_organized_and_formatted_on_save() {
        if crate::platform::which("python3").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.go");
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let mut app = App::new(dir.path().into(), Some(path.clone()), false).unwrap();
        let mut servers = BTreeMap::new();
        servers.insert(
            "go".to_string(),
            config::CommandPlugin {
                program: "python3".into(),
                args: vec!["-c".into(), lsp::FAKE_SERVER.into()],
            },
        );
        app.lsp = Lsp::new(dir.path().into(), true, servers);
        app.config.lsp_enabled = true;
        app.config.format_on_save = vec!["go".into()];
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        // The scripted server adds an import after line 1, then formats `fn` as `pub fn`.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "pub fn main() {}\nuse std::fmt;\n"
        );
        assert!(
            app.message
                .contains("imports organized and formatted by python3"),
            "{}",
            app.message
        );
        // Languages not listed save exactly as typed.
        app.config.format_on_save.clear();
        let id = app.buffer_id().unwrap();
        app.buffers[id].replace(0, 0, "x");
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .starts_with("xpub fn"));
    }

    /// The real thing, when gopls is installed: goimports and gofmt on save.
    #[cfg(unix)]
    #[test]
    fn gopls_tidies_go_code_on_save() {
        if crate::platform::which("gopls").is_none() || crate::platform::which("go").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("go.mod"), "module example.com/tidy\n\ngo 1.21\n").unwrap();
        let path = root.join("main.go");
        let messy = "package main\n\nimport (\n\t\"os\"\n\t\"fmt\"\n)\n\nfunc main() {\nx:=strings.ToUpper(\"hi\")\n    fmt.Println(x)\n}\n";
        std::fs::write(&path, messy).unwrap();
        let mut app = App::new(root.clone(), Some(path.clone()), false).unwrap();
        app.lsp = Lsp::new(root.clone(), true, BTreeMap::new());
        app.config.lsp_enabled = true;
        app.config.format_on_save = vec!["go".into()];
        // Let gopls start and load the module (the first save gives it two seconds).
        let start = Instant::now();
        while app.lsp.status(
            app.buffer_id().unwrap(),
            &app.buffers[app.buffer_id().unwrap()],
        ) != Some("gopls".into())
            && start.elapsed() < Duration::from_secs(20)
        {
            app.tick();
            std::thread::sleep(Duration::from_millis(20));
        }
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            saved,
            "package main\n\nimport (\n\t\"fmt\"\n\t\"strings\"\n)\n\nfunc main() {\n\tx := strings.ToUpper(\"hi\")\n\tfmt.Println(x)\n}\n",
            "{}",
            app.message
        );
    }
    #[cfg(unix)]
    #[test]
    fn enter_on_a_commit_shows_its_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Ada",
                    "-c",
                    "user.email=ada@example.com",
                    "-C",
                ])
                .arg(&root)
                .args(args)
                .output()
                .unwrap();
        };
        git(&["init", "-q"]);
        std::fs::write(
            root.join("main.go"),
            "package main\n\nfunc main() {\n\tprintln(1)\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("notes.txt"), "keep\ndrop\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "first"]);
        std::fs::write(
            root.join("main.go"),
            "package main\n\nfunc main() {\n\tprintln(2)\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("notes.txt"), "keep\n").unwrap();
        git(&["commit", "-qam", "second: print two"]);
        let mut app = App::new(root.clone(), None, false).unwrap();
        app.git_pane().unwrap();
        let git_id = app.focused;
        let view = |app: &App| match app.panes.get(&git_id) {
            Some(Pane::Git(view)) => view.data.commits.len(),
            _ => 0,
        };
        for _ in 0..300 {
            app.tick();
            if view(&app) == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // The newest commit is selected; Enter opens its diff (maximized for room).
        app.zoom = true;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        for _ in 0..300 {
            app.tick();
            if let Some(Pane::Git(v)) = app.panes.get(&git_id) {
                if v.diff.as_ref().is_some_and(|d| !d.loading) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let lines = screen(&mut app, 120, 40);
        let all = lines.join("\n");
        assert!(all.contains("second: print two"), "the message");
        assert!(
            all.contains("▌ main.go") && all.contains("▌ notes.txt"),
            "file headings"
        );
        assert!(all.contains("+    println(2)"), "added line, tab expanded");
        assert!(all.contains("-    println(1)"), "removed line");
        assert!(all.contains("-drop"));
        assert!(all.contains("2 files · +1 −2"), "totals in the title");
        assert!(!lines.iter().any(|l| l.trim_matches(['│', ' ']) == "---"));
        // Numbers: line 4 changed in both versions.
        let added = lines
            .iter()
            .find(|l| l.contains("+    println(2)"))
            .unwrap();
        assert!(added.contains("   4 +"), "{added}");
        // Esc goes back to the graph (n / N between files is covered in gitgraph).
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let Some(Pane::Git(v)) = app.panes.get(&git_id) else {
            unreachable!()
        };
        assert!(v.diff.is_none());
        assert!(screen(&mut app, 120, 40)
            .join("\n")
            .contains("second: print two"));
    }
}
