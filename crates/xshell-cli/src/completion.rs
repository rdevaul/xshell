use rustyline::completion::{Completer, Pair};
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::validate::Validator;
use rustyline::{Context, Helper};
use std::path::PathBuf;
use std::sync::Mutex;
use xshell_session::{SessionClient, ShellCompletionResult, complete_shell};

const CONTROL_COMMANDS: &[&str] = &[
    "//agent",
    "//attach",
    "//audit",
    "//close",
    "//connect",
    "//detach",
    "//help",
    "//history",
    "//limits",
    "//model",
    "//models",
    "//name",
    "//new",
    "//quit",
    "//resume",
    "//session",
    "//sessions",
    "//status",
    "//stop",
    "//switch",
    "//think",
    "//thinking",
    "//tools",
    "//view",
];

/// Sub-commands recognised after `//model`.
const MODEL_SUBCOMMANDS: &[&str] = &["add", "list", "show", "use"];
const VIEWERS: &[&str] = &["markdown", "rst"];
const VIEW_OPTIONS: &[&str] = &["--paginate", "--no-paginate"];

pub struct XshellHelper {
    cwd: PathBuf,
    shell_completion_enabled: bool,
    remote_shell_completion: Option<RemoteShellCompletion>,
    model_profiles: Vec<String>,
    session_names: Vec<String>,
}

struct RemoteShellCompletion {
    client: Mutex<Option<SessionClient>>,
    session_id: String,
}

impl XshellHelper {
    pub fn new(cwd: PathBuf, model_profiles: Vec<String>) -> Self {
        Self {
            cwd,
            shell_completion_enabled: true,
            remote_shell_completion: None,
            model_profiles,
            session_names: Vec::new(),
        }
    }

    pub fn set_cwd(&mut self, cwd: PathBuf) {
        self.cwd = cwd;
    }

    pub fn set_shell_completion_enabled(&mut self, enabled: bool) {
        self.shell_completion_enabled = enabled;
    }

    pub fn set_remote_shell_completion(&mut self, remote: Option<(SessionClient, String)>) {
        self.remote_shell_completion = remote.map(|(client, session_id)| RemoteShellCompletion {
            client: Mutex::new(Some(client)),
            session_id,
        });
    }

    pub fn set_model_profiles(&mut self, profiles: Vec<String>) {
        self.model_profiles = profiles;
    }

    pub fn set_session_names(&mut self, mut names: Vec<String>) {
        names.sort();
        names.dedup();
        self.session_names = names;
    }

    /// The directory `//attach --local` takes a relative path from: the
    /// session's working directory, or, for a session on another host, the
    /// directory xshell was started in, since the file is on this machine.
    pub fn attachment_base(&self) -> PathBuf {
        if self.remote_shell_completion.is_some() {
            std::env::current_dir().unwrap_or_else(|_| self.cwd.clone())
        } else {
            self.cwd.clone()
        }
    }

    fn shell_candidates(&self, line: &str, pos: usize) -> Option<ShellCompletionResult> {
        if !self.shell_completion_enabled {
            return None;
        }
        if let Some(remote) = &self.remote_shell_completion {
            let Ok(mut guard) = remote.client.lock() else {
                return None;
            };
            let client = guard.as_mut()?;
            return match client.complete_shell(remote.session_id.clone(), line.into(), pos) {
                Ok(result) => checked_remote_completion(result, line, pos),
                Err(_) => {
                    *guard = None;
                    None
                }
            };
        }
        complete_shell(line, pos, &self.cwd).ok()
    }
}

/// A completion result from a session daemon, checked before the line editor
/// uses it (F22). The editor replaces `line[start..pos]`, and panics on a
/// `start` past the cursor or inside a character, so such a result is
/// dropped. A candidate holding a control or invisible character is left out,
/// as local completion leaves out such file names.
fn checked_remote_completion(
    mut result: ShellCompletionResult,
    line: &str,
    pos: usize,
) -> Option<ShellCompletionResult> {
    if result.start > pos || !line.is_char_boundary(result.start) {
        return None;
    }
    let hidden = |text: &str| {
        text.chars().any(|character| {
            character.is_control() || xshell_core::text::is_invisible_format(character)
        })
    };
    result
        .candidates
        .retain(|candidate| !hidden(&candidate.display) && !hidden(&candidate.replacement));
    Some(result)
}

