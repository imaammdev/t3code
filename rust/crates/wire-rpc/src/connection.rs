//! Runs the protocol for one socket: dispatches requests to the router, streams results back
//! under the client's acknowledgements, and answers pings and interrupts.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use futures::future::FutureExt;
use futures::sink::{Sink, SinkExt};
use futures::stream::{BoxStream, Stream, StreamExt};
use serde_json::Value;
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;

use crate::message::{self, Cause, Exit, FromClient, FromServer, Request, RequestId};
use crate::router::{Call, Failure, Route, Router, StreamItem};

/// The most chunks a windowed stream may have unacknowledged.
const MAX_PENDING_CHUNKS: usize = 8;
/// The most values batched into one chunk.
const MAX_CHUNK_VALUES: usize = 1024;
const OUTBOUND_QUEUE: usize = 256;

/// One frame read from the socket. Transport-level pings and pongs are not frames.
#[derive(Debug)]
pub enum Frame {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// How many chunks one acknowledgement releases (the socket's `ackWindow` query parameter).
    /// Above 1, every stream on the connection is windowed.
    pub ack_window: usize,
    /// Headers of the HTTP upgrade request; handlers see them ahead of each request's own.
    pub headers: Vec<(String, String)>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            ack_window: 1,
            headers: Vec::new(),
        }
    }
}

/// Lets a stream run `limit` chunks ahead of the client; each acknowledgement frees `release`.
struct Gate {
    unacked: Mutex<usize>,
    limit: usize,
    release: usize,
    freed: Notify,
}

impl Gate {
    fn new(windowed: bool, ack_window: usize) -> Self {
        if windowed {
            Self {
                unacked: Mutex::new(0),
                limit: MAX_PENDING_CHUNKS,
                // Two acknowledgement windows must fit in the limit or batching could stall.
                release: ack_window.clamp(1, MAX_PENDING_CHUNKS / 2),
                freed: Notify::new(),
            }
        } else {
            Self {
                unacked: Mutex::new(0),
                limit: 1,
                release: 1,
                freed: Notify::new(),
            }
        }
    }

    async fn acquire(&self) {
        loop {
            let freed = self.freed.notified();
            {
                let mut unacked = self.unacked.lock().unwrap();
                if *unacked < self.limit {
                    *unacked += 1;
                    return;
                }
            }
            freed.await;
        }
    }

    fn ack(&self) {
        let mut unacked = self.unacked.lock().unwrap();
        *unacked = unacked.saturating_sub(self.release);
        drop(unacked);
        self.freed.notify_one();
    }
}

struct InFlight {
    serial: u64,
    abort: AbortHandle,
    gate: Option<Arc<Gate>>,
}

/// Serves one connection until the client closes it or sends `Eof` with nothing left running.
pub async fn serve<C, R, W>(
    mut reader: R,
    writer: W,
    router: Arc<Router<C>>,
    ctx: C,
    options: Options,
) where
    C: Clone + Send + 'static,
    R: Stream<Item = Frame> + Unpin,
    W: Sink<String> + Unpin + Send + 'static,
{
    let (out, outbound) = mpsc::channel::<FromServer>(OUTBOUND_QUEUE);
    let writer_task = tokio::spawn(write_loop(outbound, writer));
    let (done, mut finished) = mpsc::unbounded_channel::<(RequestId, u64)>();

    let mut connection = Connection {
        router,
        ctx,
        options,
        out,
        done,
        in_flight: HashMap::new(),
        next_serial: 0,
        notifications: 0,
        ended: false,
    };

    'serve: loop {
        tokio::select! {
            frame = reader.next() => {
                let text = match frame {
                    None | Some(Frame::Close) => break,
                    Some(Frame::Text(text)) => text,
                    Some(Frame::Binary(bytes)) => match String::from_utf8(bytes) {
                        Ok(text) => text,
                        Err(error) => {
                            connection.defect(error.to_string()).await;
                            continue;
                        }
                    },
                };
                match message::decode(&text) {
                    Ok(messages) => {
                        for message in messages {
                            connection.handle(message).await;
                        }
                    }
                    Err(error) => connection.defect(error.to_string()).await,
                }
                if connection.ended && connection.in_flight.is_empty() {
                    break 'serve;
                }
            }
            Some((id, serial)) = finished.recv() => {
                if connection.in_flight.get(&id).is_some_and(|entry| entry.serial == serial) {
                    connection.in_flight.remove(&id);
                }
                if connection.ended && connection.in_flight.is_empty() {
                    break 'serve;
                }
            }
        }
    }

    for entry in connection.in_flight.values() {
        entry.abort.abort();
    }
    drop(connection);
    let _ = writer_task.await;
}

