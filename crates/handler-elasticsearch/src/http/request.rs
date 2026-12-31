//! Incremental HTTP/1.1 request parser (`T056`; FR-OS-101/102/110).
//!
//! * request line + headers, with folded headers refused;
//! * a hard header-section limit (default 16 KiB → `431`);
//! * `Content-Length` and `Transfer-Encoding: chunked`, with chunk extensions
//!   ignored and trailers consumed;
//! * conflicting framing, a malformed chunk and a truncated body are `400`;
//! * absolute-URI request targets accepted, the query string kept raw;
//! * repeated query keys preserved, `+` decoded as space.
//!
//! [`RequestParser`] is fed bytes and polled, so the connection loop only reads
//! when it needs more and the buffer is bounded by [`HttpLimits`].

use crate::http::errors::HttpError;

/// The default header-section ceiling (`contracts/http-surface-increment1.md` §1).
pub const DEFAULT_HEADER_LIMIT: usize = 16 * 1024;
/// The default request-body ceiling. Must stay at least the `015` `max_value`
/// floor (16 MiB) so a legitimate document is not refused by the listener.
pub const DEFAULT_BODY_LIMIT: usize = 16 * 1024 * 1024;

/// Framing limits for one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpLimits {
    pub max_header_bytes: usize,
    pub max_body_bytes: usize,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_header_bytes: DEFAULT_HEADER_LIMIT,
            max_body_bytes: DEFAULT_BODY_LIMIT,
        }
    }
}

/// One parsed request head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub method: String,
    pub target: String,
    /// Lowercased header names, in wire order; repeats are preserved.
    pub headers: Vec<(String, String)>,
    pub http_10: bool,
}

impl Head {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// `Connection:` tokens, lowercased.
    pub fn has_connection_token(&self, token: &str) -> bool {
        self.all("connection")
            .flat_map(|value| value.split(','))
            .any(|item| item.trim().eq_ignore_ascii_case(token))
    }

    pub fn expects_continue(&self) -> bool {
        self.all("expect")
            .flat_map(|value| value.split(','))
            .any(|item| item.trim().eq_ignore_ascii_case("100-continue"))
    }
}

/// A complete request: the head plus the decoded body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRequest {
    pub method: String,
    /// The raw request target (absolute form stripped of scheme and authority).
    pub target: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub http_10: bool,
}

impl ParsedRequest {
    pub fn head(&self) -> Head {
        Head {
            method: self.method.clone(),
            target: self.target.clone(),
            headers: self.headers.clone(),
            http_10: self.http_10,
        }
    }
}

/// The result of one [`RequestParser::poll`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseState {
    /// More bytes are required before a request is complete.
    NeedMore,
    /// A complete request and the number of buffered bytes it consumed.
    Complete(ParsedRequest, usize),
    /// The bytes cannot be framed; the connection answers and closes.
    BadRequest(HttpError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    Empty,
    ContentLength(usize),
    Chunked,
}

/// The incremental request parser.
#[derive(Debug)]
pub struct RequestParser {
    buf: Vec<u8>,
    limits: HttpLimits,
    head: Option<(Head, usize)>,
    framing: Framing,
    continue_sent: bool,
}

impl Default for RequestParser {
    fn default() -> Self {
        Self::new(HttpLimits::default())
    }
}

impl RequestParser {
    pub fn new(limits: HttpLimits) -> Self {
        Self {
            buf: Vec::new(),
            limits,
            head: None,
            framing: Framing::Empty,
            continue_sent: false,
        }
    }

