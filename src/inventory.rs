//! Read `srvctl.yml` from a commit and check what it lists.
use crate::{Result, git::Repo};
use serde::Deserialize;
use serde_yaml_ng::Value;
use std::{collections::BTreeMap, path::Path};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub projects: BTreeMap<String, Project>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub directory: String,
    pub health: Option<String>,
}

fn safe_relative(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | ".." | ".git")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    })
}

/// The project name Compose derives from a directory.
pub fn compose_name(directory: &str) -> String {
    let base = directory.rsplit('/').next().unwrap_or(directory);
    base.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
        .collect::<String>()
        .trim_start_matches(['-', '_'])
        .to_owned()
}

pub fn pinned(image: &str) -> bool {
    image.rsplit_once("@sha256:").is_some_and(|(repo, hash)| {
        !repo.is_empty()
            && !repo.contains('$')
            && hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    })
}

fn health_ok(url: &str) -> bool {
    url.strip_prefix("https://").is_some_and(|rest| {
        !rest.is_empty()
            && !rest.starts_with('/')
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"./-_:".contains(&b))
    })
}

pub fn load(repo: &Repo, commit: &str) -> Result<Inventory> {
    let raw = repo
        .read(commit, "srvctl.yml")
        .ok_or("srvctl.yml is not committed")?;
    let inventory: Inventory =
        serde_yaml_ng::from_str(&raw).map_err(|e| format!("srvctl.yml: {e}"))?;
    let mut seen: Vec<&Path> = vec![];
    for (name, project) in &inventory.projects {
        let valid_name = !name.is_empty()
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b));
        if !valid_name {
            return Err(format!(
                "srvctl.yml: {name:?} is not a Compose project name"
            ));
        }
        if !safe_relative(&project.directory) {
            return Err(format!("srvctl.yml: {name}: unsupported directory"));
        }
        if project.health.as_deref().is_some_and(|url| !health_ok(url)) {
            return Err(format!("srvctl.yml: {name}: health must be an HTTPS URL"));
        }
        let directory = Path::new(&project.directory);
        if seen
            .iter()
            .any(|other| directory.starts_with(other) || other.starts_with(directory))
        {
            return Err(format!(
                "srvctl.yml: {name}: directory overlaps another project"
            ));
        }
        seen.push(directory);
    }
    Ok(inventory)
}

fn project(repo: &Repo, commit: &str, name: &str, project: &Project) -> Result<()> {
    let path = format!("{}/compose.yml", project.directory);
    let raw = repo
        .read(commit, &path)
        .ok_or_else(|| format!("{path} is not committed"))?;
    let mut doc: Value = serde_yaml_ng::from_str(&raw).map_err(|e| format!("{path}: {e}"))?;
    doc.apply_merge().map_err(|e| format!("{path}: {e}"))?;
    let expected = match doc.get("name") {
        Some(value) => value
            .as_str()
            .ok_or_else(|| format!("{path}: name must be a string"))?
            .to_owned(),
        None => compose_name(&project.directory),
    };
    if expected != name {
        return Err(format!(
            "the key must be the Compose project name, which is {expected:?}"
        ));
    }
    let services = doc
        .get("services")
        .and_then(Value::as_mapping)
        .filter(|services| !services.is_empty())
        .ok_or_else(|| format!("{path}: no services"))?;
    for (key, service) in services {
        let service_name = key.as_str().unwrap_or("?");
        if service.get("build").is_some() {
            return Err(format!("{service_name}: build is not supported"));
        }
        if !service
            .get("image")
            .and_then(Value::as_str)
            .is_some_and(pinned)
        {
            return Err(format!("{service_name}: pin the image by digest"));
        }
    }
    Ok(())
}

/// Everything wrong with a commit, as far as Git alone can tell.
pub fn check(repo: &Repo, commit: &str) -> Vec<String> {
    let inventory = match load(repo, commit) {
        Ok(inventory) => inventory,
        Err(error) => return vec![error],
    };
    inventory
        .projects
        .iter()
        .filter_map(|(name, entry)| {
            project(repo, commit, name, entry)
                .err()
                .map(|error| format!("{name}: {error}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_follow_compose() {
        // Checked against `docker compose config` 5.8.
        assert_eq!(compose_name("Services/Games/Minecraft263"), "minecraft263");
        assert_eq!(compose_name("My.App_x-1"), "myapp_x-1");
        assert_eq!(compose_name("a/_Lead.Dir"), "leaddir");
    }
    #[test]
    fn pins_need_a_full_digest() {
        let digest = "a".repeat(64);
        assert!(pinned(&format!("nginx@sha256:{digest}")));
        assert!(pinned(&format!("ghcr.io/x/y:1.2@sha256:{digest}")));
        assert!(!pinned("nginx:1.29"));
        assert!(!pinned(&format!("nginx@sha256:{}", &digest[1..])));
        assert!(!pinned(&format!("${{IMAGE}}@sha256:{digest}")));
        assert!(!pinned(&format!("@sha256:{digest}")));
    }
    #[test]
    fn health_is_a_plain_https_url() {
        assert!(health_ok("https://www.example.org/api/health"));
        assert!(!health_ok("http://www.example.org/"));
        assert!(!health_ok("https:///x"));
        assert!(!health_ok("https://example.org/?token=1"));
    }
}
