//! Working-copy CLI leaves (`geectl checkout`, `checkout-pr`,
//! `update`, `status`, `diff`, `add`, `rm`, `addremove`, `commit`,
//! `pull`, `resolve`, `push`, `adopt`).
//!
//! Top-level leaves, not a group: the working copy is the agent's
//! checkout, and the leaves read like verbs. Each leaf operates on
//! the checkout in the current directory, except `checkout`, which
//! creates `<project>/<package>/` under the current directory,
//! and `adopt`, which takes the directory to adopt (the current
//! directory when omitted).
//! The agent checks out, moves into the checkout, and works there:
//! `status`, `diff`, `add`, `rm`, `addremove`, `commit`, `pull`,
//! `resolve`, and `push` take no path.
//!
//! Coordinate header (design rule 1): every text rendering opens
//! with one header line echoing the query coordinates
//! (`project: p package: k`). `diff` is a content command and stays
//! verbatim (design rule 4): its text IS the diff. The group's
//! mutations follow the CLI-wide rule: dry-run by default, the
//! global `--live` performs them, and the text opens with the
//! coordinate header, then `dry_run:`, then the result line and the
//! plan.

use crate::auth::{AuthProvider, Credentials, EnvGiteaAuth, GiteaSshKey};
use crate::config::{self, DEFAULT_GITEA_URL};
use crate::debug::Debug;
use crate::error::{ErrorKind, GeectlError};
use crate::gitea::GiteaClient;
use crate::http::{HttpClient, Timeout, UreqClient};
use crate::obs::{DevelGuardBypass, DryRun, ObsClient, RevisionSpec, OBS_API_BASE};
use crate::pull_request::PullRequestRef;
use crate::working_copy::{
    self, Backend, Base, CheckoutProjectReport, CommitReport, MetaSync, PullReport, PushReport,
    StatusCode, UpdateReport, WorkingCopy,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The resolved endpoints: the OBS base URL, the config file's
/// instances, the flagged instance when `--instance` names one,
/// and the effective config (for the commit service gate).
struct Endpoints {
    obs_base: String,
    instances: Vec<(String, String)>,
    instance: Option<String>,
    config: config::Config,
}

fn endpoints(instance: Option<&str>) -> Result<Endpoints, GeectlError> {
    let path = config::config_path()?;
    let file_config = config::load_config_at(&path)?;
    let effective = config::effective_config(&file_config)?;
    let obs_base = match instance {
        Some(alias) => config::obs_base_url(Some(alias), &file_config)?,
        None => effective
            .config
            .obs_url
            .clone()
            .unwrap_or_else(|| OBS_API_BASE.to_string()),
    };
    Ok(Endpoints {
        obs_base,
        instances: file_config.instances,
        instance: instance.map(str::to_string),
        config: effective.config,
    })
}

/// Whether the leaf uses OBS credentials: `pull`, `checkout` and
/// `adopt` read authed routes, `commit`, `update` and `push`
/// mutate, but only when live — a dry-run commit, update or push
/// plans against public routes and local git reads, like the rest;
/// the rest read public routes. The single source of truth for the
/// credential
/// wiring, pinned by the `leaf_credential_wiring` test; read only
/// through `obs_client`, which is the single choke point.
/// Credentials resolve for every leaf (see `obs_client`): a
/// half-configured, conflicting, or malformed set fails fast even
/// for a leaf that plans without them; an absent alias resolves to
/// none only when nothing is configured anywhere, and fails closed
/// otherwise.
fn needs_obs_credentials(leaf: &str, live: bool) -> bool {
    match leaf {
        "pull" | "checkout" | "adopt" => true,
        "commit" | "update" | "push" => live,
        _ => false,
    }
}

/// An OBS client on `http`: the endpoint's credentials,
/// resolved once for every leaf (see `auth::resolve_for_call`)
/// — a half-configured, conflicting, or malformed set fails
/// fast here, in dry-run too — and used only for a leaf that
/// needs them, per `needs_obs_credentials`. A dry-run `pull`
/// or `checkout` without credentials 401s on exactly the
/// servers the credential fix was for, so their plans read
/// authed routes. `push` and live `update` proceed
/// credential-less when nothing is configured anywhere: a
/// credential-less pull-request checkout still pushes, and its
/// sync poll reads the public route instead — and update's live
/// OBS reads are public-route reads, like push's, so an update
/// with no credentials anywhere proceeds on them as before.
fn obs_client<'a>(
    http: &'a dyn HttpClient,
    endpoints: &Endpoints,
    leaf: &str,
    live: bool,
    debug: &Debug,
) -> Result<ObsClient<'a>, GeectlError> {
    // The discards predicate, per leaf: with `--instance` the
    // flagged instance's credentials resolve strictly from the
    // alias's own variables — but only when anything is set for
    // any scope at all. With no OBS credential configured
    // anywhere, an absent alias resolves to none for a leaf that
    // never uses the credentials, and for live `push` and
    // `update`, whose OBS reads are public-route reads, instead
    // of failing the call on a credential it would throw away.
    // Anything set anywhere means the alias's absence is a
    // misconfiguration, and the strict resolve fails closed
    // naming the alias's variables. The gate runs on the
    // endpoint's own base and instances (see
    // `cli_arms::gate_obs_credentials_for_endpoint`), never on a
    // second config read — the gate's base and the client's base
    // are one URL. A half-configured, conflicting, or malformed
    // set still fails fast here, in dry-run too.
    let discards = endpoints.instance.is_some()
        && (!needs_obs_credentials(leaf, live) || ((leaf == "push" || leaf == "update") && live));
    let resolved = crate::cli_arms::gate_obs_credentials_for_endpoint(
        discards,
        &endpoints.obs_base,
        endpoints.instance.as_deref(),
        &endpoints.instances,
    )?;
    let credentials = if needs_obs_credentials(leaf, live) {
        resolved
    } else {
        Credentials::None
    };
    ObsClient::with_base_and_credentials(http, &endpoints.obs_base, credentials)
        .map(|client| client.with_debug(debug.clone()))
}

/// The Gitea credentials for a git-backed operation: the token
/// (when one is configured) and the instance URL it belongs to,
/// plus the SSH key (when one is configured) for checkouts whose
/// origin is an SSH remote. The key applies only when the
/// checkout's origin names this instance's host (see
/// `working_copy::ssh_key_for_origin`); a foreign origin keeps the
/// agent and the default keys.
struct GiteaCredentials {
    token: Option<String>,
    url: String,
    ssh_key: Option<PathBuf>,
}

/// The Gitea credentials for the configured instance. `None` when
/// neither a token nor a key is configured: a public git-backed
/// checkout needs neither, and the push is what fails closed with
/// neither configured. The URL scopes the token (see
/// `working_copy::GiteaAuth`): git only sends it to that
/// instance. The URL is the effective Gitea URL, not the flagged
/// alias's URL: the working-copy leaves are dual-backend — the
/// alias URL names the OBS host, while the checkout's git origin
/// lives on the Gitea host — so the alias URL as the base would
/// scope the token to the OBS host and withhold the SSH key from
/// the real origin. With `--instance`, strictly the flagged
/// alias's variables (see `resolve_gitea_for_instance_optional`),
/// like the Gitea client — the clone authenticates as the same
/// alias the API calls use, and a missing alias token reads as no
/// token instead of borrowing the plain token or cloning
/// anonymously. The key follows the same instance (see
/// `gitea_ssh_key_path`), and it is additive only: it
/// authenticates the git transport, it does not replace the token,
/// so an alias with a key but no token yields a key-only
/// credential — the push authenticates with the key, while an
/// `http(s)` origin still needs a token (see the commit gate in
/// `working_copy`).
fn gitea_auth(
    endpoints: &Endpoints,
    instance: Option<&str>,
) -> Result<Option<GiteaCredentials>, GeectlError> {
    let url = endpoints
        .config
        .gitea_url
        .clone()
        .unwrap_or_else(|| DEFAULT_GITEA_URL.to_string());
    let token = match instance {
        Some(alias) => {
            match EnvGiteaAuth::credentials_for_instance_optional(alias, &endpoints.instances)? {
                Some(Credentials::Bearer { token }) => Some(token),
                _ => None,
            }
        }
        None => match EnvGiteaAuth::credentials_for_url(&url, &url, &endpoints.instances)? {
            Credentials::Bearer { token } => Some(token),
            _ => None,
        },
    };
    let ssh_key = gitea_ssh_key_path(instance, &endpoints.instances)?;
    if token.is_none() && ssh_key.is_none() {
        return Ok(None);
    }
    Ok(Some(GiteaCredentials {
        token,
        url,
        ssh_key,
    }))
}

/// The configured Gitea SSH key path for `instance`: the alias's
/// own variable (`GEECTL_GITEA_SSH_KEY_<ALIAS>`) wins when set,
/// else the plain variable — the key is a git-transport
/// credential, not an API credential, so an alias without its own
/// key keeps using the single configured git key. `None` when
/// neither is set. A set-but-misconfigured key fails closed.
pub(crate) fn gitea_ssh_key_path(
    instance: Option<&str>,
    instances: &[(String, String)],
) -> Result<Option<PathBuf>, GeectlError> {
    let credentials = match instance {
        Some(alias) => GiteaSshKey::credentials_for_instance(alias, instances)?,
        None => GiteaSshKey.credentials()?,
    };
    Ok(match credentials {
        Credentials::SshKey { path } => Some(path),
        _ => None,
    })
}

/// The configured Gitea instance as a `working_copy::GiteaAuth`,
/// when a token or a key is set.
fn gitea_auth_ref(auth: &Option<GiteaCredentials>) -> Option<working_copy::GiteaAuth<'_>> {
    auth.as_ref().map(|creds| working_copy::GiteaAuth {
        token: creds.token.as_deref(),
        url: creds.url.as_str(),
        ssh_key: creds.ssh_key.as_deref(),
    })
}

/// The current directory: the checkout root for every leaf but
/// `checkout`.
fn current_dir() -> Result<PathBuf, GeectlError> {
    std::env::current_dir().map_err(|e| {
        GeectlError::new(
            ErrorKind::InternalError,
            format!("failed to read the current directory: {e}"),
        )
    })
}