    /// Append freshly read bytes. A header section over the limit is refused
    /// here instead of growing the buffer.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), HttpError> {
        self.buf.extend_from_slice(bytes);
        if self.head.is_none() {
            if find_header_end(&self.buf).is_none() && self.buf.len() >= self.limits.max_header_bytes
            {
                return Err(HttpError::header_fields_too_large(
                    self.limits.max_header_bytes,
                ));
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn buffered(&self) -> &[u8] {
        &self.buf
    }

    /// True when the head is parsed, the body is pending, and the client asked
    /// for `Expect: 100-continue` and has not been answered yet.
    pub fn expects_continue(&self) -> bool {
        match (&self.head, self.framing) {
            (Some((head, _)), framing) if !self.continue_sent && framing != Framing::Empty => {
                head.expects_continue()
            }
            _ => false,
        }
    }

    /// Record that the interim `100 Continue` was written.
    pub fn mark_continue_sent(&mut self) {
        self.continue_sent = true;
    }

    /// Drop `consumed` bytes of a completed request.
    pub fn consume(&mut self, consumed: usize) {
        let consumed = consumed.min(self.buf.len());
        self.buf.drain(..consumed);
        self.head = None;
        self.framing = Framing::Empty;
        self.continue_sent = false;
    }

    /// Try to produce one complete request.
    pub fn poll(&mut self) -> ParseState {
        if self.head.is_none() {
            let Some(header_end) = find_header_end(&self.buf) else {
                if self.buf.len() >= self.limits.max_header_bytes {
                    return ParseState::BadRequest(HttpError::header_fields_too_large(
                        self.limits.max_header_bytes,
                    ));
                }
                return ParseState::NeedMore;
            };
            let header_len = header_end + 4;
            let raw = &self.buf[..header_end];
            let head = match parse_head(raw) {
                Ok(head) => head,
                Err(error) => return ParseState::BadRequest(error),
            };
            let framing = match framing_of(&head, self.limits.max_body_bytes) {
                Ok(framing) => framing,
                Err(error) => return ParseState::BadRequest(error),
            };
            self.head = Some((head, header_len));
            self.framing = framing;
        }

        let (head, header_len) = match &self.head {
            Some((head, header_len)) => (head.clone(), *header_len),
            None => return ParseState::NeedMore,
        };
        let body_bytes = &self.buf[header_len..];
        let (body, consumed_body) = match self.framing {
            Framing::Empty => (Vec::new(), 0),
            Framing::ContentLength(length) => {
                if body_bytes.len() < length {
                    return ParseState::NeedMore;
                }
                (body_bytes[..length].to_vec(), length)
            }
            Framing::Chunked => match decode_chunked(body_bytes, self.limits.max_body_bytes) {
                Ok(Some(decoded)) => decoded,
                Ok(None) => return ParseState::NeedMore,
                Err(error) => return ParseState::BadRequest(error),
            },
        };

        let (path, query) = match split_target(&head.target) {
            Ok(parts) => parts,
            Err(error) => return ParseState::BadRequest(error),
        };
        ParseState::Complete(
            ParsedRequest {
                method: head.method,
                target: head.target,
                path,
                query,
                headers: head.headers,
                body,
                http_10: head.http_10,
            },
            header_len + consumed_body,
        )
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_head(raw: &[u8]) -> Result<Head, HttpError> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| HttpError::bad_request("the request head is not valid UTF-8"))?;
    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpError::bad_request("the request line is missing"))?;
    let mut parts = request_line.split(' ');
    let method = parts
        .next()
        .filter(|method| !method.is_empty() && method.bytes().all(is_token_byte))
        .ok_or_else(|| HttpError::bad_request("the request method is missing or malformed"))?;
    let target = parts
        .next()
        .filter(|target| !target.is_empty())
        .ok_or_else(|| HttpError::bad_request("the request target is missing"))?;
    let version = parts
        .next()
        .ok_or_else(|| HttpError::bad_request("the HTTP version is missing"))?;
    if parts.next().is_some() {
        return Err(HttpError::bad_request(
            "the request line has more than three fields",
        ));
    }
    let http_10 = match version {
        "HTTP/1.1" => false,
        "HTTP/1.0" => true,
        other => {
            return Err(HttpError::bad_request(format!(
                "HTTP version [{other}] is not supported; HTTP/1.0 and HTTP/1.1 are"
            )))
        }
    };

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            // RFC 9112 §5.2: obs-fold is refused, never reinterpreted.
            return Err(HttpError::bad_request(
                "folded header lines are not accepted",
            ));
        }
        let (name, value) = line.split_once(':').ok_or_else(|| {
            HttpError::bad_request(format!("header line [{line}] has no colon"))
        })?;
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || !name.bytes().all(is_token_byte) {
            return Err(HttpError::bad_request(format!(
                "header name [{name}] is not a token"
            )));
        }
        headers.push((name, value.trim().to_string()));
    }

    Ok(Head {
        method: method.to_string(),
        target: target.to_string(),
        headers,
        http_10,
    })
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn framing_of(head: &Head, max_body: usize) -> Result<Framing, HttpError> {
    let lengths: Vec<&str> = head.all("content-length").collect();
    let transfer: Vec<&str> = head.all("transfer-encoding").collect();
    if !lengths.is_empty() && !transfer.is_empty() {
        return Err(HttpError::bad_request(
            "Content-Length and Transfer-Encoding are both present; framing is ambiguous",
        ));
    }
    if !transfer.is_empty() {
        let joined = transfer.join(",");
        let codings: Vec<&str> = joined
            .split(',')
            .map(str::trim)
            .filter(|coding| !coding.is_empty())
            .collect();
        if codings.len() != 1 || !codings[0].eq_ignore_ascii_case("chunked") {
            return Err(HttpError::bad_request(format!(
                "Transfer-Encoding [{joined}] is not supported; only chunked is"
            )));
        }
        return Ok(Framing::Chunked);
    }
    if lengths.is_empty() {
        return Ok(Framing::Empty);
    }
    let mut parsed: Option<usize> = None;
    for raw in lengths {
        let length: usize = raw.trim().parse().map_err(|_| {
            HttpError::bad_request(format!("Content-Length [{raw}] is not a byte count"))
        })?;
        match parsed {
            Some(existing) if existing != length => {
                return Err(HttpError::bad_request(
                    "conflicting Content-Length values are refused",
                ))
            }
            _ => parsed = Some(length),
        }
    }
    let length = parsed.unwrap_or(0);
    if length > max_body {
        return Err(HttpError::content_too_long(length, max_body));
    }
    if length == 0 {
        Ok(Framing::Empty)
    } else {
        Ok(Framing::ContentLength(length))
    }
}