impl Helper for XshellHelper {}
impl Hinter for XshellHelper {
    type Hint = String;
}
impl Highlighter for XshellHelper {
    fn highlight<'l>(&self, line: &'l str, pos: usize) -> std::borrow::Cow<'l, str> {
        crate::resize::typed(line, pos);
        crate::chat::highlight_input(line)
            .map_or(std::borrow::Cow::Borrowed(line), std::borrow::Cow::Owned)
    }

    /// Redraw on every change while the chat frame is drawn, so a leading
    /// `$` turns gold as it is typed.
    fn highlight_char(&self, line: &str, pos: usize, kind: rustyline::highlight::CmdKind) -> bool {
        let _ = (line, pos, kind);
        crate::chat::active()
    }

    fn highlight_prompt<'b, 's: 'b, 'p: 'b>(
        &'s self,
        prompt: &'p str,
        default: bool,
    ) -> std::borrow::Cow<'b, str> {
        let _ = default;
        let lead = crate::resize::prompted(prompt);
        match crate::chat::highlight_prompt(prompt) {
            Some(painted) => std::borrow::Cow::Owned(lead + &painted),
            None if lead.is_empty() => std::borrow::Cow::Borrowed(prompt),
            None => std::borrow::Cow::Owned(lead + prompt),
        }
    }
}
impl Validator for XshellHelper {}

impl Completer for XshellHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _context: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Self::Candidate>)> {
        // --- Control commands ---
        if line[..pos].starts_with("//") {
            let fragment = &line[..pos];

            if let Some(result) = complete_view(self, line, pos) {
                return Ok(result);
            }

            if let Some(result) = complete_attach(self, line, pos) {
                return Ok(result);
            }

            // Model profile completion: "//model <prefix>" or "//model use <prefix>"
            if let Some(result) = complete_model(line, pos, &self.model_profiles) {
                return Ok(result);
            }

            let mut levels = vec![crate::model::DEFAULT_THINK.to_owned()];
            levels.extend(xshell_core::ThinkLevel::ALL.map(|level| level.as_str().to_owned()));
            for command in ["//think", "//thinking"] {
                if let Some(result) = complete_single_argument(line, pos, command, &levels) {
                    return Ok(result);
                }
            }

            if let Some(result) =
                complete_single_argument(line, pos, "//switch", &self.session_names)
            {
                return Ok(result);
            }

            // Generic control command completion
            let matches = CONTROL_COMMANDS
                .iter()
                .filter(|command| command.starts_with(fragment))
                .map(|command| Pair {
                    display: (*command).into(),
                    replacement: (*command).into(),
                })
                .collect();
            return Ok((0, matches));
        }

        // --- Shell commands ---
        if !line[..pos].starts_with('$') {
            return Ok((pos, Vec::new()));
        }
        let Some(result) = self.shell_candidates(line, pos) else {
            return Ok((pos, Vec::new()));
        };
        Ok((
            result.start,
            result
                .candidates
                .into_iter()
                .map(|candidate| Pair {
                    display: candidate.display,
                    replacement: candidate.replacement,
                })
                .collect(),
        ))
    }
}