/// The working copy in the current directory, for `client`
/// when one is in use: the recorded apiurl must match the
/// client's, so a checkout from another instance refuses at open,
/// naming both URLs. `live` decides whether the record may be
/// healed from the root commit: a dry-run plan must not rewrite
/// `geectl.base-*` config, so it opens read-only. Leaves without
/// a client pass `None` and open unchecked.
fn open_working_copy(live: bool, client: Option<&ObsClient>) -> Result<WorkingCopy, GeectlError> {
    let dir = current_dir()?;
    match (live, client) {
        (true, Some(client)) => working_copy::open_for(client, &dir),
        (true, None) => working_copy::open(&dir),
        (false, Some(client)) => working_copy::open_read_for(client, &dir),
        (false, None) => working_copy::open_read(&dir),
    }
}

/// The dry-run plan, when dry-run is on.
fn plan_of(dry_run: &DryRun) -> Option<Vec<String>> {
    if dry_run.enabled() {
        Some(dry_run.plan())
    } else {
        None
    }
}

/// The backend name for JSON.
fn backend_name(backend: Backend) -> &'static str {
    match backend {
        Backend::Obs => "obs",
        Backend::Git => "git",
    }
}

/// The `status` letter for one state, in `git status --porcelain`
/// vocabulary.
fn status_letter(code: StatusCode) -> &'static str {
    match code {
        StatusCode::Added => "A",
        StatusCode::Modified => "M",
        StatusCode::Deleted => "D",
        StatusCode::Unknown => "?",
        StatusCode::Missing => "!",
        StatusCode::Conflicted => "C",
        StatusCode::Renamed => "R",
    }
}

/// The `status` name for one state, for JSON.
fn status_name(code: StatusCode) -> &'static str {
    match code {
        StatusCode::Added => "added",
        StatusCode::Modified => "modified",
        StatusCode::Deleted => "deleted",
        StatusCode::Unknown => "unknown",
        StatusCode::Missing => "missing",
        StatusCode::Conflicted => "conflicted",
        StatusCode::Renamed => "renamed",
    }
}

fn with_header(header: &str, text: String) -> String {
    format!("{header}\n{text}")
}

/// Combine a mutation payload and its text lines: `dry_run` joins
/// the payload and goes right after the header line; the plan, when
/// present, joins the payload and follows the header and result
/// lines verbatim.
fn mutation_result(
    mut payload: Value,
    header: String,
    result_line: String,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    payload["dry_run"] = json!(dry_run);
    let mut lines = vec![header, format!("dry_run: {dry_run}"), result_line];
    if let Some(plan) = plan {
        payload["plan"] = json!(plan);
        lines.extend(plan);
    }
    (payload, lines.join("\n"))
}

/// Adopt the osc working copy at `dir` (the current directory
/// when omitted) into a geectl working copy, in place; with
/// `recursive`, report over the tree of osc checkouts under `dir`
/// instead of adopting one directory.
pub fn adopt(
    dir: Option<&Path>,
    recursive: bool,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let endpoints = endpoints(instance)?;
    let client = obs_client(&http, &endpoints, "adopt", live, debug)?;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    // The Gitea token resolves for the plan too: in dry-run an
    // absent token is none, a malformed one fails fast.
    let auth = gitea_auth(&endpoints, instance)?;
    let auth = gitea_auth_ref(&auth);
    let dir = match dir {
        Some(dir) => dir.to_path_buf(),
        None => current_dir()?,
    };
    if recursive {
        let report = working_copy::adopt_recursive(
            &client,
            &endpoints.instances,
            &dir,
            auth.as_ref(),
            &dry_run,
        )?;
        Ok(adopt_recursive_result(&dir, &report, dry_run.enabled()))
    } else {
        let report =
            working_copy::adopt(&client, &endpoints.instances, &dir, auth.as_ref(), &dry_run)?;
        Ok(adopt_result(
            &dir,
            report.as_ref(),
            dry_run.enabled(),
            plan_of(&dry_run),
        ))
    }
}

/// The `adopt` result: the adopted checkout's record when live,
/// the directory and the plan when dry-run.
fn adopt_result(
    dir: &Path,
    report: Option<&working_copy::AdoptReport>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("dir: {}", dir.display());
    match report {
        Some(report) => {
            let wc = &report.working_copy;
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
                "dir": wc.root.to_string_lossy(),
                "backend": backend_name(wc.backend),
                "base": wc.base.to_json(),
                "added": report.added,
                "deleted": report.deleted,
                "status": report.status.iter().map(|entry| json!({
                    "path": entry.path,
                    "code": status_name(entry.code),
                })).collect::<Vec<_>>(),
            });
            let result_line = format!(
                "adopted {}/{} into {} ({} base {})",
                wc.project,
                wc.package,
                wc.root.display(),
                backend_name(wc.backend),
                wc.base.display()
            );
            mutation_result(payload, header, result_line, dry_run, plan)
        }
        None => {
            let payload = json!({
                "dir": dir.to_string_lossy(),
            });
            let result_line = format!("dry-run: would adopt {}", dir.display());
            mutation_result(payload, header, result_line, dry_run, plan)
        }
    }
}

/// The `adopt --recursive` result: the counts and one line per
/// directory, with the converted record when live. The report is
/// the result, not a plan: the per-directory lines follow the
/// count line, and `dry_run` still leads.
fn adopt_recursive_result(
    dir: &Path,
    report: &working_copy::AdoptRecursiveReport,
    dry_run: bool,
) -> (Value, String) {
    let header = format!("dir: {}", dir.display());
    let mut entries = Vec::new();
    let mut detail = Vec::new();
    for entry in &report.entries {
        let (outcome, outcome_text, reason) = match &entry.outcome {
            working_copy::AdoptScanOutcome::Clean => ("clean", "clean".to_string(), None),
            working_copy::AdoptScanOutcome::Changed => ("changed", "changed".to_string(), None),
            working_copy::AdoptScanOutcome::Refused(reason) => (
                "refused",
                format!("refused: {reason}"),
                Some(reason.clone()),
            ),
        };
        let mut item = json!({
            "dir": entry.dir.to_string_lossy(),
            "outcome": outcome,
        });
        if let Some(reason) = reason {
            item["reason"] = json!(reason);
        }
        if let Some(project) = &entry.project {
            item["project"] = json!(project);
        }
        if let Some(package) = &entry.package {
            item["package"] = json!(package);
        }
        if let Some(converted) = &entry.converted {
            let wc = &converted.working_copy;
            item["backend"] = json!(backend_name(wc.backend));
            item["base"] = wc.base.to_json();
        }
        entries.push(item);
        let mut line = format!("{}: {outcome_text}", entry.dir.display());
        if let Some(converted) = &entry.converted {
            let wc = &converted.working_copy;
            line.push_str(&format!(
                " ({} base {})",
                backend_name(wc.backend),
                wc.base.display()
            ));
        }
        detail.push(line);
    }
    let mut payload = json!({
        "dir": dir.to_string_lossy(),
        "clean": report.clean,
        "changed": report.changed,
        "refused": report.refused,
        "converted": report.converted,
        "entries": entries,
    });
    payload["dry_run"] = json!(dry_run);
    let result_line = format!(
        "clean: {} changed: {} refused: {} converted: {}",
        report.clean, report.changed, report.refused, report.converted
    );
    let mut lines = vec![header, format!("dry_run: {dry_run}"), result_line];
    lines.extend(detail);
    (payload, lines.join("\n"))
}
/// Check out package `package` in project `project` into
/// `<project>/<package>/` under the current directory; without a
/// package, every package in the project, one working copy each.
pub fn checkout(
    project: &str,
    package: Option<&str>,
    rev: Option<&str>,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    if package.is_none() && rev.is_some() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "checkout --rev needs a package: a revision pin is per package",
        ));
    }
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let endpoints = endpoints(instance)?;
    let client = obs_client(&http, &endpoints, "checkout", live, debug)?;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    // The Gitea token resolves for the plan too: in dry-run an
    // absent token is none, a malformed one fails fast.
    let auth = gitea_auth(&endpoints, instance)?;
    let auth = gitea_auth_ref(&auth);
    let rev = rev.map(RevisionSpec::parse).transpose()?;
    let dir = current_dir()?;
    match package {
        Some(package) => {
            let target = working_copy::checkout_target(&dir, project, package)?;
            let wc = working_copy::checkout(
                &client,
                project,
                package,
                rev.as_ref(),
                &dir,
                auth.as_ref(),
                &dry_run,
            )?;
            Ok(checkout_result(
                project,
                package,
                &target,
                wc.as_ref(),
                dry_run.enabled(),
                plan_of(&dry_run),
            ))
        }
        None => {
            let project_dir = working_copy::checkout_project_target(&dir, project)?;
            let report =
                working_copy::checkout_project(&client, project, &dir, auth.as_ref(), &dry_run)?;
            Ok(checkout_project_result(
                project,
                &project_dir,
                &report,
                dry_run.enabled(),
                plan_of(&dry_run),
            ))
        }
    }
}

/// The `checkout` result: the checkout record when live, the target
/// path when dry-run.
fn checkout_result(
    project: &str,
    package: &str,
    target: &Path,
    wc: Option<&WorkingCopy>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("project: {project} package: {package}");
    match wc {
        Some(wc) => {
            let payload = json!({
                "project": project,
                "package": package,
                "dir": wc.root.to_string_lossy(),
                "backend": backend_name(wc.backend),
                "base": wc.base.to_json(),
            });
            let result_line = format!(
                "checked out {project}/{package} into {} ({} base {})",
                wc.root.display(),
                backend_name(wc.backend),
                wc.base.display()
            );
            mutation_result(payload, header, result_line, dry_run, plan)
        }
        None => {
            let payload = json!({
                "project": project,
                "package": package,
                "dir": target.to_string_lossy(),
            });
            let result_line = format!(
                "dry-run: would check out {project}/{package} into {}",
                target.display()
            );
            mutation_result(payload, header, result_line, dry_run, plan)
        }
    }
}

