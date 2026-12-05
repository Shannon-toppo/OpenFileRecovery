//! Windows の生デバイスアクセスと列挙。
//!
//! - 読み込みは `\\.\PhysicalDriveN` を `GENERIC_READ` のみ・
//!   `FILE_FLAG_NO_BUFFERING` 付きで開いて行う。非バッファ IO はオフセット・長さ・
//!   バッファアドレスの全てをセクタ境界に整列させる必要があるので、整列は
//!   [`crate::align::read_via_bounce`] と [`crate::align::AlignedBuf`] で吸収する
//!   (PLAN.md 5.1)。
//! - 列挙は `IOCTL_STORAGE_QUERY_PROPERTY` と `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`。
//!   照会はアクセス権 0 でハンドルを開くので管理者権限なしでも動く。
//! - 起動ディスクは Windows ディレクトリのあるボリュームから
//!   `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS` で辿って判定する(PLAN.md 6章 3項)。
//!
//! 生デバイスの読み込みには管理者権限が必要。Phase 1 では管理者コマンドプロンプトから
//! CLI を実行する前提とし、GUI の manifest 対応は Phase 6 で行う(PLAN.md 10章)。

// Win32 の FFI を使うのはこのモジュールだけ。
#![allow(unsafe_code)]

mod scsi;

pub(crate) use scsi::ScsiSettings;

use std::collections::HashMap;
use std::ffi::{OsStr, c_void};
use std::fs::File;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetVolumePathNameW,
    GetVolumePathNamesForVolumeNameW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DISK_GEOMETRY_EX, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_STORAGE_QUERY_PROPERTY,
    PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
    StorageDeviceProperty, VOLUME_DISK_EXTENTS,
};
use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;

use crate::align::{AlignedBuf, read_via_bounce};
use crate::device::{Device, DeviceInfo, DeviceKind, Route};
use crate::error::{DeviceError, Result, classify_read_error};

/// バウンスバッファの大きさ。1 回の生読み込みの上限でもある。
const BOUNCE_SIZE: usize = 1 << 20;
/// 非バッファ IO 用のアドレス整列。物理セクタサイズより大きく取っておけば安全。
const BOUNCE_ALIGN: usize = 4096;
/// 走査する `\\.\PhysicalDriveN` の上限。
const MAX_PHYSICAL_DRIVES: u32 = 64;
/// セクタサイズが取れなかったときの仮定値。
const FALLBACK_BLOCK_SIZE: u32 = 512;

// windows-sys の型名の揺れを避けるため、単純な定数は自前で持つ。
const GENERIC_READ: u32 = 0x8000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
/// windows-sys が出力していないので自前で持つ(winioctl.h の
/// `CTL_CODE(IOCTL_VOLUME_BASE, 0, METHOD_BUFFERED, FILE_ANY_ACCESS)`)。
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SHARING_VIOLATION: i32 = 32;
/// USB バス。リムーバブル判定に使う。
const BUS_TYPE_USB: i32 = 0x07;
/// SD カード。
const BUS_TYPE_SD: i32 = 0x0C;
/// MMC。
const BUS_TYPE_MMC: i32 = 0x0D;

/// Windows の物理ドライブをバックエンドにした [`Device`]。
///
/// 読み取り専用。書き込み経路は持たない(PLAN.md 6章 1項)。
#[derive(Debug)]
pub struct WindowsDevice {
    inner: Mutex<Inner>,
    path: PathBuf,
    len: u64,
    info: DeviceInfo,
    /// SCSI パススルーの設定。開き直すときにも同じ設定で開く。
    scsi_settings: Option<ScsiSettings>,
}

#[derive(Debug)]
struct Inner {
    file: File,
    /// 別経路のハンドル(バッファ付き)。要るまで開かない(PLAN.md 11.5)。
    alternate: Option<File>,
    /// SCSI パススルーの読み込み口(PLAN.md 11.6)。`--scsi` のときだけ。
    scsi: Option<scsi::ScsiReader>,
    bounce: AlignedBuf,
}

impl WindowsDevice {
    /// デバイスを読み取り専用で開く。
    ///
    /// `id` は `\\.\PhysicalDrive2` か、単なるドライブ番号 `2` でもよい。
    pub fn open(id: &str) -> Result<Self> {
        Self::open_with(id, None)
    }

