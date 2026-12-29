//! 自分自身を利用者の権限で起動し直し、パイプでつなぐ。

// OS のトークンとプロセスの操作に unsafe を使う。
#![allow(unsafe_code)]

use std::fs::File;
use std::io;

use super::{Backend, Client, install, serve};

/// 利用者側のプロセスに、接続に使うハンドルの番号を渡す環境変数。
pub const CHANNEL_ENV: &str = "OFR_BROKER_CHANNEL";

/// [`split`] の結果。
#[derive(Debug)]
pub enum Split {
    /// 利用者側。以後の [`crate::open_device`] などは管理者側に頼む。
    User,
    /// 管理者側。[`Parent::run`] を呼ぶこと。
    Parent(Parent),
}

/// 管理者側のプロセス。
#[derive(Debug)]
pub struct Parent {
    child: sys::Child,
    input: File,
    output: File,
}

impl Parent {
    /// 利用者側の要求に答え、相手が終わったら同じ終了コードでこのプロセスを終える。
    pub fn run(self, backend: &mut dyn Backend) -> ! {
        let child = self.child;
        // 読み込みが返ってこなくなっていても、相手が終われば終われるようにする。
        let waiter = std::thread::spawn(move || {
            let code = child.wait().unwrap_or(2);
            std::process::exit(code)
        });
        if let Err(e) = serve(&self.input, &self.output, backend) {
            tracing::error!(error = %e, "読み取りプロセスの通信が乱れたので打ち切る");
        }
        // 相手に切れたことを伝えてから、終わるのを待つ。
        drop((self.input, self.output));
        let _ = waiter.join();
        std::process::exit(2)
    }
}

/// 利用者側と管理者側に分かれる。
///
/// 起動し直された側なら接続して [`Split::User`] を、そうでなければ同じ引数で
/// 自分を起動し直して [`Split::Parent`] を返す。スレッドを作る前に呼ぶこと。
pub fn split() -> io::Result<Split> {
    if let Ok(channel) = std::env::var(CHANNEL_ENV) {
        // 環境変数だけを仕込まれて、分離したつもりで管理者のまま動くのを防ぐ。
        if sys::is_privileged() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "利用者側のプロセスに管理者権限が残っている",
            ));
        }
        let (input, output) = sys::connect(&channel)?;
        install(Client::new(input, output));
        return Ok(Split::User);
    }
    let (child, input, output) = sys::spawn()?;
    Ok(Split::Parent(Parent {
        child,
        input,
        output,
    }))
}

#[cfg(unix)]
mod sys {
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Command;

    use super::CHANNEL_ENV;

    #[derive(Debug)]
    pub(super) struct Child(std::process::Child);

    impl Child {
        pub(super) fn wait(mut self) -> io::Result<i32> {
            let status = self.0.wait()?;
            Ok(status
                .code()
                .or_else(|| status.signal().map(|s| 128 + s))
                .unwrap_or(2))
        }
    }

    pub(super) fn is_privileged() -> bool {
        // SAFETY: 引数も失敗もない照会。
        unsafe { libc::geteuid() == 0 || libc::getuid() == 0 }
    }

    /// 権限を下げる先の利用者。
    struct Target {
        uid: libc::uid_t,
        gid: libc::gid_t,
        name: CString,
    }

    fn target() -> io::Result<Target> {
        let uid = std::env::var("SUDO_UID")
            .ok()
            .and_then(|v| v.parse::<libc::uid_t>().ok())
            .filter(|uid| *uid != 0)
            .ok_or_else(|| {
                io::Error::other("sudo を使った利用者が分からないので、権限を下げられない")
            })?;
        // SAFETY: 返るのは静的領域へのポインタ。次の照会の前に写し取る。
        unsafe {
            let pw = libc::getpwuid(uid);
            if pw.is_null() {
                return Err(io::Error::other(format!("uid {uid} の利用者がいない")));
            }
            Ok(Target {
                uid,
                gid: (*pw).pw_gid,
                name: CStr::from_ptr((*pw).pw_name).to_owned(),
            })
        }
    }

