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
    let commit = f.tree.head().await.unwrap();
    f.repo.fast_forward("main", &base, &commit).await.unwrap();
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
    let commit = f.tree.head().await.unwrap();
    let base = f.repo.head().await.unwrap();
    let refused = |result: Result<(), GitError>, part: &str| match result {
        Err(GitError::Refused(why)) => assert!(why.contains(part), "{why}"),
        other => panic!("expected a refusal about {part}, got {other:?}"),
    };

    std::fs::write(f.repo.root().join("a.txt"), "mine\n").unwrap();
    refused(
        f.repo.fast_forward("main", &base, &commit).await,
        "uncommitted changes to a.txt",
    );
    git(f.repo.root(), &["add", "a.txt"]).await;
    refused(f.repo.fast_forward("main", &base, &commit).await, "staged");
    git(f.repo.root(), &["commit", "-qm", "mine"]).await;
    refused(
        f.repo.fast_forward("main", &base, &commit).await,
        "has just changed",
    );
    assert_eq!(f.repo.conflicts("main", &commit).await.unwrap(), ["a.txt"]);
    refused(
        f.repo.fast_forward("release", &base, &commit).await,
        "'main' is checked out",
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.root().join("a.txt")).unwrap(),
        "mine\n"
    );
    assert!(f.repo.dirty_files().await.unwrap().is_empty());
}

#[tokio::test]
async fn checks_see_the_combination_and_leave_nothing_behind() {
    let f = fixture().await;
    std::fs::write(f.tree.root().join("a.txt"), "agent\n").unwrap();
    let snapshot = f.tree.snapshot().await.unwrap();
    f.tree.commit_tree(&snapshot, "change").await.unwrap();
    std::fs::write(f.repo.root().join("b.txt"), "newer\n").unwrap();
    git(f.repo.root(), &["commit", "-qam", "newer"]).await;
    let target = f.repo.head().await.unwrap();

    let place = f.tree.root().with_file_name("check 1");
    let check = f.repo.add_checkout(&place, &target).await.unwrap();
    std::fs::write(place.join("left over.txt"), "x").unwrap();
    let merged = check
        .merge_here(&target, "router/1", "merge")
        .await
        .unwrap();
    let read = |name: &str| std::fs::read_to_string(place.join(name)).unwrap();
    assert_eq!(
        (read("a.txt"), read("b.txt")),
        ("agent\n".into(), "newer\n".into())
    );
    assert!(!place.join("left over.txt").exists());
    assert_eq!(
        f.repo.head().await.unwrap(),
        target,
        "nothing has moved yet"
    );
    f.repo.fast_forward("main", &target, &merged).await.unwrap();
    f.repo.remove_checkout(&place).await.unwrap();
    assert!(!place.exists());
}

#[tokio::test]
async fn edited_tests_are_put_back_for_a_second_look() {
    use router_core::verification::{ConcernKind, TestPlan};
    use router_workspace::integrity;
    let f = fixture().await;
    let write = |name: &str, text: &str| {
        let path = f.repo.root().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("package.json", r#"{"scripts":{"test":"node --test"}}"#);
    write("tests/a.test.js", "assert(1); assert(2);");
    write("tests/b.test.js", "assert(3);");
    git(f.repo.root(), &["add", "."]).await;
    git(f.repo.root(), &["commit", "-qm", "tests"]).await;
    let before = f.repo.tree_of("HEAD").await.unwrap();
    let plan = TestPlan {
        commands: vec![vec!["npm".into(), "test".into()]],
        ..Default::default()
    };

    write("tests/c.test.js", "assert(4);");
    write("a.txt", "code\n");
    let after = f.repo.snapshot().await.unwrap();
    let found = integrity::inspect(&f.repo, &plan, &before, &after)
        .await
        .unwrap();
    assert_eq!(found, Default::default(), "new tests are welcome");

    write("package.json", r#"{"scripts":{"test":"exit 0"}}"#);
    write("tests/a.test.js", "assert(1);");
    std::fs::remove_file(f.repo.root().join("tests/b.test.js")).unwrap();
    let after = f.repo.snapshot().await.unwrap();
    let found = integrity::inspect(&f.repo, &plan, &before, &after)
        .await
        .unwrap();
    let kinds: Vec<_> = found.concerns.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        [
            ConcernKind::CheckDefinitionChanged,
            ConcernKind::TestWeakened,
            ConcernKind::TestDeleted
        ]
    );
    let original = f.repo.entries(&found.original.unwrap()).await.unwrap();
    let (old, new) = (
        f.repo.entries(&before).await.unwrap(),
        f.repo.entries(&after).await.unwrap(),
    );
    for name in ["tests/a.test.js", "tests/b.test.js"] {
        assert_eq!(original[name], old[name]);
    }
    assert!(!original.contains_key("tests/c.test.js"));
    assert_eq!(original["a.txt"], new["a.txt"], "the code is the new one");
    let script = f.repo.blob(&original["package.json"].id).await.unwrap();
    assert!(script.contains("node --test"));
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