/// The `checkout` result without a package: the packages written
/// and the packages skipped, in alphabetical order. In dry-run
/// the plan names each target; the per-package lines carry the
/// live record only.
fn checkout_project_result(
    project: &str,
    project_dir: &Path,
    report: &CheckoutProjectReport,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("project: {project}");
    let mut packages = Vec::new();
    let mut detail = Vec::new();
    for entry in &report.packages {
        match &entry.record {
            Some(wc) => {
                packages.push(json!({
                    "package": entry.package,
                    "dir": entry.dir.to_string_lossy(),
                    "backend": backend_name(wc.backend),
                    "base": wc.base.to_json(),
                }));
                detail.push(format!(
                    "{} ({} base {})",
                    entry.package,
                    backend_name(wc.backend),
                    wc.base.display()
                ));
            }
            None => {
                packages.push(json!({
                    "package": entry.package,
                    "dir": entry.dir.to_string_lossy(),
                }));
            }
        }
    }
    let mut skipped = Vec::new();
    for skip in &report.skipped {
        skipped.push(json!({
            "package": skip.package,
            "reason": skip.reason,
        }));
        detail.push(format!("skipped {}: {}", skip.package, skip.reason));
    }
    let count = report.packages.len();
    let noun = if count == 1 { "package" } else { "packages" };
    let mut result_line = if dry_run {
        format!(
            "dry-run: would check out {count} {noun} into {}",
            project_dir.display()
        )
    } else {
        format!("checked out {count} {noun} into {}", project_dir.display())
    };
    if !report.skipped.is_empty() {
        result_line.push_str(&format!(" ({} skipped)", report.skipped.len()));
    }
    if !detail.is_empty() {
        result_line.push('\n');
        result_line.push_str(&detail.join("\n"));
    }
    let payload = json!({
        "project": project,
        "packages": packages,
        "skipped": skipped,
    });
    mutation_result(payload, header, result_line, dry_run, plan)
}

/// The refusal for an OBS handle: `checkout-pr` checks out a
/// Gitea pull request, never an OBS submit request. Refused by the
/// public leaf before any resolution and again in the cores, as
/// enforcement — the pull-request group's `build-comment` refuses
/// its OBS handle the same way.
fn obs_reference_error(id: u64) -> GeectlError {
    GeectlError::new(
        ErrorKind::UnsupportedFlagForBackend,
        format!("checkout-pr checks out a Gitea pull request; {id} is an OBS submit request"),
    )
}

/// Check out the Gitea pull request `reference` into
/// `<owner>/<repo>/` under the current directory: the head repo at
/// its head branch, with the handle and the head repo and branch
/// recorded in `geectl.pr-ref`, `geectl.pr-head-repo`, and
/// `geectl.pr-head-branch`. Dry-run by default: the plan names the
/// reference and the target, and clones nothing — the head repo and
/// branch are known only after `pr_get`, so they are live-only
/// detail, and a dry-run resolves no clients or credentials.
/// `--live` builds the Gitea client (which fails closed without a
/// token, like the pull-request group's Gitea arm) and clones.
pub fn checkout_pr(
    reference: &str,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    // The handle is parsed before any credential resolution, so an
    // invalid handle fails as InvalidInput whether or not
    // credentials are configured (the pull-request group parses its
    // handles the same way).
    let reference: PullRequestRef = reference.parse()?;
    if let PullRequestRef::Obs(id) = &reference {
        return Err(obs_reference_error(*id));
    }
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let endpoints = endpoints(instance)?;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let dir = current_dir()?;
    if live {
        let obs = obs_client(&http, &endpoints, "checkout-pr", live, debug)?;
        let gitea = crate::cli_gitea::gitea_client(&http, debug, instance, live)?;
        // A live checkout-pr clones: resolving the Gitea token
        // here is live-only, like `checkout`.
        let auth = gitea_auth(&endpoints, instance)?;
        let auth = gitea_auth_ref(&auth);
        checkout_pr_with(&obs, &gitea, &reference, &dir, auth.as_ref())
    } else {
        // A dry-run checkout-pr clones nothing and resolves no
        // clients or credentials: the plan names only the
        // reference and the target.
        checkout_pr_dry_run(&reference, &dir, &dry_run)
    }
}

/// The live `checkout-pr` core over the clients the public leaf
/// builds: the OBS client names the instance the record is
/// associated with, the Gitea client resolves the pull request.
/// The OBS handle is refused again here, as enforcement.
pub(crate) fn checkout_pr_with(
    obs: &ObsClient,
    gitea: &GiteaClient,
    reference: &PullRequestRef,
    dir: &Path,
    auth: Option<&working_copy::GiteaAuth<'_>>,
) -> Result<(Value, String), GeectlError> {
    let (owner, repo) = match reference {
        PullRequestRef::Gitea { owner, repo, .. } => (owner.as_str(), repo.as_str()),
        PullRequestRef::Obs(id) => return Err(obs_reference_error(*id)),
    };
    let target = working_copy::checkout_target(dir, owner, repo)?;
    let wc = working_copy::checkout_pull_request(obs, gitea, reference, dir, auth)?;
    Ok(checkout_pr_result(
        reference,
        owner,
        repo,
        &target,
        Some(&wc),
        false,
        None,
    ))
}

/// The dry-run `checkout-pr`: the plan names the reference and the
/// target. The head repo and branch are known only after `pr_get`,
/// so they are live-only detail — the plan stays honest about what
/// a dry-run knows.
fn checkout_pr_dry_run(
    reference: &PullRequestRef,
    dir: &Path,
    dry_run: &DryRun,
) -> Result<(Value, String), GeectlError> {
    let (owner, repo) = match reference {
        PullRequestRef::Gitea { owner, repo, .. } => (owner.as_str(), repo.as_str()),
        PullRequestRef::Obs(id) => return Err(obs_reference_error(*id)),
    };
    let target = working_copy::checkout_target(dir, owner, repo)?;
    // The live checkout refuses an existing target before the
    // pull-request read; the dry-run refuses here, before the plan
    // is recorded — a plan for a checkout that cannot land is a lie.
    working_copy::refuse_existing_target(&target)?;
    dry_run.allow(&format!("check out {reference} into {}", target.display()));
    Ok(checkout_pr_result(
        reference,
        owner,
        repo,
        &target,
        None,
        true,
        plan_of(dry_run),
    ))
}

/// The `checkout-pr` result: the checkout record when live, the
/// target path when dry-run. The header echoes the pull-request
/// handle; the payload carries the recorded head repo and branch.
fn checkout_pr_result(
    reference: &PullRequestRef,
    project: &str,
    package: &str,
    target: &Path,
    wc: Option<&WorkingCopy>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("pull request: {reference}");
    match wc {
        Some(wc) => {
            let payload = json!({
                "reference": reference.to_string(),
                "project": project,
                "package": package,
                "dir": wc.root.to_string_lossy(),
                "backend": backend_name(wc.backend),
                "base_rev": wc.base.as_git().unwrap_or_default(),
                "pr_head_repo": wc.pr_head_repo,
                "pr_head_branch": wc.pr_head_branch,
            });
            let result_line = match (wc.pr_head_repo.as_deref(), wc.pr_head_branch.as_deref()) {
                (Some(head_repo), Some(head_branch)) => format!(
                    "checked out {reference} into {} (git base {}, head {head_repo}@{head_branch})",
                    wc.root.display(),
                    wc.base.as_git().unwrap_or_default(),
                ),
                _ => format!(
                    "checked out {reference} into {} (git base {})",
                    wc.root.display(),
                    wc.base.as_git().unwrap_or_default(),
                ),
            };
            mutation_result(payload, header, result_line, dry_run, plan)
        }
        None => {
            let payload = json!({
                "reference": reference.to_string(),
                "project": project,
                "package": package,
                "dir": target.to_string_lossy(),
            });
            let result_line = format!(
                "dry-run: would check out {reference} into {}",
                target.display()
            );
            mutation_result(payload, header, result_line, dry_run, plan)
        }
    }
}

/// Update the working copy in the current directory to the latest
/// base (or to `--rev`); `--continue` finishes a stopped rebase,
/// `--abort` abandons it.
pub fn update(
    rev: Option<&str>,
    continue_: bool,
    abort: bool,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    // A continue or abort is local git only: no OBS client, no
    // Gitea token — the rebase state and the stash are already in
    // the checkout.
    if continue_ {
        return update_continue(debug, live);
    }
    if abort {
        return update_abort(debug, live);
    }
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let endpoints = endpoints(instance)?;
    let client = obs_client(&http, &endpoints, "update", live, debug)?;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    // The Gitea token resolves for the plan too: in dry-run an
    // absent token is none, a malformed one fails fast.
    let auth = gitea_auth(&endpoints, instance)?;
    let auth = gitea_auth_ref(&auth);
    let mut wc = open_working_copy(live, Some(&client))?;
    let report = working_copy::update(&mut wc, &client, rev, auth.as_ref(), &dry_run)?;
    Ok(update_result(
        &wc,
        report.as_ref(),
        dry_run.enabled(),
        plan_of(&dry_run),
    ))
}

/// Continue a stopped rebase: stage the resolved files and finish
/// the rebase, reported as an update.
fn update_continue(debug: &Debug, live: bool) -> Result<(Value, String), GeectlError> {
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let mut wc = open_working_copy(live, None)?;
    match working_copy::update_continue(&mut wc, &dry_run)? {
        Some(report) => Ok(update_result(&wc, Some(&report), false, None)),
        None => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
            });
            // Four states, matching the plan: a rebase in
            // progress continues; unmerged files with no rebase
            // stage (the rebase already finished); a parked
            // target with neither adopts; neither means nothing
            // waits.
            let result_line = if working_copy::rebase_in_progress(&wc)? {
                if working_copy::pending_target_waiting(&wc)? {
                    format!(
                        "dry-run: would continue the stopped rebase and adopt the parked update target in {}/{}",
                        wc.project, wc.package
                    )
                } else {
                    format!(
                        "dry-run: would continue the stopped rebase in {}/{}",
                        wc.project, wc.package
                    )
                }
            } else if working_copy::rebase_waiting(&wc)? {
                // The continue also adopts a target parked by the
                // stopped update, when one waits.
                let parked = working_copy::pending_target_waiting(&wc)?;
                if parked {
                    format!(
                        "dry-run: would stage the resolved files and adopt the parked update target in {}/{}",
                        wc.project, wc.package
                    )
                } else {
                    format!(
                        "dry-run: would stage the resolved files in {}/{}",
                        wc.project, wc.package
                    )
                }
            } else if working_copy::pending_target_waiting(&wc)? {
                format!(
                    "dry-run: would adopt the parked update target in {}/{}",
                    wc.project, wc.package
                )
            } else {
                format!("nothing to continue in {}/{}", wc.project, wc.package)
            };
            Ok(mutation_result(
                payload,
                format!("project: {} package: {}", wc.project, wc.package),
                result_line,
                true,
                plan_of(&dry_run),
            ))
        }
    }
}

