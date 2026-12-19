//! SMB1, the `NT LM 0.12` dialect: what Windows 98 and XP speak (M23
//! step 8, doc 24 §2.3). Same shares, same filesystem layer
//! (`crate::fs`) and same transport as the SMB2/3 server; a connection
//! whose NEGOTIATE offers no SMB2 dialect is served here from then on.
//!
//! - Logins are accepted whatever the name and password: the transport
//!   is the security boundary (doc 24 §2.1), and these clients log in
//!   with the Windows user they run as. No extended security, no
//!   signing, so neither client asks for anything.
//! - NT status codes for a client that sets `FLAGS2_NT_STATUS` (XP), DOS
//!   error classes otherwise (Windows 98).
//! - Unicode names when the client sets `FLAGS2_UNICODE` (XP); otherwise
//!   the names are bytes read as Latin-1 (ASCII names are exact).
//! - The NT commands (NT_CREATE_ANDX, READ_ANDX / WRITE_ANDX, TRANS2's
//!   FIND / QUERY / SET, NT_TRANSACT's change notification and security
//!   descriptor) and the core ones 98 still sends (OPEN_ANDX, READ, WRITE,
//!   SEEK, QUERY_INFORMATION, DELETE, RENAME, directories).
//! - `IPC$`: the srvsvc / wkssvc pipes through `crate::rpc`, and RAP's
//!   NetShareEnum on `\PIPE\LANMAN` (98's Network Neighborhood).

use crate::conn::{changes, list, read_at, snapshot, volume_serial, write_all_at, write_frame, Out, Snap};
use crate::fs::{self as hostfs, Entry, Info};
use crate::status::*;
use crate::wire::{from_utf16, slice, u16_at, u32_at, u64_at, utf16, W};
use crate::Config;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::Duration;

const CREATE_DIRECTORY: u8 = 0x00;
const DELETE_DIRECTORY: u8 = 0x01;
const CLOSE: u8 = 0x04;
const FLUSH: u8 = 0x05;
const DELETE: u8 = 0x06;
const RENAME: u8 = 0x07;
const QUERY_INFORMATION: u8 = 0x08;
const SET_INFORMATION: u8 = 0x09;
const READ: u8 = 0x0a;
const WRITE: u8 = 0x0b;
const CHECK_DIRECTORY: u8 = 0x10;
const SEEK: u8 = 0x12;
const LOCKING_ANDX: u8 = 0x24;
const TRANSACTION: u8 = 0x25;
const TRANSACTION_SECONDARY: u8 = 0x26;
const ECHO: u8 = 0x2b;
const OPEN_ANDX: u8 = 0x2d;
const READ_ANDX: u8 = 0x2e;
const WRITE_ANDX: u8 = 0x2f;
const TRANSACTION2: u8 = 0x32;
const TRANSACTION2_SECONDARY: u8 = 0x33;
const FIND_CLOSE2: u8 = 0x34;
const TREE_DISCONNECT: u8 = 0x71;
const NEGOTIATE: u8 = 0x72;
const SESSION_SETUP_ANDX: u8 = 0x73;
const LOGOFF_ANDX: u8 = 0x74;
const TREE_CONNECT_ANDX: u8 = 0x75;
const QUERY_INFORMATION_DISK: u8 = 0x80;
const NT_TRANSACT: u8 = 0xa0;
const NT_TRANSACT_SECONDARY: u8 = 0xa1;
const NT_CREATE_ANDX: u8 = 0xa2;
const NT_CANCEL: u8 = 0xa4;
const NT_RENAME: u8 = 0xa5;

const FLAGS2_LONG_NAMES: u16 = 0x0001;
const FLAGS2_NT_STATUS: u16 = 0x4000;
const FLAGS2_UNICODE: u16 = 0x8000;

const CAP_UNICODE: u32 = 0x0004;
const CAP_LARGE_FILES: u32 = 0x0008;
const CAP_NT_SMBS: u32 = 0x0010;
const CAP_RPC_REMOTE_APIS: u32 = 0x0020;
const CAP_STATUS32: u32 = 0x0040;
const CAP_NT_FIND: u32 = 0x0200;
const CAP_LARGE_READX: u32 = 0x4000;
const CAP_LARGE_WRITEX: u32 = 0x8000;

/// What the server tells the client its own buffer is (Samba's and
/// Windows' figure); READ_ANDX / WRITE_ANDX go past it with LARGE_*X.
const SERVER_MAX_BUFFER: u32 = 16644;
const MAX_IO: usize = 128 * 1024;
/// Opens, searches and watches one connection may hold.
const MAX_OPENS: usize = 512;
const MAX_SEARCHES: usize = 256;
const MAX_WATCHES: usize = 128;
/// A transaction's reassembled parameters and data, at most.
const MAX_TRANS: usize = 1 << 20;
/// Transactions one connection may leave waiting for their secondaries,
/// and the bytes they may hold together: a guest that never completes
/// them cannot grow the player's memory without end.
const MAX_PARTIALS: usize = 16;
const MAX_PARTIAL_BYTES: usize = 4 << 20;
/// A handler's answer that sends nothing (NT_CANCEL, a pending
/// notification, an oplock release).
const NO_REPLY: u32 = 0xffff_fffe;

const WRITE_ACCESS: u32 = 0x0000_0002 | 0x0000_0004 | 0x0000_0010 | 0x0000_0100 | 0x0001_0000 | 0x4000_0000 | 0x1000_0000;
const ATTR_SYSTEM: u32 = 0x04;

/// Whether this NEGOTIATE is an SMB1-only client's: `NT LM 0.12`
/// offered and no SMB2 dialect (those are answered by the SMB2 server).
pub fn wants(msg: &[u8]) -> bool {
    if msg.get(4) != Some(&NEGOTIATE) {
        return false;
    }
    let d = dialects(msg);
    d.iter().any(|d| *d == b"NT LM 0.12") && !d.iter().any(|d| d.starts_with(b"SMB 2."))
}

fn dialects(msg: &[u8]) -> Vec<&[u8]> {
    let Some(b) = block(msg, 32) else { return Vec::new() };
    b.bytes.split(|&c| c == 0).filter_map(|d| d.strip_prefix(&[2u8][..])).collect()
}

/// One command's parameter block: its words and bytes, and where the
/// bytes start in the message (strings align on that).
struct Block<'a> {
    words: &'a [u8],
    bytes: &'a [u8],
    bytes_at: usize,
}

fn block(msg: &[u8], at: usize) -> Option<Block<'_>> {
    let wc = *msg.get(at)? as usize;
    let words = slice(msg, at + 1, wc * 2)?;
    let bc_at = at + 1 + wc * 2;
    let bc = u16_at(msg, bc_at) as usize;
    slice(msg, bc_at, 2)?;
    // some clients send a byte count past the frame's end; take what is there
    let bytes = msg.get(bc_at + 2..(bc_at + 2 + bc).min(msg.len())).unwrap_or(&[]);
    Some(Block { words, bytes, bytes_at: bc_at + 2 })
}

/// A handler's answer: words (an AndX command's start with four bytes
/// the chain fills in), bytes, and a warning status (BUFFER_OVERFLOW).
struct Resp {
    words: Vec<u8>,
    bytes: Vec<u8>,
    status: u32,
}

fn resp(words: Vec<u8>, bytes: Vec<u8>) -> Result<Resp, u32> {
    Ok(Resp { words, bytes, status: STATUS_SUCCESS })
}

fn empty() -> Result<Resp, u32> {
    resp(Vec::new(), Vec::new())
}

fn andx() -> W {
    let mut w = W::new();
    w.u8(0xff).u8(0).u16(0);
    w
}

fn is_andx(cmd: u8) -> bool {
    matches!(cmd, SESSION_SETUP_ANDX | TREE_CONNECT_ANDX | LOGOFF_ANDX | OPEN_ANDX | READ_ANDX | WRITE_ANDX | NT_CREATE_ANDX | LOCKING_ANDX)
}

/// An NT status as the DOS error class and code a client without
/// FLAGS2_NT_STATUS reads.
fn dos_error(status: u32) -> (u8, u16) {
    const ERRDOS: u8 = 1;
    const ERRSRV: u8 = 2;
    const ERRHRD: u8 = 3;
    match status {
        STATUS_SUCCESS => (0, 0),
        STATUS_NO_SUCH_FILE | STATUS_OBJECT_NAME_NOT_FOUND => (ERRDOS, 2),
        STATUS_OBJECT_PATH_NOT_FOUND | STATUS_NOT_A_DIRECTORY => (ERRDOS, 3),
        STATUS_INSUFFICIENT_RESOURCES => (ERRDOS, 4),
        STATUS_ACCESS_DENIED | STATUS_FILE_IS_A_DIRECTORY | STATUS_MEDIA_WRITE_PROTECTED => (ERRDOS, 5),
        STATUS_FILE_CLOSED => (ERRDOS, 6),
        STATUS_NO_MORE_FILES => (ERRDOS, 18),
        STATUS_OBJECT_NAME_COLLISION => (ERRDOS, 80),
        STATUS_INVALID_PARAMETER => (ERRDOS, 87),
        STATUS_OBJECT_NAME_INVALID => (ERRDOS, 123),
        STATUS_INVALID_INFO_CLASS => (ERRDOS, 124),
        STATUS_DIRECTORY_NOT_EMPTY => (ERRDOS, 145),
        STATUS_BUFFER_OVERFLOW | STATUS_BUFFER_TOO_SMALL => (ERRDOS, 234),
        STATUS_BAD_NETWORK_NAME | STATUS_NETWORK_NAME_DELETED => (ERRSRV, 6),
        STATUS_LOGON_FAILURE => (ERRSRV, 2),
        STATUS_NOT_SUPPORTED | STATUS_INVALID_DEVICE_REQUEST => (ERRSRV, 0xffff),
        STATUS_DISK_FULL => (ERRHRD, 39),
        _ => (ERRSRV, 1),
    }
}

