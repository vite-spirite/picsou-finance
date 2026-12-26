# ADR: Releases are also copied to the images' old address

> Date: 2026-12-26
> Status: ✅ Active

## Context

The repository moved from the `Cloeille` account to the `Picsou-Finance` organization on 2026-12-26. GitHub
redirects the web pages, the API and git, so the desktop updater and the update notice keep working. It does
not redirect GHCR: a package belongs to the account that published it, stays there when the repository is
transferred, and the repository's workflows
[lose access to it](https://docs.github.com/en/packages/learn-github-packages/about-permissions-for-github-packages#about-repository-transfers).

`docker.yml` names the images after the repository, so it now publishes `ghcr.io/picsou-finance/…`. Every
Compose file and Helm release installed before the move names `ghcr.io/cloeille/…`. Without a copy, those
installs would stay on 1.3.17 with no error: `docker compose pull` succeeds and finds nothing new.

## Decision

1. **`ghcr.io/picsou-finance/…` is the address the project publishes to.** CI builds, tests and pushes there
   with its own `GITHUB_TOKEN`, as before the move. Nothing in that path knows about the old address.
2. **`old-address.yml` copies to `ghcr.io/cloeille/…`** after the CI run of a version tag, after each
   **Publish nightly**, and by hand. `old_address.py` compares the two addresses and copies the tags that
   differ, for the app, the demo, every connector, the shared bases and the Helm chart. It deletes nothing.
   The app and its connectors must match, so `latest`, `stable`, a release line or `nightly` moves only once all
   the images it names are at the old address. The list of images comes from the commit they were built from:
   `main` may have gained or lost a connector. If a rewritten history no longer has that commit, the git tag
   stands for it.
3. **It copies what an install names**: versions, release lines, `latest`, `stable` and `nightly`, the last one
   with the `sha-<short>` tag of its commit. The other `sha-<short>` images, the layer caches and the chart's
   pre-releases of `main` stay at the new address.
4. **Writing uses the `OLD_GHCR_TOKEN` secret**, a classic token of the account that owns the old packages, with
   the `write:packages` scope alone. A missing or expired token fails the run at the sign-in, before any copy.
5. **A version's chart is copied last, and only when all its images were.** It names the images of the new address.
6. **Both addresses are read without signing in**, as a user reads them. A package left private at either one
   fails the run, by name.

## Alternatives considered

### Push both names from `docker.yml`

- **Pros**: both addresses move in the same minute, with no second workflow.
- **Cons**: an expired token for the old address would fail the release at the new one. Every build job would
  hold that token beside the build scripts it runs.

### Give the repository access to each old package

- **Pros**: no personal token.
- **Cons**: a setting to repeat by hand on about 25 packages, and again on each new connector. GitHub does not
  document it for a repository of another owner.

### Ask every install to change its address

- **Pros**: nothing to maintain.
- **Cons**: the installs that do not read the release notes stop receiving fixes, security ones included, and
  nothing tells them.

### Copy from the workflow run's own list of tags

- **Pros**: no comparison between the two addresses.
- **Cons**: a copy that failed would stay incomplete until someone rebuilt its list. Comparing makes any later
  run finish the work of the ones that failed.

## Reasoning

The old address must never be able to block or alter a release. A separate workflow that reads what is already
public gives that.

## Trade-offs accepted

- The old address follows a few minutes after the new one, once the whole run has ended. A nightly's run also
  builds the desktop apps, about 30 minutes.
- An image that nobody can pull holds back its whole version at the old address. Installs there stay on the
  version before, which works, until the cause is fixed and the copy runs again.
- A registry moves one tag at a time. If GHCR fails between two images while `latest` moves, the old address
  serves two versions until the copy runs again. The run is red, and every image of the version is already there.
- One personal token has to be renewed when it expires.
- `sha-<short>` images and the chart's `--devel` channel no longer move at the old address. An install that
  follows them has to change its address: the changelog says so.

## Consequences

- A new package may start private. Its owner then makes it public, once at each address
  ([how to check](../features/docker-deployment.md#two-addresses-since-the-move)).
- The Compose files, the chart's defaults and the documentation still name the old address. They change once a
  release exists at the new one.
- Retiring the old address is deleting `old-address.yml`, `old_address.py` and `test_old_address.py`, then the
  secret. The maintainers decide when.
- `.github/tests/test_old_address.py` runs the script against a fake registry and checks which runs start it.
