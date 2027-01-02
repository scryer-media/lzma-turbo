# Publishing

Only the release owner can publish. Run the [release workflow](../.github/workflows/release.yml)
manually from `main`. Pushing a tag no longer starts a release.

## Setup and migration from tag publishing

1. In OpenTofu, set the release owner and verify that the repository Actions
   variable `RELEASE_OWNER_ID` contains that account's **numeric GitHub ID**.
   The owner can check their ID with `gh api user --jq .id`. An organization
   Actions variable shared with this repository also works. A login, secret
   or environment-scoped variable cannot satisfy the guard. It runs
   before any job enters an environment. If the ID is missing or mismatched,
   the workflow skips every job. Only the original owner can rerun it.
2. Use OpenTofu to restrict the `crates-io` environment to the `main` branch.
   Remove any old `v*` tag policy. The release owner must be the sole reviewer,
   with self-approval allowed and administrator bypass disabled.
3. Verify the [crates.io trusted publisher](https://crates.io/crates/lzma-turbo/settings/new-trusted-publisher)
   for `scryer-media/lzma-turbo`, workflow `release.yml`, environment
   `crates-io`. The publish job uses OIDC for a short-lived token.
   Only the GitHub release job requests `contents: write`.

## Each release

1. Prepare a pull request for `main` with these changes.
   - Set `version` in `Cargo.toml` and in `tools/lzma-bench/Cargo.toml`, and
     refresh `Cargo.lock`.
   - Head the version's `CHANGELOG.md` section `## 0.3.0`. A date or other
     text after the version is optional.
   - Update the dependency lines in `README.md` if the major.minor changed.
   - Sign the commits and merge through a pull request. Wait for the `ci`
     push run on the exact `main` commit to pass, including `ci-complete`.
2. Actions → `release` → Run workflow, branch `main`, `dry_run` left on. The
   run checks the package without publishing. It skips branches other than
   `main`. It rejects a version below the newest on crates.io, a missing
   changelog section, a tag `v<version>` at another commit,
   a commit whose `ci-complete` is not green, a public API change larger
   than the version bump (`cargo semver-checks`), and a crate that does not
   package.
3. Run it again on the same commit with `dry_run` off. Review the commit
   and approve the `crates-io` deployment. The workflow publishes to crates.io,
   then creates the tag `v<version>` at the verified commit and the release with
   the changelog section as its notes. A run that fails after the upload can
   be rerun. A version already on crates.io, a tag already at that commit and
   a release that already exists are all taken as done.

`sevenz-turbo` is released separately once this version is on crates.io.

## Local checks

`cargo xtask release --dry-run` checks the checkout, runs tests and checks
packaging. Add `--skip-tests` to omit native tests and doctests locally.
These checks cannot publish or create a tag. Both `cargo xtask release` without
`--dry-run` and the retired `--publish` option exit with an error before
running checks. Use the manual workflow above to publish.