/// A reply header for the request header `req`: the same command, IDs
/// and string flags, the status as the client reads it.
fn header(req: &[u8], cmd: u8, status: u32) -> Vec<u8> {
    let mut h = req[..32].to_vec();
    h[4] = cmd;
    let flags2 = u16_at(req, 10);
    if flags2 & FLAGS2_NT_STATUS != 0 {
        h[5..9].copy_from_slice(&status.to_le_bytes());
    } else {
        let (class, code) = dos_error(status);
        h[5] = class;
        h[6] = 0;
        h[7..9].copy_from_slice(&code.to_le_bytes());
    }
    // reply, case-insensitive, canonical names
    h[9] = 0x80 | 0x08 | 0x10;
    let f2 = FLAGS2_LONG_NAMES | (flags2 & (FLAGS2_NT_STATUS | FLAGS2_UNICODE));
    h[10..12].copy_from_slice(&f2.to_le_bytes());
    // no signature
    h[14..22].fill(0);
    h
}

fn put_block(out: &mut Vec<u8>, words: &[u8], bytes: &[u8]) {
    out.push((words.len() / 2) as u8);
    out.extend_from_slice(words);
    out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// The bytes of a string; Unicode ones aligned on the message (`at` is
/// where `out` starts in it) unless `noalign`.
fn put_str(out: &mut Vec<u8>, at: usize, s: &str, unicode: bool, noalign: bool) {
    if unicode {
        if !noalign && (at + out.len()) % 2 == 1 {
            out.push(0);
        }
        out.extend_from_slice(&utf16(s));
        out.extend_from_slice(&[0, 0]);
    } else {
        out.extend(s.chars().map(|c| if (c as u32) < 256 { c as u8 } else { b'_' }));
        out.push(0);
    }
}

/// A NUL-terminated string at `at` of `buf`; Unicode ones aligned to
/// `buf`'s start unless `noalign`. Returns it and where it ends.
fn get_str(buf: &[u8], mut at: usize, unicode: bool, noalign: bool) -> (String, usize) {
    if at >= buf.len() {
        return (String::new(), buf.len());
    }
    if unicode {
        if !noalign && at % 2 == 1 {
            at += 1;
        }
        let mut end = at;
        while end + 1 < buf.len() && (buf[end] != 0 || buf[end + 1] != 0) {
            end += 2;
        }
        (from_utf16(buf.get(at..end).unwrap_or(&[])), (end + 2).min(buf.len()))
    } else {
        let end = buf[at..].iter().position(|&b| b == 0).map_or(buf.len(), |p| at + p);
        (buf[at..end].iter().map(|&b| b as char).collect(), (end + 1).min(buf.len()))
    }
}

fn oem(s: &str) -> Vec<u8> {
    s.chars().map(|c| if (c as u32) < 256 { c as u8 } else { b'_' }).collect()
}

/// FILETIME to seconds since 1970 (UTIME), clamped to 32 bits.
fn utime(ft: u64) -> u32 {
    (ft / 10_000_000).saturating_sub(11_644_473_600).min(u32::MAX as u64) as u32
}

/// FILETIME to DOS's SMB_DATE and SMB_TIME (UTC).
fn dos_datetime(ft: u64) -> (u16, u16) {
    let secs = utime(ft) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // civil from days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    if y < 1980 {
        return (0x21, 0);
    }
    let date = (((y - 1980).min(127) as u16) << 9) | ((m as u16) << 5) | d as u16;
    let time = (((rem / 3600) as u16) << 11) | ((((rem / 60) % 60) as u16) << 5) | ((rem % 60) / 2) as u16;
    (date, time)
}

fn from_dos_datetime(date: u16, time: u16) -> Option<std::time::SystemTime> {
    if date == 0 && time == 0 {
        return None;
    }
    let y = 1980 + (date >> 9) as i64;
    let m = ((date >> 5) & 15) as i64;
    let d = (date & 31) as i64;
    let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + ((time >> 11) as i64) * 3600 + (((time >> 5) & 63) as i64) * 60 + ((time & 31) as i64) * 2;
    (secs >= 0).then(|| std::time::UNIX_EPOCH + Duration::from_secs(secs as u64))
}

struct Open {
    tid: u16,
    share: usize,
    path: PathBuf,
    rel: String,
    is_dir: bool,
    file: Option<File>,
    delete_on_close: bool,
    pipe: Option<crate::rpc::Pipe>,
    /// The core READ / WRITE / SEEK file pointer.
    pos: u64,
}

struct Search {
    tid: u16,
    entries: Vec<Entry>,
    next: usize,
}

/// A transaction waiting for its secondary requests.
struct Partial {
    hdr: Vec<u8>,
    cmd: u8,
    setup: Vec<u8>,
    /// NT_TRANSACT's function.
    func: u16,
    name: String,
    max_param: usize,
    max_data: usize,
    params: Vec<u8>,
    data: Vec<u8>,
    got_params: usize,
    got_data: usize,
}

/// An NT_TRANSACT_NOTIFY_CHANGE waiting for its folder to change.
struct Watch {
    hdr: Vec<u8>,
    fid: u16,
    path: PathBuf,
    tree: bool,
    snap: Snap,
    max_param: usize,
}

pub struct Smb1 {
    cfg: Arc<Config>,
    peer: String,
    out: Out,
    /// The current request's FLAGS2_UNICODE.
    unicode: bool,
    client_max_buffer: usize,
    next_uid: u16,
    trees: HashMap<u16, Option<usize>>,
    next_tid: u16,
    opens: HashMap<u16, Open>,
    next_fid: u16,
    searches: HashMap<u16, Search>,
    next_sid: u16,
    partial: HashMap<u16, Partial>,
    watches: Arc<Mutex<Vec<Watch>>>,
    watcher: bool,
    /// The UID a SESSION_SETUP gave and the TID a TREE_CONNECT gave in
    /// this request's chain: the reply's header carries them, and a
    /// command later in the chain runs in that tree.
    chain_uid: Option<u16>,
    chain_tid: Option<u16>,
}

impl Smb1 {
    pub fn new(cfg: Arc<Config>, peer: String, out: Out) -> Smb1 {
        Smb1 {
            cfg,
            peer,
            out,
            unicode: false,
            client_max_buffer: 4356,
            next_uid: 100,
            trees: HashMap::new(),
            next_tid: 1,
            opens: HashMap::new(),
            next_fid: 1,
            searches: HashMap::new(),
            next_sid: 1,
            partial: HashMap::new(),
            watches: Arc::new(Mutex::new(Vec::new())),
            watcher: false,
            chain_uid: None,
            chain_tid: None,
        }
    }

    fn log(&self, verbose: bool, msg: &str) {
        self.cfg.log(verbose, &format!("[{}] smb1: {}", self.peer, msg));
    }

    /// Every open's pending delete, when the connection ends.
    pub fn close_all(&mut self) {
        self.watches.lock().unwrap().clear();
        for (_, o) in self.opens.drain() {
            finish(&self.cfg, o);
        }
    }

    /// One request, and the replies it gets (none, one, or a long
    /// transaction's several).
    pub fn message(&mut self, msg: &[u8]) -> Vec<Vec<u8>> {
        if msg.len() < 35 || !msg.starts_with(b"\xffSMB") {
            self.log(false, "malformed SMB1 message, dropped");
            return Vec::new();
        }
        self.unicode = u16_at(msg, 10) & FLAGS2_UNICODE != 0;
        self.chain_uid = None;
        self.chain_tid = None;
        let first = msg[4];
        let mut extra: Vec<Vec<u8>> = Vec::new();
        let mut out = header(msg, first, 0);
        let mut status = STATUS_SUCCESS;
        let mut cmd = first;
        let mut at = 32usize;
        // where the previous AndX block's words start in `out`
        let mut prev: Option<usize> = None;
        let mut blocks = 0;
        loop {
            let Some(b) = block(msg, at) else {
                status = STATUS_INVALID_PARAMETER;
                break;
            };
            self.log(true, &format!("command {:#04x}", cmd));
            let r = self.dispatch(cmd, msg, &b, out.len(), &mut extra);
            match r {
                Err(NO_REPLY) => {
                    if blocks == 0 {
                        return extra;
                    }
                    break;
                }
                Err(e) => {
                    status = e;
                    if blocks == 0 {
                        put_block(&mut out, &[], &[]);
                    }
                    break;
                }
                Ok(r) => {
                    if let Some(p) = prev {
                        out[p] = cmd;
                        let here = out.len() as u16;
                        out[p + 2..p + 4].copy_from_slice(&here.to_le_bytes());
                    }
                    if r.status != STATUS_SUCCESS {
                        status = r.status;
                    }
                    let words_at = out.len() + 1;
                    put_block(&mut out, &r.words, &r.bytes);
                    blocks += 1;
                    prev = (is_andx(cmd) && r.words.len() >= 4).then_some(words_at);
                }
            }
            if !is_andx(cmd) || b.words.len() < 4 || b.words[0] == 0xff {
                break;
            }
            let next_at = u16_at(b.words, 2) as usize;
            // forward only, so a chain cannot loop
            if next_at <= at || next_at >= msg.len() {
                break;
            }
            cmd = b.words[0];
            at = next_at;
        }
        let h = header(msg, first, status);
        out[..32].copy_from_slice(&h);
        if let Some(t) = self.chain_tid {
            out[24..26].copy_from_slice(&t.to_le_bytes());
        }
        if let Some(u) = self.chain_uid {
            out[28..30].copy_from_slice(&u.to_le_bytes());
        }
        let mut replies = vec![out];
        replies.append(&mut extra);
        replies
    }