/// Decode one chunked body. `Ok(None)` means "need more bytes"; trailers are
/// consumed and chunk extensions ignored.
fn decode_chunked(input: &[u8], max_body: usize) -> Result<Option<(Vec<u8>, usize)>, HttpError> {
    let mut body = Vec::new();
    let mut cursor = 0usize;
    loop {
        let Some(line_end) = find_crlf(&input[cursor..]) else {
            return Ok(None);
        };
        let line = &input[cursor..cursor + line_end];
        let size_text = line
            .split(|byte| *byte == b';')
            .next()
            .unwrap_or_default();
        let size_text = std::str::from_utf8(size_text)
            .map_err(|_| HttpError::bad_request("a chunk size is not ASCII"))?
            .trim();
        if size_text.is_empty() {
            return Err(HttpError::bad_request("a chunk size is empty"));
        }
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            HttpError::bad_request(format!("chunk size [{size_text}] is not hexadecimal"))
        })?;
        cursor += line_end + 2;
        if size == 0 {
            // Trailer section, terminated by a blank line.
            loop {
                let Some(trailer_end) = find_crlf(&input[cursor..]) else {
                    return Ok(None);
                };
                let trailer = &input[cursor..cursor + trailer_end];
                cursor += trailer_end + 2;
                if trailer.is_empty() {
                    return Ok(Some((body, cursor)));
                }
                if !trailer.contains(&b':') {
                    return Err(HttpError::bad_request(
                        "a chunked trailer is not a header line",
                    ));
                }
            }
        }
        // `size` comes straight from the wire, so the running total must be
        // saturating: a chunk size of `usize::MAX` is a `413`, never an
        // arithmetic panic in a debug build.
        let requested = body.len().saturating_add(size);
        if requested > max_body {
            return Err(HttpError::content_too_long(requested, max_body));
        }
        if input.len() < cursor + size + 2 {
            return Ok(None);
        }
        body.extend_from_slice(&input[cursor..cursor + size]);
        if &input[cursor + size..cursor + size + 2] != b"\r\n" {
            return Err(HttpError::bad_request(
                "a chunk is not terminated by CRLF",
            ));
        }
        cursor += size + 2;
    }
}

