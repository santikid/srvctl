//! Git operations on one repository. Reads use committed objects only.
use crate::{
    Result,
    exec::{Cmd, cmd},
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

/// Where the fetched `main` is kept in the checkout.
pub const MAIN: &str = "refs/remotes/origin/main";

pub struct Repo {
    root: PathBuf,
}

impl Repo {
    /// Any repository, including a bare one. Enough for `check`.
    pub fn open(dir: &Path) -> Result<Self> {
        let root = dir
            .canonicalize()
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let repo = Self { root };
        repo.git("git rev-parse")
            .args(["rev-parse", "--git-dir"])
            .quiet()
            .output()
            .map_err(|_| format!("{} is not a Git repository", repo.root.display()))?;
        Ok(repo)
    }

    /// The root of a work tree, as the runner needs it.
    pub fn checkout(dir: &Path) -> Result<Self> {
        let repo = Self::open(dir)?;
        let top = repo
            .git("git rev-parse")
            .args(["rev-parse", "--show-toplevel"])
            .quiet()
            .output()
            .map_err(|_| format!("{} is not a Git checkout", repo.root.display()))?;
        if Path::new(top.trim_end_matches('\n')) != repo.root {
            return Err(format!(
                "{} is not the root of its checkout",
                repo.root.display()
            ));
        }
        Ok(repo)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    // No user or system configuration, no hooks and no replacement objects:
    // what Git does here depends on the repository alone.
    fn git(&self, what: &str) -> Cmd {
        cmd("git", what)
            .dir(&self.root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args(["-c", "core.hooksPath=/dev/null"])
    }

    pub fn git_dir(&self) -> Result<PathBuf> {
        let dir = self
            .git("git rev-parse")
            .args(["rev-parse", "--absolute-git-dir"])
            .output()?;
        Ok(PathBuf::from(dir.trim_end_matches('\n')))
    }

    pub fn resolve(&self, rev: &str) -> Result<String> {
        self.try_resolve(rev)
            .ok_or_else(|| format!("cannot resolve {rev}"))
    }

    pub fn try_resolve(&self, rev: &str) -> Option<String> {
        self.git("git rev-parse")
            .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
            .arg(format!("{rev}^{{commit}}"))
            .quiet()
            .output()
            .ok()
            .map(|sha| sha.trim().to_owned())
    }

    /// A committed file, or `None` when the commit has no such file.
    pub fn read(&self, commit: &str, path: &str) -> Option<String> {
        self.git("git cat-file")
            .args(["cat-file", "blob"])
            .arg(format!("{commit}:{path}"))
            .quiet()
            .output()
            .ok()
    }

    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        self.git("git merge-base")
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .quiet()
            .succeeds()
    }

    /// Paths that differ between two commits, relative to the repository root.
    pub fn changed(&self, from: &str, to: &str, below: Option<&str>) -> Result<Vec<String>> {
        let mut diff = self.git("git diff").args([
            "diff",
            "--no-ext-diff",
            "--no-renames",
            "--name-only",
            "-z",
            from,
            to,
            "--",
        ]);
        if let Some(path) = below {
            diff = diff.arg(path);
        }
        Ok(diff
            .quiet()
            .output()?
            .split_terminator('\0')
            .map(str::to_owned)
            .collect())
    }

    pub fn branch(&self) -> Option<String> {
        self.git("git symbolic-ref")
            .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
            .quiet()
            .output()
            .ok()
            .map(|name| name.trim().to_owned())
    }

    /// Tracked paths that differ from HEAD, in the index or in the work tree.
    pub fn dirty(&self) -> Result<Vec<String>> {
        let status = self
            .git("git status")
            .args([
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--untracked-files=no",
            ])
            .output()?;
        Ok(status
            .split_terminator('\0')
            .filter_map(|entry| entry.get(3..))
            .map(str::to_owned)
            .collect())
    }

    /// Fetch `main` without forcing. A rewritten `main` is refused.
    pub fn fetch(&self, url: &str) -> Result<()> {
        self.git("git fetch")
            .args([
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-recurse-submodules",
                "--no-write-fetch-head",
                "--",
                url,
            ])
            .arg(format!("refs/heads/main:{MAIN}"))
            .limit(120)
            .run()
    }

    /// The first changed path Git could not write, if any. Git replaces a file
    /// by unlinking it, so what counts is the directory that holds it.
    pub fn unwritable(&self, from: &str, to: &str) -> Result<Option<PathBuf>> {
        let mut seen = BTreeSet::new();
        for path in self.changed(from, to, None)? {
            let full = self.root.join(path);
            let Some(dir) = full.ancestors().skip(1).find(|dir| dir.is_dir()) else {
                continue;
            };
            if seen.insert(dir.to_owned())
                && !cmd("test", "write test")
                    .args(["-w".as_ref(), dir.as_os_str(), "-a".as_ref(), "-x".as_ref()])
                    .arg(dir)
                    .succeeds()?
            {
                return Ok(Some(dir.to_owned()));
            }
        }
        Ok(None)
    }

    /// Never overwrite a file on the host. With a deny-by-default `.gitignore`
    /// every untracked file is an ignored one, which Git replaces by default.
    pub fn fast_forward(&self, target: &str) -> Result<()> {
        self.git("git merge")
            .args([
                "merge",
                "--ff-only",
                "--no-overwrite-ignore",
                "--no-stat",
                target,
            ])
            .limit(300)
            .run()
    }
}
