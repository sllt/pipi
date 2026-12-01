#![forbid(unsafe_code)]

//! Ergonomic Axum extractors for resolving typed [`taozi::ActorRef`] handles from [`AppContext`].

use std::ops::Deref;

use axum::{
    extract::{FromRef, FromRequestParts},
    http::request::Parts,
};

use crate::{app::AppContext, Error};

/// Associates an [`taozi::Actor`] type with a stable logical path inside the application's
/// [`taozi::ActorSystem`] (for example `"pipi/app/order_book"`).
pub trait NamedActor: taozi::Actor {
    /// Logical Taozi `Ref` path where this actor is registered.
    const PATH: &'static str;
}

/// Zero-lock Axum extractor wrapping a logical [`taozi::ActorRef<A>`].
///
/// Works identically for both Tier A (`Shared`) and Tier B (`Pinned`, `!Send`) actors,
/// and supports both direct extraction (`ActorHandle(actor): ActorHandle<MyActor>`)
/// and `State(ActorHandle(actor)): State<ActorHandle<MyActor>>`.
pub struct ActorHandle<A: taozi::Actor>(pub taozi::ActorRef<A>);

impl<A: taozi::Actor> Clone for ActorHandle<A> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<A: taozi::Actor> std::fmt::Debug for ActorHandle<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ActorHandle").field(&self.0).finish()
    }
}

impl<A: taozi::Actor> Deref for ActorHandle<A> {
    type Target = taozi::ActorRef<A>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<A: NamedActor> FromRef<AppContext> for ActorHandle<A> {
    fn from_ref(ctx: &AppContext) -> Self {
        let actor_ref = ctx
            .actors
            .actor_ref::<A>(A::PATH)
            .expect("NamedActor::PATH must be a valid Taozi logical path");
        Self(actor_ref)
    }
}

impl<A: NamedActor> FromRequestParts<AppContext> for ActorHandle<A> {
    type Rejection = Error;

    async fn from_request_parts(
        _parts: &mut Parts,
        state: &AppContext,
    ) -> std::result::Result<Self, Self::Rejection> {
        let actor_ref = state.actors.actor_ref::<A>(A::PATH).map_err(|err| {
            Error::Message(format!(
                "invalid NamedActor::PATH `{}` for `{}`: {err}",
                A::PATH,
                A::name()
            ))
        })?;
        Ok(Self(actor_ref))
    }
}
