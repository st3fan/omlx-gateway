use std::ops::Range;

use axum::body::{Body, Bytes, to_bytes};
use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::stream::try_unfold;
use reqwest::Response;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::usage::Observation;

pub const LIMIT: usize = 4 * 1024 * 1024;
const MAX_INPUTS: usize = 64;
const INVALID: &str = "invalid upstream event";

#[derive(Clone, Copy)]
pub enum Inference {
    Chat,
    Text,
    Embeddings { inputs: usize, base64: bool },
    Responses { stream: bool },
}

#[derive(Deserialize)]
struct ChatRequest<'a> {
    #[serde(borrow)]
    model: &'a RawValue,
}

#[derive(Deserialize)]
struct ResponsesRequest<'a> {
    #[serde(borrow)]
    model: &'a RawValue,
    #[serde(default)]
    stream: bool,
}

#[derive(Deserialize)]
struct TextRequest<'a> {
    #[serde(borrow)]
    model: &'a RawValue,
    #[serde(borrow)]
    prompt: &'a RawValue,
    #[serde(default, rename = "stream")]
    _stream: bool,
    #[serde(borrow, default, deserialize_with = "present_value")]
    suffix: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmbeddingRequest<'a> {
    #[serde(borrow)]
    model: &'a RawValue,
    #[serde(deserialize_with = "count_inputs")]
    input: usize,
    #[serde(default, deserialize_with = "present_value")]
    encoding_format: Option<String>,
    #[serde(default, rename = "dimensions", deserialize_with = "present_value")]
    _dimensions: Option<std::num::NonZeroU32>,
    #[serde(default, rename = "truncation", deserialize_with = "present_value")]
    _truncation: Option<bool>,
}

// Stop at the batch limit instead of allocating a Vec for every string in a 4 MiB body.
fn count_inputs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    struct Inputs;
    impl<'de> serde::de::Visitor<'de> for Inputs {
        type Value = usize;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a string or a batch of 1 to 64 strings")
        }

        fn visit_str<E>(self, _: &str) -> Result<usize, E> {
            Ok(1)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<usize, A::Error> {
            let mut count = 0;
            while seq.next_element::<String>()?.is_some() {
                count += 1;
                if count > MAX_INPUTS {
                    break;
                }
            }
            if !(1..=MAX_INPUTS).contains(&count) {
                return Err(serde::de::Error::invalid_length(count, &self));
            }
            Ok(count)
        }
    }
    d.deserialize_any(Inputs)
}

#[derive(Deserialize)]
struct Completion<'a> {
    #[serde(borrow, default, deserialize_with = "present_value")]
    model: Option<&'a RawValue>,
    error: Option<serde::de::IgnoredAny>,
}

// Distinguish an absent field from an explicit JSON null.
fn present_value<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

// Borrow the actual JSON token so identical strings elsewhere in the body stay untouched.
pub fn request_model(bytes: &[u8], path: &str) -> Option<(String, Range<usize>, Inference)> {
    let (raw, kind) = match path {
        crate::RESPONSES => {
            let request = crate::parse_object::<ResponsesRequest>(bytes)?;
            (
                request.model,
                Inference::Responses {
                    stream: request.stream,
                },
            )
        }
        crate::EMBEDDINGS => {
            let request = crate::parse_object::<EmbeddingRequest>(bytes)?;
            let base64 = match request.encoding_format.as_deref() {
                None | Some("float") => false,
                Some("base64") => true,
                _ => return None,
            };
            (
                request.model,
                Inference::Embeddings {
                    inputs: request.input,
                    base64,
                },
            )
        }
        crate::TEXT_COMPLETIONS => {
            let request = crate::parse_object::<TextRequest>(bytes)?;
            if !request.prompt.get().starts_with('"') || request.suffix.is_some() {
                return None;
            }
            (request.model, Inference::Text)
        }
        _ => (
            crate::parse_object::<ChatRequest>(bytes)?.model,
            Inference::Chat,
        ),
    };
    let id = serde_json::from_str(raw.get()).ok()?;
    let range = bytes.subslice_range(raw.get().as_bytes())?;
    Some((id, range.into(), kind))
}

