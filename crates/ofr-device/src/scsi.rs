//! SCSI コマンドの組み立てと応答の読み取り(PLAN.md 11.6)。
//!
//! Windows の SCSI パススルー(`IOCTL_SCSI_PASS_THROUGH_DIRECT`)で使う。ここには
//! OS に触れない部分だけを置き、どの OS のテストでも確かめられるようにしてある。
//! 実際にデバイスへ送るのは `sys::windows::scsi`。
//!
//! # 安全原則
//!
//! パススルーは任意のコマンドを送れてしまう(WRITE も FORMAT UNIT も)。復旧元に
//! 書き込まない(PLAN.md 6章 1項)を守るため、**送れるコマンドは [`Command`] の
//! 列挙子に限る**。任意のバイト列を CDB として送る口は作らない。メディアのデータに
//! 触るのは READ だけで、データの向きは読み込みに固定してある。
//!
//! 唯一の例外は [`Command::ModeSelectRecovery`](エラー回復ページの書き換え)。
//! メディアには書かないが、デバイスの設定を変える。利用者が明示したときだけ使い、
//! 設定は保存しない(SP=0)ので、電源を入れ直せば元に戻る。

#![cfg_attr(not(windows), allow(dead_code))]

/// SCSI のステータスバイト。
pub(crate) mod status {
    /// 正常終了。
    pub const GOOD: u8 = 0x00;
    /// センスデータを見よ。
    pub const CHECK_CONDITION: u8 = 0x02;
}

/// データの向き。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    /// デバイスからホストへ(読み込み)。
    In,
    /// ホストからデバイスへ。[`Command::ModeSelectRecovery`] の設定値を渡すときだけ。
    Out,
}

/// 送ってよいコマンド。これ以外は送れない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    /// INQUIRY。デバイスの種別を確かめる。
    Inquiry,
    /// READ CAPACITY(10)。最終 LBA とブロック長。
    ReadCapacity10,
    /// READ CAPACITY(16)。2TiB を超えるデバイス用。
    ReadCapacity16,
    /// READ(10) / READ(16)。LBA とブロック数で自動的に選ぶ。
    Read {
        /// 先頭 LBA。
        lba: u64,
        /// ブロック数。
        blocks: u32,
        /// キャッシュを通さずメディアから読ませる(Force Unit Access)。
        fua: bool,
    },
    /// MODE SENSE(10) でエラー回復ページ(0x01)を読む。
    ModeSenseRecovery {
        /// 現在値ではなく「変更できるビット」を聞く。
        changeable: bool,
    },
    /// MODE SELECT(10) でエラー回復ページを書き換える。SP=0(保存しない)。
    ModeSelectRecovery {
        /// 送る設定値の長さ。
        len: u16,
    },
}

/// INQUIRY の応答長。標準応答の必須部分。
pub(crate) const INQUIRY_LEN: usize = 36;
/// MODE SENSE の応答バッファ。ヘッダ 8 + エラー回復ページ(最大 12)に余裕を持たせる。
pub(crate) const MODE_SENSE_LEN: usize = 64;
/// エラー回復ページのページコード。
const RECOVERY_PAGE: u8 = 0x01;

