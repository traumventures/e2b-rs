//! Reading answers up to a limit. envd runs in the sandbox, where whoever has root can answer in its place, so an answer
//! may have any length.

use bytes::BytesMut;
use serde::de::DeserializeOwned;

use crate::error::{Error, Result};

/// The longest answer to a call other than reading a file.
pub(crate) const LARGEST_ANSWER: usize = 16 << 20;
/// The longest error message.
const LARGEST_ERROR: usize = 64 << 10;

/// The whole body, or an error when it has more than `limit` bytes.
pub(crate) async fn bytes(mut resp: reqwest::Response, limit: usize, context: &str) -> Result<BytesMut> {
    let mut all = BytesMut::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| Error::from_reqwest(e, context))? {
        if chunk.len() > limit - all.len() {
            return Err(Error::Protocol(format!("{context}: the answer has more than {limit} bytes")));
        }
        all.extend_from_slice(&chunk);
    }
    Ok(all)
}

pub(crate) async fn json<T: DeserializeOwned>(resp: reqwest::Response, context: &str) -> Result<T> {
    let all = bytes(resp, LARGEST_ANSWER, context).await?;
    serde_json::from_slice(&all).map_err(|e| Error::Protocol(format!("decode {context}: {e}")))
}

/// The start of an error's body; what cannot be read is left out.
pub(crate) async fn error_text(mut resp: reqwest::Response) -> String {
    let mut all = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let room = LARGEST_ERROR - all.len();
        all.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if all.len() == LARGEST_ERROR {
            break;
        }
    }
    String::from_utf8_lossy(&all).into_owned()
}
