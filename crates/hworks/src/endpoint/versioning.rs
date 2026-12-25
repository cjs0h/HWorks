#[derive(Clone, Debug)]
pub struct Versioning {
    prefix: String,
    at_end: bool,
    default_version: Option<u32>,
}

#[derive(Clone, Copy)]
pub(crate) enum VersionChoice {
    Default,
    Version(u32),
    Unversioned,
}

impl Default for Versioning {
    fn default() -> Self {
        Self {
            prefix: "v".to_owned(),
            at_end: false,
            default_version: None,
        }
    }
}

impl Versioning {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    pub fn at_end(mut self) -> Self {
        self.at_end = true;
        self
    }

    pub fn default_version(mut self, version: u32) -> Self {
        self.default_version = Some(version);
        self
    }

    pub(crate) fn check(&self, problems: &mut Vec<String>) {
        if self.prefix.contains(['/', '{', '}', '*', ':', '?', '#']) {
            problems.push(format!(
                "Versioning::prefix(\"{}\"): use plain text such as \"v\"",
                self.prefix
            ));
        }
    }

    pub(crate) fn version_of(&self, choice: VersionChoice) -> Option<u32> {
        match choice {
            VersionChoice::Default => self.default_version,
            VersionChoice::Version(version) => Some(version),
            VersionChoice::Unversioned => None,
        }
    }

    // `route_prefix` is empty, or starts with `/` and does not end with one.
    pub(crate) fn path(&self, route_prefix: &str, route: &str, version: Option<u32>) -> String {
        let route = match version {
            None => route.to_owned(),
            Some(version) => {
                let segment = format!("/{}{version}", self.prefix);
                if route == "/" {
                    segment
                } else if self.at_end {
                    format!("{}{segment}", route.trim_end_matches('/'))
                } else {
                    format!("{segment}{route}")
                }
            }
        };
        if route == "/" && !route_prefix.is_empty() {
            route_prefix.to_owned()
        } else {
            format!("{route_prefix}{route}")
        }
    }
}
