//! Native BYOND 516 client transport (the DreamDaemon game port).
//!
//! This is dmrun's own client, not BYOND's WebClient: it speaks the same wire
//! format as stock DreamSeeker 516. The transport is deliberately independent
//! of the VM so the browser bridge can own one session per browser tab.
//!
//! Layout notes (the transport header is big-endian; message bodies are
//! little-endian):
//! - client to server frame: `[seq u16 BE][type u16 BE][len u16 BE][payload]`
//! - server to client frame: `[type u16 BE][len u16 BE][payload]` (no seq)
//! - extended payload: `[0x00a0][0x0006][type u16 BE][len u32 BE][payload]`
//!
//! After the client sends its type-1 version message, the server's type-1
//! reply is encrypted with the base session key derived from the client's
//! version message. Both directions then use `K_login`, the base key folded
//! with one word from the reply's nonce. Every non-empty body carries a
//! trailing checksum byte equal to the running sum of the plaintext.
//!
//! A type-26 (0x1a) body is the caller's credential (a guest block or an
//! account record). It is a bearer token: this module never logs it and the
//! bridge only reads it from a caller-supplied file.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context as _};

use crate::byond::{
    read_body, read_native_header, runsub_decrypt, runsub_decrypt_in_place, runsub_encrypt,
    runsub_encrypt_into,
};

/// Read buffer capacity for `NativeReader` (512 KiB). Large enough to absorb
/// multi-object eruption ticks in one kernel read without splitting `publish_map`.
pub const NATIVE_READ_BUF_CAPACITY: usize = 512 * 1024;

/// Client protocol version advertised in the type-1 version message.
pub const PROTOCOL_VERSION: u32 = 516;
/// Client minor build (the stock 516 client sends 276).
pub const CLIENT_MINOR: u32 = 276;
/// DreamSeeker 516.1694, current stock 516 client build.
pub const CLIENT_BUILD: u16 = 1694;
pub const HANDSHAKE_TAIL: u16 = 0x4100;

/// Hard bound on one decoded frame body, in bytes. The protocol's extended
/// form permits up to 0xffffff; a 16 MiB cap keeps a hostile upstream from
/// forcing a large allocation before the checksum is even considered.
pub const MAX_FRAME: usize = 16 << 20;

const MAX_EXT_FRAME: usize = 0x00ff_ffff;
const EXTENDED: u16 = 0x00a0;

/// Handshake packet kind (both directions).
pub const HANDSHAKE: u16 = 0x0001;
/// Client credential packet kind (type 26).
pub const AUTH: u16 = 0x001a;
/// Client quit packet.
pub const QUIT: u16 = 0x0000;
/// Client topic send.
pub const TOPIC: u16 = 0x0081;
/// Client input command (move / verb).
pub const CLIENT_CMD: u16 = 0x0002;

/// One decoded message body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u16,
    pub body: Vec<u8>,
}

/// The client's type-1 version message.
///
/// The stock 516 client sends the 22-byte extended form:
/// `[version][minor][seed][(build << 16) | first_sequence][0][tail]`.
/// `seed` is random; the base session key is
/// `seed + (minor << 16) + version`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handshake {
    pub version: u32,
    pub build: u16,
    pub seed: u32,
    pub first_sequence: u16,
    pub minor: u32,
    /// The stock client's trailing capabilities word.
    pub timezone: u16,
}

impl Handshake {
    pub fn stock(seed: u32, first_sequence: u16) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            build: CLIENT_BUILD,
            seed,
            first_sequence: if first_sequence == 0 { 1 } else { first_sequence },
            minor: CLIENT_MINOR,
            timezone: HANDSHAKE_TAIL,
        }
    }

    /// The base key that encrypts the server's type-1 reply.
    pub fn base_key(&self) -> u32 {
        self.seed
            .wrapping_add(self.minor.wrapping_shl(16))
            .wrapping_add(self.version)
    }

    /// Encode the 22-byte extended version body.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(22);
        put_le32(&mut out, self.version);
        put_le32(&mut out, self.minor);
        put_le32(&mut out, self.seed);
        put_le32(
            &mut out,
            (u32::from(self.build) << 16) | u32::from(self.first_sequence),
        );
        put_le32(&mut out, 0);
        put_le16(&mut out, self.timezone);
        debug_assert_eq!(out.len(), 22);
        out
    }
}

/// The decrypted type-1 reply prefix plus its nonce.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandshakeReply {
    pub version: u32,
    pub build: u32,
    pub flags: [u8; 3],
    pub nonce: Vec<u8>,
}

impl HandshakeReply {
    /// Parse `[version u32][build u32][3 flag bytes][nonce...]`.
    pub fn parse(plain: &[u8]) -> io::Result<Self> {
        if plain.len() < 11 {
            return Err(invalid("native handshake reply is shorter than 11 bytes"));
        }
        let mut flags = [0u8; 3];
        flags.copy_from_slice(&plain[8..11]);
        Ok(Self {
            version: le_u32(&plain[0..4]).unwrap(),
            build: le_u32(&plain[4..8]).unwrap(),
            flags,
            nonce: plain[11..].to_vec(),
        })
    }
}

/// Fold the server's nonce into the base key.
///
/// The first nonce group is random padding ending at the first word for which
/// `((w + 0x71bd632f) >> 1) & 0x02004000 == 0`. The next word is the fold.
/// A missing terminator (or one in the last word) rejects the handshake.
pub fn login_key(base: u32, nonce: &[u8]) -> Option<u32> {
    let words = nonce.len() / 4;
    let mut i = 0;
    while i < words {
        let word = le_u32(&nonce[i * 4..i * 4 + 4]).unwrap();
        if ((word.wrapping_add(0x71bd_632f) >> 1) & 0x0200_4000) == 0 {
            break;
        }
        i += 1;
    }
    let fold_index = i + 1;
    if fold_index >= words {
        None
    } else {
        Some(base.wrapping_add(le_u32(&nonce[fold_index * 4..fold_index * 4 + 4]).unwrap()))
    }
}

/// Advance the client-to-server sequence number as stock 516 does:
/// `(seq * 0x43d4) % 0xfff1`, and 0 becomes 1.
pub fn next_sequence(sequence: u16) -> u16 {
    let next = (u32::from(sequence) * 0x43d4) % 0xfff1;
    if next == 0 {
        1
    } else {
        next as u16
    }
}

/// Encode an unencrypted, unsequenced frame (the version handshake).
pub fn encode_plain_frame(kind: u16, body: &[u8]) -> io::Result<Vec<u8>> {
    encode_frame(None, kind, body)
}

/// Encode one encrypted, sequenced client frame into `out`, avoiding intermediate
/// plaintext/ciphertext allocations.
pub fn encode_client_frame_into(
    out: &mut Vec<u8>,
    sequence: u16,
    kind: u16,
    body: &[u8],
    key: u32,
) -> io::Result<()> {
    if body.len() > MAX_FRAME {
        return Err(invalid("native client frame body is too large"));
    }
    let payload_len = body.len() + 1;
    if payload_len > MAX_EXT_FRAME {
        return Err(invalid("native client frame exceeds the protocol length cap"));
    }
    out.reserve(12 + payload_len);
    out.extend_from_slice(&sequence.to_be_bytes());
    if payload_len > u16::MAX as usize {
        out.extend_from_slice(&EXTENDED.to_be_bytes());
        out.extend_from_slice(&6u16.to_be_bytes());
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&(payload_len as u32).to_be_bytes());
    } else {
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&(payload_len as u16).to_be_bytes());
    }
    runsub_encrypt_into(out, body, key);
    Ok(())
}

/// Encode one encrypted, sequenced client frame.
pub fn encode_client_frame(
    sequence: u16,
    kind: u16,
    body: &[u8],
    key: u32,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    encode_client_frame_into(&mut out, sequence, kind, body, key)?;
    Ok(out)
}