// Only change the option's JSON token. In particular, don't reserialize prompts,
// tool arguments, or provider extensions. Ambiguous options stay upstream's concern.
pub fn request_usage(bytes: &[u8]) -> Option<Bytes> {
    #[derive(Deserialize)]
    struct Request<'a> {
        stream: bool,
        #[serde(borrow, default, deserialize_with = "present_value")]
        stream_options: Option<&'a RawValue>,
    }
    #[derive(Deserialize)]
    struct Options<'a> {
        #[serde(borrow, default, deserialize_with = "present_value")]
        include_usage: Option<&'a RawValue>,
    }

    let request = crate::parse_object::<Request>(bytes)?;
    if !request.stream {
        return None;
    }
    let (range, replacement): (Range<usize>, &[u8]) = match request.stream_options {
        None => {
            let end = bytes.trim_ascii_end().len() - 1;
            (end..end, br#","stream_options":{"include_usage":true}"#)
        }
        Some(raw) => {
            let options = raw.get().as_bytes();
            let span = bytes.subslice_range(options)?;
            if options == b"null" {
                (span.into(), br#"{"include_usage":true}"#)
            } else if let Some(flag) = crate::parse_object::<Options>(options)?.include_usage {
                if flag.get() != "false" {
                    return None;
                }
                (bytes.subslice_range(flag.get().as_bytes())?.into(), b"true")
            } else {
                let end = span.end - 1;
                let field: &[u8] = if options[1..options.len() - 1].trim_ascii().is_empty() {
                    br#""include_usage":true"#
                } else {
                    br#","include_usage":true"#
                };
                (end..end, field)
            }
        }
    };
    if bytes.len() - range.len() + replacement.len() > LIMIT {
        return None;
    }
    Some(
        [&bytes[..range.start], replacement, &bytes[range.end..]]
            .concat()
            .into(),
    )
}

fn model_range(bytes: &[u8]) -> Result<Option<Range<usize>>, &'static str> {
    let completion = crate::parse_object::<Completion>(bytes).ok_or(INVALID)?;
    if completion.error.is_some() {
        return Err(INVALID);
    }
    let Some(raw) = completion.model else {
        return Ok(None);
    };
    if !raw.get().starts_with('"') {
        return Err(INVALID);
    }
    let range = bytes.subslice_range(raw.get().as_bytes()).ok_or(INVALID)?;
    Ok(Some(range.into()))
}

pub fn replace(bytes: &[u8], range: Range<usize>, id: &str) -> Bytes {
    let mut result = Vec::with_capacity(bytes.len() - range.len() + id.len() + 2);
    result.extend_from_slice(&bytes[..range.start]);
    serde_json::to_writer(&mut result, id).expect("writing a string to a Vec cannot fail");
    result.extend_from_slice(&bytes[range.end..]);
    result.into()
}

#[derive(Deserialize)]
struct EmbeddingList<'a> {
    object: String,
    #[serde(borrow)]
    model: &'a RawValue,
    #[serde(borrow)]
    data: Vec<&'a RawValue>,
    #[serde(borrow)]
    usage: &'a RawValue,
    error: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct Usage {
    prompt_tokens: u64,
    total_tokens: u64,
}

#[derive(Deserialize)]
struct Embedding<'a> {
    object: String,
    index: usize,
    #[serde(borrow)]
    embedding: &'a RawValue,
}

// Validate one vector at a time. Forward the original bytes, including number spellings.
fn embedding_model_range(bytes: &[u8], inputs: usize, base64: bool) -> Option<Range<usize>> {
    let list = crate::parse_object::<EmbeddingList>(bytes)?;
    let usage = crate::parse_object::<Usage>(list.usage.get().as_bytes())?;
    if list.error.is_some()
        || list.object != "list"
        || list.data.len() != inputs
        || usage.total_tokens < usage.prompt_tokens
        || serde_json::from_str::<String>(list.model.get())
            .ok()?
            .trim()
            .is_empty()
    {
        return None;
    }
    let mut seen = [false; MAX_INPUTS];
    let mut width = None;
    for raw in list.data {
        let item = crate::parse_object::<Embedding>(raw.get().as_bytes())?;
        if item.object != "embedding" || item.index >= inputs || seen[item.index] {
            return None;
        }
        seen[item.index] = true;
        let vector = item.embedding.get();
        let len = if base64 {
            let data = BASE64_STANDARD
                .decode(serde_json::from_str::<String>(vector).ok()?)
                .ok()?;
            let (floats, remainder) = data.as_chunks::<4>();
            if !remainder.is_empty() || !floats.iter().all(|&f| f32::from_le_bytes(f).is_finite()) {
                return None;
            }
            floats.len()
        } else {
            let values = serde_json::from_str::<Vec<f32>>(vector).ok()?;
            if !values.iter().all(|x| x.is_finite()) {
                return None;
            }
            values.len()
        };
        if len == 0 || width.replace(len).is_some_and(|old| old != len) {
            return None;
        }
    }
    Some(bytes.subslice_range(list.model.get().as_bytes())?.into())
}

