#!/usr/bin/env bash
# Rehearsal against a real Docker daemon. Git, Compose and Docker are real.
# Only the forge and the Git transport are stubs. Run it in a disposable VM:
#
#   SRVCTL_TEST_DOCKER=1 bash tests/docker.sh
#
# It needs srvctl, git, docker and docker-compose on PATH. SRVCTL names another
# srvctl binary. TAG_A and TAG_B name two different images that have a shell.
# They are pulled only if the daemon does not have them.
set -euo pipefail
[[ ${SRVCTL_TEST_DOCKER:-} == 1 ]] || {
  echo "Set SRVCTL_TEST_DOCKER=1 to run this against the local Docker daemon." >&2
  exit 1
}
srvctl=$(command -v "${SRVCTL:-srvctl}")
cd -P "$(mktemp -d)"
export LAB=$PWD
web=srvctlweb$$ adopted=srvctladopted$$
cleanup() {
  for project in "$web" "$adopted"; do
    docker ps -aq --filter "label=com.docker.compose.project=$project" | xargs -r docker rm -f >/dev/null
    docker network rm "${project}_default" >/dev/null 2>&1 || true
  done
  rm -rf "$LAB"
}
trap cleanup EXIT

pinned() {
  docker image inspect "$1" >/dev/null 2>&1 || docker pull --quiet "$1" >/dev/null
  docker image inspect --format '{{index .RepoDigests 0}}' "$1"
}
image_a=$(pinned "${TAG_A:-alpine:3.21}")
image_b=$(pinned "${TAG_B:-alpine:3.22}")
[[ $image_a != "$image_b" ]]

