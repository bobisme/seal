//! Implementation of `seal reviews` subcommands.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use std::path::Path;

use crate::cli::commands::helpers::{ensure_initialized, open_services};
use crate::output::{Formatter, OutputFormat};
use seal_core::anchor::{AnchorLocation, AnchorLocator, AnchorStatus};
use seal_core::events::VoteType;
use seal_core::projection::{ReviewDetail, ThreadSummary};
use seal_core::range::{
    approval_coverage, approval_coverage_at, resolve_new_review_base, resolve_review_range,
    resolve_target_commit, ApprovalCoverage, StaleReason,
};
use seal_core::scm::{git_diff_section_path, ScmKind, ScmRepo};
use seal_core::sealignore::{AllFilesIgnoredError, SealIgnore};

/// Shorten a commit hash for display. Non-hash revisions pass through.
fn short_commit(commit: &str) -> &str {
    if commit.len() > 12 && commit.chars().all(|c| c.is_ascii_hexdigit()) {
        &commit[..12]
    } else {
        commit
    }
}

/// Build the message shown when an approval no longer covers the code.
fn stale_approval_message(
    review_id: &str,
    coverage: &ApprovalCoverage,
    reason: &StaleReason,
) -> String {
    let detail = match reason {
        StaleReason::NoApprovedCommit => {
            "The approval records no commit, so it cannot be checked against the current code."
                .to_string()
        }
        StaleReason::CommitsAdded => {
            let approved = coverage.approved_commit.as_deref().unwrap_or("unknown");
            let count = match coverage.uncovered_commits {
                Some(1) => " (1 commit)".to_string(),
                Some(n) => format!(" ({n} commits)"),
                None => String::new(),
            };
            format!(
                "Approved at:  {}\n  Target now:   {}{}",
                short_commit(approved),
                short_commit(&coverage.current_target),
                count
            )
        }
    };

    format!(
        "Cannot merge {review_id}: the approval does not cover the current code.\n  {detail}\n\n  To fix: if the review does not show the new commits yet, run\n  'seal reviews retarget {review_id}' first. Then ask a reviewer to vote\n  again with 'seal lgtm {review_id}', or merge anyway with\n  --allow-stale-approval. If the approved code already landed through a\n  merge commit, record the approved commit with '--commit <approved-commit>'."
    )
}

/// Parse a --since value into a `DateTime`.
/// Supports:
/// - ISO 8601 timestamps: "2026-01-27T23:00:00Z"
/// - Relative durations: "1h", "2d", "30m", "1w"
pub fn parse_since(value: &str) -> Result<DateTime<Utc>> {
    // Try ISO 8601 first
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Ok(dt.with_timezone(&Utc));
    }

    // Try relative duration
    let value = value.trim().to_lowercase();
    if let Some(num_str) = value.strip_suffix('h') {
        let hours = parse_positive_duration(num_str, "hours")?;
        return Ok(Utc::now() - Duration::hours(hours));
    }
    if let Some(num_str) = value.strip_suffix('d') {
        let days = parse_positive_duration(num_str, "days")?;
        return Ok(Utc::now() - Duration::days(days));
    }
    if let Some(num_str) = value.strip_suffix('m') {
        let mins = parse_positive_duration(num_str, "minutes")?;
        return Ok(Utc::now() - Duration::minutes(mins));
    }
    if let Some(num_str) = value.strip_suffix('w') {
        let weeks = parse_positive_duration(num_str, "weeks")?;
        return Ok(Utc::now() - Duration::weeks(weeks));
    }

    bail!(
        "Invalid --since format. Use ISO 8601 (2026-01-27T23:00:00Z) or relative (1h, 2d, 30m, 1w)"
    )
}

fn parse_positive_duration(value: &str, unit: &str) -> Result<i64> {
    let amount: i64 = value.parse().with_context(|| format!("Invalid {unit}"))?;
    if amount <= 0 {
        bail!("Relative --since duration must be positive");
    }
    Ok(amount)
}

/// Create a new review for the current jj change.
///
/// # Arguments
/// * `seal_root` - Path to main repo (where .seal/ lives)
/// * `workspace_root` - Path to current workspace (for jj @ resolution)
#[tracing::instrument(skip(seal_root, scm, format, description, reviewers), fields(title = %title))]
pub fn run_reviews_create(
    seal_root: &Path,
    scm: &dyn ScmRepo,
    title: String,
    description: Option<String>,
    reviewers: Option<String>,
    author: Option<&str>,
    base: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(seal_root)?;

    let change_id = scm
        .current_anchor()
        .context("Failed to get current SCM anchor")?;
    let commit_id = scm
        .current_commit()
        .context("Failed to get current commit")?;

    // Resolve the base of the reviewed range. An explicit --base wins;
    // otherwise seal discovers where this branch or workspace forked, so a
    // feature with several commits is reviewed whole instead of tip-only.
    let base_commit = resolve_new_review_base(scm, &commit_id, base)?;
    let commit_count = scm
        .count_commits_between(&base_commit, &commit_id)
        .unwrap_or(None);

    // Check if there are any non-ignored files to review
    let all_files = scm.changed_files_between(&base_commit, &commit_id)?;
    let sealignore = SealIgnore::load(seal_root);
    let (reviewable_files, ignored_count) = sealignore.filter_files(all_files);

    if reviewable_files.is_empty() {
        if ignored_count > 0 {
            // All files were ignored
            return Err(AllFilesIgnoredError {
                ignored_count,
                has_sealignore: SealIgnore::has_sealignore_file(seal_root),
            }
            .into());
        }
        // No files changed at all
        bail!(
            "No files changed in {base_commit}..{commit_id}. Nothing to review.\n  To fix: commit your work, or pass --base <rev> to widen the range."
        );
    }

    // Parse reviewers before creating the review
    let reviewer_list: Option<Vec<String>> = reviewers.map(|r| {
        r.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    });

    // Use core service to create the review (handles event construction + log append)
    let services = open_services(seal_root)?;
    let review_id = services.reviews().create(
        scm,
        title.clone(),
        description,
        reviewer_list.clone(),
        author,
        Some(base_commit.clone()),
    )?;

    // Resolve author for output (same logic the service uses internally)
    let author_str = seal_core::events::get_agent_identity(author)?;

    // Output the result
    let scm_anchor = change_id.clone();
    let mut result = serde_json::json!({
        "review_id": review_id,
        "jj_change_id": change_id,
        "scm_kind": scm.kind().as_str(),
        "scm_anchor": scm_anchor,
        "initial_commit": commit_id,
        "base_commit": base_commit,
        "target_commit": commit_id,
        "commit_count": commit_count,
        "title": title,
        "author": author_str,
    });
    if let Some(ref reviewers) = reviewer_list {
        result["reviewers"] = serde_json::json!(reviewers);
    }

    let formatter = Formatter::new(format);
    formatter.print(&result)?;

    // Add next steps for non-JSON formats (agents need guidance on what to do next)
    if format != OutputFormat::Json {
        println!();
        println!(
            "Range: {}..{}{}",
            short_commit(&base_commit),
            short_commit(&commit_id),
            match commit_count {
                Some(1) => " (1 commit)".to_string(),
                Some(n) => format!(" ({n} commits)"),
                None => String::new(),
            }
        );
        if commit_count.is_some_and(|n| n > 1) {
            let tip_parent = match scm.kind() {
                ScmKind::Jj => format!("{commit_id}-"),
                ScmKind::Git => format!("{commit_id}~1"),
            };
            println!("  To review only the last commit: --base {tip_parent}");
        }
        println!();
        println!("Next:");
        if reviewer_list.is_none() {
            println!("  seal reviews request {review_id} --reviewers <name>");
        }
        println!("  seal comment {review_id} --file <path> --line <n> \"feedback\"");
        println!("  seal review {review_id}");
    }

    Ok(())
}