fn encode_frame(sequence: Option<u16>, kind: u16, payload: &[u8]) -> io::Result<Vec<u8>> {
    if payload.len() > MAX_EXT_FRAME {
        return Err(invalid("native client frame exceeds the protocol length cap"));
    }
    let mut out = Vec::with_capacity(10 + payload.len());
    if let Some(sequence) = sequence {
        out.extend_from_slice(&sequence.to_be_bytes());
    }
    if payload.len() > u16::MAX as usize {
        out.extend_from_slice(&EXTENDED.to_be_bytes());
        out.extend_from_slice(&6u16.to_be_bytes());
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    } else {
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    out.extend_from_slice(payload);
    Ok(out)
}

/// Read one server-to-client frame and decrypt its body when `key` is set.
///
/// Empty bodies are unencrypted control bodies and decrypt to empty.
pub fn read_server_frame<R: Read>(reader: &mut R, key: Option<u32>) -> io::Result<Frame> {
    let (kind, len) = read_native_header(reader)?;
    if len > MAX_FRAME {
        return Err(invalid("native server frame is too large"));
    }
    let mut body = read_body(reader, len)?;
    if let Some(key) = key {
        runsub_decrypt_in_place(&mut body, key)?;
    }
    Ok(Frame { kind, body })
}

/// Parse a NUL-terminated byte string. Returns `None` when no terminator is
/// present, so a malformed body is rejected rather than truncated silently.
pub fn read_cstring(body: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let start = *pos;
    if start >= body.len() {
        return None;
    }
    let end = match body[start..].iter().position(|&b| b == 0) {
        Some(offset) => start + offset,
        None => return None,
    };
    *pos = end + 1;
    Some(body[start..end].to_vec())
}

pub fn le_u16(bytes: &[u8]) -> Option<u16> {
    (bytes.len() >= 2).then(|| u16::from_le_bytes([bytes[0], bytes[1]]))
}

pub fn le_u32(bytes: &[u8]) -> Option<u32> {
    (bytes.len() >= 4).then(|| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn put_le16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_le32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// One argument of a native verb invocation (c2s type 2, sub 2).
#[derive(Clone, Debug, PartialEq)]
pub enum VerbArg {
    /// A reference: `[tag 0][kind][ref u32]`.
    #[cfg(test)]
    Ref { kind: u8, reference: u32 },
    /// A number: `[tag 1][f32 LE]`.
    Number(f32),
    /// Text: `[tag 2][cstring]`.
    Text(String),
}

/// One decoded `0x0011` verb advertisement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerbArgSpec {
    pub type_mask: u32,
    pub filter: u8,
    pub filter_kind: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerbInfo {
    pub id: u32,
    pub name: String,
    pub description: String,
    pub category: String,
    pub head: u8,
    /// Stock can leave this zero and advertise ownership on the source appearance.
    pub src_kind: u8,
    pub flags: u8,
    pub args: Vec<VerbArgSpec>,
}

/// Decode one server-to-client `0x0011` verb record.
///
/// Layout: `[id u16/u32][name cstr][desc cstr][category cstr][head u8][src u8]
/// [flags u8]([flags_ext u32][ext u8] iff flags & 0x80)[argc u8]` then each
/// argument as `[type_mask u32][filter u8][filter_kind u8]`.
pub fn parse_verb(body: &[u8], wide: bool) -> Option<VerbInfo> {
    let (id, mut pos) = if wide { (le_u32(body)?, 4) } else { (u32::from(le_u16(body)?), 2) };
    let name = String::from_utf8_lossy(&read_cstring(body, &mut pos)?).into_owned();
    let description = String::from_utf8_lossy(&read_cstring(body, &mut pos)?).into_owned();
    let category = String::from_utf8_lossy(&read_cstring(body, &mut pos)?).into_owned();
    let head = *body.get(pos)?;
    let src_kind = *body.get(pos + 1)?;
    let flags = *body.get(pos + 2)?;
    pos += 3;
    if flags & 0x80 != 0 {
        pos += 5;
    }
    let argc = *body.get(pos)? as usize;
    pos += 1;
    let mut args = Vec::with_capacity(argc);
    for _ in 0..argc {
        let type_mask = le_u32(body.get(pos..)?)?;
        let filter = *body.get(pos + 4)?;
        let filter_kind = *body.get(pos + 5)?;
        pos += 6;
        args.push(VerbArgSpec {
            type_mask,
            filter,
            filter_kind,
        });
    }
    Some(VerbInfo {
        id,
        name,
        description,
        category,
        head,
        src_kind,
        flags,
        args,
    })
}

/// Encode a c2s type-2 sub-2 verb invocation body.
pub fn encode_verb(
    id: u32,
    src_kind: u8,
    src_ref: u32,
    args: &[VerbArg],
    wide: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    out.push(0x02);
    out.push(0x00);
    if wide {
        put_le32(&mut out, id);
    } else {
        put_le16(&mut out, id as u16);
    }
    out.push(src_kind);
    put_le32(&mut out, src_ref);
    out.push(args.len().min(u8::MAX as usize) as u8);
    for arg in args.iter().take(u8::MAX as usize) {
        match arg {
            #[cfg(test)]
            VerbArg::Ref { kind, reference } => {
                out.push(0x00);
                out.push(*kind);
                put_le32(&mut out, *reference);
            }
            VerbArg::Number(value) => {
                out.push(0x01);
                out.extend_from_slice(&value.to_le_bytes());
            }
            VerbArg::Text(text) => {
                out.push(0x02);
                out.extend(text.as_bytes().iter().copied().filter(|&b| b != 0));
                out.push(0);
            }
        }
    }
    out
}

pub fn encode_move(dir: u8, wide: bool) -> Option<Vec<u8>> {
    if !matches!(dir, 1 | 2 | 4 | 8 | 5 | 6 | 9 | 10) { return None; }
    let mut body = vec![0, 0, dir, 0, 0];
    if wide { body.extend([0; 2]); }
    body.extend([0xff, 0xff, 0, 0, 0]);
    Some(body)
}

/// Encode a c2s Topic body: strip `byond://`, ensure a leading `?`, and
/// NUL-terminate the href.
pub fn encode_topic(href: &str) -> Vec<u8> {
    let href = href.strip_prefix("byond://").unwrap_or(href);
    let mut out = Vec::with_capacity(href.len() + 2);
    if !href.starts_with('?') {
        out.push(b'?');
    }
    out.extend(href.as_bytes().iter().copied().filter(|&b| b != 0));
    out.push(0);
    out
}

/// A connected, authenticated native session.
pub struct NativeClient {
    reader: TcpStream,
    writer: NativeWriter,
    server_version: u32,
    server_build: u32,
}

impl NativeClient {
    /// Connect, perform the type-1 handshake, derive `K_login`, and send the
    /// caller's credential as a type-26 body.
    ///
    /// `auth` is the raw credential body (a 47-byte guest block or an account
    /// record). It is never logged.
    pub fn connect_and_login(
        address: &str,
        auth: &[u8],
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        if auth.is_empty() {
            bail!("native auth payload is empty");
        }
        let (host, port) = parse_address(address)?;
        let stream = connect_any(&host, port, timeout)
            .with_context(|| format!("connect native upstream {host}:{port}"))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;

        let mut reader = stream.try_clone().context("clone native socket")?;
        let mut writer = stream;

        let seed = rand::random::<u32>();
        let first_sequence = {
            let value = rand::random::<u16>();
            if value == 0 {
                1
            } else {
                value
            }
        };
        let handshake = Handshake::stock(seed, first_sequence);
        let body = handshake.encode();
        writer
            .write_all(&encode_plain_frame(HANDSHAKE, &body)?)
            .context("send native handshake")?;

        let reply = match read_server_frame(&mut reader, None) {
            Ok(reply) => reply,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                bail!(
                    "upstream {host}:{port} closed the connection before completing the BYOND handshake \
                     (server may be unreachable, geo-blocked, or blocked by a proxy/firewall)"
                );
            }
            Err(err) => {
                return Err(err).context("read native handshake reply");
            }
        };
        if reply.kind != HANDSHAKE {
            bail!(
                "native handshake reply has type {}, expected 1",
                reply.kind
            );
        }
        let plain = runsub_decrypt(&reply.body, handshake.base_key())
            .map_err(|e| anyhow::anyhow!("native handshake reply did not decrypt: {e}"))?;
        let reply = HandshakeReply::parse(&plain)?;
        let key = login_key(handshake.base_key(), &reply.nonce)
            .context("native handshake reply has no key fold")?;

        let mut sequence = handshake.first_sequence;
        let auth_frame = encode_client_frame(sequence, AUTH, auth, key)?;
        writer
            .write_all(&auth_frame)
            .context("send native authentication")?;
        sequence = next_sequence(sequence);

        reader.set_read_timeout(None)?;
        Ok(Self {
            reader,
            writer: NativeWriter {
                stream: writer,
                key,
                sequence,
                wide: reply.flags[2] & 2 != 0,
                tx_buf: Vec::with_capacity(256),
            },
            server_version: reply.version,
            server_build: reply.build,
        })
    }

    pub fn server_version(&self) -> (u32, u32) {
        (self.server_version, self.server_build)
    }

    pub fn peer_ip(&self) -> io::Result<std::net::IpAddr> {
        Ok(self.reader.peer_addr()?.ip())
    }

    pub fn wide(&self) -> bool {
        self.writer.wide
    }

    /// Split into a read half and a write half for a session with concurrent
    /// input dispatch.
    pub fn split(self) -> (NativeReader, NativeWriter) {
        let NativeClient { reader, writer, .. } = self;
        let key = writer.key;
        (
            NativeReader {
                stream: SocketBuf::new(reader, NATIVE_READ_BUF_CAPACITY),
                key,
            },
            writer,
        )
    }
}

struct SocketBuf {
    stream: TcpStream,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FillStatus {
    Read(usize),
    WouldBlock,
    Eof,
    Full,
}

impl SocketBuf {
    fn new(stream: TcpStream, capacity: usize) -> Self {
        Self {
            stream,
            buf: vec![0u8; capacity.max(4096)],
            pos: 0,
            filled: 0,
        }
    }

    fn capacity(&self) -> usize {
        self.buf.len()
    }

    fn buffer(&self) -> &[u8] {
        &self.buf[self.pos..self.filled]
    }

    fn compact(&mut self) {
        if self.pos == 0 {
            return;
        }
        let rem = self.filled - self.pos;
        if rem > 0 {
            self.buf.copy_within(self.pos..self.filled, 0);
        }
        self.pos = 0;
        self.filled = rem;
    }

    /// Pull any bytes already queued in the kernel socket buffer without blocking
    /// and without mutating `O_NONBLOCK` on the shared file descriptor.
    fn try_fill_nonblocking(&mut self) -> FillStatus {
        self.compact();
        if self.filled >= self.buf.len() {
            return FillStatus::Full;
        }
        #[cfg(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        {
            use std::ffi::{c_int, c_void};
            use std::os::unix::io::AsRawFd;

            #[cfg(any(target_os = "linux", target_os = "android"))]
            const MSG_DONTWAIT: c_int = 0x40;
            #[cfg(any(
                target_os = "macos",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd"
            ))]
            const MSG_DONTWAIT: c_int = 0x80;

            extern "C" {
                fn recv(sockfd: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
            }

            let dst = &mut self.buf[self.filled..];
            // SAFETY: `dst` is a valid mutable slice of initialized bytes with length `dst.len()`,
            // and `self.stream.as_raw_fd()` is an open TCP socket owned by `self`.
            let n = unsafe {
                recv(
                    self.stream.as_raw_fd(),
                    dst.as_mut_ptr().cast::<c_void>(),
                    dst.len(),
                    MSG_DONTWAIT,
                )
            };
            if n > 0 {
                self.filled += n as usize;
                FillStatus::Read(n as usize)
            } else if n == 0 {
                FillStatus::Eof
            } else {
                FillStatus::WouldBlock
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawSocket;

            #[repr(C)]
            struct WsaPollFd {
                fd: usize,
                events: i16,
                revents: i16,
            }

            const FIONREAD: i32 = 0x4004_667f;
            const POLLRDNORM: i16 = 0x0100;
            const POLLERR: i16 = 0x0001;
            const POLLHUP: i16 = 0x0002;
            const POLLNVAL: i16 = 0x0004;

            #[link(name = "ws2_32")]
            extern "system" {
                fn ioctlsocket(s: usize, cmd: i32, argp: *mut u32) -> i32;
                fn WSAPoll(fd_array: *mut WsaPollFd, fds: u32, timeout: i32) -> i32;
                fn recv(s: usize, buf: *mut u8, len: i32, flags: i32) -> i32;
            }

            let sock = self.stream.as_raw_socket() as usize;
            let mut avail: u32 = 0;
            // SAFETY: `sock` is a valid TCP socket owned by `self` and `avail` is a valid `u32`.
            if unsafe { ioctlsocket(sock, FIONREAD, &mut avail) } != 0 {
                return FillStatus::WouldBlock;
            }
            if avail == 0 {
                let mut pfd = WsaPollFd {
                    fd: sock,
                    events: POLLRDNORM,
                    revents: 0,
                };
                // SAFETY: `pfd` is a valid stack-allocated `WSAPOLLFD` with `fds = 1`.
                let rc = unsafe { WSAPoll(&mut pfd, 1, 0) };
                if rc > 0 && (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) != 0 {
                    return FillStatus::Eof;
                }
                return FillStatus::WouldBlock;
            }
            let dst = &mut self.buf[self.filled..];
            let to_read = (avail as usize).min(dst.len()).min(i32::MAX as usize) as i32;
            // SAFETY: `avail > 0` bytes are already queued in the kernel receive buffer, so
            // reading at most `to_read <= avail` bytes returns immediately without blocking or
            // mutating `FIONBIO` on the socket cloned by `NativeWriter`.
            let n = unsafe { recv(sock, dst.as_mut_ptr(), to_read, 0) };
            if n > 0 {
                self.filled += n as usize;
                FillStatus::Read(n as usize)
            } else if n == 0 {
                FillStatus::Eof
            } else {
                FillStatus::WouldBlock
            }
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            windows
        )))]
        {
            FillStatus::WouldBlock
        }
    }

    /// Wait up to `timeout` for the socket to become readable without mutating
    /// socket timeout or non-blocking flags shared with `NativeWriter`.
    fn poll_readable(&self, timeout: Duration) -> bool {
        #[cfg(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        {
            use std::ffi::{c_int, c_short};
            use std::os::unix::io::AsRawFd;

            #[cfg(any(target_os = "linux", target_os = "android"))]
            type Nfds = std::ffi::c_ulong;
            #[cfg(any(
                target_os = "macos",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd"
            ))]
            type Nfds = std::ffi::c_uint;

            #[repr(C)]
            struct PollFd {
                fd: c_int,
                events: c_short,
                revents: c_short,
            }

            const POLLIN: c_short = 0x0001;

            extern "C" {
                fn poll(fds: *mut PollFd, nfds: Nfds, timeout: c_int) -> c_int;
            }

            let timeout_ms = if timeout.is_zero() {
                0
            } else {
                let ms = timeout.as_millis().min(i32::MAX as u128) as c_int;
                ms.max(1)
            };
            let mut pfd = PollFd {
                fd: self.stream.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            };
            loop {
                // SAFETY: `pfd` is a valid stack-allocated `PollFd` with `nfds = 1`.
                let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };
                if rc < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return false;
                }
                return rc > 0;
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawSocket;

            #[repr(C)]
            struct WsaPollFd {
                fd: usize,
                events: i16,
                revents: i16,
            }

            const POLLRDNORM: i16 = 0x0100;

            #[link(name = "ws2_32")]
            extern "system" {
                fn WSAPoll(fd_array: *mut WsaPollFd, fds: u32, timeout: i32) -> i32;
            }

            let timeout_ms = if timeout.is_zero() {
                0
            } else {
                timeout.as_millis().clamp(1, i32::MAX as u128) as i32
            };
            let mut pfd = WsaPollFd {
                fd: self.stream.as_raw_socket() as usize,
                events: POLLRDNORM,
                revents: 0,
            };
            // SAFETY: `pfd` is a valid stack-allocated `WSAPOLLFD` with `fds = 1`.
            unsafe { WSAPoll(&mut pfd, 1, timeout_ms) > 0 }
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            windows
        )))]
        {
            let _ = timeout;
            false
        }
    }
}

