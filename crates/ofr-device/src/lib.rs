//! Open File Recovery の生デバイスアクセス層。
//!
//! 全クレートの土台。実デバイス・ディスクイメージ・テスト用モックを
//! [`Device`] という一つの読み取り専用 trait で扱う。
//!
//! ```
//! use ofr_device::{Device, MockDevice};
//!
//! let dev = MockDevice::builder(4096).pattern().bad_range(1024, 512).build();
//! let mut buf = [0u8; 512];
//!
//! // 健全な領域は読める。
//! assert_eq!(dev.read_at(0, &mut buf).unwrap(), 512);
//! // 不良領域はメディアエラーになる。
//! assert!(dev.read_at(1024, &mut buf).unwrap_err().is_media());
//! ```
//!
//! # 安全原則
//!
//! このクレートは**読み込みしか行わない**。復旧元デバイスへの書き込み経路を
//! コンパイル時点で存在させないため、[`Device`] に書き込みメソッドを足さないこと
//! (PLAN.md 6章 1項)。

// unsafe は OS の FFI (Phase 1 の Windows/macOS 実装) でのみ、モジュール単位の
// #[allow(unsafe_code)] で明示的に解禁する。
#![deny(unsafe_code)]

pub mod align;
pub mod broker;
mod device;
mod error;
mod file;
#[cfg(feature = "mock")]
mod mock;
mod scsi;
mod slice;
mod sys;
mod timeout;

pub use device::{Device, DeviceInfo, DeviceKind, Route};
pub use error::{DeviceError, Result};
pub use file::{DEFAULT_BLOCK_SIZE, FileDevice};
#[cfg(feature = "mock")]
pub use mock::{MockDevice, MockDeviceBuilder, MockStats};
pub use slice::SliceDevice;
pub use timeout::{DEFAULT_IO_TIMEOUT, DEFAULT_MAX_ABANDONED, DeviceFactory, TimeoutDevice};

#[cfg(target_os = "macos")]
pub use sys::macos::MacDevice;
#[cfg(windows)]
pub use sys::windows::WindowsDevice;

/// 接続されている物理デバイスを列挙する。
///
/// 起動ディスクも一覧には出るが [`DeviceInfo::is_system_disk`] が立っていて
/// [`DeviceInfo::is_selectable_as_source`] が偽になる(PLAN.md 6章 3項)。
/// 列挙自体は管理者権限なしでも動く(サイズ等が取れない項目は 0 になる)。
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    sys::platform::list_devices()
}

/// デバイスを読み取り専用で開く。
///
/// `id` は [`list_devices`] が返す [`DeviceInfo::id`](Windows なら
/// `\\.\PhysicalDrive2`、macOS なら `/dev/disk4`)。生デバイスの読み込みには
/// 管理者 / root 権限が必要。
pub fn open_device(id: &str) -> Result<Box<dyn Device>> {
    open_device_with(id, &OpenOptions::default())
}

/// デバイスの開き方の指定。
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct OpenOptions {
    /// SCSI パススルーで読む(Windows のみ。PLAN.md 11.6)。`None` なら従来どおり。
    pub scsi: Option<ScsiOptions>,
}

impl OpenOptions {
    /// SCSI パススルーで読む指定を足す。
    pub fn with_scsi(mut self, scsi: ScsiOptions) -> Self {
        self.scsi = Some(scsi);
        self
    }
}

/// SCSI パススルーの設定(PLAN.md 11.6)。
///
/// パススルーを使うにはデバイスを**書き込み権付きで**開く必要がある(IOCTL の定義による)。
/// 送るコマンドは READ などの決まったものだけで、メディアには書き込まない。
/// それでも既定の読み込み方からは外れるので、利用者が明示したときだけ使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScsiOptions {
    /// READ 1 回のタイムアウト。ドライバ側で打ち切らせる。
    pub command_timeout: std::time::Duration,
    /// エラー回復ページ(MODE SELECT)を書き換えて、デバイス内部のリトライを減らすか。
    /// メディアには書かないがデバイスの設定を変える。保存はしない(電源を入れ直せば戻る)。
    pub limit_recovery: bool,
}

impl ScsiOptions {
    /// 設定を作る。
    pub fn new(command_timeout: std::time::Duration, limit_recovery: bool) -> Self {
        Self {
            command_timeout,
            limit_recovery,
        }
    }

