//! Focused verification and reviewer-specific audit views.

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::cli::commands::helpers::{ensure_initialized, open_services};
use crate::output::{Formatter, OutputFormat};
use seal_core::anchor::{AnchorLocation, AnchorLocator, AnchorStatus};
use seal_core::events::get_agent_identity;
use seal_core::projection::review_history::{
    HistoricalThread, HistoryComment, ReviewHistory, ThreadIds,
};
use seal_core::scm::{git_diff_changed_paths, ScmRepo};
use seal_core::sealignore::{AllFilesIgnoredError, SealIgnore};

pub fn run_capabilities(format: OutputFormat) -> Result<()> {
    Formatter::new(format).print(&serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": { "focused_rereview": 1 },
    }))
}

pub fn run_rounds(
    root: &Path,
    review_id: &str,
    reviewer: &str,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(root)?;
    let reviewer = get_agent_identity(Some(reviewer))?;
    let services = open_services(root)?;
    let history = services.reviews().history(review_id, Some(&reviewer));
    let history_error = history.as_ref().err().map(|error| format!("{error:#}"));
    let history = history.ok();
    let complete = history.as_ref().is_some_and(|history| {
        history
            .rounds
            .iter()
            .all(|round| round.target_commit.is_some() && round.blocking_threads.is_some())
    });
    if matches!(format, OutputFormat::Json) {
        return Formatter::new(format).print(&serde_json::json!({
            "review_id": review_id,
            "reviewer": reviewer,
            "next_round": history.as_ref().map(ReviewHistory::next_round),
            "rounds": history.as_ref().map(|h| &h.rounds),
            "history_complete": history.is_some(),
            "complete": complete,
            "history_error": history_error,
        }));
    }

    if let Some(history) = history {
        println!(
            "{review_id} · {reviewer} · next round {}",
            history.next_round()
        );
        for round in history.rounds {
            println!(
                "  #{} {} at {} · blockers: {}",
                round.round,
                round.vote,
                round.target_commit.as_deref().unwrap_or("unknown"),
                ids_text(round.blocking_threads.as_ref()),
            );
            println!(
                "    new: {}; carried: {}; resolved: {}; reopened: {}",
                ids_text(round.new.as_ref()),
                ids_text(round.carried.as_ref()),
                ids_text(round.resolved.as_ref()),
                ids_text(round.reopened.as_ref()),
            );
        }
    } else if let Some(error) = history_error {
        println!("{review_id} · {reviewer} · history unavailable: {error}");
    }
    Ok(())
}

fn ids_text(ids: Option<&ThreadIds>) -> String {
    match ids {
        None => "unknown".to_string(),
        Some(links) if links.ids.is_empty() => "0".to_string(),
        Some(links) => format!("{} ({})", links.count, links.ids.join(", ")),
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    FullReview,
    SinceLastVote,
}

impl Scope {
    const fn label(self) -> &'static str {
        match self {
            Self::FullReview => "full review",
            Self::SinceLastVote => "since last vote",
        }
    }
}

const fn scope_for(history: &ReviewHistory) -> Scope {
    if history.rounds.is_empty() {
        Scope::FullReview
    } else {
        Scope::SinceLastVote
    }
}

#[derive(Serialize)]
struct ScopedDiff {
    from_commit: String,
    to_commit: String,
    ignored_count: usize,
    patch: String,
}

