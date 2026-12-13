//! One poll: bring the checkout to validated `main`, then the listed projects
//! to the checkout.
use crate::{
    Result, compose,
    forge::{self, Validation},
    git::{MAIN, Repo},
    inventory,
    rollout::{Runner, Step},
    state::{Attempt, Outcome, State, Store, Waiting, now},
};
use std::{collections::BTreeMap, env, fs, path::PathBuf};

pub struct Config {
    pub directory: PathBuf,
    wait: u64,
    health_wait: u64,
}

impl Config {
    pub fn from_env() -> Self {
        let seconds = |name: &str| env::var(name).ok().and_then(|v| v.parse().ok());
        Config {
            directory: env::var_os("SRVCTL_DIRECTORY").map_or_else(|| "/srv".into(), PathBuf::from),
            wait: seconds("SRVCTL_WAIT_SECONDS").unwrap_or(300),
            health_wait: seconds("SRVCTL_HEALTH_SECONDS").unwrap_or(300),
        }
    }

    fn runner<'a>(&self, repo: &'a Repo, store: &'a Store, head: &'a str) -> Runner<'a> {
        Runner {
            repo,
            store,
            head,
            wait: self.wait,
            health_wait: self.health_wait,
        }
    }
}

const STALLED_AFTER: u64 = 30 * 60;

/// Problems of one poll by a stable key. A key that the previous poll did not
/// have is what fails the unit, so a key never contains anything that varies
/// between polls for the same problem.
type Problems = BTreeMap<String, String>;

pub fn short(commit: &str) -> &str {
    &commit[..commit.len().min(10)]
}

fn list(paths: &[String]) -> String {
    let shown = paths.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    match paths.len() {
        0..=5 => shown,
        more => format!("{shown} and {} more", more - 5),
    }
}

fn setting(name: &str) -> Result<String> {
    env::var(name).map_err(|_| format!("{name} is not set. Run the poll through srvctl.service."))
}

fn credential(name: &str) -> Result<String> {
    let path = PathBuf::from(setting("CREDENTIALS_DIRECTORY")?).join(name);
    fs::read_to_string(&path)
        .map(|text| text.trim().to_owned())
        .map_err(|e| format!("credential {name}: {e}"))
}

/// Why the checkout cannot be used, if so. Checked before anything is touched.
fn unusable(repo: &Repo) -> Result<Option<(&'static str, String)>> {
    if repo.branch().as_deref() != Some("main") {
        return Ok(Some((
            "checkout:branch",
            "the checkout is not on main".into(),
        )));
    }
    let dirty = repo.dirty()?;
    if !dirty.is_empty() {
        return Ok(Some((
            "checkout:dirty",
            format!(
                "the checkout has local changes to tracked files: {}",
                list(&dirty)
            ),
        )));
    }
    Ok(None)
}

/// Returns false when this poll found a problem that the previous one did not report.
pub fn sync(config: &Config) -> Result<bool> {
    let repo = Repo::checkout(&config.directory)?;
    let Some((store, mut state)) = Store::open(&repo.git_dir()?)? else {
        println!("another srvctl run is active, skipping this poll");
        return Ok(true);
    };
    let mut problems = Problems::new();
    // An attempt without a result means the runner died while Compose ran.
    // That is reported even if this poll goes on to repair the project.
    for (name, attempt) in &mut state.projects {
        if attempt.outcome == Outcome::Running {
            attempt.outcome = Outcome::Interrupted;
            let (key, text) = failure(name, attempt);
            problems.insert(key, text);
        }
    }
    // An error is a problem like any other: reported once, not at every poll.
    if let Err(e) = poll(config, &repo, &store, &mut state, &mut problems) {
        problems.insert(format!("error:{e}"), e);
    }
    observe(&state, &mut problems);

    let mut fresh = false;
    for (key, text) in &problems {
        if state.problems.contains_key(key) {
            println!("problem: {text}");
        } else {
            println!("new problem: {text}");
            fresh = true;
        }
    }
    state.problems = problems;
    state.last_poll = Some(now());
    store.save(&state)?;
    Ok(!fresh)
}