/// List reviews with optional filters.
pub fn run_reviews_list(
    seal_root: &Path,
    status: Option<&str>,
    author: Option<&str>,
    needs_reviewer: Option<&str>,
    has_unresolved: bool,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(seal_root)?;

    let services = open_services(seal_root)?;
    let reviews =
        services
            .reviews()
            .list_filtered(status, author, needs_reviewer, has_unresolved)?;

    // Build context-aware empty message
    let empty_msg = if needs_reviewer.is_some() {
        "No reviews need your attention"
    } else if has_unresolved {
        "No reviews have unresolved threads"
    } else if status.is_some() || author.is_some() {
        "No reviews match the filters"
    } else {
        "No reviews yet"
    };

    let formatter = Formatter::new(format);
    formatter.print_list(
        &reviews,
        empty_msg,
        "reviews",
        &["seal reviews show <id>", "seal lgtm <id> -m \"...\""],
    )?;

    Ok(())
}

/// Show details for a specific review.
pub fn run_reviews_show(repo_root: &Path, review_id: &str, format: OutputFormat) -> Result<()> {
    use crate::cli::commands::helpers::get_review;

    ensure_initialized(repo_root)?;

    let review = get_review(repo_root, review_id)?;

    let formatter = Formatter::new(format);
    formatter.print(&review)?;

    Ok(())
}

/// Request reviewers for a review.
#[tracing::instrument(skip(repo_root, scm, format))]
pub fn run_reviews_request(
    repo_root: &Path,
    scm: &dyn ScmRepo,
    review_id: &str,
    reviewers: &str,
    author: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(repo_root)?;

    let reviewer_list: Vec<String> = reviewers
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    if reviewer_list.is_empty() {
        bail!("No reviewers specified");
    }

    let services = open_services(repo_root)?;

    // A re-request usually follows new commits. Say plainly that the standing
    // approval no longer covers them, so nobody merges on a stale vote.
    let review = services.reviews().get(review_id)?;
    let coverage = approval_coverage(scm, &review);

    services
        .reviews()
        .request_reviewers(review_id, reviewer_list.clone(), author)?;

    let mut result = serde_json::json!({
        "review_id": review_id,
        "reviewers": reviewer_list,
    });
    if let Some(coverage) = &coverage {
        result["approval_stale"] = serde_json::json!(coverage.is_stale());
        result["approved_commit"] = serde_json::json!(coverage.approved_commit);
        result["target_commit"] = serde_json::json!(coverage.current_target);
        result["uncovered_commits"] = serde_json::json!(coverage.uncovered_commits);
        result["exempt_commits"] = serde_json::json!(coverage.exempt_commits);
    }

    let formatter = Formatter::new(format);
    formatter.print(&result)?;

    if format != OutputFormat::Json {
        if let Some(coverage) = &coverage {
            if coverage.is_stale() {
                println!();
                println!(
                    "Warning: this review is still marked approved, but the approval does not"
                );
                println!("cover the current code. seal will refuse to mark it merged until a");
                println!("reviewer votes again.");
            }
        }
    }

    Ok(())
}

/// Move an existing review to the current workspace target.
#[tracing::instrument(skip(repo_root, scm, format))]
pub fn run_reviews_retarget(
    repo_root: &Path,
    scm: &dyn ScmRepo,
    review_id: &str,
    base: Option<&str>,
    author: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(repo_root)?;

    let services = open_services(repo_root)?;
    let retargeted = services.reviews().retarget(scm, review_id, author, base)?;

    let mut result = serde_json::json!({
        "review_id": retargeted.review_id,
        "status": "open",
        "old_scm_anchor": retargeted.old_scm_anchor,
        "new_scm_anchor": retargeted.new_scm_anchor,
        "old_target_commit": retargeted.old_target_commit,
        "target_commit": retargeted.new_target_commit,
        "approval_reset": retargeted.approval_reset,
        "cleared_votes": retargeted.cleared_votes,
        "base_commit": retargeted.new_base_commit,
        "base_changed": retargeted.base_changed,
        "next_steps": [
            format!("seal reviews request {review_id} --reviewers <name>"),
            format!("Ask each reviewer to inspect the new target and run 'seal lgtm {review_id}'"),
        ],
    });
    if retargeted.base_changed {
        if let Some(object) = result.as_object_mut() {
            object.insert(
                "old_base_commit".to_string(),
                serde_json::json!(retargeted.old_base_commit),
            );
            object.insert(
                "new_base_commit".to_string(),
                serde_json::json!(retargeted.new_base_commit),
            );
        }
    }

    let formatter = Formatter::new(format);
    formatter.print(&result)?;

    Ok(())
}

/// Approve a review.
pub fn run_reviews_approve(
    repo_root: &Path,
    scm: &dyn ScmRepo,
    review_id: &str,
    author: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(repo_root)?;

    let services = open_services(repo_root)?;

    // Verify review exists locally and is open
    let review = services.reviews().get(review_id)?;
    if review.status != "open" {
        bail!(
            "Cannot approve review with status '{}': {}",
            review.status,
            review_id
        );
    }

    // Record what is being approved, so a later commit reads as unreviewed.
    let approved_commit = resolve_target_commit(scm, &review);
    services
        .reviews()
        .approve(review_id, author, Some(approved_commit.clone()))?;

    let result = serde_json::json!({
        "review_id": review_id,
        "status": "approved",
        "approved_commit": approved_commit,
    });

    let formatter = Formatter::new(format);
    formatter.print(&result)?;

    Ok(())
}

/// Abandon a review.
pub fn run_reviews_abandon(
    repo_root: &Path,
    review_id: &str,
    reason: Option<String>,
    author: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(repo_root)?;

    let services = open_services(repo_root)?;

    // Verify review exists locally and is not already abandoned/merged
    let review = services.reviews().get(review_id)?;
    if review.status == "abandoned" {
        bail!("Review is already abandoned: {review_id}");
    }
    if review.status == "merged" {
        bail!("Cannot abandon merged review: {review_id}");
    }

    services
        .reviews()
        .abandon(review_id, reason.clone(), author)?;

    let result = serde_json::json!({
        "review_id": review_id,
        "status": "abandoned",
        "reason": reason,
    });

    let formatter = Formatter::new(format);
    formatter.print(&result)?;

    Ok(())
}