#[derive(Deserialize)]
struct ResponseObject<'a> {
    object: String,
    id: String,
    status: String,
    error: Option<serde::de::IgnoredAny>,
    #[serde(borrow)]
    model: &'a RawValue,
    #[serde(borrow)]
    output: &'a RawValue,
}

// JSON replies and lifecycle events carry the same response object. Only the
// latter may still be in progress. Never inspect model fields inside output.
fn response_model<'a>(bytes: &'a [u8], event: Option<&str>) -> Option<&'a RawValue> {
    let reply = crate::parse_object::<ResponseObject>(bytes)?;
    let valid_status = match event {
        None => matches!(reply.status.as_str(), "completed" | "incomplete"),
        Some("response.created" | "response.in_progress") => reply.status == "in_progress",
        Some("response.completed") => reply.status == "completed",
        Some("response.incomplete") => reply.status == "incomplete",
        _ => false,
    };
    if !valid_status
        || reply.error.is_some()
        || reply.object != "response"
        || reply.id.trim().is_empty()
        || !reply.output.get().starts_with('[')
        || serde_json::from_str::<String>(reply.model.get())
            .ok()?
            .trim()
            .is_empty()
    {
        return None;
    }
    Some(reply.model)
}

pub async fn json_response(response: Response, id: Option<&str>, kind: Inference) -> Option<Bytes> {
    let bytes = to_bytes(Body::from_stream(response.bytes_stream()), LIMIT)
        .await
        .ok()?;
    let range = match kind {
        Inference::Embeddings { inputs, base64 } => embedding_model_range(&bytes, inputs, base64)?,
        Inference::Responses { .. } => bytes
            .subslice_range(response_model(&bytes, None)?.get().as_bytes())?
            .into(),
        _ => model_range(&bytes).ok()??,
    };
    let body = match id {
        Some(id) => replace(&bytes, range, id),
        None => bytes,
    };
    if matches!(
        kind,
        Inference::Embeddings { .. } | Inference::Responses { .. }
    ) && body.len() > LIMIT
    {
        return None;
    }
    Some(body)
}

pub fn stream(
    response: Response,
    id: Option<&str>,
    kind: Inference,
    mut tracker: Option<crate::usage::Tracker>,
) -> Body {
    if let Some(t) = &mut tracker {
        t.body(response.status(), true);
    }
    let events = Events {
        response,
        tracker,
        id: id.map(str::to_owned),
        chunk: Bytes::new(),
        responses: matches!(kind, Inference::Responses { .. }),
        plain_chat: matches!(kind, Inference::Chat) && id.is_none(),
        failure: None,
        overflow: None,
        finished: false,
    };
    Body::from_stream(try_unfold(events, Events::next))
}

struct Events {
    response: Response,
    tracker: Option<crate::usage::Tracker>,
    id: Option<String>,
    chunk: Bytes,
    responses: bool,
    plain_chat: bool,
    failure: Option<&'static str>,
    overflow: Option<(bool, bool)>,
    finished: bool,
}

