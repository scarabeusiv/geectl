//! Memberships by person: the OBS projects and packages naming a
//! login, each with the login's roles — one unified list.
//!
//! The OBS search endpoints ([`ObsClient::search_projects_by_person`]
//! and [`ObsClient::search_packages_by_person`]) name the matches
//! but carry no roles: the role lives only in each item's meta, so
//! the list reads the meta of every match and keeps the login's
//! roles from it. The two searches run first, then the meta reads,
//! so a login with no matches costs two requests and nothing more.
//!
//! A meta read that 404s means the item vanished between the search
//! and the read, so that row is skipped, not failed: the list
//! reports what exists now. Any other meta failure fails the whole
//! list, like the searches do — an unexpected response is an error,
//! never a silently partial list.
//!
//! Ordering is projects first, then packages, each group sorted by
//! name (packages by project, then name): the search order is the
//! server's and not stable, so the list sorts for a deterministic
//! record. Roles keep meta document order, deduplicated.
//!
//! Gitea has no equivalent arm, and none is pretended: Gitea's repo
//! listing names repos owned by a user but carries no per-person
//! role on them, and there is no "repos where this person is a
//! maintainer" query to map. The rows still carry their `source`, so
//! the list keeps the backend-agnostic shape of the person search
//! and a Gitea arm can join it if one ever exists. The need driving
//! this list is OBS: freshcrab #119 needs the projects where the
//! authenticated user is a project-level maintainer, which the
//! role-less search cannot answer.
//!
//! Filters: `--role` keeps rows where any of the login's roles
//! matches any requested role (a caller filtering to
//! maintainer-only gets exactly that); `--kind` keeps one kind.
//! A row whose meta no longer names the login keeps its empty roles
//! and stays in the unfiltered list — the search matched it — and
//! drops out under any role filter.

use crate::auth::OBS_CREDENTIALS_HINT;
use crate::error::{ErrorKind, GeectlError};
use crate::obs::{ObsClient, PackageMatch, ProjectMatch};
use std::str::FromStr;

/// Which kind of item a membership row names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MembershipKind {
    /// An OBS project.
    Project,
    /// An OBS package, in a project.
    Package,
}

impl MembershipKind {
    /// The lowercase spelling of this kind, as it appears in JSON
    /// and in `--kind` filters.
    pub fn as_str(&self) -> &'static str {
        match self {
            MembershipKind::Project => "project",
            MembershipKind::Package => "package",
        }
    }
}

impl FromStr for MembershipKind {
    type Err = GeectlError;

    /// Parse the lowercase spelling (`project`, `package`).
    /// Anything else is an invalid input naming the kind.
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input {
            "project" => Ok(MembershipKind::Project),
            "package" => Ok(MembershipKind::Package),
            _ => Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("unknown membership kind: {input:?}"),
            )),
        }
    }
}

/// One membership row: an OBS project or package naming the login,
/// with the login's roles on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Membership {
    /// Whether the row names a project or a package.
    pub kind: MembershipKind,
    /// The project name, or the package name.
    pub name: String,
    /// The project the package lives in; `None` for projects.
    pub project: Option<String>,
    /// The login's roles on the item, in meta document order,
    /// deduplicated; empty when the meta no longer names the login.
    pub roles: Vec<String>,
    /// Title, when the match carries one.
    pub title: Option<String>,
}

/// A memberships query: the login and the filters on its rows.
#[derive(Debug, Clone, Default)]
pub struct MembershipsByPerson {
    /// The OBS login to list memberships for.
    pub login: String,
    /// Keep only rows where the login holds one of these roles;
    /// empty means no role filter.
    pub roles: Vec<String>,
    /// Keep only this kind; `None` means both kinds.
    pub kind: Option<MembershipKind>,
}

impl MembershipsByPerson {
    /// Check the query before any read runs: an empty login fails
    /// as invalid input whether or not credentials are configured,
    /// and so does an empty role. A quote in the login is not
    /// refused here — the OBS search refuses it (its XPath literal
    /// cannot hold one) — so the error names the arm that refused
    /// it.
    pub fn validate(&self) -> Result<(), GeectlError> {
        if self.login.is_empty() {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                "memberships login must not be empty",
            ));
        }
        if self.roles.iter().any(|role| role.is_empty()) {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                "memberships role must not be empty",
            ));
        }
        Ok(())
    }
}