async fn write_loop<W>(mut outbound: mpsc::Receiver<FromServer>, mut writer: W)
where
    W: Sink<String> + Unpin,
{
    while let Some(first) = outbound.recv().await {
        let mut next = Some(first);
        // Everything already queued goes out under one flush.
        while let Some(message) = next.take() {
            if let Ok(text) = serde_json::to_string(&message)
                && writer.feed(text).await.is_err()
            {
                return;
            }
            next = outbound.try_recv().ok();
        }
        if writer.flush().await.is_err() {
            return;
        }
    }
    let _ = writer.close().await;
}

struct Connection<C> {
    router: Arc<Router<C>>,
    ctx: C,
    options: Options,
    out: mpsc::Sender<FromServer>,
    done: mpsc::UnboundedSender<(RequestId, u64)>,
    in_flight: HashMap<RequestId, InFlight>,
    next_serial: u64,
    notifications: u64,
    ended: bool,
}

impl<C: Clone + Send + 'static> Connection<C> {
    async fn send(&self, message: FromServer) {
        let _ = self.out.send(message).await;
    }

    async fn defect(&self, defect: impl Into<Value>) {
        self.send(FromServer::Defect {
            defect: defect.into(),
        })
        .await;
    }

    async fn handle(&mut self, message: FromClient) {
        match message {
            FromClient::Ping => self.send(FromServer::Pong).await,
            FromClient::Ack { request_id } => {
                if let Some(gate) = self
                    .in_flight
                    .get(&request_id)
                    .and_then(|e| e.gate.as_ref())
                {
                    gate.ack();
                }
            }
            FromClient::Interrupt { request_id } => {
                if let Some(entry) = self.in_flight.remove(&request_id) {
                    entry.abort.abort();
                }
                self.send(FromServer::Exit {
                    request_id,
                    exit: Exit::interrupt(),
                })
                .await;
            }
            FromClient::Eof => self.ended = true,
            FromClient::Request(request) => self.start(*request).await,
        }
    }

    async fn start(&mut self, request: Request) {
        let notification = request.is_notification;
        let discard = !notification && request.discard;

        let id = if notification {
            // Notifications share an empty id on the wire, and no reply ever names one.
            self.notifications += 1;
            RequestId::String(format!("@effect/rpc/notification/{}", self.notifications))
        } else {
            match RequestId::from_value(&request.id) {
                Some(id) => id,
                None => {
                    return self
                        .defect(format!("Invalid request id: {}", request.id))
                        .await;
                }
            }
        };

        let reject = |reason: String| FromServer::Exit {
            request_id: id.clone(),
            exit: Exit::die(reason),
        };
        let Some(route) = self.router.routes.get(&request.tag).cloned() else {
            if !notification {
                self.send(reject(format!("Unknown request tag: {}", request.tag)))
                    .await;
            }
            return;
        };
        let Some(own_headers) = parse_headers(&request.headers) else {
            if !notification {
                self.send(reject("Invalid request headers".into())).await;
            }
            return;
        };
        let mut headers = self.options.headers.clone();
        headers.extend(own_headers);
        let call = Call {
            payload: request.payload,
            headers,
        };

        if discard {
            self.send(FromServer::Exit {
                request_id: id.clone(),
                exit: Exit::void(),
            })
            .await;
        }
        let silent = notification || discard;

        let ctx = self.ctx.clone();
        let out = self.out.clone();
        let mut gate = None;
        let body = match route {
            Route::Unary(handler) => async move {
                match handler(ctx, call).await {
                    Ok(value) => Exit::Success { value },
                    Err(failure) => failed(failure),
                }
            }
            .boxed(),
            Route::Stream { open, windowed } => {
                let stream_gate = (!silent).then(|| {
                    Arc::new(Gate::new(
                        windowed || self.options.ack_window > 1,
                        self.options.ack_window,
                    ))
                });
                gate = stream_gate.clone();
                let (id, out) = (id.clone(), out.clone());
                async move { run_stream(open(ctx, call), stream_gate, id, out).await }.boxed()
            }
        };

        let serial = self.next_serial;
        self.next_serial += 1;
        let done = self.done.clone();
        let task_id = id.clone();
        let task = tokio::spawn(async move {
            let exit = AssertUnwindSafe(body)
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Exit::die("The request handler panicked"));
            if !silent {
                let _ = out
                    .send(FromServer::Exit {
                        request_id: task_id.clone(),
                        exit,
                    })
                    .await;
            }
            let _ = done.send((task_id, serial));
        });

        let entry = InFlight {
            serial,
            abort: task.abort_handle(),
            gate,
        };
        if let Some(replaced) = self.in_flight.insert(id, entry) {
            replaced.abort.abort();
        }
    }
}

