//! 権限分離の試作 (`ofr_device::broker`) が成り立つかを確かめる道具。
//!
//! ```text
//! cargo run --release --example privsep -- check [ディスク ID]
//! cargo run --release --example privsep -- bench <ファイル>
//! ```
//!
//! `check` は管理者のターミナル (macOS は `sudo`) から動かす。デバイスには書き込まない。
//! 読むのは ID で指定したディスクの先頭 64 MiB だけ。

use std::any::Any;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ofr_device::broker::{self, Backend, DeviceBackend, Split};
use ofr_device::{Device, FileDevice, LockFailure, ScsiOptions};

/// 測定用。渡されたファイルをデバイスの代わりに開く。
struct FileBackend(PathBuf);

impl Backend for FileBackend {
    fn open(
        &mut self,
        _id: &str,
        _timeout: Option<(Duration, u32)>,
        _scsi: Option<ScsiOptions>,
    ) -> ofr_device::Result<Box<dyn Device>> {
        Ok(Box::new(FileDevice::open(&self.0)?))
    }
    fn unmount(&mut self, id: &str) -> ofr_device::Result<(Box<dyn Any>, Vec<LockFailure>)> {
        Err(ofr_device::DeviceError::NotFound(id.to_string()))
    }
    fn probe_scsi(&mut self, id: &str, _: ScsiOptions) -> ofr_device::Result<String> {
        Err(ofr_device::DeviceError::NotFound(id.to_string()))
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map_or("check", String::as_str);
    let child = std::env::var_os(broker::CHANNEL_ENV).is_some();
    if !child && mode == "check" {
        println!("== 起動元 (pid {})", std::process::id());
        describe();
    }
    match broker::split().expect("分離できない") {
        Split::Parent(parent) => match (mode, args.get(2)) {
            ("bench", Some(path)) => parent.run(&mut FileBackend(path.into())),
            _ => parent.run(&mut DeviceBackend),
        },
        Split::User => match (mode, args.get(2)) {
            ("bench", Some(path)) => bench(Path::new(path)),
            _ => {
                println!("== 起動し直した側 (pid {})", std::process::id());
                describe();
                devices(args.get(2).map(String::as_str));
            }
        },
    }
}

/// いまの権限で、管理者だけができることを試す。
fn describe() {
    let protected = if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default())
    } else {
        PathBuf::from("/etc")
    };
    let try_create = |dir: &Path| {
        let path = dir.join(format!("ofr-privsep-{}.tmp", std::process::id()));
        match std::fs::File::create_new(&path) {
            Ok(_) => {
                let _ = std::fs::remove_file(&path);
                "できる".to_string()
            }
            Err(e) => format!("できない ({e})"),
        }
    };
    println!(
        "  {} への作成: {}",
        protected.display(),
        try_create(&protected)
    );
    let temp = std::env::temp_dir();
    println!("  {} への作成: {}", temp.display(), try_create(&temp));
}

/// 直接開けないデバイスを、管理者側に頼めば読めるか。
fn devices(wanted: Option<&str>) {
    let list = match ofr_device::list_devices() {
        Ok(list) => list,
        Err(e) => return println!("  列挙: できない ({e})"),
    };
    for d in list {
        println!(
            "  {} {} {}",
            d.id,
            d.display_name,
            if d.is_system_disk {
                "[起動ディスク]"
            } else {
                ""
            }
        );
        if wanted != Some(d.id.as_str()) && !d.is_system_disk {
            continue;
        }
        let direct = std::fs::File::open(&d.id).map(|_| "開ける".to_string());
        println!(
            "    直接: {}",
            direct.unwrap_or_else(|e| format!("開けない ({e})"))
        );
        let read = ofr_device::open_device(&d.id).and_then(|dev| {
            let first = dev.read_vec_at(0, 512)?;
            let start = Instant::now();
            let len = dev.len().min(64 << 20) as usize;
            for at in (0..len).step_by(1 << 20) {
                dev.read_vec_at(at as u64, (len - at).min(1 << 20))?;
            }
            Ok(format!(
                "読める (署名 {:02x}{:02x}, {:.0} MB/s)",
                first[510],
                first[511],
                len as f64 / 1e6 / start.elapsed().as_secs_f64()
            ))
        });
        println!(
            "    管理者側に依頼: {}",
            read.unwrap_or_else(|e| format!("断られた ({e})"))
        );
    }
}

/// 同じファイルを、直接と管理者側経由の両方で読んで比べる。
fn bench(path: &Path) {
    let direct = FileDevice::open(path).expect("開けない");
    let remote = ofr_device::open_device("bench").expect("開けない");
    measure(&direct, 1 << 20); // キャッシュに載せる。
    for chunk in [4 << 10, 64 << 10, 1 << 20, 8 << 20] {
        let (mut d, mut r) = (Vec::new(), Vec::new());
        for _ in 0..5 {
            d.push(measure(&direct, chunk));
            r.push(measure(&*remote, chunk));
        }
        d.sort_by(f64::total_cmp);
        r.sort_by(f64::total_cmp);
        println!(
            "{:>5} KiB 単位: 直接 {:>6.0} MB/s / 経由 {:>6.0} MB/s / 1 回あたり +{:.1} us",
            chunk >> 10,
            d[2],
            r[2],
            chunk as f64 * (1.0 / r[2] - 1.0 / d[2])
        );
    }
}

fn measure(device: &dyn Device, chunk: usize) -> f64 {
    let mut buf = vec![0u8; chunk];
    // 小さい単位は回数が多いので、読む量を抑える。
    let total = device.len().min(chunk as u64 * 20_000);
    let start = Instant::now();
    let mut at = 0;
    while at < total {
        at += device.read_at(at, &mut buf).expect("読めない") as u64;
        black_box(&buf);
    }
    total as f64 / 1e6 / start.elapsed().as_secs_f64()
}
