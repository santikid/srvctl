//! Everything the runner asks of Docker and Compose.
use crate::{
    Result,
    exec::{Cmd, cmd},
    inventory::pinned,
};
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// One project in its directory. The project name and the file are always
/// passed explicitly, so neither an override file nor `.env` can change them.
pub struct Compose<'a> {
    pub name: &'a str,
    pub dir: &'a Path,
}

/// What the runner needs to know about a rendered project.
pub struct Model {
    pub services: Vec<String>,
    /// Absolute sources of every bind mount.
    pub binds: Vec<PathBuf>,
    /// Files behind Compose configs and secrets, which are mounted like binds.
    pub files: Vec<PathBuf>,
    /// Services without a digest, or with a build.
    pub unpinned: Vec<String>,
}

// The local daemon, whatever context the user has selected for themselves.
fn docker(program: &str, what: &str) -> Cmd {
    cmd(program, what).env("DOCKER_CONTEXT", "default")
}

impl Compose<'_> {
    // `.env` may set COMPOSE_REMOVE_ORPHANS, and then a plain `up` deletes the
    // containers of removed services. The environment wins over `.env`.
    fn compose(&self, what: &str) -> Cmd {
        docker("docker-compose", what)
            .dir(self.dir)
            .env("COMPOSE_REMOVE_ORPHANS", "false")
            .args(["-p", self.name, "-f", "compose.yml"])
    }

    /// The rendered project holds every value from `.env`. It is parsed here
    /// and never printed or stored.
    pub fn render(&self) -> Result<Model> {
        let json = self
            .compose("rendering the project")
            .args(["config", "--format", "json"])
            .output()?;
        model(&json)
    }

    pub fn pull(&self) -> Result<()> {
        self.compose("pulling images")
            .args(["pull", "--policy", "missing"])
            .limit(900)
            .run()
    }

    /// Without a terminal Compose answers its own questions with "no", which
    /// is what keeps a volume whose definition changed.
    pub fn up(&self, recreate: bool, wait: u64) -> Result<()> {
        let mut up = self
            .compose("docker compose up")
            .args(["up", "--detach", "--wait", "--wait-timeout"])
            .arg(wait.to_string())
            .args(["--no-build", "--pull", "never"]);
        if recreate {
            up = up.arg("--force-recreate");
        }
        up.limit(wait + 120).run()
    }
}

fn model(json: &str) -> Result<Model> {
    let doc: Value = serde_json::from_str(json).map_err(|_| "Compose rendered invalid JSON")?;
    let services = doc["services"]
        .as_object()
        .filter(|services| !services.is_empty())
        .ok_or("the project has no services")?;
    let mut model = Model {
        services: services.keys().cloned().collect(),
        binds: vec![],
        files: vec![],
        unpinned: vec![],
    };
    for (name, service) in services {
        if !service["build"].is_null() || !service["image"].as_str().is_some_and(pinned) {
            model.unpinned.push(name.clone());
        }
        for mount in service["volumes"].as_array().into_iter().flatten() {
            if mount["type"] == "bind"
                && let Some(source) = mount["source"].as_str()
            {
                model.binds.push(PathBuf::from(source));
            }
        }
    }
    for kind in ["configs", "secrets"] {
        for entry in doc[kind].as_object().into_iter().flatten() {
            if let Some(file) = entry.1["file"].as_str() {
                model.files.push(PathBuf::from(file));
            }
        }
    }
    Ok(model)
}

#[derive(Serialize)]
pub struct Container {
    #[serde(skip)]
    pub id: String,
    #[serde(skip)]
    name: String,
    #[serde(skip)]
    pub project: String,
    pub service: String,
    #[serde(skip)]
    pub working_dir: String,
    /// Started by `docker compose run`, not part of the project's services.
    #[serde(skip)]
    pub one_off: bool,
    /// Created by Compose to take the place of another container.
    #[serde(skip)]
    replacement: bool,
    pub state: String,
    pub status: String,
}

/// Every container that Compose created on this host.
pub fn containers() -> Result<Vec<Container>> {
    let label = |name: &str| format!("{{{{.Label \"com.docker.compose.{name}\"}}}}");
    let format = [
        "{{.ID}}".into(),
        "{{.Names}}".into(),
        label("project"),
        label("service"),
        label("project.working_dir"),
        label("oneoff"),
        label("replace"),
        "{{.State}}".into(),
        "{{.Status}}".into(),
    ]
    .join("\t");
    let rows = docker("docker", "listing containers")
        .args(["ps", "--all", "--no-trunc", "--filter"])
        .args(["label=com.docker.compose.project", "--format", &format])
        .output()?;
    rows.lines()
        .map(|row| {
            let fields: Vec<&str> = row.split('\t').collect();
            let [
                id,
                name,
                project,
                service,
                working_dir,
                one_off,
                replace,
                state,
                status,
            ] = fields[..]
            else {
                return Err("docker ps printed an unexpected row".to_owned());
            };
            Ok(Container {
                id: id.into(),
                name: name.into(),
                project: project.into(),
                service: service.into(),
                working_dir: working_dir.into(),
                one_off: one_off == "True",
                replacement: !replace.is_empty(),
                state: state.into(),
                status: status.into(),
            })
        })
        .collect()
}

