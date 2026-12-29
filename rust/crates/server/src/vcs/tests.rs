use std::path::PathBuf;
use std::process::Command;

use super::*;

struct Repository {
    temp: tempfile::TempDir,
    root: PathBuf,
}

impl Repository {
    /// One commit on `main` that holds `a.txt`.
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        let repository = Self { temp, root };
        repository.git(&["init", "--quiet", "--initial-branch=main"]);
        repository.write("a.txt", "1\n2\n3\n");
        repository.commit();
        repository
    }

    fn git(&self, args: &[&str]) {
        let done = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(&self.root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&done.stderr);
        assert!(done.status.success(), "git {args:?}: {stderr}");
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn commit(&self) {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--message=x"]);
    }

    fn status_with(&self, folder: &str, with_changes: bool) -> Result<Value, GitError> {
        let cwd = self.root.join(folder);
        let state_dir = self.temp.path().join("home/userdata");
        local_status(&state_dir, cwd.to_str().unwrap(), with_changes)
    }

    fn local(&self) -> Value {
        self.status_with("", true).unwrap()
    }
}

fn files(local: &Value) -> Vec<(&str, u64, u64)> {
    let files = local["workingTree"]["files"].as_array().unwrap();
    files
        .iter()
        .map(|file| {
            (
                file["path"].as_str().unwrap(),
                file["insertions"].as_u64().unwrap(),
                file["deletions"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn names_sort_as_the_original_sorts_them() {
    let cases: Value = serde_json::from_str(contract::STARTUP_CASES_JSON).unwrap();
    let expected: Vec<&str> = cases["sortedNames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    let mut names = expected.clone();
    names.reverse();
    names.sort_by(|a, b| compare_names(a, b));
    assert_eq!(names, expected);
    for (name, binary) in cases["binaryNames"].as_object().unwrap() {
        assert_eq!(is_binary_name(name), *binary, "{name}");
    }
}

#[test]
fn every_kind_of_change_is_listed_and_counted() {
    let repository = Repository::new();
    repository.write("old.txt", "one\ntwo\nthree\nfour\n");
    repository.write("gone.txt", "x\n");
    repository.write("image.png", "x");
    repository.commit();
    repository.write("a.txt", "1\n2\n3\n4\n");
    repository.write("image.png", "y\ny\n");
    repository.write("new/b.txt", "b\nb\n");
    repository.write("new\nname.txt", "c\n");
    repository.git(&["mv", "old.txt", "renamed.txt"]);
    repository.git(&["rm", "--quiet", "gone.txt"]);

    let local = repository.local();
    assert_eq!(local["refName"], "main");
    assert_eq!(local["isDefaultRef"], true);
    assert_eq!(local["hasWorkingTreeChanges"], true);
    assert_eq!(
        files(&local),
        [
            ("a.txt", 1, 0),
            ("gone.txt", 0, 1),
            ("image.png", 0, 0),
            ("new\nname.txt", 0, 0),
            ("new/", 0, 0),
            ("old.txt", 0, 0),
            ("renamed.txt", 0, 0),
        ]
    );
    // Untracked files count for the branch, and are left as they were.
    assert_eq!(
        local["branchChanges"],
        json!({ "baseRef": null, "insertions": 4, "deletions": 1 })
    );
    assert_eq!(repository.local(), local);

    let mut counted = without_files(&repository.status_with("new", false).unwrap());
    let tree = counted["workingTree"].take();
    assert_eq!(
        (&tree["fileCount"], &tree["files"]),
        (&json!(7), &json!([]))
    );
    assert_eq!(tree["filesDigest"].as_str().unwrap().len(), 32);
    assert!(counted.get("branchChanges").is_none());
}

#[test]
fn a_branch_is_compared_with_where_it_left_its_base() {
    let repository = Repository::new();
    repository.git(&["checkout", "--quiet", "-b", "topic"]);
    repository.write("b.txt", "b\n");
    repository.commit();
    repository.git(&["checkout", "--quiet", "main"]);
    repository.write("c.txt", "c\n");
    repository.commit();
    repository.git(&["checkout", "--quiet", "topic"]);
    let base = |local: &Value| local["branchChanges"].clone();
    let expected = |name: &str| json!({ "baseRef": name, "insertions": 1, "deletions": 0 });
    assert_eq!(base(&repository.local()), expected("main"));

    // A remote's branch is preferred to the local one, and its HEAD to `main`.
    repository.git(&["remote", "add", "origin", "git@github.com:a/b.git"]);
    repository.git(&["update-ref", "refs/remotes/origin/main", "main"]);
    repository.git(&["update-ref", "refs/remotes/origin/dev", "main"]);
    let local = repository.local();
    assert_eq!(base(&local), expected("origin/main"));
    assert_eq!(local["sourceControlProvider"]["kind"], "github");
    assert_eq!(local["isDefaultRef"], false);
    let head = "refs/remotes/origin/HEAD";
    repository.git(&["symbolic-ref", head, "refs/remotes/origin/dev"]);
    assert_eq!(base(&repository.local()), expected("origin/dev"));

    // The base recorded for the branch wins over both.
    repository.git(&["branch", "release", "main"]);
    repository.git(&["config", "branch.topic.t3-merge-base", "release"]);
    assert_eq!(base(&repository.local()), expected("release"));
    let reference = "refs/remotes/origin/main";
    repository.git(&["config", "branch.topic.t3-merge-base-ref", reference]);
    assert_eq!(base(&repository.local()), expected("origin/main"));
    repository.git(&["branch", "origin/main", "main"]);
    assert_eq!(base(&repository.local()), expected(reference));
}

#[test]
fn a_repository_without_a_commit_or_a_branch_still_answers() {
    let repository = Repository::new();
    repository.git(&["checkout", "--quiet", "--detach"]);
    assert_eq!(repository.local()["refName"], Value::Null);

    std::fs::remove_dir_all(repository.root.join(".git")).unwrap();
    repository.git(&["init", "--quiet", "--initial-branch=main"]);
    repository.write("b.txt", "b\n");
    repository.git(&["add", "b.txt"]);
    let local = repository.local();
    assert!(local.get("headSha").is_none());
    assert_eq!(files(&local), [("a.txt", 0, 0), ("b.txt", 1, 0)]);
    assert_eq!(local["branchChanges"]["insertions"], 4);
}

#[test]
fn a_folder_with_no_repository_says_so() {
    let repository = Repository::new();
    let is_repository = |folder: &str| {
        let answer = repository.status_with(folder, true).unwrap();
        answer["isRepo"].clone()
    };
    assert_eq!(is_repository(""), true);
    for folder in ["..", "missing", "a.txt", ".git"] {
        assert_eq!(is_repository(folder), false, "{folder}");
    }
}

#[test]
fn a_repository_inside_the_servers_own_folder_is_not_joined_from_outside() {
    let repository = Repository::new();
    // The repository surrounds the server's home, as after `git init ~`.
    let project = repository.root.join("home/projects/p");
    std::fs::create_dir_all(&project).unwrap();
    let state_dir = repository.root.join("home/userdata");
    let answer = local_status(&state_dir, project.to_str().unwrap(), true).unwrap();
    assert_eq!(answer["isRepo"], false);
}

#[test]
fn a_patch_of_a_binary_format_shows_no_lines() {
    let patch = "diff --git a/a.pdf b/a.pdf\nindex 1..2 100644\n--- a/a.pdf\n+++ b/a.pdf\n@@ -1 +1 @@\n-a\n+b\n";
    let shown =
        "diff --git a/a.pdf b/a.pdf\nindex 1..2 100644\nBinary files a/a.pdf and b/a.pdf differ\n";
    assert_eq!(checkpoints::collapse_binary(patch), shown);
    let link = patch.replace("100644", "120000");
    assert_eq!(checkpoints::collapse_binary(&link), link);
}

#[test]
fn a_locked_index_is_reported() {
    let repository = Repository::new();
    repository.write(".git/index.lock", "");
    let error = repository.status_with("", true).unwrap_err().error;
    assert_eq!(error["_tag"], "GitCommandError");
    assert_eq!(error["operation"], "GitVcsDriver.statusDetails.indexPath");
}

#[test]
fn a_repositorys_config_cannot_run_a_program() {
    let repository = Repository::new();
    let mark = repository.root.join("ran");
    let hook = format!("touch '{}'; false", mark.display());
    repository.git(&["config", "core.fsmonitor", &hook]);
    repository.write("a.txt", "x\n");
    assert_eq!(repository.local()["isRepo"], true);
    assert!(!mark.exists());
}