impl Read for SocketBuf {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos == self.filled {
            if out.len() >= self.buf.len() {
                return self.stream.read(out);
            }
            self.pos = 0;
            self.filled = self.stream.read(&mut self.buf)?;
            if self.filled == 0 {
                return Ok(0);
            }
        }
        let avail = self.filled - self.pos;
        let n = avail.min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        if self.pos == self.filled {
            self.pos = 0;
            self.filled = 0;
        }
        Ok(n)
    }
}

/// The read half of a live session. `recv` blocks until a whole frame arrives.
pub struct NativeReader {
    stream: SocketBuf,
    key: u32,
}

impl NativeReader {
    pub fn recv(&mut self) -> io::Result<Frame> {
        read_server_frame(&mut self.stream, Some(self.key))
    }

    /// Configured read buffer capacity in bytes.
    pub fn buffer_capacity(&self) -> usize {
        self.stream.capacity()
    }

    /// Current RUNSUB decryption key.
    pub fn key(&self) -> u32 {
        self.key
    }

    /// Advance the RUNSUB decryption key after `S>C 0x0036` (`CERT_REPLY`).
    pub fn rekey_after_cert(&mut self, cert: &str) -> u32 {
        self.key = crate::byond_auth::rekey_after_cert(self.key, cert);
        self.key
    }

    /// Only coalesce a subsequent update when this socket read already
    /// contains the whole next frame. A partial frame must never delay UI.
    pub fn buffered_kind(&self) -> Option<u16> {
        buffered_kind(self.stream.buffer())
    }

