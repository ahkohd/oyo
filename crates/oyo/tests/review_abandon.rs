use rusqlite::{params, types::Value, Connection};
use serde_json::Value as Json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const TABLES: [&str; 3] = ["comments", "reviewed_files", "reviews"];

struct Repo(PathBuf);

impl Repo {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "oyo-abandon-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("config/oyo")).unwrap();
        fs::write(root.join("config/oyo/config.toml"), "").unwrap();
        let repo = Self(root);
        repo.git(&["init", "-q", "--template="]);
        repo.git(&["config", "user.name", "Reviewer"]);
        repo.git(&["config", "user.email", "reviewer@example.test"]);
        fs::write(repo.0.join("sample.txt"), "base\n").unwrap();
        repo.git(&["add", "sample.txt"]);
        repo.git(&["commit", "-qm", "base"]);
        fs::write(repo.0.join("sample.txt"), "committed\n").unwrap();
        repo.git(&["commit", "-qam", "second"]);
        fs::write(repo.0.join("sample.txt"), "working tree\n").unwrap();
        repo
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.0)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.0.join("empty.gitconfig"))
            .env_remove("OYO_REVIEW_AUTHOR_NAME")
            .env_remove("OYO_REVIEW_AUTHOR_EMAIL")
            .env_remove("OYO_REVIEW_AUTHOR_TYPE")
            .env_remove("OYO_REVIEW_AUTHOR_USERNAME");
        command
    }

    fn git(&self, args: &[&str]) {
        let output = self.command("git").args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    fn oy(&self, flags: &[&str], args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_oy"))
            .arg("--review-dir")
            .arg(self.0.join("reviews"))
            .args(flags)
            .arg("review")
            .args(args)
            .output()
            .unwrap()
    }

    fn seed(&self, target: &str) -> Json {
        let review = success_json(self.oy(
            &[],
            &[
                "comment",
                "new",
                "-t",
                target,
                "--file",
                "sample.txt",
                "--new-line",
                "1",
                "--body",
                target,
                "--json",
            ],
        ));
        let db = Connection::open(db_path(&review)).unwrap();
        db.execute(
            "INSERT INTO reviewed_files VALUES (?1, 'sample.txt', ?2)",
            params![
                review["reviewKey"].as_str(),
                review["diffFingerprint"].as_str()
            ],
        )
        .unwrap();
        review
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn db_path(review: &Json) -> &Path {
    Path::new(review["reviewDb"].as_str().unwrap())
}

fn rows(path: &Path) -> [Vec<Vec<Value>>; 3] {
    let db = Connection::open(path).unwrap();
    TABLES.map(|table| {
        let mut stmt = db
            .prepare(&format!("SELECT * FROM {table} ORDER BY 1, 2"))
            .unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |row| {
            (0..columns).map(|i| row.get::<_, Value>(i)).collect()
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    })
}

fn success_json(output: Output) -> Json {
    assert!(output.status.success(), "{output:?}");
    let json: Json = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["ok"], true);
    json
}

fn assert_failure(output: Output, diagnostic: &str) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(diagnostic), "{stderr}");
    assert!(!stderr.contains("No saved review."), "{stderr}");
}

#[test]
fn abandon_rolls_back_each_deletion_and_can_retry() {
    let repo = Repo::new();
    let other = repo.seed("HEAD^..HEAD");
    let other_rows = rows(db_path(&other));
    let selected = repo.seed("@");
    let path = db_path(&selected);
    assert_eq!(path, db_path(&other));
    assert_ne!(selected["reviewKey"], other["reviewKey"]);
    assert_eq!(selected["changedComments"], other["changedComments"]);

    // Loading an older comment must not save newly available author metadata.
    repo.git(&["config", "usernames.gitlab", "updated-reviewer"]);
    let db = Connection::open(path).unwrap();
    let before = rows(path);
    assert!(before.iter().all(|table| table.len() == 2));
    for (table, format) in TABLES
        .into_iter()
        .zip([&["--json"][..], &[][..], &["--json"][..]])
    {
        db.execute_batch(&format!(
            "CREATE TRIGGER reject_delete BEFORE DELETE ON {table}
             BEGIN SELECT RAISE(ABORT, 'injected {table} failure'); END"
        ))
        .unwrap();
        let mut args = vec!["abandon", "-t", "@"];
        args.extend_from_slice(format);
        assert_failure(repo.oy(&[], &args), &format!("injected {table} failure"));
        assert_eq!(rows(path), before, "failure deleting {table}");
        db.execute_batch("DROP TRIGGER reject_delete").unwrap();
    }

    db.execute_batch(
        "CREATE TRIGGER skip_delete BEFORE DELETE ON reviewed_files
         BEGIN SELECT RAISE(IGNORE); END",
    )
    .unwrap();
    assert_failure(
        repo.oy(&[], &["abandon", "-t", "@", "--json"]),
        "review records remain",
    );
    assert_eq!(rows(path), before);
    db.execute_batch("DROP TRIGGER skip_delete").unwrap();

    let result = success_json(repo.oy(&[], &["abandon", "@", "--json"]));
    assert_eq!(result["abandoned"], true);
    assert_eq!(result["commentCount"], 0);
    assert_eq!(result["reviewKey"], selected["reviewKey"]);
    assert_eq!(rows(path), other_rows);
    let result = success_json(repo.oy(&[], &["abandon", "-t", "@", "--json"]));
    assert_eq!(result["abandoned"], false);
    assert_eq!(rows(path), other_rows);
}

