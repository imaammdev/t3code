//! The table of RPC methods a connection can call.
//!
//! Handlers work on untyped JSON here. Typed payloads and results are layered on top once the
//! contract schemas are ported.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::{BoxStream, Stream, StreamExt};
use serde_json::Value;

/// One call as a handler sees it.
#[derive(Debug, Clone)]
pub struct Call {
    pub payload: Value,
    /// The connection's headers followed by the request's own.
    pub headers: Vec<(String, String)>,
}

/// How a handler fails.
#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// An error declared in the RPC's schema, already encoded.
    Fail(Value),
    /// An unexpected failure, reported to the client as a defect.
    Die(Value),
}

/// A unary result. A void success is `Value::Null`.
pub type UnaryResult = Result<Value, Failure>;
pub type StreamItem = Result<Value, Failure>;

type UnaryFn<C> = Arc<dyn Fn(C, Call) -> BoxFuture<'static, UnaryResult> + Send + Sync>;
type StreamFn<C> = Arc<dyn Fn(C, Call) -> BoxStream<'static, StreamItem> + Send + Sync>;

pub(crate) enum Route<C> {
    Unary(UnaryFn<C>),
    Stream { open: StreamFn<C>, windowed: bool },
}

impl<C> Clone for Route<C> {
    fn clone(&self) -> Self {
        match self {
            Self::Unary(f) => Self::Unary(f.clone()),
            Self::Stream { open, windowed } => Self::Stream {
                open: open.clone(),
                windowed: *windowed,
            },
        }
    }
}

/// `C` is the per-connection context every handler receives a clone of.
pub struct Router<C> {
    pub(crate) routes: HashMap<String, Route<C>>,
}

impl<C> Default for Router<C> {
    fn default() -> Self {
        Self {
            routes: HashMap::new(),
        }
    }
}

impl<C: Send + 'static> Router<C> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn unary<F, Fut>(mut self, tag: impl Into<String>, handler: F) -> Self
    where
        F: Fn(C, Call) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = UnaryResult> + Send + 'static,
    {
        let handler: UnaryFn<C> = Arc::new(move |ctx, call| Box::pin(handler(ctx, call)));
        self.routes.insert(tag.into(), Route::Unary(handler));
        self
    }

    /// A streaming method under the default flow control: one chunk in flight per client
    /// acknowledgement.
    pub fn stream<F, S>(self, tag: impl Into<String>, open: F) -> Self
    where
        F: Fn(C, Call) -> S + Send + Sync + 'static,
        S: Stream<Item = StreamItem> + Send + 'static,
    {
        self.add_stream(tag, open, false)
    }

    /// A streaming method that may run several chunks ahead of the client's acknowledgements,
    /// whatever the connection asked for.
    pub fn windowed_stream<F, S>(self, tag: impl Into<String>, open: F) -> Self
    where
        F: Fn(C, Call) -> S + Send + Sync + 'static,
        S: Stream<Item = StreamItem> + Send + 'static,
    {
        self.add_stream(tag, open, true)
    }

    fn add_stream<F, S>(mut self, tag: impl Into<String>, open: F, windowed: bool) -> Self
    where
        F: Fn(C, Call) -> S + Send + Sync + 'static,
        S: Stream<Item = StreamItem> + Send + 'static,
    {
        let open: StreamFn<C> = Arc::new(move |ctx, call| open(ctx, call).boxed());
        self.routes
            .insert(tag.into(), Route::Stream { open, windowed });
        self
    }
}