    pub(super) fn spawn() -> io::Result<(Child, File, File)> {
        let target = if is_privileged() {
            Some(target()?)
        } else {
            None
        };
        let (ours, theirs) = UnixStream::pair()?;
        let fd = theirs.as_raw_fd();

        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(std::env::args_os().skip(1))
            .env(CHANNEL_ENV, fd.to_string());
        // SAFETY: スレッドを作る前に呼ばれるので、fork 後にここの関数を呼んでも
        // ほかのスレッドが持ったロックで止まることはない。
        unsafe {
            command.pre_exec(move || {
                if let Some(t) = &target {
                    // グループを先に。uid を落とすとグループは変えられない。
                    if libc::initgroups(t.name.as_ptr(), t.gid as _) != 0
                        || libc::setgid(t.gid) != 0
                        || libc::setuid(t.uid) != 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    // 戻れるなら下げたことにならない。
                    if libc::setuid(0) == 0 || libc::geteuid() == 0 {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                }
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        drop(theirs);
        let output = File::from(OwnedFd::from(ours));
        Ok((Child(child), output.try_clone()?, output))
    }

    pub(super) fn connect(channel: &str) -> io::Result<(File, File)> {
        let fd: i32 = channel
            .parse()
            .ok()
            .filter(|fd| *fd > 2)
            .ok_or(io::ErrorKind::InvalidInput)?;
        // SAFETY: 起動元が渡した番号。開いているものか fcntl で確かめてから持つ。
        let file = unsafe {
            if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                return Err(io::Error::last_os_error());
            }
            File::from_raw_fd(fd)
        };
        Ok((file.try_clone()?, file))
    }
}

#[cfg(windows)]
mod sys {
    use std::fs::File;
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        GENERIC_ALL, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::Security::{
        ACL, ACL_REVISION, AddAccessAllowedAce, CheckTokenMembership, CreateRestrictedToken,
        CreateWellKnownSid, GetTokenInformation, InitializeAcl, LUA_TOKEN, PSID,
        SID_AND_ATTRIBUTES, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
        TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE, TOKEN_MANDATORY_LABEL, TOKEN_OWNER, TOKEN_QUERY,
        TOKEN_USER, TokenDefaultDacl, TokenIntegrityLevel, TokenOwner, TokenUser,
        WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinLocalSystemSid, WinMediumLabelSid,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::Environment::GetCommandLineW;
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken,
        PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW, WaitForSingleObject,
    };
    use windows_sys::core::BOOL;

    use super::CHANNEL_ENV;

    /// winnt.h の `SE_GROUP_INTEGRITY`。
    const SE_GROUP_INTEGRITY: u32 = 0x20;
    /// パイプのバッファ。読み込みの単位 (既定 1 MiB) が一度に載る大きさにする。
    const PIPE_BUFFER: u32 = 1 << 20;

    #[derive(Debug)]
    pub(super) struct Child(OwnedHandle);

    impl Child {
        pub(super) fn wait(self) -> io::Result<i32> {
            let mut code = 0;
            // SAFETY: 自分が持っているプロセスハンドルを待つだけ。
            unsafe {
                WaitForSingleObject(self.0.as_raw_handle(), INFINITE);
                check(GetExitCodeProcess(self.0.as_raw_handle(), &mut code))?;
            }
            Ok(code as i32)
        }
    }

    fn check(ok: BOOL) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// SID を置く領域。SID は 4 バイト境界に要るので u64 で持つ。
    type SidBuf = [u64; 9];

    fn well_known(kind: WELL_KNOWN_SID_TYPE) -> io::Result<SidBuf> {
        let mut sid: SidBuf = [0; 9];
        let mut size = size_of::<SidBuf>() as u32;
        // SAFETY: 領域と大きさは対応している。
        check(unsafe { CreateWellKnownSid(kind, null_mut(), sid.as_mut_ptr().cast(), &mut size) })?;
        Ok(sid)
    }

    /// Administrators が有効なトークンで動いているか。
    pub(super) fn is_privileged() -> bool {
        let Ok(mut sid) = well_known(WinBuiltinAdministratorsSid) else {
            return true;
        };
        let mut member = 0;
        // SAFETY: null はいまのスレッドのトークンを表す。
        let ok = unsafe { CheckTokenMembership(null_mut(), sid.as_mut_ptr().cast(), &mut member) };
        ok == 0 || member != 0
    }

    /// いまのトークンから管理者の権限を外したものを作る。
    fn user_token() -> io::Result<OwnedHandle> {
        // SAFETY: 渡す構造体と領域は、どれも呼び出しの間生きている。
        unsafe {
            let mut raw: HANDLE = null_mut();
            check(OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
                &mut raw,
            ))?;
            let own = OwnedHandle::from_raw_handle(raw);
            let mut raw: HANDLE = null_mut();
            check(CreateRestrictedToken(
                own.as_raw_handle(),
                LUA_TOKEN,
                0,
                null(),
                0,
                null(),
                0,
                null(),
                &mut raw,
            ))?;
            let token = OwnedHandle::from_raw_handle(raw);
            let handle = token.as_raw_handle();

            // 整合性レベルを、普通に起動したプログラムと同じ「中」にする。
            let mut medium = well_known(WinMediumLabelSid)?;
            let label = TOKEN_MANDATORY_LABEL {
                Label: SID_AND_ATTRIBUTES {
                    Sid: medium.as_mut_ptr().cast(),
                    Attributes: SE_GROUP_INTEGRITY,
                },
            };
            check(SetTokenInformation(
                handle,
                TokenIntegrityLevel,
                (&raw const label).cast(),
                (size_of::<TOKEN_MANDATORY_LABEL>() + size_of::<SidBuf>()) as u32,
            ))?;

            // 作るものの所有者と既定の権限も、Administrators ではなく利用者にする。
            let mut user = [0u64; 32];
            let mut size = 0;
            check(GetTokenInformation(
                handle,
                TokenUser,
                user.as_mut_ptr().cast(),
                size_of_val(&user) as u32,
                &mut size,
            ))?;
            let user_sid: PSID = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            let owner = TOKEN_OWNER { Owner: user_sid };
            check(SetTokenInformation(
                handle,
                TokenOwner,
                (&raw const owner).cast(),
                size_of::<TOKEN_OWNER>() as u32,
            ))?;

            let mut system = well_known(WinLocalSystemSid)?;
            let mut acl = [0u64; 64];
            let acl_ptr: *mut ACL = acl.as_mut_ptr().cast();
            check(InitializeAcl(
                acl_ptr,
                size_of_val(&acl) as u32,
                ACL_REVISION,
            ))?;
            for sid in [user_sid, system.as_mut_ptr().cast()] {
                check(AddAccessAllowedAce(acl_ptr, ACL_REVISION, GENERIC_ALL, sid))?;
            }
            let dacl = TOKEN_DEFAULT_DACL {
                DefaultDacl: acl_ptr,
            };
            check(SetTokenInformation(
                handle,
                TokenDefaultDacl,
                (&raw const dacl).cast(),
                size_of::<TOKEN_DEFAULT_DACL>() as u32,
            ))?;
            Ok(token)
        }
    }

    fn pipe() -> io::Result<(File, File)> {
        let (mut read, mut write): (HANDLE, HANDLE) = (null_mut(), null_mut());
        // SAFETY: 成功したときだけハンドルを受け取って持ち主になる。
        unsafe {
            check(CreatePipe(&mut read, &mut write, null(), PIPE_BUFFER))?;
            Ok((File::from_raw_handle(read), File::from_raw_handle(write)))
        }
    }

    fn set_inherit(handle: HANDLE, inherit: bool) -> io::Result<()> {
        let flags = if inherit { HANDLE_FLAG_INHERIT } else { 0 };
        // SAFETY: 無効なハンドルなら失敗が返るだけ。
        check(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags) })
    }