#[test]
fn abandon_reports_open_begin_and_commit_failures() {
    let repo = Repo::new();
    let review = repo.seed("@");
    let path = db_path(&review);
    let before = rows(path);
    let args = ["abandon", "-t", "@", "--json"];
    {
        let db = Connection::open(path).unwrap();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert_failure(repo.oy(&[], &args), "start");
        assert_eq!(rows(path), before);
        db.execute_batch("ROLLBACK; BEGIN").unwrap();
        // Hold the rollback-journal reader lock after the statement ends.
        db.query_row("SELECT count(*) FROM reviews", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
        assert_failure(repo.oy(&[], &args), "commit");
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(rows(path), before);
    }
    let backup = path.with_extension("original");
    fs::rename(path, &backup).unwrap();
    fs::create_dir(path).unwrap();
    assert_failure(repo.oy(&[], &args), "open");
    assert_failure(repo.oy(&[], &["abandon", "-t", "@"]), "open");
    fs::remove_dir(path).unwrap();
    fs::rename(&backup, path).unwrap();
    assert_eq!(rows(path), before);
    let output = repo.oy(&[], &["abandon", "-t", "@"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Abandoned review."));
    assert!(rows(path).iter().all(Vec::is_empty));
}

#[test]
fn abandon_preserves_noop_and_historical_row_semantics() {
    let repo = Repo::new();
    let result = success_json(repo.oy(&[], &["abandon", "-t", "@", "--json"]));
    assert_eq!(result["abandoned"], false);
    let output = repo.oy(&[], &["abandon"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("No saved review."));

    assert!(!db_path(&result).parent().unwrap().exists());

    let review = repo.seed("@");
    let path = db_path(&review);
    let before = rows(path);
    let args = ["abandon", "-t", "@", "--json"];
    let result = success_json(repo.oy(&["--no-review-persist"], &args));
    assert_eq!(result["abandoned"], false);
    assert_eq!(rows(path), before);

    for (index, retained) in TABLES.into_iter().enumerate() {
        if index > 0 {
            repo.seed("@");
        }
        let db = Connection::open(path).unwrap();
        for table in TABLES.into_iter().filter(|table| *table != retained) {
            db.execute(
                &format!("DELETE FROM {table} WHERE review_key = ?1"),
                [review["reviewKey"].as_str()],
            )
            .unwrap();
        }
        let other_before = rows(path).map(|table| {
            table
                .into_iter()
                .filter(|row| {
                    row[0] != Value::Text(review["reviewKey"].as_str().unwrap().to_owned())
                })
                .collect::<Vec<_>>()
        });
        let result = success_json(repo.oy(&[], &args));
        assert_eq!(result["abandoned"], true, "retained {retained}");
        assert_eq!(rows(path), other_before);
    }
}

#[test]
fn abandon_keeps_saved_label_with_legacy_schema() {
    let repo = Repo::new();
    let review = repo.seed("HEAD^..HEAD");
    let path = db_path(&review);
    let output = repo
        .command("git")
        .args(["rev-parse", "HEAD^"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let base = String::from_utf8(output.stdout).unwrap();
    let target = format!("{}..HEAD", base.trim());
    let args = ["abandon", "-t", &target, "--json"];

    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "DROP TABLE reviewed_files;
         CREATE TRIGGER reject_review BEFORE DELETE ON reviews
         BEGIN SELECT RAISE(ABORT, 'injected legacy review deletion failure'); END;",
    )
    .unwrap();
    assert_failure(
        repo.oy(&[], &args),
        "injected legacy review deletion failure",
    );
    let has_file_table: bool = db
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'reviewed_files')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!has_file_table);

    db.execute_batch("DROP TRIGGER reject_review").unwrap();
    let result = success_json(repo.oy(&[], &args));
    assert_eq!(result["abandoned"], true);
    assert_eq!(result["reviewKey"], review["reviewKey"]);
    assert_eq!(result["label"], review["label"]);
    assert!(rows(path).iter().all(Vec::is_empty));
}
