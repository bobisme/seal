//! On-demand projection of a single review stream in append order.
//!
//! The normal index stores effective votes and current threads. Neither can
//! answer questions about the state at a historical vote after a retarget.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::events::{
    CodeSelection, Event, EventEnvelope, Finding, Resolution, ReviewCreated, ReviewerVoted,
    ThreadCreated, VoteType,
};
use crate::scm::ScmRepo;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    StillOpen,
    Fixed,
    Deferred,
    Dismissed,
    ResolvedUnknown,
}

impl From<Option<Resolution>> for Disposition {
    fn from(resolution: Option<Resolution>) -> Self {
        match resolution {
            None => Self::ResolvedUnknown,
            Some(Resolution::Fixed) => Self::Fixed,
            Some(Resolution::Deferred) => Self::Deferred,
            Some(Resolution::Dismissed) => Self::Dismissed,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ThreadChange {
    #[serde(skip)]
    position: usize,
    pub ts: DateTime<Utc>,
    pub author: String,
    pub disposition: Disposition,
    pub reason: Option<String>,
    pub reference: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HistoryComment {
    #[serde(skip)]
    position: usize,
    pub comment_id: String,
    pub ts: DateTime<Utc>,
    pub author: String,
    pub body: String,
}

#[derive(Debug, Serialize)]
pub struct HistoricalThread {
    pub thread_id: String,
    pub file_path: String,
    pub selection_start: i64,
    pub selection_end: Option<i64>,
    pub anchor_commit: String,
    pub reported_by: String,
    pub first_reported_target: Option<String>,
    pub first_reported_round: usize,
    pub finding: Option<Finding>,
    pub disposition: Disposition,
    pub changes: Vec<ThreadChange>,
    #[serde(skip)]
    pub comments: Vec<HistoryComment>,
}

impl HistoricalThread {
    fn new(thread: ThreadCreated, author: String, round: usize) -> Self {
        Self {
            thread_id: thread.thread_id,
            file_path: thread.file_path,
            selection_start: i64::from(thread.selection.start_line()),
            selection_end: match thread.selection {
                CodeSelection::Line { .. } => None,
                CodeSelection::Range { end, .. } => Some(i64::from(end)),
            },
            first_reported_target: thread.finding.as_ref().map(|_| thread.commit_hash.clone()),
            anchor_commit: thread.commit_hash,
            reported_by: author,
            first_reported_round: round,
            finding: thread.finding,
            disposition: Disposition::StillOpen,
            changes: Vec::new(),
            comments: Vec::new(),
        }
    }

    fn record(&mut self, change: ThreadChange) {
        self.disposition = change.disposition;
        self.changes.push(change);
    }

    pub fn initial_comment(&self) -> Option<&HistoryComment> {
        let id = format!("{}.1", self.thread_id);
        self.comments
            .iter()
            .find(|comment| comment.comment_id == id && comment.author == self.reported_by)
    }
}

#[derive(Debug, Serialize)]
pub struct ThreadIds {
    pub ids: Vec<String>,
    pub count: usize,
}

impl ThreadIds {
    const fn new(ids: Vec<String>) -> Self {
        Self {
            count: ids.len(),
            ids,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ReviewRound {
    #[serde(skip)]
    position: usize,
    pub round: usize,
    pub reviewer: String,
    pub ts: DateTime<Utc>,
    pub vote_id: Option<String>,
    pub vote: VoteType,
    pub reason: Option<String>,
    pub target_commit: Option<String>,
    pub blocking_threads: Option<ThreadIds>,
    pub new: Option<ThreadIds>,
    pub carried: Option<ThreadIds>,
    pub resolved: Option<ThreadIds>,
    pub reopened: Option<ThreadIds>,
    pub prior_blocker_dispositions: Option<Vec<PriorDisposition>>,
}

#[derive(Debug, Serialize)]
pub struct PriorDisposition {
    pub thread_id: String,
    pub disposition: Disposition,
    pub reason: Option<String>,
    pub reference: Option<String>,
}

#[derive(Debug)]
pub struct ReviewHistory {
    pub review: ReviewCreated,
    pub author: String,
    pub final_commit: Option<String>,
    pub rounds: Vec<ReviewRound>,
    pub threads: HashMap<String, HistoricalThread>,
    closed: bool,
}

impl ReviewHistory {
    pub(crate) fn replay(
        review_id: &str,
        events: Vec<EventEnvelope>,
        reviewer: Option<&str>,
    ) -> Result<Self> {
        let mut events = events.into_iter();
        let Some(EventEnvelope {
            event: Event::ReviewCreated(review),
            author,
            ..
        }) = events.next()
        else {
            bail!("Missing initial ReviewCreated event for {review_id}; recover the review log");
        };
        require_review(review_id, &review.review_id)?;
        let mut history = Self {
            review,
            author,
            final_commit: None,
            rounds: Vec::new(),
            threads: HashMap::new(),
            closed: false,
        };
        let mut vote_counts = HashMap::new();
        for (position, EventEnvelope { event, ts, author }) in events.enumerate() {
            match event {
                Event::ReviewCreated(_) => bail!("Duplicate ReviewCreated event for {review_id}"),
                Event::ReviewRetargeted(target) => {
                    require_review(review_id, &target.review_id)?;
                    let old_anchor = history
                        .review
                        .scm_anchor
                        .as_ref()
                        .unwrap_or(&history.review.jj_change_id);
                    if *old_anchor != target.old_scm_anchor
                        || (target.new_base_commit.is_some()
                            && history.review.base_commit != target.old_base_commit)
                    {
                        bail!("Missing or inconsistent retarget history for {review_id}");
                    }
                    history.review.scm_anchor = Some(target.new_scm_anchor);
                    if target.new_base_commit.is_some() {
                        history.review.base_commit = target.new_base_commit;
                    }
                }
                Event::ThreadCreated(thread) => {
                    require_review(review_id, &thread.review_id)?;
                    let round = vote_counts.get(&author).copied().unwrap_or(0) + 1;
                    let id = thread.thread_id.clone();
                    if history
                        .threads
                        .insert(id.clone(), HistoricalThread::new(thread, author, round))
                        .is_some()
                    {
                        bail!("Duplicate creation of thread {id} in {review_id}");
                    }
                }
                Event::ThreadResolved(change) => {
                    history.thread_mut(&change.thread_id)?.record(ThreadChange {
                        position,
                        ts,
                        author,
                        disposition: change.resolution.into(),
                        reason: change.reason,
                        reference: change.reference,
                    });
                }
                Event::ThreadReopened(change) => {
                    history.thread_mut(&change.thread_id)?.record(ThreadChange {
                        position,
                        ts,
                        author,
                        disposition: Disposition::StillOpen,
                        reason: change.reason,
                        reference: change.reference,
                    });
                }
                Event::CommentAdded(comment) => {
                    history
                        .thread_mut(&comment.thread_id)?
                        .comments
                        .push(HistoryComment {
                            position,
                            ts,
                            author,
                            comment_id: comment.comment_id,
                            body: comment.body,
                        });
                }
                Event::ReviewerVoted(vote) => {
                    require_review(review_id, &vote.review_id)?;
                    if let Some(ids) = &vote.blocking_threads {
                        history
                            .validate_blockers(ids)
                            .context("Invalid historical blocker links")?;
                    }
                    *vote_counts.entry(author.clone()).or_insert(0) += 1;
                    if reviewer == Some(author.as_str()) {
                        history.record_vote(vote, author, ts, position);
                    }
                }
                Event::ReviewAbandoned(event) => {
                    require_review(review_id, &event.review_id)?;
                    history.closed = true;
                }
                Event::ReviewMerged(event) => {
                    require_review(review_id, &event.review_id)?;
                    history.closed = true;
                    history.final_commit = Some(event.final_commit);
                }
                Event::ReviewApproved(event) => require_review(review_id, &event.review_id)?,
                Event::ReviewersRequested(event) => require_review(review_id, &event.review_id)?,
            }
        }
        Ok(history)
    }

    pub const fn next_round(&self) -> usize {
        self.rounds.len() + 1
    }

    pub fn target_commit(&self, scm: &dyn ScmRepo) -> Result<String> {
        let anchor = self
            .final_commit
            .as_ref()
            .or(self.review.scm_anchor.as_ref())
            .unwrap_or(&self.review.jj_change_id);
        let expected_scm = self.review.scm_kind.as_deref().unwrap_or("jj");
        if scm.kind().as_str() != expected_scm {
            bail!("Review uses {expected_scm}; select that backend with `--scm {expected_scm}`");
        }
        scm.commit_for_anchor(anchor)
            .with_context(|| format!("Current target {anchor} is unavailable"))
    }

    pub(crate) fn ensure_active(&self) -> Result<()> {
        if self.closed {
            bail!(
                "Cannot change a completed review: {}",
                self.review.review_id
            );
        }
        Ok(())
    }

    pub(crate) fn validate_blockers(&self, ids: &[String]) -> Result<()> {
        let mut seen = HashSet::new();
        for id in ids {
            if !seen.insert(id) {
                bail!("Duplicate blocking thread: {id}");
            }
            let thread = self.threads.get(id).with_context(|| {
                format!(
                    "Blocking thread {id} is absent from review {}",
                    self.review.review_id
                )
            })?;
            if thread.disposition != Disposition::StillOpen {
                bail!("Blocking thread {id} is resolved; reopen it before linking it to a BLOCK");
            }
        }
        Ok(())
    }

    pub fn author_responses<'a>(&'a self, thread: &'a HistoricalThread) -> Vec<&'a HistoryComment> {
        let Some(previous) = self.rounds.last() else {
            return Vec::new();
        };
        thread
            .comments
            .iter()
            .filter(|comment| comment.position > previous.position && comment.author == self.author)
            .collect()
    }

    fn thread_mut(&mut self, id: &str) -> Result<&mut HistoricalThread> {
        self.threads.get_mut(id).with_context(|| {
            format!(
                "Missing creation event for thread {id} in {}",
                self.review.review_id
            )
        })
    }

    fn record_vote(
        &mut self,
        vote: ReviewerVoted,
        reviewer: String,
        ts: DateTime<Utc>,
        position: usize,
    ) {
        let previous = self.rounds.last();
        let previous_ids = previous.map_or(Some(&[][..]), |round| {
            round
                .blocking_threads
                .as_ref()
                .map(|links| links.ids.as_slice())
        });
        let blocking_threads = if vote.vote == VoteType::Lgtm {
            Some(ThreadIds::new(Vec::new()))
        } else {
            vote.blocking_threads.map(ThreadIds::new)
        };
        let (new, carried) = if let (Some(before), Some(now)) = (previous_ids, &blocking_threads) {
            let before: HashSet<_> = before.iter().collect();
            let (carried, new) = now.ids.iter().cloned().partition(|id| before.contains(id));
            (Some(ThreadIds::new(new)), Some(ThreadIds::new(carried)))
        } else {
            (None, None)
        };
        let resolved = previous_ids.map(|ids| {
            ThreadIds::new(
                ids.iter()
                    .filter(|id| self.threads[*id].disposition != Disposition::StillOpen)
                    .cloned()
                    .collect(),
            )
        });
        let reopened = previous_ids.map(|ids| {
            ThreadIds::new(
                ids.iter()
                    .filter(|id| {
                        self.threads[*id]
                            .changes
                            .iter()
                            .rev()
                            .take_while(|change| {
                                previous.is_some_and(|round| change.position > round.position)
                            })
                            .any(|change| change.disposition == Disposition::StillOpen)
                    })
                    .cloned()
                    .collect(),
            )
        });
        let prior_blocker_dispositions = previous_ids.map(|ids| {
            ids.iter()
                .map(|id| {
                    let thread = &self.threads[id];
                    let change = thread.changes.last();
                    PriorDisposition {
                        thread_id: id.clone(),
                        disposition: thread.disposition,
                        reason: change.and_then(|change| change.reason.clone()),
                        reference: change.and_then(|change| change.reference.clone()),
                    }
                })
                .collect()
        });
        self.rounds.push(ReviewRound {
            position,
            round: self.next_round(),
            reviewer,
            ts,
            vote_id: vote.vote_id,
            vote: vote.vote,
            reason: vote.reason,
            target_commit: vote.target_commit,
            blocking_threads,
            new,
            carried,
            resolved,
            reopened,
            prior_blocker_dispositions,
        });
    }
}

fn require_review(expected: &str, actual: &str) -> Result<()> {
    if expected != actual {
        bail!("Review history for {expected} contains an event for {actual}");
    }
    Ok(())
}
