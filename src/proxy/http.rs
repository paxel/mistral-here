//! HTTP/1.1 request stream rewriting. The sidecar sees the decrypted request
//! stream of one connection and replaces a session's placeholder by the real
//! secret in the request headers, request after request; bodies, and
//! everything after a protocol upgrade, pass through unchanged.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// Header blocks larger than this are passed on unchanged.
const MAX_HEADERS: usize = 64 * 1024;

/// One placeholder and what replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swap {
    pub placeholder: String,
    pub secret: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    /// Collecting a request's header block.
    Headers(Vec<u8>),
    /// Copying `n` more body bytes.
    Body(u64),
    /// Reading a chunk-size line.
    ChunkSize(Vec<u8>),
    /// Copying `n` more chunk bytes, the closing CRLF included.
    ChunkData(u64),
    /// Reading the trailer section after the last chunk.
    Trailers(Vec<u8>),
    /// After an upgrade, or anything that is not HTTP/1.1: copied as it is.
    Raw,
}

/// Rewrites one connection's request stream.
#[derive(Debug, Clone)]
pub struct Rewriter {
    swaps: Vec<Swap>,
    state: State,
}

impl Rewriter {
    pub fn new(swaps: Vec<Swap>) -> Self {
        Self {
            swaps,
            state: State::Headers(Vec::new()),
        }
    }

    /// Take the next bytes from the client; returns what goes upstream.
    pub fn feed(&mut self, mut input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        while !input.is_empty() {
            input = self.step(input, &mut out);
        }
        out
    }

    /// Consume a prefix of `input` in the current state.
    fn step<'a>(&mut self, input: &'a [u8], out: &mut Vec<u8>) -> &'a [u8] {
        match &mut self.state {
            State::Raw => {
                out.extend_from_slice(input);
                &[]
            }
            State::Body(n) | State::ChunkData(n) => {
                let take = usize::try_from(*n).unwrap_or(usize::MAX).min(input.len());
                let (now, rest) = input.split_at(take);
                out.extend_from_slice(now);
                *n = n.saturating_sub(take as u64);
                if *n == 0 {
                    self.state = match self.state {
                        State::ChunkData(_) => State::ChunkSize(Vec::new()),
                        _ => State::Headers(Vec::new()),
                    };
                }
                rest
            }
            State::Headers(buf) => {
                let (rest, done) = collect_until(buf, input, b"\r\n\r\n");
                if done {
                    let block = std::mem::take(buf);
                    let (rewritten, next) = self.finish_headers(&block);
                    out.extend_from_slice(&rewritten);
                    self.state = next;
                } else if buf.len() > MAX_HEADERS {
                    out.extend_from_slice(buf);
                    self.state = State::Raw;
                }
                rest
            }
            State::ChunkSize(buf) => {
                let (rest, done) = collect_until(buf, input, b"\r\n");
                if done {
                    out.extend_from_slice(buf);
                    let size = chunk_size(buf);
                    self.state = match size {
                        Some(0) => State::Trailers(Vec::new()),
                        Some(n) => State::ChunkData(n.saturating_add(2)),
                        None => State::Raw,
                    };
                } else if buf.len() > 1024 {
                    out.extend_from_slice(buf);
                    self.state = State::Raw;
                }
                rest
            }
            State::Trailers(buf) => {
                // The trailer section ends with an empty line: right away, or
                // after trailer fields.
                let mut rest: &[u8] = &[];
                let mut done = false;
                for (i, byte) in input.iter().enumerate() {
                    buf.push(*byte);
                    if buf.as_slice() == b"\r\n" || buf.ends_with(b"\r\n\r\n") {
                        rest = input.get(i.saturating_add(1)..).unwrap_or_default();
                        done = true;
                        break;
                    }
                }
                if done {
                    out.extend_from_slice(buf);
                    self.state = State::Headers(Vec::new());
                } else if buf.len() > MAX_HEADERS {
                    out.extend_from_slice(buf);
                    self.state = State::Raw;
                }
                rest
            }
        }
    }

    /// Rewrite a complete header block and pick the state that follows it.
    fn finish_headers(&self, block: &[u8]) -> (Vec<u8>, State) {
        let Ok(text) = std::str::from_utf8(block) else {
            return (block.to_vec(), State::Raw);
        };
        let mut lines = text.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut out = String::with_capacity(text.len());
        out.push_str(request_line);
        out.push_str("\r\n");
        let mut length: Option<u64> = None;
        let mut chunked = false;
        let mut upgrade = request_line.starts_with("CONNECT ");
        for line in lines.filter(|l| !l.is_empty()) {
            let Some((name, value)) = line.split_once(':') else {
                out.push_str(line);
                out.push_str("\r\n");
                continue;
            };
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse().ok(),
                "transfer-encoding" => {
                    chunked = value.to_ascii_lowercase().contains("chunked");
                }
                "upgrade" => upgrade = true,
                _ => {}
            }
            out.push_str(name);
            out.push_str(": ");
            out.push_str(&self.swap_value(name, value));
            out.push_str("\r\n");
        }
        out.push_str("\r\n");
        let next = if upgrade {
            State::Raw
        } else if chunked {
            State::ChunkSize(Vec::new())
        } else {
            match length {
                Some(n) if n > 0 => State::Body(n),
                _ => State::Headers(Vec::new()),
            }
        };
        (out.into_bytes(), next)
    }

    /// Replace the placeholders in one header value, inside Basic credentials too.
    fn swap_value(&self, name: &str, value: &str) -> String {
        let mut v = value.to_string();
        for s in &self.swaps {
            v = v.replace(&s.placeholder, &s.secret);
        }
        if name.trim().eq_ignore_ascii_case("authorization")
            && let Some(encoded) = value.strip_prefix("Basic ")
            && let Ok(raw) = STANDARD.decode(encoded.trim())
            && let Ok(text) = String::from_utf8(raw)
        {
            let mut t = text.clone();
            for s in &self.swaps {
                t = t.replace(&s.placeholder, &s.secret);
            }
            if t != text {
                return format!("Basic {}", STANDARD.encode(t));
            }
        }
        v
    }
}

