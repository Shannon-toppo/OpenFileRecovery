//! Windows の SCSI パススルー読み込み(PLAN.md 11.6)。
//!
//! `IOCTL_SCSI_PASS_THROUGH_DIRECT` で READ を直接送る。`ReadFile` と比べて、
//!
//! - **コマンド単位のタイムアウト**(`TimeOutValue`)を指定できる。返らない読み込みを
//!   スレッドごと見捨てる([`crate::TimeoutDevice`])前に、ドライバ側で打ち切らせられる
//! - **センスデータが取れる**。メディアエラーなら INFORMATION に最初の不良 LBA が入るので、
//!   1MiB の読み込みが失敗した時点で不良位置が分かる
//! - READ の **FUA** でブリッジのキャッシュを迂回できる
//!
//! # 安全原則
//!
//! このパススルーはハンドルを `GENERIC_READ | GENERIC_WRITE` で開かないと使えない
//! (IOCTL の定義がそうなっている)。復旧元に書き込まない(PLAN.md 6章 1項)を守るため、
//!
//! - 利用者が `--scsi` で明示したときだけ使う(既定は従来の `ReadFile`)
//! - 書き込み権付きのハンドルは [`ScsiReader`] の外に出さない。`WriteFile` は呼ばない
//! - 送れるコマンドは [`Command`] の列挙子だけ。任意の CDB を送る口はない
//!
//! エラー回復ページの書き換え(MODE SELECT)はメディアには書かないがデバイスの設定を変えるので、
//! さらに別の指定(`--scsi-limit-recovery`)があるときだけ行う。

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::time::Duration;

use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY,
    StorageAdapterProperty,
};

use super::{GENERIC_READ, GENERIC_WRITE, open_handle};
use crate::error::{DeviceError, Result, classify_read_error};
use crate::scsi::{
    self, AdapterLimits, Capacity, Command, DEFAULT_RECOVERY_LIMITS, Direction, INQUIRY_LEN,
    MODE_SENSE_LEN, Sense, sense_key, status,
};

/// winioctl.h の `IOCTL_SCSI_PASS_THROUGH_DIRECT`
/// (`CTL_CODE(IOCTL_SCSI_BASE, 0x0405, METHOD_BUFFERED, FILE_READ_ACCESS | FILE_WRITE_ACCESS)`)。
/// アクセス権に書き込みが含まれているのが、ハンドルを書き込み権付きで開く理由。
const IOCTL_SCSI_PASS_THROUGH_DIRECT: u32 = 0x0004_D014;
const SCSI_IOCTL_DATA_OUT: u8 = 0;
const SCSI_IOCTL_DATA_IN: u8 = 1;
/// センスデータの受け取り領域。固定形式 18 バイト、記述子形式でも 32 あれば足りる。
const SENSE_LEN: usize = 32;
/// コマンドがタイムアウトしたときに返る Win32 エラー。
const ERROR_SEM_TIMEOUT: i32 = 121;
const ERROR_TIMEOUT: i32 = 1460;
/// 読み込み以外のコマンド(INQUIRY など)のタイムアウト。
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);

/// ntddscsi.h の `SCSI_PASS_THROUGH_DIRECT`。
#[repr(C)]
struct ScsiPassThroughDirect {
    length: u16,
    scsi_status: u8,
    path_id: u8,
    target_id: u8,
    lun: u8,
    cdb_length: u8,
    sense_info_length: u8,
    data_in: u8,
    data_transfer_length: u32,
    timeout_value: u32,
    data_buffer: *mut c_void,
    sense_info_offset: u32,
    cdb: [u8; 16],
}

/// 要求とセンスデータの受け取り領域を 1 つにまとめたもの。
#[repr(C)]
struct WithSense {
    sptd: ScsiPassThroughDirect,
    sense: [u8; SENSE_LEN],
}

