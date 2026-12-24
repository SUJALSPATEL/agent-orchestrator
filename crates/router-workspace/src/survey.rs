//! Finds out what a task is about in this particular repository.

use crate::git::{GitError, Repo};
use router_core::classify::Facts;
use std::collections::BTreeSet;

const MAX_NAMED: usize = 30;

/// Extensions of files that contain code.
const CODE: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "java", "kt", "swift", "c", "h",
    "cc", "cpp", "hpp", "cs", "rb", "php", "scala", "ex", "exs", "dart", "vue", "svelte", "sql",
    "sh",
];

pub async fn survey(repo: &Repo, commit: &str, task: &str) -> Result<Facts, GitError> {
    let files: Vec<String> = repo.entries(commit).await?.into_keys().collect();
    let named = named_files(&files, task);
    let recent_commits = if named.is_empty() {
        0
    } else {
        repo.recent_commits(commit, &named).await?
    };
    Ok(Facts {
        files: files.len(),
        code_files: files
            .iter()
            .filter(|f| {
                f.rsplit_once('.')
                    .is_some_and(|(_, ext)| CODE.contains(&ext))
            })
            .count(),
        named,
        recent_commits,
        ..Default::default()
    })
}

/// Files that the task mentions by path, by file name, or by a distinctive
/// stem such as `cart` for `src/cart.ts`.
fn named_files(files: &[String], task: &str) -> Vec<String> {
    let task = task.to_lowercase().replace('\\', "/");
    let words: BTreeSet<&str> = task
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')))
        .map(|w| w.trim_matches(['.', '/', '-']))
        .filter(|w| w.len() >= 3)
        .collect();
    let mut exact = Vec::new();
    let mut by_stem = Vec::new();
    for file in files {
        let path = file.to_lowercase();
        let name = path.rsplit('/').next().unwrap_or(&path);
        let stem = name.split('.').next().unwrap_or(name);
        if words.contains(path.as_str())
            || (name.contains('.') && words.contains(name))
            || words
                .iter()
                .any(|w| w.contains('/') && path.starts_with(&format!("{w}/")))
        {
            exact.push(file.clone());
        } else if stem.len() >= 4 && words.contains(stem) {
            by_stem.push(file.clone());
        }
    }
    // A common word matching many files says nothing about any of them.
    if by_stem.len() <= 5 {
        exact.append(&mut by_stem);
    }
    exact.truncate(MAX_NAMED);
    exact
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_files_by_path_name_and_distinctive_stem() {
        let files: Vec<String> = [
            "src/cart.ts",
            "src/checkout/total.ts",
            "src/checkout/tax.ts",
            "a/index.ts",
            "b/index.ts",
            "c/index.ts",
            "d/index.ts",
            "e/index.ts",
            "f/index.ts",
            "README.md",
        ]
        .map(String::from)
        .to_vec();
        let find = |task: &str| named_files(&files, task);
        assert_eq!(
            find("Fix the cart total"),
            ["src/cart.ts", "src/checkout/total.ts"]
        );
        assert_eq!(find("Update README.md."), ["README.md"]);
        assert_eq!(find(r"rename things in src\checkout").len(), 2);
        assert_eq!(find("rebuild the index"), Vec::<String>::new());
    }
}