/// The uniform memberships client: one interface over the OBS
/// client. The OBS arm is `None` when its credentials are not
/// configured, and a list without it fails closed naming the
/// missing credentials — the same arm rule as the person search.
pub struct MembershipClient<'a> {
    obs: Option<&'a ObsClient<'a>>,
}

impl<'a> MembershipClient<'a> {
    /// Build the uniform client from the OBS client. The arm may
    /// be `None` when its credentials are not configured.
    pub fn new(obs: Option<&'a ObsClient<'a>>) -> Self {
        MembershipClient { obs }
    }

    /// List the login's memberships: the OBS projects then the OBS
    /// packages naming it, each with its roles, filtered by the
    /// query and sorted projects-first by name. With no OBS arm the
    /// list fails closed naming the missing credentials.
    pub fn list(&self, query: &MembershipsByPerson) -> Result<Vec<Membership>, GeectlError> {
        query.validate()?;
        let Some(obs) = self.obs else {
            return Err(GeectlError::new(
                ErrorKind::ConfigError,
                format!(
                    "cannot list memberships for a person on OBS without OBS credentials {OBS_CREDENTIALS_HINT}"
                ),
            ));
        };
        let mut rows: Vec<Membership> = Vec::new();
        if query.kind.is_none() || query.kind == Some(MembershipKind::Project) {
            for match_ in obs.search_projects_by_person(&query.login)? {
                if let Some(row) = self.project_row(obs, &query.login, &match_)? {
                    rows.push(row);
                }
            }
        }
        if query.kind.is_none() || query.kind == Some(MembershipKind::Package) {
            for match_ in obs.search_packages_by_person(&query.login)? {
                if let Some(row) = self.package_row(obs, &query.login, &match_)? {
                    rows.push(row);
                }
            }
        }
        rows.sort_by(|a, b| (a.kind_rank(), a.sort_name()).cmp(&(b.kind_rank(), b.sort_name())));
        if !query.roles.is_empty() {
            rows.retain(|row| row.roles.iter().any(|role| query.roles.contains(role)));
        }
        Ok(rows)
    }

