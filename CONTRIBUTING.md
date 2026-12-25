# Contributing to HWorks

Thank you for your interest in HWorks. This page says how to report a problem, and how to set up, test and propose a change.

**Found a vulnerability?** Do not open an issue. Report it as [SECURITY.md](SECURITY.md) describes.

Everyone who takes part follows the [code of conduct](CODE_OF_CONDUCT.md).

## Issues

Look through the open and closed issues first. If yours is not there, choose **New issue** and one of the forms:

- **Bug report**, for something that does not work as described. What helps most is the smallest endpoint or command that shows it.
- **Feature request**, for something new or a change to how HWorks works. Describe what you want to do, not only the solution.

For a question, open a blank issue. Remove secrets and personal data from everything you paste.

## Pull requests

For anything that changes behaviour or the public API, open an issue first, so that the design is agreed before you write the code. For a clear bug, a missing test or a mistake in the documentation, you can go straight to a pull request.

1. Fork the repository and make a branch from `master`.
2. Make one change per pull request, and follow the [code rules](#code-rules).
3. Add a test that fails without your change.
4. Update the documentation in the same pull request. What a user of HWorks sees is described in [README.md](README.md), [docs/cli.md](docs/cli.md) and [skills/hworks/SKILL.md](skills/hworks/SKILL.md).
5. Run the [checks](#checks), and the [ignored tests](#ignored-tests) that concern what you changed.
6. Open the pull request and fill in its template: what changes, why, and how you tested it. If it is not finished, open it as a draft.

CI runs the checks on Linux, the tests of the `cargo hworks` command on macOS too, and a build with the oldest supported Rust. It does not run the ignored tests, so say which of them you ran. A maintainer reviews the pull request once CI passes, and merges it. Push further commits to the same branch to answer a review.

Contributions are accepted under the [MIT licence](LICENSE) of the project.

## Setting up

You need:

- Rust 1.98 or newer, with `rustfmt` and `clippy`.
- A C compiler. Two dependencies, AWS-LC and SQLite, compile C code.

Some of the ignored tests need more: Docker or database servers, and Node with npm.

To see that your clone works, run one test file:

```sh
cargo test -p hworks --test routes
```

## Layout

| Path | Holds |
|---|---|
| `crates/hworks` | the framework |
| `crates/hworks-macros` | its attributes |
| `crates/cargo-hworks` | the `cargo hworks` command, its generators and their templates |
| `examples/users-api` | a whole application with sign-in, a database, tests and a generated client |
| `examples/remote-orders` | two applications that call each other |
| `fixtures/` | small crates that the tests build and run |
| `docs/cli.md` | the guide to the `cargo hworks` command |
| `skills/hworks` | a skill that teaches AI coding agents to build with HWorks |

## Checks

A change must pass all five:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo test -p hworks
cargo check -p hworks --no-default-features
```

The last two look alike but are not. `cargo test -p hworks` runs the tests without the database features, where some of them expect something else. `cargo check` builds the library without what the test dependencies turn on.

On a machine with 12 cores the five take about ten minutes: cargo runs about a hundred test binaries one after another, and many tests wait on real timeouts. While you work, run only the test file of what you are changing, as under [Setting up](#setting-up).

A few tests exist only on Unix, and some only on Linux. If your change touches connections, limits, files or shutdown, say in the pull request which system you tested on.

## Ignored tests

Tests that need more than Rust and a C compiler are marked `#[ignore]` with the reason. The normal checks skip them. Run those of the package you changed:

| Package | Command | Needs |
|---|---|---|
| `hworks` | `cargo test -p hworks --all-features -- --ignored` | the database servers, `curl` and the network |
| `cargo-hworks` | `cargo test -p cargo-hworks -- --ignored` | the database servers, Node, npm and the network |
| `examples/users-api` | `cargo test -p example-users-api -- --ignored` | the database servers, Node, npm and the network |
| `examples/remote-orders` | `cargo test -p example-remote-orders -- --ignored` | the PostgreSQL server |

The tests of `cargo-hworks` take the longest, because many of them compile a whole generated project. All the ignored tests together take longer than the checks.

To run only some of them, add a part of their name after `--ignored`.

### Database servers

The tests find the servers through three variables. Each test creates a database of its own and drops it at the end, so the user in the URL must be allowed to do both. Do not point them at a server that holds data you need.

Start throwaway servers:

```sh
docker run -d --rm --name hworks-postgres -p 127.0.0.1:55432:5432 -e POSTGRES_PASSWORD=hworks-test postgres:18.6
docker run -d --rm --name hworks-mysql -p 127.0.0.1:53306:3306 -e MYSQL_ROOT_PASSWORD=hworks-test mysql:8.4
docker run -d --rm --name hworks-mariadb -p 127.0.0.1:53307:3306 -e MARIADB_ROOT_PASSWORD=hworks-test mariadb:11.8
```

Name them to the tests. Some tests need the URL in this form, with `127.0.0.1`, a port and a password:

```sh
export HWORKS_TEST_POSTGRES_URL=postgres://postgres:hworks-test@127.0.0.1:55432/postgres
export HWORKS_TEST_MYSQL_URL=mysql://root:hworks-test@127.0.0.1:53306/mysql
export HWORKS_TEST_MARIADB_URL=mysql://root:hworks-test@127.0.0.1:53307/mysql
```

Give the servers a moment to start before you run the tests. When you are done, stop them, which also removes them:

```sh
docker stop hworks-postgres hworks-mysql hworks-mariadb
```

### Compiler messages

The tests in `crates/hworks/tests/ui` compare the compiler's messages with recorded ones, and the recording is of stable Rust 1.100. On another version the normal checks skip them, but `--ignored` runs them, and they can fail on wording alone. That is not a fault of your change.

If you change a message on purpose, record the output again with Rust 1.100. The command is in `crates/hworks/tests/ui.rs`. Move the recording to another release only in a pull request of its own.

## Code rules

- No unsafe code: the crates say `#![forbid(unsafe_code)]`.
- No `todo!` or `unimplemented!`.
- A new rule comes with a test that fails without it.
- Whatever a client can trigger is bounded in size, time and count.
- The framework's own log lines carry no request body, header value or binding-error text.
- Errors sent to clients carry no internal detail.
- Few comments, only where the reason is not visible in the code.
- Commit messages say what changed, in plain words.
