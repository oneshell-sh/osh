//! Binary IPC wire protocol between the `osh mcp` reactor and per-slot workers.

use osh_core::Fd;
use osh_sys::{FdIo, UnixWorld};

pub(super) const OP_EXEC: u8 = 1;
pub(super) const OP_SNAPSHOT: u8 = 2;
pub(super) const OP_RESTORE: u8 = 3;
pub(super) const OP_STATE: u8 = 4;
pub(super) const OP_SNAPSHOTS: u8 = 5;
pub(super) const OP_RESET: u8 = 6;
pub(super) const OP_SPAWN_BG: u8 = 7;
/// Internal reactor-to-worker barrier that drains a late `SIGUSR2` before the next turn.
pub(super) const OP_DRAIN_CANCEL: u8 = 8;

pub(super) const RESP_RESULT: u8 = 0;
pub(super) const RESP_CANCELLED: u8 = 1;
pub(super) const RESP_BG_SPAWNED: u8 = 2;

const RESP_HEADER_LEN: usize = 6;
const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;
const READ_CHUNK: usize = 32 * 1024;

/// Owned execution arguments sent across the reactor/worker pipe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OwnedExecArgs {
    pub(super) command: String,
    pub(super) stdin: Option<String>,
    pub(super) max_output: Option<u64>,
    pub(super) timeout_ms: Option<u64>,
    pub(super) truncate: Option<String>,
    pub(super) cwd: Option<String>,
    pub(super) env: Option<Vec<(String, String)>>,
}

/// Decoded response frame from a worker process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WorkerResp {
    pub(super) kind: u8,
    pub(super) is_error: bool,
    pub(super) payload: Vec<u8>,
}

/// Owned decoded request frame read by a worker process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WorkerReq {
    Exec(OwnedExecArgs),
    Snapshot {
        name: String,
    },
    Restore {
        name: String,
    },
    State {
        include_env: bool,
    },
    Snapshots,
    Reset,
    SpawnBg {
        job_id: u64,
        job_dir: String,
        args: OwnedExecArgs,
    },
    DrainCancel,
}

