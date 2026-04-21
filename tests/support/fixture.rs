//! Programmatic git-repo fixtures.
//!
//! Every commit is authored by `"Fixture <fixture@example.com>"` with committer/author
//! timestamp derived from a monotonically incrementing counter seeded at
//! `2000-01-01T00:00:00Z`. This makes every SHA deterministic across runs and OSes.
//!
//! r[verify correctness.fixtures.programmatic]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const BASE_TS: i64 = 946_684_800; // 2000-01-01T00:00:00Z
const AUTHOR_NAME: &str = "Fixture";
const AUTHOR_EMAIL: &str = "fixture@example.com";

/// A fluent builder for a disposable git repository used in tests.
pub struct FixtureRepo {
    tempdir: TempDir,
    step: i64,
    shas: BTreeMap<String, String>,
}

impl FixtureRepo {
    pub fn new() -> Self {
        let tempdir = TempDir::new().expect("tempdir");
        run(tempdir.path(), &["git", "init", "-q", "-b", "main"]);
        run(tempdir.path(), &["git", "config", "user.name", AUTHOR_NAME]);
        run(
            tempdir.path(),
            &["git", "config", "user.email", AUTHOR_EMAIL],
        );
        run(tempdir.path(), &["git", "config", "commit.gpgsign", "false"]);
        Self {
            tempdir,
            step: 0,
            shas: BTreeMap::new(),
        }
    }

    pub fn path(&self) -> &Path {
        self.tempdir.path()
    }

    /// Write a file (creating parent dirs). Does not commit.
    pub fn write(&self, path: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let full = self.tempdir.path().join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir parent");
        }
        std::fs::write(&full, contents.as_ref()).expect("write file");
        full
    }

    /// Stage and commit everything currently in the tree under `label`.
    /// Returns the hex SHA.
    pub fn commit(&mut self, label: &str, message: &str) -> String {
        run(self.tempdir.path(), &["git", "add", "-A"]);
        let ts = BASE_TS + self.step * 60;
        self.step += 1;
        let ts_str = format!("{ts} +0000");
        let status = Command::new("git")
            .current_dir(self.tempdir.path())
            .args([
                "-c",
                &format!("user.name={AUTHOR_NAME}"),
                "-c",
                &format!("user.email={AUTHOR_EMAIL}"),
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                message,
                "--date",
                &ts_str,
            ])
            .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
            .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
            .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
            .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
            .env("GIT_AUTHOR_DATE", &ts_str)
            .env("GIT_COMMITTER_DATE", &ts_str)
            .status()
            .expect("git commit");
        assert!(status.success(), "git commit failed");
        let sha = capture(
            self.tempdir.path(),
            &["git", "rev-parse", "--verify", "HEAD"],
        );
        let sha = sha.trim().to_string();
        self.shas.insert(label.to_string(), sha.clone());
        sha
    }

    /// Remove a file (but do not commit).
    pub fn remove(&self, path: &str) {
        let full = self.tempdir.path().join(path);
        if full.exists() {
            std::fs::remove_file(full).expect("rm");
        }
    }

    /// Rename a file (but do not commit).
    pub fn rename(&self, from: &str, to: &str) {
        let a = self.tempdir.path().join(from);
        let b = self.tempdir.path().join(to);
        if let Some(parent) = b.parent() {
            std::fs::create_dir_all(parent).expect("mkdir parent");
        }
        std::fs::rename(a, b).expect("rename");
    }

    /// Start a new branch at HEAD (and check it out).
    pub fn branch(&self, name: &str) {
        run(self.tempdir.path(), &["git", "checkout", "-q", "-b", name]);
    }

    /// Check out an existing branch.
    pub fn checkout(&self, name: &str) {
        run(self.tempdir.path(), &["git", "checkout", "-q", name]);
    }

    /// Run `git merge --no-ff` with a controlled timestamp so the merge commit is
    /// deterministic too.
    pub fn merge(&mut self, label: &str, into_message: &str, other: &str) -> String {
        let ts = BASE_TS + self.step * 60;
        self.step += 1;
        let ts_str = format!("{ts} +0000");
        let status = Command::new("git")
            .current_dir(self.tempdir.path())
            .args([
                "-c",
                &format!("user.name={AUTHOR_NAME}"),
                "-c",
                &format!("user.email={AUTHOR_EMAIL}"),
                "merge",
                "--quiet",
                "--no-ff",
                "--no-edit",
                "-m",
                into_message,
                other,
            ])
            .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
            .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
            .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
            .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
            .env("GIT_AUTHOR_DATE", &ts_str)
            .env("GIT_COMMITTER_DATE", &ts_str)
            .status()
            .expect("git merge");
        assert!(status.success(), "git merge failed");
        let sha = capture(
            self.tempdir.path(),
            &["git", "rev-parse", "--verify", "HEAD"],
        );
        let sha = sha.trim().to_string();
        self.shas.insert(label.to_string(), sha.clone());
        sha
    }

    pub fn sha(&self, label: &str) -> &str {
        self.shas
            .get(label)
            .unwrap_or_else(|| panic!("unknown label: {label}"))
    }
}

fn run(dir: &Path, argv: &[&str]) {
    let status = Command::new(argv[0])
        .args(&argv[1..])
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
        .status()
        .unwrap_or_else(|e| panic!("spawn {:?}: {e}", argv));
    assert!(status.success(), "{argv:?} failed");
}

fn capture(dir: &Path, argv: &[&str]) -> String {
    let out = Command::new(argv[0])
        .args(&argv[1..])
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
        .output()
        .unwrap_or_else(|e| panic!("spawn {:?}: {e}", argv));
    assert!(
        out.status.success(),
        "{argv:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}
