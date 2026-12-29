//! プロセス間でやり取りする形式。
//!
//! 要求は `長さ(u32) 種別(u8) 本体`、応答は `状態(u8) 長さ(u32) 本体`。数値は LE。
//! 種別は [`Op`] にあるものだけで、パスや書き込みを表す要求は作らない。

use std::io;
use std::time::Duration;

use crate::ScsiOptions;
use crate::device::{DeviceInfo, DeviceKind};
use crate::error::DeviceError;

/// 1 回に運ぶ読み込みの上限。
pub(super) const MAX_READ: usize = 16 << 20;
/// 要求の長さの上限。
pub(super) const MAX_REQUEST: usize = 64 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Op {
    Open = 1,
    Read,
    Reopen,
    Recovered,
    Close,
    Unmount,
    ReleaseUnmount,
    ProbeScsi,
}

impl Op {
    pub(super) fn from_u8(v: u8) -> Option<Self> {
        [
            Op::Open,
            Op::Read,
            Op::Reopen,
            Op::Recovered,
            Op::Close,
            Op::Unmount,
            Op::ReleaseUnmount,
            Op::ProbeScsi,
        ]
        .into_iter()
        .find(|op| *op as u8 == v)
    }
}

#[derive(Debug, Default)]
pub(super) struct Writer(Vec<u8>);

impl Writer {
    pub(super) fn request(op: Op) -> Self {
        Self(vec![0, 0, 0, 0, op as u8])
    }

    /// 先頭に長さを入れて、送れる形にする。
    pub(super) fn finish(mut self) -> Vec<u8> {
        let len = (self.0.len() - 4) as u32;
        self.0[..4].copy_from_slice(&len.to_le_bytes());
        self.0
    }

    /// 応答の本体として取り出す。
    pub(super) fn into_body(self) -> Vec<u8> {
        self.0
    }

    pub(super) fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub(super) fn bool(&mut self, v: bool) {
        self.0.push(u8::from(v));
    }
    pub(super) fn u32(&mut self, v: u32) {
        self.0.extend(v.to_le_bytes());
    }
    pub(super) fn u64(&mut self, v: u64) {
        self.0.extend(v.to_le_bytes());
    }
    pub(super) fn str(&mut self, v: &str) {
        self.u32(v.len() as u32);
        self.0.extend(v.as_bytes());
    }
    fn duration(&mut self, v: Duration) {
        self.u64(v.as_millis().min(u128::from(u64::MAX)) as u64);
    }

    pub(super) fn timeout(&mut self, v: Option<(Duration, u32)>) {
        self.bool(v.is_some());
        if let Some((timeout, max_abandoned)) = v {
            self.duration(timeout);
            self.u32(max_abandoned);
        }
    }

    pub(super) fn scsi(&mut self, v: Option<ScsiOptions>) {
        self.bool(v.is_some());
        if let Some(s) = v {
            self.duration(s.command_timeout);
            self.bool(s.limit_recovery);
        }
    }

    pub(super) fn info(&mut self, v: &DeviceInfo) {
        self.str(&v.id);
        self.str(&v.display_name);
        self.u8(match v.kind {
            DeviceKind::PhysicalDisk => 0,
            DeviceKind::Volume => 1,
            DeviceKind::ImageFile => 2,
            DeviceKind::Mock => 3,
        });
        self.u64(v.size_bytes);
        self.u32(v.block_size);
        self.bool(v.removable);
        self.bool(v.is_system_disk);
        self.bool(v.serial.is_some());
        if let Some(serial) = &v.serial {
            self.str(serial);
        }
        self.u32(v.mount_points.len() as u32);
        for m in &v.mount_points {
            self.str(m);
        }
    }

    fn io(&mut self, e: &io::Error) {
        self.bool(e.raw_os_error().is_some());
        if let Some(code) = e.raw_os_error() {
            self.u32(code as u32);
        } else {
            self.u8(match e.kind() {
                io::ErrorKind::InvalidInput => 1,
                io::ErrorKind::PermissionDenied => 2,
                io::ErrorKind::NotFound => 3,
                _ => 0,
            });
            self.str(&e.to_string());
        }
    }