/// Sends a stream's values as chunks and returns how it ended. Without a gate nothing is sent
/// (a notification or a discarded call has no reader) but the stream still runs to its end.
async fn run_stream(
    mut stream: BoxStream<'static, StreamItem>,
    gate: Option<Arc<Gate>>,
    request_id: RequestId,
    out: mpsc::Sender<FromServer>,
) -> Exit {
    loop {
        // Waiting for the client first means values that arrive meanwhile leave as one chunk.
        if let Some(gate) = &gate {
            gate.acquire().await;
        }
        let mut values = match stream.next().await {
            None => return Exit::void(),
            Some(Err(failure)) => return failed(failure),
            Some(Ok(value)) => vec![value],
        };
        let mut end = None;
        while values.len() < MAX_CHUNK_VALUES {
            match stream.next().now_or_never() {
                Some(Some(Ok(value))) => values.push(value),
                Some(Some(Err(failure))) => {
                    end = Some(failed(failure));
                    break;
                }
                Some(None) => {
                    end = Some(Exit::void());
                    break;
                }
                None => break,
            }
        }
        if gate.is_some() {
            let chunk = FromServer::Chunk {
                request_id: request_id.clone(),
                values,
            };
            if out.send(chunk).await.is_err() {
                return Exit::interrupt();
            }
        }
        if let Some(exit) = end {
            return exit;
        }
    }
}

fn failed(failure: Failure) -> Exit {
    Exit::Failure {
        cause: vec![match failure {
            Failure::Fail(error) => Cause::Fail { error },
            Failure::Die(defect) => Cause::Die { defect },
        }],
    }
}