    /// 外側の制限時間([`TimeoutDevice`])より先にドライバ側で打ち切らせるため、
    /// コマンドのタイムアウトを外側より短くそろえる。外側が 0(制限なし)ならそのまま。
    pub fn fit_within(mut self, outer: std::time::Duration) -> Self {
        if !outer.is_zero() && self.command_timeout >= outer {
            self.command_timeout = (outer * 3 / 4).max(std::time::Duration::from_secs(1));
        }
        self
    }
}

/// 開き方を指定してデバイスを開く。
///
/// SCSI パススルーを指定しても、使えない個体(SD ホストコントローラ直結など)では
/// 警告を出して従来の読み込みで続ける。Windows 以外で指定するとエラー。
pub fn open_device_with(id: &str, options: &OpenOptions) -> Result<Box<dyn Device>> {
    if let Some(client) = broker::client() {
        return Ok(Box::new(client.open(id, None, options.scsi)?));
    }
    #[cfg(windows)]
    {
        sys::windows::open_device_with(id, options.scsi.map(scsi_settings))
    }
    #[cfg(not(windows))]
    {
        if options.scsi.is_some() {
            return Err(scsi_unsupported());
        }
        sys::platform::open_device(id)
    }
}

/// SCSI パススルーで読めるか確かめ、使う場合の概要を返す(PLAN.md 11.6)。
///
/// 読み込みはしない。`options.limit_recovery` が立っていればエラー回復ページの書き換えも
/// ここで行う。使えなければ [`DeviceError::Unsupported`] で理由を返すので、呼び出し側は
/// 利用者にそれを見せてから、従来の読み込みで続けるかを決められる。
pub fn probe_scsi(id: &str, options: ScsiOptions) -> Result<String> {
    if let Some(client) = broker::client() {
        return client.probe_scsi(id, options);
    }
    #[cfg(windows)]
    {
        sys::windows::probe_scsi(id, scsi_settings(options))
    }
    #[cfg(not(windows))]
    {
        let _ = (id, options);
        Err(scsi_unsupported())
    }
}

#[cfg(windows)]
fn scsi_settings(options: ScsiOptions) -> sys::windows::ScsiSettings {
    sys::windows::ScsiSettings {
        command_timeout: options.command_timeout,
        limit_recovery: options.limit_recovery,
    }
}

#[cfg(not(windows))]
fn scsi_unsupported() -> DeviceError {
    DeviceError::Unsupported("SCSI パススルーは Windows のみ対応 (PLAN.md 11.7)".to_string())
}

/// 読み込みに制限時間を設けてデバイスを開く(PLAN.md 11.2)。
///
/// 固まったメディアで読み込みが返らなくなっても、`timeout` を過ぎたら
/// [`DeviceError::Timeout`] を返して先へ進む。返らない読み込みを抱えた IO
/// スレッドは見捨てられ、デバイスは開き直される。見捨てた本数が
/// `max_abandoned` に達したら [`DeviceError::Unresponsive`] を返す。
///
/// `timeout` が 0 なら制限時間なし([`open_device`] と同じ挙動)。
pub fn open_device_with_timeout(
    id: &str,
    timeout: std::time::Duration,
    max_abandoned: u32,
) -> Result<Box<dyn Device>> {
    open_device_with_timeout_and(id, timeout, max_abandoned, &OpenOptions::default())
}

/// [`open_device_with_timeout`] に開き方の指定を足したもの。
///
/// SCSI パススルーのコマンドタイムアウトは `timeout` より短くそろえる。ドライバ側で
/// 打ち切れればスレッドを見捨てずに済み、効かない個体では従来どおり見捨てる。
pub fn open_device_with_timeout_and(
    id: &str,
    timeout: std::time::Duration,
    max_abandoned: u32,
    options: &OpenOptions,
) -> Result<Box<dyn Device>> {
    // 分離しているときは、見捨てたスレッドを抱える役も管理者側に任せる。
    if let Some(client) = broker::client() {
        return Ok(Box::new(client.open(
            id,
            Some((timeout, max_abandoned)),
            options.scsi,
        )?));
    }
    let mut options = *options;
    options.scsi = options.scsi.map(|s| s.fit_within(timeout));
    #[cfg(not(windows))]
    if options.scsi.is_some() {
        return Err(scsi_unsupported());
    }
    let id = id.to_string();
    // 抜き差しすると ID が変わることがある(PLAN.md 11.3)。一度開けたデバイスの
    // 素性を控えておき、同じ ID で開けなくなったら、それと一致するものを探す。
    let known: std::sync::Mutex<Option<DeviceInfo>> = std::sync::Mutex::new(None);
    let factory: DeviceFactory = Box::new(move || match open_device_with(&id, &options) {
        Ok(device) => {
            *known.lock().expect("known poisoned") = Some(device.info().clone());
            Ok(device)
        }
        Err(e) => {
            let identity = known.lock().expect("known poisoned").clone();
            let Some(identity) = identity else {
                return Err(e);
            };
            let Some(other) = find_device_like(&identity) else {
                return Err(e);
            };
            tracing::info!(from = %id, to = %other, "デバイスの ID が変わっている");
            open_device_with(&other, &options)
        }
    });
    Ok(Box::new(TimeoutDevice::new(
        factory,
        timeout,
        max_abandoned,
    )?))
}

