//! Decide whether a project needs a rollout, and run it.
use crate::{
    Result,
    compose::{self, Compose},
    exec::cmd,
    git::Repo,
    inventory::Project,
    state::{Attempt, Outcome, State, Store, now},
};
use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};

pub struct Runner<'a> {
    pub repo: &'a Repo,
    pub store: &'a Store,
    /// The commit the checkout is at.
    pub head: &'a str,
    /// Seconds Compose may wait for containers, and the health check for a 200.
    pub wait: u64,
    pub health_wait: u64,
}

pub enum Step {
    /// Nothing changed since the last attempt, which succeeded.
    Current,
    /// Nothing changed since the last attempt, which failed.
    StillFailed,
    RolledOut,
    /// Stopped before any container was touched. Worth another try at the next poll.
    Blocked {
        kind: &'static str,
        why: String,
    },
    /// `up` or the health check failed. Recorded in the state.
    Failed,
}

/// How the project differs from what the last attempt used.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    None,
    Some,
    /// Git no longer has the attempted commit, so nobody can tell.
    Unknown,
}

#[derive(Debug, PartialEq)]
enum Plan {
    Skip,
    StillFailed,
    /// `recreate`: the containers are in an unknown state.
    Rollout {
        recreate: bool,
    },
    HealthOnly,
}

// `asked` is an operator running `srvctl retry`.
fn plan(last: Option<Outcome>, change: Change, asked: bool) -> Plan {
    let unknown = change == Change::Unknown;
    match last {
        None => Plan::Rollout { recreate: false },
        Some(Outcome::Ok) if change == Change::None && !asked => Plan::Skip,
        Some(Outcome::Ok) => Plan::Rollout { recreate: unknown },
        // A failure is tried again when Git shows a change, or on request.
        // A commit that vanished is no evidence of a change.
        Some(_) if !asked && change != Change::Some => Plan::StillFailed,
        // `up` went through, so the containers match what was attempted.
        Some(Outcome::FailedHealth) if change == Change::None => Plan::HealthOnly,
        Some(Outcome::FailedHealth) => Plan::Rollout { recreate: unknown },
        Some(_) => Plan::Rollout { recreate: true },
    }
}

fn blocked(kind: &'static str, why: impl Into<String>) -> Result<Step> {
    Ok(Step::Blocked {
        kind,
        why: why.into(),
    })
}

