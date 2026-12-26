// Whom a request comes from, for the limits on what one caller may leave in memory.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::ConnectInfo;

use crate::auth::{Principal, RequestHead};
use crate::digest::{Digest, digest};
use crate::rate_limit::{Limits, site};

tokio::task_local! {
    // Of the request that this task works for.
    static CURRENT: Option<Caller>;
}

#[derive(Clone)]
pub(crate) enum Caller {
    SignedIn(Arc<Principal>),
    // Callers who are not signed in are told apart by address, where one is known.
    From(Option<IpAddr>),
}

impl Caller {
    pub(crate) fn of(
        principal: Option<&Arc<Principal>>,
        head: &RequestHead,
        limits: &Limits,
    ) -> Self {
        if let Some(principal) = principal {
            return Self::SignedIn(principal.clone());
        }
        let peer = head.extensions.get::<ConnectInfo<SocketAddr>>();
        Self::From(limits.client_address(&head.headers, peer.map(|peer| peer.0)))
    }

    pub(crate) fn digest(&self) -> Digest {
        match self {
            Self::SignedIn(principal) => digest([&[1][..], principal.id().as_bytes()]),
            Self::From(address) => {
                let address = address.map(|address| address.to_string());
                digest([&[0][..], address.unwrap_or_default().as_bytes()])
            }
        }
    }

    // For what is kept in memory for all callers: the site of one who is not signed in.
    pub(crate) fn sharing(&self) -> Self {
        match self {
            Self::From(Some(address)) => Self::From(Some(site(*address))),
            caller => caller.clone(),
        }
    }

    // Runs `work` as work for this caller.
    pub(super) fn serve<F: Future>(self, work: F) -> impl Future<Output = F::Output> {
        CURRENT.scope(Some(self), work)
    }

    // `None` outside every request.
    pub(crate) fn current() -> Option<Self> {
        CURRENT.try_with(Clone::clone).ok().flatten()
    }
}

// `work` for the caller that this task works for, in a task of its own.
pub(crate) fn passed_on<F: Future>(work: F) -> impl Future<Output = F::Output> {
    CURRENT.scope(Caller::current(), work)
}