impl Command {
    /// CDB とその長さ、データの向き、期待する転送長(ブロック単位の READ は呼び出し側が決める)。
    pub(crate) fn cdb(&self) -> ([u8; 16], u8, Direction) {
        let mut cdb = [0u8; 16];
        match *self {
            Command::Inquiry => {
                cdb[0] = 0x12;
                cdb[4] = INQUIRY_LEN as u8;
                (cdb, 6, Direction::In)
            }
            Command::ReadCapacity10 => {
                cdb[0] = 0x25;
                (cdb, 10, Direction::In)
            }
            Command::ReadCapacity16 => {
                cdb[0] = 0x9E;
                cdb[1] = 0x10; // SERVICE ACTION: READ CAPACITY(16)
                cdb[10..14].copy_from_slice(&32u32.to_be_bytes());
                (cdb, 16, Direction::In)
            }
            Command::Read { lba, blocks, fua } => {
                let flags = if fua { 0x08 } else { 0x00 };
                if lba <= u64::from(u32::MAX) && blocks <= u32::from(u16::MAX) {
                    cdb[0] = 0x28;
                    cdb[1] = flags;
                    cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
                    cdb[7..9].copy_from_slice(&(blocks as u16).to_be_bytes());
                    (cdb, 10, Direction::In)
                } else {
                    cdb[0] = 0x88;
                    cdb[1] = flags;
                    cdb[2..10].copy_from_slice(&lba.to_be_bytes());
                    cdb[10..14].copy_from_slice(&blocks.to_be_bytes());
                    (cdb, 16, Direction::In)
                }
            }
            Command::ModeSenseRecovery { changeable } => {
                cdb[0] = 0x5A;
                cdb[1] = 0x08; // DBD: ブロック記述子は要らない
                let pc = if changeable { 0x40 } else { 0x00 };
                cdb[2] = pc | RECOVERY_PAGE;
                cdb[7..9].copy_from_slice(&(MODE_SENSE_LEN as u16).to_be_bytes());
                (cdb, 10, Direction::In)
            }
            Command::ModeSelectRecovery { len } => {
                cdb[0] = 0x55;
                cdb[1] = 0x10; // PF=1, SP=0(保存しない)
                cdb[7..9].copy_from_slice(&len.to_be_bytes());
                (cdb, 10, Direction::Out)
            }
        }
    }
}

/// INQUIRY の応答がブロックデバイス(直接アクセス型)か。
pub(crate) fn is_direct_access(inquiry: &[u8]) -> bool {
    // 上位 3 ビットが 0(論理ユニットが接続されている)で、下位 5 ビットが 0(直接アクセス)。
    inquiry.first().is_some_and(|b| *b == 0x00)
}

/// READ CAPACITY の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Capacity {
    /// 最終 LBA。
    pub last_lba: u64,
    /// ブロック長(バイト)。
    pub block_len: u32,
}

impl Capacity {
    /// 全長(バイト)。
    pub(crate) fn bytes(&self) -> u64 {
        (self.last_lba + 1).saturating_mul(u64::from(self.block_len))
    }
}

/// READ CAPACITY(10) の応答。最終 LBA が 0xFFFFFFFF なら (16) で聞き直す必要がある。
pub(crate) fn parse_capacity10(data: &[u8]) -> Option<Capacity> {
    let last = u32::from_be_bytes(data.get(0..4)?.try_into().ok()?);
    let block_len = u32::from_be_bytes(data.get(4..8)?.try_into().ok()?);
    Some(Capacity {
        last_lba: u64::from(last),
        block_len,
    })
}

/// READ CAPACITY(16) の応答。
pub(crate) fn parse_capacity16(data: &[u8]) -> Option<Capacity> {
    let last_lba = u64::from_be_bytes(data.get(0..8)?.try_into().ok()?);
    let block_len = u32::from_be_bytes(data.get(8..12)?.try_into().ok()?);
    Some(Capacity {
        last_lba,
        block_len,
    })
}

/// センスキー。
pub(crate) mod sense_key {
    /// 準備ができていない。
    pub const NOT_READY: u8 = 0x2;
    /// メディアエラー(読めないセクタ)。
    pub const MEDIUM_ERROR: u8 = 0x3;
    /// ハードウェアエラー。
    pub const HARDWARE_ERROR: u8 = 0x4;
    /// 不正な要求(コマンドに対応していない)。
    pub const ILLEGAL_REQUEST: u8 = 0x5;
    /// ユニットアテンション(リセットやメディア交換の後に 1 度だけ返る)。
    pub const UNIT_ATTENTION: u8 = 0x6;
    /// コマンドが中断された。
    pub const ABORTED_COMMAND: u8 = 0xB;
}

/// センスデータの読み取り結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sense {
    /// センスキー。
    pub key: u8,
    /// 追加センスコード。
    pub asc: u8,
    /// 追加センスコード修飾子。
    pub ascq: u8,
    /// INFORMATION フィールド(有効なときだけ)。メディアエラーなら最初の不良 LBA。
    pub information: Option<u64>,
}

