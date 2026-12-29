//! 管理者側。相手から届いた要求だけを、確かめてから実行する。

use std::any::Any;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::time::Duration;

use super::protocol::{MAX_READ, MAX_REQUEST, Op, Reader, Writer};
use crate::device::{Device, DeviceInfo, Route};
use crate::error::{DeviceError, Result};
use crate::{LockFailure, OpenOptions, ScsiOptions};

/// 同時に開けるデバイスとロックの数。
const MAX_HANDLES: usize = 64;

/// 管理者側が実際に行う操作。テストでは差し替える。
pub trait Backend {
    /// デバイスを開く。`timeout` は (制限時間, 見捨てる上限)。
    fn open(
        &mut self,
        id: &str,
        timeout: Option<(Duration, u32)>,
        scsi: Option<ScsiOptions>,
    ) -> Result<Box<dyn Device>>;
    /// ボリュームを外す。戻り値を落とすと元に戻る。
    fn unmount(&mut self, id: &str) -> Result<(Box<dyn Any>, Vec<LockFailure>)>;
    /// SCSI パススルーが使えるか調べる。
    fn probe_scsi(&mut self, id: &str, options: ScsiOptions) -> Result<String>;
}

/// 本物のデバイスを扱う [`Backend`]。
#[derive(Debug, Default)]
pub struct DeviceBackend;

impl Backend for DeviceBackend {
    fn open(
        &mut self,
        id: &str,
        timeout: Option<(Duration, u32)>,
        scsi: Option<ScsiOptions>,
    ) -> Result<Box<dyn Device>> {
        let id = authorize(id, &crate::list_devices()?)?;
        let options = OpenOptions { scsi };
        match timeout {
            Some((timeout, max)) => {
                crate::open_device_with_timeout_and(&id, timeout, max, &options)
            }
            None => crate::open_device_with(&id, &options),
        }
    }

    fn unmount(&mut self, id: &str) -> Result<(Box<dyn Any>, Vec<LockFailure>)> {
        let id = authorize(id, &crate::list_devices()?)?;
        let mut unmounted = crate::unmount_device(&id)?;
        let failed = std::mem::take(&mut unmounted.failed);
        Ok((Box::new(unmounted), failed))
    }

    fn probe_scsi(&mut self, id: &str, options: ScsiOptions) -> Result<String> {
        let id = authorize(id, &crate::list_devices()?)?;
        crate::probe_scsi(&id, options)
    }
}

/// 開いてよいデバイスか確かめ、**こちらで作った** ID を返す。
///
/// 相手の文字列をそのまま OS に渡すと、任意のファイルを管理者権限で読めてしまう。
fn authorize(requested: &str, devices: &[DeviceInfo]) -> Result<String> {
    let denied = || DeviceError::NotFound(requested.to_string());
    let (disk, partition) = split_id(requested).ok_or_else(denied)?;
    let found = devices
        .iter()
        .find(|d| split_id(&d.id).is_some_and(|(n, p)| n == disk && p.is_empty()))
        .ok_or_else(denied)?;
    if found.is_system_disk {
        return Err(DeviceError::Unsupported(format!(
            "{} は起動ディスクなので読まない",
            found.id
        )));
    }
    Ok(format!("{}{partition}", found.id))
}

/// ID をディスク番号と、パーティションの部分 (`s1` など。macOS のみ) に分ける。
fn split_id(id: &str) -> Option<(u32, String)> {
    let id = id.to_ascii_lowercase();
    let rest = if cfg!(windows) {
        let id = id.strip_prefix(r"\\.\").unwrap_or(&id);
        id.strip_prefix("physicaldrive").unwrap_or(id)
    } else {
        let id = id.strip_prefix("/dev/").unwrap_or(&id);
        id.strip_prefix('r').unwrap_or(id).strip_prefix("disk")?
    };
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let (number, partition) = rest.split_at(end);
    let valid = partition.is_empty()
        || (!cfg!(windows)
            && partition.strip_prefix('s').is_some_and(|p| {
                p.split('s')
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            }));
    if !valid {
        return None;
    }
    Some((number.parse().ok()?, partition.to_string()))
}

struct State<'a> {
    backend: &'a mut dyn Backend,
    devices: HashMap<u32, Box<dyn Device>>,
    holds: HashMap<u32, Box<dyn Any>>,
    next: u32,
    buf: Vec<u8>,
}

