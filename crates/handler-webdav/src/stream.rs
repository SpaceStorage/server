//! Async streaming `PUT`/`GET` pump into the shared staged/chunked object path
//! (022 T025): no full-object RAM on the large path, and any durability wait
//! runs on the blocking pool, never a Tokio worker (FR-063; constitution II;
//! research R8/R18).
//!
//! The S3 staged path stores a body larger than [`CHUNK_WINDOW`] as fixed-window
//! chunk objects plus a manifest under the user key. A body that fits one window
//! is written through the direct object write instead, so its bytes/ETag/size are
//! byte-for-byte the S3 `PutObject` result (R2).

use std::sync::atomic::{AtomicU64, Ordering};

use spacestorage_handler_s3::object_layer::{self, SessionState as S3Session, S3Reply};

/// Re-exported pump window so WebDAV streams with the same chunk size the S3
/// object layer stages with.
pub use spacestorage_handler_s3::object_layer::CHUNK_WINDOW;

/// Where a finished [`PutStream`] left the body.
#[derive(Debug)]
pub enum StagedPut {
    /// The whole body fit inside one pump window: write it directly through the
    /// shared object layer (identical to an S3 `PutObject` — same ETag/size).
    Buffered(Vec<u8>),
    /// The body spanned more than one window: the windows were staged; commit
    /// the manifest through the shared staged path.
    Staged {
        staging: String,
        total: u64,
        chunks: u32,
    },
}

/// Streaming `PUT` sink. Retains **at most one** pump window in RAM; a body
/// larger than the window is staged incrementally and never materialised
/// (FR-063).
pub struct PutStream {
    staging: String,
    window: Vec<u8>,
    index: u32,
    total: u64,
}

impl PutStream {
    pub fn new() -> Self {
        Self {
            staging: staging_id(),
            window: Vec::with_capacity(CHUNK_WINDOW),
            index: 0,
            total: 0,
        }
    }

    /// Append `chunk`. Once the pump window fills, the full window is staged and
    /// released before more bytes arrive.
    pub fn write(
        &mut self,
        session: &mut S3Session,
        bucket: &str,
        mut chunk: &[u8],
    ) -> Result<(), S3Reply> {
        while !chunk.is_empty() {
            if self.window.len() == CHUNK_WINDOW {
                let full = std::mem::replace(&mut self.window, Vec::with_capacity(CHUNK_WINDOW));
                object_layer::stage_object_chunk(session, bucket, &self.staging, self.index, full)?;
                self.index += 1;
            }
            let space = CHUNK_WINDOW - self.window.len();
            let take = space.min(chunk.len());
            self.window.extend_from_slice(&chunk[..take]);
            self.total += take as u64;
            chunk = &chunk[take..];
        }
        Ok(())
    }

    /// Async staging for the HTTP request path (`030` T122).
    pub async fn write_async(
        &mut self,
        session: &mut S3Session,
        bucket: &str,
        mut chunk: &[u8],
    ) -> Result<(), S3Reply> {
        while !chunk.is_empty() {
            if self.window.len() == CHUNK_WINDOW {
                let full = std::mem::replace(&mut self.window, Vec::with_capacity(CHUNK_WINDOW));
                object_layer::stage_object_chunk_async(
                    session,
                    bucket,
                    &self.staging,
                    self.index,
                    full,
                )
                .await?;
                self.index += 1;
            }
            let space = CHUNK_WINDOW - self.window.len();
            let take = space.min(chunk.len());
            self.window.extend_from_slice(&chunk[..take]);
            self.total += take as u64;
            chunk = &chunk[take..];
        }
        Ok(())
    }

    /// Finish the body. Buffered when it never overflowed a window, otherwise
    /// the last partial window is staged and the staged handle is returned.
    pub fn finish(self, session: &mut S3Session, bucket: &str) -> Result<StagedPut, S3Reply> {
        if self.index == 0 {
            return Ok(StagedPut::Buffered(self.window));
        }
        let mut index = self.index;
        if !self.window.is_empty() {
            object_layer::stage_object_chunk(session, bucket, &self.staging, index, self.window)?;
            index += 1;
        }
        Ok(StagedPut::Staged {
            staging: self.staging,
            total: self.total,
            chunks: index,
        })
    }

    pub async fn finish_async(
        self,
        session: &mut S3Session,
        bucket: &str,
    ) -> Result<StagedPut, S3Reply> {
        if self.index == 0 {
            return Ok(StagedPut::Buffered(self.window));
        }
        let mut index = self.index;
        if !self.window.is_empty() {
            object_layer::stage_object_chunk_async(
                session,
                bucket,
                &self.staging,
                index,
                self.window,
            )
            .await?;
            index += 1;
        }
        Ok(StagedPut::Staged {
            staging: self.staging,
            total: self.total,
            chunks: index,
        })
    }

    pub fn total(&self) -> u64 {
        self.total
    }
}

impl Default for PutStream {
    fn default() -> Self {
        Self::new()
    }
}

/// Read one staged window for a streaming `GET` (FR-063; no full-object RAM).
pub fn read_window(
    session: &mut S3Session,
    bucket: &str,
    staging: &str,
    index: u32,
) -> Result<Vec<u8>, S3Reply> {
    object_layer::read_staged_chunk(session, bucket, staging, index)
}

/// Per-request staging id (concurrent `PUT`s never mix their chunks).
fn staging_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("dav{n:x}{t:x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_handler_s3::object_layer::ObjectMeta;
    use spacestorage_types::ContainerCatalog;
    use std::sync::{Arc, RwLock};

    fn session() -> S3Session {
        S3Session::demo(Arc::new(RwLock::new(ContainerCatalog::new())))
    }

    #[test]
    fn small_body_is_buffered_not_staged() {
        let mut s = session();
        let mut ps = PutStream::new();
        ps.write(&mut s, "b", b"hello").unwrap();
        match ps.finish(&mut s, "b").unwrap() {
            StagedPut::Buffered(buf) => assert_eq!(buf, b"hello"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn large_body_is_staged_and_commits_to_the_same_bytes() {
        let mut s = session();
        let big = vec![7u8; CHUNK_WINDOW * 2 + 5];
        let mut ps = PutStream::new();
        for chunk in big.chunks(4096) {
            ps.write(&mut s, "b", chunk).unwrap();
        }
        let (staging, total, chunks) = match ps.finish(&mut s, "b").unwrap() {
            StagedPut::Staged {
                staging,
                total,
                chunks,
            } => (staging, total, chunks),
            other => panic!("{other:?}"),
        };
        assert_eq!(total as usize, big.len());
        assert_eq!(chunks, 3);
        let reply = object_layer::commit_staged_object(
            &mut s,
            "b",
            "big",
            ObjectMeta::default(),
            &staging,
            total,
            CHUNK_WINDOW,
            chunks,
        );
        assert!(matches!(reply, S3Reply::OkHeaders(_)), "{reply:?}");
        // The manifest is readable and totals the written length.
        let (_, size, _) = object_layer::stored_object_stat(&mut s, "b", "big").unwrap();
        assert_eq!(size, big.len() as u64);
    }
}