    /// Check whether a complete next frame is already buffered or immediately
    /// readable from the kernel socket buffer without blocking.
    pub fn next_available_kind(&mut self) -> Option<u16> {
        if let Some(kind) = buffered_kind(self.stream.buffer()) {
            return Some(kind);
        }
        let _ = self.stream.try_fill_nonblocking();
        buffered_kind(self.stream.buffer())
    }

    /// Wait up to `timeout` for a complete next frame to arrive on the socket
    /// without mutating socket timeouts or blocking flags. Returns `None` on
    /// timeout, EOF, or when the read buffer is already full.
    pub fn wait_next_available_kind(&mut self, timeout: Duration) -> Option<u16> {
        if let Some(kind) = buffered_kind(self.stream.buffer()) {
            return Some(kind);
        }
        match self.stream.try_fill_nonblocking() {
            FillStatus::Read(_) => {
                if let Some(kind) = buffered_kind(self.stream.buffer()) {
                    return Some(kind);
                }
            }
            FillStatus::Eof | FillStatus::Full => return None,
            FillStatus::WouldBlock => {}
        }
        if timeout.is_zero() {
            return None;
        }
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            if !self.stream.poll_readable(remaining) {
                return None;
            }
            match self.stream.try_fill_nonblocking() {
                FillStatus::Read(_) => {
                    if let Some(kind) = buffered_kind(self.stream.buffer()) {
                        return Some(kind);
                    }
                }
                FillStatus::Eof | FillStatus::Full => return None,
                FillStatus::WouldBlock => {}
            }
        }
    }
}

fn buffered_kind(bytes: &[u8]) -> Option<u16> {
    let word = |start| Some(u16::from_be_bytes(bytes.get(start..start + 2)?.try_into().ok()?));
    let (kind, len) = (word(0)?, word(2)?);
    let (header, kind, len) = if kind == EXTENDED {
        if len != 6 { return None; }
        (10, word(4)?, u32::from_be_bytes(bytes.get(6..10)?.try_into().ok()?) as usize)
    } else {
        (4, kind, usize::from(len))
    };
    (len <= MAX_FRAME && len <= bytes.len().checked_sub(header)?).then_some(kind)
}

/// The write half of a live session. Every frame advances the c2s sequence.
pub struct NativeWriter {
    stream: TcpStream,
    key: u32,
    sequence: u16,
    wide: bool,
    tx_buf: Vec<u8>,
}

impl NativeWriter {
    pub fn key(&self) -> u32 {
        self.key
    }

    /// Advance the RUNSUB encryption key after `S>C 0x0036` (`CERT_REPLY`).
    pub fn rekey_after_cert(&mut self, cert: &str) -> u32 {
        self.key = crate::byond_auth::rekey_after_cert(self.key, cert);
        self.key
    }

    pub fn send(&mut self, kind: u16, body: &[u8]) -> io::Result<()> {
        self.tx_buf.clear();
        encode_client_frame_into(&mut self.tx_buf, self.sequence, kind, body, self.key)?;
        self.stream.write_all(&self.tx_buf)?;
        self.sequence = next_sequence(self.sequence);
        if self.tx_buf.capacity() > 64 * 1024 {
            self.tx_buf = Vec::with_capacity(256);
        }
        Ok(())
    }

    pub fn send_topic(&mut self, href: &str) -> io::Result<()> {
        self.send(TOPIC, &encode_topic(href))
    }

    pub fn send_move(&mut self, dir: u8) -> io::Result<()> {
        let body = encode_move(dir, self.wide)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid movement direction"))?;
        self.send(CLIENT_CMD, &body)
    }

    /// Wake a blocked reader and end the session.
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

const DEFAULT_HUB_ADDR: &str = "hub.byond.com:6001";
const DEFAULT_HUB_FALLBACK_ADDR: &str = "hub.byond.com:20002";
const HUB_MSG_VERSION: u16 = 0x007b;
const HUB_MSG_HELLO: u16 = 0x0042;
const HUB_MSG_ACK: u16 = 0x00db;
const HUB_MSG_CERT_REQUEST: u16 = 0x001c;
const HUB_MSG_RESULT: u16 = 0x0043;
const HUB_MSG_SID_CHALLENGE: u16 = 0x0058;

/// Request a short-lived Hub certificate using stock BYOND 516 authenticated
/// `C>H 0x0042` Hub session authentication (`KeyBlob+0x14` `account_key_id` and
/// `KeyBlob+0x18` `key_secret`), generating a fresh ephemeral `"03..."` session
/// rekey secret sent in `C>H 0x001c` and returned alongside `cert_id`.
pub fn request_certificate_authenticated(
    account_key_id: u32,
    key_secret: u32,
    timeout: Duration,
) -> io::Result<(u32, String)> {
    if let Ok(custom) = dmrun_core::settings::env_var("DMRUN_BYOND_HUB_ADDR") {
        if !custom.trim().is_empty() {
            return request_certificate_authenticated_at(
                custom.trim(),
                account_key_id,
                key_secret,
                timeout,
            );
        }
    }
    match request_certificate_authenticated_at(
        DEFAULT_HUB_ADDR,
        account_key_id,
        key_secret,
        timeout,
    ) {
        Ok(res) => Ok(res),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => Err(err),
        Err(_) => request_certificate_authenticated_at(
            DEFAULT_HUB_FALLBACK_ADDR,
            account_key_id,
            key_secret,
            timeout,
        ),
    }
}

fn rand_nonzero_u32() -> u32 {
    loop {
        let v: u32 = rand::random();
        if v != 0 {
            return v;
        }
    }
}

fn send_hub_auth_0x0042(
    stream: &mut TcpStream,
    hub_key: u32,
    account_key_id: u32,
    key_secret: u32,
) -> io::Result<u32> {
    let r0 = rand_nonzero_u32();
    let r1 = rand_nonzero_u32();
    let r2 = rand_nonzero_u32();
    let new_hub_key = hub_key
        .wrapping_add(r0)
        .wrapping_add(r1)
        .wrapping_add(r2);

    let mut inner = Vec::with_capacity(12);
    inner.extend_from_slice(&r0.to_le_bytes());
    inner.extend_from_slice(&r1.to_le_bytes());
    inner.extend_from_slice(&r2.to_le_bytes());
    let enc_inner = runsub_encrypt(&inner, key_secret);

    let sid = crate::byond_auth::hub_client_sid_token();
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);

    let mut body = Vec::with_capacity(enc_inner.len() + sid.len() + 1 + 16);
    body.extend_from_slice(&enc_inner);
    body.extend_from_slice(sid.as_bytes());
    body.push(0);
    body.extend_from_slice(&((sid.len() + 1) as u32).to_le_bytes());
    body.extend_from_slice(&unix_secs.to_le_bytes());
    body.extend_from_slice(&account_key_id.to_le_bytes());
    body.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());

    let encrypted = runsub_encrypt(&body, hub_key);
    write_hub_frame(stream, HUB_MSG_HELLO, &encrypted)?;
    Ok(new_hub_key)
}

