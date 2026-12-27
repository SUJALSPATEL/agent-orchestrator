use router_workspace::{GitError, ProcessSpec, Repo, Workspace, process::End, verify};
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
    dir: tempfile::TempDir,
    repo: Repo,
    tree: Workspace,
    base: String,
}

impl Fixture {
    fn mine(&self, name: &str) -> String {
        std::fs::read_to_string(self.repo.root().join(name)).unwrap()
    }

    fn agent_writes(&self, name: &str, text: &str) {
        let path = self.tree.root().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    async fn commit(&self) -> String {
        let tree = self.tree.snapshot().await.unwrap().tree;
        let commit = self
            .repo
            .commit_on_branch("router/1", &self.base, &tree, "change");
        commit.await.unwrap()
    }
}

/// A repository and a workspace, both under a path with spaces and Unicode.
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
    git(&root, &["tag", "v1.0"]).await;
    let repo = Repo::discover(&root).await.unwrap();
    let base = repo.head().await.unwrap();
    let place = dir.path().join("work trees/ü 1");
    let state = dir.path().join("work trees/ü 1.state");
    let tree = Workspace::new(&repo, &place, &state, "agent")
        .await
        .unwrap();
    tree.create("router/1", &base).await.unwrap();
    Fixture {
        dir,
        repo,
        tree,
        base,
    }
}

#[tokio::test]
async fn approved_changes_reach_the_repository_and_nothing_else_does() {
    let f = fixture().await;
    f.agent_writes("a.txt", "changed\n");
    f.agent_writes("nouveau é.txt", "new\n");
    let commit = f.commit().await;
    let files = f.tree.files().changed_files(&f.base).await.unwrap();
    let names: Vec<_> = files.iter().map(|f| (f.status, f.path.as_str())).collect();
    assert_eq!(names, [('M', "a.txt"), ('A', "nouveau é.txt")]);
    let diff = f.tree.files().diff(&f.base).await.unwrap();
    assert!(diff.contains("+changed"));
    assert_eq!(f.mine("a.txt"), "one\n");
    assert_eq!(f.commit().await, commit, "doing it again changes nothing");

    // Unrelated uncommitted work must survive integration.
    std::fs::write(f.repo.root().join("b.txt"), "my edit\n").unwrap();
    f.repo.fast_forward("main", &f.base, &commit).await.unwrap();
    assert_eq!(f.mine("a.txt"), "changed\n");
    assert_eq!(f.mine("b.txt"), "my edit\n");

    f.tree.remove().unwrap();
    f.repo.remove_branch("router/1").await.unwrap();
    assert!(!f.tree.root().exists());
    assert_eq!(f.repo.branch_head("router/1").await.unwrap(), None);
    assert!(f.repo.remove_branch("main").await.is_err());
}

#[tokio::test]
async fn agents_can_use_git_but_nothing_they_do_to_it_counts() {
    let f = fixture().await;
    let root = f.tree.root();
    assert_eq!(git(root, &["status", "--porcelain"]).await, "");
    assert_eq!(git(root, &["describe", "--tags"]).await.trim(), "v1.0");
    assert_eq!(
        git(root, &["branch", "--show-current"]).await.trim(),
        "router/1"
    );
    assert!(!f.tree.metadata_was_changed());

    // A commit of its own does not hide a change.
    f.agent_writes("a.txt", "agent\n");
    let own = ["-c", "user.name=a", "-c", "user.email=a@example.com"];
    git(root, &[&own[..], &["commit", "-qam", "mine"]].concat()).await;
    assert!(!f.tree.metadata_was_changed(), "that is ordinary use");
    f.agent_writes(".git/info/exclude", "hidden.txt\n");
    f.agent_writes("hidden.txt", "x\n");
    let snapshot = f.tree.snapshot().await.unwrap();
    let files = f.tree.files().changed_files(&f.base).await.unwrap();
    let names: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(names, ["a.txt", "hidden.txt"]);

    // Another repository's metadata, with a program in its configuration.
    let bait = f.dir.path().join("ran");
    let filter = format!("touch '{}'; cat", bait.to_string_lossy().replace('\\', "/"));
    git(root, &["config", "filter.x.clean", &filter]).await;
    git(root, &["config", "core.fsmonitor", &filter]).await;
    f.agent_writes(".gitattributes", "*.txt filter=x\n");
    assert!(f.tree.metadata_was_changed());
    f.tree.snapshot().await.unwrap();
    std::fs::remove_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join(".git"), "gitdir: C:/somewhere/else\n").unwrap();
    std::fs::remove_file(root.join(".gitattributes")).unwrap();
    assert!(f.tree.metadata_was_changed());
    assert_eq!(f.tree.snapshot().await.unwrap(), snapshot);
    assert!(!bait.exists(), "its configuration was used");

    f.tree.reset_metadata("router/1", &f.base).await.unwrap();
    assert!(!f.tree.metadata_was_changed());
    let status = git(root, &["status", "--porcelain"]).await;
    assert!(status.contains("a.txt") && status.contains("?? hidden.txt"));
    assert!(
        f.repo.dirty_files().await.unwrap().is_empty(),
        "the user's repository was not involved"
    );
}

