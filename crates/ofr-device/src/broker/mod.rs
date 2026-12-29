//! 生デバイスの読み込みだけを管理者 / root のプロセスに残す仕組み(**試作**)。
//!
//! 管理者権限で起動された `ofr` は、自分自身を**利用者の権限で**起動し直し、
//! 元のプロセスは「デバイスを開く・読む・外す」だけを引き受ける。解析も
//! ファイルの書き込みも利用者の権限で動くので、出力先にリンクを仕掛けられても、
//! 利用者が元から書ける場所にしか届かない。
//!
//! ```text
//! 管理者 ofr (Server) ──パイプ── 利用者 ofr (Client)
//!   デバイスを開く・読む            解析・表示・ファイルの読み書き
//! ```
//!
//! 管理者側は相手を信用しない。受け取った ID は列挙結果と突き合わせ、起動ディスクと
//! 一覧にないものは断る。ファイルのパスや書き込みの要求は、そもそも受け口がない。

mod protocol;
mod server;
mod spawn;

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::device::{Device, DeviceInfo, Route, clamp_read};
use crate::error::{DeviceError, Result};
use crate::{LockFailure, ScsiOptions};
use protocol::{MAX_READ, Op, Reader, Writer};

pub use server::{Backend, DeviceBackend, serve};
pub use spawn::{CHANNEL_ENV, Split, split};

static CLIENT: OnceLock<Arc<Client>> = OnceLock::new();

/// このプロセスが使う接続。分離していなければ `None`。
pub(crate) fn client() -> Option<Arc<Client>> {
    CLIENT.get().cloned()
}

pub(crate) fn install(client: Client) {
    let _ = CLIENT.set(Arc::new(client));
}

/// 管理者側のプロセスとの接続。要求は 1 つずつ順番に送る。
pub struct Client {
    stream: Mutex<Stream>,
}

/// 受信側と送信側。
type Stream = (Box<dyn Read + Send>, Box<dyn Write + Send>);

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

impl Client {
    /// 受信用と送信用のパイプから作る。
    pub fn new(input: impl Read + Send + 'static, output: impl Write + Send + 'static) -> Self {
        Self {
            stream: Mutex::new((Box::new(input), Box::new(output))),
        }
    }

    fn call(&self, request: &[u8]) -> Result<Vec<u8>> {
        let mut stream = self.stream.lock().expect("broker poisoned");
        let len = exchange(&mut stream, request)?;
        let mut body = vec![0; len];
        stream.0.read_exact(&mut body).map_err(lost)?;
        Ok(body)
    }

    /// 応答を `buf` へ直接受け取る。
    fn read(&self, request: &[u8], buf: &mut [u8]) -> Result<usize> {
        let mut stream = self.stream.lock().expect("broker poisoned");
        let len = exchange(&mut stream, request)?;
        if len > buf.len() {
            return Err(lost(io::ErrorKind::InvalidData.into()));
        }
        stream.0.read_exact(&mut buf[..len]).map_err(lost)?;
        Ok(len)
    }

    /// デバイスを開いてもらう。`timeout` は (制限時間, 見捨てる上限)。
    pub fn open(
        self: &Arc<Self>,
        id: &str,
        timeout: Option<(Duration, u32)>,
        scsi: Option<ScsiOptions>,
    ) -> Result<RemoteDevice> {
        let mut w = Writer::request(Op::Open);
        w.str(id);
        w.timeout(timeout);
        w.scsi(scsi);
        let body = self.call(&w.finish())?;
        let mut r = Reader::new(&body);
        let parsed = (|| {
            Ok(RemoteDevice {
                client: Arc::clone(self),
                handle: r.u32()?,
                len: r.u64()?,
                has_alternate: r.bool()?,
                info: r.info()?,
            })
        })();
        parsed.map_err(lost)
    }

