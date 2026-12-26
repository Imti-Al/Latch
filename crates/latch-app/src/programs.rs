//! Finds the program file of a game that runs, for its icon.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::PWSTR;

/// The file of a running program, given its name as the engine reports it: `valheim`, without `.exe`.
pub fn program_file(name: &str) -> Option<PathBuf> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = None;
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while more && found.is_none() {
        let length = entry.szExeFile.iter().position(|unit| *unit == 0);
        let file = String::from_utf16_lossy(&entry.szExeFile[..length.unwrap_or(0)]);
        let stem = Path::new(&file).file_stem().unwrap_or_default();
        if stem.eq_ignore_ascii_case(name) {
            found = path_of(entry.th32ProcessID);
        }
        more = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    unsafe {
        let _ = CloseHandle(snapshot);
    }
    found
}

fn path_of(process: u32) -> Option<PathBuf> {
    let mut text = [0u16; 1024];
    let mut length = text.len() as u32;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
        let read = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(text.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(process);
        read.ok()?;
    }
    Some(String::from_utf16_lossy(&text[..length as usize]).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_program_is_found_by_its_name() {
        let own = std::env::current_exe().unwrap();
        let name = own.file_stem().unwrap().to_string_lossy().to_uppercase();
        let found = program_file(&name).unwrap();
        assert_eq!(found.file_name(), own.file_name());
        assert_eq!(program_file("no such program"), None);
    }
}
