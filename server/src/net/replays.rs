//! Public replay publication is atomic at round end. No file-system path from
//! the request may select a private track, temporary or deterministic recording.
use super::{auth_response, http_asset::header};
use dmrun_protocol::replay_archive::{ReplayArchiveReader, FLAG_HAS_ADMIN_TRACK};
use serde_json::json;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};
use tiny_http::{Header, Method, Request, Response};

const REPLAY_CORS_METHODS: &str = "GET, HEAD, OPTIONS";
const REPLAY_CORS_ALLOW_HEADERS: &str = "Range, If-Range";
const REPLAY_CORS_EXPOSE_HEADERS: &str = "Content-Length, Content-Range, Accept-Ranges, ETag";

fn replay_cors_headers() -> [Header; 4] {
    [
        header("Access-Control-Allow-Origin", "*"),
        header("Access-Control-Allow-Methods", REPLAY_CORS_METHODS),
        header("Access-Control-Allow-Headers", REPLAY_CORS_ALLOW_HEADERS),
        header("Access-Control-Expose-Headers", REPLAY_CORS_EXPOSE_HEADERS),
    ]
}

fn replay_json_response(req: Request, status: u16, body: serde_json::Value) {
    let payload = body.to_string();
    let len = payload.len();
    let mut headers = vec![
        header("Content-Type", "application/json"),
        header("Cache-Control", "no-store"),
        header("X-Content-Type-Options", "nosniff"),
    ];
    headers.extend(replay_cors_headers());
    if req.method() == &Method::Head {
        let _ = req.respond(Response::new(
            status.into(),
            headers,
            std::io::empty(),
            Some(len),
            None,
        ));
    } else {
        let _ = req.respond(Response::new(
            status.into(),
            headers,
            std::io::Cursor::new(payload.into_bytes()),
            Some(len),
            None,
        ));
    }
}

fn open(dir: &Path, id: &str) -> Option<ReplayArchiveReader<File>> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let path = dir.join(format!("{id}.dmrec"));
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let (file, _) = super::open_regular(&path).ok()??;
    let r = ReplayArchiveReader::new(file).ok()?;
    if r.flags & FLAG_HAS_ADMIN_TRACK != 0 || r.header["ended_unix_ms"].as_u64()? == 0 {
        return None;
    }
    Some(r)
}
fn range(value: &str, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let (a, b) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
    if a.is_empty() {
        let n = b.parse::<u64>().ok()?;
        return (n > 0).then_some((size.saturating_sub(n), size - 1));
    }
    let start = a.parse::<u64>().ok()?;
    let end = if b.is_empty() {
        size - 1
    } else {
        b.parse::<u64>().ok()?.min(size - 1)
    };
    (start <= end).then_some((start, end))
}

fn serve_file_impl(req: Request, reader: ReplayArchiveReader<File>, cors: bool) {
    let size = reader.size;
    let mut file = reader.into_inner();
    let mut headers = vec![
        header("Accept-Ranges", "bytes"),
        header("Content-Type", "application/octet-stream"),
        header("X-Content-Type-Options", "nosniff"),
    ];
    if cors {
        headers.extend(replay_cors_headers());
    }
    let (status, start, len) = if let Some(h) = req.headers().iter().find(|h| h.field.equiv("Range")) {
        let Some((a, b)) = range(h.value.as_str(), size) else {
            let mut resp = Response::empty(416)
                .with_header(header("Content-Range", &format!("bytes */{size}")));
            if cors {
                for h in replay_cors_headers() {
                    resp.add_header(h);
                }
            }
            let _ = req.respond(resp);
            return;
        };
        headers.push(header("Content-Range", &format!("bytes {a}-{b}/{size}")));
        (206, a, b + 1 - a)
    } else {
        (200, 0, size)
    };
    if req.method() == &Method::Head {
        let _ = req.respond(Response::new(
            status.into(),
            headers,
            std::io::empty(),
            len.try_into().ok(),
            None,
        ));
        return;
    }
    if file.seek(SeekFrom::Start(start)).is_err() {
        if cors {
            return replay_json_response(req, 500, json!({}));
        }
        return auth_response(req, 500, json!({}));
    }
    let _ = req.respond(Response::new(
        status.into(),
        headers,
        file.take(len),
        len.try_into().ok(),
        None,
    ));
}

pub(super) fn serve_file_with_reader(req: Request, reader: ReplayArchiveReader<File>) {
    serve_file_impl(req, reader, false);
}

pub(super) fn open_admin_archive(id: &str) -> Option<ReplayArchiveReader<File>> {
    if !crate::replay_visual::valid_archive_id(id) {
        return None;
    }
    let cfg = crate::replay_visual::current_config()?;
    let path = if id.ends_with(".recovered") {
        cfg.dir.join(".recovered").join(format!("{id}.dmrec"))
    } else {
        cfg.dir.join(format!("{id}.dmrec"))
    };
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let (file, _) = super::open_regular(&path).ok()??;
    ReplayArchiveReader::new(file).ok()
}