/// センスデータを読む。固定形式(0x70/0x71)と記述子形式(0x72/0x73)の両方を受け付ける。
pub(crate) fn parse_sense(data: &[u8]) -> Option<Sense> {
    let code = data.first()? & 0x7F;
    match code {
        0x70 | 0x71 => {
            let valid = data[0] & 0x80 != 0;
            let key = data.get(2)? & 0x0F;
            let information = if valid {
                Some(u64::from(u32::from_be_bytes(
                    data.get(3..7)?.try_into().ok()?,
                )))
            } else {
                None
            };
            Some(Sense {
                key,
                asc: data.get(12).copied().unwrap_or(0),
                ascq: data.get(13).copied().unwrap_or(0),
                information,
            })
        }
        0x72 | 0x73 => {
            let key = data.get(1)? & 0x0F;
            let asc = data.get(2).copied().unwrap_or(0);
            let ascq = data.get(3).copied().unwrap_or(0);
            let additional = usize::from(data.get(7).copied().unwrap_or(0));
            let end = (8 + additional).min(data.len());
            let mut information = None;
            let mut pos = 8;
            // 記述子を順に見て、INFORMATION 記述子(種別 0x00)を探す。
            while pos + 2 <= end {
                let kind = data[pos];
                let len = usize::from(data[pos + 1]);
                let body = pos + 2;
                if kind == 0x00 && len >= 0x0A && body + 10 <= end {
                    let valid = data[body] & 0x80 != 0;
                    if valid {
                        information = Some(u64::from_be_bytes(
                            data[body + 2..body + 10].try_into().ok()?,
                        ));
                    }
                }
                pos = body + len;
            }
            Some(Sense {
                key,
                asc,
                ascq,
                information,
            })
        }
        _ => None,
    }
}

impl Sense {
    /// メディア側の読み取り不良か。
    ///
    /// MEDIUM ERROR に加え、HARDWARE ERROR のうち読み取り不良を示すもの
    /// (ASC 0x11: UNRECOVERED READ ERROR)と、NOT READY も含める
    /// (ReadFile 経路で `ERROR_NOT_READY` をメディア不良に数えているのと揃える)。
    pub(crate) fn is_media(&self) -> bool {
        match self.key {
            sense_key::MEDIUM_ERROR | sense_key::NOT_READY => true,
            sense_key::HARDWARE_ERROR => self.asc == 0x11,
            _ => false,
        }
    }
}

/// 最初の不良 LBA を、読み込み範囲の中のバイト位置に直す。範囲の外なら捨てる。
///
/// INFORMATION が読み込みと関係のない値を返すデバイスもあるので、必ず範囲で確かめる。
pub(crate) fn first_bad_offset(
    information: Option<u64>,
    lba: u64,
    blocks: u32,
    block_len: u32,
) -> Option<u64> {
    let bad = information?;
    if bad < lba || bad >= lba + u64::from(blocks) {
        return None;
    }
    bad.checked_mul(u64::from(block_len))
}

/// アダプタの能力(`STORAGE_ADAPTER_DESCRIPTOR` から必要なものだけ)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdapterLimits {
    /// 1 回の転送の上限(バイト)。
    pub max_transfer: u32,
    /// 物理ページ数の上限。
    pub max_pages: u32,
    /// バッファアドレスの整列(マスク)。
    pub alignment_mask: u32,
    /// バスの種類(`STORAGE_BUS_TYPE`)。
    pub bus_type: u8,
}

/// SD ホストコントローラ直結。パススルーは通らない(PLAN.md 11.6)。
pub(crate) const BUS_TYPE_SD: u8 = 0x0C;
/// MMC。同上。
pub(crate) const BUS_TYPE_MMC: u8 = 0x0D;

/// `STORAGE_BUS_TYPE` の表示名。
pub(crate) fn bus_name(bus_type: u8) -> &'static str {
    match bus_type {
        0x01 => "SCSI",
        0x03 => "ATA",
        0x07 => "USB",
        0x0A => "SAS",
        0x0B => "SATA",
        0x0C => "SD",
        0x0D => "MMC",
        0x11 => "NVMe",
        _ => "その他",
    }
}