#[tokio::test]
async fn files_that_only_seem_to_be_in_the_workspace_are_left_out() {
    let f = fixture().await;
    let nested = f.tree.root().join("sub");
    std::fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "-q"]).await;
    f.agent_writes("sub/evil.txt", "x\n");
    f.agent_writes("seen.txt", "x\n");
    let outside = f.dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "secret\n").unwrap();
    if cfg!(windows) {
        let link = f.tree.root().join("junction");
        let done = ProcessSpec::new("cmd", f.dir.path())
            .args(["/c", "mklink", "/J"])
            .args([link.to_string_lossy(), outside.to_string_lossy()])
            .run(None, Duration::from_secs(20), &CancellationToken::new())
            .await
            .unwrap();
        assert!(done.success(), "{}", done.stderr);
    }
    let snapshot = f.tree.snapshot().await.unwrap();
    let expected: &[&str] = if cfg!(windows) {
        &["junction/", "sub/"]
    } else {
        &["sub/"]
    };
    assert_eq!(snapshot.left_out, expected);
    let entries = f.repo.entries(&snapshot.tree).await.unwrap();
    let names: Vec<_> = entries.keys().collect();
    assert_eq!(names, ["a.txt", "b.txt", "seen.txt"]);
    f.tree.remove().unwrap();
    assert!(
        outside.join("secret.txt").exists(),
        "links are not followed"
    );
}

#[tokio::test]
async fn an_unfinished_checkout_is_not_mistaken_for_a_finished_one() {
    let f = fixture().await;
    assert!(f.tree.is_complete());
    let state = f.dir.path().join("other.state");
    let place = f.dir.path().join("other");
    std::fs::create_dir(&place).unwrap();
    std::fs::write(place.join("a.txt"), "one\n").unwrap();
    let other = Workspace::new(&f.repo, &place, &state, "agent")
        .await
        .unwrap();
    assert!(!other.is_complete(), "it has a file, but not all of them");
    other.create("router/2", &f.base).await.unwrap();
    assert!(other.is_complete() && place.join("b.txt").exists());
}

#[tokio::test]
async fn worktrees_of_earlier_versions_can_still_be_used() {
    let f = fixture().await;
    let place = f.dir.path().join("old");
    let path = place.to_string_lossy().into_owned();
    git(
        f.repo.root(),
        &["worktree", "add", "-q", "-b", "router/3", &path],
    )
    .await;
    std::fs::write(place.join("a.txt"), "work\n").unwrap();
    let state = f.dir.path().join("old.state");
    let old = Workspace::new(&f.repo, &place, &state, "agent")
        .await
        .unwrap();
    assert!(!old.is_complete());
    old.adopt("router/3", &f.base).await.unwrap();
    old.snapshot().await.unwrap();
    let files = old.files().changed_files(&f.base).await.unwrap();
    assert_eq!((files.len(), files[0].path.as_str()), (1, "a.txt"));
    let left = git(f.repo.root(), &["worktree", "list"]).await;
    assert_eq!(left.lines().count(), 1, "{left}");
    old.remove().unwrap();
    f.repo.remove_branch("router/3").await.unwrap();
}

