//! The right to read event traces, for the FPS of games without the hook (`etw`): membership in the
//! Windows group "Performance Log Users", and the one step with administrator rights that changes it.
//!
//! That step is Windows' own `net.exe`, not a program of Latch: Latch is installed where every program of
//! the user can write, so what is elevated there could have been replaced.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use latch_shared::FpsAccess;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::NetworkManagement::NetManagement::{
    LOCALGROUP_MEMBERS_INFO_0, MAX_PREFERRED_LENGTH, NetApiBufferFree, NetLocalGroupGetMembers,
};
use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
use windows::Win32::Security::{
    CheckTokenMembership, EqualSid, GetTokenInformation, LookupAccountSidW, PSID, SID_NAME_USE,
    SidTypeUser, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SW_HIDE};
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR, w};

/// "Performance Log Users", whatever it is called in the language of this Windows.
const GROUP: &str = "S-1-5-32-559";
const ADMINISTRATORS: &str = "S-1-5-32-544";
/// Holds the SID of the user Latch added to the group.
const MARK: &str = "fps-access";

/// Why `FpsAccessControl::set` did not do what was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessError {
    /// The user said no in Windows' prompt.
    Declined,
    /// Another prompt is still open.
    Busy,
    /// The user was in the group before Latch, or someone else added them.
    NotAddedByLatch,
    Failed(String),
}

impl std::fmt::Display for AccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Declined => "administrator approval was declined",
            Self::Busy => "Windows is still asking for administrator approval",
            Self::NotAddedByLatch => {
                "Latch did not add you to the Windows group \"Performance Log Users\", so it does \
                 not remove you"
            }
            Self::Failed(why) => why,
        })
    }
}

/// Knows the state without asking Windows each time.
pub struct FpsAccessControl {
    user: String,
    mark: PathBuf,
    state: Arc<Mutex<FpsAccess>>,
    busy: Arc<AtomicBool>,
}

impl FpsAccessControl {
    /// `directory`: `latch_shared::data_directory()`. Takes some milliseconds.
    pub fn new(directory: &Path) -> Result<Self, String> {
        let user = current_user()?;
        let mark = directory.join(MARK);
        let member = is_member(&user);
        if member == Ok(false) && marked(&mark, &user) {
            // Taken out by someone else, or the engine ended before the prompt was answered.
            let _ = std::fs::remove_file(&mark);
        }
        Ok(Self {
            state: Arc::new(Mutex::new(state(member.unwrap_or(false)))),
            user,
            mark,
            busy: Arc::default(),
        })
    }

    pub fn state(&self) -> FpsAccess {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `set(false, ..)` is possible.
    pub fn added_by_latch(&self) -> bool {
        marked(&self.mark, &self.user)
    }

    /// Returns at once. `done` is called on another thread when the user has answered Windows'
    /// prompt; the state is up to date by then. An error returned here never opened a prompt.
    pub fn set(
        &self,
        allowed: bool,
        done: impl FnOnce(Result<FpsAccess, AccessError>) + Send + 'static,
    ) -> Result<(), AccessError> {
        if !allowed && !self.added_by_latch() {
            return Err(AccessError::NotAddedByLatch);
        }
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(AccessError::Busy);
        }
        let (user, mark) = (self.user.clone(), self.mark.clone());
        let (current, busy) = (self.state.clone(), self.busy.clone());
        let work = move || {
            let result = change(&user, &mark, allowed);
            let new = state(is_member(&user).unwrap_or(false));
            *current.lock().unwrap_or_else(PoisonError::into_inner) = new;
            busy.store(false, Ordering::Release);
            done(result.map(|()| new));
        };
        std::thread::Builder::new()
            .name("latch-fps-access".into())
            .spawn(work)
            .map(|_| ())
            .map_err(|error| {
                self.busy.store(false, Ordering::Release);
                AccessError::Failed(error.to_string())
            })
    }
}

fn change(user: &str, mark: &Path, allowed: bool) -> Result<(), AccessError> {
    if is_member(user).map_err(AccessError::Failed)? == allowed {
        if !allowed {
            let _ = std::fs::remove_file(mark);
        }
        return Ok(());
    }
    let parameters = parameters(allowed, user).map_err(AccessError::Failed)?;
    // Before the prompt: if the engine ends while it is open, the change is still known as Latch's.
    if allowed {
        std::fs::write(mark, user).map_err(|error| AccessError::Failed(error.to_string()))?;
    }
    let code = elevate(&parameters);
    // The group itself says what happened.
    let member = is_member(user);
    if member == Ok(false) {
        let _ = std::fs::remove_file(mark);
    }
    let code = code?;
    if member.map_err(AccessError::Failed)? == allowed {
        Ok(())
    } else {
        Err(AccessError::Failed(format!(
            "Windows did not change the group \"Performance Log Users\" (code {code})"
        )))
    }
}

