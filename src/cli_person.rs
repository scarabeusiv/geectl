//! Person lookups (`geectl person search`, `geectl person memberships`).
//!
//! The unified person search: one operation over the OBS
//! person-match and the Gitea user search. A read, always live:
//! `--live` is ignored, like the other reads. Thin over
//! `PersonClient` like the OBS groups are over `ObsClient`: the
//! flags mirror the library parameters, the JSON payload carries
//! the typed values, and the text renderer prints the same values
//! in a human-readable form.
//!
//! Credentials resolve per command, like the pull-request group:
//! the OBS arm resolves its credentials for the configured URL
//! from its instance alias, and the Gitea arm resolves its token
//! for the configured URL the same way
//! (the shared `cli_arms` resolution, the same per-URL shape
//! as the OBS arm) — a single-instance plain-token setup
//! behaves exactly as before. Both clients build before the
//! search runs, so a both-arms search fails closed on the first
//! missing credential — the same construction order as
//! `pull-request search` — while a scoped search never touches
//! the other arm.
//!
//! Coordinate header (design rule 1):
//! the text opens with one header line echoing the query
//! coordinates (`query: …`, plus `backend: …` when scoped).
//! Tables stay as designed; the header is the only addition.
//!
//! One result list, not two: the JSON payload carries a single
//! `results` array, each entry naming its `source` (`obs` or
//! `gitea`) and its `kind` (`project` or `user`), and the text
//! renders one table with SOURCE/KIND/NAME/DETAIL columns. A
//! scoped search returns only its arm's entries; with no
//! `--backend` both arms run, OBS first then Gitea.
//!
//! Documented omissions (not gaps): the unified table carries no
//! avatar URL (a URL, not an identifier) and no project
//! description (long free text — titles stay). The JSON payload
//! remains the complete record in every case.
//!
//! The memberships list (`geectl person memberships`) is OBS-only:
//! Gitea's repo listing carries no per-person role, so there is no
//! Gitea arm to run — the rows still carry their `source`, like the
//! search results, so an arm can join later. The roles come from
//! each item's meta, read after the search (see
//! `crate::membership`).

use crate::auth::Credentials;
use crate::debug::{strip_terminal_controls_marked, Debug};
use crate::error::{ErrorKind, GeectlError};
use crate::gitea::{GiteaClient, GiteaUser};
use crate::http::{HttpClient, Timeout, UreqClient};
use crate::membership::{Membership, MembershipClient, MembershipKind, MembershipsByPerson};
use crate::obs::{ObsClient, ProjectMatch};
use crate::person::{PersonBackend, PersonClient, PersonSearch, PersonSearchResult};
use clap::{Args, Subcommand};
use serde_json::{json, Value};

/// The `person` command group: the unified person search over
/// both backends, and the memberships list over OBS.
#[derive(Debug, Subcommand)]
pub enum PersonCommand {
    /// Search for a person: the OBS projects naming the login,
    /// and the Gitea users matching the keyword — one list of
    /// results, each naming its source. With no `--backend` both
    /// arms run, OBS first then Gitea.
    Search(SearchArgs),
    /// List the OBS projects and packages naming a login, each
    /// with the login's roles on it — one unified list, projects
    /// first. Filter with `--role` (repeatable) or `--kind`.
    Memberships(MembershipsArgs),
}

/// Arguments for `person search`.
#[derive(Debug, Args)]
pub struct SearchArgs {
    /// The query: an OBS login, a Gitea keyword.
    query: String,
    /// Only search this backend (`obs` or `gitea`). With no
    /// backend both arms run, OBS first then Gitea.
    #[arg(long, value_parser = ["obs", "gitea"])]
    backend: Option<String>,
}

/// Arguments for `person memberships`.
#[derive(Debug, Args)]
pub struct MembershipsArgs {
    /// The OBS login to list memberships for.
    login: String,
    /// Keep only rows where the login holds this role
    /// (`maintainer`, `bugowner`, `reviewer`, …); repeatable.
    #[arg(long)]
    role: Vec<String>,
    /// Keep only this kind (`project` or `package`). With no kind
    /// both kinds list, projects first.
    #[arg(long, value_parser = ["project", "package"])]
    kind: Option<String>,
}

