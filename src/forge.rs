//! Ask the forge whether a commit has passed validation. This is the only
//! place that knows which forge it is talking to.
use crate::{Result, exec::cmd};
use serde_json::Value;

#[derive(Debug, PartialEq)]
pub enum Validation {
    Passed,
    /// Not finished, or not started yet.
    Pending,
    Failed,
}

pub trait Forge {
    fn validation(&self, commit: &str) -> Result<Validation>;
}

/// `remote` is the SSH URL the runner fetches from. `context` names the
/// status that has to succeed.
pub fn connect(kind: &str, remote: &str, token: &str, context: &str) -> Result<Box<dyn Forge>> {
    if token.is_empty() || token.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("the forge token is empty or malformed".into());
    }
    match kind {
        "forgejo" => Ok(Box::new(Forgejo {
            repository: forgejo_api(remote)?,
            token: token.to_owned(),
            context: context.to_owned(),
        })),
        other => Err(format!("unknown forge type {other:?}")),
    }
}

/// Forgejo, and Gitea, which shares this part of the API.
struct Forgejo {
    repository: String,
    token: String,
    context: String,
}

// ssh://git@host:222/owner/name.git -> https://host/api/v1/repos/owner/name
fn forgejo_api(remote: &str) -> Result<String> {
    let plain = |s: &str, extra: &[u8]| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
    };
    let parsed = remote
        .strip_prefix("ssh://")
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(authority, path)| {
            let host = authority.rsplit('@').next()?.split(':').next()?;
            let (owner, name) = path.strip_suffix(".git").unwrap_or(path).split_once('/')?;
            (plain(host, b".-") && plain(owner, b"._-") && plain(name, b"._-"))
                .then(|| format!("https://{host}/api/v1/repos/{owner}/{name}"))
        });
    parsed.ok_or_else(|| "expected a remote like ssh://git@host/owner/name.git".into())
}

impl Forge for Forgejo {
    fn validation(&self, commit: &str) -> Result<Validation> {
        // The token travels on standard input so that it never shows up in a process list.
        let body = cmd("curl", "forge request")
            .args(["--disable", "--silent", "--show-error", "--fail"])
            .args(["--proto", "=https", "--max-time", "15"])
            .args(["--max-filesize", "4194304", "--header", "@-", "--url"])
            .arg(format!("{}/commits/{commit}/status", self.repository))
            .input(format!("Authorization: token {}\n", self.token))
            .limit(30)
            .output()?;
        let doc = serde_json::from_str(&body).map_err(|_| "the forge sent an invalid reply")?;
        Ok(verdict(&doc, &self.context))
    }
}

// The combined status lists the latest status of every context on the commit.
// Only the named one counts: another workflow reporting success proves nothing.
fn verdict(doc: &Value, context: &str) -> Validation {
    let latest = doc["statuses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|status| status["context"] == context)
        .max_by_key(|status| status["id"].as_u64());
    match latest.and_then(|status| status["status"].as_str()) {
        Some("success") => Validation::Passed,
        Some("pending") | None => Validation::Pending,
        Some(_) => Validation::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn derives_the_api_from_the_remote() {
        assert_eq!(
            forgejo_api("ssh://git@forge.example.org:222/team/srv-web.git").unwrap(),
            "https://forge.example.org/api/v1/repos/team/srv-web"
        );
        assert_eq!(
            forgejo_api("ssh://forge.example.org/team/srv").unwrap(),
            "https://forge.example.org/api/v1/repos/team/srv"
        );
        for bad in [
            "https://forge.example.org/team/srv.git",
            "ssh://forge.example.org/srv.git",
            "ssh://forge.example.org/team/srv/extra.git",
            "ssh://git@/team/srv.git",
        ] {
            assert!(forgejo_api(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_the_named_status_counts() {
        let context = "validate (push)";
        let reply = |statuses: Value| json!({"state": "success", "statuses": statuses});
        let one = |id: u64, context: &str, status: &str| json!({"id": id, "context": context, "status": status});
        assert_eq!(verdict(&reply(json!([])), context), Validation::Pending);
        assert_eq!(
            verdict(&reply(json!([one(1, "other", "success")])), context),
            Validation::Pending
        );
        assert_eq!(
            verdict(&reply(json!([one(1, context, "success")])), context),
            Validation::Passed
        );
        assert_eq!(
            verdict(&reply(json!([one(1, context, "pending")])), context),
            Validation::Pending
        );
        for failed in ["failure", "error", "warning", "skipped"] {
            assert_eq!(
                verdict(&reply(json!([one(1, context, failed)])), context),
                Validation::Failed
            );
        }
        // A rerun replaces the earlier result.
        assert_eq!(
            verdict(
                &reply(json!([
                    one(1, context, "failure"),
                    one(2, context, "success")
                ])),
                context
            ),
            Validation::Passed
        );
        assert_eq!(verdict(&json!({}), context), Validation::Pending);
    }
}