    fn dispatch(&mut self, cmd: u8, msg: &[u8], b: &Block, at: usize, extra: &mut Vec<Vec<u8>>) -> Result<Resp, u32> {
        let tid = self.chain_tid.unwrap_or(u16_at(msg, 24));
        match cmd {
            NEGOTIATE => return self.negotiate(b),
            SESSION_SETUP_ANDX => return self.session_setup(b, at),
            LOGOFF_ANDX => return resp(andx().0, Vec::new()),
            TREE_CONNECT_ANDX => return self.tree_connect(msg, b, at),
            ECHO => {
                let mut w = W::new();
                w.u16(1);
                return resp(w.0, b.bytes.to_vec());
            }
            NT_CANCEL => {
                let mid = u16_at(msg, 30);
                let mut ws = self.watches.lock().unwrap();
                if let Some(i) = ws.iter().position(|w| u16_at(&w.hdr, 30) == mid && w.hdr[24..30] == msg[24..30]) {
                    let w = ws.remove(i);
                    extra.push(nt_trans_frame(&w.hdr, STATUS_CANCELLED, &[], &[]));
                }
                return Err(NO_REPLY);
            }
            _ => {}
        }
        // everything else is inside a tree
        let share = *self.trees.get(&tid).ok_or(STATUS_NETWORK_NAME_DELETED)?;
        match cmd {
            TREE_DISCONNECT => {
                self.trees.remove(&tid);
                let fids: Vec<u16> = self.opens.iter().filter(|(_, o)| o.tid == tid).map(|(f, _)| *f).collect();
                for f in fids {
                    let o = self.opens.remove(&f).unwrap();
                    finish(&self.cfg, o);
                }
                self.searches.retain(|_, s| s.tid != tid);
                empty()
            }
            NT_CREATE_ANDX => self.nt_create(msg, b, tid, share),
            OPEN_ANDX => self.open_andx(msg, b, tid, share),
            CLOSE => {
                let fid = u16_at(b.words, 0);
                self.fid(fid, tid)?;
                let o = self.opens.remove(&fid).unwrap();
                let mut ws = self.watches.lock().unwrap();
                ws.retain(|w| {
                    if w.fid == fid && w.hdr[24..26] == tid.to_le_bytes() {
                        extra.push(nt_trans_frame(&w.hdr, STATUS_NOTIFY_CLEANUP, &[], &[]));
                        false
                    } else {
                        true
                    }
                });
                drop(ws);
                // CLOSE may set the last-write time
                let t = u32_at(b.words, 2);
                if t != 0 && t != u32::MAX && !o.is_dir && o.pipe.is_none() {
                    let mt = filetime::FileTime::from_unix_time(t as i64, 0);
                    let _ = filetime::set_file_mtime(&o.path, mt);
                }
                finish(&self.cfg, o);
                empty()
            }
            FLUSH => empty(),
            READ_ANDX => self.read_andx(msg, b, at, tid),
            WRITE_ANDX => self.write_andx(msg, b, tid),
            READ => self.read_core(b, tid),
            WRITE => self.write_core(b, tid),
            SEEK => {
                let fid = u16_at(b.words, 0);
                let mode = u16_at(b.words, 2);
                let off = u32_at(b.words, 4) as i32 as i64;
                let o = self.fid(fid, tid)?;
                let base = match mode {
                    1 => o.pos as i64,
                    2 => o.file.as_ref().and_then(|f| f.metadata().ok()).map_or(0, |m| m.len() as i64),
                    _ => 0,
                };
                o.pos = (base + off).max(0) as u64;
                let mut w = W::new();
                w.u32(o.pos as u32);
                resp(w.0, Vec::new())
            }
            LOCKING_ANDX => {
                let kind = b.words.get(6).copied().unwrap_or(0);
                let unlocks = u16_at(b.words, 12);
                let locks = u16_at(b.words, 14);
                if kind & 0x02 != 0 && unlocks == 0 && locks == 0 {
                    return Err(NO_REPLY);
                }
                self.fid(u16_at(b.words, 4), tid)?;
                resp(andx().0, Vec::new())
            }
            FIND_CLOSE2 => {
                self.searches.remove(&u16_at(b.words, 0));
                empty()
            }
            TRANSACTION | TRANSACTION2 | NT_TRANSACT => self.trans_primary(cmd, msg, b, tid, share, extra),
            TRANSACTION_SECONDARY | TRANSACTION2_SECONDARY | NT_TRANSACT_SECONDARY => {
                self.trans_secondary(cmd, msg, b, tid, share, extra)
            }
            CREATE_DIRECTORY | DELETE_DIRECTORY | CHECK_DIRECTORY | DELETE | QUERY_INFORMATION | SET_INFORMATION => {
                let share = share.ok_or(STATUS_ACCESS_DENIED)?;
                let (name, _) = get_str(msg, b.bytes_at + 1, self.unicode, false);
                self.core_path(cmd, b, share, &name)
            }
            RENAME | NT_RENAME => {
                let share = share.ok_or(STATUS_ACCESS_DENIED)?;
                let (from, end) = get_str(msg, b.bytes_at + 1, self.unicode, false);
                let (to, _) = get_str(msg, end + 1, self.unicode, false);
                if cmd == NT_RENAME && u16_at(b.words, 2) != 0x0103 {
                    return Err(STATUS_NOT_SUPPORTED);
                }
                self.rename(share, &from, &to)?;
                empty()
            }
            QUERY_INFORMATION_DISK => {
                let share = share.ok_or(STATUS_ACCESS_DENIED)?;
                let (total, avail) = hostfs::space(&self.cfg.shares[share].path);
                // 512-byte blocks, as many to a unit as keep the count in 16 bits
                let mut per = 1u64;
                while total / (512 * per) > 0xffff && per < 0x8000 {
                    per *= 2;
                }
                let unit = 512 * per;
                let mut w = W::new();
                w.u16((total / unit).min(0xffff) as u16).u16(per as u16).u16(512).u16((avail / unit).min(0xffff) as u16).u16(0);
                resp(w.0, Vec::new())
            }
            _ => {
                self.log(false, &format!("command {:#04x} not supported", cmd));
                Err(STATUS_NOT_SUPPORTED)
            }
        }
    }

    fn fid(&mut self, fid: u16, tid: u16) -> Result<&mut Open, u32> {
        match self.opens.get_mut(&fid) {
            Some(o) if o.tid == tid => Ok(o),
            _ => Err(STATUS_FILE_CLOSED),
        }
    }

    // --- login -------------------------------------------------------------

    fn negotiate(&mut self, b: &Block) -> Result<Resp, u32> {
        let names: Vec<&[u8]> = b.bytes.split(|&c| c == 0).filter_map(|d| d.strip_prefix(&[2u8][..])).collect();
        let Some(idx) = names.iter().position(|d| *d == b"NT LM 0.12") else {
            self.log(false, "no NT LM 0.12 among the client's dialects, refused");
            let mut w = W::new();
            w.u16(0xffff);
            return resp(w.0, Vec::new());
        };
        self.log(false, "SMB1 client (NT LM 0.12)");
        let caps = CAP_UNICODE
            | CAP_LARGE_FILES
            | CAP_NT_SMBS
            | CAP_RPC_REMOTE_APIS
            | CAP_STATUS32
            | CAP_NT_FIND
            | CAP_LARGE_READX
            | CAP_LARGE_WRITEX;
        let mut w = W::new();
        // user-level security, encrypted passwords (accepted whatever they are)
        w.u16(idx as u16).u8(0x03).u16(50).u16(1).u32(SERVER_MAX_BUFFER).u32(65536).u32(0).u32(caps);
        w.u64(crate::wire::now()).u16(0).u8(8);
        let mut bytes = crate::wire::random::<8>().to_vec();
        put_str(&mut bytes, 0, "WORKGROUP", self.unicode, true);
        put_str(&mut bytes, 0, &self.cfg.server_name.to_uppercase(), self.unicode, true);
        resp(w.0, bytes)
    }


    fn session_setup(&mut self, b: &Block, at: usize) -> Result<Resp, u32> {
        if b.words.len() == 24 {
            // extended security, which this server never offers
            return Err(STATUS_NOT_SUPPORTED);
        }
        let max = u16_at(b.words, 4) as usize;
        if max >= 1024 {
            self.client_max_buffer = max;
        }
        let uid = self.next_uid;
        self.next_uid = self.next_uid.wrapping_add(1).max(100);
        self.chain_uid = Some(uid);
        self.log(false, &format!("logged in (uid {}, client buffer {})", uid, self.client_max_buffer));
        let mut w = andx();
        w.u16(0);
        let bytes_at = at + 1 + w.len() + 2;
        let mut bytes = Vec::new();
        put_str(&mut bytes, bytes_at, "Unix", self.unicode, false);
        put_str(&mut bytes, bytes_at, "2ksbox", self.unicode, false);
        put_str(&mut bytes, bytes_at, "WORKGROUP", self.unicode, false);
        resp(w.0, bytes)
    }

    fn tree_connect(&mut self, msg: &[u8], b: &Block, at: usize) -> Result<Resp, u32> {
        let flags = u16_at(b.words, 4);
        let pwlen = u16_at(b.words, 6) as usize;
        let (path, _) = get_str(msg, b.bytes_at + pwlen, self.unicode, false);
        let name = path.rsplit('\\').next().unwrap_or("").to_string();
        let share = if name.eq_ignore_ascii_case("IPC$") {
            None
        } else {
            match self.cfg.shares.iter().position(|s| s.name.eq_ignore_ascii_case(&name)) {
                Some(i) => Some(i),
                None => {
                    self.log(false, &format!("tree {:?}: no such share", path));
                    return Err(STATUS_BAD_NETWORK_NAME);
                }
            }
        };
        let tid = self.next_tid;
        self.next_tid = self.next_tid.wrapping_add(1).max(1);
        self.trees.insert(tid, share);
        self.chain_tid = Some(tid);
        self.log(false, &format!("tree {:?} connected (tid {})", path, tid));
        let ro = share.is_some_and(|s| self.cfg.shares[s].read_only);
        let mut w = andx();
        w.u16(0x0001);
        if flags & 0x08 != 0 {
            let rights = if ro { 0x0012_00a9 } else { 0x001f_01ff };
            w.u32(rights).u32(rights);
        }
        let bytes_at = at + 1 + w.len() + 2;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(if share.is_some() { b"A:\0" } else { b"IPC\0" });
        put_str(&mut bytes, bytes_at, if share.is_some() { "NTFS" } else { "" }, self.unicode, false);
        resp(w.0, bytes)
    }

    // --- opening -----------------------------------------------------------

    /// The host path of a share-relative name.
    fn path_of(&self, share: usize, rel: &str) -> Result<PathBuf, u32> {
        hostfs::resolve(&self.cfg.shares[share].path, rel)
    }

    fn new_fid(&mut self) -> Result<u16, u32> {
        if self.opens.len() >= MAX_OPENS {
            return Err(STATUS_INSUFFICIENT_RESOURCES);
        }
        loop {
            let f = self.next_fid;
            self.next_fid = self.next_fid.wrapping_add(1).max(1);
            if f != 0xffff && !self.opens.contains_key(&f) {
                return Ok(f);
            }
        }
    }