/// Mark a review as merged.
///
/// # Arguments
/// * `seal_root` - Path to main repo (where .seal/ lives)
/// * `workspace_root` - Path to current workspace (for jj @ resolution)
/// * `self_approve` - If true, auto-approve open reviews before merging
/// * `allow_stale` - If true, merge even when the approval predates the code
pub fn run_reviews_merge(
    seal_root: &Path,
    scm: &dyn ScmRepo,
    review_id: &str,
    commit: Option<String>,
    self_approve: bool,
    allow_stale: bool,
    author: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(seal_root)?;

    let services = open_services(seal_root)?;

    // Verify review exists locally (need to write to its log)
    let review = services.reviews().get(review_id)?;
    if review.status == "merged" {
        bail!("Review is already merged: {review_id}");
    }
    if review.status == "abandoned" {
        bail!("Cannot merge abandoned review: {review_id}");
    }
    if review.status == "open" && !self_approve {
        bail!(
            "Cannot merge unapproved review: {review_id}. Approve it first, or use --self-approve."
        );
    }

    // The commit this merge records. It is resolved before any check, because
    // the approval gate must check exactly this commit: checking the anchored
    // review target instead lets a detached HEAD or a `jj new` merge code
    // committed after the LGTM (bn-2ypz).
    let final_commit = match commit {
        Some(rev) => scm.commit_for_anchor(&rev).with_context(|| {
            format!(
                "Failed to resolve --commit {rev}\n  To fix: pass a revision this repository knows, such as a commit hash or HEAD"
            )
        })?,
        None => scm
            .current_commit()
            .context("Failed to get current commit for merge")?,
    };

    if review.status == "open" && self_approve {
        // Auto-approve the review first, against the commit being merged.
        services
            .reviews()
            .approve(review_id, author, Some(final_commit.clone()))?;
    }

    // Re-open the database to get fresh state after any approval
    let services = open_services(seal_root)?;

    // Refuse to merge code the approval does not cover. Without this an author
    // can approve, commit more, and merge the new work unreviewed.
    //
    // Only proven uncovered commits block the merge. A review approved before
    // seal recorded approved commits carries no evidence either way, so it
    // warns instead: blocking every in-flight review on upgrade would punish
    // teams for a gap they did not create.
    let review = services.reviews().get(review_id)?;
    let coverage = approval_coverage_at(scm, &review, &final_commit);
    if let Some(coverage) = &coverage {
        match coverage.stale_reason.as_ref() {
            Some(StaleReason::CommitsAdded) if !allow_stale => {
                bail!(
                    "{}",
                    stale_approval_message(review_id, coverage, &StaleReason::CommitsAdded)
                );
            }
            Some(StaleReason::NoApprovedCommit) => {
                eprintln!(
                    "Warning: {review_id} was approved before seal recorded approved commits."
                );
                eprintln!("  Nothing proves the approval covers the code being merged.");
            }
            _ => {}
        }
    }

    // Check for blocking votes (not yet in service layer, use db directly)
    if services.db().has_blocking_votes(review_id)? {
        let votes = services.db().get_votes(review_id)?;
        let blockers: Vec<_> = votes
            .iter()
            .filter(|v| v.vote == "block")
            .map(|v| {
                if let Some(reason) = &v.reason {
                    format!("  - {} ({})", v.reviewer, reason)
                } else {
                    format!("  - {}", v.reviewer)
                }
            })
            .collect();

        bail!(
            "Cannot merge review with blocking votes:\n{}\n\nReviewers must change their vote with 'seal --agent <their-name> lgtm {}' before merging.",
            blockers.join("\n"),
            review_id
        );
    }

    services
        .reviews()
        .mark_merged(review_id, final_commit.clone(), author)?;

    let result = serde_json::json!({
        "review_id": review_id,
        "status": "merged",
        "final_commit": final_commit,
    });

    let formatter = Formatter::new(format);
    formatter.print(&result)?;

    Ok(())
}

/// Vote LGTM on a review.
#[tracing::instrument(skip(repo_root, scm, format, message))]
pub fn run_lgtm(
    repo_root: &Path,
    scm: &dyn ScmRepo,
    review_id: &str,
    message: Option<String>,
    author: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    run_vote(
        repo_root,
        scm,
        review_id,
        VoteType::Lgtm,
        message,
        None,
        author,
        format,
    )
}

/// Block a review (request changes).
#[tracing::instrument(skip(repo_root, scm, format, reason))]
pub fn run_block(
    repo_root: &Path,
    scm: &dyn ScmRepo,
    review_id: &str,
    reason: String,
    threads: Option<Vec<String>>,
    author: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    run_vote(
        repo_root,
        scm,
        review_id,
        VoteType::Block,
        Some(reason),
        threads,
        author,
        format,
    )
}

/// Internal vote handler.
fn run_vote(
    repo_root: &Path,
    scm: &dyn ScmRepo,
    review_id: &str,
    vote: VoteType,
    reason: Option<String>,
    threads: Option<Vec<String>>,
    author: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    ensure_initialized(repo_root)?;

    let services = open_services(repo_root)?;

    // Verify review exists locally and is open or approved (approved reviews can still
    // receive votes, e.g., to change a block to lgtm after issues are fixed)
    let review = services.reviews().get(review_id)?;
    if review.status == "merged" {
        bail!("Cannot vote on merged review: {review_id}");
    }
    if review.status == "abandoned" {
        bail!("Cannot vote on abandoned review: {review_id}");
    }
    let review_status = review.status.clone();

    // Resolve author identity for output and auto-approve check
    let author_str = seal_core::events::get_agent_identity(author)?;

    // Record the code this vote applied to: the anchored review target,
    // which is what `seal diff` shows the reviewer. Commits on top of it in
    // this workspace were not shown, so the vote does not cover them; the
    // author runs `seal reviews retarget` to bring them into the review.
    let (vote_id, voted_commit) = if let Some(ids) = &threads {
        let target = scm.commit_for_anchor(&review.scm_anchor)?;
        let reason = reason.clone().context("A BLOCK requires a reason")?;
        let vote_id = services.reviews().block_with_threads(
            scm,
            review_id,
            reason,
            author,
            &target,
            ids.clone(),
        )?;
        (vote_id, target)
    } else {
        let target = resolve_target_commit(scm, &review);
        let vote_id = services.reviews().record_vote(
            review_id,
            vote,
            reason.clone(),
            author,
            Some(target.clone()),
        )?;
        (vote_id, target)
    };

    // Auto-approve on LGTM when the review is open, and re-approve when it is
    // already approved against older code. Without the second case a stale
    // approval could never be refreshed and the review could never merge.
    let refreshes_stale_approval = review_status == "approved"
        && approval_coverage(scm, &review).is_some_and(|c| c.is_stale());
    let auto_approved =
        if vote == VoteType::Lgtm && (review_status == "open" || refreshes_stale_approval) {
            // Re-sync to see our newly recorded vote
            let services = open_services(repo_root)?;
            let has_blocks = services
                .db()
                .has_blocking_votes_from_others(review_id, &author_str)?;
            if has_blocks {
                false
            } else {
                // Auto-approve the review against the commit just voted on.
                services
                    .reviews()
                    .approve(review_id, author, Some(voted_commit.clone()))?;
                true
            }
        } else {
            false
        };

    let mut result = serde_json::json!({
        "review_id": review_id,
        "vote": vote.to_string(),
        "reason": reason,
        "voter": author_str,
        "voted_commit": voted_commit,
        "vote_id": vote_id,
        "blocking_threads": if vote == VoteType::Lgtm { Some(Vec::new()) } else { threads },
    });
    if auto_approved {
        result["auto_approved"] = serde_json::json!(true);
    }

    let formatter = Formatter::new(format);
    formatter.print(&result)?;

    Ok(())
}