fn marked(mark: &Path, user: &str) -> bool {
    std::fs::read_to_string(mark).is_ok_and(|text| text.trim() == user)
}

fn state(member: bool) -> FpsAccess {
    // Administrators may read event traces anyway; this is one only in an elevated engine.
    if in_token(ADMINISTRATORS) {
        return FpsAccess::Allowed;
    }
    access(member, in_token(GROUP))
}

/// `token`: the rights this sign-in has. They stay as they were until the next one.
fn access(member: bool, token: bool) -> FpsAccess {
    match (member, token) {
        (false, _) => FpsAccess::NotAllowed,
        (true, false) => FpsAccess::SignInAgain,
        (true, true) => FpsAccess::Allowed,
    }
}

/// For `net.exe`, which takes names only. The engine asks for the user it runs as, whoever approves.
fn parameters(allowed: bool, user: &str) -> Result<String, String> {
    let (group, _, _) = account(&Sid::parse(GROUP)?)?;
    let (name, domain, kind) = account(&Sid::parse(user)?)?;
    if kind != SidTypeUser {
        return Err("only a user can get this right".into());
    }
    command(allowed, &group.to_string(), &format!("{domain}\\{name}"))
}

fn command(allowed: bool, group: &str, user: &str) -> Result<String, String> {
    // Windows allows none of these in names; they would end the argument.
    if [group, user].iter().any(|name| name.contains(['"', '/'])) {
        return Err("the name of the user or the group is not usable".into());
    }
    let action = if allowed { "add" } else { "delete" };
    Ok(format!("localgroup \"{group}\" \"{user}\" /{action}"))
}

/// Exit code of `net.exe`, started with administrator rights.
fn elevate(parameters: &str) -> Result<u32, AccessError> {
    let failed = |error: windows::core::Error| AccessError::Failed(error.message());
    let mut folder = [0u16; 260];
    let length = unsafe { GetSystemDirectoryW(Some(&mut folder)) } as usize;
    if length == 0 || length >= folder.len() {
        return Err(AccessError::Failed("no Windows folder".into()));
    }
    let folder = String::from_utf16_lossy(&folder[..length]);
    let program = HSTRING::from(format!("{folder}\\net.exe"));
    let folder = HSTRING::from(folder);
    let parameters = HSTRING::from(parameters);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        // The app the user clicked in. Without it the prompt of a background process stays in the taskbar.
        hwnd: unsafe { GetForegroundWindow() },
        lpVerb: w!("runas"),
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: PCWSTR(folder.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).map_err(|error| {
            if error.code() == ERROR_CANCELLED.to_hresult() {
                AccessError::Declined
            } else {
                failed(error)
            }
        })?;
        let process = info.hProcess;
        if process.is_invalid() {
            return Err(AccessError::Failed(
                "no elevated process was started".into(),
            ));
        }
        let ended = WaitForSingleObject(process, 60_000) == WAIT_OBJECT_0;
        let mut code = 0;
        let result = GetExitCodeProcess(process, &mut code);
        let _ = CloseHandle(process);
        result.map_err(failed)?;
        if !ended {
            return Err(AccessError::Failed(
                "the change of the group did not end".into(),
            ));
        }
        Ok(code)
    }
}

struct Sid(PSID);

impl Sid {
    fn parse(text: &str) -> Result<Self, String> {
        let mut sid = PSID::default();
        unsafe { ConvertStringSidToSidW(&HSTRING::from(text), &mut sid) }
            .map_err(|error| error.message())?;
        Ok(Self(sid))
    }
}

impl Drop for Sid {
    fn drop(&mut self) {
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// Name, domain and kind of an account.
fn account(sid: &Sid) -> Result<(HSTRING, HSTRING, SID_NAME_USE), String> {
    let (mut name, mut domain) = ([0u16; 257], [0u16; 257]);
    let (mut name_length, mut domain_length) = (name.len() as u32, domain.len() as u32);
    let mut kind = SID_NAME_USE::default();
    unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            sid.0,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_length,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_length,
            &mut kind,
        )
    }
    .map_err(|error| error.message())?;
    Ok((
        HSTRING::from_wide(&name[..name_length as usize]),
        HSTRING::from_wide(&domain[..domain_length as usize]),
        kind,
    ))
}