fn poll(
    config: &Config,
    repo: &Repo,
    store: &Store,
    state: &mut State,
    problems: &mut Problems,
) -> Result<()> {
    if let Some((key, why)) = unusable(repo)? {
        problems.insert(key.into(), why);
    } else if advance(repo, store, state, problems)? {
        reconcile(config, repo, store, state, problems)?;
    }
    Ok(())
}

/// The key and the text of a recorded failure.
fn failure(name: &str, attempt: &Attempt) -> (String, String) {
    (
        format!("project:{name}:failed:{}", attempt.commit),
        format!(
            "{name}: {} at {}",
            attempt.outcome.describe(),
            short(&attempt.commit)
        ),
    )
}

/// Bring the checkout to the fetched `main` once that commit has passed
/// validation. Returns false when the checkout must not be deployed from.
fn advance(repo: &Repo, store: &Store, state: &mut State, problems: &mut Problems) -> Result<bool> {
    let url = credential("url")?;
    let fetched = repo.fetch(&url);
    if let Err(e) = &fetched {
        problems.insert("fetch".into(), format!("cannot fetch main: {e}"));
    }
    let Some(target) = repo.try_resolve(MAIN) else {
        return Ok(true);
    };
    let head = repo.resolve("HEAD")?;
    if !repo.is_ancestor(&head, &target)? {
        problems.insert(
            "checkout:diverged".into(),
            "the checkout holds commits that main lacks".into(),
        );
        return Ok(false);
    }
    if fetched.is_err() {
        return Ok(true);
    }

    if state.validated.as_deref() != Some(target.as_str()) {
        let forge = forge::connect(
            &setting("SRVCTL_FORGE")?,
            &url,
            &credential("token")?,
            &setting("SRVCTL_CONTEXT")?,
        )?;
        match forge.validation(&target) {
            Err(e) => {
                problems.insert("forge".into(), format!("cannot ask the forge: {e}"));
                return Ok(true);
            }
            Ok(Validation::Pending) => {
                let since = match &state.waiting {
                    Some(waiting) if waiting.commit == target => waiting.since,
                    _ => now(),
                };
                if now().saturating_sub(since) > STALLED_AFTER {
                    problems.insert(
                        format!("validation:stalled:{target}"),
                        format!(
                            "validation of {} has not finished after 30 minutes",
                            short(&target)
                        ),
                    );
                } else {
                    println!("waiting for validation of {}", short(&target));
                }
                state.waiting = Some(Waiting {
                    commit: target,
                    since,
                });
                return Ok(true);
            }
            Ok(Validation::Failed) => {
                problems.insert(
                    format!("validation:failed:{target}"),
                    format!(
                        "validation failed for {}, so it is not deployed",
                        short(&target)
                    ),
                );
                return Ok(true);
            }
            Ok(Validation::Passed) => {}
        }
        let errors = inventory::check(repo, &target);
        if !errors.is_empty() {
            problems.insert(
                format!("check:{target}"),
                format!(
                    "{} cannot be deployed: {}",
                    short(&target),
                    errors.join("; ")
                ),
            );
            return Ok(true);
        }
    }

    if head != target {
        if let Some(dir) = repo.unwritable(&head, &target)? {
            problems.insert(
                "checkout:unwritable".into(),
                format!(
                    "cannot write to {}, so the checkout stays at {}",
                    dir.display(),
                    short(&head)
                ),
            );
            return Ok(true);
        }
        let merged = repo.fast_forward(&target);
        let dirty = repo.dirty()?;
        if !dirty.is_empty() {
            problems.insert(
                "checkout:mixed".into(),
                format!(
                    "the fast-forward to {} stopped halfway. These files no longer match the \
                     checked-out commit: {}. Fix the cause, then run `git restore .` in the checkout.",
                    short(&target),
                    list(&dirty)
                ),
            );
            return Ok(false);
        }
        if merged.is_err() || repo.resolve("HEAD")? != target {
            problems.insert(
                "checkout:merge".into(),
                format!(
                    "cannot fast-forward the checkout to {}. The journal has Git's reason.",
                    short(&target)
                ),
            );
            return Ok(true);
        }
        println!("checkout moved to {}", short(&target));
    }
    state.waiting = None;
    state.validated = Some(target);
    store.save(state)?;
    Ok(true)
}

