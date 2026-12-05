# Git flow: diagrams and command flow

The flows geectl supports across OBS and Gitea, one diagram and one
command sequence per flow. The companion reference is
[docs/gitea-flow.md](gitea-flow.md) (what each command does on each
backend) and [docs/cli.md](cli.md) (the full command reference). The
binary's `--help` is the source of truth for flags; every command
below is as the binary spells it. A devel git source lives in a
shared org, not a personal namespace: a repo under one owner's
account has a single owner who can unblock it, while the OBS devel
project has many maintainers.

Mutations are dry-run by default: without `--live` only the plan is
printed. Every mutating command below carries `--live` where it
performs the step. `<package>`, `<project>` and the other
`<...>` placeholders are values the caller fills in.

## How routing works

The package's scmsync is the routing signal. Read it before
choosing a flow:

```sh
geectl remote package-scmsync <project> <package>
```

- `git_backed: true` with a repo and branch: the package is
  git-backed; route to the Gitea flow, or to the hybrid flow when
  the target is Factory or SLFO:Main.
- `git_backed: false`: the package is OBS-native; route to the OBS
  flow.
- Factory packages carry no `<scmsync>` in their meta. Detection
  falls back to the `_scmsync.obsinfo` file, so a Factory package
  still reports as git-backed when it syncs from a repo.

For a Leap release, the pool repo and branch come from the release,
not from the caller:

```sh
geectl gitea pool-resolve <package> leap-16.0
```

The repo is always `pool/<package>`; the branch is the release's
codestream branch (`leap-16.0` lives on `slfo-1.2`, `leap-16.1` on
`slfo-1.3`). A codestream name or `factory` is its own branch. A
release with no branch on the repo is an error naming the branches
the repo does carry — that release is not git-maintained for the
package.

```mermaid
flowchart TD
    A["geectl remote package-scmsync <project> <package>"] --> B{"git_backed?"}
    B -->|"yes"| C["Git-backed: Gitea flow, or hybrid for Factory / SLFO:Main"]
    B -->|"no"| D["OBS-native: OBS flow"]
    C --> E["geectl gitea pool-resolve <package> <release>"]
    E --> F{"Branch exists on pool/<package>?"}
    F -->|"yes"| G["Git-maintained for that release"]
    F -->|"no"| H["Not maintained for that release"]
```

Three rules hold across every flow below:

- Factory and SLFO:Main are not native git. The flow there is a
  hybrid: Gitea fork, scmsync in the package meta, OBS submit
  request — never a Gitea pull request. The `factory` branch does
  not take pull requests.
- The staging bots act automatically. Staging setup and the
  PR-to-target step are the bots'; geectl only reads the outcome.
- Never file both. For non-native-git targets, filing a Gitea pull
  request in parallel with the OBS submit request is undecided with
  the release managers. File the one agreed mechanism, never both.

## 1. OBS flow: home -> devel -> factory

The OBS-native update: branch from the devel project, submit back
to it, and the accept forwards to Factory.

```mermaid
flowchart TD
    A["Branch: branch-package from the devel project"] --> B["Check out the branch project"]
    B --> C["Edit sources; run the precommit gate"]
    C --> D["Upload changed files to the branch project"]
    D --> E["File SR: branch -> devel project"]
    E --> F["Review; accept in devel"]
    F --> G["Accept forwards the SR: devel -> Factory"]
    G --> H["Review; accept in Factory"]
    H --> I["Package lands in Factory; branch cleaned up"]
```

```sh
# 1. Branch the package from its devel project (OBS-native branch).
#    Without --target-project the server picks
#    home:<user>:branches:<devel-project>.
geectl --live branch branch-package --project <devel-project> --package <package>

# 2. Check out the branch project.
geectl --live checkout home:<user>:branches:<devel-project> <package>

# 3. Edit the sources, then run the precommit gate in the checkout.
geectl --live local-build precommit .

# 4. Upload each changed file to the branch project.
geectl remote upload-file --live --from <file> home:<user>:branches:<devel-project> <package> <file>

# 5. File the submit request: branch -> devel project.
geectl --live request file \
  --source-project home:<user>:branches:<devel-project> \
  --source-package <package> \
  --target-project <devel-project> \
  --description "<headline>" \
  --changes-entry "- <entry>"

# 6. A reviewer accepts it in devel; the accept forwards to Factory.
geectl request accept --live <id>

# 7. A reviewer accepts the forwarded request in Factory.
geectl request accept --live <factory-id>
```