/// `STORAGE_ADAPTER_DESCRIPTOR` を読む。
///
/// レイアウト: Version(4) Size(4) MaximumTransferLength(4) MaximumPhysicalPages(4)
/// AlignmentMask(4) AdapterUsesPio(1) AdapterScansDown(1) CommandQueueing(1)
/// AcceleratedTransfer(1) BusType(1) ...
pub(crate) fn parse_adapter_descriptor(data: &[u8]) -> Option<AdapterLimits> {
    let u32_at = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
    };
    Some(AdapterLimits {
        max_transfer: u32_at(8)?,
        max_pages: u32_at(12)?,
        alignment_mask: u32_at(16)?,
        bus_type: *data.get(24)?,
    })
}

impl AdapterLimits {
    /// パススルーが通る見込みのあるバスか。
    pub(crate) fn supports_passthrough(&self) -> bool {
        !matches!(self.bus_type, BUS_TYPE_SD | BUS_TYPE_MMC)
    }

    /// 1 回のコマンドで読んでよいバイト数。ブロック長の倍数に切り下げる。
    ///
    /// 物理ページ数の上限は、バッファがページ境界から始まらない場合に備えて 1 ページ引く。
    pub(crate) fn transfer_limit(&self, block_len: u32, cap: usize) -> usize {
        let mut limit = cap as u64;
        if self.max_transfer > 0 {
            limit = limit.min(u64::from(self.max_transfer));
        }
        if self.max_pages > 1 {
            limit = limit.min(u64::from(self.max_pages - 1) * 4096);
        }
        let block = u64::from(block_len.max(1));
        ((limit / block).max(1) * block) as usize
    }
}

/// エラー回復ページを書き換える目標値。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecoveryLimits {
    /// READ RETRY COUNT。デバイス内部で読み直す回数。
    pub read_retries: u8,
    /// RECOVERY TIME LIMIT(ミリ秒)。0 は「デバイスの既定値」の意味になるので使わない。
    pub time_limit_ms: u16,
}

/// 既定の目標値。内部リトライはさせず、1 回の回復に 1 秒以上かけさせない。
/// 読み直しはイメージング側が手を変えながらやる(PLAN.md 11.5)。
pub(crate) const DEFAULT_RECOVERY_LIMITS: RecoveryLimits = RecoveryLimits {
    read_retries: 0,
    time_limit_ms: 1000,
};

/// MODE SENSE(10)(DBD=1)の応答から、エラー回復ページの本体を切り出す。
fn recovery_page(mode_sense: &[u8]) -> Option<&[u8]> {
    // ヘッダ 8 バイト。6..8 がブロック記述子長(DBD なので普通は 0)。
    let header_len = 8usize;
    let block_desc = usize::from(u16::from_be_bytes(mode_sense.get(6..8)?.try_into().ok()?));
    let start = header_len + block_desc;
    let code = mode_sense.get(start)? & 0x3F;
    if code != RECOVERY_PAGE {
        return None;
    }
    let len = usize::from(*mode_sense.get(start + 1)?);
    mode_sense.get(start..start + 2 + len)
}

/// MODE SELECT(10) に渡す設定値を組み立てる。
///
/// `current` は現在値、`changeable` は変更できるビットのマスク(どちらも MODE SENSE の応答)。
/// 書き換えるのは READ RETRY COUNT(バイト 3)と RECOVERY TIME LIMIT(バイト 10..12)だけで、
/// 変更できるビットの範囲に限る。エラー処理の挙動を決めるフラグ(バイト 2: TB, PER, DCR など)は、
/// 返ってくるデータの意味を変えうるので触らない。
///
/// 何も変えられない(マスクが全部 0、すでに目標値)なら `None`。
pub(crate) fn build_recovery_select(
    current: &[u8],
    changeable: &[u8],
    target: RecoveryLimits,
) -> Option<Vec<u8>> {
    let page = recovery_page(current)?;
    let mask = recovery_page(changeable)?;
    if page.len() < 4 || mask.len() < 4 {
        return None;
    }
    let mut new_page = page.to_vec();
    // PS ビット(保存可能)は MODE SELECT では 0 にする決まり。
    new_page[0] &= 0x3F;

    let mut set = |at: usize, value: u8| {
        if let (Some(cur), Some(m)) = (new_page.get(at).copied(), mask.get(at).copied()) {
            new_page[at] = (cur & !m) | (value & m);
        }
    };
    set(3, target.read_retries);
    if page.len() >= 12 {
        let [hi, lo] = target.time_limit_ms.to_be_bytes();
        set(10, hi);
        set(11, lo);
    }
    if new_page[1..] == page[1..] {
        return None;
    }

    // MODE SELECT(10) のヘッダ。MODE DATA LENGTH は予約(0)、ブロック記述子なし。
    let mut out = vec![0u8; 8];
    out.extend_from_slice(&new_page);
    Some(out)
}