    /// SCSI パススルーを使う設定で開く(PLAN.md 11.6)。
    ///
    /// パススルーが使えない個体(SD ホストコントローラ直結など)では警告を出し、
    /// 従来の `ReadFile` で読む。どちらで読んでいるかは [`WindowsDevice::read_method`] で分かる。
    pub(crate) fn open_with(id: &str, scsi_settings: Option<ScsiSettings>) -> Result<Self> {
        let path = physical_drive_path(id);
        let file = open_for_read(&path)?;

        let system = system_disk_numbers();
        let number = drive_number(id);
        let mut info = match number {
            Some(n) => describe_drive(n, &system).unwrap_or_else(|| fallback_info(&path)),
            None => fallback_info(&path),
        };
        if info.size_bytes == 0 || info.block_size == 0 {
            // 照会に失敗していたら、開いたハンドルから取り直す。
            if let Some((size, block)) = drive_geometry(&file) {
                info.size_bytes = size;
                info.block_size = block;
            }
        }
        let len = info.size_bytes;
        let block_size = if info.block_size == 0 {
            FALLBACK_BLOCK_SIZE
        } else {
            info.block_size
        };
        info.block_size = block_size;

        // 起動ディスクは復旧元にできない(PLAN.md 6章 3項)。書き込み権付きのハンドルも開かない。
        let scsi = scsi_settings
            .filter(|_| !info.is_system_disk)
            .and_then(|settings| open_scsi(&path, block_size, settings));
        Ok(Self {
            inner: Mutex::new(Inner {
                file,
                alternate: None,
                scsi,
                bounce: AlignedBuf::new(BOUNCE_SIZE, BOUNCE_ALIGN),
            }),
            path,
            len,
            info,
            scsi_settings,
        })
    }

    /// いまの読み込み方の説明。SCSI パススルーを使っていればその概要。
    pub fn read_method(&self) -> String {
        let inner = self.inner.lock().expect("WindowsDevice poisoned");
        match &inner.scsi {
            Some(reader) => reader.summary(),
            None => "ReadFile (FILE_FLAG_NO_BUFFERING)".to_string(),
        }
    }

    /// 開いているデバイスのパス。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Device for WindowsDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.read_at_via(Route::Primary, offset, buf)
    }

    /// Windows の別経路は `FILE_FLAG_NO_BUFFERING` を外したハンドル(PLAN.md 11.5)。
    ///
    /// 非バッファ IO は要求がほぼそのままデバイスへ行く。バッファ付きなら
    /// キャッシュマネージャ側の経路を通るので、同じセクタでも通ることがある。
    ///
    /// SCSI パススルーを使っているとき(PLAN.md 11.6)は、通常経路が READ、
    /// 別経路が FUA 付きの READ(ブリッジのキャッシュを迂回してメディアから読ませる)になる。
    fn read_at_via(&self, route: Route, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let mut inner = self.inner.lock().expect("WindowsDevice poisoned");
        if inner.scsi.is_some() {
            let Inner { scsi, bounce, .. } = &mut *inner;
            let reader = scsi.as_ref().expect("SCSI の読み込み口");
            let fua = route == Route::Alternate;
            return read_via_bounce(
                offset,
                buf,
                self.len,
                self.info.block_size,
                bounce.as_mut_slice(),
                |aligned, dst| reader.read(aligned, dst, fua),
            );
        }
        if route == Route::Alternate && inner.alternate.is_none() {
            inner.alternate = Some(open_buffered(&self.path)?);
        }
        let Inner {
            file,
            alternate,
            bounce,
            ..
        } = &mut *inner;
        let file = match route {
            Route::Primary => file,
            Route::Alternate => alternate.as_mut().expect("別経路のハンドル"),
        };
        let block_size = self.info.block_size;
        read_via_bounce(
            offset,
            buf,
            self.len,
            block_size,
            bounce.as_mut_slice(),
            |aligned, dst| loop {
                match file.seek_read(dst, aligned) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(classify_read_error(aligned, dst.len(), e)),
                }
            },
        )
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
        true
    }

    fn reopen(&self) -> Result<bool> {
        let mut inner = self.inner.lock().expect("WindowsDevice poisoned");
        inner.file = open_for_read(&self.path)?;
        // 別経路も固まっていることがあるので、次に要るときに開き直させる。
        inner.alternate = None;
        // パススルーのハンドルも作り直す。抜き差しの後ならエラー回復ページも元に戻っているので、
        // 指定があれば書き換え直す。
        inner.scsi = self
            .scsi_settings
            .and_then(|settings| open_scsi(&self.path, self.info.block_size, settings));
        Ok(true)
    }
}

/// SCSI パススルーの読み込み口を開く。使えなければ警告して `None`(`ReadFile` で続ける)。
fn open_scsi(path: &Path, block_size: u32, settings: ScsiSettings) -> Option<scsi::ScsiReader> {
    match scsi::ScsiReader::open(path, block_size, BOUNCE_ALIGN, BOUNCE_SIZE, settings) {
        Ok(reader) => {
            tracing::info!(path = %path.display(), "{}", reader.summary());
            Some(reader)
        }
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "SCSI パススルーが使えないので、通常の読み込みで続ける"
            );
            None
        }
    }
}