/// Show full review with all threads and comments.
///
/// # Arguments
/// * `seal_root` - Path to main repo (where .seal/ lives)
/// * `workspace_root` - Path to current workspace (for jj @ resolution)
/// * `since` - Optional filter to only show activity after this time
#[tracing::instrument(skip(seal_root, scm, format))]
pub fn run_review(
    seal_root: &Path,
    scm: &dyn ScmRepo,
    review_id: &str,
    context_lines: u32,
    since: Option<DateTime<Utc>>,
    include_diffs: bool,
    format: OutputFormat,
) -> Result<()> {
    use seal_core::jj::context::{extract_context, format_context};

    ensure_initialized(seal_root)?;

    let services = open_services(seal_root)?;
    let review = services.reviews().get(review_id)?;

    // For JSON output, build a complete structure
    if matches!(format, OutputFormat::Json) {
        let threads = services.threads().list(review_id, None, None)?;
        let mut threads_with_comments = Vec::new();

        // Determine commit for context (same logic as text/pretty output)
        let commit_ref = resolve_target_commit(scm, &review);
        let mut locator = AnchorLocator::new(scm);

        // Pre-fetch file contents for all thread files (one show_file per unique file)
        let mut file_cache: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        if context_lines > 0 || include_diffs {
            for thread in &threads {
                if !file_cache.contains_key(&thread.file_path) {
                    if let Ok(contents) = scm.show_file(&commit_ref, &thread.file_path) {
                        file_cache.insert(thread.file_path.clone(), contents);
                    }
                }
            }
        }

        for thread in &threads {
            let comments = services.comments().list(&thread.thread_id)?;
            // Filter comments by since if provided
            let filtered_comments: Vec<_> = if let Some(since_dt) = since {
                comments
                    .into_iter()
                    .filter(|c| {
                        DateTime::parse_from_rfc3339(&c.created_at)
                            .map_or(true, |dt| dt.with_timezone(&Utc) >= since_dt)
                    })
                    .collect()
            } else {
                comments
            };

            // Skip threads with no activity since the cutoff
            if since.is_some() && filtered_comments.is_empty() {
                continue;
            }

            // Show the thread's lines where they are in the target. An
            // outdated thread shows the code it was written against instead.
            let location = locate_thread(&mut locator, thread, &commit_ref);
            let source = context_source(thread, &location, &commit_ref);
            let context_value = match &source {
                Some((commit, start, end)) if context_lines > 0 => {
                    let contents = if *commit == commit_ref {
                        file_cache.get(&thread.file_path).cloned()
                    } else {
                        scm.show_file(commit, &thread.file_path).ok()
                    };
                    contents
                        .and_then(|contents| {
                            extract_context_from_str(&contents, *start, *end, context_lines)
                        })
                        .and_then(|ctx| serde_json::to_value(&ctx).ok())
                }
                _ => None,
            };

            threads_with_comments.push(serde_json::json!({
                "thread_id": thread.thread_id,
                "file_path": thread.file_path,
                "selection_start": thread.selection_start,
                "selection_end": thread.selection_end,
                "anchor_commit": thread.commit_hash,
                "current_selection_start": location.current_start,
                "current_selection_end": location.current_end,
                "drift_status": location.drift_label(),
                "outdated": location.is_outdated(),
                "outdated_reason": location.reason,
                "status": thread.status,
                "context": context_value,
                "context_commit": context_value.as_ref().and_then(|_| source.map(|(commit, _, _)| commit)),
                "comments": filtered_comments,
            }));
        }

        let mut result = serde_json::json!({
            "review": review,
            "threads": threads_with_comments,
        });

        // Include per-file diffs when requested
        if include_diffs {
            let current = threads_at_current_lines(&mut locator, &threads, &commit_ref);
            let files_value = build_file_diffs(
                scm,
                &review,
                &threads,
                &current,
                &commit_ref,
                &file_cache,
                seal_root,
            );
            result["files"] = files_value;
        }

        let formatter = Formatter::new(format);
        formatter.print(&result)?;
        return Ok(());
    }

    // Text/pretty output: human-readable format
    let status_symbol = match review.status.as_str() {
        "open" => "○",
        "approved" => "◐",
        "merged" => "●",
        "abandoned" => "✗",
        _ => "?",
    };

    println!("{} {} · {}", status_symbol, review.review_id, review.title);
    println!(
        "  Status: {} | Author: {} | Created: {}",
        review.status,
        review.author,
        &review.created_at[..10]
    );

    if let Some(desc) = &review.description {
        println!("\n  {desc}");
    }

    // Show votes if any
    if !review.votes.is_empty() {
        println!("\n  Votes:");
        for vote in &review.votes {
            let icon = if vote.vote == "lgtm" { "✓" } else { "✗" };
            let reason = vote.reason.as_deref().unwrap_or("");
            if reason.is_empty() {
                println!("    {} {} ({})", icon, vote.reviewer, vote.vote);
            } else {
                println!("    {} {} ({}): {}", icon, vote.reviewer, vote.vote, reason);
            }
        }
    }

    // Get threads grouped by file
    let threads = services.threads().list(review_id, None, None)?;

    // Determine commit for context/diff rendering
    let commit_ref = resolve_target_commit(scm, &review);
    let mut locator = AnchorLocator::new(scm);
    let current_threads = threads_at_current_lines(&mut locator, &threads, &commit_ref);

    // Pre-fetch file contents for thread files when include_diffs is requested.
    let mut file_cache: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    if include_diffs {
        for thread in &threads {
            if !file_cache.contains_key(&thread.file_path) {
                if let Ok(contents) = scm.show_file(&commit_ref, &thread.file_path) {
                    file_cache.insert(thread.file_path.clone(), contents);
                }
            }
        }
    }

    if threads.is_empty() {
        if include_diffs {
            print_file_diffs_text(
                scm,
                &review,
                &threads,
                &current_threads,
                &commit_ref,
                &file_cache,
                seal_root,
            );
        } else {
            println!("\n  No threads yet. Use seal diff {review_id} to view changes.");
        }
        return Ok(());
    }

    // Show filter notice if --since is active
    if let Some(since_dt) = since {
        println!(
            "\n  [Showing activity since {}]",
            since_dt.format("%Y-%m-%d %H:%M")
        );
    }

    // Group threads by file, filtering by since if provided
    let mut threads_by_file: std::collections::BTreeMap<String, Vec<_>> =
        std::collections::BTreeMap::new();
    let mut total_new_comments = 0;

    for thread in &threads {
        // Get comments and filter by since
        let comments = services.comments().list(&thread.thread_id)?;
        let filtered_comments: Vec<_> = if let Some(since_dt) = since {
            comments
                .into_iter()
                .filter(|c| {
                    DateTime::parse_from_rfc3339(&c.created_at)
                        .map_or(true, |dt| dt.with_timezone(&Utc) >= since_dt)
                })
                .collect()
        } else {
            comments
        };

        // Skip threads with no new activity when filtering
        if since.is_some() && filtered_comments.is_empty() {
            continue;
        }

        total_new_comments += filtered_comments.len();
        threads_by_file
            .entry(thread.file_path.clone())
            .or_default()
            .push((thread.clone(), filtered_comments));
    }

    if since.is_some() && threads_by_file.is_empty() {
        println!("\n  No new activity since the specified time.");
        return Ok(());
    }

    for (file, file_threads) in threads_by_file {
        println!("\n━━━ {file} ━━━");

        for (thread, comments) in file_threads {
            let status_icon = if thread.status == "open" {
                "○"
            } else {
                "✓"
            };
            let location = locate_thread(&mut locator, &thread, &commit_ref);
            let line_info = thread_line_label(&thread, &location);

            let new_indicator = if since.is_some() {
                format!(" [+{}]", comments.len())
            } else {
                String::new()
            };

            println!(
                "\n  {} {} ({}){}",
                status_icon, thread.thread_id, line_info, new_indicator
            );

            // Show code context if requested: the thread's lines in the
            // target, or for an outdated thread the code it was written on.
            if context_lines > 0 {
                if let Some((commit, anchor_start, anchor_end)) =
                    context_source(&thread, &location, &commit_ref)
                {
                    if let Ok(ctx) =
                        extract_context(scm, &file, commit, anchor_start, anchor_end, context_lines)
                    {
                        if commit != commit_ref {
                            println!("    (code as commented, at {})", short_commit(commit));
                        }
                        // Indent the context
                        for line in format_context(&ctx).lines() {
                            println!("  {line}");
                        }
                    }
                }
            }

            // Show comments (already filtered)
            for comment in comments {
                println!(
                    "\n    ▸ {} ({}):",
                    comment.author,
                    &comment.created_at[..10]
                );
                for line in comment.body.lines() {
                    println!("       {line}");
                }
            }
        }
    }

    if since.is_some() {
        println!("\n  [{total_new_comments} new comment(s)]");
    }

    if include_diffs {
        print_file_diffs_text(
            scm,
            &review,
            &threads,
            &current_threads,
            &commit_ref,
            &file_cache,
            seal_root,
        );
    }

    println!();
    Ok(())
}