/// デバイスノードが見えているか(PLAN.md 11.3)。
///
/// 抜き差しの検知に使う。列挙([`list_devices`])と違って外部コマンドを起こさず、
/// IO も出さないので、読み込みが返ってこなくなっている個体でもすぐ返る。
pub fn device_present(id: &str) -> bool {
    sys::platform::device_present(id)
}

/// 同じ素性のデバイスを探して、その ID を返す。
///
/// 抜き差しで ID が変わった場合に元のデバイスを見つけ直すために使う。
/// シリアルが取れていればシリアルで、なければ容量と表示名の一致で判定する。
/// 起動ディスクは決して返さない(PLAN.md 6章 3項)。
pub fn find_device_like(identity: &DeviceInfo) -> Option<String> {
    let devices = list_devices().ok()?;
    let same_serial = identity.serial.as_deref().filter(|s| !s.trim().is_empty());

    devices
        .into_iter()
        .filter(|d| !d.is_system_disk)
        .find(|d| match same_serial {
            Some(serial) => d.serial.as_deref() == Some(serial),
            None => {
                d.size_bytes == identity.size_bytes
                    && d.size_bytes > 0
                    && d.display_name == identity.display_name
            }
        })
        .map(|d| d.id)
}

/// 与えたパスが載っている物理デバイスの ID。判定できなければ `None`。
///
/// 「復元先が復旧元と同じデバイス」を弾くために使う(PLAN.md 6章 2項)。
pub fn disk_id_for_path(path: &std::path::Path) -> Option<String> {
    sys::platform::disk_id_for_path(path)
}

/// デバイスをアンマウントする。**必ずユーザーの確認を取ってから呼ぶこと**。
///
/// - macOS は `diskutil unmountDisk`。失敗したらエラーを返す。
/// - Windows はディスク上の各ボリュームを `FSCTL_LOCK_VOLUME` でロックし、
///   `FSCTL_DISMOUNT_VOLUME` で外す。ロックは**ハンドルを閉じると外れて再マウント
///   される**ので、返り値の [`Unmounted`] を作業が終わるまで持っておくこと。
///   ほかのプログラムが開いているなどでロックできなかったボリュームは
///   [`Unmounted::failed`] に入る(エラーにはしない)。マウントされたままでも
///   読み込みはできるので、続けるかどうかは呼び出し側が決める。
pub fn unmount_device(id: &str) -> Result<Unmounted> {
    if let Some(client) = broker::client() {
        let (hold, failed) = client.unmount(id)?;
        return Ok(Unmounted {
            failed,
            _hold: Hold::Remote(hold),
        });
    }
    let (hold, failed) = sys::platform::unmount_device(id)?;
    Ok(Unmounted {
        failed,
        _hold: Hold::Local(hold),
    })
}

/// [`unmount_device`] の結果。落とすとアンマウントの効果が切れる OS がある(Windows)。
#[derive(Debug)]
#[must_use = "落とすと Windows ではロックが外れてボリュームが再マウントされる"]
pub struct Unmounted {
    /// 外せなかったボリューム。空なら全部外せた。
    pub failed: Vec<LockFailure>,
    _hold: Hold,
}

/// ロックの持ち主。落とすためだけに持つ。
#[derive(Debug)]
enum Hold {
    Local(#[allow(dead_code)] sys::platform::UnmountHold),
    Remote(#[allow(dead_code)] broker::RemoteHold),
}

impl Unmounted {
    /// 全部のボリュームを外せたか。
    pub fn is_complete(&self) -> bool {
        self.failed.is_empty()
    }
}

/// 外せなかったボリューム 1 つ分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockFailure {
    /// 利用者に見せる名前(`E:` など。ドライブレターがなければボリューム GUID パス)。
    pub volume: String,
    /// 外せなかった理由。
    pub reason: String,
}

impl std::fmt::Display for LockFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.volume, self.reason)
    }
}
