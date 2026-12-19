use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

struct Repo(TempDir);

impl Repo {
    fn new() -> Self {
        let repo = Self(tempdir().expect("temp directory"));
        repo.git(&["init", "-b", "main"]);
        repo.git(&["config", "user.name", "Test"]);
        repo.git(&["config", "user.email", "test@example.org"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.seal("author", &["init"]);
        repo
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn invoke(&self, agent: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_seal"))
            .current_dir(self.root())
            .args(["--scm", "git", "--agent", agent])
            .args(args)
            .output()
            .expect("run seal")
    }

    fn seal(&self, agent: &str, args: &[&str]) -> String {
        success(self.invoke(agent, args))
    }

    fn json(&self, agent: &str, args: &[&str]) -> Value {
        serde_json::from_str(&self.seal(agent, &[&["--format", "json"][..], args].concat()))
            .expect("valid JSON")
    }

    fn git(&self, args: &[&str]) -> String {
        success(
            Command::new("git")
                .current_dir(self.root())
                .args(args)
                .output()
                .expect("run git"),
        )
        .trim()
        .to_string()
    }

    fn commit(&self, contents: &str) -> String {
        fs::write(self.root().join("code.txt"), contents).expect("write code");
        self.git(&["add", "code.txt"]);
        self.git(&["commit", "-m", "edit code"]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn create(&self, base: &str) -> String {
        field(
            &self.json(
                "author",
                &[
                    "reviews",
                    "create",
                    "--title",
                    "Test review",
                    "--base",
                    base,
                ],
            ),
            "review_id",
        )
    }

    fn start(&self) -> (String, String, String) {
        let base = self.commit("base\n");
        self.git(&["checkout", "--detach"]);
        let a = self.commit("first\nbug\nthird\nother bug\nfifth\nadvisory\n");
        let review = self.create(&base);
        (review, base, a)
    }

    fn retarget(&self, review: &str, base: &str) {
        self.seal("author", &["reviews", "retarget", review, "--base", base]);
    }

    fn verify(&self, review: &str, reviewer: &str) -> Value {
        self.json(
            "reader",
            &["reviews", "verify", review, "--reviewer", reviewer],
        )
    }

    fn rounds(&self, review: &str, reviewer: &str) -> Value {
        self.json(
            "reader",
            &["reviews", "rounds", review, "--reviewer", reviewer],
        )
    }

    fn finding(&self, review: &str, line: &str, body: &str) -> String {
        field(
            &self.json(
                "alice",
                &[
                    "comment",
                    review,
                    "--file",
                    "code.txt",
                    "--line",
                    line,
                    "--severity",
                    "high",
                    "--category",
                    "regression",
                    body,
                ],
            ),
            "thread_id",
        )
    }

    fn block(&self, review: &str, links: &str) -> Value {
        self.json(
            "alice",
            &[
                "block",
                review,
                "--threads",
                links,
                "--reason",
                "Needs work",
            ],
        )
    }

    fn log(&self, review: &str) -> PathBuf {
        self.root()
            .join(".seal/reviews")
            .join(review)
            .join("events.jsonl")
    }
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8")
}

fn failure(output: Output, contains: &str) {
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(contains), "{stderr}");
}

fn field(value: &Value, name: &str) -> String {
    value[name].as_str().expect(name).to_string()
}

#[test]
fn ignored_changes_are_not_an_empty_verification_diff() {
    let repo = Repo::new();
    let (review, base, _) = repo.start();
    repo.block(&review, "");
    repo.commit("updated\n");
    repo.retarget(&review, &base);
    fs::write(repo.root().join(".sealignore"), "code.txt\n").unwrap();

    for reviewer in ["alice", "first-time"] {
        let view = repo.verify(&review, reviewer);
        assert_eq!(view["complete"], false);
        assert!(view["diff"].is_null());
        assert_eq!(view["missing"][0]["kind"], "diff");
        failure(
            repo.invoke(
                "reader",
                &["diff", &review, "--since-last-vote", "--reviewer", reviewer],
            ),
            ".sealignore",
        );
    }
}

#[test]
fn focused_rounds_follow_each_reviewers_votes_and_historical_dispositions() {
    let repo = Repo::new();
    let (review, base, a) = repo.start();
    let first = repo.verify(&review, "alice");
    assert_eq!(first["next_round"], 1);
    assert_eq!(first["scope"], "full_review");
    assert_eq!(first["persisted_base"], base);
    assert_eq!(first["diff"]["from_commit"], base);
    assert_eq!(first["diff"]["to_commit"], a);
    assert_eq!(first["prior_blockers"], json!([]));
    assert_eq!(first["complete"], true);

    let fixed = repo.finding(&review, "2", "Fix the first bug");
    let carried = repo.finding(&review, "4", "Fix the other bug");
    let advisory = field(
        &repo.json(
            "alice",
            &[
                "comment",
                &review,
                "--file",
                "code.txt",
                "--line",
                "6",
                "Advisory only",
            ],
        ),
        "thread_id",
    );
    let vote_a = repo.block(&review, &format!("{fixed},{carried}"));
    assert_eq!(vote_a["blocking_threads"], json!([fixed, carried]));
    repo.seal("bob", &["lgtm", &review]);
    repo.seal("bob", &["lgtm", &review]);
    repo.seal("author", &["reply", &fixed, "Confirmed; working on it"]);
    repo.seal("someone", &["reply", &fixed, "Non-author response"]);
    repo.seal("author", &["reply", &advisory, "Unrelated discussion"]);

    repo.commit("first\nbug\nthird\nother bug\nfifth\nadvisory changed\n");
    repo.retarget(&review, &base);
    let b = repo.commit("first\nfixed\nthird\nother bug\nfifth\nadvisory changed\n");
    repo.retarget(&review, &base);
    repo.seal(
        "author",
        &["reviews", "request", &review, "--reviewers", "alice,bob"],
    );
    repo.seal(
        "author",
        &[
            "threads",
            "resolve",
            &fixed,
            "--disposition",
            "fixed",
            "--reason",
            "Applied fix",
        ],
    );
    repo.seal(
        "author",
        &[
            "threads",
            "resolve",
            &carried,
            "--reason",
            "Thought it was fixed",
        ],
    );
    repo.seal(
        "alice",
        &[
            "threads",
            "reopen",
            &carried,
            "--reason",
            "Still reproduces",
        ],
    );
    repo.seal(
        "author",
        &[
            "threads",
            "resolve",
            &advisory,
            "--disposition",
            "deferred",
            "--reason",
            "Can follow up",
            "--reference",
            "ticket:123",
        ],
    );

    let second = repo.verify(&review, "alice");
    assert_eq!(second["scope"], "since_last_vote");
    assert_eq!(second["next_round"], 2);
    assert_eq!(second["current_target"], b);
    assert_eq!(second["previous_vote"]["vote_id"], vote_a["vote_id"]);
    assert_eq!(second["diff"]["from_commit"], a);
    assert_eq!(second["diff"]["to_commit"], b);
    assert_eq!(
        second["diff"]["patch"]
            .as_str()
            .expect("patch")
            .matches("+fixed")
            .count(),
        1
    );
    assert_eq!(
        second["prior_blockers"].as_array().expect("blockers").len(),
        2
    );
    assert_eq!(second["prior_blockers"][0]["disposition"], "fixed");
    assert_eq!(second["prior_blockers"][0]["anchor_commit"], a);
    assert_eq!(second["prior_blockers"][0]["finding"]["severity"], "high");
    assert_eq!(second["prior_blockers"][0]["outdated"], true);
    assert_eq!(
        second["prior_blockers"][0]["location"]["status"],
        "modified"
    );
    assert_eq!(
        second["prior_blockers"][0]["author_responses"][0]["body"],
        "Confirmed; working on it"
    );
    assert_eq!(
        second["prior_blockers"][0]["author_responses"]
            .as_array()
            .expect("replies")
            .len(),
        1
    );
    assert_eq!(second["prior_blockers"][1]["disposition"], "still_open");
    assert_eq!(
        second["prior_blockers"][1]["changes"][0]["disposition"],
        "resolved_unknown"
    );
    assert!(!second.to_string().contains("Unrelated discussion"));
    let bob = repo.verify(&review, "bob");
    assert_eq!(bob["next_round"], 3);
    assert_eq!(bob["prior_blockers"], json!([]));
    assert_eq!(bob["diff"]["from_commit"], a);

    let advisory_info = repo.json("reader", &["threads", "show", &advisory, "--no-context"]);
    assert_eq!(advisory_info["disposition"], "deferred");
    assert_eq!(
        advisory_info["disposition_history"][0]["reference"],
        "ticket:123"
    );
    repo.seal(
        "author",
        &[
            "threads",
            "reopen",
            &advisory,
            "--reason",
            "Track here again",
            "--reference",
            "ticket:124",
        ],
    );
    let reopened = repo.json("reader", &["threads", "show", &advisory, "--no-context"]);
    assert_eq!(reopened["thread_id"], advisory);
    assert_eq!(reopened["commit_hash"], a);
    assert_eq!(reopened["disposition"], "still_open");
    assert_eq!(
        reopened["disposition_history"][0]["reference"],
        "ticket:123"
    );
    assert_eq!(
        reopened["disposition_history"][1]["reference"],
        "ticket:124"
    );

    let new = repo.finding(&review, "4", "Different regression at the same line");
    assert_ne!(new, carried);
    let vote_b = repo.block(&review, &format!("{carried},{new}"));
    let c = repo.commit("first\nfixed\nthird\nsecond fix\nfifth\nadvisory changed\n");
    repo.retarget(&review, &base);
    repo.seal(
        "author",
        &[
            "threads",
            "resolve",
            &carried,
            "--disposition",
            "dismissed",
            "--reason",
            "No longer applies",
        ],
    );

    let third = repo.verify(&review, "alice");
    assert_eq!(third["next_round"], 3);
    assert_eq!(third["diff"]["from_commit"], b);
    assert_eq!(third["diff"]["to_commit"], c);
    assert_eq!(third["previous_vote"]["new"]["ids"], json!([new]));
    assert_eq!(third["previous_vote"]["carried"]["ids"], json!([carried]));
    assert_eq!(third["previous_vote"]["resolved"]["ids"], json!([fixed]));
    assert_eq!(third["previous_vote"]["reopened"]["ids"], json!([carried]));
    assert_eq!(
        third["previous_vote"]["prior_blocker_dispositions"][1]["disposition"],
        "still_open"
    );
    assert_eq!(third["prior_blockers"][0]["disposition"], "dismissed");
    assert_eq!(third["prior_blockers"][1]["first_reported_round"], 2);
    assert_eq!(third["prior_blockers"][1]["first_reported_target"], b);
    let diff = repo.json(
        "reader",
        &["diff", &review, "--since-last-vote", "--reviewer", "alice"],
    );
    assert_eq!(diff["diff"], third["diff"]["patch"]);
    let text = repo.seal(
        "reader",
        &[
            "reviews",
            "rounds",
            &review,
            "--reviewer",
            "alice",
            "--format",
            "text",
        ],
    );
    assert!(
        text.contains("next round 3") && text.contains(&format!("carried: 1 ({carried})")),
        "{text}"
    );
    let text = repo.seal(
        "reader",
        &[
            "reviews",
            "verify",
            &review,
            "--reviewer",
            "alice",
            "--format",
            "text",
        ],
    );
    assert!(
        text.contains(&format!("{b}..{c}")) && text.contains(&new),
        "{text}"
    );
    let saved_rounds = repo.rounds(&review, "alice");
    assert_eq!(saved_rounds["rounds"][1]["vote_id"], vote_b["vote_id"]);
    repo.seal("author", &["sync", "--rebuild"]);
    assert_eq!(repo.rounds(&review, "alice"), saved_rounds);
    assert_eq!(repo.verify(&review, "alice"), third);
}

#[test]
fn invalid_blocker_sets_write_nothing_and_same_target_votes_are_distinct() {
    let repo = Repo::new();
    let (review, base, a) = repo.start();
    let valid = repo.finding(&review, "2", "Valid blocker");
    let resolved = repo.finding(&review, "3", "Resolved blocker");
    let other_review = repo.create(&base);
    let cross_review = repo.finding(&other_review, "2", "Unrelated");
    repo.seal(
        "author",
        &["threads", "resolve", &resolved, "--reason", "Closed"],
    );
    let original = fs::read(repo.log(&review)).expect("log");
    for (invalid, error) in [
        ("bad-id", "absent from review"),
        (cross_review.as_str(), "absent from review"),
        (resolved.as_str(), "is resolved"),
        (valid.as_str(), "Duplicate blocking thread"),
        ("", "absent from review"),
    ] {
        failure(
            repo.invoke(
                "alice",
                &[
                    "block",
                    &review,
                    "--threads",
                    &format!("{valid},{invalid}"),
                    "--reason",
                    "Invalid",
                ],
            ),
            error,
        );
        assert_eq!(
            fs::read(repo.log(&review)).expect("still present"),
            original
        );
    }
    let first = repo.block(&review, &valid);
    let second = repo.block(&review, &valid);
    assert_ne!(first["vote_id"], second["vote_id"]);
    let repeat = repo.verify(&review, "alice");
    assert_eq!(repeat["next_round"], 3);
    assert_eq!(repeat["diff"]["from_commit"], a);
    assert_eq!(repeat["diff"]["to_commit"], a);
    assert_eq!(repeat["diff"]["patch"], "");
    assert_eq!(repeat["previous_vote"]["carried"]["ids"], json!([valid]));
    let explicit_empty = repo.block(&review, "");
    assert_eq!(explicit_empty["blocking_threads"], json!([]));
    assert_eq!(repo.verify(&review, "alice")["prior_blockers"], json!([]));
    repo.seal("alice", &["lgtm", &review]);
    assert_eq!(
        repo.json("reader", &["reviews", "show", &review])["status"],
        "approved"
    );
    let new = repo.commit("later change\n");
    repo.retarget(&review, &base);
    let verify = repo.verify(&review, "alice");
    assert_eq!(verify["diff"]["from_commit"], a);
    assert_eq!(verify["diff"]["to_commit"], new);
    failure(
        repo.invoke("author", &["reviews", "mark-merged", &review]),
        "unapproved review",
    );
}

#[test]
fn history_and_object_loss_are_explicit_and_legacy_block_links_remain_unknown() {
    let repo = Repo::new();
    let (review, base, a) = repo.start();
    let log = repo.log(&review);
    let created = fs::read_to_string(&log).expect("created");
    let legacy_block = json!({
        "event": "ReviewerVoted", "author": "alice", "ts": "2000-01-01T00:00:00Z",
        "data": { "review_id": review, "vote": "block", "reason": "Legacy prose only", "target_commit": a },
    });
    fs::write(&log, format!("{created}{legacy_block}\n")).expect("legacy block");
    let legacy = repo.verify(&review, "alice");
    assert_eq!(legacy["next_round"], 2);
    assert_eq!(legacy["previous_vote"]["vote_id"], Value::Null);
    assert_eq!(legacy["prior_blockers"], Value::Null);
    assert_eq!(legacy["diff"]["patch"], "");
    assert_eq!(legacy["complete"], false);
    assert_eq!(legacy["missing"][0]["kind"], "blocker_links");
    let before_rebuild = repo.rounds(&review, "alice");
    repo.seal("author", &["sync", "--rebuild"]);
    assert_eq!(repo.rounds(&review, "alice"), before_rebuild);

    // Test genuinely missing SCM history without destructive object removal.
    let missing_oid = "1111111111111111111111111111111111111111";
    let unavailable_vote = json!({
        "event": "ReviewerVoted", "author": "alice", "ts": "1999-01-01T00:00:00Z",
        "data": { "review_id": review, "vote": "lgtm", "target_commit": missing_oid },
    });
    fs::write(
        &log,
        format!("{created}{legacy_block}\n{unavailable_vote}\n"),
    )
    .expect("missing commit fixture");
    let missing_object = repo.verify(&review, "alice");
    assert_eq!(missing_object["next_round"], 3);
    assert_eq!(missing_object["current_target"], a);
    assert_eq!(
        missing_object["previous_vote"]["target_commit"],
        missing_oid
    );
    assert_eq!(missing_object["diff"], Value::Null);
    assert_eq!(missing_object["missing"][0]["kind"], "diff");
    assert!(
        missing_object["missing"][0]["detail"]
            .as_str()
            .expect("explanation")
            .contains(missing_oid)
    );
    failure(
        repo.invoke(
            "reader",
            &["diff", &review, "--since-last-vote", "--reviewer", "alice"],
        ),
        missing_oid,
    );
    assert_eq!(repo.json("reader", &["diff", &review])["base_commit"], base);

    let no_target = json!({
        "event": "ReviewerVoted", "author": "alice", "ts": "1998-01-01T00:00:00Z",
        "data": { "review_id": review, "vote": "block", "reason": "No recorded vote target" },
    });
    fs::write(
        &log,
        format!("{created}{legacy_block}\n{unavailable_vote}\n{no_target}\n"),
    )
    .expect("historical votes");
    let unknown_target = repo.verify(&review, "alice");
    assert_eq!(
        unknown_target["previous_vote"]["target_commit"],
        Value::Null
    );
    failure(
        repo.invoke(
            "reader",
            &["diff", &review, "--since-last-vote", "--reviewer", "alice"],
        ),
        "no recorded target",
    );

    // Restore a valid-looking prefix. The prior projection knows about the
    // missing votes, so this must not be reported as a fresh first review.
    fs::write(&log, &created).expect("truncated log");
    let incomplete = repo.verify(&review, "alice");
    assert_eq!(incomplete["history_complete"], false);
    assert_eq!(incomplete["next_round"], Value::Null);
    assert_eq!(incomplete["prior_blockers"], Value::Null);
    assert_eq!(incomplete["diff"], Value::Null);
    assert_eq!(incomplete["missing"][0]["kind"], "history");
    assert_eq!(repo.rounds(&review, "alice")["rounds"], Value::Null);
    fs::rename(&log, repo.root().join("missing-review-backup")).expect("move log");
    assert_eq!(repo.verify(&review, "alice")["history_complete"], false);
    failure(
        repo.invoke(
            "reader",
            &["diff", &review, "--since-last-vote", "--reviewer", "alice"],
        ),
        "unreadable review history",
    );
}

#[test]
fn jj_verification_pins_the_voted_commit_across_retarget() {
    let dir = tempdir().expect("directory");
    let jj = |args: &[&str]| {
        Command::new("jj")
            .current_dir(dir.path())
            .args(args)
            .output()
    };
    if jj(&["--version"]).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) {
        return;
    }
    let jj = |args: &[&str]| success(jj(args).expect("run jj"));
    jj(&["git", "init"]);
    jj(&["config", "set", "--repo", "user.name", "Test"]);
    jj(&["config", "set", "--repo", "user.email", "test@example.org"]);
    fs::write(dir.path().join(".gitignore"), ".seal/\n")
        .expect("ignore review metadata for the test");
    jj(&["commit", "-m", "base"]);
    fs::write(dir.path().join("code.txt"), "bug\n").expect("write finding source");
    let base = jj(&["log", "-r", "@-", "--no-graph", "-T", "commit_id"]);

    let seal_text = |agent: &str, args: &[&str]| {
        success(
            Command::new(env!("CARGO_BIN_EXE_seal"))
                .current_dir(dir.path())
                .args(["--scm", "jj", "--agent", agent, "--format", "json"])
                .args(args)
                .output()
                .expect("run seal"),
        )
    };
    seal_text("author", &["init"]);
    let seal = |agent: &str, args: &[&str]| -> Value {
        serde_json::from_str(&seal_text(agent, args)).expect("JSON")
    };
    let review = field(
        &seal(
            "author",
            &["reviews", "create", "--title", "JJ review", "--base", &base],
        ),
        "review_id",
    );
    let thread = field(
        &seal(
            "alice",
            &[
                "comment",
                &review,
                "--file",
                "code.txt",
                "--line",
                "1",
                "--severity",
                "high",
                "Fix this",
            ],
        ),
        "thread_id",
    );
    let vote = seal(
        "alice",
        &["block", &review, "--threads", &thread, "--reason", "Broken"],
    );
    jj(&["new"]);
    fs::write(dir.path().join("code.txt"), "fixed\n").expect("fix source");
    let target = seal("author", &["reviews", "retarget", &review, "--base", &base]);
    let verify = seal(
        "reader",
        &["reviews", "verify", &review, "--reviewer", "alice"],
    );
    assert_eq!(verify["complete"], true);
    assert_eq!(verify["diff"]["from_commit"], vote["voted_commit"]);
    assert_eq!(verify["diff"]["to_commit"], target["target_commit"]);
    assert!(
        verify["diff"]["patch"]
            .as_str()
            .expect("patch")
            .contains("+fixed")
    );
    assert_eq!(verify["prior_blockers"][0]["outdated"], true);
}

#[test]
fn capability_detection_does_not_need_a_repo_or_scm() {
    let dir = tempdir().expect("directory");
    let output = success(
        Command::new(env!("CARGO_BIN_EXE_seal"))
            .current_dir(dir.path())
            .args(["capabilities", "--format", "json"])
            .output()
            .expect("check capabilities"),
    );
    let value: Value = serde_json::from_str(&output).expect("JSON capabilities");
    assert_eq!(value["capabilities"]["focused_rereview"], 1);
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
}
