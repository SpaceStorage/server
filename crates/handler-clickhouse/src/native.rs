//! ClickHouse native protocol serve (Hello / Query smoke).

use std::sync::{Arc, RwLock};

use bytes::BytesMut;
use spacestorage_compat::{DialectProfile, LimitServices};
use spacestorage_protocol_core::{ProtocolFamily, default_timeout, peek_signature};
use spacestorage_types::ContainerCatalog;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use spacestorage_tenancy::NamespaceControl;

use crate::dispatch::{ClickHouseReply, SessionState};
use crate::namespace_admin::try_namespace_admin_sql;
use crate::sql::execute_sql_async;

pub struct ClickHouseNativeHandler {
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

impl ClickHouseNativeHandler {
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
            ProtocolFamily::ClickHouseNative,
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

        let mut buf = BytesMut::from(peeked.as_slice());
        let mut session = SessionState {
            catalog: Arc::clone(&self.catalog),
            namespace: self.namespace.clone(),
            profile: self.profile,
            protocol: spacestorage_compat::ProtocolId::ClickHouse,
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

        // Finish Hello if incomplete, then reply.
        let mut hello_database = None;
        loop {
            match consume_client_hello(&mut buf) {
                HelloParse::Incomplete => {
                    let mut tmp = [0u8; 256];
                    match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                HelloParse::Complete { database } => {
                    hello_database = database;
                    break;
                }
            }
        }
        // Native Hello completes handshake; count as authenticated demo principal.
        if let Some(db) = hello_database {
            if let Err(err) = session.try_registry_accept_presented_database(&db) {
                let msg = format!("auth_failed: {err}");
                let _ = stream.write_all(msg.as_bytes()).await;
                return;
            }
        }
        if session.principal_hold.is_none() {
            match session.limit_services.try_hold_principal("demo") {
                Ok(hold) => session.principal_hold = Some(hold),
                Err(e) => {
                    let msg = format!("limit_exceeded: {e}");
                    let _ = stream.write_all(msg.as_bytes()).await;
                    return;
                }
            }
        }
        session.principal = Some("demo".into());
        if stream.write_all(&encode_server_hello()).await.is_err() {
            return;
        }

        let mut tmp = [0u8; 4096];
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                n = stream.read(&mut tmp) => {
                    match n {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            while let Some(sql) = try_take_query(&mut buf) {
                                let reply = if let Some(r) =
                                    try_namespace_admin_sql(&mut session, &sql).await
                                {
                                    r
                                } else {
                                    execute_sql_async(&mut session, &sql).await
                                };
                                if stream.write_all(&encode_query_result(&reply)).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

pub(crate) fn write_var_uint(out: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 {
        out.push((x as u8) | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}

pub(crate) fn write_string(out: &mut Vec<u8>, s: &str) {
    write_var_uint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn read_var_uint(buf: &mut BytesMut) -> Option<u64> {
    let mut x = 0u64;
    let mut s = 0u32;
    let mut i = 0;
    while i < buf.len() && i < 10 {
        let b = buf[i];
        if b < 0x80 {
            x |= (b as u64) << s;
            let _ = buf.split_to(i + 1);
            return Some(x);
        }
        x |= ((b & 0x7f) as u64) << s;
        s += 7;
        i += 1;
    }
    None
}

fn read_string(buf: &mut BytesMut) -> Option<String> {
    let snapshot = buf.clone();
    let len = match read_var_uint(buf) {
        Some(l) => l as usize,
        None => {
            *buf = snapshot;
            return None;
        }
    };
    if buf.len() < len {
        *buf = snapshot;
        return None;
    }
    let bytes = buf.split_to(len);
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

enum HelloParse {
    Incomplete,
    Complete { database: Option<String> },
}

/// Client Hello starts with packet type 0 and a length-prefixed name.
fn consume_client_hello(buf: &mut BytesMut) -> HelloParse {
    let snapshot = buf.clone();
    let Some(packet) = read_var_uint(buf) else {
        *buf = snapshot;
        return HelloParse::Incomplete;
    };
    if packet != 0 {
        *buf = snapshot;
        return HelloParse::Incomplete;
    }
    let Some(_name) = read_string(buf) else {
        *buf = snapshot;
        return HelloParse::Incomplete;
    };
    // Best-effort: consume up to 4 following version varints if fully present.
    for _ in 0..4 {
        let snap = buf.clone();
        if read_var_uint(buf).is_none() {
            *buf = snap;
            break;
        }
    }
    let snap = buf.clone();
    match read_string(buf) {
        Some(db) if !db.is_empty() => HelloParse::Complete { database: Some(db) },
        Some(_) => HelloParse::Complete { database: None },
        None => {
            *buf = snap;
            HelloParse::Complete { database: None }
        }
    }
}

fn encode_server_hello() -> Vec<u8> {
    let mut out = Vec::new();
    write_var_uint(&mut out, 0);
    write_string(&mut out, "SpaceStorage");
    write_var_uint(&mut out, 24);
    write_var_uint(&mut out, 8);
    write_var_uint(&mut out, 1);
    write_var_uint(&mut out, 54460);
    write_string(&mut out, "UTC");
    out
}

/// Simplified Query: packet type 1 + length-prefixed SQL string.
fn try_take_query(buf: &mut BytesMut) -> Option<String> {
    let snapshot = buf.clone();
    let packet = read_var_uint(buf)?;
    if packet != 1 {
        *buf = snapshot;
        // Drop one byte to avoid infinite stall on garbage.
        if !buf.is_empty() {
            let _ = buf.split_to(1);
        }
        return None;
    }
    match read_string(buf) {
        Some(sql) => Some(sql),
        None => {
            *buf = snapshot;
            None
        }
    }
}

fn encode_query_result(reply: &ClickHouseReply) -> Vec<u8> {
    match reply {
        ClickHouseReply::Ok => {
            let mut out = Vec::new();
            write_var_uint(&mut out, 5); // EndOfStream
            out
        }
        ClickHouseReply::Rows(rows) => {
            let mut tsv = String::new();
            for (k, v) in rows {
                tsv.push_str(k);
                tsv.push('\t');
                tsv.push_str(v);
                tsv.push('\n');
            }
            let mut out = Vec::new();
            write_var_uint(&mut out, 2); // Data
            write_string(&mut out, &tsv);
            write_var_uint(&mut out, 5);
            out
        }
        ClickHouseReply::Payload(payload) => {
            let mut out = Vec::new();
            write_var_uint(&mut out, 2); // Data
            write_string(&mut out, &format!("payload\t{payload}\n"));
            write_var_uint(&mut out, 5);
            out
        }
        ClickHouseReply::Error { code, message } => {
            let mut out = Vec::new();
            write_var_uint(&mut out, 2);
            write_string(&mut out, &format!("Code: {code}. {message}\n"));
            write_var_uint(&mut out, 5);
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hello_succeeds_when_default_not_in_registry() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        let handler = ClickHouseNativeHandler::with_demo(Arc::clone(&cat)).with_tenancy(tenancy);
        let (mut client, server) = tokio::io::duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });

        let mut hello = Vec::new();
        write_var_uint(&mut hello, 0);
        write_string(&mut hello, "click");
        client.write_all(&hello).await.unwrap();

        let mut resp = vec![0u8; 256];
        let n = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.read(&mut resp),
        )
        .await
        .expect("hello timeout")
        .unwrap();
        assert!(n > 0);
        assert_eq!(resp[0], 0);

        for sql in ["USE acme", "CREATE TABLE t (id String)"] {
            let mut q = Vec::new();
            write_var_uint(&mut q, 1);
            write_string(&mut q, sql);
            client.write_all(&q).await.unwrap();
            let n = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                client.read(&mut resp),
            )
            .await
            .expect("query timeout")
            .unwrap();
            assert!(n > 0, "empty reply for {sql}");
        }
        cancel.cancel();
    }

    #[tokio::test]
    async fn hello_query_crud_smoke() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = ClickHouseNativeHandler::with_demo(cat);
        let (mut client, server) = tokio::io::duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });

        let mut hello = Vec::new();
        write_var_uint(&mut hello, 0);
        write_string(&mut hello, "click");
        client.write_all(&hello).await.unwrap();

        // Read server Hello
        let mut resp = vec![0u8; 256];
        let n = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.read(&mut resp),
        )
        .await
        .expect("hello timeout")
        .unwrap();
        assert!(n > 0);
        assert_eq!(resp[0], 0); // server Hello type

        for sql in [
            "CREATE TABLE t (id String)",
            "INSERT INTO t VALUES ('1','x')",
            "SELECT * FROM t WHERE id = '1'",
        ] {
            let mut q = Vec::new();
            write_var_uint(&mut q, 1);
            write_string(&mut q, sql);
            client.write_all(&q).await.unwrap();
            let n = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                client.read(&mut resp),
            )
            .await
            .expect("query timeout")
            .unwrap();
            assert!(n > 0, "empty reply for {sql}");
        }
        cancel.cancel();
    }

    #[tokio::test]
    async fn mismatch_http_refused() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = ClickHouseNativeHandler::with_demo(cat);
        let (mut client, server) = tokio::io::duplex(1024);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });
        client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let mut out = vec![0u8; 128];
        let n = tokio::time::timeout(std::time::Duration::from_millis(300), client.read(&mut out))
            .await
            .unwrap()
            .unwrap();
        let s = String::from_utf8_lossy(&out[..n]);
        assert!(
            s.contains("101") || s.contains("UNEXPECTED") || s.contains("mismatch"),
            "{s}"
        );
        cancel.cancel();
    }
}