    /// One project row: the meta read supplies the login's roles.
    /// A 404 means the project vanished between the search and the
    /// read, so there is no row; any other failure fails the list.
    fn project_row(
        &self,
        obs: &ObsClient,
        login: &str,
        match_: &ProjectMatch,
    ) -> Result<Option<Membership>, GeectlError> {
        match obs.project_meta_authenticated(&match_.name) {
            Ok(meta) => Ok(Some(Membership {
                kind: MembershipKind::Project,
                name: match_.name.clone(),
                project: None,
                roles: roles_for(&meta.persons, login),
                title: match_.title.clone(),
            })),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// One package row: the meta read supplies the login's roles.
    /// A 404 means the package vanished between the search and the
    /// read, so there is no row; any other failure fails the list.
    fn package_row(
        &self,
        obs: &ObsClient,
        login: &str,
        match_: &PackageMatch,
    ) -> Result<Option<Membership>, GeectlError> {
        match obs.package_meta_authenticated(&match_.project, &match_.name) {
            Ok(meta) => Ok(Some(Membership {
                kind: MembershipKind::Package,
                name: match_.name.clone(),
                project: Some(match_.project.clone()),
                roles: roles_for(&meta.persons, login),
                title: match_.title.clone(),
            })),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }
}

/// The login's roles from a meta's persons, in meta document order,
/// deduplicated: the same login can hold several roles on one item,
/// and each is reported once.
fn roles_for(persons: &[crate::obs::NamedRole], login: &str) -> Vec<String> {
    let mut roles = Vec::new();
    for person in persons {
        if person.name == login && !roles.contains(&person.role) {
            roles.push(person.role.clone());
        }
    }
    roles
}

impl Membership {
    /// Sort rank: projects before packages.
    fn kind_rank(&self) -> u8 {
        match self.kind {
            MembershipKind::Project => 0,
            MembershipKind::Package => 1,
        }
    }

    /// Sort key within a kind: the name for projects, the
    /// project-then-name pair for packages.
    fn sort_name(&self) -> (String, String) {
        match &self.project {
            Some(project) => (project.clone(), self.name.clone()),
            None => (self.name.clone(), String::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpClient;
    use crate::obs::test_support::{basic_credentials, FakeHttp};

    const PROJECT_SEARCH_FIXTURE: &str = "<collection matches=\"2\">\
        <project name=\"hardware\">\
        <title>Hardware</title><description>Hardware packages</description>\
        </project>\
        <project name=\"devel:languages:python\">\
        <title>Python</title><description>Python packages</description>\
        </project>\
        </collection>";

    const PACKAGE_SEARCH_FIXTURE: &str = "<collection matches=\"1\">\
        <package name=\"howdy\" project=\"hardware\">\
        <title>Howdy</title><description>Howdy packages</description>\
        </package>\
        </collection>";

    const NO_MATCHES_FIXTURE: &str = "<collection matches=\"0\"></collection>";

    const HARDWARE_META_FIXTURE: &str = "<project name=\"hardware\">\
        <title>Hardware</title>\
        <person userid=\"alice\" role=\"maintainer\"/>\
        <person userid=\"alice\" role=\"reviewer\"/>\
        <person userid=\"bob\" role=\"maintainer\"/>\
        </project>";

    const PYTHON_META_FIXTURE: &str = "<project name=\"devel:languages:python\">\
        <title>Python</title>\
        <person userid=\"alice\" role=\"bugowner\"/>\
        </project>";

    const HOWDY_META_FIXTURE: &str = "<package name=\"howdy\" project=\"hardware\">\
        <title>Howdy</title>\
        <person userid=\"alice\" role=\"maintainer\"/>\
        </package>";

    fn obs_client<'a>(http: &'a dyn HttpClient) -> ObsClient<'a> {
        ObsClient::with_credentials(http, basic_credentials()).unwrap()
    }

    fn http_with_all() -> FakeHttp {
        FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/project?match=person%2F%40userid%3D%27alice%27",
                PROJECT_SEARCH_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=person%2F%40userid%3D%27alice%27",
                PACKAGE_SEARCH_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/source/hardware/_meta",
                HARDWARE_META_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/source/devel:languages:python/_meta",
                PYTHON_META_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/source/hardware/howdy/_meta",
                HOWDY_META_FIXTURE,
            )
    }

    fn query(login: &str) -> MembershipsByPerson {
        MembershipsByPerson {
            login: login.to_string(),
            roles: Vec::new(),
            kind: None,
        }
    }

    #[test]
    fn kind_spellings_round_trip() {
        assert_eq!(
            "project".parse::<MembershipKind>().unwrap(),
            MembershipKind::Project
        );
        assert_eq!(
            "package".parse::<MembershipKind>().unwrap(),
            MembershipKind::Package
        );
        assert_eq!(MembershipKind::Project.as_str(), "project");
        assert_eq!(MembershipKind::Package.as_str(), "package");
    }

    #[test]
    fn kind_rejects_unknown() {
        let err = "repo"
            .parse::<MembershipKind>()
            .expect_err("an unknown kind must not parse");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn validate_rejects_an_empty_login() {
        let err = query("")
            .validate()
            .expect_err("an empty login must not validate");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn validate_rejects_an_empty_role() {
        let mut query = query("alice");
        query.roles = vec!["".to_string()];
        let err = query
            .validate()
            .expect_err("an empty role must not validate");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn list_returns_projects_then_packages_with_roles() {
        let http = http_with_all();
        let obs = obs_client(&http);
        let client = MembershipClient::new(Some(&obs));
        let rows = client.list(&query("alice")).unwrap();
        assert_eq!(rows.len(), 3);
        // Projects first, sorted by name; the roles are the
        // login's only, in meta order, deduplicated.
        assert_eq!(rows[0].kind, MembershipKind::Project);
        assert_eq!(rows[0].name, "devel:languages:python");
        assert_eq!(rows[0].project, None);
        assert_eq!(rows[0].roles, vec!["bugowner"]);
        assert_eq!(rows[0].title.as_deref(), Some("Python"));
        assert_eq!(rows[1].kind, MembershipKind::Project);
        assert_eq!(rows[1].name, "hardware");
        assert_eq!(rows[1].roles, vec!["maintainer", "reviewer"]);
        assert_eq!(rows[2].kind, MembershipKind::Package);
        assert_eq!(rows[2].name, "howdy");
        assert_eq!(rows[2].project.as_deref(), Some("hardware"));
        assert_eq!(rows[2].roles, vec!["maintainer"]);
        // Exactly the two searches plus one meta read per match.
        assert_eq!(http.get_calls().len(), 5);
    }

    #[test]
    fn list_role_filter_keeps_matching_rows_only() {
        let http = http_with_all();
        let obs = obs_client(&http);
        let client = MembershipClient::new(Some(&obs));
        let mut query = query("alice");
        query.roles = vec!["maintainer".to_string()];
        let rows = client.list(&query).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "hardware");
        assert_eq!(rows[1].name, "howdy");
    }

    #[test]
    fn list_kind_filter_keeps_one_kind() {
        let http = http_with_all();
        let obs = obs_client(&http);
        let client = MembershipClient::new(Some(&obs));
        let mut query = query("alice");
        query.kind = Some(MembershipKind::Package);
        let rows = client.list(&query).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, MembershipKind::Package);
        assert_eq!(rows[0].name, "howdy");
        // The kind filter skips the project search entirely.
        assert!(http
            .get_calls()
            .iter()
            .all(|call| !call.0.contains("/search/project")));
    }

    #[test]
    fn list_skips_a_row_whose_meta_404s() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/project?match=person%2F%40userid%3D%27alice%27",
                PROJECT_SEARCH_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=person%2F%40userid%3D%27alice%27",
                PACKAGE_SEARCH_FIXTURE,
            )
            .with_get_error(
                "https://api.opensuse.org/source/hardware/_meta",
                ErrorKind::NotFound,
            )
            .with_get(
                "https://api.opensuse.org/source/devel:languages:python/_meta",
                PYTHON_META_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/source/hardware/howdy/_meta",
                HOWDY_META_FIXTURE,
            );
        let obs = obs_client(&http);
        let client = MembershipClient::new(Some(&obs));
        let rows = client.list(&query("alice")).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "devel:languages:python");
        assert_eq!(rows[1].name, "howdy");
    }

    #[test]
    fn list_fails_when_a_meta_read_fails() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/project?match=person%2F%40userid%3D%27alice%27",
                PROJECT_SEARCH_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=person%2F%40userid%3D%27alice%27",
                PACKAGE_SEARCH_FIXTURE,
            )
            .with_get_error(
                "https://api.opensuse.org/source/hardware/_meta",
                ErrorKind::ServerError,
            );
        let obs = obs_client(&http);
        let client = MembershipClient::new(Some(&obs));
        let err = client
            .list(&query("alice"))
            .expect_err("a failing meta read must fail the list");
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn list_with_no_matches_returns_empty_without_meta_reads() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/project?match=person%2F%40userid%3D%27alice%27",
                NO_MATCHES_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=person%2F%40userid%3D%27alice%27",
                NO_MATCHES_FIXTURE,
            );
        let obs = obs_client(&http);
        let client = MembershipClient::new(Some(&obs));
        let rows = client.list(&query("alice")).unwrap();
        assert!(rows.is_empty());
        assert_eq!(http.get_calls().len(), 2);
    }

    #[test]
    fn list_without_an_obs_arm_fails_closed() {
        let client = MembershipClient::new(None);
        let err = client
            .list(&query("alice"))
            .expect_err("a list without credentials must fail closed");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
    }

    #[test]
    fn list_keeps_a_row_whose_meta_no_longer_names_the_login() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/project?match=person%2F%40userid%3D%27alice%27",
                PROJECT_SEARCH_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=person%2F%40userid%3D%27alice%27",
                NO_MATCHES_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/source/hardware/_meta",
                "<project name=\"hardware\"><title>Hardware</title>\
                <person userid=\"bob\" role=\"maintainer\"/></project>",
            )
            .with_get(
                "https://api.opensuse.org/source/devel:languages:python/_meta",
                PYTHON_META_FIXTURE,
            );
        let obs = obs_client(&http);
        let client = MembershipClient::new(Some(&obs));
        let rows = client.list(&query("alice")).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "devel:languages:python");
        assert_eq!(rows[1].name, "hardware");
        assert!(rows[1].roles.is_empty());
        // …but a role filter drops the empty row.
        let mut filtered = query("alice");
        filtered.roles = vec!["maintainer".to_string()];
        let rows = client.list(&filtered).unwrap();
        assert!(rows.is_empty());
    }
}