    fn open_pipe(&mut self, tid: u16, name: &str) -> Result<u16, u32> {
        let n = name.trim_start_matches('\\');
        let n = n.strip_prefix("PIPE\\").or_else(|| n.strip_prefix("pipe\\")).unwrap_or(n);
        if !crate::rpc::serves(n) {
            self.log(true, &format!("pipe {:?} not served", name));
            return Err(STATUS_OBJECT_NAME_NOT_FOUND);
        }
        let fid = self.new_fid()?;
        self.opens.insert(
            fid,
            Open {
                tid,
                share: usize::MAX,
                path: PathBuf::new(),
                rel: n.to_string(),
                is_dir: false,
                file: None,
                delete_on_close: false,
                pipe: Some(crate::rpc::Pipe::new(n)),
                pos: 0,
            },
        );
        self.log(true, &format!("pipe {:?} opened", n));
        Ok(fid)
    }

    /// An open by NT semantics (`disposition` 0 supersede … 5 overwrite-if,
    /// as SMB2's CREATE): the fid, the action taken (0 superseded, 1
    /// opened, 2 created, 3 overwritten) and the file's information.
    #[allow(clippy::too_many_arguments)]
    fn create(
        &mut self,
        tid: u16,
        share: usize,
        rel: &str,
        access: u32,
        disposition: u32,
        options: u32,
        attrs: u32,
    ) -> Result<(u16, u32, Info), u32> {
        let sh = self.cfg.shares[share].clone();
        let want_dir = options & 0x01 != 0;
        let non_dir = options & 0x40 != 0;
        let delete_on_close = options & 0x1000 != 0;
        if delete_on_close && rel.trim_matches('\\').is_empty() {
            return Err(STATUS_ACCESS_DENIED);
        }
        if sh.read_only && (access & WRITE_ACCESS != 0 || delete_on_close || !matches!(disposition, 1 | 3)) {
            return Err(STATUS_ACCESS_DENIED);
        }
        self.log(true, &format!("create {:?} access {:#x} disposition {} options {:#x}", rel, access, disposition, options));
        let path = self.path_of(share, rel)?;
        let existing = fs::metadata(&path).ok();
        let mut action = 1u32;
        match (disposition, &existing) {
            (1 | 4, None) => return Err(STATUS_OBJECT_NAME_NOT_FOUND),
            (2, Some(_)) => return Err(STATUS_OBJECT_NAME_COLLISION),
            (0..=5, _) => {}
            _ => return Err(STATUS_INVALID_PARAMETER),
        }
        let new_fid = self.new_fid()?;
        if let Some(m) = &existing {
            if want_dir && !m.is_dir() {
                return Err(STATUS_NOT_A_DIRECTORY);
            }
            if non_dir && m.is_dir() {
                return Err(STATUS_FILE_IS_A_DIRECTORY);
            }
            if matches!(disposition, 0 | 4 | 5) {
                if m.is_dir() {
                    return Err(STATUS_FILE_IS_A_DIRECTORY);
                }
                OpenOptions::new().write(true).truncate(true).open(&path).map_err(|e| from_io(&e))?;
                action = if disposition == 0 { 0 } else { 3 };
            }
        } else {
            if want_dir {
                fs::create_dir(&path).map_err(|e| from_io(&e))?;
            } else {
                OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| from_io(&e))?;
            }
            action = 2;
        }
        let meta = fs::metadata(&path).map_err(|e| from_io(&e))?;
        let file = if meta.is_dir() {
            None
        } else {
            let rw = !sh.read_only && (access & WRITE_ACCESS != 0 || access & 0x0200_0000 != 0);
            match OpenOptions::new().read(true).write(rw).open(&path) {
                Ok(f) => Some(f),
                Err(_) if rw && access & 0x0200_0000 != 0 => OpenOptions::new().read(true).open(&path).ok(),
                Err(_) if access & !(0x0010_0080 | 0x0002_0000) == 0 => None,
                Err(e) => return Err(from_io(&e)),
            }
        };
        if action != 1 && attrs & hostfs::ATTR_READONLY != 0 && !meta.is_dir() {
            let mut p = meta.permissions();
            p.set_readonly(true);
            fs::set_permissions(&path, p).map_err(|e| from_io(&e))?;
        }
        let meta = fs::metadata(&path).map_err(|e| from_io(&e))?;
        let leaf = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let info = hostfs::info(&leaf, &meta);
        self.opens.insert(
            new_fid,
            Open {
                tid,
                share,
                path,
                rel: rel.to_string(),
                is_dir: meta.is_dir(),
                file,
                delete_on_close,
                pipe: None,
                pos: 0,
            },
        );
        Ok((new_fid, action, info))
    }

    fn nt_create(&mut self, msg: &[u8], b: &Block, tid: u16, share: Option<usize>) -> Result<Resp, u32> {
        let w = b.words;
        if w.len() < 48 {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let nlen = u16_at(w, 5) as usize;
        let root = u32_at(w, 11) as u16;
        let access = u32_at(w, 15);
        let attrs = u32_at(w, 27);
        let disposition = u32_at(w, 35);
        let options = u32_at(w, 39);
        let mut at = b.bytes_at;
        if self.unicode && at % 2 == 1 {
            at += 1;
        }
        let raw = msg.get(at..(at + nlen).min(msg.len())).unwrap_or(&[]);
        let mut name = if self.unicode { from_utf16(raw) } else { raw.iter().map(|&c| c as char).collect() };
        while name.ends_with('\0') {
            name.pop();
        }
        let Some(share) = share else {
            let fid = self.open_pipe(tid, &name)?;
            let mut r = andx();
            r.u8(0).u16(fid).u32(1).zeros(32).u32(0x80).u64(4096).u64(0).u16(2).u16(0x05ff).u8(0);
            return resp(r.0, Vec::new());
        };
        if root != 0 {
            let base = self.fid(root, tid)?.rel.clone();
            name = format!("{}\\{}", base.trim_end_matches('\\'), name.trim_start_matches('\\'));
        }
        let (fid, action, i) = self.create(tid, share, &name, access, disposition, options, attrs)?;
        let mut r = andx();
        r.u8(0).u16(fid).u32(action);
        r.u64(i.created).u64(i.accessed).u64(i.written).u64(i.changed);
        r.u32(i.attrs).u64(i.alloc).u64(i.size).u16(0).u16(0).u8(i.is_dir as u8);
        resp(r.0, Vec::new())
    }

    /// OPEN_ANDX, Windows 98's open: DOS access and open modes.
    fn open_andx(&mut self, msg: &[u8], b: &Block, tid: u16, share: Option<usize>) -> Result<Resp, u32> {
        let w = b.words;
        let mode = u16_at(w, 6);
        let fattrs = u16_at(w, 10) as u32;
        let open_mode = u16_at(w, 16);
        let (name, _) = get_str(msg, b.bytes_at, self.unicode, false);
        let Some(share) = share else {
            let fid = self.open_pipe(tid, &name)?;
            let mut r = andx();
            r.u16(fid).u16(0).u32(0).u32(0).u16(mode & 7).u16(2).u16(0x05ff).u16(1).zeros(6);
            return resp(r.0, Vec::new());
        };
        let access = match mode & 7 {
            0 | 3 => 0x0012_0089,
            1 => 0x0012_0116,
            _ => 0x0012_019f,
        };
        let path = self.path_of(share, &name)?;
        let exists = fs::metadata(&path).is_ok();
        let disposition = match (exists, open_mode & 3, open_mode & 0x10 != 0) {
            (true, 0, _) => return Err(STATUS_OBJECT_NAME_COLLISION),
            (true, 2, _) => 4,
            (true, _, _) => 1,
            (false, _, true) => 2,
            (false, _, false) => return Err(STATUS_OBJECT_NAME_NOT_FOUND),
        };
        let (fid, action, i) = self.create(tid, share, &name, access, disposition, 0, fattrs)?;
        let mut r = andx();
        r.u16(fid).u16(i.attrs as u16).u32(utime(i.written)).u32(i.size.min(u32::MAX as u64) as u32);
        r.u16(mode & 7).u16(0).u16(0).u16(match action {
            2 => 2,
            3 | 0 => 3,
            _ => 1,
        });
        r.zeros(6);
        resp(r.0, Vec::new())
    }

    // --- reading and writing -----------------------------------------------

    fn pipe_write(&mut self, fid: u16, data: &[u8]) {
        let cfg = self.cfg.clone();
        let ctx = rpc_ctx(&cfg);
        let o = self.opens.get_mut(&fid).unwrap();
        let what = o.pipe.as_mut().unwrap().write(data, &ctx);
        self.log(true, &format!("rpc: {}", what));
    }

    fn pipe_take(&mut self, fid: u16, max: usize) -> (u32, Vec<u8>) {
        let pipe = self.opens.get_mut(&fid).unwrap().pipe.as_mut().unwrap();
        let n = pipe.out.len().min(max);
        let data: Vec<u8> = pipe.out.drain(..n).collect();
        (if pipe.out.is_empty() { STATUS_SUCCESS } else { STATUS_BUFFER_OVERFLOW }, data)
    }

    /// Up to `len` bytes of an open at `off`, or of a pipe's answer.
    fn read_from(&mut self, fid: u16, tid: u16, off: u64, len: usize) -> Result<(u32, Vec<u8>), u32> {
        let o = self.fid(fid, tid)?;
        if o.pipe.is_some() {
            return Ok(self.pipe_take(fid, len));
        }
        let f = o.file.as_ref().ok_or(STATUS_ACCESS_DENIED)?;
        let mut buf = vec![0u8; len];
        let mut got = 0;
        while got < len {
            match read_at(f, &mut buf[got..], off + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) => return Err(from_io(&e)),
            }
        }
        buf.truncate(got);
        Ok((STATUS_SUCCESS, buf))
    }

    fn write_to(&mut self, fid: u16, tid: u16, off: u64, data: &[u8]) -> Result<(), u32> {
        let cfg = self.cfg.clone();
        let o = self.fid(fid, tid)?;
        if o.pipe.is_some() {
            self.pipe_write(fid, data);
            return Ok(());
        }
        if cfg.shares[o.share].read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }
        let f = o.file.as_ref().ok_or(STATUS_ACCESS_DENIED)?;
        write_all_at(f, data, off).map_err(|e| from_io(&e))
    }

    fn read_andx(&mut self, _msg: &[u8], b: &Block, at: usize, tid: u16) -> Result<Resp, u32> {
        let w = b.words;
        let fid = u16_at(w, 4);
        let mut off = u32_at(w, 6) as u64;
        let mut len = u16_at(w, 10) as usize;
        let high = u32_at(w, 14);
        if high != u32::MAX {
            len |= ((high & 0xffff) as usize) << 16;
        }
        if w.len() >= 24 {
            off |= (u32_at(w, 20) as u64) << 32;
        }
        let (status, data) = self.read_from(fid, tid, off, len.min(MAX_IO))?;
        let mut r = andx();
        let bytes_at = at + 1 + 24 + 2;
        let pad = bytes_at % 2;
        r.u16(0).u16(0).u16(0).u16(data.len() as u16).u16((bytes_at + pad) as u16).u16((data.len() >> 16) as u16).zeros(8);
        let mut bytes = vec![0u8; pad];
        bytes.extend_from_slice(&data);
        Ok(Resp { words: r.0, bytes, status })
    }

    fn write_andx(&mut self, msg: &[u8], b: &Block, tid: u16) -> Result<Resp, u32> {
        let w = b.words;
        let fid = u16_at(w, 4);
        let mut off = u32_at(w, 6) as u64;
        let len = u16_at(w, 20) as usize | (u16_at(w, 18) as usize) << 16;
        let doff = u16_at(w, 22) as usize;
        if w.len() >= 28 {
            off |= (u32_at(w, 24) as u64) << 32;
        }
        let data = slice(msg, doff, len).ok_or(STATUS_INVALID_PARAMETER)?;
        self.write_to(fid, tid, off, data)?;
        let mut r = andx();
        r.u16(len as u16).u16(0xffff).u16((len >> 16) as u16).u16(0);
        resp(r.0, Vec::new())
    }

    fn read_core(&mut self, b: &Block, tid: u16) -> Result<Resp, u32> {
        let fid = u16_at(b.words, 0);
        let len = u16_at(b.words, 2) as usize;
        let off = u32_at(b.words, 4) as u64;
        let (_, data) = self.read_from(fid, tid, off, len)?;
        self.fid(fid, tid)?.pos = off + data.len() as u64;
        let mut w = W::new();
        w.u16(data.len() as u16).zeros(8);
        let mut bytes = W::new();
        bytes.u8(1).u16(data.len() as u16).bytes(&data);
        resp(w.0, bytes.0)
    }

    fn write_core(&mut self, b: &Block, tid: u16) -> Result<Resp, u32> {
        let fid = u16_at(b.words, 0);
        let count = u16_at(b.words, 2) as usize;
        let off = u32_at(b.words, 4) as u64;
        let data = slice(b.bytes, 3, count).ok_or(STATUS_INVALID_PARAMETER)?;
        if count == 0 {
            // a zero-length write truncates (or extends) the file there
            let cfg = self.cfg.clone();
            let o = self.fid(fid, tid)?;
            if cfg.shares.get(o.share).is_some_and(|s| s.read_only) {
                return Err(STATUS_MEDIA_WRITE_PROTECTED);
            }
            let f = o.file.as_ref().ok_or(STATUS_ACCESS_DENIED)?;
            f.set_len(off).map_err(|e| from_io(&e))?;
        } else {
            self.write_to(fid, tid, off, data)?;
        }
        self.fid(fid, tid)?.pos = off + count as u64;
        let mut w = W::new();
        w.u16(count as u16);
        resp(w.0, Vec::new())
    }

    // --- core path commands -------------------------------------------------

    fn core_path(&mut self, cmd: u8, b: &Block, share: usize, name: &str) -> Result<Resp, u32> {
        let ro = self.cfg.shares[share].read_only;
        let root = name.trim_matches('\\').is_empty();
        match cmd {
            CREATE_DIRECTORY => {
                if ro {
                    return Err(STATUS_MEDIA_WRITE_PROTECTED);
                }
                fs::create_dir(self.path_of(share, name)?).map_err(|e| from_io(&e))?;
                self.cfg.log(false, &format!("made folder {:?}", name));
                empty()
            }
            DELETE_DIRECTORY => {
                if ro || root {
                    return Err(STATUS_ACCESS_DENIED);
                }
                fs::remove_dir(self.path_of(share, name)?).map_err(|e| from_io(&e))?;
                self.cfg.log(false, &format!("deleted folder {:?}", name));
                empty()
            }
            CHECK_DIRECTORY => {
                if self.path_of(share, name)?.is_dir() {
                    empty()
                } else {
                    Err(STATUS_OBJECT_PATH_NOT_FOUND)
                }
            }
            DELETE => {
                if ro {
                    return Err(STATUS_MEDIA_WRITE_PROTECTED);
                }
                let (dir, pattern) = split_pattern(name);
                if pattern.contains(['*', '?', '<', '>', '"']) {
                    let dpath = self.path_of(share, &dir)?;
                    let mut n = 0;
                    for e in list(&dpath, &dir, &pattern)? {
                        if e.info.is_dir || e.name == "." || e.name == ".." {
                            continue;
                        }
                        fs::remove_file(dpath.join(&e.name)).map_err(|err| from_io(&err))?;
                        n += 1;
                    }
                    if n == 0 {
                        return Err(STATUS_NO_SUCH_FILE);
                    }
                } else {
                    let p = self.path_of(share, name)?;
                    if p.is_dir() {
                        return Err(STATUS_FILE_IS_A_DIRECTORY);
                    }
                    fs::remove_file(&p).map_err(|e| from_io(&e))?;
                }
                self.cfg.log(false, &format!("deleted {:?}", name));
                empty()
            }
            QUERY_INFORMATION => {
                let p = self.path_of(share, name)?;
                let m = fs::metadata(&p).map_err(|e| from_io(&e))?;
                let i = hostfs::info(&leaf(name), &m);
                let mut w = W::new();
                w.u16(i.attrs as u16).u32(utime(i.written)).u32(i.size.min(u32::MAX as u64) as u32).zeros(10);
                resp(w.0, Vec::new())
            }
            SET_INFORMATION => {
                if ro {
                    return Err(STATUS_MEDIA_WRITE_PROTECTED);
                }
                let p = self.path_of(share, name)?;
                let m = fs::metadata(&p).map_err(|e| from_io(&e))?;
                let attrs = u16_at(b.words, 0) as u32;
                let t = u32_at(b.words, 2);
                if !m.is_dir() {
                    set_readonly(&p, attrs & hostfs::ATTR_READONLY != 0)?;
                }
                if t != 0 {
                    filetime::set_file_mtime(&p, filetime::FileTime::from_unix_time(t as i64, 0)).map_err(|e| from_io(&e))?;
                }
                empty()
            }
            _ => Err(STATUS_NOT_SUPPORTED),
        }
    }

    fn rename(&mut self, share: usize, from: &str, to: &str) -> Result<(), u32> {
        if self.cfg.shares[share].read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }
        if from.trim_matches('\\').is_empty() {
            return Err(STATUS_ACCESS_DENIED);
        }
        let src = self.path_of(share, from)?;
        fs::symlink_metadata(&src).map_err(|e| from_io(&e))?;
        let dst = self.path_of(share, to)?;
        let same = fs::canonicalize(&dst).ok() == fs::canonicalize(&src).ok();
        if fs::symlink_metadata(&dst).is_ok() && !same {
            return Err(STATUS_OBJECT_NAME_COLLISION);
        }
        // a case-only rename finds the file itself on a case-insensitive host
        let dst = if same { src.with_file_name(leaf(to)) } else { dst };
        fs::rename(&src, &dst).map_err(|e| from_io(&e))?;
        self.cfg.log(false, &format!("renamed {:?} -> {:?}", from, to));
        for o in self.opens.values_mut() {
            if o.path == src {
                o.path = dst.clone();
                o.rel = to.to_string();
            }
        }
        Ok(())
    }

    // --- transactions -------------------------------------------------------

    fn trans_primary(
        &mut self,
        cmd: u8,
        msg: &[u8],
        b: &Block,
        tid: u16,
        share: Option<usize>,
        extra: &mut Vec<Vec<u8>>,
    ) -> Result<Resp, u32> {
        let w = b.words;
        let (tp, td, mp, md, pc, po, dc, doff, setup, func) = if cmd == NT_TRANSACT {
            if w.len() < 38 {
                return Err(STATUS_INVALID_PARAMETER);
            }
            let sc = w[35] as usize;
            (
                u32_at(w, 3) as usize,
                u32_at(w, 7) as usize,
                u32_at(w, 11) as usize,
                u32_at(w, 15) as usize,
                u32_at(w, 19) as usize,
                u32_at(w, 23) as usize,
                u32_at(w, 27) as usize,
                u32_at(w, 31) as usize,
                w.get(38..38 + sc * 2).unwrap_or(&[]).to_vec(),
                u16_at(w, 36),
            )
        } else {
            if w.len() < 28 {
                return Err(STATUS_INVALID_PARAMETER);
            }
            let sc = w[26] as usize;
            (
                u16_at(w, 0) as usize,
                u16_at(w, 2) as usize,
                u16_at(w, 4) as usize,
                u16_at(w, 6) as usize,
                u16_at(w, 18) as usize,
                u16_at(w, 20) as usize,
                u16_at(w, 22) as usize,
                u16_at(w, 24) as usize,
                w.get(28..28 + sc * 2).unwrap_or(&[]).to_vec(),
                0,
            )
        };
        if tp > MAX_TRANS || td > MAX_TRANS || pc > tp || dc > td {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let mid = u16_at(msg, 30);
        if pc < tp || dc < td {
            // a MID reused replaces its old partial; past the caps, refused
            self.partial.remove(&mid);
            let held: usize = self.partial.values().map(|p| p.params.len() + p.data.len()).sum();
            if self.partial.len() >= MAX_PARTIALS || held + tp + td > MAX_PARTIAL_BYTES {
                self.log(false, "too many unfinished transactions, refused");
                return Err(STATUS_INSUFFICIENT_RESOURCES);
            }
        }
        let name = if cmd == TRANSACTION { get_str(msg, b.bytes_at, self.unicode, false).0 } else { String::new() };
        let mut p = Partial {
            hdr: msg[..32].to_vec(),
            cmd,
            setup,
            func,
            name,
            max_param: mp,
            max_data: md,
            params: vec![0; tp],
            data: vec![0; td],
            got_params: pc,
            got_data: dc,
        };
        p.params[..pc].copy_from_slice(slice(msg, po, pc).ok_or(STATUS_INVALID_PARAMETER)?);
        p.data[..dc].copy_from_slice(slice(msg, doff, dc).ok_or(STATUS_INVALID_PARAMETER)?);
        if pc < tp || dc < td {
            // the rest comes in secondaries; this interim reply asks for them
            self.partial.insert(mid, p);
            return empty();
        }
        extra.extend(self.run_trans(p, tid, share));
        Err(NO_REPLY)
    }

    fn trans_secondary(
        &mut self,
        cmd: u8,
        msg: &[u8],
        b: &Block,
        tid: u16,
        share: Option<usize>,
        extra: &mut Vec<Vec<u8>>,
    ) -> Result<Resp, u32> {
        let w = b.words;
        let mid = u16_at(msg, 30);
        let Some(p) = self.partial.get_mut(&mid) else { return Err(NO_REPLY) };
        let (pc, po, pd, dc, doff, dd) = if cmd == NT_TRANSACT_SECONDARY {
            (
                u32_at(w, 11) as usize,
                u32_at(w, 15) as usize,
                u32_at(w, 19) as usize,
                u32_at(w, 23) as usize,
                u32_at(w, 27) as usize,
                u32_at(w, 31) as usize,
            )
        } else {
            (
                u16_at(w, 4) as usize,
                u16_at(w, 6) as usize,
                u16_at(w, 8) as usize,
                u16_at(w, 10) as usize,
                u16_at(w, 12) as usize,
                u16_at(w, 14) as usize,
            )
        };
        let ok = (|| {
            p.params.get_mut(pd..pd.checked_add(pc)?)?.copy_from_slice(slice(msg, po, pc)?);
            p.data.get_mut(dd..dd.checked_add(dc)?)?.copy_from_slice(slice(msg, doff, dc)?);
            Some(())
        })();
        if ok.is_none() {
            self.partial.remove(&mid);
            return Err(NO_REPLY);
        }
        p.got_params += pc;
        p.got_data += dc;
        if p.got_params >= p.params.len() && p.got_data >= p.data.len() {
            let p = self.partial.remove(&mid).unwrap();
            extra.extend(self.run_trans(p, tid, share));
        }
        Err(NO_REPLY)
    }

    fn run_trans(&mut self, p: Partial, tid: u16, share: Option<usize>) -> Vec<Vec<u8>> {
        let r = match p.cmd {
            TRANSACTION2 => {
                let sub = u16_at(&p.setup, 0);
                self.log(true, &format!("trans2 {:#04x}", sub));
                match share {
                    Some(s) => self.trans2(sub, &p, tid, s),
                    None => Err(STATUS_NOT_SUPPORTED),
                }
            }
            TRANSACTION => self.trans_pipe(&p, tid),
            _ => {
                self.log(true, &format!("nt transact {}", p.func));
                match self.nt_trans(&p, tid) {
                    Err(NO_REPLY) => return Vec::new(),
                    Ok((status, params, data)) => return vec![nt_trans_frame(&p.hdr, status, &params, &data)],
                    Err(e) => Err(e),
                }
            }
        };
        match r {
            Ok((status, params, data)) => self.trans_frames(&p.hdr, p.cmd, status, &params, &data),
            Err(e) => {
                if e != STATUS_NO_SUCH_FILE && e != STATUS_OBJECT_NAME_NOT_FOUND {
                    self.log(true, &format!("transaction failed: {:#010x}", e));
                }
                let mut f = header(&p.hdr, p.cmd, e);
                put_block(&mut f, &[], &[]);
                vec![f]
            }
        }
    }

    /// A TRANSACTION or TRANSACTION2 reply, in as many messages as the
    /// client's buffer needs.
    fn trans_frames(&self, hdr: &[u8], cmd: u8, status: u32, params: &[u8], data: &[u8]) -> Vec<Vec<u8>> {
        let room = self.client_max_buffer.saturating_sub(32 + 1 + 20 + 2 + 8).max(512);
        let mut frames = Vec::new();
        let (mut pd, mut dd) = (0usize, 0usize);
        loop {
            let pc = (params.len() - pd).min(room);
            let dc = (data.len() - dd).min(room - pc);
            let mut out = header(hdr, cmd, status);
            let bytes_at = 32 + 1 + 20 + 2;
            let mut bytes = Vec::new();
            while (bytes_at + bytes.len()) % 4 != 0 {
                bytes.push(0);
            }
            let po = bytes_at + bytes.len();
            bytes.extend_from_slice(&params[pd..pd + pc]);
            while (bytes_at + bytes.len()) % 4 != 0 {
                bytes.push(0);
            }
            let dof = bytes_at + bytes.len();
            bytes.extend_from_slice(&data[dd..dd + dc]);
            let mut w = W::new();
            w.u16(params.len() as u16).u16(data.len() as u16).u16(0);
            w.u16(pc as u16).u16(po as u16).u16(pd as u16);
            w.u16(dc as u16).u16(dof as u16).u16(dd as u16).u8(0).u8(0);
            put_block(&mut out, &w.0, &bytes);
            frames.push(out);
            pd += pc;
            dd += dc;
            if pd >= params.len() && dd >= data.len() {
                break;
            }
        }
        frames
    }

    fn trans2(&mut self, sub: u16, p: &Partial, tid: u16, share: usize) -> Result<(u32, Vec<u8>, Vec<u8>), u32> {
        let prm = &p.params;
        let uni = self.unicode;
        match sub {
            0x01 | 0x02 => self.find(sub == 0x01, prm, p.max_data, tid, share),
            0x03 => {
                let level = u16_at(prm, 0);
                Ok((STATUS_SUCCESS, Vec::new(), self.fs_info(level, share)?))
            }
            0x05 => {
                let level = u16_at(prm, 0);
                let (name, _) = get_str(prm, 6, uni, false);
                let path = self.path_of(share, &name)?;
                if level == 6 {
                    return Ok((STATUS_SUCCESS, vec![0, 0], Vec::new()));
                }
                let m = fs::metadata(&path).map_err(|e| from_io(&e))?;
                let i = hostfs::info(&leaf(&name), &m);
                Ok((STATUS_SUCCESS, vec![0, 0], self.file_info(level, &i, &name, false)?))
            }
            0x07 => {
                let fid = u16_at(prm, 0);
                let level = u16_at(prm, 2);
                let o = self.fid(fid, tid)?;
                let (i, rel, del) = if o.pipe.is_some() {
                    let i = Info {
                        created: 0,
                        accessed: 0,
                        written: 0,
                        changed: 0,
                        size: 0,
                        alloc: 4096,
                        attrs: 0x80,
                        is_dir: false,
                        id: 0,
                        links: 1,
                    };
                    (i, o.rel.clone(), false)
                } else {
                    let m = fs::metadata(&o.path).map_err(|e| from_io(&e))?;
                    (hostfs::info(&leaf(&o.rel), &m), o.rel.clone(), o.delete_on_close)
                };
                Ok((STATUS_SUCCESS, vec![0, 0], self.file_info(level, &i, &rel, del)?))
            }
            0x06 | 0x08 => {
                if self.cfg.shares[share].read_only {
                    return Err(STATUS_MEDIA_WRITE_PROTECTED);
                }
                let (target, level) = if sub == 0x08 {
                    (Err(u16_at(prm, 0)), u16_at(prm, 2))
                } else {
                    let (name, _) = get_str(prm, 6, uni, false);
                    (Ok(name), u16_at(prm, 0))
                };
                self.set_info(target, level, &p.data, tid, share)?;
                Ok((STATUS_SUCCESS, vec![0, 0], Vec::new()))
            }
            0x0d => {
                if self.cfg.shares[share].read_only {
                    return Err(STATUS_MEDIA_WRITE_PROTECTED);
                }
                let (name, _) = get_str(prm, 4, uni, false);
                fs::create_dir(self.path_of(share, &name)?).map_err(|e| from_io(&e))?;
                self.cfg.log(false, &format!("made folder {:?}", name));
                Ok((STATUS_SUCCESS, vec![0, 0], Vec::new()))
            }
            _ => {
                self.log(false, &format!("TRANS2 {:#04x} not supported", sub));
                Err(STATUS_NOT_SUPPORTED)
            }
        }
    }

    /// FIND_FIRST2 / FIND_NEXT2.
    fn find(&mut self, first: bool, prm: &[u8], max_data: usize, tid: u16, share: usize) -> Result<(u32, Vec<u8>, Vec<u8>), u32> {
        let (sid, count, flags, level, resume_name) = if first {
            let attrs = u16_at(prm, 0) as u32;
            let (name, _) = get_str(prm, 12, self.unicode, false);
            let (dir, pattern) = split_pattern(&name);
            let dpath = self.path_of(share, &dir)?;
            if !dpath.is_dir() {
                return Err(STATUS_OBJECT_PATH_NOT_FOUND);
            }
            let entries: Vec<Entry> = list(&dpath, &dir, &pattern)?
                .into_iter()
                .filter(|e| e.info.attrs & (hostfs::ATTR_HIDDEN | ATTR_SYSTEM | hostfs::ATTR_DIRECTORY) & !attrs == 0)
                .collect();
            self.log(true, &format!("find {:?}: {} entries", name, entries.len()));
            if entries.is_empty() {
                return Err(STATUS_NO_SUCH_FILE);
            }
            if self.searches.len() >= MAX_SEARCHES {
                return Err(STATUS_INSUFFICIENT_RESOURCES);
            }
            let mut sid = self.next_sid;
            while sid == 0 || sid == 0xffff || self.searches.contains_key(&sid) {
                sid = sid.wrapping_add(1);
            }
            self.next_sid = sid.wrapping_add(1);
            self.searches.insert(sid, Search { tid, entries, next: 0 });
            (sid, u16_at(prm, 2), u16_at(prm, 4), u16_at(prm, 6), None)
        } else {
            let sid = u16_at(prm, 0);
            let (name, _) = get_str(prm, 12, self.unicode, false);
            (sid, u16_at(prm, 2), u16_at(prm, 10), u16_at(prm, 4), Some(name))
        };
        let uni = self.unicode;
        let s = match self.searches.get_mut(&sid) {
            Some(s) if s.tid == tid => s,
            _ => return Err(STATUS_FILE_CLOSED),
        };
        if let Some(n) = resume_name.filter(|n| flags & 0x08 == 0 && !n.is_empty()) {
            if let Some(i) = s.entries.iter().position(|e| e.name == n) {
                s.next = i + 1;
            }
        }
        let resume = flags & 0x04 != 0;
        let mut data = W::new();
        let mut n = 0usize;
        let mut last = 0usize;
        let mut prev: Option<usize> = None;
        let nt = level >= 0x101;
        while s.next < s.entries.len() && n < count.max(1) as usize {
            let e = &s.entries[s.next];
            let Some(ent) = find_entry(level, e, s.next as u32 + 1, resume, uni) else {
                return Err(STATUS_INVALID_LEVEL);
            };
            let pad = if nt { (8 - data.len() % 8) % 8 } else { 0 };
            if data.len() + pad + ent.len() > max_data {
                break;
            }
            if let Some(pv) = prev {
                data.zeros(pad);
                let at = data.len();
                data.put_u32(pv, (at - pv) as u32);
            }
            last = data.len();
            if nt {
                prev = Some(last);
            }
            data.bytes(&ent);
            s.next += 1;
            n += 1;
        }
        let end = s.next >= s.entries.len();
        if n == 0 && !end {
            return Err(STATUS_BUFFER_OVERFLOW);
        }
        if flags & 0x01 != 0 || (flags & 0x02 != 0 && end) {
            self.searches.remove(&sid);
        }
        let mut params = W::new();
        if first {
            params.u16(sid);
        }
        params.u16(n as u16).u16(end as u16).u16(0).u16(last as u16);
        Ok((STATUS_SUCCESS, params.0, data.0))
    }

    fn fs_info(&self, level: u16, share: usize) -> Result<Vec<u8>, u32> {
        let sh = &self.cfg.shares[share];
        let (total, avail) = hostfs::space(&sh.path);
        let serial = volume_serial(&sh.name);
        let label = sh.name.to_uppercase();
        let mut w = W::new();
        match level {
            1 => {
                w.u32(0).u32(8).u32((total / 4096).min(u32::MAX as u64) as u32).u32((avail / 4096).min(u32::MAX as u64) as u32).u16(512);
            }
            2 => {
                let l = if self.unicode { utf16(&label) } else { oem(&label) };
                w.u32(serial).u8(l.len() as u8).bytes(&l);
            }
            0x102 => {
                let l = utf16(&label);
                w.u64(0).u32(serial).u32(l.len() as u32).u16(0).bytes(&l);
            }
            0x103 => {
                w.u64(total / 4096).u64(avail / 4096).u32(8).u32(512);
            }
            0x104 => {
                w.u32(7).u32(0x10);
            }
            0x105 => {
                let n = utf16("NTFS");
                w.u32(0x0000_0003 | 0x0000_0004).u32(255).u32(n.len() as u32).bytes(&n);
            }
            _ => return Err(STATUS_INVALID_LEVEL),
        }
        Ok(w.0)
    }

    fn file_info(&self, level: u16, i: &Info, rel: &str, delete_pending: bool) -> Result<Vec<u8>, u32> {
        let mut w = W::new();
        let full = format!("\\{}", rel.trim_start_matches('\\'));
        let name = |s: &str| if self.unicode { utf16(s) } else { oem(s) };
        match level {
            1 | 2 => {
                for t in [i.created, i.accessed, i.written] {
                    let (d, tm) = dos_datetime(t);
                    w.u16(d).u16(tm);
                }
                w.u32(i.size.min(u32::MAX as u64) as u32).u32(i.alloc.min(u32::MAX as u64) as u32).u16(i.attrs as u16);
                if level == 2 {
                    w.u32(0);
                }
            }
            3 | 4 => {
                w.u32(4);
            }
            0x101 => i.basic(&mut w),
            0x102 => i.standard(&mut w, delete_pending),
            0x103 => {
                w.u32(0);
            }
            0x104 => {
                let n = name(&full);
                w.u32(n.len() as u32).bytes(&n);
            }
            0x107 => {
                i.basic(&mut w);
                i.standard(&mut w, delete_pending);
                let n = name(&full);
                w.u32(0).u32(n.len() as u32).bytes(&n);
            }
            0x108 => {
                let n = name(&leaf(rel));
                w.u32(n.len() as u32).bytes(&n);
            }
            0x109 => {
                if !i.is_dir {
                    let n = utf16("::$DATA");
                    w.u32(0).u32(n.len() as u32).u64(i.size).u64(i.alloc).bytes(&n);
                }
            }
            0x10b => {
                w.u64(i.size).u16(0).u8(0).u8(0).u8(0).zeros(3);
            }
            _ => {
                self.log(false, &format!("file information level {:#x} not supported", level));
                return Err(STATUS_INVALID_LEVEL);
            }
        }
        Ok(w.0)
    }

    /// SET_PATH_INFORMATION (`Ok(name)`) or SET_FILE_INFORMATION (`Err(fid)`).
    fn set_info(&mut self, target: Result<String, u16>, level: u16, buf: &[u8], tid: u16, share: usize) -> Result<(), u32> {
        let (path, is_dir) = match &target {
            Ok(name) => {
                let p = self.path_of(share, name)?;
                let m = fs::metadata(&p).map_err(|e| from_io(&e))?;
                (p, m.is_dir())
            }
            Err(fid) => {
                let o = self.fid(*fid, tid)?;
                if o.pipe.is_some() {
                    return Ok(());
                }
                (o.path.clone(), o.is_dir)
            }
        };
        match level {
            1 => {
                if let Some(t) = from_dos_datetime(u16_at(buf, 8), u16_at(buf, 10)) {
                    filetime::set_file_mtime(&path, filetime::FileTime::from_system_time(t)).map_err(|e| from_io(&e))?;
                }
            }
            2 => {}
            0x101 | 1004 => {
                let mtime = crate::wire::from_filetime(u64_at(buf, 16));
                let atime = crate::wire::from_filetime(u64_at(buf, 8));
                if mtime.is_some() || atime.is_some() {
                    let m = fs::metadata(&path).map_err(|e| from_io(&e))?;
                    let mt = mtime.map(filetime::FileTime::from_system_time).unwrap_or_else(|| filetime::FileTime::from_last_modification_time(&m));
                    let at = atime.map(filetime::FileTime::from_system_time).unwrap_or_else(|| filetime::FileTime::from_last_access_time(&m));
                    filetime::set_file_times(&path, at, mt).map_err(|e| from_io(&e))?;
                }
                let attrs = u32_at(buf, 32);
                if attrs != 0 && !is_dir {
                    set_readonly(&path, attrs & hostfs::ATTR_READONLY != 0)?;
                }
            }
            0x102 | 1013 => {
                let Err(fid) = target else { return Err(STATUS_INVALID_PARAMETER) };
                let delete = buf.first().copied().unwrap_or(0) != 0;
                let o = self.fid(fid, tid)?;
                if delete && o.rel.trim_matches('\\').is_empty() {
                    return Err(STATUS_ACCESS_DENIED);
                }
                if delete && o.is_dir && fs::read_dir(&o.path).map(|mut d| d.next().is_some()).unwrap_or(false) {
                    return Err(STATUS_DIRECTORY_NOT_EMPTY);
                }
                o.delete_on_close = delete;
            }
            0x103 | 1019 => {}
            0x104 | 1020 => {
                let len = u64_at(buf, 0);
                match &target {
                    Err(fid) => {
                        let o = self.fid(*fid, tid)?;
                        o.file.as_ref().ok_or(STATUS_ACCESS_DENIED)?.set_len(len).map_err(|e| from_io(&e))?;
                    }
                    Ok(_) => {
                        OpenOptions::new().write(true).open(&path).and_then(|f| f.set_len(len)).map_err(|e| from_io(&e))?;
                    }
                }
            }
            _ => {
                self.log(false, &format!("set information level {:#x} not supported", level));
                return Err(STATUS_INVALID_LEVEL);
            }
        }
        Ok(())
    }

    /// TRANSACTION: a named pipe's call (srvsvc / wkssvc), or RAP.
    fn trans_pipe(&mut self, p: &Partial, tid: u16) -> Result<(u32, Vec<u8>, Vec<u8>), u32> {
        if p.name.eq_ignore_ascii_case("\\PIPE\\LANMAN") {
            let (params, data) = self.rap(&p.params, p.max_data);
            return Ok((STATUS_SUCCESS, params, data));
        }
        let func = u16_at(&p.setup, 0);
        let fid = u16_at(&p.setup, 2);
        match func {
            0x26 => {
                if self.fid(fid, tid)?.pipe.is_none() {
                    return Err(STATUS_INVALID_DEVICE_REQUEST);
                }
                self.pipe_write(fid, &p.data);
                let (status, out) = self.pipe_take(fid, p.max_data);
                Ok((status, Vec::new(), out))
            }
            0x23 => {
                let o = self.fid(fid, tid)?;
                let n = o.pipe.as_ref().map_or(0, |pp| pp.out.len()) as u16;
                let mut w = W::new();
                w.u16(n).u16(n).u16(3);
                Ok((STATUS_SUCCESS, w.0, Vec::new()))
            }
            0x21 => Ok((STATUS_SUCCESS, vec![0xff, 0x05], Vec::new())),
            0x01 | 0x53 => Ok((STATUS_SUCCESS, Vec::new(), Vec::new())),
            _ => {
                self.log(false, &format!("TRANSACTION {:?} {:#x} not supported", p.name, func));
                Err(STATUS_NOT_SUPPORTED)
            }
        }
    }

    /// RAP on `\PIPE\LANMAN`: NetShareEnum (Windows 98's view of the
    /// server) and NetServerGetInfo; anything else "not supported".
    fn rap(&self, prm: &[u8], max_data: usize) -> (Vec<u8>, Vec<u8>) {
        const ERROR_NOT_SUPPORTED: u16 = 50;
        const ERROR_INVALID_LEVEL: u16 = 124;
        const ERROR_MORE_DATA: u16 = 234;
        let op = u16_at(prm, 0);
        let (_, e1) = get_str(prm, 2, false, true);
        let (_, e2) = get_str(prm, e1, false, true);
        let level = u16_at(prm, e2);
        let mut params = W::new();
        let mut data = W::new();
        match op {
            0 => {
                if level != 1 {
                    params.u16(ERROR_INVALID_LEVEL).u16(0).u16(0).u16(0);
                    return (params.0, data.0);
                }
                let mut shares: Vec<(String, u16, &str)> = self.cfg.shares.iter().map(|s| (s.name.clone(), 0u16, "")).collect();
                shares.push(("IPC$".into(), 3, "Remote IPC"));
                // as many as fit, entries first, their remarks after them
                let mut n = shares.len();
                let size = |k: usize| k * 20 + shares[..k].iter().map(|s| s.2.len() + 1).sum::<usize>();
                while n > 0 && size(n) > max_data {
                    n -= 1;
                }
                let mut remark_at = n * 20;
                for (name, ty, remark) in &shares[..n] {
                    let mut nm = oem(name);
                    nm.truncate(12);
                    nm.resize(13, 0);
                    data.bytes(&nm).u8(0).u16(*ty).u32(remark_at as u32);
                    remark_at += remark.len() + 1;
                }
                for (_, _, remark) in &shares[..n] {
                    data.bytes(remark.as_bytes()).u8(0);
                }
                let status = if n < shares.len() { ERROR_MORE_DATA } else { 0 };
                params.u16(status).u16(0).u16(n as u16).u16(shares.len() as u16);
            }
            13 => {
                let mut nm = oem(&self.cfg.server_name.to_uppercase());
                nm.truncate(15);
                nm.resize(16, 0);
                match level {
                    0 => {
                        data.bytes(&nm);
                    }
                    1 => {
                        data.bytes(&nm).u8(4).u8(0).u32(0x0000_0003).u32(26).u8(0);
                    }
                    _ => {
                        params.u16(ERROR_INVALID_LEVEL).u16(0).u16(0);
                        return (params.0, data.0);
                    }
                }
                params.u16(0).u16(0).u16(data.len() as u16);
            }
            _ => {
                self.log(true, &format!("RAP call {} not supported", op));
                params.u16(ERROR_NOT_SUPPORTED).u16(0);
            }
        }
        (params.0, data.0)
    }

    /// NT_TRANSACT: change notification, security descriptors.
    fn nt_trans(&mut self, p: &Partial, tid: u16) -> Result<(u32, Vec<u8>, Vec<u8>), u32> {
        match p.func {
            4 => {
                let fid = u16_at(&p.setup, 4);
                let tree = p.setup.get(6).copied().unwrap_or(0) != 0;
                let o = self.fid(fid, tid)?;
                if !o.is_dir {
                    return Err(STATUS_INVALID_PARAMETER);
                }
                let path = o.path.clone();
                let mut ws = self.watches.lock().unwrap();
                if ws.len() >= MAX_WATCHES {
                    return Err(STATUS_INSUFFICIENT_RESOURCES);
                }
                ws.push(Watch { hdr: p.hdr.clone(), fid, snap: snapshot(&path, tree), path, tree, max_param: p.max_param });
                drop(ws);
                self.start_watcher();
                Err(NO_REPLY)
            }
            6 => {
                let fid = u16_at(&p.params, 0);
                let info = u32_at(&p.params, 4);
                let is_dir = self.fid(fid, tid)?.is_dir;
                let sd = hostfs::security_descriptor(info, is_dir);
                let mut params = W::new();
                params.u32(sd.len() as u32);
                if sd.len() > p.max_data {
                    return Ok((STATUS_BUFFER_TOO_SMALL, params.0, Vec::new()));
                }
                Ok((STATUS_SUCCESS, params.0, sd))
            }
            3 => Ok((STATUS_SUCCESS, Vec::new(), Vec::new())),
            f => {
                self.log(true, &format!("NT_TRANSACT {} not supported", f));
                Err(STATUS_NOT_SUPPORTED)
            }
        }
    }

    /// The thread that completes change notifications: once a second it
    /// compares each watched folder with its snapshot. It ends with the
    /// connection (the list it holds weakly goes away).
    fn start_watcher(&mut self) {
        if self.watcher {
            return;
        }
        self.watcher = true;
        let weak: Weak<Mutex<Vec<Watch>>> = Arc::downgrade(&self.watches);
        let out = self.out.clone();
        let _ = thread::Builder::new().name("smb1-notify".into()).spawn(move || loop {
            thread::sleep(Duration::from_millis(1000));
            let Some(ws) = weak.upgrade() else { return };
            let mut done = Vec::new();
            {
                let mut ws = ws.lock().unwrap();
                let mut i = 0;
                while i < ws.len() {
                    let now = snapshot(&ws[i].path, ws[i].tree);
                    if now != ws[i].snap {
                        let w = ws.remove(i);
                        let recs = changes(&w.snap, &now);
                        done.push(if recs.is_empty() || recs.len() > w.max_param {
                            nt_trans_frame(&w.hdr, STATUS_NOTIFY_ENUM_DIR, &[], &[])
                        } else {
                            nt_trans_frame(&w.hdr, STATUS_SUCCESS, &recs, &[])
                        });
                    } else {
                        i += 1;
                    }
                }
            }
            for f in done {
                if write_frame(&mut **out.lock().unwrap(), &f).is_err() {
                    return;
                }
            }
        });
    }
}

