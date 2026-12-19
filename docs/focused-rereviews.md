# Focused re-reviews

Use the same review ID after committing fixes and retargeting. Seal will keep each
reviewer's vote history while requiring a fresh approval for the new target.

```sh
seal --agent alice comment cr-a1b2 --file src/lib.rs --line 42 \
  --severity high --category regression "Retry never exits on a permanent error"
seal --agent alice block cr-a1b2 --threads th-a1c2,th-b2c3 \
  --reason "Retry and timeout fixes are still outstanding"

seal --agent author reply th-a1c2 "Fixed the exit condition and added a regression test"
seal --agent author threads resolve th-a1c2 --disposition fixed --reason "Applied the fix"
seal --agent author reviews retarget cr-a1b2
seal --agent author reviews request cr-a1b2 --reviewers alice

seal reviews verify cr-a1b2 --reviewer alice --format json
seal diff cr-a1b2 --since-last-vote --reviewer alice --format json
seal reviews rounds cr-a1b2 --reviewer alice --format json
```

`--threads` accepts exact IDs of open threads in that review. Duplicate, unknown,
cross-review, or resolved IDs reject the whole vote. Without `--threads`, a BLOCK
still records its reason, but its blocker set is unknown (`null`). Pass
`--threads ''` to explicitly record an empty set. This still casts a BLOCK.
An LGTM always has an empty blocker set. Thread disposition never casts or clears
a vote.

`--severity` and `--category` are optional reviewer-supplied strings. Either
flag creates a new finding thread, even if another thread anchors to the same
line. Use `seal reply` to add to a specific existing thread. A finding's first
reported round is its reporter's prior vote count plus one at creation, and its
first reported target is the pinned commit. Its category describes what the
reviewer reported; neither a new thread nor a changed anchor establishes that
the underlying problem is new.

`seal threads resolve <id> --disposition fixed|deferred|dismissed --reason "..."`
records a structured outcome. `--reference` accepts a generic external reference
such as `ticket:123` or a URL. Legacy or untyped resolutions appear as
`resolved_unknown`; they aren't counted as fixes. `seal threads reopen <id>
--reason "..."` sets the current disposition to `still_open` without discarding
the original anchor, previous resolution, or reference. Reopening also accepts
`--reference` with a reason. `seal threads show <id> --format json` includes the
finding fields and `disposition_history`.

## Verification JSON

Selected fields from `reviews verify`, with the second blocker omitted:

```json
{
  "review_id": "cr-a1b2",
  "reviewer": "alice",
  "scope": "since_last_vote",
  "next_round": 2,
  "current_target": "bbbbbbbb",
  "persisted_base": "00000000",
  "previous_vote": {
    "round": 1,
    "vote_id": "vote-930a4d3547c3f064e6efcc4178787530",
    "vote": "block",
    "target_commit": "aaaaaaaa",
    "blocking_threads": {"ids": ["th-a1c2", "th-b2c3"], "count": 2}
  },
  "prior_blockers": [
    {
      "thread_id": "th-a1c2",
      "anchor_commit": "aaaaaaaa",
      "file_path": "src/lib.rs",
      "selection_start": 42,
      "selection_end": null,
      "first_reported_target": "aaaaaaaa",
      "first_reported_round": 1,
      "finding": {"severity": "high", "category": "regression"},
      "disposition": "fixed",
      "changes": [{"disposition": "fixed", "reason": "Applied the fix", "reference": null}],
      "outdated": true,
      "location": {"status": "modified", "current_start": null, "current_end": null},
      "author_responses": [{"author": "author", "body": "Fixed the exit condition and added a regression test"}]
    }
  ],
  "diff": {
    "from_commit": "aaaaaaaa",
    "to_commit": "bbbbbbbb",
    "ignored_count": 0,
    "patch": "diff --git ..."
  },
  "history_complete": true,
  "complete": true,
  "missing": [],
  "fallback_command": null
}
```

`prior_blockers` includes only the selected reviewer's previous linked threads,
including ones that have since closed or reopened. Each entry includes its
original anchor, current location if known, initial comment if recorded,
disposition history, and comments by the review author appended after the vote.
Use `seal review <id>` or `seal threads show <thread-id>` for other discussion.

Seal compares exact snapshots. Before the first vote the scope is `full_review`
and the baseline is the persisted base. After a vote it is `since_last_vote`
and the baseline is that vote's recorded commit, including after a rebase or
intermediate retargets. Both diff commands respect `.sealignore`; the scoped
diffs report the number of excluded files. If every change is ignored, verification
reports an incomplete diff and `diff --since-last-vote` fails. A known same-target diff can have
an empty patch. A missing baseline, target, object, or event history never
does. Verify reports missing data in `missing` and sets unknown fields to
`null`; `diff --since-last-vote` exits nonzero if it cannot compute the scoped
patch. A legacy BLOCK can have a known diff and unknown blocker links.

When verification reports a fallback, the caller must choose it explicitly.
For a full review use `seal diff <id>` after checking its range; this retains
the existing full-diff behavior, including its parent-based fallback for legacy
bases. Recover broken or stale history before relying on rounds or blocker
counts. A syntactically valid older stream is detectable as truncated when the
local index previously saw a longer stream. Without any evidence of the
missing tail, it cannot be distinguished from an intact stream.

## Rounds JSON

Selected fields from `reviews rounds`:

```json
{
  "review_id": "cr-a1b2",
  "reviewer": "alice",
  "next_round": 3,
  "history_complete": true,
  "complete": true,
  "history_error": null,
  "rounds": [
    {"round": 1, "vote": "block", "target_commit": "aaaaaaaa"},
    {
      "round": 2,
      "vote": "block",
      "target_commit": "bbbbbbbb",
      "blocking_threads": {"ids": ["th-b2c3", "th-d4e5"], "count": 2},
      "new": {"ids": ["th-d4e5"], "count": 1},
      "carried": {"ids": ["th-b2c3"], "count": 1},
      "resolved": {"ids": ["th-a1c2"], "count": 1},
      "reopened": {"ids": [], "count": 0},
      "prior_blocker_dispositions": [
        {"thread_id": "th-a1c2", "disposition": "fixed", "reason": "Applied the fix", "reference": null},
        {"thread_id": "th-b2c3", "disposition": "still_open", "reason": null, "reference": null}
      ]
    }
  ]
}
```

Each vote consumes a round, even if it repeats a decision on the same commit.
Retargets and requests don't consume rounds. Reviewers have independent
baselines. Rounds and replies follow append order, not wall-clock timestamps.
`new` means linked now but not in this reviewer's immediately previous vote;
`carried` is the intersection of those two sets. `resolved` counts prior
blockers closed at this vote (with any disposition), and `reopened` counts
prior blockers reopened at least once between the votes. A thread can be in
both sets if it reopened and then closed again before the vote. The disposition
snapshot describes prior blockers as they stood at the vote itself.
`null` means unknown; `{"ids": [], "count": 0}` means known empty.

## Capability check

Run `seal capabilities --format json`, even outside a repository:

```json
{
  "version": "0.30.2",
  "capabilities": {"focused_rereview": 1}
}
```

Check `capabilities.focused_rereview == 1` before using the commands and fields
documented here. Older installations may reject `capabilities` or omit this
entry. Use the existing full review commands in that case. No vote history
inference or event-file handling is required in API clients.
