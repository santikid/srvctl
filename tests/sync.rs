//! The runner's decisions, end to end. Git and Compose rendering are real.
//! The Docker daemon, the forge and the health endpoint are stubs that write
//! down what they were asked to do.
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

const CONTEXT: &str = "srv-validate / validate (push)";
const HEALTH: &str = "health https://web.test/";

fn find(program: &str) -> PathBuf {
    env::split_paths(&env::var_os("PATH").unwrap())
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("the tests need {program} on PATH"))
}

fn digest(n: u8) -> String {
    n.to_string().repeat(64)
}

fn compose(image: u8) -> String {
    format!(
        "services:\n  app:\n    image: nginx@sha256:{}\n    volumes:\n      - ./site.conf:/etc/nginx/conf.d/site.conf:ro\n      - ./data:/data\n",
        digest(image)
    )
}

struct Lab(PathBuf);

struct Run {
    ok: bool,
    out: String,
    /// What the stubs were asked to do during this run.
    did: Vec<String>,
}

impl Lab {
    /// A forge repository with one listed project, and a host that has cloned it.
    fn new(name: &str) -> Lab {
        let dir = env::temp_dir().join(format!("srvctl-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        let lab = Lab(dir.canonicalize().unwrap());
        let bash = find("bash");
        let stub = |name: &str, body: &str| {
            let path = lab.0.join("bin").join(name);
            fs::write(&path, format!("#!{}\nset -eu\n{body}", bash.display())).unwrap();
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            fs::set_permissions(path, mode).unwrap();
        };
        stub(
            "transport",
            r#"[[ ! -e $LAB/forge-down ]] || exit 255
exec git upload-pack "$LAB/upstream"
"#,
        );
        stub(
            "git",
            r#"if [[ -e $LAB/fail-diff && " $* " == *" diff "* ]]; then exit 128; fi
exec "$REAL_GIT" "$@"
"#,
        );
        stub(
            "docker",
            r#"[[ ! -e $LAB/docker-down ]] || exit 1
case $1 in
  ps) cat "$LAB/containers" 2>/dev/null || true ;;
  rm) echo "$*" >>"$LAB/log" ;;
  *) echo "unexpected: docker $*" >&2; exit 2 ;;
esac
"#,
        );
        stub(
            "docker-compose",
            r#"[[ $1 == -p && $3 == -f && $4 == compose.yml ]] || { echo "unexpected: $*" >&2; exit 2; }
name=$2
case $5 in
  config) exec "$REAL_COMPOSE" "$@" ;;
  pull)
    echo "pull $name" >>"$LAB/log"
    # Something that happens on the host while the images are pulled.
    if [[ -e $LAB/during-pull ]]; then bash "$LAB/during-pull"; fi
    [[ ! -e $LAB/fail-pull ]] ;;
  up)
    [[ " $* " == *" up --detach --wait --wait-timeout 1 --no-build --pull never"* ]] || { echo "unexpected: $*" >&2; exit 2; }
    recreate=
    if [[ " $* " == *" --force-recreate "* ]]; then recreate=" --force-recreate"; fi
    echo "up $name$recreate" >>"$LAB/log"
    # The attempt has to be on disk before Compose is started.
    grep -q '"outcome": "running"' "$LAB/host/.git/srvctl/state.json"
    [[ ! -e $LAB/fail-up ]] ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
        );
        stub(
            "curl",
            r#"url=${!#}
case $url in
  https://forge.test/api/v1/repos/team/services/commits/*/status)
    IFS= read -r header
    [[ $header == "Authorization: token sesame" && ! -e $LAB/api-down ]] || exit 22
    commit=${url%/status}
    commit=${commit##*/}
    if [[ -e $LAB/ci/$commit ]]; then
      printf '{"statuses":[{"id":1,"context":"other","status":"success"},{"id":2,"context":"%s","status":"%s"}]}' "$CONTEXT" "$(cat "$LAB/ci/$commit")"
    else
      echo '{"statuses":[{"id":1,"context":"other","status":"success"}]}'
    fi ;;
  https://*)
    echo "health $url" >>"$LAB/log"
    cat "$LAB/health" 2>/dev/null || printf 200 ;;
  *) exit 2 ;;
esac
"#,
        );
        for dir in ["keys", "ci", "upstream"] {
            fs::create_dir(lab.path(dir)).unwrap();
        }
        lab.write("keys/url", "ssh://git@forge.test:222/team/services.git\n");
        lab.write("keys/token", "sesame\n");
        lab.git("upstream", &["init", "-q", "-b", "main"]);
        lab.write(
            "upstream/srvctl.yml",
            "projects:\n  web:\n    directory: web\n    health: https://web.test/\n",
        );
        lab.write("upstream/web/compose.yml", &compose(1));
        lab.write("upstream/web/site.conf", "server {}\n");
        lab.commit();
        lab.git(".", &["clone", "-q", "upstream", "host"]);
        fs::create_dir(lab.path("host/web/data")).unwrap();
        lab
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn write(&self, rel: &str, data: &str) {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn flag(&self, name: &str, on: bool) {
        if on {
            self.write(name, "");
        } else {
            fs::remove_file(self.path(name)).unwrap();
        }
    }

    fn git(&self, repo: &str, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(self.path(repo))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args([
                "-c",
                "commit.gpgSign=false",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Commit everything in the forge repository and report it as validated.
    fn commit(&self) -> String {
        let commit = self.commit_unvalidated();
        self.validation(&commit, "success");
        commit
    }

    fn commit_unvalidated(&self) -> String {
        self.git("upstream", &["add", "-A"]);
        self.git("upstream", &["commit", "-q", "-m", "change"]);
        self.git("upstream", &["rev-parse", "HEAD"])
    }

    fn validation(&self, commit: &str, status: &str) {
        self.write(&format!("ci/{commit}"), status);
    }

    fn head(&self) -> String {
        self.git("host", &["rev-parse", "HEAD"])
    }

    fn srvctl(&self, args: &[&str]) -> Run {
        let mut path = vec![self.path("bin")];
        path.extend(env::split_paths(&env::var_os("PATH").unwrap()));
        let out = Command::new(env!("CARGO_BIN_EXE_srvctl"))
            .args(args)
            .env("PATH", env::join_paths(path).unwrap())
            .env("LAB", &self.0)
            .env("HOME", &self.0)
            .env("REAL_COMPOSE", find("docker-compose"))
            .env("REAL_GIT", find("git"))
            .env("CONTEXT", CONTEXT)
            .env("SRVCTL_DIRECTORY", self.path("host"))
            .env("SRVCTL_FORGE", "forgejo")
            .env("SRVCTL_CONTEXT", CONTEXT)
            .env("SRVCTL_WAIT_SECONDS", "1")
            .env("SRVCTL_HEALTH_SECONDS", "0")
            .env("CREDENTIALS_DIRECTORY", self.path("keys"))
            .env("GIT_SSH", self.path("bin/transport"))
            .env("GIT_SSH_VARIANT", "ssh")
            .output()
            .unwrap();
        let log = self.path("log");
        let did = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(log);
        Run {
            ok: out.status.success(),
            out: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
            did: did.lines().map(str::to_owned).collect(),
        }
    }

    fn sync(&self) -> Run {
        self.srvctl(&["sync"])
    }

    /// A poll that reports nothing new.
    fn quiet_sync(&self) -> Vec<String> {
        let run = self.sync();
        assert!(run.ok, "{}", run.out);
        assert!(!run.out.contains("new problem"), "{}", run.out);
        run.did
    }

    /// A poll that repeats a known problem containing `text` and does not
    /// fail the unit again.
    fn repeating_sync(&self, text: &str) -> Vec<String> {
        let run = self.sync();
        assert!(run.ok, "{}", run.out);
        let line = run.out.lines().find(|line| line.contains(text));
        assert!(
            line.is_some_and(|line| line.starts_with("problem: ")),
            "{}",
            run.out
        );
        run.did
    }

    /// A poll that fails the unit with a problem containing `text`.
    fn failing_sync(&self, text: &str) -> Vec<String> {
        let run = self.sync();
        assert!(!run.ok, "expected a new problem: {}", run.out);
        let line = run.out.lines().find(|line| line.contains(text));
        assert!(
            line.is_some_and(|line| line.starts_with("new problem: ")),
            "{}",
            run.out
        );
        run.did
    }

    fn state(&self) -> Value {
        let raw = fs::read(self.path("host/.git/srvctl/state.json")).unwrap();
        serde_json::from_slice(&raw).unwrap()
    }

    fn outcome(&self) -> String {
        self.state()["projects"]["web"]["outcome"]
            .as_str()
            .unwrap_or("none")
            .to_owned()
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

const ROLLOUT: [&str; 3] = ["pull web", "up web", HEALTH];
const RECREATE: [&str; 3] = ["pull web", "up web --force-recreate", HEALTH];

#[test]
fn rolls_out_once_and_then_only_what_changed() {
    let lab = Lab::new("changes");
    assert_eq!(lab.quiet_sync(), ROLLOUT);
    assert_eq!(lab.outcome(), "ok");
    assert_eq!(lab.state()["validated"], lab.head().as_str());
    assert!(lab.quiet_sync().is_empty());

    // A new image changes the definition. Compose finds that by itself.
    lab.write("upstream/web/compose.yml", &compose(2));
    let image = lab.commit();
    assert_eq!(lab.quiet_sync(), ROLLOUT);
    assert_eq!(lab.head(), image);
    assert_eq!(lab.state()["projects"]["web"]["succeeded"], image.as_str());

    // New contents in a mounted file are invisible to Compose.
    lab.write("upstream/web/site.conf", "server { listen 80; }\n");
    lab.commit();
    assert_eq!(lab.quiet_sync(), RECREATE);
    assert_eq!(
        fs::read_to_string(lab.path("host/web/site.conf")).unwrap(),
        "server { listen 80; }\n"
    );

    // A tracked file that no container mounts restarts nothing.
    lab.write("upstream/web/README.md", "notes\n");
    lab.commit();
    assert_eq!(lab.quiet_sync(), ROLLOUT);

    // A change outside the project reaches the checkout and no container.
    lab.write("upstream/other/compose.yml", &compose(3));
    let other = lab.commit();
    assert!(lab.quiet_sync().is_empty());
    assert_eq!(lab.head(), other);
    assert!(lab.path("host/other/compose.yml").exists());
}

#[test]
fn waits_for_the_named_status() {
    let lab = Lab::new("validation");
    lab.quiet_sync();
    let before = lab.head();

    lab.write("upstream/web/compose.yml", &compose(2));
    let commit = lab.commit_unvalidated();
    let run = lab.sync();
    assert!(
        run.ok && run.out.contains("waiting for validation"),
        "{}",
        run.out
    );
    assert!(run.did.is_empty());
    assert_eq!(lab.head(), before);

    lab.validation(&commit, "pending");
    assert!(lab.quiet_sync().is_empty());
    assert_eq!(lab.head(), before);

    // Stalled validation is reported once.
    let state = lab.path("host/.git/srvctl/state.json");
    let mut doc = lab.state();
    assert_eq!(doc["waiting"]["commit"], commit.as_str());
    doc["waiting"]["since"] = 1.into();
    fs::write(&state, doc.to_string()).unwrap();
    assert!(
        lab.failing_sync("has not finished after 30 minutes")
            .is_empty()
    );
    assert!(lab.quiet_sync().is_empty());

    lab.validation(&commit, "failure");
    assert!(lab.failing_sync("validation failed").is_empty());
    assert!(lab.quiet_sync().is_empty());
    assert_eq!(lab.head(), before);

    // A rerun that passes lets the same commit through.
    lab.validation(&commit, "success");
    assert_eq!(lab.quiet_sync(), ROLLOUT);
    assert_eq!(lab.head(), commit);
    assert!(lab.state()["waiting"].is_null());
    assert!(lab.state()["problems"].as_object().unwrap().is_empty());
}

#[test]
fn a_failed_up_waits_for_git_and_a_revert_recreates() {
    let lab = Lab::new("failed-up");
    lab.quiet_sync();
    let good = lab.head();

    lab.write("upstream/web/compose.yml", &compose(2));
    let bad = lab.commit();
    lab.flag("fail-up", true);
    assert_eq!(
        lab.failing_sync("docker compose up failed"),
        ["pull web", "up web"]
    );
    assert_eq!(lab.outcome(), "failed-up");
    assert_eq!(lab.state()["projects"]["web"]["commit"], bad.as_str());
    assert_eq!(lab.state()["projects"]["web"]["succeeded"], good.as_str());
    // Reported at every poll, alerted once, and not tried again.
    let again = lab.sync();
    assert!(again.ok && again.did.is_empty(), "{}", again.out);
    assert!(again.out.contains("problem: web: docker compose up failed"));

    // The revert has the same tree as the last success. The containers are
    // whatever the failed attempt left, so all of them are recreated.
    lab.flag("fail-up", false);
    lab.git("upstream", &["revert", "--no-edit", "HEAD"]);
    let revert = lab.git("upstream", &["rev-parse", "HEAD"]);
    lab.validation(&revert, "success");
    assert_eq!(lab.quiet_sync(), RECREATE);
    assert_eq!(lab.outcome(), "ok");
    assert!(lab.state()["problems"].as_object().unwrap().is_empty());
}

#[test]
fn a_failed_health_check_and_its_revert() {
    let lab = Lab::new("failed-health");
    lab.quiet_sync();

    lab.write("upstream/web/site.conf", "server { broken }\n");
    lab.commit();
    lab.write("health", "503");
    assert_eq!(lab.failing_sync("the health check failed"), RECREATE);
    assert_eq!(lab.outcome(), "failed-health");
    assert!(lab.quiet_sync().is_empty());

    // Asking again only repeats the check: `up` went through.
    let retry = lab.srvctl(&["retry", "web"]);
    assert!(!retry.ok && retry.did == [HEALTH], "{}", retry.out);
    lab.write("health", "200");
    let retry = lab.srvctl(&["retry", "web"]);
    assert!(retry.ok && retry.did == [HEALTH], "{}", retry.out);
    assert_eq!(lab.outcome(), "ok");

    // Fail again, then revert: the running container still has the broken
    // file, although the tree equals the last success.
    lab.write("upstream/web/site.conf", "server { broken again }\n");
    lab.commit();
    lab.write("health", "503");
    lab.failing_sync("the health check failed");
    lab.write("health", "200");
    lab.git("upstream", &["revert", "--no-edit", "HEAD"]);
    let revert = lab.git("upstream", &["rev-parse", "HEAD"]);
    lab.validation(&revert, "success");
    assert_eq!(lab.quiet_sync(), RECREATE);
    assert_eq!(lab.outcome(), "ok");
}

#[test]
fn retry_recreates_after_a_failed_or_interrupted_up() {
    let lab = Lab::new("retry");
    lab.quiet_sync();
    lab.write("upstream/web/compose.yml", &compose(2));
    lab.commit();
    lab.flag("fail-up", true);
    lab.failing_sync("docker compose up failed");
    let retry = lab.srvctl(&["retry", "web"]);
    assert!(!retry.ok, "{}", retry.out);
    assert_eq!(retry.did, ["pull web", "up web --force-recreate"]);
    lab.flag("fail-up", false);
    let retry = lab.srvctl(&["retry", "web"]);
    assert!(retry.ok, "{}", retry.out);
    assert_eq!(retry.did, RECREATE);
    assert_eq!(lab.outcome(), "ok");
    assert!(lab.state()["problems"].as_object().unwrap().is_empty());
    // On a healthy project it is a plain `up`, as after a change to `.env`.
    assert_eq!(lab.srvctl(&["retry", "web"]).did, ROLLOUT);
    assert!(!lab.srvctl(&["retry", "missing"]).ok);

    // A runner that died during `up` leaves an attempt without a result.
    let mut doc = lab.state();
    doc["projects"]["web"]["outcome"] = "running".into();
    fs::write(lab.path("host/.git/srvctl/state.json"), doc.to_string()).unwrap();
    assert!(lab.failing_sync("the rollout was interrupted").is_empty());
    assert_eq!(lab.outcome(), "interrupted");
    assert!(lab.quiet_sync().is_empty());
    assert_eq!(lab.srvctl(&["retry", "web"]).did, RECREATE);
}

#[test]
fn what_stops_before_compose_is_tried_again() {
    let lab = Lab::new("blocked");
    lab.quiet_sync();
    lab.write("upstream/web/compose.yml", &compose(2));
    let commit = lab.commit();

    lab.flag("fail-pull", true);
    assert_eq!(lab.failing_sync("pulling images failed"), ["pull web"]);
    // The checkout moved, the recorded attempt did not.
    assert_eq!(lab.head(), commit);
    assert_ne!(lab.state()["projects"]["web"]["commit"], commit.as_str());
    assert_eq!(lab.quiet_sync(), ["pull web"]);
    lab.flag("fail-pull", false);

    // Docker would create the missing directory, empty and owned by root.
    fs::remove_dir(lab.path("host/web/data")).unwrap();
    assert!(lab.failing_sync("web/data does not exist").is_empty());
    fs::create_dir(lab.path("host/web/data")).unwrap();

    // Another project on the host already uses the name.
    lab.write(
        "containers",
        "c1\tweb-app-1\tweb\tapp\t/elsewhere/web\tFalse\t\trunning\tUp 2 hours\n",
    );
    assert!(lab.failing_sync("created from /elsewhere/web").is_empty());
    fs::remove_file(lab.path("containers")).unwrap();

    lab.flag("docker-down", true);
    assert!(lab.failing_sync("listing containers failed").is_empty());
    lab.flag("docker-down", false);

    assert_eq!(lab.quiet_sync(), ROLLOUT);
    assert!(lab.state()["problems"].as_object().unwrap().is_empty());
}

#[test]
fn a_checkout_that_was_touched_blocks_everything() {
    let lab = Lab::new("checkout");
    lab.quiet_sync();
    let before = lab.head();
    lab.write("upstream/web/compose.yml", &compose(2));
    lab.commit();

    // An edit to a file the new commit does not touch would not stop Git.
    lab.write("host/web/site.conf", "edited on the host\n");
    assert!(
        lab.failing_sync("local changes to tracked files: web/site.conf")
            .is_empty()
    );
    assert!(lab.quiet_sync().is_empty());
    assert_eq!(lab.head(), before);
    let retry = lab.srvctl(&["retry", "web"]);
    assert!(!retry.ok && retry.did.is_empty(), "{}", retry.out);
    lab.git("host", &["restore", "."]);

    lab.git("host", &["switch", "-q", "-c", "experiment"]);
    assert!(lab.failing_sync("not on main").is_empty());
    lab.git("host", &["switch", "-q", "main"]);

    lab.git("host", &["commit", "-q", "--allow-empty", "-m", "local"]);
    assert!(lab.failing_sync("holds commits that main lacks").is_empty());
    assert!(lab.quiet_sync().is_empty());
    lab.git("host", &["reset", "-q", "--hard", "HEAD^"]);

    assert_eq!(lab.quiet_sync(), ROLLOUT);
}

#[test]
fn a_fast_forward_never_overwrites_a_host_file() {
    let lab = Lab::new("overwrite");
    // The service repositories ignore everything that is not allowlisted, so
    // a file that exists only on the host is an ignored file.
    let allow = "*\n!/.gitignore\n!/srvctl.yml\n!/web/\n!/web/compose.yml\n!/web/site.conf\n";
    lab.write("upstream/.gitignore", allow);
    lab.commit();
    lab.quiet_sync();
    let before = lab.head();

    lab.write("host/web/extra.conf", "only on the host\n");
    lab.write("upstream/.gitignore", &format!("{allow}!/web/extra.conf\n"));
    lab.write("upstream/web/extra.conf", "from git\n");
    let commit = lab.commit();
    assert!(lab.failing_sync("cannot fast-forward").is_empty());
    assert_eq!(lab.head(), before);
    assert_eq!(
        fs::read_to_string(lab.path("host/web/extra.conf")).unwrap(),
        "only on the host\n"
    );
    assert!(lab.quiet_sync().is_empty());

    fs::remove_file(lab.path("host/web/extra.conf")).unwrap();
    assert_eq!(lab.quiet_sync(), ROLLOUT);
    assert_eq!(lab.head(), commit);
}

#[test]
fn a_path_git_cannot_write_stops_the_fast_forward_before_it_starts() {
    let lab = Lab::new("unwritable");
    lab.quiet_sync();
    let before = lab.head();
    let dir = lab.path("host/web");
    let mode = |mode| fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(mode));
    mode(0o555).unwrap();
    if fs::write(dir.join("probe"), "").is_ok() {
        // Root writes anywhere, so there is nothing to test.
        mode(0o755).unwrap();
        return;
    }
    lab.write("upstream/web/compose.yml", &compose(2));
    lab.write("upstream/other.txt", "also changed\n");
    lab.commit();
    assert!(lab.failing_sync("cannot write to").is_empty());
    assert_eq!(lab.head(), before);
    assert!(!lab.path("host/other.txt").exists());
    mode(0o755).unwrap();
    assert_eq!(lab.quiet_sync(), ROLLOUT);
}

#[test]
fn a_pull_by_hand_is_rolled_out_once_it_is_validated() {
    let lab = Lab::new("manual-pull");
    lab.quiet_sync();
    lab.write("upstream/web/compose.yml", &compose(2));
    let commit = lab.commit_unvalidated();
    lab.git("host", &["pull", "-q", "--ff-only"]);
    assert_eq!(lab.head(), commit);

    let run = lab.sync();
    assert!(run.ok && run.did.is_empty(), "{}", run.out);
    assert!(run.out.contains("has not passed validation"), "{}", run.out);
    let retry = lab.srvctl(&["retry", "web"]);
    assert!(!retry.ok && retry.did.is_empty(), "{}", retry.out);

    lab.validation(&commit, "success");
    assert_eq!(lab.quiet_sync(), ROLLOUT);
}

#[test]
fn the_inventory_entry_is_part_of_what_changed() {
    let lab = Lab::new("inventory");
    lab.quiet_sync();
    lab.write(
        "upstream/srvctl.yml",
        "projects:\n  web:\n    directory: web\n    health: https://web.test/ready\n",
    );
    lab.commit();
    assert_eq!(
        lab.quiet_sync(),
        ["pull web", "up web", "health https://web.test/ready"]
    );

    // An unlisted project is forgotten and its containers are left alone.
    lab.write("upstream/srvctl.yml", "projects: {}\n");
    lab.commit();
    assert!(lab.quiet_sync().is_empty());
    assert!(lab.state()["projects"].as_object().unwrap().is_empty());
}

#[test]
fn only_a_deployable_commit_reaches_the_checkout() {
    let lab = Lab::new("check");
    lab.quiet_sync();
    let before = lab.head();
    lab.write(
        "upstream/web/compose.yml",
        "services:\n  app:\n    image: nginx:latest\n",
    );
    lab.commit();
    assert!(lab.failing_sync("app: pin the image by digest").is_empty());
    assert_eq!(lab.head(), before);
    assert!(lab.quiet_sync().is_empty());

    // The rendered project is what runs, so it is checked as well.
    lab.write(
        "upstream/web/compose.yml",
        &format!("include:\n  - extra.yml\n{}", compose(1)),
    );
    lab.write(
        "upstream/web/extra.yml",
        "services:\n  extra:\n    image: nginx:latest\n",
    );
    lab.commit();
    assert!(lab.failing_sync("without a pinned image: extra").is_empty());
    assert!(lab.quiet_sync().is_empty());
    assert_eq!(lab.outcome(), "ok");
}

#[test]
fn leftover_containers_are_reported_and_kept() {
    let lab = Lab::new("leftover");
    lab.quiet_sync();
    let dir = lab.path("host/web");
    let row = |service: &str, one_off: &str| {
        format!(
            "c1\tweb-{service}-1\tweb\t{service}\t{}\t{one_off}\t\trunning\tUp 2 hours\n",
            dir.display()
        )
    };
    lab.write(
        "containers",
        &[
            row("app", "False"),
            row("old", "False"),
            row("task", "True"),
        ]
        .concat(),
    );
    // The stubs fail on anything but `ps`, `pull` and `up`, so nothing was removed.
    assert!(
        lab.failing_sync("not in compose.yml still exist: old")
            .is_empty()
    );
    assert!(lab.quiet_sync().is_empty());
    lab.write("containers", &row("app", "False"));
    assert!(lab.quiet_sync().is_empty());
    assert!(lab.state()["problems"].as_object().unwrap().is_empty());
}

#[test]
fn a_replacement_that_never_started_is_removed_before_up() {
    let lab = Lab::new("abandoned");
    lab.quiet_sync();
    // Compose was killed while it recreated `app`: the old container still
    // runs and its replacement sits there under a temporary name. Until that
    // one is gone, every `up` of the project fails over the name.
    let dir = lab.path("host/web");
    let old = format!("a1b2c3d4e5f6{}", "0".repeat(52));
    let row = |id: &str, name: &str, replace: &str, state: &str| {
        format!(
            "{id}\t{name}\tweb\tapp\t{}\tFalse\t{replace}\t{state}\t{state}\n",
            dir.display()
        )
    };
    lab.write(
        "containers",
        &[
            row(&old, "web-app-1", "", "running"),
            row("new", "a1b2c3d4e5f6_web-app-1", "web-app-1", "created"),
            // A replacement that already has the real name holds the volumes
            // of the container it replaced. Compose starts it by itself.
            row("renamed", "web-app-1", "web-app-1", "created"),
            // Its original is gone, so nothing stands in its way.
            row("alone", "ffffffffffff_web-app-1", "web-app-1", "created"),
        ]
        .concat(),
    );
    assert!(lab.quiet_sync().is_empty());
    lab.write("upstream/web/compose.yml", &compose(2));
    lab.commit();
    assert_eq!(lab.quiet_sync(), ["pull web", "rm new", "up web", HEALTH]);
}

#[test]
fn a_failed_comparison_restarts_nothing() {
    let lab = Lab::new("diff");
    lab.quiet_sync();
    lab.write("upstream/web/compose.yml", &compose(2));
    lab.commit();
    lab.flag("fail-up", true);
    lab.failing_sync("docker compose up failed");
    lab.flag("fail-up", false);

    // Git cannot say whether the project changed. That is not a change.
    lab.flag("fail-diff", true);
    assert!(lab.failing_sync("web: git diff failed").is_empty());
    assert!(lab.quiet_sync().is_empty());
    lab.flag("fail-diff", false);
    assert!(lab.quiet_sync().is_empty());
    assert_eq!(lab.outcome(), "failed-up");

    // Neither is an attempt whose commit Git no longer has.
    let state = lab.path("host/.git/srvctl/state.json");
    let mut doc = lab.state();
    doc["projects"]["web"]["commit"] = "f".repeat(40).into();
    fs::write(&state, doc.to_string()).unwrap();
    assert!(
        lab.failing_sync("docker compose up failed at ffffffffff")
            .is_empty()
    );
    assert!(lab.quiet_sync().is_empty());
    // After a success it is: nobody knows what the containers were made from.
    doc["projects"]["web"]["outcome"] = "ok".into();
    fs::write(&state, doc.to_string()).unwrap();
    assert_eq!(lab.quiet_sync(), RECREATE);
}

#[test]
fn a_checkout_that_moves_during_a_rollout_is_not_deployed() {
    let lab = Lab::new("moved");
    lab.quiet_sync();
    let attempted = lab.state()["projects"]["web"]["commit"].clone();
    lab.write("upstream/web/compose.yml", &compose(2));
    lab.commit();

    // Someone switches the branch while the images are pulled.
    lab.write(
        "during-pull",
        "git -C \"$LAB/host\" switch -q -c elsewhere\n",
    );
    assert_eq!(lab.failing_sync("the checkout moved"), ["pull web"]);
    assert_eq!(lab.state()["projects"]["web"]["commit"], attempted);
    lab.git("host", &["switch", "-q", "main"]);

    // Or edits a tracked file.
    lab.write("during-pull", "echo edited >\"$LAB/host/web/site.conf\"\n");
    assert_eq!(
        lab.repeating_sync("changed during the rollout"),
        ["pull web"]
    );
    assert_eq!(lab.state()["projects"]["web"]["commit"], attempted);
    lab.git("host", &["restore", "."]);

    fs::remove_file(lab.path("during-pull")).unwrap();
    assert_eq!(lab.quiet_sync(), ROLLOUT);
}

#[test]
fn a_changed_config_or_secret_file_forces_a_recreation() {
    let lab = Lab::new("configs");
    let project = format!(
        "services:\n  app:\n    image: nginx@sha256:{}\n    configs: [site]\n    secrets: [key]\nconfigs:\n  site:\n    file: ./site.conf\nsecrets:\n  key:\n    file: ./key.txt\n",
        digest(1)
    );
    lab.write("upstream/web/compose.yml", &project);
    lab.write("upstream/web/key.txt", "one\n");
    lab.commit();
    assert_eq!(lab.quiet_sync(), ROLLOUT);
    lab.write("upstream/web/site.conf", "server { listen 80; }\n");
    lab.commit();
    assert_eq!(lab.quiet_sync(), RECREATE);
    lab.write("upstream/web/key.txt", "two\n");
    lab.commit();
    assert_eq!(lab.quiet_sync(), RECREATE);
}

#[test]
fn a_bind_source_that_cannot_be_inspected_stops_the_rollout() {
    let lab = Lab::new("hidden");
    lab.quiet_sync();
    let locked = lab.path("host/web/locked");
    fs::create_dir(&locked).unwrap();
    let mode =
        |mode| fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(mode));
    mode(0o000).unwrap();
    if fs::read_dir(&locked).is_ok() {
        // Root looks anywhere, so there is nothing to test.
        return;
    }
    // Nothing is behind that directory. Docker, as root, would create it.
    lab.write(
        "upstream/web/compose.yml",
        &compose(2).replace("./data:/data", "./locked/data:/data"),
    );
    lab.commit();
    assert!(
        lab.failing_sync("cannot tell whether the bind source")
            .is_empty()
    );
    mode(0o755).unwrap();
    assert!(
        lab.repeating_sync("web/locked/data does not exist")
            .is_empty()
    );
    fs::create_dir(locked.join("data")).unwrap();
    assert_eq!(lab.quiet_sync(), ROLLOUT);
}

#[test]
fn an_interruption_is_reported_even_when_the_same_poll_repairs_it() {
    let lab = Lab::new("interrupted");
    lab.quiet_sync();
    let mut doc = lab.state();
    doc["projects"]["web"]["outcome"] = "running".into();
    fs::write(lab.path("host/.git/srvctl/state.json"), doc.to_string()).unwrap();
    lab.write("upstream/web/compose.yml", &compose(2));
    lab.commit();
    assert_eq!(lab.failing_sync("the rollout was interrupted"), RECREATE);
    assert_eq!(lab.outcome(), "ok");
    assert!(lab.quiet_sync().is_empty());
    assert!(lab.state()["problems"].as_object().unwrap().is_empty());
}

#[test]
fn a_broken_setup_is_reported_once() {
    let lab = Lab::new("setup");
    lab.quiet_sync();
    lab.write("upstream/web/compose.yml", &compose(2));
    lab.commit();
    lab.write("keys/token", "\n");
    assert!(
        lab.failing_sync("the forge token is empty or malformed")
            .is_empty()
    );
    assert!(lab.quiet_sync().is_empty());
    lab.write("keys/token", "sesame\n");
    assert_eq!(lab.quiet_sync(), ROLLOUT);
}

#[test]
fn an_unreachable_forge_is_reported_once() {
    let lab = Lab::new("forge");
    lab.quiet_sync();
    lab.write("upstream/web/compose.yml", &compose(2));
    lab.commit();

    lab.flag("forge-down", true);
    assert!(lab.failing_sync("cannot fetch main").is_empty());
    assert!(lab.quiet_sync().is_empty());
    lab.flag("forge-down", false);

    lab.flag("api-down", true);
    assert!(lab.failing_sync("cannot ask the forge").is_empty());
    assert!(lab.quiet_sync().is_empty());
    lab.flag("api-down", false);

    assert_eq!(lab.quiet_sync(), ROLLOUT);
}

#[test]
fn status_shows_attempts_and_what_is_due() {
    let lab = Lab::new("status");
    let fresh = lab.srvctl(&["status"]);
    assert!(
        fresh.ok && fresh.out.contains("never rolled out"),
        "{}",
        fresh.out
    );
    lab.quiet_sync();
    lab.write(
        "containers",
        &format!(
            "c1\tweb-app-1\tweb\tapp\t{}\tFalse\t\trunning\tUp 3 minutes (healthy)\n",
            lab.path("host/web").display()
        ),
    );

    let json = lab.srvctl(&["status", "--json"]);
    assert!(json.ok, "{}", json.out);
    let doc: Value = serde_json::from_str(&json.out).unwrap();
    assert_eq!(doc["checkout"]["head"], lab.head().as_str());
    assert_eq!(doc["checkout"]["validated"], lab.head().as_str());
    let web = &doc["projects"]["web"];
    assert_eq!(web["attempt"]["outcome"], "ok");
    assert_eq!(web["pending"], false);
    assert_eq!(web["containers"][0]["status"], "Up 3 minutes (healthy)");
    // Nothing that Compose rendered, and so nothing from `.env`, is in there.
    assert!(!json.out.contains("nginx@"), "{}", json.out);

    lab.write("upstream/web/compose.yml", &compose(2));
    lab.commit();
    lab.flag("fail-up", true);
    lab.sync();
    let text = lab.srvctl(&["status"]);
    assert!(text.ok, "{}", text.out);
    assert!(
        text.out.contains("! web: docker compose up failed"),
        "{}",
        text.out
    );
    assert!(text.out.contains("failed-up at"), "{}", text.out);
    assert!(text.out.contains("app"), "{}", text.out);
}

fn check(lab: &Lab) -> Run {
    lab.git("upstream", &["add", "-A"]);
    lab.git(
        "upstream",
        &["commit", "-q", "--allow-empty", "-m", "candidate"],
    );
    lab.srvctl(&["check", "--repo", lab.path("upstream").to_str().unwrap()])
}

#[test]
fn check_reads_the_committed_repository() {
    let lab = Lab::new("check-command");
    assert!(check(&lab).ok);
    // Uncommitted files do not count, and a bare repository works too.
    lab.write("upstream/web/compose.yml", "broken: [");
    assert!(
        lab.srvctl(&["check", "--repo", lab.path("upstream").to_str().unwrap()])
            .ok
    );
    lab.git("upstream", &["restore", "."]);
    lab.git(".", &["clone", "-q", "--bare", "upstream", "bare.git"]);
    assert!(
        lab.srvctl(&["check", "--repo", lab.path("bare.git").to_str().unwrap()])
            .ok
    );

    let inventory = |text: &str| lab.write("upstream/srvctl.yml", text);
    let rejects = |why: &str| {
        let run = check(&lab);
        assert!(
            !run.ok && run.out.contains(why),
            "expected {why:?}: {}",
            run.out
        );
    };
    inventory("projects:\n  web:\n    directory: web\n    rollback: true\n");
    rejects("unknown field `rollback`");
    inventory("projects:\n  site:\n    directory: web\n");
    rejects("site: the key must be the Compose project name, which is \"web\"");
    inventory("projects:\n  web:\n    directory: web\n    health: http://web.test/\n");
    rejects("health must be an HTTPS URL");
    inventory("projects:\n  web:\n    directory: web\n  inner:\n    directory: web/inner\n");
    rejects("overlaps another project");
    inventory("projects:\n  web:\n    directory: missing\n");
    rejects("missing/compose.yml is not committed");
    inventory("projects:\n  web:\n    directory: ../web\n");
    rejects("unsupported directory");
    inventory("projects:\n  web:\n    directory: web\n");
    assert!(check(&lab).ok);

    let project = |text: &str| lab.write("upstream/web/compose.yml", text);
    project(&format!("name: site\n{}", compose(1)));
    rejects("which is \"site\"");
    project(&format!("{}    build: .\n", compose(1)));
    rejects("app: build is not supported");
    project("services:\n  app:\n    image: nginx:1.29\n");
    rejects("app: pin the image by digest");
    project("services: {}\n");
    rejects("no services");
    let tagged = format!(
        "services:\n  app:\n    image: nginx:1.29@sha256:{}\n",
        digest(4)
    );
    project(&tagged);
    assert!(check(&lab).ok);
    assert!(Path::new(&lab.0).exists());
}
