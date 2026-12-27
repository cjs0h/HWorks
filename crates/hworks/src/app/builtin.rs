use super::App;

#[cfg(test)]
mod tests;

// One line per built-in feature. Their start steps and hooks run in the order of these lines.
#[allow(clippy::let_and_return)]
pub(super) fn install(app: App) -> App {
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    let app = crate::database::install(app);
    #[cfg(all(test, feature = "sqlite"))]
    let app = crate::database::tests::install(app);
    #[cfg(test)]
    let app = tests::install(app);
    let app = crate::bus::install(app);
    #[cfg(feature = "remote")]
    let app = crate::remote::install(app);
    let app = crate::jobs::install(app);
    let app = crate::upload::install(app);
    let app = crate::rate_limit::install(app);
    let app = crate::cache::install(app);
    let app = crate::server_cache::install(app);
    let app = crate::refresh_tokens::install(app);
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    let app = crate::users::install(app);
    let app = crate::idempotency::install(app);
    app
}