fn print_file_diffs_text(
    scm: &dyn ScmRepo,
    review: &ReviewDetail,
    threads: &[ThreadSummary],
    current_threads: &[ThreadSummary],
    commit_ref: &str,
    file_cache: &std::collections::HashMap<String, String>,
    seal_root: &Path,
) {
    let files_value = build_file_diffs(
        scm,
        review,
        threads,
        current_threads,
        commit_ref,
        file_cache,
        seal_root,
    );
    let Some(files) = files_value.as_array() else {
        return;
    };

    if files.is_empty() {
        println!("\n  No diff files found.");
        return;
    }

    println!("\n  Diffs:");
    for file in files {
        let path = file
            .get("path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("<unknown>");

        println!("\n━━━ {path} (diff) ━━━");

        if let Some(diff_text) = file.get("diff").and_then(serde_json::Value::as_str) {
            if diff_text.trim().is_empty() {
                println!("  (no textual diff)");
            } else {
                for line in diff_text.lines() {
                    println!("  {line}");
                }
            }
            continue;
        }

        if let Some(content) = file.get("content") {
            println!("  no diff available; content window: {content}");
        } else {
            println!("  (no diff available)");
        }
    }
}

/// Show inbox - reviews and threads needing the agent's attention.
#[tracing::instrument(skip(repo_root, format))]
pub fn run_inbox(repo_root: &Path, agent: &str, format: OutputFormat) -> Result<()> {
    ensure_initialized(repo_root)?;

    let services = open_services(repo_root)?;
    let inbox = services.inbox().get(agent)?;

    if matches!(format, OutputFormat::Json) {
        let formatter = Formatter::new(format);
        formatter.print(&inbox)?;
        return Ok(());
    }

    // Text/pretty output
    let total_items = inbox.reviews_awaiting_vote.len()
        + inbox.threads_with_new_responses.len()
        + inbox.open_threads_on_my_reviews.len();

    if total_items == 0 {
        println!("Inbox empty - no items need your attention");
        return Ok(());
    }

    println!("Inbox for {} ({} items)", agent, total_items);
    println!();

    // Section 1: Reviews awaiting vote
    if !inbox.reviews_awaiting_vote.is_empty() {
        println!(
            "Reviews awaiting your vote ({}):",
            inbox.reviews_awaiting_vote.len()
        );
        for r in &inbox.reviews_awaiting_vote {
            let threads_info = if r.open_thread_count > 0 {
                format!(" [{} open threads]", r.open_thread_count)
            } else {
                String::new()
            };
            let status_indicator = if r.request_status == "re-review" {
                " [re-review]"
            } else {
                ""
            };
            println!(
                "  {} · {} by {}{}{}",
                r.review_id, r.title, r.author, threads_info, status_indicator
            );
        }
        println!();
    }

    // Section 2: Threads with new responses
    if !inbox.threads_with_new_responses.is_empty() {
        println!(
            "Threads with new responses ({}):",
            inbox.threads_with_new_responses.len()
        );
        for t in &inbox.threads_with_new_responses {
            println!(
                "  {} · {}:{} (+{} new)",
                t.thread_id, t.file_path, t.selection_start, t.new_response_count
            );
            println!("    in {} ({})", t.review_id, t.review_title);
        }
        println!();
    }

    // Section 3: Open threads on my reviews
    if !inbox.open_threads_on_my_reviews.is_empty() {
        println!(
            "Open feedback on your reviews ({}):",
            inbox.open_threads_on_my_reviews.len()
        );
        for t in &inbox.open_threads_on_my_reviews {
            let comments_info = if t.comment_count > 0 {
                format!(" ({} comments)", t.comment_count)
            } else {
                String::new()
            };
            println!(
                "  {} · {}:{} by {}{}",
                t.thread_id, t.file_path, t.selection_start, t.thread_author, comments_info
            );
            println!("    in {} ({})", t.review_id, t.review_title);
        }
        println!();
    }

    Ok(())
}

// ============================================================================
// File diff helpers for --include-diffs
// ============================================================================

/// Extract code context from pre-fetched file content (avoids subprocess call).
fn extract_context_from_str(
    contents: &str,
    anchor_start: u32,
    anchor_end: u32,
    context_lines: u32,
) -> Option<seal_core::jj::context::CodeContext> {
    use seal_core::jj::context::{CodeContext, ContextLine};

    if anchor_start == 0 || anchor_end == 0 || anchor_start > anchor_end {
        return None;
    }

    let file_lines: Vec<&str> = contents.lines().collect();
    let total_lines = file_lines.len() as u32;
    if total_lines == 0 {
        return None;
    }

    if anchor_start > total_lines || anchor_end > total_lines {
        return None;
    }

    let start_line = anchor_start.saturating_sub(context_lines).max(1);
    let end_line = anchor_end.saturating_add(context_lines).min(total_lines);

    let mut lines = Vec::new();
    for line_num in start_line..=end_line {
        let idx = (line_num - 1) as usize;
        let content = file_lines.get(idx).unwrap_or(&"").to_string();
        let is_anchor = line_num >= anchor_start && line_num <= anchor_end;
        lines.push(ContextLine {
            line_number: line_num,
            content,
            is_anchor,
        });
    }

    Some(CodeContext {
        lines,
        start_line,
        end_line,
        anchor_start,
        anchor_end,
    })
}

/// Locate a thread's anchor in `target_commit`.
fn locate_thread(
    locator: &mut AnchorLocator<'_>,
    thread: &ThreadSummary,
    target_commit: &str,
) -> AnchorLocation {
    locator.locate(
        &thread.file_path,
        thread.selection_start,
        thread.selection_end,
        &thread.commit_hash,
        target_commit,
    )
}

/// The threads whose lines are intact in `target_commit`, with their
/// selection moved to where those lines are now. Outdated threads are left
/// out: they have no lines in the target.
fn threads_at_current_lines(
    locator: &mut AnchorLocator<'_>,
    threads: &[ThreadSummary],
    target_commit: &str,
) -> Vec<ThreadSummary> {
    threads
        .iter()
        .filter_map(|thread| {
            let location = locate_thread(locator, thread, target_commit);
            let start = location.current_start?;
            let end = location.current_end?;
            let mut moved = thread.clone();
            moved.selection_start = i64::from(start);
            moved.selection_end = thread.selection_end.map(|_| i64::from(end));
            Some(moved)
        })
        .collect()
}

/// Where to read the code a thread is about: `(commit, first, last line)`.
///
/// An intact anchor reads the target at its current lines. A modified or
/// deleted anchor reads the thread's own commit at its original lines, so the
/// reader sees what was commented on. An unknown anchor has no code to show.
const fn context_source<'a>(
    thread: &'a ThreadSummary,
    location: &AnchorLocation,
    target_commit: &'a str,
) -> Option<(&'a str, u32, u32)> {
    match (
        location.status,
        location.current_start,
        location.current_end,
    ) {
        (AnchorStatus::Unchanged | AnchorStatus::Shifted, Some(start), Some(end)) => {
            Some((target_commit, start, end))
        }
        (AnchorStatus::Modified | AnchorStatus::Deleted, _, _) => Some((
            thread.commit_hash.as_str(),
            location.original_start,
            location.original_end,
        )),
        _ => None,
    }
}

/// Human label for a thread's lines, e.g. `line 7, was 5` or
/// `line 5, outdated: modified`.
pub(crate) fn thread_line_label(thread: &ThreadSummary, location: &AnchorLocation) -> String {
    let lines = |start: i64, end: Option<i64>| match end {
        Some(end) if end != start => format!("lines {start}-{end}"),
        _ => format!("line {start}"),
    };
    let original = lines(thread.selection_start, thread.selection_end);
    match (location.status, location.current_start) {
        (AnchorStatus::Shifted, Some(start)) => {
            let current = lines(
                i64::from(start),
                thread
                    .selection_end
                    .and_then(|_| location.current_end.map(i64::from)),
            );
            format!("{current}, was {}", thread.selection_start)
        }
        (AnchorStatus::Unchanged | AnchorStatus::Shifted, _) => original,
        (AnchorStatus::Unknown, _) => format!(
            "{original}, outdated: cannot map from {}",
            short_commit(&thread.commit_hash)
        ),
        _ => format!("{original}, outdated: {}", location.drift_label()),
    }
}

/// Content window around an orphaned thread's anchor.
#[derive(serde::Serialize)]
struct ContentWindow {
    start_line: u32,
    lines: Vec<String>,
}