    /// 上位がリトライや案内の判断に使うので、エラーは種類ごと運ぶ。
    pub(super) fn error(&mut self, e: &DeviceError) {
        match e {
            DeviceError::Io {
                offset,
                len,
                source,
            } => {
                self.u8(1);
                self.u64(*offset);
                self.u64(*len as u64);
                self.io(source);
            }
            DeviceError::Media {
                offset,
                len,
                first_bad,
            } => {
                self.u8(2);
                self.u64(*offset);
                self.u64(*len as u64);
                self.bool(first_bad.is_some());
                self.u64(first_bad.unwrap_or(0));
            }
            DeviceError::Timeout {
                offset,
                len,
                waited,
            } => {
                self.u8(3);
                self.u64(*offset);
                self.u64(*len as u64);
                self.duration(*waited);
            }
            DeviceError::Unresponsive { abandoned } => {
                self.u8(4);
                self.u32(*abandoned);
            }
            DeviceError::OutOfRange {
                offset,
                len,
                device_len,
            } => {
                self.u8(5);
                self.u64(*offset);
                self.u64(*len);
                self.u64(*device_len);
            }
            DeviceError::UnexpectedEof {
                offset,
                needed,
                got,
            } => {
                self.u8(6);
                self.u64(*offset);
                self.u64(*needed as u64);
                self.u64(*got as u64);
            }
            DeviceError::Unaligned {
                offset,
                len,
                block_size,
            } => {
                self.u8(7);
                self.u64(*offset);
                self.u64(*len as u64);
                self.u32(*block_size);
            }
            DeviceError::NotFound(id) => {
                self.u8(8);
                self.str(id);
            }
            DeviceError::PermissionDenied { path, source } => {
                self.u8(9);
                self.str(&path.to_string_lossy());
                self.io(source);
            }
            DeviceError::OsProtected { path, source } => {
                self.u8(10);
                self.str(&path.to_string_lossy());
                self.io(source);
            }
            DeviceError::Busy { path } => {
                self.u8(11);
                self.str(&path.to_string_lossy());
            }
            DeviceError::Query { what, source } => {
                self.u8(12);
                self.str(what);
                self.io(source);
            }
            DeviceError::Unsupported(what) => {
                self.u8(13);
                self.str(what);
            }
        }
    }
}

