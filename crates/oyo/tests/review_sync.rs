#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::Connection;
use serde_json::{json, Value};

/// Answers for one pull request and appends each new comment to `posted`.
const FAKE_GH: &str = r#"#!/bin/sh
cd "$FAKE_GH_DIR" || exit 98
case "$*" in
  "api graphql "*unresolveReviewThread*) echo unresolved >> mutations; cat resolved.json ;;
  "api graphql "*mutation*) echo resolved >> mutations; cat resolved.json ;;
  "api graphql "*) cat threads.json ;;
  "api user "*) echo '{"login":"me"}' ;;
  "api repos/owner/repo "*) echo '{"full_name":"owner/repo"}' ;;
  "pr view "*) cat pr.json ;;
  *" -X POST repos/owner/repo/pulls/7/comments/101/replies "*)
    cat >> posted
    echo >> posted
    cat reply.json ;;
  *" -X POST repos/owner/repo/pulls/7/comments "*)
    body=$(cat)
    case "$body" in
      *'"body":"oversized"'*) echo 'gh: Payload Too Large (HTTP 413)' >&2; exit 1 ;;
      *'"body":"gone"'*) echo 'gh: Gone (HTTP 410)' >&2; exit 1 ;;
      *'"body":"invalid"'*) echo 'gh: Invalid input (HTTP 422)' >&2; exit 1 ;;
    esac
    printf '%s\n' "$body" >> posted
    if [ -n "$GH_DEBUG$DEBUG" ]; then echo '> {"body":"see (HTTP 413)"}' >&2; fi
    if [ -e refuse ]; then cat refuse >&2; exit 1; fi
    if [ -e lose-answer ]; then
      echo 'error connecting to api.github.com' >&2
      exit 1
    fi
    cat comment.json ;;
  "api repos/owner/repo/pulls/7/comments "*) cat comments.json ;;
  "api repos/owner/repo/issues/7/comments "*)
    # Holds a pull that already has the comments, for 20 seconds at most.
    if [ -e hold ]; then : > held; fi
    tries=0
    while [ -e hold ] && [ "$tries" -lt 400 ]; do tries=$((tries + 1)); sleep 0.05; done
    echo '[]' ;;
  "api repos/owner/repo/pulls/7/reviews "*) echo '[]' ;;
  *) echo "unexpected gh call: $*" >&2; exit 98 ;;
esac
"#;

