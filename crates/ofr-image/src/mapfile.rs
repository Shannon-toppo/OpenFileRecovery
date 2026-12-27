//! GNU ddrescue 互換の mapfile。
//!
//! 中断・再開はこのファイルだけで実現する。本家 ddrescue と行き来できるように
//! 書式を合わせてある(PLAN.md 5.2)。書式は公開されているマニュアルの記述に基づく。
//!
//! ```text
//! # Mapfile. Created by Open File Recovery 0.0.2
//! # current_pos  current_status  current_pass
//! 0x00001000     ?               1
//! # uncertain  0x00000800  0x00000200
//! #      pos        size  status
//! 0x00000000  0x00001000  +
//! 0x00001000  0x00000200  -
//! ```
//!
//! `# uncertain` の行だけは本家にない拡張で、多数決で内容が揃わなかった範囲を
//! 持つ(PLAN.md 11.5)。ddrescue はコメントとして読み飛ばすので互換は崩れない。

use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::blocks::{Block, BlockList, BlockStatus};
use crate::domain::Domain;
use crate::error::{ImageError, Result};

/// mapfile 先頭の状態行が示す「いま何をしているか」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentStatus {
    /// 未試行領域をコピー中 (`?`)。
    Copying,
    /// トリム中 (`*`)。
    Trimming,
    /// スクレイプ中 (`/`)。
    Scraping,
    /// リトライ中 (`-`)。
    Retrying,
    /// 穴埋め中 (`F`)。本ソフトでは使わないが、読み込みは受け付ける。
    Filling,
    /// 生成中 (`G`)。同上。
    Generating,
    /// 完了 (`+`)。
    Finished,
}

impl CurrentStatus {
    /// mapfile 上の 1 文字表現。
    pub fn as_char(self) -> char {
        match self {
            CurrentStatus::Copying => '?',
            CurrentStatus::Trimming => '*',
            CurrentStatus::Scraping => '/',
            CurrentStatus::Retrying => '-',
            CurrentStatus::Filling => 'F',
            CurrentStatus::Generating => 'G',
            CurrentStatus::Finished => '+',
        }
    }

    /// 1 文字表現から復元する。
    pub fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '?' => CurrentStatus::Copying,
            '*' => CurrentStatus::Trimming,
            '/' => CurrentStatus::Scraping,
            '-' => CurrentStatus::Retrying,
            'F' => CurrentStatus::Filling,
            'G' => CurrentStatus::Generating,
            '+' => CurrentStatus::Finished,
            _ => return None,
        })
    }
}

/// mapfile の中身。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapFile {
    /// 次に処理する位置。
    pub current_pos: u64,
    /// 現在の状態。
    pub current_status: CurrentStatus,
    /// 現在のパス番号(1 始まり)。
    pub current_pass: u32,
    /// 領域マップ。
    pub blocks: BlockList,
    /// 読めたが内容が揺れた範囲(PLAN.md 11.5 の多数決)。
    ///
    /// ddrescue の書式にこの状態はないので、`# uncertain <pos> <size>` という
    /// コメント行で持つ。ddrescue はコメントを読み飛ばすので互換は保たれ、
    /// こちらは読み直したときに拾える。
    pub uncertain: Domain,
}

impl MapFile {
    /// 全域未試行の mapfile を作る。
    pub fn new(total: u64) -> Self {
        Self {
            current_pos: 0,
            current_status: CurrentStatus::Copying,
            current_pass: 1,
            blocks: BlockList::new(total),
            uncertain: Domain::default(),
        }
    }