fn push_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(v) => {
            out.push(1);
            push_str(out, v);
        }
        None => out.push(0),
    }
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.extend_from_slice(&(u32::try_from(bytes.len()).unwrap_or(u32::MAX)).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn push_opt_u64(out: &mut Vec<u8>, v: Option<u64>) {
    match v {
        Some(n) => {
            out.push(1);
            out.extend_from_slice(&n.to_le_bytes());
        }
        None => out.push(0),
    }
}

fn push_exec_args(out: &mut Vec<u8>, args: &OwnedExecArgs) {
    push_str(out, &args.command);
    push_opt_str(out, args.stdin.as_deref());
    push_opt_u64(out, args.max_output);
    push_opt_u64(out, args.timeout_ms);
    push_opt_str(out, args.truncate.as_deref());
    push_opt_str(out, args.cwd.as_deref());
    match args.env.as_deref() {
        Some(entries) => {
            out.push(1);
            out.extend_from_slice(
                &(u32::try_from(entries.len()).unwrap_or(u32::MAX)).to_le_bytes(),
            );
            for (k, v) in entries {
                push_str(out, k);
                push_str(out, v);
            }
        }
        None => out.push(0),
    }
}

/// Encodes a worker request into `[u32_le body_len][u8 op][fields...]`.
pub(super) fn encode_req(req: &WorkerReq) -> Vec<u8> {
    let mut body = Vec::with_capacity(64);
    match req {
        WorkerReq::Exec(args) => {
            body.push(OP_EXEC);
            push_exec_args(&mut body, args);
        }
        WorkerReq::Snapshot { name } => {
            body.push(OP_SNAPSHOT);
            push_str(&mut body, name);
        }
        WorkerReq::Restore { name } => {
            body.push(OP_RESTORE);
            push_str(&mut body, name);
        }
        WorkerReq::State { include_env } => {
            body.push(OP_STATE);
            body.push(u8::from(*include_env));
        }
        WorkerReq::Snapshots => body.push(OP_SNAPSHOTS),
        WorkerReq::Reset => body.push(OP_RESET),
        WorkerReq::SpawnBg {
            job_id,
            job_dir,
            args,
        } => {
            body.push(OP_SPAWN_BG);
            body.extend_from_slice(&job_id.to_le_bytes());
            push_str(&mut body, job_dir);
            push_exec_args(&mut body, args);
        }
        WorkerReq::DrainCancel => body.push(OP_DRAIN_CANCEL),
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(u32::try_from(body.len()).unwrap_or(u32::MAX)).to_le_bytes());
    frame.extend_from_slice(&body);
    frame
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| "ipc overflow".to_owned())?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| "ipc truncated".to_owned())?;
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, String> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn string(&mut self) -> Result<String, String> {
        let len = self.u32()? as usize;
        let b = self.take(len)?;
        std::str::from_utf8(b)
            .map(ToOwned::to_owned)
            .map_err(|_| "ipc invalid utf8".to_owned())
    }

    fn opt_str(&mut self) -> Result<Option<String>, String> {
        match self.u8()? {
            0 => Ok(None),
            1 => self.string().map(Some),
            _ => Err("ipc invalid opt_str tag".to_owned()),
        }
    }

    fn opt_u64(&mut self) -> Result<Option<u64>, String> {
        match self.u8()? {
            0 => Ok(None),
            1 => self.u64().map(Some),
            _ => Err("ipc invalid opt_u64 tag".to_owned()),
        }
    }

    fn exec_args(&mut self) -> Result<OwnedExecArgs, String> {
        let command = self.string()?;
        let stdin = self.opt_str()?;
        let max_output = self.opt_u64()?;
        let timeout_ms = self.opt_u64()?;
        let truncate = self.opt_str()?;
        let cwd = self.opt_str()?;
        let env = match self.u8()? {
            0 => None,
            1 => {
                let count = self.u32()? as usize;
                let mut entries = Vec::with_capacity(count.min(256));
                for _ in 0..count {
                    entries.push((self.string()?, self.string()?));
                }
                Some(entries)
            }
            _ => return Err("ipc invalid env tag".to_owned()),
        };
        Ok(OwnedExecArgs {
            command,
            stdin,
            max_output,
            timeout_ms,
            truncate,
            cwd,
            env,
        })
    }
}

/// Decodes a request body (after the 4-byte `body_len` prefix).
pub(super) fn decode_req_body(body: &[u8]) -> Result<WorkerReq, String> {
    let mut c = Cursor {
        bytes: body,
        pos: 0,
    };
    let op = c.u8()?;
    let req = match op {
        OP_EXEC => WorkerReq::Exec(c.exec_args()?),
        OP_SNAPSHOT => WorkerReq::Snapshot { name: c.string()? },
        OP_RESTORE => WorkerReq::Restore { name: c.string()? },
        OP_STATE => WorkerReq::State {
            include_env: c.u8()? != 0,
        },
        OP_SNAPSHOTS => WorkerReq::Snapshots,
        OP_RESET => WorkerReq::Reset,
        OP_SPAWN_BG => WorkerReq::SpawnBg {
            job_id: c.u64()?,
            job_dir: c.string()?,
            args: c.exec_args()?,
        },
        OP_DRAIN_CANCEL => WorkerReq::DrainCancel,
        _ => return Err(format!("ipc unknown op: {op}")),
    };
    if c.pos != body.len() {
        return Err("ipc trailing bytes".to_owned());
    }
    Ok(req)
}

/// Writes a full response frame `[u8 kind][u8 is_error][u32_le payload_len][payload...]`.
pub(super) fn write_resp_frame(
    world: &mut UnixWorld,
    fd: Fd,
    kind: u8,
    is_error: bool,
    payload: &[u8],
) -> Result<(), String> {
    let mut header = [0u8; RESP_HEADER_LEN];
    header[0] = kind;
    header[1] = u8::from(is_error);
    header[2..6].copy_from_slice(&(u32::try_from(payload.len()).unwrap_or(u32::MAX)).to_le_bytes());
    crate::agent_exec::write_all_raw(world, fd, &header)?;
    if !payload.is_empty() {
        crate::agent_exec::write_all_raw(world, fd, payload)?;
    }
    Ok(())
}