mkdir bin keys upstream
cat >bin/transport <<'EOF'
#!/usr/bin/env bash
exec git upload-pack "$LAB/upstream"
EOF
# Every commit counts as validated. The decisions around validation are
# covered by `cargo test`.
cat >bin/curl <<'EOF'
#!/usr/bin/env bash
cat >/dev/null
echo '{"statuses":[{"id":1,"context":"validate","status":"success"}]}'
EOF
chmod +x bin/*
echo ssh://git@forge.test/team/services.git >keys/url
echo token >keys/token
export PATH="$LAB/bin:$PATH" GIT_SSH="$LAB/bin/transport" GIT_SSH_VARIANT=ssh
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=Test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=Test GIT_COMMITTER_EMAIL=test@example.invalid
export SRVCTL_DIRECTORY="$LAB/host" CREDENTIALS_DIRECTORY="$LAB/keys"
export SRVCTL_FORGE=forgejo SRVCTL_CONTEXT=validate SRVCTL_WAIT_SECONDS=20

service() { # name, image, command
  cat <<EOF
  $1:
    image: $2
    command: ["sh", "-c", "$3"]
    stop_grace_period: 1s
    volumes:
      - ./app.conf:/etc/app.conf:ro
EOF
}
project() { # directory, services
  mkdir -p "upstream/$1"
  printf 'services:\n%s\n' "$2" >"upstream/$1/compose.yml"
}
inventory() {
  {
    echo "projects:"
    for name in "$@"; do printf '  %s:\n    directory: %s\n' "$name" "$name"; done
  } >upstream/srvctl.yml
}
commit() {
  git -C upstream add -A
  git -C upstream commit -qm "$1"
}
step() { printf '\n== %s\n' "$1"; }
sync() { "$srvctl" sync; }
fails() {
  if "$srvctl" sync >"$LAB/out" 2>&1; then
    cat "$LAB/out"
    echo "expected a new problem" >&2
    exit 1
  fi
  grep -F "new problem: " "$LAB/out" | grep -F "$1"
}
id() { docker ps -aq --no-trunc --filter "label=com.docker.compose.project=$1" --filter "label=com.docker.compose.service=${2:-app}"; }
sees() { [[ $(docker exec "$(id "$1")" cat /etc/app.conf) == "$2" ]]; }
outcome() { jq -r ".projects.\"$1\".outcome" host/.git/srvctl/state.json; }
run="sleep 100000"

git init -q -b main upstream
# The service repositories ignore everything that is not allowlisted.
printf '%s\n' '*' '!/.gitignore' '!/srvctl.yml' "!/$web/" "!/$web/compose.yml" "!/$web/app.conf" \
  "!/$adopted/" "!/$adopted/compose.yml" "!/$adopted/app.conf" >upstream/.gitignore
project "$web" "$(service app "$image_a" "$run")"
project "$adopted" "$(service app "$image_a" "$run")"
echo one >"upstream/$web/app.conf"
echo adopted >"upstream/$adopted/app.conf"
inventory "$web"
commit initial
git clone -q upstream host

step "first rollout of a new project"
sync
first=$(id "$web")
[[ -n $first && $(outcome "$web") == ok ]]
sees "$web" one
[[ -z $(id "$adopted") ]]

step "a second poll changes nothing"
sync
[[ $(id "$web") == "$first" ]]

step "listing a stack that already runs does not recreate it"
(cd "host/$adopted" && docker-compose up --detach --wait >/dev/null 2>&1)
by_hand=$(id "$adopted")
inventory "$web" "$adopted"
commit "list the second stack"
sync
[[ $(id "$adopted") == "$by_hand" && $(outcome "$adopted") == ok ]]
[[ $(id "$web") == "$first" ]]

step "an image update recreates only that project"
project "$web" "$(service app "$image_b" "$run")"
commit "update the image"
sync
updated=$(id "$web")
[[ $updated != "$first" ]]
[[ $(docker inspect --format '{{.Config.Image}}' "$updated") == "$image_b" ]]
[[ $(id "$adopted") == "$by_hand" ]]

step "a changed mounted file reaches the container"
echo two >"upstream/$web/app.conf"
commit "change the mounted file"
sync
[[ $(id "$web") != "$updated" ]]
sees "$web" two

step "a failed rollout is reported once and not tried again"
project "$web" "$(service app "$image_b" "exit 1")"
echo broken >"upstream/$web/app.conf"
commit "break it"
fails "docker compose up failed"
[[ $(outcome "$web") == failed-up ]]
sync

step "a revert repairs it, with the file of the reverted commit"
git -C upstream revert --no-edit HEAD >/dev/null
sync
[[ $(outcome "$web") == ok ]]
sees "$web" two
[[ $(docker inspect --format '{{.State.Running}}' "$(id "$web")") == true ]]

step "a rollout that is killed while Compose recreates a container can be repaired"
{
  echo "services:"
  service app "$image_b" "$run"
  printf '    healthcheck:\n      test: ["CMD", "test", "-f", "/tmp/ready"]\n      interval: 1s\n'
} >"upstream/$web/compose.yml"
commit "never becomes healthy"
before=$(id "$web")
"$srvctl" sync >"$LAB/out" 2>&1 &
runner=$!
# Compose creates the replacement under a temporary name and then stops the
# old container. Kill everything at that moment.
replacement() { docker ps -aq --filter "label=com.docker.compose.project=$web" --filter status=created --filter label=com.docker.compose.replace; }
until [[ -n $(replacement) ]]; do sleep 0.05; done
kill -9 "$runner"
pkill -9 -f "docker-compose -p $web " || true
wait "$runner" || true
[[ -n $(replacement) && $(id "$web" | wc -l) == 2 ]]
fails "the rollout was interrupted"
[[ $(outcome "$web") == interrupted ]]
sync
# In this state every `up` fails over the name of the leftover.
project "$web" "$(service app "$image_b" "$run")"
commit "healthy again"
sync 2>&1 | tee "$LAB/out"
grep -q "removing a replacement container" "$LAB/out"
[[ $(outcome "$web") == ok && $(id "$web" | wc -l) == 1 && $(id "$web") != "$before" ]]
sees "$web" two

step "the container of a removed service is reported and kept"
project "$web" "$(service app "$image_b" "$run")
$(service extra "$image_b" "$run")"
commit "add a service"
sync
extra=$(id "$web" extra)
[[ -n $extra ]]
# Not even when the project's own .env asks Compose to remove such containers.
echo COMPOSE_REMOVE_ORPHANS=true >"host/$web/.env"
project "$web" "$(service app "$image_b" "$run")"
commit "remove the service"
fails "not in compose.yml still exist: extra"
[[ $(id "$web" extra) == "$extra" ]]
docker rm -f "$extra" >/dev/null
sync

step "a fast-forward does not overwrite a file that exists on the host"
before=$(git -C host rev-parse HEAD)
echo "only on the host" >"host/$web/local.conf"
echo "!/$web/local.conf" >>upstream/.gitignore
echo "from git" >"upstream/$web/local.conf"
commit "track a file the host already has"
fails "cannot fast-forward"
[[ $(cat "host/$web/local.conf") == "only on the host" ]]
[[ $(git -C host rev-parse HEAD) == "$before" ]]
rm "host/$web/local.conf"
sync
[[ $(cat "host/$web/local.conf") == "from git" ]]

step "status"
"$srvctl" status
"$srvctl" status --json | jq -e ".projects.\"$web\".containers[0].state == \"running\"" >/dev/null

printf '\nThe rehearsal passed.\n'