struct Checkout {
    dir: PathBuf,
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Checkout {
    /// A branch with a pull request and one comment that was not pushed.
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let checkout = Self {
            dir: std::env::temp_dir().join(format!("oyo-sync-{}-{number}", std::process::id())),
        };
        for name in ["repo", "bin", "gh", "config/oyo"] {
            fs::create_dir_all(checkout.dir.join(name)).unwrap();
        }
        fs::write(checkout.dir.join("config/oyo/config.toml"), "").unwrap();
        let gh = checkout.dir.join("bin/gh");
        fs::write(&gh, FAKE_GH).unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();

        checkout.git(&["init", "-qb", "main"]);
        checkout.git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo.git",
        ]);
        checkout.commit("base");
        let base = checkout.git(&["rev-parse", "HEAD"]);
        checkout.git(&["checkout", "-qb", "feature"]);
        checkout.commit("changed");
        let head = checkout.git(&["rev-parse", "HEAD"]);
        checkout.answer(
            "pr.json",
            json!({
                "number": 7, "title": "Change", "url": "https://github.com/owner/repo/pull/7",
                "baseRefName": "main", "headRefName": "feature",
                "baseRefOid": base.trim(), "headRefOid": head.trim(),
                "author": {"login": "me"}, "reviews": [], "reviewRequests": []
            }),
        );
        let comment = json!({
            "id": 101, "body": "mine", "path": "file.txt", "line": 1, "side": "RIGHT",
            "commit_id": head.trim(), "user": {"login": "me"},
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        });
        checkout.answer("comment.json", comment.clone());
        checkout.answer("comments.json", json!([comment]));
        let mut reply = comment;
        reply["id"] = json!(102);
        reply["in_reply_to_id"] = json!(101);
        checkout.answer("reply.json", reply);
        let threads = json!({
            "nodes": [{
                "id": "thread", "isResolved": false,
                "comments": {
                    "nodes": [{"fullDatabaseId": "101"}],
                    "pageInfo": {"hasNextPage": false, "endCursor": null}
                }
            }],
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        });
        checkout.answer(
            "threads.json",
            json!({"data": {"repository": {"pullRequest": {"reviewThreads": threads}}}}),
        );
        checkout.add("mine");
        checkout
    }

    fn add(&self, body: &str) {
        let added = self.review(&[
            "comment",
            "new",
            "-t",
            "main...feature",
            "--file",
            "file.txt",
            "--new-line",
            "1",
            "--body",
            body,
        ]);
        assert!(added.status.success(), "{added:?}");
    }

    fn answer(&self, name: &str, value: Value) {
        fs::write(self.dir.join("gh").join(name), value.to_string()).unwrap();
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(self.dir.join("repo"))
            .args(["-c", "user.name=Review Test"])
            .args(["-c", "user.email=review@example.test"])
            .args(["-c", "commit.gpgsign=false"])
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn commit(&self, line: &str) {
        fs::write(self.dir.join("repo/file.txt"), format!("{line}\n")).unwrap();
        self.git(&["add", "file.txt"]);
        self.git(&["commit", "-qm", line]);
    }

    fn review(&self, args: &[&str]) -> Output {
        let path = std::env::var("PATH").unwrap();
        Command::new(env!("CARGO_BIN_EXE_oy"))
            .current_dir(self.dir.join("repo"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("PATH", format!("{}:{path}", self.dir.join("bin").display()))
            .env("FAKE_GH_DIR", self.dir.join("gh"))
            .env("GH_DEBUG", "api")
            .env("DEBUG", "api")
            .args(["--review-dir", self.dir.join("reviews").to_str().unwrap()])
            .arg("review")
            .args(args)
            .arg("--json")
            .output()
            .unwrap()
    }

    /// Runs a sync that must succeed or fail as given, and returns its JSON.
    fn sync(&self, action: &str, success: bool) -> Value {
        let output = self.review(&[action]);
        assert_eq!(output.status.success(), success, "{output:?}");
        assert_eq!(output.stderr.is_empty(), success, "{output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["ok"], success, "{value}");
        value
    }

    fn posted(&self) -> usize {
        fs::read_to_string(self.dir.join("gh/posted")).map_or(0, |posted| posted.lines().count())
    }

    fn path(&self, name: &str) -> PathBuf {
        let workspace = fs::read_dir(self.dir.join("reviews")).unwrap().next();
        workspace.unwrap().unwrap().path().join(name)
    }

    fn open(&self, name: &str) -> Connection {
        Connection::open(self.path(name)).unwrap()
    }

    /// Makes the database refuse the rows that match, as a lock or a full disk would.
    fn refuse_saves(&self, table_and_condition: &str) {
        self.open("review.db")
            .execute_batch(&format!(
                "CREATE TRIGGER refuse BEFORE INSERT ON {table_and_condition}
                 BEGIN SELECT RAISE(ABORT, 'refused'); END"
            ))
            .unwrap();
    }

    fn allow_saves(&self) {
        self.open("review.db")
            .execute_batch("DROP TRIGGER refuse")
            .unwrap();
    }
}

#[test]
fn push_posts_nothing_when_the_review_cannot_be_saved() {
    let checkout = Checkout::new();
    checkout.refuse_saves("reviews");
    assert_eq!(checkout.sync("push", false)["created"], 0);
    assert_eq!(checkout.posted(), 0);

    checkout.allow_saves();
    assert_eq!(checkout.sync("push", true)["created"], 1);
    assert_eq!(checkout.posted(), 1);
}

#[test]
fn sync_reports_a_save_that_failed_after_posting_and_does_not_post_again() {
    let checkout = Checkout::new();
    checkout.refuse_saves("comments WHEN json_extract(NEW.comment_json, '$.provider') IS NOT NULL");
    assert_eq!(checkout.sync("push", false)["created"], 1);
    checkout.sync("pull", false);

    checkout.allow_saves();
    checkout.sync("pull", true);
    assert_eq!(checkout.sync("push", true)["created"], 0);
    assert_eq!(checkout.posted(), 1);
    let status: Value = serde_json::from_slice(&checkout.review(&["status"]).stdout).unwrap();
    assert_eq!(status["commentCount"], 1, "{status}");
}

#[test]
fn rejected_comment_does_not_hide_or_repeat_a_successful_sibling() {
    for body in ["invalid", "gone"] {
        let checkout = Checkout::new();
        checkout.add(body);
        assert_eq!(checkout.sync("push", false)["created"], 1);
        assert_eq!(checkout.sync("push", false)["created"], 0);
        assert_eq!(checkout.posted(), 1);
    }
}

#[test]
fn oversized_comment_can_be_corrected_after_http_413() {
    let checkout = Checkout::new();
    let edit = |body: &str| {
        checkout
            .open("review.db")
            .execute(
                "UPDATE comments SET comment_json = json_set(comment_json, '$.body', ?1)",
                [body],
            )
            .unwrap();
    };
    edit("oversized");
    assert_eq!(checkout.sync("push", false)["created"], 0);
    edit("mine");
    assert_eq!(checkout.sync("push", true)["created"], 1);
    assert_eq!(checkout.posted(), 1);
}

#[test]
fn pull_counts_only_saved_comments_and_retries_without_duplicates() {
    let checkout = Checkout::new();
    let read = |name| -> Value {
        serde_json::from_slice(&fs::read(checkout.dir.join("gh").join(name)).unwrap()).unwrap()
    };
    checkout.answer(
        "comments.json",
        json!([read("comment.json"), read("reply.json")]),
    );
    checkout.refuse_saves(
        "comments WHEN json_extract(NEW.comment_json, '$.provider.commentId') = '102'",
    );
    let failed = checkout.sync("pull", false);
    assert_eq!(failed["pulled"], 1, "{failed}");
    assert_eq!(failed["changedComments"].as_array().unwrap().len(), 1);
    assert!(failed["saveError"].to_string().contains("refused"));
    let ids = || -> String {
        checkout.open("review.db").query_row(
            "SELECT group_concat(json_extract(comment_json, '$.provider.commentId') ORDER BY id) FROM comments",
            [],
            |row| row.get(0),
        ).unwrap()
    };
    assert_eq!(ids(), "101");
    checkout.allow_saves();
    checkout.sync("pull", true);
    assert_eq!(ids(), "101,102");
}

#[test]
fn push_does_not_repeat_a_comment_whose_answer_was_lost() {
    let checkout = Checkout::new();
    fs::write(checkout.dir.join("gh/lose-answer"), "").unwrap();
    checkout.sync("push", false);
    fs::remove_file(checkout.dir.join("gh/lose-answer")).unwrap();

    let retry = checkout.sync("push", false);
    assert_eq!(checkout.posted(), 1);
    let warning = retry["warnings"][0].as_str().unwrap();
    assert!(warning.contains("uncertain publication outcome"), "{retry}");
}

#[test]
fn only_a_clear_rejection_allows_a_second_post() {
    for (answer, rejected) in [
        ("gh: Not Found (HTTP 404)", true),
        ("gh: HTTP 403", true),
        ("glab: HTTP 404\nglab: Rate limit resets in 5 minutes.", true),
        ("HTTP 409: Conflict (https://api.github.com/notes/500)", true),
        (
            "gh: Resource protected by SSO (HTTP 403)\ngh: This API operation needs a scope.\nAuthorize in your web browser: https://github.com/orgs/o/sso",
            true,
        ),
        ("failed to start pager\ngh: Invalid\n\"HTTP 500\" (HTTP 422)", true),
        ("curl: (22) The requested URL returned error: 429", true),
        ("gh: Request Timeout (HTTP 408)", false),
        ("curl: (22) The requested URL returned error: 408", false),
        ("gh: Too Early (HTTP 425)", false),
        ("glab: HTTP 499", false),
        ("gh: HTTP 502", false),
        ("gh: Cannot save \"see (HTTP 403)\" (HTTP 500)", false),
        ("Post \"https://host/HTTP 403/notes/404\": EOF", false),
        ("error connecting while sending \"HTTP 403\"", false),
    ] {
        let checkout = Checkout::new();
        let refuse = checkout.dir.join("gh/refuse");
        fs::write(&refuse, answer).unwrap();
        assert_eq!(checkout.sync("push", false)["created"], 0, "{answer}");
        fs::remove_file(refuse).unwrap();
        checkout.sync("push", rejected);
        assert_eq!(checkout.posted(), 1 + usize::from(rejected), "{answer}");
    }
}

#[test]
fn push_fails_when_a_thread_was_not_resolved() {
    let checkout = Checkout::new();
    checkout.sync("push", true);
    checkout.sync("pull", true);
    // The command line cannot resolve a thread in this review yet. The TUI saves it like this.
    let resolved = checkout
        .open("review.db")
        .execute(
            "UPDATE comments SET comment_json = json_set(comment_json, '$.resolved', json('true'))
             WHERE json_extract(comment_json, '$.provider.threadId') = 'thread'",
            [],
        )
        .unwrap();
    assert_eq!(resolved, 1);
    checkout.answer(
        "resolved.json",
        json!({"data": null, "errors": [{"type": "FORBIDDEN", "message": "not accessible"}]}),
    );
    let failed = checkout.sync("push", false);
    assert_eq!(failed["threadsUpdated"], 0, "{failed}");
    assert_eq!(failed["skipped"], 1, "{failed}");
}

#[test]
fn push_sends_a_resolution_saved_while_a_pull_fetched_the_new_thread() {
    // Resolve during the pull; reopen during it; and reopen, then pull again before the push.
    for (resolved, pull_again) in [(true, false), (false, false), (false, true)] {
        let checkout = Checkout::new();
        checkout.sync("push", true);
        checkout.answer("resolved.json", json!({"data": {}}));
        // The command line cannot resolve this comment yet. The TUI saves it like this.
        let save = |resolved: bool| {
            checkout.open("review.db").execute(
                "UPDATE comments SET comment_json = json_set(comment_json,
                     '$.resolved', json(?1), '$.provider.resolvedDirty', json('true'))
                 WHERE json_extract(comment_json, '$.provider.commentId') = '101'
                   AND json_extract(comment_json, '$.provider.threadId') IS NULL",
                [resolved.to_string()],
            )
        };
        if !resolved {
            assert_eq!(save(true).unwrap(), 1);
        }
        let hold = checkout.dir.join("gh/hold");
        fs::write(&hold, "").unwrap();
        std::thread::scope(|scope| {
            let pull = scope.spawn(|| checkout.sync("pull", true));
            while !checkout.dir.join("gh/held").exists() && !pull.is_finished() {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let saved = save(resolved);
            fs::remove_file(&hold).unwrap();
            assert_eq!(saved.unwrap(), 1);
            pull.join().unwrap();
        });
        if pull_again {
            // The thread was resolved on GitHub after the first pull had read it.
            let threads = checkout.dir.join("gh/threads.json");
            let read = fs::read_to_string(&threads).unwrap();
            let read = read.replace("\"isResolved\":false", "\"isResolved\":true");
            assert!(read.contains("\"isResolved\":true"));
            fs::write(threads, read).unwrap();
            checkout.sync("pull", true);
        }
        let case = format!("resolved {resolved}, pull again {pull_again}");
        for updated in [1, 0] {
            assert_eq!(
                checkout.sync("push", true)["threadsUpdated"],
                updated,
                "{case}"
            );
        }
        let sent = fs::read_to_string(checkout.dir.join("gh/mutations")).unwrap();
        let mutation = if resolved { "resolved" } else { "unresolved" };
        assert_eq!(sent.trim(), mutation, "{case}");
    }
}

#[test]
fn the_publication_lock_is_reported_when_it_stops_a_sync() {
    let checkout = Checkout::new();
    checkout.sync("pull", true);
    let lock = fs::read_dir(checkout.path(""))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "lock")
        })
        .unwrap();

    let held = fs::File::open(&lock).unwrap();
    held.try_lock().unwrap();
    assert_eq!(checkout.sync("push", false)["created"], 0);
    assert_eq!(checkout.posted(), 0);
    drop(held);
    assert_eq!(checkout.sync("push", true)["created"], 1);

    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    let failed = checkout.sync("pull", false);
    assert_eq!(failed["pulled"], 0);
    assert!(failed["saveError"].is_string(), "{failed}");
}

