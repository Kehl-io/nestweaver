//! Stdio frame ingestion stays live while one serialized dispatch owns its work.
//! Only ingestion moves to a thread; dispatch stays on the caller's thread so
//! database/config/allowlist thread-local bindings cannot disappear. Cancellation
//! is cooperative: a cancelled response is suppressed, but an admitted mutation
//! is retained until its worker actually finishes. No blocking worker is aborted.
use crate::protocol::{self, Request, error_code};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

pub type CancelFlag = Arc<AtomicBool>;
const MAX_PENDING_REQUESTS: usize = 128;
/// Longest stdio frame (one JSON-RPC line) the server buffers, in bytes. A
/// longer line is discarded as it streams in and answered with a -32700
/// parse error; the session keeps serving. Unbounded, a single 300 MB line
/// held 340 MB of RSS. 64 MiB is far above any legitimate request: tool
/// arguments are schema-bounded well below it.
pub const MAX_STDIO_FRAME_BYTES: usize = 64 * 1024 * 1024;
type Pending = Arc<Mutex<HashMap<String, CancelFlag>>>;

struct CancelOnReaderFailure {
    pending: Pending,
    clean_eof: bool,
}
impl Drop for CancelOnReaderFailure {
    fn drop(&mut self) {
        if !self.clean_eof {
            for flag in self
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .values()
            {
                flag.store(true, Ordering::Release);
            }
        }
    }
}

enum Item {
    Reply(Value),
    Dispatch(Request, CancelFlag),
}
struct Envelope {
    batch: bool,
    items: Vec<Item>,
}

fn failure(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code,"message":message.into()}})
}
fn key(id: &Value) -> String {
    // Envelope validation restricts numbers to lossless integers. Serialization
    // distinguishes string IDs from numbers, and never rounds the latter.
    id.to_string()
}
fn write<W: Write>(writer: &Mutex<W>, value: &Value) -> std::io::Result<()> {
    let mut writer = writer.lock().unwrap_or_else(|poison| poison.into_inner());
    let serialized = serde_json::to_string(value)?;
    crate::write_stdout_frame(&mut *writer, &serialized).map_err(|error| error.0)
}

fn admit(value: Value, pending: &Pending) -> Option<Item> {
    let req = match protocol::validate_request(value) {
        Ok(req) => req,
        Err(error) => {
            return Some(Item::Reply(failure(
                error.response_id,
                error_code::INVALID_REQUEST,
                error.message,
            )));
        }
    };
    if let Err(message) = protocol::validate_method_params(&req) {
        return req
            .id
            .map(|id| Item::Reply(failure(id, error_code::INVALID_PARAMS, message)));
    }
    if req.method == "notifications/cancelled" {
        if let Some(id) = req
            .params
            .as_ref()
            .and_then(|params| params.get("requestId"))
            && let Some(cancel) = pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .get(&key(id))
        {
            cancel.store(true, Ordering::Release);
        }
        return None;
    }
    // Supported notifications have no dispatch side effects. tools/call without
    // an ID was rejected above; unknown notifications are safely ignored.
    let id = req.id.as_ref()?;
    let mut active = pending.lock().unwrap_or_else(|poison| poison.into_inner());
    let id_key = key(id);
    if active.contains_key(&id_key) {
        return Some(Item::Reply(failure(
            id.clone(),
            error_code::INVALID_REQUEST,
            "request id is already in flight",
        )));
    }
    if req.method == "ping" {
        return Some(Item::Reply(json!({"jsonrpc":"2.0","id":id,"result":{}})));
    }
    if active.len() >= MAX_PENDING_REQUESTS {
        // Never block the reader on a full work queue: doing so would put
        // cancellation back behind the very work it must be able to cancel.
        return Some(Item::Reply(failure(
            id.clone(),
            error_code::INVALID_REQUEST,
            "too many pending requests; retry after an in-flight request completes",
        )));
    }
    let cancel = Arc::new(AtomicBool::new(false));
    active.insert(id_key, cancel.clone());
    Some(Item::Dispatch(req, cancel))
}

/// Serve stdio with independent control-frame ingestion. The dispatch closure
/// runs serially on THIS thread, and receives a flag for both active and queued
/// cancellation. Pass it to direct cooperative reads or `await_cancellable` for
/// RPCs. The daemon retains ownership of admitted mutation workers even when
/// their client RPC is cancelled; queued RPCs release admission immediately.
pub fn run_stdio(dispatch: impl FnMut(&Request, &CancelFlag) -> Value) -> anyhow::Result<()> {
    run_with_io(
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
        dispatch,
    )
}