pub(super) fn serve(req: Request) {
    if req.method() == &Method::Options {
        let mut resp = Response::empty(204).with_header(header("Access-Control-Max-Age", "86400"));
        for h in replay_cors_headers() {
            resp.add_header(h);
        }
        let _ = req.respond(resp);
        return;
    }
    let Some(cfg) = crate::replay_visual::current_config().filter(|c| c.publish_after_round_end) else {
        return replay_json_response(req, 404, json!({}));
    };
    if !matches!(req.method(), Method::Get | Method::Head) {
        return replay_json_response(req, 405, json!({}));
    }
    let path = req.url().split('?').next().unwrap_or("");
    if path == "/api/replays" {
        let mut list = vec![];
        for e in std::fs::read_dir(&cfg.dir).into_iter().flatten().flatten() {
            // Never descend into .pending or .recovered, even for public-track data.
            if !e.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            let name = e.file_name();
            let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".dmrec")) else {
                continue;
            };
            if let Some(r) = open(&cfg.dir, id) {
                list.push(crate::replay_visual::archive_summary_json(id, &r));
            }
        }
        list.sort_by_key(|v| std::cmp::Reverse(v["header"]["started_unix_ms"].as_u64()));
        return replay_json_response(req, 200, json!(list));
    }
    let Some((id, action)) = path.strip_prefix("/api/replays/").and_then(|s| s.split_once('/')) else {
        return replay_json_response(req, 404, json!({}));
    };
    let Some(reader) = open(&cfg.dir, id) else {
        return replay_json_response(req, 404, json!({}));
    };
    if action == "index" {
        return replay_json_response(
            req,
            200,
            json!({"header":reader.header,"index":reader.index,"flags":reader.flags}),
        );
    }
    if action != "file" {
        return replay_json_response(req, 404, json!({}));
    }
    serve_file_impl(req, reader, true);
}
#[test]
fn suffix_and_unsatisfiable_ranges() {
    assert_eq!(range("bytes=-12", 20), Some((8, 19)));
    assert_eq!(range("bytes=8-", 20), Some((8, 19)));
    assert_eq!(range("bytes=20-21", 20), None);
    assert_eq!(range("bytes=1-3,5-7", 20), None);
}

#[cfg(test)]
mod cors_tests {
    use super::*;
    use dmrun_protocol::replay_archive::ReplayArchiveWriter;
    use std::io::Write;
    use std::net::TcpStream;

