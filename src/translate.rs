use std::ops::Range;

use axum::body::{Body, Bytes, to_bytes};
use futures_util::stream::try_unfold;
use reqwest::Response;
use serde::Deserialize;
use serde_json::value::RawValue;

const LIMIT: usize = 4 * 1024 * 1024;
const INVALID: &str = "invalid upstream event";

#[derive(Deserialize)]
struct Chat<'a> {
    #[serde(borrow, default, deserialize_with = "present_model")]
    model: Option<&'a RawValue>,
}

// A stream event may omit model, but an explicit null is not a model ID.
fn present_model<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(d).map(Some)
}

// Borrow the actual JSON token so identical strings elsewhere in the body stay untouched.
fn model_range(bytes: &[u8]) -> Result<Option<Range<usize>>, &'static str> {
    let chat = crate::parse_object::<Chat>(bytes).ok_or(INVALID)?;
    let Some(raw) = chat.model else {
        return Ok(None);
    };
    if !raw.get().starts_with('"') {
        return Err(INVALID);
    }
    let range = bytes.subslice_range(raw.get().as_bytes()).ok_or(INVALID)?;
    Ok(Some(range.into()))
}

pub fn request_model(bytes: &[u8]) -> Option<(String, Range<usize>)> {
    let range = model_range(bytes).ok()??;
    let id = serde_json::from_slice(&bytes[range.clone()]).ok()?;
    Some((id, range))
}

pub fn replace(bytes: &[u8], range: Range<usize>, id: &str) -> Bytes {
    let mut result = Vec::with_capacity(bytes.len() - range.len() + id.len() + 2);
    result.extend_from_slice(&bytes[..range.start]);
    serde_json::to_writer(&mut result, id).expect("writing a string to a Vec cannot fail");
    result.extend_from_slice(&bytes[range.end..]);
    result.into()
}

pub async fn completion(response: Response, id: &str) -> Option<Body> {
    let bytes = to_bytes(Body::from_stream(response.bytes_stream()), LIMIT)
        .await
        .ok()?;
    let range = model_range(&bytes).ok()??;
    Some(Body::from(replace(&bytes, range, id)))
}

pub fn stream(response: Response, id: &str) -> Body {
    let events = Events {
        response,
        id: id.to_owned(),
        chunk: Bytes::new(),
    };
    Body::from_stream(try_unfold(events, Events::next))
}

struct Events {
    response: Response,
    id: String,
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
                    return Ok(Some((rewrite_event(event, &self.id)?, self)));
                }
                empty_line = newline;
            }
            self.chunk = Bytes::new();
        }
    }
}

fn rewrite_event(event: Vec<u8>, id: &str) -> Result<Bytes, &'static str> {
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
    match model_range(&data)? {
        Some(range) => Ok(replace(&event, range, id)),
        None => Ok(event.into()),
    }
}