fn scoped_diff(
    root: &Path,
    scm: &dyn ScmRepo,
    history: &ReviewHistory,
    target: &str,
) -> Result<ScopedDiff> {
    let base = if let Some(previous) = history.rounds.last() {
        let voted_commit = previous
            .target_commit
            .as_deref()
            .context("Previous vote has no recorded target commit")?;
        scm.commit_for_anchor(voted_commit)
            .with_context(|| format!("Previous vote target {voted_commit} is unavailable"))?
    } else {
        // A persisted Git base can also be the empty tree for a root commit.
        // Pass it to diff directly instead of trying to resolve it as a commit.
        history
            .review
            .base_commit
            .clone()
            .context("Review has no persisted base commit")?
    };
    let patch = scm
        .diff_git(&base, target)
        .with_context(|| format!("Cannot diff {base}..{target} with the available SCM objects"))?;
    let ignore = SealIgnore::load(root);
    let (visible, ignored_count) = ignore.filter_files(git_diff_changed_paths(&patch));
    if visible.is_empty() && ignored_count > 0 {
        return Err(AllFilesIgnoredError {
            ignored_count,
            has_sealignore: SealIgnore::has_sealignore_file(root),
        }
        .into());
    }
    Ok(ScopedDiff {
        from_commit: base,
        to_commit: target.to_string(),
        ignored_count,
        patch: ignore.filter_diff(&patch),
    })
}

pub fn run_incremental_diff(
    root: &Path,
    scm: &dyn ScmRepo,
    review_id: &str,
    reviewer: &str,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(root)?;
    let reviewer = get_agent_identity(Some(reviewer))?;
    let services = open_services(root)?;
    let result = (|| -> Result<_> {
        let history = services.reviews().history(review_id, Some(&reviewer))?;
        let target = history.target_commit(scm)?;
        let diff = scoped_diff(root, scm, &history, &target)?;
        Ok((scope_for(&history), diff))
    })();
    let (scope, diff) = match result {
        Ok(value) => value,
        Err(error) => bail!("{error:#}\nTo inspect the full review explicitly, run `seal diff {review_id}` after verifying or recovering its range."),
    };
    if matches!(format, OutputFormat::Json) {
        return Formatter::new(format).print(&serde_json::json!({
            "review_id": review_id,
            "reviewer": reviewer,
            "scope": scope,
            "base_commit": diff.from_commit,
            "target_commit": diff.to_commit,
            "ignored_count": diff.ignored_count,
            "diff": diff.patch,
        }));
    }
    println!(
        "{review_id} · {reviewer} · {} · {}..{}",
        scope.label(),
        diff.from_commit,
        diff.to_commit
    );
    if diff.ignored_count > 0 {
        println!(
            "Ignored {} changed file(s) via .sealignore",
            diff.ignored_count
        );
    }
    print!("{}", diff.patch);
    Ok(())
}

#[derive(Serialize)]
struct Blocker<'a> {
    #[serde(flatten)]
    thread: &'a HistoricalThread,
    finding_comment: Option<&'a HistoryComment>,
    author_responses: Vec<&'a HistoryComment>,
    location: Option<AnchorLocation>,
    outdated: Option<bool>,
}

#[derive(Serialize)]
struct Missing {
    kind: &'static str,
    detail: String,
}

