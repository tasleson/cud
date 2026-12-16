//! Reading a response body without trusting its size.

use crate::error::error_chain;
use reqwest::Response;

/// The start of `resp`'s body, at most `limit` bytes, and whether more was left unread.
/// Reading stops as soon as the limit is passed, so a server cannot make us hold or wait
/// for a huge body.
pub async fn read_capped(mut resp: Response, limit: usize) -> Result<(Vec<u8>, bool), String> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| error_chain(&e))? {
        let room = limit - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, false))
}