/// コマンドの結果。
struct Outcome {
    status: u8,
    sense: [u8; SENSE_LEN],
    /// 実際に転送されたバイト数。
    transferred: usize,
}

/// パススルーでの読み込みの設定。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScsiSettings {
    /// READ 1 回のタイムアウト。
    pub command_timeout: Duration,
    /// エラー回復ページを書き換えて、デバイス内部のリトライを減らすか。
    pub limit_recovery: bool,
}

/// パススルーで読み込む口。書き込み権付きのハンドルはここに閉じ込める。
#[derive(Debug)]
pub(crate) struct ScsiReader {
    /// `GENERIC_READ | GENERIC_WRITE` で開いたハンドル。パススルーの IOCTL にしか使わない。
    handle: File,
    capacity: Capacity,
    adapter: AdapterLimits,
    /// 1 回の READ で読むバイト数の上限。
    transfer_limit: usize,
    command_timeout: Duration,
    /// エラー回復ページを書き換えた結果(表示用)。
    recovery_note: Option<String>,
}

impl ScsiReader {
    /// デバイスを開き、パススルーで読めることを確かめる。
    ///
    /// 確かめるのは、アダプタが対応するバスか(SD ホストコントローラ直結は不可)、
    /// INQUIRY が直接アクセス型を返すか、READ CAPACITY のブロック長が `block_size` と一致するか、
    /// バッファの整列要件を満たせるか。どれかが駄目ならエラーにし、呼び出し側は
    /// 従来の `ReadFile` で続ける。
    pub(crate) fn open(
        path: &Path,
        block_size: u32,
        buffer_align: usize,
        buffer_len: usize,
        settings: ScsiSettings,
    ) -> io::Result<Self> {
        let path_str = path.to_string_lossy();
        let handle = open_handle(&path_str, GENERIC_READ | GENERIC_WRITE, 0)?;

        let adapter =
            adapter_limits(&handle).ok_or_else(|| unsupported("アダプタの情報が取れない"))?;
        if !adapter.supports_passthrough() {
            return Err(unsupported(
                "SD ホストコントローラ直結のカードリーダーはパススルーに対応していない",
            ));
        }
        if adapter.alignment_mask as usize >= buffer_align {
            return Err(unsupported(format!(
                "アダプタの整列要件 ({} バイト) を満たせない",
                adapter.alignment_mask + 1
            )));
        }

        let mut reader = Self {
            handle,
            capacity: Capacity {
                last_lba: 0,
                block_len: block_size,
            },
            adapter,
            transfer_limit: 0,
            command_timeout: settings.command_timeout.max(Duration::from_secs(1)),
            recovery_note: None,
        };

        let mut inquiry = [0u8; INQUIRY_LEN];
        reader.control_in(Command::Inquiry, &mut inquiry)?;
        if !scsi::is_direct_access(&inquiry) {
            return Err(unsupported("ブロックデバイスとして応答しない"));
        }

        reader.capacity = reader.read_capacity()?;
        if reader.capacity.block_len != block_size {
            return Err(unsupported(format!(
                "ブロック長が合わない (SCSI {} / OS {})",
                reader.capacity.block_len, block_size
            )));
        }
        reader.transfer_limit = adapter.transfer_limit(block_size, buffer_len);

        if settings.limit_recovery {
            reader.recovery_note = Some(match reader.limit_recovery() {
                Ok(note) => note,
                Err(e) => {
                    tracing::warn!(error = %e, "エラー回復ページを書き換えられない");
                    format!("エラー回復ページは変えられなかった ({e})")
                }
            });
        }
        Ok(reader)
    }

    /// 人に見せる概要。
    pub(crate) fn summary(&self) -> String {
        let mut s = format!(
            "SCSI パススルー ({}): {} バイト / 1 回 {} KiB まで / ブロック {} バイト / タイムアウト {} 秒",
            scsi::bus_name(self.adapter.bus_type),
            self.capacity.bytes(),
            self.transfer_limit / 1024,
            self.capacity.block_len,
            self.command_timeout.as_secs()
        );
        if let Some(note) = &self.recovery_note {
            s.push_str(" / ");
            s.push_str(note);
        }
        s
    }