fn find_crlf(input: &[u8]) -> Option<usize> {
    input.windows(2).position(|window| window == b"\r\n")
}

/// Split a request target into a path and a raw query string. Absolute-form
/// targets (`http://host/path?q`) are accepted.
pub fn split_target(target: &str) -> Result<(String, Option<String>), HttpError> {
    let target = target.trim();
    if target.is_empty() {
        return Err(HttpError::bad_request("the request target is empty"));
    }
    let rest = if let Some(rest) = strip_absolute(target) {
        rest
    } else {
        target
    };
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query.to_string())),
        None => (rest, None),
    };
    if !path.starts_with('/') {
        return Err(HttpError::bad_request(format!(
            "the request target [{target}] does not start with /"
        )));
    }
    Ok((path.to_string(), query))
}

fn strip_absolute(target: &str) -> Option<&str> {
    for scheme in ["http://", "https://"] {
        if let Some(rest) = target.strip_prefix(scheme) {
            return Some(match rest.find('/') {
                Some(index) => &rest[index..],
                None => "/",
            });
        }
    }
    None
}

/// Percent-decode one path segment or query value. Invalid escapes are a `400`
/// rather than a silently mangled name.
pub fn percent_decode(text: &str) -> Result<String, HttpError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = *bytes
                    .get(index + 1)
                    .ok_or_else(|| HttpError::bad_request("a percent escape is truncated"))?;
                let low = *bytes
                    .get(index + 2)
                    .ok_or_else(|| HttpError::bad_request("a percent escape is truncated"))?;
                let value = hex_value(high)
                    .and_then(|high| hex_value(low).map(|low| high * 16 + low))
                    .ok_or_else(|| {
                        HttpError::bad_request("a percent escape is not hexadecimal")
                    })?;
                out.push(value);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| HttpError::bad_request("a percent-decoded value is not UTF-8"))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Split a raw query string into decoded `(name, value)` pairs, preserving