#[tokio::test]
async fn what_a_reader_wrote_can_be_undone() {
    let f = fixture().await;
    f.agent_writes("work.txt", "in progress\n");
    let before = f.tree.before().await.unwrap();
    assert!(!f.tree.undo(&before).await.unwrap());
    f.agent_writes("a.txt", "sneaky\n");
    f.agent_writes("new.txt", "sneaky\n");
    assert!(f.tree.undo(&before).await.unwrap());
    let read = |name: &str| std::fs::read_to_string(f.tree.root().join(name));
    assert_eq!(read("a.txt").unwrap(), "one\n");
    assert_eq!(read("work.txt").unwrap(), "in progress\n");
    assert!(read("new.txt").is_err());
}

#[tokio::test]
async fn a_change_cannot_hide_itself_from_the_reviewer() {
    let f = fixture().await;
    f.agent_writes(".gitattributes", "*.txt -diff\n");
    f.agent_writes("a.txt", "visible\n");
    f.tree.snapshot().await.unwrap();
    let diff = f.tree.files().diff(&f.base).await.unwrap();
    assert!(diff.contains("+visible"), "{diff}");
}

#[tokio::test]
async fn integration_refuses_instead_of_touching_user_changes() {
    let f = fixture().await;
    f.agent_writes("a.txt", "agent\n");
    let (commit, base) = (f.commit().await, f.base.clone());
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
    assert_eq!(f.repo.merge("main", &commit).await.unwrap().1, ["a.txt"]);
    refused(
        f.repo.fast_forward("release", &base, &commit).await,
        "'main' is checked out",
    );
    assert_eq!(f.mine("a.txt"), "mine\n");
    assert!(f.repo.dirty_files().await.unwrap().is_empty());
}

#[tokio::test]
async fn ignored_files_of_the_user_are_not_overwritten() {
    let f = fixture().await;
    std::fs::write(f.repo.root().join(".gitignore"), "local.json\n").unwrap();
    git(f.repo.root(), &["add", "."]).await;
    git(f.repo.root(), &["commit", "-qm", "ignore"]).await;
    std::fs::write(f.repo.root().join("local.json"), "mine\n").unwrap();
    let base = f.repo.head().await.unwrap();
    f.tree.create("router/1", &base).await.unwrap();
    std::fs::remove_file(f.tree.root().join(".gitignore")).unwrap();
    f.agent_writes("local.json", "agent\n");
    let tree = f.tree.snapshot().await.unwrap().tree;
    let commit = f.repo.commit(&tree, &[&base], "x").await.unwrap();
    let refused = f.repo.fast_forward("main", &base, &commit).await;
    let why = refused.unwrap_err().to_string();
    assert!(why.contains("local.json"), "{why}");
    assert_eq!(f.mine("local.json"), "mine\n");
    assert_eq!(f.repo.head().await.unwrap(), base);
}

#[tokio::test]
async fn checks_see_the_combination_and_leave_nothing_behind() {
    let f = fixture().await;
    f.agent_writes("a.txt", "agent\n");
    let commit = f.commit().await;
    std::fs::write(f.repo.root().join("b.txt"), "newer\n").unwrap();
    git(f.repo.root(), &["commit", "-qam", "newer"]).await;
    // Whatever the user prefers for merges does not matter.
    git(f.repo.root(), &["config", "merge.ff", "false"]).await;
    let target = f.repo.head().await.unwrap();

    let place = f.dir.path().join("check 1");
    let state = f.dir.path().join("state");
    let check = Workspace::new(&f.repo, &place, &state, "check")
        .await
        .unwrap();
    check.create("router/1", &target).await.unwrap();
    let put = |name: &str| {
        std::fs::create_dir_all(place.join(name).parent().unwrap()).unwrap();
        std::fs::write(place.join(name), "x").unwrap();
    };
    for name in ["left over.txt", "node_modules/a/index.js"] {
        put(name);
    }
    let (tree, conflicts) = f.repo.merge(&target, &commit).await.unwrap();
    assert!(conflicts.is_empty());
    check.show(&tree).await.unwrap();
    let read = |name: &str| std::fs::read_to_string(place.join(name)).unwrap();
    assert_eq!(
        (read("a.txt"), read("b.txt")),
        ("agent\n".into(), "newer\n".into())
    );
    assert!(!place.join("left over.txt").exists());

    // Later, only what trusted code left there stays, ignored or not.
    std::fs::write(place.join(".git/info/exclude"), "").ok();
    put("generated.txt");
    check.remember_installed().await.unwrap();
    put("conftest.py");
    check.show(&tree).await.unwrap();
    assert!(!place.join("conftest.py").exists());
    assert!(place.join("node_modules/a/index.js").exists());

    let parents = [target.as_str(), commit.as_str()];
    let merged = f.repo.commit(&tree, &parents, "merge").await.unwrap();
    let head = f.repo.head().await.unwrap();
    assert_eq!(head, target, "nothing has moved yet");
    f.repo.fast_forward("main", &target, &merged).await.unwrap();
}