    pub(super) fn spawn() -> io::Result<(Child, File, File)> {
        let token = user_token()?;
        let (from_user, their_output) = pipe()?;
        let (their_input, to_user) = pipe()?;
        set_inherit(their_input.as_raw_handle(), true)?;
        set_inherit(their_output.as_raw_handle(), true)?;

        let exe: Vec<u16> = std::env::current_exe()?
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: スレッドを作る前なので、環境変数を触っても競合しない。コマンドラインは
        // 書き換えられることがあるので写しを渡す。残りの引数も呼び出しの間生きている。
        unsafe {
            std::env::set_var(
                CHANNEL_ENV,
                format!(
                    "{},{}",
                    their_input.as_raw_handle() as usize,
                    their_output.as_raw_handle() as usize
                ),
            );
            let line = GetCommandLineW();
            let len = (0..).take_while(|i| *line.add(*i) != 0).count();
            let mut line = std::slice::from_raw_parts(line, len + 1).to_vec();

            let mut startup: STARTUPINFOW = zeroed();
            startup.cb = size_of::<STARTUPINFOW>() as u32;
            startup.dwFlags = STARTF_USESTDHANDLES;
            startup.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
            startup.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
            startup.hStdError = GetStdHandle(STD_ERROR_HANDLE);
            for h in [startup.hStdInput, startup.hStdOutput, startup.hStdError] {
                let _ = set_inherit(h, true);
            }
            let mut info: PROCESS_INFORMATION = zeroed();
            let started = check(CreateProcessAsUserW(
                token.as_raw_handle(),
                exe.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                0,
                null(),
                null(),
                &startup,
                &mut info,
            ));
            std::env::remove_var(CHANNEL_ENV);
            started?;
            drop(OwnedHandle::from_raw_handle(info.hThread));
            Ok((
                Child(OwnedHandle::from_raw_handle(info.hProcess)),
                from_user,
                to_user,
            ))
        }
    }

    pub(super) fn connect(channel: &str) -> io::Result<(File, File)> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
        let (input, output) = channel.split_once(',').ok_or_else(invalid)?;
        let input: usize = input.parse().map_err(|_| invalid())?;
        let output: usize = output.parse().map_err(|_| invalid())?;
        // 子プロセスへ漏らさない。開いていない番号ならここで失敗する。
        set_inherit(input as HANDLE, false)?;
        set_inherit(output as HANDLE, false)?;
        // SAFETY: 起動元が渡したハンドルで、開いていることは上で確かめた。
        unsafe {
            Ok((
                File::from_raw_handle(input as HANDLE),
                File::from_raw_handle(output as HANDLE),
            ))
        }
    }
}
