# Validate immutable Git objects in a temporary directory, including for hooks.
set -euo pipefail
export GIT_NO_REPLACE_OBJECTS=1
cd "$(git rev-parse --show-toplevel)"
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
printf '[extend]\nuseDefault = true\n' >"$tmp/default.toml"
scan=(--redact=100 --no-banner --ignore-gitleaks-allow --config "$tmp/default.toml" --gitleaks-ignore-path "$tmp/none")
case "${1:-ci}" in
  staged) tree=$(git write-tree) ;;
  ci)
    tree=$(git rev-parse HEAD)
    gitleaks git "${scan[@]}" --log-opts="$tree" .
    git log --format=%B "$tree" | gitleaks stdin "${scan[@]}"
    ;;
  push)
    test "$2" = "${SRVCTL_PUSH_URL:?missing expected push URL}" || { echo "Unexpected push destination" >&2; exit 1; }
    while read -r _ oid _ old; do
      [[ $oid != 0000000000000000000000000000000000000000 ]] || continue
      range=$oid
      if [[ $old != 0000000000000000000000000000000000000000 ]]; then range="$old..$oid"; fi
      gitleaks git "${scan[@]}" --log-opts="$range" .
      git log --format=%B "$range" | gitleaks stdin "${scan[@]}"
    done
    exit 0 ;;
  *) exit 2 ;;
esac
export LC_ALL=C
git ls-tree -r "$tree" >"$tmp/index"
if grep -Ev '^100(644|755) blob [0-9a-f]+[[:space:]][a-zA-Z0-9._/-]+$' "$tmp/index"; then exit 1; fi
cut -f2 "$tmp/index" | sort >"$tmp/actual"
if grep -Eq '(^|/)(\.env|\.runner|dist|data|secrets|letsencrypt|backups|logs)(/|$)|\.(env|key|pem|dump|sql|db|sqlite3?)$' "$tmp/actual"; then exit 1; fi
mkdir "$tmp/tree"
git archive "$tree" | tar -xf - -C "$tmp/tree"
gitleaks dir "${scan[@]}" "$tmp/tree"
# Check the same Git objects as the runner, including uncommitted staged files.
if [[ ${1:-ci} == staged ]]; then
  (
    objects=$(git rev-parse --path-format=absolute --git-path objects)
    unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY
    export GIT_ALTERNATE_OBJECT_DIRECTORIES="$objects"
    git init --quiet --bare --template= --initial-branch=main "$tmp/plan.git"
    cd "$tmp/plan.git"
    commit=$(git -c user.name=Validation -c user.email=check@example.invalid commit-tree "$tree" -m staged)
    git update-ref HEAD "$commit"
    srvctl check
  )
else
  srvctl check
fi
cd "$tmp/tree"
test "$(grep -vE '^(#|$)' .gitignore | sed -n '1p')" = '*'
sed -n 's|^!/\(.*[^/]\)$|\1|p' .gitignore | sort >"$tmp/allowed"
diff -u "$tmp/allowed" "$tmp/actual"
if grep -rEq 'BEGIN (RSA |OPENSSH |EC )?PRIVATE KEY-----|[$]2[aby][$][0-9][0-9][$]' .; then exit 1; fi
# CI still validates Compose projects outside the deployment inventory.
grep '/compose.yml$' "$tmp/actual" >"$tmp/projects" || true
while IFS= read -r f; do
  case "$f" in
    *.sh|.githooks/*) shellcheck "$f" ;;
    *.json) jq empty "$f" ;;
    *.yaml|*.yml) yq eval '.' "$f" >/dev/null ;;
    */nginx.conf)
      mkdir -p "$tmp/logs"
      sed -e "s|/etc/nginx/mime.types|$NGINX_MIME_TYPES|g" -e "s|/var/log/nginx/|$tmp/logs/|g" "$f" >"$tmp/nginx.conf"
      if ! grep -Eq '^\s*access_log ' "$tmp/nginx.conf"; then
        sed -i "/^http {/a\\    access_log $tmp/logs/access.log;" "$tmp/nginx.conf"
      fi
      global="pid $tmp/nginx.pid; error_log stderr;"
      if [[ $EUID = 0 ]]; then global="$global user root;"; fi
      nginx -t -e stderr -p "$tmp" -c "$tmp/nginx.conf" -g "$global" ;;
  esac
done <"$tmp/actual"
while IFS= read -r f; do
  docker-compose --project-name validate -f "$f" config --no-env-resolution --format json >"$tmp/model.json"
  if [[ "$f" != "${SRVCTL_UNPINNED_COMPOSE:-}" ]]; then
    jq -e 'all(.services[]; if .image then .image | test("@sha256:[0-9a-f]{64}$") else has("build") end)' "$tmp/model.json" >/dev/null
  fi
done <"$tmp/projects"
echo "Validated committed configuration"