/// 書き換えた結果の READ RETRY COUNT と RECOVERY TIME LIMIT(表示用)。
pub(crate) fn recovery_values(mode_sense: &[u8]) -> Option<(u8, Option<u16>)> {
    let page = recovery_page(mode_sense)?;
    let retries = *page.get(3)?;
    let limit = page.get(10..12).map(|b| u16::from_be_bytes([b[0], b[1]]));
    Some((retries, limit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_read10_for_small_requests() {
        let (cdb, len, dir) = Command::Read {
            lba: 0x0102_0304,
            blocks: 0x0506,
            fua: false,
        }
        .cdb();
        assert_eq!(len, 10);
        assert_eq!(dir, Direction::In);
        assert_eq!(&cdb[..10], &[0x28, 0, 1, 2, 3, 4, 0, 5, 6, 0]);
    }

    #[test]
    fn sets_fua_bit() {
        let (cdb, _, _) = Command::Read {
            lba: 0,
            blocks: 1,
            fua: true,
        }
        .cdb();
        assert_eq!(cdb[1], 0x08);
    }

    #[test]
    fn switches_to_read16_beyond_32bit_lba_or_65535_blocks() {
        let (cdb, len, _) = Command::Read {
            lba: 0x1_0000_0000,
            blocks: 8,
            fua: true,
        }
        .cdb();
        assert_eq!(len, 16);
        assert_eq!(cdb[0], 0x88);
        assert_eq!(cdb[1], 0x08);
        assert_eq!(&cdb[2..10], &0x1_0000_0000u64.to_be_bytes());
        assert_eq!(&cdb[10..14], &8u32.to_be_bytes());

        let (cdb, len, _) = Command::Read {
            lba: 0,
            blocks: 0x1_0000,
            fua: false,
        }
        .cdb();
        assert_eq!((cdb[0], len), (0x88, 16));
    }

    #[test]
    fn only_mode_select_sends_data_to_the_device() {
        // データをデバイスへ送るのは MODE SELECT だけで、READ を含め他は全部読み込み。
        let all = [
            Command::Inquiry,
            Command::ReadCapacity10,
            Command::ReadCapacity16,
            Command::Read {
                lba: 0,
                blocks: 1,
                fua: false,
            },
            Command::ModeSenseRecovery { changeable: false },
            Command::ModeSenseRecovery { changeable: true },
        ];
        for c in all {
            assert_eq!(c.cdb().2, Direction::In, "{c:?}");
        }
        let (cdb, _, dir) = Command::ModeSelectRecovery { len: 20 }.cdb();
        assert_eq!(dir, Direction::Out);
        // SP(保存)ビットは立てない。電源を入れ直せば元に戻る。
        assert_eq!(cdb[1] & 0x01, 0);
        assert_eq!(cdb[1] & 0x10, 0x10);
    }

    #[test]
    fn no_command_writes_to_the_medium() {
        // WRITE(6/10/12/16), WRITE AND VERIFY, FORMAT UNIT, WRITE SAME など、
        // メディアに書くオペコードはどの列挙子からも出てこない。
        const MEDIUM_WRITES: [u8; 9] = [0x0A, 0x2A, 0xAA, 0x8A, 0x2E, 0x8E, 0x04, 0x41, 0x93];
        let all = [
            Command::Inquiry,
            Command::ReadCapacity10,
            Command::ReadCapacity16,
            Command::Read {
                lba: u64::MAX,
                blocks: u32::MAX,
                fua: true,
            },
            Command::ModeSenseRecovery { changeable: true },
            Command::ModeSelectRecovery { len: 20 },
        ];
        for c in all {
            assert!(!MEDIUM_WRITES.contains(&c.cdb().0[0]), "{c:?}");
        }
    }

    #[test]
    fn parses_capacity() {
        let mut d = [0u8; 8];
        d[0..4].copy_from_slice(&999u32.to_be_bytes());
        d[4..8].copy_from_slice(&512u32.to_be_bytes());
        let c = parse_capacity10(&d).unwrap();
        assert_eq!(c.bytes(), 1000 * 512);

        let mut d = [0u8; 32];
        d[0..8].copy_from_slice(&0x1_0000_0000u64.to_be_bytes());
        d[8..12].copy_from_slice(&4096u32.to_be_bytes());
        let c = parse_capacity16(&d).unwrap();
        assert_eq!(c.last_lba, 0x1_0000_0000);
        assert_eq!(c.block_len, 4096);
        assert!(parse_capacity10(&[0; 4]).is_none());
    }

    #[test]
    fn parses_fixed_format_sense_with_information() {
        let mut s = [0u8; 18];
        s[0] = 0xF0; // VALID + 0x70
        s[2] = 0x03; // MEDIUM ERROR
        s[3..7].copy_from_slice(&0x0012_3456u32.to_be_bytes());
        s[12] = 0x11;
        s[13] = 0x00;
        let sense = parse_sense(&s).unwrap();
        assert_eq!(sense.key, sense_key::MEDIUM_ERROR);
        assert_eq!(sense.asc, 0x11);
        assert_eq!(sense.information, Some(0x12_3456));
        assert!(sense.is_media());

        // VALID が落ちていれば INFORMATION は信じない。
        s[0] = 0x70;
        assert_eq!(parse_sense(&s).unwrap().information, None);
    }

    #[test]
    fn parses_descriptor_format_sense() {
        // 0x72, MEDIUM ERROR, ASC 0x11, 追加長 12, INFORMATION 記述子。
        let mut s = vec![0x72, 0x03, 0x11, 0x00, 0, 0, 0, 12];
        s.extend_from_slice(&[0x00, 0x0A, 0x80, 0x00]);
        s.extend_from_slice(&0x2_0000_0001u64.to_be_bytes());
        let sense = parse_sense(&s).unwrap();
        assert_eq!(sense.key, sense_key::MEDIUM_ERROR);
        assert_eq!(sense.information, Some(0x2_0000_0001));

        // 記述子がなければ INFORMATION なし。壊れた長さでも panic しない。
        assert_eq!(
            parse_sense(&[0x72, 0x03, 0x11, 0, 0, 0, 0, 0])
                .unwrap()
                .information,
            None
        );
        assert!(parse_sense(&[0x72, 0x03, 0x11, 0, 0, 0, 0, 200, 0x00, 0x0A]).is_some());
        assert!(parse_sense(&[]).is_none());
        assert!(parse_sense(&[0x00]).is_none());
    }

    #[test]
    fn classifies_media_errors() {
        let s = |key, asc| Sense {
            key,
            asc,
            ascq: 0,
            information: None,
        };
        assert!(s(sense_key::MEDIUM_ERROR, 0x11).is_media());
        assert!(s(sense_key::HARDWARE_ERROR, 0x11).is_media());
        assert!(!s(sense_key::HARDWARE_ERROR, 0x44).is_media());
        assert!(!s(sense_key::ILLEGAL_REQUEST, 0x20).is_media());
        assert!(!s(sense_key::UNIT_ATTENTION, 0x28).is_media());
    }

    #[test]
    fn keeps_only_first_bad_inside_the_request() {
        assert_eq!(first_bad_offset(Some(105), 100, 16, 512), Some(105 * 512));
        assert_eq!(first_bad_offset(Some(100), 100, 16, 512), Some(100 * 512));
        assert_eq!(first_bad_offset(Some(116), 100, 16, 512), None);
        assert_eq!(first_bad_offset(Some(99), 100, 16, 512), None);
        assert_eq!(first_bad_offset(None, 100, 16, 512), None);
        assert_eq!(
            first_bad_offset(Some(u64::MAX - 1), u64::MAX - 8, 8, 512),
            None
        );
    }

    #[test]
    fn reads_adapter_limits() {
        let mut d = [0u8; 32];
        d[8..12].copy_from_slice(&(128u32 * 1024).to_le_bytes());
        d[12..16].copy_from_slice(&33u32.to_le_bytes());
        d[16..20].copy_from_slice(&3u32.to_le_bytes());
        d[24] = 0x07; // USB
        let a = parse_adapter_descriptor(&d).unwrap();
        assert!(a.supports_passthrough());
        // 物理ページ 33 → (33 - 1) * 4096 = 128KiB。
        assert_eq!(a.transfer_limit(512, 1 << 20), 128 * 1024);

        d[24] = BUS_TYPE_SD;
        assert!(!parse_adapter_descriptor(&d).unwrap().supports_passthrough());
        assert!(parse_adapter_descriptor(&d[..20]).is_none());
        assert_eq!(bus_name(0x07), "USB");
        assert_eq!(bus_name(0xEE), "その他");
    }

    #[test]
    fn transfer_limit_never_goes_below_one_block() {
        let a = AdapterLimits {
            max_transfer: 100,
            max_pages: 0,
            alignment_mask: 0,
            bus_type: 0x07,
        };
        assert_eq!(a.transfer_limit(512, 1 << 20), 512);
    }

    /// MODE SENSE(10)(DBD)の応答を組み立てる。
    fn mode_sense(page: &[u8]) -> Vec<u8> {
        let mut d = vec![0u8; 8];
        let total = (6 + page.len()) as u16;
        d[0..2].copy_from_slice(&total.to_be_bytes());
        d.extend_from_slice(page);
        d
    }

    #[test]
    fn edits_only_changeable_retry_and_time_limit() {
        // 現在値: PS=1, ページ長 0x0A, フラグ 0xC0(AWRE/ARRE), リトライ 8,
        // 書き込みリトライ 8, 回復時間 0x0BB8 (3000ms)。
        let current = mode_sense(&[0x81, 0x0A, 0xC0, 8, 0, 0, 0, 0, 8, 0, 0x0B, 0xB8]);
        // 変更できるのは、フラグと読み込みリトライと回復時間。
        let changeable = mode_sense(&[0x01, 0x0A, 0xFF, 0xFF, 0, 0, 0, 0, 0xFF, 0, 0xFF, 0xFF]);
        let out = build_recovery_select(&current, &changeable, DEFAULT_RECOVERY_LIMITS).unwrap();

        assert_eq!(&out[..8], &[0u8; 8], "ヘッダ");
        let page = &out[8..];
        assert_eq!(page[0], 0x01, "PS ビットは落とす");
        assert_eq!(page[2], 0xC0, "フラグは触らない");
        assert_eq!(page[3], 0, "読み込みリトライ");
        assert_eq!(page[8], 8, "書き込みリトライは触らない");
        assert_eq!(&page[10..12], &1000u16.to_be_bytes());
    }

    #[test]
    fn respects_the_changeable_mask() {
        let current = mode_sense(&[0x01, 0x0A, 0x00, 8, 0, 0, 0, 0, 0, 0, 0x0B, 0xB8]);
        // 回復時間だけ変えられる。
        let changeable = mode_sense(&[0x01, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF]);
        let out = build_recovery_select(&current, &changeable, DEFAULT_RECOVERY_LIMITS).unwrap();
        assert_eq!(out[8 + 3], 8, "変えられないリトライ回数はそのまま");
        assert_eq!(&out[8 + 10..8 + 12], &1000u16.to_be_bytes());

        // 何も変えられなければ送らない。
        let none = mode_sense(&[0x01, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(build_recovery_select(&current, &none, DEFAULT_RECOVERY_LIMITS).is_none());
    }

    #[test]
    fn skips_when_already_at_target_or_page_missing() {
        let current = mode_sense(&[0x01, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0x03, 0xE8]);
        let changeable = mode_sense(&[0x01, 0x0A, 0, 0xFF, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF]);
        assert!(build_recovery_select(&current, &changeable, DEFAULT_RECOVERY_LIMITS).is_none());

        // 別のページが返ってきた / 短すぎる応答では何もしない。
        let other = mode_sense(&[0x08, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(build_recovery_select(&other, &changeable, DEFAULT_RECOVERY_LIMITS).is_none());
        assert!(build_recovery_select(&[0; 4], &changeable, DEFAULT_RECOVERY_LIMITS).is_none());
        assert_eq!(recovery_values(&current), Some((0, Some(1000))));
    }
}