/// repeats. `+` is a space in a query value; a bare key has an empty value.
pub fn parse_query(raw: &str) -> Result<Vec<(String, String)>, HttpError> {
    let mut pairs = Vec::new();
    for part in raw.split('&') {
        if part.is_empty() {
            continue;
        }
        let (name, value) = match part.split_once('=') {
            Some((name, value)) => (name, value),
            None => (part, ""),
        };
        let name = percent_decode(&name.replace('+', " "))?;
        let value = percent_decode(&value.replace('+', " "))?;
        pairs.push((name, value));
    }
    Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_one(raw: &[u8]) -> ParsedRequest {
        let mut parser = RequestParser::default();
        parser.feed(raw).expect("feed");
        match parser.poll() {
            ParseState::Complete(request, consumed) => {
                assert_eq!(consumed, raw.len(), "the whole request is consumed");
                request
            }
            other => panic!("expected a complete request, got {other:?}"),
        }
    }

    #[test]
    fn request_line_and_headers_are_parsed() {
        let request = parse_one(
            b"PUT /docs/_doc/1?refresh=true&routing=a HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}",
        );
        assert_eq!(request.method, "PUT");
        assert_eq!(request.path, "/docs/_doc/1");
        assert_eq!(request.query.as_deref(), Some("refresh=true&routing=a"));
        assert_eq!(request.body, b"{}");
        assert_eq!(request.head().get("host"), Some("x"));
    }

    #[test]
    fn folded_headers_are_refused() {
        let mut parser = RequestParser::default();
        parser
            .feed(b"GET / HTTP/1.1\r\nHost: x\r\n folded\r\n\r\n")
            .expect("feed");
        match parser.poll() {
            ParseState::BadRequest(error) => {
                assert_eq!(error.status, 400);
                assert!(error.reason.contains("folded"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_header_section_over_the_limit_is_431() {
        let mut parser = RequestParser::new(HttpLimits {
            max_header_bytes: 64,
            ..HttpLimits::default()
        });
        let error = parser
            .feed(b"GET / HTTP/1.1\r\nHost: 0123456789012345678901234567890123456789\r\n")
            .expect_err("header too large");
        assert_eq!(error.status, 431);
    }

    #[test]
    fn conflicting_framing_is_400() {
        let mut parser = RequestParser::default();
        parser
            .feed(b"POST / HTTP/1.1\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\nabc")
            .expect("feed");
        match parser.poll() {
            ParseState::BadRequest(error) => assert_eq!(error.status, 400),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn chunked_bodies_ignore_extensions_and_consume_trailers() {
        let request = parse_one(
            b"POST /_bulk HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n\
              6;ext=1\r\n{\"a\":1\r\n1\r\n}\r\n0\r\nX-Trailer: y\r\n\r\n",
        );
        assert_eq!(request.body, b"{\"a\":1}");
    }

    #[test]
    fn malformed_chunks_are_400() {
        let mut parser = RequestParser::default();
        parser
            .feed(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n")
            .expect("feed");
        match parser.poll() {
            ParseState::BadRequest(error) => assert_eq!(error.status, 400),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn absolute_targets_are_accepted() {
        let request = parse_one(b"GET http://localhost:9200/_cat/indices?v HTTP/1.1\r\n\r\n");
        assert_eq!(request.path, "/_cat/indices");
        assert_eq!(request.query.as_deref(), Some("v"));
    }

    #[test]
    fn query_values_decode_plus_and_preserve_repeats() {
        let pairs = parse_query("h=a%2Cb&h=c+d&flag").expect("query");
        assert_eq!(
            pairs,
            vec![
                ("h".to_string(), "a,b".to_string()),
                ("h".to_string(), "c d".to_string()),
                ("flag".to_string(), String::new()),
            ]
        );
    }

    /// Deterministic pseudo-fuzz: split boundaries never change the outcome and
    /// no byte sequence panics.
    #[test]
    fn pseudo_fuzz_split_boundaries_are_stable() {
        let sample = b"POST /docs/_bulk?refresh=true HTTP/1.1\r\nHost: x\r\nContent-Length: 12\r\n\r\n{\"index\":{}}";
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..200 {
            let mut parser = RequestParser::default();
            let mut cursor = 0usize;
            let mut complete = None;
            while cursor < sample.len() {
                let step = 1 + (next() as usize % 5);
                let end = (cursor + step).min(sample.len());
                parser.feed(&sample[cursor..end]).expect("bounded feed");
                cursor = end;
                if let ParseState::Complete(request, consumed) = parser.poll() {
                    complete = Some(request);
                    assert_eq!(consumed, sample.len());
                    break;
                }
            }
            let request = complete.expect("splits still yield a complete request");
            assert_eq!(request.path, "/docs/_bulk");
            assert_eq!(request.body, b"{\"index\":{}}");
        }

        // Random bytes never panic and always yield one of the three states.
        for _ in 0..500 {
            let len = (next() as usize) % 200;
            let mut bytes = Vec::with_capacity(len);
            for _ in 0..len {
                bytes.push((next() & 0xff) as u8);
            }
            let mut parser = RequestParser::default();
            let _ = parser.feed(&bytes);
            match parser.poll() {
                ParseState::NeedMore | ParseState::BadRequest(_) | ParseState::Complete(_, _) => {}
            }
        }
    }
}