The forwarded request is filed without cleanup: cleanup applies to
home sources only, and the devel project is not one. Pass
`--no-forward` on the accept to skip the forward; a refused forward
is reported and the accepted request stands, with the work staying
queued in the devel project.

## 2. Git flow: git -> OBS -> factory leaf

The git-backed update: resolve the pool repo and branch, fork it,
verify the change in OBS, and land it in Factory through the submit
request the merge files.

```mermaid
flowchart TD
    A["Resolve pool repo + branch: gitea pool-resolve"] --> B["Branch: branch create (Gitea fork + OBS test project)"]
    B --> C["Check out; edit; precommit gate"]
    C --> D["Commit + push to the fork; scmsync syncs into the home package"]
    D --> E{"Target native git?"}
    E -->|"Yes: codestream branch"| F["Open a Gitea PR: pull-request submit"]
    E -->|"No: Factory / SLFO:Main"| G["File an OBS SR: request file"]
    F --> H["Staging bot builds the PR; reviewer reads the outcome"]
    G --> I["OBS builds the branch; reviewer reads the outcome"]
    H --> J["Merge the PR; the forward files the Factory SR"]
    I --> K["Accept the SR in its target"]
    J --> L["Review; accept the Factory SR"]
```

```sh
# 1. Resolve the pool repo and the branch for the release.
geectl gitea pool-resolve <package> leap-16.0
# -> repo: pool/<package>, branch: slfo-1.2

# 2. Branch it: Gitea fork + OBS test project with the source
#    project's repositories.
geectl --live branch create --project <project> --package <package> --git-branch slfo-1.2

# 3. Check out the test project, edit, run the precommit gate.
geectl --live checkout home:<user>:branches:<project> <package>
geectl --live local-build precommit .

# 4. Commit and push to the fork; scmsync syncs the pushed branch
#    into the home package and OBS rebuilds.
geectl --live add <file>
geectl --live commit --message "<message>"
geectl --live push

# 5a. Native-git target: open the pull request from the checkout.
#     The base defaults to the branch the checkout tracks.
geectl --live pull-request submit --title "<title>"

# 5b. Factory / SLFO:Main target: file the OBS submit request
#     instead — never both. This direct filing works only when the
#     target records no devel for the package: a first submission,
#     or a package the target does not carry yet. For an established
#     package the target records a devel, and the filing is refused
#     — file to the devel project instead (the section 1 shape) and
#     let the accept forward to Factory, or take the PR path (5a/7a).
#     SLFO:Main variant: --target-project SLFO:Main; a non-Factory
#     target from a home source skips the devel check.
geectl --live request file \
  --source-project home:<user>:branches:<project> \
  --source-package <package> \
  --target-project openSUSE:Factory \
  --description "<headline>" \
  --changes-entry "- <entry>"

# 6. Link the OBS build results on the pull request (PR case).
geectl --live gitea build-comment \
  --project home:<user>:branches:<project> --package <package> \
  gitea:pool/<package>#<n>

# 7a. PR case: merge the pull request; the forward files the Factory
#     submit request, and a reviewer accepts it there — the accept's
#     forward attempt is skipped the same way as in 7b.
geectl --live pull-request merge gitea:pool/<package>#<n>
geectl request accept --live <id>

# 7b. SR case: a reviewer accepts the submit request in its target
#     (Factory, or SLFO:Main). It already targets the release
#     project, so there is no further hop — the accept still attempts
#     the forward, which is skipped and reported (there is no link
#     parent to forward to), and the accepted request stands.
geectl request accept --live <id>
```

## 3. New package in both flows

A new package enters through either flow. The OBS entry creates
the package on OBS first; the Gitea entry creates the repo first
and points the OBS package at it. Section 6 walks the Gitea entry
in full.

```mermaid
flowchart TD
    A["New package"] --> B{"Entry point?"}
    B -->|"OBS"| C["Create the package on OBS: remote create-package"]
    B -->|"Gitea"| D["Create the package from the pool template: gitea pool-create"]
    C --> E["Upload the sources; submit to devel, then Factory"]
    D --> F["Verify git-backed; first change via section 6"]
```

### 3a. New package via OBS