fn complete_view(helper: &XshellHelper, line: &str, pos: usize) -> Option<(usize, Vec<Pair>)> {
    let prefix = &line[..pos];
    let rest = prefix.strip_prefix("//view")?;
    if rest.is_empty() {
        let synthetic = "$cat ";
        let result = helper.shell_candidates(synthetic, synthetic.len())?;
        return Some((
            "//view".len(),
            result
                .candidates
                .into_iter()
                .map(|candidate| Pair {
                    display: candidate.display,
                    replacement: format!(" {}", candidate.replacement),
                })
                .collect(),
        ));
    }
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let arguments = rest.trim_start_matches(char::is_whitespace);
    if let Some(viewer_prefix) = arguments.strip_prefix("--as=")
        && !viewer_prefix.contains(char::is_whitespace)
    {
        let start = prefix.len() - viewer_prefix.len() - "--as=".len();
        let candidates = VIEWERS
            .iter()
            .filter(|viewer| viewer.starts_with(viewer_prefix))
            .map(|viewer| Pair {
                display: (*viewer).into(),
                replacement: format!("--as={viewer}"),
            })
            .collect();
        return Some((start, candidates));
    }
    let words = arguments.split_whitespace().collect::<Vec<_>>();
    let ends_with_space = arguments.chars().last().is_some_and(char::is_whitespace);
    let viewer_prefix = if ends_with_space && words.last() == Some(&"--as") {
        Some("")
    } else if !ends_with_space && words.len() >= 2 && words[words.len() - 2] == "--as" {
        words.last().copied()
    } else {
        None
    };
    if let Some(viewer_prefix) = viewer_prefix {
        let start = prefix.len() - viewer_prefix.len();
        let candidates = VIEWERS
            .iter()
            .filter(|viewer| viewer.starts_with(viewer_prefix))
            .map(|viewer| Pair {
                display: (*viewer).into(),
                replacement: (*viewer).into(),
            })
            .collect();
        return Some((start, candidates));
    }
    if arguments.trim_end().ends_with("--as") {
        return Some((pos, Vec::new()));
    }

    let fragment_start = prefix
        .rfind(char::is_whitespace)
        .map_or("//view".len(), |index| index + 1);
    let fragment = &prefix[fragment_start..];
    if fragment.starts_with('-') {
        return Some((
            fragment_start,
            VIEW_OPTIONS
                .iter()
                .filter(|option| option.starts_with(fragment))
                .map(|option| Pair {
                    display: (*option).into(),
                    replacement: (*option).into(),
                })
                .collect(),
        ));
    }
    let synthetic = format!("$cat {fragment}");
    let result = helper.shell_candidates(&synthetic, synthetic.len())?;
    Some((
        fragment_start,
        result
            .candidates
            .into_iter()
            .map(|candidate| Pair {
                display: candidate.display,
                replacement: candidate.replacement,
            })
            .collect(),
    ))
}

/// Complete the path after `//attach`. It names a file on the session host,
/// so it completes there, like `//view`. After `--local` it names a file on
/// this machine and completes from the directory a local path is taken from.
fn complete_attach(helper: &XshellHelper, line: &str, pos: usize) -> Option<(usize, Vec<Pair>)> {
    const COMMAND: &str = "//attach";
    const OPTIONS: &[&str] = &["--clear", "--local"];
    let prefix = &line[..pos];
    let rest = prefix.strip_prefix(COMMAND)?;
    if !rest.is_empty() && !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let fragment_start = prefix
        .rfind(char::is_whitespace)
        .map_or(COMMAND.len(), |index| index + 1);
    let fragment = &prefix[fragment_start..];
    if fragment.starts_with('-') {
        return Some((
            fragment_start,
            OPTIONS
                .iter()
                .filter(|option| option.starts_with(fragment))
                .map(|option| Pair {
                    display: (*option).into(),
                    replacement: (*option).into(),
                })
                .collect(),
        ));
    }
    let local = prefix[COMMAND.len()..fragment_start]
        .split_whitespace()
        .any(|word| word == "--local");
    let synthetic = format!("$cat {fragment}");
    let result = if local || helper.remote_shell_completion.is_none() {
        complete_shell(&synthetic, synthetic.len(), &helper.attachment_base()).ok()?
    } else {
        helper.shell_candidates(&synthetic, synthetic.len())?
    };
    // `//attach<Tab>` has no space yet, so each replacement supplies it.
    let separator = if rest.is_empty() { " " } else { "" };
    Some((
        fragment_start,
        result
            .candidates
            .into_iter()
            .map(|candidate| Pair {
                display: candidate.display,
                replacement: format!("{separator}{}", candidate.replacement),
            })
            .collect(),
    ))
}