/// Build per-file diff data for files that have threads.
///
/// Uses a single `jj diff --git` call and splits the output by file in Rust,
/// avoiding N subprocess spawns. Orphaned thread content is fetched only for
/// files that need it.
///
/// Returns a JSON array of `{ path, diff, content }` objects.
/// - `diff`: unified diff text for files with changes, null otherwise
/// - `content`: windowed file content for orphaned threads, null otherwise
fn build_file_diffs(
    scm: &dyn ScmRepo,
    review: &ReviewDetail,
    threads: &[ThreadSummary],
    current_threads: &[ThreadSummary],
    target_commit: &str,
    file_cache: &std::collections::HashMap<String, String>,
    seal_root: &Path,
) -> serde_json::Value {
    // Collect unique files that have threads
    let files_with_threads: std::collections::BTreeSet<String> =
        threads.iter().map(|t| t.file_path.clone()).collect();

    // Resolve the base of the reviewed range. The review's persisted base
    // keeps every commit of a multi-commit feature in the diff.
    let base_commit = resolve_review_range(scm, review).base;

    // Single diff call — split into per-file diffs in Rust
    let full_diff = scm
        .diff_git(&base_commit, target_commit)
        .unwrap_or_default();
    let diffs_by_file = split_diff_by_file(&full_diff);

    // All files: union of files with threads and files with diffs, filtered by sealignore
    let sealignore = SealIgnore::load(seal_root);
    let all_files: Vec<String> = {
        let mut files = files_with_threads;
        for key in diffs_by_file.keys() {
            files.insert((*key).to_string());
        }
        files
            .into_iter()
            .filter(|f| !sealignore.is_ignored(f))
            .collect()
    };

    let mut file_entries = Vec::new();

    for file_path in &all_files {
        let diff = diffs_by_file
            .get(file_path.as_str())
            .map(std::string::ToString::to_string);

        // Get this file's threads at their lines in the target. Outdated
        // threads have no lines there, so they add no content window.
        let file_threads: Vec<&ThreadSummary> = current_threads
            .iter()
            .filter(|t| &t.file_path == file_path)
            .collect();

        // Check for orphaned threads (selection_start not in any diff hunk)
        let content = if file_threads.is_empty() {
            None
        } else if let Some(ref diff_text) = diff {
            let hunks = parse_hunk_ranges(diff_text);
            let has_orphan = file_threads.iter().any(|t| {
                let line = t.selection_start as u32;
                !hunks.iter().any(|h| line >= h.0 && line <= h.1)
            });

            if has_orphan {
                build_content_window_from_cache(file_cache, file_path, &file_threads)
            } else {
                None
            }
        } else {
            // No diff at all — all threads are orphaned
            build_content_window_from_cache(file_cache, file_path, &file_threads)
        };

        file_entries.push(serde_json::json!({
            "path": file_path,
            "diff": diff,
            "content": content,
        }));
    }

    serde_json::json!(file_entries)
}

/// Split a full git-format diff into per-file sections.
///
/// Each `diff --git a/path b/path` header starts a new file section.
/// Returns a map from file path to the complete diff section for that file.
fn split_diff_by_file(full_diff: &str) -> std::collections::HashMap<&str, &str> {
    let mut result = std::collections::HashMap::new();
    let mut current_start: Option<usize> = None;

    for (byte_offset, line) in line_byte_offsets(full_diff) {
        if line.starts_with("diff --git") {
            // Flush previous file
            if let Some(start) = current_start {
                let section = &full_diff[start..byte_offset];
                if !section.trim().is_empty() {
                    if let Some(file) = git_diff_section_path(section) {
                        result.insert(file, section);
                    }
                }
            }
            current_start = Some(byte_offset);
        }
    }

    // Flush last file
    if let Some(start) = current_start {
        let section = &full_diff[start..];
        if !section.trim().is_empty() {
            if let Some(file) = git_diff_section_path(section) {
                result.insert(file, section);
            }
        }
    }

    result
}

/// Iterate over lines with their byte offsets in the original string.
fn line_byte_offsets(s: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    s.lines().map(move |line| {
        let start = offset;
        // +1 for the newline (or 0 if at end without trailing newline)
        offset += line.len() + 1;
        (start, line)
    })
}

/// Parse unified diff hunk headers to extract new-side line ranges.
///
/// Looks for `@@ ... +start,count @@` or `@@ ... +start @@` patterns
/// and returns `(start_line, end_line)` tuples (1-based, inclusive).
fn parse_hunk_ranges(diff: &str) -> Vec<(u32, u32)> {
    let mut ranges = Vec::new();
    for line in diff.lines() {
        if !line.starts_with("@@") {
            continue;
        }
        // Format: @@ -old_start,old_count +new_start,new_count @@
        // or:     @@ -old_start,old_count +new_start @@
        if let Some(plus_pos) = line.find('+') {
            let after_plus = &line[plus_pos + 1..];
            let end = after_plus.find([' ', '@']).unwrap_or(after_plus.len());
            let range_str = &after_plus[..end];

            if let Some((start_str, count_str)) = range_str.split_once(',') {
                if let (Ok(start), Ok(count)) = (start_str.parse::<u32>(), count_str.parse::<u32>())
                {
                    if count > 0 {
                        ranges.push((start, start + count - 1));
                    }
                }
            } else if let Ok(start) = range_str.parse::<u32>() {
                // Single line hunk: +start (count=1 implied)
                ranges.push((start, start));
            }
        }
    }
    ranges
}

/// Build a windowed content region covering all thread anchors in a file.
///
/// Uses 20-line padding around the min/max thread selections.
/// Reads from the pre-fetched file cache to avoid subprocess calls.
fn build_content_window_from_cache(
    file_cache: &std::collections::HashMap<String, String>,
    file_path: &str,
    threads: &[&ThreadSummary],
) -> Option<ContentWindow> {
    let contents = file_cache.get(file_path)?;
    let file_lines: Vec<&str> = contents.lines().collect();
    let total = file_lines.len() as u32;

    if total == 0 || threads.is_empty() {
        return None;
    }

    // Find the min/max lines across all threads
    let min_line = threads
        .iter()
        .map(|t| t.selection_start as u32)
        .min()
        .unwrap_or(1);
    let max_line = threads
        .iter()
        .map(|t| t.selection_end.unwrap_or(t.selection_start) as u32)
        .max()
        .unwrap_or(min_line);

    if min_line == 0 || min_line > total {
        return None;
    }

    let padding = 20u32;
    let start = min_line.saturating_sub(padding).max(1);
    let end = max_line.saturating_add(padding).min(total);
    if start > end {
        return None;
    }

    let lines: Vec<String> = ((start - 1) as usize..end as usize)
        .map(|i| file_lines.get(i).unwrap_or(&"").to_string())
        .collect();

    Some(ContentWindow {
        start_line: start,
        lines,
    })
}

#[cfg(test)]
mod diff_tests {
    use super::*;

    fn thread(file_path: &str, start: i64, end: Option<i64>) -> ThreadSummary {
        ThreadSummary {
            thread_id: "th-test".to_string(),
            file_path: file_path.to_string(),
            selection_start: start,
            selection_end: end,
            status: "open".to_string(),
            comment_count: 1,
            commit_hash: "c0ffee".to_string(),
        }
    }

    fn location(
        status: AnchorStatus,
        original: (u32, u32),
        current: Option<(u32, u32)>,
    ) -> AnchorLocation {
        AnchorLocation {
            status,
            original_start: original.0,
            original_end: original.1,
            current_start: current.map(|c| c.0),
            current_end: current.map(|c| c.1),
            reason: (status == AnchorStatus::Unknown).then(|| "gone".to_string()),
        }
    }

    #[test]
    fn line_label_says_where_a_thread_is_now_or_that_it_is_outdated() {
        let single = thread("f.txt", 5, None);
        let range = thread("f.txt", 5, Some(7));
        let cases = [
            (
                &single,
                location(AnchorStatus::Unchanged, (5, 5), Some((5, 5))),
                "line 5",
            ),
            (
                &single,
                location(AnchorStatus::Shifted, (5, 5), Some((8, 8))),
                "line 8, was 5",
            ),
            (
                &range,
                location(AnchorStatus::Shifted, (5, 7), Some((8, 10))),
                "lines 8-10, was 5",
            ),
            (
                &single,
                location(AnchorStatus::Modified, (5, 5), None),
                "line 5, outdated: modified",
            ),
            (
                &range,
                location(AnchorStatus::Deleted, (5, 7), None),
                "lines 5-7, outdated: deleted",
            ),
            (
                &single,
                location(AnchorStatus::Unknown, (5, 5), None),
                "line 5, outdated: cannot map from c0ffee",
            ),
        ];
        for (thread, location, expected) in cases {
            assert_eq!(thread_line_label(thread, &location), expected);
        }
    }

