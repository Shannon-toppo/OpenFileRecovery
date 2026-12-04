# Windows 対応計画

PLAN.md 1章で対応 OS は「Windows 10/11 (x64) と macOS 13+」と決めてあり、
設計も最初から両 OS 前提になっている。ただし実機での作り込みと確認は macOS が先行していて、
Windows は「コンパイルが通り、CI のモックテストが回る」段階に留まっている部分がある。
この文書は、Windows を macOS と同じ水準 (実機で全機能を完走できる) に揃えるための差分をまとめる。

## 1. 現状: すでに入っているもの

| 領域 | 実装 | 場所 |
|---|---|---|
| 生デバイス読み込み | `\\.\PhysicalDriveN` を `GENERIC_READ` + `FILE_FLAG_NO_BUFFERING` で開く。整列はバウンスバッファで吸収 | `crates/ofr-device/src/sys/windows.rs` |
| 別経路 (11.5) | `FILE_FLAG_NO_BUFFERING` を外したハンドルで読み直す | 同上 |
| 列挙 | `IOCTL_STORAGE_QUERY_PROPERTY` / `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`。権限なしで動く | 同上 |
| 起動ディスク判定 | Windows ディレクトリのボリューム → `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS` | 同上 |
| 復元先 = 復旧元の検出 | `GetVolumePathNameW` からディスク番号を引く | 同上 (`disk_id_for_path`) |
| 抜き差し待ち (11.3) | アクセス権 0 で開けるかで在否を見る | 同上 (`device_present`) |
| 読み込みエラー分類 | `ERROR_CRC` などをメディア不良として扱う | `crates/ofr-device/src/error.rs` |
| 権限判定 | `TokenElevation` | `crates/ofr-core/src/elevate.rs` |
| GUI の昇格 | manifest に `requireAdministrator` を埋めて起動時に UAC | `app/src-tauri/build.rs`, `windows-app-manifest.xml` |
| 出力ファイル名 | `CON` / `a:b` / 末尾ドットなどを置き換える | `crates/ofr-fs/src/extract.rs` |
| イメージ書き出し | `seek_write` | `crates/ofr-image/src/writer.rs` |
| CI | test / clippy / gui を windows-latest でも回す | `.github/workflows/ci.yml` |
| 配布 | tauri-action で `.msi` と NSIS を作る | `.github/workflows/release.yml` |

## 2. 足りないもの

重要度の高い順。**A = 動作が壊れている / 復旧元を守れない**、B = 使い勝手・macOS との差、C = 配布と将来。

### A-1. 「開始前にアンマウントする」が Windows でエラーになる