/// Reads one full request frame from `fd`, returning `Ok(None)` on clean EOF.
pub(super) fn read_req_frame(world: &mut UnixWorld, fd: Fd) -> Result<Option<WorkerReq>, String> {
    let mut len_buf = [0u8; 4];
    let mut got = 0usize;
    while got < 4 {
        match world.read_fd(fd, &mut len_buf[got..]) {
            Ok(0) => {
                if got == 0 {
                    return Ok(None);
                }
                return Err("ipc truncated request header".to_owned());
            }
            Ok(n) => got += n,
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(format!("ipc read header: {}", e.reason())),
        }
    }
    let body_len = u32::from_le_bytes(len_buf) as usize;
    if body_len == 0 || body_len > MAX_FRAME_LEN {
        return Err(format!("ipc invalid request length: {body_len}"));
    }
    let mut body = vec![0u8; body_len];
    let mut read = 0usize;
    while read < body_len {
        match world.read_fd(fd, &mut body[read..]) {
            Ok(0) => return Err("ipc truncated request body".to_owned()),
            Ok(n) => read += n,
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(format!("ipc read body: {}", e.reason())),
        }
    }
    decode_req_body(&body).map(Some)
}

/// Non-blocking accumulator for worker response frames on the reactor side.
pub(super) struct RespReader {
    buf: Vec<u8>,
}

impl RespReader {
    pub(super) fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4096),
        }
    }

    /// Reads any immediately available bytes from non-blocking `fd`.
    /// Returns `Err(())` on EOF or fatal pipe error (worker crashed).
    pub(super) fn poll_read(&mut self, world: &mut UnixWorld, fd: Fd) -> Result<(), ()> {
        let mut chunk = [0u8; READ_CHUNK];
        loop {
            match world.read_fd(fd, &mut chunk) {
                Ok(0) => return Err(()),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.is_interrupted() => continue,
                Err(e) if e.is_would_block() => return Ok(()),
                Err(_) => return Err(()),
            }
        }
    }

    /// Extracts the next complete response frame from the buffer, if available.
    pub(super) fn try_pop(&mut self) -> Result<Option<WorkerResp>, ()> {
        if self.buf.len() < RESP_HEADER_LEN {
            return Ok(None);
        }
        let kind = self.buf[0];
        let is_error = self.buf[1] != 0;
        let payload_len =
            u32::from_le_bytes([self.buf[2], self.buf[3], self.buf[4], self.buf[5]]) as usize;
        if payload_len > MAX_FRAME_LEN {
            return Err(());
        }
        let total = RESP_HEADER_LEN.checked_add(payload_len).ok_or(())?;
        if self.buf.len() < total {
            return Ok(None);
        }
        let payload = self.buf[RESP_HEADER_LEN..total].to_vec();
        if total == self.buf.len() {
            self.buf.clear();
        } else {
            self.buf.drain(..total);
        }
        Ok(Some(WorkerResp {
            kind,
            is_error,
            payload,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_roundtrip_all_request_variants() {
        let exec_args = OwnedExecArgs {
            command: "echo hi".to_owned(),
            stdin: Some("in\n".to_owned()),
            max_output: Some(128),
            timeout_ms: Some(500),
            truncate: Some("tail".to_owned()),
            cwd: Some("/tmp".to_owned()),
            env: Some(vec![("K".to_owned(), "V".to_owned())]),
        };
        let cases = [
            WorkerReq::Exec(exec_args.clone()),
            WorkerReq::Snapshot {
                name: "s1".to_owned(),
            },
            WorkerReq::Restore {
                name: "s1".to_owned(),
            },
            WorkerReq::State { include_env: true },
            WorkerReq::Snapshots,
            WorkerReq::Reset,
            WorkerReq::SpawnBg {
                job_id: 7,
                job_dir: "/tmp/osh-mcp-1".to_owned(),
                args: exec_args,
            },
            WorkerReq::DrainCancel,
        ];
        for case in cases {
            let encoded = encode_req(&case);
            let body_len =
                u32::from_le_bytes([encoded[0], encoded[1], encoded[2], encoded[3]]) as usize;
            assert_eq!(body_len, encoded.len() - 4);
            let decoded = decode_req_body(&encoded[4..]).expect("decode");
            assert_eq!(decoded, case);
        }
    }
}
