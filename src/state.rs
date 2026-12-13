//! What the runner remembers between polls, in one file inside the checkout's
//! `.git` directory. An attempt is written before Compose starts, so an
//! interrupted rollout is never mistaken for one that did not happen.
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Default, Serialize, Deserialize)]
pub struct State {
    /// The commit that passed validation and that the checkout was brought to.
    pub validated: Option<String>,
    /// A fetched commit whose validation has not finished.
    pub waiting: Option<Waiting>,
    pub last_poll: Option<u64>,
    /// Problems of the last poll, by a stable key.
    pub problems: BTreeMap<String, String>,
    pub projects: BTreeMap<String, Attempt>,
}

#[derive(Serialize, Deserialize)]
pub struct Waiting {
    pub commit: String,
    pub since: u64,
}

/// The last time Compose was started for a project, and how it ended.
#[derive(Clone, Serialize, Deserialize)]
pub struct Attempt {
    pub directory: String,
    pub health: Option<String>,
    pub commit: String,
    /// The last commit that was rolled out successfully.
    pub succeeded: Option<String>,
    pub outcome: Outcome,
    pub at: u64,
    /// The services of the attempted project, to tell leftover containers.
    pub services: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Ok,
    /// `up` was started and no result was recorded.
    Running,
    FailedUp,
    FailedHealth,
    Interrupted,
}

impl Outcome {
    pub fn failed(self) -> bool {
        self != Outcome::Ok
    }
    pub fn describe(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Running => "running",
            Outcome::FailedUp => "docker compose up failed",
            Outcome::FailedHealth => "the health check failed",
            Outcome::Interrupted => "the rollout was interrupted",
        }
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn file(git_dir: &Path) -> PathBuf {
    git_dir.join("srvctl/state.json")
}

impl State {
    /// For `status`, which must work while a poll holds the lock.
    pub fn read(git_dir: &Path) -> Result<State> {
        let path = file(git_dir);
        match fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).map_err(|e| {
                format!(
                    "{} is damaged ({e}). Delete it to start over.",
                    path.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }
}

/// The state file while this process holds the lock on it.
pub struct Store {
    path: PathBuf,
    _lock: File,
}

impl Store {
    /// `None` when another poll or `retry` is running.
    pub fn open(git_dir: &Path) -> Result<Option<(Store, State)>> {
        let path = file(git_dir);
        let dir = path.parent().ok_or("missing state directory")?;
        let io = |e: std::io::Error| format!("{}: {e}", dir.display());
        fs::create_dir_all(dir).map_err(io)?;
        let lock = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("lock"))
            .map_err(io)?;
        if lock.try_lock().is_err() {
            return Ok(None);
        }
        let state = State::read(git_dir)?;
        Ok(Some((Store { path, _lock: lock }, state)))
    }

    /// Replace the file in one step and make sure it reached the disk.
    pub fn save(&self, state: &State) -> Result<()> {
        let io = |e: std::io::Error| format!("{}: {e}", self.path.display());
        let dir = self.path.parent().ok_or("missing state directory")?;
        let tmp = self.path.with_extension("json.new");
        let mut data = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
        data.push(b'\n');
        let mut out = File::create(&tmp).map_err(io)?;
        out.write_all(&data).map_err(io)?;
        out.sync_all().map_err(io)?;
        fs::rename(&tmp, &self.path).map_err(io)?;
        File::open(dir).and_then(|d| d.sync_all()).map_err(io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn saves_atomically_and_locks_out_a_second_run() {
        let dir = std::env::temp_dir().join(format!("srvctl-state-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (store, mut state) = Store::open(&dir).unwrap().unwrap();
        assert!(state.projects.is_empty());
        assert!(Store::open(&dir).unwrap().is_none());
        state.projects.insert(
            "web".into(),
            Attempt {
                directory: "web".into(),
                health: None,
                commit: "1".repeat(40),
                succeeded: None,
                outcome: Outcome::FailedUp,
                at: 1,
                services: vec!["app".into()],
            },
        );
        store.save(&state).unwrap();
        let text = fs::read_to_string(file(&dir)).unwrap();
        assert!(text.contains(r#""outcome": "failed-up""#), "{text}");
        assert_eq!(
            State::read(&dir).unwrap().projects["web"].outcome,
            Outcome::FailedUp
        );
        drop(store);
        assert!(Store::open(&dir).unwrap().is_some());
        fs::write(file(&dir), "{").unwrap();
        assert!(State::read(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