/// Headers arrive as `[name, value]` pairs. Absent is fine; any other shape rejects the request.
fn parse_headers(value: &Value) -> Option<Vec<(String, String)>> {
    match value {
        Value::Null => Some(Vec::new()),
        Value::Array(pairs) => pairs
            .iter()
            .map(|pair| match pair.as_array()?.as_slice() {
                [Value::String(name), Value::String(value)] => Some((name.clone(), value.clone())),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use futures::channel::mpsc as fmpsc;
    use futures::stream;
    use serde_json::json;

    use super::*;

    struct Client {
        frames: fmpsc::UnboundedSender<Frame>,
        replies: fmpsc::UnboundedReceiver<String>,
    }

    impl Client {
        fn connect(router: Router<()>, options: Options) -> Self {
            let (frames, reader) = fmpsc::unbounded();
            let (writer, replies) = fmpsc::unbounded::<String>();
            tokio::spawn(serve(reader, writer, Arc::new(router), (), options));
            Self { frames, replies }
        }

        fn send(&self, message: Value) {
            self.frames
                .unbounded_send(Frame::Text(message.to_string()))
                .unwrap();
        }

        async fn next(&mut self) -> Value {
            let text = tokio::time::timeout(Duration::from_secs(2), self.replies.next())
                .await
                .expect("the server sent nothing")
                .expect("the server closed the socket");
            serde_json::from_str(&text).unwrap()
        }

        async fn quiet(&mut self) -> bool {
            tokio::time::timeout(Duration::from_millis(60), self.replies.next())
                .await
                .is_err()
        }
    }

    /// Yields one value per poll round, so no two values share a chunk.
    fn one_at_a_time(n: u64) -> impl Stream<Item = StreamItem> + Send {
        stream::unfold(0, move |i| async move {
            tokio::task::yield_now().await;
            (i < n).then(|| (Ok(json!(i)), i + 1))
        })
    }

    fn request(id: u64, tag: &str) -> Value {
        json!({"_tag": "Request", "id": id, "tag": tag, "payload": {}, "headers": []})
    }

    fn chunk(id: u64, value: u64) -> Value {
        json!({"_tag": "Chunk", "requestId": id, "values": [value]})
    }

    fn ack(id: u64) -> Value {
        json!({"_tag": "Ack", "requestId": id})
    }

    #[tokio::test]
    async fn a_strict_stream_sends_one_chunk_per_acknowledgement() {
        let router = Router::new().stream("s", |(), _| one_at_a_time(3));
        let mut client = Client::connect(router, Options::default());

        client.send(request(1, "s"));
        for value in 0..3 {
            assert_eq!(client.next().await, chunk(1, value));
            assert!(client.quiet().await, "sent ahead of the acknowledgement");
            client.send(ack(1));
        }
        assert_eq!(
            client.next().await,
            json!({"_tag": "Exit", "requestId": 1, "exit": {"_tag": "Success", "value": null}})
        );
    }

    #[tokio::test]
    async fn a_windowed_stream_runs_eight_chunks_ahead_and_no_further() {
        let router = Router::new().windowed_stream("s", |(), _| one_at_a_time(20));
        let mut client = Client::connect(router, Options::default());

        client.send(request(1, "s"));
        for value in 0..8 {
            assert_eq!(client.next().await, chunk(1, value));
        }
        assert!(client.quiet().await, "ran past the window");
        client.send(ack(1));
        assert_eq!(client.next().await, chunk(1, 8));
        assert!(
            client.quiet().await,
            "one acknowledgement freed more than one chunk"
        );
    }

    #[tokio::test]
    async fn the_connection_ack_window_frees_several_chunks_at_once() {
        let router = Router::new().stream("s", |(), _| one_at_a_time(20));
        let options = Options {
            ack_window: 3,
            ..Options::default()
        };
        let mut client = Client::connect(router, options);

        client.send(request(1, "s"));
        for value in 0..8 {
            assert_eq!(client.next().await, chunk(1, value));
        }
        assert!(client.quiet().await);
        client.send(ack(1));
        for value in 8..11 {
            assert_eq!(client.next().await, chunk(1, value));
        }
        assert!(client.quiet().await);
    }

    #[tokio::test]
    async fn an_interrupt_stops_the_handler_and_is_answered() {
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = dropped.clone();
        let router = Router::new().stream("s", move |(), _| {
            let guard = Flag(flag.clone());
            stream::unfold(guard, |guard| async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                Some((Ok(json!(0)), guard))
            })
        });
        let mut client = Client::connect(router, Options::default());

        client.send(request(1, "s"));
        assert_eq!(client.next().await, chunk(1, 0));
        client.send(json!({"_tag": "Interrupt", "requestId": 1}));
        assert_eq!(
            client.next().await,
            json!({"_tag": "Exit", "requestId": 1,
                   "exit": {"_tag": "Failure", "cause": [{"_tag": "Interrupt", "fiberId": null}]}})
        );
        assert!(client.quiet().await, "the stream kept sending");
        assert!(
            dropped.load(Ordering::SeqCst),
            "the handler was left running"
        );
    }

    #[tokio::test]
    async fn notifications_get_no_reply_and_discards_are_acknowledged_at_once() {
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        let router = Router::new()
            .unary("note", move |(), _| {
                let flag = flag.clone();
                async move {
                    flag.store(true, Ordering::SeqCst);
                    Ok(json!("ignored"))
                }
            })
            .unary("slow", |(), _| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(Value::Null)
            });
        let mut client = Client::connect(router, Options::default());

        client.send(
            json!({"_tag": "Request", "tag": "note", "payload": {}, "headers": [],
                           "isNotification": true}),
        );
        assert!(client.quiet().await, "a notification was answered");
        assert!(ran.load(Ordering::SeqCst), "the notification never ran");

        client.send(
            json!({"_tag": "Request", "id": 2, "tag": "slow", "payload": {},
                           "headers": [], "discard": true}),
        );
        assert_eq!(
            client.next().await,
            json!({"_tag": "Exit", "requestId": 2, "exit": {"_tag": "Success", "value": null}})
        );
    }

    #[tokio::test]
    async fn bad_input_is_answered_without_dropping_the_connection() {
        let router = Router::new().unary("echo", |(), call| async move { Ok(call.payload) });
        let mut client = Client::connect(router, Options::default());

        client
            .frames
            .unbounded_send(Frame::Text("{not json".into()))
            .unwrap();
        assert_eq!(client.next().await["_tag"], "Defect");

        client.send(json!({"_tag": "Request", "id": {"bad": true}, "tag": "echo"}));
        assert_eq!(client.next().await["_tag"], "Defect");

        client.send(json!({"_tag": "Request", "id": 3, "tag": "echo", "headers": "nope"}));
        assert_eq!(
            client.next().await,
            json!({"_tag": "Exit", "requestId": 3,
                   "exit": {"_tag": "Failure",
                            "cause": [{"_tag": "Die", "defect": "Invalid request headers"}]}})
        );

        client.send(json!([{"_tag": "Ping"},
                           {"_tag": "Request", "id": "a", "tag": "echo", "payload": 7}]));
        assert_eq!(client.next().await, json!({"_tag": "Pong"}));
        assert_eq!(
            client.next().await,
            json!({"_tag": "Exit", "requestId": "a", "exit": {"_tag": "Success", "value": 7}})
        );
    }

    #[tokio::test]
    async fn eof_closes_the_socket_once_running_requests_finish() {
        let router = Router::new().unary("slow", |(), _| async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            Ok(json!("done"))
        });
        let mut client = Client::connect(router, Options::default());

        client.send(request(1, "slow"));
        client.send(json!({"_tag": "Eof"}));
        assert_eq!(client.next().await["exit"]["value"], "done");
        let closed = tokio::time::timeout(Duration::from_secs(2), client.replies.next()).await;
        assert_eq!(closed, Ok(None), "the socket stayed open");
    }
}