    pub(crate) fn unmount(self: &Arc<Self>, id: &str) -> Result<(RemoteHold, Vec<LockFailure>)> {
        let mut w = Writer::request(Op::Unmount);
        w.str(id);
        let body = self.call(&w.finish())?;
        let mut r = Reader::new(&body);
        let hold = RemoteHold {
            client: Arc::clone(self),
            handle: r.u32().map_err(lost)?,
        };
        let count = r.u32().map_err(lost)?;
        let mut failed = Vec::new();
        for _ in 0..count {
            failed.push(LockFailure {
                volume: r.str().map_err(lost)?,
                reason: r.str().map_err(lost)?,
            });
        }
        Ok((hold, failed))
    }

    pub(crate) fn probe_scsi(&self, id: &str, options: ScsiOptions) -> Result<String> {
        let mut w = Writer::request(Op::ProbeScsi);
        w.str(id);
        w.scsi(Some(options));
        let body = self.call(&w.finish())?;
        Reader::new(&body).str().map_err(lost)
    }

    fn release(&self, op: Op, handle: u32) {
        let mut w = Writer::request(op);
        w.u32(handle);
        // 相手が先に終わっていれば、向こうで片付いている。
        let _ = self.call(&w.finish());
    }
}

/// 要求を送り、応答の本体の長さを返す。エラーの応答は [`DeviceError`] に戻す。
fn exchange(stream: &mut Stream, request: &[u8]) -> Result<usize> {
    stream.1.write_all(request).map_err(lost)?;
    let mut head = [0u8; 5];
    stream.0.read_exact(&mut head).map_err(lost)?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > MAX_READ {
        return Err(lost(io::ErrorKind::InvalidData.into()));
    }
    if head[0] == 0 {
        return Ok(len);
    }
    let mut body = vec![0; len];
    stream.0.read_exact(&mut body).map_err(lost)?;
    Err(Reader::new(&body).error().unwrap_or_else(lost))
}

fn lost(source: io::Error) -> DeviceError {
    DeviceError::Query {
        what: "管理者側の読み取りプロセスとの通信".to_string(),
        source,
    }
}

/// 管理者側のプロセスに読んでもらうデバイス。
#[derive(Debug)]
pub struct RemoteDevice {
    client: Arc<Client>,
    handle: u32,
    len: u64,
    has_alternate: bool,
    info: DeviceInfo,
}

impl RemoteDevice {
    fn flag(&self, op: Op) -> Result<bool> {
        let mut w = Writer::request(op);
        w.u32(self.handle);
        let body = self.client.call(&w.finish())?;
        Reader::new(&body).bool().map_err(lost)
    }
}

impl Device for RemoteDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.read_at_via(Route::Primary, offset, buf)
    }

    fn read_at_via(&self, route: Route, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let Some(want) = clamp_read(offset, buf.len(), self.len) else {
            return Ok(0);
        };
        let mut done = 0;
        for part in buf[..want].chunks_mut(MAX_READ) {
            let mut w = Writer::request(Op::Read);
            w.u32(self.handle);
            w.bool(route == Route::Alternate);
            w.u64(offset + done as u64);
            w.u32(part.len() as u32);
            let n = self.client.read(&w.finish(), part)?;
            done += n;
            if n < part.len() {
                break;
            }
        }
        Ok(done)
    }

    fn len(&self) -> u64 {
        self.len
    }

    fn block_size(&self) -> u32 {
        self.info.block_size
    }

    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn has_alternate(&self) -> bool {
        self.has_alternate
    }

    fn reopen(&self) -> Result<bool> {
        self.flag(Op::Reopen)
    }

    fn recovered(&self) -> Result<bool> {
        self.flag(Op::Recovered)
    }
}

impl Drop for RemoteDevice {
    fn drop(&mut self) {
        self.client.release(Op::Close, self.handle);
    }
}

/// 管理者側が持っているボリュームのロック。落とすと外してもらう。
#[derive(Debug)]
pub(crate) struct RemoteHold {
    client: Arc<Client>,
    handle: u32,
}

impl Drop for RemoteHold {
    fn drop(&mut self) {
        self.client.release(Op::ReleaseUnmount, self.handle);
    }
}
