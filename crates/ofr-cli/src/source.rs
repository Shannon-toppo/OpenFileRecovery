//! 復旧元の解決。実体は [`ofr_core::source`] にある。
//!
//! 復旧元を開く処理と安全原則(PLAN.md 6章)のチェックは GUI と共通にしてある。
//! 「起動ディスクを拒否する」「出力先が復旧元と同じデバイスなら拒否する」は
//! 2 か所に分けて片方だけ直す事故が致命的なので、判定は 1 つに寄せる。
//! ここに残っているのは CLI の引数型との橋渡しだけ。

use std::error::Error;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ofr_device::Device;
use ofr_fs::{FileSystem, FsKind};

pub use ofr_core::source::{
    Volume, check_destination, check_source_selectable, create_new_report, parse_duration,
    parse_size, same_device,
};

/// `--fs` の選択肢。
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum FsChoice {
    /// 自動判定。
    Auto,
    /// FAT32 として開く。
    Fat32,
    /// exFAT として開く。
    Exfat,
}

impl FsChoice {
    fn kind(self) -> Option<FsKind> {
        match self {
            FsChoice::Auto => None,
            FsChoice::Fat32 => Some(FsKind::Fat32),
            FsChoice::Exfat => Some(FsKind::ExFat),
        }
    }
}

/// 復旧元を開く。既存のファイルならイメージとして、それ以外はデバイス ID として扱う。
pub fn open_source(source: &str) -> Result<Arc<dyn Device>, Box<dyn Error>> {
    Ok(ofr_core::source::open_source(source)?)
}

/// 読み込みに制限時間を設け、開き方を指定して復旧元を開く(PLAN.md 11.2 / 11.6)。
pub fn open_source_with_options(
    source: &str,
    timeout: std::time::Duration,
    max_abandoned: u32,
    options: &ofr_device::OpenOptions,
) -> Result<Arc<dyn Device>, Box<dyn Error>> {
    Ok(ofr_core::source::open_source_with_options(
        source,
        timeout,
        max_abandoned,
        options,
    )?)
}

/// ファイルシステムのある位置を探す。
pub fn locate(
    device: &dyn Device,
    fs: FsChoice,
    offset: Option<u64>,
) -> Result<Volume, Box<dyn Error>> {
    Ok(ofr_core::source::locate(device, fs.kind(), offset)?)
}

/// 指定された種別でボリュームを開く。
pub fn open_filesystem(
    region: &dyn Device,
    kind: FsKind,
) -> Result<Box<dyn FileSystem + '_>, Box<dyn Error>> {
    Ok(ofr_core::source::open_filesystem(region, kind)?)
}

/// 開始前のアンマウント。返り値は作業が終わるまで持っておくこと
/// (Windows では落とすとロックが外れて再マウントされる)。
///
/// 外せないボリュームがあれば警告を出し、`allow_mounted` か、端末での了承が
/// あれば続ける。どちらもなければエラーにする。
pub fn unmount(id: &str, allow_mounted: bool) -> Result<ofr_device::Unmounted, Box<dyn Error>> {
    println!("{id} をアンマウントする...");
    let unmounted = ofr_device::unmount_device(id)?;
    if unmounted.is_complete() {
        return Ok(unmounted);
    }

    let mut err = std::io::stderr();
    let _ = writeln!(err, "警告: 次のボリュームを外せなかった。");
    for f in &unmounted.failed {
        let _ = writeln!(err, "  {f}");
    }
    let _ = writeln!(
        err,
        "マウントされたままでも読み込みはできるが、作業中に Windows やほかのプログラムが
         このドライブへ書き込むおそれがある。そのドライブを開いているエクスプローラの
         ウィンドウやプログラムを閉じてからやり直すのが安全。"
    );
    if allow_mounted {
        let _ = writeln!(
            err,
            "--allow-mounted が指定されているので、このまま続ける。"
        );
        return Ok(unmounted);
    }
    if std::io::stdin().is_terminal() {
        let _ = write!(err, "このまま続けるか? [y/N] ");
        let _ = err.flush();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if matches!(answer.trim(), "y" | "Y" | "yes" | "YES") {
            return Ok(unmounted);
        }
        return Err("中断した(復旧元には何も書き込んでいない)".into());
    }
    Err("ボリュームを外せなかったので中断した。このまま続けるなら --allow-mounted を付ける".into())
}

/// 挿し直したメディアを外し直す。途中で尋ねられないので、外せなくても警告だけ出す。
pub fn unmount_after_replug(id: &str) -> Option<ofr_device::Unmounted> {
    let mut err = std::io::stderr();
    match ofr_device::unmount_device(id) {
        Ok(u) => {
            if !u.is_complete() {
                let failed: Vec<String> = u.failed.iter().map(ToString::to_string).collect();
                let _ = writeln!(
                    err,
                    "  警告: 挿し直した後、{} を外せなかった。このまま続ける。",
                    failed.join(", ")
                );
            }
            Some(u)
        }
        Err(e) => {
            let _ = writeln!(err, "  警告: 挿し直した後のアンマウントに失敗した: {e}");
            None
        }
    }
}

/// Ctrl-C でキャンセルフラグを立てる。
pub fn install_cancel_handler(cancel: Arc<AtomicBool>, message: &'static str) {
    let result = ctrlc::set_handler(move || {
        eprintln!("\n{message}");
        cancel.store(true, Ordering::Relaxed);
    });
    if let Err(e) = result {
        tracing::warn!(error = %e, "Ctrl-C ハンドラを登録できなかった");
    }
}