/// Run a `person` command, returning the JSON payload and its text
/// rendering.
pub fn run_person(
    command: PersonCommand,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    // A read, always live: `--live` is ignored.
    let _ = live;
    match command {
        PersonCommand::Search(args) => {
            // The backend is parsed and the query validated
            // before any credential resolution, like the
            // pull-request group's search.
            let backend = match &args.backend {
                Some(backend) => Some(backend.parse::<PersonBackend>()?),
                None => None,
            };
            let query = PersonSearch {
                query: args.query.clone(),
                backend,
            };
            query.validate()?;
            match query.backend {
                Some(PersonBackend::Obs) => with_obs(debug, instance, |obs| {
                    search_with(&PersonClient::new(Some(obs), None), &query, &[])
                }),
                Some(PersonBackend::Gitea) => with_gitea(debug, instance, |gitea| {
                    search_with(&PersonClient::new(None, Some(gitea)), &query, &[])
                }),
                None => {
                    // Each arm builds lazily: an arm without
                    // credentials is skipped and the search runs
                    // on the other arm, instead of failing the
                    // whole search on the missing one. With
                    // neither arm the library fails closed naming
                    // the missing credentials.
                    let obs_http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
                    let gitea_http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
                    let mut skipped = Vec::new();
                    let obs = try_obs_client(&obs_http, debug, instance, &mut skipped)?;
                    let gitea = try_gitea_client(&gitea_http, debug, instance, &mut skipped)?;
                    search_with(
                        &PersonClient::new(obs.as_ref(), gitea.as_ref()),
                        &query,
                        &skipped,
                    )
                }
            }
        }
        PersonCommand::Memberships(args) => {
            // The kind is parsed and the query validated before
            // any credential resolution, like the search above.
            let kind = match &args.kind {
                Some(kind) => Some(kind.parse::<MembershipKind>()?),
                None => None,
            };
            let query = MembershipsByPerson {
                login: args.login.clone(),
                roles: args.role.clone(),
                kind,
            };
            query.validate()?;
            // OBS-only: Gitea's repo listing carries no per-person
            // role, so there is no Gitea arm — the library fails
            // closed without OBS credentials, like a scoped search
            // without its arm.
            with_obs(debug, instance, |obs| {
                memberships_with(&MembershipClient::new(Some(obs)), &query)
            })
        }
    }
}

/// Search for a person through the uniform client: the JSON
/// payload carries the query, the backend (`null` when both arms
/// run), and one `results` list — the OBS projects then the
/// Gitea users, each entry naming its source and kind (an arm
/// that did not run contributes nothing); the text is the header
/// plus the one unified table.
fn search_with(
    client: &PersonClient,
    query: &PersonSearch,
    skipped: &[PersonBackend],
) -> Result<(Value, String), GeectlError> {
    let result = client.search(query)?;
    let mut results: Vec<Value> = result.projects.iter().map(project_match_json).collect();
    results.extend(result.users.iter().map(gitea_user_json));
    let payload = json!({
        "query": query.query,
        "backend": query.backend.map(|backend| backend.as_str()),
        "results": results,
        "skipped": skipped
            .iter()
            .map(|backend| json!({
                "backend": backend.as_str(),
                "reason": skipped_arm_reason(*backend),
            }))
            .collect::<Vec<_>>(),
    });
    Ok((payload, render_search_text(query, &result, skipped)?))
}

/// List a login's memberships through the uniform client: the
/// JSON payload carries the login, the filters, and one `results`
/// list — the OBS projects then the OBS packages naming it, each
/// entry naming its source and kind with the login's roles; the
/// text is the header plus the one unified table.
fn memberships_with(
    client: &MembershipClient,
    query: &MembershipsByPerson,
) -> Result<(Value, String), GeectlError> {
    let rows = client.list(query)?;
    let payload = json!({
        "login": query.login,
        "roles": query.roles,
        "kind": query.kind.map(|kind| kind.as_str()),
        "results": rows.iter().map(membership_json).collect::<Vec<_>>(),
    });
    Ok((payload, render_memberships_text(query, &rows)?))
}

fn membership_json(row: &Membership) -> Value {
    json!({
        "source": "obs",
        "kind": row.kind.as_str(),
        "name": row.name,
        "project": row.project,
        "roles": row.roles,
        "title": row.title,
    })
}

