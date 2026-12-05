# geectl CLI usage

The command reference for the geectl binary: one subcommand per
operation, grouped under a top-level noun (`remote`, `request`,
`branch`, `build`, `local-build`, `maintenance`, `service`, `gitea`, `pull-request`, `person`, `meta`, `changelog`, `prjconf`), plus `version`
and `config`, plus the thirteen working-copy leaves (`checkout`, `checkout-pr`, `update`,
`status`, `diff`, `add`, `rm`, `addremove`, `commit`, `pull`,
`resolve`, `push`, `adopt`) that operate on the checkout in the current directory.
The reference below lists every command with what it does
and its key flags. The binary's `--help` is the source of
truth for the full text: run `geectl --help` or
`geectl <group> --help` for it.

## Invocation shape

```sh
geectl [--format json|text] [--debug] [--debug-body] [--live] [--instance <ALIAS>] <group> <command> [args] [flags]
```

Required coordinates are positionals where the leaf takes them; the build group orders them project, package, repository, arch. Branch and maintenance take coordinates as long flags. The exact order per leaf is in its `--help` output. Everything else is a named long flag. Group/leaf options take long flags only, apart from clap's built-in `-h`/`-V`, the four `-m` flags (`commit -m`, `request accept -m`, `pull-request merge -m`, `changelog generate -m`), and `local-build build -k`/`-p`. Each command has a single name.

`--format` selects the stdout payload: `json` (default — the format agents parse) or `text` (a human rendering of the same data). The same invocation produces the same bytes in every context. A persistent default comes from `GEECTL_FORMAT`, else the `format` key in the config file; `--format` wins over both. Agent invocations pass `--format json` explicitly.

`--debug` prints human-readable diagnostic lines on stderr (HTTP attempts, retries, library decisions); `GEECTL_DEBUG=1` enables it without the flag. `--debug-body` additionally prints request and response bodies (capped, redacted, header-free). Debug leaves stdout alone.

Mutations are dry-run by default: without `--live` only the plan is printed (on stderr as it is recorded, and in the payload as `dry_run: true` with a `plan`). Pass the global `--live` to perform the mutation.

`remote set-project-meta` in dry-run validates no repositories: it performs no fetch and reads every carried repository as pre-existing; `--live` validates only the repositories it changes.

`request file-delete` deletes a whole project only with `--whole-project`: omitting `--package` and `--repository` without it refuses.

Errors go to stderr in the selected format (JSON payload, or `error:` + `remediation:` lines in text mode) with the error kind's exit code. A parse error stays JSON.

Text renderings open with one header line echoing the query coordinates (`project: … package: … …`); tables follow as designed. Content commands (`remote cat`, `remote revision-patch`, `remote project-diff`, `remote diff-packages`, `build build-log`, `request diff`, `gitea branch-head`, `gitea raw-file`) render verbatim, opening with the content — the coordinates live in the JSON payload. Two renderings open with the content directly too: `remote list-projects` (the query names the instance only) and the request action texts (one-line outcome summaries; the plan is on stderr and in the payload).

### Credentials in dry-run

Credentials are stored per instance, named by an alias: the config
file names each instance once in an `[instances]` table mapping
alias to URL, and the credential variables use the alias uppercased:

```toml
[instances]
example = "https://api.opensuse.org"
local = "http://127.0.0.1:3001"
```

```sh
GEECTL_OBS_USERNAME_EXAMPLE=... GEECTL_OBS_PASSWORD_EXAMPLE=...
GEECTL_OBS_USERNAME_LOCAL=... GEECTL_OBS_PASSWORD_FILE_LOCAL=/run/secrets/local-password
GEECTL_OBS_APIKEY_EXAMPLE=...   # a token instead of the pair
```

A one-time migration from osc: `geectl config import-oscrc` reads `~/.config/osc/oscrc` once, on explicit request, and writes only the alias to apiurl mappings into `[instances]` — every section carrying a username, one named instance each; geectl never reads oscrc at runtime and never stores the password — set `GEECTL_OBS_PASSWORD_<ALIAS>` yourself. `--apiurl` imports just one section; `--alias` names the instance (only with `--apiurl` or a single importable section), defaulting to the section's `aliases` entry, else the apiurl host. Without `--oscrc` the file is `$XDG_CONFIG_HOME/osc/oscrc`, else `~/.config/osc/oscrc`, else the legacy `~/.oscrc`.

The plain `GEECTL_OBS_APIKEY` (or `..._APIKEY_FILE`) or
`GEECTL_OBS_USERNAME` / `GEECTL_OBS_PASSWORD` (or
`..._PASSWORD_FILE`) apply to the configured instance; a call to
another instance resolves the alias whose configured URL matches
it (same scheme, host, and effective port — `https://host` and
`https://host:443` resolve to one instance; `http://host:3000` and
`https://host:3000` resolve to two) and uses that alias's variables. A
call to another instance with zero configured credentials
fails naming what to set — the alias variables for a matching
alias, the `[instances]` entry to add otherwise — and
the configured instance's credentials stay with it.
`branch copy-package --to-api-url` resolves the target's
credentials this way.

`--instance <alias>` selects the OBS instance for one call: the
flagged alias's URL replaces the configured URL, ahead of the
`GEECTL_OBS_URL` environment variable and any working-copy state,
and credentials resolve only from the flagged alias's own variables.
A call with the flag and no credentials for that alias fails naming
the variables to set — unless nothing is configured for any scope at
all and the call would discard its credentials, in which case it
proceeds with none (see below). That is the absent case: a
half-configured pair for the alias is a configuration error at
resolution when no token is set for the alias, while resolution
for a URL returns none for absent
credentials — only an operation that needs them fails closed. The
Gitea host is unaffected, but the account
every Gitea call uses is selected the same way: with the flag, the
call authenticates with the flagged alias's
`GEECTL_GITEA_TOKEN_<ALIAS>` only.

The same rule applies to Gitea: `GEECTL_GITEA_TOKEN_<ALIAS>` (or
`GEECTL_GITEA_TOKEN_FILE_<ALIAS>`) for the instance named in
`[instances]`, e.g. `GEECTL_GITEA_TOKEN_LIVE` for an instance named
`live`; the plain `GEECTL_GITEA_TOKEN` (or
`GEECTL_GITEA_TOKEN_FILE`) applies to the configured Gitea URL only.