/// Abandon a stopped rebase: drop the rebase state and restore
/// the pre-rebase tree.
fn update_abort(debug: &Debug, live: bool) -> Result<(Value, String), GeectlError> {
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let mut wc = open_working_copy(live, None)?;
    let header = format!("project: {} package: {}", wc.project, wc.package);
    match working_copy::abort_rebase(&mut wc, &dry_run)? {
        Some(()) => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
                "aborted": true,
                "base_rev": wc.base.display(),
            });
            let result_line = format!(
                "aborted the rebase in {}/{}; base unchanged at {}",
                wc.project,
                wc.package,
                wc.base.display()
            );
            Ok(mutation_result(payload, header, result_line, false, None))
        }
        None => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
            });
            let result_line = if working_copy::rebase_in_progress(&wc)? {
                format!(
                    "dry-run: would abort the stopped rebase in {}/{}",
                    wc.project, wc.package
                )
            } else {
                format!("nothing to abort in {}/{}", wc.project, wc.package)
            };
            Ok(mutation_result(
                payload,
                header,
                result_line,
                true,
                plan_of(&dry_run),
            ))
        }
    }
}

/// The `update` result: the old and new base, the conflicts a
/// stopped rebase left, and the files the continue staged from
/// those conflicts.
fn update_result(
    wc: &WorkingCopy,
    report: Option<&UpdateReport>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("project: {} package: {}", wc.project, wc.package);
    match report {
        Some(report) => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
                "updated": report.updated,
                "old_base": report.old_base.to_json(),
                "new_base": report.new_base.to_json(),
                "conflicts": report.conflicts,
                "resolved": report.resolved,
                "stash_remaining": report.stash_remaining,
            });
            let mut result_line = if !report.conflicts.is_empty() {
                format!(
                    "update stopped with conflicts in: {}",
                    report.conflicts.join(", ")
                )
            } else if !report.resolved.is_empty() {
                if report.updated {
                    format!(
                        "resolved {} in {}/{}; updated {}/{} to base {}",
                        report.resolved.join(", "),
                        wc.project,
                        wc.package,
                        wc.project,
                        wc.package,
                        report.new_base.display()
                    )
                } else {
                    format!(
                        "resolved {} in {}/{}",
                        report.resolved.join(", "),
                        wc.project,
                        wc.package
                    )
                }
            } else if report.updated {
                format!(
                    "updated {}/{} to base {}",
                    wc.project,
                    wc.package,
                    report.new_base.display()
                )
            } else {
                format!(
                    "{}/{} is already at base {}",
                    wc.project,
                    wc.package,
                    report.new_base.display()
                )
            };
            if report.stash_remaining {
                if !report.conflicts.is_empty() {
                    result_line.push_str(
                        "; stashed changes remain in the stash (resolve the conflicts, then run update --continue to restore them)",
                    );
                } else {
                    // Conflicts are resolved: a second update --continue
                    // would be refused, so point at resolve instead.
                    result_line.push_str(
                        "; stashed changes remain in the stash (run resolve to restore them)",
                    );
                }
            }
            mutation_result(payload, header, result_line, dry_run, plan)
        }
        None => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
            });
            let result_line = format!("dry-run: would update {}/{}", wc.project, wc.package);
            mutation_result(payload, header, result_line, dry_run, plan)
        }
    }
}

/// Show the working copy's state against the base.
pub fn status(debug: &Debug) -> Result<(Value, String), GeectlError> {
    let _ = debug;
    let wc = open_working_copy(false, None)?;
    let entries = working_copy::status(&wc)?;
    Ok(status_result(&wc, &entries))
}

/// The `status` result: the entries, one `{letter} {path}` line
/// each.
fn status_result(wc: &WorkingCopy, entries: &[working_copy::StatusEntry]) -> (Value, String) {
    let payload = json!({
        "project": wc.project,
        "package": wc.package,
        "entries": entries.iter().map(|entry| json!({
            "path": entry.path,
            "status": status_name(entry.code),
        })).collect::<Vec<_>>(),
    });
    let text = if entries.is_empty() {
        "no changes".to_string()
    } else {
        entries
            .iter()
            .map(|entry| format!("{} {}", status_letter(entry.code), entry.path))
            .collect::<Vec<_>>()
            .join("\n")
    };
    (
        payload,
        with_header(
            &format!("project: {} package: {}", wc.project, wc.package),
            text,
        ),
    )
}

/// Show the diff of the worktree and the index against the base.
/// A content command: the text IS the diff. A failed link-target
/// read degrades: the plain halves print and the failure is a
/// stderr note, not an error.
pub fn diff(debug: &Debug, instance: Option<&str>) -> Result<(Value, String), GeectlError> {
    let _ = debug;
    let wc = open_working_copy(false, None)?;
    // The link read runs only on a linked checkout: an unlinked
    // `diff` stays purely local — no HTTP client, no config, no
    // credentials — exactly as before. The client carries no
    // credentials: the link-target read is a public listing plus
    // public downloads.
    let (diff, note) = if working_copy::is_linked(&wc)? {
        let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
        let endpoints = endpoints(instance)?;
        let client = obs_client(&http, &endpoints, "diff", false, debug)?;
        working_copy::diff(&wc, Some(&client))?
    } else {
        working_copy::diff(&wc, None)?
    };
    if let Some(note) = note {
        eprintln!("{note}");
    }
    Ok(diff_result(&wc, &diff))
}

/// The `diff` result: the diff verbatim, or `no changes` when the
/// diff is empty.
fn diff_result(wc: &WorkingCopy, diff: &str) -> (Value, String) {
    let payload = json!({
        "project": wc.project,
        "package": wc.package,
        "diff": diff,
    });
    let text = if diff.trim().is_empty() {
        "no changes".to_string()
    } else {
        diff.to_string()
    };
    (payload, text)
}

/// Stage `files` for commit.
pub fn add(files: &[String], debug: &Debug, live: bool) -> Result<(Value, String), GeectlError> {
    let _ = debug;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let wc = open_working_copy(live, None)?;
    working_copy::add(&wc, files, &dry_run)?;
    Ok(add_result(&wc, files, dry_run.enabled(), plan_of(&dry_run)))
}

/// The `add` result: the staged files.
fn add_result(
    wc: &WorkingCopy,
    files: &[String],
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("project: {} package: {}", wc.project, wc.package);
    let payload = json!({
        "project": wc.project,
        "package": wc.package,
        "files": files,
    });
    let result_line = if dry_run {
        format!(
            "dry-run: would stage {} in {}/{}",
            files.join(", "),
            wc.project,
            wc.package
        )
    } else {
        format!(
            "staged {} in {}/{}",
            files.join(", "),
            wc.project,
            wc.package
        )
    };
    mutation_result(payload, header, result_line, dry_run, plan)
}

/// Remove `files` from the working copy.
pub fn rm(files: &[String], debug: &Debug, live: bool) -> Result<(Value, String), GeectlError> {
    let _ = debug;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let wc = open_working_copy(live, None)?;
    working_copy::rm(&wc, files, &dry_run)?;
    Ok(rm_result(&wc, files, dry_run.enabled(), plan_of(&dry_run)))
}

/// The `rm` result: the removed files.
fn rm_result(
    wc: &WorkingCopy,
    files: &[String],
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("project: {} package: {}", wc.project, wc.package);
    let payload = json!({
        "project": wc.project,
        "package": wc.package,
        "files": files,
    });
    let result_line = if dry_run {
        format!(
            "dry-run: would remove {} from {}/{}",
            files.join(", "),
            wc.project,
            wc.package
        )
    } else {
        format!(
            "removed {} from {}/{}",
            files.join(", "),
            wc.project,
            wc.package
        )
    };
    mutation_result(payload, header, result_line, dry_run, plan)
}

/// Stage new files and worktree deletions.
pub fn addremove(debug: &Debug, live: bool) -> Result<(Value, String), GeectlError> {
    let _ = debug;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let wc = open_working_copy(live, None)?;
    working_copy::addremove(&wc, &dry_run)?;
    Ok(addremove_result(&wc, dry_run.enabled(), plan_of(&dry_run)))
}

/// The `addremove` result.
fn addremove_result(wc: &WorkingCopy, dry_run: bool, plan: Option<Vec<String>>) -> (Value, String) {
    let header = format!("project: {} package: {}", wc.project, wc.package);
    let payload = json!({
        "project": wc.project,
        "package": wc.package,
    });
    let result_line = if dry_run {
        format!(
            "dry-run: would stage new files and worktree deletions in {}/{}",
            wc.project, wc.package
        )
    } else {
        format!(
            "staged new files and worktree deletions in {}/{}",
            wc.project, wc.package
        )
    };
    mutation_result(payload, header, result_line, dry_run, plan)
}

/// Commit the staged changes. After the commit lands, the package
/// meta is synced from the spec unless `no_meta_sync` holds (see
/// `working_copy::commit`): the sync never fails the commit, its
/// outcome lands in the result.
#[allow(clippy::too_many_arguments)]
pub fn commit(
    message: &str,
    noservice: bool,
    no_local_services: bool,
    no_server_services: bool,
    no_meta_sync: bool,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
    bypass: DevelGuardBypass,
) -> Result<(Value, String), GeectlError> {
    // Refused before anything is resolved: an empty message
    // aborts the git commit and sends an empty comment on the
    // OBS path, and neither needs a client or credentials first.
    if message.trim().is_empty() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "commit needs a non-empty --message",
        ));
    }
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let endpoints = endpoints(instance)?;
    let client = obs_client(&http, &endpoints, "commit", live, debug)?;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    // The Gitea token resolves for the plan too: in dry-run an
    // absent token is none, a malformed one fails fast.
    let auth = gitea_auth(&endpoints, instance)?;
    let auth = gitea_auth_ref(&auth);
    let mut wc = open_working_copy(live, Some(&client))?;
    // `--no-service` is the combined shorthand: both halves at
    // once. Each split flag skips its own half only.
    let skips = working_copy::ServiceSkips {
        local: noservice || no_local_services,
        server: noservice || no_server_services,
    };
    let report = working_copy::commit(
        &mut wc,
        &client,
        &endpoints.config,
        message,
        skips,
        !no_meta_sync,
        auth.as_ref(),
        &dry_run,
        bypass,
    )?;
    Ok(commit_result(
        &wc,
        report.as_ref(),
        dry_run.enabled(),
        plan_of(&dry_run),
    ))
}