/// Append `input` to `buf` up to and including `end`. Returns the unread rest
/// of `input` and whether `end` was reached.
fn collect_until<'a>(buf: &mut Vec<u8>, input: &'a [u8], end: &[u8]) -> (&'a [u8], bool) {
    for (i, byte) in input.iter().enumerate() {
        buf.push(*byte);
        if buf.ends_with(end) {
            return (input.get(i.saturating_add(1)..).unwrap_or_default(), true);
        }
    }
    (&[], false)
}

/// The size of a chunk-size line (`1a;ext=1\r\n`).
fn chunk_size(line: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(line).ok()?.trim_end();
    let hex = text.split(';').next()?.trim();
    u64::from_str_radix(hex, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewriter() -> Rewriter {
        Rewriter::new(vec![Swap {
            placeholder: "PH".into(),
            secret: "real-token".into(),
        }])
    }

    #[test]
    fn swaps_the_placeholder_in_every_request_of_a_connection() {
        let mut r = rewriter();
        let input = b"POST /v1/messages HTTP/1.1\r\nHost: api\r\nAuthorization: Bearer PH\r\nContent-Length: 5\r\n\r\nPH PHGET / HTTP/1.1\r\nx-api-key: PH\r\n\r\n";
        let out = String::from_utf8(r.feed(input)).unwrap_or_default();
        assert_eq!(
            out,
            "POST /v1/messages HTTP/1.1\r\nHost: api\r\nAuthorization: Bearer real-token\r\nContent-Length: 5\r\n\r\nPH PHGET / HTTP/1.1\r\nx-api-key: real-token\r\n\r\n"
        );
    }

    #[test]
    fn works_byte_by_byte_and_through_chunked_bodies() {
        let mut r = rewriter();
        let input = b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nPHx\r\n0\r\n\r\nGET / HTTP/1.1\r\nAuthorization: token PH\r\n\r\n";
        let mut out = Vec::new();
        for b in input {
            out.extend(r.feed(&[*b]));
        }
        let out = String::from_utf8(out).unwrap_or_default();
        assert!(
            out.contains("3\r\nPHx\r\n0\r\n\r\n"),
            "body untouched: {out}"
        );
        assert!(out.ends_with("Authorization: token real-token\r\n\r\n"));
    }

    #[test]
    fn swaps_inside_basic_credentials() {
        let mut r = rewriter();
        let creds = STANDARD.encode("x-access-token:PH");
        let input = format!("GET / HTTP/1.1\r\nAuthorization: Basic {creds}\r\n\r\n");
        let out = String::from_utf8(r.feed(input.as_bytes())).unwrap_or_default();
        let want = STANDARD.encode("x-access-token:real-token");
        assert!(
            out.contains(&format!("Authorization: Basic {want}")),
            "{out}"
        );
    }

    #[test]
    fn an_upgrade_turns_the_rest_into_raw_bytes() {
        let mut r = rewriter();
        let out = r.feed(b"GET /ws HTTP/1.1\r\nUpgrade: websocket\r\n\r\nPH\r\n\r\n");
        assert!(String::from_utf8_lossy(&out).ends_with("\r\n\r\nPH\r\n\r\n"));
    }

    #[test]
    fn trailers_and_bad_chunk_sizes() {
        let mut r = rewriter();
        let out = r.feed(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-T: 1\r\n\r\nGET / HTTP/1.1\r\nA: PH\r\n\r\n");
        assert!(String::from_utf8_lossy(&out).ends_with("A: real-token\r\n\r\n"));
        let mut bad = rewriter();
        let out = bad.feed(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nA: PH\r\n");
        assert!(String::from_utf8_lossy(&out).ends_with("zz\r\nA: PH\r\n"));
    }

    #[test]
    fn oversized_headers_pass_unchanged() {
        let mut r = rewriter();
        let mut input = b"GET / HTTP/1.1\r\nA: PH\r\nX: ".to_vec();
        input.extend(vec![b'a'; MAX_HEADERS + 10]);
        let out = r.feed(&input);
        assert_eq!(out, input);
    }
}
