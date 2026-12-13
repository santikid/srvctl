# srvctl

A small Rust runner that keeps the Docker Compose projects on a host in step with a private Git repository. The host holds a checkout of that repository, for example at `/srv`. A NixOS timer polls protected `main`. Once a commit has passed validation on the forge, the runner fast-forwards the checkout and runs `docker compose up` in every listed project that changed.

The checkout is the deployment. The runner runs Compose in a project's directory, on the files that are on disk there. It keeps no copy of the repository and stages nothing.

**Treat merge rights as privileged access to the host.** A merge decides what runs, including privileged containers, host namespaces, the Docker socket and writable host paths. Protect `main`, require the validation check and review every change, including those proposed by bots. The runner is not a sandbox.

## Service repository

```yaml
projects:
  frontend:
    directory: Services/Frontend
    health: https://www.example.org/
  analytics:
    directory: Services/Analytics
```

Only `directory` is required. `health` adds an HTTPS check that must return 200. A redirect does not count. Use `projects: {}` to manage nothing. A stack that is not listed is applied by hand.

`srvctl check` enforces three rules for a listed project:

- **A committed `compose.yml`.** The directory contains one, and listed directories do not overlap.
- **The key is the Compose project name.** That is the top-level `name` in the Compose file if there is one, otherwise the name Compose derives from the directory: its base name in lowercase, without characters other than letters, digits, `-` and `_`. The runner and a manual `docker compose` then address the same containers.
- **Pinned images.** Every service has an image pinned by digest, such as `nginx@sha256:…` or `nginx:1.29@sha256:…`, and no `build`. Git then decides exactly what runs.

Everything else is left to Compose. Three conventions keep a project predictable:

- Keep a project's tracked files below its directory. The runner looks only there for changes.
- Keep secrets out of Git. `.env`, `env_file` targets and data stay on the host, next to the Compose file.
- Put the whole project in `compose.yml`. The runner passes that file and the project name explicitly, so an override file or `COMPOSE_FILE` in `.env` has no effect on a rollout.

## What a poll does

The checkout must be on `main`, hold no commits that `main` lacks and have no changes to tracked files. Otherwise the poll reports that and does nothing else. Only one poll runs at a time. It does two things.

**It brings the checkout to `main`.**

1. It fetches `main` over SSH with a read-only deploy key.
2. It asks the forge whether the fetched commit has passed validation. It looks for one named status on that exact commit, for example `srv-validate / validate (push)`. While that status is pending or missing, the checkout stays where it is and the next poll looks again. A failed status is a problem, and so is one that is still not there after 30 minutes.
3. It runs `srvctl check` on the fetched commit.
4. It makes sure it can write every path the commit changes, then fast-forwards. A fast-forward never overwrites a file that exists on the host. If a commit starts tracking such a path, the poll reports it and leaves the checkout alone.
5. It confirms that the checkout is clean and at the fetched commit, and records that commit as validated.

If the forge cannot be reached, that is a problem, and the second step still runs.

**It brings the listed projects to the checkout.** This happens only while the checkout is at the validated commit, so a `git pull` made by hand is rolled out once that commit has passed validation too. A project is rolled out when it has never been, or when its directory or its entry in `srvctl.yml` differs from what the last attempt used.

**The fast-forward is already part of the deployment.** It updates every tracked file in the checkout before any container is touched, for listed and unlisted stacks alike. A service that watches a mounted directory, such as a reverse proxy with file-based routes, picks the change up at once.

## Rollout

The runner works in the project directory, where Compose finds `.env` and the other host files. It renders the project and checks three things before it touches a container:

- **Pinned images.** Every service in the rendered project has a digest and no `build`.
- **No name collision.** No container with that project name was created from another directory.
- **Bind sources exist.** Docker creates a missing bind source as an empty directory owned by root, which can hide a volume that is not mounted. A source that does not exist stops the rollout, and so does one the runner is not allowed to look at. Create the directories of a new project on the host first.

Then it runs:

```sh
docker compose -p frontend -f compose.yml pull --policy missing
docker compose -p frontend -f compose.yml up --detach --wait --wait-timeout 300 --no-build --pull never
```

Between the two commands it checks once more that the checkout is still on `main`, at the same commit and unchanged. Last it requests the `health` URL until it answers 200, for up to five minutes.