/// The `commit` result: the new revision or the pushed head, the
/// files sent, the open requests the commit landed under, and the
/// package-meta sync outcome.
fn commit_result(
    wc: &WorkingCopy,
    report: Option<&CommitReport>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("project: {} package: {}", wc.project, wc.package);
    match report {
        Some(report) => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
                "landed": report.landed.to_json(),
                "open_requests": report.open_requests,
                "files": report.files,
                "meta_sync": report.meta_sync.to_json(),
            });
            let mut result_line = match &report.landed {
                Base::Obs { rev, .. } => {
                    format!("committed {}/{} (revision {rev})", wc.project, wc.package)
                }
                Base::Git { head } => format!(
                    "committed {}/{} (pushed head {head})",
                    wc.project, wc.package
                ),
            };
            if !report.open_requests.is_empty() {
                result_line.push_str(&format!(
                    "; open requests: {}",
                    report.open_requests.join(", ")
                ));
            }
            match &report.meta_sync {
                MetaSync::Synced => {
                    result_line.push_str("; package meta synced from spec");
                }
                MetaSync::Skipped(reason) => {
                    result_line.push_str(&format!("; package meta sync skipped: {reason}"));
                }
                MetaSync::Failed(reason) => {
                    result_line.push_str(&format!("; package meta sync failed: {reason}"));
                }
            }
            mutation_result(payload, header, result_line, dry_run, plan)
        }
        None => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
            });
            let result_line = format!("dry-run: would commit {}/{}", wc.project, wc.package);
            mutation_result(payload, header, result_line, dry_run, plan)
        }
    }
}

/// Pull a linked package to the link target's latest revision.
pub fn pull(
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let endpoints = endpoints(instance)?;
    // `pull` resolves credentials even in dry-run (see
    // `obs_client`): its plan reads the authed expanded routes,
    // and the plan is read-only.
    let client = obs_client(&http, &endpoints, "pull", live, debug)?;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let mut wc = open_working_copy(live, Some(&client))?;
    let report = working_copy::pull(&mut wc, &client, &dry_run)?;
    Ok(pull_result(
        &wc,
        report.as_ref(),
        dry_run.enabled(),
        plan_of(&dry_run),
    ))
}

/// The `pull` result: the old and new link revisions, and the
/// conflicts a stopped rebase left.
fn pull_result(
    wc: &WorkingCopy,
    report: Option<&PullReport>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("project: {} package: {}", wc.project, wc.package);
    match report {
        Some(report) => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
                "updated": report.updated,
                "old_baserev": report.old_baserev,
                "new_baserev": report.new_baserev,
                "old_base": report.old_base.to_json(),
                "new_base": report.new_base.to_json(),
                "conflicts": report.conflicts,
                "stash_remaining": report.stash_remaining,
            });
            let mut result_line = if !report.conflicts.is_empty() {
                format!(
                    "pull stopped with conflicts in: {}",
                    report.conflicts.join(", ")
                )
            } else if report.updated {
                format!(
                    "pulled {}/{} to baserev {}",
                    wc.project, wc.package, report.new_baserev
                )
            } else {
                format!(
                    "{}/{} is already at baserev {}",
                    wc.project, wc.package, report.new_baserev
                )
            };
            if report.stash_remaining {
                result_line.push_str(
                    "; stashed changes remain in the stash (resolve the conflicts, then run update --continue to restore them)",
                );
            }
            mutation_result(payload, header, result_line, dry_run, plan)
        }
        None => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
            });
            let result_line = format!("dry-run: would pull {}/{}", wc.project, wc.package);
            mutation_result(payload, header, result_line, dry_run, plan)
        }
    }
}

/// Stage the resolved files and continue a stopped rebase.
pub fn resolve(debug: &Debug, live: bool) -> Result<(Value, String), GeectlError> {
    let _ = debug;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let mut wc = open_working_copy(live, None)?;
    // A parked target adopted by the resolve moves the record:
    // snapshot the wait and the record so the result names the
    // adoption instead of claiming nothing happened — and a
    // parked target that moves nothing is not claimed either.
    let parked = working_copy::pending_target_waiting(&wc)?;
    let old_base = wc.base.clone();
    let old_scmsync_url = wc.scmsync_url.clone();
    let resolved = working_copy::resolve(&mut wc, &dry_run)?;
    let adopted = parked
        && !working_copy::pending_target_waiting(&wc)?
        && (wc.base != old_base || wc.scmsync_url != old_scmsync_url);
    Ok(resolve_result(
        &wc,
        resolved.as_deref(),
        adopted,
        dry_run.enabled(),
        plan_of(&dry_run),
    ))
}

/// The `resolve` result: the files that were resolved, and
/// whether a parked update target was adopted along the way.
fn resolve_result(
    wc: &WorkingCopy,
    resolved: Option<&[String]>,
    adopted: bool,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("project: {} package: {}", wc.project, wc.package);
    match resolved {
        Some(resolved) => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
                "resolved": resolved,
                "adopted": adopted,
                "base_rev": wc.base.display(),
            });
            let result_line = if resolved.is_empty() {
                if adopted {
                    format!(
                        "adopted the parked update target in {}/{}; base is now {}",
                        wc.project,
                        wc.package,
                        wc.base.display()
                    )
                } else {
                    format!("nothing to resolve in {}/{}", wc.project, wc.package)
                }
            } else if adopted {
                format!(
                    "resolved {} in {}/{} and adopted the parked update target; base is now {}",
                    resolved.join(", "),
                    wc.project,
                    wc.package,
                    wc.base.display()
                )
            } else {
                format!(
                    "resolved {} in {}/{}",
                    resolved.join(", "),
                    wc.project,
                    wc.package
                )
            };
            mutation_result(payload, header, result_line, dry_run, plan)
        }
        None => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
            });
            let result_line = format!("dry-run: would resolve {}/{}", wc.project, wc.package);
            mutation_result(payload, header, result_line, dry_run, plan)
        }
    }
}

/// Push the working copy's branch to its origin: the leaf that
/// completes a rebase (`update`, then `update --continue`, then
/// `push`).
pub fn push(
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let endpoints = endpoints(instance)?;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let mut wc = open_working_copy(live, None)?;
    // The preflight refuses before any credential resolves: an
    // OBS-native checkout or a detached HEAD needs no
    // credential, and resolving one first would fail those with
    // a credential error. The client builds after it — the
    // recorded-instance check still runs inside
    // `working_copy::push`, after its own preflight.
    working_copy::push_preflight(&wc)?;
    let client = obs_client(&http, &endpoints, "push", live, debug)?;
    // The Gitea token resolves for the plan too: in dry-run an
    // absent token is none, a malformed one fails fast.
    let auth = gitea_auth(&endpoints, instance)?;
    let auth = gitea_auth_ref(&auth);
    let pushed = working_copy::push(&mut wc, &client, auth.as_ref(), &dry_run)?;
    Ok(push_result(
        &wc,
        pushed.as_ref(),
        dry_run.enabled(),
        plan_of(&dry_run),
    ))
}