#[test]
fn push_keeps_the_link_when_the_journal_cannot_store_it() {
    let checkout = Checkout::new();
    checkout
        .open("provider-sync.db")
        .execute_batch(
            "CREATE TABLE mutations (operation_key TEXT PRIMARY KEY, submitted TEXT NOT NULL, receipt TEXT);
             CREATE TRIGGER refuse BEFORE UPDATE ON mutations
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .unwrap();
    assert_eq!(checkout.sync("push", true)["created"], 1);
    let retry = checkout.sync("push", true);
    assert_eq!(retry["warnings"], json!([]));
    assert_eq!(checkout.posted(), 1);
}

#[test]
fn a_recovered_reply_stays_in_its_thread() {
    let checkout = Checkout::new();
    checkout.sync("pull", true);
    // The command line cannot reply in this review yet. The TUI saves a reply like this.
    checkout
        .open("review.db")
        .execute_batch(
            "INSERT INTO comments SELECT review_key, 9, json_set(comment_json,
                 '$.id', 9, '$.localKey', 'reply', '$.provider.commentId', '',
                 '$.provider.inReplyToId', '101', '$.provider.syncState', 'dirty'), updated_at
             FROM comments WHERE json_extract(comment_json, '$.provider.commentId') = '101'",
        )
        .unwrap();
    checkout.refuse_saves(
        "comments WHEN json_extract(NEW.comment_json, '$.provider.commentId') = '102'",
    );
    checkout.sync("push", false);
    checkout.allow_saves();
    // Older versions journaled the raw reply before attaching the parent thread.
    let stripped = checkout
        .open("provider-sync.db")
        .execute(
            "UPDATE mutations SET receipt = json_remove(
             receipt, '$.inReplyToId', '$.threadId', '$.threadResolved')
         WHERE json_extract(receipt, '$.commentId') = '102'
           AND json_extract(receipt, '$.threadId') = 'thread'",
            [],
        )
        .unwrap();
    assert_eq!(stripped, 1);
    checkout.sync("push", true);

    let provider: String = checkout
        .open("review.db")
        .query_row(
            "SELECT json_extract(comment_json, '$.provider') FROM comments
             WHERE json_extract(comment_json, '$.provider.commentId') = '102'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let provider: Value = serde_json::from_str(&provider).unwrap();
    assert_eq!(provider["inReplyToId"], "101");
    assert_eq!(provider["threadId"], "thread");
    assert_eq!(provider["threadResolved"], false);
}