/// Request a short-lived Hub certificate against `addr` after authenticating the
/// Hub TCP session via stock BYOND 516 `C>H 0x0042` / `H>C 0x007b`.
pub fn request_certificate_authenticated_at(
    addr: &str,
    account_key_id: u32,
    key_secret: u32,
    timeout: Duration,
) -> io::Result<(u32, String)> {
    if account_key_id == 0 || key_secret == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "BYOND Hub authenticated certificate request requires non-zero key_id and key_secret",
        ));
    }
    let (host, port) = parse_address(addr).map_err(|_| invalid("invalid BYOND Hub address"))?;
    let mut stream = connect_any(&host, port, timeout)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);
    let mut hello = [0u8; 8];
    hello[0..4].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    hello[4..8].copy_from_slice(&unix_secs.to_le_bytes());
    write_hub_frame(&mut stream, HUB_MSG_VERSION, &hello)?;

    let (kind, body) = read_hub_frame(&mut stream)?;
    if kind != HUB_MSG_HELLO || body.len() < 20 {
        return Err(invalid("unexpected BYOND Hub hello reply"));
    }
    let mut hub_key = le_u32(&body[12..16]).unwrap();

    let mut ack = [0u8; 9];
    ack[0..2].copy_from_slice(&2u16.to_le_bytes());
    ack[2..4].copy_from_slice(&1u16.to_le_bytes());
    ack[4..6].copy_from_slice(&(PROTOCOL_VERSION as u16).to_le_bytes());
    ack[6..8].copy_from_slice(&CLIENT_BUILD.to_le_bytes());
    ack[8] = 0;
    write_hub_frame(&mut stream, HUB_MSG_ACK, &ack)?;

    // Authenticate the Hub TCP session via C>H 0x0042 -> H>C 0x007b (max 2 rounds if Hub asks for reauth).
    let mut pending_key = send_hub_auth_0x0042(&mut stream, hub_key, account_key_id, key_secret)?;
    let mut reauth_rounds = 0u8;
    let mut authenticated = false;
    for _ in 0..8 {
        let (kind, body) = read_hub_frame(&mut stream)?;
        if kind == HUB_MSG_ACK {
            continue;
        }
        if kind != HUB_MSG_VERSION {
            return Err(invalid("unexpected BYOND Hub session auth frame"));
        }
        if body.is_empty() || body[0] == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "BYOND Hub rejected authenticated session handshake",
            ));
        }
        hub_key = pending_key;
        let reauth = body.get(6).copied().unwrap_or(0) != 0;
        if reauth && reauth_rounds < 1 {
            reauth_rounds += 1;
            pending_key = send_hub_auth_0x0042(&mut stream, hub_key, account_key_id, key_secret)?;
            continue;
        }
        authenticated = true;
        break;
    }
    if !authenticated {
        return Err(invalid("BYOND Hub session authentication did not complete"));
    }

    // Generate stock BYOND 516 ephemeral session key ("03%.8x%.8x%.8x") used to
    // rekey the game connection after S>C 0x0036.
    let session_pwd = format!(
        "03{:08x}{:08x}{:08x}",
        rand_nonzero_u32(),
        rand_nonzero_u32(),
        rand_nonzero_u32()
    );
    let mut plain = Vec::with_capacity(5 + session_pwd.len());
    plain.extend_from_slice(&account_key_id.to_le_bytes());
    plain.extend_from_slice(session_pwd.as_bytes());
    plain.push(0);
    let encrypted = runsub_encrypt(&plain, hub_key);
    write_hub_frame(&mut stream, HUB_MSG_CERT_REQUEST, &encrypted)?;

    let mut sid_resent = false;
    for _ in 0..8 {
        let (kind, body) = read_hub_frame(&mut stream)?;
        if kind == HUB_MSG_ACK {
            continue;
        }
        if kind == HUB_MSG_SID_CHALLENGE {
            crate::byond_auth::reply_hub_sid_challenge(
                &mut stream,
                hub_key,
                &body,
                Some((HUB_MSG_CERT_REQUEST, &encrypted)),
                &mut sid_resent,
            )?;
            continue;
        }
        if kind != HUB_MSG_RESULT {
            return Err(invalid("unexpected BYOND Hub response frame"));
        }
        let plain = runsub_decrypt(&body, hub_key)?;
        let (cert_id, returned_key) = parse_hub_cert_reply(&plain)?;
        let cert_key = if returned_key.is_empty() {
            session_pwd
        } else {
            returned_key
        };
        return Ok((cert_id, cert_key));
    }
    Err(invalid("BYOND Hub sent too many control ACKs"))
}

/// Request a short-lived Hub certificate for a client session and capture both
/// the numeric certificate ID and the optional post-`0x0036` rekeying cert string.
pub fn request_certificate_with_key(
    key_id: u32,
    password_hash: &str,
    timeout: Duration,
) -> io::Result<(u32, String)> {
    if let Ok(custom) = dmrun_core::settings::env_var("DMRUN_BYOND_HUB_ADDR") {
        if !custom.trim().is_empty() {
            return request_certificate_with_key_at(custom.trim(), key_id, password_hash, timeout);
        }
    }
    match request_certificate_with_key_at(DEFAULT_HUB_ADDR, key_id, password_hash, timeout) {
        Ok(res) => Ok(res),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => Err(err),
        Err(_) => {
            request_certificate_with_key_at(DEFAULT_HUB_FALLBACK_ADDR, key_id, password_hash, timeout)
        }
    }
}

/// Request a short-lived Hub certificate against `addr`, returning `(cert_id, cert_key)`.
pub fn request_certificate_with_key_at(
    addr: &str,
    key_id: u32,
    password_hash: &str,
    timeout: Duration,
) -> io::Result<(u32, String)> {
    let (host, port) = parse_address(addr).map_err(|_| invalid("invalid BYOND Hub address"))?;
    let mut stream = connect_any(&host, port, timeout)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);
    let mut hello = [0u8; 8];
    hello[0..4].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    hello[4..8].copy_from_slice(&unix_secs.to_le_bytes());
    write_hub_frame(&mut stream, HUB_MSG_VERSION, &hello)?;

    let (kind, body) = read_hub_frame(&mut stream)?;
    if kind != HUB_MSG_HELLO || body.len() < 20 {
        return Err(invalid("unexpected BYOND Hub hello reply"));
    }
    let hub_key = le_u32(&body[12..16]).unwrap();

    let mut ack = [0u8; 9];
    ack[0..2].copy_from_slice(&2u16.to_le_bytes());
    ack[2..4].copy_from_slice(&1u16.to_le_bytes());
    ack[4..6].copy_from_slice(&(PROTOCOL_VERSION as u16).to_le_bytes());
    ack[6..8].copy_from_slice(&CLIENT_BUILD.to_le_bytes());
    ack[8] = 0;
    write_hub_frame(&mut stream, HUB_MSG_ACK, &ack)?;

    let mut plain = Vec::with_capacity(5 + password_hash.len());
    plain.extend_from_slice(&key_id.to_le_bytes());
    plain.extend(password_hash.as_bytes().iter().copied().filter(|&b| b != 0));
    plain.push(0);
    let encrypted = runsub_encrypt(&plain, hub_key);
    write_hub_frame(&mut stream, HUB_MSG_CERT_REQUEST, &encrypted)?;

    let mut sid_resent = false;
    for _ in 0..8 {
        let (kind, body) = read_hub_frame(&mut stream)?;
        if kind == HUB_MSG_ACK {
            continue;
        }
        if kind == HUB_MSG_SID_CHALLENGE {
            crate::byond_auth::reply_hub_sid_challenge(
                &mut stream,
                hub_key,
                &body,
                Some((HUB_MSG_CERT_REQUEST, &encrypted)),
                &mut sid_resent,
            )?;
            continue;
        }
        if kind != HUB_MSG_RESULT {
            return Err(invalid("unexpected BYOND Hub response frame"));
        }
        let plain = runsub_decrypt(&body, hub_key)?;
        return parse_hub_cert_reply(&plain);
    }
    Err(invalid("BYOND Hub sent too many control ACKs"))
}

fn parse_hub_cert_reply(plain: &[u8]) -> io::Result<(u32, String)> {
    if plain.is_empty() {
        return Err(invalid("empty BYOND Hub result"));
    }
    let status = plain[0];
    let mut fields = plain[1..].split(|&b| b == 0);
    let first = String::from_utf8_lossy(fields.next().unwrap_or(&[]));
    if status == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            if first.is_empty() {
                "BYOND Hub denied certificate request".to_owned()
            } else {
                first.into_owned()
            },
        ));
    }
    let (id_part, inline_key) = match first.split_once(';') {
        Some((id, rest)) => (id.trim(), rest.split(';').next().unwrap_or("").trim()),
        None => (first.trim(), ""),
    };
    let cert_id = u32::from_str_radix(id_part, 16)
        .map_err(|_| invalid("invalid Hub certificate id"))?;
    let cert_key = if !inline_key.is_empty() {
        inline_key.to_owned()
    } else if let Some(second) = fields.next().filter(|s| !s.is_empty()) {
        String::from_utf8_lossy(second)
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_owned()
    } else {
        String::new()
    };
    Ok((cert_id, cert_key))
}

fn write_hub_frame(stream: &mut impl Write, kind: u16, body: &[u8]) -> io::Result<()> {
    let len = u16::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Hub frame too large"))?;
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(body);
    stream.write_all(&out)?;
    stream.flush()
}

fn read_hub_frame(stream: &mut impl Read) -> io::Result<(u16, Vec<u8>)> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header)?;
    let kind = u16::from_be_bytes([header[0], header[1]]);
    let len = u16::from_be_bytes([header[2], header[3]]) as usize;
    Ok((kind, read_body(stream, len)?))
}

fn parse_address(address: &str) -> anyhow::Result<(String, u16)> {
    let address = address.trim();
    let address = address.strip_prefix("byond://").unwrap_or(address);
    let (host, port) = address
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("native upstream '{address}' is not host:port"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        bail!("native upstream '{address}' has an empty host");
    }
    let port: u16 = port
        .parse()
        .with_context(|| format!("native upstream '{address}' has an invalid port"))?;
    if port == 0 {
        bail!("native upstream '{address}' uses port 0");
    }
    Ok((host.to_string(), port))
}