/// Serve stdio until a lifetime check fails, including while stdin is idle.
pub fn run_stdio_until(
    dispatch: impl FnMut(&Request, &CancelFlag) -> Value,
    should_stop: impl Fn() -> bool,
) -> anyhow::Result<()> {
    run_with_io_until(
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
        MAX_STDIO_FRAME_BYTES,
        dispatch,
        should_stop,
    )
}

/// Per-connection admission gate for stdio dispatch (nw-612). A connection is
/// admitted when an `initialize` request has returned a success frame; until
/// then `tools/list` and `tools/call` are refused with `INVALID_REQUEST` and
/// never reach the wrapped dispatcher. `initialize` and `ping` are always
/// served, unknown methods keep their own error, and the id-less
/// `notifications/initialized` never reaches dispatch at all. State lives in
/// the gate, so each connection (one `run_stdio` call) is isolated.
#[derive(Debug, Default)]
pub struct InitGate {
    initialized: bool,
}

impl InitGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Serve `req` through `dispatch`, or refuse it if the connection has not
    /// completed `initialize`. `dispatch` is not called on a refusal.
    pub fn run(&mut self, req: &Request, dispatch: impl FnOnce() -> Value) -> Value {
        if !self.initialized && matches!(req.method.as_str(), "tools/list" | "tools/call") {
            return failure(
                req.id.clone().unwrap_or(Value::Null),
                error_code::INVALID_REQUEST,
                "server not initialized: send `initialize` first",
            );
        }
        let response = dispatch();
        if req.method == "initialize" && response.get("error").is_none() {
            self.initialized = true;
        }
        response
    }
}

/// One stdio frame as read by [`read_frame`].
enum FrameRead {
    /// A complete line, without its `\n` / `\r\n` terminator.
    Line(Vec<u8>),
    /// A line longer than the frame limit; its bytes were discarded. Carries
    /// the payload length, excluding the line terminator.
    Oversized(usize),
}

/// Read one `\n`-terminated frame, buffering at most `max_bytes` of it.
///
/// `BufRead::lines` buffers a whole line before returning it, so a client
/// could make the server hold any amount of memory with one unterminated
/// line. This reads through the stream in `fill_buf` chunks and stops
/// appending once the limit is passed, while still consuming to the end of
/// the line so the NEXT frame starts at a frame boundary. `Ok(None)` is EOF.
fn read_frame<R: BufRead>(reader: &mut R, max_bytes: usize) -> std::io::Result<Option<FrameRead>> {
    let mut line = Vec::new();
    let mut length = 0usize;
    let mut oversized = false;
    // A trailing CR is held back until the next byte shows whether it is the
    // CR of a CRLF terminator (excluded from the frame) or payload.
    let mut pending_cr = false;
    let append = |line: &mut Vec<u8>, length: &mut usize, oversized: &mut bool, bytes: &[u8]| {
        *length = length.saturating_add(bytes.len());
        if !*oversized {
            if *length > max_bytes {
                *oversized = true;
                *line = Vec::new();
            } else {
                line.extend_from_slice(bytes);
            }
        }
    };
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            if length == 0 && !pending_cr {
                return Ok(None);
            }
            break;
        }
        let (mut chunk, terminated) = match available.iter().position(|byte| *byte == b'\n') {
            Some(index) => (&available[..index], true),
            None => (available, false),
        };
        let consumed = chunk.len() + usize::from(terminated);
        if pending_cr {
            if chunk.is_empty() && terminated {
                // CR then LF: the CR belongs to the terminator.
                reader.consume(consumed);
                break;
            }
            pending_cr = false;
            append(&mut line, &mut length, &mut oversized, b"\r");
        }
        if chunk.last() == Some(&b'\r') {
            chunk = &chunk[..chunk.len() - 1];
            // Terminated here means the CR sits right before the LF.
            pending_cr = !terminated;
        }
        append(&mut line, &mut length, &mut oversized, chunk);
        reader.consume(consumed);
        if terminated {
            break;
        }
    }
    if oversized {
        return Ok(Some(FrameRead::Oversized(length)));
    }
    Ok(Some(FrameRead::Line(line)))
}