    /// `offset` から `buf` を読む。`offset` と `buf.len()` はブロック境界に整列していること。
    ///
    /// アダプタの転送上限ごとに分けて READ を送る。メディアエラーなら
    /// センスデータの最初の不良 LBA を [`DeviceError::Media`] の `first_bad` に入れる。
    pub(crate) fn read(&self, offset: u64, buf: &mut [u8], fua: bool) -> Result<usize> {
        let block = u64::from(self.capacity.block_len);
        let total = buf.len();
        let mut done = 0usize;
        while done < total {
            let pos = offset + done as u64;
            let n = (total - done).min(self.transfer_limit);
            let lba = pos / block;
            let blocks = (n as u64 / block) as u32;
            if blocks == 0 {
                break;
            }
            let command = Command::Read { lba, blocks, fua };
            let got = self.read_once(command, &mut buf[done..done + n], offset, total)?;
            done += got;
            if got < n {
                break; // 短い転送は末尾に達したということ。
            }
        }
        Ok(done)
    }

    /// READ を 1 回送る。ユニットアテンション(リセットの直後などに 1 度だけ返る)なら 1 回だけ送り直す。
    fn read_once(
        &self,
        command: Command,
        dst: &mut [u8],
        request_offset: u64,
        request_len: usize,
    ) -> Result<usize> {
        let Command::Read { lba, blocks, .. } = command else {
            unreachable!("read_once は READ だけ");
        };
        for attempt in 0..2 {
            let outcome = self
                .execute(command, dst.as_mut_ptr(), dst.len(), self.command_timeout)
                .map_err(|e| self.io_failure(request_offset, request_len, e))?;
            match outcome.status {
                status::GOOD => return Ok(outcome.transferred.min(dst.len())),
                status::CHECK_CONDITION => {
                    let Some(sense) = scsi::parse_sense(&outcome.sense) else {
                        return Err(media(request_offset, request_len, None));
                    };
                    if sense.key == sense_key::UNIT_ATTENTION && attempt == 0 {
                        continue;
                    }
                    return Err(self.sense_failure(
                        request_offset,
                        request_len,
                        &sense,
                        lba,
                        blocks,
                    ));
                }
                other => {
                    return Err(DeviceError::Io {
                        offset: request_offset,
                        len: request_len,
                        source: io::Error::other(format!("SCSI ステータス 0x{other:02X}")),
                    });
                }
            }
        }
        Err(media(request_offset, request_len, None))
    }

    fn sense_failure(
        &self,
        offset: u64,
        len: usize,
        sense: &Sense,
        lba: u64,
        blocks: u32,
    ) -> DeviceError {
        if sense.is_media() {
            let first_bad =
                scsi::first_bad_offset(sense.information, lba, blocks, self.capacity.block_len)
                    .filter(|b| (offset..offset + len as u64).contains(b));
            return media(offset, len, first_bad);
        }
        let what = match sense.key {
            sense_key::ILLEGAL_REQUEST => "不正な要求",
            sense_key::ABORTED_COMMAND => "コマンド中断",
            sense_key::HARDWARE_ERROR => "ハードウェアエラー",
            _ => "SCSI エラー",
        };
        DeviceError::Io {
            offset,
            len,
            source: io::Error::other(format!(
                "{what} (センスキー 0x{:X}, ASC 0x{:02X}, ASCQ 0x{:02X})",
                sense.key, sense.asc, sense.ascq
            )),
        }
    }