pub fn run_verify(
    root: &Path,
    scm: &dyn ScmRepo,
    review_id: &str,
    reviewer: &str,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(root)?;
    let reviewer = get_agent_identity(Some(reviewer))?;
    let services = open_services(root)?;
    let mut missing = Vec::new();
    let history = match services.reviews().history(review_id, Some(&reviewer)) {
        Ok(history) => Some(history),
        Err(error) => {
            missing.push(Missing {
                kind: "history",
                detail: format!("{error:#}"),
            });
            None
        }
    };
    let scope = history.as_ref().map(scope_for);
    let previous = history.as_ref().and_then(|h| h.rounds.last());
    let next_round = history.as_ref().map(ReviewHistory::next_round);
    let target = history.as_ref().and_then(|h| match h.target_commit(scm) {
        Ok(target) => Some(target),
        Err(error) => {
            missing.push(Missing {
                kind: "current_target",
                detail: format!("{error:#}"),
            });
            None
        }
    });
    let diff = if let (Some(history), Some(target)) = (&history, &target) {
        match scoped_diff(root, scm, history, target) {
            Ok(diff) => Some(diff),
            Err(error) => {
                missing.push(Missing {
                    kind: "diff",
                    detail: format!("{error:#}"),
                });
                None
            }
        }
    } else {
        None
    };

    let mut locator = AnchorLocator::new(scm);
    let blockers = history.as_ref().and_then(|h| {
        let Some(vote) = previous else {
            return Some(Vec::new());
        };
        let Some(links) = &vote.blocking_threads else {
            missing.push(Missing {
                kind: "blocker_links",
                detail: "Previous BLOCK did not record thread IDs".to_string(),
            });
            return None;
        };
        Some(
            links
                .ids
                .iter()
                .map(|id| {
                    let thread = &h.threads[id];
                    let finding_comment = thread.initial_comment();
                    if thread.finding.is_some() && finding_comment.is_none() {
                        missing.push(Missing {
                            kind: "finding_comment",
                            detail: format!("Missing the original comment for {id}"),
                        });
                    }
                    let location = target.as_ref().map(|target| {
                        locator.locate(
                            &thread.file_path,
                            thread.selection_start,
                            thread.selection_end,
                            &thread.anchor_commit,
                            target,
                        )
                    });
                    if let Some(location) = &location {
                        if location.status == AnchorStatus::Unknown {
                            missing.push(Missing {
                                kind: "anchor_location",
                                detail: format!(
                                    "{id}: {}",
                                    location.reason.as_deref().unwrap_or("cannot map anchor")
                                ),
                            });
                        }
                    }
                    Blocker {
                        thread,
                        finding_comment,
                        author_responses: h.author_responses(thread),
                        outdated: location.as_ref().map(AnchorLocation::is_outdated),
                        location,
                    }
                })
                .collect(),
        )
    });
    let fallback = (diff.is_none() || blockers.is_none()).then(|| format!("seal diff {review_id}"));
    if matches!(format, OutputFormat::Json) {
        return Formatter::new(format).print(&serde_json::json!({
            "review_id": review_id,
            "reviewer": reviewer,
            "scope": scope,
            "next_round": next_round,
            "current_target": target,
            "persisted_base": history.as_ref().and_then(|h| h.review.base_commit.as_ref()),
            "previous_vote": previous,
            "prior_blockers": blockers,
            "diff": diff,
            "history_complete": history.is_some(),
            "complete": missing.is_empty(),
            "missing": missing,
            "fallback_command": fallback,
        }));
    }

    println!(
        "{review_id} · {reviewer} · next round {}",
        next_round.map_or_else(|| "unknown".to_string(), |n| n.to_string())
    );
    if let Some(vote) = previous {
        println!(
            "  Previous vote: {} at {}",
            vote.vote,
            vote.target_commit.as_deref().unwrap_or("unknown")
        );
        if let Some(reason) = &vote.reason {
            println!("  Reason: {reason}");
        }
    }
    if let Some(blockers) = blockers {
        for blocker in blockers {
            let thread = blocker.thread;
            let location = blocker
                .location
                .as_ref()
                .map_or_else(|| "unknown".to_string(), AnchorLocation::drift_label);
            println!(
                "  {} · {:?} · {}:{} ({location})",
                thread.thread_id, thread.disposition, thread.file_path, thread.selection_start
            );
            if let Some(comment) = blocker.finding_comment {
                println!("    {}: {}", comment.author, comment.body);
            }
            if let Some(change) = thread.changes.last() {
                if let Some(reason) = &change.reason {
                    println!("    Disposition reason: {reason}");
                }
                if let Some(reference) = &change.reference {
                    println!("    Follow-up: {reference}");
                }
            }
            for comment in blocker.author_responses {
                println!("    {}: {}", comment.author, comment.body);
            }
        }
    }
    for item in missing {
        println!("  Missing {}: {}", item.kind, item.detail);
    }
    if let Some(command) = fallback {
        println!("  Explicit full-range fallback (verify the range first): {command}");
    }
    if let (Some(scope), Some(diff)) = (scope, diff) {
        println!(
            "  Diff ({}) {}..{}",
            scope.label(),
            diff.from_commit,
            diff.to_commit
        );
        if diff.ignored_count > 0 {
            println!(
                "  Ignored {} changed file(s) via .sealignore",
                diff.ignored_count
            );
        }
        print!("{}", diff.patch);
    }
    Ok(())
}