impl Events {
    async fn next(mut self) -> Result<Option<(Bytes, Self)>, &'static str> {
        let mut event = Vec::new();
        let (mut empty_line, mut cr) = self.overflow.unwrap_or((true, false));
        'read: loop {
            if self.chunk.is_empty() {
                let Some(chunk) = self.response.chunk().await.map_err(|_| INVALID)? else {
                    if self.plain_chat && !event.is_empty() {
                        self.failure.get_or_insert("interrupted");
                        return Ok(Some((event.into(), self)));
                    }
                    if !event.is_empty() || (self.responses && !self.finished) {
                        return Err(INVALID);
                    }
                    if let Some(tracker) = self.tracker {
                        let outcome = if self.finished {
                            "success"
                        } else {
                            "interrupted"
                        };
                        tracker.complete(self.failure.unwrap_or(outcome)).await;
                    }
                    return Ok(None);
                };
                self.chunk = chunk;
            }
            for (i, &byte) in self.chunk.iter().enumerate() {
                if event.len() == LIMIT {
                    if !self.plain_chat {
                        return Err(INVALID);
                    }
                    // Relay oversized plain chat unchanged. Resume filtering at the next event.
                    self.failure.get_or_insert("unverified");
                    self.overflow = Some((empty_line, cr));
                    self.chunk = self.chunk.slice(i..);
                    return Ok(Some((event.into(), self)));
                }
                let crlf = byte == b'\n' && cr;
                cr = byte == b'\r';
                // A filtered event's last CRLF may straddle two HTTP chunks.
                if crlf && event.is_empty() && self.overflow.is_none() {
                    continue;
                }
                event.push(byte);
                if crlf {
                    continue;
                }
                let newline = matches!(byte, b'\n' | b'\r');
                if newline && empty_line {
                    self.chunk = self.chunk.slice(i + 1..);
                    // CR alone terminates a line. Never wait for a possible LF in the next read.
                    if byte == b'\r' && self.chunk.starts_with(b"\n") && event.len() < LIMIT {
                        event.push(b'\n');
                        self.chunk = self.chunk.slice(1..);
                    }
                    if self.overflow.take().is_some() {
                        return Ok(Some((event.into(), self)));
                    }
                    cr = event.ends_with(b"\r");
                    let output = self.rewrite_event(event)?;
                    if !output.is_empty() {
                        return Ok(Some((output, self)));
                    }
                    event = Vec::new();
                    continue 'read;
                }
                empty_line = newline;
            }
            self.chunk = Bytes::new();
        }
    }

    fn rewrite_event(&mut self, event: Vec<u8>) -> Result<Bytes, &'static str> {
        // Align the JSON with the original event offsets, including across multiple data lines.
        // Only the model token is replaced; comments, SSE fields and line endings survive.
        let mut data = Vec::new();
        let mut name = None;
        let text = match std::str::from_utf8(&event) {
            Ok(text) => text,
            Err(_) if self.plain_chat => {
                self.failure.get_or_insert("error");
                return Ok(event.into());
            }
            Err(_) => return Err(INVALID),
        };
        for line in text.trim_start_matches('\u{feff}').split(['\r', '\n']) {
            if let Some(value) = line.strip_prefix("data:") {
                let start = text.substr_range(value).ok_or(INVALID)?.start;
                data.resize(start, b'\n');
                data.extend_from_slice(value.as_bytes());
            } else if self.responses && !line.is_empty() {
                // A bare error line must not pass through as a keepalive.
                match line.split_once(':') {
                    Some(("" | "id" | "retry", _)) => {}
                    Some(("event", value)) if name.is_none() => name = Some(value.trim()),
                    _ => return Err(INVALID),
                }
            }
        }
        if name.is_none()
            && (data.trim_ascii().is_empty()
                || (data.trim_ascii() == b"[DONE]" && (!self.responses || self.finished)))
        {
            if data.trim_ascii() == b"[DONE]" {
                self.finished = true;
            }
            return Ok(event.into());
        }
        let range = if self.responses {
            let frame = crate::parse_object::<ResponseEvent>(&data).ok_or(INVALID)?;
            let kind = frame.r#type.as_str();
            if self.finished
                || frame.error.is_some()
                || !kind.starts_with("response.")
                || matches!(kind, "response.failed" | "response.error")
                || name.is_some_and(|n| n != kind)
            {
                return Err(INVALID);
            }
            self.finished = matches!(kind, "response.completed" | "response.incomplete");
            if let Some(tracker) = &mut self.tracker
                && tracker.waiting_for_output()
                && matches!(
                    kind,
                    "response.output_text.delta"
                        | "response.function_call_arguments.delta"
                        | "response.reasoning_text.delta"
                )
                && let Some(value) = crate::parse_object::<serde_json::Value>(&data)
                && value["delta"].as_str().is_some_and(|s| !s.is_empty())
            {
                tracker.first_output();
            }
            if self.finished
                || matches!(kind, "response.created" | "response.in_progress")
                || frame.response.is_some()
            {
                let raw = frame.response.ok_or(INVALID)?;
                let model = response_model(raw.get().as_bytes(), Some(kind)).ok_or(INVALID)?;
                if self.finished
                    && let Some(tracker) = &mut self.tracker
                {
                    tracker.observe(raw.get().as_bytes());
                }
                Some(
                    data.subslice_range(model.get().as_bytes())
                        .ok_or(INVALID)?
                        .into(),
                )
            } else {
                None
            }
        } else {
            // Plain chat relays upstream errors; translated streams must reject them.
            let range = if self.plain_chat {
                None
            } else {
                model_range(&data)?
            };
            if let Some(tracker) = &mut self.tracker {
                match tracker.observe(&data) {
                    Observation::PrivateUsage => return Ok(Bytes::new()),
                    Observation::Invalid if self.plain_chat => {
                        self.failure.get_or_insert("error");
                    }
                    _ => {}
                }
            }
            range
        };
        let result = match (range, self.id.as_deref()) {
            (Some(range), Some(id)) => replace(&event, range, id),
            _ => event.into(),
        };
        if self.responses && result.len() > LIMIT {
            return Err(INVALID);
        }
        Ok(result)
    }
}

#[derive(Deserialize)]
struct ResponseEvent<'a> {
    r#type: String,
    error: Option<serde::de::IgnoredAny>,
    #[serde(borrow, default, deserialize_with = "present_value")]
    response: Option<&'a RawValue>,
}
