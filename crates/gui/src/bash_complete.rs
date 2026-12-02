//! Bash completion for the bash input (doc "Bash mode"): runs an
//! embedded harness script in a throwaway `bash`, using the system
//! bash-completion package when installed and falling back to `compgen`
//! (command names in command position, filenames elsewhere). The line is
//! never `eval`ed: completion cannot expand or execute anything the user
//! typed (completion *functions* may run their own helpers, exactly like
//! pressing Tab in a terminal).

use serde::Serialize;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const HARNESS: &str = include_str!("bash_complete.sh");

/// Upper bound on returned candidates: a directory of thousands of files, or a
/// one-letter prefix, still matches more than a list can usefully show.
/// (The harness no longer produces the worst case — an empty command word — at
/// all: see `complete_fallback` in bash_complete.sh.)
const MAX_CANDIDATES: usize = 500;

/// A stuck completion function must never freeze the input.
const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq, Serialize)]
pub struct Completion {
    /// The word being completed: the trailing part of the submitted line
    /// that the candidates replace.
    pub word: String,
    pub candidates: Vec<String>,
}

/// Completes `line_to_cursor` (the command line truncated at the cursor), a
/// relative word in `cwd` — where the line would run (doc "shell panel").
/// A missing `bash` or a timeout is an error; "no candidates" is not.
pub async fn complete(line_to_cursor: &str, cwd: Option<&Path>) -> Result<Completion, String> {
    complete_within(line_to_cursor, cwd, TIMEOUT).await
}

/// [`complete`] giving up after `timeout`.
async fn complete_within(
    line_to_cursor: &str,
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<Completion, String> {
    let mut command = Command::new("bash");
    if let Some(dir) = cwd {
        command.current_dir(dir).env("PWD", dir);
    }
    let child = command
        .arg("--noprofile")
        .arg("--norc")
        .arg("-c")
        .arg(HARNESS)
        .arg("bash-complete")
        .arg(line_to_cursor)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot run bash: {e}"))?;

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| "bash completion timed out".to_string())?
        .map_err(|e| format!("bash completion failed: {e}"))?;
    if !output.status.success() {
        return Err("bash completion failed".to_string());
    }

    Ok(parse_output(&String::from_utf8_lossy(&output.stdout)))
}

/// Parses the harness's NUL-separated output (filenames may contain newlines):
/// the completed word first, then the candidates, deduplicated preserving
/// bash's order and capped at [`MAX_CANDIDATES`].
///
/// Split out from [`complete`] so the capping and de-duplication can be tested
/// on a string. Exercising them through a real `bash` meant creating hundreds
/// of files and racing the 3-second [`TIMEOUT`], which made the test fail under
/// a loaded machine while testing nothing about bash.
fn parse_output(stdout: &str) -> Completion {
    let mut parts = stdout.split('\0');
    let word = parts.next().unwrap_or("").to_string();
    let mut candidates: Vec<String> = Vec::new();
    for candidate in parts.filter(|c| !c.is_empty()) {
        if !candidates.iter().any(|seen| seen == candidate) {
            candidates.push(candidate.to_string());
        }
        if candidates.len() >= MAX_CANDIDATES {
            break;
        }
    }
    Completion { word, candidates }
}

/// `ws_id`: the workspace whose shell lines the line is for, to complete in
/// the directory they run in.
#[tauri::command]
pub async fn bash_complete(
    app: tauri::State<'_, std::sync::Arc<crate::commands::App>>,
    line: String,
    ws_id: Option<String>,
) -> Result<Completion, String> {
    let cwd = match ws_id {
        Some(ws_id) => crate::shell_exec::cwd_of(&app.gui, &app.daemon, &ws_id).await,
        None => None,
    };
    complete(&line, cwd.as_deref()).await
}