/// Roll out what differs from the last attempt, while the checkout is at the
/// validated commit.
fn reconcile(
    config: &Config,
    repo: &Repo,
    store: &Store,
    state: &mut State,
    problems: &mut Problems,
) -> Result<()> {
    let head = repo.resolve("HEAD")?;
    if state.validated.as_deref() != Some(head.as_str()) {
        println!(
            "the checkout is at {}, which has not passed validation, so nothing is rolled out",
            short(&head)
        );
        return Ok(());
    }
    let inventory = match inventory::load(repo, &head) {
        Ok(inventory) => inventory,
        Err(e) => {
            problems.insert("inventory".into(), e);
            return Ok(());
        }
    };
    state
        .projects
        .retain(|name, _| inventory.projects.contains_key(name));
    let runner = config.runner(repo, store, &head);
    for (name, project) in &inventory.projects {
        match runner.project(state, name, project, false)? {
            Step::Current | Step::StillFailed | Step::Failed => {}
            Step::RolledOut => println!("{name}: rolled out {}", short(&head)),
            Step::Blocked { kind, why } => {
                problems.insert(format!("project:{name}:{kind}"), format!("{name}: {why}"));
            }
        }
    }
    Ok(())
}

/// Problems that follow from the recorded attempts and from what Docker runs.
/// They are reported at every poll, whether or not this poll reached the project.
fn observe(state: &State, problems: &mut Problems) {
    for (name, attempt) in &state.projects {
        if attempt.outcome.failed() {
            let (key, text) = failure(name, attempt);
            problems.insert(key, text);
        }
    }
    if state.projects.is_empty() {
        return;
    }
    let containers = match compose::containers() {
        Ok(containers) => containers,
        Err(e) => {
            problems.insert("docker".into(), format!("cannot list containers: {e}"));
            return;
        }
    };
    for (name, attempt) in &state.projects {
        let mut left: Vec<&str> = containers
            .iter()
            .filter(|c| c.project == *name && !c.one_off && !attempt.services.contains(&c.service))
            .map(|c| c.service.as_str())
            .collect();
        left.sort_unstable();
        left.dedup();
        if !left.is_empty() {
            problems.insert(
                format!("project:{name}:leftover"),
                format!(
                    "{name}: containers of services that are not in compose.yml still exist: {}",
                    left.join(", ")
                ),
            );
        }
    }
}

/// An operator asks for a rollout of one project from the checkout as it is.
pub fn retry(config: &Config, name: &str) -> Result<()> {
    let repo = Repo::checkout(&config.directory)?;
    let (store, mut state) = Store::open(&repo.git_dir()?)?
        .ok_or("a poll is running. Try again when it has finished.")?;
    if let Some((_, why)) = unusable(&repo)? {
        return Err(why);
    }
    let head = repo.resolve("HEAD")?;
    if state.validated.as_deref() != Some(head.as_str()) {
        return Err(format!(
            "the checkout is at {}, which has not passed validation",
            short(&head)
        ));
    }
    let inventory = inventory::load(&repo, &head)?;
    let project = inventory
        .projects
        .get(name)
        .ok_or_else(|| format!("{name} is not listed in srvctl.yml"))?;
    if let Some(attempt) = state.projects.get_mut(name)
        && attempt.outcome == Outcome::Running
    {
        attempt.outcome = Outcome::Interrupted;
    }
    let step = config
        .runner(&repo, &store, &head)
        .project(&mut state, name, project, true)?;
    match step {
        Step::RolledOut | Step::Current => {
            // The next poll would drop it anyway. `status` should not show it until then.
            let failed = format!("project:{name}:failed:");
            state.problems.retain(|key, _| !key.starts_with(&failed));
            store.save(&state)?;
            println!("{name}: rolled out {}", short(&head));
            Ok(())
        }
        Step::Blocked { why, .. } => Err(format!("{name}: {why}")),
        Step::Failed | Step::StillFailed => Err(format!(
            "{name}: {}",
            state
                .projects
                .get(name)
                .map_or("failed", |attempt| attempt.outcome.describe())
        )),
    }
}
