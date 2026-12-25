//! The fetch-edit-apply cycle behind `jira edit` and `confluence edit`: a
//! temporary file and the accept/show/edit/quit menu over it.
//!
//! The file holds work that exists nowhere else, so it is deleted only once
//! all of that work is applied, or it is deliberately discarded. Every other
//! way out of a session leaves it on disk and says where it is.

use std::fs;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};

use crate::atlassian::editor_draft::LiveDocDraftDiffers;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_digest::IssueChangedSinceRead;
use crate::atlassian::recheck::{DraftMovedOn, LiveDocMovedOn};
use crate::utils::fs::ensure_dir_0700;
use crate::utils::terminal::{safe_eprintln, safe_println};

/// Reads one menu answer, returning the number of bytes read, `0` at end of
/// input.
pub(crate) type ReadLine<'a> = dyn FnMut(&mut String) -> io::Result<usize> + Send + 'a;

/// Opens the user's editor on a file.
pub(crate) type OpenEditor<'a> = dyn FnMut(&Path) -> Result<()> + Send + 'a;

/// What became of a change that did not fail to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Applied {
    /// There is nothing left to apply, so the document is no longer needed.
    Whole,
    /// It was written without these parts of it, each said in the words of
    /// the warning that reported it.
    InPart(Vec<String>),
}

impl Applied {
    /// A change that was written without `missing`, each part named once.
    pub(crate) fn without(mut missing: Vec<String>) -> Self {
        let mut seen = std::collections::HashSet::new();
        missing.retain(|part| seen.insert(part.clone()));
        if missing.is_empty() {
            Self::Whole
        } else {
            Self::InPart(missing)
        }
    }
}

/// How the user left the menu without a change to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Departure {
    /// Chose to quit.
    Quit,
    /// Input ended.
    EndOfInput,
    /// Accepted a document that does not differ from the original.
    Unchanged,
}

/// What the user chose at the menu.
#[derive(Debug)]
enum Choice {
    /// Apply this changed document.
    Accept(String),
    /// Leave without applying anything.
    Leave(Departure),
}

/// A document being edited in a temporary file.
#[derive(Debug)]
struct EditSession {
    dir: PathBuf,
    file: PathBuf,
    original: String,
    /// Whether the change last accepted could not be applied.
    rejected: bool,
    /// Whether nothing more may be accepted, as a live doc's draft differed
    /// from it: Confluence publishes what such a draft holds, and the session
    /// is tied to the doc as it was before.
    closed_to_accept: bool,
}

impl EditSession {
    /// Writes `original` to a new temporary file named after `id`.
    fn create(id: &str, original: String) -> Result<Self> {
        // `keep` disarms the deletion on drop: only `discard` removes the
        // directory.
        let dir = tempfile::Builder::new()
            .prefix("jiraiya-edit-")
            .tempdir()
            .context("Failed to create a temporary directory")?
            .keep();
        ensure_dir_0700(&dir)?;
        let file = dir.join(format!("{id}.md"));
        fs::write(&file, &original)
            .with_context(|| format!("Failed to write {}", file.display()))?;
        safe_println!("Saved to: {}", file.display());
        Ok(Self {
            dir,
            file,
            original,
            rejected: false,
            closed_to_accept: false,
        })
    }