    /// IOCTL 自体が失敗したときの分類。タイムアウトは [`DeviceError::Timeout`]。
    fn io_failure(&self, offset: u64, len: usize, e: io::Error) -> DeviceError {
        match e.raw_os_error() {
            Some(ERROR_SEM_TIMEOUT) | Some(ERROR_TIMEOUT) => DeviceError::Timeout {
                offset,
                len,
                waited: self.command_timeout,
            },
            _ => classify_read_error(offset, len, e),
        }
    }

    fn read_capacity(&self) -> io::Result<Capacity> {
        let mut d10 = [0u8; 8];
        self.control_in(Command::ReadCapacity10, &mut d10)?;
        let c10 = scsi::parse_capacity10(&d10)
            .ok_or_else(|| unsupported("READ CAPACITY の応答が短い"))?;
        if c10.last_lba < u64::from(u32::MAX) {
            return Ok(c10);
        }
        let mut d16 = [0u8; 32];
        self.control_in(Command::ReadCapacity16, &mut d16)?;
        scsi::parse_capacity16(&d16).ok_or_else(|| unsupported("READ CAPACITY(16) の応答が短い"))
    }

    /// エラー回復ページの READ RETRY COUNT と RECOVERY TIME LIMIT を下げる(SP=0 で保存しない)。
    fn limit_recovery(&self) -> io::Result<String> {
        let mut current = [0u8; MODE_SENSE_LEN];
        self.control_in(
            Command::ModeSenseRecovery { changeable: false },
            &mut current,
        )?;
        let mut changeable = [0u8; MODE_SENSE_LEN];
        self.control_in(
            Command::ModeSenseRecovery { changeable: true },
            &mut changeable,
        )?;

        let before = scsi::recovery_values(&current);
        let Some(mut params) =
            scsi::build_recovery_select(&current, &changeable, DEFAULT_RECOVERY_LIMITS)
        else {
            return Ok(match before {
                Some(_) => "エラー回復ページは変更不要か、変更できない".to_string(),
                None => "エラー回復ページに対応していない".to_string(),
            });
        };
        let len = params.len() as u16;
        let outcome = self.execute(
            Command::ModeSelectRecovery { len },
            params.as_mut_ptr(),
            params.len(),
            CONTROL_TIMEOUT,
        )?;
        if outcome.status != status::GOOD {
            return Err(unsupported(format!(
                "MODE SELECT が拒否された (ステータス 0x{:02X})",
                outcome.status
            )));
        }

        let mut after = [0u8; MODE_SENSE_LEN];
        self.control_in(Command::ModeSenseRecovery { changeable: false }, &mut after)?;
        let show = |v: Option<(u8, Option<u16>)>| match v {
            Some((r, Some(t))) => format!("リトライ {r} 回・回復時間 {t} ms"),
            Some((r, None)) => format!("リトライ {r} 回"),
            None => "不明".to_string(),
        };
        let note = format!(
            "エラー回復: {} → {} (保存しない。抜き差しで元に戻る)",
            show(before),
            show(scsi::recovery_values(&after))
        );
        tracing::info!("{note}");
        Ok(note)
    }

    /// 読み込み以外のコマンドを送り、GOOD でなければエラーにする。
    fn control_in(&self, command: Command, buf: &mut [u8]) -> io::Result<()> {
        debug_assert_eq!(command.cdb().2, Direction::In);
        let outcome = self.execute(command, buf.as_mut_ptr(), buf.len(), CONTROL_TIMEOUT)?;
        if outcome.status == status::GOOD {
            return Ok(());
        }
        let detail = scsi::parse_sense(&outcome.sense)
            .map(|s| format!("センスキー 0x{:X}, ASC 0x{:02X}", s.key, s.asc))
            .unwrap_or_else(|| format!("ステータス 0x{:02X}", outcome.status));
        Err(unsupported(format!("{command:?} が失敗した ({detail})")))
    }