/// In the account database, which is ahead of the token until the next sign-in.
fn is_member(user: &str) -> Result<bool, String> {
    let user = Sid::parse(user)?;
    let (group, _, _) = account(&Sid::parse(GROUP)?)?;
    let mut buffer = std::ptr::null_mut();
    let (mut read, mut total) = (0, 0);
    unsafe {
        let result = NetLocalGroupGetMembers(
            PCWSTR::null(),
            &group,
            0,
            &mut buffer,
            MAX_PREFERRED_LENGTH,
            &mut read,
            &mut total,
            None,
        );
        if result != 0 {
            return Err(format!("members of the Windows group: error {result}"));
        }
        let member = !buffer.is_null()
            && std::slice::from_raw_parts(
                buffer.cast::<LOCALGROUP_MEMBERS_INFO_0>(),
                read as usize,
            )
            .iter()
            .any(|member| EqualSid(member.lgrmi0_sid, user.0).is_ok());
        NetApiBufferFree(Some(buffer.cast()));
        Ok(member)
    }
}

fn in_token(group: &str) -> bool {
    let mut member = BOOL(0);
    Sid::parse(group)
        .is_ok_and(|sid| unsafe { CheckTokenMembership(None, sid.0, &mut member) }.is_ok())
        && member.as_bool()
}

fn current_user() -> Result<String, String> {
    let text = |error: windows::core::Error| error.message();
    // `u64` for the alignment; a SID has at most 68 bytes.
    let mut buffer = [0u64; 16];
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(text)?;
        let mut length = 0;
        let result = GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut length,
        );
        let _ = CloseHandle(token);
        result.map_err(text)?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut sid = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid).map_err(text)?;
        let result = sid.to_string().map_err(|error| error.to_string());
        LocalFree(Some(HLOCAL(sid.0.cast())));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "S-1-5-21-1111111111-2222222222-3333333333-1001";

    #[test]
    fn windows_is_asked_for_this_user_and_this_group_only() {
        assert_eq!(
            command(true, "Performance Log Users", r"PC\Some One").unwrap(),
            r#"localgroup "Performance Log Users" "PC\Some One" /add"#
        );
        assert!(
            command(false, "Group", r"PC\user")
                .unwrap()
                .ends_with("/delete")
        );
        assert!(command(true, "Group", "user\" /add \"").is_err());
        assert!(parameters(true, "S-1-5-32-544").is_err());
        let own = parameters(true, &current_user().unwrap()).unwrap();
        assert_eq!(own.matches('"').count(), 4);
    }

    #[test]
    fn a_new_right_needs_a_new_sign_in() {
        assert_eq!(access(false, false), FpsAccess::NotAllowed);
        assert_eq!(access(true, false), FpsAccess::SignInAgain);
        assert_eq!(access(true, true), FpsAccess::Allowed);
        assert_eq!(access(false, true), FpsAccess::NotAllowed);
    }

    /// Reads the real group and token, changes nothing.
    #[test]
    fn removal_is_refused_unless_latch_added_the_user() {
        let folder = std::env::temp_dir().join(format!("latch-access-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let control = FpsAccessControl::new(&folder).unwrap();
        assert!(!control.added_by_latch());
        let refused = control.set(false, |_| panic!("nothing was started"));
        assert_eq!(refused, Err(AccessError::NotAddedByLatch));
        // The mark of another user.
        std::fs::write(folder.join(MARK), USER).unwrap();
        assert!(!control.added_by_latch());
        std::fs::write(folder.join(MARK), &control.user).unwrap();
        assert!(control.added_by_latch());
        // A mark without the membership is forgotten.
        let control = FpsAccessControl::new(&folder).unwrap();
        assert_eq!(control.added_by_latch(), is_member(&control.user).unwrap());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn windows_knows_the_group_and_the_user() {
        let (_, _, kind) = account(&Sid::parse(GROUP).unwrap()).unwrap();
        assert_ne!(kind, SidTypeUser);
        let user = current_user().unwrap();
        assert_eq!(account(&Sid::parse(&user).unwrap()).unwrap().2, SidTypeUser);
        println!(
            "member {:?}, token {}, administrator {}",
            is_member(&user),
            in_token(GROUP),
            in_token(ADMINISTRATORS)
        );
    }
}