/// The `push` result: whether the branch moved, the pushed head,
/// the local branch pushed and the upstream branch on origin it
/// went to, and whether the OBS side synced the head.
fn push_result(
    wc: &WorkingCopy,
    pushed: Option<&PushReport>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("project: {} package: {}", wc.project, wc.package);
    match pushed {
        Some(report) => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
                "pushed": report.pushed,
                "head": report.head,
                "branch": report.branch,
                "remote": report.remote,
                "upstream_branch": report.upstream_branch,
                "synced": report.synced,
            });
            let result_line = if report.pushed {
                format!(
                    "pushed {} to {}/{}",
                    report.head, report.remote, report.upstream_branch
                )
            } else {
                format!(
                    "already up to date on {}/{}",
                    report.remote, report.upstream_branch
                )
            };
            mutation_result(payload, header, result_line, dry_run, plan)
        }
        None => {
            let payload = json!({
                "project": wc.project,
                "package": wc.package,
            });
            let result_line = format!("dry-run: would push {}/{}", wc.project, wc.package);
            mutation_result(payload, header, result_line, dry_run, plan)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obs::test_support::{
        FakeHttp, RestoreVar, TestTempDir, HOME_ENV_LOCK, OBS_ENV_LOCK,
    };
    use crate::working_copy::StatusEntry;

    fn wc() -> WorkingCopy {
        WorkingCopy {
            root: PathBuf::from("/tmp/home%3Aalice/foo"),
            project: "home:alice".to_string(),
            package: "foo".to_string(),
            apiurl: "https://api.opensuse.org".to_string(),
            backend: Backend::Obs,
            base: Base::Obs {
                rev: "1".to_string(),
                srcmd5: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            mtimes: Vec::new(),
            scmsync_url: None,
            scmsync_branch: None,
            pr_ref: None,
            pr_head_repo: None,
            pr_head_branch: None,
        }
    }

    #[test]
    fn checkout_result_live_carries_the_record() {
        let dir = PathBuf::from("/tmp");
        let wc = wc();
        let target = dir.join("home%3Aalice").join("foo");
        let (_, text) = checkout_result("home:alice", "foo", &target, Some(&wc), false, None);
        assert!(text.contains("project: home:alice package: foo"));
        assert!(text.contains("dry_run: false"));
        assert!(text.contains(&format!(
            "checked out home:alice/foo into {} (obs base 1)",
            wc.root.display()
        )));
    }

    #[test]
    fn checkout_result_dry_run_carries_the_target_and_the_plan() {
        let dir = PathBuf::from("/tmp");
        // The target names the percent-encoded directory
        // (`:` becomes `%3A`); the separators are the platform's.
        let target = dir.join("home%3Aalice").join("foo");
        let target_text = target.display().to_string();
        let (payload, text) = checkout_result(
            "home:alice",
            "foo",
            &target,
            None,
            true,
            Some(vec![format!("checkout home:alice/foo into {target_text}")]),
        );
        assert_eq!(payload["dry_run"], json!(true));
        assert_eq!(payload["dir"], json!(target_text));
        assert_eq!(
            payload["plan"],
            json!([format!("checkout home:alice/foo into {target_text}")])
        );
        assert!(text.contains(&format!(
            "dry-run: would check out home:alice/foo into {target_text}"
        )));
    }

    #[test]
    fn adopt_result_live_carries_the_record() {
        let dir = PathBuf::from("/tmp").join("foo");
        let report = working_copy::AdoptReport {
            working_copy: wc(),
            added: vec!["new.txt".to_string()],
            deleted: vec!["old.txt".to_string()],
            status: vec![StatusEntry {
                path: "foo.spec".to_string(),
                code: StatusCode::Modified,
            }],
        };
        let (payload, text) = adopt_result(&dir, Some(&report), false, None);
        assert_eq!(payload["project"], json!("home:alice"));
        assert_eq!(payload["package"], json!("foo"));
        assert_eq!(payload["added"], json!(["new.txt"]));
        assert_eq!(payload["deleted"], json!(["old.txt"]));
        assert_eq!(payload["status"][0]["path"], json!("foo.spec"));
        // `display` spells the path per-platform: `\tmp\foo` on Windows.
        assert!(text.contains(&format!("dir: {}", dir.display())));
        assert!(text.contains("dry_run: false"));
        assert!(text.contains(&format!(
            "adopted home:alice/foo into {} (obs base 1)",
            wc().root.display()
        )));
    }

    #[test]
    fn adopt_result_dry_run_carries_the_dir_and_the_plan() {
        let dir = PathBuf::from("/tmp").join("foo");
        let dir_text = dir.display().to_string();
        let (payload, text) = adopt_result(
            &dir,
            None,
            true,
            Some(vec![format!("adopt {dir_text} (home:alice/foo)")]),
        );
        assert_eq!(payload["dry_run"], json!(true));
        assert_eq!(payload["dir"], json!(dir_text));
        assert_eq!(
            payload["plan"],
            json!([format!("adopt {dir_text} (home:alice/foo)")])
        );
        assert!(text.contains(&format!("dry-run: would adopt {dir_text}")));
    }

    #[test]
    fn adopt_recursive_result_counts_and_lines() {
        let dir = PathBuf::from("/tmp").join("tree");
        let clean = working_copy::AdoptScanEntry {
            dir: dir.join("clean-pkg"),
            project: Some("home:alice".to_string()),
            package: Some("clean-pkg".to_string()),
            outcome: working_copy::AdoptScanOutcome::Clean,
            converted: None,
        };
        let changed = working_copy::AdoptScanEntry {
            dir: dir.join("changed-pkg"),
            project: Some("home:alice".to_string()),
            package: Some("changed-pkg".to_string()),
            outcome: working_copy::AdoptScanOutcome::Changed,
            converted: Some(working_copy::AdoptReport {
                working_copy: wc(),
                added: vec![],
                deleted: vec![],
                status: vec![],
            }),
        };
        let refused = working_copy::AdoptScanEntry {
            dir: dir.join("broken-pkg"),
            project: Some("home:alice".to_string()),
            package: Some("broken-pkg".to_string()),
            outcome: working_copy::AdoptScanOutcome::Refused("conflict state".to_string()),
            converted: None,
        };
        let report = working_copy::AdoptRecursiveReport {
            entries: vec![clean, changed, refused],
            clean: 1,
            changed: 1,
            refused: 1,
            converted: 1,
        };
        let (payload, text) = adopt_recursive_result(&dir, &report, false);
        assert_eq!(payload["clean"], json!(1));
        assert_eq!(payload["changed"], json!(1));
        assert_eq!(payload["refused"], json!(1));
        assert_eq!(payload["converted"], json!(1));
        assert_eq!(payload["entries"][2]["outcome"], json!("refused"));
        assert_eq!(payload["entries"][2]["reason"], json!("conflict state"));
        assert!(text.contains("clean: 1 changed: 1 refused: 1 converted: 1"));
        assert!(text.contains("clean-pkg: clean"));
        assert!(text.contains("changed-pkg: changed (obs base 1)"));
        assert!(text.contains("broken-pkg: refused: conflict state"));
    }

    fn wc_for(package: &str) -> WorkingCopy {
        WorkingCopy {
            root: PathBuf::from("/tmp").join("home%3Aalice").join(package),
            project: "home:alice".to_string(),
            package: package.to_string(),
            apiurl: "https://api.opensuse.org".to_string(),
            backend: Backend::Obs,
            base: Base::Obs {
                rev: "1".to_string(),
                srcmd5: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            mtimes: Vec::new(),
            scmsync_url: None,
            scmsync_branch: None,
            pr_ref: None,
            pr_head_repo: None,
            pr_head_branch: None,
        }
    }

    fn project_report() -> CheckoutProjectReport {
        use crate::working_copy::{CheckoutProjectPackage, ProjectCheckoutSkip};
        let project_dir = PathBuf::from("/tmp").join("home%3Aalice");
        CheckoutProjectReport {
            packages: vec![
                CheckoutProjectPackage {
                    package: "bar".to_string(),
                    dir: project_dir.join("bar"),
                    record: Some(wc_for("bar")),
                },
                CheckoutProjectPackage {
                    package: "foo".to_string(),
                    dir: project_dir.join("foo"),
                    record: Some(wc()),
                },
            ],
            skipped: vec![ProjectCheckoutSkip {
                package: "baz".to_string(),
                reason: "already checked out".to_string(),
            }],
        }
    }

    #[test]
    fn checkout_project_result_live_lists_packages_and_skips() {
        let project_dir = PathBuf::from("/tmp").join("home%3Aalice");
        let (payload, text) =
            checkout_project_result("home:alice", &project_dir, &project_report(), false, None);
        assert!(text.contains("project: home:alice"));
        assert!(text.contains("dry_run: false"));
        assert!(text.contains(&format!(
            "checked out 2 packages into {} (1 skipped)",
            project_dir.display()
        )));
        assert!(text.contains("bar (obs base 1)"));
        assert!(text.contains("foo (obs base 1)"));
        assert!(text.contains("skipped baz: already checked out"));
        assert_eq!(payload["packages"][0]["package"], json!("bar"));
        assert_eq!(payload["packages"][0]["backend"], json!("obs"));
        assert_eq!(payload["packages"][1]["package"], json!("foo"));
        assert_eq!(payload["skipped"][0]["package"], json!("baz"));
        assert_eq!(
            payload["skipped"][0]["reason"],
            json!("already checked out")
        );
    }

    #[test]
    fn checkout_project_result_dry_run_carries_the_plan() {
        use crate::working_copy::CheckoutProjectPackage;
        let project_dir = PathBuf::from("/tmp").join("home%3Aalice");
        let report = CheckoutProjectReport {
            packages: vec![CheckoutProjectPackage {
                package: "foo".to_string(),
                dir: project_dir.join("foo"),
                record: None,
            }],
            skipped: Vec::new(),
        };
        let (payload, text) = checkout_project_result(
            "home:alice",
            &project_dir,
            &report,
            true,
            Some(vec![format!(
                "checkout home:alice/foo into {}",
                project_dir.join("foo").display()
            )]),
        );
        assert_eq!(payload["dry_run"], json!(true));
        assert_eq!(payload["packages"][0]["package"], json!("foo"));
        assert!(payload["packages"][0].get("backend").is_none());
        assert!(text.contains(&format!(
            "dry-run: would check out 1 package into {}",
            project_dir.display()
        )));
        assert!(text.contains(&format!(
            "checkout home:alice/foo into {}",
            project_dir.join("foo").display()
        )));
    }

    #[test]
    fn update_result_names_the_new_base_and_the_conflicts() {
        let report = UpdateReport {
            updated: true,
            old_base: Base::Obs {
                rev: "1".to_string(),
                srcmd5: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            new_base: Base::Obs {
                rev: "2".to_string(),
                srcmd5: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            },
            conflicts: Vec::new(),
            resolved: Vec::new(),
            stash_remaining: false,
        };
        let (_, text) = update_result(&wc(), Some(&report), false, None);
        assert!(text.contains("updated home:alice/foo to base 2"));
        let conflicted = UpdateReport {
            updated: false,
            old_base: Base::Obs {
                rev: "1".to_string(),
                srcmd5: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            new_base: Base::Obs {
                rev: "2".to_string(),
                srcmd5: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            },
            conflicts: vec!["foo.spec".to_string()],
            resolved: Vec::new(),
            stash_remaining: false,
        };
        let (_, text) = update_result(&wc(), Some(&conflicted), false, None);
        assert!(text.contains("update stopped with conflicts in: foo.spec"));
        let current = UpdateReport {
            updated: false,
            old_base: Base::Obs {
                rev: "1".to_string(),
                srcmd5: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            new_base: Base::Obs {
                rev: "1".to_string(),
                srcmd5: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            conflicts: Vec::new(),
            resolved: Vec::new(),
            stash_remaining: false,
        };
        let (_, text) = update_result(&wc(), Some(&current), false, None);
        assert!(text.contains("home:alice/foo is already at base 1"));
    }

    #[test]
    fn status_result_renders_one_letter_line_per_entry() {
        let entries = vec![
            StatusEntry {
                path: "foo.spec".to_string(),
                code: StatusCode::Modified,
            },
            StatusEntry {
                path: "new.txt".to_string(),
                code: StatusCode::Added,
            },
            StatusEntry {
                path: "gone.txt".to_string(),
                code: StatusCode::Missing,
            },
        ];
        let (payload, text) = status_result(&wc(), &entries);
        assert_eq!(payload["entries"][0]["status"], json!("modified"));
        assert_eq!(payload["entries"][1]["status"], json!("added"));
        assert_eq!(payload["entries"][2]["status"], json!("missing"));
        assert!(
            text.contains("project: home:alice package: foo\nM foo.spec\nA new.txt\n! gone.txt")
        );
        let (_, text) = status_result(&wc(), &[]);
        assert!(text.contains("no changes"));
    }

    #[test]
    fn diff_result_keeps_the_diff_verbatim() {
        let (_, text) = diff_result(&wc(), "--- a/foo.spec\n+++ b/foo.spec\n");
        assert_eq!(text, "--- a/foo.spec\n+++ b/foo.spec\n");
        let (payload, text) = diff_result(&wc(), "");
        assert_eq!(payload["diff"], json!(""));
        assert_eq!(text, "no changes");
    }

    #[test]
    fn commit_result_names_the_revision_and_the_open_requests() {
        let report = CommitReport {
            landed: Base::Obs {
                rev: "2".to_string(),
                srcmd5: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            },
            open_requests: vec!["42".to_string()],
            files: vec!["foo.spec".to_string()],
            meta_sync: MetaSync::Synced,
        };
        let (payload, text) = commit_result(&wc(), Some(&report), false, None);
        assert_eq!(
            payload["landed"],
            json!({"kind": "obs", "rev": "2", "srcmd5": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"})
        );
        assert!(text.contains("committed home:alice/foo (revision 2); open requests: 42"));
        let pushed = CommitReport {
            landed: Base::Git {
                head: "abcdef1234567890abcdef1234567890abcdef12".to_string(),
            },
            open_requests: Vec::new(),
            files: vec!["foo.spec".to_string()],
            meta_sync: MetaSync::Skipped("disabled with --no-meta-sync".to_string()),
        };
        let (payload, text) = commit_result(&wc(), Some(&pushed), false, None);
        assert_eq!(
            payload["landed"],
            json!({"kind": "git", "head": "abcdef1234567890abcdef1234567890abcdef12"})
        );
        assert!(text.contains(
            "committed home:alice/foo (pushed head abcdef1234567890abcdef1234567890abcdef12)"
        ));
    }

    #[test]
    fn commit_result_names_the_meta_sync_outcome() {
        let synced = CommitReport {
            landed: Base::Obs {
                rev: "2".to_string(),
                srcmd5: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            },
            open_requests: Vec::new(),
            files: vec!["foo.spec".to_string()],
            meta_sync: MetaSync::Synced,
        };
        let (payload, text) = commit_result(&wc(), Some(&synced), false, None);
        assert_eq!(payload["meta_sync"], json!({"outcome": "synced"}));
        assert!(text.contains("package meta synced from spec"));
        let skipped = CommitReport {
            landed: Base::Obs {
                rev: "2".to_string(),
                srcmd5: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            },
            open_requests: Vec::new(),
            files: vec!["foo.spec".to_string()],
            meta_sync: MetaSync::Skipped("no spec file in home:alice/foo; name one".to_string()),
        };
        let (payload, text) = commit_result(&wc(), Some(&skipped), false, None);
        assert_eq!(
            payload["meta_sync"],
            json!({"outcome": "skipped", "reason": "no spec file in home:alice/foo; name one"})
        );
        assert!(
            text.contains("package meta sync skipped: no spec file in home:alice/foo; name one")
        );
        let failed = CommitReport {
            landed: Base::Obs {
                rev: "2".to_string(),
                srcmd5: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            },
            open_requests: Vec::new(),
            files: vec!["foo.spec".to_string()],
            meta_sync: MetaSync::Failed("no canned GET response".to_string()),
        };
        let (payload, text) = commit_result(&wc(), Some(&failed), false, None);
        assert_eq!(
            payload["meta_sync"],
            json!({"outcome": "failed", "reason": "no canned GET response"})
        );
        assert!(text.contains("package meta sync failed: no canned GET response"));
    }

    #[test]
    fn pull_result_names_the_new_baserev() {
        let report = PullReport {
            updated: true,
            old_baserev: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            new_baserev: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            old_base: Base::Obs {
                rev: "1".to_string(),
                srcmd5: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            new_base: Base::Obs {
                rev: "2".to_string(),
                srcmd5: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            },
            conflicts: Vec::new(),
            stash_remaining: false,
        };
        let (_, text) = pull_result(&wc(), Some(&report), false, None);
        assert!(text.contains("pulled home:alice/foo to baserev bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    }

    #[test]
    fn push_result_live_carries_the_pushed_head() {
        let wc = wc();
        let report = PushReport {
            pushed: true,
            head: "abc123".to_string(),
            branch: "feat".to_string(),
            remote: "origin".to_string(),
            upstream_branch: "main".to_string(),
            synced: true,
        };
        let (payload, text) = push_result(&wc, Some(&report), false, None);
        assert_eq!(payload["pushed"], json!(true));
        assert_eq!(payload["head"], json!("abc123"));
        assert_eq!(payload["branch"], json!("feat"));
        assert_eq!(payload["remote"], json!("origin"));
        assert_eq!(payload["upstream_branch"], json!("main"));
        assert_eq!(payload["synced"], json!(true));
        assert!(text.contains("pushed abc123 to origin/main"));
    }

    #[test]
    fn push_result_up_to_date_names_the_upstream() {
        let wc = wc();
        let report = PushReport {
            pushed: false,
            head: "abc123".to_string(),
            branch: "feat".to_string(),
            remote: "origin".to_string(),
            upstream_branch: "main".to_string(),
            synced: false,
        };
        let (_, text) = push_result(&wc, Some(&report), false, None);
        assert!(text.contains("already up to date on origin/main"));
    }

    #[test]
    fn push_result_dry_run_carries_the_plan() {
        let wc = wc();
        let plan = vec!["would push home:alice/foo".to_string()];
        let (payload, text) = push_result(&wc, None, true, Some(plan));
        assert_eq!(payload["project"], json!("home:alice"));
        assert_eq!(payload["package"], json!("foo"));
        assert!(text.contains("dry-run: would push home:alice/foo"));
    }

    #[test]
    fn resolve_result_names_an_adopted_parked_target() {
        let (_, text) = resolve_result(&wc(), Some(&[]), true, false, None);
        assert!(text.contains("adopted the parked update target in home:alice/foo"));
        let (_, text) = resolve_result(&wc(), Some(&["foo.spec".to_string()]), true, false, None);
        assert!(text
            .contains("resolved foo.spec in home:alice/foo and adopted the parked update target"));
    }

    #[test]
    fn resolve_result_names_the_resolved_files() {
        let (_, text) = resolve_result(&wc(), Some(&["foo.spec".to_string()]), false, false, None);
        assert!(text.contains("resolved foo.spec in home:alice/foo"));
        let (_, text) = resolve_result(&wc(), Some(&[]), false, false, None);
        assert!(text.contains("nothing to resolve in home:alice/foo"));
    }

    /// Point the config lookup at a fake home holding one
    /// instance, `example` at `https://api.example.org`: the
    /// client builder resolves the flagged alias through the
    /// shared gate, which reads the config file — so the tests
    /// pin the alias there, not in the ambient config.
    fn guard_example_config(dir: &TestTempDir) -> (RestoreVar, RestoreVar) {
        let home = dir.0.join("home");
        let xdg = dir.0.join("xdg");
        std::fs::create_dir_all(xdg.join("geectl")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            xdg.join("geectl").join("config.toml"),
            "[instances]\nexample = \"https://api.example.org\"\n",
        )
        .unwrap();
        (
            RestoreVar::set("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
            RestoreVar::set("HOME", home.to_str().unwrap()),
        )
    }

    #[test]
    fn obs_client_with_flagged_instance_uses_the_alias_base() {
        // The flag selects the client base: a working copy recorded
        // from another instance refuses this client at open (pinned
        // by `open_for_refuses_another_instance` in working_copy),
        // so the flagged base is what the guard compares against.
        // With --instance the alias credentials resolve strictly,
        // so the test provides them; the assertion is only that the
        // flag selects the client base.
        let _config_lock = HOME_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _config_dir = TestTempDir::new("flagged-base");
        let _config = guard_example_config(&_config_dir);
        let _lock = OBS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _user = RestoreVar::set("GEECTL_OBS_USERNAME_EXAMPLE", "alice");
        let _pass = RestoreVar::set("GEECTL_OBS_PASSWORD_EXAMPLE", "secret");
        let _api_key = RestoreVar::remove("GEECTL_OBS_APIKEY_EXAMPLE");
        let _api_key_file = RestoreVar::remove("GEECTL_OBS_APIKEY_FILE_EXAMPLE");
        let _pass_file = RestoreVar::remove("GEECTL_OBS_PASSWORD_FILE_EXAMPLE");
        let http = FakeHttp::new();
        let endpoints = Endpoints {
            obs_base: "https://api.example.org".to_string(),
            instances: vec![("example".to_string(), "https://api.example.org".to_string())],
            instance: Some("example".to_string()),
            config: config::Config {
                obs_url: None,
                gitea_url: None,
                format: None,
                identity: None,
                instances: vec![],
                build_cache_dir: None,
                build_cache_cap_gib: None,
                build_selinux_relabel: None,
            },
        };
        let client = obs_client(&http, &endpoints, "diff", false, &Debug::disabled()).unwrap();
        assert_eq!(client.base, "https://api.example.org");
    }

    #[test]
    fn leaf_credential_wiring_pins_which_leaves_need_credentials() {
        // `pull`, `checkout` and `adopt` need OBS credentials in
        // both modes; `commit`, `update` and `push` only when live
        // — a dry-run plans against public routes and local git
        // reads; the rest read public routes.
        for leaf in ["pull", "checkout", "adopt"] {
            assert!(needs_obs_credentials(leaf, true));
            assert!(needs_obs_credentials(leaf, false));
        }
        for leaf in ["commit", "update", "push"] {
            assert!(needs_obs_credentials(leaf, true));
            assert!(!needs_obs_credentials(leaf, false));
        }
        for leaf in ["status", "diff", "checkout-pr"] {
            assert!(!needs_obs_credentials(leaf, true));
            assert!(!needs_obs_credentials(leaf, false));
        }
    }

    #[test]
    fn obs_client_resolves_credentials_in_dry_run_for_checkout_and_pull() {
        // `checkout` and `pull` resolve OBS credentials even in dry-run; `diff` reads public routes only.
        let _config_lock = HOME_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _config_dir = TestTempDir::new("dry-run-creds");
        let _config = guard_example_config(&_config_dir);
        let _lock = OBS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _user = RestoreVar::set("GEECTL_OBS_USERNAME", "alice");
        let _pass = RestoreVar::set("GEECTL_OBS_PASSWORD", "secret");
        // An ambient API key or password file would refuse the Basic pair; keep them out.
        let _api_key = RestoreVar::remove("GEECTL_OBS_APIKEY");
        let _api_key_file = RestoreVar::remove("GEECTL_OBS_APIKEY_FILE");
        let _pass_file = RestoreVar::remove("GEECTL_OBS_PASSWORD_FILE");
        let http = FakeHttp::new();
        let endpoints = Endpoints {
            obs_base: "https://api.example.org".to_string(),
            instances: vec![],
            instance: None,
            config: config::Config {
                obs_url: None,
                gitea_url: None,
                format: None,
                identity: None,
                instances: vec![],
                build_cache_dir: None,
                build_cache_cap_gib: None,
                build_selinux_relabel: None,
            },
        };
        assert!(
            obs_client(&http, &endpoints, "checkout", false, &Debug::disabled())
                .unwrap()
                .has_auth()
        );
        assert!(
            obs_client(&http, &endpoints, "pull", false, &Debug::disabled())
                .unwrap()
                .has_auth()
        );
        assert!(
            !obs_client(&http, &endpoints, "diff", false, &Debug::disabled())
                .unwrap()
                .has_auth()
        );
    }

    #[test]
    fn obs_client_live_update_without_any_credential_proceeds_without_the_alias() {
        // Live `update` reads public OBS routes, like `push`:
        // with no OBS credential configured anywhere, an
        // `--instance` flag does not fail the call on the absent
        // alias — the client is credential-less and the reads go
        // public, as on main, where update never resolved
        // credentials.
        let _config_lock = HOME_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _config_dir = TestTempDir::new("live-update-no-creds");
        let _config = guard_example_config(&_config_dir);
        let _lock = OBS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _user = RestoreVar::remove("GEECTL_OBS_USERNAME");
        let _pass = RestoreVar::remove("GEECTL_OBS_PASSWORD");
        let _api_key = RestoreVar::remove("GEECTL_OBS_APIKEY");
        let _api_key_file = RestoreVar::remove("GEECTL_OBS_APIKEY_FILE");
        let _pass_file = RestoreVar::remove("GEECTL_OBS_PASSWORD_FILE");
        let _alias_user = RestoreVar::remove("GEECTL_OBS_USERNAME_EXAMPLE");
        let _alias_pass = RestoreVar::remove("GEECTL_OBS_PASSWORD_EXAMPLE");
        let _alias_api_key = RestoreVar::remove("GEECTL_OBS_APIKEY_EXAMPLE");
        let _alias_api_key_file = RestoreVar::remove("GEECTL_OBS_APIKEY_FILE_EXAMPLE");
        let _alias_pass_file = RestoreVar::remove("GEECTL_OBS_PASSWORD_FILE_EXAMPLE");
        let http = FakeHttp::new();
        let endpoints = Endpoints {
            obs_base: "https://api.example.org".to_string(),
            instances: vec![("example".to_string(), "https://api.example.org".to_string())],
            instance: Some("example".to_string()),
            config: config::Config {
                obs_url: None,
                gitea_url: None,
                format: None,
                identity: None,
                instances: vec![],
                build_cache_dir: None,
                build_cache_cap_gib: None,
                build_selinux_relabel: None,
            },
        };
        assert!(
            !obs_client(&http, &endpoints, "update", true, &Debug::disabled())
                .unwrap()
                .has_auth()
        );
    }

    #[test]
    fn update_result_names_a_remaining_stash() {
        let report = UpdateReport {
            updated: false,
            old_base: Base::Obs {
                rev: "1".to_string(),
                srcmd5: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            new_base: Base::Obs {
                rev: "2".to_string(),
                srcmd5: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            },
            conflicts: vec!["foo.spec".to_string()],
            resolved: Vec::new(),
            stash_remaining: true,
        };
        let (payload, text) = update_result(&wc(), Some(&report), false, None);
        assert_eq!(payload["stash_remaining"], json!(true));
        assert!(text.contains("stashed changes remain in the stash"));
        assert!(text.contains("run update --continue to restore them"));
    }

    #[test]
    fn update_result_names_the_resolved_files() {
        let report = UpdateReport {
            updated: true,
            old_base: Base::Git {
                head: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            new_base: Base::Git {
                head: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            },
            conflicts: Vec::new(),
            resolved: vec!["foo.spec".to_string()],
            stash_remaining: false,
        };
        let (payload, text) = update_result(&wc(), Some(&report), false, None);
        assert_eq!(payload["resolved"], json!(["foo.spec"]));
        assert_eq!(payload["stash_remaining"], json!(false));
        assert!(text.contains("resolved foo.spec in home:alice/foo"));
        assert!(text
            .contains("updated home:alice/foo to base bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    }

    #[test]
    fn update_result_names_the_resolved_files_without_an_update() {
        let report = UpdateReport {
            updated: false,
            old_base: Base::Git {
                head: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            new_base: Base::Git {
                head: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            conflicts: Vec::new(),
            resolved: vec!["foo.spec".to_string()],
            stash_remaining: false,
        };
        let (payload, text) = update_result(&wc(), Some(&report), false, None);
        assert_eq!(payload["resolved"], json!(["foo.spec"]));
        assert!(text.contains("resolved foo.spec in home:alice/foo"));
        assert!(!text.contains("updated home:alice/foo"));
    }

    #[test]
    fn commit_rejects_an_empty_message_before_any_resolution() {
        let err = commit(
            "",
            false,
            false,
            false,
            false,
            &Debug::disabled(),
            false,
            None,
            DevelGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let err = commit(
            "   ",
            false,
            false,
            false,
            false,
            &Debug::disabled(),
            false,
            None,
            DevelGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn mutation_result_carries_dry_run_and_plan_in_order() {
        let (payload, text) = mutation_result(
            json!({"project": "home:alice", "package": "foo"}),
            "project: home:alice package: foo".to_string(),
            "staged foo.spec in home:alice/foo".to_string(),
            true,
            Some(vec!["stage foo.spec".to_string()]),
        );
        assert_eq!(payload["dry_run"], json!(true));
        assert_eq!(payload["plan"], json!(["stage foo.spec"]));
        assert_eq!(
            text,
            "project: home:alice package: foo\ndry_run: true\nstaged foo.spec in home:alice/foo\nstage foo.spec"
        );
    }

    fn wc_pr() -> WorkingCopy {
        WorkingCopy {
            root: PathBuf::from("/tmp/alice/foo"),
            project: "alice".to_string(),
            package: "foo".to_string(),
            apiurl: "https://api.opensuse.org".to_string(),
            backend: Backend::Git,
            base: Base::Git {
                head: "0123456789abcdef0123456789abcdef01234567".to_string(),
            },
            mtimes: Vec::new(),
            scmsync_url: None,
            scmsync_branch: None,
            pr_ref: Some("gitea:alice/foo#7".to_string()),
            pr_head_repo: Some("bob/foo".to_string()),
            pr_head_branch: Some("feature".to_string()),
        }
    }

    fn pr_reference() -> PullRequestRef {
        PullRequestRef::Gitea {
            owner: "alice".to_string(),
            repo: "foo".to_string(),
            number: 7,
        }
    }

    #[test]
    fn checkout_pr_result_live_carries_the_record() {
        let dir = PathBuf::from("/tmp");
        let wc = wc_pr();
        let target = dir.join("alice").join("foo");
        let (payload, text) = checkout_pr_result(
            &pr_reference(),
            "alice",
            "foo",
            &target,
            Some(&wc),
            false,
            None,
        );
        assert_eq!(payload["reference"], json!("gitea:alice/foo#7"));
        assert_eq!(payload["project"], json!("alice"));
        assert_eq!(payload["package"], json!("foo"));
        assert_eq!(payload["backend"], json!("git"));
        assert_eq!(
            payload["base_rev"],
            json!("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(payload["pr_head_repo"], json!("bob/foo"));
        assert_eq!(payload["pr_head_branch"], json!("feature"));
        assert_eq!(payload["dry_run"], json!(false));
        assert!(text.contains("pull request: gitea:alice/foo#7"));
        assert!(text.contains("dry_run: false"));
        assert!(text.contains(&format!(
            "checked out gitea:alice/foo#7 into {} (git base 0123456789abcdef0123456789abcdef01234567, head bob/foo@feature)",
            wc.root.display()
        )));
    }

    #[test]
    fn checkout_pr_result_dry_run_carries_the_target_and_the_plan() {
        let dir = PathBuf::from("/tmp");
        let target = dir.join("alice").join("foo");
        let target_text = target.display().to_string();
        let (payload, text) = checkout_pr_result(
            &pr_reference(),
            "alice",
            "foo",
            &target,
            None,
            true,
            Some(vec![format!(
                "[dry-run] would: check out gitea:alice/foo#7 into {target_text}"
            )]),
        );
        assert_eq!(payload["reference"], json!("gitea:alice/foo#7"));
        assert_eq!(payload["dir"], json!(target_text));
        assert_eq!(payload["dry_run"], json!(true));
        assert_eq!(
            payload["plan"],
            json!([format!(
                "[dry-run] would: check out gitea:alice/foo#7 into {target_text}"
            )])
        );
        assert!(text.contains(&format!(
            "dry-run: would check out gitea:alice/foo#7 into {target_text}"
        )));
    }

    #[test]
    fn checkout_pr_dry_run_prints_the_plan() {
        let dir = PathBuf::from("/tmp");
        // The separators are the platform's: the plan names the
        // target as the platform spells it.
        let target_text = dir.join("alice").join("foo").display().to_string();
        let dry_run = DryRun::new(true);
        let (payload, text) = checkout_pr_dry_run(&pr_reference(), &dir, &dry_run).unwrap();
        assert_eq!(payload["reference"], json!("gitea:alice/foo#7"));
        assert_eq!(payload["dry_run"], json!(true));
        assert_eq!(
            payload["plan"],
            json!([format!(
                "[dry-run] would: check out gitea:alice/foo#7 into {target_text}"
            )])
        );
        assert!(text.contains("pull request: gitea:alice/foo#7"));
        assert!(text.contains(&format!(
            "dry-run: would check out gitea:alice/foo#7 into {target_text}"
        )));
    }

    #[test]
    fn checkout_pr_with_refuses_an_obs_reference() {
        let http = FakeHttp::new();
        let obs = ObsClient::with_base_and_credentials(
            &http,
            "https://api.opensuse.org",
            Credentials::None,
        )
        .unwrap();
        let gitea = GiteaClient::with_base(
            &http,
            "https://src.opensuse.org",
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let err = checkout_pr_with(
            &obs,
            &gitea,
            &PullRequestRef::Obs(123),
            Path::new("/tmp"),
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(
            err.to_string().contains("is an OBS submit request"),
            "message: {err}"
        );
    }

    #[test]
    fn checkout_pr_refuses_an_obs_reference_before_any_resolution() {
        // The refusal fires before any config or credential
        // resolution: it is reachable with no config at all.
        let err = checkout_pr("obs:123", &Debug::disabled(), false, None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(
            err.to_string().contains("is an OBS submit request"),
            "message: {err}"
        );
    }

    #[test]
    fn checkout_pr_refuses_an_invalid_handle_before_any_resolution() {
        let err = checkout_pr("nonsense", &Debug::disabled(), false, None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("invalid pull-request handle"),
            "message: {err}"
        );
    }
}