    /// テキストから読み込む。
    ///
    /// 総サイズはブロック列の終端から決まる。デバイスサイズと違う場合は
    /// 呼び出し側(再開処理)が突き合わせる。
    pub fn parse(text: &str) -> Result<Self> {
        let mut current: Option<(u64, CurrentStatus, u32)> = None;
        let mut blocks: Vec<Block> = Vec::new();
        let mut uncertain: Vec<(u64, u64)> = Vec::new();

        for (i, raw) in text.lines().enumerate() {
            let line_no = i + 1;
            if let Some(region) = parse_uncertain(raw) {
                uncertain.push(region);
                continue;
            }
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split_whitespace().collect();

            if current.is_none() {
                // 最初の非コメント行は状態行。pass は ddrescue 1.20 以降の追加なので任意。
                if fields.len() < 2 {
                    return Err(map_error(line_no, "状態行の項目が足りない"));
                }
                let pos = parse_u64(fields[0])
                    .ok_or_else(|| map_error(line_no, "current_pos が数値でない"))?;
                let status = single_char(fields[1])
                    .and_then(CurrentStatus::from_char)
                    .ok_or_else(|| map_error(line_no, "current_status が不正"))?;
                let pass = fields
                    .get(2)
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(1);
                current = Some((pos, status, pass));
                continue;
            }

            if fields.len() < 3 {
                return Err(map_error(line_no, "ブロック行の項目が足りない"));
            }
            let pos = parse_u64(fields[0]).ok_or_else(|| map_error(line_no, "pos が数値でない"))?;
            let size =
                parse_u64(fields[1]).ok_or_else(|| map_error(line_no, "size が数値でない"))?;
            let status = single_char(fields[2])
                .and_then(BlockStatus::from_char)
                .ok_or_else(|| map_error(line_no, "status が不正"))?;
            blocks.push(Block { pos, size, status });
        }

        let Some((current_pos, current_status, current_pass)) = current else {
            return Err(map_error(0, "mapfile が空"));
        };
        let total = blocks.iter().map(Block::end).max().unwrap_or(0);

        Ok(Self {
            current_pos,
            current_status,
            current_pass,
            blocks: BlockList::from_blocks(total, blocks),
            uncertain: Domain::new(uncertain),
        })
    }

    /// ファイルから読み込む。
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).map_err(|e| ImageError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        Self::parse(&text)
    }

    /// ファイルへ書き出す。
    ///
    /// 一時ファイルへ書いてから rename する。書き込み中に電源が落ちても
    /// 前回の mapfile が壊れないようにするため。
    ///
    /// 管理者権限で動くので、出力先のフォルダに他のユーザーが仕込んだリンクを
    /// 辿って書いてはならない。一時ファイルは推測できない名前で必ず新規に作る。
    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = temp_path(path);
        write_new(&tmp, self.to_text().as_bytes()).map_err(|e| ImageError::Io {
            path: tmp.clone(),
            source: e,
        })?;
        fs::rename(&tmp, path).map_err(|e| {
            // 名前が毎回違うので、残すと次の保存で上書きされずに溜まる。
            let _ = fs::remove_file(&tmp);
            ImageError::Io {
                path: path.to_path_buf(),
                source: e,
            }
        })
    }

    /// ddrescue 互換のテキスト表現。
    pub fn to_text(&self) -> String {
        let mut s = String::with_capacity(128 + self.blocks.blocks().len() * 32);
        let _ = writeln!(
            s,
            "# Mapfile. Created by Open File Recovery {}",
            env!("CARGO_PKG_VERSION")
        );
        let _ = writeln!(s, "# current_pos  current_status  current_pass");
        let _ = writeln!(
            s,
            "0x{:08X}     {}               {}",
            self.current_pos,
            self.current_status.as_char(),
            self.current_pass
        );
        // 内容が揺れた範囲(PLAN.md 11.5)。ddrescue にこの状態はないので
        // コメントで持つ。向こうは読み飛ばし、こちらは読み直したときに拾う。
        for r in self.uncertain.regions() {
            let _ = writeln!(s, "# uncertain  0x{:08X}  0x{:08X}", r.pos, r.size);
        }
        let _ = writeln!(s, "#      pos        size  status");
        for b in self.blocks.blocks() {
            let _ = writeln!(
                s,
                "0x{:08X}  0x{:08X}  {}",
                b.pos,
                b.size,
                b.status.as_char()
            );
        }
        s
    }
}