```sh
# 1. Create the package in your home project.
geectl --live remote create-package \
  --title "<title>" --description "<description>" \
  home:<user> <package>

# 2. Check it out, write the sources, run the precommit gate.
geectl --live checkout home:<user> <package>
geectl --live local-build precommit .

# 3. Upload the files (spec, .changes, sources).
geectl remote upload-file --live --from <file> home:<user> <package> <file>

# 4. File the submit request to the devel project.
geectl --live request file \
  --source-project home:<user> \
  --source-package <package> \
  --target-project <devel-project> \
  --description "<headline>" \
  --changes-entry "- <entry>"

# 5. A reviewer accepts it in devel; the accept forwards to Factory.
geectl request accept --live <id>

# 6. A reviewer accepts the forwarded request in Factory.
geectl request accept --live <factory-id>
```

With devel-project rights the package can be created directly in
the devel project instead; then it is filed straight to Factory,
with `--without-cleanup` — cleanup applies to home sources only,
and a non-home source is refused without the flag.

### 3b. New package via Gitea

See section 6.

## 4. Maintenance request -> update -> OBS -> validation

The OBS maintenance update: branch a maintained package into its
maintenance branch project, file the incident, and validate the
released update.

```mermaid
flowchart TD
    A["List maintained instances: maintained-instances"] --> B["Branch into the maintenance branch project"]
    B --> C["Check out; edit; precommit gate"]
    C --> D["Upload changed files"]
    D --> E["File the incident: maintenance submit --backend obs"]
    E --> F["Review; accept the incident"]
    F --> G["Update released to the update project; validate with build verdict"]
```

```sh
# 1. List the maintained instances of the package: the projects
#    carrying the OBS:Maintained attribute that the package is in.
geectl maintenance maintained-instances --package <package>

# 2. Branch into the maintenance branch project. Without
#    --target-project the server derives
#    home:<user>:branches:OBS_Maintained:<package>.
geectl --live maintenance maintenance-branch --package <package>

# 3. Check out, edit, run the precommit gate.
geectl --live checkout home:<user>:branches:OBS_Maintained:<package> <package>
geectl --live local-build precommit .

# 4. Upload the changed files.
geectl remote upload-file --live --from <file> home:<user>:branches:OBS_Maintained:<package> <package> <file>

# 5. File the maintenance incident.
geectl --live maintenance submit --backend obs \
  --source-project home:<user>:branches:OBS_Maintained:<package> \
  --source-package <package> \
  --target-project <maintenance-project> \
  --description "<description>"

# 6. A reviewer accepts the incident; the update releases into the
#    update project.
geectl request accept --live <id>

# 7. Validate the released update.
geectl build verdict <update-project> <package>
```

`maintained-instances` lists `:Update` projects, which cover the
15.x releases. Leap 16 has no `:Update` project: for a Leap 16
maintenance update the git side is the source, and the flow is
section 5 or 7 instead.

## 5. Maintenance on Gitea -> OBS

The git-backed maintenance update: the change is made on the
pool repo's maintained branch and filed as a pull request; the
merge files the maintenance incident, and OBS builds and releases
the update.

```mermaid
flowchart TD
    A["Resolve pool repo + maintained branch: gitea pool-resolve"] --> B["Branch: maintenance-branch --backend gitea (Gitea fork + OBS maintenance branch project)"]
    B --> C["Check out; edit; precommit gate"]
    C --> D["Commit + push to the fork"]
    D --> E["File the PR: maintenance submit --backend gitea"]
    E --> F["Staging bot builds; reviewer reads the outcome"]
    F --> G["Merge the PR; the incident files automatically"]
    G --> H["Review; accept the incident; validate the release"]
```

```sh
# 1. Resolve the pool repo and the maintained branch for the release.
geectl gitea pool-resolve <package> leap-16.0
# -> repo: pool/<package>, branch: slfo-1.2

# 2. Branch it: fork the pool repo and create the OBS maintenance
#    branch package tracking the fork. Without --target-project the
#    branch project is home:<user>:branches:OBS_Maintained:<package>.
geectl --live maintenance maintenance-branch --backend gitea --package <package> --release leap-16.0

# 3. Check out, edit, run the precommit gate.
geectl --live checkout home:<user>:branches:OBS_Maintained:<package> <package>
geectl --live local-build precommit .

# 4. Commit and push to the fork.
geectl --live add <file>
geectl --live commit --message "<message>"
geectl --live push

# 5. File the pull request against the maintained branch.
geectl --live maintenance submit --backend gitea \
  --repo pool/<package> --head <fork-branch> --base slfo-1.2 \
  --title "<title>"

# 6. Link the OBS build results on the pull request.
geectl --live gitea build-comment \
  --project home:<user>:branches:OBS_Maintained:<package> --package <package> \
  gitea:pool/<package>#<n>

# 7. Merge the pull request; the maintenance incident files
#    automatically (the forward to the maintained target). The
#    forward needs the package's recorded devel project and
#    package: a target with no `<devel>` record refuses the
#    merge at preflight, or the forward skips it — record the
#    devel first with `request file-change-devel`.
#    For a new package the merge files no incident — see section 6.
geectl --live pull-request merge gitea:pool/<package>#<n>

# 8. A reviewer accepts the incident; validate the released update.
#    The update releases into the release project the incident names;
#    read it from the incident.
geectl request accept --live <incident-id>
geectl request show <incident-id>
geectl build verdict <release-project> <package>
```

