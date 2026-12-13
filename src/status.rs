//! Show what the runner knows and what Docker runs right now. Reads only.
use crate::{
    Result,
    compose::{self, Container},
    git::{MAIN, Repo},
    inventory,
    state::{State, now},
    sync::{Config, short},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn ago(then: u64, now: u64) -> String {
    match now.saturating_sub(then) {
        s @ 0..60 => format!("{s}s ago"),
        s @ 60..3600 => format!("{}m ago", s / 60),
        s @ 3600..172_800 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

pub fn status(config: &Config, as_json: bool) -> Result<()> {
    let repo = Repo::checkout(&config.directory)?;
    let state = State::read(&repo.git_dir()?)?;
    let head = repo.resolve("HEAD")?;
    let observed = now();
    // What could not be observed is said, not guessed.
    let mut errors = vec![];
    let inventory = inventory::load(&repo, &head)
        .map_err(|e| errors.push(e))
        .ok();
    let containers = compose::containers()
        .map_err(|e| errors.push(format!("cannot list containers: {e}")))
        .ok();

    let mut names: BTreeSet<&String> = state.projects.keys().collect();
    if let Some(inventory) = &inventory {
        names.extend(inventory.projects.keys());
    }
    let mut projects = serde_json::Map::new();
    for name in names {
        let listed = inventory.as_ref().and_then(|i| i.projects.get(name));
        let attempt = state.projects.get(name);
        // Whether the next poll would start a rollout.
        let pending = match (listed, attempt) {
            (Some(project), Some(attempt)) => {
                attempt.directory != project.directory
                    || attempt.health != project.health
                    || repo
                        .changed(&attempt.commit, &head, Some(&project.directory))
                        .map_or(true, |paths| !paths.is_empty())
            }
            (Some(_), None) => true,
            (None, _) => false,
        };
        let running: Option<Vec<&Container>> = containers.as_ref().map(|all| {
            all.iter()
                .filter(|c| c.project == *name && !c.one_off)
                .collect()
        });
        projects.insert(
            name.clone(),
            json!({
                "listed": listed.is_some(),
                "directory": listed.map(|p| &p.directory).or(attempt.map(|a| &a.directory)),
                "health": listed.and_then(|p| p.health.as_ref()),
                "pending": pending,
                "attempt": attempt.map(|a| json!({
                    "commit": a.commit,
                    "succeeded": a.succeeded,
                    "outcome": a.outcome,
                    "at": a.at,
                })),
                "containers": running,
            }),
        );
    }
    let report = json!({
        "observed_at": observed,
        "checkout": {
            "directory": repo.root(),
            "branch": repo.branch(),
            "head": head,
            "main": repo.try_resolve(MAIN),
            "validated": state.validated,
        },
        "waiting": state.waiting,
        "last_poll": state.last_poll,
        "problems": state.problems,
        "projects": projects,
        "errors": errors,
    });
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        print(&report, observed);
    }
    Ok(())
}

fn print(report: &Value, observed: u64) {
    let text = |value: &Value| value.as_str().map(short).unwrap_or("-").to_owned();
    let checkout = &report["checkout"];
    let validated = if checkout["validated"] == checkout["head"] {
        "validated"
    } else {
        "not validated"
    };
    println!(
        "{} on {} at {} ({validated}), main on the forge at {}",
        checkout["directory"].as_str().unwrap_or("?"),
        checkout["branch"].as_str().unwrap_or("no branch"),
        text(&checkout["head"]),
        text(&checkout["main"]),
    );
    match report["last_poll"].as_u64() {
        Some(at) => println!("last poll {}", ago(at, observed)),
        None => println!("no poll has run yet"),
    }
    if let Some(waiting) = report["waiting"].as_object() {
        println!(
            "waiting for validation of {} since {}",
            text(&waiting["commit"]),
            ago(waiting["since"].as_u64().unwrap_or(observed), observed)
        );
    }
    for error in report["errors"].as_array().into_iter().flatten() {
        println!("not observed: {}", error.as_str().unwrap_or("?"));
    }
    let problems = report["problems"].as_object();
    if problems.is_some_and(|p| !p.is_empty()) {
        println!("\nproblems at the last poll");
        for problem in problems.into_iter().flatten().map(|(_, text)| text) {
            println!("  ! {}", problem.as_str().unwrap_or("?"));
        }
    }
    println!("\nprojects");
    for (name, project) in report["projects"].as_object().into_iter().flatten() {
        let attempt = &project["attempt"];
        let result = match attempt["outcome"].as_str() {
            Some(outcome) => format!(
                "{outcome} at {} ({})",
                text(&attempt["commit"]),
                ago(attempt["at"].as_u64().unwrap_or(observed), observed)
            ),
            None => "never rolled out".into(),
        };
        let mut notes = vec![];
        if project["listed"] == false {
            notes.push("no longer listed".to_owned());
        }
        if project["pending"] == true {
            notes.push("rollout due".to_owned());
        }
        if attempt["outcome"].as_str().is_some_and(|o| o != "ok") {
            notes.push(format!("last good {}", text(&attempt["succeeded"])));
        }
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!("  [{}]", notes.join(", "))
        };
        println!("  {name:<16} {result}{notes}");
        for container in project["containers"].as_array().into_iter().flatten() {
            println!(
                "    {:<20} {}",
                container["service"].as_str().unwrap_or("?"),
                container["status"].as_str().unwrap_or("?")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ages_are_short() {
        assert_eq!(super::ago(100, 130), "30s ago");
        assert_eq!(super::ago(0, 3 * 60 + 5), "3m ago");
        assert_eq!(super::ago(0, 5 * 3600), "5h ago");
        assert_eq!(super::ago(0, 3 * 86_400), "3d ago");
        assert_eq!(super::ago(10, 5), "0s ago");
    }
}