/// `path` と同じフォルダに置く、推測できない名前の一時ファイルのパス。
///
/// 元のファイル名は含めない。長い名前に足すと、ファイル名の長さの上限を超えうるため。
fn temp_path(path: &Path) -> PathBuf {
    // `RandomState` の鍵は OS の乱数から作られる。
    let random = RandomState::new().build_hasher().finish();
    path.with_file_name(format!("ofr-map-{random:016x}.tmp"))
}

/// `path` を新規に作って書く。
///
/// 同じ名前のものが既にあれば、それがリンクでも辿らずに `AlreadyExists` で失敗する。
fn write_new(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let written = file.write_all(data);
    drop(file);
    if written.is_err() {
        let _ = fs::remove_file(path);
    }
    written
}

/// `# uncertain <pos> <size>` を読む(PLAN.md 11.5)。他のコメントなら `None`。
fn parse_uncertain(line: &str) -> Option<(u64, u64)> {
    let rest = line.trim().strip_prefix('#')?.trim();
    let rest = rest.strip_prefix("uncertain")?;
    let mut fields = rest.split_whitespace();
    let pos = parse_u64(fields.next()?)?;
    let size = parse_u64(fields.next()?)?;
    Some((pos, size))
}

fn strip_comment(line: &str) -> &str {
    match line.find('#') {
        Some(i) => &line[..i],
        None => line,
    }
}

fn single_char(s: &str) -> Option<char> {
    let mut it = s.chars();
    let c = it.next()?;
    it.next().is_none().then_some(c)
}

/// 16 進(`0x` 付き)と 10 進のどちらも受け付ける。
fn parse_u64(s: &str) -> Option<u64> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

