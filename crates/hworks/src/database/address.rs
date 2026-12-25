//! The database URL: what hworks takes from it, what it refuses, and what may be shown of it.
//! The drivers log parameters they do not know, so they get only those listed here, and no
//! message ever has more of a URL than its scheme and host.

#[cfg(any(feature = "postgres", feature = "mysql"))]
use std::net::IpAddr;

use percent_encoding::percent_decode_str;
use url::Url;

use crate::errors::StartupError;

const ENCODE: &str = "percent-encode `&`, `?`, `#`, `/`, `@` and `;` in the password";

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Driver {
    Postgres,
    Mysql,
    Sqlite,
}

type Check = fn(&str) -> bool;

impl Driver {
    fn name(self) -> &'static str {
        match self {
            Driver::Postgres => "PostgreSQL",
            Driver::Mysql => "MySQL",
            Driver::Sqlite => "SQLite",
        }
    }

    // The parameters a URL may have, by their exact names, and what each takes.
    fn parameters(self) -> &'static [(&'static str, Check)] {
        match self {
            Driver::Postgres => &[
                ("sslmode", |v| {
                    one_of(
                        v,
                        &[
                            "disable",
                            "allow",
                            "prefer",
                            "require",
                            "verify-ca",
                            "verify-full",
                        ],
                    )
                }),
                ("sslrootcert", text),
                ("sslcert", text),
                ("sslkey", text),
                ("host", |v| v.starts_with('/') || host_name(v)),
                ("port", |v| v.parse::<u16>().is_ok()),
                ("user", text),
                ("dbname", text),
                ("password", text),
                ("application_name", text),
                ("statement-cache-capacity", number),
            ],
            Driver::Mysql => &[
                ("ssl-mode", |v| {
                    one_of(
                        v,
                        &[
                            "DISABLED",
                            "PREFERRED",
                            "REQUIRED",
                            "VERIFY_CA",
                            "VERIFY_IDENTITY",
                        ],
                    )
                }),
                ("ssl-ca", text),
                ("ssl-cert", text),
                ("ssl-key", text),
                ("socket", |v| v.starts_with('/') && text(v)),
                ("password", text),
                ("charset", word),
                ("collation", word),
                ("statement-cache-capacity", number),
            ],
            Driver::Sqlite => &[
                ("mode", |v| one_of(v, &["ro", "rw", "rwc", "memory"])),
                ("cache", |v| one_of(v, &["private", "shared"])),
                ("immutable", |v| one_of(v, &["true", "false", "1", "0"])),
            ],
        }
    }
}

fn one_of(value: &str, choices: &[&str]) -> bool {
    choices
        .iter()
        .any(|choice| value.eq_ignore_ascii_case(choice))
}

fn text(value: &str) -> bool {
    !value.chars().any(char::is_control)
}

