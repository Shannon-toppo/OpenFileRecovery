//! 復旧元の解決と、安全原則(PLAN.md 6章)のチェック。
//!
//! デバイス ID かイメージファイルを開き、その中のどこにファイルシステムが
//! あるかを割り出す。`ofr image` で取ったイメージはデバイス丸ごとなので、
//! パーティションテーブルを読んでボリュームの開始位置を探す必要がある。
//!
//! ここは CLI と GUI の両方が通る道にしてある。**復旧元への書き込み禁止**と
//! **起動ディスク / 同一デバイスの拒否**は復旧ソフトの根幹なので、
//! 判定を 2 か所に分けて片方だけ直す事故を起こさないため。

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ofr_device::{Device, FileDevice, OpenOptions, SliceDevice};
use ofr_exfat::ExfatFs;
use ofr_fat::Fat32Fs;
use ofr_fs::partition::{self, Partition};
use ofr_fs::{FileSystem, FsKind};

use crate::error::{CoreError, Result};

/// 見つかったボリューム。
#[derive(Debug, Clone)]
pub struct Volume {
    /// デバイス先頭からの開始オフセット。
    pub offset: u64,
    /// 長さ。
    pub len: u64,
    /// ファイルシステムの種別。
    pub kind: FsKind,
    /// どのパーティションだったか。
    pub partition: Partition,
}

/// 復旧元を開く。既存のファイルならイメージとして、それ以外はデバイス ID として扱う。
pub fn open_source(source: &str) -> Result<Arc<dyn Device>> {
    let path = Path::new(source);
    if path.is_file() {
        Ok(Arc::new(FileDevice::open(path)?))
    } else {
        Ok(Arc::from(ofr_device::open_device(source)?))
    }
}

/// 読み込みに制限時間を設けて復旧元を開く(PLAN.md 11.2)。
///
/// 固まったメディアで読み込みが返らなくなっても、制限時間を過ぎたら
/// 「読めなかった領域」として先へ進める。`timeout` が 0 のときと、復旧元が
/// イメージファイルのときは [`open_source`] と同じ(ローカルのファイル読み込みが
/// 返らなくなることは想定しない)。
pub fn open_source_with_timeout(
    source: &str,
    timeout: std::time::Duration,
    max_abandoned: u32,
) -> Result<Arc<dyn Device>> {
    open_source_with_options(source, timeout, max_abandoned, &OpenOptions::default())
}

/// [`open_source_with_timeout`] に開き方の指定(SCSI パススルーなど。PLAN.md 11.6)を足したもの。
///
/// 復旧元がイメージファイルなら指定は関係ないので、SCSI パススルーを指定していたら
/// 取り違えとしてエラーにする。
pub fn open_source_with_options(
    source: &str,
    timeout: std::time::Duration,
    max_abandoned: u32,
    options: &OpenOptions,
) -> Result<Arc<dyn Device>> {
    if Path::new(source).is_file() {
        if options.scsi.is_some() {
            return Err(CoreError::BadRequest(format!(
                "{source} はイメージファイルなので、SCSI パススルーは使えない(デバイスを指定すること)"
            )));
        }
        return open_source(source);
    }
    if timeout.is_zero() {
        return Ok(Arc::from(ofr_device::open_device_with(source, options)?));
    }
    Ok(Arc::from(ofr_device::open_device_with_timeout_and(
        source,
        timeout,
        max_abandoned,
        options,
    )?))
}

/// 復旧元として選んでよいデバイスか、列挙情報だけで確かめる(PLAN.md 6章 3項)。
///
/// デバイスを開く前に呼ぶ。開くには管理者権限が要るので、権限エラーで
/// 「起動ディスクだから駄目」という本当の理由が隠れないようにする。
pub fn check_source_selectable(source: &str) -> Result<()> {
    if Path::new(source).is_file() {
        return Ok(()); // イメージファイルは対象外。
    }
    let Ok(devices) = ofr_device::list_devices() else {
        return Ok(()); // 列挙できない環境では、開いたあとの判定に任せる。
    };
    let Some(info) = devices.iter().find(|d| same_device(&d.id, source)) else {
        return Ok(());
    };
    if info.is_system_disk {
        return Err(CoreError::SystemDisk(info.id.clone()));
    }
    Ok(())
}

/// 出力先が復旧元と同じデバイス上にないか確かめる(PLAN.md 6章 2項)。
pub fn check_destination(source_id: &str, dest: &Path) -> Result<()> {
    let dir = if dest.is_dir() {
        dest.to_path_buf()
    } else {
        dest.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf()
    };
    if let Some(dest_disk) = ofr_device::disk_id_for_path(&dir)
        && same_device(&dest_disk, source_id)
    {
        return Err(CoreError::SameDevice {
            device: source_id.to_string(),
            dest: dest.display().to_string(),
        });
    }
    Ok(())
}