`maintenance submit` takes the forge with `--backend` and refuses
the other arm's flags: the OBS arm's `--source-project`,
`--source-package`, `--target-project` and `--description` do not
apply here, and the Gitea arm's `--repo`, `--head`, `--base` and
`--title` do not apply on the OBS arm. `--head` is the fork branch
the change comes from, as reported by the `maintenance-branch` output.

## 6. New package -> Gitea

A new package entering through git: create it from the pool
template, and the first change goes through the maintenance
flow (section 5) for a maintenance release, or the git flow
(section 2) for the factory branch. The repo lives in the
pool org, a shared org, not a
personal namespace: a repo under one owner's account has a single
owner who can unblock it, while the OBS devel project has many
maintainers. `pool-create` generates the pool repo from the
`pool/new_package` template with its Git Content files
(`.gitattributes` / `.gitignore` for LFS), creates the OBS
package tracking the new repo's default branch, and verifies the
package reports as git-backed. The OBS sync lands asynchronously:
the leaf does not wait for it. Release branches (`factory`,
`slfo-*`) are cut from the repo's default branch afterwards with
`gitea branch-create` — `--from` names the source branch, the default branch when omitted
(a full commit SHA is refused as the source);
`pool-create` wires the default branch only.

```mermaid
flowchart TD
    A["Create the package from the pool template: gitea pool-create"] --> B["Verify: remote package-scmsync reports git_backed"]
    B --> C["Cut the release branch: gitea branch-create"]
    C --> D["First change: maintenance via section 5; factory via section 2 steps 2-4 + 5b"]
    D --> E["Maintenance: file the incident manually: maintenance submit --backend obs"]
    D --> G["Factory: accept the Factory SR, section 2 step 7b"]
    E --> F["Maintenance: merge the PR; accept the incident"]
```

```sh
# 1. Create the package from the pool template: the pool repo is
#    generated from pool/new_package with its Git Content files,
#    and the OBS package is created tracking the new repo's
#    default branch.
geectl --live gitea pool-create <package> \
  --project <project> \
  --title "<title>" --description "<description>"

# 2. Verify the package reports as git-backed.
geectl remote package-scmsync <project> <package>
# -> git_backed: true, repo: pool/<package>, branch: <branch>

# 3. Cut the release branch from the repo's default branch.
geectl --live gitea branch-create pool <package> slfo-1.2
# -> created branch pool/<package>@slfo-1.2 at <sha>

# 4. The first change: for a maintenance release go through the
#    maintenance flow (section 5) — branch the pool repo at the
#    release branch, which creates the maintenance branch project,
#    then follow section 5 steps 3-5 (check out, edit, commit and
#    push, file the pull request). For the factory branch go through
#    the git flow (section 2) instead — branch the pool repo at the
#    factory branch (section 2 steps 2-4), then file the submit
#    request directly to Factory (section 2 step 5b): a first
#    submission, which works precisely because Factory records no
#    devel for the package yet. Do not open a pull request against
#    the factory branch: the factory branch takes no pull requests,
#    and the merge would file no Factory SR for a new package — no
#    OBS package tracks the factory branch yet, so the forward skips.
geectl --live maintenance maintenance-branch --backend gitea --package <package> --release leap-16.0

# 5. Maintenance release only: file the maintenance incident
#    manually — the first change's merge files none for a new
#    package: no OBS package tracks the base branch yet, so the
#    forward skips. The "incident
#    files automatically" in sections 5 and 7 holds for updates
#    to existing packages only. The source is the maintenance
#    branch project; the target is the maintenance project, and
#    the release project resolves from it when omitted.
geectl --live maintenance submit --backend obs \
  --source-project home:<user>:branches:OBS_Maintained:<package> \
  --source-package <package> \
  --target-project openSUSE:Maintenance \
  --description "<description>"

# 6. Land the change. Maintenance release: merge the pull request
#    (section 5 step 7) — the change lands on the pool repo's
#    release branch. The merge files no incident for a new package;
#    the incident is the one filed manually in step 5. Factory
#    branch: a reviewer accepts the Factory submit request
#    (section 2 step 7b) — there is no pull request to merge.
geectl --live pull-request merge gitea:pool/<package>#<n>
geectl request accept --live <id>

# 7. Maintenance release: a reviewer accepts the incident; validate
#    the released update (section 5 step 8).
geectl request accept --live <incident-id>
geectl build verdict <release-project> <package>
```