fn connect_any(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let addrs: Vec<_> = (host, port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "native upstream did not resolve",
        ));
    }
    let mut last = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "native upstream did not resolve")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn terminator(word: u32) -> bool {
        ((word.wrapping_add(0x71bd_632f) >> 1) & 0x0200_4000) == 0
    }

    #[test]
    fn coalescing_requires_a_complete_following_frame() {
        let normal = [0, 17, 0, 2, 1, 2];
        for n in 0..normal.len() {
            assert_eq!(buffered_kind(&normal[..n]), None);
        }
        assert_eq!(buffered_kind(&normal), Some(17));
        let extended = [0,160,0,6,0,32,0,0,0,1,42];
        assert_eq!(buffered_kind(&extended[..10]), None);
        assert_eq!(buffered_kind(&extended), Some(32));
    }

    #[test]
    fn handshake_is_22_bytes_and_uses_the_stock_key() {
        let handshake = Handshake::stock(0x1122_3344, 0x1234);
        let body = handshake.encode();
        assert_eq!(body.len(), 22);
        assert_eq!(le_u32(&body[0..4]), Some(516));
        assert_eq!(le_u32(&body[4..8]), Some(276));
        assert_eq!(le_u32(&body[8..12]), Some(0x1122_3344));
        assert_eq!(le_u32(&body[12..16]), Some((u32::from(CLIENT_BUILD) << 16) | 0x1234));
        assert_eq!(le_u32(&body[16..20]), Some(0));
        assert_eq!(le_u16(&body[20..22]), Some(0x4100));
        assert_eq!(
            handshake.base_key(),
            0x1122_3344u32
                .wrapping_add(276u32.wrapping_shl(16))
                .wrapping_add(516)
        );
    }

    #[test]
    fn handshake_eof_reports_actionable_upstream_close_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 26];
            let _ = sock.read_exact(&mut buf);
            // Close immediately without sending a handshake reply (simulates
            // unreachable/geo-blocked upstream behind a proxy/TUN).
        });
        let err = NativeClient::connect_and_login(
            &addr.to_string(),
            &[0u8; 8],
            Duration::from_secs(2),
        )
        .err()
        .expect("immediate EOF must fail handshake");
        server.join().unwrap();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("closed the connection before completing the BYOND handshake"),
            "unexpected handshake EOF error: {msg}"
        );
    }

    #[test]
    fn handshake_reply_parses_and_folds_the_key() {
        let base = 0x0102_0304u32;
        let fold = 0x1122_3344u32;
        let mut plain = Vec::new();
        plain.extend_from_slice(&516u32.to_le_bytes());
        plain.extend_from_slice(&490u32.to_le_bytes());
        plain.extend_from_slice(&[1, 1, 1]);
        plain.extend_from_slice(&0x71bd_632fu32.wrapping_neg().to_le_bytes());
        plain.extend_from_slice(&fold.to_le_bytes());
        plain.extend_from_slice(&0u32.to_le_bytes());
        let reply = HandshakeReply::parse(&plain).unwrap();
        assert_eq!(reply.version, 516);
        assert_eq!(reply.build, 490);
        assert_eq!(reply.flags, [1, 1, 1]);
        assert_eq!(reply.nonce.len(), 12);
        assert_eq!(login_key(base, &reply.nonce), Some(base.wrapping_add(fold)));
        assert!(HandshakeReply::parse(&plain[..10]).is_err());
    }

    #[test]
    fn extended_server_frames_are_read_and_decrypted() {
        let key = 0x7654_3210u32;
        let body = vec![0x5a; 70_000];
        let payload = runsub_encrypt(&body, key);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&EXTENDED.to_be_bytes());
        bytes.extend_from_slice(&6u16.to_be_bytes());
        bytes.extend_from_slice(&200u16.to_be_bytes());
        bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&payload);
        let frame = read_server_frame(&mut bytes.as_slice(), Some(key)).unwrap();
        assert_eq!(frame.kind, 200);
        assert_eq!(frame.body, body);
    }

    #[test]
    fn sequence_matches_byond_516() {
        assert_eq!(next_sequence(0xbc7c), 0x77ed);
        assert_eq!(next_sequence(0), 1);
        assert_eq!(next_sequence(1), 0x43d4);
        let mut sequence = 1u16;
        for _ in 0..1000 {
            sequence = next_sequence(sequence);
            assert_ne!(sequence, 0);
        }
    }

    #[test]
    fn fold_uses_the_word_after_the_first_terminator() {
        let base = 0x1234_5678u32;
        let not_a_terminator = 0x4000u32;
        assert!(!terminator(not_a_terminator));
        let pad_terminator = 0x71bd_632fu32.wrapping_neg();
        assert!(terminator(pad_terminator));
        let fold = 0x0bad_f00du32;
        let mut nonce = Vec::new();
        for word in [not_a_terminator, pad_terminator, fold, 0xffff_ffff] {
            nonce.extend_from_slice(&word.to_le_bytes());
        }
        assert_eq!(login_key(base, &nonce), Some(base.wrapping_add(fold)));
    }

    #[test]
    fn fold_without_a_terminator_is_rejected() {
        let base = 0xdead_beefu32;
        let mut nonce = Vec::new();
        for word in [0x4000u32, 0x8000u32] {
            assert!(!terminator(word));
            nonce.extend_from_slice(&word.to_le_bytes());
        }
        assert_eq!(login_key(base, &nonce), None);
        // A terminator in the last word also rejects the handshake.
        let mut last = Vec::new();
        last.extend_from_slice(&0x71bd_632fu32.wrapping_neg().to_le_bytes());
        assert_eq!(login_key(base, &last), None);
    }

    #[test]
    fn frames_roundtrip_short_extended_and_high_bit_keys() {
        let key = 0x9234_5678u32;
        let bodies: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"hello\0world".to_vec(),
            vec![0x5a; 70_000],
        ];
        for body in &bodies {
            let bytes = encode_client_frame(0x1234, 39, body, key).unwrap();
            assert_eq!(bytes[0], 0x12);
            assert_eq!(bytes[1], 0x34);
            let mut pos = 2;
            let kind = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]);
            let mut len = u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]) as usize;
            pos += 4;
            if kind == EXTENDED {
                assert!(len >= 6);
                let real_kind = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]);
                len = u32::from_be_bytes([
                    bytes[pos + 2],
                    bytes[pos + 3],
                    bytes[pos + 4],
                    bytes[pos + 5],
                ]) as usize;
                pos += 6;
                assert_eq!(real_kind, 39);
            } else {
                assert_eq!(kind, 39);
            }
            let payload = &bytes[pos..pos + len];
            let plain = runsub_decrypt(payload, key).unwrap();
            assert_eq!(plain, body.as_slice());
        }
    }

    #[test]
    fn server_frames_validate_the_checksum() {
        let key = 0x8123_4567u32;
        for (kind, body) in [
            (39u16, b"READY\n".as_slice()),
            (205u16, b"".as_slice()),
            (14u16, b"\x02\x02\xbe\xa8\x03".as_slice()),
        ] {
            let mut bytes = Vec::new();
            let payload = if body.is_empty() {
                Vec::new()
            } else {
                runsub_encrypt(body, key)
            };
            bytes.extend_from_slice(&kind.to_be_bytes());
            bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            bytes.extend_from_slice(&payload);
            let frame = read_server_frame(&mut bytes.as_slice(), Some(key)).unwrap();
            assert_eq!(frame.kind, kind);
            assert_eq!(frame.body, body);
        }
        let mut damaged = encode_plain_frame(39, &runsub_encrypt(b"READY\n", key)).unwrap();
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        assert!(read_server_frame(&mut damaged.as_slice(), Some(key)).is_err());
    }


    #[test]
    fn short_and_malformed_extended_frames_are_rejected_by_both_readers() {
        let valid = b"\0\xa0\0\x06\0\x27\0\0\0\x02hi";
        for end in 0..valid.len() {
            assert!(read_server_frame(&mut &valid[..end], None).is_err());
            assert_eq!(buffered_kind(&valid[..end]), None);
        }
        let mut bad = *valid;
        bad[3] = 7;
        assert!(read_server_frame(&mut bad.as_slice(), None).is_err());
        assert_eq!(buffered_kind(&bad), None);
        assert_eq!(buffered_kind(valid), Some(39));
    }

    #[test]
    fn oversized_extended_frames_are_rejected_before_allocation() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&EXTENDED.to_be_bytes());
        bytes.extend_from_slice(&6u16.to_be_bytes());
        bytes.extend_from_slice(&39u16.to_be_bytes());
        bytes.extend_from_slice(&0x7fff_ffffu32.to_be_bytes());
        let error = read_server_frame(&mut bytes.as_slice(), Some(1)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn verbs_parse_and_encode_with_the_stock_layout() {
        let mut body = Vec::new();
        body.extend_from_slice(&7u16.to_le_bytes());
        for text in [
            b"say".as_slice(),
            b"Say something".as_slice(),
            b"IC".as_slice(),
        ] {
            body.extend_from_slice(text);
            body.push(0);
        }
        body.extend_from_slice(&[0, 0x02, 0x00, 1]);
        body.extend_from_slice(&0x0000_0004u32.to_le_bytes());
        body.extend_from_slice(&[0, 0]);
        let verb = parse_verb(&body, false).unwrap();
        assert_eq!(verb.id, 7);
        assert_eq!(verb.name, "say");
        assert_eq!(verb.src_kind, 0x02);
        assert_eq!(verb.args.len(), 1);
        let encoded = encode_verb(verb.id, verb.src_kind, 0, &[VerbArg::Text("hi".into())], false);
        assert_eq!(
            encoded,
            vec![0x02, 0x00, 7, 0, 0x02, 0, 0, 0, 0, 1, 0x02, b'h', b'i', 0]
        );
    }

    #[test]
    fn verb_reference_argument_matches_the_wire() {
        let arg = VerbArg::Ref { kind: 0x02, reference: 0x1234_5678 };
        let encoded = encode_verb(7, 2, 0, &[arg], false);
        assert_eq!(&encoded[10..], [0, 2, 0x78, 0x56, 0x34, 0x12]);
    }

    #[test]
    fn topic_and_move_bodies_match_the_wire() {
        assert_eq!(encode_topic("byond://?src=x"), b"?src=x\0".to_vec());
        assert_eq!(encode_topic("src=x"), b"?src=x\0".to_vec());
        assert_eq!(encode_topic("?a=b"), b"?a=b\0".to_vec());
        assert_eq!(
            encode_move(5, false).unwrap(),
            vec![0, 0, 5, 0, 0, 0xff, 0xff, 0, 0, 0]
        );
        assert_eq!(encode_move(4, true).unwrap(), [0, 0, 4, 0, 0, 0, 0, 255, 255, 0, 0, 0]);
        assert!(encode_move(3, false).is_none());
    }

    #[test]
    fn capture_b_type_17_verbs_decode_with_extended_flags() {
        let raw = include_str!("../../../tests/native/protocol-probe/captures/capture_b.jsonl");
        let mut parsed = Vec::new();
        for line in raw.lines() {
            let val: serde_json::Value = serde_json::from_str(line).unwrap();
            if val["kind"].as_u64() == Some(17) {
                let hx = val["hex"].as_str().unwrap();
                let bytes: Vec<u8> = (0..hx.len()).step_by(2).map(|i| u8::from_str_radix(&hx[i..i + 2], 16).unwrap()).collect();
                parsed.push(parse_verb(&bytes, false).unwrap_or_else(|| panic!("failed to parse {hx}")));
            }
        }
        assert_eq!(parsed.len(), 21);
        let vis_inst = parsed.iter().find(|v| v.name == "Vis Inst").unwrap();
        assert_eq!(vis_inst.flags, 0x80);
        assert!(vis_inst.args.is_empty());
        let key_up = parsed.iter().find(|v| v.name == "keyUp").unwrap();
        assert_eq!(key_up.flags, 0x80);
        assert_eq!(key_up.args.len(), 5);
        assert_eq!(key_up.args[0].type_mask, 0x04);
        assert_eq!(key_up.args[1].type_mask, 0x08);
        assert_eq!(parsed.iter().find(|v| v.name == "No Popup").unwrap().flags, 0x44);
        assert_eq!(parsed.iter().find(|v| v.name == "Hid NoPopup").unwrap().flags, 0x45);
        let ctx_atom = parsed.iter().find(|v| v.name == "Ctx Atom").unwrap();
        assert_eq!((ctx_atom.args[0].type_mask, ctx_atom.args[0].filter, ctx_atom.args[0].filter_kind), (0x0123, 0x7f, 0x10));
        let mob_act = parsed.iter().find(|v| v.name == "Mob Action").unwrap();
        assert_eq!((mob_act.description.as_str(), mob_act.category.as_str(), mob_act.args.len()), ("Mob test", "IC", 2));
    }

    #[test]
    fn native_reader_512k_buffer_coalesces_large_eruption_bursts() {
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let key = 0x1357_9bdfu32;

        // Build a >64 KiB burst (20 frames of 4 KiB each = ~80 KiB, exceeding the old 32 KiB buffer).
        let payload = vec![0x42u8; 4096];
        let mut burst = Vec::new();
        for _ in 0..20 {
            let enc = runsub_encrypt(&payload, key);
            burst.extend_from_slice(&encode_plain_frame(0x0008, &enc).unwrap());
        }
        let burst_clone = burst.clone();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_nodelay(true).unwrap();
            sock.write_all(&burst_clone).unwrap();
            sock.flush().unwrap();
            // Keep socket open briefly while reader drains.
            let mut hold = [0u8; 1];
            let _ = sock.read(&mut hold);
        });

        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut reader = NativeReader {
            stream: SocketBuf::new(stream, NATIVE_READ_BUF_CAPACITY),
            key,
        };
        assert_eq!(reader.buffer_capacity(), 512 * 1024);

        let first = reader.recv().unwrap();
        assert_eq!(first.kind, 0x0008);
        assert_eq!(first.body.len(), 4096);
        let mut coalesced = 1usize;
        while reader.next_available_kind() == Some(0x0008) {
            let frame = reader.recv().unwrap();
            assert_eq!(frame.body.len(), 4096);
            coalesced += 1;
            if coalesced == 20 {
                break;
            }
        }
        // All 20 frames (80+ KiB) should coalesce cleanly without blocking.
        assert_eq!(coalesced, 20);
        // Once drained, next_available_kind must return None immediately without blocking.
        assert_eq!(reader.next_available_kind(), None);
        drop(reader);
        server.join().unwrap();
    }

    #[test]
    fn wait_next_available_kind_coalesces_delayed_frame_and_exits_fast_on_eof() {
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let key = 0x55aa_1234u32;

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_nodelay(true);
            let f1 = encode_plain_frame(0x0026, &runsub_encrypt(&[1, 2, 3, 4], key)).unwrap();
            let f2 = encode_plain_frame(0x0007, &runsub_encrypt(&[5, 6, 7, 8], key)).unwrap();
            sock.write_all(&f1).unwrap();
            sock.flush().unwrap();
            // Simulate a brief inter-packet gap between 0x0026 and 0x0007.
            thread::sleep(Duration::from_millis(5));
            sock.write_all(&f2).unwrap();
            sock.flush().unwrap();
            // Pause longer than the reader's short timeout, then close for EOF test.
            thread::sleep(Duration::from_millis(30));
            drop(sock);
        });

        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut reader = NativeReader {
            stream: SocketBuf::new(stream, NATIVE_READ_BUF_CAPACITY),
            key,
        };

        let first = reader.recv().unwrap();
        assert_eq!(first.kind, 0x0026);
        assert_eq!(reader.next_available_kind(), None);
        assert_eq!(reader.wait_next_available_kind(Duration::from_millis(80)), Some(0x0007));
        let second = reader.recv().unwrap();
        assert_eq!(second.kind, 0x0007);

        // No more frames within 2ms -> times out cleanly.
        assert_eq!(reader.wait_next_available_kind(Duration::from_millis(2)), None);
        server.join().unwrap();

        // After EOF, wait_next_available_kind returns None immediately without waiting 200ms.
        let t0 = std::time::Instant::now();
        assert_eq!(reader.wait_next_available_kind(Duration::from_millis(200)), None);
        assert!(t0.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn reader_and_writer_rekey_after_cert_stay_in_sync() {
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_key = 0x1234_5678u32;
        let cert_key = "0101234567";
        let expected_new_key = crate::byond_auth::rekey_after_cert(base_key, cert_key);
        assert_ne!(expected_new_key, base_key);

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            // Send S>C 0x0036 (empty body) under old key, then 0x0027 under new key.
            sock.write_all(&encode_plain_frame(0x0036, &[]).unwrap()).unwrap();
            let msg_enc = runsub_encrypt(b"post-rekey\n\0", expected_new_key);
            sock.write_all(&encode_plain_frame(0x0027, &msg_enc).unwrap()).unwrap();
            sock.flush().unwrap();

            // Read C>S frame sent by NativeWriter under the rekeyed key.
            let mut seq_hdr = [0u8; 6];
            sock.read_exact(&mut seq_hdr).unwrap();
            let kind = u16::from_be_bytes([seq_hdr[2], seq_hdr[3]]);
            let len = u16::from_be_bytes([seq_hdr[4], seq_hdr[5]]) as usize;
            let body = read_body(&mut sock, len).unwrap();
            assert_eq!(kind, TOPIC);
            assert_eq!(runsub_decrypt(&body, expected_new_key).unwrap(), b"?ping=1\0");
        });

        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let writer_stream = stream.try_clone().unwrap();
        let mut reader = NativeReader {
            stream: SocketBuf::new(stream, NATIVE_READ_BUF_CAPACITY),
            key: base_key,
        };
        let mut writer = NativeWriter {
            stream: writer_stream,
            key: base_key,
            sequence: 1,
            wide: false,
            tx_buf: Vec::with_capacity(256),
        };

        let cert_ack = reader.recv().unwrap();
        assert_eq!(cert_ack.kind, 0x0036);
        assert!(cert_ack.body.is_empty());

        assert_eq!(reader.rekey_after_cert(cert_key), expected_new_key);
        assert_eq!(writer.rekey_after_cert(cert_key), expected_new_key);
        assert_eq!(reader.key(), expected_new_key);
        assert_eq!(writer.key(), expected_new_key);

        let next = reader.recv().unwrap();
        assert_eq!(next.kind, 0x0027);
        assert_eq!(next.body, b"post-rekey\n\0");

        writer.send_topic("ping=1").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn hub_cert_reply_captures_inline_and_secondary_cert_keys() {
        assert_eq!(
            parse_hub_cert_reply(b"\x0100abcdef;0101234567;meta=1\0").unwrap(),
            (0x00ab_cdef, "0101234567".to_owned())
        );
        assert_eq!(
            parse_hub_cert_reply(b"\x0100abcdef\00101234567;meta=1\0").unwrap(),
            (0x00ab_cdef, "0101234567".to_owned())
        );
        assert_eq!(
            parse_hub_cert_reply(b"\x0100abcdef\0").unwrap(),
            (0x00ab_cdef, String::new())
        );
        assert_eq!(
            parse_hub_cert_reply(b"\x00denied\0").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn request_certificate_with_key_at_exchanges_with_mock_hub() {
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let (kind, _) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_VERSION);
            let hub_key = 0x5160_1689u32;
            let mut hello = [0u8; 20];
            hello[12..16].copy_from_slice(&hub_key.to_le_bytes());
            write_hub_frame(&mut sock, HUB_MSG_HELLO, &hello).unwrap();
            let (kind, _) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_ACK);
            let (kind, body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_CERT_REQUEST);
            let plain = runsub_decrypt(&body, hub_key).unwrap();
            assert_eq!(le_u32(&plain[0..4]), Some(42));
            let resp = b"\x0100fedcba;0101234567\0";
            write_hub_frame(&mut sock, HUB_MSG_RESULT, &runsub_encrypt(resp, hub_key)).unwrap();
        });

        let (cert_id, cert_key) =
            request_certificate_with_key_at(&addr, 42, "pw-hash", Duration::from_secs(2)).unwrap();
        assert_eq!(cert_id, 0x00fe_dcba);
        assert_eq!(cert_key, "0101234567");
        server.join().unwrap();
    }

    #[test]
    fn request_certificate_with_key_at_handles_0x0058_sid_challenge() {
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let expected_sid = crate::byond_auth::hub_client_sid_token().to_owned();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let (kind, _) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_VERSION);
            let hub_key = 0x5160_1689u32;
            let mut hello = [0u8; 20];
            hello[12..16].copy_from_slice(&hub_key.to_le_bytes());
            write_hub_frame(&mut sock, HUB_MSG_HELLO, &hello).unwrap();
            let (kind, _) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_ACK);
            let (kind, first_body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_CERT_REQUEST);

            write_hub_frame(&mut sock, HUB_MSG_SID_CHALLENGE, b"\x00\x01").unwrap();
            let (sid_kind, sid_body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(sid_kind, HUB_MSG_SID_CHALLENGE);
            let sid_plain = runsub_decrypt(&sid_body, hub_key).unwrap();
            assert_eq!(sid_plain, format!("{expected_sid}\0").into_bytes());

            let (resent_kind, resent_body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(resent_kind, HUB_MSG_CERT_REQUEST);
            assert_eq!(resent_body, first_body);

            let resp = b"\x0100deadbe\0";
            write_hub_frame(&mut sock, HUB_MSG_RESULT, &runsub_encrypt(resp, hub_key)).unwrap();
        });

        let (cert_id, cert_key) =
            request_certificate_with_key_at(&addr, 42, "pw-hash", Duration::from_secs(2)).unwrap();
        assert_eq!(cert_id, 0x00de_adbe);
        assert!(cert_key.is_empty());
        server.join().unwrap();
    }

    #[test]
    fn request_certificate_authenticated_at_performs_0x0042_rekey_and_0x001c() {
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let account_key_id = 424242u32;
        let key_secret = 0x1357_2468u32;
        let expected_sid = crate::byond_auth::hub_client_sid_token().to_owned();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let (kind, _) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_VERSION);
            let hub_key = 0x5160_1689u32;
            let mut hello = [0u8; 20];
            hello[12..16].copy_from_slice(&hub_key.to_le_bytes());
            write_hub_frame(&mut sock, HUB_MSG_HELLO, &hello).unwrap();
            let (kind, _) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_ACK);

            // Expect C>H 0x0042 authenticated session handshake.
            let (kind, body42) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_HELLO);
            let plain42 = runsub_decrypt(&body42, hub_key).unwrap();
            let tail_start = plain42.len() - 16;
            let sid_len = le_u32(&plain42[tail_start..tail_start + 4]).unwrap() as usize;
            let got_key_id = le_u32(&plain42[tail_start + 8..tail_start + 12]).unwrap();
            let got_ver = le_u32(&plain42[tail_start + 12..tail_start + 16]).unwrap();
            assert_eq!(got_key_id, account_key_id);
            assert_eq!(got_ver, PROTOCOL_VERSION);
            let sid_start = tail_start - sid_len;
            assert_eq!(&plain42[sid_start..tail_start], format!("{expected_sid}\0").as_bytes());
            let inner = runsub_decrypt(&plain42[..sid_start], key_secret).unwrap();
            assert_eq!(inner.len(), 12);
            let mut new_hub_key = hub_key;
            for chunk in inner.chunks_exact(4) {
                new_hub_key = new_hub_key.wrapping_add(le_u32(chunk).unwrap());
            }

            write_hub_frame(&mut sock, HUB_MSG_ACK, &[]).unwrap();
            write_hub_frame(&mut sock, HUB_MSG_VERSION, &[1, 0, 0, 0, 0, 0, 0, 0]).unwrap();

            // Expect C>H 0x001c encrypted under new_hub_key with ephemeral "03..." session pwd.
            let (kind, body1c) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_CERT_REQUEST);
            let plain1c = runsub_decrypt(&body1c, new_hub_key).unwrap();
            assert_eq!(le_u32(&plain1c[0..4]), Some(account_key_id));
            let pwd = std::str::from_utf8(&plain1c[4..plain1c.len() - 1]).unwrap();
            assert_eq!(pwd.len(), 26);
            assert!(pwd.starts_with("03"));
            assert!(pwd.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

            let resp = b"\x01abcdef01\0";
            write_hub_frame(&mut sock, HUB_MSG_RESULT, &runsub_encrypt(resp, new_hub_key)).unwrap();
        });

        let (cert_id, session_pwd) = request_certificate_authenticated_at(
            &addr,
            account_key_id,
            key_secret,
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(cert_id, 0xabcd_ef01);
        assert_eq!(session_pwd.len(), 26);
        assert!(session_pwd.starts_with("03"));
        server.join().unwrap();

        // Rejected 0x0042 returns PermissionDenied.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = read_hub_frame(&mut sock).unwrap();
            let mut hello = [0u8; 20];
            hello[12..16].copy_from_slice(&0x1122_3344u32.to_le_bytes());
            write_hub_frame(&mut sock, HUB_MSG_HELLO, &hello).unwrap();
            let _ = read_hub_frame(&mut sock).unwrap();
            let (kind, _) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_HELLO);
            write_hub_frame(&mut sock, HUB_MSG_VERSION, &[0, 0, 1, 0, 0, 0, 0, 0]).unwrap();
        });
        let err = request_certificate_authenticated_at(
            &addr,
            account_key_id,
            key_secret,
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        server.join().unwrap();
    }
}
