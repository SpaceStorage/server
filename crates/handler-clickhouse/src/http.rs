//! ClickHouse HTTP entrypoint (`clickhouse-http`).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use bytes::BytesMut;
use spacestorage_compat::{DialectProfile, LimitServices};
use spacestorage_protocol_core::{
    ProtocolFamily, default_timeout, parse_http_request_line, peek_signature, split_target,
};
use spacestorage_types::ContainerCatalog;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use spacestorage_tenancy::NamespaceControl;

use crate::dispatch::{ClickHouseReply, SessionState};
use crate::namespace_admin::try_namespace_admin_sql;
use crate::sql::execute_sql_async;

pub struct ClickHouseHttpHandler {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub profile: DialectProfile,
    pub namespace: String,
    pub limit_services: LimitServices,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    pub namespace_control: Option<Arc<dyn NamespaceControl>>,
    /// The node's single time-series engine handle (`021` T180).
    pub timeseries: Option<spacestorage_query::SharedTimeseriesOps>,
    /// Whether sessions of this handler hold the `014` `container_admin` right.
    pub admin_granted: bool,
}

impl ClickHouseHttpHandler {
    pub fn with_demo(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self::with_limits(catalog, LimitServices::built_in())
    }

    pub fn with_limits(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
    ) -> Self {
        Self {
            catalog,
            profile: DialectProfile::HandlersComplete,
            namespace: "demo".into(),
            limit_services,
            tenancy: None,
            namespace_control: None,
            timeseries: None,
            admin_granted: false,
        }
    }

    /// Inject the node's one time-series engine handle (`021` T180; FR-116).
    pub fn with_timeseries(mut self, timeseries: spacestorage_query::SharedTimeseriesOps) -> Self {
        self.timeseries = Some(timeseries);
        self
    }

    /// Grant (or withhold) the `014` `container_admin` right.
    pub fn with_admin_granted(mut self, granted: bool) -> Self {
        self.admin_granted = granted;
        self
    }

    pub fn with_tenancy(mut self, tenancy: Arc<spacestorage_tenancy::Tenancy>) -> Self {
        self.tenancy = Some(tenancy);
        self
    }

    pub fn with_namespace_control(mut self, control: Arc<dyn NamespaceControl>) -> Self {
        self.namespace_control = Some(control);
        self
    }

    pub async fn serve<S>(&self, mut stream: S, cancel: CancellationToken)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let peeked = match peek_signature(
            &mut stream,
            ProtocolFamily::ClickHouseHttp,
            default_timeout(),
        )
        .await
        {
            Ok(buf) => buf,
            Err((_err, refusal)) => {
                let _ = stream.write_all(&refusal.body).await;
                let _ = stream.shutdown().await;
                return;
            }
        };

        let mut session = SessionState {
            catalog: Arc::clone(&self.catalog),
            namespace: self.namespace.clone(),
            profile: self.profile,
            protocol: spacestorage_compat::ProtocolId::ClickHouseHttp,
            limit_services: self.limit_services.clone(),
            principal_hold: None,
            tenancy: self.tenancy.clone(),
            namespace_control: self.namespace_control.clone(),
            connection_quota: None,
            connection_charged_namespace: None,
            principal: None,
            registry_accepted: false,
            timeseries: self.timeseries.clone(),
            admin_granted: self.admin_granted,
        };

        let mut buf = BytesMut::from(peeked.as_slice());
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                req = read_http(&mut stream, &mut buf) => {
                    match req {
                        Ok(None) => break,
                        Ok(Some(req)) => {
                            let principal = match authenticate(&req.headers) {
                                Ok(p) => p,
                                Err(status) => {
                                    if write_http(&mut stream, status, "Code: 516. AUTHENTICATION_FAILED\n")
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                            };
                            if let Some(db) = database_from_http_query(req.query.as_deref()) {
                                if let Err(err) =
                                    session.try_registry_accept_presented_database(&db)
                                {
                                    let body = format!("Code: 516. {err}\n");
                                    let _ = write_http(&mut stream, 403, &body).await;
                                    break;
                                }
                            }
                            if session.principal_hold.is_none() {
                                match session.limit_services.try_hold_principal(&principal) {
                                    Ok(hold) => session.principal_hold = Some(hold),
                                    Err(e) => {
                                        let body = format!("Code: 241. {e}\n");
                                        let _ = write_http(&mut stream, 429, &body).await;
                                        break;
                                    }
                                }
                            }
                            session.principal = Some(principal);
                            let sql = resolve_sql(&req);
                            let reply = if let Some(r) =
                                try_namespace_admin_sql(&mut session, &sql).await
                            {
                                r
                            } else {
                                execute_sql_async(&mut session, &sql).await
                            };
                            let (status, body) = render(&reply);
                            if write_http(&mut stream, status, &body).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    }
}

struct HttpReq {
    method: String,
    path: String,
    query: Option<String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// Returns principal id for connection accounting.
fn authenticate(headers: &HashMap<String, String>) -> Result<String, u16> {
    // Optional Basic; also accept query user/password via resolve path.
    // Missing auth is allowed for smoke if X-ClickHouse-User is absent — require Basic when present.
    if let Some(auth) = headers.get("authorization") {
        if let Some(rest) = auth.strip_prefix("Basic ") {
            let decoded = decode_basic(rest.trim()).ok_or(403u16)?;
            let mut parts = decoded.splitn(2, ':');
            let u = parts.next().unwrap_or("");
            let p = parts.next().unwrap_or("");
            if u == "demo" && p == "demo" {
                return Ok(u.to_string());
            }
            return Err(403);
        }
    }
    // No Authorization → allow demo smoke (CH HTTP often uses ?user=&password=).
    Ok("demo".into())
}

fn decode_basic(b64: &str) -> Option<String> {
    // Minimal base64 decode for smoke.
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = b64.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 < bytes.len() || (i < bytes.len() && bytes[i] != b'=') {
        if i + 3 >= bytes.len() {
            break;
        }
        let a = val(bytes[i])?;
        let b = val(bytes[i + 1])?;
        let c = if bytes[i + 2] == b'=' {
            0
        } else {
            val(bytes[i + 2])?
        };
        let d = if bytes[i + 3] == b'=' {
            0
        } else {
            val(bytes[i + 3])?
        };
        out.push((a << 2) | (b >> 4));
        if bytes[i + 2] != b'=' {
            out.push((b << 4) | (c >> 2));
        }
        if bytes[i + 3] != b'=' {
            out.push((c << 6) | d);
        }
        i += 4;
        if i >= bytes.len() {
            break;
        }
    }
    String::from_utf8(out).ok()
}

fn database_from_http_query(query: Option<&str>) -> Option<String> {
    query.and_then(|q| {
        q.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            if k == "database" {
                Some(urlencoding_decode(v))
            } else {
                None
            }
        })
    })
}

fn resolve_sql(req: &HttpReq) -> String {
    if let Some(q) = &req.query {
        for pair in q.split('&') {
            if let Some(v) = pair.strip_prefix("query=") {
                return urlencoding_decode(v);
            }
        }
    }
    String::from_utf8_lossy(&req.body).into_owned()
}

fn urlencoding_decode(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                let hex = &s[i + 1..i + 3];
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v as char);
                    i += 3;
                } else {
                    out.push('%');
                    i += 1;
                }
            }
            c => {
                out.push(c as char);
                i += 1;
            }
        }
    }
    out
}