/// 決まった名前のレポートを、必ず新しいファイルとして作る。
///
/// 管理者権限で動いているときに既定の名前をそのまま開くと、出力先に書ける
/// 他の利用者が同じ名前で置いたリンクをたどり、リンク先を潰してしまう。
/// `create_new` は既存のファイルもリンク(切れたものを含む)も開かないので、
/// 名前がふさがっていれば `名前 (2).json` のように番号を付けて作り直す。
/// 前回のレポートも残る。戻り値は開いたファイルと、実際に作ったパス。
pub fn create_new_report(path: &Path) -> std::io::Result<(File, PathBuf)> {
    /// 試す名前の上限。
    const MAX_NAMES: u32 = 10_000;

    let mut candidate = path.to_path_buf();
    let mut n = 1;
    loop {
        match File::create_new(&candidate) {
            Ok(file) => return Ok((file, candidate)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < MAX_NAMES => {}
            Err(e) => return Err(e),
        }
        n += 1;
        let mut name = path.file_stem().unwrap_or_default().to_os_string();
        name.push(format!(" ({n})"));
        if let Some(ext) = path.extension() {
            name.push(".");
            name.push(ext);
        }
        candidate = path.with_file_name(name);
    }
}

/// デバイス ID の同一判定。`/dev/disk4` と `disk4` のような表記揺れを吸収する。
pub fn same_device(a: &str, b: &str) -> bool {
    fn key(s: &str) -> String {
        s.trim_start_matches(r"\\.\")
            .rsplit('/')
            .next()
            .unwrap_or(s)
            .trim_start_matches('r')
            .to_ascii_lowercase()
    }
    key(a) == key(b)
}

/// ファイルシステムのある位置を探す。
///
/// パーティションテーブルがあればその中を、なければデバイス先頭を候補にする。
/// まず「先頭セクタがブートセクタである」候補を素早く探し、見つからなければ
/// バックアップブートセクタや推定を使う深い判定に降りる。
pub fn locate(device: &dyn Device, wanted: Option<FsKind>, offset: Option<u64>) -> Result<Volume> {
    let candidates = match offset {
        Some(offset) => {
            if offset >= device.len() {
                return Err(CoreError::BadRequest(format!(
                    "オフセット {offset} はデバイスサイズ {} を超えている",
                    device.len()
                )));
            }
            let mut p = Partition::whole_device(device.len() - offset);
            p.offset = offset;
            p.type_name = "指定オフセット".to_string();
            vec![p]
        }
        None => partition::candidates(device),
    };

    // 1 周目: 先頭セクタがそのままブートセクタになっている候補。
    for candidate in &candidates {
        let Ok(region) = SliceDevice::new(device, candidate.offset, candidate.len) else {
            continue;
        };
        if wanted != Some(FsKind::Fat32) && ExfatFs::probe(&region) {
            return Ok(volume(candidate, FsKind::ExFat));
        }
        if wanted != Some(FsKind::ExFat) && Fat32Fs::probe(&region) {
            return Ok(volume(candidate, FsKind::Fat32));
        }
    }

    // 2 周目: ブートセクタが壊れている前提で、バックアップと推定まで試す。
    for candidate in &candidates {
        let Ok(region) = SliceDevice::new(device, candidate.offset, candidate.len) else {
            continue;
        };
        if wanted != Some(FsKind::Fat32) && ExfatFs::open(&region).is_ok() {
            return Ok(volume(candidate, FsKind::ExFat));
        }
        if wanted != Some(FsKind::ExFat) && Fat32Fs::open(&region).is_ok() {
            return Ok(volume(candidate, FsKind::Fat32));
        }
    }

    Err(CoreError::NoFilesystem {
        candidates: candidates.len(),
    })
}

fn volume(partition: &Partition, kind: FsKind) -> Volume {
    Volume {
        offset: partition.offset,
        len: partition.len,
        kind,
        partition: partition.clone(),
    }
}

/// 指定された種別でボリュームを開く。
pub fn open_filesystem(region: &dyn Device, kind: FsKind) -> Result<Box<dyn FileSystem + '_>> {
    Ok(match kind {
        FsKind::Fat32 => Box::new(Fat32Fs::open(region)?),
        FsKind::ExFat => Box::new(ExfatFs::open(region)?),
    })
}

/// `4096` / `64K` / `1M` / `2G` を受け付ける。
pub fn parse_size(text: &str) -> std::result::Result<u64, String> {
    let t = text.trim();
    let (digits, mult) = match t.chars().last() {
        Some('K') | Some('k') => (&t[..t.len() - 1], 1024),
        Some('M') | Some('m') => (&t[..t.len() - 1], 1024 * 1024),
        Some('G') | Some('g') => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        _ => (t, 1),
    };
    let n: u64 = digits
        .trim()
        .parse()
        .map_err(|_| format!("サイズとして読めない: {text}"))?;
    n.checked_mul(mult)
        .filter(|v| *v > 0)
        .ok_or_else(|| format!("サイズが範囲外: {text}"))
}

/// `30s` `500ms` `5m` のような時間指定を読む。単位がなければ秒。
///
/// `0` は「制限なし」の意味で使うので受け付ける。
pub fn parse_duration(text: &str) -> std::result::Result<std::time::Duration, String> {
    let t = text.trim();
    let (digits, unit_ms) = if let Some(rest) = t.strip_suffix("ms") {
        (rest, 1.0)
    } else if let Some(rest) = t.strip_suffix('s') {
        (rest, 1000.0)
    } else if let Some(rest) = t.strip_suffix('m') {
        (rest, 60.0 * 1000.0)
    } else {
        (t, 1000.0)
    };
    let n: f64 = digits
        .trim()
        .parse()
        .map_err(|_| format!("時間として読めない: {text}"))?;
    if !n.is_finite() || n < 0.0 {
        return Err(format!("時間が範囲外: {text}"));
    }
    Ok(std::time::Duration::from_secs_f64(n * unit_ms / 1000.0))
}

#[cfg(test)]
mod tests {
    use ofr_device::MockDevice;
    use ofr_testfs::{ExfatImage, Fat32Image};

    use super::*;

    fn mock(image: Vec<u8>) -> MockDevice {
        MockDevice::builder(image.len() as u64).data(image).build()
    }

    #[test]
    fn finds_a_bare_fat32_volume() {
        let device = mock(Fat32Image::new(48 << 20).build());
        let volume = locate(&device, None, None).unwrap();
        assert_eq!(volume.kind, FsKind::Fat32);
        assert_eq!(volume.offset, 0);
    }

    #[test]
    fn finds_a_bare_exfat_volume() {
        let device = mock(ExfatImage::new(32 << 20).build());
        let volume = locate(&device, None, None).unwrap();
        assert_eq!(volume.kind, FsKind::ExFat);
    }

    /// MBR の後ろにボリュームを置いた、実際の USB メモリに近い構成。
    #[test]
    fn finds_a_volume_behind_a_partition_table() {
        let start = 1 << 20; // 1MiB 目から
        let volume_image = Fat32Image::new(48 << 20).build();
        let mut image = vec![0u8; start as usize + volume_image.len()];
        image[start as usize..].copy_from_slice(&volume_image);

        // MBR: 種別 0x0C (FAT32 LBA) のパーティションを 1 つ。
        let entry = 446;
        image[entry + 4] = 0x0C;
        image[entry + 8..entry + 12].copy_from_slice(&((start / 512) as u32).to_le_bytes());
        image[entry + 12..entry + 16]
            .copy_from_slice(&((volume_image.len() / 512) as u32).to_le_bytes());
        image[510] = 0x55;
        image[511] = 0xAA;

        let device = mock(image);
        let volume = locate(&device, None, None).unwrap();
        assert_eq!(volume.kind, FsKind::Fat32);
        assert_eq!(volume.offset, start);
    }

    #[test]
    fn honours_an_explicit_offset() {
        let device = mock(Fat32Image::new(48 << 20).build());
        let err = locate(&device, None, Some(1 << 20)).unwrap_err();
        assert_eq!(err.code(), crate::ErrorCode::NoFilesystem);
    }

    #[test]
    fn refuses_to_open_a_volume_as_the_wrong_type() {
        let device = mock(Fat32Image::new(48 << 20).build());
        assert!(locate(&device, Some(FsKind::ExFat), None).is_err());
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("4096"), Ok(4096));
        assert_eq!(parse_size("1M"), Ok(1 << 20));
        assert_eq!(parse_size("2g"), Ok(2 << 30));
        assert!(parse_size("x").is_err());
        assert!(parse_size("0").is_err());
    }

    #[test]
    fn parses_durations() {
        use std::time::Duration;
        assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("2m"), Ok(Duration::from_secs(120)));
        // 単位がなければ秒。
        assert_eq!(parse_duration("5"), Ok(Duration::from_secs(5)));
        // 0 は「制限なし」の意味で使うので受け付ける。
        assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
        assert!(parse_duration("-1").is_err());
        assert!(parse_duration("しばらく").is_err());
    }

    #[test]
    fn compares_device_ids_loosely() {
        assert!(same_device("/dev/disk4", "/dev/rdisk4"));
        assert!(same_device(r"\\.\PhysicalDrive2", "PhysicalDrive2"));
        assert!(!same_device("/dev/disk4", "/dev/disk5"));
    }
}