/// The memberships text: the coordinate header, then one table
/// over the rows — SOURCE/KIND/NAME/ROLES, OBS projects first
/// then OBS packages. A package's NAME is `project/package`, so
/// its identity is complete in the one column; empty roles render
/// as `-`, like a missing title. A list that matched nothing
/// names the empty case once.
fn render_memberships_text(
    query: &MembershipsByPerson,
    rows: &[Membership],
) -> Result<String, GeectlError> {
    let mut header = format!("login: {}", query.login);
    if !query.roles.is_empty() {
        header.push_str(&format!(" role: {}", query.roles.join(",")));
    }
    if let Some(kind) = query.kind {
        header.push_str(&format!(" kind: {}", kind.as_str()));
    }
    if rows.is_empty() {
        return Ok(format!(
            "{header}\nno projects or packages name '{}'",
            query.login
        ));
    }
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    for row in rows {
        table_rows.push(vec![
            "obs".to_string(),
            row.kind.as_str().to_string(),
            membership_name(row),
            if row.roles.is_empty() {
                "-".to_string()
            } else {
                row.roles.join(", ")
            },
        ]);
    }
    Ok(with_header(
        &header,
        render_table(&["SOURCE", "KIND", "NAME", "ROLES"], &table_rows)?,
    ))
}

fn membership_name(row: &Membership) -> String {
    match &row.project {
        Some(project) => format!("{project}/{}", row.name),
        None => row.name.clone(),
    }
}

/// Build the OBS client from the effective config and the
/// environment credentials for the configured base URL (resolved
/// for the URL from its instance alias — see
/// `auth::resolve_obs_for_url`), wiring the debug sink through.
/// The client borrows the transport, so both live in this scope
/// and the caller runs inside it. Reads fail fast on a credential
/// resolution error.
fn with_obs<T>(
    debug: &Debug,
    instance: Option<&str>,
    f: impl FnOnce(&ObsClient) -> Result<T, GeectlError>,
) -> Result<T, GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let client = obs_client_from(&http, debug, instance)?;
    f(&client)
}

/// The OBS client build behind `with_obs`: the configured base
/// URL and its environment credentials.
fn obs_client_from<'a>(
    http: &'a UreqClient,
    debug: &Debug,
    instance: Option<&str>,
) -> Result<ObsClient<'a>, GeectlError> {
    let (base, _instances, resolve) = crate::cli_arms::obs_base_and_credentials(instance)?;
    let credentials = resolve?;
    Ok(ObsClient::with_base_and_credentials(http, &base, credentials)?.with_debug(debug.clone()))
}

/// Build the OBS client for an unscoped search, or `None` when
/// its credentials are not configured: the arm is skipped and
/// the search runs on the other arm. A resolution failure is
/// not "not configured" and still fails the search. With an
/// explicit `--instance` the skip does not apply: the flagged
/// account is the one asked for, so its client builds as usual
/// (with `Credentials::None` when the account has none, and the
/// library fails closed on the arm).
fn try_obs_client<'a>(
    http: &'a UreqClient,
    debug: &Debug,
    instance: Option<&str>,
    skipped: &mut Vec<PersonBackend>,
) -> Result<Option<ObsClient<'a>>, GeectlError> {
    let (base, _instances, resolve) = crate::cli_arms::obs_base_and_credentials(instance)?;
    let credentials = resolve?;
    if instance.is_none() && matches!(credentials, Credentials::None) {
        skipped.push(PersonBackend::Obs);
        return Ok(None);
    }
    Ok(Some(
        ObsClient::with_base_and_credentials(http, &base, credentials)?.with_debug(debug.clone()),
    ))
}

/// A `GiteaClient` for the configured Gitea instance: the `gitea`
/// group's one construction (see [`crate::cli_gitea::gitea_client`]).
/// Person reads are live reads, so construction fails closed
/// without a token, as it does for every live Gitea read.
fn gitea_client<'a>(
    http: &'a dyn HttpClient,
    debug: &Debug,
    instance: Option<&str>,
) -> Result<GiteaClient<'a>, GeectlError> {
    crate::cli_gitea::gitea_client(http, debug, instance, true)
}