fn map_error(line: usize, message: &str) -> ImageError {
    ImageError::MapFormat {
        line,
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GNU ddrescue 1.27 が実際に書く形の mapfile。
    const DDRESCUE_SAMPLE: &str = "\
# Mapfile. Created by GNU ddrescue version 1.27
# Command line: ddrescue -d /dev/sdb image.img image.map
# Start time:   2024-05-01 10:00:00
# Current time: 2024-05-01 10:03:21
# copying non-tried blocks... Pass 1 (forwards)
#      pos        size  status
0x00300000     ?               1
#      pos        size  status
0x00000000  0x00100000  +
0x00100000  0x00000200  -
0x00100200  0x00200000  ?
";

    #[test]
    fn parses_ddrescue_mapfiles() {
        let map = MapFile::parse(DDRESCUE_SAMPLE).unwrap();
        assert_eq!(map.current_pos, 0x0030_0000);
        assert_eq!(map.current_status, CurrentStatus::Copying);
        assert_eq!(map.current_pass, 1);
        assert_eq!(map.blocks.bytes_with(BlockStatus::Finished), 0x0010_0000);
        assert_eq!(map.blocks.bytes_with(BlockStatus::BadSector), 0x200);
        assert_eq!(map.blocks.bytes_with(BlockStatus::NonTried), 0x0020_0000);
        assert_eq!(map.blocks.total(), 0x0030_0200);
    }

    #[test]
    fn round_trips_through_text() {
        let mut map = MapFile::new(4096);
        map.blocks.mark(0, 1024, BlockStatus::Finished);
        map.blocks.mark(1024, 512, BlockStatus::BadSector);
        map.current_pos = 1536;
        map.current_status = CurrentStatus::Retrying;
        map.current_pass = 3;

        let parsed = MapFile::parse(&map.to_text()).unwrap();
        assert_eq!(parsed, map);
    }

    #[test]
    fn keeps_uncertain_regions_as_comments() {
        let mut map = MapFile::new(8192);
        map.blocks.mark(0, 8192, BlockStatus::Finished);
        map.uncertain = Domain::new([(1024, 512), (4096, 512)]);

        let text = map.to_text();
        assert!(
            text.contains("# uncertain  0x00000400  0x00000200"),
            "コメントで書かれていない: {text}"
        );

        // 読み直すと戻る。ddrescue から見れば、ただのコメント。
        let parsed = MapFile::parse(&text).unwrap();
        assert_eq!(parsed, map);
        assert_eq!(parsed.uncertain.total(), 1024);
    }

    #[test]
    fn ignores_other_comments() {
        let map = MapFile::parse(DDRESCUE_SAMPLE).unwrap();
        assert!(map.uncertain.is_empty());
    }

    #[test]
    fn accepts_decimal_numbers() {
        let text = "1024 ? 1\n0 512 +\n512 512 -\n";
        let map = MapFile::parse(text).unwrap();
        assert_eq!(map.current_pos, 1024);
        assert_eq!(map.blocks.rescued(), 512);
    }

    #[test]
    fn rejects_broken_files() {
        assert!(MapFile::parse("").is_err());
        assert!(MapFile::parse("# コメントだけ\n").is_err());
        assert!(MapFile::parse("0x100 X 1\n").is_err());
        assert!(MapFile::parse("0x100 ? 1\nnotanumber 0x10 +\n").is_err());
        assert!(MapFile::parse("0x100 ? 1\n0x0 0x10\n").is_err());
    }

    #[test]
    fn saves_atomically_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.img.map");

        let mut map = MapFile::new(8192);
        map.blocks.mark(0, 4096, BlockStatus::Finished);
        map.save(&path).unwrap();

        let loaded = MapFile::load(&path).unwrap();
        assert_eq!(loaded.blocks.rescued(), 4096);
        // 一時ファイルは残らない。
        assert_eq!(file_names(dir.path()), ["image.img.map"]);
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn save_does_not_write_through_a_planted_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.img.map");
        let victim = dir.path().join("victim");
        fs::write(&victim, "original").unwrap();
        // 以前の一時ファイル名は推測できたので、ここにリンクを置かれると辿っていた。
        fs::hard_link(&victim, dir.path().join("image.img.map.tmp")).unwrap();

        let map = MapFile::new(8192);
        map.save(&path).unwrap();
        map.save(&path).unwrap();

        assert_eq!(fs::read_to_string(&victim).unwrap(), "original");
        assert_eq!(MapFile::load(&path).unwrap(), map);
    }

    #[test]
    fn failed_save_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        // 空でないフォルダは rename で置き換えられない。
        let path = dir.path().join("image.img.map");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("x"), "").unwrap();

        assert!(MapFile::new(8192).save(&path).is_err());
        assert_eq!(file_names(dir.path()), ["image.img.map"]);
    }

    #[test]
    fn temp_paths_differ_and_stay_in_the_same_folder() {
        let path = Path::new("out").join("image.img.map");
        let (a, b) = (temp_path(&path), temp_path(&path));
        assert_ne!(a, b);
        assert_eq!(a.parent(), path.parent());
        assert_eq!(b.parent(), path.parent());
    }

    #[test]
    fn write_new_refuses_existing_links() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, "original").unwrap();
        let link = dir.path().join("link");
        fs::hard_link(&victim, &link).unwrap();

        let err = write_new(&link, b"overwritten").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "original");
    }

    /// 壊れたシンボリックリンクも含めて辿らない(辿ると指す先に作ってしまう)。
    #[cfg(unix)]
    #[test]
    fn write_new_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, "original").unwrap();
        let missing = dir.path().join("missing");

        for (name, target) in [("link", &victim), ("dangling", &missing)] {
            let link = dir.path().join(name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            let err = write_new(&link, b"overwritten").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "original");
        assert!(!missing.exists());
    }
}