/// Injectable I/O seam for deterministic wire tests, without a real database.
pub fn run_with_io<R, W>(
    reader: R,
    writer: W,
    dispatch: impl FnMut(&Request, &CancelFlag) -> Value,
) -> anyhow::Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    run_with_io_limited(reader, writer, MAX_STDIO_FRAME_BYTES, dispatch)
}

/// [`run_with_io`] with an explicit frame limit, so tests can exercise the
/// oversized-frame path without allocating 64 MiB.
fn run_with_io_limited<R, W>(
    reader: R,
    writer: W,
    max_frame_bytes: usize,
    dispatch: impl FnMut(&Request, &CancelFlag) -> Value,
) -> anyhow::Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    run_with_io_until(reader, writer, max_frame_bytes, dispatch, || false)
}

fn run_with_io_until<R, W>(
    mut reader: R,
    writer: W,
    max_frame_bytes: usize,
    mut dispatch: impl FnMut(&Request, &CancelFlag) -> Value,
    should_stop: impl Fn() -> bool,
) -> anyhow::Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let output = Arc::new(Mutex::new(writer));
    let (sender, receiver) = mpsc::channel::<Result<Envelope, std::io::Error>>();
    let reader_pending = pending.clone();
    let reader_output = output.clone();
    // A detached stdin reader must not be joined on a broken stdout: stdin may
    // remain open forever after the client closes its response pipe. It exits
    // naturally on EOF or when the receiver disappears. It owns no store/worker.
    std::thread::spawn(move || {
        let mut failure_guard = CancelOnReaderFailure {
            pending: reader_pending.clone(),
            clean_eof: false,
        };
        loop {
            let frame = match read_frame(&mut reader, max_frame_bytes) {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => {
                    let _ = sender.send(Err(error));
                    return;
                }
            };
            let parse_failure = |message: String| {
                write(
                    &reader_output,
                    &failure(Value::Null, error_code::PARSE_ERROR, message),
                )
            };
            let line = match frame {
                FrameRead::Line(bytes) => match String::from_utf8(bytes) {
                    Ok(line) => line,
                    // nw-745: a frame that is not valid UTF-8 is a JSON-RPC
                    // parse error, the same -32700 a malformed JSON line
                    // already gets. Reply and keep reading so the next
                    // request is still served.
                    Err(_) => {
                        if parse_failure(
                            "invalid JSON: stream did not contain valid UTF-8".to_string(),
                        )
                        .is_err()
                        {
                            return;
                        }
                        continue;
                    }
                },
                FrameRead::Oversized(length) => {
                    if parse_failure(format!(
                        "invalid JSON: frame of {length} bytes exceeds the {max_frame_bytes}-byte \
                         stdio frame limit and was discarded"
                    ))
                    .is_err()
                    {
                        return;
                    }
                    continue;
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let parsed: Value = match serde_json::from_str(&line) {
                Ok(value) => value,
                Err(error) => {
                    if write(
                        &reader_output,
                        &failure(
                            Value::Null,
                            error_code::PARSE_ERROR,
                            format!("invalid JSON: {error}"),
                        ),
                    )
                    .is_err()
                    {
                        return;
                    }
                    continue;
                }
            };
            let (batch, values) = match parsed {
                Value::Array(values) if values.is_empty() => {
                    if write(
                        &reader_output,
                        &failure(
                            Value::Null,
                            error_code::INVALID_REQUEST,
                            "empty batch array",
                        ),
                    )
                    .is_err()
                    {
                        return;
                    }
                    continue;
                }
                Value::Array(values) => (true, values),
                value => (false, vec![value]),
            };
            let mut items = Vec::new();
            for value in values {
                if let Some(item) = admit(value, &reader_pending) {
                    items.push(item);
                }
            }
            if items.is_empty() {
                continue;
            }
            // Invalid-only and control-only batches bypass the work queue too.
            // Every queued envelope therefore owns at least one of the bounded
            // pending dispatch slots; malformed traffic cannot queue endlessly.
            if items.iter().all(|item| matches!(item, Item::Reply(_))) {
                let values: Vec<_> = items
                    .into_iter()
                    .map(|item| match item {
                        Item::Reply(value) => value,
                        _ => unreachable!(),
                    })
                    .collect();
                let value = if batch {
                    Value::Array(values)
                } else {
                    values.into_iter().next().unwrap()
                };
                if write(&reader_output, &value).is_err() {
                    return;
                }
                continue;
            }
            if sender.send(Ok(Envelope { batch, items })).is_err() {
                return;
            }
        }
        // EOF means the client finished sending requests, not that it stopped
        // waiting for their responses. Drain the already received requests.
        failure_guard.clean_eof = true;
    });
    loop {
        if should_stop() {
            return Ok(());
        }
        let envelope = match receiver.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(envelope) => envelope?,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let mut responses = Vec::new();
        for item in envelope.items {
            if should_stop() {
                return Ok(());
            }
            match item {
                Item::Reply(value) => responses.push(value),
                Item::Dispatch(req, cancel) => {
                    // Cancelled queued requests have never been admitted to a
                    // mutation worker and therefore must never be dispatched.
                    let response = if cancel.load(Ordering::Acquire) {
                        None
                    } else {
                        Some(dispatch(&req, &cancel))
                    };
                    let mut active = pending.lock().unwrap_or_else(|poison| poison.into_inner());
                    active.remove(&key(req.id.as_ref().expect("admission requires ID")));
                    if !cancel.load(Ordering::Acquire)
                        && let Some(response) = response
                    {
                        responses.push(response);
                    }
                }
            }
        }
        if responses.is_empty() {
            continue;
        }
        let value = if envelope.batch {
            Value::Array(responses)
        } else {
            responses.remove(0)
        };
        if let Err(error) = write(&output, &value) {
            for flag in pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .values()
            {
                flag.store(true, Ordering::Release);
            }
            if matches!(
                error.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ) {
                return Ok(());
            }
            return Err(error.into());
        }
    }
    Ok(())
}

/// Drop a cancelled RPC future so queued daemon admission is removed promptly.
/// Admitted mutation workers retain their daemon-side ownership until they
/// finish; cancellation does not undo committed work or abort a native writer.
pub async fn await_cancellable<T>(
    cancel: Option<&CancelFlag>,
    future: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let Some(cancel) = cancel else {
        return future.await;
    };
    tokio::pin!(future);
    loop {
        if cancel.load(Ordering::Acquire) {
            anyhow::bail!("request cancelled");
        }
        tokio::select! {
            result = &mut future => return result,
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct FrameWriter {
        sender: mpsc::Sender<Value>,
        buffer: Vec<u8>,
    }
    impl Write for FrameWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.buffer.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if !self.buffer.is_empty() {
                self.sender
                    .send(serde_json::from_slice(&self.buffer).unwrap())
                    .unwrap();
                self.buffer.clear();
            }
            Ok(())
        }
    }
    fn writer() -> (FrameWriter, mpsc::Receiver<Value>) {
        let (sender, receiver) = mpsc::channel();
        (
            FrameWriter {
                sender,
                buffer: Vec::new(),
            },
            receiver,
        )
    }

    /// Run `lines` through a gated in-memory connection. Returns every output
    /// frame in order and the methods that reached the wrapped dispatcher.
    fn run_gated(lines: &[Value]) -> (Vec<Value>, Vec<String>) {
        let (writer, output) = writer();
        let input = lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        let mut reached = Vec::new();
        let mut gate = InitGate::new();
        run_with_io(std::io::Cursor::new(input), writer, |req, _| {
            gate.run(req, || {
                reached.push(req.method.clone());
                match req.method.as_str() {
                    "initialize" | "tools/list" | "tools/call" => {
                        json!({"jsonrpc":"2.0","id":req.id,"result":{}})
                    }
                    other => failure(
                        req.id.clone().unwrap_or(Value::Null),
                        error_code::METHOD_NOT_FOUND,
                        format!("unknown {other}"),
                    ),
                }
            })
        })
        .unwrap();
        let frames = output.try_iter().collect();
        (frames, reached)
    }

    fn req(id: u64, method: &str, params: Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    }
    fn init(id: u64) -> Value {
        req(
            id,
            "initialize",
            json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}),
        )
    }
    fn call(id: u64) -> Value {
        req(id, "tools/call", json!({"name":"brain_status"}))
    }

    /// nw-612: before `initialize`, tools/list and tools/call are -32600 and
    /// nothing reaches the dispatcher; ping and unknown methods are unchanged.
    #[test]
    fn tools_are_refused_before_initialize_and_never_dispatched() {
        let (frames, reached) = run_gated(&[
            req(1, "tools/list", json!({})),
            call(2),
            req(3, "ping", json!({})),
            req(4, "no/such/method", json!({})),
        ]);
        assert_eq!(frames.len(), 4, "{frames:?}");
        // `ping` is answered by the reader thread, so output order across
        // control and dispatched frames is not fixed: look frames up by id.
        let by_id = |id: u64| frames.iter().find(|f| f["id"] == id).unwrap().clone();
        let frames = [by_id(1), by_id(2), by_id(3), by_id(4)];
        for (frame, id) in frames[..2].iter().zip([1, 2]) {
            assert_eq!(frame["id"], id, "{frame}");
            assert_eq!(frame["error"]["code"], -32600, "{frame}");
            assert_eq!(
                frame["error"]["message"],
                "server not initialized: send `initialize` first"
            );
        }
        assert!(frames[2].get("error").is_none(), "{}", frames[2]);
        assert_eq!(frames[3]["error"]["code"], -32601, "{}", frames[3]);
        assert_eq!(reached, vec!["no/such/method"], "tools reached dispatch");
    }

    /// nw-612: the usual handshake, a repeated initialize and an initialize in
    /// the same batch as the tool requests all admit; notifications get no
    /// frame.
    #[test]
    fn tools_are_served_after_initialize() {
        let (frames, reached) = run_gated(&[
            init(1),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            req(2, "tools/list", json!({})),
            call(3),
            init(4),
            call(5),
        ]);
        assert_eq!(frames.len(), 5, "{frames:?}");
        assert!(
            frames.iter().all(|f| f.get("error").is_none()),
            "{frames:?}"
        );
        assert_eq!(
            reached,
            [
                "initialize",
                "tools/list",
                "tools/call",
                "initialize",
                "tools/call"
            ]
        );

        let (writer, output) = writer();
        let batch = json!([init(1), req(2, "tools/list", json!({}))]).to_string();
        let mut gate = InitGate::new();
        run_with_io(std::io::Cursor::new(batch), writer, |req, _| {
            gate.run(req, || json!({"jsonrpc":"2.0","id":req.id,"result":{}}))
        })
        .unwrap();
        let frames = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(frames[0].get("error").is_none(), "{frames}");
        assert!(frames[1].get("error").is_none(), "{frames}");
    }

    /// nw-612: an initialize that fails (invalid params never reach dispatch;
    /// an error frame from dispatch is the other shape) does not admit.
    #[test]
    fn a_failed_initialize_does_not_admit() {
        let (frames, _) = run_gated(&[
            req(1, "initialize", json!([])),
            req(2, "tools/list", json!({})),
        ]);
        assert_eq!(frames[0]["error"]["code"], -32602, "{frames:?}");
        assert_eq!(frames[1]["error"]["code"], -32600, "{frames:?}");

        let mut gate = InitGate::new();
        let init_req: Request = serde_json::from_value(init(1)).unwrap();
        let list_req: Request = serde_json::from_value(req(2, "tools/list", json!({}))).unwrap();
        let failed = gate.run(&init_req, || failure(json!(1), -32603, "boom"));
        assert_eq!(failed["error"]["code"], -32603);
        let refused = gate.run(&list_req, || panic!("must not dispatch"));
        assert_eq!(refused["error"]["code"], -32600);
    }

    /// nw-612: admission is per connection.
    #[test]
    fn initialize_on_one_connection_does_not_admit_another() {
        let (first, _) = run_gated(&[init(1), req(2, "tools/list", json!({}))]);
        assert!(first[1].get("error").is_none(), "{first:?}");
        let (second, reached) = run_gated(&[req(1, "tools/list", json!({}))]);
        assert_eq!(second[0]["error"]["code"], -32600, "{second:?}");
        assert!(reached.is_empty());
    }

    #[test]
    fn no_id_mutations_and_invalid_params_never_reach_dispatch_in_batches() {
        let (writer, output) = writer();
        let input = json!([
            {"jsonrpc":"2.0","method":"tools/call","params":{"name":"set_extension","arguments":{}}},
            {"jsonrpc":"2.0","id":2,"method":"initialize","params":[]},
            {"jsonrpc":"2.0","method":"notifications/initialized"},
            {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"brain_status"}}
        ]).to_string();
        let mut dispatched = Vec::new();
        run_with_io(std::io::Cursor::new(input), writer, |req, _| {
            dispatched.push(req.id.clone());
            json!({"jsonrpc":"2.0","id":req.id,"result":{}})
        })
        .unwrap();
        assert_eq!(dispatched, vec![Some(json!(3))]);
        let batch = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(batch[0]["error"]["code"], -32600);
        assert_eq!(batch[1]["error"]["code"], -32602);
        assert_eq!(batch[2]["id"], 3);
    }

    /// nw-576. An unknown tool name is a protocol error (MCP 2025-11-25,
    /// server/tools "Error Handling"), the same JSON-RPC -32602 shape a
    /// missing name already gets, and it never reaches dispatch. Counterweight:
    /// a registered name still dispatches.
    #[test]
    fn unknown_tool_name_is_invalid_params_like_a_missing_name() {
        let (writer, output) = writer();
        let input = json!([
            {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"definitely_not_a_tool_xyz","arguments":{}}},
            {"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"arguments":{}}},
            {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"brain_status"}}
        ])
        .to_string();
        let mut dispatched = Vec::new();
        run_with_io(std::io::Cursor::new(input), writer, |req, _| {
            dispatched.push(req.id.clone());
            json!({"jsonrpc":"2.0","id":req.id,"result":{"isError":false}})
        })
        .unwrap();
        assert_eq!(dispatched, vec![Some(json!(3))]);
        let batch = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(batch[0]["error"]["code"], -32602, "{batch}");
        assert_eq!(
            batch[0]["error"]["message"],
            "Unknown tool: definitely_not_a_tool_xyz"
        );
        assert!(batch[0].get("result").is_none(), "{batch}");
        assert_eq!(batch[1]["error"]["code"], -32602, "{batch}");
        assert_eq!(batch[2]["result"]["isError"], false, "{batch}");
    }

    /// nw-745 clause 3. Bytes `\xff\xfe\n` are not valid UTF-8, so
    /// `BufRead::lines` yields InvalidData. The server answers JSON-RPC
    /// -32700 and still serves the following request.
    #[test]
    fn invalid_utf8_frame_is_a_parse_error_and_the_next_request_is_served() {
        let (writer, output) = writer();
        let mut input = Vec::new();
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        input.push(b'\n');
        input.extend_from_slice(&[0xff, 0xfe, b'\n']);
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#);
        input.push(b'\n');
        run_with_io(std::io::Cursor::new(input), writer, |req, _| {
            panic!("control frame reached dispatch: {req:?}");
        })
        .unwrap();
        let first = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first["id"], 1, "{first}");
        assert!(first.get("error").is_none(), "{first}");
        let parse = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(parse["jsonrpc"], "2.0", "{parse}");
        assert_eq!(parse["id"], Value::Null, "{parse}");
        assert_eq!(parse["error"]["code"], error_code::PARSE_ERROR, "{parse}");
        let message = parse["error"]["message"].as_str().unwrap_or("");
        assert!(
            message.contains("UTF-8"),
            "parse-error message should name the UTF-8 failure: {parse}"
        );
        let third = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(third["id"], 3, "{third}");
        assert_eq!(third["result"], json!({}), "{third}");
        assert!(output.try_recv().is_err(), "unexpected extra frame");
    }

    /// A frame longer than the limit is discarded while it streams in and
    /// answered with -32700; the frames around it are still served, and CRLF
    /// framing keeps working.
    #[test]
    fn an_oversized_frame_is_a_parse_error_and_the_session_continues() {
        let (writer, output) = writer();
        let mut input = Vec::new();
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        input.extend_from_slice(b"\r\n");
        input.extend_from_slice(&vec![b'x'; 10_000]);
        input.push(b'\n');
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#);
        input.push(b'\n');
        run_with_io_limited(std::io::Cursor::new(input), writer, 1024, |req, _| {
            panic!("control frame reached dispatch: {req:?}");
        })
        .unwrap();
        let first = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first["id"], 1, "{first}");
        let parse = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(parse["error"]["code"], error_code::PARSE_ERROR, "{parse}");
        let message = parse["error"]["message"].as_str().unwrap_or("");
        assert!(message.contains("10000 bytes"), "{parse}");
        assert!(message.len() < 200, "{parse}");
        let third = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(third["id"], 3, "{third}");
        assert!(output.try_recv().is_err(), "unexpected extra frame");
    }

    #[test]
    fn frame_reader_buffers_no_more_than_its_limit() {
        let mut reader = std::io::BufReader::with_capacity(
            16,
            std::io::Cursor::new(b"abc\nTOO-LONG-LINE\nlast".to_vec()),
        );
        assert!(matches!(
            read_frame(&mut reader, 8).unwrap(),
            Some(FrameRead::Line(line)) if line == b"abc"
        ));
        assert!(matches!(
            read_frame(&mut reader, 8).unwrap(),
            Some(FrameRead::Oversized(13))
        ));
        assert!(matches!(
            read_frame(&mut reader, 8).unwrap(),
            Some(FrameRead::Line(line)) if line == b"last"
        ));
        assert!(read_frame(&mut reader, 8).unwrap().is_none());
    }

    /// nw-979: the CR of a CRLF terminator is not payload, so LF and CRLF
    /// frames of equal length get the same outcome at the limit, including
    /// when the CR and LF land in different `fill_buf` chunks.
    #[test]
    fn read_frame_counts_crlf_like_lf() {
        let max = 32usize;
        let at_limit = vec![b'a'; max];
        let over = vec![b'a'; max + 1];
        for capacity in [8192usize, 33, 32, 5, 1] {
            for (payload, terminator, accepted) in [
                (&at_limit, &b"\n"[..], true),
                (&at_limit, &b"\r\n"[..], true),
                (&over, &b"\n"[..], false),
                (&over, &b"\r\n"[..], false),
            ] {
                let mut input = payload.clone();
                input.extend_from_slice(terminator);
                input.extend_from_slice(b"next\n");
                let mut reader =
                    std::io::BufReader::with_capacity(capacity, std::io::Cursor::new(input));
                match read_frame(&mut reader, max).unwrap() {
                    Some(FrameRead::Line(line)) => {
                        assert!(accepted, "cap {capacity} {terminator:?} accepted");
                        assert_eq!(&line, payload, "cap {capacity} {terminator:?}");
                    }
                    Some(FrameRead::Oversized(n)) => {
                        assert!(!accepted, "cap {capacity} {terminator:?} refused");
                        assert_eq!(n, max + 1, "length excludes the terminator");
                    }
                    None => panic!("unexpected EOF"),
                }
                assert!(matches!(
                    read_frame(&mut reader, max).unwrap(),
                    Some(FrameRead::Line(line)) if line == b"next"
                ));
            }
        }
    }

    #[test]
    fn read_frame_keeps_interior_and_eof_carriage_returns_honest() {
        let max = 8usize;
        // An interior CR followed by more bytes past the limit is oversized.
        for capacity in [8192usize, 9, 1] {
            let mut input = vec![b'a'; max];
            input.extend_from_slice(b"\rb\n");
            let mut reader =
                std::io::BufReader::with_capacity(capacity, std::io::Cursor::new(input));
            assert!(matches!(
                read_frame(&mut reader, max).unwrap(),
                Some(FrameRead::Oversized(10))
            ));
        }
        // A CR not followed by LF at EOF is stripped, as before.
        let mut reader = std::io::Cursor::new(b"abc\r".to_vec());
        assert!(matches!(
            read_frame(&mut reader, max).unwrap(),
            Some(FrameRead::Line(line)) if line == b"abc"
        ));
        // CR CR LF: only the last CR is the terminator.
        let mut reader =
            std::io::BufReader::with_capacity(2, std::io::Cursor::new(b"ab\r\r\n".to_vec()));
        assert!(matches!(
            read_frame(&mut reader, max).unwrap(),
            Some(FrameRead::Line(line)) if line == b"ab\r"
        ));
    }

    #[test]
    fn a_crlf_frame_at_the_limit_is_dispatched_not_refused() {
        let (writer, output) = writer();
        let frame = br#"{"jsonrpc":"2.0","id":7,"method":"x/y"}"#;
        let mut input = frame.to_vec();
        input.extend_from_slice(b"\r\n");
        run_with_io_limited(
            std::io::Cursor::new(input),
            writer,
            frame.len(),
            |req, _| json!({"jsonrpc":"2.0","id":req.id,"result":{"ok":true}}),
        )
        .unwrap();
        let reply = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(reply["id"], 7, "{reply}");
        assert_eq!(reply["result"], json!({"ok":true}), "{reply}");
        assert!(output.try_recv().is_err(), "unexpected extra frame");
    }

    #[test]
    fn session_preserves_line_separator_wire_framing() {
        struct Bytes(Arc<Mutex<Vec<u8>>>);
        impl Write for Bytes {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let input =
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"note_get"}})
                .to_string();
        run_with_io(std::io::Cursor::new(input), Bytes(bytes.clone()), |_, _| json!({"jsonrpc":"2.0","id":1,"result":{"body":"before\u{2028}middle\u{2029}after"}})).unwrap();
        let wire = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(!wire.contains(['\u{2028}', '\u{2029}']));
        let parsed: Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(
            parsed["result"]["body"],
            "before\u{2028}middle\u{2029}after"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_and_ping_are_ingested_while_admitted_worker_stays_owned() {
        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let (writer, output) = writer();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            run_with_io(std::io::BufReader::new(server), writer, |req, cancel| {
                assert_eq!(
                    req.id,
                    Some(json!("active")),
                    "cancelled queued mutation was dispatched"
                );
                started_tx.send(()).unwrap();
                // Models a retained mutation: cancellation must not release its
                // ownership or claim to have aborted this blocking worker.
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(cancel.load(Ordering::Acquire));
                finished_tx.send(()).unwrap();
                json!({"jsonrpc":"2.0","id":req.id,"result":{"committed":true}})
            })
            .unwrap();
        });
        writeln!(client, "{}", json!({"jsonrpc":"2.0","id":"active","method":"tools/call","params":{"name":"set_extension"}})).unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        for value in [
            json!({"jsonrpc":"2.0","id":"queued","method":"tools/call","params":{"name":"set_extension"}}),
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"queued"}}),
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"active"}}),
            json!({"jsonrpc":"2.0","id":"control","method":"ping"}),
        ] {
            writeln!(client, "{value}").unwrap();
        }
        let response = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(response["id"], "control", "ping waited for worker release");
        assert!(
            matches!(finished_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "cancellation released retained worker"
        );
        release_tx.send(()).unwrap();
        drop(client);
        thread.join().unwrap();
        finished_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            output.try_recv().is_err(),
            "cancelled request emitted a late response"
        );
    }

    #[tokio::test]
    async fn cancelled_read_drops_the_rpc_future() {
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let marker = Dropped(dropped.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let (started, waiting) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            waiting.await.unwrap();
            flag.store(true, Ordering::Release);
        });
        let result = await_cancellable(Some(&cancel), async move {
            let _marker = marker;
            started.send(()).unwrap();
            std::future::pending::<anyhow::Result<()>>().await
        })
        .await;
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(
            dropped.load(Ordering::Acquire),
            "cancel only abandoned a handle, not its RPC future"
        );
    }

    #[test]
    #[cfg(unix)]
    fn cancelled_active_rpc_frees_same_session_for_followup_read() {
        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let (writer, output) = writer();
        let (started_tx, started_rx) = mpsc::channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let observed_drop = dropped.clone();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            run_with_io(std::io::BufReader::new(server), writer, |req, cancel| {
                if req.id == Some(json!("waiting-write")) {
                    struct DropSignal(Arc<AtomicBool>);
                    impl Drop for DropSignal {
                        fn drop(&mut self) {
                            self.0.store(true, Ordering::Release);
                        }
                    }
                    let signal = DropSignal(dropped.clone());
                    started_tx.send(()).unwrap();
                    let result: anyhow::Result<()> =
                        rt.block_on(await_cancellable(Some(cancel), async move {
                            let _signal = signal;
                            std::future::pending().await
                        }));
                    assert!(result.unwrap_err().to_string().contains("cancelled"));
                }
                json!({"jsonrpc":"2.0","id":req.id,"result":{}})
            })
            .unwrap();
        });
        writeln!(client, "{}", json!({"jsonrpc":"2.0","id":"waiting-write","method":"tools/call","params":{"name":"prune_stale"}})).unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        for value in [
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"waiting-write"}}),
            json!({"jsonrpc":"2.0","id":"read","method":"tools/call","params":{"name":"brain_status"}}),
            json!({"jsonrpc":"2.0","id":"ping","method":"ping"}),
        ] {
            writeln!(client, "{value}").unwrap();
        }
        let responses = [
            output.recv_timeout(Duration::from_secs(2)).unwrap(),
            output.recv_timeout(Duration::from_secs(2)).unwrap(),
        ];
        assert!(responses.iter().any(|value| value["id"] == "read"));
        assert!(responses.iter().any(|value| value["id"] == "ping"));
        assert!(observed_drop.load(Ordering::Acquire));
        drop(client);
        thread.join().unwrap();
        assert!(
            output.try_recv().is_err(),
            "cancelled RPC emitted a late response"
        );
    }
}