/// SCSI パススルーで読めるか確かめ、使う場合の概要を返す(PLAN.md 11.6)。
///
/// 開いて確かめるだけで、読み込みはしない。`settings.limit_recovery` が立っていれば
/// エラー回復ページの書き換えもここで行う(保存しないので抜き差しで元に戻る)。
pub fn probe_scsi(id: &str, settings: ScsiSettings) -> Result<String> {
    let path = physical_drive_path(id);
    // 起動ディスクには書き込み権付きのハンドルを開かない(PLAN.md 6章 3項)。
    if drive_number(id).is_some_and(|n| system_disk_numbers().contains(&n)) {
        return Err(DeviceError::Unsupported(format!(
            "{} は起動ディスクなので SCSI パススルーは使わない",
            path.display()
        )));
    }
    let block_size = drive_number(id)
        .and_then(|n| describe_drive(n, &[]))
        .map(|i| i.block_size)
        .filter(|b| *b > 0)
        .unwrap_or(FALLBACK_BLOCK_SIZE);
    scsi::ScsiReader::open(&path, block_size, BOUNCE_ALIGN, BOUNCE_SIZE, settings)
        .map(|reader| reader.summary())
        .map_err(|e| match e.raw_os_error() {
            Some(ERROR_ACCESS_DENIED) => DeviceError::PermissionDenied { path, source: e },
            _ => DeviceError::Unsupported(format!("SCSI パススルーが使えない: {e}")),
        })
}

/// デバイスを開く(PLAN.md 11.6 の SCSI パススルーの指定つき)。
pub fn open_device_with(id: &str, scsi_settings: Option<ScsiSettings>) -> Result<Box<dyn Device>> {
    Ok(Box::new(WindowsDevice::open_with(id, scsi_settings)?))
}

/// 物理ドライブを列挙する。
///
/// 起動ディスクも一覧には出すが [`DeviceInfo::is_system_disk`] を立てる
/// (PLAN.md 5.1 / 6章 3項)。
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    let system = system_disk_numbers();
    let mut letters = mount_points_by_disk(all_volume_names().into_iter().map(|name| {
        let disks = disk_numbers_of_device(name.trim_end_matches('\\'));
        (volume_letters(&name), disks)
    }));
    let mut out = Vec::new();
    for n in 0..MAX_PHYSICAL_DRIVES {
        if let Some(mut info) = describe_drive(n, &system) {
            info.mount_points = letters.remove(&n).unwrap_or_default();
            out.push(info);
        }
    }
    Ok(out)
}

/// ボリュームごとの (マウント先, 載っているディスク番号) から、ディスクごとのマウント先を引く。
///
/// マウント先は `E:\` を `E:` のように末尾の `\` を落とし、ドライブレターを先、
/// フォルダのマウントポイントを後にして並べる(docs/windows-plan.md B-1)。
/// 複数のディスクにまたがるボリューム(スパン)は、どのディスクにも載せる。
fn mount_points_by_disk(
    volumes: impl IntoIterator<Item = (Vec<String>, Vec<u32>)>,
) -> HashMap<u32, Vec<String>> {
    let mut map: HashMap<u32, Vec<String>> = HashMap::new();
    for (mounts, disks) in volumes {
        for disk in disks {
            let entry = map.entry(disk).or_default();
            for m in &mounts {
                let m = m.trim_end_matches('\\');
                if !m.is_empty() && !entry.iter().any(|e| e.eq_ignore_ascii_case(m)) {
                    entry.push(m.to_string());
                }
            }
        }
    }
    for list in map.values_mut() {
        // `E:` のような 2 文字のドライブレターを先に、残りは名前順。
        list.sort_by_key(|m| (!is_drive_letter(m), m.to_ascii_uppercase()));
    }
    map.retain(|_, list| !list.is_empty());
    map
}