For a package whose repo does not live in the pool org, create
the repo and the OBS package by hand instead: a plain repo with
`gitea repo-create --org <org>`, the sources pushed to it with
git, and the OBS package created with `--scmsync` pointing at
the repo URL with the branch after `#`:

```sh
# 1. Create the repository in a shared org. Without --org the repo
#    lands under the token owner's account: a single owner, nobody
#    else can unblock it.
geectl --live gitea repo-create --org <org> <package>

# 2. Push the package sources (spec, .changes, sources) to the new
#    repo. The repo is a plain Gitea repo; push with git.

# 3. Create the OBS package tracking the repo.
geectl --live remote create-package \
  --title "<title>" --description "<description>" \
  --scmsync https://src.opensuse.org/<owner>/<package>#<branch> \
  <project> <package>

# 4. Verify the package reports as git-backed.
geectl remote package-scmsync <project> <package>
# -> git_backed: true, repo: <owner>/<package>, branch: <branch>
```

### Convert an existing devel package

An existing OBS package in a devel project becomes git-backed in
one step: `remote convert-to-gitea` creates the repo, pushes the
package's source to it, and wires scmsync, so the package syncs
from the repo. The repo lives in a shared org. The flow is: devel
package -> convert with `--org` -> shared-org repo -> scmsync ->
submit request to Factory. The pool org for releases is unchanged.

```sh
# Convert the devel package to git-backed, creating the repo in a
# shared org. Without --org the repo lands under the token owner's
# account: a single owner, nobody else can unblock it.
geectl --live remote convert-to-gitea --org <org> --force <devel-project> <package>

# The leaf waits for the OBS sync to land the pushed head before
# it returns. A later change goes through the git flow (section 2),
# and reaches Factory by submit request from devel (section 1).
```

Converting a package in its devel project hits the opt-in
devel-project write guard (`GEECTL_GUARD_DEVEL_WRITES=1`); with it
on, the conversion is refused unless `--force` is passed. `--force`
also confirms the org team grant: the conversion creates a team
named `<repo>-maintainers` in the org with write access to the
new repo, and copies the package's OBS maintainers into it. A
same-named team is reused only when it grants exactly that
scope — write on the repo code, no access to every org repo, no
repo creation, no admin or owner, and no read, admin or owner grant on any other permission unit — and holds no members outside
the package's maintainers; the team name and its description
are validated before the repo is created.

The already-git-backed and repo-exists refusals run before the
org pre-check, so a package with nothing to convert, or a target
repo that already exists, refuses before any org read.

Failure modes, all refused before any side effect unless noted:

- The conversion is run without --force: refused naming the team
  and the grant. Pass --force to confirm the team creation and
  the write grant.
- The org does not exist: refused naming the org. Create the org
  first, pass an existing org, or omit `--org`.
- The token owner is not an org member: refused. An org member
  runs the conversion, or the owner adds the caller to the org.
- The token owner is not an org owner: refused. Team creation and
  member adds are owner rights; an org owner runs the conversion.
- A maintainer has no Gitea account: refused listing every
  unmapped name. The maintainer creates a Gitea account with that
  login, or the OBS maintainership is corrected. A maintainer
  login Gitea refuses on charset joins the same report, so one
  error names every unmapped and every invalid login.
- The package has no OBS maintainers: refused. A shared-org repo
  with nobody to maintain it is a single-owner repo by another
  name.
- The derived team name or its description does not fit the
  Gitea limits (255 characters): refused before any server read.
  Pass a shorter `--repo`.