#[test]
fn sync_treats_a_journal_without_its_table_as_empty() {
    let checkout = Checkout::new();
    fs::write(checkout.path("provider-sync.db"), "").unwrap();
    checkout.sync("pull", true);
    assert_eq!(checkout.sync("push", true)["created"], 1);

    fs::write(
        checkout.path("provider-sync.db"),
        "not a database".repeat(100),
    )
    .unwrap();
    assert!(!checkout.review(&["pull"]).status.success());
}

#[test]
fn an_unreadable_journal_entry_holds_only_its_own_comment() {
    let read = |checkout: &Checkout| -> Vec<(String, String, Option<String>)> {
        let journal = checkout.open("provider-sync.db");
        let mut rows = journal
            .prepare("SELECT operation_key, submitted, receipt FROM mutations")
            .unwrap();
        let rows = rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)));
        rows.unwrap().map(Result::unwrap).collect()
    };
    for damage in [
        "receipt = substr(receipt, 1, 20)",
        "submitted = substr(submitted, 1, 60)",
        "operation_key = substr(operation_key, 1, 10)",
        "operation_key = 'x' || operation_key, submitted = 'x'",
        "operation_key = operation_key || ' ', receipt = substr(receipt, 1, 20)",
        "operation_key = replace(operation_key, 'create', 'creatd'), receipt = NULL",
        "operation_key = replace(operation_key, '\",\"create', 'x\",\"create'), receipt = NULL",
        "submitted = json_set(submitted, '$.localKey', 'x'), receipt = NULL",
    ] {
        let checkout = Checkout::new();
        checkout
            .refuse_saves("comments WHEN json_extract(NEW.comment_json, '$.provider') IS NOT NULL");
        checkout.sync("push", false);
        checkout.allow_saves();
        checkout
            .open("provider-sync.db")
            .execute_batch(&format!("UPDATE mutations SET {damage}"))
            .unwrap();
        let entries = read(&checkout);

        for action in ["push", "pull"] {
            let output = checkout.review(&[action]);
            let held = action == "push";
            assert_eq!(output.status.success(), !held, "{damage}: {output:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(stderr.matches("1 entry in the push journal").count(), 1);
            assert_eq!(stderr.lines().count(), 1 + usize::from(held), "{stderr}");
            if action == "push" {
                let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                let warning = value["warnings"][0].as_str().unwrap();
                assert!(warning.contains("uncertain publication outcome"), "{value}");
            }
            assert_eq!(checkout.posted(), 1, "{damage}");
        }
        assert_eq!(read(&checkout), entries);
    }

    let checkout = Checkout::new();
    checkout
        .open("provider-sync.db")
        .execute_batch(
            "CREATE TABLE mutations (operation_key TEXT PRIMARY KEY, submitted TEXT NOT NULL, receipt TEXT);
             INSERT INTO mutations VALUES ('x', 'x', 'x'), ('y', 'y', NULL);",
        )
        .unwrap();
    let output = checkout.review(&["push"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("2 entries in the push journal"));
    assert_eq!(checkout.posted(), 1);
}