fn complete_single_argument(
    line: &str,
    pos: usize,
    command: &str,
    values: &[String],
) -> Option<(usize, Vec<Pair>)> {
    let prefix = &line[..pos];
    let rest = prefix.strip_prefix(command)?;
    if rest.is_empty() {
        return Some((command.len(), value_candidates("", values, " ")));
    }
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let argument = rest.trim_start_matches(char::is_whitespace);
    if argument.contains(char::is_whitespace) {
        return Some((pos, Vec::new()));
    }
    let start = prefix.len() - argument.len();
    Some((start, value_candidates(argument, values, "")))
}

fn value_candidates(prefix: &str, values: &[String], replacement_prefix: &str) -> Vec<Pair> {
    values
        .iter()
        .filter(|value| value.starts_with(prefix))
        .map(|value| Pair {
            display: value.clone(),
            replacement: format!("{replacement_prefix}{value}"),
        })
        .collect()
}

/// Attempt model-profile completion for lines that begin with `//model`
/// (or `//models`, the same command). Returns `Some((start, candidates))` when the line matches the pattern,
/// otherwise `None` so the caller can fall through to generic control
/// command completion.
fn complete_model(line: &str, pos: usize, profiles: &[String]) -> Option<(usize, Vec<Pair>)> {
    let prefix = &line[..pos];
    let rest = prefix
        .strip_prefix("//models")
        .or_else(|| prefix.strip_prefix("//model"))?;

    // With no separator yet, preserve the command and insert one as part of
    // every replacement. This makes `//model<Tab>` produce a valid command.
    if rest.is_empty() {
        return Some((pos, model_root_candidates("", profiles, " ")));
    }
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }

    let arguments = rest.trim_start_matches(char::is_whitespace);
    let arguments_start = prefix.len() - arguments.len();
    if arguments.is_empty() {
        // Keep existing whitespace and insert after it.
        return Some((pos, model_root_candidates("", profiles, "")));
    }

    let Some(first_separator) = arguments.find(char::is_whitespace) else {
        return match arguments {
            "add" | "list" | "show" => Some((pos, Vec::new())),
            "use" => Some((pos, profile_candidates("", profiles, " "))),
            partial => Some((
                arguments_start,
                model_root_candidates(partial, profiles, ""),
            )),
        };
    };

    let first_argument = &arguments[..first_separator];
    if first_argument != "use" {
        return Some((pos, Vec::new()));
    }

    let after_first = &arguments[first_separator..];
    let profile_prefix = after_first.trim_start_matches(char::is_whitespace);
    if profile_prefix.contains(char::is_whitespace) {
        return Some((pos, Vec::new()));
    }
    let profile_start = prefix.len() - profile_prefix.len();
    Some((
        profile_start,
        profile_candidates(profile_prefix, profiles, ""),
    ))
}

fn model_root_candidates(prefix: &str, profiles: &[String], replacement_prefix: &str) -> Vec<Pair> {
    let mut candidates: Vec<Pair> = MODEL_SUBCOMMANDS
        .iter()
        .filter(|subcommand| subcommand.starts_with(prefix))
        .map(|subcommand| Pair {
            display: if *subcommand == "use" {
                "use ".into()
            } else {
                (*subcommand).into()
            },
            replacement: format!(
                "{replacement_prefix}{subcommand}{}",
                if *subcommand == "use" { " " } else { "" }
            ),
        })
        .chain(
            profiles
                .iter()
                .filter(|profile| profile.starts_with(prefix))
                .map(|profile| Pair {
                    display: profile.clone(),
                    replacement: format!("{replacement_prefix}{profile}"),
                }),
        )
        .collect();
    candidates.sort_by(|left, right| left.display.cmp(&right.display));
    candidates
}

