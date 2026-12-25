use std::fmt;
use std::net::SocketAddr;

#[derive(Clone, Copy, Debug)]
pub struct Env(pub &'static str);

impl Env {
    pub fn or(self, fallback: impl Into<String>) -> Setting {
        Setting(Source::Env {
            name: self.0,
            fallback: Some(fallback.into()),
            secret: None,
        })
    }
}

#[derive(Clone)]
pub struct Setting(Source);

#[derive(Clone)]
enum Source {
    Literal(String),
    Env {
        name: &'static str,
        fallback: Option<String>,
        secret: Option<usize>,
    },
}

impl Setting {
    // For what holds a secret, so that no message suggests writing it into the source.
    // `least` is the fewest bytes it takes, or 0 where there is no rule.
    pub(crate) fn secret(mut self, least: usize) -> Self {
        if let Source::Env { secret, .. } = &mut self.0 {
            *secret = Some(least);
        }
        self
    }

    pub(crate) fn literal(&self) -> Option<&str> {
        match &self.0 {
            Source::Literal(value) => Some(value),
            Source::Env { .. } => None,
        }
    }

    // Where the value of a setting from the environment comes from, for a problem that says so
    // without showing it: a secret may have been put in the wrong variable.
    pub(crate) fn env_origin(&self) -> Option<String> {
        match &self.0 {
            Source::Literal(_) => None,
            Source::Env { name, .. } if std::env::var_os(name).is_some() => {
                Some(format!("the environment variable `{name}`"))
            }
            Source::Env { name, .. } => Some(format!("the fallback of Env(\"{name}\")")),
        }
    }

    // The addresses `serve` listens on. A problem says where the value came from and never
    // shows it: a secret may have been put in the wrong variable.
    pub(crate) async fn addresses(&self) -> Result<Vec<SocketAddr>, String> {
        let value = self.resolve()?;
        let found = tokio::net::lookup_host(value.as_str()).await;
        found.map(Iterator::collect).map_err(|error| {
            let origin = self.env_origin();
            let origin = origin.unwrap_or_else(|| "the value given".to_owned());
            format!("{origin} is not an address to listen on, such as 127.0.0.1:3000: {error}")
        })
    }

    pub(crate) fn resolve(&self) -> Result<String, String> {
        match &self.0 {
            Source::Literal(value) => Ok(value.clone()),
            Source::Env {
                name,
                fallback,
                secret,
            } => match std::env::var(name) {
                Ok(value) => Ok(value),
                Err(std::env::VarError::NotPresent) => fallback.clone().ok_or_else(|| {
                    let what = match *secret {
                        None => {
                            format!("set it, or give a fallback with Env(\"{name}\").or(\"..\")")
                        }
                        Some(0) => "set it".to_owned(),
                        Some(least) => format!("set it to a value of at least {least} bytes"),
                    };
                    format!("the environment variable `{name}` is not set: {what}")
                }),
                Err(std::env::VarError::NotUnicode(_)) => Err(format!(
                    "the environment variable `{name}` is not valid UTF-8"
                )),
            },
        }
    }
}

impl From<Env> for Setting {
    fn from(env: Env) -> Self {
        Self(Source::Env {
            name: env.0,
            fallback: None,
            secret: None,
        })
    }
}

impl From<String> for Setting {
    fn from(value: String) -> Self {
        Self(Source::Literal(value))
    }
}

impl From<&str> for Setting {
    fn from(value: &str) -> Self {
        Self(Source::Literal(value.to_owned()))
    }
}

impl From<&String> for Setting {
    fn from(value: &String) -> Self {
        Self(Source::Literal(value.clone()))
    }
}

impl From<SocketAddr> for Setting {
    fn from(value: SocketAddr) -> Self {
        Self(Source::Literal(value.to_string()))
    }
}

impl fmt::Debug for Setting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Source::Literal(_) => f.write_str("Setting(..)"),
            Source::Env { name, .. } => write!(f, "Env({name:?})"),
        }
    }
}