Credentials resolve once per call, from one environment snapshot.
A half-configured pair (username only, or password only) with no
token set for the same instance, or a malformed value — a malformed
Basic value only when no token is set — fails fast with a
configuration error before any work, in dry-run too — a dry
run previews a live run, so it fails on the credentials the
live run would fail on. A token takes precedence over a Basic
pair for the same instance: both set resolve to the token, and
a 401 on the token fails closed instead of falling back to the
password. Absent is not misconfigured: a call
that would discard its credentials — a dry-run plan for a
mutation that only plans, or a public read (one that runs
credential-free per docs/architecture.md) — skips the strict
resolve when nothing is configured for any scope at all and
proceeds with none. Any other read always resolves strictly, in
dry-run too: it executes immediately, so it needs its
credentials to run. When anything is configured anywhere,
the strict resolve runs: a missing credential for the flagged
alias fails closed naming the alias's variables. A live
mutation always resolves strictly. An operation that needs
credentials fails closed without them — a read, a live
mutation, `try-change-state` (which reads the request first),
`request accept`'s cleanup leg (which reads the request
first), a filing (which verifies the target's recorded devel
first — except an unflagged non-Factory dry-run without credentials,
which plans with a note instead (a flagged --instance with nothing configured fails closed), and a home/branch source
to a non-Factory target, which files without verification —
and, for a non-Factory target, the Factory record too, which
must name the target as the package's devel).
What needs credentials is a property of the
operation, not of the mode: the public reads (see
Credentials in `docs/architecture.md`) run credential-free,
and a dry-run plan step that needs credentials and has none
reports the skip in the plan payload, not only on the debug
channel. The same rule applies to the Gitea token: a
half-configured or malformed token fails fast in dry-run
too, while a missing token plans without one in dry-run (a
planning client, public reads only) and fails closed live.

### `.env` file

A `.env` file in the working directory supplies `GEECTL_*` variables
without exporting them, when the run opts in with `GEECTL_DOTENV=1` in
the real process environment: geectl loads it at startup and merges it into
the environment snapshot, with a real environment variable winning
over the same key in the file. Only `GEECTL_*` keys are honoured. A
key starting with `GEEC` that fails the `GEECTL_*` shape, or a
`GEECTL_*` key carrying anything outside ASCII letters, digits, or `_` after
the prefix, is a typo for a geectl variable and fails as a config
error. The syntax is minimal —
`KEY=value`, `#` comments, blank lines, an optional `export` prefix
followed by whitespace (a key glued to `export` is malformed), and optional single or double quotes — values stay literal, one line each. A line with no `=` is ignored unless it names a `GEECTL_*` key (or a near-miss typo for one). A duplicate key keeps
its last value, and quoted values are literal inside the quotes. The file must be a regular file, at most 64 KiB, and
readable only by its owner (`chmod 600`) on Unix — on non-Unix the
mode goes unchecked, and the opt-in is the guard there. A missing
file is fine, and so is a file with zero `GEECTL_*` keys,
whatever its mode or syntax — but an unreadable, malformed, or
group/other-readable file that carries `GEECTL_*` keys fails at
startup as a config error naming the file (and the line, for a
malformed line) only. `--version` and `--help` print and
exit before the file is loaded, so they ignore it. `--debug`
reports a `.env`
load; the values stay in the file. Values from the file report their
source as `environment` in `config show`. The load covers the working
directory's `.env` only.

## Top level

- `geectl remote` — OBS only. Remote reads and mutations: inspect what the distribution holds, and change it.
- `geectl request` — OBS only. Read and act on OBS submit requests, and file new ones.
- `geectl branch` — OBS only. Branch, copy, and link packages.
- `geectl build` — OBS only. Build-status commands: results, logs, histories, binaries, buildconfig.
- `geectl check` — OBS only. Pre-submit checks: the install-conflict file-list diff over built packages, and the Source:/Patch: cross-check against committed files.
- `geectl local-build` — Local builds in the podman build vertical: build a package, run its `_service` services, the precommit gate, `spec-cleaner`, wipe a build root, prune the cache, manage the daily periodic cleanup, enter the preserved build root, and read the log of the last local build.
- `geectl maintenance` — Maintenance operations: maintained-instances listing, maintenance branching (one operation for both forges), and maintenance submission (one operation for both forges).
- `geectl service` — OBS only. Service reads and trigger: list a package's services, their run state, and trigger a server-side run.
- `geectl gitea` — Gitea operations: repository and branch reads and mutations on the configured instance.
- `geectl pull-request` — Read and act on pull requests: OBS submit requests and Gitea pull requests as one surface.
- `geectl person` — Search for a person: the OBS projects naming the login and the Gitea users matching the keyword, as one operation.
- `geectl meta` — Set the meta of an OBS project, an OBS package, or a Gitea repository as one operation: the target selects the backend.
- `geectl changelog` — Validate and generate `.changes` entries in a package directory, pre-file, and print the resolved entry author.
- `geectl prjconf` — OBS only. Read, validate and clean a project's prjconf.
- `geectl version` — Print version information as the result payload.
- `geectl config` — Inspect or initialise the config file.
- `geectl config show` — Show the effective config: endpoint URLs with their source, the changelog identity with its source (`config`, `env`, `obs`, `git`, `obs (unresolved)`, `env (unresolved)`, `obs (error)`, or `none`), and credential status (never a secret value). `--resolve-identity` resolves the OBS identity over the network too, like `changelog generate` does; without it the OBS level reports `obs (unresolved)` when the OBS account might still identify the author.
- `geectl config init` — Write the config template (endpoints only); refuses if the file already exists.
- `geectl config import-oscrc` — Import instance mappings from an oscrc file (one-time migration); dry-run is the default, `--live` writes the config.

## `remote` — inspection and mutations

- `geectl remote cat <PROJECT> <PACKAGE> <FILE>` — Print a source file to standard output; key flags: --rev <REV>
- `geectl remote download --output <OUTPUT> <PROJECT> <PACKAGE> <FILE>` — Download a source file to a local path; key flags: --rev <REV>
- `geectl remote list-files <PROJECT> <PACKAGE>` — List the files of a package; key flags: --rev <REV>, --include-deleted
- `geectl remote list-packages <PROJECT>` — List the packages of a project.
- `geectl remote list-projects` — List the top-level projects on the instance.
- `geectl remote list-staging-projects <PROJECT>` — List the staging projects of a workflow project; key flags: --no-requests, --no-status
- `geectl remote staging-project <PROJECT> <NAME>` — Show one staging project of a workflow project; key flags: --no-requests, --no-status
- `geectl remote package-log <PROJECT> <PACKAGE>` — Show the commit history of a package; key flags: --range <RANGE>, --limit <LIMIT>
- `geectl remote revision-patch <PROJECT> <PACKAGE> <REV>` — Show the per-file diff of one revision against the previous one.
- `geectl remote project-meta <PROJECT>` — Show a project's meta (title, description, persons, repositories).
- `geectl remote set-project-meta <PROJECT>` — Set a project's meta, field by field or whole from a file; key flags: --from-file <FROM_FILE>, --title <TITLE>, --description <DESCRIPTION>, --devel-project <DEVEL_PROJECT>, --add-person <ADD_PERSON>, --remove-person <REMOVE_PERSON>; not covered by the devel-project write guard: project-scoped, no package to resolve a devel mapping from
- `geectl remote package-meta <PROJECT> <PACKAGE>` — Show a package's meta (title, description, persons, devel project); reads the authenticated route when credentials are configured, the public route otherwise.
- `geectl remote package-scmsync <PROJECT> <PACKAGE>` — Show whether a package is git-backed and, when it is, the scmsync URL it syncs from with the repo and branch it tracks; reads the authenticated route when credentials are configured, the public route otherwise.
- `geectl remote convert-to-gitea <PROJECT> <PACKAGE>` — Convert an existing OBS package to a git-backed (Gitea) package: create the repo, push the package source to it, and wire the package scmsync to it; key flags: --repo <REPO>, --org <ORG>, --branch <BRANCH>, --description <DESCRIPTION>, --private, --gitea-instance <GITEA_INSTANCE>, --force; refuses already git-backed or linked packages, and waits for the OBS side to sync the pushed head. Prefer --org for shared devel git source: an org repo has more than one owner who can unblock it, while a repo under one account has a single owner. With --org the conversion first checks the org exists and the caller is an org owner, then copies the package's OBS maintainers into a `<repo>-maintainers` team with write access to the repo (pass --force to confirm the grant); a maintainer with no Gitea account refuses the conversion listing every unmapped name. A same-named team is reused only when it grants exactly write on the repo code — no access to every org repo, no repo creation, no admin or owner, and no read, admin or owner grant on any other permission unit — and holds no members outside the package's maintainers; either refuses naming the team.
- `geectl remote set-package-meta <PROJECT> <PACKAGE>` — Set a package's meta, field by field or whole from a file; key flags: --from-file <FROM_FILE>, --title <TITLE>, --description <DESCRIPTION>, --devel-project <DEVEL_PROJECT>, --devel-package <DEVEL_PACKAGE>, --add-person <ADD_PERSON>, --remove-person <REMOVE_PERSON>, --force; with `GEECTL_GUARD_DEVEL_WRITES=1` refuses a devel-project target unless `--force`, exit 43
- `geectl remote update-package-meta-from-spec <PROJECT> <PACKAGE>` — Update a package's meta from its spec file; key flags: --spec <SPEC>, --force; with `GEECTL_GUARD_DEVEL_WRITES=1` refuses a devel-project target unless `--force`, exit 43
- `geectl remote search-packages [TERM]` — Search packages by name; key flags: --exact, --devel-project <DEVEL_PROJECT>
- `geectl remote devel-packages <DEVEL_PROJECT>` — List the packages a devel project develops, as Factory's devel mapping records them.
- `geectl remote search-projects <TERM>` — Search projects by name; key flags: --exact
- `geectl remote search-projects-by-person <USERID>` — Search projects by a person's login: every project whose meta names the login in a role.
- `geectl remote search-packages-by-person <USERID>` — Search packages by a person's login: every package whose meta names the login in a role.
- `geectl remote count-scmsync-projects <URL_PREFIX>` — Count the projects syncing from a git URL prefix.
- `geectl remote list-scmsync-projects <URL_PREFIX>` — List the projects syncing from a git URL prefix; key flags: --limit <LIMIT>, --offset <OFFSET>
- `geectl remote owners <PROJECT> <PACKAGE>` — Show the owners of a package (project/package scope); key flags: --verbose (the verbose form omits the role)
- `geectl remote owners-for-binary <BINARY>` — Show the owners of a binary package; key flags: --verbose
- `geectl remote owners-for-package <PACKAGE>` — Show the owners of a package by name alone, in the owner root projects; key flags: --verbose
- `geectl remote maintainers <PROJECT> <PACKAGE>` — Show the maintainers of a package.
- `geectl remote maintainers-union <PROJECT> <PACKAGE>` — Show the maintainers of a package from both indexes at once: the OBS owners filtered to role `maintainer`, and the git `_maintainership.json` entry for the package in the repo holding its maintainership (the project repo when the project syncs from one repo, else the package's own repo).
- `geectl remote whois [LOGIN]` — Show a user's full name, email, and account state (also available as `remote whoami`): any login is accepted, or the authenticated user with no login.
- `geectl remote group-members <GROUP>` — List the members of a group: the logins of its members, in server order. The membership read a consumer uses to prove the acting identity holds a group-asked review.
- `geectl remote link-target <PROJECT> <PACKAGE>` — Show the link target of a package, when it is a link.
- `geectl remote expand-link <PROJECT> <PACKAGE>` — Expand a link three ways against its baserev: the merged file listing OBS holds for the package; key flags: --rev <REV>
- `geectl remote project-diff <OLD> <NEW>` — Diff two projects, package by package; key flags: --include <INCLUDE>, --exclude <EXCLUDE>, --annotate-requests
- `geectl remote diff-packages <OLD_PROJECT> <OLD_PACKAGE> <NEW_PROJECT> <NEW_PACKAGE>` — Diff two packages, file by file.
- `geectl remote devel-project <PACKAGE>` — Show the devel project and devel package of a package, when it has one; key flags: --target-project <TARGET_PROJECT>
- `geectl remote versions <PACKAGE>` — Show the package's version in every still-supported product. A macro `Version:` (such as `%{version}`) is reported literally: the leaf reads the spec text without expanding macros.
- `geectl remote repo-add --arch <ARCH> --path <PATH> <PROJECT> <NAME>` — Add a repository to a project; key flags: --disable-publish
- `geectl remote repo-remove <PROJECT> <NAME>` — Remove a repository from a project.
- `geectl remote repo-disable <PROJECT> <PACKAGE> <NAME>` — Disable a repository for one package's builds; the repository stays in the project and every other package is unaffected; key flags: --force
- `geectl remote repo-enable <PROJECT> <PACKAGE> <NAME>` — Re-enable a repository for one package's builds; key flags: --force
- `geectl remote upload-file --from <FROM> <PROJECT> <PACKAGE> <FILE>` — Upload a file into a package; key flags: --binary, --force; refuses a maintained-product target, exit 40; with `GEECTL_GUARD_DEVEL_WRITES=1` refuses a devel-project target unless `--force`, exit 43
- `geectl remote create-project --title <TITLE> --description <DESCRIPTION> <PROJECT>` — Create a project.
- `geectl remote create-package --title <TITLE> --description <DESCRIPTION> <PROJECT> <PACKAGE>` — Create a package; key flags: --scmsync <SCMSYNC>, --force
- `geectl remote create-token --operation <OPERATION>` — Create an operation-scoped trigger token for the authenticated user; key flags: --project <PROJECT>, --package <PACKAGE>, --description <DESCRIPTION>, --scm-token <TOKEN>; without --scm-token the SCM token comes from GEECTL_SCM_TOKEN (or GEECTL_SCM_TOKEN_FILE), which keeps it out of ps and shell history
- `geectl remote list-tokens` — List the authenticated user's operation-scoped tokens.
- `geectl remote delete-token <ID>` — Delete one of the authenticated user's operation-scoped tokens, by id.
- `geectl remote delete-package <PROJECT> <PACKAGE>` — Delete a package; key flags: --force, --comment <COMMENT>; not covered by the devel-project write guard; refuses a package that is the devel package of another package, with or without --force
- `geectl remote delete-link <PROJECT> <PACKAGE>` — Delete a `_link` file from a package; not covered by the devel-project write guard.
- `geectl remote delete-file <PROJECT> <PACKAGE> <FILE>` — Delete a file from a package; key flags: --force; with `GEECTL_GUARD_DEVEL_WRITES=1` refuses a devel-project target unless `--force`, exit 43. The delete is not idempotent: deleting a file that is already gone is refused by the server (NotFound). The server records the delete with the fixed comment `removed <file>`; there is no `--comment` option, unlike `delete-package` — the asymmetry is intentional.
- `geectl remote delete-project <PROJECT>` — Delete a project; key flags: --recursive, --force, --comment <COMMENT>
- `geectl remote undelete-package <PROJECT> <PACKAGE>` — Restore a deleted package; key flags: --force; with `GEECTL_GUARD_DEVEL_WRITES=1` refuses a devel-project target unless `--force`, exit 43.
- `geectl remote undelete-project <PROJECT>` — Restore a deleted project; not covered by the devel-project write guard: project-scoped, no package to resolve a devel mapping from.
- `geectl remote aggregate-package <SOURCE_PROJECT> <SOURCE_PACKAGE> <TARGET_PROJECT> <TARGET_PACKAGE>` — Aggregate a package's binaries into another package; key flags: --repository-map <REPOSITORY_MAP>, --no-sources, --disable-publish
- `geectl remote release-package <PROJECT> <PACKAGE>` — Release a package's sources and binaries; key flags: --repository <REPOSITORY>, --arch <ARCH>, --target-project <TARGET_PROJECT>, --target-repository <TARGET_REPOSITORY>, --set-release <SET_RELEASE>, --no-delay
- `geectl remote release-project <PROJECT>` — Release a whole project's sources and binaries; key flags: --repository <REPOSITORY>, --arch <ARCH>, --target-project <TARGET_PROJECT>, --target-repository <TARGET_REPOSITORY>, --set-release <SET_RELEASE>, --no-delay
- `geectl remote lock <PROJECT> [PACKAGE]` — Lock a project or a package; key flags: --comment <COMMENT>
- `geectl remote unlock <PROJECT> [PACKAGE] --comment <COMMENT>` — Unlock a project or a package
- `geectl remote add-channels <PROJECT> [PACKAGE]` — Add the channels defined for a project or a package; key flags: --enable-all, --skip-disabled
- `geectl remote add-containers <PROJECT> <PACKAGE>` — Add the maintained containers for a package; key flags: --extend-package-names

## `request` — submit requests

- `geectl request show <ID>` — Show one submit request: source/target/message, reviews, history, and the source-staleness report (payload + text, with the refile command when a stale source has a refile path).
- `geectl request log <ID>` — Show one submit request's history: creation, then each state change.
- `geectl request search` — List the submit requests matching the filters: a typed search; key flags: --creator <CREATOR>, --reviewer <REVIEWER>, --state <STATE>, --project <PROJECT>, --package <PACKAGE>, --type <TYPES>, --since <SINCE>, --limit <LIMIT>
- `geectl request list` — Deprecated: use `request search`. List submit requests: the same search, with the states still awaiting action (new, review) as the default; key flags: --project <PROJECT>, --package <PACKAGE>, --state <STATE>, --since <SINCE>, --limit <LIMIT>
- `geectl request forward-check [PACKAGES]` — Check whether a devel package's current sources are already on their way to openSUSE:Factory, and who may forward them: one verdict per package, from the open forwards, the Factory copy and the maintainer roles. A forward is filed only on DUE, or on MINE-DECLINED once the decline is fixed; key flags: --mine, --batch <BATCH>, --since <SINCE>, --user <USER>
- `geectl request diff <ID>` — Show the diff of a submit request: the unified diff, or the request XML with the diff injected with `--xml` (the OBS-only escape hatch); key flags: --xml
- `geectl request list-comments <ID>` — List the comments on a submit request, in id order; a comment on a diff carries its target, file, and line.
- `geectl request accept <ID>` — Accept a submit request, with a comment as the message left with the accept. An accepted request is forwarded to its link parent unless `--no-forward` is given; a target without a link forwards to openSUSE:Factory when the Factory package records it as its devel; a refused forward is reported and the accepted request stands, with the work staying queued in the devel project; key flags: --comment <COMMENT>, --force, --forward-message <FORWARD_MESSAGE>, --no-forward, --allow-missing-factory-dep <DEP> (allows a dep missing from Factory on the forward)
- `geectl request decline <ID>` — Decline a submit request, with a comment as the reason; key flags: --comment <COMMENT>
- `geectl request revoke <ID>` — Revoke (withdraw) a submit request, with a comment as the reason; key flags: --comment <COMMENT>
- `geectl request change-state <ID> <STATE>` — Change a submit request's state to one of new/review/accepted/declined/revoked; key flags: --comment <COMMENT>, --force
- `geectl request try-change-state <ID> <STATE>` — Best-effort state change: try it, and report whether it happened; a dry-run reads the request first, so it needs credentials; key flags: --comment <COMMENT>, --force
- `geectl request add-review --comment <COMMENT> <ID>` — Ask a user, group, project, or package to review a submit request; key flags: --user <USER>, --group <GROUP>, --project <PROJECT>, --package <PACKAGE>
- `geectl request change-review-state <ID> <STATE>` — Change the state of one review on a submit request: accept it, decline it, or reopen it to new; key flags: --user <USER>, --group <GROUP>, --project <PROJECT>, --package <PACKAGE>, --comment <COMMENT>
- `geectl request add-comment --comment <COMMENT> <ID>` — Comment on a submit request, optionally as a reply to another comment; a new comment cannot be anchored to a diff position — reply to the existing diff comment instead; key flags: --parent <PARENT>
- `geectl request file --source-project <SOURCE_PROJECT> --source-package <SOURCE_PACKAGE> --description <DESCRIPTION> --changes-entry <CHANGES_ENTRY>` — File a submit request: source package to a devel project, superseding the open submit requests for its hop — the same source and target — from the same user; live, a git-backed source is verified current before filing (refuses a stale or not-yet-synced source, or a scmsync URL on another Gitea host; no Gitea token means the check is off); live, refuses when the filed Version is older than the target's (rpm comparison) — a dry-run plan still prints 'would file'; live, also refuses when the filed or the target Version carries a macro, when either spec carries no `Version:`, or when several specs exist with none named after the package — with no spec or an absent package on either side the guard is skipped and filing proceeds; on a filing to openSUSE:Factory, a new hard dependency must exist in Factory (refuses a missing one; --allow-missing-factory-dep <DEP> allows one by name; a `Requires:` line may carry several deps (comma- or space-separated); a package shipping several specs has their `Requires:` unioned; a bare soname (`libfoo.so.1`) is exempt like any other capability; deps inside `%if` blocks are checked as if the condition held (conditions are not evaluated); a dep the source spec itself `Provides:` is exempt); key flags: --target-project <TARGET_PROJECT>, --target-package <TARGET_PACKAGE>, --cve <CVE>, --without-cleanup; omit --target-project to resolve the recorded devel project and package of the source in openSUSE:Factory, omit --target-package to default to the source package; the record is read for the target package — the explicit one when given, else the source package; cleanup applies to home sources only, so a non-home source needs --without-cleanup; refuses a scmsync-fed target, exit 42
- `geectl request refile --source-project <SOURCE_PROJECT> --source-package <SOURCE_PACKAGE> --description <DESCRIPTION> --changes-entry <CHANGES_ENTRY> --supersede <SUPERSEDE>` — File a submit request and supersede an old one with it, plus every other open submit request for the same hop from the same user: the new request is filed first, and only then is each open one superseded pointing at it; live, a git-backed source is verified current before filing (refuses a stale or not-yet-synced source, or a scmsync URL on another Gitea host; no Gitea token means the check is off); live, refuses when the filed Version is older than the target's (rpm comparison) — a dry-run plan still prints 'would file'; live, also refuses when the filed or the target Version carries a macro, when either spec carries no `Version:`, or when several specs exist with none named after the package — with no spec or an absent package on either side the guard is skipped and filing proceeds; on a filing to openSUSE:Factory, a new hard dependency must exist in Factory (refuses a missing one; --allow-missing-factory-dep <DEP> allows one by name; a `Requires:` line may carry several deps (comma- or space-separated); a package shipping several specs has their `Requires:` unioned; a bare soname (`libfoo.so.1`) is exempt like any other capability; deps inside `%if` blocks are checked as if the condition held (conditions are not evaluated); a dep the source spec itself `Provides:` is exempt); key flags: --target-project <TARGET_PROJECT>, --target-package <TARGET_PACKAGE>, --cve <CVE>, --without-cleanup; omit --target-project to resolve the recorded devel project and package of the source in openSUSE:Factory, omit --target-package to default to the source package; the record is read for the target package — the explicit one when given, else the source package; cleanup applies to home sources only, so a non-home source needs --without-cleanup; refuses a scmsync-fed target, exit 42
- `geectl request supersede <OLD_ID> <NEW_ID>` — Supersede one request with another existing one. A mutation: dry-run is the default (only the plan is printed); `--live` performs it.
- `geectl request file-add-role --target-project <TARGET_PROJECT> --description <DESCRIPTION>` — File an add-role request: grant a person or a group a role on a project or a package; key flags: --target-package <TARGET_PACKAGE>, --person <PERSON>, --person-role <PERSON_ROLE>, --group <GROUP>, --group-role <GROUP_ROLE>
- `geectl request file-change-devel --source-project <SOURCE_PROJECT> --source-package <SOURCE_PACKAGE> --target-project <TARGET_PROJECT> --target-package <TARGET_PACKAGE> --description <DESCRIPTION>` — File a change-devel request: change a package's devel project.
- `geectl request file-delete --target-project <TARGET_PROJECT> --description <DESCRIPTION>` — File a delete request: delete a package, a repository, or a whole project; key flags: --package <PACKAGE>, --repository <REPOSITORY>, --whole-project, --accept-in-hours <ACCEPT_IN_HOURS>; refuses a package delete for a package that is the devel package of another package
- `geectl request file-maintenance-incident --source-project <SOURCE_PROJECT> --target-project <TARGET_PROJECT> --description <DESCRIPTION>` — File a maintenance incident request: ask the maintenance team to start a maintenance incident from a maintenance update; the new hard dependency check does not run here (incident targets are openSUSE:Maintenance projects, never openSUSE:Factory); key flags: --source-package <SOURCE_PACKAGE>, --release-project <RELEASE_PROJECT>, --with-cleanup
- `geectl request refile-maintenance-incident --source-project <SOURCE_PROJECT> --target-project <TARGET_PROJECT> --description <DESCRIPTION> --supersede <SUPERSEDE>` — File a maintenance incident request and supersede an old one with it: the new request is filed first, and only then is the old one superseded pointing at it; the new hard dependency check does not run here (incident targets are openSUSE:Maintenance projects, never openSUSE:Factory); key flags: --source-package <SOURCE_PACKAGE>, --release-project <RELEASE_PROJECT>, --with-cleanup

## `branch` — branch, copy, link

- `geectl branch create --project <PROJECT> --package <PACKAGE>` — Branch a git-backed package: Gitea fork + OBS fork into a test project with the source project's repositories; key flags: --new-repo-name <NEW_REPO_NAME>, --organization <ORGANIZATION>, --git-branch <GIT_BRANCH>, --no-devel-project, --target-project <TARGET_PROJECT>, --target-package <TARGET_PACKAGE>, --first-build-deadline-secs <FIRST_BUILD_DEADLINE_SECS>; refuses a maintained-product target, exit 40
- `geectl branch branch-package --project <PROJECT> --package <PACKAGE>` — Branch a package: create a linked copy under a branch project; key flags: --target-project <TARGET_PROJECT>, --target-package <TARGET_PACKAGE>, --add-repositories, --maintenance, --revision <REVISION>, --force, --new-package, --with-rpmcrab; refuses a maintained-product target, exit 40
- `geectl branch copy-package --source-project <SOURCE_PROJECT> --source-package <SOURCE_PACKAGE> --target-project <TARGET_PROJECT> --target-package <TARGET_PACKAGE>` — Copy a package to another project (or another OBS instance with `--to-api-url`); key flags: --revision <REVISION>, --keep-link, --expand, --comment <COMMENT>, --no-service, --to-api-url <TO_APIURL>, --force; refuses a maintained-product target, exit 40; with `GEECTL_GUARD_DEVEL_WRITES=1` refuses a devel-project target unless `--force`, exit 43
- `geectl branch copy-project --source-project <SOURCE_PROJECT> --target-project <TARGET_PROJECT>` — Copy a whole project; key flags: --with-binaries, --with-history, --no-service, --comment <COMMENT>
- `geectl branch set-devel-project --project <PROJECT> --package <PACKAGE>` — Set (or, without `--devel-project`, remove) the devel project of a package; key flags: --devel-project <DEVEL_PROJECT>, --devel-package <DEVEL_PACKAGE>
- `geectl branch link-package --source-project <SOURCE_PROJECT> --source-package <SOURCE_PACKAGE> --target-project <TARGET_PROJECT> --target-package <TARGET_PACKAGE>` — Link a package to another package; key flags: --force, --revision <REVISION>, --vrev <VREV>, --missing-target, --disable-build, --disable-publish
- `geectl branch repair-link --project <PROJECT> --package <PACKAGE>` — Repair a broken link: strip the failing patches from `_link` server-side and pin it at a revision where it expands.
- `geectl branch set-link-rev --project <PROJECT> --package <PACKAGE> --revision <REVISION>` — Set the revision a link expands at.
- `geectl branch set-link-rev-project --project <PROJECT> --revision <REVISION>` — Set the revision every linked package in a project expands at.
- `geectl branch link-to-branch --project <PROJECT> --package <PACKAGE>` — Turn a link into a branch: replace the link with a copy of the linked files.
- `geectl branch detach-branch --project <PROJECT> --package <PACKAGE>` — Detach a branch: replace the branch link with a copy of the branched files; key flags: --force; refuses a maintained-product target, exit 40; with `GEECTL_GUARD_DEVEL_WRITES=1` refuses a devel-project target unless `--force`, exit 43

## `build` — build status

- `geectl build results <PROJECT>` — Read the build-results matrix for a project; key flags: --package <PACKAGE>, --repository <REPOSITORY>, --arch <ARCH>, --code <CODE>, --multibuild, --last-build, --oldstate <OLDSTATE>, --all-instances; a partially-failing `--all-instances` read exits 0 with per-instance errors in the view
- `geectl build wait-for-results --deadline-secs <DEADLINE_SECS> <PROJECT>` — Poll the build results until they settle, or the deadline passes; key flags: --package <PACKAGE>, --repository <REPOSITORY>, --arch <ARCH>, --code <CODE>, --multibuild, --last-build
- `geectl build verdict <PROJECT> <PACKAGE>` — Judge one package's build verdict over the judged scope (the plain build and each multibuild flavour on Tumbleweed and Leap 16 by default, x86_64 and aarch64; GREEN needs a green build from the current sources and no red that is this change's failure); key flags: --repo <REPO>, --arch <ARCH>, --repos <REGEX>, --arches <REGEX>, --all, --target <PROJECT>, --deadline-secs <SECONDS>, --event-bus. The verdict is in the JSON payload's `verdict` field; the process exits 0 for any verdict (3 on a lookup failure, 5 when the deadline passes while PENDING; that 5 means still PENDING, never BLOCKED-UPSTREAM).
- `geectl build build-log <PROJECT> [PACKAGE] [REPOSITORY] [ARCH]` — Read the build log for a package; the default read is the last 4 MiB with `truncated` in the payload, like the local log leaf; key flags: --start <START>, --last, --last-succeeded, --multibuild <FLAVOR>, --strip-time, --summarize (renders the verdict over the fetched log — the build, the RPMLINT section, the post-build check findings — with `summary.verdict` in the payload; gate on the verdict, not the exit code)
- `geectl build build-status <PROJECT> <PACKAGE> <REPOSITORY> <ARCH>` — Read the build status code for a package.
- `geectl build job-status <PROJECT> <PACKAGE> <REPOSITORY> <ARCH>` — Read the running build job for a package, if any.
- `geectl build rebuild-package <PROJECT> <PACKAGE> <REPOSITORY> <ARCH>` — Rebuild a package: rerun a build without touching the sources.
- `geectl build restart-build <PROJECT> <PACKAGE> <REPOSITORY> <ARCH>` — Restart the running build of a package, without touching the sources.
- `geectl build abort-build <PROJECT> <PACKAGE> <REPOSITORY> <ARCH>` — Abort the running build of a package.
- `geectl build wipe-binaries <PROJECT> [PACKAGE]` — Wipe the binary packages of a project or a package; key flags: --all, --arch <ARCH>, --repository <REPOSITORY>, --build-disabled, --build-failed, --broken, --unresolvable
- `geectl build buildinfo <PROJECT> <PACKAGE> <REPOSITORY> <ARCH>` — Read the buildinfo for a package: the blocking error, if any, and the dependencies the build pulls in; key flags: --alternative-project <ALTERNATIVE_PROJECT>
- `geectl build buildconfig <PROJECT> <REPOSITORY>` — Read the build configuration for a project/repository: the expanded `_buildconfig` text the engine takes as `--dist`; key flags: --alternative-project <ALTERNATIVE_PROJECT>
- `geectl build build-history <PROJECT> <PACKAGE> <REPOSITORY> <ARCH>` — List the completed builds for a package, newest first; key flags: --limit <LIMIT>
- `geectl build job-history <PROJECT> <REPOSITORY> <ARCH>` — List the build jobs that ran in a repository, newest first; key flags: --package <PACKAGE>, --limit <LIMIT>, --code <CODE>
- `geectl build list-binaries <PROJECT> <REPOSITORY> <ARCH>` — List the built files for a package (or the whole repository); key flags: --package <PACKAGE>
- `geectl build download-binary --output <OUTPUT> <PROJECT> <PACKAGE> <REPOSITORY> <ARCH> [FILENAME]` — Download one built file by name; key flags: --all
- `geectl build fileinfo <PROJECT> <PACKAGE> <REPOSITORY> <ARCH> <FILENAME>` — Read the metadata of a built file: RPM header fields plus dependency lists; key flags: --ext
- `geectl build dependson <PROJECT> <REPOSITORY> <ARCH>` — List which packages each package depends on for its build; key flags: --package <PACKAGE>
- `geectl build whatdependson <PROJECT> <PACKAGE> <REPOSITORY> <ARCH>` — List the packages that depend on a package for their build.
- `geectl build whatdependson-substring <PROJECT> <NEEDLE> <REPOSITORY> <ARCH>` — List the packages whose build dependencies contain a substring: the rebuild scope of a soname bump.
- `geectl build check-constraints <PROJECT> <PACKAGE> <REPOSITORY> <ARCH>` — List the worker ids satisfying a `_constraints` document; key flags: --constraints <CONSTRAINTS>
- `geectl build list-repositories <PROJECT>` — List the repositories of a project.
- `geectl build check-sonames [RPM]...` — Audit built RPMs for the cross-version soname trap: a versioned symlink whose name is not the SONAME; with `--against`, also report paths owned by packages in both sets; key flags: --build-root <BUILD_ROOT>, --against <AGAINST>

`build buildinfo` as JSON carries the dependency names in `bdeps` (strings)
and the project each resolves from in the parallel `bdep_projects` array,
aligned by index (`null` for a silent server — a virtual provide
or a not-installed flag). Text output renders each dependency as
`name (project)` when the server said one.

## `check` — pre-submit checks

- `geectl check install-conflicts <PROJECT> <PACKAGE> <OTHER_PACKAGE> <REPOSITORY> <ARCH>` — Compare the built file lists of two packages the way Factory installcheck does: a shared path conflicts unless both sides ship it as the same directory, symlink, or ghost. A conflict fails the run (exit 24); clean exits 0 with `verdict: "pass"`. A pre-check only — Factory installcheck already does this server-side when the packages land. Known gaps: directory/file overlaps are not reported; `/bin`, `/sbin`, `/lib`, `/lib64` are not merged into `/usr` on usrmerged systems; and pairs where one package Conflicts with or Obsoletes the other and `-32bit` pairs are not suppressed; comparing a package with itself is rejected.
- `geectl check source-files <PROJECT> <PACKAGE>` — Cross-check a package's spec `Source:`/`Patch:` entries against the files actually committed: every entry must resolve to a committed file, and every committed source file must be referenced by an entry. A mismatch fails the run (exit 24); clean exits 0 with `verdict: "pass"`. `Source:` values match on the basename, so URLs resolve to the file they name; `%{name}`/`%{version}` pin to the spec's own tags, so a Source: naming one version while another is committed fails. The package itself (`.spec`, `.changes`), OBS state (`_`-prefixed files), hidden files, and the build-side files no spec ever names (`baselibs.conf`, `pre_checkin.sh`, `*.keyring`, `*-rpmlintrc`, `*.obscpio`, `*.obsinfo`, `*.spec.in`) need no entry. A `Source:` naming the tarball the buildtime `tar`/`recompress` services generate from a committed `.obscpio` resolves against that archive: the tarball is generated during the build and never committed. Links are expanded, so a linked package is checked against the files the build sees.

## `local-build` — podman build vertical

- `geectl local-build service-run <DIRECTORY>` — Run the `_service` file's services in the container, filtered by the run mode; key flags: --mode <MODE>, --service <SERVICE>, --project <PROJECT>, --timeout-secs <TIMEOUT_SECS>
- `geectl local-build precommit <DIRECTORY>` — The precommit gate: the `precommit`-mode service run, then `pre_checkin.sh` when the source directory carries one, run twice so a second run that changes anything fails the gate; it refuses a source directory carrying both an `.obscpio` archive and a tarball, reading the on-disk state at gate time (so a tarball a service generates during the gate's own service run is refused too, but a dry run only sees the files already present); key flags: --project <PROJECT>, --timeout-secs <TIMEOUT_SECS>
- `geectl local-build spec-cleaner <DIRECTORY> <SPEC> [-- <ARGS>...]` — Run `spec-cleaner` on a spec in the container; key flags: --timeout-secs <TIMEOUT_SECS>
- `geectl local-build build --project <PROJECT> --repository <REPOSITORY> <DIRECTORY>` — Build the package in the container: the run-mode service run, the precommit gate, then the engine build; key flags: --arch <ARCH>, --flavor <FLAVOR>, --clean, --trust-all-projects, --alternative-project <ALTERNATIVE_PROJECT>, --root <ROOT>, --timeout-secs <TIMEOUT_SECS> A foreign arch builds on the server instead: `geectl build rebuild-package`, `wait-for-results`, `build-log`, `build-status`, `results`, `download-binary`, `list-binaries`, `build-history`; the submit proceeds without the build result — the result is visible on the submission and checked at the accepting step.
- `geectl local-build wipe [REPO] [ARCH] [SPEC]` — Wipe a build root: delete its contents (the lock file stays); key flags: --project <PROJECT>, --flavor <FLAVOR>, --root <ROOT>
- `geectl local-build prune` — Print the eviction plan (what would be evicted, in order, with bytes); delete only with `--apply` or `--live`; key flags: --apply
- `geectl local-build periodic-install` — Install the daily periodic cleanup for this platform: write the scheduler entry and enable it.
- `geectl local-build periodic-uninstall` — Remove the daily periodic cleanup for this platform: disable the scheduler entry, then remove its files.
- `geectl local-build periodic-status` — Show whether the daily periodic cleanup is installed and enabled on this platform.
- `geectl local-build chroot --project <PROJECT> --repository <REPOSITORY> <DIRECTORY>` — Enter the preserved build root of the last build for the package and run repro commands there, read from stdin, one per line, joined with `&&` into one shell command; key flags: --arch <ARCH>, --flavor <FLAVOR>, --timeout-secs <TIMEOUT_SECS>
- `geectl local-build log <SPEC> --project <PROJECT>` — Read the log of the last local build: the `<root>/.build.log` the build's coordinates name, or the newest log across the package's build roots when no coordinates are given; key flags: --repository <REPOSITORY>, --arch <ARCH>, --flavor <FLAVOR>, --tail <TAIL>, --full

`local-build build --trust-all-projects` allows build dependencies from
other users' `home:` projects: their packages run code in the build root,
so the flag gates such builds. The flag accepts the whole dep set the
buildinfo enumerates at once: foreign `home:` projects in the set are
trusted for the run; non-`home:` projects and the caller's own `home:` are
trusted already.
The accepted foreign `home:` projects are recorded in the build record
(`trusted_foreign_projects`). A dry run records the flag in the plan
without evaluating trust.

## `maintenance` — maintained instances, branching + submission

- `geectl maintenance maintained-instances --package <PACKAGE>` — List the maintained instances of a package: the projects carrying the OBS:Maintained attribute that the package exists in, with where a branch would land; key flags: --attribute <ATTRIBUTE>, --update-project-attribute <UPDATE_PROJECT_ATTRIBUTE>
- `geectl maintenance maintenance-branch --package <PACKAGE>` — Branch a maintained package into its maintenance branch project and report where it landed; key flags: --backend <BACKEND> (default `obs`), --target-project <TARGET_PROJECT>; OBS: --attribute <ATTRIBUTE>, --update-project-attribute <UPDATE_PROJECT_ATTRIBUTE>; Gitea (`--backend gitea`): --release <RELEASE> — fork the pool repo for the release and create the maintenance branch package tracking the fork; refuses a maintained-product target, exit 40
- `geectl maintenance submit --backend <BACKEND>` — File a maintenance update on the named forge: an OBS maintenance incident (`--backend obs`) or a Gitea pull request against a maintained branch (`--backend gitea`, and the arm refuses a `--base` the target repo does not carry); key flags: OBS: --source-project <SOURCE_PROJECT>, --source-package <SOURCE_PACKAGE>, --target-project <TARGET_PROJECT>, --description <DESCRIPTION>; Gitea: --repo <OWNER/REPO>, --head <HEAD>, --base <BASE>, --title <TITLE>

## `service` — service reads and trigger

- `geectl service list <PROJECT> <PACKAGE>` — List the services defined in a package's `_service` file.
- `geectl service state <PROJECT> <PACKAGE>` — Show the last service run state of a package.
- `geectl service trigger <PROJECT> <PACKAGE>` — Trigger a server-side run of a package's services; key flags: --service <SERVICE>. The trigger only queues the run; how the outcome is checked depends on what ran: `service state` for a service run, or the `_scmsync.obsinfo` `commit:` line matching the pushed head for a git-backed (scmsync) package with no `_service` file, which triggers the scmsync re-sync instead — the re-sync records no service state.

## `gitea` — Gitea operations

- `geectl gitea repo-get <OWNER> <REPO>` — Show a repository: owner, default branch, privacy, clone URLs, and the token owner's permissions.
- `geectl gitea repo-list` — List repositories: the token owner's own repos, one user's repos with `--owner`, one organization's with `--org`, or both (the user's first, then the organization's); key flags: --owner <OWNER>, --org <ORG>
- `geectl gitea repo-search <QUERY>` — Search repositories across the instance by keyword: the keyword matches the name and the description. The Gitea counterpart of `remote search-packages` / `remote search-projects`.
- `geectl gitea whoami` — Show the token owner: the login, full name, and email the configured Gitea token belongs to (also available as `gitea whois`): token-owner-only — no login is accepted, the token decides.
- `geectl gitea repo-create <NAME>` — Create a repository under the token owner's account, or in an organization with --org <ORG>; key flags: --private, --description <DESCRIPTION>, --default-branch <DEFAULT_BRANCH>, --org <ORG>. Prefer --org for shared devel git source: an org repo has more than one owner who can unblock it, while a repo under one account has a single owner.
- `geectl gitea repo-delete <OWNER> <REPO>` — Delete a repository; key flags: --force, --i-know-this-destroys-shipped-history. Two guards refuse with or without --force: the product ship status guard refuses a pool repo while its package is still in openSUSE:Factory or shipped on a maintained product, and refuses a repo that is the scmsync source for a package that is a devel source for Factory, in Factory, or shipped in a product; the release branches guard refuses a pool repo that still carries release branches. The OBS-side checks read production OBS only (they do not run on another Gitea host, and --instance never redirects them). Every blocking package is named in the refusal; pass --i-know-this-destroys-shipped-history to acknowledge the deletion destroys shipped history.
- `geectl gitea repo-fork <OWNER> <REPO>` — Fork a repository into the token owner's account (or an organization with `--organization`); key flags: --new-name <NEW_NAME>, --organization <ORGANIZATION>
- `geectl gitea branch-list <OWNER> <REPO>` — List the branches of a repository.
- `geectl gitea branch-get <OWNER> <REPO> <BRANCH>` — Show one branch: name, head commit, protection.
- `geectl gitea branch-head <OWNER> <REPO> <BRANCH>` — Print the head commit SHA of a branch.
- `geectl gitea branch-create <OWNER> <REPO> <BRANCH> [--from <REF>]` — Create a branch on a repository, from a source branch or full commit SHA; the repo's default branch when omitted. A missing source branch is an error naming it, and a branch of the target name already existing is a refusal naming it.
- `geectl gitea pool-resolve <PACKAGE> <RELEASE>` — Resolve a package + a Leap release to the pool repo and branch it lives on: the repo is always `pool/<package>`, and the branch is the release's codestream branch (Leap 16.0 lives on `slfo-1.2`, Leap 16.1 on `slfo-1.3`), verified to exist on the pool repo; a codestream or `factory` name is its own branch.
- `geectl gitea pool-create <PACKAGE> --project <PROJECT> --title <TITLE> --description <DESCRIPTION>` — Create a package from the pool template: generate the pool repository from the template (with its Git Content files), create the OBS package tracking it, and verify the package reports as git-backed; key flags: --project <PROJECT>, --title <TITLE>, --description <DESCRIPTION>, --org <ORG>, --template <OWNER/REPO>. The repository lands in the pool org and the OBS package tracks the new repository's default branch (the template's default branch, read back from the created repository). The OBS sync lands asynchronously; verify with `remote package-scmsync`.
- `geectl gitea raw-file <OWNER> <REPO> <PATH>` — Print one file from a repository verbatim; key flags: --ref <REF>
- `geectl gitea repo-tree <OWNER> <REPO> <SHA>` — List a repository tree: the entries at a commit or tree SHA, and the tree's own SHA; key flags: --recursive
- `geectl gitea commit-statuses <OWNER> <REPO> <SHA>` — List a commit's statuses: the CI states reported for that commit.
- `geectl gitea maintainers <OWNER> <REPO>` — Show the maintainers recorded in a git project's `_maintainership.json`: the project maintainers and the per-package maintainers.
- `geectl gitea team-list --org <ORG>` — List the teams of an organization: id, name, description, and permission. The name-to-id read a consumer uses before resolving a team review ask to its members.
- `geectl gitea team-list-members <ID>` — List the members of a team by its numeric id: the logins the membership read resolves a team review ask to.
- `geectl gitea team-member-get <ID> <USER>` — Show one team member by team id and login: the read succeeds only when the login is a member, so it proves one identity holds a team review ask.
- `geectl gitea cleanup-forks` — List obsolete Gitea forks and their OBS home test projects, and delete them; key flags: --user <USER>
- `geectl gitea build-comment --project <PROJECT> --package <PACKAGE> <REFERENCE>` — Post the build-link comment on a Gitea pull request: the OBS build results for the test project and package as a link plus a one-line per-instance summary. The comment is posted once, on PR opening; key flags: --project <PROJECT>, --package <PACKAGE>

## `pull-request` — unified pull-request read and act

- `geectl pull-request show <REFERENCE>` — Show one pull request: `obs:<id>` or `gitea:<owner>/<repo>#<number>`; an `actions:` line appears when it carries more than one action (OBS multi-action requests).
- `geectl pull-request diff <REFERENCE>` — Show the diff of a pull request: the unified diff, like `request diff`; `--xml` is the OBS-only escape hatch; key flags: --xml
- `geectl pull-request search` — Search pull requests: OBS submit requests and Gitea pull requests as one list, OBS first then Gitea; an arm without credentials is skipped and the search runs on the other arm, naming the skipped arm in the result; the text lists an ACTIONS column when any result carries more than one action; key flags: --backend <BACKEND>, --state <STATE>, --creator <CREATOR>, --reviewer <REVIEWER>, --repo <REPO>
- `geectl pull-request approve <REFERENCE>` — Approve a pull request as the review asked of the target: with no target flag, as the review asked of the acting user (OBS) or the token owner (Gitea); key flags: --comment <COMMENT>, --commit <COMMIT>, --user <USER>, --group <GROUP>, --project <PROJECT>, --package <PACKAGE>
- `geectl pull-request request-changes <REFERENCE>` — Ask for changes on a pull request, as `approve` but with the review declined instead of accepted; key flags: --comment <COMMENT>, --commit <COMMIT>, --user <USER>, --group <GROUP>, --project <PROJECT>, --package <PACKAGE>
- `geectl pull-request comment --comment <COMMENT> <REFERENCE>` — Comment on a pull request; key flags: --parent <PARENT>
- `geectl pull-request edit <REFERENCE>` — Edit a pull request's title and body; key flags: --title <TITLE>, --body <BODY>
- `geectl pull-request comments <REFERENCE>` — List the comments on a pull request, oldest first; a comment on a diff carries its target, file, and line.
- `geectl pull-request pr-build-status <REFERENCE>` — Report the build status of a Gitea pull request's staged build: the judged verdict for the package the staging bot builds in the staging project; an OBS handle is refused; key flags: --deadline-secs <DEADLINE_SECS>
- `geectl pull-request pr-staging <REFERENCE>` — Report the staging-project state of a Gitea pull request: the staging project and package the staging bot builds the pull request in, with the project's build-results matrix; an OBS handle is refused.
- `geectl pull-request request-review <REFERENCE>` — Ask reviewers to review a pull request. On OBS a repeated reviewer is asked once and a reviewer who already has a pending review is skipped, named in the text with `already has a pending review` and in the payload's `skipped` list (`null` in dry-run, which performs no read); when every named reviewer already has a pending review the ask is refused, and a re-ask after an accepted or declined review is a fresh ask. `--comment` is the required reason on OBS — a missing or empty value is refused before any mutation — and is refused on Gitea, whose ask carries no comment; key flags: --reviewer <REVIEWER>, --comment <COMMENT>
- `geectl pull-request cancel-review-request <REFERENCE>` — Cancel pending review requests on a pull request; key flags: --reviewer <REVIEWER>, --all, --exclude <EXCLUDE>
- `geectl pull-request merge <REFERENCE>` — Merge a pull request. On OBS this accepts the submit request and forwards it to its link parent, or to openSUSE:Factory when the target has no link and the Factory package records it as its devel; a refused forward is reported and the accepted request stands. On Gitea the forward is resolved and validated before the merge lands, and the merged pull request is forwarded to its link parent too, unless `--no-forward` is given (Gitea only — the OBS arm refuses `--no-forward`). After the merge lands, the branch home the pull request came from is cleaned up like the OBS arm's, and merges done outside geectl are left for `gitea cleanup-forks`. The OBS arm checks the hop after accepting while the Gitea arm preflights it, because the Gitea merge is irreversible while the accept flow's forward is retryable; key flags: --comment <COMMENT>, --method <METHOD>, --force, --forward-message <FORWARD_MESSAGE>, --no-forward, --allow-missing-factory-dep <DEP> (allows a dep missing from Factory on the forward)
- `geectl pull-request decline <REFERENCE>` — Decline a pull request; key flags: --comment <COMMENT>
- `geectl pull-request withdraw <REFERENCE>` — Withdraw a pull request; key flags: --comment <COMMENT>
- `geectl pull-request reopen <REFERENCE>` — Reopen a pull request.
- `geectl pull-request submit` — File a submission from the working copy in the current directory: an OBS submit request from an OBS-native checkout, a Gitea pull request from a git-backed one; with --repo, --head and --base all given, it files from the flags alone with no working copy — a plain git clone files a pull request, and the head must be qualified as owner:branch; key flags: --target-project <TARGET_PROJECT>, --target-package <TARGET_PACKAGE>, --description <DESCRIPTION>, --changes-entry <CHANGES_ENTRY>, --title <TITLE>, --body <BODY>, --draft, --allow-missing-factory-dep <DEP>; on a filing to openSUSE:Factory, a new hard dependency must exist in Factory (refuses a missing one; --allow-missing-factory-dep <DEP> allows one by name)
- `geectl pull-request cleanup` — Clean the local build roots for the submit request or pull request filed from the working copy in the current directory, when that request is accepted (OBS) or merged (Gitea); a dry run plans from the local record alone, with no server read.

The `pull-request search` JSON carries the skipped read-backs in `skipped_items` (each: `reference`, `kind`, `error` — the reference as `obs:<id>` or `gitea:<owner>/<repo>#<number>`, the kind as the error's code); the text rendering omits them; one `skipped: <reference>: <error>` line per item goes to stderr.

## `person` — unified person lookups

- `geectl person search <QUERY>` — Search for a person: the OBS projects naming the login, and the Gitea users matching the keyword; one list of results, each naming its `source` (`obs` or `gitea`) and `kind` (`project` or `user`); an arm without credentials is skipped and the search runs on the other arm, naming the skipped arm in the result; key flags: --backend <BACKEND>
- `geectl person memberships <LOGIN>` — List the OBS projects and packages naming a login, each with the login's roles on it; one unified list, projects first, each row naming its `source` (`obs`) and `kind` (`project` or `package`); the roles come from each item's meta, read after the search; key flags: --role <ROLE>, --kind <KIND>

## `meta` — unified meta write

- `geectl meta set` — Set the meta of an OBS project, an OBS package, or a Gitea repository: the description and/or URL. The target selects the backend: `--project` (with `--package` for a package) writes OBS meta, `--repo` writes Gitea repo settings. A mutation: dry-run is the default (only the plan is printed); `--live` performs the write. Only the given fields change; the rest of the meta is kept as it is. Clear a field with `--clear description` / `--clear url` instead of setting it; key flags: --project <PROJECT>, --package <PACKAGE>, --repo <REPO>, --description <DESCRIPTION>, --url <URL>, --clear <CLEAR>, --force; on the OBS package arm, with `GEECTL_GUARD_DEVEL_WRITES=1` refuses a devel-project target unless `--force`, exit 43

## `changelog` — `.changes` validation and generation

- `geectl changelog validate [DIR]` — Validate the `.changes` entries in a package directory against the sixteen rules; key flags: --target-project <TARGET_PROJECT>, --target-package <TARGET_PACKAGE>, --entries <ENTRIES>, --git-ref <GIT_REF>; --submission scopes the report to the entries the submission adds over the target, so frozen history never refuses
- `geectl changelog generate [DIR]` — Generate a skeleton `.changes` entry from the diff against the target (version line, patch and dependency lists, license lines) plus the upstream NEWS section for the new version, extracted from the source tarball; the author resolves from the config `[identity]` section, then `VC_REALNAME`/`VC_MAILADDR`, then the OBS account, then git, and the command refuses when none yields an identity; `--write` prepends the entry into the package's `.changes` file, and the global `--live` counts as `--write`; key flags: --target-project <TARGET_PROJECT>, --target-package <TARGET_PACKAGE>, --author <AUTHOR>, --message <MESSAGE>, --write
- `geectl changelog identity [DIR]` — Print the resolved `.changes` entry author in `Name <email>` form, the same value a bare `changelog generate` would write; refuses when no level of the identity chain yields an identity

## Working copy — git working copy

The working-copy leaves operate on the checkout in the current
directory: `checkout` writes `<dir>/<project>/<package>/` under the
current directory (a `:` in a project or package name becomes `_` in
the directory name); without a package it writes one working copy
per package in the project, multibuild flavors collapsing onto the
base package. The rest open the checkout found there. `commit`
runs the source services and `pre_checkin.sh` before sending, with
`--no-service` skipping that gate. The base record lives in the checkout's git
config (`geectl.apiurl`, `geectl.project`, `geectl.package`,
`geectl.backend`, `geectl.base-rev`, `geectl.base-srcmd5`).

- `geectl checkout <PROJECT> [PACKAGE]` — Check out a package into a git working copy, under the current directory; without a package, every package in the project; key flags: --rev <REV>
- `geectl checkout-pr gitea:<owner>/<repo>#<number>` — Check out a Gitea pull request into a git working copy, under the current directory: the pull request's head repo at its head branch.
- `geectl adopt [DIR]` — Adopt an existing osc working copy (`.osc/`) as a geectl working copy, in place, at the same base revision; key flags: --recursive
- `geectl update` — Update the working copy in the current directory to the latest base; key flags: --rev <REV>, --continue, --abort
- `geectl status` — Show the working copy's state against the base.
- `geectl diff` — Show the diff of the worktree and the index against the base, plus the link diff on a linked checkout.
- `geectl add <FILES>...` — Stage files for commit.
- `geectl rm <FILES>...` — Remove files from the working copy.
- `geectl addremove` — Stage new files and worktree deletions.
- `geectl commit --message <MESSAGE>` — Commit the staged changes, then sync the package meta from the spec (Summary to title, Url to URL, %description to description); key flags: --no-service, --no-meta-sync, --force; refuses a maintained-product target, exit 40; with `GEECTL_GUARD_DEVEL_WRITES=1` refuses a devel-project target unless `--force`, exit 43
- `geectl pull` — Pull a linked package to the link target's latest revision.
- `geectl resolve` — Stage the resolved files and continue a stopped rebase.
- `geectl push` — Push the working copy's branch to its origin, lease-guarded; the leaf that completes a rebase.

## `prjconf` — project-config reads and cleanup

- `geectl prjconf show <PROJECT>` — Show a project's raw prjconf.
- `geectl prjconf validate <PROJECT>` — Validate a project's prjconf across its repositories.
- `geectl prjconf clean <PROJECT>` — Clean a project's prjconf; key flags: --include-path-dependent

## Common tasks

```sh
# Read-only: what the distribution holds
geectl remote list-packages openSUSE:Factory
geectl remote list-files openSUSE:Factory vim
geectl remote group-members reviewers
geectl remote maintainers-union openSUSE:Factory perl
geectl remote cat openSUSE:Factory vim vim.spec
geectl remote download openSUSE:Factory vim vim.spec --output vim.spec
geectl --format text remote list-packages openSUSE:Factory

# Build status
geectl build results openSUSE:Factory --code failed
geectl build build-log openSUSE:Factory vim standard x86_64
geectl build build-log openSUSE:Factory multibuild-pkg standard x86_64 --multibuild flavor1 --strip-time
geectl build build-log openSUSE:Factory vim standard x86_64 --summarize
geectl build build-log https://build.opensuse.org/package/live_build_log/openSUSE:Factory/vim/standard/x86_64
geectl build list-binaries openSUSE:Factory standard x86_64 --package vim

# Submit requests
geectl request show 1234567
geectl request search --creator alice --state new
geectl request search --reviewer alice
geectl request diff 1234567

# Branch, then file (dry-run first, `--live` to perform)
geectl branch branch-package --project openSUSE:Factory --package vim
geectl --live branch branch-package --project openSUSE:Factory --package vim
geectl request file --source-project home:alice:branches:openSUSE:Factory --source-package vim --target-project devel:example --target-package vim --description "Update vim to 9.1" --changes-entry "- Update to 9.1"

# Maintenance
geectl maintenance maintained-instances --package vim
geectl maintenance maintenance-branch --package vim

# Services
geectl service list openSUSE:Factory vim
geectl service state openSUSE:Factory vim
geectl --live service trigger openSUSE:Factory vim

# Gitea (needs GEECTL_GITEA_TOKEN, or GEECTL_GITEA_TOKEN_<ALIAS> for an aliased instance, for private reads and live mutations)
geectl gitea repo-get pool systemd
geectl gitea repo-search geectl
geectl gitea branch-head pool systemd factory
geectl gitea raw-file pool systemd .obs
geectl gitea repo-tree pool systemd 0123456789abcdef0123456789abcdef01234567 --recursive
geectl gitea commit-statuses pool systemd 0123456789abcdef0123456789abcdef01234567
geectl gitea maintainers pool systemd
geectl gitea team-list --org pool
geectl gitea team-list-members 7
geectl gitea team-member-get 7 fbui
geectl gitea repo-create vim --private
geectl gitea pool-create vim --project home:scarabeus_iv --title "Vim" --description "Vim text editor"

# Pull requests (OBS + Gitea as one surface)
geectl pull-request show obs:1234567
geectl pull-request show gitea:openSUSE/geectl#122
geectl pull-request search --backend gitea --state open

# Person search (OBS + Gitea as one operation)
geectl person search alice
geectl person search alice --backend gitea

# Meta (OBS + Gitea as one surface)
geectl meta set --project home:scarabeus_iv --description "New description"
geectl meta set --repo pool/systemd --description "New description" --url https://example.com/systemd

# .changes validation and generation (local, pre-file)
geectl changelog validate ~/work/foo
geectl changelog validate ~/work/foo --target-project openSUSE:Factory --target-package foo
geectl changelog generate ~/work/foo --author 'Jane Packager <jane@example.com>'
```

Validate a package directory before filing: `changelog validate` exits
24 (`validation_failed`) naming the failing rule, and lists the
skipped target-relative rules when no target is given. `changelog
generate` prints a draft entry — a bare version line plus explicit
`TODO` slots — a draft only; `--write` prepends it into the
package's `.changes` file and refuses a draft with unfilled
`TODO` slots or a needs-detail flag. The author comes from `--author`
when given, else the config `[identity]` section, `VC_REALNAME` /
`VC_MAILADDR`, the OBS account, then git; with none of those the
command refuses rather than writing an entry with no author. Writing normalizes the whole
file: trailing ASCII whitespace is stripped from every line,
CRLF becomes LF, legacy-encoded bytes are transcoded to UTF-8
(best-effort; valid UTF-8 passes through untouched), a BOM is stripped,
and a UTF-16 file is decoded whole first. The write is atomic (a
temp file in the same directory, then a rename, keeping the
destination's permissions) and refuses a symlink destination, an
unreadable file, or bytes outside every known encoding; the guessed
encoding is named on the debug channel. One limit remains: a file
decoded from a guessed single-byte encoding is transcoded on the
guess — a single-byte guess always decodes, so a wrong guess (a corrupt byte disabling the multi-byte
probers) still decodes cleanly and the valid UTF-8 half can be
rewritten as mojibake. The write warns about the guess on stderr,
naming the encoding.

The `request file` flags above are illustrative — run
`geectl request file --help` for the exact flag set. The same holds
for every command: the reference above is a summary, and the binary's
`--help` is the authority.

The `request file` JSON's `cve` field carries the `--cve` values
parsed and normalized to uppercase `CVE-<year>-<number>` (year 1999
or later, number at least 4 digits); raw strings become normalized values.

## The `osc` shim

A compact osc-compatible frontend to the same leaves: create a
symlink named `osc` pointing at the geectl binary (for example
`ln -s geectl ~/bin/osc`) and invocations through it translate a
daily-driver osc surface into geectl calls. The `geectl` package itself ships no file named `osc` (it would conflict with the `osc` package); the `geectl-osc-compat` subpackage ships the `/usr/bin/osc` symlink instead.

```sh
ln -s "$(command -v geectl)" ~/bin/osc
osc st
osc co openSUSE:Factory vim
osc rbl openSUSE:Factory vim standard x86_64 --last
```

The translated verbs: `co`, `up`, `st`, `diff`, `log`, `add`,
`commit` (`ci`, `checkin`), `submit-request` (`sr`, `submitreq`),
`lbl`, `rbl` (plus `rbuildlog`, `remotebuildlog`), `mbranch`,
`maintained`, `sm`, `mr`. The mapping is mechanical
(group + kebab-case leaf, positionals first): `osc rbl P Q R A -o
-100 -s` reads the same log as `geectl build build-log P Q R A
--start -100 --strip-time`. `-A/--apiurl` resolves a configured
instance alias (the oscrc bridge is `config import-oscrc`;
oscrc is never read at runtime). `-q/--quiet` is accepted for
script compatibility and changes nothing; `--debug` maps
through; `--dry-run` opts every mutation out of live mode.

Pinned semantics (deliberate inversions of the geectl defaults,
scoped to the shim): mutations run live, like osc does — `osc
ci -m` files, `osc sr` files, `osc mbranch` branches; pass
`--dry-run` (or `sr -d`) for the plan instead. Output is always
text, errors included. Translated checkouts are geectl working
copies, which real osc cannot read back: the one-way door is
inherent to the git working copy, not a bug. `osc co` takes `PROJECT [PACKAGE]`
only (no single-file, DISTURL, or project-directory forms);
`osc up`, `st`, and `diff` take no positionals (run inside each
package directory); `osc log` takes `PROJECT PACKAGE`
together and resolves both from the checkout when omitted;
`osc commit` requires `-m` (empty messages are never filed);
`osc sr` requires an explicit target project
(`DESTPRJ [DESTPKG]` or the four-positional form; the source
defaults to the checkout) and files with `--without-cleanup`
(update: the source survives accept) unless `--cleanup` is
passed, matching osc, which sends no sourceupdate by default;
`osc lbl` requires `REPOSITORY
ARCH` (newest-last inference is not shimmed); `osc mr`
without `--incident-project` resolves the maintenance project
over the network, so dry-run plans require the explicit flag.
The `mr` home-branches auto-cleanup matches only the current
user's own `home:<login>:branches:` tree, like osc; a dry-run
plan never shows it (the login is only known live).
`mbranch -c` branches and then checks out the new coordinates
(`mbranch PACKAGE [TARGET]`; `--target-project` is the same
target by flag — pass one or the other, not both).
Unmapped flags and unknown verbs fail naming what exists;
`sr -r/-s`, `commit -n/-f`, and `mr --enforce-branching` name
the geectl leaf that covers the intent instead.

## How it differs from osc

geectl differs from osc: one noun per operation family,
explicit flags instead of positionals, explicit working-copy leaves,
JSON by default with opt-in text, and dry-run by default for
mutations. The full list of deliberate deviations, with reasons, is
[docs/cli-swaps.md](cli-swaps.md).
