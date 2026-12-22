# Contributing

Surfpool is developed in public and we appreciate contributions.

## Before you start

- Search existing issues and pull requests before opening a new one.
- Open an issue, or comment on an existing one, and wait for a maintainer to label it `accepted` before you write code. Agreeing on the approach first keeps a finished change from being rejected on scope.
- Set up [commit signing](https://docs.github.com/en/authentication/managing-commit-signature-verification/about-commit-signature-verification). Every commit in a Solana Foundation repository must be verified.
- Do not include secrets, private keys, or RPC URLs that contain API keys in issues, pull requests, commits, logs, or screenshots.

## Development setup

The Rust toolchain that builds Surfpool is pinned in [`rust-toolchain`](./rust-toolchain) and selected automatically. Formatting uses nightly `rustfmt`, which you need to install separately:

```sh
rustup toolchain install nightly --component rustfmt
```

On Debian or Ubuntu, install the system dependencies with:

```sh
sudo apt-get install -y libudev-dev clang libclang-dev
```

Run these checks before you open a pull request:

```sh
cargo +nightly fmt --all -- --check
cargo clippy --workspace --all-targets
cargo test --all --features ignore_tests_ci
```

The `ignore_tests_ci` feature skips tests that are unreliable in CI, many of which fork from mainnet over the network. If your change affects one of those tests, run it by name without the feature.

These commands don't cover the PostgreSQL storage backend, which CI tests against a PostgreSQL 15 server. If your change touches storage or the database, start a server and run the tests with the `postgres` feature:

```sh
docker run --rm -d --name surfpool-postgres -p 5432:5432 \
  -e POSTGRES_USER=surfpool -e POSTGRES_PASSWORD=surfpool -e POSTGRES_DB=surfpool_test \
  postgres:15
SURFPOOL_TEST_POSTGRES_URL=postgresql://surfpool:surfpool@localhost:5432/surfpool_test \
  cargo test --all --features "postgres,ignore_tests_ci"
docker stop surfpool-postgres
```

## Making a change

- Keep each pull request to one problem.
- When you change an RPC method, match Agave's behavior, and link to the Agave code or describe the response you compared against.
- Add or update tests when behavior changes.
- Update the documentation when the change affects users.
- Explain any new dependency.

## Pull requests

Fill in every section of the pull request template. The title must follow [Conventional Commits](https://www.conventionalcommits.org/), because it becomes the commit message on `main` and decides the next version. See [commit messages](./doc/releasing.md#commit-messages) for what each type does.

The `PR hygiene` workflow checks every pull request that a bot didn't open:

| Check | What it requires | If it fails | Applies to |
| --- | --- | --- | --- |
| Accepted issue linked | The description says `Fixes #<issue>` for an open issue labeled `accepted` | Labels the pull request `needs-issue` and closes it | Authors without write access |
| Commits signed | Every commit is verified | Requests changes until every commit is verified | Everyone |
| Pull request size | At most 1,000 added lines, not counting lockfiles and protocol `idl.json` files | Closes the pull request | Authors without write access |
| Restricted files unchanged | No changes to files under `.github/` | Closes the pull request | Authors without write access |
| Account age | A GitHub account at least 30 days old | Closes the pull request | Authors without write access |

Typos, broken links, and comment-only fixes don't need an issue. Write `Linked issue: trivial` in the description instead.

Tests count toward the size limit. Split a larger change into pull requests that can each be reviewed on their own, and describe the split in the issue. If a change can't be split, or needs to modify a file under `.github/`, explain why in a comment on the closed pull request. A maintainer can reopen it.

### If your pull request was closed for a missing issue

1. Get the issue labeled `accepted`.
2. Edit the pull request description to add `Fixes #<issue>`. If the line is already there, make any edit to the description, because labeling the issue doesn't re-run the check.

The check then removes the label and reopens the pull request. If the pull request was also closed for its size or for changing restricted files, a maintainer has to reopen it. Don't force-push while the pull request is closed, even to sign commits: GitHub can't reopen a pull request whose branch was force-pushed after it closed.

## AI use

You may use AI tools, but you are responsible for the result. Review the generated code, understand how it behaves, and run the same checks as for any other contribution. You must be able to explain every line of your diff without an LLM.

Before you open the pull request, look for these common problems in generated code:

- Comments that describe the previous behavior or the history of the change. Put that context in the pull request description.
- Comments that narrate what the code does. Explain why, and only where it isn't obvious.
- Refactoring that is unrelated to the change.
- Tests that restate the implementation or would still pass if the change were reverted.

When a maintainer asks a question or suggests a change, answer in your own words instead of pasting a model's response.

## License

By contributing, you agree that your contributions are licensed under the project's [LICENSE](./LICENSE).
