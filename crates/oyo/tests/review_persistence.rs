use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::Connection;
use serde_json::{json, Value};

struct Review {
    dir: PathBuf,
    target: String,
}

impl Drop for Review {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Review {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut review = Self {
            dir: std::env::temp_dir().join(format!("oyo-review-{}-{number}", std::process::id())),
            target: String::new(),
        };
        fs::create_dir_all(review.dir.join("config/oyo")).unwrap();
        fs::write(review.dir.join("config/oyo/config.toml"), "").unwrap();
        review.git(&["init", "-q"]);
        fs::write(review.dir.join("file.txt"), "base\ncontext\n").unwrap();
        review.git(&["add", "file.txt"]);
        review.git(&["commit", "-qm", "base"]);
        review.target = format!("{}..HEAD", review.git(&["rev-parse", "HEAD"]).trim());
        review.advance("first");
        review
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(&self.dir)
            .args([
                "-c",
                "user.name=Review Test",
                "-c",
                "user.email=review@example.test",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn advance(&self, line: &str) {
        fs::write(self.dir.join("file.txt"), format!("{line}\ncontext\n")).unwrap();
        self.git(&["commit", "-qam", line]);
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_oy"))
            .current_dir(&self.dir)
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .args([
                "--review-dir",
                self.dir.join("reviews").to_str().unwrap(),
                "review",
            ])
            .args(args)
            .args(["-t", &self.target, "--json"])
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn add_line(&self) {
        self.json(&[
            "comment",
            "new",
            "--file",
            "file.txt",
            "--new-line",
            "1",
            "--body",
            "line",
        ]);
    }

    fn status(&self) -> Value {
        self.json(&["status"])
    }
}

#[test]
fn review_resolution_survives_reload_and_branch_advance() {
    let review = Review::new();
    review.add_line();
    review.json(&["comment", "reply", "1", "--body", "reply"]);
    let input = review.dir.join("hunk.json");
    fs::write(
        &input,
        json!({"version": 1, "comments": [{
            "file": "file.txt", "kind": "hunk", "body": "hunk",
            "oldRange": {"start": 1, "end": 2}, "newRange": {"start": 1, "end": 2}
        }]})
        .to_string(),
    )
    .unwrap();
    review.json(&["comment", "apply", input.to_str().unwrap()]);
    let identity = review.status();
    for outdated in [false, true] {
        if outdated {
            review.advance("replacement");
        }
        for (command, resolved) in [("resolve", true), ("unresolve", false)] {
            for id in ["1", "3"] {
                let mutation = review.json(&["comment", command, id]);
                assert_eq!(mutation["reviewKey"], identity["reviewKey"]);
                assert_eq!(mutation["reviewDb"], identity["reviewDb"]);
            }
            let status = review.status();
            let comments = status["comments"].as_array().unwrap();
            assert_eq!(comments.len(), 3);
            for comment in comments {
                assert_eq!(comment["resolved"], resolved, "{comment}");
                if comment["id"] != 2 {
                    assert_eq!(comment["outdated"], outdated, "{comment}");
                }
            }
        }
    }
}

#[test]
fn failed_review_mutations_report_error_and_can_be_retried() {
    let review = Review::new();
    review.add_line();
    review.json(&["comment", "reply", "1", "--body", "reply"]);
    let before = review.status();
    let db = Connection::open(before["reviewDb"].as_str().unwrap()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_update BEFORE UPDATE ON comments
         BEGIN SELECT RAISE(ABORT, 'injected review write failure'); END;
         CREATE TRIGGER reject_insert BEFORE INSERT ON comments
         BEGIN SELECT RAISE(ABORT, 'injected review write failure'); END;",
    )
    .unwrap();
    for action in [
        &["comment", "resolve", "1"][..],
        &["comment", "edit", "1", "--body", "edited"],
        &["comment", "rm", "1", "--yes"],
        &["comment", "reply", "1", "--body", "new reply"],
        &[
            "comment",
            "new",
            "--file",
            "file.txt",
            "--new-line",
            "1",
            "--body",
            "new line",
        ],
    ] {
        let output = review.run(action);
        assert!(!output.status.success(), "false success: {output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("injected review write failure"),
            "{output:?}"
        );
    }
    assert_eq!(review.status(), before);
    db.execute_batch(
        "DROP TRIGGER reject_update;
         DROP TRIGGER reject_insert;
         CREATE TRIGGER reject_reply BEFORE UPDATE ON comments WHEN NEW.id = 2
         BEGIN SELECT RAISE(ABORT, 'injected second write failure'); END;",
    )
    .unwrap();
    let output = review.run(&["comment", "resolve", "1"]);
    assert!(!output.status.success(), "false success: {output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("injected second write failure"),
        "{output:?}"
    );
    assert_eq!(review.status(), before);
    db.execute_batch("DROP TRIGGER reject_reply").unwrap();

    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let output = review.run(&["comment", "resolve", "1"]);
    db.execute_batch("ROLLBACK").unwrap();
    assert!(!output.status.success(), "false success: {output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("database is locked"));
    assert_eq!(review.status(), before);

    db.execute_batch("BEGIN; SELECT id FROM comments").unwrap();
    let output = review.run(&["comment", "resolve", "1"]);
    db.execute_batch("ROLLBACK").unwrap();
    assert!(!output.status.success(), "false success: {output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("commit review transaction"),
        "{output:?}"
    );
    assert_eq!(review.status(), before);

    let mutation = review.json(&["comment", "resolve", "1"]);
    assert_eq!(mutation["changedComments"], json!([1]));
    assert_eq!(review.status()["comments"][0]["resolved"], true);
    assert_eq!(
        review.json(&["comment", "resolve", "1"])["changedComments"],
        json!([1])
    );
}

#[test]
fn review_mutation_can_run_without_persistence() {
    let review = Review::new();
    let result = review.json(&[
        "comment",
        "new",
        "--file",
        "file.txt",
        "--new-line",
        "1",
        "--body",
        "temporary",
        "--no-review-persist",
    ]);
    assert_eq!(result["ok"], true);
    assert!(result["reviewDb"].is_null());
    assert!(!review.dir.join("reviews").exists());
    assert_eq!(review.status()["commentCount"], 0);
}

#[test]
fn first_mutation_of_a_fallback_review_preserves_sibling_comments() {
    let mut review = Review::new();
    review.add_line();
    review.json(&["comment", "reply", "1", "--body", "reply"]);
    review.json(&[
        "comment",
        "new",
        "--file",
        "file.txt",
        "--new-line",
        "1",
        "--body",
        "sibling",
    ]);
    let branch_target = review.target.clone();
    let source = review.status();
    review.target = branch_target.replace("HEAD", review.git(&["rev-parse", "HEAD"]).trim());
    let inherited = review.status();
    assert_ne!(inherited["reviewKey"], source["reviewKey"]);
    assert_eq!(inherited["commentCount"], 3);
    let result = review.json(&["comment", "resolve", "1"]);
    assert_eq!(result["reviewKey"], inherited["reviewKey"]);
    let stored = review.status();
    assert_eq!(stored["commentCount"], 3);
    let comments = stored["comments"].as_array().unwrap();
    assert!(comments.iter().find(|c| c["id"] == 1).unwrap()["resolved"] == true);
    assert!(comments.iter().find(|c| c["id"] == 2).unwrap()["resolved"] == true);
    assert!(comments.iter().find(|c| c["id"] == 3).unwrap()["resolved"] == false);
    review.target = branch_target;
    assert_eq!(review.status(), source);
}

#[test]
fn unreadable_comments_are_reported_on_stderr_and_left_unchanged() {
    let review = Review::new();
    review.add_line();
    review.add_line();
    review.add_line();
    let before = review.status();
    let db = Connection::open(before["reviewDb"].as_str().unwrap()).unwrap();
    db.execute_batch(
        "UPDATE comments SET comment_json = '{\"version\": 2}' WHERE id = 2;
         UPDATE comments SET comment_json = x'00ff' WHERE id = 3;",
    )
    .unwrap();
    let rows = || {
        db.prepare("SELECT id, quote(comment_json), updated_at FROM comments WHERE id IN (2, 3)")
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let stored = rows();
    let new = [
        "comment",
        "new",
        "--file",
        "file.txt",
        "--new-line",
        "1",
        "--body",
        "new",
    ];
    for (command, changed) in [
        (&["status"][..], None),
        (&["comment"], None),
        (&["comment", "edit", "1", "--body", "edited"], Some(1)),
        (&["comment", "resolve", "1"], Some(1)),
        (&["comment", "unresolve", "1"], Some(1)),
        (&["comment", "reply", "1", "--body", "reply"], Some(4)),
        (&new, Some(5)),
        (&["comment", "rm", "5", "--yes"], Some(5)),
        (&["gc", "--prune-now"], None),
    ] {
        let output = review.run(command);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "Warning: 2 saved comments could not be read. They were left unchanged.\n",
            "{command:?}"
        );
        let json = serde_json::from_slice::<Value>(&output.stdout).unwrap();
        if let Some(id) = changed {
            assert_eq!(json["changedComments"], json!([id]));
        }
        assert_eq!(rows(), stored, "{command:?}");
    }
    let output = review.run(&["comment", "resolve", "2"]);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(review.status()["comments"][0]["preview"], "edited");
    assert_eq!(review.json(&["abandon"])["abandoned"], true);
    assert!(rows().is_empty());
}

#[test]
fn status_and_comment_accept_the_same_saved_review_key() {
    let mut review = Review::new();
    review.target = "@".to_owned();
    fs::write(review.dir.join("file.txt"), "working tree\ncontext\n").unwrap();
    review.add_line();
    review.add_line();
    review.json(&["comment", "resolve", "1"]);
    let status = review.status();
    review.target = status["reviewKey"].as_str().unwrap().to_owned();

    for command in ["comment", "status"] {
        let result = review.json(&[command]);
        assert_eq!(result["reviewKey"], review.target);
        let mut comments = result["comments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|comment| {
                (
                    comment["id"].as_u64().unwrap(),
                    comment["resolved"].as_bool().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        comments.sort_unstable();
        assert_eq!(comments, [(1, true), (2, false)], "{command}");
    }
}

#[test]
fn comment_commands_open_the_saved_bookmark_review_for_a_jj_change_id() {
    if Command::new("jj").arg("--version").output().is_err() {
        return;
    }
    let mut review = Review::new();
    let jj = |args: &[&str]| {
        let output = Command::new("jj")
            .current_dir(&review.dir)
            .env("XDG_CONFIG_HOME", review.dir.join("config"))
            .args(["--config", "signing.behavior=\"drop\""])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    fs::write(review.dir.join(".git/info/exclude"), "config\nreviews\n").unwrap();
    jj(&["git", "init", "--colocate"]);
    let trunk = review.git(&["rev-parse", "HEAD"]);
    jj(&[
        "config",
        "set",
        "--repo",
        "revset-aliases.'trunk()'",
        trunk.trim(),
    ]);
    fs::write(review.dir.join("file.txt"), "change\ncontext\n").unwrap();
    jj(&["bookmark", "create", "feature", "-r", "@"]);
    let change_id = jj(&["log", "--no-graph", "-r", "@", "-T", "change_id.short(8)"]);

    review.target = "@".to_owned();
    review.add_line();
    let change = review.status();
    review.target = "feature".to_owned();
    review.add_line();
    let bookmark = review.status();
    assert_ne!(change["reviewKey"], bookmark["reviewKey"]);
    // `oy review` lists the review that was saved last.
    Connection::open(change["reviewDb"].as_str().unwrap())
        .unwrap()
        .execute(
            "UPDATE reviews SET updated_at = updated_at - 60 WHERE review_key = ?1",
            [change["reviewKey"].as_str().unwrap()],
        )
        .unwrap();

    review.target = change_id;
    assert_eq!(review.status()["reviewKey"], change["reviewKey"]);
    let comments = review.json(&["comment"]);
    assert_eq!(comments["reviewKey"], bookmark["reviewKey"]);
    let resolved = review.json(&["comment", "resolve", "1"]);
    assert_eq!(resolved["reviewKey"], bookmark["reviewKey"]);
    let removed = review.json(&["comment", "rm", "1", "--yes"]);
    assert_eq!(removed["reviewKey"], bookmark["reviewKey"]);

    review.target = "@".to_owned();
    let kept = review.status();
    assert_eq!(kept["comments"].as_array().unwrap().len(), 1);
    assert_eq!(kept["comments"][0]["resolved"], false);
}