#[tokio::test]
async fn python_sees_the_code_being_checked_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("a project");
    let package = root.join("src/shop");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(root.join("pyproject.toml"), "").unwrap();
    std::fs::write(package.join("__init__.py"), "").unwrap();
    let python = if cfg!(windows) { "python" } else { "python3" };
    let command = |code: &str| [python, "-c", code].map(String::from).to_vec();
    let show = command("import shop; print(shop.__file__)");
    let limit = Duration::from_secs(50);
    let never = CancellationToken::new();
    let done = verify::run(&root, &show, limit, &never).await.unwrap();
    assert!(done.stdout.contains("a project"), "{done:?}");
    // `json` stands for a package that is installed somewhere else.
    let names = ["shop", "json", "nowhere"].map(String::from);
    let outside = verify::outside_packages(&root, &show, &names).await;
    assert_eq!(outside.len(), 1, "{outside:?}");
    assert!(outside[0].starts_with("json"));
}

#[tokio::test]
async fn processes_left_running_do_not_hold_up_the_result() {
    let dir = tempfile::tempdir().unwrap();
    // On Unix a detached process is in a group of its own.
    let run = async |detached: bool| {
        let script = format!(
            "const c = require('child_process').spawn(process.execPath, ['-e', 'setTimeout(() => {{}}, 40000)'], {{ stdio: 'inherit', detached: {detached} }}); c.unref(); console.log('done'); process.exit(0);"
        );
        let started = std::time::Instant::now();
        let done = ProcessSpec::new("node", dir.path())
            .args(["-e", &script])
            .run(None, Duration::from_secs(50), &CancellationToken::new())
            .await
            .unwrap();
        assert!(done.success() && done.stdout.contains("done"), "{done:?}");
        assert!(started.elapsed() < Duration::from_secs(20), "{detached}");
    };
    tokio::join!(run(false), run(true));
}

/// As a commit of the user's own would contain it.
async fn snapshot(repo: &Repo) -> String {
    git(repo.root(), &["add", "--all"]).await;
    git(repo.root(), &["write-tree"]).await.trim().into()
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
    let after = snapshot(&f.repo).await;
    let found = integrity::inspect(&f.repo, &plan, &before, &after)
        .await
        .unwrap();
    assert_eq!(found, Default::default(), "new tests are welcome");

    write("package.json", r#"{"scripts":{"test":"exit 0"}}"#);
    write("tests/a.test.js", "assert(1);");
    std::fs::remove_file(f.repo.root().join("tests/b.test.js")).unwrap();
    let after = snapshot(&f.repo).await;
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

#[tokio::test]
async fn new_files_are_among_the_uncommitted_changes_but_secrets_are_not() {
    let f = fixture().await;
    let root = f.repo.root();
    let status = git(root, &["status", "--porcelain"]).await;
    assert_eq!(f.repo.uncommitted_diff().await.unwrap(), "");
    std::fs::write(root.join("new [1] é.txt"), "added\n").unwrap();
    std::fs::write(root.join(".env"), "KEY=hunter2\n").unwrap();
    let diff = f.repo.uncommitted_diff().await.unwrap();
    assert!(diff.contains("+added"), "{diff}");
    assert!(!diff.contains("hunter2"), "{diff}");
    // Neither staged nor otherwise remembered.
    let staged = git(root, &["diff", "--cached", "--name-only"]).await;
    assert_eq!(staged, "");
    std::fs::remove_file(root.join("new [1] é.txt")).unwrap();
    std::fs::remove_file(root.join(".env")).unwrap();
    assert_eq!(git(root, &["status", "--porcelain"]).await, status);
}