/// `E:` の形か。
fn is_drive_letter(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// デバイスを開く。`id` は [`list_devices`] が返す `DeviceInfo::id`。
pub fn open_device(id: &str) -> Result<Box<dyn Device>> {
    Ok(Box::new(WindowsDevice::open(id)?))
}

/// パスが載っている物理ドライブの ID(`\\.\PhysicalDrive2`)。
pub fn disk_id_for_path(path: &Path) -> Option<String> {
    let root = volume_path_name(path)?;
    let numbers = disk_numbers_of_volume(&root);
    numbers.first().map(|n| format!(r"\\.\PhysicalDrive{n}"))
}

/// アンマウントの効果を保つためのもの。ロックしたボリュームのハンドルを持つ。
///
/// ボリュームのロックはハンドルを閉じると外れ、次のアクセスで OS が
/// 自動的にマウントし直す。だから作業が終わるまでこれを落としてはいけない。
#[derive(Debug)]
pub struct UnmountHold {
    _volumes: Vec<File>,
}

/// ディスク上のボリュームをロックして外す。
///
/// マウント中でも `\\.\PhysicalDriveN` は読めるが、Windows はマウント中の
/// ボリュームに勝手に書く(`System Volume Information`、ダーティビット、
/// インデクサ)。「復旧元に書き込まない」(PLAN.md 6章 1項)を OS の書き込みまで
/// 含めて守るため、作業中はロックして外しておく。
///
/// ロックできなかったボリュームはエラーにせず、理由を添えて返す。
/// マウントされたままでも読み込みはできるので、続けるかは呼び出し側が決める。
pub fn unmount_device(id: &str) -> Result<(UnmountHold, Vec<crate::LockFailure>)> {
    let Some(number) = drive_number(id) else {
        return Err(DeviceError::NotFound(id.to_string()));
    };
    let mut held = Vec::new();
    let mut failed = Vec::new();
    for volume in volumes_on_disk(number) {
        match lock_and_dismount(&volume.device_path) {
            Ok(file) => {
                tracing::info!(volume = %volume.label, "ボリュームをロックして外した");
                held.push(file);
            }
            Err(e) => {
                tracing::warn!(volume = %volume.label, error = %e, "ボリュームをロックできない");
                failed.push(crate::LockFailure {
                    volume: volume.label,
                    reason: lock_failure_reason(&e),
                });
            }
        }
    }
    Ok((UnmountHold { _volumes: held }, failed))
}

/// ロックを取りに行く回数と間隔。エクスプローラのサムネイル作成などで
/// 一瞬だけ掴まれていることがあるので、すぐには諦めない。
const LOCK_ATTEMPTS: u32 = 10;
const LOCK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(300);

/// winioctl.h の `FSCTL_LOCK_VOLUME` / `FSCTL_DISMOUNT_VOLUME`。
const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
const GENERIC_WRITE: u32 = 0x4000_0000;

/// ボリュームをロックして外し、ロックを保つハンドルを返す。
fn lock_and_dismount(device_path: &str) -> io::Result<File> {
    // 読み取りだけのハンドルでロックできるファイルシステムもあるので、まずそれで試す。
    // 断られたら、ロックのためだけに書き込み権付きで開き直す。どちらのハンドルでも
    // 書き込み IO は一切出さない(ロックとディスマウントの FSCTL だけ)。
    let read_only = open_handle(device_path, GENERIC_READ, 0)?;
    if fsctl(&read_only, FSCTL_LOCK_VOLUME).is_ok() {
        dismount(&read_only, device_path);
        return Ok(read_only);
    }
    let file = open_handle(device_path, GENERIC_READ | GENERIC_WRITE, 0).unwrap_or(read_only);
    let mut last = io::Error::from_raw_os_error(ERROR_ACCESS_DENIED);
    for attempt in 0..LOCK_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(LOCK_INTERVAL);
        }
        match fsctl(&file, FSCTL_LOCK_VOLUME) {
            Ok(()) => {
                dismount(&file, device_path);
                return Ok(file);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// ロック済みのボリュームを外す。外せなくてもロックは効いているので、記録だけする。
fn dismount(file: &File, device_path: &str) {
    if let Err(e) = fsctl(file, FSCTL_DISMOUNT_VOLUME) {
        tracing::warn!(volume = device_path, error = %e, "ロックはできたがディスマウントできない");
    }
}

fn fsctl(file: &File, code: u32) -> io::Result<()> {
    let mut empty = [0u8; 0];
    match device_io_control(file, code, None, &mut empty) {
        Some(_) => Ok(()),
        None => Err(io::Error::last_os_error()),
    }
}

fn lock_failure_reason(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(ERROR_ACCESS_DENIED) | Some(ERROR_SHARING_VIOLATION) => {
            "ほかのプログラムがこのドライブを開いている".to_string()
        }
        _ => e.to_string(),
    }
}

/// ディスク上のボリューム 1 つ分。
#[derive(Debug)]
struct VolumeOnDisk {
    /// 開くためのパス(`\\?\Volume{GUID}`。末尾の `\` なし)。
    device_path: String,
    /// 利用者に見せる名前(`E:`)。ドライブレターがなければ `device_path`。
    label: String,
}

/// 物理ドライブ `number` に載っているボリュームの一覧。
fn volumes_on_disk(number: u32) -> Vec<VolumeOnDisk> {
    let mut out = Vec::new();
    for name in all_volume_names() {
        // FindFirstVolumeW は末尾に `\` を付けて返す。ボリュームそのものを開くには外す。
        let device_path = name.trim_end_matches('\\').to_string();
        if !disk_numbers_of_device(&device_path).contains(&number) {
            continue;
        }
        let label = volume_letters(&name)
            .into_iter()
            .next()
            .map(|p| p.trim_end_matches('\\').to_string())
            .unwrap_or_else(|| device_path.clone());
        out.push(VolumeOnDisk { device_path, label });
    }
    out
}

/// システムにある全ボリュームの GUID パス(`\\?\Volume{GUID}\`)。
fn all_volume_names() -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = [0u16; 64];
    // SAFETY: buf は出力用の固定長バッファで、長さも渡している。
    let handle = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
    if handle == INVALID_HANDLE_VALUE {
        return out;
    }
    loop {
        out.push(from_wide_nul(&buf));
        // SAFETY: handle は FindFirstVolumeW が返した有効な検索ハンドル。
        if unsafe { FindNextVolumeW(handle, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: 上で得た検索ハンドルを 1 度だけ閉じる。
    unsafe { FindVolumeClose(handle) };
    out
}

/// ボリュームのマウント先(`E:\` やフォルダのマウントポイント)。
fn volume_letters(volume_name: &str) -> Vec<String> {
    let name = wide(volume_name);
    let mut buf = vec![0u16; 1024];
    let mut needed = 0u32;
    // SAFETY: name は NUL 終端、buf は出力用で長さも渡している。
    let ok = unsafe {
        GetVolumePathNamesForVolumeNameW(
            name.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return Vec::new();
    }
    // NUL 区切りで並び、空文字列で終わる。
    buf.split(|c| *c == 0)
        .take_while(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

fn from_wide_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

// ---- 内部ヘルパ ----------------------------------------------------------

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn physical_drive_path(id: &str) -> PathBuf {
    match drive_number(id) {
        Some(n) => PathBuf::from(format!(r"\\.\PhysicalDrive{n}")),
        None => PathBuf::from(id),
    }
}

/// デバイスが存在するか。
///
/// 抜き差しの検知に使う(PLAN.md 11.3)。アクセス権 0 で開くだけで IO は出さないので、
/// 読み込みが返ってこなくなっている個体でもここは返る。
pub fn device_present(id: &str) -> bool {
    let path = physical_drive_path(id);
    open_for_query(&path.to_string_lossy()).is_some()
}

/// `\\.\PhysicalDrive2` / `PhysicalDrive2` / `2` からドライブ番号を取り出す。
fn drive_number(id: &str) -> Option<u32> {
    let digits: String = id
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    digits.parse().ok()
}

/// アクセス権 0 で開く照会用ハンドル。管理者権限は不要。
fn open_for_query(path: &str) -> Option<File> {
    open_handle(path, 0, 0).ok()
}

fn open_for_read(path: &Path) -> Result<File> {
    let path_str = path.to_string_lossy().into_owned();
    open_handle(&path_str, GENERIC_READ, FILE_FLAG_NO_BUFFERING).map_err(|e| {
        match e.raw_os_error() {
            Some(ERROR_ACCESS_DENIED) => DeviceError::PermissionDenied {
                path: path.to_path_buf(),
                source: e,
            },
            Some(ERROR_SHARING_VIOLATION) => DeviceError::Busy {
                path: path.to_path_buf(),
            },
            _ if e.kind() == io::ErrorKind::NotFound => DeviceError::NotFound(path_str.clone()),
            _ => DeviceError::Io {
                offset: 0,
                len: 0,
                source: e,
            },
        }
    })
}

/// 別経路用に、バッファ付き(`FILE_FLAG_NO_BUFFERING` なし)で開く(PLAN.md 11.5)。
fn open_buffered(path: &Path) -> Result<File> {
    let path_str = path.to_string_lossy().into_owned();
    open_handle(&path_str, GENERIC_READ, 0).map_err(|e| DeviceError::Io {
        offset: 0,
        len: 0,
        source: e,
    })
}

fn open_handle(path: &str, access: u32, flags: u32) -> io::Result<File> {
    let wide_path = wide(path);
    // SAFETY: wide_path は NUL 終端の UTF-16。他の引数は Win32 の規定値。
    let handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW が返した有効なハンドルの所有権を File に渡す。
    // 以降のクローズは File の Drop が行う。
    Ok(unsafe { File::from_raw_handle(handle as _) })
}

/// `DeviceIoControl` の薄いラッパ。成功したら書き戻されたバイト数を返す。
fn device_io_control(
    file: &File,
    code: u32,
    input: Option<&[u8]>,
    output: &mut [u8],
) -> Option<usize> {
    let mut returned: u32 = 0;
    let (in_ptr, in_len) = match input {
        Some(buf) => (buf.as_ptr() as *const c_void, buf.len() as u32),
        None => (std::ptr::null(), 0),
    };
    // SAFETY: 入出力バッファはどちらも有効なスライスで、長さも実際の値を渡している。
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as _,
            code,
            in_ptr,
            in_len,
            output.as_mut_ptr() as *mut c_void,
            output.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(returned as usize)
}

/// `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX` から (総サイズ, セクタサイズ)。
fn drive_geometry(file: &File) -> Option<(u64, u32)> {
    let mut buf = [0u8; 256];
    device_io_control(file, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, None, &mut buf)?;
    if size_of::<DISK_GEOMETRY_EX>() > buf.len() {
        return None;
    }
    // SAFETY: DeviceIoControl が DISK_GEOMETRY_EX を書き込んだバッファを読み出す。
    // 構造体はサイズが判明していて、buf は十分な大きさと整列を持つ。
    let geo: DISK_GEOMETRY_EX = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const _) };
    let size = geo.DiskSize as u64;
    let block = geo.Geometry.BytesPerSector;
    Some((
        size,
        if block == 0 {
            FALLBACK_BLOCK_SIZE
        } else {
            block
        },
    ))
}

/// `IOCTL_STORAGE_QUERY_PROPERTY` の結果(製品名, シリアル, リムーバブルか)。
fn storage_descriptor(file: &File) -> Option<(String, Option<String>, bool)> {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    // SAFETY: STORAGE_PROPERTY_QUERY は POD なので、そのままバイト列として渡せる。
    let query_bytes = unsafe {
        std::slice::from_raw_parts(
            (&query as *const STORAGE_PROPERTY_QUERY) as *const u8,
            size_of::<STORAGE_PROPERTY_QUERY>(),
        )
    };

    let mut buf = vec![0u8; 1024];
    let written = device_io_control(
        file,
        IOCTL_STORAGE_QUERY_PROPERTY,
        Some(query_bytes),
        &mut buf,
    )?;
    if written < size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
        return None;
    }
    // SAFETY: 上で必要バイト数が書き戻されたことを確認済み。
    let desc: STORAGE_DEVICE_DESCRIPTOR =
        unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const _) };

    let vendor = ansi_at(&buf, desc.VendorIdOffset as usize);
    let product = ansi_at(&buf, desc.ProductIdOffset as usize);
    let serial = ansi_at(&buf, desc.SerialNumberOffset as usize);

    let name = match (vendor, product) {
        (Some(v), Some(p)) => format!("{v} {p}").trim().to_string(),
        (None, Some(p)) => p,
        (Some(v), None) => v,
        (None, None) => String::new(),
    };
    let removable =
        desc.RemovableMedia || matches!(desc.BusType, BUS_TYPE_USB | BUS_TYPE_SD | BUS_TYPE_MMC);
    Some((name, serial, removable))
}

/// 記述子バッファ内のオフセットにある NUL 終端 ANSI 文字列。
fn ansi_at(buf: &[u8], offset: usize) -> Option<String> {
    if offset == 0 || offset >= buf.len() {
        return None;
    }
    let bytes = &buf[offset..];
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    let s = String::from_utf8_lossy(&bytes[..end]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn describe_drive(number: u32, system: &[u32]) -> Option<DeviceInfo> {
    let id = format!(r"\\.\PhysicalDrive{number}");
    let file = open_for_query(&id)?;

    let (size, block) = drive_geometry(&file).unwrap_or((0, FALLBACK_BLOCK_SIZE));
    let (name, serial, removable) = storage_descriptor(&file)
        .unwrap_or_else(|| (format!("PhysicalDrive{number}"), None, false));

    let display = if name.is_empty() {
        format!("PhysicalDrive{number}")
    } else {
        name
    };
    let mut info = DeviceInfo::new(id, display, DeviceKind::PhysicalDisk, size, block);
    info.removable = removable;
    info.serial = serial;
    info.is_system_disk = system.contains(&number);
    Some(info)
}

fn fallback_info(path: &Path) -> DeviceInfo {
    DeviceInfo::new(
        path.to_string_lossy().into_owned(),
        path.to_string_lossy().into_owned(),
        DeviceKind::PhysicalDisk,
        0,
        FALLBACK_BLOCK_SIZE,
    )
}

/// Windows ディレクトリのあるボリュームが載っている物理ドライブ番号。
fn system_disk_numbers() -> Vec<u32> {
    let mut buf = [0u16; 260];
    // SAFETY: buf は呼び出し先が書き込む固定長バッファ。長さも渡している。
    let len = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len > buf.len() {
        return Vec::new();
    }
    let windows_dir = std::ffi::OsString::from_wide(&buf[..len]);
    let Some(root) = volume_path_name(Path::new(&windows_dir)) else {
        return Vec::new();
    };
    disk_numbers_of_volume(&root)
}

/// パスが属するボリュームのマウントルート(`C:\` など)。
fn volume_path_name(path: &Path) -> Option<String> {
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut buf = [0u16; 260];
    // SAFETY: wide_path は NUL 終端、buf は出力用の固定長バッファ。
    let ok = unsafe { GetVolumePathNameW(wide_path.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    Some(
        std::ffi::OsString::from_wide(&buf[..end])
            .to_string_lossy()
            .into_owned(),
    )
}

/// ボリューム(`C:\`)が載っている物理ドライブ番号の一覧。
fn disk_numbers_of_volume(root: &str) -> Vec<u32> {
    let trimmed = root.trim_end_matches('\\');
    if trimmed.is_empty() {
        return Vec::new();
    }
    disk_numbers_of_device(&format!(r"\\.\{trimmed}"))
}

/// ボリュームのデバイスパス(`\\.\C:` / `\\?\Volume{GUID}`)が載っている物理ドライブ番号。
fn disk_numbers_of_device(device_path: &str) -> Vec<u32> {
    let Some(file) = open_for_query(device_path) else {
        return Vec::new();
    };
    // 複数エクステント(スパンボリューム)に備えて広めに取る。
    let mut buf = vec![0u8; 1024];
    let Some(_) = device_io_control(&file, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, None, &mut buf)
    else {
        return Vec::new();
    };
    // SAFETY: VOLUME_DISK_EXTENTS が書き戻されたバッファを読む。
    let extents: VOLUME_DISK_EXTENTS =
        unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const _) };
    let count = extents.NumberOfDiskExtents.min(8) as usize;

    let mut out = Vec::with_capacity(count);
    let base = std::mem::offset_of!(VOLUME_DISK_EXTENTS, Extents);
    let stride = size_of::<windows_sys::Win32::System::Ioctl::DISK_EXTENT>();
    for i in 0..count {
        let at = base + i * stride;
        if at + stride > buf.len() {
            break;
        }
        // SAFETY: 上で範囲を確認した位置から DISK_EXTENT を 1 個読み出す。
        let extent: windows_sys::Win32::System::Ioctl::DISK_EXTENT =
            unsafe { std::ptr::read_unaligned(buf.as_ptr().add(at) as *const _) };
        out.push(extent.DiskNumber);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_drive_numbers() {
        assert_eq!(drive_number(r"\\.\PhysicalDrive2"), Some(2));
        assert_eq!(drive_number("PhysicalDrive13"), Some(13));
        assert_eq!(drive_number("2"), Some(2));
        assert_eq!(drive_number("disk"), None);
    }

    #[test]
    fn builds_device_paths() {
        assert_eq!(
            physical_drive_path("2"),
            PathBuf::from(r"\\.\PhysicalDrive2")
        );
        assert_eq!(
            physical_drive_path(r"\\.\PhysicalDrive2"),
            PathBuf::from(r"\\.\PhysicalDrive2")
        );
    }

    #[test]
    fn reads_ansi_strings_from_descriptor_buffer() {
        let mut buf = vec![0u8; 32];
        buf[8..14].copy_from_slice(b"SanDsk");
        assert_eq!(ansi_at(&buf, 8).as_deref(), Some("SanDsk"));
        assert_eq!(ansi_at(&buf, 0), None);
        assert_eq!(ansi_at(&buf, 999), None);
    }

    #[test]
    fn groups_mount_points_by_disk() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let map = mount_points_by_disk([
            // 2 番のディスクに 3 つのボリューム。フォルダのマウントポイントは後に回る。
            (s(&[r"C:\mnt\usb\"]), vec![2]),
            (s(&[r"F:\"]), vec![2]),
            (s(&[r"E:\"]), vec![2]),
            // マウントされていないボリュームは何も足さない。
            (Vec::new(), vec![3]),
            // スパンボリュームは両方のディスクに載る。
            (s(&[r"G:\"]), vec![4, 5]),
            // 同じマウント先が重なっても 1 回だけ。
            (s(&[r"e:\"]), vec![2]),
        ]);
        assert_eq!(map[&2], s(&["E:", "F:", r"C:\mnt\usb"]));
        assert!(!map.contains_key(&3));
        assert_eq!(map[&4], s(&["G:"]));
        assert_eq!(map[&5], s(&["G:"]));
    }

    #[test]
    fn recognizes_drive_letters() {
        assert!(is_drive_letter("E:"));
        assert!(is_drive_letter("e:"));
        assert!(!is_drive_letter(r"E:\"));
        assert!(!is_drive_letter(r"C:\mnt"));
        assert!(!is_drive_letter("1:"));
    }

    #[test]
    fn lists_the_system_drive_letter() {
        // 起動ディスクには Windows ディレクトリのドライブレターが付いているはず。
        // 照会は権限なしで動くので CI でも確かめられる。
        let devices = list_devices().expect("列挙は失敗しない");
        let Some(system) = devices.iter().find(|d| d.is_system_disk) else {
            return;
        };
        let mut windows_dir = [0u16; 260];
        // SAFETY: 出力用の固定長バッファ。
        let len = unsafe { GetWindowsDirectoryW(windows_dir.as_mut_ptr(), 260) } as usize;
        let letter = String::from_utf16_lossy(&windows_dir[..2.min(len)]);
        assert!(
            system
                .mount_points
                .iter()
                .any(|m| m.eq_ignore_ascii_case(&letter)),
            "{letter} が {:?} にない",
            system.mount_points
        );
    }

    #[test]
    fn reads_nul_terminated_wide_strings() {
        let buf: Vec<u16> = "E:\\\0junk".encode_utf16().collect();
        assert_eq!(from_wide_nul(&buf), "E:\\");
        let full: Vec<u16> = "abc".encode_utf16().collect();
        assert_eq!(from_wide_nul(&full), "abc");
    }

    #[test]
    fn finds_the_volumes_on_the_system_disk() {
        // 起動ディスクには Windows ディレクトリのボリュームが必ず載っている。
        // 照会は権限なしで動くので CI でも確かめられる。
        let system = system_disk_numbers();
        let Some(&number) = system.first() else {
            return;
        };
        let volumes = volumes_on_disk(number);
        let mut windows_dir = [0u16; 260];
        // SAFETY: 出力用の固定長バッファ。
        let len = unsafe { GetWindowsDirectoryW(windows_dir.as_mut_ptr(), 260) } as usize;
        let letter = String::from_utf16_lossy(&windows_dir[..2.min(len)]);
        assert!(
            volumes
                .iter()
                .any(|v| v.label.eq_ignore_ascii_case(&letter)),
            "{letter} が {volumes:?} にない"
        );
        for v in &volumes {
            assert!(v.device_path.starts_with(r"\\?\Volume{"));
            assert!(!v.device_path.ends_with('\\'));
        }
    }

    /// 実ディスクで、ロックして外し、手放すと戻ることを確かめる。
    ///
    /// 管理者の PowerShell で、取り外してよい USB メモリの番号を渡して流す:
    /// `$env:OFR_TEST_UNMOUNT_DISK=2; cargo test -p ofr-device -- --ignored unmounts_a_real_disk`
    #[test]
    #[ignore = "管理者権限と取り外し可能なディスクが要る"]
    fn unmounts_a_real_disk() {
        let number: u32 = std::env::var("OFR_TEST_UNMOUNT_DISK")
            .expect("OFR_TEST_UNMOUNT_DISK にディスク番号を入れる")
            .parse()
            .expect("ディスク番号");
        assert!(
            !system_disk_numbers().contains(&number),
            "起動ディスクでは試さない"
        );
        let volumes = volumes_on_disk(number);
        assert!(!volumes.is_empty(), "ボリュームが見つからない");
        let (hold, failed) = unmount_device(&number.to_string()).expect("アンマウント");
        assert!(failed.is_empty(), "外せなかった: {failed:?}");
        assert_eq!(hold._volumes.len(), volumes.len());
        drop(hold);
    }

    /// 実ディスクで、SCSI パススルーで読めること、ReadFile と同じ中身が返ることを確かめる。
    ///
    /// 管理者の PowerShell で、取り外してよい USB メモリの番号を渡して流す:
    /// `$env:OFR_TEST_SCSI_DISK=2; cargo test -p ofr-device -- --ignored reads_a_real_disk_via_scsi --nocapture`
    #[test]
    fn never_probes_the_system_disk() {
        // 起動ディスクには書き込み権付きのハンドルを開かない。権限の有無より先に断る。
        let Some(&number) = system_disk_numbers().first() else {
            return;
        };
        let settings = ScsiSettings {
            command_timeout: std::time::Duration::from_secs(1),
            limit_recovery: true,
        };
        let err = probe_scsi(&number.to_string(), settings).unwrap_err();
        assert!(matches!(err, DeviceError::Unsupported(_)), "{err}");
    }

    #[test]
    #[ignore = "管理者権限と USB 接続のディスクが要る"]
    fn reads_a_real_disk_via_scsi() {
        let number: u32 = std::env::var("OFR_TEST_SCSI_DISK")
            .expect("OFR_TEST_SCSI_DISK にディスク番号を入れる")
            .parse()
            .expect("ディスク番号");
        assert!(
            !system_disk_numbers().contains(&number),
            "起動ディスクでは試さない"
        );
        let settings = ScsiSettings {
            command_timeout: std::time::Duration::from_secs(10),
            limit_recovery: false,
        };
        let summary = probe_scsi(&number.to_string(), settings).expect("パススルーが使える");
        println!("{summary}");

        let plain = WindowsDevice::open(&number.to_string()).expect("ReadFile で開く");
        let scsi = WindowsDevice::open_with(&number.to_string(), Some(settings)).expect("開く");
        assert!(
            scsi.read_method().starts_with("SCSI"),
            "{}",
            scsi.read_method()
        );
        // 先頭、途中の半端な位置、末尾をまたぐ読み込みで比べる。
        let len = plain.len();
        for (offset, size) in [(0u64, 1 << 20), (123_456, 70_000), (len - 4096, 8192)] {
            let mut a = vec![0u8; size];
            let mut b = vec![0u8; size];
            let na = plain.read_at(offset, &mut a).expect("ReadFile");
            let nb = scsi.read_at(offset, &mut b).expect("SCSI READ");
            assert_eq!(na, nb, "offset {offset}");
            assert!(a[..na] == b[..nb], "offset {offset} の中身が違う");
            let nf = scsi
                .read_at_via(Route::Alternate, offset, &mut b)
                .expect("FUA 付き READ");
            assert!(a[..na] == b[..nf], "offset {offset} の中身が違う (FUA)");
        }
    }

    #[test]
    fn enumerates_without_admin_rights() {
        // 列挙は照会ハンドル(アクセス権 0)なので権限なしでも失敗しない。
        let devices = list_devices().expect("列挙は失敗しない");
        for d in &devices {
            assert!(d.block_size >= 1);
        }
    }
}