- **Compose decides what to recreate.** A container whose definition did not change keeps running.
- **A changed file forces a recreation.** Compose does not notice new contents in a bind-mounted file or directory, or in the file behind a Compose config or secret. When such a tracked path has changed since the last attempt, the runner adds `--force-recreate`. That recreates every container of the project.
- **A removed service is reported, not removed.** Its container keeps running and shows up as a problem until you remove it, for example with `docker compose up -d --remove-orphans` in the directory. The runner sets `COMPOSE_REMOVE_ORPHANS=false`, so that the same setting in `.env` cannot make its own `up` remove them.
- **Only one kind of container is ever removed.** When Compose is killed while it recreates a container, the replacement can stay behind next to the container it was to replace, never started and under a temporary name. Every later `up` of the project then fails over that name. The runner removes such a leftover right before it starts Compose, and nothing else.
- **A changed volume definition is not applied.** Compose keeps the existing volume, because the runner never confirms a recreation.
- **Listing a running stack is the same rollout.** Containers that were created from the same definition are left alone and the others are recreated. `docker compose --dry-run up -d` in the directory shows which. A file that changed on disk while the stack was unlisted is not noticed, so recreate such a stack by hand.

Three things about Compose matter here:

- Without a Docker health check, `--wait` only confirms that the process is running. Give slow starters a health check.
- A service that runs once and exits must be one that another service waits for with `condition: service_completed_successfully`. Compose runs it again at every rollout. A one-shot service that nothing waits for fails the rollout.
- A service that joins another container's network or namespaces belongs in the same project as that container. Compose then recreates them together. Across projects nothing does.

## Failures

There is no automatic rollback and no paused state. Recovery is a commit: fix or revert on `main`, and the next poll rolls it out. A rollout never restores data or reverses a migration.

- **A check, the rendering or `pull` fails.** No container has been touched. The next poll tries again, which covers a registry outage or a variable missing from `.env`.
- **`up` or the health check fails.** The containers stay as Compose left them. The runner records the attempt before it starts `up`, and does not try again until the project changes in Git or someone runs `srvctl retry`.
- **The runner is interrupted during `up`.** The recorded attempt has no result, so the next poll reports it as interrupted and treats it as failed. It is reported even if that poll already rolls out a newer commit.

After a failed or interrupted `up` the runner cannot know which containers the attempt reached. The next rollout of that project, including the one for a revert, therefore recreates all of its containers.

A failure in one project does not stop the others. A failed attempt whose commit Git no longer has is not tried again by itself either. `srvctl retry` is the way out.

A poll fails, and with it the systemd unit, when it finds a problem that the previous poll did not report. A problem that persists is printed at every poll and shown by `srvctl status`, without failing the unit again. An alert on the unit therefore fires once per problem. The journal holds the output of Git and Compose. The state and `srvctl status` hold only which step failed.

## Working on the host

- **Running Compose by hand is fine.** `docker compose up -d` in a project directory is what the runner runs. Do it after changing `.env` or another host file, because the runner acts on Git changes only.
- **A stopped project stays stopped** until it changes in Git.
- **Do not edit tracked files on the host.** A local edit blocks every rollout on that host until it is gone. To keep the change, make it in Git and then discard the local copy with `git restore <path>`. Git does not fast-forward over an edit, even an identical one.
- **To poll now,** run `sudo systemctl start srvctl.service`. To hold automation during maintenance, stop `srvctl.timer`.
- **To move a project to another directory,** change `srvctl.yml` and the files in one commit. The name-collision check then stops the rollout. Move the host data, run `docker compose -p <name> down` and then `srvctl retry <name>`.
- **To retire a project,** remove it from `srvctl.yml` and delete its files in the same commit. Then run `docker compose -p <name> down` on the host. The runner never calls `down` and never removes volumes or images.

## Commands

```sh
srvctl status            # checkout, open problems, and per project the revisions, last result and containers
srvctl retry frontend    # roll the project out now from the checkout, also after a failure
srvctl check             # validate srvctl.yml and the listed projects at committed HEAD
srvctl sync              # one poll, as run by the systemd service
```

Run `status` and `retry` as the user that owns the checkout. `status --json` prints the same data for scripts. After a failed health check, `retry` only repeats the check. `check` reads Git objects only, needs neither Docker nor the host, and exits 1 when the repository is invalid.

The state is one file, `.git/srvctl/state.json` in the checkout. It holds the validated commit, the problems of the last poll and, for each project, the last attempt and its result. Deleting it is a last resort. The next poll then runs `up` in every listed project. That recreates nothing on a host that matches the checkout, but it forgets failed attempts and runs one-shot services again.

## Repository validation

Use the flake's `devShells.<system>.validation` in a service repository to share the validator and tool versions. Run `srvctl-validate staged` before committing and `srvctl-validate ci` in the validation job. For a pre-push hook, set `SRVCTL_PUSH_URL` to the expected remote URL and run `srvctl-validate push "$2"` with Git's hook input. Supply non-secret placeholders for Compose variables in the repository wrapper.