- A team named `<repo>-maintainers` already exists and cannot be
  reused: refused naming the team and the reason — it grants
  less than write on the repo code, or more (access to every
  org repo, repo creation, admin, owner). Narrow it to write on
  the repo code only, or rename it.
- A team named `<repo>-maintainers` already exists with members
  who are not maintainers of the package: refused naming them.
  Reusing it would grant them write on the new repo. Remove
  them from the team, or convert with a different `--repo` so a
  fresh team is created.
- The team setup fails after the repo is created: the repo stays
  behind, and the error names the repo and the team, and whether
  this run created the team. Delete the repo and the team when
  this run created it, or delete the repo and re-run with the
  same `--repo` (a re-run with the same `--repo` reuses an
  existing team and adds only the missing members; a different
  `--repo` creates a second team and leaves the first team as it was).
- The push fails after the repo is created: the repo and the team
  stay behind, and the error names both. Delete the repo and the
  team, or delete the repo and re-run with the same `--repo` (a
  different `--repo` creates a second team and leaves the first team
  as it was).
- The OBS sync does not land within 180 seconds: the push landed
  but the sync timed out, naming the last sync read error. Check
  the backend fetch (the scmsync base) and re-point scmsync when
  the repo is wrong. Recovery, not the normal flow: OBS maintainers
  re-point scmsync to another repo.

## 7. Maintenance package in OBS, updating from Factory -> Gitea leaf branch -> OBS build verification

A fix that landed in Factory, ported to a maintenance release: the
change is made on a leaf branch of the pool repo's maintained
branch, filed as a pull request, and verified by the OBS build
before the incident lands.

```mermaid
flowchart TD
    A["Factory carries the fix; the maintenance release needs it"] --> B["Confirm git-backed: remote package-scmsync"]
    B --> C["Resolve the maintained branch: gitea pool-resolve"]
    C --> D["Branch the pool repo at the maintained branch: the leaf branch"]
    D --> E["Check out; apply the Factory fix; precommit gate"]
    E --> F["Commit + push to the fork"]
    F --> G["File the PR: maintenance submit --backend gitea"]
    G --> H["Verify the OBS build of the leaf branch; link it on the PR"]
    H --> I["Merge the PR; the incident files"]
    I --> J["Accept the incident; validate the release"]
```

```sh
# 1. Confirm the Factory package is git-backed and find its repo
#    and branch.
geectl remote package-scmsync openSUSE:Factory <package>

# 2. Resolve the pool repo and the maintained branch for the release.
geectl gitea pool-resolve <package> leap-16.0
# -> repo: pool/<package>, branch: slfo-1.2

# 3. Branch the pool repo at the maintained branch: the leaf branch
#    is a Gitea fork plus an OBS test project.
geectl --live branch create --project openSUSE:Factory --package <package> --git-branch slfo-1.2

# 4. Check out, apply the Factory fix on the leaf branch, run the
#    precommit gate.
geectl --live checkout home:<user>:branches:openSUSE:Factory <package>
geectl --live local-build precommit .

# 5. Commit and push to the fork.
geectl --live add <file>
geectl --live commit --message "<message>"
geectl --live push

# 6. File the pull request against the maintained branch.
geectl --live maintenance submit --backend gitea \
  --repo pool/<package> --head <leaf-branch> --base slfo-1.2 \
  --title "<title>"

# 7. Verify the OBS build of the leaf branch, and link it on the
#    pull request.
geectl build verdict home:<user>:branches:openSUSE:Factory <package>
geectl --live gitea build-comment \
  --project home:<user>:branches:openSUSE:Factory --package <package> \
  gitea:pool/<package>#<n>

# 8. Merge the pull request; the incident files; accept it and
#    validate the released update. The forward needs the package's
#    recorded devel project and package: a target with no `<devel>`
#    record refuses the merge at preflight, or the forward skips
#    it — record the devel first with `request file-change-devel`.
#    For a new package the merge files no incident — see section 6.
#    The update releases into the release project the incident
#    names; read it from the incident.
geectl --live pull-request merge gitea:pool/<package>#<n>
geectl request accept --live <incident-id>
geectl request show <incident-id>
geectl build verdict <release-project> <package>
```

`build verdict` judges the package's build over the judged scope
(the plain build and each multibuild flavour, on Tumbleweed and
Leap 16 by default): GREEN needs a green build from the current
sources and no red that is this change's failure. The typed
pull-request build-status and staging reads are not in the binary;
the verdict is read with `build verdict` or `build results` and
linked on the pull request with `build-comment`.