const STATUS_INVALID_LEVEL: u32 = 0xC000_0148;

/// An NT_TRANSACT reply in one message; an error with nothing to say
/// has no parameter words.
fn nt_trans_frame(hdr: &[u8], status: u32, params: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = header(hdr, NT_TRANSACT, status);
    if status >> 30 == 3 && params.is_empty() && data.is_empty() {
        put_block(&mut out, &[], &[]);
        return out;
    }
    let bytes_at = 32 + 1 + 36 + 2;
    let mut bytes = Vec::new();
    while (bytes_at + bytes.len()) % 4 != 0 {
        bytes.push(0);
    }
    let po = bytes_at + bytes.len();
    bytes.extend_from_slice(params);
    while (bytes_at + bytes.len()) % 4 != 0 {
        bytes.push(0);
    }
    let dof = bytes_at + bytes.len();
    bytes.extend_from_slice(data);
    let mut w = W::new();
    w.zeros(3).u32(params.len() as u32).u32(data.len() as u32);
    w.u32(params.len() as u32).u32(po as u32).u32(0);
    w.u32(data.len() as u32).u32(dof as u32).u32(0).u8(0);
    put_block(&mut out, &w.0, &bytes);
    out
}

/// One FIND entry in `level`; `None` for a level not produced here.
fn find_entry(level: u16, e: &Entry, index: u32, resume: bool, unicode: bool) -> Option<Vec<u8>> {
    let i = &e.info;
    let name = if unicode { utf16(&e.name) } else { oem(&e.name) };
    let mut w = W::new();
    match level {
        1 | 2 => {
            if resume {
                w.u32(index);
            }
            for t in [i.created, i.accessed, i.written] {
                let (d, tm) = dos_datetime(t);
                w.u16(d).u16(tm);
            }
            w.u32(i.size.min(u32::MAX as u64) as u32).u32(i.alloc.min(u32::MAX as u64) as u32).u16(i.attrs as u16);
            if level == 2 {
                w.u32(0);
            }
            w.u8(name.len().min(255) as u8).bytes(&name);
            if unicode {
                w.u16(0);
            } else {
                w.u8(0);
            }
        }
        0x103 => {
            w.u32(0).u32(index).u32(name.len() as u32).bytes(&name);
        }
        0x101 | 0x102 | 0x104 | 0x105 | 0x106 => {
            w.u32(0).u32(index);
            w.u64(i.created).u64(i.accessed).u64(i.written).u64(i.changed);
            w.u64(i.size).u64(i.alloc).u32(i.attrs).u32(name.len() as u32);
            match level {
                0x102 => {
                    w.u32(0);
                }
                0x104 => {
                    w.u32(0).u8(0).u8(0).zeros(24);
                }
                0x105 => {
                    w.u32(0).u32(0).u64(i.id);
                }
                0x106 => {
                    w.u32(0).u8(0).u8(0).zeros(24).u16(0).u64(i.id);
                }
                _ => {}
            }
            w.bytes(&name);
        }
        _ => return None,
    }
    Some(w.0)
}