    #[test]
    fn context_source_reads_target_when_intact_and_anchor_commit_when_outdated() {
        let t = thread("f.txt", 5, None);
        assert_eq!(
            context_source(
                &t,
                &location(AnchorStatus::Shifted, (5, 5), Some((8, 8))),
                "target"
            ),
            Some(("target", 8, 8))
        );
        assert_eq!(
            context_source(
                &t,
                &location(AnchorStatus::Modified, (5, 5), None),
                "target"
            ),
            Some(("c0ffee", 5, 5))
        );
        assert_eq!(
            context_source(&t, &location(AnchorStatus::Deleted, (5, 5), None), "target"),
            Some(("c0ffee", 5, 5))
        );
        assert_eq!(
            context_source(&t, &location(AnchorStatus::Unknown, (5, 5), None), "target"),
            None
        );
    }

    #[test]
    fn test_parse_since_rejects_non_positive_relative_duration() {
        assert!(parse_since("0m").is_err());
        assert!(parse_since("-1h").is_err());
    }

    #[test]
    fn test_parse_since_accepts_positive_relative_duration() {
        assert!(parse_since("1h").is_ok());
        assert!(parse_since("2d").is_ok());
    }

    #[test]
    fn test_extract_context_from_str_rejects_out_of_bounds_anchor() {
        let contents = "line1\nline2\nline3\n";

        assert!(extract_context_from_str(contents, 4, 4, 1).is_none());
        assert!(extract_context_from_str(contents, 2, 4, 1).is_none());
    }

    #[test]
    fn test_extract_context_from_str_returns_valid_window() {
        let contents = "line1\nline2\nline3\nline4\n";

        let context = extract_context_from_str(contents, 2, 3, 1).unwrap();

        assert_eq!(context.start_line, 1);
        assert_eq!(context.end_line, 4);
        assert_eq!(context.anchor_start, 2);
        assert_eq!(context.anchor_end, 3);
        assert_eq!(context.lines.len(), 4);
    }

    #[test]
    fn test_build_content_window_from_cache_rejects_out_of_bounds_anchor() {
        let mut cache = std::collections::HashMap::new();
        cache.insert(
            "src/lib.rs".to_string(),
            "line1\nline2\nline3\n".to_string(),
        );
        let t = thread("src/lib.rs", 4, None);

        let window = build_content_window_from_cache(&cache, "src/lib.rs", &[&t]);

        assert!(window.is_none());
    }

