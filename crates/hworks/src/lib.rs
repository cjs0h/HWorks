#![forbid(unsafe_code)]

extern crate self as hworks;

mod app;
mod auth;
mod binding;
mod bus;
mod cache;
mod cookie_auth;
mod cors;
mod database;
mod digest;
mod discovery;
mod endpoint;
mod errors;
mod event_stream;
#[cfg(test)]
mod extension_points;
mod extensions;
mod file_response;
mod idempotency;
mod jobs;
mod log;
mod mapper;
mod openapi;
mod pipeline;
#[cfg(any(feature = "tls", feature = "remote"))]
mod post_quantum;
mod random_token;
mod rate_limit;
mod refresh_tokens;
#[cfg(feature = "remote")]
mod remote;
mod response;
mod server_cache;
mod services;
mod setting;
mod testing;
#[cfg(feature = "tls")]
mod tls;
mod upload;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod users;
mod validation;

pub mod prelude;

#[doc(hidden)]
#[path = "private.rs"]
pub mod __private;

pub use app::{App, Assembled, Model, Phase, Running, StartOptions};
pub use auth::{Access, Authenticator, Jwt, Principal, RequestHead, SignInScheme};
pub use binding::{FieldInfo, FieldKind, FieldSource, Request, RequestInfo, SpecialField};
pub use bus::{AnyCommand, Bus, Command, CommandStream, Event, Sender, StreamCommand, Wait};
pub use bus::{CommandHandler, CommandMiddleware, CommandNext, CommandOutcome};
pub use bus::{EventHandler, StreamHandler};
pub use cache::CacheSettings;
pub use cookie_auth::{CookieAuth, SignedIn, SignedOut};
pub use cors::Cors;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub use database::{DatabaseSource, Db};
pub use endpoint::{Config, Endpoint, EndpointGroup, EndpointMeta};
pub use endpoint::{GroupInfo, ResponseInfo, Versioning};
pub use errors::{ApiError, BoxError, FieldErrors, Problem, Result, StartupError};
pub use event_stream::{EventSender, EventStream};
pub use extensions::Extensions;
pub use file_response::FileResponse;
pub use jobs::NewJob;
pub use jobs::{Job, JobId, JobOptions, JobSettings, JobState, JobStore, Jobs};
pub use mapper::{FromEntity, ToEntity};
pub use openapi::RequiredHeaders;
pub use pipeline::{
    Around, BeforeAuth, BeforeRequest, BodyLimit, Call, CallerContext, CallerProcessor, Finisher,
    GlobalPostContext, GlobalPostProcessor, GlobalPreContext, GlobalPreProcessor, Next, Order,
    PostContext, PostProcessor, PreContext, PreProcessor, RequestFacts, RequestState,
};
pub use random_token::{RandomToken, TokenHash};
pub use refresh_tokens::{RefreshTokens, Renewal, TokenPair, TokenRequest, Tokens};
#[cfg(feature = "remote")]
pub use remote::{Remote, RemoteServer};
#[cfg(feature = "remote")]
pub use remote::{RemoteFailure, remote_failure};
pub use response::{Accepted, Created, NoContent, Raw, Reply, Respond, ResponseDoc};
pub use server_cache::{Cache, CacheStorage, CacheStore, OutputCache};
pub use services::inject::{Inject, Kind, Scope};
pub use services::{Services, Startup, Tasks};
pub use setting::{Env, Setting};
pub use testing::TestEvents;
pub use testing::{TestApp, TestRequest, TestResponse};
#[cfg(feature = "tls")]
pub use tls::{ClientCertificate, Tls};
pub use upload::{RawBody, UploadPart, UploadStream, UploadedFile};
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub use users::{PasswordHash, Passwords, UserEntity, Users, trimmed_lowercase};
// What the key of a `UserEntity` has to be. Named, so that rustc does not call that trait sealed.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[doc(hidden)]
pub use users::UserKey;
pub use validation::Validate;

#[cfg(feature = "bigdecimal")]
pub use bigdecimal;
#[cfg(feature = "chrono")]
pub use chrono;
#[cfg(feature = "ipnetwork")]
pub use ipnetwork;
#[cfg(feature = "mac_address")]
pub use mac_address;
#[cfg(feature = "rust_decimal")]
pub use rust_decimal;
#[cfg(feature = "time")]
pub use time;
#[cfg(feature = "tls")]
pub use tokio_rustls::rustls;
pub use url;
#[cfg(feature = "uuid")]
pub use uuid;

pub use hworks_macros::{command, command_handler, command_middleware, event, event_handler};
pub use hworks_macros::{dto, endpoint, mapper, processor, request, response, service};

pub use axum;
pub use axum::http;
pub use axum::http::StatusCode;
pub use regex;
pub use schemars;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub use sea_orm;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub use sea_orm_migration;
pub use serde;
pub use serde_json;
pub use tracing;
pub use validator::ValidationError;
