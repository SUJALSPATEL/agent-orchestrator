use router_workspace::{GitError, ProcessSpec, Repo, process::End};
use std::{path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

async fn git(dir: &Path, args: &[&str]) -> String {
    let done = ProcessSpec::new("git", dir)
        .args(args.iter().copied())
        .run(None, Duration::from_secs(30), &CancellationToken::new())
        .await
        .unwrap();
    assert!(done.success(), "git {args:?}: {}", done.stderr);
    done.stdout
}

struct Fixture {
    _dir: tempfile::TempDir,
    repo: Repo,
    tree: Repo,
}

/// A repository and a worktree, both under a path with spaces and Unicode.
async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("my repo é");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]).await;
    git(&root, &["config", "user.name", "Test"]).await;
    git(&root, &["config", "user.email", "test@example.com"]).await;
    git(&root, &["config", "core.autocrlf", "false"]).await;
    std::fs::write(root.join("a.txt"), "one\n").unwrap();
    std::fs::write(root.join("b.txt"), "two\n").unwrap();
    git(&root, &["add", "."]).await;
    git(&root, &["commit", "-qm", "init"]).await;
    let repo = Repo::discover(&root).await.unwrap();
    let base = repo.head().await.unwrap();
    let tree = repo
        .add_worktree(&dir.path().join("work trees/ü 1"), "router/1", &base)
        .await
        .unwrap();
    Fixture {
        _dir: dir,
        repo,
        tree,
    }
}

#[tokio::test]
async fn approved_changes_reach_the_repository_and_nothing_else_does() {
    let f = fixture().await;
    let base = f.repo.head().await.unwrap();
    std::fs::write(f.tree.root().join("a.txt"), "changed\n").unwrap();
    std::fs::write(f.tree.root().join("nouveau é.txt"), "new\n").unwrap();
    let snapshot = f.tree.snapshot().await.unwrap();
    let files = f.tree.changed_files(&base).await.unwrap();
    let names: Vec<_> = files.iter().map(|f| (f.status, f.path.as_str())).collect();
    assert_eq!(names, [('M', "a.txt"), ('A', "nouveau é.txt")]);
    assert!(f.tree.diff(&base).await.unwrap().contains("+changed"));
    assert_eq!(
        std::fs::read_to_string(f.repo.root().join("a.txt")).unwrap(),
        "one\n"
    );

    // Unrelated uncommitted work must survive integration.
    std::fs::write(f.repo.root().join("b.txt"), "my edit\n").unwrap();
    f.tree.commit_tree(&snapshot, "change").await.unwrap();
    f.repo.integrate("router/1", "main", "merge").await.unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.root().join("a.txt")).unwrap(),
        "changed\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.root().join("b.txt")).unwrap(),
        "my edit\n"
    );

    f.repo
        .remove_worktree(f.tree.root(), "router/1")
        .await
        .unwrap();
    assert!(!f.tree.root().exists());
}

#[tokio::test]
async fn integration_refuses_instead_of_touching_user_changes() {
    let f = fixture().await;
    std::fs::write(f.tree.root().join("a.txt"), "agent\n").unwrap();
    let snapshot = f.tree.snapshot().await.unwrap();
    f.tree.commit_tree(&snapshot, "change").await.unwrap();
    let refused = |result: Result<String, GitError>, part: &str| match result {
        Err(GitError::Refused(why)) => assert!(why.contains(part), "{why}"),
        other => panic!("expected a refusal about {part}, got {other:?}"),
    };

    std::fs::write(f.repo.root().join("a.txt"), "mine\n").unwrap();
    refused(
        f.repo.integrate("router/1", "main", "m").await,
        "uncommitted changes to a.txt",
    );
    git(f.repo.root(), &["add", "a.txt"]).await;
    refused(f.repo.integrate("router/1", "main", "m").await, "staged");
    git(f.repo.root(), &["commit", "-qm", "mine"]).await;
    refused(f.repo.integrate("router/1", "main", "m").await, "conflicts");
    refused(
        f.repo.integrate("router/1", "release", "m").await,
        "'main' is checked out",
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.root().join("a.txt")).unwrap(),
        "mine\n"
    );
    assert!(f.repo.dirty_files().await.unwrap().is_empty());
}

#[tokio::test]
async fn outside_a_repository_is_a_clear_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        Repo::discover(dir.path()).await,
        Err(GitError::NotARepository(_))
    ));
}

#[tokio::test]
async fn timeouts_and_cancellation_end_the_process() {
    let dir = tempfile::tempdir().unwrap();
    let sleeper = || {
        if cfg!(windows) {
            ProcessSpec::new("ping", dir.path()).args(["-n", "60", "127.0.0.1"])
        } else {
            ProcessSpec::new("sleep", dir.path()).args(["60"])
        }
    };
    let started = std::time::Instant::now();
    let done = sleeper()
        .run(None, Duration::from_millis(300), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(done.end, End::TimedOut);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let done = sleeper()
        .run(None, Duration::from_secs(60), &cancel)
        .await
        .unwrap();
    assert_eq!(done.end, End::Cancelled);
    assert!(!done.success() && started.elapsed() < Duration::from_secs(20));
}
