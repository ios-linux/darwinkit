//! `darwinkit-cache`: unified local/shared build cache sidecar speaking REAPI v2 HTTP CAS,
//! `sccache` WebDAV/HTTP, and Gradle Remote Build Cache protocols with LRU eviction.

pub mod http;
pub mod sha256;
pub mod store;

#[cfg(test)]
mod tests {
    use crate::http::{CacheServer, ServerConfig};
    use crate::sha256::sha256_hex;
    use crate::store::{CacheStore, Namespace, StoreError};
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::path::PathBuf;
    use std::time::UNIX_EPOCH;

    fn unique_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "darwinkit-cache-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn http_exchange(addr: SocketAddr, raw_request: &[u8]) -> (u16, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(raw_request).unwrap();
        stream.flush().unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        // Skip optional 100 Continue preamble.
        let slice = if resp.starts_with(b"HTTP/1.1 100 ") {
            let split = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            &resp[split..]
        } else {
            &resp[..]
        };
        let split = slice.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&slice[..split]).unwrap();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (status, slice[split + 4..].to_vec())
    }

    #[test]
    fn cas_put_get_sha256_verification_and_tamper_detection() {
        let dir = unique_dir("cas");
        let store = CacheStore::open(&dir, 1024 * 1024).unwrap();
        let payload = b"swift-explicit-module-cas-blob-v1";
        let digest = sha256_hex(payload);

        // Wrong digest is rejected.
        let wrong = "0".repeat(64);
        let err = store.put(Namespace::Cas, &wrong, payload).unwrap_err();
        assert!(matches!(err, StoreError::DigestMismatch { .. }));

        // Valid digest stores and reads back cleanly.
        store.put(Namespace::Cas, &digest, payload).unwrap();
        assert_eq!(store.get(Namespace::Cas, &digest).unwrap().unwrap(), payload);

        // On-disk tampering is detected and treated as a miss (file deleted).
        let (_, disk_path) = store.resolve_key_path(Namespace::Cas, &digest).unwrap();
        std::fs::write(&disk_path, b"corrupted-bytes").unwrap();
        assert_eq!(store.get(Namespace::Cas, &digest).unwrap(), None);
        assert!(!disk_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lru_eviction_evicts_cold_entries_and_preserves_recently_read_entries() {
        let dir = unique_dir("lru");
        // Max capacity = 25 bytes (each entry is 10 bytes -> max 2 entries fit).
        let store = CacheStore::open(&dir, 25).unwrap();
        let a = b"aaaaaaaaaa"; // 10 B
        let b = b"bbbbbbbbbb"; // 10 B
        let c = b"cccccccccc"; // 10 B

        store.put(Namespace::Gradle, "key_a", a).unwrap();
        store.put(Namespace::Gradle, "key_b", b).unwrap();
        // Touch key_a so key_b becomes the least-recently-used victim.
        assert_eq!(store.get(Namespace::Gradle, "key_a").unwrap().unwrap(), a);

        store.put(Namespace::Gradle, "key_c", c).unwrap();
        assert_eq!(store.get(Namespace::Gradle, "key_a").unwrap().unwrap(), a);
        assert_eq!(store.get(Namespace::Gradle, "key_c").unwrap().unwrap(), c);
        assert_eq!(store.get(Namespace::Gradle, "key_b").unwrap(), None);
        let st = store.stats();
        assert_eq!(st.evictions, 1);
        assert_eq!(st.bytes_used, 20);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_server_serves_reapi_cas_ac_sccache_and_gradle_with_auth() {
        let dir = unique_dir("http");
        let store = CacheStore::open(&dir, 1024 * 1024).unwrap();
        let server = CacheServer::bind(
            "127.0.0.1:0",
            store,
            ServerConfig {
                auth_token: Some("secret-token".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .serve_background();
        let addr = server.addr();

        // /healthz does not require auth; /cas requires auth.
        let (st_health, body_health) = http_exchange(addr, b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert_eq!(st_health, 200);
        assert!(std::str::from_utf8(&body_health).unwrap().contains("\"status\":\"ok\""));

        let (st_unauth, _) = http_exchange(addr, b"GET /ac/k1 HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert_eq!(st_unauth, 401);

        // 1. REAPI CAS PUT + GET + mismatch rejection.
        let blob = b"compiled-swift-module-bytes";
        let hash = sha256_hex(blob);
        let put_cas = format!(
            "PUT /cas/{hash} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nContent-Length: {}\r\n\r\n",
            blob.len()
        );
        let mut req = put_cas.into_bytes();
        req.extend_from_slice(blob);
        assert_eq!(http_exchange(addr, &req).0, 200);

        let get_cas = format!(
            "GET /cas/{hash} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n"
        );
        let (st_get, got) = http_exchange(addr, get_cas.as_bytes());
        assert_eq!(st_get, 200);
        assert_eq!(got, blob);

        let bad_hash = "f".repeat(64);
        let put_bad = format!(
            "PUT /cas/{bad_hash} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nContent-Length: 3\r\n\r\nabc"
        );
        assert_eq!(http_exchange(addr, put_bad.as_bytes()).0, 400);

        // 2. Action Cache /ac/{key} round-trip.
        let ac_json = b"{\"output\":\"ok\"}";
        let put_ac = format!(
            "PUT /ac/action-123 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nContent-Length: {}\r\n\r\n",
            ac_json.len()
        );
        let mut req_ac = put_ac.into_bytes();
        req_ac.extend_from_slice(ac_json);
        assert_eq!(http_exchange(addr, &req_ac).0, 200);
        let (st_ac, got_ac) = http_exchange(
            addr,
            b"GET /ac/action-123 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n",
        );
        assert_eq!(st_ac, 200);
        assert_eq!(got_ac, ac_json);

        // 3. sccache WebDAV MKCOL (including RFC 4918 trailing slash) + PUT + GET + DELETE.
        assert_eq!(
            http_exchange(
                addr,
                b"MKCOL /sccache/a/b HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n"
            )
            .0,
            201
        );
        assert_eq!(
            http_exchange(
                addr,
                b"MKCOL /sccache/a/b/ HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n"
            )
            .0,
            201
        );
        assert_eq!(
            http_exchange(
                addr,
                b"MKCOL /sccache/a//b/ HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n"
            )
            .0,
            400
        );
        assert_eq!(
            http_exchange(
                addr,
                b"PUT /sccache/a/b/obj.zst HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nContent-Length: 4\r\n\r\nZSTD"
            )
            .0,
            200
        );
        let (st_sc, got_sc) = http_exchange(
            addr,
            b"GET /sccache/a/b/obj.zst HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n",
        );
        assert_eq!(st_sc, 200);
        assert_eq!(got_sc, b"ZSTD");

        // 4. Gradle Remote Build Cache `/{hash}` with Expect: 100-continue and chunked encoding.
        let gradle_put = b"PUT /deadbeef01234567 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nExpect: 100-continue\r\nTransfer-Encoding: chunked\r\n\r\n6\r\ngradle\r\n0\r\n\r\n";
        assert_eq!(http_exchange(addr, gradle_put).0, 200);
        let (st_gr, got_gr) = http_exchange(
            addr,
            b"GET /deadbeef01234567 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n",
        );
        assert_eq!(st_gr, 200);
        assert_eq!(got_gr, b"gradle");

        // 5. Path traversal rejected on GET and MKCOL.
        assert_eq!(
            http_exchange(
                addr,
                b"GET /sccache/../../etc/passwd HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n"
            )
            .0,
            400
        );
        assert_eq!(
            http_exchange(
                addr,
                b"MKCOL /sccache/../../evil HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n"
            )
            .0,
            400
        );

        // 6. Chunked transfer with multiple trailers drains cleanly, while bad chunk CRLF returns 400.
        let chunked_trailers = b"PUT /trailerkey01 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nX-Trailer-A: 1\r\nX-Trailer-B: 2\r\n\r\n";
        assert_eq!(http_exchange(addr, chunked_trailers).0, 200);
        let (st_tr, got_tr) = http_exchange(
            addr,
            b"GET /trailerkey01 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n",
        );
        assert_eq!(st_tr, 200);
        assert_eq!(got_tr, b"hello");

        let bad_crlf = b"PUT /badcrlf01 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n";
        assert_eq!(http_exchange(addr, bad_crlf).0, 400);

        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_server_defends_against_oversized_headers_and_spoofed_content_length_oom() {
        let dir = unique_dir("dos");
        let store = CacheStore::open(&dir, 4 * 1024 * 1024).unwrap();
        let server = CacheServer::bind(
            "127.0.0.1:0",
            store,
            ServerConfig {
                auth_token: None,
                max_object_bytes: 2 * 1024 * 1024,
            },
        )
        .unwrap()
        .serve_background();
        let addr = server.addr();

        // 1. Unterminated oversized header line (> 64 KiB) returns 431 without unbounded allocation.
        let mut big_hdr = b"GET /healthz HTTP/1.1\r\nX-Huge: ".to_vec();
        big_hdr.resize(big_hdr.len() + 70 * 1024, b'A');
        big_hdr.extend_from_slice(b"\r\n\r\n");
        let mut sock0 = TcpStream::connect(addr).unwrap();
        let _ = sock0.write_all(&big_hdr);
        let _ = sock0.flush();
        let mut raw_resp0 = Vec::new();
        let _ = sock0.read_to_end(&mut raw_resp0);
        let resp0_str = std::str::from_utf8(&raw_resp0).unwrap();
        assert!(resp0_str.starts_with("HTTP/1.1 431 "), "{resp0_str}");

        // 2. Spoofed 16 GiB Content-Length with Expect: 100-continue MUST reject with 413
        //    WITHOUT emitting `100 Continue` and WITHOUT allocating memory.
        let mut sock = TcpStream::connect(addr).unwrap();
        sock.write_all(
            b"PUT /hugeobj HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: 17179869184\r\n\r\n",
        )
        .unwrap();
        sock.flush().unwrap();
        let mut raw_resp = Vec::new();
        sock.read_to_end(&mut raw_resp).unwrap();
        let resp_str = std::str::from_utf8(&raw_resp).unwrap();
        assert!(!resp_str.starts_with("HTTP/1.1 100 "), "must not send 100 Continue before validating Content-Length: {resp_str}");
        assert!(resp_str.starts_with("HTTP/1.1 413 "), "{resp_str}");

        // 3. Spoofed Content-Length (1 MiB, within limit) with immediate EOF (0 body bytes) MUST
        //    stream cleanly, return 400 Bad Request, and leave no `.tmp.*` files behind.
        let mut sock2 = TcpStream::connect(addr).unwrap();
        sock2
            .write_all(b"PUT /truncobj HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1048576\r\n\r\n")
            .unwrap();
        let _ = sock2.shutdown(std::net::Shutdown::Write);
        let mut raw_resp2 = Vec::new();
        sock2.read_to_end(&mut raw_resp2).unwrap();
        let resp2_str = std::str::from_utf8(&raw_resp2).unwrap();
        assert!(resp2_str.starts_with("HTTP/1.1 400 "), "{resp2_str}");
        // Verify TempFileGuard cleaned up any `.tmp.*` staging file on truncated stream error.
        let mut stack = vec![dir.clone()];
        while let Some(cur) = stack.pop() {
            for ent in std::fs::read_dir(&cur).unwrap().flatten() {
                let p = ent.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let name = ent.file_name().to_string_lossy().into_owned();
                    assert!(!name.starts_with(".tmp."), "leaked temp file: {}", p.display());
                }
            }
        }

        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_sha256_hasher_matches_nist_vectors_and_chunked_boundaries() {
        use crate::sha256::Sha256Hasher;

        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        for len in [0usize, 1, 55, 56, 57, 63, 64, 65, 128, 4099] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
            let mut h = Sha256Hasher::new();
            for chunk in data.chunks(7) {
                h.update(chunk);
            }
            assert_eq!(h.finalize_hex(), sha256_hex(&data), "mismatch at len={len}");
        }
    }
}