/// 相手から来たバイト列を読む。足りない・おかしいときは `InvalidData`。
#[derive(Debug)]
pub(super) struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self(data)
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if n > self.0.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    pub(super) fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub(super) fn bool(&mut self) -> io::Result<bool> {
        Ok(self.u8()? != 0)
    }
    pub(super) fn u32(&mut self) -> io::Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes(b.try_into().expect("4 バイト")))
    }
    pub(super) fn u64(&mut self) -> io::Result<u64> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes(b.try_into().expect("8 バイト")))
    }
    fn len(&mut self) -> io::Result<usize> {
        usize::try_from(self.u64()?).map_err(|_| io::ErrorKind::InvalidData.into())
    }
    pub(super) fn str(&mut self) -> io::Result<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| io::ErrorKind::InvalidData.into())
    }
    fn duration(&mut self) -> io::Result<Duration> {
        Ok(Duration::from_millis(self.u64()?))
    }

    pub(super) fn timeout(&mut self) -> io::Result<Option<(Duration, u32)>> {
        Ok(if self.bool()? {
            Some((self.duration()?, self.u32()?))
        } else {
            None
        })
    }

    pub(super) fn scsi(&mut self) -> io::Result<Option<ScsiOptions>> {
        Ok(if self.bool()? {
            Some(ScsiOptions::new(self.duration()?, self.bool()?))
        } else {
            None
        })
    }

    pub(super) fn info(&mut self) -> io::Result<DeviceInfo> {
        let id = self.str()?;
        let name = self.str()?;
        let kind = match self.u8()? {
            0 => DeviceKind::PhysicalDisk,
            1 => DeviceKind::Volume,
            2 => DeviceKind::ImageFile,
            3 => DeviceKind::Mock,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        let mut info = DeviceInfo::new(id, name, kind, self.u64()?, self.u32()?);
        info.removable = self.bool()?;
        info.is_system_disk = self.bool()?;
        if self.bool()? {
            info.serial = Some(self.str()?);
        }
        for _ in 0..self.u32()? {
            info.mount_points.push(self.str()?);
        }
        Ok(info)
    }

    fn io(&mut self) -> io::Result<io::Error> {
        if self.bool()? {
            return Ok(io::Error::from_raw_os_error(self.u32()? as i32));
        }
        let kind = match self.u8()? {
            1 => io::ErrorKind::InvalidInput,
            2 => io::ErrorKind::PermissionDenied,
            3 => io::ErrorKind::NotFound,
            _ => io::ErrorKind::Other,
        };
        Ok(io::Error::new(kind, self.str()?))
    }

    pub(super) fn error(&mut self) -> io::Result<DeviceError> {
        Ok(match self.u8()? {
            1 => DeviceError::Io {
                offset: self.u64()?,
                len: self.len()?,
                source: self.io()?,
            },
            2 => {
                let (offset, len) = (self.u64()?, self.len()?);
                let (known, at) = (self.bool()?, self.u64()?);
                DeviceError::Media {
                    offset,
                    len,
                    first_bad: known.then_some(at),
                }
            }
            3 => DeviceError::Timeout {
                offset: self.u64()?,
                len: self.len()?,
                waited: self.duration()?,
            },
            4 => DeviceError::Unresponsive {
                abandoned: self.u32()?,
            },
            5 => DeviceError::OutOfRange {
                offset: self.u64()?,
                len: self.u64()?,
                device_len: self.u64()?,
            },
            6 => DeviceError::UnexpectedEof {
                offset: self.u64()?,
                needed: self.len()?,
                got: self.len()?,
            },
            7 => DeviceError::Unaligned {
                offset: self.u64()?,
                len: self.len()?,
                block_size: self.u32()?,
            },
            8 => DeviceError::NotFound(self.str()?),
            9 => DeviceError::PermissionDenied {
                path: self.str()?.into(),
                source: self.io()?,
            },
            10 => DeviceError::OsProtected {
                path: self.str()?.into(),
                source: self.io()?,
            },
            11 => DeviceError::Busy {
                path: self.str()?.into(),
            },
            12 => DeviceError::Query {
                what: self.str()?,
                source: self.io()?,
            },
            13 => DeviceError::Unsupported(self.str()?),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_survive_the_trip() {
        let errors = [
            DeviceError::Io {
                offset: 1,
                len: 2,
                source: io::Error::from_raw_os_error(5),
            },
            DeviceError::Io {
                offset: 1,
                len: 2,
                source: io::Error::new(io::ErrorKind::NotFound, "ない"),
            },
            DeviceError::Media {
                offset: 512,
                len: 1024,
                first_bad: Some(1024),
            },
            DeviceError::Media {
                offset: 512,
                len: 1024,
                first_bad: None,
            },
            DeviceError::Timeout {
                offset: 3,
                len: 4,
                waited: Duration::from_secs(30),
            },
            DeviceError::Unresponsive { abandoned: 8 },
            DeviceError::OutOfRange {
                offset: 1,
                len: 2,
                device_len: 3,
            },
            DeviceError::UnexpectedEof {
                offset: 1,
                needed: 2,
                got: 1,
            },
            DeviceError::Unaligned {
                offset: 1,
                len: 2,
                block_size: 512,
            },
            DeviceError::NotFound("disk9".into()),
            DeviceError::PermissionDenied {
                path: "p".into(),
                source: io::Error::from_raw_os_error(5),
            },
            DeviceError::OsProtected {
                path: "p".into(),
                source: io::Error::from_raw_os_error(1),
            },
            DeviceError::Busy { path: "p".into() },
            DeviceError::Query {
                what: "w".into(),
                source: io::Error::other("o"),
            },
            DeviceError::Unsupported("u".into()),
        ];
        for e in errors {
            let mut w = Writer::default();
            w.error(&e);
            let body = w.into_body();
            let back = Reader::new(&body).error().unwrap();
            assert_eq!(format!("{e:?}"), format!("{back:?}"));
            assert_eq!(e.is_retryable(), back.is_retryable());
            // 途中で切れたものは受け付けない。
            for n in 0..body.len() {
                assert!(Reader::new(&body[..n]).error().is_err(), "{e:?} / {n}");
            }
        }
    }
}