    fn send_raw(addr: std::net::SocketAddr, raw: &str) -> (String, Vec<u8>) {
        let mut sock = TcpStream::connect(addr).unwrap();
        sock.write_all(raw.as_bytes()).unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).unwrap();
        let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        (String::from_utf8(buf[..split].to_vec()).unwrap(), buf[split..].to_vec())
    }

    #[test]
    fn options_preflight_and_disabled_get_send_cors_headers() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let worker = std::thread::spawn(move || {
            for req in server.incoming_requests().take(2) {
                serve(req);
            }
        });
        let (opt_headers, opt_body) = send_raw(
            addr,
            "OPTIONS /api/replays HTTP/1.1\r\nHost: localhost\r\nOrigin: https://dmrun.spacestation14cn.com\r\nAccess-Control-Request-Method: GET\r\nAccess-Control-Request-Headers: Range\r\nConnection: close\r\n\r\n",
        );
        assert!(opt_headers.contains("204 No Content"), "{opt_headers}");
        assert!(opt_headers.contains("Access-Control-Allow-Origin: *"), "{opt_headers}");
        assert!(opt_headers.contains("Access-Control-Allow-Methods: GET, HEAD, OPTIONS"), "{opt_headers}");
        assert!(opt_headers.contains("Access-Control-Allow-Headers: Range, If-Range"), "{opt_headers}");
        assert!(opt_headers.contains("Access-Control-Expose-Headers: Content-Length, Content-Range, Accept-Ranges, ETag"), "{opt_headers}");
        assert!(opt_body.is_empty());

        let (get_headers, _) = send_raw(
            addr,
            "GET /api/replays HTTP/1.1\r\nHost: localhost\r\nOrigin: https://dmrun.spacestation14cn.com\r\nConnection: close\r\n\r\n",
        );
        assert!(get_headers.contains("Access-Control-Allow-Origin: *"), "{get_headers}");
        worker.join().unwrap();
    }

    #[test]
    fn file_serving_exposes_cors_only_for_public_replays_and_supports_head_and_range() {
        let dir = std::env::temp_dir().join(format!("dmrun-replay-cors-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sample.dmrec");
        {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let mut w = ReplayArchiveWriter::new(
                file,
                0,
                json!({"round_id": 1, "started_unix_ms": 1000, "ended_unix_ms": 2000}),
            )
            .unwrap();
            w.write_segment_raw_json(true, true, 1, 1, 0.0, 0.0, &[], &[], b"{}")
                .unwrap();
            w.finish(2000).unwrap();
        }
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let path_worker = path.clone();
        let worker = std::thread::spawn(move || {
            let mut iter = server.incoming_requests();
            for (cors, _case) in [(true, "range"), (true, "head"), (true, "bad-range"), (false, "admin")] {
                let req = iter.next().unwrap();
                let reader = ReplayArchiveReader::new(File::open(&path_worker).unwrap()).unwrap();
                serve_file_impl(req, reader, cors);
            }
        });

        let (h_range, b_range) = send_raw(
            addr,
            "GET /api/replays/sample/file HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-7\r\nConnection: close\r\n\r\n",
        );
        assert!(h_range.contains("206 Partial Content"), "{h_range}");
        assert!(h_range.contains("Access-Control-Allow-Origin: *"), "{h_range}");
        assert!(h_range.contains("Access-Control-Expose-Headers: Content-Length, Content-Range, Accept-Ranges, ETag"), "{h_range}");
        assert!(h_range.contains("Content-Range: bytes 0-7/"), "{h_range}");
        assert_eq!(b_range.len(), 8);

        let (h_head, b_head) = send_raw(
            addr,
            "HEAD /api/replays/sample/file HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(h_head.contains("200 OK"), "{h_head}");
        assert!(h_head.contains("Access-Control-Allow-Origin: *"), "{h_head}");
        assert!(b_head.is_empty());

        let (h_416, _) = send_raw(
            addr,
            "GET /api/replays/sample/file HTTP/1.1\r\nHost: localhost\r\nRange: bytes=9999999-99999999\r\nConnection: close\r\n\r\n",
        );
        assert!(h_416.contains("416 "), "{h_416}");
        assert!(h_416.contains("Access-Control-Allow-Origin: *"), "{h_416}");

        let (h_admin, b_admin) = send_raw(
            addr,
            "GET /admin/replay/archives/sample/file HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-3\r\nConnection: close\r\n\r\n",
        );
        assert!(h_admin.contains("206 Partial Content"), "{h_admin}");
        assert!(!h_admin.contains("Access-Control-Allow-Origin"), "admin replays must not expose wildcard CORS: {h_admin}");
        assert_eq!(b_admin.len(), 4);

        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_summary_strips_z_levels_and_exposes_counts_and_round_meta() {
        let dir = std::env::temp_dir().join(format!("dmrun-replay-summary-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("round-meta.dmrec");
        {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let mut w = ReplayArchiveWriter::new(
                file,
                0,
                json!({
                    "round_id": "1798594542549-test",
                    "world_name": "/tg/ Station 13",
                    "map_name": "CentCom_splurt.dmm",
                    "started_unix_ms": 1798594588689u64,
                    "ended_unix_ms": 0,
                    "z_levels": [{"z": 1, "name": "CentCom", "areas": [{"name": "Big"}]}]
                }),
            )
            .unwrap();
            w.write_segment_raw_json(
                true,
                true,
                1,
                100,
                0.0,
                50.0,
                &[
                    json!({"kind": "round_start", "label": "Round start"}),
                    json!({"kind": "join", "label": "Join"}),
                    json!({"kind": "join", "label": "Join"}),
                    json!({"kind": "death", "label": "Bob"}),
                ],
                &[
                    json!({"id": 1, "name": "Alice"}),
                    json!({"id": 2, "name": "Bob"}),
                ],
                b"{}",
            )
            .unwrap();
            w.set_round_meta(json!({
                "world_name": "[CN][MRP] TianGuan13",
                "map_name": "Cardinal Station",
                "game_round_id": "2048",
                "station_name": "NSS TianGuan",
                "game_mode": "Dynamic",
                "player_count": 19,
                "peak_players": 14,
                "chat_count": 320
            }));
            w.finish(1798607485615u64).unwrap();
        }
        let reader = ReplayArchiveReader::new(File::open(&path).unwrap()).unwrap();
        let summary = crate::replay_visual::archive_summary_json("round-meta", &reader);
        assert!(summary["header"].get("z_levels").is_none(), "z_levels must be stripped from list header");
        assert_eq!(summary["z_levels_count"], 1);
        assert_eq!(summary["markers_count"], 4);
        assert_eq!(summary["mobs_count"], 2);
        assert_eq!(summary["join_count"], 2);
        assert_eq!(summary["death_count"], 1);
        assert_eq!(summary["header"]["world_name"], "[CN][MRP] TianGuan13");
        assert_eq!(summary["header"]["map_name"], "Cardinal Station");
        assert_eq!(summary["game_round_id"], "2048");
        assert_eq!(summary["station_name"], "NSS TianGuan");
        assert_eq!(summary["game_mode"], "Dynamic");
        assert_eq!(summary["player_count"], 19);
        assert_eq!(summary["peak_players"], 14);
        assert_eq!(summary["chat_count"], 320);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