fn word(value: &str) -> bool {
    value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn number(value: &str) -> bool {
    value.parse::<u32>().is_ok()
}

fn host_name(value: &str) -> bool {
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

/// A database URL that was checked.
pub(super) struct Address {
    pub(super) driver: Driver,
    scheme: String,
    host: String,
    // The URL as the driver gets it: the password is kept apart.
    pub(super) bare: String,
    pub(super) password: Option<String>,
    user: String,
    database: String,
    // The files the parameters name.
    files: Vec<String>,
}

pub(super) fn problem(why: impl std::fmt::Display) -> StartupError {
    StartupError::new(format!("App::database: {why}"))
}

impl Address {
    pub(super) fn read(url: &str) -> Result<Self, StartupError> {
        // No message here repeats the URL, which may hold a password.
        let parsed = Url::parse(url).map_err(|error| {
            problem(format!(
                "the database URL is not valid ({error}): write it as \
                 postgres://user:password@host/name, mysql://user:password@host/name \
                 or sqlite:app.db?mode=rwc, and {ENCODE}"
            ))
        })?;
        let (driver, feature, compiled) = match parsed.scheme() {
            "postgres" | "postgresql" => (Driver::Postgres, "postgres", cfg!(feature = "postgres")),
            "mysql" => (Driver::Mysql, "mysql", cfg!(feature = "mysql")),
            "sqlite" => (Driver::Sqlite, "sqlite", cfg!(feature = "sqlite")),
            other => {
                return Err(problem(format!(
                    "`{other}:` is not a database HWorks knows: use postgres:, mysql: \
                     (MariaDB too) or sqlite:"
                )));
            }
        };
        if driver != Driver::Sqlite {
            if !parsed.has_authority() {
                return Err(problem(format!(
                    "write the database URL as {feature}://user:password@host/name"
                )));
            }
            // An unencoded `/`, `?` or `#` in a password ends the host early and leaves the
            // rest of the password where the driver and a message would take it for something
            // else.
            if at_sign_after_host(&parsed) {
                return Err(problem(format!(
                    "the database URL has an `@` after its host: {ENCODE}"
                )));
            }
        }
        if !compiled {
            return Err(problem(format!(
                "add the `{feature}` feature to the HWorks dependency to use a {feature}: URL"
            )));
        }
        match driver {
            Driver::Sqlite => Self::file(url, parsed.scheme()),
            _ => Self::server(driver, parsed),
        }
    }

    fn file(url: &str, scheme: &str) -> Result<Self, StartupError> {
        // Split as the driver splits it.
        let query = url.split_once('?').map_or("", |(_, query)| query);
        let parameters: Vec<_> = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        check(Driver::Sqlite, &parameters)?;
        Ok(Self {
            driver: Driver::Sqlite,
            scheme: scheme.to_owned(),
            host: String::new(),
            bare: url.to_owned(),
            password: None,
            user: String::new(),
            database: String::new(),
            files: Vec::new(),
        })
    }

    fn server(driver: Driver, mut url: Url) -> Result<Self, StartupError> {
        if url.fragment().is_some() {
            return Err(problem(format!("the database URL has a `#`: {ENCODE}")));
        }
        let path = url.path();
        let name = path.strip_prefix('/').unwrap_or(path);
        if name.contains(['/', ';']) {
            return Err(problem(format!(
                "the database name in the URL has a `/` or `;`: give parameters after `?`, and \
                 {ENCODE}"
            )));
        }
        let mut database = decoded(name);
        let mut host = url.host_str().unwrap_or_default().to_owned();
        if !is_host(driver, &host) {
            return Err(problem(format!(
                "the host in the database URL is not a host name or address: {ENCODE}"
            )));
        }
        let mut user = decoded(url.username());
        let mut password = url.password().map(decoded);
        let parameters: Vec<_> = url.query_pairs().into_owned().collect();
        check(driver, &parameters)?;

        // A later parameter wins, and all win over the places before them.
        let mut files = Vec::new();
        for (name, value) in &parameters {
            match name.as_str() {
                "password" => password = Some(value.clone()),
                "user" => user = value.clone(),
                "dbname" => database = value.clone(),
                "host" if host.is_empty() => host = value.clone(),
                "sslrootcert" | "sslcert" | "sslkey" | "ssl-ca" | "ssl-cert" | "ssl-key"
                | "socket" => files.push(value.clone()),
                _ => {}
            }
        }
        // Fails only without a host, where the URL has no password to take out.
        let _ = url.set_password(None);
        url.set_query(None);
        let mut rest = parameters
            .iter()
            .filter(|(name, _)| name != "password")
            .peekable();
        if rest.peek().is_some() {
            url.query_pairs_mut().extend_pairs(rest);
        }
        let address = Self {
            driver,
            scheme: url.scheme().to_owned(),
            host,
            bare: url.into(),
            password,
            user,
            database,
            files,
        };
        address.check_protection(&parameters)?;
        Ok(address)
    }

    // How a connection to another machine is protected is said, not left to a driver that
    // falls back to none.
    #[allow(unused_variables, unreachable_code)]
    fn check_protection(&self, parameters: &[(String, String)]) -> Result<(), StartupError> {
        let (mode, root, checking, tls, choices) = match self.driver {
            Driver::Postgres => (
                "sslmode",
                "sslrootcert",
                ["verify-ca", "verify-full"],
                ["sslrootcert", "sslcert", "sslkey"],
                "`sslmode=verify-full` to check the server's certificate and name \
                 (recommended), `sslmode=require` to encrypt without checking the certificate, \
                 or `sslmode=disable` for no encryption on a private network",
            ),
            _ => (
                "ssl-mode",
                "ssl-ca",
                ["VERIFY_CA", "VERIFY_IDENTITY"],
                ["ssl-ca", "ssl-cert", "ssl-key"],
                "`ssl-mode=VERIFY_IDENTITY` to check the server's certificate and name \
                 (recommended), `ssl-mode=REQUIRED` to encrypt without checking the \
                 certificate, or `ssl-mode=DISABLED` for no encryption on a private network",
            ),
        };
        let in_url = |wanted: &str| {
            let found = parameters.iter().rev().find(|(name, _)| name == wanted);
            found.map(|(_, value)| value.clone())
        };
        let value = |wanted: &str| in_url(wanted).or_else(|| self.environment(wanted));
        let chosen = value(mode);
        let chosen = chosen.as_deref();
        // The other modes take any server, whatever authority the URL names.
        if value(root).is_some() && chosen.is_some_and(|mode| !one_of(mode, &checking)) {
            let named = match in_url(root) {
                Some(_) => "the database URL",
                None => "PGSSLROOTCERT",
            };
            return Err(problem(format!(
                "{named} names a root certificate, which is checked only with `{mode}={}` \
                 (recommended) or `{mode}={}`",
                checking[1], checking[0]
            )));
        }
        let falls_back = chosen.is_none_or(|mode| one_of(mode, &["allow", "prefer", "preferred"]));
        let unsaid = chosen.is_none() && tls.iter().any(|name| value(name).is_some());
        if unsaid || (falls_back && !self.on_this_machine()?) {
            return Err(problem(format!(
                "say how the connection is protected, with {choices}"
            )));
        }
        Ok(())
    }

    // What the PostgreSQL driver takes from the environment where the URL says nothing. MySQL's
    // takes none of these. A value it does not know it passes over, and so does this.
    fn environment(&self, parameter: &str) -> Option<String> {
        let variable = match parameter {
            "sslmode" => "PGSSLMODE",
            "sslrootcert" => "PGSSLROOTCERT",
            "sslcert" => "PGSSLCERT",
            "sslkey" => "PGSSLKEY",
            _ => return None,
        };
        let value = std::env::var(variable).ok()?;
        let mut known = self.driver.parameters().iter();
        known
            .any(|(name, takes)| *name == parameter && takes(&value))
            .then_some(value)
    }

    // Asked of the driver's own reading of the URL, which knows its environment variables and
    // the socket it uses when no host is named.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    fn on_this_machine(&self) -> Result<bool, StartupError> {
        #[cfg(feature = "postgres")]
        if self.driver == Driver::Postgres {
            let options: sea_orm::sqlx::postgres::PgConnectOptions = self.options()?;
            if options.get_socket().is_some() || options.get_host().starts_with('/') {
                return Ok(true);
            }
            // PGHOSTADDR, if set, is where a TCP connection really goes.
            let address = std::env::var("PGHOSTADDR").ok();
            let address = address.and_then(|address| address.parse::<IpAddr>().ok());
            return Ok(address.map_or_else(
                || this_machine(options.get_host()),
                |address| address.is_loopback(),
            ));
        }
        #[cfg(feature = "mysql")]
        if self.driver == Driver::Mysql {
            let options: sea_orm::sqlx::mysql::MySqlConnectOptions = self.options()?;
            return Ok(options.get_socket().is_some() || this_machine(options.get_host()));
        }
        Ok(true)
    }

    #[cfg(not(any(feature = "postgres", feature = "mysql")))]
    fn on_this_machine(&self) -> Result<bool, StartupError> {
        Ok(true)
    }

    // The driver's settings for this URL, without the password.
    pub(super) fn options<T: std::str::FromStr>(&self) -> Result<T, StartupError> {
        // The driver's own message could repeat the URL.
        self.bare.parse().map_err(|_| {
            problem(format!(
                "the {} driver cannot read the database URL",
                self.driver.name()
            ))
        })
    }

    /// The scheme and the host.
    pub(super) fn shown(&self) -> String {
        match self.driver {
            Driver::Sqlite => format!("{}:", self.scheme),
            _ => format!("{}://{}", self.scheme, self.host),
        }
    }

    pub(super) fn in_memory(&self) -> bool {
        self.driver == Driver::Sqlite
            && (self.bare.contains(":memory:") || self.parameter_is("mode", &["memory"]))
    }

    pub(super) fn read_only(&self) -> bool {
        self.parameter_is("mode", &["ro"]) || self.parameter_is("immutable", &["true", "1"])
    }

    fn parameter_is(&self, name: &str, values: &[&str]) -> bool {
        let query = self.bare.split_once('?').map_or("", |(_, query)| query);
        url::form_urlencoded::parse(query.as_bytes())
            .any(|(found, value)| found == name && one_of(&value, values))
    }

    /// `text` without what the URL holds: a database's own messages can quote any of it.
    pub(super) fn scrub(&self, text: &str) -> String {
        // The names first: the password may be a part of one.
        let mut text = hide_word(&hide_word(text, &self.user), &self.database);
        let secrets = self.password.iter().chain(&self.files);
        for secret in secrets.filter(|secret| !secret.is_empty()) {
            text = text.replace(secret, "***");
        }
        text
    }
}

// Replaces `word` where it stands by itself, so that a short one does not garble the rest.
fn hide_word(text: &str, word: &str) -> String {
    if word.is_empty() {
        return text.to_owned();
    }
    let within = |c: char| c.is_alphanumeric() || c == '_';
    let mut hidden = String::new();
    let mut kept = 0;
    for (at, found) in text.match_indices(word) {
        let end = at + found.len();
        if !text[..at].ends_with(within) && !text[end..].starts_with(within) {
            hidden.push_str(&text[kept..at]);
            hidden.push_str("***");
            kept = end;
        }
    }
    hidden.push_str(&text[kept..]);
    hidden
}

fn decoded(part: &str) -> String {
    percent_decode_str(part).decode_utf8_lossy().into_owned()
}

// A host name or address, or for PostgreSQL the percent-encoded path of a socket. What a
// password cut short by an unencoded character leaves there is none of them.
fn is_host(driver: Driver, host: &str) -> bool {
    (host.starts_with('[') && host.ends_with(']'))
        || (driver == Driver::Postgres && decoded(host).starts_with('/'))
        || (host_name(host) && !host.contains(':'))
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn this_machine(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

// Checks each parameter against what the driver may get. A refusal names neither a parameter
// that is not on the list nor any value: both may be parts of a password.
fn check(driver: Driver, parameters: &[(String, String)]) -> Result<(), StartupError> {
    let allowed = driver.parameters();
    for (position, (name, value)) in parameters.iter().enumerate() {
        let Some((name, takes)) = allowed.iter().find(|(allowed, _)| allowed == name) else {
            let names: Vec<&str> = allowed.iter().map(|(name, _)| *name).collect();
            return Err(problem(format!(
                "parameter {} of the database URL is not one hworks passes to {}, which takes {}; \
                 if it is part of the password, {ENCODE}",
                position + 1,
                driver.name(),
                names.join(", ")
            )));
        };
        if !takes(value) {
            return Err(problem(format!(
                "`{name}` in the database URL has a value it does not take; if that is part of \
                 the password, {ENCODE}"
            )));
        }
    }
    Ok(())
}

fn at_sign_after_host(url: &Url) -> bool {
    url.path().contains('@')
        || url
            .fragment()
            .is_some_and(|fragment| fragment.contains('@'))
        || url.query().is_some_and(|query| {
            query
                .split('&')
                .any(|part| !part.starts_with("password=") && part.contains('@'))
        })
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)] // which tests run depends on the features
    use super::{Address, hide_word};

    // No mode is asked for on this machine: the driver's own stays.
    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn a_url_of_this_machine_needs_no_mode() {
        for url in [
            "postgres://app@localhost/app",
            "postgres://app@LOCALHOST:5432/app",
            "postgres://app@127.0.0.1/app",
            "postgres://app@127.5.5.5/app",
            "postgres://app@[::1]:5432/app",
            "postgres://app@%2Fvar%2Frun%2Fpostgresql/app",
            "postgres://app@db.invalid/app?host=/tmp",
            "postgres://app@localhost/app?sslmode=prefer",
            "mysql://app@localhost/app",
            "mysql://app@127.0.0.1/app",
            "mysql://app@[::1]/app",
            "mysql://app@db.invalid/app?socket=/tmp/mysql.sock",
        ] {
            if let Err(problem) = Address::read(url) {
                panic!("{url}: {problem}");
            }
        }
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn the_password_is_kept_apart_and_only_the_scheme_and_host_are_shown() {
        for url in [
            "postgres://app:s3c%40ret@db.internal:5432/app?sslmode=require",
            "postgres://app@db.internal/app?password=s3c%40ret&sslmode=require",
            "postgres://db.internal/app?user=app&password=s3c%40ret&sslmode=require",
            "mysql://app:s3c%40ret@db.internal/app?ssl-mode=REQUIRED",
            "mysql://app@db.internal/app?password=s3c%40ret&ssl-mode=REQUIRED",
        ] {
            let address = Address::read(url).unwrap();
            assert_eq!(address.password.as_deref(), Some("s3c@ret"), "{url}");
            assert!(!address.bare.contains("s3c"), "{}", address.bare);
            assert!(!address.bare.contains("password"), "{}", address.bare);
            assert!(address.shown().ends_with("://db.internal"), "{url}");
            assert_eq!(
                address.scrub("s3c@ret for app of application app_db"),
                "*** for *** of application app_db"
            );
        }
        assert_eq!(Address::read("sqlite:app.db").unwrap().shown(), "sqlite:");
    }

    // libpq and sqlx take the last of a repeated parameter.
    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn the_last_of_a_repeated_parameter_counts() {
        for (start, verified, falls_back) in [
            (
                "postgres://app:pw@db.example.com/app?sslmode",
                "verify-full",
                "prefer",
            ),
            (
                "mysql://app:pw@db.example.com/app?ssl-mode",
                "VERIFY_IDENTITY",
                "PREFERRED",
            ),
        ] {
            let name = start.rsplit('?').next().unwrap();
            let url = |first: &str, last: &str| format!("{start}={first}&{name}={last}");
            assert!(Address::read(&url(verified, falls_back)).is_err(), "{name}");
            assert!(Address::read(&url(falls_back, verified)).is_ok(), "{name}");
        }
        let url = "postgres://app:one@db.example.com/app?sslmode=require&password=two&password=s3c";
        assert_eq!(Address::read(url).unwrap().password.as_deref(), Some("s3c"));
    }

    // A certificate authority that the mode does not look at would let any server in.
    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn a_root_certificate_needs_a_mode_that_checks_it() {
        for (start, root, checking, unchecking) in [
            (
                "postgres://app:pw@db.example.com/app",
                "sslmode",
                ["verify-ca", "verify-full"],
                &["disable", "allow", "prefer", "require"][..],
            ),
            (
                "mysql://app:pw@db.example.com/app",
                "ssl-mode",
                ["VERIFY_CA", "VERIFY_IDENTITY"],
                &["DISABLED", "PREFERRED", "REQUIRED"][..],
            ),
        ] {
            let authority = if root == "sslmode" {
                "sslrootcert=/ca.pem"
            } else {
                "ssl-ca=/ca.pem"
            };
            for mode in checking {
                let url = format!("{start}?{root}={mode}&{authority}");
                assert!(Address::read(&url).is_ok(), "{url}");
            }
            let modes = unchecking
                .iter()
                .map(|mode| format!("{root}={mode}&{authority}"));
            for query in modes.chain([authority.to_owned()]) {
                let problem = Address::read(&format!("{start}?{query}")).err();
                let problem = problem
                    .map(|problem| problem.to_string())
                    .unwrap_or_default();
                assert!(problem.contains(checking[1]), "{query}: {problem}");
            }
        }
    }

    // In a process of its own: PGHOSTADDR is the process's, and the driver reads it.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_connection_goes_where_pghostaddr_says() {
        const NAME: &str = "database::address::tests::a_connection_goes_where_pghostaddr_says";
        if std::env::var_os("HWORKS_HOSTADDR").is_some() {
            assert!(Address::read("postgres://app:pw@localhost/app").is_err());
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME])
            .env("HWORKS_HOSTADDR", "set")
            .env("PGHOSTADDR", "192.0.2.1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && said.contains("1 passed"),
            "{said}"
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn the_variables_the_driver_reads_count_as_parameters_do() {
        const NAME: &str =
            "database::address::tests::the_variables_the_driver_reads_count_as_parameters_do";
        const PLAIN: &str = "postgres://app:pw@db.internal/app";
        let refusal = |url: &str| Address::read(url).err().map(|p| p.to_string());
        let Ok(case) = std::env::var("HWORKS_CASE") else {
            // Each in a process of its own: the variables are the process's.
            for (case, variable, value) in [
                ("root", "PGSSLROOTCERT", "/ca.pem"),
                ("mode", "PGSSLMODE", "verify-full"),
                ("unknown", "PGSSLMODE", "verfy-full"),
                ("certificate", "PGSSLCERT", "/client.pem"),
            ] {
                let child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", NAME])
                    .env("HWORKS_CASE", case)
                    .env(variable, value)
                    .output()
                    .unwrap();
                let said = String::from_utf8_lossy(&child.stdout);
                assert!(
                    child.status.success() && said.contains("1 passed"),
                    "{case}: {said}"
                );
            }
            return;
        };
        match case.as_str() {
            "root" => {
                let said = refusal(&format!("{PLAIN}?sslmode=require")).unwrap_or_default();
                assert!(said.contains("PGSSLROOTCERT names a root"), "{said}");
                assert_eq!(refusal(&format!("{PLAIN}?sslmode=verify-full")), None);
            }
            "mode" => assert_eq!(refusal(PLAIN), None),
            "unknown" => assert!(refusal(PLAIN).is_some()),
            _ => assert!(refusal("postgres://app:pw@localhost/app").is_some()),
        }
    }

    #[test]
    fn only_whole_words_are_hidden() {
        assert_eq!(
            hide_word("app, apps and my_app at 'app'", "app"),
            "***, apps and my_app at '***'"
        );
        assert_eq!(hide_word("unchanged", ""), "unchanged");
    }
}