    /// Runs the menu until the user accepts a change or leaves. A failure to
    /// read or open the file is reported and the menu shown again.
    fn menu(
        &self,
        read_line: &mut ReadLine<'_>,
        open_editor: &mut OpenEditor<'_>,
    ) -> Result<Choice> {
        loop {
            print!("\n[A]ccept, [S]how, [E]dit, or [Q]uit? [a/s/e/q] ");
            io::stdout().flush()?;

            let mut answer = String::new();
            if read_line(&mut answer).context("Failed to read the answer")? == 0 {
                return Ok(Choice::Leave(Departure::EndOfInput));
            }

            match answer.trim().to_lowercase().as_str() {
                "a" | "accept" if self.closed_to_accept => self.say_accepting_is_closed(),
                "a" | "accept" => match self.read() {
                    Ok(content) if content == self.original => {
                        println!("No changes detected.");
                        return Ok(Choice::Leave(Departure::Unchanged));
                    }
                    Ok(content) => return Ok(Choice::Accept(content)),
                    Err(err) => safe_eprintln!("Error: {err:#}"),
                },
                "s" | "show" => match self.read() {
                    Ok(content) => safe_println!("\n{content}"),
                    Err(err) => safe_eprintln!("Error: {err:#}"),
                },
                "e" | "edit" => {
                    if let Err(err) = open_editor(&self.file) {
                        safe_eprintln!("Error: {err:#}");
                    }
                }
                "q" | "quit" => return Ok(Choice::Leave(Departure::Quit)),
                _ => {
                    println!(
                        "Invalid choice. Enter 'a' to accept, 's' to show, 'e' to edit, or 'q' to quit."
                    );
                }
            }
        }
    }

    fn read(&self) -> Result<String> {
        fs::read_to_string(&self.file)
            .with_context(|| format!("Failed to read {}", self.file.display()))
    }

    /// Reports that the accepted change could not be applied, and what can be
    /// done about it.
    fn reject(&mut self, error: &anyhow::Error) {
        self.rejected = true;
        safe_eprintln!("Error: {error:#}");
        if error.is::<LiveDocDraftDiffers>() {
            self.closed_to_accept = true;
            self.say_accepting_is_closed();
            return;
        }
        let file = self.file.display();
        if matches!(
            error.downcast_ref::<AtlassianError>(),
            Some(AtlassianError::VersionConflict { .. })
        ) || error.is::<DraftMovedOn>()
            || error.is::<LiveDocMovedOn>()
            || error.is::<IssueChangedSinceRead>()
        {
            // The session is tied to the content it started from.
            safe_println!(
                "\nAccepting again cannot succeed. Quit, run `edit` again, and copy your changes \
                 from {file}"
            );
        } else {
            safe_println!(
                "\nYour changes were not applied. They are still in {file}: edit and accept \
                 again, or quit."
            );
        }
    }

    /// Reports that this session accepts nothing more, and where the edits are.
    fn say_accepting_is_closed(&self) {
        safe_println!(
            "\nThis session accepts nothing more: it is tied to the live doc as it was read, and \
             Confluence can publish what the doc's draft holds without a new version. \
             Quit, run `edit` again, and copy your changes from {}",
            self.file.display()
        );
    }

    /// The failure that ends a session whose accepted change was written
    /// without `missing`, keeping the file, which alone holds that.
    fn applied_in_part(&self, missing: &[String]) -> anyhow::Error {
        anyhow!(
            "Only part of the edit was applied: {}. The rest was written. The edited document is \
             kept in {}: to add what is missing, run `edit` again and copy it from there",
            missing.join("; "),
            self.file.display()
        )
    }

    /// Ends a session the user left without applying anything, keeping the file
    /// if it holds work that would otherwise be lost.
    fn leave(self, departure: Departure) -> Result<()> {
        // Going back to the original leaves nothing to lose.
        if departure != Departure::Unchanged {
            if self.rejected {
                return Err(anyhow!(
                    "The changes were not applied. The edited document is kept in {}",
                    self.file.display()
                ));
            }
            // Quitting discards the edits on purpose; running out of input does
            // not say what the user wanted, so edits that were not applied are
            // kept and the session fails, as at the other prompts.
            if departure == Departure::EndOfInput
                && self.read().map_or(true, |content| content != self.original)
            {
                return Err(anyhow!(
                    "Input ended before the changes were applied. The edited document is kept \
                     in {}",
                    self.file.display()
                ));
            }
            println!("Cancelled.");
        }
        self.discard();
        Ok(())
    }

    /// Deletes the temporary file.
    fn discard(self) {
        if let Err(err) = fs::remove_dir_all(&self.dir) {
            tracing::debug!("Failed to remove {}: {err}", self.dir.display());
        }
    }
}