/// Build the Gitea client for an unscoped search, or `None`
/// when no token is configured: the arm is skipped and the
/// search runs on the other arm. A resolution failure is not
/// "not configured" and still fails the search; with an
/// explicit `--instance` the skip does not apply.
fn try_gitea_client<'a>(
    http: &'a UreqClient,
    debug: &Debug,
    instance: Option<&str>,
    skipped: &mut Vec<PersonBackend>,
) -> Result<Option<GiteaClient<'a>>, GeectlError> {
    let (base, _instances, resolve) = crate::cli_arms::gitea_base_and_credentials(instance)?;
    let credentials = resolve?;
    if instance.is_none() && matches!(credentials, Credentials::None) {
        skipped.push(PersonBackend::Gitea);
        return Ok(None);
    }
    Ok(Some(
        GiteaClient::with_base(http, &base, credentials)
            .map(|client| client.with_debug(debug.clone()))?,
    ))
}

/// Why an unscoped search skipped an arm, for the payload and
/// the text note: the arm had no credentials configured. The
/// wording lives once in `crate::cli_arms::Arm`, shared with the
/// `pull-request` search, so the two `skipped` payloads cannot drift.
fn skipped_arm_reason(backend: PersonBackend) -> &'static str {
    crate::cli_arms::Arm::from(backend).skipped_reason()
}

/// Run `f` with a `GiteaClient` for the configured instance. The
/// client borrows the transport, so both live in this scope and
/// the caller runs inside it.
fn with_gitea<T>(
    debug: &Debug,
    instance: Option<&str>,
    f: impl FnOnce(&GiteaClient) -> Result<T, GeectlError>,
) -> Result<T, GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let client = gitea_client(&http, debug, instance)?;
    f(&client)
}

fn project_match_json(match_: &ProjectMatch) -> Value {
    json!({
        "source": "obs",
        "kind": "project",
        "name": match_.name,
        "title": match_.title,
        "description": match_.description,
    })
}

fn gitea_user_json(user: &GiteaUser) -> Value {
    json!({
        "source": "gitea",
        "kind": "user",
        "login": user.login,
        "full_name": user.full_name,
        "email": user.email,
    })
}

fn with_header(header: &str, text: String) -> String {
    format!("{header}\n{text}")
}

/// The search text: the coordinate header, then one table over
/// both arms' results — SOURCE/KIND/NAME/DETAIL, OBS projects
/// first then Gitea users. A scoped search shows only its arm's
/// entries; a search that matched nothing names the empty case
/// once, not once per arm. An arm skipped for missing credentials
/// is named in a trailing note.
fn render_search_text(
    query: &PersonSearch,
    result: &PersonSearchResult,
    skipped: &[PersonBackend],
) -> Result<String, GeectlError> {
    let mut header = format!("query: {}", query.query);
    if let Some(backend) = query.backend {
        header.push_str(&format!(" backend: {}", backend.as_str()));
    }
    let mut text = with_header(&header, render_results(query, result)?);
    for backend in skipped {
        text.push_str(&format!(
            "\nnote: skipped the {} arm: {}",
            backend.as_str(),
            skipped_arm_reason(*backend)
        ));
    }
    Ok(text)
}

fn render_results(
    query: &PersonSearch,
    result: &PersonSearchResult,
) -> Result<String, GeectlError> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    if query.backend.is_none() || query.backend == Some(PersonBackend::Obs) {
        for match_ in &result.projects {
            rows.push(vec![
                "obs".to_string(),
                "project".to_string(),
                match_.name.clone(),
                match_
                    .title
                    .as_deref()
                    .map(strip_terminal_controls_marked)
                    .unwrap_or_else(|| "-".to_string()),
            ]);
        }
    }
    if query.backend.is_none() || query.backend == Some(PersonBackend::Gitea) {
        for user in &result.users {
            rows.push(vec![
                "gitea".to_string(),
                "user".to_string(),
                user.login.clone(),
                user_detail(user),
            ]);
        }
    }
    if rows.is_empty() {
        return Ok(format!("no results matching '{}'", query.query));
    }
    render_table(&["SOURCE", "KIND", "NAME", "DETAIL"], &rows)
}