    /// コマンドを 1 つ送る。送れるのは [`Command`] だけ。
    ///
    /// `data` / `len` はデータの受け渡し領域。向きは [`Command::cdb`] が決める。
    fn execute(
        &self,
        command: Command,
        data: *mut u8,
        len: usize,
        timeout: Duration,
    ) -> io::Result<Outcome> {
        let (cdb, cdb_len, direction) = command.cdb();
        let mut request = WithSense {
            sptd: ScsiPassThroughDirect {
                length: size_of::<ScsiPassThroughDirect>() as u16,
                scsi_status: 0,
                path_id: 0,
                target_id: 0,
                lun: 0,
                cdb_length: cdb_len,
                sense_info_length: SENSE_LEN as u8,
                data_in: match direction {
                    Direction::In => SCSI_IOCTL_DATA_IN,
                    Direction::Out => SCSI_IOCTL_DATA_OUT,
                },
                data_transfer_length: len as u32,
                timeout_value: timeout.as_secs().clamp(1, u64::from(u32::MAX)) as u32,
                data_buffer: data.cast(),
                sense_info_offset: std::mem::offset_of!(WithSense, sense) as u32,
                cdb,
            },
            sense: [0u8; SENSE_LEN],
        };
        let size = size_of::<WithSense>() as u32;
        let ptr = (&mut request as *mut WithSense).cast::<c_void>();
        let mut returned = 0u32;
        // SAFETY: 入出力とも同じ WithSense を指す(METHOD_BUFFERED なので I/O マネージャが
        // システムバッファへ写してから書き戻す)。data は呼び出し側が len バイトぶん有効な
        // 領域を渡し、この呼び出しの間は他から触らない(同期 IO)。
        let ok = unsafe {
            DeviceIoControl(
                self.handle.as_raw_handle() as _,
                IOCTL_SCSI_PASS_THROUGH_DIRECT,
                ptr,
                size,
                ptr,
                size,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Outcome {
            status: request.sptd.scsi_status,
            sense: request.sense,
            transferred: request.sptd.data_transfer_length as usize,
        })
    }
}

fn media(offset: u64, len: usize, first_bad: Option<u64>) -> DeviceError {
    DeviceError::Media {
        offset,
        len,
        first_bad,
    }
}

fn unsupported(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg.into())
}

/// `IOCTL_STORAGE_QUERY_PROPERTY`(`StorageAdapterProperty`)でアダプタの能力を聞く。
fn adapter_limits(file: &File) -> Option<AdapterLimits> {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageAdapterProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    // SAFETY: STORAGE_PROPERTY_QUERY は POD なので、そのままバイト列として渡せる。
    let query_bytes = unsafe {
        std::slice::from_raw_parts(
            (&query as *const STORAGE_PROPERTY_QUERY).cast::<u8>(),
            size_of::<STORAGE_PROPERTY_QUERY>(),
        )
    };
    let mut buf = [0u8; 64];
    let written = super::device_io_control(
        file,
        IOCTL_STORAGE_QUERY_PROPERTY,
        Some(query_bytes),
        &mut buf,
    )?;
    scsi::parse_adapter_descriptor(&buf[..written])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_layout_matches_ntddscsi() {
        // x64 の SCSI_PASS_THROUGH_DIRECT は 56 バイト。DataBuffer は 8 バイト境界の 24 から、
        // SenseInfoOffset は 32、Cdb は 36。
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<ScsiPassThroughDirect>(), 56);
            assert_eq!(
                std::mem::offset_of!(ScsiPassThroughDirect, data_transfer_length),
                12
            );
            assert_eq!(std::mem::offset_of!(ScsiPassThroughDirect, data_buffer), 24);
            assert_eq!(
                std::mem::offset_of!(ScsiPassThroughDirect, sense_info_offset),
                32
            );
            assert_eq!(std::mem::offset_of!(ScsiPassThroughDirect, cdb), 36);
        }
        assert_eq!(
            IOCTL_SCSI_PASS_THROUGH_DIRECT,
            (0x04 << 16) | (0x3 << 14) | (0x0405 << 2)
        );
    }
}