> **実装済み** (PR #17 で main に統合)。ロックに失敗したときは、わかりやすく警告したうえで
> 「このまま続ける / やめる」を選ばせる (GUI は Run 画面の確認、CLI は `y/N` か `--allow-mounted`)。
> 抜き差しで戻ってきたメディアも外し直す。実機での確認は README の手動確認に追加した。

`unmount_device` は Windows で `DeviceError::Unsupported` を返す。GUI の Setup 画面は OS を問わず
チェックボックスを出しており、CLI の `--unmount` も受け付けるので、Windows で有効にすると
吸い出しとカービングが開始直後に失敗する (`jobs/image.rs:35`, `jobs/carve.rs:29`)。

さらに、Windows はマウント中のボリュームに勝手に書く (`System Volume Information`、
ダーティビット、インデクサ、サムネイルキャッシュ)。「復旧元には一切書き込まない」(PLAN.md 6章 1項) を
OS 側の書き込みまで含めて守るなら、マウントを外すのは Windows でこそ意味がある。

**方針**: Windows 版の `unmount_device` を実装する。

- 対象ディスク上のボリュームを列挙する (`FindFirstVolumeW` / `FindNextVolumeW` →
  `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS` でディスク番号が一致するもの)
- 各ボリュームを開き `FSCTL_LOCK_VOLUME` → `FSCTL_DISMOUNT_VOLUME`
- **ロックはハンドルを閉じると外れて再マウントされる**ので、ハンドルをジョブが終わるまで保持する。
  戻り値を `()` から「保持用のガード」に変える必要があり、macOS 側と API を揃える
  (macOS は `diskutil` の効果が続くので空のガードでよい)
- ロックに失敗した (他プロセスが開いている) 場合は `Busy` にし、何が掴んでいるか分からない旨を案内する
- ロックできなくても読み込み自体は可能なので、GUI では「失敗したら続行するか」を選べるようにするか、
  既定で警告だけにするかを決める (要判断)

### A-2. 未フォーマット扱いのメディアで「フォーマットしますか」が出る

ファイルシステムが壊れたメディアを挿すと、Windows は「ドライブ E: を使うにはフォーマットする必要があります」
を出す。ここで「フォーマット」を押されると復旧の難度が跳ね上がる。

> **実装済み**。README と、ロックに失敗したときの警告 (GUI) に書いたうえで、
> Devices 画面にも Windows のときだけ常に案内を出す (ブランチ `windows-drive-letters`)。

**方針**: Devices 画面と README に「このダイアログはキャンセルすること」を明記する。
A-1 のロックが効いていれば、ジョブ中にこのダイアログから書き込まれることはない。

### B-1. ボリュームのドライブレターを取得していない

> **実装済み** (ブランチ `windows-drive-letters`)。`DeviceInfo::mount_points` を足し、`ofr list`
> (表と `--json`) と GUI の一覧に出す。Windows は `GetLogicalDriveStringsW` ではなく、A-1 で使っている
> ボリューム列挙 (`FindFirstVolumeW` → `GetVolumePathNamesForVolumeNameW`) から逆引きした。
> フォルダへのマウントポイントも拾えるため。逆引きは純関数 `mount_points_by_disk` に切り出してテストした。
> macOS は `diskutil list -plist diskN` の `MountPoint` から埋める (APFS の合成ディスク側のマウントは拾わない)。
> 論理コピーの復旧元候補に使う部分はまだ。

PLAN.md 5.1 は「リムーバブルかどうか、サイズ、ボリュームレターを取得する」としているが、
`DeviceInfo` にレターがない。Windows の利用者はディスクを `E:` で認識しているので、
`PhysicalDrive2` と製品名だけでは取り違えやすい。

**方針**: `DeviceInfo` に `mount_points: Vec<String>` を足す。Windows は
`GetLogicalDriveStringsW` で各レターを `disk_numbers_of_volume` に掛けて逆引きする。
macOS は既存の `diskutil` の結果から埋める。GUI の一覧と `ofr list` に表示し、
論理コピー (`ofr copy E:\ ...`) の復旧元候補にも使う。

### B-2. 文言が macOS 寄り

> **実装済み** (ブランチ `windows-text-and-paths`)。調べ直すと、`DeviceError::Busy`、`--unmount` の説明、
> GUI の `image.unmount` はすでに OS を問わない書き方になっていた。残っていたのは次の 3 つで、これを直した。
> `ofr --help` の末尾に、動いている OS に合わせた例を出す (Windows は `\\.\PhysicalDriveN` とドライブレター)。
> Busy の案内は Windows では「そのドライブを開いているウィンドウやファイルを閉じる」を先に言う (`elevate::busy_hint`)。
> `scan` / `copy` の引数説明にも Windows の表記を足した。

- `DeviceError::Busy` のメッセージと `CoreError::hint` の Busy 案内が `diskutil unmountDisk` 前提
  (`ofr-device/src/error.rs:138`, `ofr-core/src/elevate.rs` 末尾)
- CLI のヘルプ (`--unmount` の説明、`main.rs` 冒頭の例) が `/dev/disk4` と `/Volumes` だけ
- GUI の locales の `image.unmount` 説明

**方針**: `elevate::platform()` で分岐させ、Windows ではドライブレターと `\\.\PhysicalDriveN` の例を出す。

### B-3. 固まった読み込みを回収できない (Windows では手がある)

`TimeoutDevice` は返らない読み込みのスレッドを見捨てる作りで、上限に達すると抜き差しを求める
(PLAN.md 11.2)。macOS ではこれしか手がないが、Windows には `CancelSynchronousIo`
(スレッド単位) と `CancelIoEx` (ハンドル単位) があり、ドライバが対応していれば
待ちを解いてスレッドを回収できる。

**方針**: Windows ではタイムアウト時にまず `CancelSynchronousIo` を試し、返ってきたら
スレッドを再利用する。返らなければ従来どおり見捨てる。効くかどうかは USB ストレージドライバ次第なので、
実機 (固まる個体) で確かめてから既定にする。11.6 の SCSI パススルーより手前の、小さな改善として位置づける。

### B-4. GUI からの昇格し直しができない

`relaunch_elevated` は Windows でエラーを返すだけ。インストール版は UAC で昇格済みなので困らないが、
開発ビルド (`npm run tauri dev`) や、manifest のない CLI から GUI を起こした場合は手がない。

**方針**: `ShellExecuteExW` の `runas` で自分自身を起動し直し、`can_relaunch` を Windows でも `true` にする。
優先度は低い。

### B-5. CLI の `ofr.exe` に manifest がない

CLI は非昇格で起動でき、生デバイスを開いた時点で `PermissionDenied` になる (案内は出る)。
これは意図どおりで、`ofr scan <image>` など権限の要らない操作を非昇格で使えるようにしておきたい。

**方針**: `requireAdministrator` は付けない。ただし `asInvoker` + `activeCodePage UTF-8` の
manifest を埋めておくと、コンソール以外 (リダイレクト先のファイル、古いコンソールホスト) での
日本語の文字化けが減る。`embed-resource` 等で埋める。実害が確認できてからでよい。

### B-6. パス表記の確認

> **実装済み** (ブランチ `windows-text-and-paths`)。確かめた結果は次のとおり。
> - `\\?\` が利用者に見えていたのは 1 か所だった。`ofr-copy` の「宛先が復旧元の中にある」エラーで、
>   正規化したパスをそのまま出していた。比較は正規化したまま行い、メッセージには指定どおりのパスを出すようにした。
>   レポートに `canonicalize` の結果を書く経路はない
> - `same_device` が番号だけの指定 (`2`) を `\\.\PhysicalDrive2` と同じと見ていなかった。CLI は `2` も
>   受け付けるので、起動ディスクの事前チェックをすり抜けていた。ただし、デバイスを開いたあとの判定では弾いていた。
>   番号だけの指定を物理ドライブ番号として読むようにし、大文字小文字の違いと合わせてテストを足した
> - 300 文字を超える復元先へ書けることをテストで確かめた (`ofr-fs` の `writes_into_paths_longer_than_max_path`)

- `fs::canonicalize` は Windows で `\\?\C:\...` を返す。比較はどちらも正規化しているので正しいが、
  レポート (`report.json` / `report.txt`) や画面に `\\?\` がそのまま出ていないか確認する。
  出ていれば表示用にだけ剥がす
- `same_device` の正規化 (`\\.\` を剥がして小文字化) は `PhysicalDrive2` / `2` / `\\.\PHYSICALDRIVE2`
  の揺れを吸収できるか、テストを足す。いまテストしているのは `\\.\PhysicalDrive2` と
  `PhysicalDrive2` の組だけで、大文字小文字の違いと番号だけ (`2`) の指定は見ていない
- 260 文字を超える復元先パス。std は絶対パスなら自動で `\\?\` を付けるので通るはずだが、
  深い `Lost+Found` 階層で実際に確かめる

### C-1. 配布

- release ワークフローは CLI を `upload-artifact` でワークフローの成果物に置いているだけで、
  **リリースには添付されていない**。`ofr-cli-windows-x64.zip` としてリリースに載せる
  (macOS も同様)
- WebView2: tauri の既定 (`downloadBootstrapper`) はオフライン環境でインストールに失敗する。
  復旧用途はネットに繋がらない PC でも使われうるので、`offlineInstaller` か
  `embedBootstrapper` を検討する (インストーラが大きくなる)
- 署名: SmartScreen 警告を消すには署名が要る。OSS なら SignPath Foundation の無償枠、
  あるいは Azure Trusted Signing。PLAN.md 10章のとおり当面は未署名でよいが、Windows は
  macOS より警告が強く「実行」までの導線が分かりにくいので、README の手順をスクリーンショット付きにする
- ARM64 Windows (`aarch64-pc-windows-msvc`): 需要が出てから

### C-2. 将来: SCSI パススルー (PLAN.md 11.6)

PLAN.md 11.10 の着手順で「保留 (将来的機能)」としてあるもの。Windows でしか効かず、コマンド単位の
タイムアウトとセンスデータの LBA が取れる。B-3 で足りない場合の本命。この計画の範囲外とする。

## 3. 検証

### 3.1 自動テスト

CI は windows-latest で test / clippy / gui を回している。2026-12-02 に手元の Windows 11
(rustc 1.94.1) でも `cargo test --workspace --all-features` を流し、全件通過を確認した
(失敗 0、ignored 2)。つまり **コンパイルとモックテストの段階では Windows はすでに動いている**。
足りないのは実機で効く部分と、OS 固有の振る舞いの作り込み。

追加するのは:

- A-1: ボリューム列挙とロックは実ディスクが要るので CI では列挙だけ。
  ロック処理はハンドル保持のライフタイムをモックで確かめる
- B-1: `GetLogicalDriveStringsW` の結果から逆引きする部分を純関数に切り出してテストする
- B-6: `same_device` の Windows 表記、`\\?\` 剥がし

### 3.2 実機チェックリスト (Windows)

README の手動チェックリストは macOS の確認記録が中心で、Phase 6 (GUI) の Windows 実機確認が
記録されていない。Windows 11 + USB メモリ + SD カード (カードリーダー経由) で以下を通し、README に記録する。

1. `.msi` と NSIS の両方でインストール → 起動時に UAC が出る → 「管理者で動いている」表示
2. `ofr list` / GUI 一覧に USB メモリと SD カードが出る。容量がディスクの管理と一致。起動ディスクは選べない。
   (B-1 後) ドライブレターが出る
3. 吸い出し完走 → mapfile 互換 → Ctrl-C で中断 → 同じコマンドで再開
4. (A-1 後) アンマウントを有効にして吸い出し → エクスプローラからドライブが消え、終了後に戻る
5. FAT32 / exFAT で削除ファイルの scan → restore。クイックフォーマット後の `Lost+Found` 復元
6. 復元先を復旧元と同じディスクにすると弾かれる
7. carve / copy (論理 `E:\` と直読み) / repair
8. 抜き差し待ち: 吸い出し中に抜いて挿し直す → `PhysicalDrive` 番号が変わっても再開する
9. 非管理者のターミナルから `ofr image` → 権限の案内が出る。`ofr scan <image>` は通る
10. 日本語のファイル名・フォルダ名が化けずに復元される (コンソール表示とレポートの両方)

## 4. 進め方

PR の単位と順序。A を先に片付け、B-1 以降は独立しているので並行できる。

| 順 | PR | 内容 | 依存 | 状態 |
|---|---|---|---|---|
| 1 | アンマウント (Windows) | A-1。`unmount_device` をガード返しに変え、ボリュームのロック + ディスマウントを実装。A-2 の文言も | — | **済み** (PR #17。A-2 の Devices 画面の案内は 2 で入れた) |
| 2 | ドライブレター | B-1。`DeviceInfo::mount_points`、CLI と GUI の表示 | — | **済み** (`windows-drive-letters`) |
| 3 | 文言とパス | B-2, B-6。OS 別の案内、`same_device` と `\\?\` のテスト | 2 (例にレターを使うため) | **済み** (`windows-text-and-paths`) |
| 4 | 配布 | C-1。CLI をリリースに添付、WebView2 の方針、README の手順 | — | 未着手 |
| 5 | 実機確認 | 3.2 を通して README に記録。ここで見つかった不具合を潰す | 1〜4 | 未着手 |
| 6 | 固まった読み込みの回収 | B-3。実機で効果を確かめてから既定にする | 5 (固まる個体での確認) | 未着手 |
| 7 | 昇格し直し / CLI manifest | B-4, B-5。必要が確認できたら | — | 未着手 |

## 5. 決めること

- ~~A-1 でロックに失敗したとき、既定で止めるか、警告して続行するか~~ → 警告して「続ける / やめる」を選ばせる (決定)
- C-1 の WebView2 をオフライン同梱にするか → 保留
- 署名をいつ入れるか → 保留
