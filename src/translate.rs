use std::ops::Range;

use axum::body::{Body, Bytes, to_bytes};
use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::stream::try_unfold;
use reqwest::Response;
use serde::Deserialize;
use serde_json::value::RawValue;

const LIMIT: usize = 4 * 1024 * 1024;
const MAX_INPUTS: usize = 64;
const INVALID: &str = "invalid upstream event";

#[derive(Clone, Copy)]
pub enum Inference {
    Chat,
    Text,
    Embeddings { inputs: usize, base64: bool },
}

#[derive(Deserialize)]
struct ChatRequest<'a> {
    #[serde(borrow)]
    model: &'a RawValue,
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

pub async fn json_response(response: Response, id: Option<&str>, kind: Inference) -> Option<Body> {
    let bytes = to_bytes(Body::from_stream(response.bytes_stream()), LIMIT)
        .await
        .ok()?;
    let range = match kind {
        Inference::Embeddings { inputs, base64 } => embedding_model_range(&bytes, inputs, base64)?,
        _ => model_range(&bytes).ok()??,
    };
    let body = match id {
        Some(id) => replace(&bytes, range, id),
        None => bytes,
    };
    if matches!(kind, Inference::Embeddings { .. }) && body.len() > LIMIT {
        return None;
    }
    Some(Body::from(body))
}

pub fn stream(response: Response, id: Option<&str>) -> Body {
    let events = Events {
        response,
        id: id.map(str::to_owned),
        chunk: Bytes::new(),
    };
    Body::from_stream(try_unfold(events, Events::next))
}

struct Events {
    response: Response,
    id: Option<String>,
    chunk: Bytes,
}

impl Events {
    async fn next(mut self) -> Result<Option<(Bytes, Self)>, &'static str> {
        let mut event = Vec::new();
        let mut empty_line = true;
        loop {
            if self.chunk.is_empty() {
                let Some(chunk) = self.response.chunk().await.map_err(|_| INVALID)? else {
                    return if event.is_empty() {
                        Ok(None)
                    } else {
                        Err(INVALID)
                    };
                };
                self.chunk = chunk;
            }
            for (i, &byte) in self.chunk.iter().enumerate() {
                if event.len() == LIMIT {
                    return Err(INVALID);
                }
                let crlf = byte == b'\n' && event.last() == Some(&b'\r');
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
                    return Ok(Some((rewrite_event(event, self.id.as_deref())?, self)));
                }
                empty_line = newline;
            }
            self.chunk = Bytes::new();
        }
    }
}

fn rewrite_event(event: Vec<u8>, id: Option<&str>) -> Result<Bytes, &'static str> {
    // Align the JSON with the original event offsets, including across multiple data lines.
    // Only the model token is replaced; comments, SSE fields and line endings survive.
    let mut data = Vec::new();
    let text = std::str::from_utf8(&event).map_err(|_| INVALID)?;
    for line in text.trim_start_matches('\u{feff}').split(['\r', '\n']) {
        if let Some(value) = line.strip_prefix("data:") {
            let start = text.substr_range(value).ok_or(INVALID)?.start;
            data.resize(start, b'\n');
            data.extend_from_slice(value.as_bytes());
        }
    }
    if data.trim_ascii().is_empty() || data.trim_ascii() == b"[DONE]" {
        return Ok(event.into());
    }
    match (model_range(&data)?, id) {
        (Some(range), Some(id)) => Ok(replace(&event, range, id)),
        _ => Ok(event.into()),
    }
}