This optional validator expects a deny-by-default `.gitignore` with an explicit allowlist of tracked files. It checks Git objects, scans for secrets, runs `srvctl check` and validates Compose, shell, JSON, YAML and Nginx files. It validates unlisted Compose files too. To exempt one retired, unlisted file from digest checking, set `SRVCTL_UNPINNED_COMPOSE` to its exact repository path in the wrapper. No Docker socket is needed.

The validation job has to run on pushes to `main`, because the runner waits for its status on the merge commit. A pull request check alone validates the branch, not the merged result.

## NixOS

Add the public flake input and commit the consumer's lock file.

```nix
inputs.srvctl.url = "github:santikid/srvctl";
```

Include the module in the host's modules list. This example assumes the host receives `inputs` through `specialArgs`.

```nix
{inputs, ...}: {
  imports = [inputs.srvctl.nixosModules.default];

  services.srvctl = {
    enable = true;
    directory = "/srv";
    user = "deploy";
    interval = "5min";
    ssh = {
      urlFile = "/run/secrets/srvctl-url";
      identityFile = "/run/secrets/srvctl-key";
      knownHostsFile = "/run/secrets/srvctl-known-hosts";
    };
    forge = {
      type = "forgejo";
      tokenFile = "/run/secrets/srvctl-forgejo-token";
      context = "srv-validate / validate (push)";
    };
    failureUnits = ["notify-admin@%N.service"];
  };
}
```

There is one mode. Enabling the module installs the CLI, a oneshot service and its timer.

- **`directory` and `user`.** `directory` is the checkout. `user` owns it and is a member of the `docker` group. The service runs as that user, so it reads every host file Compose needs and pulls with that user's registry logins. It can write to the checkout and to `/tmp`, and it sees the rest of the host read-only. Membership of `docker` is equivalent to root, so these systemd restrictions are not a boundary.
- **`ssh`.** `urlFile` holds one URL such as `ssh://git@git.example.org/team/services.git`. Use a dedicated read-only deploy key and pin the host key.
- **`forge`.** `type` selects how the runner asks for a commit's status. `forgejo` is the only one so far and also fits Gitea. The API address is derived from the SSH URL. `tokenFile` holds a read-only API token for the repository. `context` is the name of the status that must succeed, as the forge shows it on a commit.
- **Credentials.** Systemd loads the four files as credentials, so `user` does not have to be able to read them. Keep them out of the Nix store.
- **`interval`.** The timer first fires one minute after boot and then `interval` after the previous poll has ended. Each step of a poll has its own time limit. Twelve hours end a poll that hangs anyway. A rebuild of the host does not restart a poll that is running. Stopping the unit or shutting down the host during a rollout does interrupt it.
- **`failureUnits`.** These units are started when a poll fails. No notification service is bundled.

## Upgrading from 0.1

0.1 deployed from release copies in `/var/lib/srvctl`, ran as a temporary system user and left the checkout alone. Rehearse the upgrade on the less important host first.

1. Remove `rollback` from `srvctl.yml` while 0.1 still runs. 0.1 accepts its absence and 0.2 rejects the key.
2. Stop `srvctl.timer` and wait until `srvctl.service` is inactive.
3. Make sure the checkout is on `main`, that `git status` shows no changes to tracked files and that `user` owns it, including `.git`.
4. Update the module settings. `mode`, `live`, `timer.enable` and `ciTokenFile` are gone. `user` and `forge` are new. The commands `plan`, `reconcile`, `rollback` and `resume` are gone.
5. The first poll fast-forwards the checkout and runs `up` in every listed project. Containers that 0.1 created with mounted tracked files are recreated once, because their mounts move from the release copies back to the checkout. The other containers stay. To see this before it happens, bring the checkout to `main` by hand while the timer is stopped and run `docker compose --dry-run up -d` in a project directory.
6. Leave `/var/lib/srvctl` in place until no container mounts from it. This must print nothing before you delete it:

   ```sh
   docker ps -aq | xargs -r docker inspect --format '{{.Name}} {{range .Mounts}}{{.Source}} {{end}}' | grep /var/lib/srvctl
   ```

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
nix build
nix flake check --all-systems --no-build
# On Linux, build and run the module check too.
nix flake check
```

The tests need `git` and `docker-compose` on `PATH`. They use temporary Git repositories and render projects with the real Compose. The Docker daemon, the forge and the health endpoint are stubs, so every decision of the runner is covered without a daemon: what is rolled out, when a recreation is forced, what is retried and what fails the unit.

`tests/docker.sh` is the rehearsal against a real Docker daemon and belongs in a disposable Linux VM: `SRVCTL_TEST_DOCKER=1 bash tests/docker.sh`. Only the forge and the Git transport are stubs there. It covers a first rollout, listing a running stack without recreation, an image update, a changed mounted file, a failed rollout that a revert repairs, a removed service that is reported and kept, and an untracked file in the way of a fast-forward.