impl Runner<'_> {
    pub fn project(
        &self,
        state: &mut State,
        name: &str,
        project: &Project,
        asked: bool,
    ) -> Result<Step> {
        let last = state.projects.get(name).cloned();
        // Paths below the directory that differ from the last attempt.
        let mut paths = vec![];
        let mut change = Change::None;
        if let Some(attempt) = &last {
            if self.repo.try_resolve(&attempt.commit).is_none() {
                change = Change::Unknown;
            } else {
                // A comparison that fails says nothing about the project.
                paths =
                    match self
                        .repo
                        .changed(&attempt.commit, self.head, Some(&project.directory))
                    {
                        Ok(paths) => paths,
                        Err(e) => return blocked("git", e),
                    };
                if !paths.is_empty()
                    || attempt.directory != project.directory
                    || attempt.health != project.health
                {
                    change = Change::Some;
                }
            }
        }
        let recreate = match plan(last.as_ref().map(|a| a.outcome), change, asked) {
            Plan::Skip => return Ok(Step::Current),
            Plan::StillFailed => return Ok(Step::StillFailed),
            Plan::HealthOnly => {
                let commit = last.map(|a| a.commit).ok_or("missing attempt")?;
                return self.finish(state, name, project, commit);
            }
            Plan::Rollout { recreate } => recreate,
        };

        let dir = self.repo.root().join(&project.directory);
        let compose = Compose { name, dir: &dir };
        let model = match compose.render() {
            Ok(model) => model,
            Err(e) => return blocked("render", e),
        };
        if !model.unpinned.is_empty() {
            return blocked(
                "pins",
                format!(
                    "the rendered project has services without a pinned image: {}",
                    model.unpinned.join(", ")
                ),
            );
        }
        let existing = match compose::containers() {
            Ok(all) => all,
            Err(e) => return blocked("docker", e),
        };
        if let Some(other) = existing
            .iter()
            .find(|c| c.project == name && Path::new(&c.working_dir) != dir)
        {
            return blocked(
                "collision",
                format!(
                    "containers of a project with this name were created from {}",
                    other.working_dir
                ),
            );
        }
        // Docker would create a missing source as an empty directory owned by
        // root. A source the runner cannot look at might be missing as well.
        for bind in &model.binds {
            match bind.try_exists() {
                Ok(true) => {}
                Ok(false) => {
                    return blocked(
                        "bind",
                        format!("the bind source {} does not exist", bind.display()),
                    );
                }
                Err(e) => {
                    return blocked(
                        "bind",
                        format!(
                            "cannot tell whether the bind source {} exists: {}",
                            bind.display(),
                            e.kind()
                        ),
                    );
                }
            }
        }
        // Compose compares definitions, not the contents of mounted files.
        let recreate = recreate
            || paths.iter().any(|path| {
                let full = self.repo.root().join(path);
                let mounts = |under: &Path| full.starts_with(under);
                model.binds.iter().any(|p| mounts(p)) || model.files.iter().any(|p| mounts(p))
            });
        if let Err(e) = compose.pull() {
            return blocked("pull", e);
        }
        // Everything above took time. From here on containers change, so the
        // checkout has to be what was validated and rendered.
        if let Some(why) = self.moved()? {
            return blocked("checkout", why);
        }
        let abandoned = compose::abandoned(&existing, name);
        if !abandoned.is_empty() {
            println!(
                "{name}: removing a replacement container that an interrupted run never started"
            );
            if let Err(e) = compose::remove(&abandoned) {
                return blocked("docker", e);
            }
        }

        state.projects.insert(
            name.to_owned(),
            Attempt {
                directory: project.directory.clone(),
                health: project.health.clone(),
                commit: self.head.to_owned(),
                succeeded: last.and_then(|a| a.succeeded),
                outcome: Outcome::Running,
                at: now(),
                services: model.services,
            },
        );
        self.store.save(state)?;
        if let Err(e) = compose.up(recreate, self.wait) {
            eprintln!("{name}: {e}");
            return self.record(state, name, Outcome::FailedUp);
        }
        self.finish(state, name, project, self.head.to_owned())
    }

    /// Why the checkout is no longer the commit this rollout started from.
    fn moved(&self) -> Result<Option<String>> {
        if self.repo.branch().as_deref() != Some("main") || self.repo.resolve("HEAD")? != self.head
        {
            return Ok(Some("the checkout moved during the rollout".into()));
        }
        if !self.repo.dirty()?.is_empty() {
            return Ok(Some(
                "tracked files in the checkout changed during the rollout".into(),
            ));
        }
        Ok(None)
    }

    // `up` went through. The health check decides the result.
    fn finish(
        &self,
        state: &mut State,
        name: &str,
        project: &Project,
        commit: String,
    ) -> Result<Step> {
        if let Some(url) = &project.health
            && !healthy(url, self.health_wait)
        {
            eprintln!("{name}: {url} did not answer 200");
            return self.record(state, name, Outcome::FailedHealth);
        }
        if let Some(attempt) = state.projects.get_mut(name) {
            attempt.succeeded = Some(commit);
        }
        self.record(state, name, Outcome::Ok)
    }

    fn record(&self, state: &mut State, name: &str, outcome: Outcome) -> Result<Step> {
        let attempt = state.projects.get_mut(name).ok_or("missing attempt")?;
        attempt.outcome = outcome;
        attempt.at = now();
        self.store.save(state)?;
        Ok(if outcome == Outcome::Ok {
            Step::RolledOut
        } else {
            Step::Failed
        })
    }
}

fn healthy(url: &str, limit: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(limit);
    loop {
        let code = cmd("curl", "health check")
            .args(["--disable", "--silent", "--proto", "=https"])
            .args(["--connect-timeout", "3", "--max-time", "5"])
            .args(["-o", "/dev/null", "-w", "%{http_code}", "--url", url])
            .quiet()
            .limit(15)
            .output();
        if code.as_deref() == Ok("200") {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_secs(limit.clamp(1, 5)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Outcome::*;

    #[test]
    fn plans_by_last_outcome() {
        let roll = |recreate| Plan::Rollout { recreate };
        // Never attempted.
        assert_eq!(plan(None, Change::None, false), roll(false));
        // Succeeded: only a change or an operator starts Compose again.
        assert_eq!(plan(Some(Ok), Change::None, false), Plan::Skip);
        assert_eq!(plan(Some(Ok), Change::Some, false), roll(false));
        assert_eq!(plan(Some(Ok), Change::None, true), roll(false));
        assert_eq!(plan(Some(Ok), Change::Unknown, false), roll(true));
        // A failed health check leaves known containers behind.
        assert_eq!(
            plan(Some(FailedHealth), Change::None, false),
            Plan::StillFailed
        );
        assert_eq!(
            plan(Some(FailedHealth), Change::None, true),
            Plan::HealthOnly
        );
        assert_eq!(plan(Some(FailedHealth), Change::Some, false), roll(false));
        assert_eq!(plan(Some(FailedHealth), Change::Unknown, true), roll(true));
        // After a failed or interrupted `up` nothing is known, so recreate.
        for unknown in [FailedUp, Interrupted, Running] {
            assert_eq!(plan(Some(unknown), Change::None, false), Plan::StillFailed);
            assert_eq!(plan(Some(unknown), Change::Some, false), roll(true));
            assert_eq!(plan(Some(unknown), Change::None, true), roll(true));
        }
        // A commit that vanished does not restart a failed rollout by itself.
        for failed in [FailedUp, FailedHealth, Interrupted] {
            assert_eq!(
                plan(Some(failed), Change::Unknown, false),
                Plan::StillFailed
            );
        }
    }
}