/// 相手が切れるまで要求に答える。
pub fn serve(
    mut input: impl Read,
    mut output: impl Write,
    backend: &mut dyn Backend,
) -> io::Result<()> {
    let mut state = State {
        backend,
        devices: HashMap::new(),
        holds: HashMap::new(),
        next: 1,
        buf: Vec::new(),
    };
    let mut request = Vec::new();
    loop {
        let mut head = [0u8; 4];
        match input.read_exact(&mut head) {
            Ok(()) => {}
            // 相手が終わった (Windows では BrokenPipe になる)。
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
                ) =>
            {
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        let len = u32::from_le_bytes(head) as usize;
        if len == 0 || len > MAX_REQUEST {
            return Err(io::ErrorKind::InvalidData.into());
        }
        request.resize(len, 0);
        input.read_exact(&mut request)?;

        let mut r = Reader::new(&request);
        let op = Op::from_u8(r.u8()?).ok_or(io::ErrorKind::InvalidData)?;
        if op == Op::Read {
            match state.read(&mut r)? {
                Ok(n) => respond(&mut output, 0, &state.buf[..n])?,
                Err(e) => respond_error(&mut output, &e)?,
            }
        } else {
            match state.handle(op, &mut r)? {
                Ok(w) => respond(&mut output, 0, &w.into_body())?,
                Err(e) => respond_error(&mut output, &e)?,
            }
        }
    }
}

fn respond(output: &mut impl Write, status: u8, body: &[u8]) -> io::Result<()> {
    let mut head = [status, 0, 0, 0, 0];
    head[1..].copy_from_slice(&(body.len() as u32).to_le_bytes());
    output.write_all(&head)?;
    output.write_all(body)
}

fn respond_error(output: &mut impl Write, e: &DeviceError) -> io::Result<()> {
    let mut w = Writer::default();
    w.error(e);
    respond(output, 1, &w.into_body())
}

impl State<'_> {
    fn device(&self, handle: u32) -> io::Result<&dyn Device> {
        self.devices
            .get(&handle)
            .map(|d| &**d)
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    fn new_handle(&mut self) -> Result<u32> {
        if self.devices.len() + self.holds.len() >= MAX_HANDLES {
            return Err(DeviceError::Unsupported(
                "開いているデバイスが多すぎる".to_string(),
            ));
        }
        let handle = self.next;
        self.next += 1;
        Ok(handle)
    }

    /// 外側の `Err` は通信の異常で、接続ごと終える。内側は相手に返すエラー。
    fn read(&mut self, r: &mut Reader<'_>) -> io::Result<Result<usize>> {
        let handle = r.u32()?;
        let route = if r.bool()? {
            Route::Alternate
        } else {
            Route::Primary
        };
        let offset = r.u64()?;
        let len = r.u32()? as usize;
        if len > MAX_READ {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut buf = std::mem::take(&mut self.buf);
        if buf.len() < len {
            buf.resize(len, 0);
        }
        let result = self
            .device(handle)
            .map(|d| d.read_at_via(route, offset, &mut buf[..len]));
        self.buf = buf;
        result
    }

    fn handle(&mut self, op: Op, r: &mut Reader<'_>) -> io::Result<Result<Writer>> {
        let mut w = Writer::default();
        match op {
            Op::Open => {
                let (id, timeout, scsi) = (r.str()?, r.timeout()?, r.scsi()?);
                let opened = self
                    .new_handle()
                    .and_then(|h| Ok((h, self.backend.open(&id, timeout, scsi)?)));
                match opened {
                    Ok((handle, device)) => {
                        w.u32(handle);
                        w.u64(device.len());
                        w.bool(device.has_alternate());
                        w.info(device.info());
                        self.devices.insert(handle, device);
                    }
                    Err(e) => return Ok(Err(e)),
                }
            }
            Op::Unmount => {
                let id = r.str()?;
                let done = self
                    .new_handle()
                    .and_then(|h| Ok((h, self.backend.unmount(&id)?)));
                match done {
                    Ok((handle, (hold, failed))) => {
                        self.holds.insert(handle, hold);
                        w.u32(handle);
                        w.u32(failed.len() as u32);
                        for f in failed {
                            w.str(&f.volume);
                            w.str(&f.reason);
                        }
                    }
                    Err(e) => return Ok(Err(e)),
                }
            }
            Op::ProbeScsi => {
                let id = r.str()?;
                let options = r.scsi()?.ok_or(io::ErrorKind::InvalidData)?;
                match self.backend.probe_scsi(&id, options) {
                    Ok(s) => w.str(&s),
                    Err(e) => return Ok(Err(e)),
                }
            }
            Op::Reopen | Op::Recovered => {
                let device = self.device(r.u32()?)?;
                let result = if op == Op::Reopen {
                    device.reopen()
                } else {
                    device.recovered()
                };
                match result {
                    Ok(v) => w.bool(v),
                    Err(e) => return Ok(Err(e)),
                }
            }
            Op::Close => {
                self.devices.remove(&r.u32()?);
            }
            Op::ReleaseUnmount => {
                self.holds.remove(&r.u32()?);
            }
            Op::Read => unreachable!("serve で処理している"),
        }
        Ok(Ok(w))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DeviceKind;

    fn disk(id: &str, system: bool) -> DeviceInfo {
        let mut d = DeviceInfo::new(id, "", DeviceKind::PhysicalDisk, 1, 512);
        d.is_system_disk = system;
        d
    }

    #[test]
    #[cfg(windows)]
    fn authorizes_only_listed_disks() {
        let devices = [
            disk(r"\\.\PhysicalDrive0", true),
            disk(r"\\.\PhysicalDrive2", false),
        ];
        for ok in [r"\\.\PhysicalDrive2", "physicaldrive2", "2"] {
            assert_eq!(authorize(ok, &devices).unwrap(), r"\\.\PhysicalDrive2");
        }
        for bad in [
            r"\\.\PhysicalDrive0",
            "0",
            r"\\.\PhysicalDrive3",
            r"C:\Windows\System32\config\SAM",
            r"C:\secret2",
            r"\\.\C:",
            r"\\.\PhysicalDrive2\..\2",
            "",
        ] {
            assert!(authorize(bad, &devices).is_err(), "{bad}");
        }
    }

    #[test]
    #[cfg(not(windows))]
    fn authorizes_only_listed_disks() {
        let devices = [disk("/dev/disk0", true), disk("/dev/disk4", false)];
        for ok in ["/dev/disk4", "/dev/rdisk4", "disk4"] {
            assert_eq!(authorize(ok, &devices).unwrap(), "/dev/disk4");
        }
        assert_eq!(
            authorize("/dev/rdisk4s1", &devices).unwrap(),
            "/dev/disk4s1"
        );
        for bad in [
            "/dev/disk0",
            "/dev/disk0s1",
            "/dev/disk5",
            "/etc/master.passwd",
            "/tmp/disk4",
            "/dev/disk4/../disk0",
            "/dev/disk4s",
            "",
        ] {
            assert!(authorize(bad, &devices).is_err(), "{bad}");
        }
    }
}
