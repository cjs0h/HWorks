# Security policy

## Reporting a vulnerability

**Report it privately. Do not open a public issue or pull request for it.**

Open the **Security** tab of this repository and choose **Report a vulnerability**. Only you and the maintainers can see the report. If you cannot use that form, open an issue that says only that you need a private channel for a security report, with no detail of the problem.

Include:

- the version or commit of HWorks you used, and the features and database you turned on,
- a minimal request or program that shows the problem,
- the effect, and what an attacker needs for it: no account, an ordinary account, a certain setting.

Test only against applications of your own, and leave real credentials and personal data out of the report.

## What happens next

1. We confirm that we have the report.
2. We reproduce the problem, and may ask you for more. If we decide it is not a vulnerability, we tell you why.
3. We write the fix in private, with a test that fails without it.
4. We publish the fix together with an advisory, which credits you if you want it.

Please keep the details private until the fix is published.

## Supported versions

Before 1.0, only the latest version of each crate on crates.io gets fixes. To get one, run `cargo update` in your project, and `cargo install cargo-hworks` for the command. If the fix is in a new minor version, change the version in your `Cargo.toml` too.

Code that `cargo hworks` has already written into your project is yours, and updating HWorks does not change it. When a fix concerns generated code, the advisory says what to change by hand.

## What counts

A failure in any of these is a vulnerability, in the crates of this repository or in the code that `cargo hworks` generates:

- **Sign-in and access checks.** A caller gets in, or gets to something, that the application's rules refuse. This includes the key that two applications share for remote calls, the client certificates that `App::tls` asks for, and the origins named in `Cors`.
- **Isolation.** Data of one caller reaches another, for example through a stored response or an idempotency record.
- **Validation.** A request that breaks a `#[validate]` rule reaches `handle`.
- **Limits.** One client can make the server spend memory, time or connections beyond what the framework bounds.
- **Files.** A file name from a client leads `FileResponse::in_dir` out of its folder.
- **Logs and errors.** HWorks itself writes a request body, a header value, a credential (token, cookie, key, password) or binding-error text to a log line, or sends the cause of an error to a client.
- **The TypeScript client.** An OpenAPI document gets code of its own into the client generated from it.

## What does not count

- What the README lists under [Before you deploy](README.md#before-you-deploy), such as plain HTTP from `serve` without `App::tls`, or sign-in cookies, and access tokens without `RefreshTokens::sign_out_at_once`, that stay valid until they expire after a sign-out.
- An application that opens something itself: `allow_anonymous()` on an endpoint that should not have it, `shared()` on a stored response that holds private data, or `App::trust_forwarded_for()` when requests can arrive without passing the proxy.
- Request values in the server's own log when they come from the cause of a 500, or from the SQL statements that a `RUST_LOG` setting turns on.
- Many clients together filling the server. The limits bound what one client can take.
- A vulnerability in a dependency that HWorks does not make reachable. Report it to that project.

If you are not sure, report it privately anyway.