fn profile_candidates(prefix: &str, profiles: &[String], replacement_prefix: &str) -> Vec<Pair> {
    profiles
        .iter()
        .filter(|profile| profile.starts_with(prefix))
        .map(|profile| Pair {
            display: profile.clone(),
            replacement: format!("{replacement_prefix}{profile}"),
        })
        .collect()
}

/// Set when Ctrl-D is pressed with text on the line.
static QUIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether Ctrl-D asked to leave; clears the request.
pub(crate) fn take_quit() -> bool {
    QUIT.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// Ctrl-D: on an empty line the editor ends input as always; with text on
/// the line it would delete a character, so instead it asks to leave.
struct QuitKey;

impl rustyline::ConditionalEventHandler for QuitKey {
    fn handle(
        &self,
        _event: &rustyline::Event,
        _count: rustyline::RepeatCount,
        _positive: bool,
        context: &rustyline::EventContext,
    ) -> Option<rustyline::Cmd> {
        if context.line().is_empty() {
            return None;
        }
        QUIT.store(true, std::sync::atomic::Ordering::Relaxed);
        Some(rustyline::Cmd::Interrupt)
    }
}

pub(crate) fn bind_quit_key(
    editor: &mut rustyline::Editor<XshellHelper, rustyline::history::DefaultHistory>,
) {
    editor.bind_sequence(
        rustyline::KeyEvent::ctrl('D'),
        rustyline::EventHandler::Conditional(Box::new(QuitKey)),
    );
    // A new paragraph in the message: Shift+Enter in a terminal that sends
    // it as Esc then Enter (Ghostty: `keybind = shift+enter=text:\x1b\r`),
    // or Alt/Option+Enter. Enter alone sends.
    for key in [
        rustyline::KeyEvent(rustyline::KeyCode::Enter, rustyline::Modifiers::ALT),
        rustyline::KeyEvent::alt('\r'),
        rustyline::KeyEvent::alt('\n'),
    ] {
        editor.bind_sequence(
            key,
            rustyline::EventHandler::Simple(rustyline::Cmd::Newline),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f22_a_remote_completion_result_is_checked_before_the_editor_uses_it() {
        let candidate =
            |display: &str, replacement: &str| xshell_session::ShellCompletionCandidate {
                display: display.into(),
                replacement: replacement.into(),
            };
        let result = |start| ShellCompletionResult {
            start,
            candidates: vec![
                candidate("notes.txt", "notes.txt"),
                candidate("bad\x1b]0;t\x07", "bad"),
                candidate("bad", "bad\rname"),
                candidate("bad\u{202e}", "bad"),
            ],
        };
        // "$cat é" is 7 bytes; byte 6 is inside the "é".
        let line = "$cat é";
        let checked = checked_remote_completion(result(5), line, line.len()).unwrap();
        assert_eq!(checked.start, 5);
        assert_eq!(
            checked.candidates,
            vec![candidate("notes.txt", "notes.txt")]
        );
        assert!(checked_remote_completion(result(line.len()), line, line.len()).is_some());
        assert!(checked_remote_completion(result(6), line, line.len()).is_none());
        assert!(checked_remote_completion(result(8), line, line.len()).is_none());
        assert!(checked_remote_completion(result(5), line, 4).is_none());
    }
    use rustyline::history::DefaultHistory;
    use std::path::PathBuf;

    /// The package directory, read when the test runs. `cargo test` sets
    /// `CARGO_MANIFEST_DIR` for each test process. The compile-time `env!` form
    /// is baked into the binary, and Cargo does not rebuild when only the checkout
    /// path changes, so a test binary reused from another checkout (for example
    /// one built into a shared target directory) would look in that old,
    /// possibly deleted, location.
    fn manifest_dir() -> PathBuf {
        PathBuf::from(
            std::env::var_os("CARGO_MANIFEST_DIR")
                .expect("CARGO_MANIFEST_DIR is unset; run the tests through cargo"),
        )
    }

    #[test]
    fn path_completion_uses_xshell_cwd() {
        let root = &manifest_dir();
        let result = complete_shell("$cat Cargo", 10, root).unwrap();
        assert!(
            result
                .candidates
                .iter()
                .any(|candidate| candidate.replacement == "Cargo.toml")
        );
    }

    fn helper_with_profiles() -> XshellHelper {
        let root = &manifest_dir();
        XshellHelper::new(
            root.to_owned(),
            vec![
                "local-qwen".to_owned(),
                "openrouter-free".to_owned(),
                "openai".to_owned(),
            ],
        )
    }

    fn apply_completion(line: &str, pos: usize, start: usize, replacement: &str) -> String {
        format!("{}{}{}", &line[..start], replacement, &line[pos..])
    }

    #[test]
    fn completes_control_commands() {
        let root = &manifest_dir();
        let helper = XshellHelper::new(root.to_owned(), Vec::new());
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let (start, matches) = helper.complete("//st", 4, &context).unwrap();
        assert_eq!(start, 0);
        let replacements = matches
            .into_iter()
            .map(|candidate| candidate.replacement)
            .collect::<Vec<_>>();
        assert_eq!(replacements, ["//status", "//stop"]);
    }

    #[test]
    fn completes_attach_paths_from_the_xshell_cwd() {
        let helper = helper_with_profiles();
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let replacements = |line: &str| {
            let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
            matches
                .into_iter()
                .map(|candidate| apply_completion(line, line.len(), start, &candidate.replacement))
                .collect::<Vec<_>>()
        };
        assert_eq!(replacements("//att"), ["//attach"]);
        assert!(replacements("//attach Cargo").contains(&"//attach Cargo.toml".to_owned()));
        assert!(replacements("//attach src/att").contains(&"//attach src/attach.rs".to_owned()));
        assert!(replacements("//attach").contains(&"//attach src/".to_owned()));
        assert_eq!(replacements("//attach --c"), ["//attach --clear"]);
        assert_eq!(
            replacements("//attach --"),
            ["//attach --clear", "//attach --local"]
        );
        assert!(
            replacements("//attach --local src/att")
                .contains(&"//attach --local src/attach.rs".to_owned())
        );
    }

    #[test]
    fn completes_model_subcommands_and_profiles() {
        let helper = helper_with_profiles();
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let (start, matches) = helper.complete("//model ", 8, &context).unwrap();
        assert_eq!(start, 8);
        let displays: Vec<_> = matches.iter().map(|p| p.display.as_str()).collect();
        assert!(displays.iter().any(|d| d.starts_with("list")));
        assert!(displays.iter().any(|d| d.starts_with("show")));
        assert!(displays.iter().any(|d| d.starts_with("use")));
        assert!(displays.contains(&"local-qwen"));
        assert!(displays.contains(&"openrouter-free"));
        assert!(displays.contains(&"openai"));
        // //models takes the same arguments.
        let (start, matches) = helper.complete("//models lo", 11, &context).unwrap();
        assert_eq!((start, matches[0].display.as_str()), (9, "local-qwen"));
    }

    #[test]
    fn completes_think_levels() {
        let helper = helper_with_profiles();
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let (_, matches) = helper.complete("//thi", 5, &context).unwrap();
        let names: Vec<_> = matches.iter().map(|p| p.replacement.as_str()).collect();
        assert_eq!(names, vec!["//think", "//thinking"]);
        let (_, matches) = helper.complete("//thinking h", 12, &context).unwrap();
        let names: Vec<_> = matches.iter().map(|p| p.replacement.as_str()).collect();
        assert_eq!(names, vec!["high"]);
        let (_, matches) = helper.complete("//think h", 9, &context).unwrap();
        let names: Vec<_> = matches.iter().map(|p| p.replacement.as_str()).collect();
        assert_eq!(names, vec!["high"]);
    }

    #[test]
    fn completes_model_use_profiles() {
        let helper = helper_with_profiles();
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let (_, matches) = helper.complete("//model use ", 12, &context).unwrap();
        let names: Vec<_> = matches.iter().map(|p| p.replacement.as_str()).collect();
        assert_eq!(names, vec!["local-qwen", "openrouter-free", "openai"]);
    }

    #[test]
    fn completes_model_use_with_prefix() {
        let helper = helper_with_profiles();
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let (_, matches) = helper.complete("//model use open", 16, &context).unwrap();
        let names: Vec<_> = matches.iter().map(|p| p.replacement.as_str()).collect();
        assert!(names.iter().any(|n| n.starts_with("open")));
        assert!(!names.contains(&"local-qwen"));
    }

    #[test]
    fn completes_partial_profile_after_model() {
        let helper = helper_with_profiles();
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let (start, matches) = helper.complete("//model loc", 11, &context).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].replacement, "local-qwen");
        assert_eq!(start, 8);
    }

    #[test]
    fn model_completion_inserts_a_missing_space() {
        let helper = helper_with_profiles();
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let line = "//model";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        let profile = matches
            .iter()
            .find(|candidate| candidate.display == "local-qwen")
            .unwrap();

        assert_eq!(start, line.len());
        assert_eq!(
            apply_completion(line, line.len(), start, &profile.replacement),
            "//model local-qwen"
        );
    }

    #[test]
    fn model_completion_preserves_an_existing_space() {
        let helper = helper_with_profiles();
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let line = "//model ";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        let profile = matches
            .iter()
            .find(|candidate| candidate.display == "local-qwen")
            .unwrap();

        assert_eq!(
            apply_completion(line, line.len(), start, &profile.replacement),
            "//model local-qwen"
        );
    }

    #[test]
    fn model_use_completion_inserts_a_missing_space() {
        let helper = helper_with_profiles();
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let line = "//model use";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        let profile = &matches[0];

        assert_eq!(
            apply_completion(line, line.len(), start, &profile.replacement),
            "//model use local-qwen"
        );
    }

    #[test]
    fn switch_completion_uses_session_catalog_and_inserts_space() {
        let mut helper = helper_with_profiles();
        helper.set_session_names(vec!["robot".into(), "bees".into(), "local:default".into()]);
        let history = DefaultHistory::new();
        let context = Context::new(&history);

        let line = "//switch";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        let bees = matches
            .iter()
            .find(|candidate| candidate.display == "bees")
            .unwrap();
        assert_eq!(
            apply_completion(line, line.len(), start, &bees.replacement),
            "//switch bees"
        );

        let line = "//switch ro";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        assert_eq!(start, 9);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].replacement, "robot");

        let line = "//switch local:d";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        assert_eq!(start, 9);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].replacement, "local:default");
    }

    #[test]
    fn disabled_shell_completion_does_not_offer_local_candidates() {
        let mut helper = helper_with_profiles();
        helper.set_shell_completion_enabled(false);
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let line = "$gi";
        let (_, matches) = helper.complete(line, line.len(), &context).unwrap();
        assert!(matches.is_empty());
    }

    #[test]
    fn completes_viewer_names_and_view_paths() {
        let helper = helper_with_profiles();
        let history = DefaultHistory::new();
        let context = Context::new(&history);

        let line = "//view --as r";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        assert_eq!(start, 12);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].replacement, "rst");

        let line = "//view --paginate --as m";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        assert_eq!(start, 23);
        assert_eq!(matches[0].replacement, "markdown");

        let line = "//view --p";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        assert_eq!(start, 7);
        assert_eq!(matches[0].replacement, "--paginate");

        let line = "//view Cargo";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        assert_eq!(start, 7);
        assert!(matches.iter().any(|pair| pair.replacement == "Cargo.toml"));

        let line = "//view";
        let (start, matches) = helper.complete(line, line.len(), &context).unwrap();
        assert_eq!(start, 6);
        assert!(matches.iter().any(|pair| pair.replacement == " Cargo.toml"));
    }
}