/// Replacements that a killed Compose left behind in a project.
///
/// To recreate a container, Compose creates its replacement under a temporary
/// name, the first twelve characters of the old container's ID and an
/// underscore before the real name. Then it removes the old one, renames the
/// replacement and starts it. Killed before the removal, it leaves both, and
/// every later `up` of the project fails over the name.
///
/// Only that exact state counts: never started, still under the temporary
/// name, and the container it was to replace still there. A replacement that
/// already carries the real name holds the volumes of the container it
/// replaced, and Compose starts it by itself.
pub fn abandoned<'a>(all: &'a [Container], project: &str) -> Vec<&'a str> {
    let mine = || all.iter().filter(|c| c.project == project);
    mine()
        .filter(|c| c.replacement && c.state == "created")
        .filter(|c| {
            c.name.split_once('_').is_some_and(|(prefix, _)| {
                prefix.len() == 12
                    && prefix.bytes().all(|b| b.is_ascii_hexdigit())
                    && mine().any(|old| old.id != c.id && old.id.starts_with(prefix))
            })
        })
        .map(|c| c.id.as_str())
        .collect()
}

/// Remove containers that are not running. Docker refuses a running one.
pub fn remove(ids: &[&str]) -> Result<()> {
    docker("docker", "removing containers")
        .arg("rm")
        .args(ids)
        .run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_services_mounts_and_pins() {
        let digest = "b".repeat(64);
        let json = format!(
            r#"{{"name":"web","services":{{
              "app":{{"image":"nginx@sha256:{digest}","volumes":[
                {{"type":"bind","source":"/srv/web/nginx.conf","target":"/etc/nginx/nginx.conf"}},
                {{"type":"volume","source":"data","target":"/data"}}]}},
              "tagged":{{"image":"nginx:1"}},
              "built":{{"image":"nginx@sha256:{digest}","build":{{"context":"/srv/web"}}}}}},
              "configs":{{"site":{{"file":"/srv/web/site.conf"}},"inline":{{"content":"x"}}}},
              "secrets":{{"key":{{"file":"/srv/web/key"}},"env":{{"environment":"KEY"}}}}}}"#
        );
        let model = model(&json).unwrap();
        assert_eq!(model.services, ["app", "built", "tagged"]);
        assert_eq!(model.binds, [PathBuf::from("/srv/web/nginx.conf")]);
        assert_eq!(
            model.files,
            [
                PathBuf::from("/srv/web/site.conf"),
                PathBuf::from("/srv/web/key")
            ]
        );
        assert_eq!(model.unpinned, ["built", "tagged"]);
        assert!(super::model(r#"{"services":{}}"#).is_err());
    }

    #[test]
    fn only_a_replacement_whose_original_exists_is_abandoned() {
        let old = "a1b2c3d4e5f6".to_owned() + &"0".repeat(52);
        let container = |id: &str, name: &str, project: &str, replacement, state: &str| Container {
            id: id.into(),
            name: name.into(),
            project: project.into(),
            service: "app".into(),
            working_dir: "/srv/web".into(),
            one_off: false,
            replacement,
            state: state.into(),
            status: String::new(),
        };
        let all = [
            container(&old, "web-app-1", "web", false, "running"),
            // Killed before the old container was removed.
            container("new", "a1b2c3d4e5f6_web-app-1", "web", true, "created"),
            // Renamed already: it holds the old container's volumes.
            container("renamed", "web-app-1", "web", true, "created"),
            // Its original is gone.
            container("orphan", "ffffffffffff_web-app-1", "web", true, "created"),
            // Started, or not a replacement.
            container("live", "a1b2c3d4e5f6_web-db-1", "web", true, "running"),
            container("fresh", "a1b2c3d4e5f6_web-x-1", "web", false, "created"),
            // Another project.
            container(
                "other",
                "a1b2c3d4e5f6_other-app-1",
                "other",
                true,
                "created",
            ),
        ];
        assert_eq!(abandoned(&all, "web"), ["new"]);
        assert!(abandoned(&all, "none").is_empty());
    }
}