/// Lets the user edit `original`, and applies the result with `apply`, which is
/// also given the file it was edited in, until it succeeds or the user leaves. A change that fails to apply is reported and
/// the menu shown again; leaving after that is an error. So is a change that is
/// applied only in part, which ends the session at once and keeps the file.
pub(crate) async fn edit_and_apply<F, Fut>(
    id: &str,
    original: String,
    read_line: &mut ReadLine<'_>,
    open_editor: &mut OpenEditor<'_>,
    mut apply: F,
) -> Result<()>
where
    F: FnMut(String, PathBuf) -> Fut + Send,
    Fut: Future<Output = Result<Applied>> + Send,
{
    let mut session = EditSession::create(id, original)?;
    loop {
        let choice = session
            .menu(read_line, open_editor)
            .with_context(|| format!("The document is kept in {}", session.file.display()))?;
        match choice {
            Choice::Accept(content) => match apply(content, session.file.clone()).await {
                Ok(Applied::Whole) => {
                    session.discard();
                    return Ok(());
                }
                // The menu is not shown again: the session is tied to the
                // content as it was before this write.
                Ok(Applied::InPart(missing)) => return Err(session.applied_in_part(&missing)),
                Err(err) => session.reject(&err),
            },
            Choice::Leave(departure) => return session.leave(departure),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const ORIGINAL: &str = "content\n";

    /// What a driven session did.
    struct Run {
        result: Result<()>,
        /// Documents handed to `apply`, in order.
        applied: Vec<String>,
        /// The session's file.
        file: PathBuf,
    }

    impl Run {
        /// The file's content, if it was kept; removes it.
        fn kept(&self) -> Option<String> {
            let content = fs::read_to_string(&self.file).ok();
            let _ = fs::remove_dir_all(self.file.parent().unwrap());
            content
        }
    }

    /// Runs a session over [`ORIGINAL`] answering the menu with `input`. Each
    /// use of the editor writes the next of `edits`; `apply` fails for as long
    /// as `outcomes` says to.
    async fn drive(input: &str, edits: &[&str], outcomes: &[Result<Applied, &str>]) -> Run {
        let mut input = input.as_bytes();
        let mut edits = edits.iter();
        let file = Mutex::new(PathBuf::new());
        let applied = Mutex::new(Vec::new());
        let mut outcomes = outcomes.iter();

        let result = edit_and_apply(
            "PROJ-1",
            ORIGINAL.to_string(),
            &mut |line| io::BufRead::read_line(&mut input, line),
            &mut |path| {
                path.clone_into(&mut file.lock().unwrap());
                fs::write(path, edits.next().expect("an edit to make"))?;
                Ok(())
            },
            |content, _| {
                applied.lock().unwrap().push(content);
                let outcome = outcomes
                    .next()
                    .expect("an apply outcome")
                    .clone()
                    .map_err(str::to_string);
                async move { outcome.map_err(|message| anyhow!(message)) }
            },
        )
        .await;

        Run {
            result,
            applied: applied.into_inner().unwrap(),
            file: file.into_inner().unwrap(),
        }
    }

    #[tokio::test]
    async fn an_applied_change_deletes_the_file() {
        let run = drive("e\na\n", &["changed\n"], &[Ok(Applied::Whole)]).await;
        run.result.as_ref().unwrap();
        assert_eq!(run.applied, ["changed\n"]);
        assert_eq!(run.kept(), None);
    }

    #[tokio::test]
    async fn a_failed_apply_returns_to_the_menu() {
        let run = drive(
            "e\na\ne\na\n",
            &["bad\n", "good\n"],
            &[Err("invalid"), Ok(Applied::Whole)],
        )
        .await;
        run.result.as_ref().unwrap();
        assert_eq!(run.applied, ["bad\n", "good\n"]);
        assert_eq!(run.kept(), None);
    }

    #[tokio::test]
    async fn leaving_after_a_failed_apply_keeps_the_file_and_fails() {
        for input in ["e\na\nq\n", "e\na\n"] {
            let run = drive(input, &["bad\n"], &[Err("invalid")]).await;
            let message = run.result.as_ref().unwrap_err().to_string();
            assert!(message.contains("were not applied"), "{message}");
            assert!(
                message.contains(&run.file.display().to_string()),
                "{message}"
            );
            assert_eq!(run.kept().as_deref(), Some("bad\n"), "{input:?}");
        }
    }

    #[tokio::test]
    async fn a_change_applied_in_part_keeps_the_file_and_fails_at_once() {
        // Issue rust-works/jiraiya#616. The answers left over are not read:
        // the session ends with the write.
        for outcomes in [
            vec![Ok(Applied::InPart(vec!["a".to_string(), "b".to_string()]))],
            vec![
                Err("invalid"),
                Ok(Applied::InPart(vec!["a".to_string(), "b".to_string()])),
            ],
        ] {
            let input = "e\na\n".repeat(outcomes.len()) + "q\n";
            let run = drive(&input, &["changed\n", "changed\n"], &outcomes).await;
            let message = run.result.as_ref().unwrap_err().to_string();
            assert_eq!(
                message,
                format!(
                    "Only part of the edit was applied: a; b. The rest was written. The edited \
                     document is kept in {}: to add what is missing, run `edit` again and copy it \
                     from there",
                    run.file.display()
                )
            );
            assert_eq!(run.applied.len(), outcomes.len());
            assert_eq!(run.kept().as_deref(), Some("changed\n"));
        }
    }

    #[test]
    fn a_change_without_anything_missing_is_applied_whole() {
        assert_eq!(Applied::without(Vec::new()), Applied::Whole);
        assert_eq!(
            Applied::without(vec!["a".to_string()]),
            Applied::InPart(vec!["a".to_string()])
        );
        // A loss that two checks both found is said once.
        let twice = ["b", "a", "b"].map(str::to_string).to_vec();
        assert_eq!(
            Applied::without(twice),
            Applied::InPart(vec!["b".to_string(), "a".to_string()])
        );
    }

    #[tokio::test]
    async fn restoring_the_original_after_a_failure_leaves_nothing_behind() {
        let run = drive("e\na\ne\na\n", &["bad\n", ORIGINAL], &[Err("invalid")]).await;
        run.result.as_ref().unwrap();
        assert_eq!(run.applied, ["bad\n"]);
        assert_eq!(run.kept(), None);
    }

    #[tokio::test]
    async fn end_of_input_applies_nothing_keeps_edits_and_fails() {
        // Issue #88: this ended with exit status 0.
        let run = drive("e\n", &["changed\n"], &[]).await;
        let message = run.result.as_ref().unwrap_err().to_string();
        assert!(message.contains("Input ended"), "{message}");
        assert!(
            message.contains(&run.file.display().to_string()),
            "{message}"
        );
        assert!(run.applied.is_empty());
        assert_eq!(run.kept().as_deref(), Some("changed\n"));
    }

    #[tokio::test]
    async fn quitting_discards_edits() {
        let run = drive("e\nq\n", &["changed\n"], &[]).await;
        run.result.as_ref().unwrap();
        assert!(run.applied.is_empty());
        assert_eq!(run.kept(), None);
    }

    #[tokio::test]
    async fn leaving_an_unedited_document_leaves_nothing_behind() {
        // The editor writes the original, only so the test learns the path.
        for input in ["e\nq\n", "e\n", "e\nwhat\ns\na\n"] {
            let run = drive(input, &[ORIGINAL], &[]).await;
            run.result.as_ref().unwrap();
            assert!(run.applied.is_empty(), "{input:?}");
            assert_eq!(run.kept(), None, "{input:?}");
        }
    }

    #[tokio::test]
    async fn an_unreadable_file_returns_to_the_menu() {
        let mut input: &[u8] = b"e\ns\na\ne\na\n";
        let applied = Mutex::new(Vec::new());
        let mut edits = 0;
        edit_and_apply(
            "PROJ-1",
            ORIGINAL.to_string(),
            &mut |line| io::BufRead::read_line(&mut input, line),
            &mut |path| {
                edits += 1;
                // Not UTF-8 the first time.
                let content: &[u8] = if edits == 1 { b"\xff" } else { b"fixed\n" };
                fs::write(path, content)?;
                Ok(())
            },
            |content, _| {
                applied.lock().unwrap().push(content);
                async { Ok(Applied::Whole) }
            },
        )
        .await
        .unwrap();
        assert_eq!(applied.into_inner().unwrap(), ["fixed\n"]);
    }

    #[tokio::test]
    async fn an_editor_failure_returns_to_the_menu() {
        let mut input: &[u8] = b"e\nq\n";
        edit_and_apply(
            "PROJ-1",
            ORIGINAL.to_string(),
            &mut |line| io::BufRead::read_line(&mut input, line),
            &mut |_| Err(anyhow!("no editor")),
            |_, _| async { Ok(Applied::Whole) },
        )
        .await
        .unwrap();
        assert!(input.is_empty());
    }

    #[tokio::test]
    async fn an_input_error_keeps_the_file() {
        let mut answers = 0;
        let file = Mutex::new(PathBuf::new());
        let err = edit_and_apply(
            "PROJ-1",
            ORIGINAL.to_string(),
            &mut |line| {
                answers += 1;
                if answers == 1 {
                    line.push_str("e\n");
                    Ok(2)
                } else {
                    Err(io::Error::from(io::ErrorKind::InvalidData))
                }
            },
            &mut |path| {
                path.clone_into(&mut file.lock().unwrap());
                fs::write(path, "changed\n")?;
                Ok(())
            },
            |_, _| async { Ok(Applied::Whole) },
        )
        .await
        .unwrap_err();
        let file = file.into_inner().unwrap();
        assert!(format!("{err:#}").contains(&file.display().to_string()));
        assert_eq!(fs::read_to_string(&file).unwrap(), "changed\n");
        fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_session_directory_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let session = EditSession::create("PROJ-1", ORIGINAL.to_string()).unwrap();
        let mode = fs::metadata(&session.dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        session.discard();
    }

    #[tokio::test]
    async fn a_live_doc_refusal_ends_accepting_and_keeps_the_file() {
        let mut input: &[u8] = b"e\na\na\ne\na\nq\n";
        let file = Mutex::new(PathBuf::new());
        let applied = Mutex::new(0);
        let err = edit_and_apply(
            "12345",
            ORIGINAL.to_string(),
            &mut |line| io::BufRead::read_line(&mut input, line),
            &mut |path| {
                path.clone_into(&mut file.lock().unwrap());
                fs::write(path, "changed\n")?;
                Ok(())
            },
            |_, _| {
                *applied.lock().unwrap() += 1;
                async { Err(LiveDocDraftDiffers("Refusing to write".to_string()).into()) }
            },
        )
        .await
        .unwrap_err()
        .to_string();

        // Neither accepting again nor after another edit applies anything.
        assert_eq!(*applied.lock().unwrap(), 1);
        assert!(err.starts_with("The changes were not applied"), "{err}");
        let file = file.into_inner().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "changed\n");
        fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_version_conflict_rejects_the_change_for_good() {
        let mut session = EditSession::create("12345", ORIGINAL.to_string()).unwrap();
        let conflict = AtlassianError::VersionConflict {
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
            page_id: "12345".to_string(),
            based_on: 1,
            current: Some(2),
        };

        session.reject(&conflict.into());

        assert!(session.rejected);
        session.discard();
    }

    #[tokio::test]
    async fn a_live_doc_that_moved_on_cannot_be_accepted_again() {
        let mut session = EditSession::create("12345", ORIGINAL.to_string()).unwrap();
        session.reject(&crate::atlassian::recheck::LiveDocMovedOn("Refusing".to_string()).into());
        assert!(session.rejected);
        // Accepting is not closed: the refusal alone says it cannot succeed.
        assert!(!session.closed_to_accept);
        session.discard();
    }
}