    #[test]
    fn test_build_content_window_from_cache_returns_valid_window() {
        let mut cache = std::collections::HashMap::new();
        cache.insert(
            "src/lib.rs".to_string(),
            (1..=30)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let t = thread("src/lib.rs", 25, None);

        let window = build_content_window_from_cache(&cache, "src/lib.rs", &[&t]).unwrap();

        assert_eq!(window.start_line, 5);
        assert_eq!(window.lines.len(), 26);
        assert_eq!(window.lines[0], "line 5");
        assert_eq!(window.lines[25], "line 30");
    }

    #[test]
    fn test_parse_hunk_ranges_standard() {
        let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -10,5 +10,8 @@ fn main() {
 some context
+added line
@@ -30,3 +33,6 @@ fn other() {
 more context";

        let ranges = parse_hunk_ranges(diff);
        assert_eq!(ranges, vec![(10, 17), (33, 38)]);
    }

    #[test]
    fn test_parse_hunk_ranges_single_line() {
        let diff = "@@ -5,1 +5 @@ fn foo() {\n+new line\n";
        let ranges = parse_hunk_ranges(diff);
        assert_eq!(ranges, vec![(5, 5)]);
    }

    #[test]
    fn test_parse_hunk_ranges_zero_count() {
        // Deletion-only hunk: +start,0 means no new lines
        let diff = "@@ -10,3 +10,0 @@ fn bar() {\n-removed\n";
        let ranges = parse_hunk_ranges(diff);
        assert!(ranges.is_empty());
    }

    #[test]
    fn test_parse_hunk_ranges_no_hunks() {
        let diff = "diff --git a/file b/file\n--- a/file\n+++ b/file\n";
        let ranges = parse_hunk_ranges(diff);
        assert!(ranges.is_empty());
    }

    #[test]
    fn test_split_diff_by_file_multiple_files() {
        let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,4 @@
 fn main() {
+    println!(\"hello\");
 }
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -5,2 +5,3 @@
 pub fn foo() {
+    42
 }
";

        let result = split_diff_by_file(diff);
        assert_eq!(result.len(), 2);
        assert!(result.contains_key("src/main.rs"));
        assert!(result.contains_key("src/lib.rs"));
        assert!(result["src/main.rs"].contains("println"));
        assert!(result["src/lib.rs"].contains("42"));
        // Each section should NOT contain the other file's content
        assert!(!result["src/main.rs"].contains("pub fn foo"));
        assert!(!result["src/lib.rs"].contains("fn main"));
    }

    #[test]
    fn test_split_diff_by_file_single() {
        let diff =
            "diff --git a/foo.rs b/foo.rs\n--- a/foo.rs\n+++ b/foo.rs\n@@ -1 +1 @@\n-old\n+new\n";
        let result = split_diff_by_file(diff);
        assert_eq!(result.len(), 1);
        assert!(result.contains_key("foo.rs"));
    }

    #[test]
    fn test_split_diff_by_file_path_with_spaces() {
        let diff = "\
diff --git a/src/has space.rs b/src/has space.rs
--- a/src/has space.rs
+++ b/src/has space.rs
@@ -1 +1 @@
-old
+new
";

        let result = split_diff_by_file(diff);
        assert_eq!(result.len(), 1);
        assert!(result.contains_key("src/has space.rs"));
        assert!(result["src/has space.rs"].contains("+new"));
    }

    #[test]
    fn test_split_diff_by_file_empty() {
        let result = split_diff_by_file("");
        assert!(result.is_empty());
    }
}

/// The merge gate against real Git repositories (bn-rk34).
#[cfg(test)]
mod merge_gate_tests {
    use super::*;
    use seal_core::scm::git::GitRepo;
    use std::process::Command;

    fn git(repo: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn commit_all(repo: &Path, message: &str) -> String {
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "--allow-empty", "-m", message]);
        GitRepo::new(repo.to_path_buf())
            .current_commit()
            .expect("HEAD")
    }

    /// Commit A on branch `feature` in a new repo. With `detach`, HEAD is
    /// then detached at A, as in a git worktree or maw workspace.
    fn feature_repo(detach: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test User"]);
        std::fs::create_dir_all(root.join("src")).expect("mkdir");
        std::fs::create_dir_all(root.join(".seal/reviews")).expect("mkdir");
        std::fs::write(root.join(".seal/version"), "2\n").expect("write");
        std::fs::write(root.join(".seal/.gitignore"), "index.db*\n").expect("write");
        std::fs::write(root.join("src/lib.rs"), "pub fn f() {}\n").expect("write");
        commit_all(root, "base");
        git(root, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(root.join("src/lib.rs"), "pub fn g() {}\n").expect("write");
        commit_all(root, "feature");
        if detach {
            git(root, &["checkout", "-q", "--detach"]);
        }
        dir
    }

    /// Create a review of the current commit and LGTM + approve it there.
    fn approved_review(root: &Path, scm: &dyn ScmRepo) -> String {
        let review_id = open_services(root)
            .expect("services")
            .reviews()
            .create(scm, "t".to_string(), None, None, Some("alice"), None)
            .expect("create");
        let approved = scm.current_commit().expect("A");
        open_services(root)
            .expect("services")
            .reviews()
            .vote(
                &review_id,
                VoteType::Lgtm,
                None,
                Some("bob"),
                Some(approved.clone()),
            )
            .expect("lgtm");
        open_services(root)
            .expect("services")
            .reviews()
            .approve(&review_id, Some("bob"), Some(approved))
            .expect("approve");
        review_id
    }

    fn mark_merged(
        root: &Path,
        scm: &dyn ScmRepo,
        review_id: &str,
        commit: Option<String>,
    ) -> Result<()> {
        run_reviews_merge(
            root,
            scm,
            review_id,
            commit,
            false,
            false,
            Some("alice"),
            OutputFormat::Json,
        )
    }

    fn final_commit(root: &Path, review_id: &str) -> Option<String> {
        open_services(root)
            .expect("services")
            .reviews()
            .get(review_id)
            .expect("review")
            .final_commit
    }

    /// LGTM at commit A (on branch `feature`, or detached at it), then
    /// `after` runs and commits with `git add -A`. Returns the result of
    /// `seal reviews mark-merged`.
    fn merge_after_on(detach: bool, after: impl FnOnce(&Path, &str)) -> Result<()> {
        let dir = feature_repo(detach);
        let root = dir.path();
        let scm = GitRepo::new(root.to_path_buf());
        let review_id = approved_review(root, &scm);
        after(root, &review_id);
        commit_all(root, "after lgtm");
        mark_merged(root, &scm, &review_id, None)
    }

    fn merge_after(after: impl FnOnce(&Path, &str)) -> Result<()> {
        merge_after_on(false, after)
    }

    #[test]
    fn committing_only_the_review_log_does_not_block_merge() {
        merge_after(|_, _| {}).expect("merge succeeds");
    }

    #[test]
    fn committing_review_log_with_source_blocks_merge() {
        let err = merge_after(|root, _| {
            std::fs::write(root.join("src/lib.rs"), "pub fn evil() {}\n").expect("write");
        })
        .expect_err("stale");
        assert!(
            err.to_string().contains("does not cover the current code"),
            "{err}"
        );
    }

    #[test]
    fn sealignore_change_blocks_merge() {
        let err = merge_after(|root, _| {
            std::fs::write(root.join(".sealignore"), "src/\n").expect("write");
        })
        .expect_err("stale");
        assert!(err.to_string().contains("does not cover"), "{err}");
    }

    // ---- bn-2ypz: a detached HEAD anchors the review to a fixed commit, so
    // ---- the gate must check the commit that merges, not the anchor.

    #[test]
    fn detached_source_commit_after_lgtm_blocks_merge() {
        let err = merge_after_on(true, |root, _| {
            std::fs::write(root.join("src/lib.rs"), "pub fn evil() {}\n").expect("write");
        })
        .expect_err("stale");
        assert!(
            err.to_string().contains("does not cover the current code"),
            "{err}"
        );
    }

    #[test]
    fn detached_review_log_commit_does_not_block_merge() {
        merge_after_on(true, |_, _| {}).expect("merge succeeds");
    }

    #[test]
    fn worktree_source_commit_after_lgtm_blocks_merge() {
        let dir = feature_repo(false);
        let wt = dir.path().join("wt");
        git(
            dir.path(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                wt.to_str().expect("utf8"),
            ],
        );
        let scm = GitRepo::new(wt.clone());
        assert!(scm
            .current_anchor()
            .expect("anchor")
            .starts_with("detached:"));
        let review_id = approved_review(&wt, &scm);
        std::fs::write(wt.join("src/lib.rs"), "pub fn evil() {}\n").expect("write");
        commit_all(&wt, "after lgtm");
        let err = mark_merged(&wt, &scm, &review_id, None).expect_err("stale");
        assert!(err.to_string().contains("does not cover"), "{err}");
        assert_eq!(final_commit(&wt, &review_id), None);
    }

    #[test]
    fn explicit_commit_on_unreviewed_descendant_blocks_merge() {
        // Branch anchor: the review target stays at A while `--commit`
        // names B, an unreviewed descendant built elsewhere.
        let dir = feature_repo(false);
        let root = dir.path();
        let scm = GitRepo::new(root.to_path_buf());
        let review_id = approved_review(root, &scm);
        commit_all(root, "chore: seal review");
        git(root, &["checkout", "-q", "-b", "other"]);
        std::fs::write(root.join("src/lib.rs"), "pub fn evil() {}\n").expect("write");
        let b = commit_all(root, "unreviewed");
        git(root, &["checkout", "-q", "feature"]);

        let err = mark_merged(root, &scm, &review_id, Some(b)).expect_err("stale");
        assert!(err.to_string().contains("does not cover"), "{err}");
        assert_eq!(final_commit(root, &review_id), None);
    }

    #[test]
    fn explicit_commit_is_recorded_as_resolved_commit_id() {
        let dir = feature_repo(false);
        let root = dir.path();
        let scm = GitRepo::new(root.to_path_buf());
        let review_id = approved_review(root, &scm);
        let head = scm.current_commit().expect("HEAD");
        mark_merged(root, &scm, &review_id, Some("HEAD".to_string())).expect("merge");
        assert_eq!(final_commit(root, &review_id), Some(head));
    }

    #[test]
    fn self_approve_approves_the_final_commit() {
        let dir = feature_repo(true);
        let root = dir.path();
        let scm = GitRepo::new(root.to_path_buf());
        let review_id = open_services(root)
            .expect("services")
            .reviews()
            .create(&scm, "t".to_string(), None, None, Some("alice"), None)
            .expect("create");
        std::fs::write(root.join("src/lib.rs"), "pub fn later() {}\n").expect("write");
        let b = commit_all(root, "after create");
        run_reviews_merge(
            root,
            &scm,
            &review_id,
            None,
            true,
            false,
            Some("alice"),
            OutputFormat::Json,
        )
        .expect("self-approved merge");
        let review = open_services(root)
            .expect("services")
            .reviews()
            .get(&review_id)
            .expect("review");
        assert_eq!(review.approved_commit.as_deref(), Some(b.as_str()));
        assert_eq!(review.final_commit.as_deref(), Some(b.as_str()));
    }

    mod jj {
        use super::*;
        use seal_core::scm::jj::JjScmRepo;

        fn jj(root: &Path, args: &[&str]) {
            let output = Command::new("jj")
                .current_dir(root)
                .args([
                    "--config",
                    "user.name=Test",
                    "--config",
                    "user.email=t@example.com",
                ])
                .args(args)
                .output()
                .expect("run jj");
            assert!(
                output.status.success(),
                "jj {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        /// LGTM on the working-copy change, then `jj new` and `edit`.
        fn merge_after_jj_new(edit: impl FnOnce(&Path)) -> Option<Result<()>> {
            if Command::new("jj").arg("--version").output().is_err() {
                eprintln!("skipping: jj not installed");
                return None;
            }
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path();
            jj(root, &["git", "init", "."]);
            std::fs::create_dir_all(root.join("src")).expect("mkdir");
            std::fs::create_dir_all(root.join(".seal/reviews")).expect("mkdir");
            std::fs::write(root.join(".seal/version"), "2\n").expect("write");
            std::fs::write(root.join(".seal/.gitignore"), "index.db*\n").expect("write");
            std::fs::write(root.join("src/lib.rs"), "pub fn f() {}\n").expect("write");
            let scm = JjScmRepo::new(root);
            let review_id = approved_review(root, &scm);
            jj(root, &["new"]);
            edit(root);
            Some(mark_merged(root, &scm, &review_id, None))
        }

        #[test]
        fn jj_new_with_source_change_blocks_merge() {
            let Some(result) = merge_after_jj_new(|root| {
                std::fs::write(root.join("src/lib.rs"), "pub fn evil() {}\n").expect("write");
            }) else {
                return;
            };
            let err = result.expect_err("stale");
            assert!(err.to_string().contains("does not cover"), "{err}");
        }

        #[test]
        fn jj_new_without_source_change_merges() {
            let Some(result) = merge_after_jj_new(|_| {}) else {
                return;
            };
            result.expect("merge succeeds");
        }
    }
}