/// `\dir\pattern` as the folder and the pattern; DOS's "every file"
/// spellings as `*`.
fn split_pattern(name: &str) -> (String, String) {
    let (dir, pat) = match name.rfind('\\') {
        Some(i) => (&name[..i], &name[i + 1..]),
        None => ("", name),
    };
    let pat = match pat {
        "" | "*.*" | "????????.???" => "*",
        p => p,
    };
    (dir.to_string(), pat.to_string())
}

fn leaf(rel: &str) -> String {
    rel.trim_end_matches('\\').rsplit('\\').next().unwrap_or("").to_string()
}

fn set_readonly(path: &std::path::Path, ro: bool) -> Result<(), u32> {
    let mut p = fs::metadata(path).map_err(|e| from_io(&e))?.permissions();
    if p.readonly() != ro {
        #[allow(clippy::permissions_set_readonly_false)]
        p.set_readonly(ro);
        fs::set_permissions(path, p).map_err(|e| from_io(&e))?;
    }
    Ok(())
}

fn rpc_ctx(cfg: &Config) -> crate::rpc::Ctx<'_> {
    let mut shares: Vec<crate::rpc::ShareDesc> =
        cfg.shares.iter().map(|s| crate::rpc::ShareDesc { name: s.name.clone(), remark: String::new(), ipc: false }).collect();
    shares.push(crate::rpc::ShareDesc { name: "IPC$".into(), remark: "Remote IPC".into(), ipc: true });
    crate::rpc::Ctx { server_name: &cfg.server_name, shares }
}

/// A handle's end: its pending delete happens now.
fn finish(cfg: &Config, o: Open) {
    drop(o.file);
    if o.delete_on_close {
        let r = if o.is_dir { fs::remove_dir(&o.path) } else { fs::remove_file(&o.path) };
        match r {
            Ok(()) => cfg.log(false, &format!("deleted {:?}", o.rel)),
            Err(e) => cfg.log(false, &format!("delete {:?} failed: {}", o.rel, e)),
        }
    }
}