/// A user's detail: the full name, with the email in angle
/// brackets when present. Either part empty on its own renders
/// as the other; both empty render as `-`, like a missing title:
/// a blank cell would read as a missing column.
fn user_detail(user: &GiteaUser) -> String {
    let full_name = strip_terminal_controls_marked(&user.full_name);
    let email = strip_terminal_controls_marked(&user.email);
    match (full_name.is_empty(), email.is_empty()) {
        (true, true) => "-".to_string(),
        (false, true) => full_name,
        (true, false) => email,
        (false, false) => format!("{full_name} <{email}>"),
    }
}

/// A table with a header and space-aligned columns. A row with the
/// wrong cell count is an internal error: the table is built from
/// library shapes, so a mismatch is a caller bug, and the CLI
/// reports it instead of panicking — the same shape as the
/// pull-request group's `render_table`.
fn render_table(headers: &[&str], rows: &[Vec<String>]) -> Result<String, GeectlError> {
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| header.chars().count())
        .collect();
    for row in rows {
        if row.len() != headers.len() {
            return Err(GeectlError::new(
                ErrorKind::InternalError,
                format!(
                    "person search table row has {} cells, headers have {}",
                    row.len(),
                    headers.len()
                ),
            ));
        }
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let mut lines = vec![join_row(headers, &widths)];
    for row in rows {
        let cells: Vec<&str> = row.iter().map(String::as_str).collect();
        lines.push(join_row(&cells, &widths));
    }
    Ok(lines.join("\n"))
}