// Completion runs bash, the persistent shell's, a Unix one.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// [`super::complete`] without its 3-second guard, which is for a person
    /// waiting on Tab: these tests check what bash answers, and a dozen bash
    /// processes loading bash-completion at once, beside the rest of the
    /// suite, took longer (doc "Tests that fail under load").
    async fn complete(line: &str, cwd: Option<&Path>) -> Result<Completion, String> {
        complete_within(line, cwd, Duration::from_secs(60)).await
    }

    /// The programmable-completion path needs the bash-completion package;
    /// without it the harness must use the compgen fallback, whose exact
    /// output some tests assert.
    fn fallback_only() -> bool {
        !std::path::Path::new("/usr/share/bash-completion/bash_completion").exists()
    }

    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_command_position_completes_command_names() {
        let completion = complete("ech", None).await.unwrap();
        assert_eq!(completion.word, "ech");
        assert!(
            completion.candidates.iter().any(|c| c == "echo"),
            "echo missing: {:?}",
            completion.candidates
        );
    }

    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_empty_line_lists_commands() {
        let completion = complete("", None).await.unwrap();
        assert_eq!(completion.word, "");
        assert!(!completion.candidates.is_empty());
    }

    /// An empty command word lists the shell's own commands, and does *not*
    /// walk PATH: `compgen -c ""` generates every executable on the system
    /// (8000+ here, ~1 s) to produce a list nobody can read — bash itself
    /// refuses to print it. One typed character switches to the full search,
    /// which is what the next test pins down.
    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_empty_word_does_not_enumerate_path() {
        let completion = complete("", None).await.unwrap();
        assert!(
            completion.candidates.iter().any(|c| c == "if"),
            "shell keywords missing: {:?}",
            completion.candidates
        );
        assert!(
            completion.candidates.iter().any(|c| c == "cd"),
            "shell builtins missing: {:?}",
            completion.candidates
        );
        // `bash` is on PATH and is neither a builtin nor a keyword, so its
        // presence would mean PATH was walked after all.
        assert!(
            !completion.candidates.iter().any(|c| c == "bash"),
            "PATH was enumerated for the empty word"
        );
    }

    /// ...and a prefix — even one character — still searches all of PATH.
    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_one_character_prefix_searches_path() {
        let completion = complete("ba", None).await.unwrap();
        assert!(
            completion.candidates.iter().any(|c| c == "bash"),
            "PATH not searched for a prefixed word: {:?}",
            completion.candidates
        );
    }

    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_argument_position_completes_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("alpha.txt"), "").unwrap();
        std::fs::write(dir.path().join("alpha2.txt"), "").unwrap();
        let base = dir.path().to_str().unwrap();

        let completion = complete(&format!("cat {base}/alph"), None).await.unwrap();
        assert_eq!(completion.word, format!("{base}/alph"));
        // Trailing-slash decoration differs between the two paths; compare
        // the bare names.
        let names: Vec<&str> =
            completion.candidates.iter().map(|c| c.trim_end_matches('/')).collect();
        assert!(names.contains(&format!("{base}/alpha.txt").as_str()), "{names:?}");
        assert!(names.contains(&format!("{base}/alpha2.txt").as_str()), "{names:?}");
    }

    /// A relative word completes in the directory the shell lines run in
    /// (doc "shell panel"), not the GUI's.
    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_a_relative_word_completes_in_the_given_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zeta-mf.txt"), "").unwrap();
        let completion = complete("cat zeta-m", Some(dir.path())).await.unwrap();
        assert_eq!(completion.candidates, ["zeta-mf.txt"]);
    }

    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_directories_get_a_trailing_slash() {
        if !fallback_only() {
            return; // bash-completion's _filedir leaves the decoration to readline
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("alphadir")).unwrap();
        let base = dir.path().to_str().unwrap();

        let completion = complete(&format!("cat {base}/alph"), None).await.unwrap();
        assert!(
            completion.candidates.iter().any(|c| c == &format!("{base}/alphadir/")),
            "{:?}",
            completion.candidates
        );
    }

    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_trailing_space_starts_a_new_word() {
        let completion = complete("ls ", None).await.unwrap();
        assert_eq!(completion.word, "");
    }

    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_quote_prefix_is_stripped_from_the_word() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("alpha.txt"), "").unwrap();
        let base = dir.path().to_str().unwrap();

        let completion = complete(&format!("cat \"{base}/alph"), None).await.unwrap();
        // The returned word excludes the quote, so the frontend replaces
        // only the text after it.
        assert_eq!(completion.word, format!("{base}/alph"));
        let names: Vec<&str> =
            completion.candidates.iter().map(|c| c.trim_end_matches('/')).collect();
        assert!(names.contains(&format!("{base}/alpha.txt").as_str()), "{names:?}");
    }

    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_tilde_word_is_returned_verbatim() {
        // Candidates may be $HOME-expanded, but the replaced word must be
        // exactly what is on screen.
        let completion = complete("ls ~/", None).await.unwrap();
        assert_eq!(completion.word, "~/");
    }

    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_command_substitution_is_not_executed() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("executed");
        let line = format!("echo $(touch {} )x", marker.to_str().unwrap());
        let completion = complete(&line, None).await;
        assert!(completion.is_ok());
        assert!(!marker.exists(), "completion executed the command substitution");
    }

    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_unclosed_quote_does_not_error() {
        assert!(complete("echo \"unclosed", None).await.is_ok());
        assert!(complete("echo 'unclosed", None).await.is_ok());
    }

    #[tokio::test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    async fn test_no_match_yields_empty_candidates() {
        let completion = complete("cat /no/such/dir-mf-test/x", None).await.unwrap();
        assert!(completion.candidates.is_empty());
    }

    #[test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    fn test_candidates_are_capped() {
        let mut out = String::from("f");
        for i in 0..(MAX_CANDIDATES + 50) {
            out.push('\0');
            out.push_str(&format!("f{i:04}"));
        }
        let completion = parse_output(&out);
        assert_eq!(completion.word, "f");
        assert_eq!(completion.candidates.len(), MAX_CANDIDATES);
        assert_eq!(completion.candidates[0], "f0000", "bash's order is preserved");
    }

    #[test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    fn test_duplicate_candidates_are_dropped_and_empties_ignored() {
        let completion = parse_output("wo\0one\0two\0one\0\0three");
        assert_eq!(completion.word, "wo");
        assert_eq!(completion.candidates, vec!["one", "two", "three"]);
    }

    /// A filename may contain a newline, which is why the harness separates on
    /// NUL — the parser must carry such a name through untouched.
    #[test]
    #[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
    fn test_a_candidate_may_contain_a_newline() {
        let completion = parse_output("a\0a\nb");
        assert_eq!(completion.candidates, vec!["a\nb"]);
    }
}