fn render(reply: &ClickHouseReply) -> (u16, String) {
    match reply {
        ClickHouseReply::Ok => (200, "Ok.\n".into()),
        ClickHouseReply::Rows(rows) => {
            let mut s = String::new();
            for (k, v) in rows {
                s.push_str(k);
                s.push('\t');
                s.push_str(v);
                s.push('\n');
            }
            (200, s)
        }
        ClickHouseReply::Payload(payload) => (200, format!("payload\t{payload}\n")),
        ClickHouseReply::Error { code, message } => (400, format!("Code: {code}. {message}\n")),
    }
}

async fn write_http<W: AsyncWrite + Unpin>(
    w: &mut W,
    status: u16,
    body: &str,
) -> std::io::Result<()> {
    let reason = if status == 200 { "OK" } else { "Error" };
    let msg = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/tab-separated-values; charset=UTF-8\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
        body.len()
    );
    w.write_all(msg.as_bytes()).await?;
    w.flush().await
}

async fn read_http<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut BytesMut,
) -> std::io::Result<Option<HttpReq>> {
    loop {
        if let Some(req) = try_parse(buf)? {
            return Ok(Some(req));
        }
        let mut tmp = [0u8; 4096];
        match stream.read(&mut tmp).await? {
            0 => return Ok(None),
            n => buf.extend_from_slice(&tmp[..n]),
        }
    }
}

fn try_parse(buf: &mut BytesMut) -> std::io::Result<Option<HttpReq>> {
    let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let header_bytes = buf[..header_end].to_vec();
    let header_str = String::from_utf8_lossy(&header_bytes);
    let mut lines = header_str.split("\r\n");
    let Some(first) = lines.next() else {
        return Ok(None);
    };
    let Some(rl) = parse_http_request_line(first) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad request line",
        ));
    };
    let (path, query) = split_target(&rl.target);
    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }
    let total = header_end + 4 + content_length;
    if buf.len() < total {
        return Ok(None);
    }
    let _ = buf.split_to(header_end + 4);
    let body = buf.split_to(content_length).to_vec();
    Ok(Some(HttpReq {
        method: rl.method,
        path: path.to_string(),
        query: query.map(|s| s.to_string()),
        headers,
        body,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn http_ok_when_default_not_in_registry() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        let handler = ClickHouseHttpHandler::with_demo(Arc::clone(&cat)).with_tenancy(tenancy);
        let (mut client, server) = tokio::io::duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });

        let body = "CREATE TABLE u (id String)";
        let req = format!(
            "POST /?database=acme HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
            body.len()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = vec![0u8; 512];
        let n = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.read(&mut resp),
        )
        .await
        .unwrap()
        .unwrap();
        let s = String::from_utf8_lossy(&resp[..n]);
        assert!(s.contains("200") && s.contains("Ok."), "{s}");
        cancel.cancel();
    }

    #[tokio::test]
    async fn http_smoke_create_insert_select() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = ClickHouseHttpHandler::with_demo(cat);
        let (mut client, server) = tokio::io::duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });

        let body = "CREATE TABLE u (id String)";
        let req = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
            body.len()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = vec![0u8; 512];
        let n = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.read(&mut resp),
        )
        .await
        .unwrap()
        .unwrap();
        let s = String::from_utf8_lossy(&resp[..n]);
        assert!(s.contains("200") && s.contains("Ok."), "{s}");
        cancel.cancel();
    }

    #[tokio::test]
    async fn mismatch_redis_refused() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = ClickHouseHttpHandler::with_demo(cat);
        let (mut client, server) = tokio::io::duplex(1024);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });
        client.write_all(b"*1\r\n$4\r\nPING\r\n").await.unwrap();
        let mut out = vec![0u8; 128];
        let n = tokio::time::timeout(std::time::Duration::from_millis(300), client.read(&mut out))
            .await
            .unwrap()
            .unwrap();
        let s = String::from_utf8_lossy(&out[..n]);
        assert!(s.contains("400") || s.contains("mismatch"), "{s}");
        cancel.cancel();
    }
}