fn join_row(cells: &[&str], widths: &[usize]) -> String {
    cells
        .iter()
        .enumerate()
        .map(|(index, cell)| format!("{:<width$}", cell, width = widths[index]))
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obs::ProjectMatch;
    use clap::Parser;

    /// A minimal CLI for parsing `person` subcommands in tests.
    #[derive(Debug, Parser)]
    #[command(name = "geectl")]
    struct TestCli {
        #[command(subcommand)]
        command: PersonCommand,
    }

    fn parse(args: &[&str]) -> PersonCommand {
        TestCli::parse_from(args).command
    }

    fn project(name: &str, title: Option<&str>) -> ProjectMatch {
        ProjectMatch {
            name: name.to_string(),
            title: title.map(str::to_string),
            description: None,
        }
    }

    fn user(login: &str, full_name: &str, email: &str) -> GiteaUser {
        GiteaUser {
            login: login.to_string(),
            full_name: full_name.to_string(),
            email: email.to_string(),
        }
    }

    #[test]
    fn search_parses_query_positional() {
        let command = parse(&["geectl", "search", "alice"]);
        assert!(matches!(
            command,
            PersonCommand::Search(SearchArgs {
                query,
                backend: None
            }) if query == "alice"
        ));
    }

    #[test]
    fn search_parses_backend_flag() {
        let command = parse(&["geectl", "search", "alice", "--backend", "gitea"]);
        assert!(matches!(
            command,
            PersonCommand::Search(SearchArgs {
                query,
                backend: Some(backend)
            }) if query == "alice" && backend == "gitea"
        ));
    }

    #[test]
    fn search_rejects_an_unknown_backend() {
        let err = TestCli::try_parse_from(["geectl", "search", "alice", "--backend", "github"])
            .expect_err("an unknown backend must not parse");
        assert!(err.to_string().contains("invalid value 'github'"));
    }

    fn membership(
        kind: MembershipKind,
        name: &str,
        project: Option<&str>,
        roles: &[&str],
    ) -> Membership {
        Membership {
            kind,
            name: name.to_string(),
            project: project.map(str::to_string),
            roles: roles.iter().map(|role| role.to_string()).collect(),
            title: None,
        }
    }

    #[test]
    fn memberships_parses_login_positional() {
        let command = parse(&["geectl", "memberships", "alice"]);
        assert!(matches!(
            command,
            PersonCommand::Memberships(MembershipsArgs {
                login,
                role,
                kind: None
            }) if login == "alice" && role.is_empty()
        ));
    }

    #[test]
    fn memberships_parses_role_repeat_and_kind() {
        let command = parse(&[
            "geectl",
            "memberships",
            "alice",
            "--role",
            "maintainer",
            "--role",
            "bugowner",
            "--kind",
            "package",
        ]);
        assert!(matches!(
            command,
            PersonCommand::Memberships(MembershipsArgs {
                login,
                role,
                kind: Some(kind)
            }) if login == "alice"
                && role.iter().map(String::as_str).collect::<Vec<_>>()
                    == ["maintainer", "bugowner"]
                && kind == "package"
        ));
    }

    #[test]
    fn memberships_rejects_an_unknown_kind() {
        let err = TestCli::try_parse_from(["geectl", "memberships", "alice", "--kind", "repo"])
            .expect_err("an unknown kind must not parse");
        assert!(err.to_string().contains("invalid value 'repo'"));
    }

    #[test]
    fn memberships_text_renders_one_table_and_names_the_empty_case_once() {
        let query = MembershipsByPerson {
            login: "alice".to_string(),
            roles: vec!["maintainer".to_string()],
            kind: None,
        };
        let rows = vec![
            membership(
                MembershipKind::Project,
                "hardware",
                None,
                &["maintainer", "reviewer"],
            ),
            membership(
                MembershipKind::Package,
                "howdy",
                Some("hardware"),
                &["maintainer"],
            ),
        ];
        let text = render_memberships_text(&query, &rows)
            .expect("the locally built rows match the headers");
        let mut lines = text.lines();
        assert_eq!(
            lines.next().expect("a header line"),
            "login: alice role: maintainer"
        );
        let columns = lines.next().expect("a column header line");
        assert!(columns.contains("SOURCE"));
        assert!(columns.contains("KIND"));
        assert!(columns.contains("NAME"));
        assert!(columns.contains("ROLES"));
        let row = lines.next().expect("a project row line");
        assert!(row.contains("obs"));
        assert!(row.contains("project"));
        assert!(row.contains("hardware"));
        assert!(row.contains("maintainer, reviewer"));
        let row = lines.next().expect("a package row line");
        assert!(row.contains("obs"));
        assert!(row.contains("package"));
        assert!(row.contains("hardware/howdy"));
        assert!(row.contains("maintainer"));
        assert_eq!(lines.next(), None);
        assert_eq!(
            render_memberships_text(&query, &[]).expect("the empty case needs no table"),
            "login: alice role: maintainer\nno projects or packages name 'alice'"
        );
    }

    #[test]
    fn memberships_text_renders_a_dash_for_empty_roles() {
        let query = MembershipsByPerson {
            login: "alice".to_string(),
            roles: Vec::new(),
            kind: None,
        };
        let rows = vec![membership(MembershipKind::Project, "hardware", None, &[])];
        let text = render_memberships_text(&query, &rows)
            .expect("the locally built rows match the headers");
        let row = text.lines().nth(2).expect("a row line");
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            ["obs", "project", "hardware", "-"],
            "empty roles render as one dash, not blanks:\n{text}"
        );
    }

    #[test]
    fn membership_json_carries_the_typed_values() {
        let row = membership(
            MembershipKind::Package,
            "howdy",
            Some("hardware"),
            &["maintainer"],
        );
        let json = membership_json(&row);
        assert_eq!(json["source"], "obs");
        assert_eq!(json["kind"], "package");
        assert_eq!(json["name"], "howdy");
        assert_eq!(json["project"], "hardware");
        assert_eq!(json["roles"], json!(["maintainer"]));
    }

    #[test]
    fn search_text_renders_one_table_and_names_the_empty_case_once() {
        let query = PersonSearch {
            query: "alice".to_string(),
            backend: None,
        };
        let result = PersonSearchResult {
            projects: vec![project("devel:languages:python", Some("Python"))],
            users: vec![user("alice", "Alice", "alice@example.com")],
        };
        let text = render_search_text(&query, &result, &[])
            .expect("the locally built rows match the headers");
        let mut lines = text.lines();
        assert_eq!(lines.next().expect("a header line"), "query: alice");
        let columns = lines.next().expect("a column header line");
        assert!(columns.contains("SOURCE"));
        assert!(columns.contains("KIND"));
        assert!(columns.contains("NAME"));
        assert!(columns.contains("DETAIL"));
        let row = lines.next().expect("a project row line");
        assert!(row.contains("obs"));
        assert!(row.contains("project"));
        assert!(row.contains("devel:languages:python"));
        assert!(row.contains("Python"));
        let row = lines.next().expect("a user row line");
        assert!(row.contains("gitea"));
        assert!(row.contains("user"));
        assert!(row.contains("alice"));
        assert!(row.contains("Alice <alice@example.com>"));
        assert_eq!(lines.next(), None);
        let empty = PersonSearchResult::default();
        assert_eq!(
            render_search_text(&query, &empty, &[])
                .expect("the locally built rows match the headers"),
            "query: alice\nno results matching 'alice'"
        );
    }

    #[test]
    fn search_text_scoped_to_one_arm_shows_only_that_arms_entries() {
        let query = PersonSearch {
            query: "alice".to_string(),
            backend: Some(PersonBackend::Gitea),
        };
        let result = PersonSearchResult {
            projects: vec![project("devel:languages:python", Some("Python"))],
            users: vec![],
        };
        assert_eq!(
            render_search_text(&query, &result, &[])
                .expect("the locally built rows match the headers"),
            "query: alice backend: gitea\nno results matching 'alice'"
        );
    }

    #[test]
    fn search_text_renders_a_dash_for_empty_user_fields() {
        let query = PersonSearch {
            query: "alice".to_string(),
            backend: Some(PersonBackend::Gitea),
        };
        let result = PersonSearchResult {
            projects: vec![],
            users: vec![user("alice2", "", "")],
        };
        let text = render_search_text(&query, &result, &[])
            .expect("the locally built rows match the headers");
        let row = text.lines().nth(2).expect("a row line");
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            ["gitea", "user", "alice2", "-"],
            "empty full name and email render as one dash, not blanks:\n{text}"
        );
    }

    #[test]
    fn render_table_rejects_a_row_with_the_wrong_cell_count() {
        let err = render_table(&["NAME"], &[vec!["a".to_string(), "b".to_string()]])
            .expect_err("a row with two cells for one header must fail");
        assert!(matches!(err.kind(), ErrorKind::InternalError));
        assert!(err.to_string().contains("2 cells"));
    }

    #[test]
    fn match_json_carries_the_typed_values() {
        // The payload builders, not the client: the client search
        // is covered by the library tests and the integration
        // tests, which run the whole leaf.
        let project_json = project_match_json(&project("devel:languages:python", Some("Python")));
        assert_eq!(project_json["source"], "obs");
        assert_eq!(project_json["kind"], "project");
        assert_eq!(project_json["name"], "devel:languages:python");
        assert_eq!(project_json["title"], "Python");
        let user_json = gitea_user_json(&user("alice", "Alice", "alice@example.com"));
        assert_eq!(user_json["source"], "gitea");
        assert_eq!(user_json["kind"], "user");
        assert_eq!(user_json["login"], "alice");
        assert_eq!(user_json["full_name"], "Alice");
        assert_eq!(user_json["email"], "alice@example.com");
    }

    #[test]
    fn search_text_marks_stripped_terminal_controls_in_titles_and_users() {
        // Project titles and Gitea full names and emails reach the
        // terminal through the person search tables: escape
        // sequences, bells, and bidirectional marks are stripped,
        // leaving a marker where characters were removed, while a
        // name that is empty still renders as `-`. A name of only
        // removed characters renders as the marker itself.
        let query = PersonSearch {
            query: "alice".to_string(),
            backend: None,
        };
        let result = PersonSearchResult {
            projects: vec![project("devel:languages:python", Some("Py\u{1b}[2Jthon"))],
            users: vec![
                user("alice", "Al\u{7}ice\u{202e}", "alice@example.com"),
                user("bob", "\u{7}", ""),
            ],
        };
        let text = render_results(&query, &result).unwrap();
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(text.contains("Py…[2Jthon"), "text: {text}");
        assert!(text.contains("Al…ice…"), "text: {text}");
        assert!(text.contains("bob"), "text: {text}");
        let query = PersonSearch {
            query: "bob".to_string(),
            backend: Some(PersonBackend::Gitea),
        };
        let result = PersonSearchResult {
            projects: vec![],
            users: vec![user("bob", "\u{7}", "")],
        };
        let text = render_results(&query, &result).unwrap();
        assert!(text.contains("…"), "text: {text}");
    }
}
